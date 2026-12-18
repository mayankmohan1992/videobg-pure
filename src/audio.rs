//! Optional AAC audio playback: pure-Rust Symphonia decode (MP4/M4A + AAC-LC)
//! output through ALSA (PipeWire's ALSA plugin by default).
//!
//! The audio thread is completely idle while muted (the default) and opens
//! neither the network stream nor the audio device until unmuted. Playback
//! position is re-anchored to the shared video clock on unmute / pause-resume /
//! loop and drift-checked while playing.

use std::sync::Arc;
use std::time::{Duration, Instant};

use alsa::pcm::{Access, Format, HwParams, PCM};
use alsa::{Direction, ValueOr};
use anyhow::{anyhow, bail, Context, Result};
use symphonia::core::codecs::audio::{AudioDecoder, AudioDecoderOptions};
use symphonia::core::codecs::CodecParameters;
use symphonia::core::errors::Error as SymError;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo, TrackType};
use symphonia::core::io::{MediaSourceStream, MediaSourceStreamOptions};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::units::Time;

use crate::control::Shared;
use crate::net::{Headers, MediaInput};

const DRIFT_LIMIT_SECS: f64 = 0.15;
/// Write each decoded buffer this far ahead of its media time so ALSA has
/// ~80 ms of headroom; the rest of the wait is explicit wall-clock sleep, so a
/// non-blocking/null ALSA device can never make the decode loop spin.
const AUDIO_LEAD_SECS: f64 = 0.08;

pub fn spawn_audio(url: String, headers: Headers, shared: Arc<Shared>, generation: u64, epoch: u64) {
    let _ = std::thread::Builder::new()
        .name("audio".into())
        .spawn(move || {
            if let Err(e) = audio_thread(url, headers, shared, generation, epoch) {
                log::warn!("audio thread stopped: {e:#}");
            }
        });
}

fn audio_thread(
    url: String,
    headers: Headers,
    shared: Arc<Shared>,
    generation: u64,
    epoch: u64,
) -> Result<()> {
    let mut source: Option<AudioSource> = None;
    let mut pcm: Option<PcmOut> = None;
    let mut active = false;
    let mut last_drift_check = Instant::now();
    let mut open_attempts = 0u32;
    let mut error_streak = 0u32;
    // Playback pacing anchored to the shared pause-aware clock.
    let mut anchor_clock_ns: u64 = 0;
    let mut play_start_secs: f64 = 0.0;
    let mut dbg_bufs: u64 = 0;
    let mut dbg_last = Instant::now();
    let mut dbg_decode_ns: u128 = 0;
    let mut dbg_write_ns: u128 = 0;

    loop {
        if shared.shutdown_requested() || shared.generation() != generation || shared.audio_epoch() != epoch {
            break;
        }

        if shared.is_muted() {
            // Muted: release network cache + ALSA client entirely.
            if source.is_some() || pcm.is_some() {
                if let Some(p) = pcm.as_mut() {
                    p.pause();
                }
                source = None;
                pcm = None;
            }
            active = false;
            if !shared.wait_timeout(Duration::from_millis(100)) {
                break;
            }
            continue;
        }

        if shared.is_paused() || !shared.loaded() {
            if let Some(p) = pcm.as_mut() {
                p.pause();
            }
            active = false;
            if !shared.wait_timeout(Duration::from_millis(30)) {
                break;
            }
            continue;
        }

        // Active (unmuted, unpaused, loaded).
        if source.is_none() {
            match AudioSource::open(&url, &headers) {
                Ok(s) => {
                    log::info!(
                        "audio: opened AAC {} Hz, {} ch, {:.1}s",
                        s.sample_rate,
                        s.channels,
                        s.duration_secs
                    );
                    source = Some(s);
                    open_attempts = 0;
                }
                Err(e) => {
                    open_attempts += 1;
                    if open_attempts >= 3 {
                        log::info!("audio: no playable audio stream ({e:#}); disabling audio for this load");
                        break;
                    }
                    log::warn!("audio open failed ({open_attempts}/3): {e:#}");
                    if !shared.wait_timeout(Duration::from_millis(800)) {
                        break;
                    }
                    continue;
                }
            }
        }

        if !active {
            let a = source.as_mut().unwrap();
            let target = shared.time_pos_secs();
            if target >= 0.0 {
                let t = a.clamp_target(target, shared.duration_secs());
                if let Err(e) = a.seek_to(t) {
                    log::debug!("audio seek to {t:.3}s failed: {e:#}; restarting");
                    a.restart()?;
                }
            }
            if pcm.is_none() {
                match PcmOut::open(a.sample_rate, a.channels) {
                    Ok(p) => pcm = Some(p),
                    Err(e) => {
                        log::warn!("audio output open failed: {e:#}");
                        if !shared.wait_timeout(Duration::from_secs(1)) {
                            break;
                        }
                        continue;
                    }
                }
            }
            if let Some(p) = pcm.as_mut() {
                p.resume();
            }
            anchor_clock_ns = shared.clock_ns();
            play_start_secs = 0.0;
            active = true;
            last_drift_check = Instant::now();
            dbg_last = Instant::now();
            dbg_bufs = 0;
            dbg_decode_ns = 0;
            dbg_write_ns = 0;
        }

        // Re-check control state right before decoding/writing.
        if shared.is_paused() || shared.is_muted() || shared.generation() != generation || shared.audio_epoch() != epoch {
            active = false;
            continue;
        }

        // Wall-clock pacing: wait until this buffer should be handed to ALSA.
        // Sleeping in short slices (and waking on control notifications) keeps
        // CPU near zero and still reacts promptly to pause/mute/loadfile.
        let due_offset = (play_start_secs - AUDIO_LEAD_SECS).max(0.0);
        let due_ns = anchor_clock_ns.saturating_add((due_offset * 1e9) as u64);
        if shared.clock_ns() < due_ns {
            let mut aborted = false;
            while shared.clock_ns() < due_ns {
                if shared.is_paused()
                    || shared.is_muted()
                    || shared.generation() != generation
                    || shared.audio_epoch() != epoch
                    || shared.shutdown_requested()
                {
                    aborted = true;
                    break;
                }
                let remaining = due_ns.saturating_sub(shared.clock_ns());
                let chunk = Duration::from_nanos(remaining).min(Duration::from_millis(15));
                if !shared.wait_timeout(chunk) {
                    aborted = true;
                    break;
                }
            }
            if aborted {
                active = false;
                continue;
            }
        }

        let a = source.as_mut().unwrap();
        let t_dec = Instant::now();
        let next_buf = a.next_buffer();
        dbg_decode_ns += t_dec.elapsed().as_nanos();
        match next_buf {
            Ok(Some(buf)) => {
                error_streak = 0;
                // Periodic clock-drift check against video time-pos.
                if last_drift_check.elapsed() >= Duration::from_millis(750) {
                    last_drift_check = Instant::now();
                    let vid = shared.time_pos_secs();
                    let vdur = shared.duration_secs();
                    if vid >= 0.0 && vdur > 0.5 && vid > 0.5 && vid < vdur - 0.5 {
                        let mut d = (a.pos_secs - vid) % vdur;
                        if d > vdur / 2.0 {
                            d -= vdur;
                        } else if d < -vdur / 2.0 {
                            d += vdur;
                        }
                        if d.abs() > DRIFT_LIMIT_SECS {
                            log::debug!(
                                "audio drift {:.0} ms > {:.0} ms; resyncing to {:.3}s",
                                d * 1000.0,
                                DRIFT_LIMIT_SECS * 1000.0,
                                vid
                            );
                            let t = a.clamp_target(vid, vdur);
                            if a.seek_to(t).is_ok() {
                                anchor_clock_ns = shared.clock_ns();
                                play_start_secs = 0.0;
                                continue;
                            }
                            let _ = a.restart();
                            anchor_clock_ns = shared.clock_ns();
                            play_start_secs = 0.0;
                            continue;
                        }
                    }
                }

                if let Some(p) = pcm.as_mut() {
                    let t_wr = Instant::now();
                    let wr_res = p.write(&buf.samples);
                    dbg_write_ns += t_wr.elapsed().as_nanos();
                    if let Err(e) = wr_res {
                        log::warn!("audio write failed: {e:#}; reopening PCM");
                        pcm = None;
                        active = false;
                        if !shared.wait_timeout(Duration::from_millis(200)) {
                            break;
                        }
                        continue;
                    }
                }
                dbg_bufs += 1;
                if dbg_last.elapsed() >= Duration::from_secs(1) {
                    log::debug!(
                        "audio: {dbg_bufs} bufs/s, pos={:.2}s play_start={:.2}s clock={:.2}s decode={:.1}ms write={:.1}ms",
                        a.pos_secs,
                        play_start_secs,
                        shared.clock_ns() as f64 / 1e9,
                        dbg_decode_ns as f64 / 1e6,
                        dbg_write_ns as f64 / 1e6,
                    );
                    dbg_last = Instant::now();
                    dbg_bufs = 0;
                    dbg_decode_ns = 0;
                    dbg_write_ns = 0;
                }
                let chunk_secs = buf.samples.len() as f64
                    / (buf.sample_rate as f64 * buf.channels.max(1) as f64).max(1.0);
                a.pos_secs += chunk_secs;
                play_start_secs += chunk_secs;
            }
            Ok(None) => {
                error_streak = 0;
                // Audio track ended: loop back to the position matching the
                // current video time-pos (keeps separate audio/video lengths in
                // sync across loops).
                let vid = shared.time_pos_secs().max(0.0);
                let aud_dur = a.duration_secs.max(0.5);
                let target = (vid % aud_dur).clamp(0.0, (aud_dur - 0.05).max(0.0));
                if let Err(e) = a.seek_to(target) {
                    log::debug!("audio loop seek failed: {e:#}; restarting from 0");
                    if let Err(e2) = a.restart() {
                        log::warn!("audio restart failed: {e2:#}; disabling audio");
                        break;
                    }
                }
                anchor_clock_ns = shared.clock_ns();
                play_start_secs = 0.0;
            }
            Err(e) => {
                error_streak += 1;
                log::debug!("audio decode read error ({error_streak}): {e:#}");
                if error_streak >= 5 {
                    log::warn!("audio: repeated decode errors; disabling audio for this load");
                    break;
                }
                if let Err(e2) = a.restart() {
                    log::warn!("audio restart failed: {e2:#}; disabling audio");
                    break;
                }
                anchor_clock_ns = shared.clock_ns();
                play_start_secs = 0.0;
                if !shared.wait_timeout(Duration::from_millis(150)) {
                    break;
                }
            }
        }
    }
    if let Some(p) = pcm.as_mut() {
        p.pause();
    }
    Ok(())
}

struct DecodedAudio {
    samples: Vec<i16>,
    sample_rate: u32,
    channels: usize,
}

struct AudioSource {
    reader: Box<dyn FormatReader>,
    decoder: Box<dyn AudioDecoder>,
    track_id: u32,
    sample_rate: u32,
    channels: usize,
    duration_secs: f64,
    /// Maintained play position (seconds) for drift checks.
    pos_secs: f64,
}

impl AudioSource {
    fn open(input: &str, headers: &Headers) -> Result<AudioSource> {
        let media = MediaInput::open(input, headers)?;
        let len = media.len()?;
        let stream = media.reader()?;
        let mss = MediaSourceStream::new(Box::new(stream), MediaSourceStreamOptions::default());

        let mut hint = Hint::new();
        if input.contains(".m4a") || input.contains(".mp4") {
            hint.with_extension("mp4");
        } else if input.contains(".webm") {
            hint.with_extension("mkv");
        }
        let reader = symphonia::default::get_probe()
            .probe(
                &hint,
                mss,
                FormatOptions::default().prebuild_seek_index(false),
                MetadataOptions::default(),
            )
            .with_context(|| format!("probe audio container ({} bytes)", len))?;

        let track = reader
            .default_track(TrackType::Audio)
            .or_else(|| reader.first_track_known_codec(TrackType::Audio))
            .ok_or_else(|| anyhow!("no audio track in stream"))?;
        let track_id = track.id;
        let codec_params = track
            .codec_params
            .clone()
            .ok_or_else(|| anyhow!("audio track has no codec parameters"))?;
        let params = match codec_params {
            CodecParameters::Audio(p) => p,
            _ => bail!("track is not audio"),
        };
        let sample_rate = params.sample_rate.unwrap_or(48_000);
        let channels = params.channels.as_ref().map(|c| c.count()).unwrap_or(2).max(1);
        let duration_secs = match (track.time_base, track.duration) {
            (Some(tb), Some(d)) => tb.calc_duration(d).map(|t| t.as_secs_f64()).unwrap_or(0.0),
            _ => 0.0,
        };
        let decoder = symphonia::default::get_codecs()
            .make_audio_decoder(&params, &AudioDecoderOptions::default())
            .context("create AAC decoder")?;

        Ok(AudioSource {
            reader,
            decoder,
            track_id,
            sample_rate,
            channels,
            duration_secs,
            pos_secs: 0.0,
        })
    }

    fn clamp_target(&self, target: f64, video_duration_secs: f64) -> f64 {
        let dur = if self.duration_secs > 0.1 { self.duration_secs } else { video_duration_secs };
        if dur > 0.1 {
            let t = target.rem_euclid(dur);
            t.min((dur - 0.05).max(0.0))
        } else {
            target.max(0.0)
        }
    }

    fn seek_to(&mut self, secs: f64) -> Result<()> {
        let time = Time::try_from_secs_f64(secs.max(0.0)).unwrap_or(Time::ZERO);
        self.reader.seek(
            SeekMode::Accurate,
            SeekTo::Time { time, track_id: Some(self.track_id) },
        )?;
        self.decoder.reset();
        self.pos_secs = secs.max(0.0);
        Ok(())
    }

    fn restart(&mut self) -> Result<()> {
        self.seek_to(0.0)
    }

    fn next_buffer(&mut self) -> Result<Option<DecodedAudio>> {
        loop {
            match self.reader.next_packet() {
                Ok(Some(packet)) => {
                    if packet.track_id != self.track_id {
                        continue;
                    }
                    let decoded = match self.decoder.decode(&packet) {
                        Ok(d) => d,
                        Err(SymError::DecodeError(e)) => {
                            log::trace!("skip undecodable audio packet: {e}");
                            continue;
                        }
                        Err(e) => return Err(e.into()),
                    };
                    let frames = decoded.frames();
                    if frames == 0 {
                        continue;
                    }
                    let spec = decoded.spec();
                    let rate = spec.rate().max(1);
                    let channels = spec.channels().count().max(1);
                    let mut samples = vec![0i16; frames * channels];
                    decoded.copy_to_slice_interleaved::<i16, _>(&mut samples[..]);
                    // Update decoder-reported stream format if it changed.
                    self.sample_rate = rate;
                    self.channels = channels;
                    return Ok(Some(DecodedAudio {
                        samples,
                        sample_rate: rate,
                        channels,
                    }));
                }
                Ok(None) => return Ok(None),
                Err(SymError::IoError(ref e))
                    if e.kind() == std::io::ErrorKind::UnexpectedEof =>
                {
                    return Ok(None)
                }
                Err(SymError::ResetRequired) => {
                    self.decoder.reset();
                    continue;
                }
                Err(e) => {
                    let text = e.to_string();
                    // Symphonia's IsoMp4Reader reports a seek-past-EOF / exhausted
                    // atom iterator as this decode error rather than Ok(None).
                    if text.contains("no atom pending read")
                        || text.contains("end of stream")
                        || text.contains("unexpected end of atom")
                    {
                        return Ok(None);
                    }
                    return Err(e.into());
                }
            }
        }
    }
}

struct PcmOut {
    pcm: PCM,
    started: bool,
    channels: usize,
}

impl PcmOut {
    fn open(sample_rate: u32, channels: usize) -> Result<PcmOut> {
        let pcm = PCM::new("default", Direction::Playback, false).context("open ALSA default PCM")?;
        let channels = channels.clamp(1, 8);
        {
            let hwp = HwParams::any(&pcm).context("ALSA hw_params alloc")?;
            hwp.set_channels(channels as u32)?;
            hwp.set_rate(sample_rate, ValueOr::Nearest)?;
            hwp.set_format(Format::s16())?;
            hwp.set_access(Access::RWInterleaved)?;
            let _ = hwp.set_period_size_near(1024, ValueOr::Nearest);
            let _ = hwp.set_buffer_size_near(4096);
            pcm.hw_params(&hwp)?;
        }
        Ok(PcmOut { pcm, started: false, channels })
    }

    fn pause(&mut self) {
        if self.started {
            let _ = self.pcm.drop();
            self.started = false;
        }
    }

    fn resume(&mut self) {
        if !self.started {
            let _ = self.pcm.prepare();
        }
    }

    fn write(&mut self, samples: &[i16]) -> Result<()> {
        let ch = self.channels.max(1);
        let total_frames = samples.len() / ch;
        if total_frames == 0 {
            return Ok(());
        }
        {
            let io = self.pcm.io_i16().context("ALSA i16 IO")?;
            let mut frame = 0usize;
            while frame < total_frames {
                let slice = &samples[frame * ch..];
                // NOTE: alsa's writei returns *frames*, not interleaved samples.
                match io.writei(slice) {
                    Ok(n) if n > 0 => frame += n.min(total_frames - frame),
                    Ok(_) => {
                        // Would block / device not ready: don't busy-spin.
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(e) => {
                        let errno = e.errno();
                        if errno == libc_epipe() || errno == libc_estrpipel() {
                            let _ = self.pcm.try_recover(e, true);
                            let _ = self.pcm.prepare();
                            self.started = false;
                            std::thread::sleep(Duration::from_millis(5));
                        } else {
                            return Err(anyhow!("ALSA write: {e}"));
                        }
                    }
                }
            }
        }
        if !self.started {
            if let Err(e) = self.pcm.start() {
                log::debug!("ALSA start: {e}");
            }
            self.started = true;
        }
        Ok(())
    }
}

/// Avoids a direct libc dependency just for two errno constants.
fn libc_epipe() -> i32 {
    32
}
fn libc_estrpipel() -> i32 {
    86
}
