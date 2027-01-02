use std::{
    fs::OpenOptions,
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
};

use {anyhow::Context, nix::errno::Errno};

const DRM_IOCTL_BASE: u8 = b'd';

#[allow(dead_code)]
#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct DrmSyncobjCreate {
    pub handle: u32,
    pub flags: u32,
}

#[allow(dead_code)]
#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct DrmSyncobjDestroy {
    pub handle: u32,
    pub pad: u32,
}

#[allow(dead_code)]
#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct DrmSyncobjHandle {
    pub handle: u32,
    pub flags: u32,
    pub fd: i32,
    pub pad: u32,
    pub point: u64,
}

#[allow(dead_code)]
#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct DrmSyncobjTimelineArray {
    pub handles: u64,
    pub points: u64,
    pub count_handles: u32,
    pub flags: u32,
}

#[allow(dead_code)]
#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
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

nix::ioctl_readwrite!(drm_syncobj_create, DRM_IOCTL_BASE, 0xbf, DrmSyncobjCreate);
nix::ioctl_readwrite!(drm_syncobj_destroy, DRM_IOCTL_BASE, 0xc0, DrmSyncobjDestroy);
nix::ioctl_readwrite!(drm_syncobj_handle_to_fd, DRM_IOCTL_BASE, 0xc1, DrmSyncobjHandle);
nix::ioctl_readwrite!(drm_syncobj_timeline_wait, DRM_IOCTL_BASE, 0xca, DrmSyncobjTimelineWait);
nix::ioctl_readwrite!(drm_syncobj_timeline_signal, DRM_IOCTL_BASE, 0xcd, DrmSyncobjTimelineArray);

/// DRM syncobj timeline handle backed by a render-node FD.
#[allow(dead_code)]
pub struct SyncobjTimeline {
    drm_fd: OwnedFd,
    handle: u32,
}

impl Drop for SyncobjTimeline {
    fn drop(&mut self) {
        let mut arg = DrmSyncobjDestroy { handle: self.handle, pad: 0 };
        let _ = unsafe { drm_syncobj_destroy(self.drm_fd.as_raw_fd(), &mut arg) };
    }
}

#[allow(dead_code)]
impl SyncobjTimeline {
    /// Opens a DRM render node from `info` (falling back to `/dev/dri/renderD128`)
    /// and allocates an unsignaled syncobj timeline.
    ///
    /// Returns `Ok(None)` when no render node can be opened or the kernel/driver
    /// reports syncobj creation unsupported (`ENOENT`, `EACCES`, `ENOTTY`, `EOPNOTSUPP`).
    pub fn open_from_system_info(info: &tema_ipc::SystemInfo) -> anyhow::Result<Option<Self>> {
        let mut candidates: Vec<&str> = info
            .drm_devices
            .iter()
            .map(|dev| dev.render_node.as_str())
            .filter(|node| node.starts_with("/dev/dri/render"))
            .collect();
        if !candidates.contains(&"/dev/dri/renderD128") {
            candidates.push("/dev/dri/renderD128");
        }

        for path in candidates {
            let Ok(file) = OpenOptions::new().read(true).write(true).open(path) else {
                continue;
            };
            let drm_fd = OwnedFd::from(file);
            let mut arg = DrmSyncobjCreate { handle: 0, flags: 0 };
            match unsafe { drm_syncobj_create(drm_fd.as_raw_fd(), &mut arg) } {
                Ok(_) => {
                    if arg.handle == 0 {
                        anyhow::bail!("DRM_IOCTL_SYNCOBJ_CREATE on {path} returned zero handle");
                    }
                    return Ok(Some(Self { drm_fd, handle: arg.handle }));
                }
                Err(Errno::ENOENT | Errno::EACCES | Errno::ENOTTY | Errno::EOPNOTSUPP) => {
                    continue;
                }
                Err(err) => {
                    return Err(err)
                        .with_context(|| format!("DRM_IOCTL_SYNCOBJ_CREATE failed on {path}"));
                }
            }
        }

        Ok(None)
    }

    /// Exports this syncobj handle as a shareable DRM syncobj FD (`flags = 0`).
    pub fn export_fd(&self) -> anyhow::Result<OwnedFd> {
        let mut arg = DrmSyncobjHandle { handle: self.handle, flags: 0, fd: -1, pad: 0, point: 0 };
        unsafe { drm_syncobj_handle_to_fd(self.drm_fd.as_raw_fd(), &mut arg) }
            .context("DRM_IOCTL_SYNCOBJ_HANDLE_TO_FD failed")?;
        if arg.fd < 0 {
            anyhow::bail!("DRM_IOCTL_SYNCOBJ_HANDLE_TO_FD returned negative fd {}", arg.fd);
        }
        Ok(unsafe { OwnedFd::from_raw_fd(arg.fd) })
    }

    /// Signals the timeline at `point`.
    pub fn signal(&self, point: u64) -> anyhow::Result<()> {
        let handle = self.handle;
        let mut arg = DrmSyncobjTimelineArray {
            handles: (&handle as *const u32) as u64,
            points: (&point as *const u64) as u64,
            count_handles: 1,
            flags: 0,
        };
        unsafe { drm_syncobj_timeline_signal(self.drm_fd.as_raw_fd(), &mut arg) }
            .context("DRM_IOCTL_SYNCOBJ_TIMELINE_SIGNAL failed")?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use core::mem::{align_of, size_of};

    use super::*;

    #[test]
    fn syncobj_ioctl_struct_sizes_match_kernel_abi() {
        assert_eq!((size_of::<DrmSyncobjCreate>(), align_of::<DrmSyncobjCreate>()), (8, 4));
        assert_eq!((size_of::<DrmSyncobjDestroy>(), align_of::<DrmSyncobjDestroy>()), (8, 4));
        assert_eq!((size_of::<DrmSyncobjHandle>(), align_of::<DrmSyncobjHandle>()), (24, 8));
        assert_eq!(
            (size_of::<DrmSyncobjTimelineArray>(), align_of::<DrmSyncobjTimelineArray>()),
            (24, 8)
        );
        assert_eq!(
            (size_of::<DrmSyncobjTimelineWait>(), align_of::<DrmSyncobjTimelineWait>()),
            (48, 8)
        );
    }
}
