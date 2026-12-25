//! Host-visible staging and device-local image memory.
//!
//! Jay allocates the same way (`Config::i_am_prototyping` plus `gpu-alloc-ash`).
//! dma-buf import stays on dedicated memory in `memory::import_memory`.

use std::{cell::Cell, ptr::NonNull, rc::Rc};

use {
    ash::vk,
    gpu_alloc::{MemoryBlock, UsageFlags},
    gpu_alloc_ash::AshMemoryDevice,
};

use {super::device::VulkanDevice, crate::render::RendererError};

pub(super) struct GpuAllocation {
    device: Rc<VulkanDevice>,
    memory: vk::DeviceMemory,
    offset: u64,
    block: Cell<Option<MemoryBlock<vk::DeviceMemory>>>,
    mapped: Cell<Option<NonNull<u8>>>,
}

impl GpuAllocation {
    pub(super) fn memory(&self) -> vk::DeviceMemory {
        self.memory
    }

    pub(super) fn offset(&self) -> u64 {
        self.offset
    }

    /// Persistently map the full allocation for repeated CPU writes (e.g. `CpuWorker` staging).
    /// Must be unmapped before `dealloc` in `Drop`.
    pub(super) fn map_persistent(&self) -> Result<(NonNull<u8>, usize), String> {
        self.with_block(|block| {
            let size = usize::try_from(block.size())
                .map_err(|_| "vulkan allocation size exceeds address space".to_string())?;
            if let Some(ptr) = self.mapped.get() {
                return Ok((ptr, size));
            }
            let ptr = unsafe { block.map(AshMemoryDevice::wrap(&self.device.device), 0, size) }
                .map_err(|error| format!("vulkan persistent map failed: {error}"))?;
            self.mapped.set(Some(ptr));
            Ok((ptr, size))
        })
    }

    /// Flush non-coherent host writes on the main thread before GPU transfer submission.
    /// No-op for `HOST_COHERENT` memory.
    pub(super) fn flush_non_coherent(&self, offset: u64, size: u64) -> Result<(), String> {
        self.with_block(|block| {
            unsafe { block.flush_range(AshMemoryDevice::wrap(&self.device.device), offset, size) }
                .map_err(|error| format!("vulkan flush_range failed: {error}"))
        })
    }

    pub(super) fn write_bytes(&self, offset: u64, data: &[u8]) -> Result<(), String> {
        self.with_block(|block| {
            unsafe { block.write_bytes(AshMemoryDevice::wrap(&self.device.device), offset, data) }
                .map_err(|error| format!("vulkan host write failed: {error}"))
        })
    }

    pub(super) fn read_bytes(&self, offset: u64, data: &mut [u8]) -> Result<(), String> {
        self.with_block(|block| {
            unsafe { block.read_bytes(AshMemoryDevice::wrap(&self.device.device), offset, data) }
                .map_err(|error| format!("vulkan host read failed: {error}"))
        })
    }

    fn with_block<T>(
        &self,
        body: impl FnOnce(&mut MemoryBlock<vk::DeviceMemory>) -> Result<T, String>,
    ) -> Result<T, String> {
        let mut block = self
            .block
            .take()
            .expect("vulkan allocation used while it was being mapped");
        let result = body(&mut block);
        self.block.set(Some(block));
        result
    }
}

impl Drop for GpuAllocation {
    fn drop(&mut self) {
        let Some(mut block) = self.block.take() else {
            return;
        };
        unsafe {
            if self.mapped.take().is_some() {
                block.unmap(AshMemoryDevice::wrap(&self.device.device));
            }
            self.device
                .allocator()
                .dealloc(AshMemoryDevice::wrap(&self.device.device), block);
        }
    }
}

pub(super) struct AllocatedBuffer {
    device: Rc<VulkanDevice>,
    buffer: vk::Buffer,
    size: u64,
    allocation: GpuAllocation,
    mapped_ptr: Option<NonNull<u8>>,
}

impl AllocatedBuffer {
    pub(super) fn create(
        device: &Rc<VulkanDevice>,
        size: u64,
        usage: vk::BufferUsageFlags,
        memory_usage: UsageFlags,
    ) -> Result<Self, String> {
        let info = vk::BufferCreateInfo::default()
            .size(size)
            .usage(usage)
            .sharing_mode(vk::SharingMode::EXCLUSIVE);
        let buffer = unsafe { device.device.create_buffer(&info, None) }
            .map_err(|error| format!("vulkan buffer creation failed: {error}"))?;
        let requirements = unsafe { device.device.get_buffer_memory_requirements(buffer) };
        let allocation = match device.allocate(requirements, memory_usage) {
            Ok(allocation) => allocation,
            Err(error) => {
                unsafe { device.device.destroy_buffer(buffer, None) };
                return Err(error);
            }
        };
        if let Err(error) = unsafe {
            device
                .device
                .bind_buffer_memory(buffer, allocation.memory(), allocation.offset())
        } {
            unsafe { device.device.destroy_buffer(buffer, None) };
            return Err(format!("vulkan buffer bind failed: {error}"));
        }
        Ok(Self {
            device: device.clone(),
            buffer,
            size,
            allocation,
            mapped_ptr: None,
        })
    }

    /// Create a host-visible buffer with a persistent CPU mapping (`mapped_ptr` valid until `Drop`).
    pub(super) fn create_persistently_mapped(
        device: &Rc<VulkanDevice>,
        size: u64,
        usage: vk::BufferUsageFlags,
    ) -> Result<Self, String> {
        let mut buffer =
            Self::create(device, size, usage, UsageFlags::UPLOAD | UsageFlags::HOST_ACCESS)?;
        let (ptr, _mapped_size) = buffer.allocation.map_persistent()?;
        buffer.mapped_ptr = Some(ptr);
        Ok(buffer)
    }

    pub(super) fn buffer(&self) -> vk::Buffer {
        self.buffer
    }

    pub(super) fn size(&self) -> u64 {
        self.size
    }

    pub(super) fn mapped_ptr(&self) -> Option<NonNull<u8>> {
        self.mapped_ptr
    }

    pub(super) fn flush_non_coherent(&self, offset: u64, size: u64) -> Result<(), String> {
        self.allocation.flush_non_coherent(offset, size)
    }

    pub(super) fn write(&self, bytes: &[u8]) -> Result<(), String> {
        self.allocation.write_bytes(0, bytes)
    }

    pub(super) fn read(&self, bytes: &mut [u8]) -> Result<(), String> {
        self.allocation.read_bytes(0, bytes)
    }
}

impl Drop for AllocatedBuffer {
    fn drop(&mut self) {
        unsafe { self.device.device.destroy_buffer(self.buffer, None) };
    }
}

impl VulkanDevice {
    pub(super) fn allocate(
        self: &Rc<Self>,
        requirements: vk::MemoryRequirements,
        usage: UsageFlags,
    ) -> Result<GpuAllocation, String> {
        let request = gpu_alloc::Request {
            size: requirements.size,
            align_mask: requirements.alignment.saturating_sub(1),
            usage,
            memory_types: requirements.memory_type_bits,
        };
        let block = unsafe {
            self.allocator()
                .alloc(AshMemoryDevice::wrap(&self.device), request)
        }
        .map_err(|error| format!("vulkan memory allocation failed: {error}"))?;
        Ok(GpuAllocation {
            device: self.clone(),
            memory: *block.memory(),
            offset: block.offset(),
            block: Cell::new(Some(block)),
            mapped: Cell::new(None),
        })
    }
}

pub(super) fn map_alloc_error(error: String, failed: RendererError) -> RendererError {
    log::error!("{error}");
    failed
}
