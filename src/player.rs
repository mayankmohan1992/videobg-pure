//! The single-threaded event loop: interleaves Wayland dispatch with paced
//! decode. We `poll(2)` the Wayland fd with a timeout equal to the time until
//! the next frame is due, so we wake either on a compositor event or to present
//! the next decoded frame — whichever comes first.

use std::os::fd::AsFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use rustix::event::{poll, PollFd, PollFlags, Timespec};

use crate::decode::VideoSource;
use crate::frame::DmabufImage;
use crate::wayland::Wayland;

pub fn run(mut wl: Wayland, mut source: VideoSource) -> Result<()> {
    // Exit the loop cleanly on Ctrl-C / SIGTERM so Drop releases the GPU device
    // and the layer surfaces.
    let shutdown = Arc::new(AtomicBool::new(false));
    let _ = signal_hook::flag::register(signal_hook::consts::SIGINT, shutdown.clone());
    let _ = signal_hook::flag::register(signal_hook::consts::SIGTERM, shutdown.clone());

    let period = source.frame_period;
    let mut next_deadline = Instant::now();
    let mut ended = false;
    let mut frames: u64 = 0;
    let mut last_report = Instant::now();
    let mut frames_at_report: u64 = 0;
    let mut decode_sum = Duration::ZERO;
    let mut decode_max = Duration::ZERO;

    loop {
        if shutdown.load(Ordering::Relaxed) {
            log::info!("received shutdown signal; exiting");
            return Ok(());
        }

        // Push queued requests and handle events already buffered.
        wl.queue.flush().ok();
        wl.queue
            .dispatch_pending(&mut wl.app)
            .context("wayland dispatch")?;

        // Present the next frame if it's due.
        let now = Instant::now();
        if !ended && now >= next_deadline {
            let t0 = Instant::now();
            let next = source.next_frame();
            let decode_dt = t0.elapsed();
            match next {
                Ok(Some(frame)) => {
                    if frames == 0 {
                        let m = frame.modifier();
                        log::info!(
                            "first frame {}x{} exported; modifier=0x{m:x} ({})",
                            frame.width(),
                            frame.height(),
                            if m == 0 { "LINEAR" } else { "tiled" },
                        );
                    }
                    wl.app.present(Box::new(frame));
                    frames += 1;
                    decode_sum += decode_dt;
                    decode_max = decode_max.max(decode_dt);
                    let dt = last_report.elapsed();
                    if dt >= Duration::from_secs(2) {
                        let n = (frames - frames_at_report).max(1);
                        let fps = n as f64 / dt.as_secs_f64();
                        let avg_ms = decode_sum.as_secs_f64() * 1000.0 / n as f64;
                        let max_ms = decode_max.as_secs_f64() * 1000.0;
                        log::debug!(
                            "presented {frames} frames | {fps:.1} fps | decode+export avg {avg_ms:.1} ms, max {max_ms:.1} ms"
                        );
                        last_report = Instant::now();
                        frames_at_report = frames;
                        decode_sum = Duration::ZERO;
                        decode_max = Duration::ZERO;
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
            next_deadline += period;
            // If we fell behind (e.g. a slow decode), resync instead of bursting.
            let now = Instant::now();
            if next_deadline < now {
                next_deadline = now + period;
            }
        }

        // Block until either a Wayland event arrives or the next frame is due.
        let Some(guard) = wl.queue.prepare_read() else {
            // Events still queued — go around and dispatch them.
            continue;
        };
        let timeout = if ended {
            Duration::from_secs(3600)
        } else {
            next_deadline.saturating_duration_since(Instant::now())
        };
        let ts = Timespec {
            tv_sec: timeout.as_secs() as i64,
            tv_nsec: timeout.subsec_nanos() as i64,
        };
        let fd = wl.conn.as_fd();
        let mut fds = [PollFd::new(&fd, PollFlags::IN)];
        match poll(&mut fds, Some(&ts)) {
            Ok(0) => drop(guard), // timeout: loop and present
            Ok(_) => {
                if fds[0].revents().contains(PollFlags::IN) {
                    // Data ready — read it into the queue for next dispatch.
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
