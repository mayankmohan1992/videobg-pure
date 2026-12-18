//! nvpaper — a minimal pure-Rust video wallpaper for niri and other
//! `zwlr_layer_shell_v1` compositors. Decodes H.264 with Vulkan-Video and
//! presents each frame to the compositor as a zero-copy DMA-BUF.
//!
//! The media stack is pure Rust: HTTP Range streaming (ureq + rustls), lazy
//! MP4/MKV demuxing (mp4 / matroska-demuxer), Vulkan-Video H.264 decode
//! (vendored gpu-video with a pure-Rust Vulkan allocator), optional AAC audio
//! (symphonia), and an mpv-compatible IPC subset.

mod audio;
mod control;
mod decode;
mod frame;
mod ipc;
mod net;
mod player;
mod wayland;

use std::path::PathBuf;

use anyhow::{bail, Result};

use crate::control::Shared;
use crate::decode::GpuPref;
use crate::frame::Fit;
use crate::net::{Headers, MediaInput};
use crate::player::PlayerConfig;

struct Args {
    video: Option<String>,
    fit: Fit,
    /// GPU to run Vulkan-Video decode on.
    decode: GpuPref,
    /// GPU the compositor imports/composites on (Auto = learn from dmabuf feedback).
    render: GpuPref,
    loop_video: bool,
    test: bool,
    probe: bool,
    fps: Option<f64>,
    /// Output connector names to paint (empty = all outputs).
    outputs: Vec<String>,
    /// Force LINEAR + host-visible export even on the same GPU (A/B or fallback).
    linear: bool,
    /// Verbose logging (per-frame stats); off by default for production.
    verbose: bool,
    ipc_socket: Option<PathBuf>,
    mute: bool,
    pause: bool,
    user_agent: Option<String>,
    header_lines: Vec<String>,
}

fn usage() -> ! {
    eprintln!(
        "nvpaper — minimal H.264 video wallpaper (dma-buf zero-copy) for niri / wlr-layer-shell\n\
         \n\
         USAGE:\n\
         \x20 nvpaper <VIDEO.mp4 | URL> [options]\n\
         \n\
         OPTIONS:\n\
         \x20 --fit <cover|stretch>   how to map the video onto each output (default: cover)\n\
         \x20 -o, --output <NAME>     only paint these outputs (connector name, e.g. HDMI-A-1;\n\
         \x20                         repeatable or comma-separated; default: all outputs)\n\
         \x20 --gpu, --decode <auto|nvidia|amd|intel|NODE>  GPU to decode on (default: auto =\n\
         \x20                         the compositor's GPU);  NODE = a DRM render node, e.g.\n\
         \x20                         /dev/dri/renderD129 or renderD129\n\
         \x20 --render <auto|nvidia|amd|intel|NODE>  GPU the compositor imports/composites on\n\
         \x20                         (default: auto = learned from dmabuf feedback)\n\
         \x20 --fps <N>               override playback rate (use a low value to test gently)\n\
         \x20 --linear                force LINEAR export even on the same GPU\n\
         \x20 --no-loop               play once instead of looping\n\
         \x20 --test                  show a solid-color test buffer (no video)\n\
         \x20 --probe                 demux/print stream info (first packets) and exit\n\
         \x20 --input-ipc-server <PATH>  mpv-compatible JSON IPC socket for control\n\
         \x20 --mute[=yes|no]         start muted (audio is only opened when unmuted)\n\
         \x20 --pause                 start paused\n\
         \x20 --user-agent <UA>       User-Agent for HTTP(S) streaming\n\
         \x20 --header \"Name: val\"    extra HTTP header for HTTP(S) streaming (repeatable)\n\
         \x20 -v, --verbose           verbose logging (per-frame fps/latency; quiet by default)\n\
         \x20 -h, --help\n\
         \n\
         NOTE: H.264 video only (Vulkan-Video); optional AAC audio (symphonia)."
    );
    std::process::exit(2);
}

fn parse_bool_arg(v: &str) -> Option<bool> {
    match v.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

fn parse_args() -> Result<Args> {
    let mut args = Args {
        video: None,
        fit: Fit::Cover,
        decode: GpuPref::Auto,
        render: GpuPref::Auto,
        loop_video: true,
        test: false,
        probe: false,
        fps: None,
        outputs: Vec::new(),
        linear: false,
        verbose: false,
        ipc_socket: None,
        mute: false,
        pause: false,
        user_agent: None,
        header_lines: Vec::new(),
    };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "-h" | "--help" => usage(),
            "--no-loop" => args.loop_video = false,
            "--test" => args.test = true,
            "--probe" => args.probe = true,
            "--linear" => args.linear = true,
            "-v" | "--verbose" => args.verbose = true,
            "--mute" => args.mute = true,
            "--pause" => args.pause = true,
            "--fit" => {
                let v = it.next().unwrap_or_default();
                args.fit = Fit::parse(&v).unwrap_or_else(|| {
                    eprintln!("invalid --fit '{v}' (expected cover|stretch)");
                    usage()
                });
            }
            "--gpu" | "--decode" => {
                let v = it.next().unwrap_or_default();
                args.decode = GpuPref::parse(&v).unwrap_or_else(|e| {
                    eprintln!("{e}");
                    usage()
                });
            }
            "--render" => {
                let v = it.next().unwrap_or_default();
                args.render = GpuPref::parse(&v).unwrap_or_else(|e| {
                    eprintln!("{e}");
                    usage()
                });
            }
            "--fps" => {
                let v = it.next().unwrap_or_default();
                args.fps = Some(v.parse().unwrap_or_else(|_| {
                    eprintln!("invalid --fps '{v}' (expected a number)");
                    usage()
                }));
            }
            "--input-ipc-server" | "--ipc-socket" => {
                let v = it.next().unwrap_or_else(|| {
                    eprintln!("{arg} requires a socket path");
                    usage()
                });
                args.ipc_socket = Some(PathBuf::from(v));
            }
            "--user-agent" => {
                args.user_agent = Some(it.next().unwrap_or_default());
            }
            "--header" => {
                let v = it.next().unwrap_or_else(|| {
                    eprintln!("--header requires \"Name: value\"");
                    usage()
                });
                args.header_lines.push(v);
            }
            "--output" | "-o" => {
                let v = it.next().unwrap_or_else(|| {
                    eprintln!("--output requires a connector name (e.g. HDMI-A-1)");
                    usage()
                });
                args.outputs.extend(
                    v.split(',')
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty()),
                );
            }
            other if other.starts_with("--mute=") => {
                let v = &other["--mute=".len()..];
                args.mute = parse_bool_arg(v).unwrap_or_else(|| {
                    eprintln!("invalid --mute '{v}' (expected yes|no)");
                    usage()
                });
            }
            other if other.starts_with("--pause=") => {
                let v = &other["--pause=".len()..];
                args.pause = parse_bool_arg(v).unwrap_or_else(|| {
                    eprintln!("invalid --pause '{v}' (expected yes|no)");
                    usage()
                });
            }
            other if other.starts_with("--input-ipc-server=") => {
                args.ipc_socket = Some(PathBuf::from(&other["--input-ipc-server=".len()..]));
            }
            other if other.starts_with("--fit=") => {
                let v = &other["--fit=".len()..];
                args.fit = Fit::parse(v).unwrap_or_else(|| {
                    eprintln!("invalid --fit '{v}' (expected cover|stretch)");
                    usage()
                });
            }
            other if other.starts_with("--fps=") => {
                let v = &other["--fps=".len()..];
                args.fps = Some(v.parse().unwrap_or_else(|_| {
                    eprintln!("invalid --fps '{v}' (expected a number)");
                    usage()
                }));
            }
            other if other.starts_with('-') => {
                eprintln!("unknown option: {other}");
                usage();
            }
            other => {
                if args.video.is_some() {
                    eprintln!("unexpected extra argument: {other}");
                    usage();
                }
                args.video = Some(other.to_string());
            }
        }
        let _ = &mut it;
    }
    Ok(args)
}

fn main() -> Result<()> {
    let args = parse_args()?;
    // Quiet by default (startup milestones only); --verbose adds per-frame stats.
    // RUST_LOG still overrides either way.
    let level = if args.verbose { "debug" } else { "info" };
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or(level))
        .filter_module("h264_reader", log::LevelFilter::Off)
        .filter_module("symphonia_core::formats::probe", log::LevelFilter::Off)
        .filter_module("symphonia_format_isomp4", log::LevelFilter::Off)
        .init();

    let mut headers = Headers::default();
    if let Some(ua) = &args.user_agent {
        headers.set_user_agent(ua.clone());
    }
    if !args.header_lines.is_empty() {
        headers.set_fields(&args.header_lines);
    }

    if args.probe {
        let Some(video) = args.video.clone() else {
            bail!("--probe requires a video file or URL");
        };
        let input = MediaInput::open(&video, &headers)?;
        let (info, mut demuxer) = decode::demux::Demuxer::open(&input)?;
        println!(
            "H.264 {}x{}  duration {:.2}s  ~{:.1} fps  params {} bytes  samples {}",
            info.width,
            info.height,
            info.duration_ns as f64 / 1e9,
            1e9 / info.frame_duration_ns.max(1) as f64,
            info.params.len(),
            info.packet_count,
        );
        let mut n = 0usize;
        let mut bytes = 0usize;
        while n < 10 {
            match demuxer.next_packet()? {
                Some(p) => {
                    n += 1;
                    bytes += p.data.len();
                }
                None => break,
            }
        }
        println!("read {n} packets ({bytes} bytes)");
        return Ok(());
    }

    let mut wl = wayland::connect(args.fit, args.outputs.clone())?;

    // Test mode: show a solid color through wl_shm (validates the Wayland
    // layer surface/input path without needing GPU decode).
    if args.test {
        log::info!("test mode: presenting solid-color wl_shm buffer");
        wl.app.present_solid(64, 64, [140, 115, 0, 255], 0);
        loop {
            wl.queue.blocking_dispatch(&mut wl.app)?;
        }
    }

    let Some(video) = args.video.clone() else {
        eprintln!("error: a video file or URL is required (or pass --test)\n");
        usage();
    };

    // NV12 is what the Vulkan-Video decoder exports; pass the compositor's
    // advertised NV12 modifiers so a same-GPU run can pick a tiled layout.
    let nv12_modifiers = wl.app.modifiers_for(0x3231_564e);
    let compositor_node = wl.app.main_device;
    let cfg = PlayerConfig {
        decode: args.decode,
        render: args.render,
        compositor_node,
        nv12_modifiers,
        force_linear: args.linear,
        loop_video: args.loop_video,
        fps_override: args.fps,
        ipc_socket: args.ipc_socket.clone(),
    };

    let shared = Shared::new(
        video.clone(),
        args.pause,
        args.mute,
        headers.clone(),
        1,
    );
    let source = player::open_initial(&video, &headers, &cfg, 1)?;
    shared.mark_loaded(source.duration_ns);

    player::run(wl, source, shared, cfg)
}
