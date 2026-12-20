//! Sampled images. Shared memory is copied through a host-visible staging buffer.
//! dma-buf planes stay on dedicated imported memory.

use std::{any::Any, fmt::Debug, os::fd::OwnedFd, rc::Rc};

use {ash::vk, gpu_alloc::UsageFlags};

use crate::{
    dmabuf::DmaBuf,
    drm::{client_format, FormatKind},
    render::{RenderDeviceId, RendererError, ShmImage, Texture},
};

use super::{
    allocator::GpuAllocation,
    command,
    device::VulkanDevice,
    format::vk_format,
    resources::{self, create_view},
};

pub(super) struct VulkanTexture {
    device: Rc<VulkanDevice>,
    device_id: RenderDeviceId,
    image: vk::Image,
    view: vk::ImageView,
    /// Chroma plane of NV12 or P010. Null for a single RGBA texture.
    uv_view: vk::ImageView,
    yuv_mode: u32,
    yuv_size: [f32; 2],
    memory: TextureMemory,
    /// One dup of each distinct dma-buf plane. Empty for uploaded textures.
    planes: Vec<OwnedFd>,
}

enum TextureMemory {
    Gpu(GpuAllocation),
    Imported(Vec<vk::DeviceMemory>),
}

impl Debug for VulkanTexture {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("VulkanTexture").finish()
    }
}

impl Texture for VulkanTexture {
    fn yuv_mode(&self) -> u32 {
        self.yuv_mode
    }

    fn yuv_size(&self) -> [f32; 2] {
        self.yuv_size
    }
}

impl Drop for VulkanTexture {
    fn drop(&mut self) {
        unsafe {
            if self.uv_view != vk::ImageView::null() {
                self.device.device.destroy_image_view(self.uv_view, None);
            }
            self.device.device.destroy_image_view(self.view, None);
            self.device.device.destroy_image(self.image, None);
            if let TextureMemory::Imported(memories) = &mut self.memory {
                for memory in memories.drain(..) {
                    self.device.device.free_memory(memory, None);
                }
            }
        }
    }
}

impl VulkanTexture {
    pub(super) fn device_id(&self) -> RenderDeviceId {
        self.device_id
    }

    pub(super) fn view(&self) -> vk::ImageView {
        self.view
    }

    pub(super) fn uv_view(&self) -> vk::ImageView {
        self.uv_view
    }

    pub(super) fn image(&self) -> vk::Image {
        self.image
    }

    /// A client dma-buf. Each frame acquires it from the foreign queue.
    pub(super) fn foreign(&self) -> bool {
        matches!(self.memory, TextureMemory::Imported(_))
    }

    pub(super) fn plane_fds(&self) -> &[OwnedFd] {
        &self.planes
    }

    pub(super) fn import_dmabuf(
        device: &Rc<VulkanDevice>,
        source: &DmaBuf,
    ) -> Result<Self, RendererError> {
        if source.width <= 0 || source.height <= 0 || source.planes.is_empty() {
            log::warn!("vulkan texture has no positive size or planes");
            return Err(RendererError::ImportFailed);
        }
        let Some(modifiers) = device.formats.by_fourcc.get(&source.format.drm) else {
            log::warn!("vulkan cannot sample {:?}", source.format.drm);
            return Err(RendererError::UnsupportedFormat);
        };
        let Some(modifier) = modifiers.get(&source.modifier.0) else {
            log::warn!(
                "vulkan cannot sample {:?} modifier {:#x}",
                source.format.drm,
                source.modifier.0
            );
            return Err(RendererError::UnsupportedFormat);
        };
        let Some(max) = modifier.sample_max else {
            log::warn!(
                "vulkan cannot sample {:?} modifier {:#x}",
                source.format.drm,
                source.modifier.0
            );
            return Err(RendererError::UnsupportedFormat);
        };
        if source.width as u32 > max.width
            || source.height as u32 > max.height
            || modifier.planes as usize != source.planes.len()
        {
            log::warn!("vulkan texture does not match modifier {:#x} layout", source.modifier.0);
            return Err(RendererError::UnsupportedFormat);
        }
        let disjoint = resources::planes_are_disjoint(&source.planes)?;
        if disjoint && !modifier.disjoint {
            log::warn!("vulkan modifier {:#x} does not support disjoint planes", source.modifier.0);
            return Err(RendererError::UnsupportedFormat);
        }
        let format = vk_format(source.format.drm);
        if format == vk::Format::UNDEFINED {
            return Err(RendererError::UnsupportedFormat);
        }
        let yuv = super::format::yuv_view_formats(source.format.drm);
        let layouts: Vec<vk::SubresourceLayout> = source
            .planes
            .iter()
            .map(|plane| vk::SubresourceLayout {
                offset: plane.offset as u64,
                size: 0,
                row_pitch: plane.stride as u64,
                array_pitch: 0,
                depth_pitch: 0,
            })
            .collect();
        let mut modifier_info = vk::ImageDrmFormatModifierExplicitCreateInfoEXT::default()
            .drm_format_modifier(source.modifier.0)
            .plane_layouts(&layouts);
        let mut external = vk::ExternalMemoryImageCreateInfo::default()
            .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let mut flags =
            if disjoint { vk::ImageCreateFlags::DISJOINT } else { vk::ImageCreateFlags::empty() };
        let view_formats = yuv.map(|(image, luma, chroma)| [image, luma, chroma]);
        let mut format_list = view_formats
            .as_ref()
            .map(|formats| vk::ImageFormatListCreateInfo::default().view_formats(formats));
        if yuv.is_some() {
            flags |= vk::ImageCreateFlags::MUTABLE_FORMAT | vk::ImageCreateFlags::EXTENDED_USAGE;
        }
        let mut image_info = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(format)
            .extent(vk::Extent3D {
                width: source.width as u32,
                height: source.height as u32,
                depth: 1,
            })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
            .usage(vk::ImageUsageFlags::SAMPLED)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::UNDEFINED)
            .flags(flags)
            .push_next(&mut external)
            .push_next(&mut modifier_info);
        if let Some(list) = format_list.as_mut() {
            image_info = image_info.push_next(list);
        }
        let image = unsafe { device.device.create_image(&image_info, None) }.map_err(|error| {
            log::error!("vulkan texture image creation failed: {error}");
            RendererError::ImportFailed
        })?;
        let memory_count = if disjoint { source.planes.len() } else { 1 };
        let mut memories = Vec::with_capacity(memory_count);
        for index in 0..memory_count {
            let aspect = if disjoint { Some(resources::memory_plane(index)?) } else { None };
            match super::memory::import_memory(device, image, &source.planes[index].fd, aspect) {
                Ok(memory) => memories.push(memory),
                Err(error) => {
                    unsafe {
                        for memory in memories {
                            device.device.free_memory(memory, None);
                        }
                        device.device.destroy_image(image, None);
                    }
                    return Err(error);
                }
            }
        }
        if let Err(error) = resources::bind_memory(device, image, &memories, disjoint) {
            unsafe {
                for memory in memories {
                    device.device.free_memory(memory, None);
                }
                device.device.destroy_image(image, None);
            }
            return Err(error);
        }
        let (view, uv_view) = if let Some((_, luma, chroma)) = yuv {
            match plane_views(&device.device, image, luma, chroma) {
                Ok(views) => views,
                Err(error) => {
                    unsafe {
                        for memory in memories {
                            device.device.free_memory(memory, None);
                        }
                        device.device.destroy_image(image, None);
                    }
                    return Err(error);
                }
            }
        } else {
            match create_view(
                &device.device,
                image,
                format,
                resources::component_mapping(!source.format.has_alpha),
            ) {
                Ok(view) => (view, vk::ImageView::null()),
                Err(error) => {
                    unsafe {
                        for memory in memories {
                            device.device.free_memory(memory, None);
                        }
                        device.device.destroy_image(image, None);
                    }
                    return Err(error);
                }
            }
        };
        let planes = match distinct_plane_fds(&source.planes) {
            Ok(planes) => planes,
            Err(error) => {
                unsafe {
                    if uv_view != vk::ImageView::null() {
                        device.device.destroy_image_view(uv_view, None);
                    }
                    device.device.destroy_image_view(view, None);
                    for memory in memories {
                        device.device.free_memory(memory, None);
                    }
                    device.device.destroy_image(image, None);
                }
                return Err(error);
            }
        };
        let yuv_mode = match source.format.drm {
            drm::buffer::DrmFourcc::P010 => crate::render::color_pipeline::YUV_BT709_LIMITED_10,
            drm::buffer::DrmFourcc::Nv12 => crate::render::color_pipeline::YUV_BT709_LIMITED_8,
            _ => 0,
        };
        Ok(Self {
            device: device.clone(),
            device_id: device.device_id(),
            image,
            view,
            uv_view,
            yuv_mode,
            yuv_size: [source.width as f32, source.height as f32],
            memory: TextureMemory::Imported(memories),
            planes,
        })
    }

    pub(super) fn import_shm(
        device: &Rc<VulkanDevice>,
        image: ShmImage<'_>,
    ) -> Result<Self, RendererError> {
        let Some(described) = client_format(image.fourcc) else {
            log::warn!("vulkan shared-memory import does not support {:?}", image.fourcc);
            return Err(RendererError::UnsupportedFormat);
        };
        if !matches!(described.kind, FormatKind::Rgb8 | FormatKind::Rgb10 | FormatKind::Fp16) {
            log::warn!("vulkan shared-memory import does not support {:?}", image.fourcc);
            return Err(RendererError::UnsupportedFormat);
        }
        let format = vk_format(image.fourcc);
        if format == vk::Format::UNDEFINED {
            log::warn!("vulkan shared-memory import does not support {:?}", image.fourcc);
            return Err(RendererError::UnsupportedFormat);
        }
        let Some(max) = device.formats.shm_max.get(&format) else {
            log::warn!("vulkan SHM format {format:?} is not supported");
            return Err(RendererError::UnsupportedFormat);
        };
        let bpp = described.bpp as usize;
        checked_rows(image.bytes, image.width, image.height, image.stride, bpp)?;
        if (image.width as u32) > max.width || (image.height as u32) > max.height {
            log::warn!(
                "vulkan SHM image {}x{} exceeds max {}x{}",
                image.width,
                image.height,
                max.width,
                max.height
            );
            return Err(RendererError::UploadFailed);
        }
        upload_sampled(
            device,
            image.bytes,
            image.width,
            image.height,
            image.stride,
            bpp,
            format,
            resources::component_mapping(!described.has_alpha),
            RendererError::ImportFailed,
        )
    }

    pub(super) fn upload_rgba(
        device: &Rc<VulkanDevice>,
        pixels: &[u8],
        width: i32,
        height: i32,
    ) -> Result<Self, RendererError> {
        let Some(max) = device.formats.shm_max.get(&vk::Format::R8G8B8A8_UNORM) else {
            log::warn!("vulkan RGBA upload format is not supported");
            return Err(RendererError::UploadFailed);
        };
        let row_bytes = usize::try_from(width)
            .ok()
            .and_then(|width| width.checked_mul(4))
            .ok_or_else(|| {
                log::warn!("vulkan rgba upload has no positive size");
                RendererError::UploadFailed
            })?;
        checked_rows(pixels, width, height, row_bytes, 4)?;
        if (width as u32) > max.width || (height as u32) > max.height {
            log::warn!(
                "vulkan RGBA upload {}x{} exceeds max {}x{}",
                width,
                height,
                max.width,
                max.height
            );
            return Err(RendererError::UploadFailed);
        }
        upload_sampled(
            device,
            pixels,
            width,
            height,
            row_bytes,
            4,
            vk::Format::R8G8B8A8_UNORM,
            resources::component_mapping(false),
            RendererError::UploadFailed,
        )
    }
}

pub(super) fn sampled_texture<'a>(
    texture: &'a dyn Texture,
    device_id: RenderDeviceId,
) -> Option<&'a VulkanTexture> {
    let Some(texture) = (texture as &dyn Any).downcast_ref::<VulkanTexture>() else {
        log::error!("renderer received a texture from a different backend");
        return None;
    };
    if texture.device_id != device_id {
        log::error!("renderer received a texture from a different device");
        return None;
    }
    Some(texture)
}

fn checked_rows(
    bytes: &[u8],
    width: i32,
    height: i32,
    stride: usize,
    bytes_per_pixel: usize,
) -> Result<(), RendererError> {
    if width <= 0 || height <= 0 || bytes_per_pixel == 0 {
        log::warn!("vulkan texture upload has no positive size");
        return Err(RendererError::UploadFailed);
    }
    let row_bytes = usize::try_from(width)
        .ok()
        .and_then(|width| width.checked_mul(bytes_per_pixel));
    let Some(row_bytes) = row_bytes else {
        return Err(RendererError::UploadFailed);
    };
    if stride < row_bytes {
        log::warn!("vulkan texture stride {stride} does not cover {width} pixels");
        return Err(RendererError::UploadFailed);
    }
    let Some(needed) = usize::try_from(height)
        .ok()
        .and_then(|height| stride.checked_mul(height))
    else {
        return Err(RendererError::UploadFailed);
    };
    if bytes.len() < needed {
        log::warn!("vulkan texture upload is shorter than its stride");
        return Err(RendererError::UploadFailed);
    }
    Ok(())
}

fn upload_sampled(
    device: &Rc<VulkanDevice>,
    bytes: &[u8],
    width: i32,
    height: i32,
    stride: usize,
    bytes_per_pixel: usize,
    format: vk::Format,
    components: vk::ComponentMapping,
    failed: RendererError,
) -> Result<VulkanTexture, RendererError> {
    let row_bytes = (width as usize)
        .checked_mul(bytes_per_pixel)
        .ok_or_else(|| failed.clone())?;
    let height_usize = height as usize;
    let direct_row_texels = if stride % bytes_per_pixel == 0 {
        u32::try_from(stride / bytes_per_pixel).ok()
    } else {
        None
    };
    let (copy_bytes, row_texels, packed_storage): (usize, u32, Option<Vec<u8>>) =
        if let Some(row_texels) = direct_row_texels {
            let copy_bytes = stride
                .checked_mul(height_usize)
                .ok_or_else(|| failed.clone())?;
            (copy_bytes, row_texels, None)
        } else {
            let copy_bytes = row_bytes
                .checked_mul(height_usize)
                .ok_or_else(|| failed.clone())?;
            let mut packed = Vec::with_capacity(copy_bytes);
            for row in 0..height_usize {
                let start = row * stride;
                packed.extend_from_slice(&bytes[start..start + row_bytes]);
            }
            (copy_bytes, 0, Some(packed))
        };
    let upload_slice: &[u8] = match &packed_storage {
        Some(packed) => packed.as_slice(),
        None => &bytes[..copy_bytes],
    };
    let info = vk::ImageCreateInfo::default()
        .image_type(vk::ImageType::TYPE_2D)
        .format(format)
        .extent(vk::Extent3D { width: width as u32, height: height as u32, depth: 1 })
        .mip_levels(1)
        .array_layers(1)
        .samples(vk::SampleCountFlags::TYPE_1)
        .tiling(vk::ImageTiling::OPTIMAL)
        .usage(vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::SAMPLED)
        .sharing_mode(vk::SharingMode::EXCLUSIVE)
        .initial_layout(vk::ImageLayout::UNDEFINED);
    let image = unsafe { device.device.create_image(&info, None) }.map_err(|error| {
        log::error!("vulkan sampled image creation failed: {error}");
        failed.clone()
    })?;
    let requirements = unsafe { device.device.get_image_memory_requirements(image) };
    let allocation = match device.allocate(requirements, UsageFlags::FAST_DEVICE_ACCESS) {
        Ok(allocation) => allocation,
        Err(error) => {
            log::error!("{error}");
            unsafe { device.device.destroy_image(image, None) };
            return Err(failed);
        }
    };
    if let Err(error) = unsafe {
        device
            .device
            .bind_image_memory(image, allocation.memory(), allocation.offset())
    } {
        log::error!("vulkan sampled image bind failed: {error}");
        unsafe { device.device.destroy_image(image, None) };
        return Err(failed);
    }
    let view = match create_view(&device.device, image, format, components) {
        Ok(view) => view,
        Err(error) => {
            unsafe { device.device.destroy_image(image, None) };
            return Err(error);
        }
    };
    let staging = match super::allocator::AllocatedBuffer::create(
        device,
        copy_bytes as u64,
        vk::BufferUsageFlags::TRANSFER_SRC,
        UsageFlags::UPLOAD | UsageFlags::TRANSIENT,
    ) {
        Ok(staging) => staging,
        Err(error) => {
            log::error!("{error}");
            unsafe {
                device.device.destroy_image_view(view, None);
                device.device.destroy_image(image, None);
            }
            return Err(failed);
        }
    };
    if let Err(error) = staging.write(upload_slice) {
        log::error!("{error}");
        unsafe {
            device.device.destroy_image_view(view, None);
            device.device.destroy_image(image, None);
        }
        return Err(failed);
    }
    let copied = device.submit(failed, |device, command| {
        command::image_barrier(
            device,
            command,
            image,
            vk::ImageLayout::UNDEFINED,
            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
            vk::PipelineStageFlags::TOP_OF_PIPE,
            vk::PipelineStageFlags::TRANSFER,
            vk::AccessFlags::empty(),
            vk::AccessFlags::TRANSFER_WRITE,
        );
        let region = vk::BufferImageCopy::default()
            .buffer_offset(0)
            .buffer_row_length(row_texels)
            .buffer_image_height(0)
            .image_subresource(color_layers())
            .image_extent(vk::Extent3D { width: width as u32, height: height as u32, depth: 1 });
        unsafe {
            device.cmd_copy_buffer_to_image(
                command,
                staging.buffer(),
                image,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                std::slice::from_ref(&region),
            );
        }
        command::image_barrier(
            device,
            command,
            image,
            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
            vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
            vk::PipelineStageFlags::TRANSFER,
            vk::PipelineStageFlags::FRAGMENT_SHADER,
            vk::AccessFlags::TRANSFER_WRITE,
            vk::AccessFlags::SHADER_READ,
        );
        Ok(())
    });
    if let Err(error) = copied {
        unsafe {
            device.device.destroy_image_view(view, None);
            device.device.destroy_image(image, None);
        }
        return Err(error);
    }
    Ok(VulkanTexture {
        device: device.clone(),
        device_id: device.device_id(),
        image,
        view,
        uv_view: vk::ImageView::null(),
        yuv_mode: 0,
        yuv_size: [0.0, 0.0],
        memory: TextureMemory::Gpu(allocation),
        planes: Vec::new(),
    })
}

impl VulkanTexture {
    pub(super) fn copy_from(
        device: &Rc<VulkanDevice>,
        source: &dyn resources::PaintedTarget,
    ) -> Result<Self, RendererError> {
        let width = source.width();
        let height = source.height();
        if width <= 0 || height <= 0 {
            log::error!("vulkan capture copy has no positive size");
            return Err(RendererError::RenderFailed);
        }
        let format = vk::Format::B8G8R8A8_UNORM;
        let info = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(format)
            .extent(vk::Extent3D { width: width as u32, height: height as u32, depth: 1 })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::OPTIMAL)
            .usage(vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::SAMPLED)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::UNDEFINED);
        let image = unsafe { device.device.create_image(&info, None) }.map_err(|error| {
            log::error!("vulkan capture image creation failed: {error}");
            RendererError::RenderFailed
        })?;
        let requirements = unsafe { device.device.get_image_memory_requirements(image) };
        let allocation = match device.allocate(requirements, UsageFlags::FAST_DEVICE_ACCESS) {
            Ok(allocation) => allocation,
            Err(error) => {
                log::error!("{error}");
                unsafe { device.device.destroy_image(image, None) };
                return Err(RendererError::RenderFailed);
            }
        };
        if let Err(error) = unsafe {
            device
                .device
                .bind_image_memory(image, allocation.memory(), allocation.offset())
        } {
            log::error!("vulkan capture image bind failed: {error}");
            unsafe { device.device.destroy_image(image, None) };
            return Err(RendererError::RenderFailed);
        }
        let view =
            match create_view(&device.device, image, format, resources::component_mapping(false)) {
                Ok(view) => view,
                Err(error) => {
                    unsafe { device.device.destroy_image(image, None) };
                    return Err(error);
                }
            };
        let old_layout = source.layout().get();
        let external = source.external();
        let graphics_family = device.graphics_queue_family;
        let copied = device.submit(RendererError::RenderFailed, |vulkan, command| {
            if external {
                command::record_barrier(
                    vulkan,
                    command,
                    source.image(),
                    command::foreign_acquire(
                        old_layout == vk::ImageLayout::UNDEFINED,
                        vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                        vk::PipelineStageFlags::TRANSFER,
                        vk::AccessFlags::TRANSFER_READ,
                        graphics_family,
                    ),
                );
            } else {
                let (src_stage, src_access) = if old_layout == vk::ImageLayout::UNDEFINED {
                    (vk::PipelineStageFlags::TOP_OF_PIPE, vk::AccessFlags::empty())
                } else {
                    (
                        vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
                        vk::AccessFlags::COLOR_ATTACHMENT_WRITE,
                    )
                };
                command::image_barrier(
                    vulkan,
                    command,
                    source.image(),
                    old_layout,
                    vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                    src_stage,
                    vk::PipelineStageFlags::TRANSFER,
                    src_access,
                    vk::AccessFlags::TRANSFER_READ,
                );
            }
            command::image_barrier(
                vulkan,
                command,
                image,
                vk::ImageLayout::UNDEFINED,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                vk::PipelineStageFlags::TOP_OF_PIPE,
                vk::PipelineStageFlags::TRANSFER,
                vk::AccessFlags::empty(),
                vk::AccessFlags::TRANSFER_WRITE,
            );
            let region = vk::ImageCopy {
                src_subresource: color_layers(),
                src_offset: vk::Offset3D::default(),
                dst_subresource: color_layers(),
                dst_offset: vk::Offset3D::default(),
                extent: vk::Extent3D { width: width as u32, height: height as u32, depth: 1 },
            };
            unsafe {
                vulkan.cmd_copy_image(
                    command,
                    source.image(),
                    vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                    image,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    std::slice::from_ref(&region),
                );
            }
            if external {
                command::record_barrier(
                    vulkan,
                    command,
                    source.image(),
                    command::foreign_release(
                        vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                        vk::PipelineStageFlags::TRANSFER,
                        vk::AccessFlags::TRANSFER_READ,
                        graphics_family,
                    ),
                );
            } else {
                command::image_barrier(
                    vulkan,
                    command,
                    source.image(),
                    vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                    vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
                    vk::PipelineStageFlags::TRANSFER,
                    vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
                    vk::AccessFlags::TRANSFER_READ,
                    vk::AccessFlags::COLOR_ATTACHMENT_WRITE,
                );
            }
            command::image_barrier(
                vulkan,
                command,
                image,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::FRAGMENT_SHADER,
                vk::AccessFlags::TRANSFER_WRITE,
                vk::AccessFlags::SHADER_READ,
            );
            Ok(())
        });
        if let Err(error) = copied {
            unsafe {
                device.device.destroy_image_view(view, None);
                device.device.destroy_image(image, None);
            }
            return Err(error);
        }
        source.layout().set(if external {
            vk::ImageLayout::GENERAL
        } else {
            vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL
        });
        Ok(Self {
            device: device.clone(),
            device_id: device.device_id(),
            image,
            view,
            uv_view: vk::ImageView::null(),
            yuv_mode: 0,
            yuv_size: [0.0, 0.0],
            memory: TextureMemory::Gpu(allocation),
            planes: Vec::new(),
        })
    }
}

fn plane_views(
    device: &ash::Device,
    image: vk::Image,
    luma: vk::Format,
    chroma: vk::Format,
) -> Result<(vk::ImageView, vk::ImageView), RendererError> {
    let y = resources::create_plane_view(device, image, luma, vk::ImageAspectFlags::PLANE_0)?;
    match resources::create_plane_view(device, image, chroma, vk::ImageAspectFlags::PLANE_1) {
        Ok(uv) => Ok((y, uv)),
        Err(error) => {
            unsafe { device.destroy_image_view(y, None) };
            Err(error)
        }
    }
}

fn distinct_plane_fds(
    planes: &[crate::dmabuf::DmaBufPlane],
) -> Result<Vec<OwnedFd>, RendererError> {
    let mut identities = Vec::new();
    let mut fds = Vec::new();
    for plane in planes {
        let identity = resources::plane_file(plane)?;
        if identities.contains(&identity) {
            continue;
        }
        identities.push(identity);
        fds.push(super::memory::duplicate_fd(&plane.fd)?);
    }
    Ok(fds)
}

fn color_layers() -> vk::ImageSubresourceLayers {
    vk::ImageSubresourceLayers {
        aspect_mask: vk::ImageAspectFlags::COLOR,
        mip_level: 0,
        base_array_layer: 0,
        layer_count: 1,
    }
}

#[cfg(test)]
mod tests {
    use super::checked_rows;

    #[test]
    fn checked_rows_accepts_non_bpp_aligned_stride_and_rejects_short_buffer() {
        let full = vec![0u8; 28];
        assert!(checked_rows(&full, 3, 2, 14, 4).is_ok());

        let short = vec![0u8; 27];
        assert!(checked_rows(&short, 3, 2, 14, 4).is_err());

        assert!(checked_rows(&full, 3, 2, 10, 4).is_err());
    }
}
