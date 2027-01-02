use std::{
    any::Any,
    cell::{Cell, RefCell, UnsafeCell},
    ffi::{c_char, CStr, CString},
    os::fd::{AsFd, FromRawFd, OwnedFd},
    rc::Rc,
};

use {
    ash::{vk, Device},
    gpu_alloc::{Config, GpuAllocator},
    gpu_alloc_ash::AshMemoryDevice,
};

use {
    super::{
        command,
        format::{self, FormatSet},
        instance::VulkanInstance,
        sync,
    },
    crate::{
        kms::DrmFourcc,
        render::{RenderDeviceId, RendererError},
    },
};

pub(super) const FENCE_WAIT_TIMEOUT_NS: u64 = 2_000_000_000;
pub(super) const MAX_FREE_FENCES: usize = 16;
pub(super) const MAX_FREE_WAIT_SEMAPHORES: usize = 32;
pub(super) const MAX_FREE_EXPORT_SEMAPHORES: usize = 16;
pub(super) const MAX_FREE_DESCRIPTOR_POOLS: usize = 16;

pub(super) struct VulkanDevice {
    pub(super) device: Device,
    pub(super) is_integrated_gpu: bool,
    pub(super) graphics_queue: vk::Queue,
    pub(super) graphics_queue_family: u32,
    pub(super) transfer_queue: vk::Queue,
    pub(super) distinct_transfer_queue_family: Option<u32>,
    command_pool: vk::CommandPool,
    transfer_command_pool: Option<vk::CommandPool>,
    /// Command buffers whose GPU work has finished. Jay keeps the same free list.
    ///
    /// Interior mutability because a finished `PendingFrame` recycles its
    /// command buffer from its `Drop`, where only the shared `Rc<VulkanDevice>`
    /// is reachable. `Rc::get_mut` cannot work while resources hold clones, so
    /// mutating through `&self` is the only option. The alternative is an
    /// arena design where the renderer is the sole owner and each frame is
    /// disposed through an explicit call that has `&mut` access.
    free_commands: RefCell<Vec<vk::CommandBuffer>>,
    free_transfer_commands: RefCell<Vec<vk::CommandBuffer>>,
    /// Interior mutability because gpu-alloc takes `&mut GpuAllocator`, while
    /// a `GpuAllocation` frees its memory from its `Drop`, where only the
    /// shared `Rc<VulkanDevice>` is reachable. `RefCell` cannot hand out a
    /// `&mut` that outlives the accessor, so this is a raw cell. Sound because
    /// the renderer is `!Send`/`!Sync` and allocation calls never re-enter.
    /// The alternative is explicit destruction through the renderer, arena
    /// style, with every drop site rerouted to a `&mut` renderer call.
    allocator: UnsafeCell<GpuAllocator<vk::DeviceMemory>>,
    pub(super) external_memory: ash::khr::external_memory_fd::Device,
    pub(super) external_semaphore: ash::khr::external_semaphore_fd::Device,
    pub(super) memory_properties: vk::PhysicalDeviceMemoryProperties,
    pub(super) formats: FormatSet,
    pub(super) min_uniform_buffer_offset_alignment: u64,
    device_id: RenderDeviceId,
    render_node_dev: Option<libc::dev_t>,
    /// `false` after the kernel rejects `DMA_BUF_IOCTL_EXPORT_SYNC_FILE` or
    /// `DMA_BUF_IOCTL_IMPORT_SYNC_FILE`. Later frames poll the dma-buf instead.
    implicit_sync: Cell<bool>,
    device_lost: Cell<bool>,
    free_fences: RefCell<Vec<vk::Fence>>,
    free_wait_semaphores: RefCell<Vec<vk::Semaphore>>,
    free_export_semaphores: RefCell<Vec<vk::Semaphore>>,
    free_descriptor_pools: RefCell<Vec<vk::DescriptorPool>>,
    orphaned_fences: RefCell<Vec<vk::Fence>>,
    orphaned_semaphores: RefCell<Vec<vk::Semaphore>>,
    orphaned_descriptor_pools: RefCell<Vec<vk::DescriptorPool>>,
}

/// One explicit submission. The renderer keeps it until the fence signals.
pub(super) struct PendingFrame {
    device: Rc<VulkanDevice>,
    resources: Option<Box<dyn Any>>,
    recyclable: Option<Box<dyn Any>>,
    fence: vk::Fence,
    fence_completed: Cell<bool>,
    wait_semaphores: Vec<vk::Semaphore>,
    signal_semaphore: Option<vk::Semaphore>,
    descriptor_pools: Vec<vk::DescriptorPool>,
    command: vk::CommandBuffer,
    is_transfer_command: bool,
}

impl PendingFrame {
    pub(super) fn fence(&self) -> vk::Fence {
        self.fence
    }

    pub(super) fn mark_fence_completed(&self) {
        self.fence_completed.set(true);
    }

    pub(super) fn take_recyclable(&mut self) -> Option<Box<dyn Any>> {
        self.recyclable.take()
    }

    pub(super) fn signaled(&self) -> bool {
        if self.fence_completed.get() {
            return true;
        }
        match unsafe { self.device.device.get_fence_status(self.fence) } {
            Ok(true) => {
                self.fence_completed.set(true);
                true
            }
            Ok(false) => self.device.is_lost(),
            Err(error) => {
                if self.device.note_vk_error(error) {
                    self.fence_completed.set(true);
                    true
                } else {
                    log::warn!("vulkan fence status failed: {error}");
                    self.device.is_lost()
                }
            }
        }
    }
}

impl Drop for PendingFrame {
    fn drop(&mut self) {
        self.resources.take();
        self.recyclable.take();
        let completed = if self.fence_completed.get() {
            true
        } else {
            match unsafe { self.device.device.get_fence_status(self.fence) } {
                Ok(true) => true,
                Err(vk::Result::ERROR_DEVICE_LOST) => {
                    self.device.note_vk_error(vk::Result::ERROR_DEVICE_LOST);
                    true
                }
                Ok(false) | Err(_) => false,
            }
        };
        if completed {
            if !self.device.is_lost() {
                self.device.recycle_fence(self.fence);
                for semaphore in self.wait_semaphores.drain(..) {
                    self.device.recycle_wait_semaphore(semaphore);
                }
                if let Some(semaphore) = self.signal_semaphore.take() {
                    self.device.recycle_export_semaphore(semaphore);
                }
                for pool in self.descriptor_pools.drain(..) {
                    self.device.recycle_descriptor_pool(pool);
                }
            } else {
                unsafe {
                    self.device.device.destroy_fence(self.fence, None);
                    for semaphore in self.wait_semaphores.drain(..) {
                        self.device.device.destroy_semaphore(semaphore, None);
                    }
                    if let Some(semaphore) = self.signal_semaphore.take() {
                        self.device.device.destroy_semaphore(semaphore, None);
                    }
                    for pool in self.descriptor_pools.drain(..) {
                        if pool != vk::DescriptorPool::null() {
                            self.device.device.destroy_descriptor_pool(pool, None);
                        }
                    }
                }
            }
            self.device
                .recycle_command(self.command, self.is_transfer_command);
        } else {
            // Fence is still unsignaled in flight (e.g. teardown timeout or manual device_lost):
            // do not destroy in-flight fence/semaphores/descriptor pools or recycle the executing command buffer.
            self.device.orphan_fence(self.fence);
            for semaphore in self.wait_semaphores.drain(..) {
                self.device.orphan_semaphore(semaphore);
            }
            if let Some(semaphore) = self.signal_semaphore.take() {
                self.device.orphan_semaphore(semaphore);
            }
            for pool in self.descriptor_pools.drain(..) {
                self.device.orphan_descriptor_pool(pool);
            }
        }
    }
}

pub(super) struct DetachedSubmit {
    command: vk::CommandBuffer,
    fence: vk::Fence,
    signal: vk::Semaphore,
    sync_fd: OwnedFd,
}

impl DetachedSubmit {
    pub(super) fn sync_fd(&self) -> &OwnedFd {
        &self.sync_fd
    }

    pub(super) fn into_frame(
        self,
        device: &Rc<VulkanDevice>,
        wait_semaphores: Vec<vk::Semaphore>,
        descriptor_pools: Vec<vk::DescriptorPool>,
        resources: Box<dyn Any>,
        recyclable: Option<Box<dyn Any>>,
    ) -> (OwnedFd, PendingFrame) {
        let frame = PendingFrame {
            device: device.clone(),
            resources: Some(resources),
            recyclable,
            fence: self.fence,
            fence_completed: Cell::new(false),
            wait_semaphores,
            signal_semaphore: Some(self.signal),
            descriptor_pools,
            command: self.command,
            is_transfer_command: false,
        };
        (self.sync_fd, frame)
    }
}

pub(super) enum RenderedSubmit {
    Blocked,
    Explicit(DetachedSubmit),
}

impl Drop for VulkanDevice {
    fn drop(&mut self) {
        unsafe {
            if !self.is_lost() {
                if let Err(error) = self.device.device_wait_idle() {
                    log::error!("vulkan device wait before destruction failed: {error}");
                }
            }
            for fence in self.orphaned_fences.get_mut().drain(..) {
                self.device.destroy_fence(fence, None);
            }
            for semaphore in self.orphaned_semaphores.get_mut().drain(..) {
                self.device.destroy_semaphore(semaphore, None);
            }
            for pool in self.orphaned_descriptor_pools.get_mut().drain(..) {
                self.device.destroy_descriptor_pool(pool, None);
            }
            self.clear_free_pools();
            self.allocator
                .get_mut()
                .cleanup(AshMemoryDevice::wrap(&self.device));
            self.device.destroy_command_pool(self.command_pool, None);
            if let Some(pool) = self.transfer_command_pool {
                self.device.destroy_command_pool(pool, None);
            }
            self.device.destroy_device(None);
        }
    }
}

impl VulkanDevice {
    pub(super) fn open(drm: &impl AsFd) -> Result<Rc<Self>, String> {
        let instance = VulkanInstance::shared()?;
        let (node_major, node_minor) = drm_node(drm)?;
        let (physical, render_node_dev) = find_physical_device(instance, node_major, node_minor)?;
        let properties = require_api_version(instance, physical, node_major, node_minor)?;
        let is_integrated_gpu = properties.device_type == vk::PhysicalDeviceType::INTEGRATED_GPU;
        require_extensions(instance, physical)?;
        let (queue_family, distinct_transfer_queue_family) =
            select_queue_families(instance, physical, node_major, node_minor)?;
        sync::require_sync_file(instance, physical)?;
        let max_render_target_size = properties
            .limits
            .max_image_dimension2_d
            .min(properties.limits.max_framebuffer_width)
            .min(properties.limits.max_framebuffer_height);
        let formats = format::query_formats(instance, physical, max_render_target_size)?;
        require_xrgb8888(&formats)?;
        let device =
            create_device(instance, physical, queue_family, distinct_transfer_queue_family)?;
        let command_pool = match command::create_pool(&device, queue_family) {
            Ok(pool) => pool,
            Err(error) => {
                unsafe { device.destroy_device(None) };
                return Err(error);
            }
        };
        let transfer_command_pool = match distinct_transfer_queue_family {
            Some(transfer_family) => match command::create_pool(&device, transfer_family) {
                Ok(pool) => Some(pool),
                Err(error) => {
                    abandon(device, Some(command_pool), None);
                    return Err(error);
                }
            },
            None => None,
        };
        let command_buffer = match command::allocate_command(&device, command_pool) {
            Ok(buffer) => buffer,
            Err(error) => {
                abandon(device, Some(command_pool), transfer_command_pool);
                return Err(format!("failed to allocate a vulkan command buffer: {error}"));
            }
        };
        let external_semaphore =
            ash::khr::external_semaphore_fd::Device::new(&instance.instance, &device);
        let mut memory_info = match unsafe {
            gpu_alloc_ash::device_properties(&instance.instance, vk::API_VERSION_1_2, physical)
        } {
            Ok(properties) => properties,
            Err(error) => {
                abandon(device, Some(command_pool), transfer_command_pool);
                return Err(format!("failed to query vulkan memory properties: {error}"));
            }
        };
        // Buffer device addresses are not enabled on this device.
        memory_info.buffer_device_address = false;
        let allocator = GpuAllocator::new(Config::i_am_prototyping(), memory_info);
        let external_memory =
            ash::khr::external_memory_fd::Device::new(&instance.instance, &device);
        let memory_properties = unsafe {
            instance
                .instance
                .get_physical_device_memory_properties(physical)
        };
        let graphics_queue = unsafe { device.get_device_queue(queue_family, 0) };
        let transfer_queue = match distinct_transfer_queue_family {
            Some(transfer_family) => unsafe { device.get_device_queue(transfer_family, 0) },
            None => graphics_queue,
        };
        Ok(Rc::new(Self {
            device,
            is_integrated_gpu,
            graphics_queue,
            graphics_queue_family: queue_family,
            transfer_queue,
            distinct_transfer_queue_family,
            command_pool,
            transfer_command_pool,
            free_commands: RefCell::new(vec![command_buffer]),
            free_transfer_commands: RefCell::new(Vec::new()),
            allocator: UnsafeCell::new(allocator),
            external_memory,
            external_semaphore,
            memory_properties,
            formats,
            min_uniform_buffer_offset_alignment: properties
                .limits
                .min_uniform_buffer_offset_alignment
                .max(1),
            device_id: RenderDeviceId::next(),
            render_node_dev,
            implicit_sync: Cell::new(true),
            device_lost: Cell::new(false),
            free_fences: RefCell::new(Vec::new()),
            free_wait_semaphores: RefCell::new(Vec::new()),
            free_export_semaphores: RefCell::new(Vec::new()),
            free_descriptor_pools: RefCell::new(Vec::new()),
            orphaned_fences: RefCell::new(Vec::new()),
            orphaned_semaphores: RefCell::new(Vec::new()),
            orphaned_descriptor_pools: RefCell::new(Vec::new()),
        }))
    }

    pub(super) fn is_lost(&self) -> bool {
        self.device_lost.get()
    }

    pub(super) fn mark_device_lost(&self, reason: &str) {
        if !self.device_lost.replace(true) {
            log::error!("vulkan renderer device lost: {reason}");
        }
    }

    pub(super) fn note_vk_error(&self, error: vk::Result) -> bool {
        if error == vk::Result::ERROR_DEVICE_LOST {
            self.mark_device_lost("VK_ERROR_DEVICE_LOST");
            true
        } else {
            false
        }
    }

    pub(super) fn check_not_lost(&self) -> Result<(), RendererError> {
        if self.is_lost() {
            Err(RendererError::DeviceLost)
        } else {
            Ok(())
        }
    }

    pub(super) fn map_error(&self, fallback: RendererError) -> RendererError {
        if self.is_lost() {
            RendererError::DeviceLost
        } else {
            fallback
        }
    }

    pub(super) fn orphan_fence(&self, fence: vk::Fence) {
        self.orphaned_fences.borrow_mut().push(fence);
    }

    pub(super) fn orphan_semaphore(&self, semaphore: vk::Semaphore) {
        self.orphaned_semaphores.borrow_mut().push(semaphore);
    }

    pub(super) fn orphan_descriptor_pool(&self, pool: vk::DescriptorPool) {
        if pool != vk::DescriptorPool::null() {
            self.orphaned_descriptor_pools.borrow_mut().push(pool);
        }
    }

    pub(super) fn checkout_fence(&self) -> Result<vk::Fence, String> {
        if let Some(fence) = self.free_fences.borrow_mut().pop() {
            return Ok(fence);
        }
        unsafe {
            self.device
                .create_fence(&vk::FenceCreateInfo::default(), None)
        }
        .map_err(|error| {
            self.note_vk_error(error);
            format!("failed to create a vulkan fence: {error}")
        })
    }

    pub(super) fn recycle_fence(&self, fence: vk::Fence) {
        if fence == vk::Fence::null() {
            return;
        }
        if !self.is_lost() && self.free_fences.borrow().len() < MAX_FREE_FENCES {
            match unsafe { self.device.reset_fences(std::slice::from_ref(&fence)) } {
                Ok(()) => {
                    self.free_fences.borrow_mut().push(fence);
                    return;
                }
                Err(error) => {
                    self.note_vk_error(error);
                }
            }
        }
        unsafe { self.device.destroy_fence(fence, None) };
    }

    pub(super) fn checkout_wait_semaphore(&self) -> Result<vk::Semaphore, String> {
        if let Some(semaphore) = self.free_wait_semaphores.borrow_mut().pop() {
            return Ok(semaphore);
        }
        unsafe {
            self.device
                .create_semaphore(&vk::SemaphoreCreateInfo::default(), None)
        }
        .map_err(|error| {
            self.note_vk_error(error);
            format!("vulkan semaphore creation failed: {error}")
        })
    }

    pub(super) fn recycle_wait_semaphore(&self, semaphore: vk::Semaphore) {
        if semaphore == vk::Semaphore::null() {
            return;
        }
        if !self.is_lost() && self.free_wait_semaphores.borrow().len() < MAX_FREE_WAIT_SEMAPHORES {
            self.free_wait_semaphores.borrow_mut().push(semaphore);
        } else {
            unsafe { self.device.destroy_semaphore(semaphore, None) };
        }
    }

    pub(super) fn checkout_export_semaphore(&self) -> Result<vk::Semaphore, String> {
        if let Some(semaphore) = self.free_export_semaphores.borrow_mut().pop() {
            return Ok(semaphore);
        }
        self.create_export_semaphore()
    }

    pub(super) fn recycle_export_semaphore(&self, semaphore: vk::Semaphore) {
        if semaphore == vk::Semaphore::null() {
            return;
        }
        if !self.is_lost()
            && self.free_export_semaphores.borrow().len() < MAX_FREE_EXPORT_SEMAPHORES
        {
            self.free_export_semaphores.borrow_mut().push(semaphore);
        } else {
            unsafe { self.device.destroy_semaphore(semaphore, None) };
        }
    }

    pub(super) fn checkout_descriptor_pool(
        &self,
        create: impl FnOnce() -> Result<vk::DescriptorPool, String>,
    ) -> Result<vk::DescriptorPool, String> {
        if let Some(pool) = self.free_descriptor_pools.borrow_mut().pop() {
            return Ok(pool);
        }
        create()
    }

    pub(super) fn recycle_descriptor_pool(&self, pool: vk::DescriptorPool) {
        if pool == vk::DescriptorPool::null() {
            return;
        }
        if !self.is_lost() && self.free_descriptor_pools.borrow().len() < MAX_FREE_DESCRIPTOR_POOLS
        {
            match unsafe {
                self.device
                    .reset_descriptor_pool(pool, vk::DescriptorPoolResetFlags::empty())
            } {
                Ok(()) => {
                    self.free_descriptor_pools.borrow_mut().push(pool);
                    return;
                }
                Err(error) => {
                    self.note_vk_error(error);
                }
            }
        }
        unsafe { self.device.destroy_descriptor_pool(pool, None) };
    }

    pub(super) fn clear_free_pools(&self) {
        unsafe {
            for fence in self.free_fences.borrow_mut().drain(..) {
                self.device.destroy_fence(fence, None);
            }
            for semaphore in self.free_wait_semaphores.borrow_mut().drain(..) {
                self.device.destroy_semaphore(semaphore, None);
            }
            for semaphore in self.free_export_semaphores.borrow_mut().drain(..) {
                self.device.destroy_semaphore(semaphore, None);
            }
            for pool in self.free_descriptor_pools.borrow_mut().drain(..) {
                if pool != vk::DescriptorPool::null() {
                    self.device.destroy_descriptor_pool(pool, None);
                }
            }
        }
    }

    pub(super) fn trim_allocator(&self) {
        if !self.is_lost() {
            unsafe {
                self.allocator()
                    .cleanup(AshMemoryDevice::wrap(&self.device));
            }
        }
    }

    #[cfg(test)]
    pub(super) fn free_fences_len(&self) -> usize {
        self.free_fences.borrow().len()
    }

    #[cfg(test)]
    pub(super) fn free_export_semaphores_len(&self) -> usize {
        self.free_export_semaphores.borrow().len()
    }

    #[cfg(test)]
    pub(super) fn free_descriptor_pools_len(&self) -> usize {
        self.free_descriptor_pools.borrow().len()
    }

    pub(super) fn implicit_sync_available(&self) -> bool {
        self.implicit_sync.get()
    }

    /// Logs the fallback once. Later calls stay quiet.
    pub(super) fn note_implicit_sync_unsupported(&self) {
        if self.implicit_sync.replace(false) {
            log::warn!(
                "dma-buf sync-file ioctls are unavailable; waiting on the dma-buf file descriptors"
            );
        }
    }

    pub(super) fn device_id(&self) -> RenderDeviceId {
        self.device_id
    }

    pub(super) fn render_node_dev(&self) -> Option<libc::dev_t> {
        self.render_node_dev
    }

    pub(super) fn transfer_queue_family(&self) -> u32 {
        self.distinct_transfer_queue_family
            .unwrap_or(self.graphics_queue_family)
    }

    pub(super) fn allocator(&self) -> &mut GpuAllocator<vk::DeviceMemory> {
        // The compositor records on one thread. Allocations are not shared.
        unsafe { &mut *self.allocator.get() }
    }

    /// Record, submit, and wait. Uploads and readback use this while a frame is in flight.
    pub(super) fn submit(
        &self,
        failed: RendererError,
        record: impl FnOnce(&Device, vk::CommandBuffer) -> Result<(), String>,
    ) -> Result<(), RendererError> {
        self.check_not_lost()?;
        match self.record_submit(&[], false, record) {
            Ok(RenderedSubmit::Blocked) => Ok(()),
            Ok(RenderedSubmit::Explicit(_)) => {
                log::error!("vulkan blocking submit returned an explicit fence");
                Err(self.map_error(failed))
            }
            Err(error) => {
                log::error!("{error}");
                Err(self.map_error(failed))
            }
        }
    }

    /// Record a frame. Explicit mode returns a sync file without waiting.
    pub(super) fn submit_rendered(
        &self,
        explicit: bool,
        waits: &[vk::Semaphore],
        record: impl FnOnce(&Device, vk::CommandBuffer) -> Result<(), String>,
    ) -> Result<RenderedSubmit, RendererError> {
        self.check_not_lost()?;
        self.record_submit(waits, explicit, record)
            .map_err(|error| {
                log::error!("{error}");
                self.map_error(RendererError::RenderFailed)
            })
    }

    /// Record a one-shot command buffer on the graphics queue, submit it signaling an exportable
    /// binary semaphore, and return `(PendingFrame, Option<OwnedFd>)` where `OwnedFd` is the
    /// exported `SYNC_FD` (or `None` if already signaled).
    pub(super) fn submit_graphics_oneshot_sync_fd(
        self: &Rc<Self>,
        record: impl FnOnce(&Device, vk::CommandBuffer),
        resources: Option<Box<dyn Any>>,
    ) -> Result<(PendingFrame, Option<OwnedFd>), String> {
        self.submit_oneshot_sync_fd(false, record, resources)
    }

    /// Record a one-shot command buffer on the transfer queue (or graphics queue when
    /// `distinct_transfer_queue_family` is `None`), submit it signaling an exportable binary
    /// semaphore, and return `(PendingFrame, Option<OwnedFd>)`.
    pub(super) fn submit_transfer_oneshot_sync_fd(
        self: &Rc<Self>,
        record: impl FnOnce(&Device, vk::CommandBuffer),
        resources: Option<Box<dyn Any>>,
    ) -> Result<(PendingFrame, Option<OwnedFd>), String> {
        self.submit_oneshot_sync_fd(true, record, resources)
    }

    fn submit_oneshot_sync_fd(
        self: &Rc<Self>,
        use_transfer_queue: bool,
        record: impl FnOnce(&Device, vk::CommandBuffer),
        resources: Option<Box<dyn Any>>,
    ) -> Result<(PendingFrame, Option<OwnedFd>), String> {
        self.check_not_lost()
            .map_err(|_| "vulkan device is lost".to_string())?;
        let is_transfer_command = use_transfer_queue && self.transfer_command_pool.is_some();
        let queue = if is_transfer_command { self.transfer_queue } else { self.graphics_queue };
        let command = self.checkout_command(is_transfer_command)?;
        unsafe {
            if let Err(error) = self.device.begin_command_buffer(
                command,
                &vk::CommandBufferBeginInfo::default()
                    .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
            ) {
                self.note_vk_error(error);
                self.recycle_command(command, is_transfer_command);
                return Err(format!("failed to begin a vulkan command buffer: {error}"));
            }
            record(&self.device, command);
            if let Err(error) = self.device.end_command_buffer(command) {
                self.note_vk_error(error);
                self.recycle_command(command, is_transfer_command);
                return Err(format!("failed to end a vulkan command buffer: {error}"));
            }
        }
        let fence = match self.checkout_fence() {
            Ok(fence) => fence,
            Err(error) => {
                self.recycle_command(command, is_transfer_command);
                return Err(error);
            }
        };
        let signal = match self.checkout_export_semaphore() {
            Ok(semaphore) => semaphore,
            Err(error) => {
                self.recycle_fence(fence);
                self.recycle_command(command, is_transfer_command);
                return Err(error);
            }
        };
        if let Err(error) = self.queue_submit(queue, command, &[], Some(signal), fence) {
            self.recycle_fence(fence);
            self.recycle_export_semaphore(signal);
            self.recycle_command(command, is_transfer_command);
            return Err(error);
        }
        let sync_fd = match self.export_sync_fd(signal) {
            Ok(sync_fd) => sync_fd,
            Err(error) => {
                let waited = self.wait_fence_and_recycle(fence, command, is_transfer_command);
                let fence_completed = matches!(&waited, Ok(()) | Err((_, true)));
                if fence_completed {
                    unsafe { self.device.destroy_semaphore(signal, None) };
                } else {
                    self.orphan_semaphore(signal);
                }
                return Err(error);
            }
        };
        let frame = PendingFrame {
            device: self.clone(),
            resources,
            recyclable: None,
            fence,
            fence_completed: Cell::new(false),
            wait_semaphores: Vec::new(),
            signal_semaphore: Some(signal),
            descriptor_pools: Vec::new(),
            command,
            is_transfer_command,
        };
        Ok((frame, sync_fd))
    }

    fn record_submit(
        &self,
        waits: &[vk::Semaphore],
        explicit: bool,
        record: impl FnOnce(&Device, vk::CommandBuffer) -> Result<(), String>,
    ) -> Result<RenderedSubmit, String> {
        let command = self.checkout_command(false)?;
        unsafe {
            if let Err(error) = self.device.begin_command_buffer(
                command,
                &vk::CommandBufferBeginInfo::default()
                    .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
            ) {
                self.note_vk_error(error);
                self.recycle_command(command, false);
                return Err(format!("failed to begin a vulkan command buffer: {error}"));
            }
            if let Err(error) = record(&self.device, command) {
                let _ = self.device.end_command_buffer(command);
                self.recycle_command(command, false);
                return Err(error);
            }
            if let Err(error) = self.device.end_command_buffer(command) {
                self.note_vk_error(error);
                self.recycle_command(command, false);
                return Err(format!("failed to end a vulkan command buffer: {error}"));
            }
        }
        let fence = match self.checkout_fence() {
            Ok(fence) => fence,
            Err(error) => {
                self.recycle_command(command, false);
                return Err(error);
            }
        };
        let signal = if explicit {
            match self.checkout_export_semaphore() {
                Ok(semaphore) => Some(semaphore),
                Err(error) => {
                    if self.is_lost() {
                        unsafe { self.device.destroy_fence(fence, None) };
                        self.recycle_command(command, false);
                        return Err(error);
                    }
                    log::warn!(
                        "vulkan explicit fence export failed, falling back to a blocking finish: {error}"
                    );
                    if let Err(error) =
                        self.queue_submit(self.graphics_queue, command, waits, None, fence)
                    {
                        self.recycle_fence(fence);
                        self.recycle_command(command, false);
                        return Err(error);
                    }
                    return self.finish_blocked(fence, command, None);
                }
            }
        } else {
            None
        };
        // Creating the export semaphore can fail before anything is queued. A
        // later export failure waits for the submission that already ran.
        if let Err(error) = self.queue_submit(self.graphics_queue, command, waits, signal, fence) {
            self.recycle_fence(fence);
            if let Some(semaphore) = signal {
                self.recycle_export_semaphore(semaphore);
            }
            self.recycle_command(command, false);
            return Err(error);
        }
        let Some(signal) = signal else {
            self.wait_fence_and_recycle(fence, command, false)
                .map_err(|(error, _)| error)?;
            return Ok(RenderedSubmit::Blocked);
        };
        match self.export_sync_fd(signal) {
            Ok(Some(sync_fd)) => {
                Ok(RenderedSubmit::Explicit(DetachedSubmit { command, fence, signal, sync_fd }))
            }
            Ok(None) => {
                log::warn!(
                    "vulkan explicit fence was already signaled, falling back to a blocking finish"
                );
                self.finish_blocked(fence, command, Some(signal))
            }
            Err(error) => {
                log::warn!(
                    "vulkan explicit fence export failed, falling back to a blocking finish: {error}"
                );
                self.finish_blocked(fence, command, Some(signal))
            }
        }
    }

    fn finish_blocked(
        &self,
        fence: vk::Fence,
        command: vk::CommandBuffer,
        signal: Option<vk::Semaphore>,
    ) -> Result<RenderedSubmit, String> {
        let waited = self.wait_fence_and_recycle(fence, command, false);
        let fence_completed = matches!(&waited, Ok(()) | Err((_, true)));
        if let Some(semaphore) = signal {
            if fence_completed {
                unsafe { self.device.destroy_semaphore(semaphore, None) };
            } else {
                self.orphan_semaphore(semaphore);
            }
        }
        waited.map_err(|(error, _)| error)?;
        Ok(RenderedSubmit::Blocked)
    }

    fn wait_fence_and_recycle(
        &self,
        fence: vk::Fence,
        command: vk::CommandBuffer,
        is_transfer_command: bool,
    ) -> Result<(), (String, bool)> {
        let waited = unsafe {
            self.device
                .wait_for_fences(std::slice::from_ref(&fence), true, FENCE_WAIT_TIMEOUT_NS)
        };
        match waited {
            Ok(()) => {
                self.recycle_fence(fence);
                self.recycle_command(command, is_transfer_command);
                Ok(())
            }
            Err(vk::Result::ERROR_DEVICE_LOST) => {
                log::error!("vulkan fence wait failed: {}", vk::Result::ERROR_DEVICE_LOST);
                self.mark_device_lost("vulkan fence wait returned VK_ERROR_DEVICE_LOST");
                unsafe { self.device.destroy_fence(fence, None) };
                self.recycle_command(command, is_transfer_command);
                Err((format!("vulkan fence wait failed: {}", vk::Result::ERROR_DEVICE_LOST), true))
            }
            Err(vk::Result::TIMEOUT) => {
                log::error!("vulkan fence wait failed: {}", vk::Result::TIMEOUT);
                self.mark_device_lost("vulkan blocking fence wait timed out");
                self.orphan_fence(fence);
                Err((format!("vulkan fence wait failed: {}", vk::Result::TIMEOUT), false))
            }
            Err(error) => {
                log::error!("vulkan fence wait failed: {error}");
                self.mark_device_lost(&format!("vulkan fence wait failed: {error}"));
                self.orphan_fence(fence);
                Err((format!("vulkan fence wait failed: {error}"), false))
            }
        }
    }

    fn queue_submit(
        &self,
        queue: vk::Queue,
        command: vk::CommandBuffer,
        waits: &[vk::Semaphore],
        signal: Option<vk::Semaphore>,
        fence: vk::Fence,
    ) -> Result<(), String> {
        // wlroots waits every acquire semaphore at ALL_COMMANDS (pass.c).
        // TOP_OF_PIPE does not include the later color and fragment accesses.
        let stages = vec![vk::PipelineStageFlags::ALL_COMMANDS; waits.len()];
        let signals: Vec<vk::Semaphore> = signal.into_iter().collect();
        let mut info = vk::SubmitInfo::default().command_buffers(std::slice::from_ref(&command));
        if !waits.is_empty() {
            info = info.wait_semaphores(waits).wait_dst_stage_mask(&stages);
        }
        if !signals.is_empty() {
            info = info.signal_semaphores(&signals);
        }
        unsafe {
            self.device
                .queue_submit(queue, std::slice::from_ref(&info), fence)
        }
        .map_err(|error| {
            self.note_vk_error(error);
            format!("vulkan queue submit failed: {error}")
        })
    }

    fn create_export_semaphore(&self) -> Result<vk::Semaphore, String> {
        let mut export = vk::ExportSemaphoreCreateInfo::default()
            .handle_types(vk::ExternalSemaphoreHandleTypeFlags::SYNC_FD);
        let info = vk::SemaphoreCreateInfo::default().push_next(&mut export);
        unsafe { self.device.create_semaphore(&info, None) }.map_err(|error| {
            self.note_vk_error(error);
            format!("vulkan export semaphore creation failed: {error}")
        })
    }

    fn export_sync_fd(&self, semaphore: vk::Semaphore) -> Result<Option<OwnedFd>, String> {
        let info = vk::SemaphoreGetFdInfoKHR::default()
            .semaphore(semaphore)
            .handle_type(vk::ExternalSemaphoreHandleTypeFlags::SYNC_FD);
        let fd = unsafe { self.external_semaphore.get_semaphore_fd(&info) }.map_err(|error| {
            self.note_vk_error(error);
            format!("vulkan sync-file export failed: {error}")
        })?;
        if fd < 0 {
            Ok(None)
        } else {
            Ok(Some(unsafe { OwnedFd::from_raw_fd(fd) }))
        }
    }

    fn checkout_command(&self, is_transfer_command: bool) -> Result<vk::CommandBuffer, String> {
        let (free_list, pool) = if is_transfer_command {
            (
                &self.free_transfer_commands,
                self.transfer_command_pool
                    .expect("transfer command requested without distinct transfer command pool"),
            )
        } else {
            (&self.free_commands, self.command_pool)
        };
        let command = match free_list.borrow_mut().pop() {
            Some(command) => command,
            None => command::allocate_command(&self.device, pool).map_err(|error| {
                self.note_vk_error(error);
                format!("failed to allocate a vulkan command buffer: {error}")
            })?,
        };
        if let Err(error) = unsafe {
            self.device
                .reset_command_buffer(command, vk::CommandBufferResetFlags::empty())
        } {
            self.note_vk_error(error);
            log::error!("vulkan command buffer reset failed: {error}");
            return Err(format!("failed to reset a vulkan command buffer: {error}"));
        }
        Ok(command)
    }

    pub(super) fn recycle_command(&self, command: vk::CommandBuffer, is_transfer_command: bool) {
        if is_transfer_command {
            self.free_transfer_commands.borrow_mut().push(command);
        } else {
            self.free_commands.borrow_mut().push(command);
        }
    }
}

/// Sync file that stays unsignaled until [`BlockedSyncFile::release`].
///
/// An empty DRM syncobj has no dma-fence, so the kernel rejects exporting it.
/// The file is the pending signal of a command buffer that waits on a host
/// event. Tests use it as a client acquire without a kernel sw_sync device.
#[cfg(test)]
pub(crate) struct BlockedSyncFile {
    device: Rc<VulkanDevice>,
    event: vk::Event,
    signal: vk::Semaphore,
    fence: vk::Fence,
    command: vk::CommandBuffer,
    fd: OwnedFd,
    released: Cell<bool>,
}

#[cfg(test)]
impl BlockedSyncFile {
    pub(super) fn open(device: &Rc<VulkanDevice>) -> Result<Self, String> {
        let event = unsafe {
            device
                .device
                .create_event(&vk::EventCreateInfo::default(), None)
        }
        .map_err(|error| format!("vulkan event creation failed: {error}"))?;
        let signal = match device.create_export_semaphore() {
            Ok(semaphore) => semaphore,
            Err(error) => {
                unsafe { device.device.destroy_event(event, None) };
                return Err(error);
            }
        };
        let command = match device.checkout_command(false) {
            Ok(command) => command,
            Err(error) => {
                unsafe {
                    device.device.destroy_event(event, None);
                    device.device.destroy_semaphore(signal, None);
                }
                return Err(error);
            }
        };
        let fail_recording = |error: String| -> Result<Self, String> {
            device.recycle_command(command, false);
            unsafe {
                device.device.destroy_event(event, None);
                device.device.destroy_semaphore(signal, None);
            }
            Err(error)
        };
        unsafe {
            if let Err(error) = device.device.begin_command_buffer(
                command,
                &vk::CommandBufferBeginInfo::default()
                    .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
            ) {
                return fail_recording(format!("failed to begin a vulkan command buffer: {error}"));
            }
            device.device.cmd_wait_events(
                command,
                std::slice::from_ref(&event),
                vk::PipelineStageFlags::HOST,
                vk::PipelineStageFlags::TOP_OF_PIPE,
                &[],
                &[],
                &[],
            );
            if let Err(error) = device.device.end_command_buffer(command) {
                return fail_recording(format!("failed to end a vulkan command buffer: {error}"));
            }
        }
        let fence = match unsafe {
            device
                .device
                .create_fence(&vk::FenceCreateInfo::default(), None)
        } {
            Ok(fence) => fence,
            Err(error) => {
                let _ = fail_recording(String::new());
                return Err(format!("failed to create a vulkan fence: {error}"));
            }
        };
        if let Err(error) =
            device.queue_submit(device.graphics_queue, command, &[], Some(signal), fence)
        {
            unsafe {
                device.device.destroy_fence(fence, None);
                device.device.destroy_event(event, None);
                device.device.destroy_semaphore(signal, None);
            }
            device.recycle_command(command, false);
            return Err(error);
        }
        let fd = match device.export_sync_fd(signal)? {
            Some(fd) => fd,
            None => {
                unsafe {
                    let _ = device.device.set_event(event);
                    let _ = device.device.wait_for_fences(
                        std::slice::from_ref(&fence),
                        true,
                        2_000_000_000,
                    );
                    device.device.destroy_fence(fence, None);
                    device.device.destroy_event(event, None);
                    device.device.destroy_semaphore(signal, None);
                }
                device.recycle_command(command, false);
                return Err("vulkan sync file was already signaled".to_string());
            }
        };
        Ok(Self {
            device: device.clone(),
            event,
            signal,
            fence,
            command,
            fd,
            released: Cell::new(false),
        })
    }

    pub(crate) fn fd(&self) -> &OwnedFd {
        &self.fd
    }

    pub(crate) fn release(&self) -> Result<(), String> {
        if self.released.replace(true) {
            return Ok(());
        }
        unsafe { self.device.device.set_event(self.event) }
            .map_err(|error| format!("vulkan event signal failed: {error}"))
    }
}

#[cfg(test)]
impl Drop for BlockedSyncFile {
    fn drop(&mut self) {
        let _ = self.release();
        unsafe {
            let waited = self.device.device.wait_for_fences(
                std::slice::from_ref(&self.fence),
                true,
                2_000_000_000,
            );
            if waited.is_err() {
                log::error!("vulkan blocked sync file was still pending at drop");
                return;
            }
            self.device.device.destroy_fence(self.fence, None);
            self.device.device.destroy_event(self.event, None);
            self.device.device.destroy_semaphore(self.signal, None);
        }
        self.device.recycle_command(self.command, false);
    }
}

fn abandon(device: Device, pool: Option<vk::CommandPool>, transfer_pool: Option<vk::CommandPool>) {
    unsafe {
        if let Some(pool) = pool {
            device.destroy_command_pool(pool, None);
        }
        if let Some(pool) = transfer_pool {
            device.destroy_command_pool(pool, None);
        }
        device.destroy_device(None);
    }
}

fn drm_node(drm: &impl AsFd) -> Result<(u64, u64), String> {
    let stat = nix::sys::stat::fstat(drm)
        .map_err(|error| format!("failed to stat the drm node: {error}"))?;
    Ok((nix::sys::stat::major(stat.st_rdev), nix::sys::stat::minor(stat.st_rdev)))
}

fn render_node_dev_from_drm_properties(
    has_render: vk::Bool32,
    render_major: i64,
    render_minor: i64,
) -> Option<libc::dev_t> {
    if has_render == 0 || render_major < 0 || render_minor < 0 {
        return None;
    }
    Some(nix::sys::stat::makedev(render_major as u64, render_minor as u64))
}

fn is_display_only_primary_node(node_major: u64, node_minor: u64) -> bool {
    if node_minor >= 128 {
        return false;
    }
    let drm_dir = format!("/sys/dev/char/{node_major}:{node_minor}/device/drm");
    let Ok(entries) = std::fs::read_dir(&drm_dir) else {
        return false;
    };
    let mut saw_entry = false;
    for entry in entries.flatten() {
        saw_entry = true;
        if entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with("renderD"))
        {
            return false;
        }
    }
    saw_entry
}

fn select_split_kms_fallback_index(
    display_only_primary: bool,
    hardware_render_count: usize,
) -> Option<usize> {
    (display_only_primary && hardware_render_count == 1).then_some(0)
}

fn find_physical_device(
    instance: &VulkanInstance,
    node_major: u64,
    node_minor: u64,
) -> Result<(vk::PhysicalDevice, Option<libc::dev_t>), String> {
    let devices = unsafe { instance.instance.enumerate_physical_devices() }
        .map_err(|error| format!("failed to enumerate vulkan physical devices: {error}"))?;
    let mut hardware_render_candidates: Vec<(vk::PhysicalDevice, libc::dev_t, String)> = Vec::new();
    for physical in devices {
        let extensions = device_extension_names(instance, physical)?;
        if !extensions
            .iter()
            .any(|name| name.as_c_str() == vk::EXT_PHYSICAL_DEVICE_DRM_NAME)
        {
            continue;
        }
        let mut drm_properties = vk::PhysicalDeviceDrmPropertiesEXT::default();
        let mut properties =
            vk::PhysicalDeviceProperties2::default().push_next(&mut drm_properties);
        unsafe {
            instance
                .instance
                .get_physical_device_properties2(physical, &mut properties);
        }
        let name = unsafe { CStr::from_ptr(properties.properties.device_name.as_ptr()) }
            .to_string_lossy()
            .into_owned();
        let device_type = properties.properties.device_type;
        let render_node_dev = render_node_dev_from_drm_properties(
            drm_properties.has_render,
            drm_properties.render_major,
            drm_properties.render_minor,
        );
        let matches_primary = same_node(
            drm_properties.has_primary,
            drm_properties.primary_major,
            drm_properties.primary_minor,
            node_major,
            node_minor,
        );
        let matches_render = same_node(
            drm_properties.has_render,
            drm_properties.render_major,
            drm_properties.render_minor,
            node_major,
            node_minor,
        );
        if matches_primary || matches_render {
            log::info!("vulkan device {name} matches drm {node_major}:{node_minor}");
            return Ok((physical, render_node_dev));
        }
        if device_type != vk::PhysicalDeviceType::CPU {
            if let Some(dev) = render_node_dev {
                hardware_render_candidates.push((physical, dev, name));
            }
        }
    }
    if let Some(idx) = select_split_kms_fallback_index(
        is_display_only_primary_node(node_major, node_minor),
        hardware_render_candidates.len(),
    ) {
        let (physical, render_node_dev, name) = &hardware_render_candidates[idx];
        log::info!(
            "vulkan device {name} selected as split-KMS render fallback for display-only drm \
             {node_major}:{node_minor} (render {}:{})",
            nix::sys::stat::major(*render_node_dev),
            nix::sys::stat::minor(*render_node_dev),
        );
        return Ok((*physical, Some(*render_node_dev)));
    }
    Err(format!("no vulkan physical device matches drm node {node_major}:{node_minor}"))
}

fn same_node(
    has_node: vk::Bool32,
    major: i64,
    minor: i64,
    node_major: u64,
    node_minor: u64,
) -> bool {
    has_node != 0
        && major >= 0
        && minor >= 0
        && major as u64 == node_major
        && minor as u64 == node_minor
}

fn device_extension_names(
    instance: &VulkanInstance,
    physical: vk::PhysicalDevice,
) -> Result<Vec<CString>, String> {
    let listed = unsafe {
        instance
            .instance
            .enumerate_device_extension_properties(physical)
    }
    .map_err(|error| format!("failed to enumerate vulkan device extensions: {error}"))?;
    Ok(listed
        .iter()
        .map(|extension| unsafe { CStr::from_ptr(extension.extension_name.as_ptr()).to_owned() })
        .collect())
}

fn require_api_version(
    instance: &VulkanInstance,
    physical: vk::PhysicalDevice,
    node_major: u64,
    node_minor: u64,
) -> Result<vk::PhysicalDeviceProperties, String> {
    let properties = unsafe { instance.instance.get_physical_device_properties(physical) };
    if properties.api_version >= vk::API_VERSION_1_2 {
        return Ok(properties);
    }
    Err(format!(
        "vulkan device matching drm {node_major}:{node_minor} supports api {}.{}; vulkan 1.2 is required",
        vk::api_version_major(properties.api_version),
        vk::api_version_minor(properties.api_version)
    ))
}

const REQUIRED_EXTENSIONS: &[&CStr] = &[
    vk::KHR_EXTERNAL_MEMORY_FD_NAME,
    vk::EXT_EXTERNAL_MEMORY_DMA_BUF_NAME,
    vk::EXT_QUEUE_FAMILY_FOREIGN_NAME,
    vk::EXT_IMAGE_DRM_FORMAT_MODIFIER_NAME,
    vk::KHR_EXTERNAL_SEMAPHORE_FD_NAME,
    vk::EXT_PHYSICAL_DEVICE_DRM_NAME,
];

fn require_extensions(
    instance: &VulkanInstance,
    physical: vk::PhysicalDevice,
) -> Result<(), String> {
    let present = device_extension_names(instance, physical)?;
    let missing: Vec<&str> = REQUIRED_EXTENSIONS
        .iter()
        .filter(|required| !present.iter().any(|name| name.as_c_str() == **required))
        .map(|required| required.to_str().unwrap_or("unknown extension"))
        .collect();
    if missing.is_empty() {
        Ok(())
    } else {
        Err(format!("vulkan device is missing {}", missing.join(", ")))
    }
}

/// Pick a distinct transfer queue family when available (`queue_count > 0` and
/// `index as u32 != graphics_family`): prefer a dedicated `TRANSFER`-only family
/// (no `GRAPHICS`, no `COMPUTE`), else a `TRANSFER` family without `GRAPHICS`, else `None`
/// (single-queue fallback using `graphics_queue_family`).
pub(super) fn select_transfer_queue_family(
    families: &[vk::QueueFamilyProperties],
    graphics_family: u32,
) -> Option<u32> {
    let mut fallback = None;
    for (index, family) in families.iter().enumerate() {
        let family_index = index as u32;
        if family_index == graphics_family || family.queue_count == 0 {
            continue;
        }
        let flags = family.queue_flags;
        if !flags.contains(vk::QueueFlags::TRANSFER) || flags.contains(vk::QueueFlags::GRAPHICS) {
            continue;
        }
        if !flags.contains(vk::QueueFlags::COMPUTE) {
            return Some(family_index);
        }
        if fallback.is_none() {
            fallback = Some(family_index);
        }
    }
    fallback
}

fn select_queue_families(
    instance: &VulkanInstance,
    physical: vk::PhysicalDevice,
    node_major: u64,
    node_minor: u64,
) -> Result<(u32, Option<u32>), String> {
    let families = unsafe {
        instance
            .instance
            .get_physical_device_queue_family_properties(physical)
    };
    let graphics_family = families
        .iter()
        .position(|family| {
            family.queue_count > 0 && family.queue_flags.contains(vk::QueueFlags::GRAPHICS)
        })
        .map(|index| index as u32)
        .ok_or_else(|| {
            format!("vulkan device matching drm {node_major}:{node_minor} has no graphics queue")
        })?;
    let transfer_family = select_transfer_queue_family(&families, graphics_family);
    Ok((graphics_family, transfer_family))
}

fn require_xrgb8888(formats: &FormatSet) -> Result<(), String> {
    let modifiers = formats.by_fourcc.get(&DrmFourcc::Xrgb8888);
    let can_sample = modifiers.is_some_and(|modifiers| {
        modifiers
            .values()
            .any(|modifier| modifier.sample_max.is_some())
    });
    let can_render = modifiers.is_some_and(|modifiers| {
        modifiers
            .values()
            .any(|modifier| modifier.render_max.is_some())
    });
    if can_sample && can_render {
        return Ok(());
    }
    let use_name = match (can_sample, can_render) {
        (false, false) => "sample or render",
        (false, true) => "sample",
        (true, false) => "render",
        (true, true) => unreachable!(),
    };
    Err(format!("vulkan device cannot {use_name} DRM XRGB8888"))
}

#[cfg(test)]
mod tests {
    use ash::vk;

    use super::{
        render_node_dev_from_drm_properties, same_node, select_split_kms_fallback_index,
        select_transfer_queue_family,
    };

    fn queue_family(flags: vk::QueueFlags, queue_count: u32) -> vk::QueueFamilyProperties {
        vk::QueueFamilyProperties::default()
            .queue_flags(flags)
            .queue_count(queue_count)
    }

    #[test]
    fn select_transfer_queue_family_prefers_dedicated_transfer() {
        let families = [
            queue_family(
                vk::QueueFlags::GRAPHICS | vk::QueueFlags::COMPUTE | vk::QueueFlags::TRANSFER,
                1,
            ),
            queue_family(vk::QueueFlags::COMPUTE | vk::QueueFlags::TRANSFER, 1),
            queue_family(vk::QueueFlags::TRANSFER, 1),
        ];
        assert_eq!(select_transfer_queue_family(&families, 0), Some(2));
    }

    #[test]
    fn select_transfer_queue_family_falls_back_to_compute_transfer_then_none() {
        let compute_fallback = [
            queue_family(
                vk::QueueFlags::GRAPHICS | vk::QueueFlags::COMPUTE | vk::QueueFlags::TRANSFER,
                1,
            ),
            queue_family(vk::QueueFlags::COMPUTE | vk::QueueFlags::TRANSFER, 2),
            queue_family(vk::QueueFlags::TRANSFER, 0),
        ];
        assert_eq!(select_transfer_queue_family(&compute_fallback, 0), Some(1));

        let graphics_only = [
            queue_family(
                vk::QueueFlags::GRAPHICS | vk::QueueFlags::COMPUTE | vk::QueueFlags::TRANSFER,
                1,
            ),
            queue_family(vk::QueueFlags::GRAPHICS | vk::QueueFlags::TRANSFER, 1),
            queue_family(vk::QueueFlags::COMPUTE, 1),
        ];
        assert_eq!(select_transfer_queue_family(&graphics_only, 0), None);
    }

    #[test]
    fn physical_device_matches_either_drm_node() {
        assert!(same_node(1, 226, 128, 226, 128));
        assert!(same_node(1, 226, 1, 226, 1));
        assert!(!same_node(0, 226, 128, 226, 128));
        assert!(!same_node(1, 226, 128, 226, 129));
        assert!(!same_node(1, -1, 128, 226, 128));
    }

    #[test]
    fn render_node_dev_from_drm_properties_validates_flags_and_bounds() {
        assert_eq!(render_node_dev_from_drm_properties(0, 226, 128), None);
        assert_eq!(render_node_dev_from_drm_properties(vk::TRUE, -1, 128), None);
        assert_eq!(render_node_dev_from_drm_properties(vk::TRUE, 226, -1), None);
        assert_eq!(
            render_node_dev_from_drm_properties(vk::TRUE, 226, 128),
            Some(nix::sys::stat::makedev(226, 128))
        );
    }

    #[test]
    fn split_kms_fallback_requires_display_only_primary_and_unique_hw_gpu() {
        assert_eq!(select_split_kms_fallback_index(true, 1), Some(0));
        assert_eq!(select_split_kms_fallback_index(false, 1), None);
        assert_eq!(select_split_kms_fallback_index(true, 0), None);
        assert_eq!(select_split_kms_fallback_index(true, 2), None);
    }
}

fn create_device(
    instance: &VulkanInstance,
    physical: vk::PhysicalDevice,
    graphics_family: u32,
    transfer_family: Option<u32>,
) -> Result<Device, String> {
    let priorities = [1.0_f32];
    let mut queue_infos = vec![vk::DeviceQueueCreateInfo::default()
        .queue_family_index(graphics_family)
        .queue_priorities(&priorities)];
    if let Some(transfer_family) = transfer_family {
        debug_assert_ne!(transfer_family, graphics_family);
        queue_infos.push(
            vk::DeviceQueueCreateInfo::default()
                .queue_family_index(transfer_family)
                .queue_priorities(&priorities),
        );
    }
    let extensions: Vec<*const c_char> = REQUIRED_EXTENSIONS
        .iter()
        .map(|name| name.as_ptr())
        .collect();
    let mut supported = vk::PhysicalDeviceSamplerYcbcrConversionFeatures::default();
    let mut queried = vk::PhysicalDeviceFeatures2::default().push_next(&mut supported);
    unsafe {
        instance
            .instance
            .get_physical_device_features2(physical, &mut queried);
    }
    let ycbcr_conversion = supported.sampler_ycbcr_conversion != 0;
    let mut ycbcr = vk::PhysicalDeviceSamplerYcbcrConversionFeatures::default()
        .sampler_ycbcr_conversion(ycbcr_conversion);
    let mut create_info = vk::DeviceCreateInfo::default()
        .queue_create_infos(&queue_infos)
        .enabled_extension_names(&extensions);
    if ycbcr_conversion {
        create_info = create_info.push_next(&mut ycbcr);
    }
    unsafe {
        instance
            .instance
            .create_device(physical, &create_info, None)
    }
    .map_err(|error| format!("failed to create the vulkan device: {error}"))
}
