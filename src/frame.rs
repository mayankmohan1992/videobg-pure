//! A minimal DMA-BUF frame abstraction so the Wayland presenter doesn't depend
//! on where a frame came from (the Vulkan-Video decoder, or the solid-color test
//! exporter). Anything that can describe an exported dma-buf can be presented.

use std::os::fd::BorrowedFd;

/// One plane of a (possibly multi-planar, e.g. NV12) dma-buf.
#[derive(Clone, Copy, Debug)]
pub struct Plane {
    pub offset: u32,
    pub stride: u32,
}

/// A presentable dma-buf image. Implementors own the backing GPU memory + fd and
/// free it on drop, so the presenter just keeps the boxed value alive until the
/// compositor releases the corresponding `wl_buffer`.
pub trait DmabufImage {
    fn as_fd(&self) -> BorrowedFd<'_>;
    fn width(&self) -> u32;
    fn height(&self) -> u32;
    /// DRM fourcc (e.g. NV12, ARGB8888).
    fn fourcc(&self) -> u32;
    fn modifier(&self) -> u64;
    fn planes(&self) -> Vec<Plane>;
}

/// How the (usually differently-shaped) video is mapped onto each output.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fit {
    /// Fill the output, cropping overflow (default; preserves aspect).
    Cover,
    /// Ignore aspect ratio; stretch to fill exactly.
    Stretch,
}

impl Fit {
    pub fn parse(s: &str) -> Option<Fit> {
        match s.to_ascii_lowercase().as_str() {
            "cover" | "crop" | "fill" => Some(Fit::Cover),
            "stretch" | "scale" => Some(Fit::Stretch),
            _ => None,
        }
    }
}

/// Compute the source rectangle (in buffer/source pixels) to map onto the full
/// destination. With a `wp_viewport`, `set_source(rect)` + `set_destination(dst)`
/// then scales it to fill the output.
pub fn source_rect(fit: Fit, sw: f64, sh: f64, dw: f64, dh: f64) -> (f64, f64, f64, f64) {
    if sw <= 0.0 || sh <= 0.0 || dw <= 0.0 || dh <= 0.0 {
        return (0.0, 0.0, sw.max(1.0), sh.max(1.0));
    }
    match fit {
        Fit::Stretch => (0.0, 0.0, sw, sh),
        Fit::Cover => {
            // Scale so the source covers the destination; crop the excess.
            let scale = (dw / sw).max(dh / sh);
            let visible_w = (dw / scale).min(sw);
            let visible_h = (dh / scale).min(sh);
            let x = (sw - visible_w) / 2.0;
            let y = (sh - visible_h) / 2.0;
            (x, y, visible_w, visible_h)
        }
    }
}
