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
    /// Identifier of the video source generation that produced this frame,
    /// used to know when a retired decoder/source can safely be dropped.
    fn generation(&self) -> u64 {
        0
    }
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


/// Convert tightly packed NV12 (Y plane then interleaved Cb/Cr plane) to
/// little-endian BGRA bytes for a `wl_shm` `Argb8888` buffer. Uses BT.709
/// limited-range coefficients (the standard for HD H.264 streams); clamps out
/// of range values.
pub fn nv12_to_bgra(nv12: &[u8], width: usize, height: usize, dst: &mut [u8]) {
    if width == 0 || height == 0 {
        return;
    }
    let y_size = width * height;
    let uv_size = width * height.div_ceil(2);
    if nv12.len() < y_size + uv_size || dst.len() < y_size * 4 {
        return;
    }
    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("avx2") {
            unsafe {
                nv12_to_bgra_avx2(nv12, width, height, y_size, dst);
            }
            return;
        }
    }
    nv12_to_bgra_scalar(nv12, width, height, dst);
}

fn nv12_to_bgra_scalar(nv12: &[u8], width: usize, height: usize, dst: &mut [u8]) {
    let y_size = width * height;
    let uv = &nv12[y_size..];
    for row in 0..height {
        let yrow = &nv12[row * width..(row + 1) * width];
        let uvrow = &uv[(row / 2) * width..(row / 2 + 1) * width];
        let drow = &mut dst[row * width * 4..(row + 1) * width * 4];
        let mut x = 0usize;
        while x < width {
            let ci = (x & !1).min(width.saturating_sub(2));
            let u = uvrow[ci] as i32 - 128;
            let v = uvrow[(ci + 1).min(width - 1)] as i32 - 128;
            let vv = 1836 * v;
            let bb = 2163 * u;
            let gg = -218 * u - 546 * v;
            let y0s = 1192 * (yrow[x] as i32 - 16);
            let p = x * 4;
            drow[p] = clamp_u8((y0s + bb + 512) >> 10);
            drow[p + 1] = clamp_u8((y0s + gg + 512) >> 10);
            drow[p + 2] = clamp_u8((y0s + vv + 512) >> 10);
            drow[p + 3] = 255;
            if x + 1 < width {
                let y1s = 1192 * (yrow[x + 1] as i32 - 16);
                let p = (x + 1) * 4;
                drow[p] = clamp_u8((y1s + bb + 512) >> 10);
                drow[p + 1] = clamp_u8((y1s + gg + 512) >> 10);
                drow[p + 2] = clamp_u8((y1s + vv + 512) >> 10);
                drow[p + 3] = 255;
            }
            x += 2;
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn nv12_to_bgra_avx2(
    nv12: &[u8],
    width: usize,
    height: usize,
    y_size: usize,
    dst: &mut [u8],
) {
    use std::arch::x86_64::*;
    let uv = &nv12[y_size..];
    let c16 = _mm256_set1_epi32(16);
    let c128 = _mm256_set1_epi32(128);
    let c512 = _mm256_set1_epi32(512);
    let cy = _mm256_set1_epi32(1192);
    let cub = _mm256_set1_epi32(2163);
    let cug = _mm256_set1_epi32(-218);
    let cvg = _mm256_set1_epi32(-546);
    let cvr = _mm256_set1_epi32(1836);
    let zero = _mm256_setzero_si256();
    let maxv = _mm256_set1_epi32(255);
    let alpha = _mm256_set1_epi32(255);
    let umask = _mm_setr_epi8(0, 0, 2, 2, 4, 4, 6, 6, -1, -1, -1, -1, -1, -1, -1, -1);
    let vmask = _mm_setr_epi8(1, 1, 3, 3, 5, 5, 7, 7, -1, -1, -1, -1, -1, -1, -1, -1);
    let shuf = _mm256_setr_epi8(
        0, 4, 8, 12, 1, 5, 9, 13, 2, 6, 10, 14, 3, 7, 11, 15, 0, 4, 8, 12, 1, 5, 9, 13, 2, 6, 10,
        14, 3, 7, 11, 15,
    );
    for row in 0..height {
        let yrow = &nv12[row * width..(row + 1) * width];
        let uvrow = &uv[(row / 2) * width..(row / 2 + 1) * width];
        let drow = &mut dst[row * width * 4..(row + 1) * width * 4];
        let mut x = 0usize;
        while x + 8 <= width {
            let y8 = _mm_loadl_epi64(yrow.as_ptr().add(x) as *const __m128i);
            let vy = _mm256_cvtepu8_epi32(y8);
            let yy = _mm256_mullo_epi32(_mm256_sub_epi32(vy, c16), cy);
            let uv8 = _mm_loadl_epi64(uvrow.as_ptr().add(x) as *const __m128i);
            let ub = _mm_shuffle_epi8(uv8, umask);
            let vb = _mm_shuffle_epi8(uv8, vmask);
            let u = _mm256_sub_epi32(_mm256_cvtepu8_epi32(ub), c128);
            let v = _mm256_sub_epi32(_mm256_cvtepu8_epi32(vb), c128);
            let bb = _mm256_mullo_epi32(u, cub);
            let rr = _mm256_mullo_epi32(v, cvr);
            let gg = _mm256_add_epi32(
                _mm256_mullo_epi32(u, cug),
                _mm256_mullo_epi32(v, cvg),
            );
            let b10 = _mm256_srai_epi32::<10>(_mm256_add_epi32(_mm256_add_epi32(yy, bb), c512));
            let g10 = _mm256_srai_epi32::<10>(_mm256_add_epi32(_mm256_add_epi32(yy, gg), c512));
            let r10 = _mm256_srai_epi32::<10>(_mm256_add_epi32(_mm256_add_epi32(yy, rr), c512));
            let b8 = _mm256_min_epi32(_mm256_max_epi32(b10, zero), maxv);
            let g8 = _mm256_min_epi32(_mm256_max_epi32(g10, zero), maxv);
            let r8 = _mm256_min_epi32(_mm256_max_epi32(r10, zero), maxv);
            let bg16 = _mm256_packus_epi32(b8, g8);
            let ra16 = _mm256_packus_epi32(r8, alpha);
            let packed = _mm256_packus_epi16(bg16, ra16);
            let out = _mm256_shuffle_epi8(packed, shuf);
            _mm256_storeu_si256(drow.as_mut_ptr().add(x * 4) as *mut __m256i, out);
            x += 8;
        }
        while x < width {
            let ci = (x & !1).min(width.saturating_sub(2));
            let u = uvrow[ci] as i32 - 128;
            let v = uvrow[(ci + 1).min(width - 1)] as i32 - 128;
            let vv = 1836 * v;
            let bb = 2163 * u;
            let gg = -218 * u - 546 * v;
            let y0s = 1192 * (yrow[x] as i32 - 16);
            let p = x * 4;
            drow[p] = clamp_u8((y0s + bb + 512) >> 10);
            drow[p + 1] = clamp_u8((y0s + gg + 512) >> 10);
            drow[p + 2] = clamp_u8((y0s + vv + 512) >> 10);
            drow[p + 3] = 255;
            x += 1;
        }
    }
}

#[inline(always)]
fn clamp_u8(v: i32) -> u8 {
    if v < 0 {
        0
    } else if v > 255 {
        255
    } else {
        v as u8
    }
}
