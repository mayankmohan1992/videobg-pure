//! H.264 video source: demux a file/URL, decode each access unit on the GPU
//! via the vendored Vulkan-Video decoder, and hand out frames either as
//! zero-copy NV12 dma-bufs (when the compositor supports them) or as CPU NV12
//! frames for wl_shm presentation (fallback for compositors that only accept
//! RGB dma-bufs with vendor modifiers). Loops seamlessly for wallpaper playback.

use std::collections::VecDeque;
use std::os::fd::{AsFd, BorrowedFd};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, bail, Result};
use gpu_video::parameters::{DecoderParameters, VulkanDeviceDescriptor};
use gpu_video::{
    BytesDecoder, DecoderError, DmabufDecoder, DmabufExportConfig, DmabufFrame as GvFrame,
    EncodedInputChunk, VulkanDevice, VulkanInstance,
};

use crate::decode::demux::{Demuxer, StreamInfo};
use crate::frame::{DmabufImage, Plane};
use crate::net::{Headers, MediaInput};

const VENDOR_NVIDIA: u32 = 0x10DE;
const VENDOR_AMD: u32 = 0x1002;
const VENDOR_INTEL: u32 = 0x8086;

/// Which GPU to decode on.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum GpuPref {
    /// Prefer the GPU the compositor composites on (same-device zero-copy), else any.
    Auto,
    Nvidia,
    Amd,
    Intel,
    /// A specific DRM render node, e.g. `/dev/dri/renderD129` — lets you pick one
    /// GPU among several of the same vendor.
    Node { major: u32, minor: u32 },
}

impl GpuPref {
    pub fn parse(s: &str) -> Result<GpuPref, String> {
        match s.to_ascii_lowercase().as_str() {
            "auto" => return Ok(GpuPref::Auto),
            "nvidia" | "nv" => return Ok(GpuPref::Nvidia),
            "amd" | "radeon" => return Ok(GpuPref::Amd),
            "intel" => return Ok(GpuPref::Intel),
            _ => {}
        }
        // Otherwise treat it as a DRM render node: an absolute path, or a bare
        // node name like "renderD129" (resolved under /dev/dri).
        use std::os::unix::fs::MetadataExt;
        let path = if s.starts_with('/') {
            std::path::PathBuf::from(s)
        } else {
            std::path::Path::new("/dev/dri").join(s)
        };
        let meta = std::fs::metadata(&path).map_err(|e| {
            format!(
                "'{s}': not one of auto|nvidia|amd|intel, and not a DRM node ({}: {e})",
                path.display()
            )
        })?;
        let (major, minor) = rdev_major_minor(meta.rdev());
        Ok(GpuPref::Node { major, minor })
    }

    /// True if this preference selects the device with the given DRM node and
    /// vendor. `Auto` is context-dependent (resolved by the caller) and never
    /// matches here.
    fn selects(self, node: Option<(u32, u32)>, vendor: u32) -> bool {
        match self {
            GpuPref::Auto => false,
            GpuPref::Nvidia => vendor == VENDOR_NVIDIA,
            GpuPref::Amd => vendor == VENDOR_AMD,
            GpuPref::Intel => vendor == VENDOR_INTEL,
            GpuPref::Node { major, minor } => node == Some((major, minor)),
        }
    }
}

/// Decode (major, minor) from a device's rdev (glibc `gnu_dev_*` encoding).
fn rdev_major_minor(rdev: u64) -> (u32, u32) {
    let major = (((rdev >> 8) & 0xfff) | ((rdev >> 32) & !0xfff_u64)) as u32;
    let minor = ((rdev & 0xff) | ((rdev >> 12) & !0xff_u64)) as u32;
    (major, minor)
}

/// A decoded frame backed by a dma-buf.
pub struct DmabufVideoFrame {
    inner: GvFrame,
    #[allow(dead_code)]
    pts_ns: Option<u64>,
    generation: u64,
}

impl DmabufImage for DmabufVideoFrame {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.inner.fd.as_fd()
    }
    fn width(&self) -> u32 {
        self.inner.width
    }
    fn height(&self) -> u32 {
        self.inner.height
    }
    fn fourcc(&self) -> u32 {
        self.inner.fourcc
    }
    fn modifier(&self) -> u64 {
        self.inner.modifier
    }
    fn planes(&self) -> Vec<Plane> {
        self.inner
            .planes
            .iter()
            .map(|p| Plane { offset: p.offset as u32, stride: p.row_pitch as u32 })
            .collect()
    }
    fn generation(&self) -> u64 {
        self.generation
    }
}

/// A decoded NV12 frame downloaded to CPU memory for wl_shm presentation.
pub struct CpuVideoFrame {
    pub width: u32,
    pub height: u32,
    pub nv12: Vec<u8>,
    pub generation: u64,
    #[allow(dead_code)]
    pub pts_ns: Option<u64>,
}

/// A decoded frame ready to present.
pub enum VideoFrame {
    Dmabuf(DmabufVideoFrame),
    Cpu(CpuVideoFrame),
}

impl VideoFrame {
    pub fn generation(&self) -> u64 {
        match self {
            VideoFrame::Dmabuf(f) => f.generation,
            VideoFrame::Cpu(f) => f.generation,
        }
    }
}

enum DecodePayload {
    Dmabuf(GvFrame),
    Cpu { width: u32, height: u32, nv12: Vec<u8> },
}

enum Decoder {
    Dmabuf(DmabufDecoder),
    Cpu(BytesDecoder),
}

pub struct VideoSource {
    // Kept alive so the device/decoder remain valid.
    _instance: Arc<VulkanInstance>,
    decoder: Decoder,
    demuxer: Demuxer,
    pending: VecDeque<(DecodePayload, Option<u64>)>,
    loop_video: bool,
    /// SPS/PPS are fed to the decoder once; re-feeding them would force an
    /// expensive session-parameter rebuild on every loop.
    params_fed: bool,
    /// The decoder has been flushed at true EOF.
    flushed: bool,
    /// Guard against a stream that never produces frames.
    starved: usize,
    generation: u64,
    info: StreamInfo,

    pub width: u32,
    pub height: u32,
    pub frame_period: Duration,
    /// Media duration in nanoseconds (0 if unknown).
    pub duration_ns: u64,
    /// Local input path whose container may also carry an AAC audio track.
    pub auto_audio: Option<String>,
    /// DRM render node of the GPU we decode on.
    pub gpu_node: Option<(u32, u32)>,
    /// DRM render node of the GPU the compositor imports/composites on (from
    /// dmabuf feedback, or forced via `--render`). Same as `gpu_node` ⇒ same-GPU.
    pub render_node: Option<(u32, u32)>,
    pub gpu_name: String,
}

impl VideoSource {
    #[allow(clippy::too_many_arguments)]
    pub fn open(
        input: &MediaInput,
        headers: &Headers,
        decode: GpuPref,
        render: GpuPref,
        compositor_node: Option<(u32, u32)>,
        compositor_modifiers: Vec<u64>,
        force_linear: bool,
        loop_video: bool,
        generation: u64,
    ) -> Result<VideoSource> {
        let _ = headers;
        let (info, demuxer) = Demuxer::open(input)?;

        let instance =
            VulkanInstance::new().map_err(|e| anyhow!("create Vulkan instance: {e}"))?;

        // Enumerate every adapter up front: we pick the decode device from this
        // list and separately resolve the render device (`--render`) against it.
        let adapters: Vec<_> = instance
            .iter_adapters()
            .map_err(|e| anyhow!("enumerate Vulkan adapters: {e}"))?
            .collect();
        let available: Vec<(Option<(u32, u32)>, u32)> =
            adapters.iter().map(|a| (a.drm_render_node(), a.vendor_id())).collect();

        // Pick the decode device by preference. `Auto` prefers the compositor's
        // GPU (same-device zero-copy) and is best-effort (falls back to the first
        // device); an explicit vendor or render node must hit — never silently
        // use another GPU.
        let decode_idx = available
            .iter()
            .position(|&(node, vendor)| match decode {
                GpuPref::Auto => compositor_node.is_some() && node == compositor_node,
                other => other.selects(node, vendor),
            })
            .or(match decode {
                GpuPref::Auto if !available.is_empty() => Some(0),
                _ => None,
            })
            .ok_or_else(|| {
                anyhow!(
                    "no GPU matched --gpu {decode:?}; available: [{}]",
                    describe_adapters(&available)
                )
            })?;

        // Resolve the render/compositor device the decoded frame is imported on:
        // dmabuf feedback by default, or whatever `--render` forces.
        let render_node = resolve_render_node(&available, render, compositor_node)?;

        let (gpu_node, gpu_vendor) = available[decode_idx];
        let gpu_name = vendor_name(gpu_vendor);

        // Same-GPU as the render device → negotiate a tiled modifier in device-local
        // memory (much cheaper for the compositor to sample, esp. on a weak iGPU).
        // Cross-GPU (or --linear) → LINEAR + host-visible (importable by any GPU).
        let same_gpu = gpu_node.is_some() && gpu_node == render_node;
        let use_tiled = same_gpu && !force_linear;
        let need_linear = !same_gpu || force_linear;
        let can_dmabuf = !compositor_modifiers.is_empty()
            && (!need_linear || compositor_modifiers.contains(&0));
        let export = DmabufExportConfig {
            modifiers: if use_tiled { compositor_modifiers } else { Vec::new() },
            prefer_device_local: use_tiled,
        };

        // Take the chosen adapter out of the list (dropping the rest releases
        // their borrows of `instance`) and bring up the decode device on it.
        let adapter = adapters
            .into_iter()
            .nth(decode_idx)
            .expect("decode_idx is a valid index into the enumerated adapters");
        let device: Arc<VulkanDevice> = adapter
            .create_device(&VulkanDeviceDescriptor::default())
            .map_err(|e| anyhow!("create Vulkan device: {e}"))?;
        let decoder = if can_dmabuf {
            Decoder::Dmabuf(
                device
                    .create_dmabuf_decoder_h264(DecoderParameters::default(), export)
                    .map_err(|e| {
                        anyhow!("create H.264 Vulkan-Video decoder: {e} (does this GPU support H.264 Vulkan decode?)")
                    })?,
            )
        } else {
            log::info!(
                "compositor advertises no usable NV12 dma-buf modifier; presenting via wl_shm"
            );
            Decoder::Cpu(
                device
                    .create_bytes_decoder_h264(DecoderParameters::default())
                    .map_err(|e| {
                        anyhow!("create H.264 Vulkan-Video decoder (CPU output): {e} (does this GPU support H.264 Vulkan decode?)")
                    })?,
            )
        };

        let frame_period = Duration::from_nanos(info.frame_duration_ns.max(1));
        let (width, height, duration_ns) = (info.width, info.height, info.duration_ns);
        let auto_audio = match input {
            MediaInput::Local(path) => Some(path.to_string_lossy().into_owned()),
            MediaInput::Http(_) => None,
        };

        Ok(VideoSource {
            _instance: instance,
            decoder,
            demuxer,
            pending: VecDeque::new(),
            loop_video,
            params_fed: false,
            flushed: false,
            starved: 0,
            generation,
            width,
            height,
            frame_period,
            duration_ns,
            auto_audio,
            info: info,
            gpu_node,
            render_node,
            gpu_name,
        })
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    fn decode_chunk(
        &mut self,
        chunk: EncodedInputChunk<'_>,
    ) -> std::result::Result<Vec<(DecodePayload, Option<u64>)>, DecoderError> {
        match &mut self.decoder {
            Decoder::Dmabuf(d) => Ok(d
                .decode(chunk)?
                .into_iter()
                .map(|of| (DecodePayload::Dmabuf(of.data), of.metadata.pts))
                .collect()),
            Decoder::Cpu(d) => Ok(d
                .decode(chunk)?
                .into_iter()
                .map(|of| {
                    let r = of.data;
                    (
                        DecodePayload::Cpu {
                            width: r.width,
                            height: r.height,
                            nv12: r.frame,
                        },
                        of.metadata.pts,
                    )
                })
                .collect()),
        }
    }

    fn flush_decoder(
        &mut self,
    ) -> std::result::Result<Vec<(DecodePayload, Option<u64>)>, DecoderError> {
        match &mut self.decoder {
            Decoder::Dmabuf(d) => Ok(d
                .flush()?
                .into_iter()
                .map(|of| (DecodePayload::Dmabuf(of.data), of.metadata.pts))
                .collect()),
            Decoder::Cpu(d) => Ok(d
                .flush()?
                .into_iter()
                .map(|of| {
                    let r = of.data;
                    (
                        DecodePayload::Cpu {
                            width: r.width,
                            height: r.height,
                            nv12: r.frame,
                        },
                        of.metadata.pts,
                    )
                })
                .collect()),
        }
    }

    /// Decode and return the next display-order frame, looping at EOF if enabled.
    pub fn next_frame(&mut self) -> Result<Option<VideoFrame>> {
        loop {
            if let Some((payload, pts)) = self.pending.pop_front() {
                self.starved = 0;
                let frame = match payload {
                    DecodePayload::Dmabuf(inner) => VideoFrame::Dmabuf(DmabufVideoFrame {
                        inner,
                        pts_ns: pts,
                        generation: self.generation,
                    }),
                    DecodePayload::Cpu { width, height, nv12 } => VideoFrame::Cpu(CpuVideoFrame {
                        width,
                        height,
                        nv12,
                        generation: self.generation,
                        pts_ns: pts,
                    }),
                };
                return Ok(Some(frame));
            }

            // Feed SPS/PPS exactly once, before any slices.
            if !self.params_fed {
                self.params_fed = true;
                if !self.info.params.is_empty() {
                    let params = self.info.params.clone();
                    let out = self
                        .decode_chunk(EncodedInputChunk { data: &params, pts: None })
                        .map_err(|e| anyhow!("feed SPS/PPS: {e}"))?;
                    for item in out {
                        self.pending.push_back(item);
                    }
                }
                continue;
            }

            if self.flushed {
                return Ok(None);
            }

            match self.demuxer.next_packet()? {
                Some(pkt) => {
                    let chunk = EncodedInputChunk {
                        data: &pkt.data,
                        pts: Some(pkt.pts_ns),
                    };
                    let out = self
                        .decode_chunk(chunk)
                        .map_err(|e| anyhow!("decode H.264 access unit @{}ns: {e}", pkt.pts_ns))?;
                    for item in out {
                        self.pending.push_back(item);
                    }
                }
                None => {
                    if self.loop_video {
                        // Seamless loop: restart at sample 0 (which starts with an
                        // IDR); SPS/PPS stay fed, so no session rebuild.
                        self.demuxer.rewind()?;
                        self.starved += 1;
                        if self.starved > 4 {
                            bail!("decoder produced no frames after repeated passes");
                        }
                    } else {
                        // True EOF: drain the reorder buffer.
                        let flushed = self
                            .flush_decoder()
                            .map_err(|e| anyhow!("flush: {e}"))?;
                        for item in flushed {
                            self.pending.push_back(item);
                        }
                        self.flushed = true;
                        if self.pending.is_empty() {
                            return Ok(None);
                        }
                    }
                }
            }
        }
    }
}

fn vendor_name(id: u32) -> String {
    match id {
        VENDOR_NVIDIA => "NVIDIA".into(),
        VENDOR_AMD => "AMD".into(),
        VENDOR_INTEL => "Intel".into(),
        other => format!("vendor 0x{other:04x}"),
    }
}

/// Human-readable list of enumerated adapters (for "no GPU matched" errors).
fn describe_adapters(available: &[(Option<(u32, u32)>, u32)]) -> String {
    available
        .iter()
        .map(|(n, v)| match n {
            Some((maj, min)) => format!("{}({maj}:{min})", vendor_name(*v)),
            None => format!("{}(no-drm-node)", vendor_name(*v)),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Resolve the render/compositor device a decoded frame will be imported on.
/// `Auto` keeps whatever the compositor reported via dmabuf feedback; an explicit
/// vendor or DRM node overrides it. Overriding helps when feedback is missing or
/// reports a node that doesn't match the decode device's render node (e.g. a
/// compositor that advertises a primary node), which would otherwise force the
/// slow cross-GPU LINEAR path on a genuinely same-GPU setup.
fn resolve_render_node(
    available: &[(Option<(u32, u32)>, u32)],
    render: GpuPref,
    feedback_main: Option<(u32, u32)>,
) -> Result<Option<(u32, u32)>> {
    match render {
        GpuPref::Auto => Ok(feedback_main),
        // A node is taken at face value (already stat'd by GpuPref::parse) — it
        // need not be a Vulkan adapter, since the compositor may composite on a
        // device nvpaper never decodes on.
        GpuPref::Node { major, minor } => Ok(Some((major, minor))),
        vendor => available
            .iter()
            .find(|&&(node, vid)| vendor.selects(node, vid))
            .map(|&(node, _)| node)
            .ok_or_else(|| {
                anyhow!(
                    "no GPU matched --render {vendor:?}; available: [{}]",
                    describe_adapters(available)
                )
            }),
    }
}

/// Resolve a `--render` preference to a DRM node without bringing up a decoder —
/// used by `--test`, which allocates its solid buffer directly on the render
/// device. Only enumerates adapters when a vendor keyword needs resolving.
pub fn render_node_for(
    render: GpuPref,
    feedback_main: Option<(u32, u32)>,
) -> Result<Option<(u32, u32)>> {
    match render {
        GpuPref::Auto => Ok(feedback_main),
        GpuPref::Node { major, minor } => Ok(Some((major, minor))),
        _ => {
            let instance =
                VulkanInstance::new().map_err(|e| anyhow!("create Vulkan instance: {e}"))?;
            let available: Vec<(Option<(u32, u32)>, u32)> = instance
                .iter_adapters()
                .map_err(|e| anyhow!("enumerate Vulkan adapters: {e}"))?
                .map(|a| (a.drm_render_node(), a.vendor_id()))
                .collect();
            resolve_render_node(&available, render, feedback_main)
        }
    }
}
