use std::{
    cell::RefCell,
    fs::OpenOptions,
    os::{
        fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd, RawFd},
        unix::fs::OpenOptionsExt,
    },
    path::Path,
    rc::Rc,
};

use crate::{drm::node::open_matching_render_node, render::RenderDeviceId};

use super::{
    ioctl::{
        amdgpu_info_device, amdgpu_info_hw_ip, amdgpu_info_read_mmr_reg, drm_version_name,
        syncobj_destroy, AmdGpuInfoDevice, AmdGpuInfoHwIp, AMDGPU_FAMILY_GC_11_0_0,
        AMDGPU_HW_IP_GFX, GFX1100_IP_DISCOVERY_VERSION, GFX1100_REG_GB_ADDR_CONFIG_DWORD_OFFSET,
    },
    memory::GpuMemory,
};

#[allow(dead_code)]
#[derive(Clone, Debug)]
pub struct Gfx11DeviceInfo {
    pub device_id: u32,
    pub family: u32,
    pub ip_discovery_version: u32,
    pub num_shader_engines: u32,
    pub num_shader_arrays_per_engine: u32,
    pub cu_active_number: u32,
    pub num_rb_pipes: u32,
    pub virtual_address_offset: u64,
    pub virtual_address_max: u64,
    pub virtual_address_alignment: u32,
    pub gart_page_size: u32,
    pub ib_start_alignment: u32,
    pub ib_size_alignment: u32,
    pub available_gfx_rings: u32,
    pub userq_ip_mask: u32,
    pub userq_num_slots: u32,
    pub gb_addr_config: u32,
    pub pipe_xor_bits: u8,
    pub packers: u8,
}

#[allow(dead_code)]
pub struct AmdGpuDevice {
    fd: OwnedFd,
    device_id: RenderDeviceId,
    info: Gfx11DeviceInfo,
    pub(crate) memory: RefCell<GpuMemory>,
}

impl Drop for AmdGpuDevice {
    fn drop(&mut self) {
        let syncobj = self.memory.borrow().vm_timeline_syncobj;
        if syncobj != 0 {
            if let Err(err) = syncobj_destroy(self.fd.as_raw_fd(), syncobj) {
                log::warn!("failed to destroy AMDGPU VM timeline syncobj {syncobj}: {err}");
            }
        }
    }
}

fn validate_driver_name(driver_name: &str) -> Result<(), String> {
    if driver_name != "amdgpu" {
        return Err(format!("expected DRM driver \"amdgpu\", got {driver_name:?}"));
    }
    Ok(())
}

fn validate_gfx1100_identity(dev: &AmdGpuInfoDevice, hw_ip: &AmdGpuInfoHwIp) -> Result<(), String> {
    if dev.family != AMDGPU_FAMILY_GC_11_0_0 {
        return Err(format!(
            "expected AMDGPU_FAMILY_GC_11_0_0 ({AMDGPU_FAMILY_GC_11_0_0}), got family {}",
            dev.family
        ));
    }
    if hw_ip.ip_discovery_version != GFX1100_IP_DISCOVERY_VERSION {
        return Err(format!(
            "expected GFX1100 IP discovery version {GFX1100_IP_DISCOVERY_VERSION:#010x} (11.0.0), got {:#010x}",
            hw_ip.ip_discovery_version
        ));
    }
    Ok(())
}

pub fn validate_gfx1100(
    driver_name: &str,
    dev: &AmdGpuInfoDevice,
    hw_ip: &AmdGpuInfoHwIp,
    gb_addr_config: u32,
) -> Result<Gfx11DeviceInfo, String> {
    validate_driver_name(driver_name)?;
    validate_gfx1100_identity(dev, hw_ip)?;
    let has_gfx_userq = (dev.userq_ip_mask & (1 << AMDGPU_HW_IP_GFX)) != 0;
    if !has_gfx_userq && hw_ip.available_rings == 0 {
        return Err(
            "GFX1100 device exposes neither GFX user queues nor kernel GFX rings".to_string()
        );
    }
    if dev.virtual_address_max <= dev.virtual_address_offset {
        return Err(format!(
            "invalid GPU virtual address range: max ({:#x}) <= offset ({:#x})",
            dev.virtual_address_max, dev.virtual_address_offset
        ));
    }
    let pipe_xor_bits = (gb_addr_config & 0x7) as u8;
    let packers = ((gb_addr_config >> 8) & 0x7) as u8;
    if pipe_xor_bits == 0 {
        return Err(format!(
            "invalid GFX1100 GB_ADDR_CONFIG {gb_addr_config:#010x}: pipe_xor_bits == 0"
        ));
    }

    Ok(Gfx11DeviceInfo {
        device_id: dev.device_id,
        family: dev.family,
        ip_discovery_version: hw_ip.ip_discovery_version,
        num_shader_engines: dev.num_shader_engines,
        num_shader_arrays_per_engine: dev.num_shader_arrays_per_engine,
        cu_active_number: dev.cu_active_number,
        num_rb_pipes: dev.num_rb_pipes,
        virtual_address_offset: dev.virtual_address_offset,
        virtual_address_max: dev.virtual_address_max,
        virtual_address_alignment: dev.virtual_address_alignment,
        gart_page_size: dev.gart_page_size,
        ib_start_alignment: hw_ip.ib_start_alignment,
        ib_size_alignment: hw_ip.ib_size_alignment,
        available_gfx_rings: hw_ip.available_rings,
        userq_ip_mask: dev.userq_ip_mask,
        userq_num_slots: hw_ip.userq_num_slots,
        gb_addr_config,
        pipe_xor_bits,
        packers,
    })
}

#[allow(dead_code)]
impl AmdGpuDevice {
    fn from_owned_fd(fd: OwnedFd) -> Result<Rc<Self>, String> {
        let driver_name = drm_version_name(fd.as_raw_fd())?;
        validate_driver_name(&driver_name)?;

        let dev_info = amdgpu_info_device(fd.as_raw_fd())?;
        let hw_ip = amdgpu_info_hw_ip(fd.as_raw_fd(), AMDGPU_HW_IP_GFX, 0)?;
        validate_gfx1100_identity(&dev_info, &hw_ip)?;
        let gb_addr_config =
            amdgpu_info_read_mmr_reg(fd.as_raw_fd(), GFX1100_REG_GB_ADDR_CONFIG_DWORD_OFFSET)?;
        let info = validate_gfx1100(&driver_name, &dev_info, &hw_ip, gb_addr_config)?;
        let memory = RefCell::new(GpuMemory::new(fd.as_raw_fd(), &info)?);

        Ok(Rc::new(Self { fd, device_id: RenderDeviceId::next(), info, memory }))
    }

    pub fn open_from_drm(source_fd: RawFd) -> Result<Rc<Self>, String> {
        let render_fd = open_matching_render_node(source_fd)
            .map_err(|e| format!("failed to open matching DRM render node: {e}"))?;
        Self::from_owned_fd(render_fd)
    }

    pub fn open_from_path(path: &Path) -> Result<Rc<Self>, String> {
        let source = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_CLOEXEC)
            .open(path)
            .map_err(|e| format!("failed to open DRM node {}: {e}", path.display()))?;
        let source_owned = OwnedFd::from(source);
        let render_fd = open_matching_render_node(source_owned.as_raw_fd())
            .map_err(|e| format!("failed to resolve render node for {}: {e}", path.display()))?;
        Self::from_owned_fd(render_fd)
    }

    pub fn fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }

    pub fn raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }

    pub fn device_id(&self) -> RenderDeviceId {
        self.device_id
    }

    pub fn info(&self) -> &Gfx11DeviceInfo {
        &self.info
    }

    pub fn supports_gfx_userq(&self) -> bool {
        (self.info.userq_ip_mask & (1 << AMDGPU_HW_IP_GFX)) != 0
    }
}

#[cfg(test)]
mod tests {
    use {super::*, crate::render::amdgpu::open_test_navi31};

    fn valid_dev() -> AmdGpuInfoDevice {
        AmdGpuInfoDevice {
            device_id: 0x744c,
            family: AMDGPU_FAMILY_GC_11_0_0,
            virtual_address_offset: 0x10_0000,
            virtual_address_max: 0x8000_0000_0000,
            virtual_address_alignment: 4096,
            gart_page_size: 4096,
            userq_ip_mask: 1 << AMDGPU_HW_IP_GFX,
            ..AmdGpuInfoDevice::default()
        }
    }

    fn valid_hw_ip() -> AmdGpuInfoHwIp {
        AmdGpuInfoHwIp {
            hw_ip_version_major: 11,
            hw_ip_version_minor: 0,
            ib_start_alignment: 32,
            ib_size_alignment: 32,
            available_rings: 1,
            ip_discovery_version: GFX1100_IP_DISCOVERY_VERSION,
            userq_num_slots: 16,
            ..AmdGpuInfoHwIp::default()
        }
    }

    #[test]
    fn validate_gfx1100_rejects_wrong_driver_ip_or_no_queues() {
        const NAVI31_GB_ADDR_CONFIG: u32 = 0x0000_0545;
        let dev = valid_dev();
        let hw_ip = valid_hw_ip();

        assert!(validate_gfx1100("i915", &dev, &hw_ip, NAVI31_GB_ADDR_CONFIG).is_err());

        let mut wrong_family = dev;
        wrong_family.family = 143;
        assert!(validate_gfx1100("amdgpu", &wrong_family, &hw_ip, NAVI31_GB_ADDR_CONFIG).is_err());

        for bad_ip in [0x000b_0002, 0x000b_0003, 0x000a_0300] {
            let mut wrong_ip = hw_ip;
            wrong_ip.ip_discovery_version = bad_ip;
            assert!(
                validate_gfx1100("amdgpu", &dev, &wrong_ip, NAVI31_GB_ADDR_CONFIG).is_err(),
                "bad_ip={bad_ip:#x}"
            );
        }

        let mut no_userq = dev;
        no_userq.userq_ip_mask = 0;
        let mut no_rings = hw_ip;
        no_rings.available_rings = 0;
        assert!(validate_gfx1100("amdgpu", &no_userq, &no_rings, NAVI31_GB_ADDR_CONFIG).is_err());

        let mut bad_va = dev;
        bad_va.virtual_address_max = bad_va.virtual_address_offset;
        assert!(validate_gfx1100("amdgpu", &bad_va, &hw_ip, NAVI31_GB_ADDR_CONFIG).is_err());

        assert!(validate_gfx1100("amdgpu", &dev, &hw_ip, 0).is_err());

        let userq_only = validate_gfx1100("amdgpu", &dev, &no_rings, NAVI31_GB_ADDR_CONFIG)
            .expect("userq-only accepted");
        assert_eq!(userq_only.userq_ip_mask, 1);
        assert_eq!(userq_only.available_gfx_rings, 0);
        assert_eq!(userq_only.gb_addr_config, NAVI31_GB_ADDR_CONFIG);
        assert_eq!(userq_only.pipe_xor_bits, 5);
        assert_eq!(userq_only.packers, 5);

        let cs_only = validate_gfx1100("amdgpu", &no_userq, &hw_ip, NAVI31_GB_ADDR_CONFIG)
            .expect("ring-only accepted");
        assert_eq!(cs_only.userq_ip_mask, 0);
        assert_eq!(cs_only.available_gfx_rings, 1);
    }

    #[test]
    fn live_open_navi31_render_node() {
        let Some(dev1) = open_test_navi31() else {
            return;
        };

        let info = dev1.info();
        assert_eq!(info.family, AMDGPU_FAMILY_GC_11_0_0);
        assert_eq!(info.ip_discovery_version, GFX1100_IP_DISCOVERY_VERSION);
        assert_eq!(info.ib_start_alignment, 32);
        assert_eq!(info.ib_size_alignment, 32);
        assert!(info.gart_page_size >= 4096);
        assert_ne!(info.gb_addr_config, 0);
        assert!(info.pipe_xor_bits > 0 && info.pipe_xor_bits <= 7);
        assert!(info.packers <= 7);

        let dev2 = AmdGpuDevice::open_from_drm(dev1.raw_fd())
            .expect("reopening render node via open_from_drm");
        assert_ne!(dev1.device_id(), dev2.device_id());
        assert_ne!(dev1.raw_fd(), dev2.raw_fd());
        assert_eq!(dev2.info().ip_discovery_version, GFX1100_IP_DISCOVERY_VERSION);
        assert_eq!(dev2.info().gb_addr_config, info.gb_addr_config);
    }
}
