use std::{
    os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd},
    rc::Rc,
};

use ash::vk;

use crate::render::RendererError;

use super::device::VulkanDevice;

/// A read-only `vk::Buffer` (`TRANSFER_SRC`) backed by an imported `dma-buf` fd
/// (e.g., `/dev/udmabuf`) for direct transfer-queue `vkCmdCopyBufferToImage` without a CPU copy.
pub(super) struct ImportedDmabufBuffer {
    device: Rc<VulkanDevice>,
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
    #[allow(dead_code)]
    size: u64,
}

impl Drop for ImportedDmabufBuffer {
    fn drop(&mut self) {
        unsafe {
            self.device.device.destroy_buffer(self.buffer, None);
            self.device.device.free_memory(self.memory, None);
        }
    }
}

impl ImportedDmabufBuffer {
    pub(super) fn import(
        device: &Rc<VulkanDevice>,
        fd: &OwnedFd,
        size: u64,
    ) -> Result<Self, RendererError> {
        if size == 0 {
            return Err(RendererError::ImportFailed);
        }
        let mut external = vk::ExternalMemoryBufferCreateInfo::default()
            .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let buffer_info = vk::BufferCreateInfo::default()
            .size(size)
            .usage(vk::BufferUsageFlags::TRANSFER_SRC)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .push_next(&mut external);
        let buffer =
            unsafe { device.device.create_buffer(&buffer_info, None) }.map_err(|error| {
                device.note_vk_error(error);
                log::warn!("vulkan dma-buf buffer creation failed: {error}");
                device.map_error(RendererError::ImportFailed)
            })?;

        let mut fd_properties = vk::MemoryFdPropertiesKHR::default();
        if let Err(error) = unsafe {
            device.external_memory.get_memory_fd_properties(
                vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT,
                fd.as_raw_fd(),
                &mut fd_properties,
            )
        } {
            unsafe { device.device.destroy_buffer(buffer, None) };
            device.note_vk_error(error);
            log::warn!("vulkan dma-buf buffer memory properties failed: {error}");
            return Err(device.map_error(RendererError::ImportFailed));
        }

        let requirements = unsafe { device.device.get_buffer_memory_requirements(buffer) };
        if requirements.size > size {
            unsafe { device.device.destroy_buffer(buffer, None) };
            log::warn!(
                "vulkan dma-buf buffer requires {} bytes, backing has {size}",
                requirements.size
            );
            return Err(RendererError::ImportFailed);
        }

        let type_bits = requirements.memory_type_bits & fd_properties.memory_type_bits;
        let Some(memory_type_index) = memory_type_index(&device.memory_properties, type_bits)
        else {
            unsafe { device.device.destroy_buffer(buffer, None) };
            log::warn!("no vulkan memory type can import the dma-buf buffer");
            return Err(RendererError::ImportFailed);
        };

        let duplicated = match duplicate_fd(fd) {
            Ok(dup) => dup,
            Err(error) => {
                unsafe { device.device.destroy_buffer(buffer, None) };
                return Err(error);
            }
        };

        let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().buffer(buffer);
        let mut imported = vk::ImportMemoryFdInfoKHR::default()
            .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT)
            .fd(duplicated.as_raw_fd());
        let allocate = vk::MemoryAllocateInfo::default()
            .allocation_size(requirements.size)
            .memory_type_index(memory_type_index)
            .push_next(&mut imported)
            .push_next(&mut dedicated);

        let memory = match unsafe { device.device.allocate_memory(&allocate, None) } {
            Ok(memory) => {
                let _ = duplicated.into_raw_fd();
                memory
            }
            Err(error) => {
                unsafe { device.device.destroy_buffer(buffer, None) };
                device.note_vk_error(error);
                log::warn!("vulkan dma-buf buffer memory import failed: {error}");
                return Err(device.map_error(RendererError::ImportFailed));
            }
        };

        if let Err(error) = unsafe { device.device.bind_buffer_memory(buffer, memory, 0) } {
            unsafe {
                device.device.free_memory(memory, None);
                device.device.destroy_buffer(buffer, None);
            }
            device.note_vk_error(error);
            log::warn!("vulkan dma-buf buffer bind failed: {error}");
            return Err(device.map_error(RendererError::ImportFailed));
        }

        Ok(Self { device: Rc::clone(device), buffer, memory, size })
    }

    pub(super) fn buffer(&self) -> vk::Buffer {
        self.buffer
    }
}

pub(super) fn import_memory(
    device: &VulkanDevice,
    image: vk::Image,
    plane: &OwnedFd,
    plane_aspect: Option<vk::ImageAspectFlags>,
) -> Result<vk::DeviceMemory, RendererError> {
    let mut fd_properties = vk::MemoryFdPropertiesKHR::default();
    unsafe {
        device
            .external_memory
            .get_memory_fd_properties(
                vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT,
                plane.as_raw_fd(),
                &mut fd_properties,
            )
            .map_err(|error| {
                device.note_vk_error(error);
                log::error!("vulkan dma-buf memory properties failed: {error}");
                device.map_error(RendererError::ImportFailed)
            })?;
    }
    let requirements = memory_requirements(device, image, plane_aspect);
    let type_bits = requirements.memory_type_bits & fd_properties.memory_type_bits;
    let Some(memory_type_index) = memory_type_index(&device.memory_properties, type_bits) else {
        log::error!("no vulkan memory type can import the dma-buf");
        return Err(RendererError::ImportFailed);
    };
    let duplicated = duplicate_fd(plane)?;
    let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);
    let mut imported = vk::ImportMemoryFdInfoKHR::default()
        .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT)
        .fd(duplicated.as_raw_fd());
    let mut allocate = vk::MemoryAllocateInfo::default()
        .allocation_size(requirements.size)
        .memory_type_index(memory_type_index)
        .push_next(&mut imported);
    if plane_aspect.is_none() {
        allocate = allocate.push_next(&mut dedicated);
    }
    match unsafe { device.device.allocate_memory(&allocate, None) } {
        Ok(memory) => {
            let _ = duplicated.into_raw_fd();
            Ok(memory)
        }
        Err(error) => {
            device.note_vk_error(error);
            log::error!("vulkan dma-buf memory import failed: {error}");
            Err(device.map_error(RendererError::ImportFailed))
        }
    }
}

fn memory_requirements(
    device: &VulkanDevice,
    image: vk::Image,
    plane_aspect: Option<vk::ImageAspectFlags>,
) -> vk::MemoryRequirements {
    let mut requirements = vk::MemoryRequirements2::default();
    let mut info = vk::ImageMemoryRequirementsInfo2::default().image(image);
    if let Some(aspect) = plane_aspect {
        let mut plane = vk::ImagePlaneMemoryRequirementsInfo::default().plane_aspect(aspect);
        info = info.push_next(&mut plane);
        unsafe {
            device
                .device
                .get_image_memory_requirements2(&info, &mut requirements);
        }
    } else {
        unsafe {
            device
                .device
                .get_image_memory_requirements2(&info, &mut requirements);
        }
    }
    requirements.memory_requirements
}

fn memory_type_index(
    properties: &vk::PhysicalDeviceMemoryProperties,
    type_bits: u32,
) -> Option<u32> {
    (0..properties.memory_type_count).find(|index| type_bits & (1 << index) != 0)
}

pub(super) fn duplicate_fd(fd: &OwnedFd) -> Result<OwnedFd, RendererError> {
    let raw = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
    if raw < 0 {
        log::error!("failed to duplicate a dma-buf fd: {}", std::io::Error::last_os_error());
        return Err(RendererError::ImportFailed);
    }
    Ok(unsafe { OwnedFd::from_raw_fd(raw) })
}
