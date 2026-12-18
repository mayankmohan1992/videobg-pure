//! The single-threaded event loop: interleaves Wayland dispatch with paced
//! decode/present, shared-clock pause, hot `loadfile` switches and audio
//! control. A `poll(2)` on the Wayland fd with a bounded timeout (≤100 ms) also
//! wakes promptly for IPC changes (pause/loadfile) without extra fds.

use std::os::fd::AsFd;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use rustix::event::{poll, PollFd, PollFlags, Timespec};

use crate::audio;
use crate::control::Shared;
use crate::decode::video::{GpuPref, VideoFrame, VideoSource};
use crate::frame::DmabufImage;
use crate::ipc;
use crate::net::{Headers, MediaInput};
use crate::wayland::Wayland;

pub struct PlayerConfig {
    pub decode: GpuPref,
    pub render: GpuPref,
    pub compositor_node: Option<(u32, u32)>,
    pub nv12_modifiers: Vec<u64>,
    pub force_linear: bool,
    pub loop_video: bool,
    pub fps_override: Option<f64>,
    pub ipc_socket: Option<PathBuf>,
}

fn open_source(
    cfg: &PlayerConfig,
    input: &MediaInput,
    headers: &Headers,
    generation: u64,
) -> Result<VideoSource> {
    let mut source = VideoSource::open(
        input,
        headers,
        cfg.decode,
        cfg.render,
        cfg.compositor_node,
        cfg.nv12_modifiers.clone(),
        cfg.force_linear,
        cfg.loop_video,
        generation,
    )?;
    if let Some(fps) = cfg.fps_override {
        if fps > 0.0 {
            source.frame_period = Duration::from_secs_f64(1.0 / fps);
        }
    }
    Ok(source)
}

/// Open the initial video source. Called by `main` once the Wayland connection
/// (and thus the compositor render device + dmabuf modifiers) is known.
#[allow(clippy::too_many_arguments)]
pub fn open_initial(
    video: &str,
    headers: &Headers,
    cfg: &PlayerConfig,
    generation: u64,
) -> Result<VideoSource> {
    let input = MediaInput::open(video, headers)?;
    open_source(cfg, &input, headers, generation)
}

pub fn run(mut wl: Wayland, source: VideoSource, shared: Arc<Shared>, cfg: PlayerConfig) -> Result<()> {
    // Exit the loop cleanly on Ctrl-C / SIGTERM so Drop releases the GPU device
    // and the layer surfaces.
    let shutdown = Arc::new(AtomicBool::new(false));
    let _ = signal_hook::flag::register(signal_hook::consts::SIGINT, shutdown.clone());
    let _ = signal_hook::flag::register(signal_hook::consts::SIGTERM, shutdown.clone());

    if let Some(sock) = &cfg.ipc_socket {
        ipc::spawn(sock, shared.clone())?;
    }
    // A local video file may also carry an AAC track: attach it lazily (the
    // audio thread is idle until unmuted) so speaker control works for local
    // wallpapers too.
    if let Some(audio_src) = source.auto_audio.clone() {
        shared.request_audio(audio_src);
    }

    log::info!(
        "decoding on {} (drm {:?}) → render device drm {:?}; video {}x{}, ~{:.1} fps{}",
        source.gpu_name,
        source.gpu_node,
        source.render_node,
        source.width,
        source.height,
        1.0 / source.frame_period.as_secs_f64(),
        if source.gpu_node.is_some() && source.gpu_node == source.render_node {
            " [same-GPU]"
        } else {
            " [cross-GPU: LINEAR]"
        },
    );

    let mut current_gen = source.generation();
    let mut active_source: Option<VideoSource> = Some(source);
    // Sources replaced by `loadfile` stay alive until the compositor releases
    // every buffer they produced (the decoder's pool backs those frames).
    let mut retired: Vec<(u64, VideoSource)> = Vec::new();
    let mut ended = false;
    let mut next_due_clock_ns: u64 = 0;

    let mut frames: u64 = 0;
    let mut last_report = Instant::now();
    let mut frames_at_report = 0u64;
    let mut decode_sum = Duration::ZERO;
    let mut present_sum = Duration::ZERO;
    let mut decode_max = Duration::ZERO;

    loop {
        if shutdown.load(Ordering::Relaxed) || shared.shutdown_requested() {
            log::info!("shutting down");
            shared.request_shutdown();
            return Ok(());
        }

        // Push queued requests and handle events already buffered.
        wl.queue.flush().ok();
        wl.queue
            .dispatch_pending(&mut wl.app)
            .context("wayland dispatch")?;

        // Hot switch requested over IPC (`loadfile`).
        if let Some(url) = shared.take_pending_load() {
            if let Some(old) = active_source.take() {
                log::info!("loadfile: retiring source generation {current_gen}");
                retired.push((current_gen, old));
            }
            let generation = shared.generation();
            current_gen = generation;
            let headers = shared.headers();
            match MediaInput::open(&url, &headers)
                .and_then(|input| open_source(&cfg, &input, &headers, generation))
            {
                Ok(src) => {
                    shared.mark_loaded(src.duration_ns);
                    if let Some(audio_src) = src.auto_audio.clone() {
                        shared.request_audio(audio_src);
                    }
                    log::info!(
                        "decoding on {} (drm {:?}) → render device drm {:?}; {}x{}, ~{:.1} fps{}",
                        src.gpu_name,
                        src.gpu_node,
                        src.render_node,
                        src.width,
                        src.height,
                        1.0 / src.frame_period.as_secs_f64(),
                        if src.gpu_node.is_some() && src.gpu_node == src.render_node {
                            " [same-GPU]"
                        } else {
                            " [cross-GPU: LINEAR]"
                        },
                    );
                    active_source = Some(src);
                    ended = false;
                    next_due_clock_ns = 0;
                    frames_at_report = frames;
                    last_report = Instant::now();
                    decode_sum = Duration::ZERO;
                    decode_max = Duration::ZERO;
                    present_sum = Duration::ZERO;
                }
                Err(e) => {
                    shared.mark_load_failed(&format!("{e:#}"));
                    ended = true;
                }
            }
        }

        // Audio track attached over IPC (`audio-add`).
        if let Some((url, epoch)) = shared.take_pending_audio() {
            let headers = shared.headers();
            audio::spawn_audio(url, headers, shared.clone(), current_gen, epoch);
        }

        // Drop retired sources once their last frame has been released by the
        // compositor. (If none of their frames are attached yet, e.g. loadfile
        // arrived during startup, they are dropped immediately.)
        let mut i = 0;
        while i < retired.len() {
            let gid = retired[i].0;
            if !wl.app.has_inflight_generation(gid) {
                let (gid, _src) = retired.remove(i);
                log::debug!("retired source generation {gid} released");
            } else {
                i += 1;
            }
        }

        // Present the next frame when due according to the shared pause-aware clock.
        if !ended && shared.loaded() && !shared.is_paused() {
            if let Some(src) = active_source.as_mut() {
                let now_clock = shared.clock_ns();
                if now_clock >= next_due_clock_ns {
                    let t0 = Instant::now();
                    let next = src.next_frame();
                    let decode_dt = t0.elapsed();
                    match next {
                        Ok(Some(frame)) => {
                            if frames == 0 {
                                match &frame {
                                    VideoFrame::Dmabuf(f) => {
                                        let m = f.modifier();
                                        log::info!(
                                            "first frame {}x{} exported; modifier=0x{m:x} ({})",
                                            f.width(),
                                            f.height(),
                                            if m == 0 { "LINEAR" } else { "tiled" },
                                        );
                                    }
                                    VideoFrame::Cpu(f) => {
                                        log::info!(
                                            "first frame {}x{} presented via wl_shm (NV12→BGRA)",
                                            f.width,
                                            f.height,
                                        );
                                    }
                                }
                            }
                            let period_ns = (src.frame_period.as_nanos() as u64).max(1);
                            let p0 = Instant::now();
                            match frame {
                                VideoFrame::Dmabuf(f) => wl.app.present(Box::new(f)),
                                VideoFrame::Cpu(f) => wl.app.present_nv12(
                                    f.width,
                                    f.height,
                                    &f.nv12,
                                    f.generation,
                                ),
                            }
                            present_sum += p0.elapsed();
                            frames += 1;
                            decode_sum += decode_dt;
                            decode_max = decode_max.max(decode_dt);
                            next_due_clock_ns = next_due_clock_ns.saturating_add(period_ns);
                            let now2 = shared.clock_ns();
                            if next_due_clock_ns + period_ns < now2 {
                                // Fell behind (slow network/decode): resync
                                // instead of bursting to catch up.
                                next_due_clock_ns = now2;
                            }
                            let dt = last_report.elapsed();
                            if dt >= Duration::from_secs(2) {
                                let n = (frames - frames_at_report).max(1);
                                let fps = n as f64 / dt.as_secs_f64();
                                let avg_ms =
                                    decode_sum.as_secs_f64() * 1000.0 / n as f64;
                                let max_ms = decode_max.as_secs_f64() * 1000.0;
                                log::debug!(
                                    "presented {frames} frames | {fps:.1} fps | decode+export avg {avg_ms:.1} ms, max {max_ms:.1} ms | present avg {:.2} ms",
                                    present_sum.as_secs_f64() * 1000.0 / n as f64
                                );
                                last_report = Instant::now();
                                frames_at_report = frames;
                                decode_sum = Duration::ZERO;
                                decode_max = Duration::ZERO;
                                present_sum = Duration::ZERO;
                            }
                        }
                        Ok(None) => {
                            log::info!("video ended; holding last frame");
                            ended = true;
                        }
                        Err(e) => {
                            log::error!("decode error: {e:#}");
                            return Err(e);
                        }
                    }
                    wl.queue.flush().ok();
                }
            }
        }

        // Block until either a Wayland event arrives or the next frame/IPC
        // check is due.
        let Some(guard) = wl.queue.prepare_read() else {
            continue;
        };
        let now_clock = shared.clock_ns();
        let timeout = if ended || shared.is_paused() || !shared.loaded() {
            Duration::from_millis(100)
        } else if next_due_clock_ns > now_clock {
            Duration::from_nanos(next_due_clock_ns - now_clock)
                .min(Duration::from_millis(100))
                .max(Duration::from_millis(1))
        } else {
            Duration::from_millis(1)
        };
        let ts = Timespec {
            tv_sec: timeout.as_secs() as i64,
            tv_nsec: timeout.subsec_nanos() as i64,
        };
        let fd = wl.conn.as_fd();
        let mut fds = [PollFd::new(&fd, PollFlags::IN)];
        match poll(&mut fds, Some(&ts)) {
            Ok(0) => drop(guard),
            Ok(_) => {
                if fds[0].revents().contains(PollFlags::IN) {
                    let _ = guard.read();
                } else {
                    drop(guard);
                }
            }
            Err(rustix::io::Errno::INTR) => drop(guard),
            Err(e) => {
                log::warn!("poll: {e}");
                drop(guard);
            }
        }
    }
}
