//! Pure-Rust Vulkan memory management (replaces the C++ vk-mem dependency).
//!
//! Every buffer/image/video-session allocation gets its own dedicated
//! `vk::DeviceMemory` block bound at offset 0. The decoder allocates a small,
//! fixed set of objects (DPB images, input buffers, session memory), so a
//! sub-allocator would add complexity without a measurable win; dedicated
//! allocations also satisfy Mesa's 0-alignment requirement for video session
//! memory.

use std::ffi::c_void;
use std::sync::{Arc, Mutex, Weak};

use ash::vk;
use ash::vk::Handle;

use crate::{
    VulkanCommonError, VulkanDecoderError, VulkanInitError,
    codec::h264::parameters::H264DecodeProfileInfo,
    device::EncodingDevice,
    wrappers::{ImageLayoutTracker, OpenCommandBuffer, ProfileInfo},
};

use super::{Device, Instance};

/// What a dedicated allocation is used for; drives memory-type selection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MemoryUsage {
    /// Host-visible memory the CPU writes and the GPU reads (upload buffers).
    HostUpload,
    /// Host-visible memory the GPU writes and the CPU reads (readback buffers).
    HostDownload,
    /// GPU-local memory, with any-memory fallback (images, session memory).
    DeviceLocal,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct AllocationInfo {
    pub(crate) device_memory: vk::DeviceMemory,
    pub(crate) offset: u64,
    pub(crate) size: u64,
}

pub(crate) struct Allocation {
    pub(crate) memory: vk::DeviceMemory,
    pub(crate) offset: u64,
    pub(crate) size: u64,
}

impl Allocation {
    fn info(&self) -> AllocationInfo {
        AllocationInfo {
            device_memory: self.memory,
            offset: self.offset,
            size: self.size,
        }
    }
}

pub(crate) struct Allocator {
    _instance: Arc<Instance>,
    device: Arc<Device>,
    mem_props: vk::PhysicalDeviceMemoryProperties,
}

impl Allocator {
    pub(crate) fn new(
        instance: Arc<Instance>,
        physical_device: vk::PhysicalDevice,
        device: Arc<Device>,
    ) -> Result<Self, VulkanInitError> {
        let mem_props = unsafe {
            instance
                .instance
                .get_physical_device_memory_properties(physical_device)
        };
        Ok(Self {
            device,
            _instance: instance,
            mem_props,
        })
    }

    fn pick_memory_type(
        &self,
        type_bits: u32,
        required: vk::MemoryPropertyFlags,
        prefer: vk::MemoryPropertyFlags,
    ) -> Option<u32> {
        let mut best: Option<(u32, u32)> = None;
        for i in 0..self.mem_props.memory_type_count {
            if (type_bits & (1 << i)) == 0 {
                continue;
            }
            let flags = self.mem_props.memory_types[i as usize].property_flags;
            if !flags.contains(required) {
                continue;
            }
            // Prefer the memory type matching the most preference flags.
            let score = (flags & prefer).as_raw().count_ones();
            if best.map(|(_, s)| score > s).unwrap_or(true) {
                best = Some((i, score));
            }
        }
        best.map(|(i, _)| i)
    }

    fn allocate_inner(
        &self,
        requirements: &vk::MemoryRequirements,
        usage: MemoryUsage,
        dedicated_buffer: Option<vk::Buffer>,
        dedicated_image: Option<vk::Image>,
    ) -> Result<Allocation, vk::Result> {
        let (required, prefer) = match usage {
            MemoryUsage::HostUpload | MemoryUsage::HostDownload => (
                vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
                // Prefer CPU-cached host memory. Scoring DEVICE_LOCAL here
                // picked VRAM/BAR memory on a dGPU, so every readback memcpy
                // went over uncached BAR at ~5 ms/frame instead of ~0.2 ms.
                vk::MemoryPropertyFlags::HOST_CACHED,
            ),
            MemoryUsage::DeviceLocal => (
                vk::MemoryPropertyFlags::empty(),
                vk::MemoryPropertyFlags::DEVICE_LOCAL,
            ),
        };

        let mut memory_type_index = self
            .pick_memory_type(requirements.memory_type_bits, required, prefer)
            .or_else(|| {
                // Fall back to any memory type the allocation allows.
                self.pick_memory_type(
                    requirements.memory_type_bits,
                    vk::MemoryPropertyFlags::empty(),
                    required | prefer,
                )
            })
            .ok_or(vk::Result::ERROR_OUT_OF_DEVICE_MEMORY)?;

        // Host-visible allocations must actually be mappable.
        if matches!(usage, MemoryUsage::HostUpload | MemoryUsage::HostDownload) {
            let flags = self.mem_props.memory_types[memory_type_index as usize].property_flags;
            if !flags.contains(vk::MemoryPropertyFlags::HOST_VISIBLE) {
                memory_type_index = self
                    .pick_memory_type(
                        requirements.memory_type_bits,
                        vk::MemoryPropertyFlags::HOST_VISIBLE,
                        vk::MemoryPropertyFlags::HOST_COHERENT,
                    )
                    .unwrap_or(memory_type_index);
            }
        }

        let mut dedicated = vk::MemoryDedicatedAllocateInfo::default();
        if let Some(buffer) = dedicated_buffer {
            dedicated = dedicated.buffer(buffer);
        }
        if let Some(image) = dedicated_image {
            dedicated = dedicated.image(image);
        }

        let alloc_info = vk::MemoryAllocateInfo::default()
            .allocation_size(requirements.size)
            .memory_type_index(memory_type_index)
            .push_next(&mut dedicated);

        let memory = unsafe { self.device.allocate_memory(&alloc_info, None)? };
        Ok(Allocation {
            memory,
            offset: 0,
            size: requirements.size,
        })
    }

    pub(crate) fn allocate_memory(
        &self,
        requirements: &vk::MemoryRequirements,
        usage: MemoryUsage,
    ) -> Result<Allocation, vk::Result> {
        self.allocate_inner(requirements, usage, None, None)
    }

    pub(crate) fn create_buffer(
        &self,
        create_info: &vk::BufferCreateInfo,
        usage: MemoryUsage,
    ) -> Result<(vk::Buffer, Allocation), vk::Result> {
        let buffer = unsafe { self.device.create_buffer(create_info, None)? };
        let requirements = unsafe { self.device.get_buffer_memory_requirements(buffer) };
        let allocation = match self.allocate_inner(&requirements, usage, Some(buffer), None) {
            Ok(a) => a,
            Err(e) => {
                unsafe { self.device.destroy_buffer(buffer, None) };
                return Err(e);
            }
        };
        if let Err(e) = unsafe {
            self.device
                .bind_buffer_memory(buffer, allocation.memory, allocation.offset)
        } {
            unsafe {
                self.device.destroy_buffer(buffer, None);
                self.device.free_memory(allocation.memory, None);
            }
            return Err(e);
        }
        Ok((buffer, allocation))
    }

    pub(crate) fn create_image(
        &self,
        create_info: &vk::ImageCreateInfo,
        usage: MemoryUsage,
    ) -> Result<(vk::Image, Allocation), vk::Result> {
        let image = unsafe { self.device.create_image(create_info, None)? };
        let requirements = unsafe { self.device.get_image_memory_requirements(image) };
        let allocation = match self.allocate_inner(&requirements, usage, None, Some(image)) {
            Ok(a) => a,
            Err(e) => {
                unsafe { self.device.destroy_image(image, None) };
                return Err(e);
            }
        };
        if let Err(e) = unsafe {
            self.device
                .bind_image_memory(image, allocation.memory, allocation.offset)
        } {
            unsafe {
                self.device.destroy_image(image, None);
                self.device.free_memory(allocation.memory, None);
            }
            return Err(e);
        }
        Ok((image, allocation))
    }

    pub(crate) fn map_memory(&self, allocation: &Allocation) -> Result<*mut c_void, vk::Result> {
        if allocation.memory == vk::DeviceMemory::null() {
            return Err(vk::Result::ERROR_UNKNOWN);
        }
        let ptr = unsafe {
            self.device.map_memory(
                allocation.memory,
                allocation.offset,
                allocation.size,
                vk::MemoryMapFlags::empty(),
            )?
        };
        Ok(ptr)
    }

    pub(crate) fn unmap_memory(&self, allocation: &Allocation) {
        if allocation.memory != vk::DeviceMemory::null() {
            unsafe { self.device.unmap_memory(allocation.memory) };
        }
    }

    pub(crate) fn destroy_buffer(&self, buffer: vk::Buffer, allocation: &mut Allocation) {
        unsafe {
            if allocation.memory != vk::DeviceMemory::null() {
                self.device.destroy_buffer(buffer, None);
                self.device.free_memory(allocation.memory, None);
                allocation.memory = vk::DeviceMemory::null();
            }
        }
    }

    pub(crate) fn destroy_image(&self, image: vk::Image, allocation: &mut Allocation) {
        unsafe {
            if allocation.memory != vk::DeviceMemory::null() {
                self.device.destroy_image(image, None);
                self.device.free_memory(allocation.memory, None);
                allocation.memory = vk::DeviceMemory::null();
            }
        }
    }

    pub(crate) fn free_memory(&self, allocation: &mut Allocation) {
        unsafe {
            if allocation.memory != vk::DeviceMemory::null() {
                self.device.free_memory(allocation.memory, None);
                allocation.memory = vk::DeviceMemory::null();
            }
        }
    }
}

pub(crate) struct MemoryAllocation {
    pub(crate) allocation: Allocation,
    allocator: Arc<Allocator>,
}

impl MemoryAllocation {
    pub(crate) fn new(
        allocator: Arc<Allocator>,
        memory_requirements: &vk::MemoryRequirements,
        usage: MemoryUsage,
    ) -> Result<Self, VulkanCommonError> {
        let allocation = allocator.allocate_memory(memory_requirements, usage)?;
        Ok(Self {
            allocation,
            allocator,
        })
    }

    pub(crate) fn allocation_info(&self) -> AllocationInfo {
        self.allocation.info()
    }
}

impl Drop for MemoryAllocation {
    fn drop(&mut self) {
        self.allocator.free_memory(&mut self.allocation);
    }
}

pub(crate) struct DecodeInputBufferPool<'a> {
    freelist: Arc<Mutex<Vec<DecodeInputBuffer>>>,
    allocator: Arc<Allocator>,
    profile: Arc<H264DecodeProfileInfo<'a>>,
}

impl<'a> DecodeInputBufferPool<'a> {
    pub(crate) fn new(allocator: Arc<Allocator>, profile: Arc<H264DecodeProfileInfo<'a>>) -> Self {
        Self {
            allocator,
            freelist: Arc::new(Mutex::new(Vec::new())),
            profile,
        }
    }

    pub(crate) fn buffer(&mut self) -> Result<DecodeInputBuffer, VulkanDecoderError> {
        if let Some(buffer) = self.freelist.lock().unwrap().pop() {
            return Ok(buffer);
        }

        DecodeInputBuffer::new(
            self.allocator.clone(),
            &self.profile,
            Arc::downgrade(&self.freelist),
        )
    }
}

pub(crate) struct DecodeInputBuffer {
    pub(crate) buffer: Buffer,
    capacity: u64,
    allocator: Arc<Allocator>,
    pool_freelist: Weak<Mutex<Vec<DecodeInputBuffer>>>,
}

impl DecodeInputBuffer {
    pub(crate) fn new(
        allocator: Arc<Allocator>,
        profile: &H264DecodeProfileInfo,
        pool_freelist: Weak<Mutex<Vec<DecodeInputBuffer>>>,
    ) -> Result<Self, VulkanDecoderError> {
        const INITIAL_SIZE: u64 = 1024 * 1024; // 1MiB
        let buffer = Buffer::new_decode(allocator.clone(), INITIAL_SIZE, profile)?;

        Ok(Self {
            buffer,
            capacity: INITIAL_SIZE,
            allocator,
            pool_freelist,
        })
    }

    /// size must be passed in here for alignment reasons
    pub(crate) fn upload_data(
        &mut self,
        data: &[u8],
        size: u64,
        profile: &H264DecodeProfileInfo,
    ) -> Result<(), VulkanDecoderError> {
        debug_assert!(data.len() as u64 <= size);

        if self.capacity < size {
            let new_capacity = size.max(2 * self.capacity);
            self.buffer = Buffer::new_decode(self.allocator.clone(), new_capacity, profile)?;
            self.capacity = new_capacity;
        }

        unsafe {
            let mem = self.allocator.map_memory(&self.buffer.allocation)?;
            let slice = std::slice::from_raw_parts_mut(mem.cast::<u8>(), data.len());
            slice.copy_from_slice(data);
            self.allocator.unmap_memory(&self.buffer.allocation);
        }

        Ok(())
    }

    pub(crate) fn release_to_pool(self) {
        if let Some(pool_freelist) = self.pool_freelist.upgrade() {
            pool_freelist.lock().unwrap().push(self);
        }
    }
}

pub(crate) struct Buffer {
    pub(crate) buffer: vk::Buffer,
    pub(crate) allocation: Allocation,
    allocator: Arc<Allocator>,
    transfer_direction: TransferDirection,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TransferDirection {
    GpuToMem,
    MemToGpu,
}

impl Buffer {
    pub(crate) fn new_decode(
        allocator: Arc<Allocator>,
        size: u64,
        profile: &H264DecodeProfileInfo,
    ) -> Result<Self, VulkanCommonError> {
        let mut profile_list_info = vk::VideoProfileListInfoKHR::default()
            .profiles(std::slice::from_ref(&profile.profile_info.profile_info));

        let buffer_create_info = vk::BufferCreateInfo::default()
            .size(size)
            .usage(vk::BufferUsageFlags::VIDEO_DECODE_SRC_KHR)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .push_next(&mut profile_list_info);

        Self::new(allocator, buffer_create_info, TransferDirection::MemToGpu)
    }

    pub(crate) fn new_encode(
        allocator: Arc<Allocator>,
        size: u64,
        profile: &ProfileInfo,
    ) -> Result<Self, VulkanCommonError> {
        let mut profile_list_info = vk::VideoProfileListInfoKHR::default()
            .profiles(std::slice::from_ref(&profile.profile_info));

        let buffer_create_info = vk::BufferCreateInfo::default()
            .size(size)
            .usage(vk::BufferUsageFlags::VIDEO_ENCODE_DST_KHR)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .push_next(&mut profile_list_info);

        Self::new(allocator, buffer_create_info, TransferDirection::GpuToMem)
    }

    pub(crate) fn new_transfer(
        allocator: Arc<Allocator>,
        size: u64,
        direction: TransferDirection,
    ) -> Result<Self, VulkanCommonError> {
        let usage = match direction {
            TransferDirection::GpuToMem => vk::BufferUsageFlags::TRANSFER_DST,
            TransferDirection::MemToGpu => vk::BufferUsageFlags::TRANSFER_SRC,
        };

        let buffer_create_info = vk::BufferCreateInfo::default()
            .size(size)
            .usage(usage)
            .sharing_mode(vk::SharingMode::EXCLUSIVE);

        Self::new(allocator, buffer_create_info, direction)
    }

    pub(crate) fn new_transfer_with_data(
        allocator: Arc<Allocator>,
        data: &[u8],
    ) -> Result<Self, VulkanCommonError> {
        let mut result =
            Self::new_transfer(allocator, data.len() as u64, TransferDirection::MemToGpu)?;
        result.copy_data_into(data)?;

        Ok(result)
    }

    fn new(
        allocator: Arc<Allocator>,
        create_info: vk::BufferCreateInfo,
        transfer_direction: TransferDirection,
    ) -> Result<Self, VulkanCommonError> {
        let usage = match transfer_direction {
            TransferDirection::GpuToMem => MemoryUsage::HostDownload,
            TransferDirection::MemToGpu => MemoryUsage::HostUpload,
        };

        let (buffer, allocation) = allocator.create_buffer(&create_info, usage)?;

        Ok(Self {
            buffer,
            allocation,
            allocator,
            transfer_direction,
        })
    }

    /// ## Safety
    /// the buffer has to be mappable and readable
    pub(crate) unsafe fn download_data_from_buffer(
        &mut self,
        size: usize,
    ) -> Result<Vec<u8>, VulkanCommonError> {
        unsafe { self.download_data_from_buffer_at(0, size) }
    }

    /// ## Safety
    /// the buffer has to be mappable and readable.
    /// `offset + size` must not exceed the buffer allocation size.
    pub(crate) unsafe fn download_data_from_buffer_at(
        &mut self,
        offset: usize,
        size: usize,
    ) -> Result<Vec<u8>, VulkanCommonError> {
        let output;
        unsafe {
            let memory = self.allocator.map_memory(&self.allocation)?;
            let memory_slice = std::slice::from_raw_parts(memory.cast::<u8>().add(offset), size);
            output = memory_slice.to_vec();
            self.allocator.unmap_memory(&self.allocation);
        }

        Ok(output)
    }

    fn copy_data_into(&mut self, data: &[u8]) -> Result<(), VulkanCommonError> {
        if self.transfer_direction != TransferDirection::MemToGpu {
            return Err(VulkanCommonError::UploadToImproperBuffer);
        }

        unsafe {
            let mem = self.allocator.map_memory(&self.allocation)?;
            let slice = std::slice::from_raw_parts_mut(mem.cast::<u8>(), data.len());
            slice.copy_from_slice(data);
            self.allocator.unmap_memory(&self.allocation);
        }

        Ok(())
    }
}

impl Drop for Buffer {
    fn drop(&mut self) {
        self.allocator
            .destroy_buffer(self.buffer, &mut self.allocation);
    }
}

impl std::ops::Deref for Buffer {
    type Target = vk::Buffer;

    fn deref(&self) -> &Self::Target {
        &self.buffer
    }
}

pub(crate) struct Image {
    pub(crate) image: vk::Image,
    allocation: Allocation,
    allocator: Arc<Allocator>,
    tracker: Arc<Mutex<ImageLayoutTracker>>,
    pub(crate) device: Arc<Device>,
    pub(crate) extent: vk::Extent3D,
}

#[derive(Debug, Copy, Clone, Hash, PartialEq, Eq)]
pub struct ImageKey(u64);

impl Image {
    pub(crate) fn new(
        allocator: Arc<Allocator>,
        image_create_info: &vk::ImageCreateInfo,
        tracker: Arc<Mutex<ImageLayoutTracker>>,
    ) -> Result<Self, VulkanCommonError> {
        let extent = image_create_info.extent;

        let (image, allocation) =
            allocator.create_image(image_create_info, MemoryUsage::DeviceLocal)?;

        tracker.lock().unwrap().register_image(
            ImageKey(image.as_raw()),
            image_create_info.initial_layout,
            image_create_info.array_layers as usize,
        )?;

        Ok(Image {
            image,
            allocation,
            device: allocator.device.clone(),
            allocator,
            tracker,
            extent,
        })
    }

    pub(crate) fn new_encode(
        device: &EncodingDevice,
        extent: vk::Extent3D,
        profile: &ProfileInfo,
        additional_queue_index: u32,
        tracker: Arc<Mutex<ImageLayoutTracker>>,
    ) -> Result<Self, VulkanCommonError> {
        let mut profile_list_info = vk::VideoProfileListInfoKHR::default()
            .profiles(std::slice::from_ref(&profile.profile_info));
        let queue_indices = [
            device.encode_queues.family_index as u32,
            additional_queue_index,
        ];
        let encode_image_info = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(vk::Format::G8_B8R8_2PLANE_420_UNORM)
            .extent(extent)
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::OPTIMAL)
            .usage(vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::VIDEO_ENCODE_SRC_KHR)
            .sharing_mode(vk::SharingMode::CONCURRENT)
            .queue_family_indices(&queue_indices)
            .initial_layout(vk::ImageLayout::UNDEFINED)
            .push_next(&mut profile_list_info);

        Self::new(device.allocator.clone(), &encode_image_info, tracker)
    }

    pub(crate) fn transition_layout_raw(
        &self,
        command_buffer: vk::CommandBuffer,
        layout: &mut [vk::ImageLayout],
        stages: std::ops::Range<vk::PipelineStageFlags2>,
        accesses: std::ops::Range<vk::AccessFlags2>,
        new_layout: vk::ImageLayout,
        subresource_range: vk::ImageSubresourceRange,
    ) -> Result<(), VulkanCommonError> {
        let barrier = vk::ImageMemoryBarrier2::default()
            .src_stage_mask(stages.start)
            .dst_stage_mask(stages.end)
            .src_access_mask(accesses.start)
            .dst_access_mask(accesses.end)
            .new_layout(new_layout)
            .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .image(self.image)
            .subresource_range(subresource_range);

        let end = if subresource_range.layer_count == vk::REMAINING_ARRAY_LAYERS {
            layout.len()
        } else {
            subresource_range.base_array_layer as usize + subresource_range.layer_count as usize
        };

        let mut current_old_layout = None;
        let mut current_start = None;

        for (i, layout) in layout[subresource_range.base_array_layer as usize..end]
            .iter()
            .enumerate()
        {
            let i = i + subresource_range.base_array_layer as usize;

            if current_old_layout.is_none() {
                if *layout == new_layout {
                    continue;
                }

                current_old_layout = Some(*layout);
                current_start = Some(i);
                continue;
            }

            if let Some(old) = current_old_layout {
                if old == *layout {
                    continue;
                }

                let start = current_start.unwrap();

                let barrier =
                    barrier
                        .old_layout(old)
                        .subresource_range(vk::ImageSubresourceRange {
                            base_array_layer: start as u32,
                            layer_count: (i - start) as u32,
                            ..subresource_range
                        });

                unsafe {
                    self.device.cmd_pipeline_barrier2(
                        command_buffer,
                        &vk::DependencyInfo::default().image_memory_barriers(&[barrier]),
                    );
                }

                if *layout != new_layout {
                    current_old_layout = Some(*layout);
                    current_start = Some(i);
                } else {
                    current_old_layout = None;
                    current_start = None;
                }
            }
        }

        if let Some(old) = current_old_layout {
            let start = current_start.unwrap();

            let barrier = barrier
                .old_layout(old)
                .subresource_range(vk::ImageSubresourceRange {
                    base_array_layer: start as u32,
                    layer_count: (end - start) as u32,
                    ..subresource_range
                });

            unsafe {
                self.device.cmd_pipeline_barrier2(
                    command_buffer,
                    &vk::DependencyInfo::default().image_memory_barriers(&[barrier]),
                );
            }
        }

        for layout in layout[subresource_range.base_array_layer as usize..end].iter_mut() {
            *layout = new_layout;
        }

        Ok(())
    }

    pub(crate) fn transition_layout(
        &self,
        command_buffer: &mut OpenCommandBuffer,
        stages: std::ops::Range<vk::PipelineStageFlags2>,
        accesses: std::ops::Range<vk::AccessFlags2>,
        new_layout: vk::ImageLayout,
        subresource_range: vk::ImageSubresourceRange,
    ) -> Result<(), VulkanCommonError> {
        let raw_buffer = command_buffer.buffer();
        let layout = command_buffer.image_layout(self.key(), &self.tracker)?;

        self.transition_layout_raw(
            raw_buffer,
            layout,
            stages,
            accesses,
            new_layout,
            subresource_range,
        )
    }

    pub(crate) fn transition_layout_single_layer(
        &self,
        command_buffer: &mut OpenCommandBuffer,
        stages: std::ops::Range<vk::PipelineStageFlags2>,
        accesses: std::ops::Range<vk::AccessFlags2>,
        new_layout: vk::ImageLayout,
        base_array_layer: u32,
    ) -> Result<(), VulkanCommonError> {
        self.transition_layout(
            command_buffer,
            stages,
            accesses,
            new_layout,
            vk::ImageSubresourceRange {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                base_array_layer,
                layer_count: 1,
                base_mip_level: 0,
                level_count: 1,
            },
        )
    }

    pub(crate) fn key(&self) -> ImageKey {
        ImageKey(self.image.as_raw())
    }

    #[cfg_attr(not(feature = "transcoder"), allow(dead_code))]
    pub(crate) fn create_plane_view(
        self: &Arc<Self>,
        layer: u32,
        plane: vk::ImageAspectFlags,
        usage: vk::ImageUsageFlags,
    ) -> Result<ImageView, VulkanCommonError> {
        let mut view_usage_info = vk::ImageViewUsageCreateInfo::default().usage(usage);

        let format = match plane {
            vk::ImageAspectFlags::PLANE_0 => vk::Format::R8_UNORM,
            vk::ImageAspectFlags::PLANE_1 => vk::Format::R8G8_UNORM,
            aspect => return Err(VulkanCommonError::UnsupportedImageAspect(aspect)),
        };

        let view_create_info = vk::ImageViewCreateInfo::default()
            .flags(vk::ImageViewCreateFlags::empty())
            .image(self.image)
            .view_type(vk::ImageViewType::TYPE_2D)
            .format(format)
            .components(vk::ComponentMapping::default())
            .subresource_range(vk::ImageSubresourceRange {
                aspect_mask: plane,
                base_array_layer: layer,
                level_count: 1,
                base_mip_level: 0,
                layer_count: 1,
            })
            .push_next(&mut view_usage_info);

        ImageView::new(self.device.clone(), self.clone(), &view_create_info)
    }
}

impl std::ops::Deref for Image {
    type Target = vk::Image;

    fn deref(&self) -> &Self::Target {
        &self.image
    }
}

impl Drop for Image {
    fn drop(&mut self) {
        if let Err(e) = self.tracker.lock().unwrap().unregister_image(self.key()) {
            tracing::error!("Error while freeing image: {e}")
        }
        self.allocator
            .destroy_image(self.image, &mut self.allocation);
    }
}

pub(crate) struct ImageView {
    pub(crate) view: vk::ImageView,
    pub(crate) _image: Arc<Image>,
    pub(crate) device: Arc<Device>,
}

impl ImageView {
    pub(crate) fn new(
        device: Arc<Device>,
        image: Arc<Image>,
        create_info: &vk::ImageViewCreateInfo,
    ) -> Result<Self, VulkanCommonError> {
        let view = unsafe { device.create_image_view(create_info, None)? };

        Ok(ImageView {
            view,
            _image: image,
            device: device.clone(),
        })
    }
}

impl Drop for ImageView {
    fn drop(&mut self) {
        unsafe { self.device.destroy_image_view(self.view, None) };
    }
}
