use std::{
    collections::HashMap,
    os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
    process::Child,
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex, OnceLock,
    },
};

struct TrackedChild {
    _pidfd: OwnedFd,
    child: Child,
}

/// Process-wide detached child reaper backed by a single `epoll` fd (`EPOLL_CLOEXEC`) + `pidfd_open`.
pub struct DetachedReaper {
    epoll_fd: Option<OwnedFd>,
    children: Mutex<HashMap<u64, TrackedChild>>,
    next_token: AtomicU64,
}

static GLOBAL_REAPER: OnceLock<DetachedReaper> = OnceLock::new();

/// Process-wide detached child reaper backed by a single `epoll` fd (`EPOLL_CLOEXEC`) + `pidfd_open`.
pub fn global() -> &'static DetachedReaper {
    GLOBAL_REAPER.get_or_init(DetachedReaper::new)
}

impl Default for DetachedReaper {
    fn default() -> Self {
        Self::new()
    }
}

impl DetachedReaper {
    pub fn new() -> Self {
        // SAFETY: `epoll_create1(EPOLL_CLOEXEC)` takes flags only and returns a new fd or -1.
        let fd = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
        let epoll_fd = if fd >= 0 {
            // SAFETY: `fd` is a newly created valid file descriptor owned by this struct.
            Some(unsafe { OwnedFd::from_raw_fd(fd) })
        } else {
            let err = std::io::Error::last_os_error();
            log::warn!("DetachedReaper epoll_create1 failed: {err}; falling back to wait threads");
            None
        };
        Self {
            epoll_fd,
            children: Mutex::new(HashMap::new()),
            next_token: AtomicU64::new(1),
        }
    }

    /// Pollable `epoll` fd (`POLLIN` fires when any registered child exits).
    pub fn poll_fd(&self) -> Option<RawFd> {
        self.epoll_fd.as_ref().map(|fd| fd.as_raw_fd())
    }

    /// Register a detached child for non-blocking event-driven reaping.
    /// Safe to call from any thread. If the child already exited, reaps immediately.
    /// Falls back to a wait thread only if `epoll`/`pidfd_open` fails (e.g. `ENOSYS`/`EMFILE`).
    pub fn register(&self, mut child: Child) {
        if let Ok(Some(_)) = child.try_wait() {
            return;
        }
        let Some(epfd) = self.poll_fd() else {
            fallback_wait_thread(child);
            return;
        };

        let pid = child.id() as libc::pid_t;
        // SAFETY: `SYS_pidfd_open` takes `(pid_t, unsigned int flags)`. On Linux it sets `O_CLOEXEC`.
        let pidfd_res = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0 as libc::c_uint) };
        if pidfd_res < 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::ESRCH) {
                let _ = child.try_wait();
                return;
            }
            log::debug!("pidfd_open failed for pid {pid}: {err}; falling back to wait thread");
            fallback_wait_thread(child);
            return;
        }

        // SAFETY: `pidfd_res >= 0` is a newly opened pidfd owned by this scope.
        let pidfd = unsafe { OwnedFd::from_raw_fd(pidfd_res as RawFd) };
        let raw_pidfd = pidfd.as_raw_fd();
        let token = self.next_token.fetch_add(1, Ordering::Relaxed);

        let mut map = self.children.lock().unwrap_or_else(|e| e.into_inner());
        map.insert(token, TrackedChild { _pidfd: pidfd, child });

        let mut ev = libc::epoll_event { events: libc::EPOLLIN as u32, u64: token };
        // SAFETY: `epfd` and `raw_pidfd` are valid open fds and `ev` points to initialized memory.
        let ctl_res = unsafe { libc::epoll_ctl(epfd, libc::EPOLL_CTL_ADD, raw_pidfd, &mut ev) };
        if ctl_res < 0 {
            let err = std::io::Error::last_os_error();
            let recovered = map.remove(&token);
            drop(map);
            log::debug!("epoll_ctl ADD failed for pid {pid}: {err}; falling back to wait thread");
            if let Some(tracked) = recovered {
                fallback_wait_thread(tracked.child);
            }
        }
    }

    /// Non-blocking drain of all ready exited children via `epoll_wait(timeout=0)` + `Child::try_wait()`.
    /// Returns the number of children reaped.
    pub fn reap_ready(&self) -> usize {
        let Some(epfd) = self.poll_fd() else {
            return 0;
        };

        let mut events = [libc::epoll_event { events: 0, u64: 0 }; 16];
        let mut reaped = 0usize;

        loop {
            // SAFETY: `epfd` is valid and `events` has `events.len()` writable elements.
            let n = unsafe {
                libc::epoll_wait(epfd, events.as_mut_ptr(), events.len() as libc::c_int, 0)
            };
            if n < 0 {
                if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                break;
            }
            if n == 0 {
                break;
            }

            let count = n as usize;
            let mut removed_in_batch = 0usize;
            let mut map = self.children.lock().unwrap_or_else(|e| e.into_inner());
            for ev in &events[..count] {
                let token = ev.u64;
                let should_remove = if let Some(tracked) = map.get_mut(&token) {
                    match tracked.child.try_wait() {
                        Ok(Some(_)) | Err(_) => true,
                        Ok(None) => false,
                    }
                } else {
                    false
                };
                if should_remove {
                    map.remove(&token);
                    reaped += 1;
                    removed_in_batch += 1;
                }
            }
            drop(map);

            if removed_in_batch == 0 || count < events.len() {
                break;
            }
        }

        reaped
    }

    /// Test/diagnostic count of currently tracked children.
    pub fn tracked_count(&self) -> usize {
        self.children
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }
}

fn fallback_wait_thread(mut child: Child) {
    if let Err(err) = std::thread::Builder::new()
        .name("tema-reap-fallback".into())
        .spawn(move || {
            if let Err(err) = child.wait() {
                log::debug!("fallback child wait failed: {err}");
            }
        })
    {
        log::debug!("failed to spawn fallback reaper thread: {err}");
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        nix::poll::{poll, PollFd, PollFlags, PollTimeout},
        std::{
            os::fd::BorrowedFd,
            process::{Command, Stdio},
            sync::Arc,
            time::{Duration, Instant},
        },
    };

    fn wait_for_reaper_poll(reaper: &DetachedReaper, timeout_ms: u16) -> bool {
        let Some(raw_fd) = reaper.poll_fd() else {
            return false;
        };
        // SAFETY: `raw_fd` remains valid for the lifetime of `reaper`.
        let borrowed = unsafe { BorrowedFd::borrow_raw(raw_fd) };
        let mut pfd = [PollFd::new(borrowed, PollFlags::POLLIN)];
        matches!(poll(&mut pfd, PollTimeout::from(timeout_ms)), Ok(n) if n > 0)
    }

    #[test]
    fn reaper_tracks_and_reaps_short_lived_child_via_epoll() {
        let reaper = DetachedReaper::new();
        assert!(reaper.poll_fd().is_some());

        let mut child = Command::new("sh")
            .args(["-c", "read _"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn piped sh child");
        let stdin = child.stdin.take().expect("piped stdin");

        reaper.register(child);
        assert_eq!(reaper.tracked_count(), 1);
        assert_eq!(reaper.reap_ready(), 0);

        drop(stdin);
        assert!(wait_for_reaper_poll(&reaper, 2000), "epoll fd did not signal child exit");
        assert_eq!(reaper.reap_ready(), 1);
        assert_eq!(reaper.tracked_count(), 0);
        assert_eq!(reaper.reap_ready(), 0);
    }

    #[test]
    fn reaper_handles_already_exited_child_without_leaking() {
        let reaper = DetachedReaper::new();
        let child = Command::new("sh")
            .args(["-c", "exit 0"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn short-lived child");

        let stat_path = format!("/proc/{}/stat", child.id());
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if let Ok(stat) = std::fs::read_to_string(&stat_path) {
                if stat
                    .rsplit_once(") ")
                    .is_some_and(|(_, rest)| rest.starts_with('Z'))
                {
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        }

        reaper.register(child);
        assert_eq!(reaper.tracked_count(), 0);
        assert_eq!(reaper.reap_ready(), 0);
    }

    #[test]
    fn reaper_reaps_multiple_concurrent_children_from_worker_thread() {
        let reaper = Arc::new(DetachedReaper::new());
        let worker_reaper = Arc::clone(&reaper);

        let stdins = std::thread::spawn(move || {
            let mut pipes = Vec::with_capacity(8);
            for _ in 0..8 {
                let mut child = Command::new("sh")
                    .args(["-c", "read _"])
                    .stdin(Stdio::piped())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .expect("spawn piped sh child");
                let stdin = child.stdin.take().expect("piped stdin");
                worker_reaper.register(child);
                pipes.push(stdin);
            }
            pipes
        })
        .join()
        .expect("worker thread panicked");

        assert_eq!(reaper.tracked_count(), 8);
        drop(stdins);

        let mut total_reaped = 0usize;
        let deadline = Instant::now() + Duration::from_secs(3);
        while total_reaped < 8 && Instant::now() < deadline {
            if wait_for_reaper_poll(&reaper, 200) {
                total_reaped += reaper.reap_ready();
            }
        }

        assert_eq!(total_reaped, 8);
        assert_eq!(reaper.tracked_count(), 0);
    }
}
