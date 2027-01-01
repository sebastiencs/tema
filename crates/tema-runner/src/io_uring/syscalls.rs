use std::{os::unix::io::RawFd, ptr::NonNull};

use libc::{c_void, off_t, syscall};

use super::types::{
    io_uring_params, EnterFlags, IoUringFd, SYS_IO_URING_ENTER, SYS_IO_URING_REGISTER,
    SYS_IO_URING_SETUP,
};

pub(super) fn io_uring_setup(
    entries: u32,
    params: &mut io_uring_params,
) -> std::io::Result<IoUringFd> {
    let fd = unsafe {
        // int io_uring_setup(u32 entries, struct io_uring_params *p);
        syscall(SYS_IO_URING_SETUP, entries, params as *mut io_uring_params)
    };

    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }

    Ok(IoUringFd(fd as RawFd))
}

pub(super) fn io_uring_enter(
    fd: &IoUringFd,
    to_submit: u32,
    min_complete: u32,
    flags: EnterFlags,
) -> std::io::Result<i32> {
    loop {
        let res = unsafe {
            // int io_uring_enter(unsigned int fd, unsigned int to_submit,
            //                    unsigned int min_complete, unsigned int flags,
            //                    sigset_t *sig);
            syscall(
                SYS_IO_URING_ENTER,
                fd.0,
                to_submit,
                min_complete,
                flags.bits(),
                std::ptr::null_mut::<()>(),
            ) as i32
        };

        if res < 0 {
            let err = std::io::Error::last_os_error();
            if matches!(err.raw_os_error(), Some(libc::EAGAIN | libc::EINTR)) {
                continue;
            }
            return Err(err);
        }

        return Ok(res);
    }
}

/// Like [`io_uring_enter`], but bounds `GETEVENTS` waiting to `timeout` via
/// `IORING_ENTER_EXT_ARG`. Returns `Ok(false)` on `ETIME`.
pub(super) fn io_uring_enter_timeout(
    fd: &IoUringFd,
    to_submit: u32,
    min_complete: u32,
    flags: EnterFlags,
    timeout: std::time::Duration,
) -> std::io::Result<bool> {
    let ts = super::types::timespec {
        tv_sec: timeout.as_secs().min(i64::MAX as u64) as i64,
        tv_nsec: i64::from(timeout.subsec_nanos()),
    };
    let arg = super::types::io_uring_getevents_arg {
        sigmask: 0,
        sigmask_sz: 0,
        pad: 0,
        ts: (&ts as *const super::types::timespec) as u64,
    };
    let ext_flags = (flags | EnterFlags::IORING_ENTER_EXT_ARG).bits();
    let arg_size = std::mem::size_of::<super::types::io_uring_getevents_arg>();

    loop {
        let res = unsafe {
            syscall(
                SYS_IO_URING_ENTER,
                fd.0,
                to_submit,
                min_complete,
                ext_flags,
                (&arg as *const super::types::io_uring_getevents_arg) as *const libc::c_void,
                arg_size,
            ) as i32
        };

        if res < 0 {
            let err = std::io::Error::last_os_error();
            match err.raw_os_error() {
                Some(libc::EAGAIN | libc::EINTR) => continue,
                Some(libc::ETIME) => return Ok(false),
                _ => return Err(err),
            }
        }

        return Ok(true);
    }
}

pub(super) fn io_uring_register(
    fd: &IoUringFd,
    opcode: u32,
    arg: *const (),
    nr_args: u32,
) -> std::io::Result<()> {
    let res = unsafe {
        // int io_uring_register(unsigned int fd, unsigned int opcode,
        //                       void *arg, unsigned int nr_args);
        syscall(SYS_IO_URING_REGISTER, fd.0, opcode, arg, nr_args) as isize
    };

    if res < 0 {
        return Err(std::io::Error::last_os_error());
    }

    Ok(())
}

pub(super) fn mmap<T>(
    io_uring_fd: &IoUringFd,
    length: u32,
    offset: off_t,
) -> std::io::Result<NonNull<T>> {
    let ptr = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            length as usize,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED | libc::MAP_POPULATE,
            io_uring_fd.0,
            offset,
        )
    };

    if ptr == libc::MAP_FAILED {
        return Err(std::io::Error::last_os_error());
    }

    Ok(NonNull::new(ptr as *mut _).unwrap())
}

pub(super) fn munmap<T>(ptr: NonNull<T>, size: u32) -> std::io::Result<()> {
    let res = unsafe { libc::munmap(ptr.as_ptr() as *mut c_void, size as usize) };

    if res == -1 {
        return Err(std::io::Error::last_os_error());
    }

    Ok(())
}
