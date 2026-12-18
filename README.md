# videobg-pure / nvpaper

A **pure-Rust video wallpaper renderer** for `zwlr_layer_shell_v1` compositors
(Hyprland, niri, Sway, River, …), built as the streaming backend for the
[Omarchy **Video Background** plugin](https://github.com/mayankmohan1992/omarchy-videobg).

`nvpaper` decodes H.264 with **Vulkan Video**, streams long videos over
**HTTP(S) Range** requests, optionally plays **AAC audio**, and presents frames
as **DMA-BUF** when the compositor supports them — with an automatic **wl_shm
fallback** for compositors that don't (notably Hyprland on NVIDIA, which
advertises no NV12 DMA-BUF formats).

> Upstream `nvpaper` was written with AI assistance. This fork continues that
> development and is likewise provided **as-is** under the MIT license. Treat
> low-level GPU/Wayland code with care; read [Safety](#safety-read-this-on-a-hybrid-gpu)
> before running it on a session you care about.

## Highlights

- **HTTP(S) Range streaming** with `ureq` + `rustls` (ring): bounded 4 × 2 MiB
  LRU block cache per source and background prefetch, so long remote streams
  start quickly and keep memory flat.
- **Lazy MP4 and MKV demuxing** — progressive MP4, fragmented/DASH MP4
  (`ftyp` + `moov` + `sidx` + `moof`/`mdat`, as used by YouTube googlevideo),
  and Matroska, without loading the whole file.
- **Vulkan Video H.264 decode** via the vendored, patched `gpu-video` fork,
  including a **pure-Rust Vulkan allocator** (the C++ `vk-mem` dependency and
  C++ toolchain requirement are gone).
- **DMA-BUF zero-copy path** when the compositor advertises a usable NV12
  format/modifier; **wl_shm path** with AVX2 NV12→BGRA conversion otherwise.
- **Optional AAC-LC audio** via Symphonia (MP4/M4A) and ALSA/PipeWire. Audio is
  lazy: muted playback opens no audio decoder, device, or network stream for
  audio.
- **mpv-compatible JSON IPC subset** over a Unix socket: `path`, `time-pos`,
  `duration`, `pause`, `mute`, `track-list`, `loadfile`, `audio-add`, header
  properties, etc.
- **Pause/resume**, a shared video/audio clock, hot `loadfile` switching
  without respawning, seamless looping, multi-output/hotplug, and fixed
  Wayland object/buffer lifecycle leaks.
- **Tuned CPU readback**: device readback prefers `HOST_CACHED` system memory
  and NV12→BGRA uses AVX2 when available (scalar fallback otherwise).

See [AUDIT.md](AUDIT.md) for the engineering audit, fixed bugs, and benchmark
history. [SPEC.md](SPEC.md) and [AI-HANDOVER.md](AI-HANDOVER.md) are historical
notes from the initial port.

## Project family

| Repository | Role |
|---|---|
| [`mayankmohan1992/omarchy-videobg`](https://github.com/mayankmohan1992/omarchy-videobg) | Omarchy Quickshell plugin: top-bar control, picker, YouTube search/playlists, helper binaries, config, state; bundles `bin/nvpaper` |
| [`mayankmohan1992/videobg-pure`](https://github.com/mayankmohan1992/videobg-pure) | This repository — the `nvpaper` pure-Rust renderer |

The plugin streams YouTube video/audio URLs resolved by `yt-dlp` to `nvpaper`
through the mpv-compatible IPC socket. Local AV1/Opus files still use Omarchy's
OWE engine in the plugin because only H.264/AAC is supported by this renderer.

## Requirements

- Linux, Wayland compositor with `zwlr_layer_shell_v1`.
- For the DMA-BUF path: `zwp_linux_dmabuf_v1` (v4+) and compositor support for
  the negotiated NV12 format/modifier. Also works without it through `wl_shm`
  (slower CPU fallback, but broadly compatible).
- `wp_viewporter` (per-output scaling) and `wp_fractional_scale` (HiDPI).
- Vulkan loader (`libvulkan`) and a GPU/driver with Vulkan Video H.264 decode
  (`VK_KHR_video_decode_h264`), plus `VK_EXT_image_drm_format_modifier` /
  `VK_EXT_external_memory_dma_buf` for the DMA-BUF export path. NVIDIA, AMD
  (RADV), and Intel (ANV) drivers are supported.
- ALSA headers (`alsa-lib`) at build time and a working ALSA/PipeWire `default`
  device at runtime for audio.
- Rust toolchain (edition 2024, tested with rustc 1.99; `rust-version` for the
  vendored decoder is 1.85). No C++ compiler is required by the decoder after
  the pure-Rust allocator change.

**Codec support:** H.264 video + optional AAC-LC audio in MP4/M4A. H.265, AV1,
VP9, and other codecs are not supported by pure-Rust Vulkan-Video here.

## Build

```sh
cargo build --release
# binary: target/release/nvpaper (~5.5 MB stripped on Linux x86_64)
```

Install standalone or into the Omarchy plugin:

```sh
install -Dm755 target/release/nvpaper /usr/local/bin/nvpaper

# For the companion plugin (bundled binary path):
install -Dm755 target/release/nvpaper \
  ~/.config/omarchy/plugins/mayank.videobg/bin/nvpaper
```

## Usage

```
nvpaper <VIDEO.mp4 | URL> [options]

  --fit <cover|stretch>          map the video onto each output (default: cover)
  -o, --output <NAME>            restrict outputs by connector name
                                 (e.g. HDMI-A-1; repeatable or comma-separated)
  --gpu, --decode <auto|nvidia|amd|intel|NODE>
                                 GPU to decode on (default: auto = compositor GPU);
                                 NODE = /dev/dri/renderD129 or renderD129
  --render <auto|nvidia|amd|intel|NODE>
                                 GPU the compositor imports/composites on
                                 (default: auto = learned from dmabuf feedback)
  --fps <N>                      override playback rate
  --linear                       force LINEAR export even on the same GPU
  --no-loop                      play once instead of looping
  --test                         show a solid-color test buffer (no video)
  --probe                        demux/print stream info and exit
  --input-ipc-server <PATH>      mpv-compatible JSON IPC control socket
  --mute[=yes|no]                start muted (audio opened lazily when unmuted)
  --pause                        start paused
  --user-agent <UA>              User-Agent for HTTP(S) streaming
  --header "Name: value"         extra HTTP header (repeatable)
  -v, --verbose                  per-frame debug logs (quiet by default)
  -h, --help
```

- `<VIDEO.mp4 | URL>` accepts a local MP4/MKV file or an `http(s)://` URL
  (range-capable server such as googlevideo). For YouTube, resolve the
  AVC1/MP4 video and AAC audio URLs with `yt-dlp` and pass headers via CLI or
  IPC; the plugin's `bin/stream` helper does this automatically.
- `--gpu auto` follows the compositor's `zwp_linux_dmabuf` feedback
  `main_device`. On a hybrid laptop, explicitly selecting a different decode
  GPU (e.g. `--gpu amd` when the compositor runs on NVIDIA) isolates decoder
  faults from the compositor and can use the LINEAR cross-GPU path.
- `--render` exists for compositors that report no feedback or a mismatched
  primary/render node.
- `--test` validates the layer-shell/client path only; it presents a solid
  color through `wl_shm` and does not exercise video decode.

## Architecture

```
                 ┌──────────────────────────────────────────────┐
 remote URL ───► │ net.rs — HTTP Range + 4×2 MiB LRU + prefetch │
 or local file   └───────────────────┬──────────────────────────┘
                                     ▼
                 ┌──────────────────────────────────────────────┐
                 │ decode/demux.rs — lazy MP4 / fMP4 / MKV      │
                 └───────────────┬──────────────────────────────┘
                                 ▼
                 ┌──────────────────────────────────────────────┐
                 │ decode/video.rs — Vulkan-Video H.264 decode  │
                 │ vendor/gpu-video — pure-Rust Vulkan allocator│
                 └───────┬───────────────────────────┬──────────┘
                         │ NV12 frames               │ AAC stream
                         ▼                           ▼
        ┌─────────────────────────────┐   ┌───────────────────────┐
        │ frame.rs + wayland/mod.rs   │   │ audio.rs              │
        │ DMA-BUF if advertised, else │   │ Symphonia → ALSA/     │
        │ AVX2 NV12→BGRA → wl_shm     │   │ PipeWire (lazy)       │
        └──────────────┬──────────────┘   └───────────┬───────────┘
                       ▼                              ▼
              Wayland layer-shell           shared control clock
              background surfaces           (control.rs + ipc.rs)
```

Source layout:

| Path | Responsibility |
|---|---|
| `src/main.rs` | CLI parsing, logging, startup, `--test`/`--probe` |
| `src/player.rs` | `poll(2)` event loop: Wayland, decode pacing, hot `loadfile`, audio, IPC |
| `src/wayland/mod.rs` | `wlr-layer-shell` surfaces, output/hotplug, viewport, dmabuf feedback, DMA-BUF and `wl_shm` presentation, buffer lifecycle |
| `src/frame.rs` | `DmabufImage` abstraction, NV12→BGRA (AVX2 + scalar), fit/source-rect math |
| `src/net.rs` | Local file / HTTP Range source, block cache, prefetch, header sanitization |
| `src/decode/demux.rs` | Lazy progressive MP4, fragmented MP4 (DASH), and MKV demux → Annex-B H.264 |
| `src/decode/video.rs` | GPU selection, decoder setup, CPU NV12 frames / DMA-BUF export |
| `src/audio.rs` | Lazy AAC-LC decoder + ALSA output with wall-clock pacing and drift correction |
| `src/control.rs`, `src/ipc.rs` | Shared pause-aware clock and mpv-compatible JSON IPC socket |
| `src/gpu/mod.rs` | Solid-color test image helper (not on the video path) |
| `vendor/gpu-video/` | Patched `gpu-video` 0.4.0 fork (Vulkan Video + pure-Rust Vulkan memory) |

### Why a `wl_shm` fallback exists

On this project's development machine (Hyprland compositor on NVIDIA RTX 5050,
decode on AMD Raphael), Hyprland advertised ARGB/RGB DMA-BUF modifiers but **no
NV12 DMA-BUF format/modifiers**, and rejected the NV12 DMA-BUF frames that
upstream `nvpaper` exported — the surface stayed black while audio played.
`videobg-pure` checks the compositor's advertised NV12 modifiers at startup: if
none are usable, it decodes through `BytesDecoder` (NV12 downloaded to CPU),
converts NV12→BGRA with AVX2, and presents via `wl_shm` ARGB8888 buffers.
Readback buffers prefer `HOST_CACHED` memory (instead of uncached VRAM/BAR),
which reduced readback from ~5 ms/frame to ~0.2 ms and CPU from ~47% to ~3% at
720p25. Compositors that advertise NV12 DMA-BUF continue to use the zero-copy
DMA-BUF path.

## Measured resource usage

On the development machine (Hyprland/NVIDIA compositor, AMD decode, 1280×720
25 fps YouTube stream, AAC stereo unmuted; 20 s steady-state sample):

| Resource | Usage |
|---|---|
| CPU | **~2.7% of one core** average (~0.23% of 12 logical CPUs); usually 2–3%, steady max 4% |
| RAM | **122–133 MiB RSS**, peak 136 MiB; **52–57 MiB PSS**; ~31–37 MiB private dirty; 0 swap |
| AMD decode engine | ~2.1% busy (`drm-engine-dec`), ~0.8% transfer/compute |
| AMD GPU memory | ~10.3 MiB VRAM + ~3.5–4.9 MiB GTT ≈ 14–15 MiB |
| Network | long-run ~0.28 Mbps (~35 KiB/s: 148 kbit/s video + 129 kbit/s audio); bursty 2 MiB Range requests |
| Disk | 0 bytes read/written during playback; ~12 KiB/30 s log writes |
| Process footprint | 1 process, 8 threads, 52 open FDs |

For comparison, the previously used `mpvpaper`/libmpv stack measured
378–463 MiB RSS / 196–255 MiB PSS on this machine (see [AUDIT.md](AUDIT.md)).
Numbers vary with resolution, frame rate, codec profile, compositor fallback
(wl_shm vs DMA-BUF), and desktop GPU activity; NVIDIA's whole-GPU utilization
also includes the compositor and other desktop applications.

## Omarchy plugin integration

The companion [omarchy-videobg](https://github.com/mayankmohan1992/omarchy-videobg)
plugin installs `bin/nvpaper` beside its helper binaries and selects it with:

```json
{
  "streamRenderer": "nvpaper",
  "rendererGpu": "amd"
}
```

Set `"streamRenderer": "mpvpaper"` to use the bundled legacy libmpv fallback.
The plugin passes `--input-ipc-server`, `--mute`, `--gpu`, sanitized
`--user-agent`/`--header` fields, then controls playback through the
mpv-compatible IPC socket (`loadfile`, `audio-add`, `pause`, `mute`,
`time-pos`, `duration`, etc.). Audio is unmuted over IPC after startup, so the
AAC decoder and ALSA device open only when needed.

## Safety (read this on a hybrid GPU)

`nvpaper` does Vulkan-Video decode and, where supported, DMA-BUF export every
frame. If it decodes on the **same GPU your compositor uses**, a driver fault in
video decode can take the whole session down.

If you hit a crash/freeze:

1. Check the kernel log:
   `journalctl -k -b -1 | grep -iE "amdgpu|nvidia|gpu|reset|reservation"`.
2. Test gently first: `nvpaper clip.mp4 --gpu nvidia --fps 10 --no-loop`
   (low rate, no loop, decode on a GPU the compositor isn't using).
3. Prefer decoding on a GPU **other** than your compositor's so a decoder fault
   stops only the wallpaper, not the desktop.

## Troubleshooting

- **Black background / audio only on Hyprland + NVIDIA:** check the log for
  `compositor advertises no usable NV12 dma-buf modifier; presenting via
  wl_shm`. If you see a legacy `first frame ... exported` line instead, the old
  binary is still running; install the rebuilt `nvpaper`.
- **No video but layer exists:** verify audio/wayland logs and ensure the
  compositor supports `wl_shm` (all do); verify `wp_viewporter` for scaling on
  some minimal compositors.
- **No sound:** `nvpaper` starts muted only when `--mute` is passed; the plugin
  unmutes over IPC. Check `pactl list sink-inputs` for
  `PipeWire ALSA [nvpaper]` and confirm the renderer isn't paused.
- **Slow first frame:** fresh YouTube `googlevideo` URLs can answer 403 for a
  moment; the plugin warms URLs before launching and retries. For standalone
  URLs pass valid `--user-agent`/`--header` values.
- **Wrong GPU chosen:** use `--gpu`/`--render` explicitly; logs print the
  selected DRM render node and decoder path.

## Known limitations / TODO

- H.264 video only; AAC-LC audio in MP4/M4A only. AV1/VP9/H.265 files need
  re-encoding for this renderer (the plugin keeps OWE for local AV1 files).
- `--fit contain`/letterbox is not implemented (only `cover`/`stretch`).
- Explicit sync (`linux-drm-syncobj`) is not used; frames are CPU-synchronized
  before presentation.
- The CPU `wl_shm` fallback is slower than DMA-BUF and adds an AVX2/scalar
  color-conversion pass.
- mpv-compatible IPC is a subset (properties/commands needed by the plugin),
  not the full mpv protocol.
- Local-file playback in the Omarchy plugin still prefers OWE for broad codec
  coverage; `nvpaper` supports local H.264/AAC files directly.
- Not a general media player: no subtitles, filters, seeking UI, or yt-dlp
  replacement.

## Inspiration, credits & license

**Built on the work of others.** See [CREDITS.md](CREDITS.md) for full details
and license texts.

- **GopherTube** — [krishnassh/gophertube](https://github.com/krishnassh/gophertube):
  the **inspiration and technique reference** for the companion plugin's
  zero-API YouTube search/playlist workflow (scrape `ytInitialData`, resolve
  with `yt-dlp`, play directly). Not vendored; independent implementation.
- **nvpaper** — [Yurzi/nvpaper](https://github.com/Yurzi/nvpaper): upstream
  minimal pure-Rust video wallpaper this project forks and extends (MIT).
- **waywallen** — [waywallen/waywallen](https://github.com/waywallen/waywallen):
  reference for the Wayland layer-shell client and Vulkan DMA-BUF export
  approach (MIT).
- **gpu-video** — [software-mansion/smelter](https://github.com/software-mansion/smelter):
  Vulkan Video encoder/decoder crate, vendored and patched under
  `vendor/gpu-video/` (MIT; Software Mansion).
- **mpvpaper** — [GhostNaN/mpvpaper](https://github.com/GhostNaN/mpvpaper):
  original video-wallpaper daemon and the plugin's bundled legacy fallback
  (GPL-3.0; not part of this renderer binary).
- **Omarchy** — [basecamp/omarchy](https://github.com/basecamp/omarchy) /
  Omarchy Shell: desktop platform and plugin host for the companion plugin.
- Rust crates used here: `wayland-client`, `wayland-protocols`,
  `wayland-protocols-wlr`, `ureq` + `rustls`, `symphonia`, `alsa`, `ash`, `mp4`,
  `matroska-demuxer`, `rustix`, `signal-hook`, `serde_json`, `anyhow`, `log`,
  `env_logger`. See `Cargo.toml` and `Cargo.lock` for versions/licenses.

**License:** MIT. Original `nvpaper` copyright © 2026 Yurzi; fork modifications
© 2026 Mayank Mohan. The vendored `vendor/gpu-video` retains its MIT license
from Software Mansion (see `vendor/gpu-video/LICENSE`).
