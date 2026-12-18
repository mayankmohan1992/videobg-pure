//! Shared playback state between the single-threaded render loop, the
//! mpv-compatible IPC server, and the audio output thread.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::net::Headers;

/// Pause-aware monotonic playback clock. Measures elapsed media time since the
/// current video was loaded (does not reset when looping; callers wrap by
/// media duration).
#[derive(Clone, Debug, Default)]
struct Clock {
    accumulated_ns: u128,
    last: Option<Instant>,
}

impl Clock {
    fn now_ns(&self) -> u64 {
        let ns = match self.last {
            Some(last) => self.accumulated_ns + last.elapsed().as_nanos(),
            None => self.accumulated_ns,
        };
        ns.min(u64::MAX as u128) as u64
    }

    fn reset(&mut self, paused: bool) {
        self.accumulated_ns = 0;
        self.last = if paused { None } else { Some(Instant::now()) };
    }

    fn set_paused(&mut self, paused: bool) {
        let now = Instant::now();
        if paused {
            if let Some(last) = self.last.take() {
                self.accumulated_ns += last.elapsed().as_nanos();
            }
        } else if self.last.is_none() {
            self.last = Some(now);
        }
    }
}

struct Inner {
    path: String,
    loaded: bool,
    duration_ns: u64,
    pause: bool,
    mute: bool,
    headers: Headers,
    pending_load: Option<String>,
    pending_audio: Option<(String, u64)>,
    audio_selected: bool,
    audio_epoch: u64,
    clock: Clock,
    generation: u64,
}

pub struct Shared {
    inner: Mutex<Inner>,
    cv: Condvar,
    shutdown: AtomicBool,
}

impl Shared {
    pub fn new(
        path: String,
        paused: bool,
        muted: bool,
        headers: Headers,
        generation: u64,
    ) -> Arc<Shared> {
        Arc::new(Shared {
            inner: Mutex::new(Inner {
                path,
                loaded: false,
                duration_ns: 0,
                pause: paused,
                mute: muted,
                headers,
                pending_load: None,
                pending_audio: None,
                audio_selected: false,
                audio_epoch: 0,
                clock: Clock { accumulated_ns: 0, last: None },
                generation,
            }),
            cv: Condvar::new(),
            shutdown: AtomicBool::new(false),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        match self.inner.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        }
    }

    pub fn shutdown_requested(&self) -> bool {
        self.shutdown.load(Ordering::Relaxed)
    }

    pub fn request_shutdown(&self) {
        self.shutdown.store(true, Ordering::Relaxed);
        self.cv.notify_all();
    }

    // ---- properties -----------------------------------------------------

    pub fn path(&self) -> String {
        self.lock().path.clone()
    }

    pub fn duration_secs(&self) -> f64 {
        let g = self.lock();
        if g.loaded { g.duration_ns as f64 / 1e9 } else { 0.0 }
    }

    pub fn time_pos_secs(&self) -> f64 {
        let g = self.lock();
        if !g.loaded {
            return -1.0;
        }
        let elapsed = g.clock.now_ns() as f64 / 1e9;
        if g.duration_ns > 0 {
            elapsed % (g.duration_ns as f64 / 1e9)
        } else {
            elapsed
        }
    }

    pub fn is_paused(&self) -> bool {
        self.lock().pause
    }

    pub fn is_muted(&self) -> bool {
        self.lock().mute
    }

    pub fn set_pause(&self, paused: bool) {
        let mut g = self.lock();
        if g.pause != paused {
            g.pause = paused;
            if g.loaded {
                g.clock.set_paused(paused);
            }
            self.cv.notify_all();
        }
    }

    pub fn set_mute(&self, muted: bool) {
        let mut g = self.lock();
        if g.mute != muted {
            g.mute = muted;
            self.cv.notify_all();
        }
    }

    pub fn audio_selected(&self) -> bool {
        self.lock().audio_selected
    }

    pub fn headers(&self) -> Headers {
        self.lock().headers.clone()
    }

    pub fn set_user_agent(&self, ua: String) {
        self.lock().headers.set_user_agent(ua);
    }

    pub fn set_header_fields(&self, lines: &[String]) {
        self.lock().headers.set_fields(lines);
    }

    // ---- media loading --------------------------------------------------

    /// mpv `loadfile`: queue a hot switch to a new URL/path. The current video
    /// keeps rendering until the render loop opens the replacement.
    pub fn request_load(&self, url: String) {
        let mut g = self.lock();
        g.generation = g.generation.wrapping_add(1);
        g.path = url.clone();
        g.loaded = false;
        g.duration_ns = 0;
        g.audio_selected = false;
        g.pending_audio = None;
        g.audio_epoch = g.audio_epoch.wrapping_add(1);
        g.pending_load = Some(url);
        let paused = g.pause;
        g.clock.reset(paused);
        self.cv.notify_all();
    }

    pub fn take_pending_load(&self) -> Option<String> {
        self.lock().pending_load.take()
    }

    pub fn generation(&self) -> u64 {
        self.lock().generation
    }

    pub fn mark_loaded(&self, duration_ns: u64) {
        let mut g = self.lock();
        g.loaded = true;
        g.duration_ns = duration_ns;
        let paused = g.pause;
        g.clock.reset(paused);
        let generation_id = g.generation;
        log::info!(
            "loaded {} ({:.2}s, generation {generation_id})",
            if g.path.len() > 96 { format!("{}…", &g.path[..96]) } else { g.path.clone() },
            duration_ns as f64 / 1e9,
        );
    }

    /// Opening a loadfile target failed: stay unloaded so the IPC client's
    /// `wait_loaded` times out and it can retry with a fresh URL. The previous
    /// frame remains on screen.
    pub fn mark_load_failed(&self, err: &str) {
        let mut g = self.lock();
        g.loaded = false;
        g.duration_ns = 0;
        let path = g.path.clone();
        log::error!("failed to load {}: {err}", if path.len() > 96 { format!("{}…", &path[..96]) } else { path });
    }

    pub fn request_audio(&self, url: String) {
        let mut g = self.lock();
        g.audio_epoch = g.audio_epoch.wrapping_add(1);
        let epoch = g.audio_epoch;
        g.audio_selected = true;
        g.pending_audio = Some((url, epoch));
        self.cv.notify_all();
    }

    pub fn take_pending_audio(&self) -> Option<(String, u64)> {
        let mut g = self.lock();
        let item = g.pending_audio.take();
        if item.is_some() {
            g.audio_selected = true;
        }
        item
    }

    pub fn audio_epoch(&self) -> u64 {
        self.lock().audio_epoch
    }

    // ---- clock helpers for the render loop ------------------------------

    pub fn clock_ns(&self) -> u64 {
        self.lock().clock.now_ns()
    }

    pub fn loaded(&self) -> bool {
        self.lock().loaded
    }

    /// Block until notified or timeout. Returns false on shutdown.
    pub fn wait_timeout(&self, timeout: Duration) -> bool {
        if self.shutdown_requested() {
            return false;
        }
        let g = self.lock();
        let _ = self.cv.wait_timeout(g, timeout);
        !self.shutdown_requested()
    }
}
