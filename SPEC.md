> **Historical planning document (2026-12-18 spike).** For the current
> implementation, usage, resource measurements and credits see [README.md](README.md)
> and [AUDIT.md](AUDIT.md). Some early "not yet wired" notes below are superseded.

# videobg-pure — pure-Rust renderer for the Omarchy video-background plugin

Status: **implemented and wired into the live plugin** (2026-12-18 later).
The playback stack (HTTP Range streaming, lazy/fragmented MP4/MKV demux,
Vulkan-Video H.264, AAC audio, mpv IPC, pause/loop) is pure Rust and the
`mayank.videobg` helper now spawns the bundled `bin/nvpaper`; the old
`bin/mpvpaper` remains as a config-selectable fallback. Local AV1 files still
use Omarchy's OWE engine. See `AUDIT.md`.

## 1. Why

`mpvpaper` is only 4,011 lines of C, but it embeds **libmpv 2.6.0**, which pulls
FFmpeg (libavcodec/format/filter/util/swscale), libplacebo, libass, luajit, curl,
bluray, cdio, plus NVDEC/CUDA and NVIDIA/Mesa graphics drivers. Measured on this
machine (RTX 5050 renderD129 = compositor render device, AMD Raphael renderD128
= second GPU), playing a 1280x720 YouTube stream:

| renderer | cache | RSS | PSS | private anon |
|---|---:|---:|---:|---:|
| mpvpaper (libmpv), live stream | 64 MiB | 463 MB | ~? | — |
| mpvpaper (libmpv), forced-cache bench | 64/16 MiB | 424.7 MB | 255.5 MB | 150.7 MB |
| mpvpaper (libmpv), forced-cache bench | 16/4 MiB | 378.4 MB | 209.4 MB | 104.6 MB |
| mpvpaper (libmpv), live after default→16 | 16/4 MiB | 391→430 MB over minutes | — | — |
| **videobg-pure (nvpaper base), H.264 720p60, decode AMD→render NVIDIA** | n/a | **126.9 MB** | **48.9 MB** | **34.1 MB** |
| videobg-pure, H.264 720p, decode NVIDIA→render NVIDIA (`--fps 10` test) | n/a | 219.8 MB | 101.9 MB | 46.4 MB |

The pure-Rust path is ~4x lower private memory (PSS) and ~3.4x lower RSS in the
cross-GPU configuration, and removes the libmpv/FFmpeg dependency tree entirely.
A 4.2 MB release binary replaces a 130 KB C wrapper + ~3.3 MB libmpv + tens of
shared libraries.

## 2. What already works (from upstream nvpaper, MIT)

Base: https://github.com/Yurzi/nvpaper (cloned 2026-12-18, 2,272 lines in
`src/` + 17,039 lines in vendored `vendor/gpu-video`).
- Wayland `zwlr_layer_shell_v1` background surface, multi-output/hotplug,
  `wp_viewporter`, `wp_fractional_scale`, `zwp_linux_dmabuf_v1` zero-copy import.
- H.264 decode with **Vulkan Video** (`VK_KHR_video_decode_h264`) via a local
  fork of `gpu-video` 0.4.0 that exports NV12 DMA-BUF.
- Pure-Rust MP4/MKV demux to Annex-B; 60 fps playback, cover/stretch fit, loop.
- Verified on this machine:
  - `--test` solid-color dma-buf path on NVIDIA render device.
  - `IfbJEgHzgig.mp4` (1280x720 H.264, 15 MB): decoded on AMD (`--gpu amd`,
    cross-GPU LINEAR) at 60 fps: alive, first frame exported, RSS 126.9 MB;
    decoded on NVIDIA (`--gpu nvidia`, same-GPU) at 10 fps test: RSS 219.8 MB.
  - Compositor render device is NVIDIA renderD129; AMD iGPU renderD128.

## 3. What must be added for plugin parity

The plugin (`mayank.videobg`) currently spawns mpvpaper with:
`-p -a full -o "<mpv options>" ALL <videoUrl>` and controls it through a JSON
IPC socket (`/run/user/1000/videobg-mpv-1000.sock`) with `get_property`
path/time-pos/duration/pause/mute, `set_property` mute/pause/user-agent/
http-header-fields, and commands `loadfile <url> replace`, `audio-add <url>`.
Video and audio arrive as two separate googlevideo URLs (yt-dlp
`requested_formats`, H.264/AVC1 MP4 video + AAC/M4A audio) with custom headers;
the plugin warms both URLs with curl before starting.

Required work, in order:

1. **Bounded-memory / streaming demux (required).** nvpaper's `demux_mp4`
   loads every packet of the whole file into `Vec<Packet>` — fine for short
   loops, fatal for 52-minute streams (hundreds of MB). Replace with a lazy
   sample reader over HTTP(S) byte ranges:
   - `RangeSource`: blocking HTTP GET with `Range: bytes=a-b`, custom headers
     (User-Agent + Accept/Accept-Language), retry/backoff on 403/5xx; wrap in a
     block-cached `Read + Seek` (2–4 MiB blocks, small LRU) for `mp4` crate's
     `Mp4Reader::read_header` (moov may be at the end; googlevideo supports
     Range) and sequential sample reads.
   - Pull packets on demand; keep only a small look-ahead queue; handle
     end-of-stream by seeking back to the first sample for looping.
   - Keep SPS/PPS once; decoder session stays alive across loops.
   - Acceptance: play a local 48 MB MP4 and a live googlevideo URL at 720p60
     with RSS < 150 MB and no visible stutter for 5 minutes; loop works.
2. **Audio (required for parity; default is muted but unmute exists).**
   - Second `RangeSource` for the AAC/M4A URL.
   - Demux/decode AAC with `symphonia` (pure Rust; MP4/M4A + AAC-LC).
   - Output PCM via PipeWire (`pipewire` crate; headers/libpipewire 1.6.12
     installed) or ALSA (`alsa` 1.2.16.1 headers installed; PipeWire's ALSA
     plugin) — system libs are fine, the point is no libmpv/FFmpeg.
   - Mute = stop writing; pause = stop writing; resync audio clock to video
     `time_pos` (drop/duplicate small frames on >100 ms drift), reset on loop.
   - Acceptance: muted playback is identical; unmute plays clean stereo audio
     in sync at start and after pause/resume/seek/loop.
3. **mpv-compatible IPC subset (required for zero-QML-change).** Unix socket
   server speaking newline-delimited JSON: `{"command":[...],"request_id":N}`
   → `{"request_id":N,"error":"success|...","data":...}`. Support:
   get_property path/time-pos/duration/pause/mute; set_property
   mute/pause/user-agent/http-header-fields; command loadfile (replace),
   audio-add. Loop when `loadfile` is called on the same running process (hot
   switch without respawn). Acceptance: existing `bin/stream status`, `pause`,
   `mute`, `start` (reused path) all work unchanged against the new binary.
4. **Codec constraint + fallback.** yt-dlp format must prefer/require AVC1
   (`vcodec^=avc1`) for the pure renderer; if the resolved video is VP9/AV1,
   either force an AVC1 format in `helper/src/stream.rs` or fall back to
   mpvpaper per-resolution. Test 360p/480p/720p/1080p.
5. **Robustness / footprint polish.**
   - Buffer pool (triple buffering) in place of per-frame exportable-image
     allocation (upstream TODO; reduces churn and GPU allocator growth).
   - Auto-pause when hidden: nvpaper has no pause; plugin's OWE/background
     suspension expects the renderer to keep running; either implement pause
     via IPC or keep auto-pause in plugin. `-p -a full` semantics can be
     replaced by the plugin's existing bg suspension + `pause`.
   - GPU selection policy on this hybrid box: compositor = NVIDIA renderD129;
     decoding on AMD renderD128 (`--gpu amd`, cross-GPU LINEAR) isolates
     decoder faults and measured lowest PSS (48.9 MB). Prefer AMD; allow config
     override. Handle hotplug/monitor reconnect.
   - Startup/time-to-first-frame: cold googlevideo URL needs header warming;
     plugin's curl warm logic remains in `bin/stream`; player just issues GETs
     with the headers.
6. **Plugin wiring (only after 1–5 pass).** Add config
   `streamRenderer: "mpvpaper" | "pure"` (default `mpvpaper` initially), spawn
   the new binary from `helper/src/stream.rs` with the same pid/log/socket
   paths, keep existing fallback path when the player exits/errors. Plugin
   binary remains in `bin/` as `videobg-player`.

## 4. Non-goals

- Rewriting mpv/FFmpeg/libmpv in Rust is not happening; this project replaces
  the *renderer* for H.264 video-wallpaper playback only.
- Not a general media player: no menus, subs, filters, VP9/AV1/H.265, seeking
  UI, yt-dlp replacement (keep the Rust `bin/stream` resolver).

## 5. Build & run (current state)

```
cd ~/Projects/videobg-pure
cargo build --release          # 20 s clean build; needs libvulkan + C++ for vk-mem
./target/release/nvpaper <local-h264.mp4> --gpu amd --no-loop
```

Installed toolchain: rustc 1.99.1; libvulkan present; hybrid GPUs:
`renderD128` amdgpu (Raphael), `renderD129` nvidia (RTX 5050); compositor
render device = renderD129. Keep mpvpaper/plugin committed state as fallback:
`~/.config/omarchy/plugins/mayank.videobg` HEAD `dcf4117`.
