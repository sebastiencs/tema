use std::{
    ffi::CString,
    time::{SystemTime, UNIX_EPOCH},
};

const DEFAULT_FORMAT: &str = "%H:%M";
const TICK_SAFETY_MARGIN_MS: u64 = 50;

pub fn format_local_time(format: &str) -> String {
    let sanitized = format.replace('\0', "");
    let effective_fmt = if sanitized.is_empty() { DEFAULT_FORMAT } else { sanitized.as_str() };

    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let time_t = secs as libc::time_t;

    // SAFETY: `tm` is a C POD struct initialized to zero before `localtime_r` fills it.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: `time_t` and `tm` are valid pointers for the duration of the call.
    let tm_ptr = unsafe { libc::localtime_r(&time_t, &mut tm) };
    if tm_ptr.is_null() {
        return String::new();
    }

    let c_fmt = CString::new(effective_fmt).expect("interior NULs stripped");
    let mut buf = [0u8; 128];
    // SAFETY: `buf` is 128 writable bytes cast to `libc::c_char`, `c_fmt` is NUL-terminated, and `tm` was initialized by `localtime_r`.
    let len = unsafe {
        libc::strftime(buf.as_mut_ptr().cast::<libc::c_char>(), buf.len(), c_fmt.as_ptr(), &tm)
    };

    if len > 0 {
        return String::from_utf8_lossy(&buf[..len]).into_owned();
    }

    if effective_fmt != DEFAULT_FORMAT {
        let fallback = CString::new(DEFAULT_FORMAT).expect("static format has no NUL");
        // SAFETY: same invariants as above with static fallback format.
        let fallback_len = unsafe {
            libc::strftime(
                buf.as_mut_ptr().cast::<libc::c_char>(),
                buf.len(),
                fallback.as_ptr(),
                &tm,
            )
        };
        if fallback_len > 0 {
            return String::from_utf8_lossy(&buf[..fallback_len]).into_owned();
        }
    }

    String::new()
}

pub fn format_has_seconds(format: &str) -> bool {
    let bytes = format.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'%' {
            i += 1;
            continue;
        }
        i += 1;
        if i >= bytes.len() {
            break;
        }
        if bytes[i] == b'%' {
            i += 1;
            continue;
        }
        while i < bytes.len() {
            match bytes[i] {
                b'-' | b'_' | b'0'..=b'9' | b'^' | b'#' | b'E' | b'O' => i += 1,
                _ => break,
            }
        }
        if i < bytes.len() {
            if matches!(bytes[i], b'S' | b'T' | b'X' | b'r' | b's' | b'c') {
                return true;
            }
            i += 1;
        }
    }
    false
}

pub fn ms_until_next_tick(format: &str) -> u64 {
    let period_ms: u128 = if format_has_seconds(format) { 1_000 } else { 60_000 };
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let remaining_ms = (period_ms - (now_ms % period_ms)) as u64;
    remaining_ms + TICK_SAFETY_MARGIN_MS
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_hh_mm(value: &str) {
        let bytes = value.as_bytes();
        assert_eq!(bytes.len(), 5, "expected HH:MM, got {value:?}");
        assert!(bytes[0].is_ascii_digit() && bytes[1].is_ascii_digit());
        assert_eq!(bytes[2], b':');
        assert!(bytes[3].is_ascii_digit() && bytes[4].is_ascii_digit());
    }

    #[test]
    fn clock_detects_seconds_formats_and_computes_tick_bounds() {
        assert!(!format_has_seconds(""));
        assert!(!format_has_seconds("%H:%M"));
        assert!(!format_has_seconds("%Y-%m-%d %H:%M"));
        assert!(!format_has_seconds("%%S"));
        assert!(!format_has_seconds("%%T"));
        assert!(!format_has_seconds("%EY"));
        assert!(!format_has_seconds("%Oy"));
        assert!(!format_has_seconds("%"));

        assert!(format_has_seconds("%H:%M:%S"));
        assert!(format_has_seconds("%-S"));
        assert!(format_has_seconds("%_S"));
        assert!(format_has_seconds("%02S"));
        assert!(format_has_seconds("%OS"));
        assert!(format_has_seconds("%T"));
        assert!(format_has_seconds("%X"));
        assert!(format_has_seconds("%r"));
        assert!(format_has_seconds("%s"));
        assert!(format_has_seconds("%c"));
        assert!(format_has_seconds("%Ec"));
        assert!(format_has_seconds("%%%S"));

        assert_hh_mm(&format_local_time("%H:%M"));
        assert_hh_mm(&format_local_time(""));
        assert_hh_mm(&format_local_time("%H\0:%M"));
        // Overlong output causes strftime to return 0 and fall back to %H:%M.
        assert_hh_mm(&format_local_time(&"x".repeat(200)));

        let with_seconds = format_local_time("%H:%M:%S");
        assert_eq!(with_seconds.len(), 8, "got {with_seconds:?}");
        assert_eq!(with_seconds.as_bytes()[2], b':');
        assert_eq!(with_seconds.as_bytes()[5], b':');

        let minute_tick = ms_until_next_tick("%H:%M");
        assert!((51..=60_050).contains(&minute_tick), "minute tick out of bounds: {minute_tick}");

        let second_tick = ms_until_next_tick("%-S");
        assert!((51..=1_050).contains(&second_tick), "second tick out of bounds: {second_tick}");
    }
}
