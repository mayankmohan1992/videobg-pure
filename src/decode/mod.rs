//! Video decode: container demuxing + Vulkan-Video H.264 decode → DMA-BUF.

pub mod demux;
pub mod video;

pub use video::GpuPref;
