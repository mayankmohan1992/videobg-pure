//! Streaming container demuxing → H.264 Annex-B access units.
//!
//! Both MP4/MOV and MKV/WebM are demuxed lazily: the reader pulls one sample /
//! frame at a time from the underlying `MediaInput` (local file or bounded-cache
//! HTTP Range reader), converting AVCC length-prefixed NAL units to Annex-B.
//! No whole-file packet vector is retained, so long live streams keep flat RSS.

use std::collections::VecDeque;
use std::io::{Read, Seek, SeekFrom};

use anyhow::{anyhow, bail, Context, Result};

use crate::net::{MediaInput, MediaStream};

const START_CODE: [u8; 4] = [0, 0, 0, 1];

/// One H.264 access unit, ready to feed the decoder.
pub struct Packet {
    pub data: Vec<u8>,
    pub pts_ns: u64,
}

/// Container-level metadata for the video track.
pub struct StreamInfo {
    pub width: u32,
    pub height: u32,
    /// SPS/PPS as an Annex-B blob, fed to the decoder exactly ONCE at startup.
    pub params: Vec<u8>,
    /// Nominal frame duration in ns, used to pace playback.
    pub frame_duration_ns: u64,
    /// Media duration in ns (0 if unknown).
    pub duration_ns: u64,
    pub packet_count: u64,
}

/// Convert one AVCC sample (a run of `[len][nal]` units) to Annex-B, appending to `out`.
fn avcc_to_annexb(sample: &[u8], length_size: usize, out: &mut Vec<u8>) {
    let mut i = 0;
    while i + length_size <= sample.len() {
        let mut nal_len = 0usize;
        for b in &sample[i..i + length_size] {
            nal_len = (nal_len << 8) | *b as usize;
        }
        i += length_size;
        if nal_len == 0 || i + nal_len > sample.len() {
            break;
        }
        out.extend_from_slice(&START_CODE);
        out.extend_from_slice(&sample[i..i + nal_len]);
        i += nal_len;
    }
}

/// Build an Annex-B blob of all SPS then all PPS parameter sets.
fn build_params(spss: &[Vec<u8>], ppss: &[Vec<u8>]) -> Vec<u8> {
    let mut v = Vec::new();
    for s in spss.iter().chain(ppss.iter()) {
        v.extend_from_slice(&START_CODE);
        v.extend_from_slice(s);
    }
    v
}

/// Parse an `avcC` (AVCDecoderConfigurationRecord) into (length_size, SPS, PPS).
fn parse_avcc(avcc: &[u8]) -> Result<(usize, Vec<Vec<u8>>, Vec<Vec<u8>>)> {
    if avcc.len() < 7 {
        bail!("avcC too short");
    }
    let length_size = (avcc[4] & 0x3) as usize + 1;
    let mut i = 5;
    let num_sps = (avcc[i] & 0x1f) as usize;
    i += 1;
    let mut spss = Vec::with_capacity(num_sps);
    for _ in 0..num_sps {
        if i + 2 > avcc.len() {
            bail!("avcC truncated in SPS");
        }
        let len = ((avcc[i] as usize) << 8) | avcc[i + 1] as usize;
        i += 2;
        if i + len > avcc.len() {
            bail!("avcC SPS overruns");
        }
        spss.push(avcc[i..i + len].to_vec());
        i += len;
    }
    if i >= avcc.len() {
        bail!("avcC missing PPS count");
    }
    let num_pps = avcc[i] as usize;
    i += 1;
    let mut ppss = Vec::with_capacity(num_pps);
    for _ in 0..num_pps {
        if i + 2 > avcc.len() {
            bail!("avcC truncated in PPS");
        }
        let len = ((avcc[i] as usize) << 8) | avcc[i + 1] as usize;
        i += 2;
        if i + len > avcc.len() {
            bail!("avcC PPS overruns");
        }
        ppss.push(avcc[i..i + len].to_vec());
        i += len;
    }
    Ok((length_size, spss, ppss))
}

struct Mp4Demux {
    reader: mp4::Mp4Reader<MediaStream>,
    track_id: u32,
    length_size: usize,
    timescale: u32,
    next_sid: u32,
    sample_count: u32,
}

impl Mp4Demux {
    fn open(input: &MediaInput) -> Result<(StreamInfo, Mp4Demux)> {
        let stream = input.reader()?;
        let size = input.len()?;
        let reader = mp4::Mp4Reader::read_header(stream, size)
            .context("parse MP4 container")?;

        let track_id = reader
            .tracks()
            .iter()
            .find(|(_, t)| matches!(t.media_type(), Ok(mp4::MediaType::H264)))
            .map(|(id, _)| *id);
        let track_id = match track_id {
            Some(id) => id,
            None => {
                let other = reader
                    .tracks()
                    .values()
                    .filter_map(|t| t.media_type().ok())
                    .map(|m| m.to_string())
                    .collect::<Vec<_>>()
                    .join(", ");
                bail!("no H.264 video track in MP4 (found: [{other}]). H.264 only.");
            }
        };

        let (length_size, params, width, height, timescale, count, duration_ns) = {
            let track = reader.tracks().get(&track_id).unwrap();
            let avc1 = track
                .trak
                .mdia
                .minf
                .stbl
                .stsd
                .avc1
                .as_ref()
                .context("MP4 H.264 track missing avcC configuration")?;
            let length_size = (avc1.avcc.length_size_minus_one & 0x3) as usize + 1;
            let spss: Vec<Vec<u8>> = avc1
                .avcc
                .sequence_parameter_sets
                .iter()
                .map(|n| n.bytes.clone())
                .collect();
            let ppss: Vec<Vec<u8>> = avc1
                .avcc
                .picture_parameter_sets
                .iter()
                .map(|n| n.bytes.clone())
                .collect();
            let duration_ns = track.duration().as_nanos().min(u64::MAX as u128) as u64;
            (
                length_size,
                build_params(&spss, &ppss),
                track.width() as u32,
                track.height() as u32,
                track.timescale(),
                track.sample_count(),
                duration_ns,
            )
        };

        let frame_duration_ns = if count > 0 && duration_ns > 0 {
            duration_ns / count as u64
        } else {
            1_000_000_000 / 30
        };
        log::info!(
            "demux MP4: H.264 {width}x{height}, {count} samples, ~{:.2} fps, {:.2}s",
            count as f64 / (duration_ns.max(1) as f64 / 1e9),
            duration_ns as f64 / 1e9,
        );
        let info = StreamInfo {
            width,
            height,
            params,
            frame_duration_ns: frame_duration_ns.max(1),
            duration_ns,
            packet_count: count as u64,
        };
        Ok((
            info,
            Mp4Demux {
                reader,
                track_id,
                length_size,
                timescale: timescale.max(1),
                next_sid: 1,
                sample_count: count,
            },
        ))
    }

    fn next_packet(&mut self) -> Result<Option<Packet>> {
        while self.next_sid <= self.sample_count {
            let sid = self.next_sid;
            self.next_sid += 1;
            let Some(sample) = self
                .reader
                .read_sample(self.track_id, sid)
                .with_context(|| format!("read MP4 sample {sid}"))?
            else {
                continue;
            };
            let mut data = Vec::with_capacity(sample.bytes.len());
            avcc_to_annexb(&sample.bytes, self.length_size, &mut data);
            if data.is_empty() {
                continue;
            }
            let pts_ns = (sample.start_time as u128 * 1_000_000_000
                / self.timescale as u128) as u64;
            return Ok(Some(Packet { data, pts_ns }));
        }
        Ok(None)
    }

    fn rewind(&mut self) {
        self.next_sid = 1;
    }
}

struct MkvDemux {
    input: MediaInput,
    reader: matroska_demuxer::MatroskaFile<MediaStream>,
    track_num: u64,
    length_size: usize,
    ts_scale: u64,
}

impl MkvDemux {
    fn open(input: &MediaInput) -> Result<(StreamInfo, MkvDemux)> {
        use matroska_demuxer::{MatroskaFile, TrackType};

        let stream = input.reader()?;
        let mkv = MatroskaFile::open(stream).context("parse MKV container")?;

        let mut sel = None;
        for tr in mkv.tracks() {
            if tr.track_type() == TrackType::Video && tr.codec_id() == "V_MPEG4/ISO/AVC" {
                let cp = tr
                    .codec_private()
                    .context("MKV H.264 track missing CodecPrivate (avcC)")?
                    .to_vec();
                let (w, h) = tr
                    .video()
                    .map(|v| {
                        (
                            v.pixel_width().get() as u32,
                            v.pixel_height().get() as u32,
                        )
                    })
                    .unwrap_or((0, 0));
                let frame_dur = tr
                    .default_duration()
                    .map(|d| d.get())
                    .unwrap_or(1_000_000_000 / 30);
                sel = Some((tr.track_number().get(), w, h, cp, frame_dur));
                break;
            }
        }
        let (track_num, width, height, codec_private, frame_duration_ns) = sel.context(
            "no H.264 (V_MPEG4/ISO/AVC) video track in MKV. H.264 only.",
        )?;
        let (length_size, spss, ppss) = parse_avcc(&codec_private)?;
        let params = build_params(&spss, &ppss);
        let ts_scale = mkv.info().timestamp_scale().get();
        let duration_ns = mkv
            .info()
            .duration()
            .map(|d| d as f64 * ts_scale as f64)
            .map(|ns| ns.min(u64::MAX as f64) as u64)
            .unwrap_or(0);

        log::info!(
            "demux MKV (streaming): H.264 {width}x{height}, ~{:.2} fps",
            1e9 / frame_duration_ns.max(1) as f64
        );
        let info = StreamInfo {
            width,
            height,
            params,
            frame_duration_ns: frame_duration_ns.max(1),
            duration_ns,
            packet_count: 0,
        };
        Ok((
            info,
            MkvDemux {
                input: input.clone(),
                reader: mkv,
                track_num,
                length_size,
                ts_scale,
            },
        ))
    }

    fn next_packet(&mut self) -> Result<Option<Packet>> {
        let mut frame = matroska_demuxer::Frame::default();
        while self.reader.next_frame(&mut frame).context("read MKV frame")? {
            if frame.track != self.track_num {
                continue;
            }
            let mut data = Vec::with_capacity(frame.data.len());
            avcc_to_annexb(&frame.data, self.length_size, &mut data);
            if data.is_empty() {
                continue;
            }
            let pts_ns = frame.timestamp.saturating_mul(self.ts_scale);
            return Ok(Some(Packet { data, pts_ns }));
        }
        Ok(None)
    }

    fn rewind(&mut self) -> Result<()> {
        let stream = self.input.reader()?;
        self.reader = matroska_demuxer::MatroskaFile::open(stream).context("reopen MKV")?;
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Fragmented MP4 (DASH / YouTube googlevideo): moov + sidx + lazy moof/mdat
// ---------------------------------------------------------------------------
//
// `mp4` 0.14 scans every `moof` at open (slow over HTTP) and miscomputes
// per-sample offsets inside `trun` (reads every sample at tfhd base offset).
// YouTube AVC1 streams are fragmented MP4, so we parse them directly: moov
// gives codec parameters, and fragments are scanned lazily as playback
// advances, keeping only the current fragment's sample metadata in memory.

#[derive(Debug, Clone, Copy)]
struct BoxHeader {
    offset: u64,
    size: u64,
    header_len: u64,
    typ: [u8; 4],
}

fn be_u16(d: &[u8], o: usize) -> Option<u16> {
    d.get(o..o + 2).map(|b| u16::from_be_bytes([b[0], b[1]]))
}
fn be_u32(d: &[u8], o: usize) -> Option<u32> {
    d.get(o..o + 4)
        .map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
}
fn be_u64(d: &[u8], o: usize) -> Option<u64> {
    d.get(o..o + 8).map(|b| {
        u64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]])
    })
}
fn be_i32(d: &[u8], o: usize) -> Option<i32> {
    be_u32(d, o).map(|v| v as i32)
}

/// Read one ISO-BMFF box header at `pos` without permanently changing `pos`.
fn read_box_at<R: Read + Seek>(r: &mut R, pos: u64, limit: u64) -> Result<Option<BoxHeader>> {
    if pos + 8 > limit {
        return Ok(None);
    }
    r.seek(SeekFrom::Start(pos))?;
    let mut hdr = [0u8; 8];
    r.read_exact(&mut hdr)
        .with_context(|| format!("read box header at {pos}"))?;
    let mut size = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as u64;
    let typ = [hdr[4], hdr[5], hdr[6], hdr[7]];
    let mut header_len = 8u64;
    if size == 1 {
        if pos + 16 > limit {
            bail!("truncated 64-bit box header at {pos}");
        }
        let mut ext = [0u8; 8];
        r.read_exact(&mut ext)?;
        size = u64::from_be_bytes(ext);
        header_len = 16;
    } else if size == 0 {
        size = limit.saturating_sub(pos);
    }
    if size < header_len || pos + size > limit {
        bail!(
            "invalid MP4 box {:?} size {size} at {pos}",
            String::from_utf8_lossy(&typ)
        );
    }
    Ok(Some(BoxHeader { offset: pos, size, header_len, typ }))
}

/// Iterate child boxes inside an in-memory box payload.
fn child_boxes(data: &[u8]) -> Vec<([u8; 4], &[u8])> {
    let mut out = Vec::new();
    let mut i = 0usize;
    while i + 8 <= data.len() {
        let mut size = be_u32(data, i).unwrap_or(0) as usize;
        let typ = [data[i + 4], data[i + 5], data[i + 6], data[i + 7]];
        let mut hdr = 8usize;
        if size == 1 {
            if i + 16 > data.len() {
                break;
            }
            size = be_u64(data, i + 8).unwrap_or(0) as usize;
            hdr = 16;
        } else if size == 0 {
            size = data.len() - i;
        }
        if size < hdr || i + size > data.len() {
            break;
        }
        out.push((typ, &data[i + hdr..i + size]));
        i += size;
    }
    out
}

#[derive(Debug, Clone)]
struct TrackMeta {
    track_id: u32,
    width: u32,
    height: u32,
    timescale: u32,
    duration_ticks: u64,
    length_size: usize,
    params: Vec<u8>,
}

fn parse_avcc_payload(avcc: &[u8]) -> Option<(usize, Vec<u8>)> {
    if avcc.len() < 7 {
        return None;
    }
    let length_size = (avcc[4] & 0x3) as usize + 1;
    let mut i = 5;
    let num_sps = (avcc[i] & 0x1f) as usize;
    i += 1;
    let mut spss = Vec::with_capacity(num_sps);
    for _ in 0..num_sps {
        let len = be_u16(avcc, i)? as usize;
        i += 2;
        if i + len > avcc.len() {
            return None;
        }
        spss.push(avcc[i..i + len].to_vec());
        i += len;
    }
    if i >= avcc.len() {
        return None;
    }
    let num_pps = avcc[i] as usize;
    i += 1;
    let mut ppss = Vec::with_capacity(num_pps);
    for _ in 0..num_pps {
        let len = be_u16(avcc, i)? as usize;
        i += 2;
        if i + len > avcc.len() {
            return None;
        }
        ppss.push(avcc[i..i + len].to_vec());
        i += len;
    }
    Some((length_size, build_params(&spss, &ppss)))
}

/// `entry` is the avc1 sample entry payload (after its 8-byte box header).
fn parse_avc1_entry(entry: &[u8]) -> Option<(u32, u32, usize, Vec<u8>)> {
    // VisualSampleEntry: 78 fixed bytes before child boxes (avcC).
    let width = be_u16(entry, 24)? as u32;
    let height = be_u16(entry, 26)? as u32;
    let children = child_boxes(entry.get(78..)?);
    for (typ, payload) in children {
        if &typ == b"avcC" {
            let (length_size, params) = parse_avcc_payload(payload)?;
            return Some((width, height, length_size, params));
        }
    }
    None
}

struct MoovInfo {
    track: TrackMeta,
    fragmented: bool,
    trex_dur: u32,
    trex_size: u32,
}

fn parse_moov(moov: &[u8]) -> Option<MoovInfo> {
    let mut fragmented = false;
    let mut trexes: Vec<(u32, u32, u32)> = Vec::new();
    let mut found: Option<TrackMeta> = None;

    for (typ, payload) in child_boxes(moov) {
        match &typ {
            b"mvex" => {
                fragmented = true;
                for (t2, p2) in child_boxes(payload) {
                    if &t2 == b"trex" && p2.len() >= 24 {
                        let tid = be_u32(p2, 4).unwrap_or(0);
                        let d = be_u32(p2, 12).unwrap_or(0);
                        let s = be_u32(p2, 16).unwrap_or(0);
                        trexes.push((tid, d, s));
                    }
                }
            }
            b"trak" => {
                if found.is_some() {
                    continue;
                }
                let mut track_id = 0u32;
                let mut timescale = 0u32;
                let mut duration_ticks = 0u64;
                let mut handler_is_video = false;
                let mut avc: Option<(u32, u32, usize, Vec<u8>)> = None;

                for (t1, p1) in child_boxes(payload) {
                    match &t1 {
                        b"tkhd" => {
                            let ver = *p1.first().unwrap_or(&0);
                            let off = if ver == 1 { 20 } else { 12 };
                            track_id = be_u32(p1, off).unwrap_or(0);
                        }
                        b"mdia" => {
                            for (t2, p2) in child_boxes(p1) {
                                match &t2 {
                                    b"mdhd" => {
                                        let ver = *p2.first().unwrap_or(&0);
                                        if ver == 1 {
                                            timescale = be_u32(p2, 20).unwrap_or(0);
                                            duration_ticks = be_u64(p2, 24).unwrap_or(0);
                                        } else {
                                            timescale = be_u32(p2, 12).unwrap_or(0);
                                            duration_ticks =
                                                be_u32(p2, 16).unwrap_or(0) as u64;
                                        }
                                    }
                                    b"hdlr" => {
                                        handler_is_video = p2.get(8..12) == Some(b"vide");
                                    }
                                    b"minf" => {
                                        for (t3, p3) in child_boxes(p2) {
                                            if &t3 == b"stbl" {
                                                for (t4, p4) in child_boxes(p3) {
                                                    if &t4 == b"stsd" && p4.len() >= 8 {
                                                        let count =
                                                            be_u32(p4, 4).unwrap_or(0)
                                                                as usize;
                                                        let entries = child_boxes(&p4[8..]);
                                                        for (te, pe) in
                                                            entries.into_iter().take(count)
                                                        {
                                                            if (&te == b"avc1"
                                                                || &te == b"avc3")
                                                                && avc.is_none()
                                                            {
                                                                avc = parse_avc1_entry(pe);
                                                            }
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                    _ => {}
                                }
                            }
                        }
                        _ => {}
                    }
                }
                if handler_is_video {
                    if let Some((width, height, length_size, params)) = avc {
                        found = Some(TrackMeta {
                            track_id: if track_id == 0 { 1 } else { track_id },
                            width,
                            height,
                            timescale: timescale.max(1),
                            duration_ticks,
                            length_size,
                            params,
                        });
                    }
                }
            }
            _ => {}
        }
    }
    let track = found?;
    let (trex_dur, trex_size) = trexes
        .iter()
        .find(|(tid, _, _)| *tid == track.track_id)
        .or_else(|| trexes.first())
        .map(|(_, d, s)| (*d, *s))
        .unwrap_or((0, 0));
    Some(MoovInfo { track, fragmented, trex_dur, trex_size })
}

#[derive(Debug, Clone, Copy)]
struct FragSample {
    offset: u64,
    size: u32,
    pts_ns: u64,
}

struct FragmentedDemux {
    stream: MediaStream,
    file_len: u64,
    scan_pos: u64,
    first_scan_pos: u64,
    track_id: u32,
    timescale: u32,
    length_size: usize,
    trex_dur: u32,
    trex_size: u32,
    nominal_duration_ticks: u32,
    samples: VecDeque<FragSample>,
    last_decode_end: u64,
    eof: bool,
}

impl FragmentedDemux {
    fn fill_fragment(&mut self) -> Result<bool> {
        loop {
            if self.eof {
                return Ok(false);
            }
            let Some(h) = read_box_at(&mut self.stream, self.scan_pos, self.file_len)? else {
                self.eof = true;
                return Ok(false);
            };
            self.scan_pos = h.offset + h.size;
            if &h.typ != b"moof" {
                continue;
            }
            if h.size > 32 * 1024 * 1024 {
                bail!("unreasonably large moof box ({} bytes)", h.size);
            }
            let payload_len = (h.size - h.header_len) as usize;
            let mut payload = vec![0u8; payload_len];
            self.stream.seek(SeekFrom::Start(h.offset + h.header_len))?;
            self.stream.read_exact(&mut payload)?;
            self.parse_moof(&payload, h.offset, h.offset + h.size)?;
            if !self.samples.is_empty() {
                return Ok(true);
            }
        }
    }

    fn parse_moof(&mut self, moof: &[u8], moof_start: u64, moof_end: u64) -> Result<()> {
        for (typ, traf) in child_boxes(moof) {
            if &typ != b"traf" {
                continue;
            }
            let mut track_id = 0u32;
            let mut base_data_offset: Option<u64> = None;
            let mut default_dur = 0u32;
            let mut default_size = 0u32;
            let mut base_decode_time: Option<u64> = None;
            let mut truns: Vec<&[u8]> = Vec::new();

            for (t, p) in child_boxes(traf) {
                match &t {
                    b"tfhd" => {
                        let vf = be_u32(p, 0).unwrap_or(0);
                        let flags = vf & 0xff_ffff;
                        track_id = be_u32(p, 4).unwrap_or(0);
                        let mut o = 8usize;
                        if flags & 0x1 != 0 {
                            base_data_offset = be_u64(p, o);
                            o += 8;
                        }
                        if flags & 0x2 != 0 {
                            o += 4;
                        }
                        if flags & 0x8 != 0 {
                            default_dur = be_u32(p, o).unwrap_or(0);
                            o += 4;
                        }
                        if flags & 0x10 != 0 {
                            default_size = be_u32(p, o).unwrap_or(0);
                            o += 4;
                        }
                        let _ = o;
                    }
                    b"tfdt" => {
                        let ver = *p.first().unwrap_or(&0);
                        if ver == 1 {
                            base_decode_time = be_u64(p, 4);
                        } else {
                            base_decode_time = be_u32(p, 4).map(|v| v as u64);
                        }
                    }
                    b"trun" => truns.push(p),
                    _ => {}
                }
            }
            if track_id != self.track_id {
                continue;
            }

            let base = base_data_offset.unwrap_or(moof_start);
            let mut decode_time = base_decode_time.unwrap_or(self.last_decode_end);
            let mut cursor: Option<u64> = None;
            let mut mdat_payload_start: Option<u64> = None;

            for p in truns {
                let vf = be_u32(p, 0).ok_or_else(|| anyhow!("short trun"))?;
                let version = (vf >> 24) as u8;
                let flags = vf & 0xff_ffff;
                let count = be_u32(p, 4).ok_or_else(|| anyhow!("short trun"))? as usize;
                let mut o = 8usize;

                let data_offset = if flags & 0x1 != 0 {
                    let v = be_i32(p, o).ok_or_else(|| anyhow!("short trun"))?;
                    o += 4;
                    Some(v)
                } else {
                    None
                };
                if flags & 0x4 != 0 {
                    o += 4;
                }

                let first_data = if let Some(d) = data_offset {
                    ((base as i64) + d as i64).max(0) as u64
                } else if let Some(c) = cursor {
                    c
                } else {
                    if mdat_payload_start.is_none() {
                        mdat_payload_start = match read_box_at(
                            &mut self.stream,
                            moof_end,
                            self.file_len,
                        ) {
                            Ok(Some(h)) if &h.typ == b"mdat" => Some(h.offset + h.header_len),
                            _ => Some(moof_end),
                        };
                    }
                    mdat_payload_start.unwrap_or(moof_end)
                };
                let mut cur = first_data;

                for _ in 0..count {
                    let dur = if flags & 0x100 != 0 {
                        let v = be_u32(p, o).ok_or_else(|| anyhow!("short trun"))?;
                        o += 4;
                        v
                    } else if default_dur != 0 {
                        default_dur
                    } else {
                        self.trex_dur
                    };
                    let size = if flags & 0x200 != 0 {
                        let v = be_u32(p, o).ok_or_else(|| anyhow!("short trun"))?;
                        o += 4;
                        v
                    } else if default_size != 0 {
                        default_size
                    } else {
                        self.trex_size
                    };
                    if flags & 0x400 != 0 {
                        o += 4;
                    }
                    let cto = if flags & 0x800 != 0 {
                        let v = be_u32(p, o).ok_or_else(|| anyhow!("short trun"))?;
                        o += 4;
                        if version == 1 {
                            v as i32 as i64
                        } else {
                            v as i64
                        }
                    } else {
                        0
                    };
                    if dur != 0 && self.nominal_duration_ticks == 0 {
                        self.nominal_duration_ticks = dur;
                    }
                    if size == 0 {
                        bail!("MP4 fragment sample has zero size");
                    }
                    let pts_ticks = decode_time as i64 + cto;
                    let pts_ns = if pts_ticks <= 0 {
                        0
                    } else {
                        ((pts_ticks as u128) * 1_000_000_000
                            / self.timescale.max(1) as u128)
                            .min(u64::MAX as u128) as u64
                    };
                    self.samples.push_back(FragSample { offset: cur, size, pts_ns });
                    cur += size as u64;
                    decode_time = decode_time.saturating_add(dur as u64);
                }
                cursor = Some(cur);
                self.last_decode_end = decode_time;
            }
        }
        Ok(())
    }

    fn next_packet(&mut self) -> Result<Option<Packet>> {
        loop {
            if let Some(sample) = self.samples.pop_front() {
                self.stream.seek(SeekFrom::Start(sample.offset))?;
                let mut raw = vec![0u8; sample.size as usize];
                self.stream
                    .read_exact(&mut raw)
                    .with_context(|| format!("read MP4 sample at {}", sample.offset))?;
                let mut data = Vec::with_capacity(raw.len() + 16);
                avcc_to_annexb(&raw, self.length_size, &mut data);
                if data.is_empty() {
                    continue;
                }
                return Ok(Some(Packet { data, pts_ns: sample.pts_ns }));
            }
            if !self.fill_fragment()? {
                return Ok(None);
            }
        }
    }

    fn rewind(&mut self) {
        self.samples.clear();
        self.scan_pos = self.first_scan_pos;
        self.last_decode_end = 0;
        self.eof = false;
    }
}

/// Detect and open a fragmented MP4 (DASH style). Returns `Ok(None)` for
/// progressive MP4 so the caller falls back to the `mp4` crate path.
fn try_open_fragmented(input: &MediaInput) -> Result<Option<(StreamInfo, FragmentedDemux)>> {
    let mut stream = input.reader()?;
    let len = input.len()?;
    let mut pos = 0u64;
    let (mi, first_scan_pos) = loop {
        let Some(h) = read_box_at(&mut stream, pos, len)? else {
            return Ok(None);
        };
        if &h.typ == b"mdat" {
            return Ok(None);
        }
        if &h.typ == b"moov" {
            if h.size > 64 * 1024 * 1024 {
                bail!("unreasonably large moov box");
            }
            let mut payload = vec![0u8; (h.size - h.header_len) as usize];
            stream.seek(SeekFrom::Start(h.offset + h.header_len))?;
            stream.read_exact(&mut payload)?;
            let info = parse_moov(&payload)
                .ok_or_else(|| anyhow!("no H.264 (avc1) video track in MP4 moov"))?;
            break (info, h.offset + h.size);
        }
        pos = h.offset + h.size;
    };
    if !mi.fragmented {
        return Ok(None);
    }

    let mut demux = FragmentedDemux {
        stream,
        file_len: len,
        scan_pos: first_scan_pos,
        first_scan_pos,
        track_id: mi.track.track_id,
        timescale: mi.track.timescale,
        length_size: mi.track.length_size,
        trex_dur: mi.trex_dur,
        trex_size: mi.trex_size,
        nominal_duration_ticks: 0,
        samples: VecDeque::new(),
        last_decode_end: 0,
        eof: false,
    };
    // Prime the first fragment so frame duration and decodability are known
    // before playback starts (only reads sidx + one moof header).
    let has_samples = demux.fill_fragment()?;
    if !has_samples {
        bail!("fragmented MP4 has no video fragments");
    }
    let frame_ticks = if demux.nominal_duration_ticks > 0 {
        demux.nominal_duration_ticks
    } else {
        (demux.timescale / 25).max(1)
    };
    let frame_duration_ns =
        ((frame_ticks as u128) * 1_000_000_000 / demux.timescale as u128).max(1) as u64;
    let duration_ns = ((mi.track.duration_ticks as u128) * 1_000_000_000
        / mi.track.timescale as u128)
        .min(u64::MAX as u128) as u64;
    log::info!(
        "demux fragmented MP4: H.264 {}x{}, ~{:.2} fps, {:.2}s",
        mi.track.width,
        mi.track.height,
        1e9 / frame_duration_ns as f64,
        duration_ns as f64 / 1e9,
    );
    let info = StreamInfo {
        width: mi.track.width,
        height: mi.track.height,
        params: mi.track.params,
        frame_duration_ns,
        duration_ns,
        packet_count: 0,
    };
    Ok(Some((info, demux)))
}

/// Lazy H.264 packet source (MP4 or MKV), looping by rewinding at EOF.
pub struct Demuxer {
    inner: DemuxerInner,
}

enum Mp4Source {
    Progressive(Mp4Demux),
    Fragmented(FragmentedDemux),
}

enum DemuxerInner {
    Mp4(Mp4Source),
    Mkv(MkvDemux),
}

impl Demuxer {
    pub fn open(input: &MediaInput) -> Result<(StreamInfo, Demuxer)> {
        // Try MP4 first for URLs and for local files whose extension suggests it
        // (or unknown); then fall back to MKV for local files.
        let ext = local_ext(input);
        let prefer_mkv = matches!(ext.as_deref(), Some("mkv" | "webm"));
        if !prefer_mkv {
            let mp4_result = match try_open_fragmented(input) {
                Ok(Some((info, frag))) => Ok((info, Mp4Source::Fragmented(frag))),
                Ok(None) => Mp4Demux::open(input)
                    .map(|(info, p)| (info, Mp4Source::Progressive(p))),
                Err(e) => Err(e),
            };
            match mp4_result {
                Ok((info, d)) => return Ok((info, Demuxer { inner: DemuxerInner::Mp4(d) })),
                Err(e) => {
                    if input_is_http(input) || matches!(ext.as_deref(), Some("mp4" | "mov" | "m4v" | "m4s")) {
                        return Err(e);
                    }
                    log::debug!("mp4 demux failed ({e:#}); trying matroska");
                }
            }
        }
        match MkvDemux::open(input) {
            Ok((info, d)) => Ok((info, Demuxer { inner: DemuxerInner::Mkv(d) })),
            Err(e) if prefer_mkv => Err(e),
            Err(e) => Err(e),
        }
    }

    pub fn next_packet(&mut self) -> Result<Option<Packet>> {
        match &mut self.inner {
            DemuxerInner::Mp4(Mp4Source::Progressive(d)) => d.next_packet(),
            DemuxerInner::Mp4(Mp4Source::Fragmented(d)) => d.next_packet(),
            DemuxerInner::Mkv(d) => d.next_packet(),
        }
    }

    pub fn rewind(&mut self) -> Result<()> {
        match &mut self.inner {
            DemuxerInner::Mp4(Mp4Source::Progressive(d)) => {
                d.rewind();
                Ok(())
            }
            DemuxerInner::Mp4(Mp4Source::Fragmented(d)) => {
                d.rewind();
                Ok(())
            }
            DemuxerInner::Mkv(d) => d.rewind(),
        }
    }
}

fn local_ext(input: &MediaInput) -> Option<String> {
    match input {
        MediaInput::Local(p) => p
            .extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase()),
        MediaInput::Http(_) => None,
    }
}

fn input_is_http(input: &MediaInput) -> bool {
    matches!(input, MediaInput::Http(_))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn avcc_to_annexb_basic() {
        // Two NAL units: len=3 "abc", len=2 "de"
        let sample = [0u8, 0, 0, 3, b'a', b'b', b'c', 0, 0, 0, 2, b'd', b'e'];
        let mut out = Vec::new();
        avcc_to_annexb(&sample, 4, &mut out);
        let expected = [
            &START_CODE[..], b"abc", &START_CODE[..], b"de",
        ]
        .concat();
        assert_eq!(out, expected);
    }

    #[test]
    fn avcc_parse_minimal() {
        // configurationVersion, profile, compat, level, lenSize-1=3 (4 bytes),
        // numSPS=1, sps len=2 [0x67, 0x42], numPPS=1, pps len=1 [0x68]
        let avcc = [1u8, 0x42, 0, 0x1e, 0xff, 0xe1, 0, 2, 0x67, 0x42, 1, 0, 1, 0x68];
        let (ls, sps, pps) = parse_avcc(&avcc).unwrap();
        assert_eq!(ls, 4);
        assert_eq!(sps, vec![vec![0x67, 0x42]]);
        assert_eq!(pps, vec![vec![0x68]]);
    }
}
