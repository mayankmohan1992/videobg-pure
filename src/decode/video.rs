//! H.264 → DMA-BUF video source: demux a file, decode each access unit on the
//! GPU via the vendored Vulkan-Video decoder, and hand out frames as zero-copy
//! dma-buf images. Loops seamlessly for wallpaper playback.

use std::collections::VecDeque;
use std::os::fd::{AsFd, BorrowedFd};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, bail, Result};
use gpu_video::parameters::{DecoderParameters, VulkanDeviceDescriptor};
use gpu_video::{
    DmabufDecoder, DmabufExportConfig, DmabufFrame as GvFrame, EncodedInputChunk, VulkanDevice,
    VulkanInstance,
};

use crate::decode::demux::{self, H264Stream};
use crate::frame::{DmabufImage, Plane};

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

/// A decoded frame, presentable as a dma-buf. Owns the exported image (frees it
/// on drop), so the presenter just keeps it alive until `wl_buffer.release`.
pub struct VideoFrame {
    inner: GvFrame,
}

impl DmabufImage for VideoFrame {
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
}

pub struct VideoSource {
    // Kept alive so the device/decoder remain valid.
    _instance: Arc<VulkanInstance>,
    decoder: DmabufDecoder,
    stream: H264Stream,
    pkt: usize,
    pending: VecDeque<GvFrame>,
    loop_video: bool,
    /// SPS/PPS are fed to the decoder once; re-feeding them would force an
    /// expensive session-parameter rebuild on every loop.
    params_fed: bool,
    /// Guard against a stream that never produces frames.
    starved: usize,

    pub width: u32,
    pub height: u32,
    pub frame_period: Duration,
    /// DRM render node of the GPU we decode on.
    pub gpu_node: Option<(u32, u32)>,
    /// DRM render node of the GPU the compositor imports/composites on (from
    /// dmabuf feedback, or forced via `--render`). Same as `gpu_node` ⇒ same-GPU.
    pub render_node: Option<(u32, u32)>,
    pub gpu_name: String,
}

impl VideoSource {
    pub fn open(
        path: &Path,
        decode: GpuPref,
        render: GpuPref,
        compositor_node: Option<(u32, u32)>,
        compositor_modifiers: Vec<u64>,
        force_linear: bool,
        loop_video: bool,
    ) -> Result<VideoSource> {
        let stream = demux::demux(path)?;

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
        let decoder = device
            .create_dmabuf_decoder_h264(DecoderParameters::default(), export)
            .map_err(|e| {
                anyhow!("create H.264 Vulkan-Video decoder: {e} (does this GPU support H.264 Vulkan decode?)")
            })?;

        let frame_period = Duration::from_nanos(stream.frame_duration_ns.max(1));
        let (width, height) = (stream.width, stream.height);

        Ok(VideoSource {
            _instance: instance,
            decoder,
            stream,
            pkt: 0,
            pending: VecDeque::new(),
            loop_video,
            params_fed: false,
            starved: 0,
            width,
            height,
            frame_period,
            gpu_node,
            render_node,
            gpu_name,
        })
    }

    /// Decode and return the next display-order frame, looping at EOF if enabled.
    pub fn next_frame(&mut self) -> Result<Option<VideoFrame>> {
        loop {
            if let Some(inner) = self.pending.pop_front() {
                self.starved = 0;
                return Ok(Some(VideoFrame { inner }));
            }

            // Feed SPS/PPS exactly once, before any slices.
            if !self.params_fed {
                self.params_fed = true;
                if !self.stream.params.is_empty() {
                    let out = self
                        .decoder
                        .decode(EncodedInputChunk { data: &self.stream.params, pts: None })
                        .map_err(|e| anyhow!("feed SPS/PPS: {e}"))?;
                    for of in out {
                        self.pending.push_back(of.data);
                    }
                }
                continue;
            }

            if self.pkt >= self.stream.packets.len() {
                if self.loop_video && !self.stream.packets.is_empty() {
                    // Seamless loop: restart at packet 0 (which carries SPS/PPS +
                    // an IDR that resets the decoder's references).
                    self.pkt = 0;
                    self.starved += 1;
                    if self.starved > 2 {
                        bail!("decoder produced no frames after two full passes");
                    }
                } else {
                    // True EOF: drain the reorder buffer.
                    let flushed = self.decoder.flush().map_err(|e| anyhow!("flush: {e}"))?;
                    for of in flushed {
                        self.pending.push_back(of.data);
                    }
                    if self.pending.is_empty() {
                        return Ok(None);
                    }
                    continue;
                }
            }

            let i = self.pkt;
            self.pkt = i + 1;
            let chunk = EncodedInputChunk {
                data: &self.stream.packets[i].data,
                pts: Some(self.stream.packets[i].pts_ns),
            };
            let out = self
                .decoder
                .decode(chunk)
                .map_err(|e| anyhow!("decode H.264 access unit {i}: {e}"))?;
            for of in out {
                self.pending.push_back(of.data);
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
