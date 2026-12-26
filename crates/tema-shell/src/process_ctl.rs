use std::{
    fmt,
    os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
};

use crate::telemetry::parse_proc_pid_stat_full;

/// Signal supported by the process control backend.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProcessSignal {
    Terminate, // SIGTERM
    Kill,      // SIGKILL
    Stop,      // SIGSTOP
    Continue,  // SIGCONT
}

impl ProcessSignal {
    fn as_raw(self) -> libc::c_int {
        match self {
            Self::Terminate => libc::SIGTERM,
            Self::Kill => libc::SIGKILL,
            Self::Stop => libc::SIGSTOP,
            Self::Continue => libc::SIGCONT,
        }
    }
}

/// Errors returned by PID-reuse-safe process control operations.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ProcessControlError {
    PermissionDenied,
    NotFound,
    PidReused,
    InvalidNice(i32),
    Os(String),
}

impl fmt::Display for ProcessControlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PermissionDenied => write!(f, "permission denied"),
            Self::NotFound => write!(f, "process not found"),
            Self::PidReused => write!(f, "process ID was reused by another process"),
            Self::InvalidNice(nice) => write!(f, "invalid nice value {nice} (expected -20..=19)"),
            Self::Os(msg) => write!(f, "OS error: {msg}"),
        }
    }
}

impl std::error::Error for ProcessControlError {}

/// Target identity captured when the user selects a process or opens a confirmation modal.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProcessTarget {
    pub pid: u32,
    pub starttime: u64,
    pub name: String,
}

fn validate_pid(pid: u32) -> Result<libc::pid_t, ProcessControlError> {
    if pid == 0 || pid > i32::MAX as u32 {
        return Err(ProcessControlError::NotFound);
    }
    Ok(pid as libc::pid_t)
}

fn map_os_error(err: std::io::Error) -> ProcessControlError {
    match err.raw_os_error() {
        Some(libc::EPERM | libc::EACCES) => ProcessControlError::PermissionDenied,
        Some(libc::ENOENT | libc::ESRCH) => ProcessControlError::NotFound,
        _ => match err.kind() {
            std::io::ErrorKind::PermissionDenied => ProcessControlError::PermissionDenied,
            std::io::ErrorKind::NotFound => ProcessControlError::NotFound,
            _ => ProcessControlError::Os(err.to_string()),
        },
    }
}

fn send_via_kill(
    target: &ProcessTarget,
    raw_pid: libc::pid_t,
    raw_sig: libc::c_int,
) -> Result<(), ProcessControlError> {
    verify_process_starttime(target.pid, target.starttime)?;
    // SAFETY: `raw_pid` is validated to `1..=i32::MAX` and `raw_sig` comes from `ProcessSignal`.
    let rc = unsafe { libc::kill(raw_pid, raw_sig) };
    if rc == 0 {
        Ok(())
    } else {
        Err(map_os_error(std::io::Error::last_os_error()))
    }
}

/// Reads `/proc/<pid>/stat` and checks `starttime` matches `expected_starttime`.
pub fn verify_process_starttime(
    pid: u32,
    expected_starttime: u64,
) -> Result<(), ProcessControlError> {
    validate_pid(pid)?;
    let path = format!("/proc/{pid}/stat");
    let content = std::fs::read_to_string(&path).map_err(map_os_error)?;
    let Some(parsed) = parse_proc_pid_stat_full(&content) else {
        return Err(ProcessControlError::NotFound);
    };
    if parsed.starttime == expected_starttime {
        Ok(())
    } else {
        Err(ProcessControlError::PidReused)
    }
}

/// Sends `sig` to `target` after verifying `starttime` matches (never signaling a recycled PID).
/// Uses `SYS_pidfd_open` + `SYS_pidfd_send_signal` when available, falling back to `libc::kill`.
pub fn send_process_signal(
    target: &ProcessTarget,
    sig: ProcessSignal,
) -> Result<(), ProcessControlError> {
    let raw_pid = validate_pid(target.pid)?;
    let raw_sig = sig.as_raw();

    // SAFETY: `SYS_pidfd_open` takes `(pid_t, unsigned int flags)`.
    let fd_res = unsafe { libc::syscall(libc::SYS_pidfd_open, raw_pid, 0 as libc::c_uint) };
    if fd_res < 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ENOSYS) {
            return send_via_kill(target, raw_pid, raw_sig);
        }
        return Err(map_os_error(err));
    }

    // SAFETY: `fd_res >= 0` is a newly opened file descriptor owned by this scope.
    let pidfd = unsafe { OwnedFd::from_raw_fd(fd_res as RawFd) };
    verify_process_starttime(target.pid, target.starttime)?;

    // SAFETY: `pidfd` is a valid open pidfd and `info` is null per `pidfd_send_signal(2)`.
    let sig_res = unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            pidfd.as_raw_fd() as libc::c_int,
            raw_sig,
            std::ptr::null::<libc::siginfo_t>(),
            0 as libc::c_uint,
        )
    };
    if sig_res == 0 {
        return Ok(());
    }

    let err = std::io::Error::last_os_error();
    if err.raw_os_error() == Some(libc::ENOSYS) {
        return send_via_kill(target, raw_pid, raw_sig);
    }
    Err(map_os_error(err))
}

/// Sets POSIX niceness (`-20..=19`) on `target` after verifying `starttime` matches.
pub fn set_process_nice(target: &ProcessTarget, nice: i32) -> Result<(), ProcessControlError> {
    let raw_pid = validate_pid(target.pid)?;
    if !(-20..=19).contains(&nice) {
        return Err(ProcessControlError::InvalidNice(nice));
    }
    verify_process_starttime(target.pid, target.starttime)?;

    // SAFETY: `raw_pid` is validated to `1..=i32::MAX` and `nice` is in `-20..=19`.
    let rc = unsafe {
        libc::setpriority(libc::PRIO_PROCESS, raw_pid as libc::id_t, nice as libc::c_int)
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(map_os_error(std::io::Error::last_os_error()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn self_target() -> ProcessTarget {
        let pid = std::process::id();
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).expect("read self stat");
        let parsed = parse_proc_pid_stat_full(&stat).expect("parse self stat");
        ProcessTarget { pid, starttime: parsed.starttime, name: parsed.comm }
    }

    #[test]
    fn verify_process_starttime_matches_self_and_detects_mismatch() {
        let target = self_target();
        assert_eq!(verify_process_starttime(target.pid, target.starttime), Ok(()));
        assert_eq!(
            verify_process_starttime(target.pid, target.starttime.wrapping_add(1)),
            Err(ProcessControlError::PidReused)
        );
        assert_eq!(
            verify_process_starttime(0, target.starttime),
            Err(ProcessControlError::NotFound)
        );
    }

    #[test]
    fn set_process_nice_rejects_out_of_range_values() {
        let mut target = self_target();
        assert_eq!(set_process_nice(&target, -21), Err(ProcessControlError::InvalidNice(-21)));
        assert_eq!(set_process_nice(&target, 20), Err(ProcessControlError::InvalidNice(20)));
        target.starttime = target.starttime.wrapping_add(1);
        assert_eq!(set_process_nice(&target, 0), Err(ProcessControlError::PidReused));
    }

    #[test]
    fn send_process_signal_detects_pid_reuse_before_signaling() {
        let mut target = self_target();
        target.starttime = target.starttime.wrapping_add(1);
        assert_eq!(
            send_process_signal(&target, ProcessSignal::Kill),
            Err(ProcessControlError::PidReused)
        );
    }

    #[test]
    fn send_process_signal_returns_not_found_for_nonexistent_pid() {
        let zero = ProcessTarget { pid: 0, starttime: 1, name: "zero".to_string() };
        assert_eq!(
            send_process_signal(&zero, ProcessSignal::Terminate),
            Err(ProcessControlError::NotFound)
        );

        let over = ProcessTarget { pid: u32::MAX, starttime: 1, name: "over".to_string() };
        assert_eq!(
            send_process_signal(&over, ProcessSignal::Terminate),
            Err(ProcessControlError::NotFound)
        );

        let missing = ProcessTarget {
            pid: i32::MAX as u32,
            starttime: 1,
            name: "missing".to_string(),
        };
        assert_eq!(
            send_process_signal(&missing, ProcessSignal::Terminate),
            Err(ProcessControlError::NotFound)
        );
    }
}
