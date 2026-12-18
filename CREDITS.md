# Credits, inspiration & third-party notices

This project stands on the work of several open-source projects. Thank you to
their authors and maintainers.

## Inspiration & technique references

### GopherTube

- **Repository:** https://github.com/krishnassh/gophertube
- **Role:** Inspiration and technique reference for the YouTube integration in
  the companion [omarchy-videobg](https://github.com/mayankmohan1992/omarchy-videobg)
  plugin.
- **What we drew from it:** GopherTube's lightweight, no-API-key approach to
  YouTube: scrape YouTube's results page (`ytInitialData`) for search results
  and metadata, use `yt-dlp` to resolve playlists/streams, keep history
  locally, and play the resolved stream without downloading a whole file.
  The plugin also recognizes GopherTube downloads under `~/Videos/GopherTube`
  as a local playlist.
- **Note:** GopherTube is **not** vendored in this repository, and no GopherTube
  source files are included. Its approach inspired an independent Rust/QML
  implementation. Please support and star the original project.

## Upstream project this repository is based on

### nvpaper

- **Repository:** https://github.com/Yurzi/nvpaper
- **Author:** Yurzi
- **License:** MIT (see [LICENSE](LICENSE) and upstream README for details)
- **What we used:** The complete initial pure-Rust renderer foundation:
  layer-shell Wayland client, Vulkan-Video H.264 decode wrapper, bundled
  `gpu-video` fork, MP4/MKV demuxing, CLI and safety model.
- **What this fork adds:** HTTP Range streaming + block cache/prefetch, lazy
  progressive and fragmented/DASH MP4 demuxing, pure-Rust Vulkan allocator
  (removing `vk-mem`/C++), AAC audio via Symphonia + ALSA, mpv-compatible JSON
  IPC, pause/shared-clock/hot-`loadfile` playback, buffer/object lifecycle
  fixes, `wl_shm` + AVX2 fallback for compositors without NV12 DMA-BUF
  (Hyprland/NVIDIA), and `HOST_CACHED` CPU readback tuning.

## Reference implementations

### waywallen

- **Repository:** https://github.com/waywallen/waywallen
- **License:** MIT
- **What we used:** Reference for the `zwlr_layer_shell_v1` background-surface
  client and the Vulkan DMA-BUF export approach. Upstream `nvpaper`'s Wayland
  layer-shell client was adapted from waywallen's implementation and its
  `bridge/src/pool_vulkan.c` / `waywallen_renderer.rs` export path.

### gpu-video (Smelter)

- **Repository:** https://github.com/software-mansion/smelter
- **Crate:** `gpu-video` 0.4.0
- **Authors:** Software Mansion
- **License:** MIT (see `vendor/gpu-video/LICENSE`)
- **What we used:** The vendored `vendor/gpu-video/` fork under this repository
  for Vulkan-Video H.264 decode/encode infrastructure, extended with NV12
  DMA-BUF export and a pure-Rust Vulkan memory allocator. Smelter is a video
  composition tool by Software Mansion.

### mpvpaper

- **Repository:** https://github.com/GhostNaN/mpvpaper
- **Author:** GhostNaN and contributors
- **License:** GPL-3.0
- **What we used:** The original video-wallpaper daemon for wlroots Wayland
  compositors. It is **not linked into `nvpaper`**. The companion
  `omarchy-videobg` plugin bundles a prebuilt `bin/mpvpaper` binary as a legacy
  fallback; its GPL-3.0 license is included there at `bin/MPVPAPER-LICENSE`.
  The plugin's default renderer is the pure-Rust `nvpaper` binary.

### Omarchy

- **Repository / project:** https://github.com/basecamp/omarchy and
  Omarchy Shell
- **What we used:** The desktop shell/plugin host and OWE wallpaper engine
  integration for the companion plugin. This renderer itself is a generic
  wlroots-compatible layer-shell client.

## Rust crates & external tools

`nvpaper` depends on the Rust ecosystem: `wayland-client`,
`wayland-protocols`, `wayland-protocols-wlr`, `ureq`, `rustls`/`ring`,
`symphonia`, `alsa`, `ash`, `mp4`, `matroska-demuxer`, `rustix`,
`signal-hook`, `serde_json`, `anyhow`, `log`, `env_logger`, and transitive
crates listed in `Cargo.lock`. Each retains its own license.

The companion plugin uses `serde_json` and `libc` in its helper binary and
calls external `yt-dlp`, `curl`, `ffmpeg` (optional/local re-encoding), and
PipeWire/ALSA at runtime, plus Omarchy shell commands.

## License summary

| Component | License | Location |
|---|---|---|
| `videobg-pure` / `nvpaper` (this repo) | MIT | [LICENSE](LICENSE) |
| Upstream `nvpaper` | MIT | This repo preserves upstream attribution |
| `vendor/gpu-video` | MIT | `vendor/gpu-video/LICENSE` |
| Companion `omarchy-videobg` plugin | MIT | Its `LICENSE` file |
| Bundled `bin/mpvpaper` (plugin only) | GPL-3.0 | Plugin `bin/MPVPAPER-LICENSE` |

If you redistribute a build containing the bundled `bin/mpvpaper`, comply with
GPL-3.0 and make the corresponding mpvpaper source available from its upstream
repository (including any local modifications).
