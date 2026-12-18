//! nvpaper — a minimal pure-Rust video wallpaper for niri and other
//! `zwlr_layer_shell_v1` compositors. Decodes H.264 with Vulkan-Video and
//! presents each frame to the compositor as a zero-copy DMA-BUF.

mod decode;
mod frame;
mod gpu;
mod player;
mod wayland;

use std::path::PathBuf;

use anyhow::{bail, Result};

use crate::decode::{GpuPref, VideoSource};
use crate::frame::Fit;

struct Args {
    video: Option<PathBuf>,
    fit: Fit,
    /// GPU to run Vulkan-Video decode on.
    decode: GpuPref,
    /// GPU the compositor imports/composites on (Auto = learn from dmabuf feedback).
    render: GpuPref,
    loop_video: bool,
    test: bool,
    fps: Option<f64>,
    /// Output connector names to paint (empty = all outputs).
    outputs: Vec<String>,
    /// Force LINEAR + host-visible export even on the same GPU (A/B or fallback).
    linear: bool,
    /// Verbose logging (per-frame stats); off by default for production.
    verbose: bool,
}

fn usage() -> ! {
    eprintln!(
        "nvpaper — minimal H.264 video wallpaper (dma-buf zero-copy) for niri / wlr-layer-shell\n\
         \n\
         USAGE:\n\
         \x20 nvpaper <VIDEO.mp4> [options]\n\
         \n\
         OPTIONS:\n\
         \x20 --fit <cover|stretch>   how to map the video onto each output (default: cover)\n\
         \x20 -o, --output <NAME>     only paint these outputs (connector name, e.g. HDMI-A-1;\n\
         \x20                         repeatable or comma-separated; default: all outputs)\n\
         \x20 --gpu, --decode <auto|nvidia|amd|intel|NODE>  GPU to decode on (default: auto =\n\
         \x20                         the compositor's GPU);  NODE = a DRM render node, e.g.\n\
         \x20                         /dev/dri/renderD129 or renderD129\n\
         \x20 --render <auto|nvidia|amd|intel|NODE>  GPU the compositor imports/composites on\n\
         \x20                         (default: auto = learned from dmabuf feedback). Override when\n\
         \x20                         feedback is missing or names the wrong node, to force the\n\
         \x20                         same-GPU tiled path (decode==render) or cross-GPU LINEAR path\n\
         \x20 --fps <N>               override playback rate (use a low value to test gently)\n\
         \x20 --linear                force LINEAR export even on the same GPU (A/B test or fallback)\n\
         \x20 --no-loop               play once instead of looping\n\
         \x20 --test                  show a solid-color test buffer (no video) to validate the path\n\
         \x20 -v, --verbose           verbose logging (per-frame fps/latency; quiet by default)\n\
         \x20 -h, --help\n\
         \n\
         NOTE: only H.264 is supported (the limit of pure-Rust Vulkan-Video decode)."
    );
    std::process::exit(2);
}

fn parse_args() -> Result<Args> {
    let mut args = Args {
        video: None,
        fit: Fit::Cover,
        decode: GpuPref::Auto,
        render: GpuPref::Auto,
        loop_video: true,
        test: false,
        fps: None,
        outputs: Vec::new(),
        linear: false,
        verbose: false,
    };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "-h" | "--help" => usage(),
            "--no-loop" => args.loop_video = false,
            "--test" => args.test = true,
            "--linear" => args.linear = true,
            "-v" | "--verbose" => args.verbose = true,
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
            "--output" | "-o" => {
                let v = it.next().unwrap_or_else(|| {
                    eprintln!("--output requires a connector name (e.g. HDMI-A-1)");
                    usage()
                });
                // Allow comma-separated lists too.
                args.outputs.extend(v.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()));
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
                args.video = Some(PathBuf::from(other));
            }
        }
    }
    Ok(args)
}

fn main() -> Result<()> {
    let args = parse_args()?;
    // Quiet by default (startup milestones only); --verbose adds per-frame stats.
    // RUST_LOG still overrides either way.
    let level = if args.verbose { "debug" } else { "info" };
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or(level)).init();

    let mut wl = wayland::connect(args.fit, args.outputs.clone())?;

    // Test mode: show a solid color (validates Wayland + dma-buf without decode).
    // The solid buffer is allocated on the render device (where the compositor
    // imports it), so `--render` overrides which GPU exports it.
    if args.test {
        let render_node = decode::render_node_for(args.render, wl.app.main_device)?;
        let gpu = gpu::Gpu::open(render_node)?;
        let frame = gpu.export_solid(64, 64, [0.0, 0.45, 0.55, 1.0])?;
        log::info!("test mode: presenting solid-color dma-buf");
        wl.app.present(Box::new(frame));
        loop {
            wl.queue.blocking_dispatch(&mut wl.app)?;
        }
    }

    let Some(video) = args.video.clone() else {
        eprintln!("error: a video file is required (or pass --test)\n");
        usage();
    };
    if !video.exists() {
        bail!("video file not found: {}", video.display());
    }

    // NV12 is what the Vulkan-Video decoder exports; pass the compositor's
    // advertised NV12 modifiers so a same-GPU run can pick a tiled layout.
    let nv12_modifiers = wl.app.modifiers_for(0x3231_564e);
    let mut source = VideoSource::open(
        &video,
        args.decode,
        args.render,
        wl.app.main_device,
        nv12_modifiers,
        args.linear,
        args.loop_video,
    )?;
    if let Some(fps) = args.fps {
        if fps > 0.0 {
            source.frame_period = std::time::Duration::from_secs_f64(1.0 / fps);
        }
    }
    log::info!(
        "decoding on {} (drm {:?}) → render device drm {:?}; video {}x{}, ~{:.1} fps, fit={:?}{}",
        source.gpu_name,
        source.gpu_node,
        source.render_node,
        source.width,
        source.height,
        1.0 / source.frame_period.as_secs_f64(),
        args.fit,
        if source.gpu_node.is_some() && source.gpu_node == source.render_node {
            " [same-GPU]"
        } else {
            " [cross-GPU: LINEAR]"
        },
    );

    player::run(wl, source)
}
