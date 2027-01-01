use tema_dbus::wire::Value;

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
    pub energy_rate_watts: Option<f64>,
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

fn unwrap_variant(mut v: &Value) -> &Value {
    while let Value::Variant(inner) = v {
        v = inner.as_ref();
    }
    v
}

/// Apply UPower `Device` properties into `state`, returning `true` if `state` changed.
pub(crate) fn apply_upower_properties<'a, I>(state: &mut BatteryState, props: I) -> bool
where
    I: IntoIterator<Item = (&'a str, &'a Value)>,
{
    let before = state.clone();
    for (key, value) in props {
        match (key, unwrap_variant(value)) {
            ("IsPresent", Value::Boolean(present)) => state.is_present = *present,
            ("Percentage", Value::Double(pct)) => state.percentage = *pct,
            ("State", Value::Uint32(code)) => state.status = status_from_upower_u32(*code),
            ("TimeToEmpty", Value::Int64(secs)) => state.time_to_empty_secs = *secs,
            ("TimeToFull", Value::Int64(secs)) => state.time_to_full_secs = *secs,
            ("EnergyRate", Value::Double(watts)) => {
                state.energy_rate_watts = (watts.is_finite() && *watts > 0.0).then_some(*watts);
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
        let v_present = Value::Boolean(true);
        let v_pct = Value::Variant(Box::new(Value::Double(84.6)));
        let v_state = Value::Uint32(1);
        let v_empty = Value::Int64(0);
        let v_full = Value::Int64(1200);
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
                energy_rate_watts: None,
            }
        );
        assert_eq!(format_battery_label(&state).as_deref(), Some("85%+"));

        let v_discharging = Value::Uint32(2);
        let v_over = Value::Double(104.2);
        apply_upower_properties(&mut state, [("State", &v_discharging), ("Percentage", &v_over)]);
        assert_eq!(format_battery_label(&state).as_deref(), Some("100%"));

        let v_negative = Value::Double(-3.0);
        let v_full_state = Value::Uint32(4);
        apply_upower_properties(
            &mut state,
            [("Percentage", &v_negative), ("State", &v_full_state)],
        );
        assert_eq!(format_battery_label(&state).as_deref(), Some("0%"));
    }

    #[test]
    fn battery_extracts_energy_rate_watts() {
        let mut state = BatteryState::default();
        assert_eq!(state.energy_rate_watts, None);

        let v_watts = Value::Variant(Box::new(Value::Double(14.25)));
        assert!(apply_upower_properties(&mut state, [("EnergyRate", &v_watts)]));
        assert_eq!(state.energy_rate_watts, Some(14.25));

        let v_zero = Value::Double(0.0);
        assert!(apply_upower_properties(&mut state, [("EnergyRate", &v_zero)]));
        assert_eq!(state.energy_rate_watts, None);

        let v_neg = Value::Double(-2.5);
        assert!(!apply_upower_properties(&mut state, [("EnergyRate", &v_neg)]));
        assert_eq!(state.energy_rate_watts, None);

        let v_inf = Value::Double(f64::INFINITY);
        assert!(!apply_upower_properties(&mut state, [("EnergyRate", &v_inf)]));
        assert_eq!(state.energy_rate_watts, None);

        let v_nan = Value::Double(f64::NAN);
        assert!(!apply_upower_properties(&mut state, [("EnergyRate", &v_nan)]));
        assert_eq!(state.energy_rate_watts, None);
    }
}
