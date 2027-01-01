use std::{cmp::Reverse, collections::HashMap};

use tema_dbus::{
    bus,
    wire::{Message, MessageType, Value},
    DbusError,
};

use crate::bluetooth::{
    sort_bt_devices, BluetoothDevice, BluetoothPowerState, BluetoothState, BLUEZ_ADAPTER_IFACE,
    BLUEZ_AGENT_MANAGER_IFACE, BLUEZ_AGENT_MANAGER_PATH, BLUEZ_AGENT_PATH, BLUEZ_BATTERY_IFACE,
    BLUEZ_DEST, BLUEZ_DEVICE_IFACE, BLUEZ_ROOT_PATH,
};

pub(super) const BLUEZ_AGENT_IFACE: &str = "org.bluez.Agent1";
pub(super) const BLUEZ_ERR_REJECTED: &str = "org.bluez.Error.Rejected";
pub(super) const BLUEZ_ERR_CANCELED: &str = "org.bluez.Error.Canceled";
pub(super) const DBUS_PROPS_IFACE: &str = "org.freedesktop.DBus.Properties";
pub(super) const DBUS_OM_IFACE: &str = "org.freedesktop.DBus.ObjectManager";

pub(super) const MATCH_BLUEZ_INTERFACES_ADDED: &str =
    "type='signal',sender='org.bluez',path='/',interface='org.freedesktop.DBus.ObjectManager',member='InterfacesAdded'";
pub(super) const MATCH_BLUEZ_INTERFACES_REMOVED: &str =
    "type='signal',sender='org.bluez',path='/',interface='org.freedesktop.DBus.ObjectManager',member='InterfacesRemoved'";
pub(super) const MATCH_BLUEZ_DEVICE_PROPS_CHANGED: &str =
    "type='signal',sender='org.bluez',interface='org.freedesktop.DBus.Properties',member='PropertiesChanged',arg0='org.bluez.Device1'";
pub(super) const MATCH_BLUEZ_BATTERY_PROPS_CHANGED: &str =
    "type='signal',sender='org.bluez',interface='org.freedesktop.DBus.Properties',member='PropertiesChanged',arg0='org.bluez.Battery1'";
pub(super) const MATCH_BLUEZ_ADAPTER_PROPS_CHANGED: &str =
    "type='signal',sender='org.bluez',interface='org.freedesktop.DBus.Properties',member='PropertiesChanged',arg0='org.bluez.Adapter1'";
pub(super) const MATCH_BLUEZ_NAME_OWNER: &str =
    "type='signal',sender='org.freedesktop.DBus',interface='org.freedesktop.DBus',member='NameOwnerChanged',arg0='org.bluez'";

#[derive(Clone, Debug, Eq, PartialEq)]
struct ParsedAdapter {
    path: String,
    powered: bool,
    power_state: BluetoothPowerState,
    discovering: bool,
    discoverable: bool,
    pairable: bool,
}

/// Build `org.freedesktop.DBus.ObjectManager.GetManagedObjects()` targeting BlueZ `/`.
pub(super) fn msg_get_managed_objects() -> Message {
    bus::get_managed_objects(BLUEZ_DEST, BLUEZ_ROOT_PATH)
}

/// Build `org.bluez.AgentManager1.RegisterAgent(BLUEZ_AGENT_PATH, "KeyboardDisplay")`.
pub(super) fn msg_register_agent() -> Message {
    Message::method_call(
        BLUEZ_DEST,
        BLUEZ_AGENT_MANAGER_PATH,
        BLUEZ_AGENT_MANAGER_IFACE,
        "RegisterAgent",
    )
    .arg(Value::ObjectPath(BLUEZ_AGENT_PATH.to_string()))
    .arg("KeyboardDisplay")
}

/// Build `org.bluez.AgentManager1.RequestDefaultAgent(BLUEZ_AGENT_PATH)`.
pub(super) fn msg_request_default_agent() -> Message {
    Message::method_call(
        BLUEZ_DEST,
        BLUEZ_AGENT_MANAGER_PATH,
        BLUEZ_AGENT_MANAGER_IFACE,
        "RequestDefaultAgent",
    )
    .arg(Value::ObjectPath(BLUEZ_AGENT_PATH.to_string()))
}

/// Build `org.bluez.AgentManager1.UnregisterAgent(BLUEZ_AGENT_PATH)`.
pub(super) fn msg_unregister_agent() -> Message {
    Message::method_call(
        BLUEZ_DEST,
        BLUEZ_AGENT_MANAGER_PATH,
        BLUEZ_AGENT_MANAGER_IFACE,
        "UnregisterAgent",
    )
    .arg(Value::ObjectPath(BLUEZ_AGENT_PATH.to_string()))
}

/// Build an `org.bluez.Adapter1.<method>()` call (e.g. `StartDiscovery`, `StopDiscovery`).
pub(super) fn msg_adapter_method(adapter_path: &str, method: &str) -> Message {
    Message::method_call(BLUEZ_DEST, adapter_path, BLUEZ_ADAPTER_IFACE, method)
}

/// Build `org.bluez.Adapter1.RemoveDevice(device_path)`.
pub(super) fn msg_remove_device(adapter_path: &str, device_path: &str) -> Message {
    Message::method_call(BLUEZ_DEST, adapter_path, BLUEZ_ADAPTER_IFACE, "RemoveDevice")
        .arg(Value::ObjectPath(device_path.to_string()))
}

/// Build an `org.bluez.Device1.<method>()` call (e.g. `Connect`, `Disconnect`, `Pair`, `CancelPairing`).
pub(super) fn msg_device_method(device_path: &str, method: &str) -> Message {
    Message::method_call(BLUEZ_DEST, device_path, BLUEZ_DEVICE_IFACE, method)
}

/// Build `org.freedesktop.DBus.Properties.Set(iface, prop, variant(bool))`.
pub(super) fn msg_set_bool_property(path: &str, iface: &str, prop: &str, value: bool) -> Message {
    Message::method_call(BLUEZ_DEST, path, DBUS_PROPS_IFACE, "Set")
        .arg(iface)
        .arg(prop)
        .arg(Value::Variant(Box::new(Value::Boolean(value))))
}

fn unwrap_variant(mut v: &Value) -> &Value {
    while let Value::Variant(inner) = v {
        v = inner.as_ref();
    }
    v
}

fn val_str(v: &Value) -> Option<&str> {
    match unwrap_variant(v) {
        Value::String(s) | Value::ObjectPath(s) => Some(s.as_str()),
        _ => None,
    }
}

fn val_bool(v: &Value) -> Option<bool> {
    match unwrap_variant(v) {
        Value::Boolean(b) => Some(*b),
        _ => None,
    }
}

fn val_u8(v: &Value) -> Option<u8> {
    match unwrap_variant(v) {
        Value::Byte(b) => Some(*b),
        _ => None,
    }
}

fn val_dict_sv<'a>(v: &'a Value) -> Option<HashMap<&'a str, &'a Value>> {
    let Value::Array { elem_sig, items } = unwrap_variant(v) else {
        return None;
    };
    if elem_sig != "{sv}" {
        return None;
    }
    let mut out = HashMap::with_capacity(items.len());
    for item in items {
        let Value::DictEntry(key, val) = item else {
            return None;
        };
        let Value::String(k) = key.as_ref() else {
            return None;
        };
        out.insert(k.as_str(), unwrap_variant(val.as_ref()));
    }
    Some(out)
}

fn select_best_adapter(adapters: &[ParsedAdapter]) -> Option<&ParsedAdapter> {
    adapters
        .iter()
        .max_by_key(|a| (a.powered, !a.power_state.is_blocked(), Reverse(a.path.as_str())))
}

fn device_belongs_to_adapter(
    device_path: &str,
    device_adapter_prop: Option<&str>,
    adapter_path: &str,
) -> bool {
    if let Some(prop) = device_adapter_prop {
        return prop == adapter_path;
    }
    device_path.starts_with(adapter_path)
        && device_path.as_bytes().get(adapter_path.len()) == Some(&b'/')
}

/// Decode a `GetManagedObjects` reply (`a{oa{sa{sv}}}`) into a [`BluetoothState`].
pub(super) fn parse_managed_objects(msg: &Message) -> Result<BluetoothState, String> {
    let objects = bus::decode_managed_objects(msg).map_err(|err| err.to_string())?;
    let mut adapters = Vec::new();
    let mut all_devices = Vec::new();

    for (path_str, ifaces) in &objects {
        if let Some(props) = ifaces.get(BLUEZ_ADAPTER_IFACE) {
            let powered = props.get("Powered").and_then(val_bool).unwrap_or(false);
            let power_state_raw = props.get("PowerState").and_then(val_str);
            let power_state = BluetoothPowerState::from_bluez(power_state_raw, powered);
            let discovering = props.get("Discovering").and_then(val_bool).unwrap_or(false);
            let discoverable = props
                .get("Discoverable")
                .and_then(val_bool)
                .unwrap_or(false);
            let pairable = props.get("Pairable").and_then(val_bool).unwrap_or(false);
            adapters.push(ParsedAdapter {
                path: path_str.clone(),
                powered,
                power_state,
                discovering,
                discoverable,
                pairable,
            });
        }

        if let Some(props) = ifaces.get(BLUEZ_DEVICE_IFACE) {
            let adapter_prop = props
                .get("Adapter")
                .and_then(val_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let address = props
                .get("Address")
                .and_then(val_str)
                .unwrap_or_default()
                .to_string();
            let alias = props
                .get("Alias")
                .and_then(val_str)
                .filter(|s| !s.is_empty());
            let dev_name = props
                .get("Name")
                .and_then(val_str)
                .filter(|s| !s.is_empty());
            let has_name = dev_name.is_some()
                || alias.as_deref().is_some_and(|a| {
                    !a.eq_ignore_ascii_case(&address)
                        && !a.replace('-', ":").eq_ignore_ascii_case(&address)
                });
            let name = alias
                .or(dev_name)
                .map(str::to_string)
                .unwrap_or_else(|| address.clone());
            let icon = props
                .get("Icon")
                .and_then(val_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let paired = props.get("Paired").and_then(val_bool).unwrap_or(false);
            let bonded = props.get("Bonded").and_then(val_bool).unwrap_or(false);
            let trusted = props.get("Trusted").and_then(val_bool).unwrap_or(false);
            let blocked = props.get("Blocked").and_then(val_bool).unwrap_or(false);
            let connected = props.get("Connected").and_then(val_bool).unwrap_or(false);
            let services_resolved = props
                .get("ServicesResolved")
                .and_then(val_bool)
                .unwrap_or(false);
            let battery_pct = ifaces
                .get(BLUEZ_BATTERY_IFACE)
                .and_then(|bat_props| bat_props.get("Percentage"))
                .and_then(val_u8)
                .map(|pct| pct.min(100));

            all_devices.push((
                adapter_prop,
                BluetoothDevice {
                    object_path: path_str.clone(),
                    address,
                    name,
                    icon,
                    paired,
                    bonded,
                    trusted,
                    blocked,
                    connected,
                    services_resolved,
                    has_name,
                    battery_pct,
                },
            ));
        }
    }

    let Some(adapter) = select_best_adapter(&adapters) else {
        return Ok(BluetoothState::default());
    };

    let mut devices: Vec<BluetoothDevice> = all_devices
        .into_iter()
        .filter(|(adapter_prop, dev)| {
            device_belongs_to_adapter(&dev.object_path, adapter_prop.as_deref(), &adapter.path)
        })
        .map(|(_, dev)| dev)
        .collect();

    sort_bt_devices(&mut devices);

    Ok(BluetoothState {
        available: true,
        powered: adapter.powered,
        power_state: adapter.power_state,
        power_busy: false,
        discovering: adapter.discovering,
        discovery_owned: false,
        discoverable: adapter.discoverable,
        pairable: adapter.pairable,
        adapter_path: Some(adapter.path.clone()),
        devices,
        last_error: None,
        pending_pairing: None,
        busy_device: None,
    })
}

/// Returns `true` when `msg` is a BlueZ `ObjectManager` `InterfacesAdded` or
/// `InterfacesRemoved` signal whose first argument is an object path under `/org/bluez`.
pub(super) fn is_bluez_object_manager_signal(msg: &Message) -> bool {
    msg.kind == MessageType::Signal
        && msg.path() == Some(BLUEZ_ROOT_PATH)
        && msg.interface() == Some(DBUS_OM_IFACE)
        && matches!(msg.member(), Some("InterfacesAdded" | "InterfacesRemoved"))
        && matches!(msg.body().first(), Some(Value::ObjectPath(p)) if p.starts_with("/org/bluez"))
}

fn decode_properties_changed(msg: &Message) -> Option<(&str, HashMap<&str, &Value>, Vec<&str>)> {
    if msg.kind != MessageType::Signal
        || msg.interface() != Some(DBUS_PROPS_IFACE)
        || msg.member() != Some("PropertiesChanged")
    {
        return None;
    }
    let [Value::String(iface), changed_val, Value::Array { elem_sig, items: inv_items }] =
        msg.body()
    else {
        return None;
    };
    if elem_sig != "s" {
        return None;
    }
    let changed = val_dict_sv(changed_val)?;
    let mut invalidated = Vec::with_capacity(inv_items.len());
    for item in inv_items {
        let Value::String(k) = item else {
            return None;
        };
        invalidated.push(k.as_str());
    }
    Some((iface.as_str(), changed, invalidated))
}

fn props_msg_matches(msg: &Message, rules: &[(&str, &[&str])]) -> bool {
    let Some((iface, changed, invalidated)) = decode_properties_changed(msg) else {
        return false;
    };
    rules.iter().any(|(target_iface, keys)| {
        iface == *target_iface
            && keys
                .iter()
                .any(|key| changed.contains_key(*key) || invalidated.contains(key))
    })
}

/// Returns `true` when a `PropertiesChanged` signal carries BlueZ state we display
/// (ignoring noisy properties such as `RSSI`).
pub(super) fn should_refresh_bluetooth_for_props_msg(msg: &Message) -> bool {
    props_msg_matches(
        msg,
        &[
            (
                BLUEZ_DEVICE_IFACE,
                &[
                    "Connected",
                    "Paired",
                    "Bonded",
                    "Trusted",
                    "Blocked",
                    "ServicesResolved",
                    "Alias",
                    "Name",
                    "Icon",
                ],
            ),
            (BLUEZ_BATTERY_IFACE, &["Percentage"]),
            (
                BLUEZ_ADAPTER_IFACE,
                &["Powered", "PowerState", "Discovering", "Discoverable", "Pairable"],
            ),
        ],
    )
}

/// Returns `true` for high-priority BlueZ `PropertiesChanged` signals that
/// should refresh immediately without coalescing:
/// - `Device1`: `Connected`, `Paired`
/// - `Adapter1`: `Powered`, `PowerState`, `Discovering`
/// (checked in both `changed` and `invalidated`).
pub(super) fn is_critical_bt_props_msg(msg: &Message) -> bool {
    props_msg_matches(
        msg,
        &[
            (BLUEZ_DEVICE_IFACE, &["Connected", "Paired"]),
            (BLUEZ_ADAPTER_IFACE, &["Powered", "PowerState", "Discovering"]),
        ],
    )
}

/// Returns `true` for BlueZ `PropertiesChanged` signals that can affect
/// peripheral/gaming battery state (`Battery1.Percentage` or `Device1.Connected`
/// in `changed` or `invalidated`).
pub(super) fn is_gaming_battery_bt_props_msg(msg: &Message) -> bool {
    props_msg_matches(
        msg,
        &[(BLUEZ_BATTERY_IFACE, &["Percentage"]), (BLUEZ_DEVICE_IFACE, &["Connected"])],
    )
}

fn format_bluez_error_msg(action: &str, msg: &str) -> String {
    let lower = msg.to_ascii_lowercase();
    if lower.contains("rfkill")
        || lower.contains("rf-kill")
        || lower.contains("blocked through rfkill")
    {
        return "Bluetooth is blocked by hardware switch (rfkill)".to_string();
    }
    if lower.contains("authenticationcanceled") || lower.contains("canceled") {
        return format!("{action} canceled");
    }
    if lower.contains("authenticationrejected") || lower.contains("rejected") {
        return format!("{action} rejected by device");
    }
    if lower.contains("authenticationfailed") {
        return "Authentication failed".to_string();
    }
    if lower.contains("pagetimeout")
        || lower.contains("page timeout")
        || lower.contains("br-connection-page-timeout")
    {
        return "Device did not respond (out of range or powered off)".to_string();
    }
    if lower.contains("key-missing") {
        return "Pairing key missing — remove and re-pair the device".to_string();
    }
    if lower.contains("profileunavailable")
        || lower.contains("profile-unavailable")
        || lower.contains("no more profiles")
    {
        return "No compatible Bluetooth audio/profile service available".to_string();
    }
    if lower.contains("alreadyconnected") || lower.contains("already-connected") {
        return "Device is already connected".to_string();
    }
    if lower.contains("alreadyexists") || lower.contains("already paired") {
        return "Device is already paired".to_string();
    }
    if lower.contains("connection-refused") {
        return "Connection refused by device".to_string();
    }
    if lower.contains("inprogress") {
        return "Another Bluetooth operation is already in progress".to_string();
    }
    if lower.contains("error.busy") || lower.contains("connection-busy") {
        return "Bluetooth adapter or device is busy".to_string();
    }
    if lower.contains("notready") || lower.contains("adapter-not-powered") {
        return "Bluetooth adapter is not ready".to_string();
    }
    if lower.contains("doesnotexist") {
        return "Bluetooth device no longer available".to_string();
    }
    if lower.contains("noreply") || lower.contains("timed out") || lower.contains("timeout") {
        return format!("{action} timed out");
    }
    format!("{action} failed: {msg}")
}

/// Format a `tema_dbus::DbusError` from BlueZ into a concise user-facing message.
pub(super) fn format_bluez_dbus_error(action: &str, err: &DbusError) -> String {
    match err {
        DbusError::RemoteError { name, message } => {
            let trimmed = message.trim();
            if trimmed.is_empty() {
                format_bluez_error_msg(action, name)
            } else {
                format_bluez_error_msg(action, &format!("{name}: {trimmed}"))
            }
        }
        other => format_bluez_error_msg(action, &other.to_string()),
    }
}

/// Validate that `path` conforms to D-Bus object path syntax.
pub(super) fn is_valid_object_path(path: &str) -> bool {
    if path == "/" {
        return true;
    }
    path.starts_with('/')
        && !path.ends_with('/')
        && !path.contains("//")
        && path
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'/')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wire_roundtrip(msg: Message) -> Message {
        let bytes = msg.encode().expect("message should encode");
        let (decoded, consumed) = Message::decode(&bytes).expect("message should decode");
        assert_eq!(consumed, bytes.len());
        decoded
    }

    fn iface_dict(ifaces: Vec<(&str, Vec<(&str, Value)>)>) -> Value {
        Value::Array {
            elem_sig: "{sa{sv}}".to_string(),
            items: ifaces
                .into_iter()
                .map(|(iface, props)| {
                    Value::DictEntry(
                        Box::new(Value::String(iface.to_string())),
                        Box::new(Value::dict_sv(
                            props.into_iter().map(|(k, v)| (k.to_string(), v)).collect(),
                        )),
                    )
                })
                .collect(),
        }
    }

    fn managed_objects_reply(objects: Vec<(&str, Vec<(&str, Vec<(&str, Value)>)>)>) -> Message {
        let array = Value::Array {
            elem_sig: "{oa{sa{sv}}}".to_string(),
            items: objects
                .into_iter()
                .map(|(path, ifaces)| {
                    Value::DictEntry(
                        Box::new(Value::ObjectPath(path.to_string())),
                        Box::new(iface_dict(ifaces)),
                    )
                })
                .collect(),
        };
        wire_roundtrip(Message::method_return(1, None).arg(array))
    }

    fn props_changed_msg(
        iface: &str,
        changed: Vec<(&str, Value)>,
        invalidated: Vec<&str>,
    ) -> Message {
        wire_roundtrip(
            Message::signal(
                "/org/bluez/hci0/dev_11_22_33_44_55_66",
                DBUS_PROPS_IFACE,
                "PropertiesChanged",
            )
            .arg(iface)
            .arg(Value::dict_sv(
                changed
                    .into_iter()
                    .map(|(k, v)| (k.to_string(), v))
                    .collect(),
            ))
            .arg(Value::string_array(invalidated.into_iter().map(str::to_string).collect())),
        )
    }

    #[test]
    fn parse_managed_objects_selects_best_adapter_and_parses_devices_and_battery() {
        let empty_msg = managed_objects_reply(vec![]);
        assert_eq!(parse_managed_objects(&empty_msg), Ok(BluetoothState::default()));

        let invalid_msg = wire_roundtrip(Message::method_return(2, None).arg("bad"));
        assert!(parse_managed_objects(&invalid_msg).is_err());

        // Multi-adapter: hci0 is unpowered (off), hci1 is powered (on), hci10 is blocked.
        // hci1 should win; devices from hci0 and hci10 must be excluded even though
        // `/org/bluez/hci10/dev_...` shares `/org/bluez/hci1` as a raw string prefix.
        let reply = managed_objects_reply(vec![
            (
                "/org/bluez/hci0",
                vec![(
                    BLUEZ_ADAPTER_IFACE,
                    vec![
                        ("Powered", Value::Boolean(false)),
                        ("PowerState", Value::String("off".into())),
                    ],
                )],
            ),
            (
                "/org/bluez/hci1",
                vec![(
                    BLUEZ_ADAPTER_IFACE,
                    vec![
                        ("Powered", Value::Boolean(true)),
                        ("PowerState", Value::String("on".into())),
                        ("Discovering", Value::Boolean(true)),
                        ("Discoverable", Value::Boolean(true)),
                        ("Pairable", Value::Boolean(true)),
                    ],
                )],
            ),
            (
                "/org/bluez/hci10",
                vec![(
                    BLUEZ_ADAPTER_IFACE,
                    vec![
                        ("Powered", Value::Boolean(false)),
                        ("PowerState", Value::String("off-blocked".into())),
                    ],
                )],
            ),
            (
                "/org/bluez/hci0/dev_00_00_00_00_00_01",
                vec![(
                    BLUEZ_DEVICE_IFACE,
                    vec![
                        ("Adapter", Value::ObjectPath("/org/bluez/hci0".into())),
                        ("Address", Value::String("00:00:00:00:00:01".into())),
                        ("Alias", Value::String("Other Adapter Device".into())),
                    ],
                )],
            ),
            (
                "/org/bluez/hci10/dev_00_00_00_00_00_02",
                vec![(
                    BLUEZ_DEVICE_IFACE,
                    vec![
                        ("Address", Value::String("00:00:00:00:00:02".into())),
                        ("Alias", Value::String("Prefix Trap Device".into())),
                    ],
                )],
            ),
            (
                "/org/bluez/hci1/dev_AA_BB_CC_DD_EE_01",
                vec![
                    (
                        BLUEZ_DEVICE_IFACE,
                        vec![
                            ("Adapter", Value::ObjectPath("/org/bluez/hci1".into())),
                            ("Address", Value::String("AA:BB:CC:DD:EE:01".into())),
                            ("Alias", Value::String("AA-BB-CC-DD-EE-01".into())),
                            ("Paired", Value::Boolean(false)),
                            ("Connected", Value::Boolean(false)),
                        ],
                    ),
                    (BLUEZ_BATTERY_IFACE, vec![("Percentage", Value::Byte(120))]),
                ],
            ),
            (
                "/org/bluez/hci1/dev_AA_BB_CC_DD_EE_02",
                vec![
                    (
                        BLUEZ_DEVICE_IFACE,
                        vec![
                            ("Address", Value::String("AA:BB:CC:DD:EE:02".into())),
                            ("Name", Value::String("Studio Headphones".into())),
                            ("Icon", Value::String("audio-headphones".into())),
                            ("Paired", Value::Boolean(true)),
                            ("Bonded", Value::Boolean(true)),
                            ("Trusted", Value::Boolean(true)),
                            ("Blocked", Value::Boolean(false)),
                            ("Connected", Value::Boolean(true)),
                            ("ServicesResolved", Value::Boolean(true)),
                        ],
                    ),
                    (BLUEZ_BATTERY_IFACE, vec![("Percentage", Value::Byte(78))]),
                ],
            ),
            (
                "/org/bluez/hci1/dev_AA_BB_CC_DD_EE_03",
                vec![(
                    BLUEZ_DEVICE_IFACE,
                    vec![
                        ("Adapter", Value::ObjectPath("/org/bluez/hci1".into())),
                        ("Address", Value::String("AA:BB:CC:DD:EE:03".into())),
                        ("Alias", Value::String("Mechanical Keyboard".into())),
                        ("Paired", Value::Boolean(true)),
                        ("Connected", Value::Boolean(false)),
                    ],
                )],
            ),
        ]);

        let state = parse_managed_objects(&reply).expect("valid managed objects");
        assert!(state.available);
        assert!(state.powered);
        assert_eq!(state.power_state, BluetoothPowerState::On);
        assert!(state.discovering);
        assert!(state.discoverable);
        assert!(state.pairable);
        assert_eq!(state.adapter_path.as_deref(), Some("/org/bluez/hci1"));
        assert_eq!(state.devices.len(), 3);

        // Connected device first, then paired, then unpaired.
        assert_eq!(state.devices[0].name, "Studio Headphones");
        assert_eq!(state.devices[0].icon.as_deref(), Some("audio-headphones"));
        assert!(state.devices[0].connected);
        assert!(state.devices[0].bonded);
        assert!(state.devices[0].trusted);
        assert!(state.devices[0].services_resolved);
        assert!(state.devices[0].has_name);
        assert_eq!(state.devices[0].battery_pct, Some(78));

        assert_eq!(state.devices[1].name, "Mechanical Keyboard");
        assert!(state.devices[1].paired);
        assert!(state.devices[1].has_name);
        assert_eq!(state.devices[1].battery_pct, None);

        assert_eq!(state.devices[2].name, "AA-BB-CC-DD-EE-01");
        assert!(!state.devices[2].has_name);
        assert_eq!(state.devices[2].battery_pct, Some(100));

        // Blocked vs unpowered (non-blocked) prefers unpowered; tie prefers smaller path.
        let blocked_vs_off = managed_objects_reply(vec![
            (
                "/org/bluez/hci0",
                vec![(
                    BLUEZ_ADAPTER_IFACE,
                    vec![
                        ("Powered", Value::Boolean(false)),
                        ("PowerState", Value::String("off-blocked".into())),
                    ],
                )],
            ),
            (
                "/org/bluez/hci2",
                vec![(
                    BLUEZ_ADAPTER_IFACE,
                    vec![
                        ("Powered", Value::Boolean(false)),
                        ("PowerState", Value::String("off".into())),
                    ],
                )],
            ),
        ]);
        assert_eq!(
            parse_managed_objects(&blocked_vs_off)
                .unwrap()
                .adapter_path
                .as_deref(),
            Some("/org/bluez/hci2")
        );

        let tie = managed_objects_reply(vec![
            (
                "/org/bluez/hci1",
                vec![(BLUEZ_ADAPTER_IFACE, vec![("Powered", Value::Boolean(true))])],
            ),
            (
                "/org/bluez/hci0",
                vec![(BLUEZ_ADAPTER_IFACE, vec![("Powered", Value::Boolean(true))])],
            ),
        ]);
        assert_eq!(
            parse_managed_objects(&tie).unwrap().adapter_path.as_deref(),
            Some("/org/bluez/hci0")
        );
    }

    #[test]
    fn props_changed_filters_match_critical_refresh_and_gaming_battery_rules() {
        let rssi_only =
            props_changed_msg(BLUEZ_DEVICE_IFACE, vec![("RSSI", Value::Int16(-52))], vec![]);
        assert!(!should_refresh_bluetooth_for_props_msg(&rssi_only));
        assert!(!is_critical_bt_props_msg(&rssi_only));
        assert!(!is_gaming_battery_bt_props_msg(&rssi_only));

        for key in [
            "Connected",
            "Paired",
            "Bonded",
            "Trusted",
            "Blocked",
            "ServicesResolved",
            "Alias",
            "Name",
            "Icon",
        ] {
            let changed =
                props_changed_msg(BLUEZ_DEVICE_IFACE, vec![(key, Value::Boolean(true))], vec![]);
            assert!(
                should_refresh_bluetooth_for_props_msg(&changed),
                "expected Device1.{key} changed to refresh"
            );
            let invalidated = props_changed_msg(BLUEZ_DEVICE_IFACE, vec![], vec![key]);
            assert!(
                should_refresh_bluetooth_for_props_msg(&invalidated),
                "expected Device1.{key} invalidated to refresh"
            );
        }

        for key in ["Connected", "Paired"] {
            assert!(is_critical_bt_props_msg(&props_changed_msg(
                BLUEZ_DEVICE_IFACE,
                vec![(key, Value::Boolean(true))],
                vec![]
            )));
            assert!(is_critical_bt_props_msg(&props_changed_msg(
                BLUEZ_DEVICE_IFACE,
                vec![],
                vec![key]
            )));
        }
        for key in ["Alias", "Name", "Icon", "Trusted", "Blocked"] {
            assert!(!is_critical_bt_props_msg(&props_changed_msg(
                BLUEZ_DEVICE_IFACE,
                vec![(key, Value::String("x".into()))],
                vec![]
            )));
        }

        for (key, val) in [
            ("Powered", Value::Boolean(true)),
            ("PowerState", Value::String("on".into())),
            ("Discovering", Value::Boolean(true)),
            ("Discoverable", Value::Boolean(true)),
            ("Pairable", Value::Boolean(true)),
        ] {
            assert!(should_refresh_bluetooth_for_props_msg(&props_changed_msg(
                BLUEZ_ADAPTER_IFACE,
                vec![(key, val)],
                vec![]
            )));
            assert!(should_refresh_bluetooth_for_props_msg(&props_changed_msg(
                BLUEZ_ADAPTER_IFACE,
                vec![],
                vec![key]
            )));
        }
        for key in ["Powered", "PowerState", "Discovering"] {
            assert!(is_critical_bt_props_msg(&props_changed_msg(
                BLUEZ_ADAPTER_IFACE,
                vec![],
                vec![key]
            )));
        }
        assert!(!should_refresh_bluetooth_for_props_msg(&props_changed_msg(
            BLUEZ_ADAPTER_IFACE,
            vec![("Alias", Value::String("hci0".into()))],
            vec![]
        )));

        let bat_pct =
            props_changed_msg(BLUEZ_BATTERY_IFACE, vec![("Percentage", Value::Byte(85))], vec![]);
        let bat_inv = props_changed_msg(BLUEZ_BATTERY_IFACE, vec![], vec!["Percentage"]);
        let bat_other =
            props_changed_msg(BLUEZ_BATTERY_IFACE, vec![("Other", Value::Byte(1))], vec![]);
        assert!(should_refresh_bluetooth_for_props_msg(&bat_pct));
        assert!(should_refresh_bluetooth_for_props_msg(&bat_inv));
        assert!(!should_refresh_bluetooth_for_props_msg(&bat_other));
        assert!(!is_critical_bt_props_msg(&bat_pct));
        assert!(is_gaming_battery_bt_props_msg(&bat_pct));
        assert!(is_gaming_battery_bt_props_msg(&bat_inv));

        assert!(is_gaming_battery_bt_props_msg(&props_changed_msg(
            BLUEZ_DEVICE_IFACE,
            vec![("Connected", Value::Boolean(true))],
            vec![]
        )));
        assert!(is_gaming_battery_bt_props_msg(&props_changed_msg(
            BLUEZ_DEVICE_IFACE,
            vec![],
            vec!["Connected"]
        )));
        assert!(!is_gaming_battery_bt_props_msg(&props_changed_msg(
            BLUEZ_DEVICE_IFACE,
            vec![("Alias", Value::String("Mouse".into()))],
            vec![]
        )));
        assert!(!is_gaming_battery_bt_props_msg(&props_changed_msg(
            BLUEZ_ADAPTER_IFACE,
            vec![("Discovering", Value::Boolean(true))],
            vec![]
        )));

        // ObjectManager signal filter
        let added = wire_roundtrip(
            Message::signal(BLUEZ_ROOT_PATH, DBUS_OM_IFACE, "InterfacesAdded")
                .arg(Value::ObjectPath("/org/bluez/hci0/dev_11_22".into()))
                .arg(iface_dict(vec![])),
        );
        let removed = wire_roundtrip(
            Message::signal(BLUEZ_ROOT_PATH, DBUS_OM_IFACE, "InterfacesRemoved")
                .arg(Value::ObjectPath("/org/bluez/hci0/dev_11_22".into()))
                .arg(Value::string_array(vec![BLUEZ_DEVICE_IFACE.to_string()])),
        );
        let non_bluez = wire_roundtrip(
            Message::signal(BLUEZ_ROOT_PATH, DBUS_OM_IFACE, "InterfacesAdded")
                .arg(Value::ObjectPath("/org/freedesktop/UPower/devices/bat0".into()))
                .arg(iface_dict(vec![])),
        );
        let wrong_path = wire_roundtrip(
            Message::signal("/org/bluez", DBUS_OM_IFACE, "InterfacesAdded")
                .arg(Value::ObjectPath("/org/bluez/hci0".into()))
                .arg(iface_dict(vec![])),
        );
        assert!(is_bluez_object_manager_signal(&added));
        assert!(is_bluez_object_manager_signal(&removed));
        assert!(!is_bluez_object_manager_signal(&non_bluez));
        assert!(!is_bluez_object_manager_signal(&wrong_path));
    }

    #[test]
    fn bluez_message_builders_wire_roundtrip_and_error_formatting() {
        let builders = [
            (msg_get_managed_objects(), BLUEZ_ROOT_PATH, DBUS_OM_IFACE, "GetManagedObjects"),
            (
                msg_register_agent(),
                BLUEZ_AGENT_MANAGER_PATH,
                BLUEZ_AGENT_MANAGER_IFACE,
                "RegisterAgent",
            ),
            (
                msg_request_default_agent(),
                BLUEZ_AGENT_MANAGER_PATH,
                BLUEZ_AGENT_MANAGER_IFACE,
                "RequestDefaultAgent",
            ),
            (
                msg_unregister_agent(),
                BLUEZ_AGENT_MANAGER_PATH,
                BLUEZ_AGENT_MANAGER_IFACE,
                "UnregisterAgent",
            ),
            (
                msg_adapter_method("/org/bluez/hci0", "StartDiscovery"),
                "/org/bluez/hci0",
                BLUEZ_ADAPTER_IFACE,
                "StartDiscovery",
            ),
            (
                msg_remove_device("/org/bluez/hci0", "/org/bluez/hci0/dev_AA_BB"),
                "/org/bluez/hci0",
                BLUEZ_ADAPTER_IFACE,
                "RemoveDevice",
            ),
            (
                msg_device_method("/org/bluez/hci0/dev_AA_BB", "Connect"),
                "/org/bluez/hci0/dev_AA_BB",
                BLUEZ_DEVICE_IFACE,
                "Connect",
            ),
            (
                msg_set_bool_property("/org/bluez/hci0", BLUEZ_ADAPTER_IFACE, "Powered", true),
                "/org/bluez/hci0",
                DBUS_PROPS_IFACE,
                "Set",
            ),
        ];

        for (msg, expected_path, expected_iface, expected_member) in builders {
            let decoded = wire_roundtrip(msg);
            assert_eq!(decoded.destination(), Some(BLUEZ_DEST));
            assert_eq!(decoded.path(), Some(expected_path));
            assert_eq!(decoded.interface(), Some(expected_iface));
            assert_eq!(decoded.member(), Some(expected_member));
        }

        let reg = wire_roundtrip(msg_register_agent());
        assert_eq!(
            reg.body(),
            &[
                Value::ObjectPath(BLUEZ_AGENT_PATH.to_string()),
                Value::String("KeyboardDisplay".to_string()),
            ]
        );

        let set_pow = wire_roundtrip(msg_set_bool_property(
            "/org/bluez/hci0",
            BLUEZ_ADAPTER_IFACE,
            "Powered",
            true,
        ));
        assert_eq!(
            set_pow.body(),
            &[
                Value::String(BLUEZ_ADAPTER_IFACE.to_string()),
                Value::String("Powered".to_string()),
                Value::Variant(Box::new(Value::Boolean(true))),
            ]
        );

        assert!(is_valid_object_path("/"));
        assert!(is_valid_object_path("/org/bluez/hci0/dev_AA_BB"));
        assert!(!is_valid_object_path(""));
        assert!(!is_valid_object_path("org/bluez/hci0"));
        assert!(!is_valid_object_path("/org/bluez/"));
        assert!(!is_valid_object_path("/org//bluez"));
        assert!(!is_valid_object_path("/org/bluez/bad-path"));

        let mk_err = |name: &str, message: &str| DbusError::RemoteError {
            name: name.to_string(),
            message: message.to_string(),
        };

        assert_eq!(
            format_bluez_dbus_error(
                "Bluetooth power",
                &mk_err("org.bluez.Error.Failed", "Blocked through rfkill")
            ),
            "Bluetooth is blocked by hardware switch (rfkill)"
        );
        assert_eq!(
            format_bluez_dbus_error("Pair", &mk_err("org.bluez.Error.AuthenticationFailed", "")),
            "Authentication failed"
        );
        assert_eq!(
            format_bluez_dbus_error("Pair", &mk_err("org.bluez.Error.AuthenticationCanceled", "")),
            "Pair canceled"
        );
        assert_eq!(
            format_bluez_dbus_error(
                "Connect",
                &mk_err("org.bluez.Error.Failed", "br-connection-page-timeout")
            ),
            "Device did not respond (out of range or powered off)"
        );
        assert_eq!(
            format_bluez_dbus_error("Connect", &mk_err("org.bluez.Error.AlreadyConnected", "")),
            "Device is already connected"
        );
        assert_eq!(
            format_bluez_dbus_error("Connect", &mk_err("org.bluez.Error.NotReady", "")),
            "Bluetooth adapter is not ready"
        );
        assert_eq!(
            format_bluez_dbus_error("Connect", &mk_err("org.freedesktop.DBus.Error.NoReply", "")),
            "Connect timed out"
        );
        assert_eq!(format_bluez_dbus_error("Connect", &DbusError::TimedOut), "Connect timed out");
        let generic = format_bluez_dbus_error(
            "Connect",
            &mk_err("org.bluez.Error.Failed", "Input/output error"),
        );
        assert!(generic.starts_with("Connect failed: "), "unexpected generic message: {generic}");
    }
}
