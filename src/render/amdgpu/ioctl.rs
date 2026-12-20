#![allow(dead_code)]

use std::{
    io,
    os::fd::{FromRawFd, OwnedFd, RawFd},
    ptr,
    time::Duration,
};

use static_assertions::const_assert_eq;

const DRM_IOCTL_BASE: u64 = b'd' as u64;

const fn drm_ioc(dir: u64, nr: u64, size: usize) -> libc::c_ulong {
    ((dir << 30) | ((size as u64) << 16) | (DRM_IOCTL_BASE << 8) | nr) as libc::c_ulong
}

const fn drm_iow<T>(nr: u64) -> libc::c_ulong {
    drm_ioc(1, nr, core::mem::size_of::<T>())
}

const fn drm_iowr<T>(nr: u64) -> libc::c_ulong {
    drm_ioc(3, nr, core::mem::size_of::<T>())
}

pub const DRM_IOCTL_VERSION: libc::c_ulong = drm_iowr::<DrmVersion>(0x00);
pub const DRM_IOCTL_GEM_CLOSE: libc::c_ulong = drm_iow::<DrmGemClose>(0x09);
pub const DRM_IOCTL_PRIME_FD_TO_HANDLE: libc::c_ulong = drm_iowr::<DrmPrimeHandle>(0x2E);
pub const DRM_IOCTL_SYNCOBJ_CREATE: libc::c_ulong = drm_iowr::<DrmSyncobjCreate>(0xBF);
pub const DRM_IOCTL_SYNCOBJ_DESTROY: libc::c_ulong = drm_iowr::<DrmSyncobjDestroy>(0xC0);
pub const DRM_IOCTL_SYNCOBJ_HANDLE_TO_FD: libc::c_ulong = drm_iowr::<DrmSyncobjHandle>(0xC1);
pub const DRM_IOCTL_SYNCOBJ_FD_TO_HANDLE: libc::c_ulong = drm_iowr::<DrmSyncobjHandle>(0xC2);
pub const DRM_IOCTL_SYNCOBJ_WAIT: libc::c_ulong = drm_iowr::<DrmSyncobjWait>(0xC3);
pub const DRM_IOCTL_SYNCOBJ_RESET: libc::c_ulong = drm_iowr::<DrmSyncobjArray>(0xC4);
pub const DRM_IOCTL_SYNCOBJ_SIGNAL: libc::c_ulong = drm_iowr::<DrmSyncobjArray>(0xC5);
pub const DRM_IOCTL_SYNCOBJ_TIMELINE_WAIT: libc::c_ulong = drm_iowr::<DrmSyncobjTimelineWait>(0xCA);

pub const DRM_IOCTL_AMDGPU_GEM_CREATE: libc::c_ulong = drm_iowr::<AmdGpuGemCreate>(0x40);
pub const DRM_IOCTL_AMDGPU_GEM_MMAP: libc::c_ulong = drm_iowr::<AmdGpuGemMmap>(0x41);
pub const DRM_IOCTL_AMDGPU_CTX: libc::c_ulong = drm_iowr::<AmdGpuCtx>(0x42);
pub const DRM_IOCTL_AMDGPU_CS: libc::c_ulong = drm_iowr::<AmdGpuCs>(0x44);
pub const DRM_IOCTL_AMDGPU_INFO: libc::c_ulong = drm_iow::<AmdGpuInfo>(0x45);
pub const DRM_IOCTL_AMDGPU_GEM_VA: libc::c_ulong = drm_iow::<AmdGpuGemVa>(0x48);
pub const DRM_IOCTL_AMDGPU_USERQ: libc::c_ulong = drm_iowr::<AmdGpuUserq>(0x56);
pub const DRM_IOCTL_AMDGPU_USERQ_SIGNAL: libc::c_ulong = drm_iowr::<AmdGpuUserqSignal>(0x57);
pub const DRM_IOCTL_AMDGPU_USERQ_WAIT: libc::c_ulong = drm_iowr::<AmdGpuUserqWait>(0x58);

pub const AMDGPU_FAMILY_GC_11_0_0: u32 = 145;
pub const GFX1100_IP_DISCOVERY_VERSION: u32 = 0x000b_0000;
pub const AMDGPU_HW_IP_GFX: u32 = 0;

pub const AMDGPU_GEM_DOMAIN_GTT: u64 = 0x2;
pub const AMDGPU_GEM_DOMAIN_VRAM: u64 = 0x4;
pub const AMDGPU_GEM_DOMAIN_DOORBELL: u64 = 0x40;

pub const AMDGPU_GEM_CREATE_CPU_ACCESS_REQUIRED: u64 = 1 << 0;
pub const AMDGPU_GEM_CREATE_NO_CPU_ACCESS: u64 = 1 << 1;
pub const AMDGPU_GEM_CREATE_CPU_GTT_USWC: u64 = 1 << 2;
pub const AMDGPU_GEM_CREATE_VRAM_CLEARED: u64 = 1 << 3;
pub const AMDGPU_GEM_CREATE_VM_ALWAYS_VALID: u64 = 1 << 6;
pub const AMDGPU_GEM_CREATE_UNCACHED: u64 = 1 << 14;

pub const AMDGPU_VA_OP_MAP: u32 = 1;
pub const AMDGPU_VA_OP_UNMAP: u32 = 2;
pub const AMDGPU_VM_PAGE_READABLE: u32 = 1 << 1;
pub const AMDGPU_VM_PAGE_WRITEABLE: u32 = 1 << 2;
pub const AMDGPU_VM_PAGE_EXECUTABLE: u32 = 1 << 3;
pub const AMDGPU_VM_MTYPE_DEFAULT: u32 = 0 << 5;
pub const AMDGPU_VM_MTYPE_UC: u32 = 4 << 5;

pub const AMDGPU_INFO_HW_IP_INFO: u32 = 0x02;
pub const AMDGPU_INFO_READ_MMR_REG: u32 = 0x15;
pub const AMDGPU_INFO_DEV_INFO: u32 = 0x16;
pub const AMDGPU_INFO_UQ_FW_AREAS: u32 = 0x24;

pub const GFX1100_REG_GB_ADDR_CONFIG_DWORD_OFFSET: u32 = 0x263e;

pub const AMDGPU_CTX_OP_ALLOC_CTX: u32 = 1;
pub const AMDGPU_CTX_OP_FREE_CTX: u32 = 2;

pub const AMDGPU_USERQ_OP_CREATE: u32 = 1;
pub const AMDGPU_USERQ_OP_FREE: u32 = 2;
pub const AMDGPU_USERQ_CREATE_FLAGS_QUEUE_PRIORITY_NORMAL_LOW: u32 = 0;

pub const AMDGPU_CHUNK_ID_IB: u32 = 0x01;
pub const AMDGPU_CHUNK_ID_SYNCOBJ_IN: u32 = 0x04;
pub const AMDGPU_CHUNK_ID_SYNCOBJ_OUT: u32 = 0x05;
pub const AMDGPU_CHUNK_ID_BO_HANDLES: u32 = 0x06;

pub const DRM_SYNCOBJ_CREATE_SIGNALED: u32 = 1 << 0;
pub const DRM_SYNCOBJ_FD_TO_HANDLE_FLAGS_IMPORT_SYNC_FILE: u32 = 1 << 0;
pub const DRM_SYNCOBJ_HANDLE_TO_FD_FLAGS_EXPORT_SYNC_FILE: u32 = 1 << 0;
pub const DRM_SYNCOBJ_WAIT_FLAGS_WAIT_ALL: u32 = 1 << 0;
pub const DRM_SYNCOBJ_WAIT_FLAGS_WAIT_FOR_SUBMIT: u32 = 1 << 1;

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct DrmVersion {
    pub version_major: libc::c_int,
    pub version_minor: libc::c_int,
    pub version_patchlevel: libc::c_int,
    pub name_len: libc::size_t,
    pub name: *mut libc::c_char,
    pub date_len: libc::size_t,
    pub date: *mut libc::c_char,
    pub desc_len: libc::size_t,
    pub desc: *mut libc::c_char,
}

impl Default for DrmVersion {
    fn default() -> Self {
        unsafe { core::mem::zeroed() }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct DrmGemClose {
    pub handle: u32,
    pub pad: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct DrmPrimeHandle {
    pub handle: u32,
    pub flags: u32,
    pub fd: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct DrmSyncobjCreate {
    pub handle: u32,
    pub flags: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct DrmSyncobjDestroy {
    pub handle: u32,
    pub pad: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct DrmSyncobjHandle {
    pub handle: u32,
    pub flags: u32,
    pub fd: i32,
    pub pad: u32,
    pub point: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct DrmSyncobjWait {
    pub handles: u64,
    pub timeout_nsec: i64,
    pub count_handles: u32,
    pub flags: u32,
    pub first_signaled: u32,
    pub pad: u32,
    pub deadline_nsec: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct DrmSyncobjArray {
    pub handles: u64,
    pub count_handles: u32,
    pub pad: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct DrmSyncobjTimelineWait {
    pub handles: u64,
    pub points: u64,
    pub timeout_nsec: i64,
    pub count_handles: u32,
    pub flags: u32,
    pub first_signaled: u32,
    pub pad: u32,
    pub deadline_nsec: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct AmdGpuGemCreateIn {
    pub bo_size: u64,
    pub alignment: u64,
    pub domains: u64,
    pub domain_flags: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct AmdGpuGemCreateOut {
    pub handle: u32,
    pub _pad: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub union AmdGpuGemCreate {
    pub in_: AmdGpuGemCreateIn,
    pub out: AmdGpuGemCreateOut,
}

impl Default for AmdGpuGemCreate {
    fn default() -> Self {
        unsafe { core::mem::zeroed() }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct AmdGpuGemMmapIn {
    pub handle: u32,
    pub _pad: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct AmdGpuGemMmapOut {
    pub addr_ptr: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub union AmdGpuGemMmap {
    pub in_: AmdGpuGemMmapIn,
    pub out: AmdGpuGemMmapOut,
}

impl Default for AmdGpuGemMmap {
    fn default() -> Self {
        unsafe { core::mem::zeroed() }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct AmdGpuCtxIn {
    pub op: u32,
    pub flags: u32,
    pub ctx_id: u32,
    pub priority: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct AmdGpuCtxOutAlloc {
    pub ctx_id: u32,
    pub _pad: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct AmdGpuCtxOutState {
    pub flags: u64,
    pub hangs: u32,
    pub reset_status: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct AmdGpuCtxOutPstate {
    pub flags: u32,
    pub _pad: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub union AmdGpuCtxOut {
    pub alloc: AmdGpuCtxOutAlloc,
    pub state: AmdGpuCtxOutState,
    pub pstate: AmdGpuCtxOutPstate,
}

impl Default for AmdGpuCtxOut {
    fn default() -> Self {
        unsafe { core::mem::zeroed() }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub union AmdGpuCtx {
    pub in_: AmdGpuCtxIn,
    pub out: AmdGpuCtxOut,
}

impl Default for AmdGpuCtx {
    fn default() -> Self {
        unsafe { core::mem::zeroed() }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct AmdGpuBoListIn {
    pub operation: u32,
    pub list_handle: u32,
    pub bo_number: u32,
    pub bo_info_size: u32,
    pub bo_info_ptr: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct AmdGpuBoListEntry {
    pub bo_handle: u32,
    pub bo_priority: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct AmdGpuCsChunk {
    pub chunk_id: u32,
    pub length_dw: u32,
    pub chunk_data: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct AmdGpuCsIn {
    pub ctx_id: u32,
    pub bo_list_handle: u32,
    pub num_chunks: u32,
    pub flags: u32,
    pub chunks: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct AmdGpuCsOut {
    pub handle: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub union AmdGpuCs {
    pub in_: AmdGpuCsIn,
    pub out: AmdGpuCsOut,
}

impl Default for AmdGpuCs {
    fn default() -> Self {
        unsafe { core::mem::zeroed() }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct AmdGpuCsChunkIb {
    pub _pad: u32,
    pub flags: u32,
    pub va_start: u64,
    pub ib_bytes: u32,
    pub ip_type: u32,
    pub ip_instance: u32,
    pub ring: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct AmdGpuCsChunkSem {
    pub handle: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct AmdGpuInfoModeCrtc {
    pub id: u32,
    pub _pad: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct AmdGpuInfoQueryHwIp {
    pub type_: u32,
    pub ip_instance: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct AmdGpuInfoReadMmrReg {
    pub dword_offset: u32,
    pub count: u32,
    pub instance: u32,
    pub flags: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct AmdGpuQueryFw {
    pub fw_type: u32,
    pub ip_instance: u32,
    pub index: u32,
    pub _pad: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct AmdGpuInfoVbiosInfo {
    pub type_: u32,
    pub offset: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct AmdGpuInfoSensorInfo {
    pub type_: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct AmdGpuInfoVideoCap {
    pub type_: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub union AmdGpuInfoQuery {
    pub mode_crtc: AmdGpuInfoModeCrtc,
    pub query_hw_ip: AmdGpuInfoQueryHwIp,
    pub read_mmr_reg: AmdGpuInfoReadMmrReg,
    pub query_fw: AmdGpuQueryFw,
    pub vbios_info: AmdGpuInfoVbiosInfo,
    pub sensor_info: AmdGpuInfoSensorInfo,
    pub video_cap: AmdGpuInfoVideoCap,
}

impl Default for AmdGpuInfoQuery {
    fn default() -> Self {
        unsafe { core::mem::zeroed() }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct AmdGpuInfo {
    pub return_pointer: u64,
    pub return_size: u32,
    pub query: u32,
    pub query_data: AmdGpuInfoQuery,
}

impl Default for AmdGpuInfo {
    fn default() -> Self {
        unsafe { core::mem::zeroed() }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct AmdGpuInfoDevice {
    pub device_id: u32,
    pub chip_rev: u32,
    pub external_rev: u32,
    pub pci_rev: u32,
    pub family: u32,
    pub num_shader_engines: u32,
    pub num_shader_arrays_per_engine: u32,
    pub gpu_counter_freq: u32,
    pub max_engine_clock: u64,
    pub max_memory_clock: u64,
    pub cu_active_number: u32,
    pub cu_ao_mask: u32,
    pub cu_bitmap: [[u32; 4]; 4],
    pub enabled_rb_pipes_mask: u32,
    pub num_rb_pipes: u32,
    pub num_hw_gfx_contexts: u32,
    pub pcie_gen: u32,
    pub ids_flags: u64,
    pub virtual_address_offset: u64,
    pub virtual_address_max: u64,
    pub virtual_address_alignment: u32,
    pub pte_fragment_size: u32,
    pub gart_page_size: u32,
    pub ce_ram_size: u32,
    pub vram_type: u32,
    pub vram_bit_width: u32,
    pub vce_harvest_config: u32,
    pub gc_double_offchip_lds_buf: u32,
    pub prim_buf_gpu_addr: u64,
    pub pos_buf_gpu_addr: u64,
    pub cntl_sb_buf_gpu_addr: u64,
    pub param_buf_gpu_addr: u64,
    pub prim_buf_size: u32,
    pub pos_buf_size: u32,
    pub cntl_sb_buf_size: u32,
    pub param_buf_size: u32,
    pub wave_front_size: u32,
    pub num_shader_visible_vgprs: u32,
    pub num_cu_per_sh: u32,
    pub num_tcc_blocks: u32,
    pub gs_vgt_table_depth: u32,
    pub gs_prim_buffer_depth: u32,
    pub max_gs_waves_per_vgt: u32,
    pub pcie_num_lanes: u32,
    pub cu_ao_bitmap: [[u32; 4]; 4],
    pub high_va_offset: u64,
    pub high_va_max: u64,
    pub pa_sc_tile_steering_override: u32,
    pub pad: u32,
    pub tcc_disabled_mask: u64,
    pub min_engine_clock: u64,
    pub min_memory_clock: u64,
    pub tcp_cache_size: u32,
    pub num_sqc_per_wgp: u32,
    pub sqc_data_cache_size: u32,
    pub sqc_inst_cache_size: u32,
    pub gl1c_cache_size: u32,
    pub gl2c_cache_size: u32,
    pub mall_size: u64,
    pub enabled_rb_pipes_mask_hi: u32,
    pub shadow_size: u32,
    pub shadow_alignment: u32,
    pub csa_size: u32,
    pub csa_alignment: u32,
    pub userq_ip_mask: u32,
}

impl Default for AmdGpuInfoDevice {
    fn default() -> Self {
        unsafe { core::mem::zeroed() }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct AmdGpuInfoHwIp {
    pub hw_ip_version_major: u32,
    pub hw_ip_version_minor: u32,
    pub capabilities_flags: u64,
    pub ib_start_alignment: u32,
    pub ib_size_alignment: u32,
    pub available_rings: u32,
    pub ip_discovery_version: u32,
    pub userq_num_slots: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct AmdGpuInfoUqMetadataGfx {
    pub shadow_size: u32,
    pub shadow_alignment: u32,
    pub csa_size: u32,
    pub csa_alignment: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct AmdGpuGemVa {
    pub handle: u32,
    pub _pad: u32,
    pub operation: u32,
    pub flags: u32,
    pub va_address: u64,
    pub offset_in_bo: u64,
    pub map_size: u64,
    pub vm_timeline_point: u64,
    pub vm_timeline_syncobj_out: u32,
    pub num_syncobj_handles: u32,
    pub input_fence_syncobj_handles: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct AmdGpuUserqIn {
    pub op: u32,
    pub queue_id: u32,
    pub ip_type: u32,
    pub doorbell_handle: u32,
    pub doorbell_offset: u32,
    pub flags: u32,
    pub queue_va: u64,
    pub queue_size: u64,
    pub rptr_va: u64,
    pub wptr_va: u64,
    pub mqd: u64,
    pub mqd_size: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct AmdGpuUserqOut {
    pub queue_id: u32,
    pub _pad: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub union AmdGpuUserq {
    pub in_: AmdGpuUserqIn,
    pub out: AmdGpuUserqOut,
}

impl Default for AmdGpuUserq {
    fn default() -> Self {
        unsafe { core::mem::zeroed() }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct AmdGpuUserqMqdGfx11 {
    pub shadow_va: u64,
    pub csa_va: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct AmdGpuUserqSignal {
    pub queue_id: u32,
    pub pad: u32,
    pub syncobj_handles: u64,
    pub num_syncobj_handles: u16,
    pub pad0: u16,
    pub pad1: u32,
    pub bo_read_handles: u64,
    pub bo_write_handles: u64,
    pub num_bo_read_handles: u32,
    pub num_bo_write_handles: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct AmdGpuUserqFenceInfo {
    pub va: u64,
    pub value: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct AmdGpuUserqWait {
    pub waitq_id: u32,
    pub pad: u32,
    pub syncobj_handles: u64,
    pub syncobj_timeline_handles: u64,
    pub syncobj_timeline_points: u64,
    pub bo_read_handles: u64,
    pub bo_write_handles: u64,
    pub num_syncobj_timeline_handles: u16,
    pub num_fences: u16,
    pub num_syncobj_handles: u16,
    pub pad0: u16,
    pub num_bo_read_handles: u32,
    pub num_bo_write_handles: u32,
    pub out_fences: u64,
}

const_assert_eq!(core::mem::size_of::<DrmVersion>(), 64);
const_assert_eq!(core::mem::size_of::<DrmGemClose>(), 8);
const_assert_eq!(core::mem::size_of::<DrmPrimeHandle>(), 12);
const_assert_eq!(core::mem::size_of::<DrmSyncobjCreate>(), 8);
const_assert_eq!(core::mem::size_of::<DrmSyncobjDestroy>(), 8);
const_assert_eq!(core::mem::size_of::<DrmSyncobjHandle>(), 24);
const_assert_eq!(core::mem::size_of::<DrmSyncobjWait>(), 40);
const_assert_eq!(core::mem::size_of::<DrmSyncobjArray>(), 16);
const_assert_eq!(core::mem::size_of::<DrmSyncobjTimelineWait>(), 48);
const_assert_eq!(core::mem::size_of::<AmdGpuGemCreate>(), 32);
const_assert_eq!(core::mem::size_of::<AmdGpuGemMmap>(), 8);
const_assert_eq!(core::mem::size_of::<AmdGpuCtx>(), 16);
const_assert_eq!(core::mem::size_of::<AmdGpuBoListIn>(), 24);
const_assert_eq!(core::mem::size_of::<AmdGpuBoListEntry>(), 8);
const_assert_eq!(core::mem::size_of::<AmdGpuCsChunk>(), 16);
const_assert_eq!(core::mem::size_of::<AmdGpuCs>(), 24);
const_assert_eq!(core::mem::size_of::<AmdGpuCsChunkIb>(), 32);
const_assert_eq!(core::mem::size_of::<AmdGpuCsChunkSem>(), 4);
const_assert_eq!(core::mem::size_of::<AmdGpuInfo>(), 32);
const_assert_eq!(core::mem::size_of::<AmdGpuInfoDevice>(), 440);
const_assert_eq!(core::mem::size_of::<AmdGpuInfoHwIp>(), 40);
const_assert_eq!(core::mem::size_of::<AmdGpuInfoUqMetadataGfx>(), 16);
const_assert_eq!(core::mem::size_of::<AmdGpuGemVa>(), 64);
const_assert_eq!(core::mem::size_of::<AmdGpuUserq>(), 72);
const_assert_eq!(core::mem::size_of::<AmdGpuUserqMqdGfx11>(), 16);
const_assert_eq!(core::mem::size_of::<AmdGpuUserqSignal>(), 48);
const_assert_eq!(core::mem::size_of::<AmdGpuUserqFenceInfo>(), 16);
const_assert_eq!(core::mem::size_of::<AmdGpuUserqWait>(), 72);

pub(crate) unsafe fn ioctl_raw<T>(
    fd: RawFd,
    request: libc::c_ulong,
    arg: *mut T,
) -> io::Result<()> {
    loop {
        let ret = unsafe { libc::ioctl(fd, request, arg) };
        if ret != -1 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        match err.raw_os_error() {
            Some(libc::EINTR | libc::EAGAIN) => continue,
            _ => return Err(err),
        }
    }
}

pub(crate) fn drm_version_name(fd: RawFd) -> Result<String, String> {
    let mut ver = DrmVersion::default();
    unsafe { ioctl_raw(fd, DRM_IOCTL_VERSION, &mut ver) }
        .map_err(|e| format!("DRM_IOCTL_VERSION (query length) failed: {e}"))?;

    if ver.name_len == 0 {
        return Ok(String::new());
    }

    let mut name_buf = vec![0u8; ver.name_len + 1];
    ver.name_len = name_buf.len();
    ver.name = name_buf.as_mut_ptr().cast::<libc::c_char>();
    ver.date_len = 0;
    ver.date = ptr::null_mut();
    ver.desc_len = 0;
    ver.desc = ptr::null_mut();

    unsafe { ioctl_raw(fd, DRM_IOCTL_VERSION, &mut ver) }
        .map_err(|e| format!("DRM_IOCTL_VERSION (read name) failed: {e}"))?;

    let len = ver.name_len.min(name_buf.len());
    let raw = &name_buf[..len];
    let nul_pos = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
    String::from_utf8(raw[..nul_pos].to_vec())
        .map_err(|e| format!("DRM driver name is not valid UTF-8: {e}"))
}

pub(crate) fn amdgpu_info_device(fd: RawFd) -> Result<AmdGpuInfoDevice, String> {
    let mut out = AmdGpuInfoDevice::default();
    let mut info = AmdGpuInfo {
        return_pointer: (&raw mut out) as u64,
        return_size: core::mem::size_of::<AmdGpuInfoDevice>() as u32,
        query: AMDGPU_INFO_DEV_INFO,
        query_data: AmdGpuInfoQuery::default(),
    };
    unsafe { ioctl_raw(fd, DRM_IOCTL_AMDGPU_INFO, &mut info) }
        .map_err(|e| format!("DRM_IOCTL_AMDGPU_INFO(DEV_INFO) failed: {e}"))?;
    Ok(out)
}

pub(crate) fn amdgpu_info_hw_ip(
    fd: RawFd,
    ip_type: u32,
    ip_instance: u32,
) -> Result<AmdGpuInfoHwIp, String> {
    let mut out = AmdGpuInfoHwIp::default();
    let mut query_data = AmdGpuInfoQuery::default();
    query_data.query_hw_ip = AmdGpuInfoQueryHwIp { type_: ip_type, ip_instance };
    let mut info = AmdGpuInfo {
        return_pointer: (&raw mut out) as u64,
        return_size: core::mem::size_of::<AmdGpuInfoHwIp>() as u32,
        query: AMDGPU_INFO_HW_IP_INFO,
        query_data,
    };
    unsafe { ioctl_raw(fd, DRM_IOCTL_AMDGPU_INFO, &mut info) }
        .map_err(|e| format!("DRM_IOCTL_AMDGPU_INFO(HW_IP_INFO) failed: {e}"))?;
    Ok(out)
}

pub(crate) fn amdgpu_info_read_mmr_reg(fd: RawFd, dword_offset: u32) -> Result<u32, String> {
    let mut out = 0u32;
    let mut query_data = AmdGpuInfoQuery::default();
    query_data.read_mmr_reg =
        AmdGpuInfoReadMmrReg { dword_offset, count: 1, instance: 0xFFFF_FFFF, flags: 0 };
    let mut info = AmdGpuInfo {
        return_pointer: (&raw mut out) as u64,
        return_size: core::mem::size_of::<u32>() as u32,
        query: AMDGPU_INFO_READ_MMR_REG,
        query_data,
    };
    unsafe { ioctl_raw(fd, DRM_IOCTL_AMDGPU_INFO, &mut info) }.map_err(|e| {
        format!("DRM_IOCTL_AMDGPU_INFO(READ_MMR_REG, offset={dword_offset:#x}) failed: {e}")
    })?;
    Ok(out)
}

pub(crate) fn gem_create(
    fd: RawFd,
    bo_size: u64,
    alignment: u64,
    domains: u64,
    domain_flags: u64,
) -> Result<u32, String> {
    let mut arg = AmdGpuGemCreate {
        in_: AmdGpuGemCreateIn { bo_size, alignment, domains, domain_flags },
    };
    unsafe { ioctl_raw(fd, DRM_IOCTL_AMDGPU_GEM_CREATE, &mut arg) }.map_err(|e| {
        format!(
            "DRM_IOCTL_AMDGPU_GEM_CREATE failed (size={bo_size:#x}, align={alignment:#x}, domains={domains:#x}, flags={domain_flags:#x}): {e}"
        )
    })?;
    Ok(unsafe { arg.out.handle })
}

pub(crate) fn gem_close(fd: RawFd, handle: u32) -> Result<(), String> {
    let mut arg = DrmGemClose { handle, pad: 0 };
    unsafe { ioctl_raw(fd, DRM_IOCTL_GEM_CLOSE, &mut arg) }
        .map_err(|e| format!("DRM_IOCTL_GEM_CLOSE failed (handle={handle}): {e}"))
}

pub(crate) fn gem_mmap_offset(fd: RawFd, handle: u32) -> Result<u64, String> {
    let mut arg = AmdGpuGemMmap { in_: AmdGpuGemMmapIn { handle, _pad: 0 } };
    unsafe { ioctl_raw(fd, DRM_IOCTL_AMDGPU_GEM_MMAP, &mut arg) }
        .map_err(|e| format!("DRM_IOCTL_AMDGPU_GEM_MMAP failed (handle={handle}): {e}"))?;
    Ok(unsafe { arg.out.addr_ptr })
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn gem_va(
    fd: RawFd,
    handle: u32,
    operation: u32,
    flags: u32,
    va_address: u64,
    offset_in_bo: u64,
    map_size: u64,
    vm_timeline_syncobj_out: u32,
    vm_timeline_point: u64,
) -> Result<(), String> {
    let mut arg = AmdGpuGemVa {
        handle,
        _pad: 0,
        operation,
        flags,
        va_address,
        offset_in_bo,
        map_size,
        vm_timeline_point,
        vm_timeline_syncobj_out,
        num_syncobj_handles: 0,
        input_fence_syncobj_handles: 0,
    };
    unsafe { ioctl_raw(fd, DRM_IOCTL_AMDGPU_GEM_VA, &mut arg) }.map_err(|e| {
        format!(
            "DRM_IOCTL_AMDGPU_GEM_VA failed (handle={handle}, op={operation}, va={va_address:#x}, size={map_size:#x}): {e}"
        )
    })
}

pub(crate) fn prime_fd_to_handle(fd: RawFd, dma_buf_fd: RawFd) -> Result<u32, String> {
    let mut arg = DrmPrimeHandle { handle: 0, flags: 0, fd: dma_buf_fd };
    unsafe { ioctl_raw(fd, DRM_IOCTL_PRIME_FD_TO_HANDLE, &mut arg) }
        .map_err(|e| format!("DRM_IOCTL_PRIME_FD_TO_HANDLE failed (fd={dma_buf_fd}): {e}"))?;
    Ok(arg.handle)
}

pub(crate) fn syncobj_create(fd: RawFd, signaled: bool) -> Result<u32, String> {
    let mut arg = DrmSyncobjCreate {
        handle: 0,
        flags: if signaled { DRM_SYNCOBJ_CREATE_SIGNALED } else { 0 },
    };
    unsafe { ioctl_raw(fd, DRM_IOCTL_SYNCOBJ_CREATE, &mut arg) }
        .map_err(|e| format!("DRM_IOCTL_SYNCOBJ_CREATE failed: {e}"))?;
    Ok(arg.handle)
}

pub(crate) fn syncobj_destroy(fd: RawFd, handle: u32) -> Result<(), String> {
    let mut arg = DrmSyncobjDestroy { handle, pad: 0 };
    unsafe { ioctl_raw(fd, DRM_IOCTL_SYNCOBJ_DESTROY, &mut arg) }
        .map_err(|e| format!("DRM_IOCTL_SYNCOBJ_DESTROY failed (handle={handle}): {e}"))
}

pub(crate) fn monotonic_deadline_nsec(timeout: Duration) -> Result<i64, String> {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    let ret = unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    if ret != 0 {
        return Err(format!(
            "clock_gettime(CLOCK_MONOTONIC) failed: {}",
            io::Error::last_os_error()
        ));
    }
    let now_ns = (ts.tv_sec as i128)
        .saturating_mul(1_000_000_000)
        .saturating_add(ts.tv_nsec as i128);
    let timeout_ns = timeout.as_nanos().min(i64::MAX as u128) as i128;
    let deadline = now_ns.saturating_add(timeout_ns).clamp(0, i64::MAX as i128);
    Ok(deadline as i64)
}

pub(crate) fn syncobj_timeline_wait(
    fd: RawFd,
    handles: &[u32],
    points: &[u64],
    timeout_nsec: i64,
    flags: u32,
) -> io::Result<()> {
    if handles.len() != points.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "syncobj_timeline_wait handles and points length mismatch",
        ));
    }
    if handles.is_empty() {
        return Ok(());
    }
    let count_handles = u32::try_from(handles.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "too many syncobj handles"))?;
    let mut arg = DrmSyncobjTimelineWait {
        handles: handles.as_ptr() as u64,
        points: points.as_ptr() as u64,
        timeout_nsec,
        count_handles,
        flags,
        first_signaled: 0,
        pad: 0,
        deadline_nsec: 0,
    };
    unsafe { ioctl_raw(fd, DRM_IOCTL_SYNCOBJ_TIMELINE_WAIT, &mut arg) }
}

pub(crate) fn syncobj_import_sync_file(
    fd: RawFd,
    handle: u32,
    sync_file_fd: RawFd,
) -> Result<(), String> {
    let mut arg = DrmSyncobjHandle {
        handle,
        flags: DRM_SYNCOBJ_FD_TO_HANDLE_FLAGS_IMPORT_SYNC_FILE,
        fd: sync_file_fd,
        pad: 0,
        point: 0,
    };
    unsafe { ioctl_raw(fd, DRM_IOCTL_SYNCOBJ_FD_TO_HANDLE, &mut arg) }.map_err(|e| {
        format!(
            "DRM_IOCTL_SYNCOBJ_FD_TO_HANDLE(IMPORT_SYNC_FILE) failed (handle={handle}, fd={sync_file_fd}): {e}"
        )
    })
}

pub(crate) fn syncobj_export_sync_file(fd: RawFd, handle: u32) -> Result<OwnedFd, String> {
    let mut arg = DrmSyncobjHandle {
        handle,
        flags: DRM_SYNCOBJ_HANDLE_TO_FD_FLAGS_EXPORT_SYNC_FILE,
        fd: -1,
        pad: 0,
        point: 0,
    };
    unsafe { ioctl_raw(fd, DRM_IOCTL_SYNCOBJ_HANDLE_TO_FD, &mut arg) }.map_err(|e| {
        format!("DRM_IOCTL_SYNCOBJ_HANDLE_TO_FD(EXPORT_SYNC_FILE) failed (handle={handle}): {e}")
    })?;
    if arg.fd < 0 {
        return Err(format!(
            "DRM_IOCTL_SYNCOBJ_HANDLE_TO_FD returned invalid fd {} (handle={handle})",
            arg.fd
        ));
    }
    Ok(unsafe { OwnedFd::from_raw_fd(arg.fd) })
}

pub(crate) fn syncobj_wait(
    fd: RawFd,
    handles: &[u32],
    timeout_nsec: i64,
    flags: u32,
) -> io::Result<()> {
    if handles.is_empty() {
        return Ok(());
    }
    let count_handles = u32::try_from(handles.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "too many syncobj handles"))?;
    let mut arg = DrmSyncobjWait {
        handles: handles.as_ptr() as u64,
        timeout_nsec,
        count_handles,
        flags,
        first_signaled: 0,
        pad: 0,
        deadline_nsec: 0,
    };
    unsafe { ioctl_raw(fd, DRM_IOCTL_SYNCOBJ_WAIT, &mut arg) }
}

fn syncobj_array_ioctl(
    fd: RawFd,
    request: libc::c_ulong,
    op_name: &str,
    handles: &[u32],
) -> Result<(), String> {
    if handles.is_empty() {
        return Ok(());
    }
    let count_handles = u32::try_from(handles.len())
        .map_err(|_| format!("too many syncobj handles for {op_name}"))?;
    let mut arg = DrmSyncobjArray { handles: handles.as_ptr() as u64, count_handles, pad: 0 };
    unsafe { ioctl_raw(fd, request, &mut arg) }.map_err(|e| format!("{op_name} failed: {e}"))
}

pub(crate) fn syncobj_reset(fd: RawFd, handles: &[u32]) -> Result<(), String> {
    syncobj_array_ioctl(fd, DRM_IOCTL_SYNCOBJ_RESET, "DRM_IOCTL_SYNCOBJ_RESET", handles)
}

pub(crate) fn syncobj_signal(fd: RawFd, handles: &[u32]) -> Result<(), String> {
    syncobj_array_ioctl(fd, DRM_IOCTL_SYNCOBJ_SIGNAL, "DRM_IOCTL_SYNCOBJ_SIGNAL", handles)
}

pub(crate) fn amdgpu_ctx_alloc(fd: RawFd) -> Result<u32, String> {
    let mut arg = AmdGpuCtx {
        in_: AmdGpuCtxIn {
            op: AMDGPU_CTX_OP_ALLOC_CTX,
            flags: 0,
            ctx_id: 0,
            priority: 0,
        },
    };
    unsafe { ioctl_raw(fd, DRM_IOCTL_AMDGPU_CTX, &mut arg) }
        .map_err(|e| format!("DRM_IOCTL_AMDGPU_CTX(ALLOC) failed: {e}"))?;
    Ok(unsafe { arg.out.alloc.ctx_id })
}

pub(crate) fn amdgpu_ctx_free(fd: RawFd, ctx_id: u32) -> Result<(), String> {
    let mut arg = AmdGpuCtx {
        in_: AmdGpuCtxIn { op: AMDGPU_CTX_OP_FREE_CTX, flags: 0, ctx_id, priority: 0 },
    };
    unsafe { ioctl_raw(fd, DRM_IOCTL_AMDGPU_CTX, &mut arg) }
        .map_err(|e| format!("DRM_IOCTL_AMDGPU_CTX(FREE, ctx_id={ctx_id}) failed: {e}"))
}

pub(crate) fn is_device_lost_errno(errno: Option<i32>) -> bool {
    matches!(errno, Some(libc::ECANCELED | libc::ENODEV))
}

pub(crate) fn amdgpu_cs_raw(
    fd: RawFd,
    ctx_id: u32,
    bo_list_handle: u32,
    chunk_ptrs: &[u64],
) -> io::Result<u64> {
    let num_chunks = u32::try_from(chunk_ptrs.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "too many AMDGPU CS chunks"))?;
    let chunks = if chunk_ptrs.is_empty() { 0 } else { chunk_ptrs.as_ptr() as u64 };
    let mut arg = AmdGpuCs {
        in_: AmdGpuCsIn { ctx_id, bo_list_handle, num_chunks, flags: 0, chunks },
    };
    unsafe { ioctl_raw(fd, DRM_IOCTL_AMDGPU_CS, &mut arg) }?;
    Ok(unsafe { arg.out.handle })
}

pub(crate) fn amdgpu_cs(
    fd: RawFd,
    ctx_id: u32,
    bo_list_handle: u32,
    chunk_ptrs: &[u64],
) -> Result<u64, String> {
    amdgpu_cs_raw(fd, ctx_id, bo_list_handle, chunk_ptrs)
        .map_err(|e| format!("DRM_IOCTL_AMDGPU_CS failed (ctx_id={ctx_id}): {e}"))
}

pub(crate) fn amdgpu_info_uq_fw_areas_gfx(fd: RawFd) -> Result<AmdGpuInfoUqMetadataGfx, String> {
    let mut out = AmdGpuInfoUqMetadataGfx::default();
    let mut query_data = AmdGpuInfoQuery::default();
    query_data.query_hw_ip = AmdGpuInfoQueryHwIp { type_: AMDGPU_HW_IP_GFX, ip_instance: 0 };
    let mut info = AmdGpuInfo {
        return_pointer: (&raw mut out) as u64,
        return_size: core::mem::size_of::<AmdGpuInfoUqMetadataGfx>() as u32,
        query: AMDGPU_INFO_UQ_FW_AREAS,
        query_data,
    };
    unsafe { ioctl_raw(fd, DRM_IOCTL_AMDGPU_INFO, &mut info) }
        .map_err(|e| format!("DRM_IOCTL_AMDGPU_INFO(UQ_FW_AREAS) failed: {e}"))?;
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn amdgpu_userq_create(
    fd: RawFd,
    ip_type: u32,
    doorbell_handle: u32,
    doorbell_offset: u32,
    flags: u32,
    queue_va: u64,
    queue_size: u64,
    rptr_va: u64,
    wptr_va: u64,
    mqd: &AmdGpuUserqMqdGfx11,
) -> Result<u32, String> {
    let mut arg = AmdGpuUserq {
        in_: AmdGpuUserqIn {
            op: AMDGPU_USERQ_OP_CREATE,
            queue_id: 0,
            ip_type,
            doorbell_handle,
            doorbell_offset,
            flags,
            queue_va,
            queue_size,
            rptr_va,
            wptr_va,
            mqd: (mqd as *const AmdGpuUserqMqdGfx11) as u64,
            mqd_size: core::mem::size_of::<AmdGpuUserqMqdGfx11>() as u64,
        },
    };
    unsafe { ioctl_raw(fd, DRM_IOCTL_AMDGPU_USERQ, &mut arg) }
        .map_err(|e| format!("DRM_IOCTL_AMDGPU_USERQ(CREATE) failed: {e}"))?;
    Ok(unsafe { arg.out.queue_id })
}

pub(crate) fn amdgpu_userq_free(fd: RawFd, queue_id: u32) -> Result<(), String> {
    let mut arg = AmdGpuUserq {
        in_: AmdGpuUserqIn {
            op: AMDGPU_USERQ_OP_FREE,
            queue_id,
            ..AmdGpuUserqIn::default()
        },
    };
    unsafe { ioctl_raw(fd, DRM_IOCTL_AMDGPU_USERQ, &mut arg) }
        .map_err(|e| format!("DRM_IOCTL_AMDGPU_USERQ(FREE, queue_id={queue_id}) failed: {e}"))
}

pub(crate) fn amdgpu_userq_wait_raw(fd: RawFd, arg: &mut AmdGpuUserqWait) -> io::Result<()> {
    unsafe { ioctl_raw(fd, DRM_IOCTL_AMDGPU_USERQ_WAIT, arg) }
}

pub(crate) fn amdgpu_userq_wait(fd: RawFd, arg: &mut AmdGpuUserqWait) -> Result<(), String> {
    amdgpu_userq_wait_raw(fd, arg)
        .map_err(|e| format!("DRM_IOCTL_AMDGPU_USERQ_WAIT failed (waitq_id={}): {e}", arg.waitq_id))
}

pub(crate) fn amdgpu_userq_signal_raw(fd: RawFd, arg: &mut AmdGpuUserqSignal) -> io::Result<()> {
    unsafe { ioctl_raw(fd, DRM_IOCTL_AMDGPU_USERQ_SIGNAL, arg) }
}

pub(crate) fn amdgpu_userq_signal(fd: RawFd, arg: &mut AmdGpuUserqSignal) -> Result<(), String> {
    amdgpu_userq_signal_raw(fd, arg).map_err(|e| {
        format!("DRM_IOCTL_AMDGPU_USERQ_SIGNAL failed (queue_id={}): {e}", arg.queue_id)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ioctl_struct_sizes_and_offsets_match_linux_uapi() {
        assert_eq!(core::mem::size_of::<DrmVersion>(), 64);
        assert_eq!(core::mem::size_of::<DrmGemClose>(), 8);
        assert_eq!(core::mem::size_of::<DrmPrimeHandle>(), 12);
        assert_eq!(core::mem::size_of::<DrmSyncobjCreate>(), 8);
        assert_eq!(core::mem::size_of::<DrmSyncobjDestroy>(), 8);
        assert_eq!(core::mem::size_of::<DrmSyncobjHandle>(), 24);
        assert_eq!(core::mem::size_of::<DrmSyncobjWait>(), 40);
        assert_eq!(core::mem::size_of::<DrmSyncobjArray>(), 16);
        assert_eq!(core::mem::size_of::<DrmSyncobjTimelineWait>(), 48);
        assert_eq!(core::mem::size_of::<AmdGpuGemCreate>(), 32);
        assert_eq!(core::mem::size_of::<AmdGpuGemMmap>(), 8);
        assert_eq!(core::mem::size_of::<AmdGpuCtx>(), 16);
        assert_eq!(core::mem::size_of::<AmdGpuBoListIn>(), 24);
        assert_eq!(core::mem::size_of::<AmdGpuBoListEntry>(), 8);
        assert_eq!(core::mem::size_of::<AmdGpuCsChunk>(), 16);
        assert_eq!(core::mem::size_of::<AmdGpuCs>(), 24);
        assert_eq!(core::mem::size_of::<AmdGpuCsChunkIb>(), 32);
        assert_eq!(core::mem::size_of::<AmdGpuCsChunkSem>(), 4);
        assert_eq!(core::mem::size_of::<AmdGpuInfo>(), 32);
        assert_eq!(core::mem::size_of::<AmdGpuInfoDevice>(), 440);
        assert_eq!(core::mem::size_of::<AmdGpuInfoHwIp>(), 40);
        assert_eq!(core::mem::size_of::<AmdGpuInfoUqMetadataGfx>(), 16);
        assert_eq!(core::mem::size_of::<AmdGpuGemVa>(), 64);
        assert_eq!(core::mem::size_of::<AmdGpuUserq>(), 72);
        assert_eq!(core::mem::size_of::<AmdGpuUserqMqdGfx11>(), 16);
        assert_eq!(core::mem::size_of::<AmdGpuUserqSignal>(), 48);
        assert_eq!(core::mem::size_of::<AmdGpuUserqFenceInfo>(), 16);
        assert_eq!(core::mem::size_of::<AmdGpuUserqWait>(), 72);

        assert_eq!(core::mem::offset_of!(AmdGpuInfoDevice, virtual_address_offset), 144);
        assert_eq!(core::mem::offset_of!(AmdGpuInfoDevice, high_va_offset), 336);
        assert_eq!(core::mem::offset_of!(AmdGpuInfoDevice, shadow_size), 420);
        assert_eq!(core::mem::offset_of!(AmdGpuInfoDevice, userq_ip_mask), 436);

        assert_eq!(DRM_IOCTL_VERSION, 0xc040_6400);
        assert_eq!(DRM_IOCTL_AMDGPU_INFO, 0x4020_6445);
        assert_eq!(DRM_IOCTL_AMDGPU_GEM_VA, 0x4040_6448);
        assert_eq!(DRM_IOCTL_AMDGPU_USERQ, 0xc048_6456);
        assert_eq!(DRM_IOCTL_AMDGPU_USERQ_SIGNAL, 0xc030_6457);
        assert_eq!(DRM_IOCTL_AMDGPU_USERQ_WAIT, 0xc048_6458);
    }
}
