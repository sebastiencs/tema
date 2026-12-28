use zbus::Variant;

/// UPower well-known D-Bus service name.
pub const UPOWER_DEST: &str = "org.freedesktop.UPower";

/// UPower aggregated DisplayDevice object path.
pub const UPOWER_DISPLAY_PATH: &str = "/org/freedesktop/UPower/devices/DisplayDevice";

/// UPower device D-Bus interface name.
pub const UPOWER_DEVICE_IFACE: &str = "org.freedesktop.UPower.Device";

/// Battery charging/discharging status mapped from UPower `State` codes.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum BatteryStatus {
    #[default]
    Unknown,
    Charging,
    Discharging,
    Empty,
    Full,
    PendingCharge,
    PendingDischarge,
}

/// Snapshot of UPower `DisplayDevice` battery state.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct BatteryState {
    pub is_present: bool,
    pub percentage: f64,
    pub status: BatteryStatus,
    pub time_to_empty_secs: i64,
    pub time_to_full_secs: i64,
}

/// Map a UPower `org.freedesktop.UPower.Device.State` code to [`BatteryStatus`].
pub fn status_from_upower_u32(code: u32) -> BatteryStatus {
    match code {
        1 => BatteryStatus::Charging,
        2 => BatteryStatus::Discharging,
        3 => BatteryStatus::Empty,
        4 => BatteryStatus::Full,
        5 => BatteryStatus::PendingCharge,
        6 => BatteryStatus::PendingDischarge,
        _ => BatteryStatus::Unknown,
    }
}

/// Format the battery pill label, or `None` when no battery is present.
pub fn format_battery_label(state: &BatteryState) -> Option<String> {
    if !state.is_present {
        return None;
    }
    let pct = state.percentage.round().clamp(0.0, 100.0) as u32;
    if state.status == BatteryStatus::Charging {
        Some(format!("{pct}%+"))
    } else {
        Some(format!("{pct}%"))
    }
}

/// Apply UPower `Device` properties into `state`, returning `true` if `state` changed.
pub(crate) fn apply_upower_properties<'a, I>(state: &mut BatteryState, props: I) -> bool
where
    I: IntoIterator<Item = (&'a str, &'a Variant<'a>)>,
{
    let before = state.clone();
    for (key, value) in props {
        match key {
            "IsPresent" => {
                if let Ok(present) = bool::try_from(value) {
                    state.is_present = present;
                }
            }
            "Percentage" => {
                if let Ok(pct) = f64::try_from(value) {
                    state.percentage = pct;
                }
            }
            "State" => {
                if let Ok(code) = u32::try_from(value) {
                    state.status = status_from_upower_u32(code);
                }
            }
            "TimeToEmpty" => {
                if let Ok(secs) = i64::try_from(value) {
                    state.time_to_empty_secs = secs;
                }
            }
            "TimeToFull" => {
                if let Ok(secs) = i64::try_from(value) {
                    state.time_to_full_secs = secs;
                }
            }
            _ => {}
        }
    }
    *state != before
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn battery_maps_upower_codes_and_hides_when_absent() {
        assert_eq!(status_from_upower_u32(0), BatteryStatus::Unknown);
        assert_eq!(status_from_upower_u32(1), BatteryStatus::Charging);
        assert_eq!(status_from_upower_u32(2), BatteryStatus::Discharging);
        assert_eq!(status_from_upower_u32(3), BatteryStatus::Empty);
        assert_eq!(status_from_upower_u32(4), BatteryStatus::Full);
        assert_eq!(status_from_upower_u32(5), BatteryStatus::PendingCharge);
        assert_eq!(status_from_upower_u32(6), BatteryStatus::PendingDischarge);
        assert_eq!(status_from_upower_u32(99), BatteryStatus::Unknown);

        let absent = BatteryState::default();
        assert_eq!(format_battery_label(&absent), None);

        let mut state = BatteryState::default();
        let v_present = Variant::from(true);
        let v_pct = Variant::from(84.6_f64);
        let v_state = Variant::from(1_u32);
        let v_empty = Variant::from(0_i64);
        let v_full = Variant::from(1200_i64);
        let changed = apply_upower_properties(
            &mut state,
            [
                ("IsPresent", &v_present),
                ("Percentage", &v_pct),
                ("State", &v_state),
                ("TimeToEmpty", &v_empty),
                ("TimeToFull", &v_full),
            ],
        );
        assert!(changed);
        assert_eq!(
            state,
            BatteryState {
                is_present: true,
                percentage: 84.6,
                status: BatteryStatus::Charging,
                time_to_empty_secs: 0,
                time_to_full_secs: 1200,
            }
        );
        assert_eq!(format_battery_label(&state).as_deref(), Some("85%+"));

        let v_discharging = Variant::from(2_u32);
        let v_over = Variant::from(104.2_f64);
        apply_upower_properties(&mut state, [("State", &v_discharging), ("Percentage", &v_over)]);
        assert_eq!(format_battery_label(&state).as_deref(), Some("100%"));

        let v_negative = Variant::from(-3.0_f64);
        let v_full_state = Variant::from(4_u32);
        apply_upower_properties(
            &mut state,
            [("Percentage", &v_negative), ("State", &v_full_state)],
        );
        assert_eq!(format_battery_label(&state).as_deref(), Some("0%"));
    }
}
