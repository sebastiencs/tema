use std::path::Path;

/// `systemd-logind` well-known D-Bus service name.
pub const LOGIN1_DEST: &str = "org.freedesktop.login1";

/// `systemd-logind` Manager object path.
pub const LOGIN1_MANAGER_PATH: &str = "/org/freedesktop/login1";

/// `systemd-logind` Manager D-Bus interface name.
pub const LOGIN1_MANAGER_IFACE: &str = "org.freedesktop.login1.Manager";

/// `systemd-logind` auto-resolved current session object path.
pub const LOGIN1_SESSION_AUTO_PATH: &str = "/org/freedesktop/login1/session/auto";

/// `systemd-logind` Session D-Bus interface name.
pub const LOGIN1_SESSION_IFACE: &str = "org.freedesktop.login1.Session";

/// `power-profiles-daemon` (UPower >= 0.99 / modern) well-known D-Bus service name.
pub const PPD_UPOWER_DEST: &str = "org.freedesktop.UPower.PowerProfiles";

/// `power-profiles-daemon` (UPower) object path.
pub const PPD_UPOWER_PATH: &str = "/org/freedesktop/UPower/PowerProfiles";

/// `power-profiles-daemon` (UPower) D-Bus interface name.
pub const PPD_UPOWER_IFACE: &str = "org.freedesktop.UPower.PowerProfiles";

/// `power-profiles-daemon` (legacy `net.hadess`) well-known D-Bus service name.
pub const PPD_HADESS_DEST: &str = "net.hadess.PowerProfiles";

/// `power-profiles-daemon` (legacy `net.hadess`) object path.
pub const PPD_HADESS_PATH: &str = "/net/hadess/PowerProfiles";

/// `power-profiles-daemon` (legacy `net.hadess`) D-Bus interface name.
pub const PPD_HADESS_IFACE: &str = "net.hadess.PowerProfiles";

/// `systemd-timedated` well-known D-Bus service name.
pub const TIMEDATE1_DEST: &str = "org.freedesktop.timedate1";

/// `systemd-timedated` object path.
pub const TIMEDATE1_PATH: &str = "/org/freedesktop/timedate1";

/// `systemd-timedated` D-Bus interface name.
pub const TIMEDATE1_IFACE: &str = "org.freedesktop.timedate1";

/// Snapshot of `systemd-timedated` (`org.freedesktop.timedate1`) NTP and timezone state.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct DateTimeState {
    pub available: bool,
    pub ntp: bool,
    pub timezone: String,
    pub last_error: Option<String>,
}

/// Snapshot of `power-profiles-daemon` active profile and supported profiles.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PowerProfileState {
    pub available: bool,
    pub active: String,
    pub profiles: Vec<String>,
}

/// Format a duration in seconds as `"Xh Ym"` or `"Ym"`, returning `None` for `<= 0`.
pub fn format_duration_hm(secs: i64) -> Option<String> {
    if secs <= 0 {
        return None;
    }
    let total_mins = ((secs + 30) / 60).max(1);
    let hours = total_mins / 60;
    let mins = total_mins % 60;
    if hours > 0 {
        Some(format!("{hours}h {mins}m"))
    } else {
        Some(format!("{mins}m"))
    }
}

const SYS_BACKLIGHT_DIR: &str = "/sys/class/backlight";

/// Snapshot of the primary sysfs backlight device.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BrightnessState {
    pub device: Option<String>,
    pub current: u32,
    pub max: u32,
}

impl BrightnessState {
    /// Current brightness as a rounded percentage in `0..=100`, returning `0` if `max == 0`.
    pub fn percent(&self) -> u8 {
        if self.max == 0 {
            return 0;
        }
        ((self.current as f64 / self.max as f64) * 100.0)
            .round()
            .clamp(0.0, 100.0) as u8
    }

    /// Convert a percentage (`0..=100`) to raw device brightness units, returning `0` if `max == 0`.
    pub fn value_for_percent(&self, pct: u8) -> u32 {
        if self.max == 0 {
            return 0;
        }
        ((self.max as f64) * (pct.min(100) as f64) / 100.0).round() as u32
    }
}

/// Power action triggered from the Control Center or greeter.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PowerAction {
    Lock,
    Suspend,
    Reboot,
    PowerOff,
}

impl PowerAction {
    /// Corresponding `org.freedesktop.login1.Manager` method name, or `None` for `Lock`.
    pub fn login1_method(self) -> Option<&'static str> {
        match self {
            Self::Lock => None,
            Self::Suspend => Some("Suspend"),
            Self::Reboot => Some("Reboot"),
            Self::PowerOff => Some("PowerOff"),
        }
    }
}

/// System command dispatched to the background D-Bus runtime.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SystemCommand {
    RefreshBrightness,
    SetBrightnessPct(u8),
    RefreshPowerProfile,
    SetPowerProfile(String),
    RefreshDateTime,
    SetNtp(bool),
    SetTimezone(String),
    Power(PowerAction),
}

fn read_u32_sysfs(path: &Path) -> Option<u32> {
    std::fs::read_to_string(path)
        .ok()?
        .trim()
        .parse::<u32>()
        .ok()
}

/// Deterministically scan `dir` (sorted by entry name) for the first valid backlight device
/// whose `brightness` and non-zero `max_brightness` are readable.
pub fn read_backlight_from_dir(dir: &Path) -> BrightnessState {
    let Ok(read_dir) = std::fs::read_dir(dir) else {
        return BrightnessState::default();
    };

    let mut entries: Vec<_> = read_dir.flatten().collect();
    entries.sort_by_key(|entry| entry.file_name());

    for entry in entries {
        let Some(device) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        let path = entry.path();
        let Some(max) = read_u32_sysfs(&path.join("max_brightness")) else {
            continue;
        };
        if max == 0 {
            continue;
        }
        let Some(current) = read_u32_sysfs(&path.join("brightness")) else {
            continue;
        };
        return BrightnessState { device: Some(device), current, max };
    }

    BrightnessState::default()
}

/// Read the system backlight state from `/sys/class/backlight`.
pub fn read_system_backlight() -> BrightnessState {
    read_backlight_from_dir(Path::new(SYS_BACKLIGHT_DIR))
}

#[cfg(test)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;

    fn unique_temp_dir(label: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("tema-shell-{label}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn system_reads_backlight_deterministically_and_guards_zero_max() {
        let zero = BrightnessState::default();
        assert_eq!(zero.percent(), 0);
        assert_eq!(zero.value_for_percent(50), 0);

        let missing = unique_temp_dir("backlight-missing").join("nonexistent");
        assert_eq!(read_backlight_from_dir(&missing), BrightnessState::default());

        let root = unique_temp_dir("backlight-scan");

        // 00_zero_max has max_brightness = 0 -> must be skipped.
        let zero_dir = root.join("00_zero_max");
        std::fs::create_dir_all(&zero_dir).unwrap();
        std::fs::write(zero_dir.join("max_brightness"), "0\n").unwrap();
        std::fs::write(zero_dir.join("brightness"), "10\n").unwrap();

        // 01_bad has missing brightness -> must be skipped.
        let bad_dir = root.join("01_bad");
        std::fs::create_dir_all(&bad_dir).unwrap();
        std::fs::write(bad_dir.join("max_brightness"), "100\n").unwrap();

        // 02_unparseable has invalid max_brightness -> must be skipped.
        let unparseable_dir = root.join("02_unparseable");
        std::fs::create_dir_all(&unparseable_dir).unwrap();
        std::fs::write(unparseable_dir.join("max_brightness"), "nope\n").unwrap();
        std::fs::write(unparseable_dir.join("brightness"), "50\n").unwrap();

        // 03_intel and 04_amdgpu are valid; sorted order selects 03_intel.
        let intel_dir = root.join("03_intel");
        std::fs::create_dir_all(&intel_dir).unwrap();
        std::fs::write(intel_dir.join("max_brightness"), "1000\n").unwrap();
        std::fs::write(intel_dir.join("brightness"), "250\n").unwrap();

        let amd_dir = root.join("04_amdgpu");
        std::fs::create_dir_all(&amd_dir).unwrap();
        std::fs::write(amd_dir.join("max_brightness"), "255\n").unwrap();
        std::fs::write(amd_dir.join("brightness"), "255\n").unwrap();

        let state = read_backlight_from_dir(&root);
        assert_eq!(
            state,
            BrightnessState {
                device: Some("03_intel".to_string()),
                current: 250,
                max: 1000
            }
        );
        assert_eq!(state.percent(), 25);
        assert_eq!(state.value_for_percent(0), 0);
        assert_eq!(state.value_for_percent(50), 500);
        assert_eq!(state.value_for_percent(100), 1000);
        assert_eq!(state.value_for_percent(150), 1000);

        let over = BrightnessState { device: Some("x".to_string()), current: 1500, max: 1000 };
        assert_eq!(over.percent(), 100);

        assert_eq!(PowerAction::Lock.login1_method(), None);
        assert_eq!(PowerAction::Suspend.login1_method(), Some("Suspend"));
        assert_eq!(PowerAction::Reboot.login1_method(), Some("Reboot"));
        assert_eq!(PowerAction::PowerOff.login1_method(), Some("PowerOff"));

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(missing.parent().unwrap());
    }

    #[test]
    fn format_duration_hm_formats_hours_and_minutes() {
        assert_eq!(format_duration_hm(-10), None);
        assert_eq!(format_duration_hm(0), None);
        assert_eq!(format_duration_hm(1), Some("1m".to_string()));
        assert_eq!(format_duration_hm(29), Some("1m".to_string()));
        assert_eq!(format_duration_hm(30), Some("1m".to_string()));
        assert_eq!(format_duration_hm(90), Some("2m".to_string()));
        assert_eq!(format_duration_hm(3600), Some("1h 0m".to_string()));
        assert_eq!(format_duration_hm(3690), Some("1h 2m".to_string()));
    }
}
