//! Container demuxing → H.264 Annex-B access units.
//!
//! nvpaper decodes H.264 only (the limit of pure-Rust Vulkan-Video). MP4/MOV is
//! the primary path; MKV is best-effort. Samples are stored as AVCC
//! (length-prefixed) inside the container and converted to Annex-B
//! (start-code-delimited) here, with SPS/PPS re-emitted ahead of every keyframe
//! so the stream can be looped (or seeked) from any keyframe.

use std::path::Path;

use anyhow::{bail, Context, Result};

const START_CODE: [u8; 4] = [0, 0, 0, 1];

/// One H.264 access unit, ready to feed the decoder.
pub struct Packet {
    pub data: Vec<u8>,
    pub pts_ns: u64,
}

/// A fully-demuxed H.264 elementary stream held in memory (compressed; cheap for
/// the short loops wallpapers use) so we can replay it forever without re-reading.
pub struct H264Stream {
    pub width: u32,
    pub height: u32,
    /// SPS/PPS as an Annex-B blob, fed to the decoder exactly ONCE at startup.
    /// Re-feeding identical parameter sets forces the Vulkan-Video decoder to
    /// rebuild its session parameters (expensive) — so packets below do NOT
    /// carry them, and looping never re-sends them.
    pub params: Vec<u8>,
    pub packets: Vec<Packet>,
    /// Nominal frame duration in ns, used to pace playback.
    pub frame_duration_ns: u64,
}

pub fn demux(path: &Path) -> Result<H264Stream> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "mp4" | "mov" | "m4v" | "m4s" => demux_mp4(path),
        "mkv" | "webm" => demux_mkv(path),
        // Unknown extension: try MP4, then MKV.
        _ => demux_mp4(path).or_else(|e| {
            log::debug!("mp4 demux failed ({e:#}); trying matroska");
            demux_mkv(path)
        }),
    }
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

// ---------------------------------------------------------------------------
// MP4 / MOV
// ---------------------------------------------------------------------------

fn demux_mp4(path: &Path) -> Result<H264Stream> {
    let file = std::fs::File::open(path).with_context(|| format!("open {}", path.display()))?;
    let size = file.metadata()?.len();
    let mut mp4 = mp4::Mp4Reader::read_header(std::io::BufReader::new(file), size)
        .context("parse MP4 container")?;

    let track_id = mp4
        .tracks()
        .iter()
        .find(|(_, t)| matches!(t.media_type(), Ok(mp4::MediaType::H264)))
        .map(|(id, _)| *id);
    let track_id = match track_id {
        Some(id) => id,
        None => {
            // Give a clear, codec-specific error if it's a video we can't decode.
            let other = mp4
                .tracks()
                .values()
                .filter_map(|t| t.media_type().ok())
                .map(|m| m.to_string())
                .collect::<Vec<_>>()
                .join(", ");
            bail!("no H.264 video track in MP4 (found: [{other}]). nvpaper decodes H.264 only.");
        }
    };

    let (length_size, params, width, height, timescale, count) = {
        let track = mp4.tracks().get(&track_id).unwrap();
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
        (
            length_size,
            build_params(&spss, &ppss),
            track.width() as u32,
            track.height() as u32,
            track.timescale(),
            track.sample_count(),
        )
    };

    let mut packets = Vec::with_capacity(count as usize);
    let mut total_dur: u64 = 0;
    for sid in 1..=count {
        let Some(sample) = mp4.read_sample(track_id, sid)? else { continue };
        let mut data = Vec::with_capacity(sample.bytes.len());
        avcc_to_annexb(&sample.bytes, length_size, &mut data);
        if data.is_empty() {
            continue;
        }
        let pts_ns = (sample.start_time as u128 * 1_000_000_000 / timescale.max(1) as u128) as u64;
        total_dur += sample.duration as u64;
        packets.push(Packet { data, pts_ns });
    }
    if packets.is_empty() {
        bail!("MP4 H.264 track has no decodable samples");
    }

    let frame_duration_ns = if !packets.is_empty() && total_dur > 0 {
        (total_dur as u128 * 1_000_000_000 / (timescale.max(1) as u128 * packets.len() as u128)) as u64
    } else {
        1_000_000_000 / 30
    };

    log::info!(
        "demux MP4: H.264 {width}x{height}, {} packets, ~{:.2} fps",
        packets.len(),
        1_000_000_000.0 / frame_duration_ns.max(1) as f64,
    );
    Ok(H264Stream { width, height, params, packets, frame_duration_ns })
}

// ---------------------------------------------------------------------------
// MKV / WebM (best-effort; H.264-in-MKV is uncommon but supported)
// ---------------------------------------------------------------------------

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

fn demux_mkv(path: &Path) -> Result<H264Stream> {
    use matroska_demuxer::{Frame, MatroskaFile, TrackType};

    let file = std::fs::File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut mkv = MatroskaFile::open(std::io::BufReader::new(file)).context("parse MKV container")?;

    let mut sel: Option<(u64, usize, usize, Vec<u8>)> = None; // (track, w, h, codec_private)
    for tr in mkv.tracks() {
        if tr.track_type() == TrackType::Video && tr.codec_id() == "V_MPEG4/ISO/AVC" {
            let cp = tr
                .codec_private()
                .context("MKV H.264 track missing CodecPrivate (avcC)")?
                .to_vec();
            let (w, h) = tr
                .video()
                .map(|v| (v.pixel_width().get() as usize, v.pixel_height().get() as usize))
                .unwrap_or((0, 0));
            sel = Some((tr.track_number().get(), w, h, cp));
            break;
        }
    }
    let (track_num, width, height, codec_private) = sel.context(
        "no H.264 (V_MPEG4/ISO/AVC) video track in MKV. nvpaper decodes H.264 only.",
    )?;
    let (length_size, spss, ppss) = parse_avcc(&codec_private)?;
    let params = build_params(&spss, &ppss);

    // Matroska timestamps are in `timestamp_scale` ns units.
    let ts_scale = mkv.info().timestamp_scale().get();

    let mut packets = Vec::new();
    let mut frame = Frame::default();
    while mkv.next_frame(&mut frame)? {
        if frame.track != track_num {
            continue;
        }
        let mut data = Vec::with_capacity(frame.data.len());
        avcc_to_annexb(&frame.data, length_size, &mut data);
        if data.is_empty() {
            continue;
        }
        let pts_ns = frame.timestamp.saturating_mul(ts_scale);
        packets.push(Packet { data, pts_ns });
    }
    if packets.is_empty() {
        bail!("MKV H.264 track has no decodable frames");
    }

    // Estimate fps from PTS spacing.
    let frame_duration_ns = estimate_fps_ns(&packets);
    log::info!(
        "demux MKV: H.264 {width}x{height}, {} packets, ~{:.2} fps",
        packets.len(),
        1_000_000_000.0 / frame_duration_ns.max(1) as f64,
    );
    Ok(H264Stream {
        width: width as u32,
        height: height as u32,
        params,
        packets,
        frame_duration_ns,
    })
}

fn estimate_fps_ns(packets: &[Packet]) -> u64 {
    if packets.len() < 2 {
        return 1_000_000_000 / 30;
    }
    let span = packets.last().unwrap().pts_ns.saturating_sub(packets[0].pts_ns);
    if span == 0 {
        return 1_000_000_000 / 30;
    }
    (span as u128 / (packets.len() as u128 - 1)) as u64
}
