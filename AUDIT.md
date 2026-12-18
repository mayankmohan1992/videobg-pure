# Audit and pure-Rust reimplementation (2026-12-18)

This audit covers the whole `videobg-pure` renderer (`src/` + the vendored
`vendor/gpu-video` fork) and its integration contract with the
`mayank.videobg` plugin (mpv-compatible IPC subset, streaming YouTube formats,
optional AAC audio).

## 1. Verdict

**Yes — the playback/renderer stack can be (and now is) a pure-Rust media
stack**, with one unavoidable exception at the OS boundary:

| Layer | Before | After |
|---|---|---|
| Container demux (MP4/MKV) | Pure Rust, but **eager** (whole file in `Vec<Packet>`) | Pure Rust, **lazy** sample/frame streaming |
| HTTP(S) streaming | None (local files only) | Pure Rust `ureq` 3.5.1 + `rustls` (ring), bounded Range block cache + async prefetch |
| H.264 decode | Vulkan-Video via vendored `gpu-video` | same, but the C++ **vk-mem** allocator is gone — replaced by a pure-Rust Vulkan allocator |
| Frame hand-off | NV12 dma-buf + pooled exportable images | same when the compositor advertises usable NV12 dma-buf modifiers; otherwise CPU NV12 (HOST_CACHED readback) → AVX2 NV12→BGRA → `wl_shm` ARGB8888; Wayland object leak + buffer lifecycle bugs fixed |
| Audio | None (needed libmpv/FFmpeg in mpvpaper) | Pure-Rust Symphonia AAC-LC decode (`aac`, `isomp4`); lazy — zero resources while muted; ALSA output |
| Control | None | Pure-Rust mpv-compatible JSON IPC subset (`loadfile`, `audio-add`, properties) |
| Plugin URL resolution | external `yt-dlp` (Python) | unchanged, outside renderer scope (SPEC non-goal) |

Remaining non-Rust boundaries are OS/driver libraries, not media code:
`libvulkan` + GPU driver, `libasound` (PipeWire ALSA plugin) for sound output,
and `ring`'s small C/asm primitives used by rustls for TLS (rustls itself is
Rust; there is no production-grade fully-Rust TLS stack). The C++ toolchain
requirement is gone.

## 2. Baseline measurements (same machine, 1280x720 H.264, 60 fps, `--gpu amd`)

From `SPEC.md` (spike):
- mpvpaper/libmpv (16/4 MiB cache): RSS 378–463 MB, PSS 196–255 MB
- old nvpaper cross-GPU: RSS 126.9 MB, PSS 48.9 MB, anon 34.1 MB

After this rewrite (measured with `/proc/<pid>/smaps_rollup` and
`/proc/<pid>/stat`, 6 s steady-state, default single output `-o HDMI-A-1`):

| scenario | RSS | PSS | CPU | decode+export |
|---|---:|---:|---:|---:|
| local 15 MB MP4, 60 fps | 94.9 MB | 26.7 MB | 0.8% of one core | avg 2.2 ms, max 3.7 ms |
| HTTP Range stream (local range server, 48 MB MP4), 60 fps | 102.6 MB | 34.3 MB | 1.0% of one core | avg 2.2 ms, max 3.7 ms |
| unmuted silent AAC audio, streaming video | 103.2 MB | 32.3 MB | not separately profiled | audio thread active |

Binary: 5.49 MB stripped release (was 4.2 MB without streaming/audio/IPC).
Throughput stayed at 60.0–60.4 fps; memory stays flat over a 52-minute stream
because only 4 × 2 MiB blocks per remote source are cached (16 MiB max for
video+audio) and MP4 samples are read lazily.

## 3. Findings and fixes

### Critical / functional
1. **Eager demux** (`src/decode/demux.rs`): every packet of the whole file was
   read into `Vec<Packet>`; a 52-minute stream would cost hundreds of MB and
   prevent streaming. **Fixed**: `Demuxer` lazily pulls MP4 samples with
   `Mp4Reader::read_sample` over a `MediaStream` and MKV frames via
   `MatroskaFile::next_frame`; rewind for looping is a sample-index reset
   (MP4) or reader reopen (MKV). SPS/PPS remain fed once (no decoder rebuild
   on loop).
2. **No HTTP Range streaming / no IPC / no audio**. **Added**:
   - `src/net.rs`: local file or HTTP(S) via `ureq` 3.5.1 (`rustls` + ring),
     `Range: bytes=a-b`, 206 + `Content-Range` total parsing, retry/backoff on
     403/408/429/5xx/network errors, 2 MiB LRU block cache (4 slots), and
     background prefetch of the next block before the current one runs out.
   - `src/audio.rs`: Symphonia AAC-LC + MP4/M4A demux, resampled-free 16-bit
     interleaved output to ALSA `default` (PipeWire plugin). Audio thread is
     idle and opens no socket/device while muted; re-anchors audio position to
     the shared video clock on unmute/resume/loop and re-seeks if drift exceeds
     150 ms.
   - `src/ipc.rs` + `src/control.rs`: newline-delimited JSON Unix socket,
     `get_property path/time-pos/duration/pause/mute/track-list`,
     `set_property mute/pause/user-agent/http-header-fields`,
     `loadfile <url> [replace]` and `audio-add <url>`. HTTP header fields are
     sanitized (CR/LF/NUL/restricted transport headers rejected) and applied
     to subsequent `loadfile`/audio opens.
   - `src/player.rs`: pause-aware monotonic playback clock shared by video,
     audio, and IPC; hot `loadfile` swaps the decoder without respawning;
     startup/loop/EOF behaviors preserved.

### Resource / correctness bugs fixed
3. **C++ vk-mem dependency** (`vendor/gpu-video`): the only C++ build
   dependency. **Replaced** with `src/wrappers/mem.rs` pure-Rust Vulkan memory
   management (dedicated `vkAllocateMemory` + `bind_*`, explicit usage-based
   memory-type selection, map/unmap, destroy/free). `vendor/gpu-video/Cargo.toml`
   and `Cargo.lock` no longer contain `vk-mem`. Video session memory keeps
   offset-0 dedicated allocations (Mesa 0-alignment requirement).
4. **Wayland server-object leak every frame** (`src/wayland/mod.rs`):
   `zwp_linux_buffer_params_v1` was never destroyed after `create_immed`.
   **Fixed**: `params.destroy()` after import.
5. **wl_buffer release race/leak**: a release arriving while a buffer was the
   current frame was ignored, potentially leaking the backing image/buffer.
   **Fixed**: `Inflight { image, released }` tracks releases; replaced current
   buffers are destroyed when already released, otherwise on their later
   release event.
6. **Hot-reload decoder use-after-free risk**: dropping a decoder on `loadfile`
   while the compositor still samples its pooled exportable image would free
   the image under the compositor. **Fixed**: frames carry a source
   `generation`; retired `VideoSource`s are kept until
   `Wayland::has_inflight_generation(gen)` is false, then dropped.
7. **Layer surface Closed cleanup**: compositor-closed layer surfaces leaked
   viewport/fractional-scale/surface proxies; `wl_output` removal missed
   `release` (v3+). **Fixed**.
8. **Pause / time tracking absent**: upstream had no pause/time-pos; the
   shared clock now drives IPC `time-pos` (wraps by media duration), video
   pacing, and audio sync. Paused playback freezes time-pos and emits no
   frames; resuming continues without burst.

### Remaining audit notes / non-goals
- `src/gpu/mod.rs::Image::drop` is still a no-op (only the single `--test`
  solid image uses it; process-lifetime object). Not a hot path.
- Decoder `copy_decoded_into` still CPU-waits for the transfer queue per frame,
  and `check_results_blocking` waits per decode. Measured 2.2 ms/frame at 720p60
  (1% of one core), so pipelining/async decode + explicit sync
  (`linux-drm-syncobj`) is a future optimization, not a current bottleneck.
- `--fit contain` (letterbox) remains unimplemented (`cover`/`stretch` only).
- Codec support remains H.264 video + AAC-LC audio (MP4/M4A); VP9/AV1/H.265 not
  supported. The plugin's yt-dlp format preference (`vcodec^=avc1`) and
  fallback to mpvpaper remain the compatibility path for non-AVC1 formats.
- Audio container support is MP4/M4A (Symphonia `aac` + `isomp4`), matching the
  plugin's `audio/m4a` stream; MKV audio is not enabled.
- Plugin wiring (`streamRenderer` config, `helper/src/stream.rs` spawn path and
  `is_our_process` matching the new binary) is applied in the companion
  `omarchy-videobg` plugin and documented in its README; the mpvpaper fallback
  remains available via `"streamRenderer": "mpvpaper"`.
- Video `read_sample` HTTP errors, decode errors, or load failures during a
  `loadfile` are logged; failed loadfile keeps the old frame on screen and
  reports `loaded=false` so the plugin can retry with a fresh URL. A mid-play
  decode error still exits the renderer (upstream behavior).
- ~1% CPU at 60 fps is the process CPU time (one core basis) on this machine.

## 4. What was tested

- `cargo test --release`: 4 unit tests (AVCC→Annex-B, AVCC parse, header
  sanitization/CRLF rejection, Content-Range parse) pass.
- `--probe` on local MP4, MKV, local HTTP Range server, flaky server (403 ×2
  then 206 — retry works), and auth server (custom `User-Agent` +
  `X-Test` header required — fails 403 without, succeeds with headers).
- Real Wayland session: local MP4 60 fps; HTTP Range MP4 60 fps; no-loop EOF
  flush; seamless short-video loops; MKV loop; `--test` path unchanged in code.
- IPC: plugin-style batched `get_property` status, pause/resume (time-pos
  frozen/resumed), `loadfile` hot switch (including over HTTP auth headers set
  via IPC), repeated reloads with retired-source release logs, `audio-add` +
  `track-list`, unmute/pause/resume with silent AAC (no warnings; audio loops
  across 8 s while video continues), mute releases audio resources.
- Measurement commands/scripts were temporary (`/tmp`), not part of the repo.

## 5. File map of the rewrite

| file | role |
|---|---|
| `src/net.rs` | local/HTTP Range source, 4×2 MiB block cache, prefetch, header sanitizing, `MediaSource` impl |
| `src/decode/demux.rs` | lazy MP4 + streaming MKV demuxers, `MediaInput` → `Packet` |
| `src/decode/video.rs` | Vulkan-Video decoder wrapper with generation-tagged frames |
| `src/control.rs` | shared pause-aware clock + IPC/player/audio state |
| `src/ipc.rs` | mpv-compatible JSON IPC Unix socket server |
| `src/audio.rs` | lazy Symphonia AAC decoder + ALSA PCM output thread |
| `src/player.rs` | single-threaded Wayland/decode/present/loadfile/audio loop |
| `src/wayland/mod.rs` | layer-shell presenter fixes (inflight release, params destroy, cleanup) |
| `src/main.rs` | CLI (`URL`, `--input-ipc-server`, `--mute`, `--pause`, `--probe`, headers) |
| `vendor/gpu-video/src/wrappers/mem.rs` | pure-Rust Vulkan allocator replacing vk-mem |

## 6. Post-audit live integration notes (same day)

Deploying to the live `mayank.videobg` plugin exposed two additional issues
that the local progressive-MP4 tests had not covered:

1. **YouTube `itag=136` streams are fragmented MP4 (DASH)**: `ftyp` + `moov` +
   `sidx` + many `moof`/`mdat` pairs. The `mp4` 0.14 crate scans every `moof`
   at open (9 s startup over HTTP on a 52-minute stream) and its
   fragmented-track `sample_offset` returns only `tfhd.base_data_offset`
   (offset 0), so every sample decoded garbage and flooded stderr. Implemented
   a lazy pure-Rust fragmented-MP4 reader in `src/decode/demux.rs`
   (`try_open_fragmented` / `FragmentedDemux`): reads `moov` for avcC/SPS/PPS,
   walks top-level boxes lazily, parses one `moof` at a time (`tfhd`/`tfdt`/
   `trun`, data offsets, sizes, durations, cts), keeps only the current
   fragment's sample offsets in memory, and reads samples by their true byte
   offsets. Streaming startup is now ~0.2 s.
2. **Audio writei units**: ALSA `writei` returns *frames*, not interleaved
   samples; treating it as samples eventually sliced a 1-sample remainder and
   busy-spun at 100% CPU. Fixed (`frame * channels` indexing) and added
   wall-clock pacing (80 ms lead, condvar sleep) so audio never races ahead and
   works identically with a null device. EOF/seek errors from Symphonia's
   ISO-MP4 reader are classified as EOF and restart safely.

Also applied on this machine:
- `~/.config/omarchy/plugins/mayank.videobg/bin/nvpaper` installed;
  helper `bin/{stream,videobg,youtube}` rebuilt with `stream.rs` spawning
  `nvpaper` (with `--gpu amd`, IPC socket, sanitized headers) and recognizing
  both `nvpaper` and legacy `mpvpaper` processes.
- `~/.config/omarchy/videobg/config.json`: `"streamRenderer":"nvpaper"`,
  `"rendererGpu":"amd"` (set `mpvpaper` to fall back to the old binary).
- Verified via the actual top-bar path (`omarchy-shell videobg toggle`):
  off stops nvpaper and restores the still wallpaper; on starts streaming
  H.264/AAC via nvpaper with no respawn; pause/resume and mute/unmute work;
  `pactl` shows the PipeWire sink-input disappearing when muted.
- Live steady state on the 52-minute 720p25 YouTube stream (video on AMD
  renderD128, compositor render on NVIDIA renderD129, AAC audio unmuted):
  RSS ~113 MB, PSS ~42 MB, total CPU ~1.2% of one core. Muted state opens no
  audio device/decoder and drops ~18 MB of audio cache/decoder memory.
- Local videos still use Omarchy's OWE engine (the only local file on this
  machine is 4K AV1/Opus, which the H.264-only Vulkan-Video decoder cannot
  decode); streaming nvpaper supports H.264+AAC MP4. A `start-file` helper
  path and local embedded AAC auto-attach are implemented for H.264/AAC local
  files but the plugin's local UI path was kept on OWE for codec coverage.


## 7. Final display compatibility fix and live resource audit (2026-12-18)

After live integration, audio played but the video surface stayed black on the
Hyprland/NVIDIA + AMD hybrid desktop. Investigation found:

- Hyprland's dmabuf feedback advertised 45 fourccs / 561 format–modifier pairs
  but **zero NV12 formats/modifiers** (`NV12=[]`), and it rejected the NV12
  DMA-BUF exported by `nvpaper` (even `--test` solid-color dma-buf was black).
- The working legacy `mpvpaper` path uploaded an ARGB8888 dma-buf with an
  NVIDIA block-linear modifier (`0x0300000000606014`), which Hyprland accepted.

Fixes applied:

1. **`wl_shm` presentation fallback** (`src/wayland/mod.rs`, `src/decode/video.rs`,
   `src/player.rs`): when no usable NV12 dma-buf modifier is advertised,
   `nvpaper` uses `BytesDecoder` (decoded NV12 downloaded to CPU) and presents
   reusable `memfd`/`wl_shm` ARGB8888 buffers through the existing layer
   surfaces and `wp_viewporter` scaling. DMA-BUF remains the preferred path
   wherever the compositor advertises NV12.
2. **AVX2 NV12→BGRA conversion** (`src/frame.rs`): BT.709 limited-range
   conversion processes 8 pixels/iteration with AVX2 and falls back to scalar;
   present time dropped to ~0.3 ms/frame, eliminating ~23% CPU overhead.
3. **`HOST_CACHED` readback memory** (`vendor/gpu-video/src/wrappers/mem.rs`):
   host-visible upload/download buffers previously preferred `DEVICE_LOCAL`
   memory, causing every readback memcpy to go over uncached BAR (~5 ms/frame,
   ~23% CPU). Preferring `HOST_CACHED` coherent system memory reduced readback
   to ~0.2 ms/frame.
4. **`--test`** now uses the `wl_shm` solid-color path so it validates the
   layer surface/input path independently of GPU decode/export.

Verified live on the desktop (`mayank.videobg` → `bin/nvpaper`):

- Original 720p25 YouTube stream visible on an empty workspace; top-bar toggle
  off/on, right-click picker, live YouTube search, result-click playback
  (`loadfile` hot switch in the same process), pause/resume, and mute/unmute
  (PipeWire sink-input 1→0→1) all work.
- Clean 20 s steady-state measurement on the original 720p25 stream:
  **2.7% of one core** average (0.23% of 12 logical CPUs; user 2.13%, sys
  0.60%), per-second 1.9–4.0%; **RSS 122–133 MiB**, **PSS 52–57 MiB**, peak
  RSS 136 MiB, 0 swap; AMD `drm-engine-dec` 2.1% busy, transfer/compute 0.8%;
  AMD process memory ~10.3 MiB VRAM + ~3.5–4.9 MiB GTT; network long-run
  ~0.28 Mbps (148 kbit/s video + 129 kbit/s audio, bursty 2 MiB Range blocks;
  0 disk I/O during playback); 8 threads, 52 FDs.
- NVIDIA whole-GPU readings during playback (~11% util, ~900 MiB used, ~17 W)
  include the compositor and other desktop applications; per-process NVIDIA
  memory is not exposed by the driver, and `nvpaper` presents through `wl_shm`
  so compositing/upload is done by Hyprland.

The plugin's state/history were restored to the user's original video
(`-5Weeox0Xus`, enabled, unmuted, playing) and test-added history entries were
removed before handoff.
