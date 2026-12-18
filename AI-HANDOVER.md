# AI handover — videobg-pure spike

Read `SPEC.md` first. This file records exact facts/tests/commands from the
2026-12-18 spike so a fresh agent can continue without re-discovering them.

## Where things are

- Project: `~/Projects/videobg-pure` (source + vendored `gpu-video`, built from
  https://github.com/Yurzi/nvpaper at 2026-12-18; MIT; `README.md` is upstream).
- Working plugin (untouched by this project): `~/.config/omarchy/plugins/mayank.videobg`,
  git HEAD `dcf4117`. Plugin helpers are Rust (`helper/`, 3 copies in `bin/`:
  `videobg`, `youtube`, `stream` — validator rejects symlinks).
- Plugin's renderer today: `bin/mpvpaper` (C, 130 KB) + system libmpv 2.6.0.
- Test video used: `~/.cache/videobg/youtube/IfbJEgHzgig.mp4` (1280x720 H.264,
  15 MB) and `oqO3t7AroXE.mp4` (48 MB). Screenshot/vision-tested picker earlier.

## Environment facts

- Hyprland/Wayland: `WAYLAND_DISPLAY=wayland-1`, `XDG_RUNTIME_DIR=/run/user/1000`;
  compositor render device from dmabuf feedback = DRM (226,129) = NVIDIA RTX 5050.
- Hybrid GPUs: `/dev/dri/renderD128` amdgpu (AMD Raphael 610M),
  `/dev/dri/renderD129` nvidia (RTX 5050). `hyprctl monitors`: single `HDMI-A-1 1920x1080`.
- Installed: rustc/cargo 1.99.1, mpv 0.42.0/libmpv 2.6.0, ffmpeg, yt-dlp,
  libvulkan, C++ toolchain, `pw-cat`/`pw-play`, PipeWire 1.6.12 headers,
  ALSA 1.2.16.1 headers. `bin/mpvpaper` was compiled from upstream GhostNaN
  mpvpaper (`src/main.c` 1524 lines + holder.c 588; includes the glFenceSync→NULL
  workaround and `mpv_render_context_report_swap`).
- Build nvpaper: `cargo build --release` ~20 s; binary 4.2 MB.
- Run tests only with `--gpu amd` for safety (decodes on iGPU, crosses LINEAR
  dma-buf to NVIDIA compositor). `--gpu nvidia` works but decodes on compositor
  GPU (fault could take session down — see upstream Safety section).

## Measured numbers (this machine)

Sandbox mpvpaper (local 48 MB MP4, `--cache=yes --ao=null --hwdec=auto-safe`,
`--demuxer-max-bytes=X --demuxer-max-back-bytes=Y`, 5 s after spawn):
- 64/16 MiB: RSS 424.7 MB, PSS 255.5, anon 150.7
- 32/8: 395.1 / 226.0 / 121.3
- 16/4: 378.4 / 209.4 / 104.6
- 8/2: 370.1 / 201.0 / 96.2
- 4/1: 365.6 / 196.5 / 91.8
hwdec comparison (16/4): nvdec RSS 377.5/PSS 208.5 (hwdec-current=nvdec);
vaapi/vulkan/vdpau/drm fell back to `no` (RSS 412.8 / PSS 241.9). Keep
`--hwdec=auto-safe` (selects nvdec here). `--hwdec-extra-frames=1` made no
difference. Cache is the real lever (the old default 64 MB filled on live
streams; cache16 drops live RSS 463→~391 at 26 s, still creeping ~1–2 MB/min
to ~431 MB later).

nvpaper (same 720p H.264, 60 fps default, `--gpu amd`, 5 s):
RSS 126.9 MB, PSS 48.9 MB, anon 34.1 MB. Earlier 10 fps test: amd RSS 130.5 /
PSS 52.6 / anon 34.2; nvidia RSS 219.8 / PSS 101.9 / anon 46.4. `--test` mode
worked (solid dma-buf). Log line shows `compositor render device ... (226,129)`,
`decoding on AMD ... (226,128) → render device (226,129) [cross-GPU: LINEAR]`,
`first frame 1280x720 exported`.

## Plugin integration facts (from `helper/src/stream.rs` of the plugin)

- Socket: `/run/user/1000/videobg-mpv-1000.sock`; pidfile
  `~/.local/state/omarchy/videobg/stream.pid`; current video
  `~/.local/state/omarchy/videobg/stream-current.json`; log `stream.log`.
- `stream start <vid> <muted 0/1> <paused 0/1>` resolves via yt-dlp format:
  `bestvideo[height<=H][ext=mp4][vcodec^=avc1]+bestaudio[ext=m4a]/...`
  → usually separate video + audio URLs with custom headers. It warms URLs via
  `curl -r 0-1023` (fresh googlevideo URLs 403 for ~1.5–3 s; warm deadline 7 s,
  poll 0.12 s), then spawns `bin/mpvpaper -p -a full -o "<options>" ALL <videoUrl>`.
  Options include `--input-ipc-server=... --mute=yes --hwdec=auto-safe
  --loop-file=inf --ytdl=no --no-osc --no-osd-bar --osd-level=0
  --resume-playback=no --save-position-on-quit=no --msg-level=all=warn
  --demuxer-max-bytes=16MiB --demuxer-max-back-bytes=4MiB --user-agent=...
  --http-header-fields="...escaped..."`.
- After load: `apply_http_headers` sets mpv user-agent/http-header-fields via IPC;
  `wait_loaded` polls `path`/`duration`/`time-pos`; `add_audio_track` sends
  `["audio-add", audioUrl]` and waits for selected audio in `track-list`;
  `apply_controls` sets mute/pause. Reuse path: `loadfile <url> replace` on
  existing process (wait_loaded with path check). QML detects end-of-video by
  time-pos wrap (poll every ~1.8 s) for playlist auto-advance; `stream status`
  returns running/ipc/pid/videoId/path/time_pos/duration/paused/muted/background.
- nvpaper gaps to close: `demux.rs` reads whole file to `Vec<Packet>`
  (no streaming); H.264 only; no audio; no IPC; args are file path only; no
  headers/UA; per-frame exportable image allocation (upstream TODO).

## Suggested next steps

1. Fork nvpaper demux to lazy sample reading (`mp4` crate over a block-cached
   `Read+Seek` RangeSource); test on local 48 MB file (RSS must stay flat) then
   on a live googlevideo URL with headers.
2. Add minimal mpv IPC server; temporarily feed a local file; run plugin's
   `bin/stream status` against it for compatibility.
3. Add AAC audio via Symphonia + PipeWire/ALSA; verify unmute and pause/resume.
4. Only then add `streamRenderer` config to plugin and test full flows
   (enable/disable, switch, auto-advance, pause/mute, QML picker screenshot).
5. Keep mpvpaper path as default/fallback until all of 1–3 pass.
