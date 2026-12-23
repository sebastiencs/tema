use std::{
    io,
    os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd},
};

use crate::kms::{
    abi,
    device::KmsFd,
    types::{SyncobjHandleFlags, SyncobjId, SyncobjWaitFlags},
};

fn timeline_array_args(handles: &[SyncobjId], points: &[u64]) -> io::Result<(u32, u64, u64)> {
    if handles.len() != points.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "syncobj handle and timeline point counts must match",
        ));
    }
    let count_handles = u32::try_from(handles.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "too many syncobj handles"))?;
    let handles_ptr = if handles.is_empty() { 0 } else { handles.as_ptr() as u64 };
    let points_ptr = if points.is_empty() { 0 } else { points.as_ptr() as u64 };
    Ok((count_handles, handles_ptr, points_ptr))
}

impl<'a> KmsFd<'a> {
    pub fn create_syncobj(self, signaled: bool) -> io::Result<SyncobjId> {
        let mut arg = abi::drm_syncobj_create {
            handle: 0,
            flags: if signaled { abi::DRM_SYNCOBJ_CREATE_SIGNALED } else { 0 },
        };
        abi::ioctl_result(unsafe { abi::drm_ioctl_syncobj_create(self.as_raw_fd(), &mut arg) })?;
        SyncobjId::new(arg.handle)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "zero syncobj id"))
    }

    pub fn destroy_syncobj(self, id: SyncobjId) -> io::Result<()> {
        let mut arg = abi::drm_syncobj_destroy { handle: id.raw(), pad: 0 };
        abi::ioctl_result(unsafe { abi::drm_ioctl_syncobj_destroy(self.as_raw_fd(), &mut arg) })
    }

    /// Import a syncobj FD (`flags = 0`), allocating a new `SyncobjId`.
    pub fn fd_to_syncobj(self, fd: BorrowedFd<'_>) -> io::Result<SyncobjId> {
        let mut arg =
            abi::drm_syncobj_handle { handle: 0, flags: 0, fd: fd.as_raw_fd(), pad: 0, point: 0 };
        abi::ioctl_result(unsafe {
            abi::drm_ioctl_syncobj_fd_to_handle(self.as_raw_fd(), &mut arg)
        })?;
        SyncobjId::new(arg.handle)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "zero syncobj id"))
    }

    /// Import a `sync_file` FD (`DRM_SYNCOBJ_FD_TO_HANDLE_FLAGS_IMPORT_SYNC_FILE`)
    /// into an existing `SyncobjId`.
    #[allow(dead_code)]
    pub fn syncobj_import_sync_file(self, id: SyncobjId, fd: BorrowedFd<'_>) -> io::Result<()> {
        let mut arg = abi::drm_syncobj_handle {
            handle: id.raw(),
            flags: abi::DRM_SYNCOBJ_FD_TO_HANDLE_FLAGS_IMPORT_SYNC_FILE,
            fd: fd.as_raw_fd(),
            pad: 0,
            point: 0,
        };
        abi::ioctl_result(unsafe {
            abi::drm_ioctl_syncobj_fd_to_handle(self.as_raw_fd(), &mut arg)
        })
    }

    /// Export a `SyncobjId` to an FD (`SyncobjHandleFlags::empty()` for syncobj FD,
    /// `SyncobjHandleFlags::EXPORT_SYNC_FILE` for a `sync_file` FD).
    pub fn syncobj_to_fd(self, id: SyncobjId, flags: SyncobjHandleFlags) -> io::Result<OwnedFd> {
        let mut arg = abi::drm_syncobj_handle {
            handle: id.raw(),
            flags: flags.bits(),
            fd: -1,
            pad: 0,
            point: 0,
        };
        abi::ioctl_result(unsafe {
            abi::drm_ioctl_syncobj_handle_to_fd(self.as_raw_fd(), &mut arg)
        })?;
        if arg.fd < 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "negative syncobj fd"));
        }
        Ok(unsafe { OwnedFd::from_raw_fd(arg.fd) })
    }

    pub fn syncobj_timeline_signal(self, handles: &[SyncobjId], points: &[u64]) -> io::Result<()> {
        let (count_handles, handles_ptr, points_ptr) = timeline_array_args(handles, points)?;
        let mut arg = abi::drm_syncobj_timeline_array {
            handles: handles_ptr,
            points: points_ptr,
            count_handles,
            flags: 0,
        };
        abi::ioctl_result(unsafe {
            abi::drm_ioctl_syncobj_timeline_signal(self.as_raw_fd(), &mut arg)
        })
    }

    /// Wait on timeline syncobjs. Preserves `ETIME` (timeout) and `EINTR` verbatim.
    /// Returns the `first_signaled` index on success.
    pub fn syncobj_timeline_wait(
        self,
        handles: &[SyncobjId],
        points: &[u64],
        timeout_nsec: i64,
        flags: SyncobjWaitFlags,
    ) -> io::Result<u32> {
        let (count_handles, handles_ptr, points_ptr) = timeline_array_args(handles, points)?;
        let mut arg = abi::drm_syncobj_timeline_wait {
            handles: handles_ptr,
            points: points_ptr,
            timeout_nsec,
            count_handles,
            flags: flags.bits(),
            first_signaled: 0,
            pad: 0,
            deadline_nsec: 0,
        };
        abi::ioctl_result(unsafe {
            abi::drm_ioctl_syncobj_timeline_wait(self.as_raw_fd(), &mut arg)
        })?;
        Ok(arg.first_signaled)
    }

    pub fn syncobj_timeline_transfer(
        self,
        dst: SyncobjId,
        dst_point: u64,
        src: SyncobjId,
        src_point: u64,
        flags: u32,
    ) -> io::Result<()> {
        let mut arg = abi::drm_syncobj_transfer {
            src_handle: src.raw(),
            dst_handle: dst.raw(),
            src_point,
            dst_point,
            flags,
            pad: 0,
        };
        abi::ioctl_result(unsafe { abi::drm_ioctl_syncobj_transfer(self.as_raw_fd(), &mut arg) })
    }

    pub fn syncobj_eventfd(
        self,
        id: SyncobjId,
        point: u64,
        eventfd: BorrowedFd<'_>,
        flags: u32,
    ) -> io::Result<()> {
        let mut arg = abi::drm_syncobj_eventfd {
            handle: id.raw(),
            flags,
            point,
            fd: eventfd.as_raw_fd(),
            pad: 0,
        };
        abi::ioctl_result(unsafe { abi::drm_ioctl_syncobj_eventfd(self.as_raw_fd(), &mut arg) })
    }
}

#[cfg(test)]
mod tests {
    use std::{fs::OpenOptions, os::fd::AsFd};

    use super::*;

    #[test]
    fn timeline_ops_reject_mismatched_handle_and_point_lengths() {
        let stdin = io::stdin();
        let kms = KmsFd::new(&stdin);
        let id = SyncobjId::new(1).unwrap();

        let signal_more_handles = kms.syncobj_timeline_signal(&[id, id], &[1]);
        assert_eq!(signal_more_handles.unwrap_err().kind(), io::ErrorKind::InvalidInput);

        let signal_more_points = kms.syncobj_timeline_signal(&[id], &[1, 2]);
        assert_eq!(signal_more_points.unwrap_err().kind(), io::ErrorKind::InvalidInput);

        let wait_more_handles =
            kms.syncobj_timeline_wait(&[id, id], &[1], 0, SyncobjWaitFlags::empty());
        assert_eq!(wait_more_handles.unwrap_err().kind(), io::ErrorKind::InvalidInput);

        let wait_more_points =
            kms.syncobj_timeline_wait(&[id], &[1, 2], 0, SyncobjWaitFlags::WAIT_ALL);
        assert_eq!(wait_more_points.unwrap_err().kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn render_node_syncobj_timeline_signal_wait_transfer_and_eventfd_round_trip() {
        let Ok(file) = OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/dri/renderD128")
        else {
            return;
        };
        let kms = KmsFd::new(&file);

        let src = kms.create_syncobj(false).expect("create src syncobj");
        let dst = kms.create_syncobj(false).expect("create dst syncobj");

        let unsignaled =
            kms.syncobj_timeline_wait(&[src], &[1], 0, SyncobjWaitFlags::WAIT_FOR_SUBMIT);
        assert_eq!(
            unsignaled.unwrap_err().raw_os_error(),
            Some(libc::ETIME),
            "unsignaled timeline syncobj with WAIT_FOR_SUBMIT must return ETIME"
        );

        kms.syncobj_timeline_signal(&[src], &[1])
            .expect("signal src timeline point 1");
        let first = kms
            .syncobj_timeline_wait(&[src], &[1], 0, SyncobjWaitFlags::empty())
            .expect("wait signaled src point 1");
        assert_eq!(first, 0);

        kms.syncobj_timeline_transfer(dst, 2, src, 1, 0)
            .expect("transfer src point 1 to dst point 2");
        let dst_first = kms
            .syncobj_timeline_wait(&[dst], &[2], 0, SyncobjWaitFlags::empty())
            .expect("wait transferred dst point 2");
        assert_eq!(dst_first, 0);

        // Export point 0 via a binary syncobj (populated via transfer from dst@2) to test
        // EXPORT_SYNC_FILE -> syncobj_import_sync_file -> syncobj_to_fd(empty) -> fd_to_syncobj.
        let tmp = kms
            .create_syncobj(false)
            .expect("create tmp binary syncobj");
        kms.syncobj_timeline_transfer(tmp, 0, dst, 2, 0)
            .expect("transfer dst point 2 to tmp point 0");
        let sync_file = kms
            .syncobj_to_fd(tmp, SyncobjHandleFlags::EXPORT_SYNC_FILE)
            .expect("export sync_file");
        let imported_target = kms.create_syncobj(false).expect("create import target");
        kms.syncobj_import_sync_file(imported_target, sync_file.as_fd())
            .expect("import sync_file into existing syncobj");
        assert_eq!(
            kms.syncobj_timeline_wait(&[imported_target], &[0], 0, SyncobjWaitFlags::empty())
                .expect("wait imported binary syncobj"),
            0
        );

        let syncobj_fd = kms
            .syncobj_to_fd(imported_target, SyncobjHandleFlags::empty())
            .expect("export syncobj fd");
        let duped_syncobj = kms
            .fd_to_syncobj(syncobj_fd.as_fd())
            .expect("import syncobj fd as new handle");
        assert_eq!(
            kms.syncobj_timeline_wait(&[duped_syncobj], &[0], 0, SyncobjWaitFlags::empty())
                .expect("wait duped syncobj"),
            0
        );

        let raw_efd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
        assert!(raw_efd >= 0, "create eventfd");
        let eventfd = unsafe { OwnedFd::from_raw_fd(raw_efd) };
        kms.syncobj_eventfd(dst, 2, eventfd.as_fd(), 0)
            .expect("register syncobj_eventfd on signaled dst point 2");
        let mut counter = 0u64;
        let read_res = unsafe {
            libc::read(
                eventfd.as_raw_fd(),
                (&mut counter as *mut u64).cast::<libc::c_void>(),
                core::mem::size_of::<u64>(),
            )
        };
        assert_eq!(read_res, core::mem::size_of::<u64>() as isize);
        assert!(counter >= 1);

        kms.destroy_syncobj(duped_syncobj)
            .expect("destroy duped_syncobj");
        kms.destroy_syncobj(imported_target)
            .expect("destroy imported_target");
        kms.destroy_syncobj(tmp).expect("destroy tmp");
        kms.destroy_syncobj(dst).expect("destroy dst");
        kms.destroy_syncobj(src).expect("destroy src");
    }
}
