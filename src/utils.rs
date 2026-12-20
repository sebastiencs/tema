pub fn is_x11() -> bool {
    std::env::var("DISPLAY").is_ok()
}

pub fn ptr_or_null_mut<T>(v: &mut [T]) -> *mut T {
    if v.is_empty() {
        std::ptr::null_mut()
    } else {
        v.as_mut_ptr()
    }
}

pub fn ptr_or_null<T>(v: &[T]) -> *const T {
    if v.is_empty() {
        std::ptr::null()
    } else {
        v.as_ptr()
    }
}

pub fn strip_type_name(s: &str) -> &str {
    let index = s.rfind("::").map(|i| i + 2).unwrap_or(0);
    s.get(index..).unwrap()
}

pub trait MemHelper {
    fn take(&mut self) -> Self
    where
        Self: Default,
    {
        std::mem::take(self)
    }
    fn replace(&mut self, value: Self) -> Self
    where
        Self: Sized,
    {
        std::mem::replace(self, value)
    }
}
impl<T> MemHelper for T where T: Default {}

pub(crate) fn timespec_to_usec(ts: libc::timespec) -> u64 {
    if ts.tv_sec < 0 || ts.tv_nsec < 0 {
        return 0;
    }
    (ts.tv_sec as u64)
        .saturating_mul(1_000_000)
        .saturating_add((ts.tv_nsec as u64) / 1_000)
}

pub(crate) fn timespec_to_wrapping_msec(ts: libc::timespec) -> u32 {
    if ts.tv_sec < 0 || ts.tv_nsec < 0 {
        return 0;
    }
    let millis = (ts.tv_sec as u64)
        .wrapping_mul(1_000)
        .wrapping_add((ts.tv_nsec as u64) / 1_000_000);
    millis as u32
}

pub(crate) fn monotonic_time_usec() -> u64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) } != 0 {
        return 0;
    }
    timespec_to_usec(ts)
}

/// CLOCK_MONOTONIC milliseconds truncated modulo 2^32 (Wayland wire timebase).
pub(crate) fn monotonic_time_msec() -> u32 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) } != 0 {
        return 0;
    }
    timespec_to_wrapping_msec(ts)
}

#[cfg(test)]
mod tests {
    use super::timespec_to_wrapping_msec;

    #[test]
    fn timespec_to_wrapping_msec_wraps_past_u32_max() {
        assert_eq!(
            timespec_to_wrapping_msec(libc::timespec { tv_sec: 4_294_967, tv_nsec: 295_000_000 }),
            u32::MAX
        );
        assert_eq!(
            timespec_to_wrapping_msec(libc::timespec { tv_sec: 4_294_967, tv_nsec: 296_000_000 }),
            0
        );
        assert_eq!(
            timespec_to_wrapping_msec(libc::timespec { tv_sec: 5_000_000, tv_nsec: 0 }),
            5_000_000_000u64 as u32
        );
        assert_eq!(timespec_to_wrapping_msec(libc::timespec { tv_sec: -1, tv_nsec: 0 }), 0);
        assert_eq!(timespec_to_wrapping_msec(libc::timespec { tv_sec: 1, tv_nsec: -1 }), 0);
    }
}
