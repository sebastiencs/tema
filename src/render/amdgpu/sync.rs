#![allow(dead_code)]

use std::{
    os::fd::{AsRawFd, BorrowedFd, OwnedFd},
    rc::Rc,
    time::Duration,
};

use super::{
    device::AmdGpuDevice,
    ioctl::{
        is_device_lost_errno, monotonic_deadline_nsec, syncobj_create, syncobj_destroy,
        syncobj_export_sync_file, syncobj_import_sync_file, syncobj_reset, syncobj_signal,
        syncobj_wait, DRM_SYNCOBJ_WAIT_FLAGS_WAIT_ALL, DRM_SYNCOBJ_WAIT_FLAGS_WAIT_FOR_SUBMIT,
    },
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SyncPollStatus {
    Signaled,
    Pending,
    DeviceLost(i32),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SyncWaitError {
    Timeout(String),
    DeviceLost(String),
    Other(String),
}

impl std::fmt::Display for SyncWaitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Timeout(msg) | Self::DeviceLost(msg) | Self::Other(msg) => f.write_str(msg),
        }
    }
}

pub struct SyncObj {
    device: Rc<AmdGpuDevice>,
    handle: u32,
}

impl Drop for SyncObj {
    fn drop(&mut self) {
        if let Err(err) = syncobj_destroy(self.device.raw_fd(), self.handle) {
            log::warn!("failed to destroy syncobj handle={}: {err}", self.handle);
        }
    }
}

impl SyncObj {
    pub fn new(device: &Rc<AmdGpuDevice>, signaled: bool) -> Result<Self, String> {
        let handle = syncobj_create(device.raw_fd(), signaled)?;
        Ok(Self { device: Rc::clone(device), handle })
    }

    pub fn from_sync_file(
        device: &Rc<AmdGpuDevice>,
        sync_file: BorrowedFd<'_>,
    ) -> Result<Self, String> {
        // Wrap the created handle in `Self` before importing so an import error cleans it up.
        let obj = Self::new(device, false)?;
        syncobj_import_sync_file(device.raw_fd(), obj.handle, sync_file.as_raw_fd())?;
        Ok(obj)
    }

    pub fn handle(&self) -> u32 {
        self.handle
    }

    pub fn export_sync_file(&self) -> Result<OwnedFd, String> {
        syncobj_export_sync_file(self.device.raw_fd(), self.handle)
    }

    pub fn poll_status(&self) -> SyncPollStatus {
        match syncobj_wait(self.device.raw_fd(), &[self.handle], 0, DRM_SYNCOBJ_WAIT_FLAGS_WAIT_ALL)
        {
            Ok(()) => SyncPollStatus::Signaled,
            Err(err) => {
                let raw = err.raw_os_error();
                if is_device_lost_errno(raw) {
                    SyncPollStatus::DeviceLost(raw.unwrap_or(libc::ECANCELED))
                } else {
                    // Empty/unsignaled binary syncobj returns EINVAL when WAIT_FOR_SUBMIT is unset.
                    if !matches!(raw, Some(libc::ETIME | libc::EINVAL)) {
                        log::warn!(
                            "DRM_IOCTL_SYNCOBJ_WAIT failed unexpectedly (handle={}): {err}",
                            self.handle
                        );
                    }
                    SyncPollStatus::Pending
                }
            }
        }
    }

    pub fn is_signaled(&self) -> bool {
        matches!(self.poll_status(), SyncPollStatus::Signaled)
    }

    pub fn wait_cpu_typed(&self, timeout: Duration) -> Result<(), SyncWaitError> {
        let deadline = monotonic_deadline_nsec(timeout).map_err(SyncWaitError::Other)?;
        match syncobj_wait(
            self.device.raw_fd(),
            &[self.handle],
            deadline,
            DRM_SYNCOBJ_WAIT_FLAGS_WAIT_ALL | DRM_SYNCOBJ_WAIT_FLAGS_WAIT_FOR_SUBMIT,
        ) {
            Ok(()) => Ok(()),
            Err(err) if err.raw_os_error() == Some(libc::ETIME) => Err(SyncWaitError::Timeout(
                format!("timed out waiting for syncobj handle={} after {:?}", self.handle, timeout),
            )),
            Err(err) if is_device_lost_errno(err.raw_os_error()) => Err(SyncWaitError::DeviceLost(
                format!("DRM_IOCTL_SYNCOBJ_WAIT device lost (handle={}): {err}", self.handle),
            )),
            Err(err) => Err(SyncWaitError::Other(format!(
                "DRM_IOCTL_SYNCOBJ_WAIT failed (handle={}): {err}",
                self.handle
            ))),
        }
    }

    pub fn wait_cpu(&self, timeout: Duration) -> Result<(), String> {
        self.wait_cpu_typed(timeout).map_err(|e| e.to_string())
    }

    pub fn signal_cpu(&self) -> Result<(), String> {
        syncobj_signal(self.device.raw_fd(), &[self.handle])
    }

    pub fn reset(&self) -> Result<(), String> {
        syncobj_reset(self.device.raw_fd(), &[self.handle])
    }
}

#[cfg(test)]
mod tests {
    use std::os::fd::{AsFd, FromRawFd};

    use {super::*, crate::render::amdgpu::open_test_navi31};

    #[test]
    fn live_syncobj_signal_export_import_roundtrip() {
        let Some(dev) = open_test_navi31() else {
            return;
        };

        let signaled = SyncObj::new(&dev, true).expect("create signaled syncobj");
        assert!(signaled.is_signaled());
        signaled
            .wait_cpu(Duration::from_millis(10))
            .expect("wait on signaled syncobj");

        let sync_file = signaled.export_sync_file().expect("export sync_file");
        let imported = SyncObj::from_sync_file(&dev, sync_file.as_fd()).expect("import sync_file");
        assert!(imported.is_signaled());
        imported
            .wait_cpu(Duration::from_millis(10))
            .expect("wait on imported syncobj");

        let unsignaled = SyncObj::new(&dev, false).expect("create unsignaled syncobj");
        assert!(!unsignaled.is_signaled());
        assert!(unsignaled.wait_cpu(Duration::from_millis(1)).is_err());

        unsignaled.signal_cpu().expect("signal_cpu");
        assert!(unsignaled.is_signaled());
        unsignaled
            .wait_cpu(Duration::from_millis(10))
            .expect("wait after signal_cpu");

        unsignaled.reset().expect("reset");
        assert!(!unsignaled.is_signaled());

        // Importing a non-sync_file fd must fail cleanly without leaking the temporary syncobj.
        let mut pipe_fds = [0; 2];
        assert_eq!(unsafe { libc::pipe2(pipe_fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
        let pipe_read = unsafe { OwnedFd::from_raw_fd(pipe_fds[0]) };
        let pipe_write = unsafe { OwnedFd::from_raw_fd(pipe_fds[1]) };
        assert!(SyncObj::from_sync_file(&dev, pipe_read.as_fd()).is_err());
        drop(pipe_write);
    }
}
