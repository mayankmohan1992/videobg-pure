//! Vulkan (ash) DMA-BUF export.
//!
//! Picks a physical device by DRM render node (so we can match the compositor's
//! `main_device` for same-GPU zero-copy, or force the NVIDIA dGPU for the
//! cross-GPU path), allocates images backed by exportable memory with an
//! explicit DRM format modifier, and hands back the dma-buf fd plus the
//! per-plane layout the Wayland side needs for `zwp_linux_dmabuf_v1`.
//!
//! Modeled on waywallen's `bridge/src/pool_vulkan.c` and `waywallen_renderer.rs`.

use std::ffi::CStr;
use std::os::fd::{AsFd, BorrowedFd, FromRawFd, OwnedFd};

use anyhow::{anyhow, Context, Result};
use ash::vk;

use crate::frame::{DmabufImage, Plane as FramePlane};

/// DRM fourcc codes we use (little-endian 4-byte tags).
pub mod fourcc {
    /// ARGB8888 — byte order B,G,R,A == `VK_FORMAT_B8G8R8A8_UNORM`.
    pub const AR24: u32 = 0x3432_5241;
    /// NV12 — 8-bit Y plane + interleaved CbCr half-res plane.
    pub const NV12: u32 = 0x3231_564e;
}

pub const DRM_FORMAT_MOD_LINEAR: u64 = 0;

/// A single exported plane.
#[derive(Clone, Copy, Debug)]
pub struct Plane {
    pub offset: u32,
    pub stride: u32,
}

/// Everything the Wayland side needs to wrap an exported image into a
/// `wl_buffer`. Owns the dma-buf fd (the compositor dups it on import, so we may
/// drop it afterwards; the backing `Image` must outlive the buffer though).
pub struct DmabufFrame {
    pub fd: OwnedFd,
    pub width: u32,
    pub height: u32,
    pub fourcc: u32,
    pub modifier: u64,
    pub planes: Vec<Plane>,
    /// Keeps the backing image+memory alive for as long as the frame (and thus
    /// the compositor's `wl_buffer`) lives.
    _backing: Option<Image>,
}

impl DmabufImage for DmabufFrame {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
    fn width(&self) -> u32 {
        self.width
    }
    fn height(&self) -> u32 {
        self.height
    }
    fn fourcc(&self) -> u32 {
        self.fourcc
    }
    fn modifier(&self) -> u64 {
        self.modifier
    }
    fn planes(&self) -> Vec<FramePlane> {
        self.planes
            .iter()
            .map(|p| FramePlane { offset: p.offset, stride: p.stride })
            .collect()
    }
}

/// An exportable Vulkan image + its memory, kept alive for as long as the
/// compositor may sample the buffer.
pub struct Image {
    image: vk::Image,
    memory: vk::DeviceMemory,
    width: u32,
    height: u32,
}


pub struct Gpu {
    _entry: ash::Entry,
    instance: ash::Instance,
    device: ash::Device,
    pdev: vk::PhysicalDevice,
    queue: vk::Queue,
    queue_family: u32,
    cmd_pool: vk::CommandPool,
    mem_props: vk::PhysicalDeviceMemoryProperties,
    ext_mem_fd: ash::khr::external_memory_fd::Device,
    drm_mod: ash::ext::image_drm_format_modifier::Device,
}

impl Gpu {
    /// Open a Vulkan device. If `want_node` is given, prefer the physical device
    /// whose DRM render node matches; otherwise take the first device that
    /// supports the required external-memory extensions.
    pub fn open(want_node: Option<(u32, u32)>) -> Result<Gpu> {
        let entry = unsafe { ash::Entry::load() }.context("load Vulkan loader (libvulkan)")?;

        let app_info = vk::ApplicationInfo::default()
            .application_name(c"nvpaper")
            .api_version(vk::make_api_version(0, 1, 3, 0));
        let instance_ci = vk::InstanceCreateInfo::default().application_info(&app_info);
        let instance =
            unsafe { entry.create_instance(&instance_ci, None) }.context("vkCreateInstance")?;

        let required_dev_exts: [&CStr; 4] = [
            ash::khr::external_memory::NAME,
            ash::khr::external_memory_fd::NAME,
            ash::ext::external_memory_dma_buf::NAME,
            ash::ext::image_drm_format_modifier::NAME,
        ];

        let pdevs =
            unsafe { instance.enumerate_physical_devices() }.context("enumerate physical devices")?;

        let mut chosen: Option<(vk::PhysicalDevice, Option<(u32, u32)>)> = None;
        let mut fallback: Option<(vk::PhysicalDevice, Option<(u32, u32)>)> = None;
        for pdev in pdevs {
            let exts = unsafe { instance.enumerate_device_extension_properties(pdev) }
                .unwrap_or_default();
            let has_all = required_dev_exts.iter().all(|need| {
                exts.iter().any(|e| {
                    e.extension_name_as_c_str().map(|n| n == *need).unwrap_or(false)
                })
            });
            if !has_all {
                continue;
            }
            let has_drm = exts.iter().any(|e| {
                e.extension_name_as_c_str()
                    .map(|n| n == ash::ext::physical_device_drm::NAME)
                    .unwrap_or(false)
            });
            let node = if has_drm {
                let mut drm = vk::PhysicalDeviceDrmPropertiesEXT::default();
                let mut p2 = vk::PhysicalDeviceProperties2::default().push_next(&mut drm);
                unsafe { instance.get_physical_device_properties2(pdev, &mut p2) };
                if drm.has_render != 0 {
                    Some((drm.render_major as u32, drm.render_minor as u32))
                } else {
                    None
                }
            } else {
                None
            };
            if want_node.is_some() && node == want_node {
                chosen = Some((pdev, node));
                break;
            }
            if fallback.is_none() {
                fallback = Some((pdev, node));
            }
        }

        let (pdev, render_node) = chosen
            .or(fallback)
            .ok_or_else(|| anyhow!("no Vulkan device supports DMA-BUF export extensions"))?;

        let props = unsafe { instance.get_physical_device_properties(pdev) };
        let device_name = props
            .device_name_as_c_str()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();

        // Pick a graphics/compute-capable queue family (also supports transfer).
        let qfs = unsafe { instance.get_physical_device_queue_family_properties(pdev) };
        let queue_family = qfs
            .iter()
            .position(|q| {
                q.queue_flags
                    .intersects(vk::QueueFlags::GRAPHICS | vk::QueueFlags::COMPUTE)
            })
            .ok_or_else(|| anyhow!("no graphics/compute queue family"))? as u32;

        let ext_ptrs: Vec<*const i8> = required_dev_exts.iter().map(|c| c.as_ptr()).collect();
        let prio = [1.0f32];
        let queue_ci = [vk::DeviceQueueCreateInfo::default()
            .queue_family_index(queue_family)
            .queue_priorities(&prio)];
        let device_ci = vk::DeviceCreateInfo::default()
            .queue_create_infos(&queue_ci)
            .enabled_extension_names(&ext_ptrs);
        let device = unsafe { instance.create_device(pdev, &device_ci, None) }
            .context("vkCreateDevice")?;

        let queue = unsafe { device.get_device_queue(queue_family, 0) };
        let cmd_pool = unsafe {
            device.create_command_pool(
                &vk::CommandPoolCreateInfo::default()
                    .queue_family_index(queue_family)
                    .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER),
                None,
            )
        }
        .context("create command pool")?;

        let mem_props = unsafe { instance.get_physical_device_memory_properties(pdev) };
        let ext_mem_fd = ash::khr::external_memory_fd::Device::new(&instance, &device);
        let drm_mod = ash::ext::image_drm_format_modifier::Device::new(&instance, &device);

        log::info!(
            "vulkan: using \"{device_name}\" (drm render node {:?})",
            render_node
        );

        Ok(Gpu {
            _entry: entry,
            instance,
            device,
            pdev,
            queue,
            queue_family,
            cmd_pool,
            mem_props,
            ext_mem_fd,
            drm_mod,
        })
    }

    fn find_memory_type(&self, type_bits: u32, want: vk::MemoryPropertyFlags) -> Option<u32> {
        (0..self.mem_props.memory_type_count).find(|&i| {
            (type_bits & (1 << i)) != 0
                && self.mem_props.memory_types[i as usize]
                    .property_flags
                    .contains(want)
        })
    }

    /// Allocate an exportable image with the given DRM modifier and return its
    /// dma-buf descriptor. The image starts UNDEFINED; fill it via [`Image`].
    fn alloc_exported(
        &self,
        width: u32,
        height: u32,
        format: vk::Format,
        fourcc: u32,
        modifier: u64,
        usage: vk::ImageUsageFlags,
        host_visible: bool,
    ) -> Result<(Image, DmabufFrame)> {
        let mods = [modifier];
        let mut mod_list =
            vk::ImageDrmFormatModifierListCreateInfoEXT::default().drm_format_modifiers(&mods);
        let mut ext_img = vk::ExternalMemoryImageCreateInfo::default()
            .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let image_ci = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(format)
            .extent(vk::Extent3D { width, height, depth: 1 })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
            .usage(usage)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::UNDEFINED)
            .push_next(&mut ext_img)
            .push_next(&mut mod_list);
        let image = unsafe { self.device.create_image(&image_ci, None) }
            .context("create exportable image")?;

        let reqs = unsafe { self.device.get_image_memory_requirements(image) };
        let want = if host_visible {
            vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT
        } else {
            vk::MemoryPropertyFlags::DEVICE_LOCAL
        };
        let mem_type = self
            .find_memory_type(reqs.memory_type_bits, want)
            .or_else(|| self.find_memory_type(reqs.memory_type_bits, vk::MemoryPropertyFlags::empty()))
            .ok_or_else(|| anyhow!("no suitable memory type for exported image"))?;

        let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);
        let mut export = vk::ExportMemoryAllocateInfo::default()
            .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let alloc_info = vk::MemoryAllocateInfo::default()
            .allocation_size(reqs.size)
            .memory_type_index(mem_type)
            .push_next(&mut export)
            .push_next(&mut dedicated);
        let memory = unsafe { self.device.allocate_memory(&alloc_info, None) }
            .context("allocate exportable memory")?;
        unsafe { self.device.bind_image_memory(image, memory, 0) }.context("bind image memory")?;

        // Export the dma-buf fd.
        let raw_fd = unsafe {
            self.ext_mem_fd.get_memory_fd(
                &vk::MemoryGetFdInfoKHR::default()
                    .memory(memory)
                    .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT),
            )
        }
        .context("vkGetMemoryFdKHR")?;
        let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };

        // Read back the real modifier and per-plane layout.
        let mut mod_props = vk::ImageDrmFormatModifierPropertiesEXT::default();
        unsafe {
            self.drm_mod
                .get_image_drm_format_modifier_properties(image, &mut mod_props)
        }
        .context("vkGetImageDrmFormatModifierPropertiesEXT")?;
        let real_modifier = mod_props.drm_format_modifier;

        let plane_aspects = [
            vk::ImageAspectFlags::MEMORY_PLANE_0_EXT,
            vk::ImageAspectFlags::MEMORY_PLANE_1_EXT,
            vk::ImageAspectFlags::MEMORY_PLANE_2_EXT,
        ];
        let n_planes = drm_modifier_plane_count(fourcc) as usize;
        let mut planes = Vec::with_capacity(n_planes);
        for aspect in plane_aspects.into_iter().take(n_planes) {
            let l = unsafe {
                self.device.get_image_subresource_layout(
                    image,
                    vk::ImageSubresource::default().aspect_mask(aspect),
                )
            };
            planes.push(Plane {
                offset: l.offset as u32,
                stride: l.row_pitch as u32,
            });
        }

        Ok((
            Image { image, memory, width, height },
            DmabufFrame {
                fd,
                width,
                height,
                fourcc,
                modifier: real_modifier,
                planes,
                _backing: None,
            },
        ))
    }

    /// Export a solid-color BGRA test image (clears on the GPU). Handy for
    /// validating the whole DMA-BUF path before wiring up video decode.
    pub fn export_solid(&self, width: u32, height: u32, rgba: [f32; 4]) -> Result<DmabufFrame> {
        let (img, mut frame) = self.alloc_exported(
            width,
            height,
            vk::Format::B8G8R8A8_UNORM,
            fourcc::AR24,
            DRM_FORMAT_MOD_LINEAR,
            vk::ImageUsageFlags::TRANSFER_DST,
            false,
        )?;

        // One-shot: clear to the color, leave it in GENERAL, wait for completion.
        unsafe {
            let cmd = self.device.allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::default()
                    .command_pool(self.cmd_pool)
                    .level(vk::CommandBufferLevel::PRIMARY)
                    .command_buffer_count(1),
            )?[0];
            self.device.begin_command_buffer(
                cmd,
                &vk::CommandBufferBeginInfo::default()
                    .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
            )?;

            let range = vk::ImageSubresourceRange::default()
                .aspect_mask(vk::ImageAspectFlags::COLOR)
                .level_count(1)
                .layer_count(1);

            let to_general = vk::ImageMemoryBarrier::default()
                .src_access_mask(vk::AccessFlags::empty())
                .dst_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                .old_layout(vk::ImageLayout::UNDEFINED)
                .new_layout(vk::ImageLayout::GENERAL)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .image(img.image)
                .subresource_range(range);
            self.device.cmd_pipeline_barrier(
                cmd,
                vk::PipelineStageFlags::TOP_OF_PIPE,
                vk::PipelineStageFlags::TRANSFER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[to_general],
            );

            let color = vk::ClearColorValue { float32: rgba };
            self.device
                .cmd_clear_color_image(cmd, img.image, vk::ImageLayout::GENERAL, &color, &[range]);

            // Release ownership to a foreign (compositor) queue so implicit sync
            // works after a full device wait.
            let to_foreign = vk::ImageMemoryBarrier::default()
                .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                .dst_access_mask(vk::AccessFlags::empty())
                .old_layout(vk::ImageLayout::GENERAL)
                .new_layout(vk::ImageLayout::GENERAL)
                .src_queue_family_index(self.queue_family)
                .dst_queue_family_index(vk::QUEUE_FAMILY_FOREIGN_EXT)
                .image(img.image)
                .subresource_range(range);
            self.device.cmd_pipeline_barrier(
                cmd,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[to_foreign],
            );

            self.device.end_command_buffer(cmd)?;
            let cmds = [cmd];
            let submit = vk::SubmitInfo::default().command_buffers(&cmds);
            let fence = self.device.create_fence(&vk::FenceCreateInfo::default(), None)?;
            self.device.queue_submit(self.queue, &[submit], fence)?;
            self.device
                .wait_for_fences(&[fence], true, u64::MAX)
                .context("wait clear fence")?;
            self.device.destroy_fence(fence, None);
            self.device.free_command_buffers(self.cmd_pool, &cmds);
        }

        frame._backing = Some(img);
        Ok(frame)
    }
}

/// Plane count for a DRM fourcc (only the formats nvpaper uses).
fn drm_modifier_plane_count(fourcc: u32) -> u32 {
    match fourcc {
        fourcc::NV12 => 2,
        _ => 1,
    }
}

impl Drop for Image {
    fn drop(&mut self) {
        // The owning Gpu outlives Images; we can't reach the device here without
        // a back-reference, so destruction is handled by the Gpu's allocator in
        // practice (images live for the program's lifetime in v1). Intentionally
        // left minimal — see the present loop for pooled recycling later.
        let _ = (self.image, self.memory, self.width, self.height);
    }
}

impl Drop for Gpu {
    fn drop(&mut self) {
        unsafe {
            let _ = self.device.device_wait_idle();
            self.device.destroy_command_pool(self.cmd_pool, None);
            self.device.destroy_device(None);
            self.instance.destroy_instance(None);
        }
        let _ = self.pdev;
    }
}
