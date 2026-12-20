//! Async-signal-safe `SIGBUS` recovery for client SHM pool mappings.
//!
//! When a client truncates a mapped SHM file (or maps more bytes than the file contains),
//! reading or writing past EOF raises `SIGBUS` with `BUS_ADRERR`. The handler checks whether
//! the faulting address falls inside a registered `SharedMemory` range, replaces the mapping
//! with anonymous zero pages, marks the pool as faulted, and lets the compositor disconnect
//! the client cleanly on its next pool request or surface commit.

use std::{
    ptr,
    sync::{
        atomic::{AtomicBool, AtomicPtr, AtomicUsize, Ordering},
        Mutex, MutexGuard, OnceLock, PoisonError,
    },
};

/// Host page size, initialized once in `install()` so `on_sigbus` never calls `sysconf`.
static PAGE_SIZE: AtomicUsize = AtomicUsize::new(4096);
static HEAD: AtomicPtr<Mapping> = AtomicPtr::new(ptr::null_mut());
static FREE: Mutex<Vec<&'static Mapping>> = Mutex::new(Vec::new());

#[derive(Debug)]
pub(crate) struct Mapping {
    /// Odd while `start` and `len` are being rewritten (seqlock counter).
    seq: AtomicUsize,
    start: AtomicUsize,
    /// Zero while the node is unused.
    len: AtomicUsize,
    faulted: AtomicBool,
    next: AtomicPtr<Mapping>,
}

impl Mapping {
    pub(crate) fn faulted(&self) -> bool {
        self.faulted.load(Ordering::Acquire)
    }
}

fn lock_free() -> MutexGuard<'static, Vec<&'static Mapping>> {
    FREE.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn register(start: usize, len: usize) -> &'static Mapping {
    let mut free = lock_free();
    let node = match free.pop() {
        Some(node) => node,
        None => {
            let next = HEAD.load(Ordering::Acquire);
            let node: &'static Mapping = Box::leak(Box::new(Mapping {
                seq: AtomicUsize::new(0),
                start: AtomicUsize::new(0),
                len: AtomicUsize::new(0),
                faulted: AtomicBool::new(false),
                next: AtomicPtr::new(next),
            }));
            HEAD.store(ptr::from_ref(node).cast_mut(), Ordering::Release);
            node
        }
    };

    node.seq.fetch_add(1, Ordering::Relaxed);
    std::sync::atomic::fence(Ordering::Release);
    node.faulted.store(false, Ordering::Relaxed);
    node.start.store(start, Ordering::Relaxed);
    node.len.store(len, Ordering::Relaxed);
    node.seq.fetch_add(1, Ordering::Release);

    node
}

pub(crate) fn unregister(node: &'static Mapping) {
    let mut free = lock_free();
    node.seq.fetch_add(1, Ordering::Relaxed);
    std::sync::atomic::fence(Ordering::Release);
    node.len.store(0, Ordering::Relaxed);
    node.seq.fetch_add(1, Ordering::Release);
    free.push(node);
}

pub(crate) fn install() -> std::io::Result<()> {
    static INSTALL: OnceLock<Result<(), i32>> = OnceLock::new();
    let result = INSTALL.get_or_init(|| {
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        if page > 0 && (page as usize).is_power_of_two() {
            PAGE_SIZE.store(page as usize, Ordering::Relaxed);
        }
        let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
        action.sa_flags = libc::SA_SIGINFO;
        action.sa_sigaction = on_sigbus as *const () as usize;
        if unsafe { libc::sigemptyset(&mut action.sa_mask) } != 0 {
            return Err(std::io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::EINVAL));
        }
        if unsafe { libc::sigaction(libc::SIGBUS, &action, ptr::null_mut()) } != 0 {
            return Err(std::io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::EINVAL));
        }
        Ok(())
    });
    result.map_err(std::io::Error::from_raw_os_error)
}

extern "C" fn on_sigbus(
    _signal: libc::c_int,
    info: *mut libc::siginfo_t,
    _context: *mut libc::c_void,
) {
    unsafe {
        let errno = *libc::__errno_location();
        if !info.is_null() && (*info).si_code == libc::BUS_ADRERR {
            let addr = (*info).si_addr() as usize;
            let mut node = HEAD.load(Ordering::Acquire);
            while let Some(mapping) = node.as_ref() {
                let seq = mapping.seq.load(Ordering::Acquire);
                if seq % 2 == 0 {
                    let start = mapping.start.load(Ordering::Relaxed);
                    let len = mapping.len.load(Ordering::Relaxed);
                    std::sync::atomic::fence(Ordering::Acquire);
                    if mapping.seq.load(Ordering::Relaxed) == seq
                        && addr >= start
                        && addr - start < len
                    {
                        let flags = libc::MAP_FIXED
                            | libc::MAP_PRIVATE
                            | libc::MAP_ANONYMOUS
                            | libc::MAP_NORESERVE;
                        let mut replaced = libc::mmap(
                            start as *mut libc::c_void,
                            len,
                            libc::PROT_READ | libc::PROT_WRITE,
                            flags,
                            -1,
                            0,
                        );
                        if replaced == libc::MAP_FAILED {
                            // Under strict overcommit, fall back to replacing only the faulting page.
                            let page = PAGE_SIZE.load(Ordering::Relaxed);
                            let page_start = addr & !(page - 1);
                            replaced = libc::mmap(
                                page_start as *mut libc::c_void,
                                page,
                                libc::PROT_READ | libc::PROT_WRITE,
                                flags,
                                -1,
                                0,
                            );
                        }
                        if replaced == libc::MAP_FAILED {
                            break;
                        }
                        mapping.faulted.store(true, Ordering::Release);
                        *libc::__errno_location() = errno;
                        return;
                    }
                }
                node = mapping.next.load(Ordering::Acquire);
            }
        }
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = libc::SIG_DFL;
        libc::sigemptyset(&mut action.sa_mask);
        libc::sigaction(libc::SIGBUS, &action, ptr::null_mut());
        libc::raise(libc::SIGBUS);
    }
}

#[cfg(test)]
mod tests {
    use std::{
        os::fd::{AsRawFd, FromRawFd, OwnedFd},
        ptr,
        sync::atomic::Ordering,
    };

    use {
        super::PAGE_SIZE,
        crate::{
            buffer_content::BufferContent, drm::ARGB8888,
            wayland_objects::wl_shm_pool::SharedMemory,
        },
    };

    fn create_memfd(bytes: &[u8], flags: libc::c_uint) -> OwnedFd {
        let raw_fd = unsafe { libc::memfd_create(c"shm-sigbus-test".as_ptr(), flags) };
        assert!(raw_fd >= 0, "memfd_create failed: {}", std::io::Error::last_os_error());
        let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
        if !bytes.is_empty() {
            let trunc = unsafe { libc::ftruncate(fd.as_raw_fd(), bytes.len() as libc::off_t) };
            assert_eq!(trunc, 0, "ftruncate failed: {}", std::io::Error::last_os_error());
            let mut written = 0;
            while written < bytes.len() {
                let n = unsafe {
                    libc::write(
                        fd.as_raw_fd(),
                        bytes[written..].as_ptr().cast(),
                        bytes.len() - written,
                    )
                };
                assert!(n > 0, "write failed: {}", std::io::Error::last_os_error());
                written += n as usize;
            }
        }
        fd
    }

    #[test]
    fn reading_a_truncated_pool_yields_zeroes_and_flags_the_pool() {
        super::install().unwrap();
        let page = PAGE_SIZE.load(Ordering::Relaxed);
        let fd = create_memfd(&[], libc::MFD_CLOEXEC);
        let mem = SharedMemory::try_mmap(fd.as_raw_fd(), page).unwrap();
        assert!(!mem.faulted());

        assert_eq!(mem.bytes_at(0, 16), &[0u8; 16]);
        assert!(mem.faulted());
    }

    #[test]
    fn a_pool_larger_than_its_file_faults_only_past_the_end() {
        super::install().unwrap();
        let page = PAGE_SIZE.load(Ordering::Relaxed);
        let backing = vec![0x5au8; page];
        let fd = create_memfd(&backing, libc::MFD_CLOEXEC);
        let mem = SharedMemory::try_mmap(fd.as_raw_fd(), 2 * page).unwrap();

        assert_eq!(mem.bytes_at(0, 16), &[0x5au8; 16]);
        assert!(!mem.faulted());

        assert_eq!(mem.bytes_at(page, 16), &[0u8; 16]);
        assert!(mem.faulted());
    }

    #[test]
    fn a_capture_write_into_a_truncated_pool_does_not_crash() {
        super::install().unwrap();
        let page = PAGE_SIZE.load(Ordering::Relaxed);
        let fd = create_memfd(&[], libc::MFD_CLOEXEC);
        let mem = SharedMemory::try_mmap(fd.as_raw_fd(), page).unwrap();
        let content = BufferContent::new_shm(0, 2, 2, 8, ARGB8888, mem).unwrap();
        let capture = content.begin_capture_write(2, 2).unwrap();
        let src = vec![0xabu8; 16];

        capture.write_top_left(&src, 8).unwrap();
        assert!(content.shm_faulted());
    }

    #[test]
    fn a_fault_in_one_pool_leaves_other_pools_alone() {
        super::install().unwrap();
        let page = PAGE_SIZE.load(Ordering::Relaxed);
        let truncated_fd = create_memfd(&[], libc::MFD_CLOEXEC);
        let valid_fd = create_memfd(&vec![0x77u8; page], libc::MFD_CLOEXEC);
        let pool_a = SharedMemory::try_mmap(truncated_fd.as_raw_fd(), page).unwrap();
        let pool_b = SharedMemory::try_mmap(valid_fd.as_raw_fd(), page).unwrap();

        assert_eq!(pool_a.bytes_at(0, 8), &[0u8; 8]);
        assert!(pool_a.faulted());
        assert!(!pool_b.faulted());
        assert_eq!(pool_b.bytes_at(0, 8), &[0x77u8; 8]);
        assert!(!pool_b.faulted());
    }

    #[test]
    fn a_remapped_range_starts_out_unfaulted() {
        super::install().unwrap();
        let page = PAGE_SIZE.load(Ordering::Relaxed);
        let truncated_fd = create_memfd(&[], libc::MFD_CLOEXEC);
        let first = SharedMemory::try_mmap(truncated_fd.as_raw_fd(), page).unwrap();
        assert_eq!(first.bytes_at(0, 4), &[0u8; 4]);
        assert!(first.faulted());
        drop(first);

        let valid_fd = create_memfd(&vec![0x33u8; page], libc::MFD_CLOEXEC);
        let second = SharedMemory::try_mmap(valid_fd.as_raw_fd(), page).unwrap();
        assert!(!second.faulted());
        assert_eq!(second.bytes_at(0, 4), &[0x33u8; 4]);
        assert!(!second.faulted());
    }

    #[test]
    fn a_shrink_sealed_memfd_large_enough_skips_registration() {
        super::install().unwrap();
        let page = PAGE_SIZE.load(Ordering::Relaxed);
        let fd = create_memfd(&vec![0x11u8; page], libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING);
        let seal_res =
            unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_ADD_SEALS, libc::F_SEAL_SHRINK) };
        assert_eq!(seal_res, 0, "F_ADD_SEALS failed: {}", std::io::Error::last_os_error());

        let mem = SharedMemory::try_mmap(fd.as_raw_fd(), page).unwrap();
        assert!(!mem.is_registered_for_sigbus());
        assert!(!mem.faulted());
        assert_eq!(mem.bytes_at(0, 4), &[0x11u8; 4]);
    }

    #[test]
    fn a_shrink_sealed_memfd_smaller_than_pool_is_still_registered() {
        super::install().unwrap();
        let page = PAGE_SIZE.load(Ordering::Relaxed);
        let fd = create_memfd(&vec![0x22u8; page], libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING);
        let seal_res =
            unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_ADD_SEALS, libc::F_SEAL_SHRINK) };
        assert_eq!(seal_res, 0, "F_ADD_SEALS failed: {}", std::io::Error::last_os_error());

        let mem = SharedMemory::try_mmap(fd.as_raw_fd(), 2 * page).unwrap();
        assert!(mem.is_registered_for_sigbus());
        assert_eq!(mem.bytes_at(0, 4), &[0x22u8; 4]);
        assert!(!mem.faulted());
        assert_eq!(mem.bytes_at(page, 16), &[0u8; 16]);
        assert!(mem.faulted());
    }

    #[test]
    fn a_fault_outside_every_pool_still_kills_the_process() {
        super::install().unwrap();
        let page = PAGE_SIZE.load(Ordering::Relaxed);
        let fd = create_memfd(&[], libc::MFD_CLOEXEC);

        let pid = unsafe { libc::fork() };
        assert!(pid >= 0, "fork failed: {}", std::io::Error::last_os_error());
        if pid == 0 {
            unsafe {
                let zero = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
                libc::setrlimit(libc::RLIMIT_CORE, &zero);
                let mapped = libc::mmap(
                    ptr::null_mut(),
                    page,
                    libc::PROT_READ,
                    libc::MAP_SHARED,
                    fd.as_raw_fd(),
                    0,
                );
                if mapped == libc::MAP_FAILED {
                    libc::_exit(1);
                }
                let _ = ptr::read_volatile(mapped.cast::<u8>());
                libc::_exit(2);
            }
        }

        let mut status: libc::c_int = 0;
        let waited = loop {
            let res = unsafe { libc::waitpid(pid, &mut status, 0) };
            if res < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            break res;
        };
        assert_eq!(waited, pid);
        assert!(
            libc::WIFSIGNALED(status),
            "expected child to be killed by signal, status={status}"
        );
        assert_eq!(libc::WTERMSIG(status), libc::SIGBUS);
    }
}
