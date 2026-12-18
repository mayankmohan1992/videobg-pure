//! Bounded-memory byte sources for local files and HTTP(S) URLs.
//!
//! `MediaInput` abstracts a local path or a remote URL. Remote reads use
//! blocking HTTP Range requests through `ureq` (pure-Rust rustls TLS), backed
//! by a small block cache (a few 2 MiB blocks, LRU). That lets both the MP4
//! demuxer and the audio decoder seek freely through a 52-minute stream while
//! keeping resident memory flat instead of loading the whole file.

use std::collections::{HashSet, VecDeque};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};

/// Block size for HTTP range reads.
const BLOCK_SIZE: u64 = 2 * 1024 * 1024;
/// Maximum number of cached blocks per remote source (8 MiB).
const BLOCK_CACHE_SLOTS: usize = 4;

/// HTTP headers configured over mpv-compatible IPC (`user-agent`,
/// `http-header-fields`). Restricted transport headers are stripped.
#[derive(Clone, Debug, Default)]
pub struct Headers {
    user_agent: Option<String>,
    fields: Vec<(String, String)>,
}

const FORBIDDEN_HEADERS: &[&str] = &[
    "accept-encoding",
    "host",
    "range",
    "content-length",
    "connection",
    "cookie",
    "origin",
];

impl Headers {
    pub fn set_user_agent(&mut self, ua: String) {
        if contains_ctl(&ua) {
            return;
        }
        let ua = ua.trim().to_string();
        if ua.is_empty() || ua.len() > 512 {
            return;
        }
        self.user_agent = Some(ua);
    }

    /// Replace the extra header fields from mpv's `http-header-fields` array of
    /// `"Name: value"` strings.
    pub fn set_fields(&mut self, lines: &[String]) {
        let mut out = Vec::new();
        for line in lines {
            if contains_ctl(line) {
                continue;
            }
            let Some((name, value)) = line.split_once(':') else {
                continue;
            };
            let name = name.trim();
            let value = value.trim();
            if name.is_empty()
                || value.is_empty()
                || name.len() > 64
                || value.len() > 512
                || name.contains(':')
            {
                continue;
            }
            let lower = name.to_ascii_lowercase();
            if FORBIDDEN_HEADERS.contains(&lower.as_str()) || lower == "user-agent" {
                continue;
            }
            out.retain(|(n, _): &(String, String)| !n.eq_ignore_ascii_case(name));
            out.push((name.to_string(), value.to_string()));
            if out.len() >= 16 {
                break;
            }
        }
        self.fields = out;
    }

    pub fn pairs(&self) -> Vec<(String, String)> {
        let mut out = self.fields.clone();
        if let Some(ua) = &self.user_agent {
            out.push(("User-Agent".into(), ua.clone()));
        }
        out
    }

}

fn contains_ctl(s: &str) -> bool {
    s.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0)
}

struct CacheBlock {
    idx: u64,
    data: Arc<Vec<u8>>,
}

struct BlockCache {
    blocks: VecDeque<CacheBlock>,
}

impl BlockCache {
    fn get(&mut self, idx: u64) -> Option<Arc<Vec<u8>>> {
        let pos = self.blocks.iter().position(|b| b.idx == idx)?;
        let block = self.blocks.remove(pos)?;
        let data = block.data.clone();
        self.blocks.push_front(block);
        Some(data)
    }

    fn insert(&mut self, idx: u64, data: Arc<Vec<u8>>) {
        if let Some(pos) = self.blocks.iter().position(|b| b.idx == idx) {
            self.blocks.remove(pos);
        }
        while self.blocks.len() >= BLOCK_CACHE_SLOTS {
            self.blocks.pop_back();
        }
        self.blocks.push_front(CacheBlock { idx, data });
    }
}

pub struct CacheState {
    cache: BlockCache,
    /// Block indices currently being fetched by a background prefetch thread.
    prefetching: HashSet<u64>,
}

pub struct HttpBackend {
    url: String,
    headers: Vec<(String, String)>,
    agent: ureq::Agent,
    len: u64,
    state: Mutex<CacheState>,
    cv: Condvar,
}

pub struct HttpReader {
    backend: Arc<HttpBackend>,
    pos: u64,
}

impl HttpBackend {
    fn open(url: &str, headers: Headers) -> Result<Arc<HttpBackend>> {
        let config = ureq::Agent::config_builder()
            .http_status_as_error(false)
            // Never decompress media byte ranges: ranges refer to the encoded bytes.
            .accept_encoding("identity".to_string())
            .timeout_connect(Some(Duration::from_secs(10)))
            .timeout_recv_response(Some(Duration::from_secs(15)))
            .timeout_per_read(Some(Duration::from_secs(15)))
            .build();
        let agent: ureq::Agent = config.into();
        let pairs = headers.pairs();

        // Probe with a range request for the first block; this also learns the
        // total length from `Content-Range` and primes the block cache.
        let (first, total) = fetch_range(&agent, url, &pairs, 0, BLOCK_SIZE - 1, true)?;
        let mut cache = BlockCache { blocks: VecDeque::new() };
        cache.insert(0, Arc::new(first));
        Ok(Arc::new(HttpBackend {
            url: url.to_string(),
            headers: pairs,
            agent,
            len: total,
            state: Mutex::new(CacheState {
                cache,
                prefetching: HashSet::new(),
            }),
            cv: Condvar::new(),
        }))
    }

    fn block(&self, idx: u64) -> io::Result<Arc<Vec<u8>>> {
        // Fast path + wait for an in-flight prefetch of this block instead of
        // issuing a duplicate HTTP request.
        let mut state = self.state.lock().unwrap();
        loop {
            if let Some(b) = state.cache.get(idx) {
                return Ok(b);
            }
            if state.prefetching.contains(&idx) {
                let (guard, _) = self
                    .cv
                    .wait_timeout(state, Duration::from_millis(100))
                    .unwrap();
                state = guard;
                continue;
            }
            break;
        }
        drop(state);

        let start = idx.saturating_mul(BLOCK_SIZE);
        if start >= self.len {
            return Ok(Arc::new(Vec::new()));
        }
        let end = (start + BLOCK_SIZE - 1).min(self.len - 1);
        log::trace!("http range {}..{} for {}", start, end, self.url);
        let (data, _) = fetch_range(&self.agent, &self.url, &self.headers, start, end, false)
            .map_err(|e| io::Error::new(io::ErrorKind::Other, format!("{e:#}")))?;
        let data = Arc::new(data);
        let mut state = self.state.lock().unwrap();
        state.cache.insert(idx, data.clone());
        self.cv.notify_all();
        Ok(data)
    }

    /// Kick off a background fetch of block `idx` if it is not cached or
    /// already being fetched. Keeps sequential HTTP streaming ahead of playback.
    fn maybe_prefetch(self: &Arc<Self>, idx: u64) {
        if idx.saturating_mul(BLOCK_SIZE) >= self.len {
            return;
        }
        {
            let mut state = self.state.lock().unwrap();
            if state.cache.get(idx).is_some() || !state.prefetching.insert(idx) {
                return;
            }
        }
        let start = idx * BLOCK_SIZE;
        let end = (start + BLOCK_SIZE - 1).min(self.len - 1);
        let agent = self.agent.clone();
        let url = self.url.clone();
        let headers = self.headers.clone();
        let backend = self.clone();
        let spawned = std::thread::Builder::new()
            .name("http-prefetch".into())
            .spawn(move || {
                let result = fetch_range(&agent, &url, &headers, start, end, false);
                let mut state = backend.state.lock().unwrap();
                state.prefetching.remove(&idx);
                if let Ok((data, _)) = result {
                    log::trace!("prefetched block {idx} ({} bytes)", data.len());
                    state.cache.insert(idx, Arc::new(data));
                }
                backend.cv.notify_all();
            });
        if spawned.is_err() {
            self.state.lock().unwrap().prefetching.remove(&idx);
        }
    }
}

fn parse_content_range_total(value: &str) -> Option<u64> {
    // e.g. "bytes 0-2097151/123456789"
    let slash = value.rfind('/')?;
    let total = value[slash + 1..].trim();
    if total == "*" {
        return None;
    }
    total.parse::<u64>().ok()
}

fn fetch_range(
    agent: &ureq::Agent,
    url: &str,
    headers: &[(String, String)],
    start: u64,
    end: u64,
    probing: bool,
) -> Result<(Vec<u8>, u64)> {
    let range = format!("bytes={start}-{end}");
    let mut last_err: Option<anyhow::Error> = None;
    let attempts = if probing { 6 } else { 5 };
    for attempt in 0..attempts {
        let mut req = agent.get(url);
        for (k, v) in headers {
            req = req.header(k.as_str(), v.as_str());
        }
        req = req.header("Range", range.as_str());
        let result = req.call();
        let retryable = match result {
            Ok(mut resp) => {
                let status = resp.status().as_u16();
                if status == 206 {
                    let total = resp
                        .headers()
                        .get("Content-Range")
                        .and_then(|v| v.to_str().ok())
                        .and_then(parse_content_range_total);
                    let body = resp
                        .body_mut()
                        .read_to_vec()
                        .map_err(|e| anyhow!("read HTTP body: {e}"))?;
                    let total = total.or_else(|| {
                        resp.headers()
                            .get("Content-Length")
                            .and_then(|v| v.to_str().ok())
                            .and_then(|s| s.parse::<u64>().ok())
                    });
                    let total = total.ok_or_else(|| {
                        anyhow!("HTTP 206 without Content-Range total (server needs Range support)")
                    })?;
                    return Ok((body, total));
                } else if status == 200 {
                    // Server ignored the Range header. Accept only for the probe
                    // when the whole object is small; otherwise fail loudly.
                    let total = resp
                        .headers()
                        .get("Content-Length")
                        .and_then(|v| v.to_str().ok())
                        .and_then(|s| s.parse::<u64>().ok())
                        .unwrap_or(0);
                    if probing && total > 0 && total <= BLOCK_SIZE {
                        let body = resp
                            .body_mut()
                            .read_to_vec()
                            .map_err(|e| anyhow!("read HTTP body: {e}"))?;
                        return Ok((body, total));
                    }
                    last_err = Some(anyhow!(
                        "HTTP server ignored Range request (status 200); range-capable server required"
                    ));
                    false
                } else if status == 416 {
                    let _ = resp.body_mut().read_to_vec();
                    bail!("HTTP range not satisfiable (status 416)");
                } else if status == 403 || status == 408 || status == 429 || status >= 500 {
                    let _ = resp.body_mut().read_to_vec();
                    last_err = Some(anyhow!("HTTP {status} for range {range}"));
                    true
                } else {
                    let _ = resp.body_mut().read_to_vec();
                    bail!("HTTP {status} for {url}");
                }
            }
            Err(e) => {
                last_err = Some(anyhow!("HTTP request failed: {e}"));
                true
            }
        };
        if !retryable || attempt + 1 >= attempts {
            break;
        }
        // Backoff: fresh googlevideo URLs can 403 for a few seconds while the
        // helper warms them, so retry 403 politely.
        let delay_ms = (150u64 << attempt.min(4)).min(1500);
        std::thread::sleep(Duration::from_millis(delay_ms));
    }
    Err(last_err.unwrap_or_else(|| anyhow!("HTTP range request failed")))
}

impl HttpReader {
    fn new(backend: Arc<HttpBackend>) -> Self {
        Self { backend, pos: 0 }
    }
}

impl Read for HttpReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() || self.pos >= self.backend.len {
            return Ok(0);
        }
        let mut written = 0usize;
        while written < buf.len() && self.pos < self.backend.len {
            let idx = self.pos / BLOCK_SIZE;
            let off = (self.pos % BLOCK_SIZE) as usize;
            let block = self.backend.block(idx)?;
            if off >= block.len() {
                break;
            }
            let n = (block.len() - off).min(buf.len() - written);
            buf[written..written + n].copy_from_slice(&block[off..off + n]);
            written += n;
            self.pos += n as u64;
            // Near the end of a block, warm the next one in the background so
            // sequential playback never waits on a cold HTTP range request.
            if (self.pos % BLOCK_SIZE) + BLOCK_SIZE / 2 >= BLOCK_SIZE {
                self.backend.maybe_prefetch(idx + 1);
            }
        }
        Ok(written)
    }
}

impl Seek for HttpReader {
    fn seek(&mut self, style: SeekFrom) -> io::Result<u64> {
        let new_pos = match style {
            SeekFrom::Start(p) => p as i128,
            SeekFrom::End(delta) => self.backend.len as i128 + delta as i128,
            SeekFrom::Current(delta) => self.pos as i128 + delta as i128,
        };
        if new_pos < 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "seek before start of stream",
            ));
        }
        self.pos = new_pos as u64;
        Ok(self.pos)
    }
}

/// A cloned handle to a local file or remote HTTP source. Cheap to clone and
/// can be reopened by independent readers (used for audio reload/loop).
#[derive(Clone)]
pub enum MediaInput {
    Local(PathBuf),
    Http(Arc<HttpBackend>),
}

impl std::fmt::Debug for MediaInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MediaInput::Local(p) => write!(f, "Local({})", p.display()),
            MediaInput::Http(h) => write!(f, "Http({})", h.url),
        }
    }
}

/// The byte stream handed to `mp4` and `symphonia`.
pub enum MediaStream {
    Local(File),
    Http(HttpReader),
}

impl MediaInput {
    pub fn is_url(s: &str) -> bool {
        s.starts_with("https://") || s.starts_with("http://")
    }

    pub fn open(input: &str, headers: &Headers) -> Result<MediaInput> {
        if Self::is_url(input) {
            let backend = HttpBackend::open(input, headers.clone())
                .with_context(|| format!("open HTTP stream {}", truncate_url(input)))?;
            Ok(MediaInput::Http(backend))
        } else {
            let path = PathBuf::from(input);
            let meta = std::fs::metadata(&path)
                .with_context(|| format!("open {}", path.display()))?;
            if !meta.is_file() {
                bail!("not a regular file: {}", path.display());
            }
            Ok(MediaInput::Local(path))
        }
    }

    pub fn len(&self) -> Result<u64> {
        match self {
            MediaInput::Local(p) => Ok(std::fs::metadata(p)?.len()),
            MediaInput::Http(h) => Ok(h.len),
        }
    }

    pub fn reader(&self) -> Result<MediaStream> {
        match self {
            MediaInput::Local(p) => {
                let f = File::open(p).with_context(|| format!("open {}", p.display()))?;
                Ok(MediaStream::Local(f))
            }
            MediaInput::Http(h) => Ok(MediaStream::Http(HttpReader::new(h.clone()))),
        }
    }

}

impl Read for MediaStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            MediaStream::Local(f) => f.read(buf),
            MediaStream::Http(h) => h.read(buf),
        }
    }
}

impl Seek for MediaStream {
    fn seek(&mut self, style: SeekFrom) -> io::Result<u64> {
        match self {
            MediaStream::Local(f) => f.seek(style),
            MediaStream::Http(h) => h.seek(style),
        }
    }
}

impl symphonia::core::io::MediaSource for MediaStream {
    fn is_seekable(&self) -> bool {
        true
    }
    fn byte_len(&self) -> Option<u64> {
        match self {
            MediaStream::Local(f) => f.metadata().ok().map(|m| m.len()),
            MediaStream::Http(h) => Some(h.backend.len),
        }
    }
}

fn truncate_url(url: &str) -> String {
    if url.len() <= 96 {
        url.to_string()
    } else {
        format!("{}…", &url[..96])
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headers_sanitize_and_merge() {
        let mut h = Headers::default();
        h.set_user_agent("UA/1".into());
        h.set_fields(&[
            "Accept: text/html".into(),
            "Range: bytes=0-1".into(),
            "Host: evil".into(),
            "X-Test: ok".into(),
            "badline".into(),
            "X-CR: bad\r\n".into(),
            "User-Agent: nested".into(),
        ]);
        let pairs = h.pairs();
        assert_eq!(
            pairs,
            vec![
                ("Accept".to_string(), "text/html".to_string()),
                ("X-Test".to_string(), "ok".to_string()),
                ("User-Agent".to_string(), "UA/1".to_string()),
            ]
        );
    }

    #[test]
    fn content_range_total_parse() {
        assert_eq!(parse_content_range_total("bytes 0-2097151/12345"), Some(12345));
        assert_eq!(parse_content_range_total("bytes 10-20/*"), None);
        assert_eq!(parse_content_range_total("garbage"), None);
    }
}
