//! Zero-copy DMA-BUF output for the H.264 decoder.
//!
//! This module hand-rolls an exportable NV12 `vk::Image` (bypassing vk-mem,
//! which cannot export cleanly), copies the decoded frame into it on the
//! transfer queue (reusing the decoder's tracker timeline, exactly like the
//! wgpu path), and exports it as a Linux dma-buf fd plus the per-plane layout
//! a Wayland compositor needs.
//!
//! Modeled on `output_to_wgpu_texture` in `vulkan_decoder.rs` and on
//! `nvpaper/src/gpu/mod.rs::alloc_exported`.

use std::os::fd::{FromRawFd, OwnedFd};
use std::sync::{Arc, Mutex};

use ash::vk;

/// Number of exportable images reused in the pool. The compositor typically
/// holds 1–2 frames, so this leaves ample free slots; bursts beyond it fall back
/// to a one-off allocation.
const POOL_SIZE: usize = 4;

use crate::vulkan_decoder::{
    DecodeSubmissionImageInfo, DecoderTrackerWaitState, VulkanDecoder, VulkanDecoderError,
};
use crate::wrappers::Device;

/// `DRM_FORMAT_NV12` little-endian fourcc tag.
pub const DRM_FORMAT_NV12: u32 = 0x3231_564e;
/// `DRM_FORMAT_MOD_LINEAR` — the safe cross-GPU fallback modifier.
pub const DRM_FORMAT_MOD_LINEAR: u64 = 0;
/// `DRM_FORMAT_MOD_INVALID` sentinel (advertised by some compositors); never a
/// real allocatable modifier.
const DRM_FORMAT_MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;

/// How the consumer (compositor) wants the exported NV12 buffer laid out.
///
/// For **same-GPU** the compositor can sample the GPU's native *tiled* layout far
/// more cheaply than `LINEAR`, so the caller passes the compositor's preferred
/// modifiers and `prefer_device_local = true`. For **cross-GPU** the caller
/// leaves `modifiers` empty / `prefer_device_local = false`, which resolves to
/// `LINEAR` in host-visible system memory (importable by any GPU).
#[derive(Clone, Default)]
pub struct DmabufExportConfig {
    /// Candidate DRM modifiers in preference order (the compositor's list). The
    /// decoder keeps only those the GPU also supports for NV12.
    pub modifiers: Vec<u64>,
    /// Prefer device-local memory + a tiled modifier (same-GPU).
    pub prefer_device_local: bool,
}

/// Byte layout of a single plane of an exported dma-buf.
#[derive(Clone)]
pub struct DmabufPlane {
    pub offset: u64,
    pub row_pitch: u64,
}

/// A decoded frame exported as a zero-copy Linux dma-buf.
///
/// Owns the dma-buf fd ([`OwnedFd`] closes it on drop) and keeps the backing
/// exportable `vk::Image` + `vk::DeviceMemory` alive until this struct is
/// dropped (see [`ExportableImage`]). The compositor dups the fd on import, so
/// the fd may be dropped after import, but the image must outlive any sampling.
pub struct DmabufFrame {
    /// The dma-buf, exported via `vkGetMemoryFdKHR` with `DMA_BUF_EXT`.
    pub fd: OwnedFd,
    /// DRM modifier actually used (LINEAR == 0 for v1).
    pub modifier: u64,
    /// Always [`DRM_FORMAT_NV12`].
    pub fourcc: u32,
    pub width: u32,
    pub height: u32,
    /// 2 entries for NV12 (Y, then CbCr).
    pub planes: Vec<DmabufPlane>,

    /// Keeps the backing alive until drop, and (for pooled frames) returns the
    /// slot to the pool exactly when this frame — and thus the compositor's
    /// `wl_buffer` — is released.
    #[allow(dead_code)]
    backing: FrameBacking,
}

/// What keeps a [`DmabufFrame`]'s pixels alive. Both variants matter only for
/// their `Drop` (free the slot / free the image), so the payloads are "unread".
#[allow(dead_code)]
enum FrameBacking {
    /// A reused pool slot: dropping this marks the slot free again.
    Pooled(SlotGuard),
    /// A one-off image (pool exhausted): owns + frees its own vk image/memory.
    OneOff(ExportableImage),
}

/// Returns a pool slot to the free list when the frame is dropped (i.e. when the
/// compositor releases the buffer). Holds only the shared free-list, so it stays
/// valid even if the decoder/pool is torn down first.
struct SlotGuard {
    slot: usize,
    free: Arc<Mutex<Vec<bool>>>,
}

impl Drop for SlotGuard {
    fn drop(&mut self) {
        if let Ok(mut free) = self.free.lock() {
            if let Some(b) = free.get_mut(self.slot) {
                *b = true;
            }
        }
    }
}

/// A hand-rolled exportable `vk::Image` backed by dedicated exportable memory.
///
/// Owns destruction of both the image and its memory (vk-mem is bypassed).
pub(crate) struct ExportableImage {
    pub(crate) image: vk::Image,
    pub(crate) memory: vk::DeviceMemory,
    pub(crate) device: Arc<Device>,
}

impl Drop for ExportableImage {
    fn drop(&mut self) {
        unsafe {
            self.device.destroy_image(self.image, None);
            self.device.free_memory(self.memory, None);
        }
    }
}

/// One reusable pool slot: an exportable image and its (once-exported) dma-buf fd.
struct PoolSlot {
    image: ExportableImage,
    fd: OwnedFd,
}

/// A fixed set of exportable NV12 images reused across frames, avoiding a fresh
/// allocation + dma-buf export every frame. All slots share format/modifier/plane
/// layout (identical create info), so those are stored once at the pool level.
pub(crate) struct DmabufPool {
    width: u32,
    height: u32,
    slots: Vec<PoolSlot>,
    modifier: u64,
    planes: Vec<DmabufPlane>,
    /// `free[i] == true` means slot `i` may be reused (its last frame released).
    free: Arc<Mutex<Vec<bool>>>,
    /// Round-robin starting hint (keeps reuse spread out for the importer).
    rr: usize,
    /// The resolved export params this pool used (so one-off frames match it).
    export_modifiers: Vec<u64>,
    export_device_local: bool,
}

impl VulkanDecoder<'_> {
    /// Decode-side hand-off: copy the decoded frame into a *reused* exportable
    /// NV12 pool image and return it as a dma-buf. Falls back to a one-off
    /// allocation only if every pool slot is still held by the compositor.
    pub(crate) fn output_to_dmabuf(
        &mut self,
        decode_output: &DecodeSubmissionImageInfo,
    ) -> Result<DmabufFrame, VulkanDecoderError> {
        // NV12 needs even dimensions. Round the cropped extent up.
        let width = decode_output.cropped_extent.width.next_multiple_of(2);
        let height = decode_output.cropped_extent.height.next_multiple_of(2);

        // (Re)build the pool if it's missing or the resolution changed.
        if self.dmabuf_pool.as_ref().map(|p| (p.width, p.height)) != Some((width, height)) {
            self.dmabuf_pool = Some(self.create_pool(width, height)?);
        }

        // Claim a free slot (and capture its handles) under the lock.
        let claimed = {
            let pool = self.dmabuf_pool.as_ref().unwrap();
            let mut free = pool.free.lock().unwrap();
            let n = free.len();
            let mut chosen = None;
            for k in 0..n {
                let idx = (pool.rr + k) % n;
                if free[idx] {
                    free[idx] = false;
                    chosen = Some(idx);
                    break;
                }
            }
            chosen.map(|idx| {
                let slot = &pool.slots[idx];
                (
                    idx,
                    slot.image.image,
                    slot.fd.try_clone(),
                    pool.modifier,
                    pool.planes.clone(),
                    pool.free.clone(),
                )
            })
        };

        if let Some((idx, dst_image, fd_res, modifier, planes, free)) = claimed {
            if let Some(p) = self.dmabuf_pool.as_mut() {
                p.rr = (p.rr + 1) % p.slots.len().max(1);
            }
            // The guard returns the slot to the pool on drop — including on any
            // early `?` return below.
            let guard = SlotGuard { slot: idx, free };
            let fd = fd_res.map_err(|_| vk::Result::ERROR_OUT_OF_HOST_MEMORY)?;
            self.copy_decoded_into(decode_output, dst_image, width, height)?;
            return Ok(DmabufFrame {
                fd,
                modifier,
                fourcc: DRM_FORMAT_NV12,
                width,
                height,
                planes,
                backing: FrameBacking::Pooled(guard),
            });
        }

        // Pool exhausted (compositor holding all slots): one-off allocation
        // matching the pool's resolved layout.
        let (mods, dl) = {
            let p = self.dmabuf_pool.as_ref().unwrap();
            (p.export_modifiers.clone(), p.export_device_local)
        };
        let image = self.allocate_exportable_nv12(width, height, &mods, dl)?;
        let dst_image = image.image;
        self.copy_decoded_into(decode_output, dst_image, width, height)?;
        let fd = self.export_dmabuf_fd(image.memory)?;
        let (modifier, planes) = self.read_modifier_and_planes(dst_image)?;
        Ok(DmabufFrame {
            fd,
            modifier,
            fourcc: DRM_FORMAT_NV12,
            width,
            height,
            planes,
            backing: FrameBacking::OneOff(image),
        })
    }

    /// Apply the compositor's desired export layout.
    pub(crate) fn set_dmabuf_export_config(&mut self, cfg: DmabufExportConfig) {
        self.dmabuf_export_config = cfg;
        self.dmabuf_resolved = None;
    }

    /// Decide (and validate) the export modifiers + memory placement: for a
    /// same-GPU compositor, a tiled modifier in device-local memory if the GPU
    /// supports one the compositor also accepts; otherwise LINEAR in host-visible
    /// (cross-GPU-safe) memory.
    fn resolve_export_params(&self, width: u32, height: u32) -> (Vec<u64>, bool) {
        let cfg = &self.dmabuf_export_config;
        if cfg.prefer_device_local {
            let supported = self.supported_nv12_modifiers();
            let tiled: Vec<u64> = cfg
                .modifiers
                .iter()
                .copied()
                .filter(|m| {
                    *m != DRM_FORMAT_MOD_LINEAR
                        && *m != DRM_FORMAT_MOD_INVALID
                        && supported.contains(m)
                })
                .collect();
            // Validate by actually creating one image; only commit if it works.
            if !tiled.is_empty() {
                if let Ok(img) = self.allocate_exportable_nv12(width, height, &tiled, true) {
                    drop(img);
                    return (tiled, true);
                }
            }
        }
        (vec![DRM_FORMAT_MOD_LINEAR], false)
    }

    /// DRM modifiers the GPU can create NV12 images with (as a transfer target).
    fn supported_nv12_modifiers(&self) -> Vec<u64> {
        let device = &self.decoding_device.vulkan_device.device;
        let instance = &device._instance.instance;
        let pdev = self.decoding_device.vulkan_device._physical_device;
        let format = vk::Format::G8_B8R8_2PLANE_420_UNORM;

        // Two-call enumeration: first for the count, then to fill.
        let mut list = vk::DrmFormatModifierPropertiesListEXT::default();
        let mut props = vk::FormatProperties2::default().push_next(&mut list);
        unsafe { instance.get_physical_device_format_properties2(pdev, format, &mut props) };
        let count = list.drm_format_modifier_count as usize;
        if count == 0 {
            return Vec::new();
        }

        let mut storage = vec![vk::DrmFormatModifierPropertiesEXT::default(); count];
        let mut list = vk::DrmFormatModifierPropertiesListEXT::default();
        list.drm_format_modifier_count = count as u32;
        list.p_drm_format_modifier_properties = storage.as_mut_ptr();
        let mut props = vk::FormatProperties2::default().push_next(&mut list);
        unsafe { instance.get_physical_device_format_properties2(pdev, format, &mut props) };

        storage
            .iter()
            .take(count)
            .filter(|p| {
                p.drm_format_modifier_plane_count == 2
                    && p.drm_format_modifier_tiling_features
                        .contains(vk::FormatFeatureFlags::TRANSFER_DST)
            })
            .map(|p| p.drm_format_modifier)
            .collect()
    }

    /// Allocate `POOL_SIZE` exportable NV12 images (resolving export layout once)
    /// and export each as a dma-buf; falls back to LINEAR if a tiled pool fails.
    fn create_pool(&mut self, width: u32, height: u32) -> Result<DmabufPool, VulkanDecoderError> {
        let (modifiers, device_local) = match self.dmabuf_resolved.clone() {
            Some(r) => r,
            None => {
                let r = self.resolve_export_params(width, height);
                self.dmabuf_resolved = Some(r.clone());
                r
            }
        };
        match self.build_pool(width, height, &modifiers, device_local) {
            Ok(pool) => Ok(pool),
            // A tiled attempt failed unexpectedly: drop to LINEAR + host-visible.
            Err(_) if device_local => {
                self.dmabuf_resolved = Some((vec![DRM_FORMAT_MOD_LINEAR], false));
                self.build_pool(width, height, &[DRM_FORMAT_MOD_LINEAR], false)
            }
            Err(e) => Err(e),
        }
    }

    fn build_pool(
        &self,
        width: u32,
        height: u32,
        modifiers: &[u64],
        device_local: bool,
    ) -> Result<DmabufPool, VulkanDecoderError> {
        let mut slots = Vec::with_capacity(POOL_SIZE);
        let mut modifier = DRM_FORMAT_MOD_LINEAR;
        let mut planes = Vec::new();
        for i in 0..POOL_SIZE {
            let image = self.allocate_exportable_nv12(width, height, modifiers, device_local)?;
            let fd = self.export_dmabuf_fd(image.memory)?;
            if i == 0 {
                // Identical create info ⇒ identical modifier + plane layout.
                let (m, p) = self.read_modifier_and_planes(image.image)?;
                modifier = m;
                planes = p;
            }
            slots.push(PoolSlot { image, fd });
        }
        Ok(DmabufPool {
            width,
            height,
            slots,
            modifier,
            planes,
            free: Arc::new(Mutex::new(vec![true; POOL_SIZE])),
            rr: 0,
            export_modifiers: modifiers.to_vec(),
            export_device_local: device_local,
        })
    }

    /// Record + submit (and CPU-wait) the 2-plane NV12 copy from the decoded DPB
    /// layer into `dst_image`. The UNDEFINED old layout simply discards whatever
    /// the (possibly reused) image held — we overwrite it entirely. Reuses the
    /// transfer queue + tracker timeline exactly like the wgpu path, so the copy
    /// waits on decode automatically. We deliberately do NOT release ownership to
    /// QUEUE_FAMILY_FOREIGN_EXT (a one-sided release can confuse the importing
    /// driver); a plain GENERAL transition + CPU wait is the broadly-compatible
    /// hand-off.
    fn copy_decoded_into(
        &mut self,
        decode_output: &DecodeSubmissionImageInfo,
        dst_image: vk::Image,
        width: u32,
        height: u32,
    ) -> Result<(), VulkanDecoderError> {
        let device = self.decoding_device.vulkan_device.device.clone();
        let copy_extent = vk::Extent3D { width, height, depth: 1 };

        let mut cmd_buffer = self.tracker.command_buffer_pools.transfer.begin_buffer()?;
        let raw_cmd = cmd_buffer.buffer();

        decode_output.image.transition_layout_single_layer(
            &mut cmd_buffer,
            vk::PipelineStageFlags2::NONE..vk::PipelineStageFlags2::COPY,
            vk::AccessFlags2::NONE..vk::AccessFlags2::TRANSFER_READ,
            vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
            decode_output.layer,
        )?;

        Self::raw_image_barrier(
            &device,
            raw_cmd,
            dst_image,
            vk::PipelineStageFlags2::NONE..vk::PipelineStageFlags2::COPY,
            vk::AccessFlags2::NONE..vk::AccessFlags2::TRANSFER_WRITE,
            vk::ImageLayout::UNDEFINED,
            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
            vk::QUEUE_FAMILY_IGNORED,
            vk::QUEUE_FAMILY_IGNORED,
        );

        let copy_info = [
            vk::ImageCopy::default()
                .src_subresource(vk::ImageSubresourceLayers {
                    base_array_layer: decode_output.layer,
                    mip_level: 0,
                    layer_count: 1,
                    aspect_mask: vk::ImageAspectFlags::PLANE_0,
                })
                .src_offset(vk::Offset3D::default())
                .dst_subresource(vk::ImageSubresourceLayers {
                    base_array_layer: 0,
                    mip_level: 0,
                    layer_count: 1,
                    aspect_mask: vk::ImageAspectFlags::PLANE_0,
                })
                .dst_offset(vk::Offset3D::default())
                .extent(copy_extent),
            vk::ImageCopy::default()
                .src_subresource(vk::ImageSubresourceLayers {
                    base_array_layer: decode_output.layer,
                    mip_level: 0,
                    layer_count: 1,
                    aspect_mask: vk::ImageAspectFlags::PLANE_1,
                })
                .src_offset(vk::Offset3D::default())
                .dst_subresource(vk::ImageSubresourceLayers {
                    base_array_layer: 0,
                    mip_level: 0,
                    layer_count: 1,
                    aspect_mask: vk::ImageAspectFlags::PLANE_1,
                })
                .dst_offset(vk::Offset3D::default())
                .extent(vk::Extent3D {
                    width: copy_extent.width / 2,
                    height: copy_extent.height / 2,
                    ..copy_extent
                }),
        ];

        unsafe {
            device.cmd_copy_image(
                raw_cmd,
                decode_output.image.image,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                dst_image,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                &copy_info,
            );
        }

        Self::raw_image_barrier(
            &device,
            raw_cmd,
            dst_image,
            vk::PipelineStageFlags2::COPY..vk::PipelineStageFlags2::BOTTOM_OF_PIPE,
            vk::AccessFlags2::TRANSFER_WRITE..vk::AccessFlags2::NONE,
            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
            vk::ImageLayout::GENERAL,
            vk::QUEUE_FAMILY_IGNORED,
            vk::QUEUE_FAMILY_IGNORED,
        );

        let semaphore_wait_value = self
            .decoding_device
            .queues
            .transfer
            .submit_chain_semaphore(
                cmd_buffer.end()?,
                &mut self.tracker,
                vk::PipelineStageFlags2::ALL_COMMANDS,
                vk::PipelineStageFlags2::ALL_COMMANDS,
                DecoderTrackerWaitState::DownloadImageToBuffer,
            )?;
        self.tracker.wait_for(semaphore_wait_value, u64::MAX)?;
        Ok(())
    }

    /// Export a dedicated allocation as a dma-buf fd.
    fn export_dmabuf_fd(&self, memory: vk::DeviceMemory) -> Result<OwnedFd, VulkanDecoderError> {
        let device = &self.decoding_device.vulkan_device.device;
        let instance = &device._instance.instance;
        let ext_mem_fd = ash::khr::external_memory_fd::Device::new(instance, &device.device);
        let raw_fd = unsafe {
            ext_mem_fd.get_memory_fd(
                &vk::MemoryGetFdInfoKHR::default()
                    .memory(memory)
                    .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT),
            )
        }?;
        Ok(unsafe { OwnedFd::from_raw_fd(raw_fd) })
    }

    /// Read back the actual DRM modifier and per-plane (offset, row_pitch).
    fn read_modifier_and_planes(
        &self,
        image: vk::Image,
    ) -> Result<(u64, Vec<DmabufPlane>), VulkanDecoderError> {
        let device = &self.decoding_device.vulkan_device.device;
        let instance = &device._instance.instance;
        let drm_mod = ash::ext::image_drm_format_modifier::Device::new(instance, &device.device);

        let mut mod_props = vk::ImageDrmFormatModifierPropertiesEXT::default();
        unsafe { drm_mod.get_image_drm_format_modifier_properties(image, &mut mod_props) }?;

        let plane_aspects = [
            vk::ImageAspectFlags::MEMORY_PLANE_0_EXT,
            vk::ImageAspectFlags::MEMORY_PLANE_1_EXT,
        ];
        let mut planes = Vec::with_capacity(plane_aspects.len());
        for aspect in plane_aspects {
            let layout = unsafe {
                device.get_image_subresource_layout(
                    image,
                    vk::ImageSubresource::default().aspect_mask(aspect),
                )
            };
            planes.push(DmabufPlane {
                offset: layout.offset,
                row_pitch: layout.row_pitch,
            });
        }
        Ok((mod_props.drm_format_modifier, planes))
    }

    /// Hand-roll an exportable NV12 image with an explicit DRM format modifier
    /// list (LINEAR only for v1) and dedicated exportable memory.
    /// Mirrors `nvpaper/src/gpu/mod.rs::alloc_exported`.
    fn allocate_exportable_nv12(
        &self,
        width: u32,
        height: u32,
        modifiers: &[u64],
        device_local: bool,
    ) -> Result<ExportableImage, VulkanDecoderError> {
        let device = self.decoding_device.vulkan_device.device.clone();
        let instance = &device._instance.instance;
        let physical_device = self.decoding_device.vulkan_device._physical_device;

        let mut mod_list =
            vk::ImageDrmFormatModifierListCreateInfoEXT::default().drm_format_modifiers(modifiers);
        let mut ext_img = vk::ExternalMemoryImageCreateInfo::default()
            .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);

        let image_ci = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(vk::Format::G8_B8R8_2PLANE_420_UNORM)
            .extent(vk::Extent3D {
                width,
                height,
                depth: 1,
            })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
            .usage(vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::TRANSFER_SRC)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::UNDEFINED)
            .push_next(&mut ext_img)
            .push_next(&mut mod_list);

        let image = unsafe { device.create_image(&image_ci, None) }?;

        // On any failure after this point, destroy the image before returning.
        let result = (|| {
            let reqs = unsafe { device.get_image_memory_requirements(image) };
            let mem_props =
                unsafe { instance.get_physical_device_memory_properties(physical_device) };

            // Memory placement is the crux of dma-buf sharing.
            // - Same-GPU: DEVICE_LOCAL is fastest (the compositor reads its own
            //   GPU's memory), paired with a tiled modifier.
            // - Cross-GPU: the importing GPU cannot read our VRAM over PCIe, so we
            //   need HOST_VISIBLE *system* memory (host-visible without
            //   device-local), which any GPU can import.
            let hv = vk::MemoryPropertyFlags::HOST_VISIBLE;
            let dl = vk::MemoryPropertyFlags::DEVICE_LOCAL;
            let mem_type = if device_local {
                find_memory_type(&mem_props, reqs.memory_type_bits, dl)
                    .or_else(|| find_memory_type(&mem_props, reqs.memory_type_bits, hv))
            } else {
                find_memory_type_excluding(&mem_props, reqs.memory_type_bits, hv, dl)
                    .or_else(|| find_memory_type(&mem_props, reqs.memory_type_bits, hv))
                    .or_else(|| find_memory_type(&mem_props, reqs.memory_type_bits, dl))
            }
            .or_else(|| {
                find_memory_type(
                    &mem_props,
                    reqs.memory_type_bits,
                    vk::MemoryPropertyFlags::empty(),
                )
            })
            .ok_or(vk::Result::ERROR_FEATURE_NOT_PRESENT)?;

            let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);
            let mut export = vk::ExportMemoryAllocateInfo::default()
                .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
            let alloc_info = vk::MemoryAllocateInfo::default()
                .allocation_size(reqs.size)
                .memory_type_index(mem_type)
                .push_next(&mut export)
                .push_next(&mut dedicated);

            let memory = unsafe { device.allocate_memory(&alloc_info, None) }?;

            if let Err(e) = unsafe { device.bind_image_memory(image, memory, 0) } {
                unsafe { device.free_memory(memory, None) };
                return Err(e);
            }

            Ok(memory)
        })();

        match result {
            Ok(memory) => Ok(ExportableImage {
                image,
                memory,
                device: device.clone(),
            }),
            Err(e) => {
                unsafe { device.destroy_image(image, None) };
                Err(e.into())
            }
        }
    }

    /// Issue a raw `vk::ImageMemoryBarrier2` for a (non-tracker-registered)
    /// image. Used for the hand-rolled exportable image, whose layout is not
    /// kept in the crate's `ImageLayoutTracker`.
    #[allow(clippy::too_many_arguments)]
    fn raw_image_barrier(
        device: &Device,
        cmd: vk::CommandBuffer,
        image: vk::Image,
        stages: std::ops::Range<vk::PipelineStageFlags2>,
        accesses: std::ops::Range<vk::AccessFlags2>,
        old_layout: vk::ImageLayout,
        new_layout: vk::ImageLayout,
        src_queue_family: u32,
        dst_queue_family: u32,
    ) {
        let barrier = vk::ImageMemoryBarrier2::default()
            .src_stage_mask(stages.start)
            .dst_stage_mask(stages.end)
            .src_access_mask(accesses.start)
            .dst_access_mask(accesses.end)
            .old_layout(old_layout)
            .new_layout(new_layout)
            .src_queue_family_index(src_queue_family)
            .dst_queue_family_index(dst_queue_family)
            .image(image)
            .subresource_range(vk::ImageSubresourceRange {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                base_mip_level: 0,
                level_count: 1,
                base_array_layer: 0,
                layer_count: 1,
            });

        unsafe {
            device.cmd_pipeline_barrier2(
                cmd,
                &vk::DependencyInfo::default().image_memory_barriers(&[barrier]),
            );
        }
    }
}

fn find_memory_type(
    mem_props: &vk::PhysicalDeviceMemoryProperties,
    type_bits: u32,
    want: vk::MemoryPropertyFlags,
) -> Option<u32> {
    (0..mem_props.memory_type_count).find(|&i| {
        (type_bits & (1 << i)) != 0
            && mem_props.memory_types[i as usize]
                .property_flags
                .contains(want)
    })
}

/// Like [`find_memory_type`] but additionally requires that the memory type does
/// NOT have `exclude` set — used to pick host-visible *system* memory (i.e. not
/// host-visible VRAM/BAR) for cross-GPU importable buffers.
fn find_memory_type_excluding(
    mem_props: &vk::PhysicalDeviceMemoryProperties,
    type_bits: u32,
    want: vk::MemoryPropertyFlags,
    exclude: vk::MemoryPropertyFlags,
) -> Option<u32> {
    (0..mem_props.memory_type_count).find(|&i| {
        let flags = mem_props.memory_types[i as usize].property_flags;
        (type_bits & (1 << i)) != 0 && flags.contains(want) && !flags.intersects(exclude)
    })
}
