use std::collections::HashMap;

use tema_dbus::wire::{Message, Value};

use crate::network::{
    decode_ssid, format_ipv4_nm_u32, format_vpn_type, WifiSecurity, NM_DEST, NM_DEVICE_IFACE,
    NM_IFACE, NM_PATH, NM_SETTINGS_CONN_IFACE, NM_SETTINGS_IFACE, NM_SETTINGS_PATH,
    NM_WIRELESS_IFACE,
};

pub(super) const NM_VPN_CONN_IFACE: &str = "org.freedesktop.NetworkManager.VPN.Connection";
pub(super) const DBUS_PROPS_IFACE: &str = "org.freedesktop.DBus.Properties";

pub(super) const MATCH_NM_ROOT_PROPS: &str =
    "type='signal',sender='org.freedesktop.NetworkManager',path='/org/freedesktop/NetworkManager',interface='org.freedesktop.DBus.Properties',member='PropertiesChanged'";
pub(super) const MATCH_NM_VPN_STATE: &str =
    "type='signal',sender='org.freedesktop.NetworkManager',interface='org.freedesktop.NetworkManager.VPN.Connection',member='VpnStateChanged'";
pub(super) const MATCH_NM_ACTIVE_CONN_STATE: &str =
    "type='signal',sender='org.freedesktop.NetworkManager',interface='org.freedesktop.NetworkManager.Connection.Active',member='StateChanged'";

pub(super) fn match_device_props(device_path: &str) -> String {
    format!(
        "type='signal',sender='org.freedesktop.NetworkManager',path='{device_path}',interface='org.freedesktop.DBus.Properties',member='PropertiesChanged'"
    )
}

pub(super) fn match_device_state_changed(device_path: &str) -> String {
    format!(
        "type='signal',sender='org.freedesktop.NetworkManager',path='{device_path}',interface='org.freedesktop.NetworkManager.Device',member='StateChanged'"
    )
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct SavedVpn {
    pub(super) path: String,
    pub(super) name: String,
    pub(super) uuid: String,
    pub(super) vpn_type: String,
    pub(super) autoconnect: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum ParsedSavedConnection {
    Wifi { path: String, ssid: String },
    Vpn(SavedVpn),
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ParsedIp4Config {
    pub(super) ipv4: Option<String>,
    pub(super) gateway: Option<String>,
    pub(super) dns: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ParsedDeviceProps {
    pub(super) device_type: Option<u32>,
    pub(super) state: u32,
    pub(super) interface: Option<String>,
    pub(super) hw_address: Option<String>,
    pub(super) ip4_config: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ParsedActiveConnProps {
    pub(super) has_vpn_iface: bool,
    pub(super) is_vpn: bool,
    pub(super) connection_path: Option<String>,
    pub(super) state: u32,
    pub(super) ip4_config: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ParsedApProps {
    pub(super) ssid: String,
    pub(super) strength: u8,
    pub(super) flags: u32,
    pub(super) wpa_flags: u32,
    pub(super) rsn_flags: u32,
}

/// Build `org.freedesktop.NetworkManager.GetDevices()`.
pub(super) fn msg_get_devices() -> Message {
    Message::method_call(NM_DEST, NM_PATH, NM_IFACE, "GetDevices")
}

/// Build `org.freedesktop.NetworkManager.Settings.ListConnections()`.
pub(super) fn msg_list_connections() -> Message {
    Message::method_call(NM_DEST, NM_SETTINGS_PATH, NM_SETTINGS_IFACE, "ListConnections")
}

/// Build `org.freedesktop.NetworkManager.Settings.Connection.GetSettings()`.
pub(super) fn msg_get_settings(conn_path: &str) -> Message {
    Message::method_call(NM_DEST, conn_path, NM_SETTINGS_CONN_IFACE, "GetSettings")
}

/// Build `org.freedesktop.NetworkManager.Settings.Connection.Delete()`.
pub(super) fn msg_delete_connection(conn_path: &str) -> Message {
    Message::method_call(NM_DEST, conn_path, NM_SETTINGS_CONN_IFACE, "Delete")
}

/// Build `org.freedesktop.DBus.Properties.GetAll(iface)`.
pub(super) fn msg_get_all_props(path: &str, iface: &str) -> Message {
    Message::method_call(NM_DEST, path, DBUS_PROPS_IFACE, "GetAll").arg(iface)
}

/// Build `org.freedesktop.DBus.Properties.Get(iface, prop)`.
pub(super) fn msg_get_prop(path: &str, iface: &str, prop: &str) -> Message {
    Message::property_get(NM_DEST, path, iface, prop)
}

/// Build `org.freedesktop.DBus.Properties.Set(NM_IFACE, "WirelessEnabled", enabled)`.
pub(super) fn msg_set_wireless_enabled(enabled: bool) -> Message {
    Message::method_call(NM_DEST, NM_PATH, DBUS_PROPS_IFACE, "Set")
        .arg(NM_IFACE)
        .arg("WirelessEnabled")
        .arg(Value::Variant(Box::new(Value::Boolean(enabled))))
}

/// Build `org.freedesktop.NetworkManager.Device.Wireless.GetAllAccessPoints()`.
pub(super) fn msg_get_all_access_points(dev_path: &str) -> Message {
    Message::method_call(NM_DEST, dev_path, NM_WIRELESS_IFACE, "GetAllAccessPoints")
}

/// Build `org.freedesktop.NetworkManager.Device.Wireless.RequestScan({})`.
pub(super) fn msg_request_scan(dev_path: &str) -> Message {
    Message::method_call(NM_DEST, dev_path, NM_WIRELESS_IFACE, "RequestScan")
        .arg(Value::dict_sv(Vec::new()))
}

/// Build `org.freedesktop.NetworkManager.Device.Disconnect()`.
pub(super) fn msg_device_disconnect(dev_path: &str) -> Message {
    Message::method_call(NM_DEST, dev_path, NM_DEVICE_IFACE, "Disconnect")
}

/// Build `org.freedesktop.NetworkManager.ActivateConnection(conn_path, dev_path, specific_object)`.
pub(super) fn msg_activate_connection(
    conn_path: &str,
    dev_path: &str,
    specific_object: &str,
) -> Message {
    Message::method_call(NM_DEST, NM_PATH, NM_IFACE, "ActivateConnection")
        .arg(Value::ObjectPath(conn_path.to_string()))
        .arg(Value::ObjectPath(dev_path.to_string()))
        .arg(Value::ObjectPath(specific_object.to_string()))
}

/// Build `org.freedesktop.NetworkManager.DeactivateConnection(active_path)`.
pub(super) fn msg_deactivate_connection(active_path: &str) -> Message {
    Message::method_call(NM_DEST, NM_PATH, NM_IFACE, "DeactivateConnection")
        .arg(Value::ObjectPath(active_path.to_string()))
}

/// Build `org.freedesktop.NetworkManager.AddAndActivateConnection(settings, dev_path, specific_object)`.
pub(super) fn msg_add_and_activate_wifi(
    dev_path: &str,
    ap_path: Option<&str>,
    ssid: &str,
    password: Option<&str>,
    security: WifiSecurity,
) -> Message {
    let specific_object = ap_path.filter(|p| is_valid_object_path(p)).unwrap_or("/");

    let conn_entries = vec![
        ("id".to_string(), Value::String(ssid.to_string())),
        ("type".to_string(), Value::String("802-11-wireless".to_string())),
    ];
    let ssid_bytes = Value::Array {
        elem_sig: "y".to_string(),
        items: ssid.as_bytes().iter().copied().map(Value::Byte).collect(),
    };
    let wireless_entries = vec![
        ("ssid".to_string(), ssid_bytes),
        ("mode".to_string(), Value::String("infrastructure".to_string())),
    ];

    let mut sections = vec![
        Value::DictEntry(
            Box::new(Value::String("connection".to_string())),
            Box::new(Value::dict_sv(conn_entries)),
        ),
        Value::DictEntry(
            Box::new(Value::String("802-11-wireless".to_string())),
            Box::new(Value::dict_sv(wireless_entries)),
        ),
    ];

    if let Some(psk) = password {
        let key_mgmt = security.nm_key_mgmt().unwrap_or("wpa-psk");
        let security_entries = vec![
            ("key-mgmt".to_string(), Value::String(key_mgmt.to_string())),
            ("psk".to_string(), Value::String(psk.to_string())),
        ];
        sections.push(Value::DictEntry(
            Box::new(Value::String("802-11-wireless-security".to_string())),
            Box::new(Value::dict_sv(security_entries)),
        ));
    }

    let settings = Value::Array { elem_sig: "{sa{sv}}".to_string(), items: sections };

    Message::method_call(NM_DEST, NM_PATH, NM_IFACE, "AddAndActivateConnection")
        .arg(settings)
        .arg(Value::ObjectPath(dev_path.to_string()))
        .arg(Value::ObjectPath(specific_object.to_string()))
}

pub(super) fn unwrap_variant(mut v: &Value) -> &Value {
    while let Value::Variant(inner) = v {
        v = inner.as_ref();
    }
    v
}

pub(super) fn val_str(v: &Value) -> Option<&str> {
    match unwrap_variant(v) {
        Value::String(s) | Value::ObjectPath(s) => Some(s.as_str()),
        _ => None,
    }
}

pub(super) fn val_bool(v: &Value) -> Option<bool> {
    match unwrap_variant(v) {
        Value::Boolean(b) => Some(*b),
        _ => None,
    }
}

pub(super) fn val_u8(v: &Value) -> Option<u8> {
    match unwrap_variant(v) {
        Value::Byte(b) => Some(*b),
        _ => None,
    }
}

pub(super) fn val_u32(v: &Value) -> Option<u32> {
    match unwrap_variant(v) {
        Value::Uint32(n) => Some(*n),
        _ => None,
    }
}

pub(super) fn val_bytes(v: &Value) -> Option<Vec<u8>> {
    let Value::Array { elem_sig, items } = unwrap_variant(v) else {
        return None;
    };
    if elem_sig != "y" {
        return None;
    }
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        match item {
            Value::Byte(b) => out.push(*b),
            _ => return None,
        }
    }
    Some(out)
}

pub(super) fn val_dict_sv<'a>(v: &'a Value) -> Option<HashMap<&'a str, &'a Value>> {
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

pub(super) fn decode_object_path_array(msg: &Message) -> Vec<String> {
    let Some(first) = msg.body().first() else {
        return Vec::new();
    };
    let Value::Array { items, .. } = unwrap_variant(first) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(val_str)
        .map(str::to_string)
        .collect()
}

pub(super) fn decode_prop_bool(msg: &Message) -> Option<bool> {
    msg.body().first().and_then(val_bool)
}

pub(super) fn decode_prop_u32(msg: &Message) -> Option<u32> {
    msg.body().first().and_then(val_u32)
}

pub(super) fn decode_prop_str(msg: &Message) -> Option<String> {
    msg.body().first().and_then(val_str).map(str::to_string)
}

pub(super) fn decode_prop_object_path_array(msg: &Message) -> Vec<String> {
    decode_object_path_array(msg)
}

pub(super) fn decode_connection_settings(conn_path: &str, msg: &Message) -> ParsedSavedConnection {
    let Some(first) = msg.body().first() else {
        return ParsedSavedConnection::Other;
    };
    let Value::Array { elem_sig, items } = unwrap_variant(first) else {
        return ParsedSavedConnection::Other;
    };
    if elem_sig != "{sa{sv}}" {
        return ParsedSavedConnection::Other;
    }

    let mut sections: HashMap<&str, HashMap<&str, &Value>> = HashMap::with_capacity(items.len());
    for item in items {
        let Value::DictEntry(sec_key, sec_val) = item else {
            return ParsedSavedConnection::Other;
        };
        let Value::String(sec_name) = sec_key.as_ref() else {
            return ParsedSavedConnection::Other;
        };
        let Some(sec_dict) = val_dict_sv(sec_val.as_ref()) else {
            return ParsedSavedConnection::Other;
        };
        sections.insert(sec_name.as_str(), sec_dict);
    }

    if let Some(ssid_bytes) = sections
        .get("802-11-wireless")
        .and_then(|wireless| wireless.get("ssid").copied())
        .and_then(val_bytes)
    {
        return match decode_ssid(&ssid_bytes) {
            Some(ssid) => ParsedSavedConnection::Wifi { path: conn_path.to_string(), ssid },
            None => ParsedSavedConnection::Other,
        };
    }

    if let Some(conn_section) = sections.get("connection") {
        let conn_type = conn_section.get("type").copied().and_then(val_str);
        if matches!(conn_type, Some("vpn" | "wireguard")) {
            let uuid = conn_section
                .get("uuid")
                .copied()
                .and_then(val_str)
                .unwrap_or_default()
                .to_string();
            let name = conn_section
                .get("id")
                .copied()
                .and_then(val_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| (!uuid.is_empty()).then(|| uuid.clone()));
            if let Some(name) = name {
                let service_type = sections
                    .get("vpn")
                    .and_then(|s| s.get("service-type").copied())
                    .and_then(val_str);
                let vpn_type = format_vpn_type(conn_type, service_type);
                let autoconnect = conn_section
                    .get("autoconnect")
                    .copied()
                    .and_then(val_bool)
                    .unwrap_or(true);
                return ParsedSavedConnection::Vpn(SavedVpn {
                    path: conn_path.to_string(),
                    name,
                    uuid,
                    vpn_type,
                    autoconnect,
                });
            }
        }
    }

    ParsedSavedConnection::Other
}

pub(super) fn decode_ip4_config(msg: &Message) -> ParsedIp4Config {
    let empty = ParsedIp4Config { ipv4: None, gateway: None, dns: Vec::new() };
    let Some(first) = msg.body().first() else {
        return empty;
    };
    let Some(props) = val_dict_sv(first) else {
        return empty;
    };

    let ipv4 = props
        .get("AddressData")
        .copied()
        .and_then(|v| match unwrap_variant(v) {
            Value::Array { elem_sig, items } if elem_sig == "a{sv}" => Some(items),
            _ => None,
        })
        .and_then(|entries| {
            entries.iter().find_map(|entry| {
                let dict = val_dict_sv(entry)?;
                let addr = dict
                    .get("address")
                    .copied()
                    .and_then(val_str)
                    .filter(|s| !s.is_empty())?;
                let prefix = dict.get("prefix").copied().and_then(val_u32);
                Some(match prefix {
                    Some(p) => format!("{addr}/{p}"),
                    None => addr.to_string(),
                })
            })
        });

    let gateway = props
        .get("Gateway")
        .copied()
        .and_then(val_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let mut dns: Vec<String> = props
        .get("NameserverData")
        .copied()
        .and_then(|v| match unwrap_variant(v) {
            Value::Array { elem_sig, items } if elem_sig == "a{sv}" => Some(items),
            _ => None,
        })
        .map(|entries| {
            entries
                .iter()
                .filter_map(|entry| {
                    let dict = val_dict_sv(entry)?;
                    dict.get("address")
                        .copied()
                        .and_then(val_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                })
                .collect()
        })
        .unwrap_or_default();

    if dns.is_empty() {
        if let Some(Value::Array { elem_sig, items }) =
            props.get("Nameservers").copied().map(unwrap_variant)
        {
            if elem_sig == "u" {
                dns = items
                    .iter()
                    .filter_map(val_u32)
                    .map(format_ipv4_nm_u32)
                    .collect();
            }
        }
    }

    ParsedIp4Config { ipv4, gateway, dns }
}

pub(super) fn decode_device_props(msg: &Message) -> Option<ParsedDeviceProps> {
    let props = val_dict_sv(msg.body().first()?)?;
    Some(ParsedDeviceProps {
        device_type: props.get("DeviceType").copied().and_then(val_u32),
        state: props.get("State").copied().and_then(val_u32).unwrap_or(0),
        interface: props
            .get("Interface")
            .copied()
            .and_then(val_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        hw_address: props
            .get("HwAddress")
            .copied()
            .and_then(val_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        ip4_config: props
            .get("Ip4Config")
            .copied()
            .and_then(val_str)
            .filter(|s| !s.is_empty() && *s != "/")
            .map(str::to_string),
    })
}

pub(super) fn decode_active_conn_props(msg: &Message) -> Option<ParsedActiveConnProps> {
    let props = val_dict_sv(msg.body().first()?)?;
    let has_vpn_iface = props
        .get("Vpn")
        .copied()
        .and_then(val_bool)
        .unwrap_or(false);
    let is_vpn = has_vpn_iface
        || matches!(props.get("Type").copied().and_then(val_str), Some("vpn" | "wireguard"));
    Some(ParsedActiveConnProps {
        has_vpn_iface,
        is_vpn,
        connection_path: props
            .get("Connection")
            .copied()
            .and_then(val_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        state: props.get("State").copied().and_then(val_u32).unwrap_or(0),
        ip4_config: props
            .get("Ip4Config")
            .copied()
            .and_then(val_str)
            .filter(|s| !s.is_empty() && *s != "/")
            .map(str::to_string),
    })
}

pub(super) fn decode_ap_props(msg: &Message) -> Option<ParsedApProps> {
    let props = val_dict_sv(msg.body().first()?)?;
    let raw_ssid = props.get("Ssid").copied().and_then(val_bytes)?;
    let ssid = decode_ssid(&raw_ssid)?;
    let strength = props
        .get("Strength")
        .copied()
        .and_then(val_u8)
        .unwrap_or(0)
        .min(100);
    let flags = props.get("Flags").copied().and_then(val_u32).unwrap_or(0);
    let wpa_flags = props
        .get("WpaFlags")
        .copied()
        .and_then(val_u32)
        .unwrap_or(0);
    let rsn_flags = props
        .get("RsnFlags")
        .copied()
        .and_then(val_u32)
        .unwrap_or(0);
    Some(ParsedApProps { ssid, strength, flags, wpa_flags, rsn_flags })
}

pub(super) fn decode_add_and_activate_reply(msg: &Message) -> Option<String> {
    match msg.body() {
        [Value::ObjectPath(conn_path), Value::ObjectPath(_)] => Some(conn_path.clone()),
        _ => None,
    }
}

pub(super) fn decode_activate_reply(msg: &Message) -> Option<String> {
    match msg.body() {
        [Value::ObjectPath(active_path)] => Some(active_path.clone()),
        _ => None,
    }
}

pub(super) fn decode_u32_pair(msg: &Message) -> Option<(u32, u32)> {
    match msg.body() {
        [a, b] => Some((val_u32(a)?, val_u32(b)?)),
        _ => None,
    }
}

pub(super) fn decode_device_state_changed(msg: &Message) -> Option<(u32, u32, u32)> {
    match msg.body() {
        [a, b, c] => Some((val_u32(a)?, val_u32(b)?, val_u32(c)?)),
        _ => None,
    }
}

pub(super) fn decode_properties_changed_has_key(msg: &Message, key: &str) -> bool {
    let Some(changed) = msg.body().get(1) else {
        return false;
    };
    let Some(dict) = val_dict_sv(changed) else {
        return false;
    };
    dict.contains_key(key)
}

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

    fn settings_dict(sections: Vec<(&str, Vec<(&str, Value)>)>) -> Value {
        Value::Array {
            elem_sig: "{sa{sv}}".to_string(),
            items: sections
                .into_iter()
                .map(|(sec, entries)| {
                    Value::DictEntry(
                        Box::new(Value::String(sec.to_string())),
                        Box::new(Value::dict_sv(
                            entries
                                .into_iter()
                                .map(|(k, v)| (k.to_string(), v))
                                .collect(),
                        )),
                    )
                })
                .collect(),
        }
    }

    fn bytes_val(bytes: &[u8]) -> Value {
        Value::Array {
            elem_sig: "y".to_string(),
            items: bytes.iter().copied().map(Value::Byte).collect(),
        }
    }

    #[test]
    fn add_and_activate_wifi_encodes_open_and_wpa_psk_and_sae_wire_roundtrip() {
        let open = wire_roundtrip(msg_add_and_activate_wifi(
            "/org/freedesktop/NetworkManager/Devices/2",
            Some("/org/freedesktop/NetworkManager/AccessPoint/7"),
            "CafeWifi",
            None,
            WifiSecurity::Open,
        ));
        assert_eq!(open.destination(), Some(NM_DEST));
        assert_eq!(open.path(), Some(NM_PATH));
        assert_eq!(open.interface(), Some(NM_IFACE));
        assert_eq!(open.member(), Some("AddAndActivateConnection"));
        assert_eq!(open.body().len(), 3);
        assert_eq!(val_str(&open.body()[1]), Some("/org/freedesktop/NetworkManager/Devices/2"));
        assert_eq!(val_str(&open.body()[2]), Some("/org/freedesktop/NetworkManager/AccessPoint/7"));
        let Value::Array { elem_sig, items } = &open.body()[0] else {
            panic!("expected a{{sa{{sv}}}} array");
        };
        assert_eq!(elem_sig, "{sa{sv}}");
        assert_eq!(items.len(), 2);

        let wpa = wire_roundtrip(msg_add_and_activate_wifi(
            "/org/freedesktop/NetworkManager/Devices/2",
            Some("invalid path"),
            "HomeNet",
            Some("secret123"),
            WifiSecurity::WpaPsk,
        ));
        assert_eq!(val_str(&wpa.body()[2]), Some("/"));
        let Value::Array { items: wpa_secs, .. } = &wpa.body()[0] else {
            panic!("expected a{{sa{{sv}}}} array");
        };
        assert_eq!(wpa_secs.len(), 3);
        let Value::DictEntry(sec_k, sec_v) = &wpa_secs[2] else {
            panic!("expected dict entry");
        };
        assert_eq!(val_str(sec_k), Some("802-11-wireless-security"));
        let sec_dict = val_dict_sv(sec_v).unwrap();
        assert_eq!(sec_dict.get("key-mgmt").copied().and_then(val_str), Some("wpa-psk"));
        assert_eq!(sec_dict.get("psk").copied().and_then(val_str), Some("secret123"));

        let sae = wire_roundtrip(msg_add_and_activate_wifi(
            "/org/freedesktop/NetworkManager/Devices/2",
            None,
            "ModernNet",
            Some("wpa3pass"),
            WifiSecurity::Wpa3Sae,
        ));
        assert_eq!(val_str(&sae.body()[2]), Some("/"));
        let Value::Array { items: sae_secs, .. } = &sae.body()[0] else {
            panic!("expected a{{sa{{sv}}}} array");
        };
        let Value::DictEntry(_, sae_sec_v) = &sae_secs[2] else {
            panic!("expected dict entry");
        };
        let sae_dict = val_dict_sv(sae_sec_v).unwrap();
        assert_eq!(sae_dict.get("key-mgmt").copied().and_then(val_str), Some("sae"));
        assert_eq!(sae_dict.get("psk").copied().and_then(val_str), Some("wpa3pass"));
    }

    #[test]
    fn decode_connection_settings_parses_wifi_vpn_wireguard_and_other() {
        let wifi_msg = wire_roundtrip(Message::method_return(1, None).arg(settings_dict(vec![
            (
                "connection",
                vec![
                    ("id", Value::String("Home".into())),
                    ("type", Value::String("802-11-wireless".into())),
                ],
            ),
            ("802-11-wireless", vec![("ssid", bytes_val(b"HomeNet\0"))]),
        ])));
        assert_eq!(
            decode_connection_settings("/org/freedesktop/NetworkManager/Settings/1", &wifi_msg),
            ParsedSavedConnection::Wifi {
                path: "/org/freedesktop/NetworkManager/Settings/1".to_string(),
                ssid: "HomeNet".to_string(),
            }
        );

        let vpn_msg = wire_roundtrip(Message::method_return(2, None).arg(settings_dict(vec![
            (
                "connection",
                vec![
                    ("id", Value::String("CorpVPN".into())),
                    ("uuid", Value::String("uuid-1".into())),
                    ("type", Value::String("vpn".into())),
                    ("autoconnect", Value::Boolean(false)),
                ],
            ),
            (
                "vpn",
                vec![(
                    "service-type",
                    Value::String("org.freedesktop.NetworkManager.openvpn".into()),
                )],
            ),
        ])));
        assert_eq!(
            decode_connection_settings("/org/freedesktop/NetworkManager/Settings/2", &vpn_msg),
            ParsedSavedConnection::Vpn(SavedVpn {
                path: "/org/freedesktop/NetworkManager/Settings/2".to_string(),
                name: "CorpVPN".to_string(),
                uuid: "uuid-1".to_string(),
                vpn_type: "OpenVPN".to_string(),
                autoconnect: false,
            })
        );

        // WireGuard without explicit id falls back to uuid and default autoconnect=true.
        let wg_msg = wire_roundtrip(Message::method_return(3, None).arg(settings_dict(vec![(
            "connection",
            vec![
                ("uuid", Value::String("wg-uuid-9".into())),
                ("type", Value::String("wireguard".into())),
            ],
        )])));
        assert_eq!(
            decode_connection_settings("/org/freedesktop/NetworkManager/Settings/3", &wg_msg),
            ParsedSavedConnection::Vpn(SavedVpn {
                path: "/org/freedesktop/NetworkManager/Settings/3".to_string(),
                name: "wg-uuid-9".to_string(),
                uuid: "wg-uuid-9".to_string(),
                vpn_type: "WireGuard".to_string(),
                autoconnect: true,
            })
        );

        let eth_msg = wire_roundtrip(Message::method_return(4, None).arg(settings_dict(vec![(
            "connection",
            vec![
                ("id", Value::String("Wired 1".into())),
                ("type", Value::String("802-3-ethernet".into())),
            ],
        )])));
        assert_eq!(
            decode_connection_settings("/org/freedesktop/NetworkManager/Settings/4", &eth_msg),
            ParsedSavedConnection::Other
        );
    }

    #[test]
    fn decode_ip4_config_parses_address_gateway_nameserver_data_and_u32_fallback() {
        let addr_data = Value::Array {
            elem_sig: "a{sv}".to_string(),
            items: vec![Value::dict_sv(vec![
                ("address".to_string(), Value::String("192.168.1.42".into())),
                ("prefix".to_string(), Value::Uint32(24)),
            ])],
        };
        let ns_data = Value::Array {
            elem_sig: "a{sv}".to_string(),
            items: vec![
                Value::dict_sv(vec![("address".to_string(), Value::String("1.1.1.1".into()))]),
                Value::dict_sv(vec![("address".to_string(), Value::String("8.8.8.8".into()))]),
            ],
        };
        let msg = wire_roundtrip(Message::method_return(1, None).arg(Value::dict_sv(vec![
            ("AddressData".to_string(), addr_data),
            ("Gateway".to_string(), Value::String("192.168.1.1".into())),
            ("NameserverData".to_string(), ns_data),
        ])));
        assert_eq!(
            decode_ip4_config(&msg),
            ParsedIp4Config {
                ipv4: Some("192.168.1.42/24".to_string()),
                gateway: Some("192.168.1.1".to_string()),
                dns: vec!["1.1.1.1".to_string(), "8.8.8.8".to_string()],
            }
        );

        let dns_u32 = u32::from_ne_bytes([9, 9, 9, 9]);
        let fallback_msg =
            wire_roundtrip(Message::method_return(2, None).arg(Value::dict_sv(vec![
                (
                    "AddressData".to_string(),
                    Value::Array {
                        elem_sig: "a{sv}".to_string(),
                        items: vec![Value::dict_sv(vec![(
                            "address".to_string(),
                            Value::String("10.0.0.5".into()),
                        )])],
                    },
                ),
                ("Gateway".to_string(), Value::String(String::new())),
                (
                    "Nameservers".to_string(),
                    Value::Array {
                        elem_sig: "u".to_string(),
                        items: vec![Value::Uint32(dns_u32)],
                    },
                ),
            ])));
        assert_eq!(
            decode_ip4_config(&fallback_msg),
            ParsedIp4Config {
                ipv4: Some("10.0.0.5".to_string()),
                gateway: None,
                dns: vec!["9.9.9.9".to_string()],
            }
        );
    }

    #[test]
    fn decode_device_active_conn_and_ap_props_extract_expected_fields() {
        let dev_msg = wire_roundtrip(Message::method_return(1, None).arg(Value::dict_sv(vec![
            ("DeviceType".to_string(), Value::Uint32(2)),
            ("State".to_string(), Value::Uint32(100)),
            ("Interface".to_string(), Value::String("wlan0".into())),
            ("HwAddress".to_string(), Value::String("AA:BB:CC:DD:EE:FF".into())),
            (
                "Ip4Config".to_string(),
                Value::ObjectPath("/org/freedesktop/NetworkManager/IP4Config/3".into()),
            ),
        ])));
        assert_eq!(
            decode_device_props(&dev_msg),
            Some(ParsedDeviceProps {
                device_type: Some(2),
                state: 100,
                interface: Some("wlan0".to_string()),
                hw_address: Some("AA:BB:CC:DD:EE:FF".to_string()),
                ip4_config: Some("/org/freedesktop/NetworkManager/IP4Config/3".to_string()),
            })
        );

        let dev_root_ip4 =
            wire_roundtrip(Message::method_return(1, None).arg(Value::dict_sv(vec![
                ("DeviceType".to_string(), Value::Uint32(1)),
                ("State".to_string(), Value::Uint32(20)),
                ("Ip4Config".to_string(), Value::ObjectPath("/".into())),
            ])));
        assert_eq!(
            decode_device_props(&dev_root_ip4),
            Some(ParsedDeviceProps {
                device_type: Some(1),
                state: 20,
                interface: None,
                hw_address: None,
                ip4_config: None,
            })
        );

        let ac_wg_msg = wire_roundtrip(Message::method_return(2, None).arg(Value::dict_sv(vec![
            ("Vpn".to_string(), Value::Boolean(false)),
            ("Type".to_string(), Value::String("wireguard".into())),
            (
                "Connection".to_string(),
                Value::ObjectPath("/org/freedesktop/NetworkManager/Settings/9".into()),
            ),
            ("State".to_string(), Value::Uint32(2)),
            (
                "Ip4Config".to_string(),
                Value::ObjectPath("/org/freedesktop/NetworkManager/IP4Config/8".into()),
            ),
        ])));
        assert_eq!(
            decode_active_conn_props(&ac_wg_msg),
            Some(ParsedActiveConnProps {
                has_vpn_iface: false,
                is_vpn: true,
                connection_path: Some("/org/freedesktop/NetworkManager/Settings/9".to_string()),
                state: 2,
                ip4_config: Some("/org/freedesktop/NetworkManager/IP4Config/8".to_string()),
            })
        );

        let ap_msg = wire_roundtrip(Message::method_return(3, None).arg(Value::dict_sv(vec![
            ("Ssid".to_string(), bytes_val(b"Studio5G")),
            ("Strength".to_string(), Value::Byte(120)),
            ("Flags".to_string(), Value::Uint32(1)),
            ("WpaFlags".to_string(), Value::Uint32(0)),
            ("RsnFlags".to_string(), Value::Uint32(0x0400)),
        ])));
        assert_eq!(
            decode_ap_props(&ap_msg),
            Some(ParsedApProps {
                ssid: "Studio5G".to_string(),
                strength: 100,
                flags: 1,
                wpa_flags: 0,
                rsn_flags: 0x0400,
            })
        );
    }

    #[test]
    fn decode_signals_and_properties_changed_last_scan() {
        let vpn_sig = wire_roundtrip(
            Message::signal(
                "/org/freedesktop/NetworkManager/ActiveConnection/5",
                NM_VPN_CONN_IFACE,
                "VpnStateChanged",
            )
            .arg(6u32)
            .arg(9u32),
        );
        assert_eq!(decode_u32_pair(&vpn_sig), Some((6, 9)));

        let dev_sig = wire_roundtrip(
            Message::signal(
                "/org/freedesktop/NetworkManager/Devices/2",
                NM_DEVICE_IFACE,
                "StateChanged",
            )
            .arg(120u32)
            .arg(50u32)
            .arg(7u32),
        );
        assert_eq!(decode_device_state_changed(&dev_sig), Some((120, 50, 7)));

        let last_scan_sig = wire_roundtrip(
            Message::signal(
                "/org/freedesktop/NetworkManager/Devices/2",
                DBUS_PROPS_IFACE,
                "PropertiesChanged",
            )
            .arg(NM_WIRELESS_IFACE)
            .arg(Value::dict_sv(vec![("LastScan".to_string(), Value::Int64(123_456))]))
            .arg(Value::string_array(Vec::new())),
        );
        assert!(decode_properties_changed_has_key(&last_scan_sig, "LastScan"));
        assert!(!decode_properties_changed_has_key(&last_scan_sig, "Bitrate"));
    }

    #[test]
    fn is_valid_object_path_accepts_nm_paths_and_rejects_malformed() {
        assert!(is_valid_object_path("/"));
        assert!(is_valid_object_path("/org/freedesktop/NetworkManager/Devices/2"));
        assert!(is_valid_object_path("/a_b/C_0"));

        assert!(!is_valid_object_path(""));
        assert!(!is_valid_object_path("org/freedesktop/NetworkManager"));
        assert!(!is_valid_object_path("/org/freedesktop/NetworkManager/"));
        assert!(!is_valid_object_path("/org//freedesktop"));
        assert!(!is_valid_object_path("/org/freedesktop/bad-path"));
        assert!(!is_valid_object_path("/org/freedesktop/bad path"));
    }

    #[test]
    fn message_builders_and_scalar_decoders_wire_roundtrip() {
        for msg in [
            msg_get_devices(),
            msg_list_connections(),
            msg_get_settings("/org/freedesktop/NetworkManager/Settings/1"),
            msg_delete_connection("/org/freedesktop/NetworkManager/Settings/1"),
            msg_get_all_props("/org/freedesktop/NetworkManager/Devices/2", NM_DEVICE_IFACE),
            msg_get_prop(NM_PATH, NM_IFACE, "WirelessEnabled"),
            msg_set_wireless_enabled(true),
            msg_get_all_access_points("/org/freedesktop/NetworkManager/Devices/2"),
            msg_request_scan("/org/freedesktop/NetworkManager/Devices/2"),
            msg_device_disconnect("/org/freedesktop/NetworkManager/Devices/2"),
            msg_activate_connection(
                "/org/freedesktop/NetworkManager/Settings/1",
                "/org/freedesktop/NetworkManager/Devices/2",
                "/",
            ),
            msg_deactivate_connection("/org/freedesktop/NetworkManager/ActiveConnection/3"),
        ] {
            let decoded = wire_roundtrip(msg.clone());
            assert_eq!(decoded.path(), msg.path());
            assert_eq!(decoded.interface(), msg.interface());
            assert_eq!(decoded.member(), msg.member());
        }

        let prop_bool = wire_roundtrip(
            Message::method_return(1, None).arg(Value::Variant(Box::new(Value::Boolean(true)))),
        );
        assert_eq!(decode_prop_bool(&prop_bool), Some(true));

        let prop_u32 = wire_roundtrip(
            Message::method_return(2, None).arg(Value::Variant(Box::new(Value::Uint32(70)))),
        );
        assert_eq!(decode_prop_u32(&prop_u32), Some(70));

        let prop_str = wire_roundtrip(
            Message::method_return(3, None)
                .arg(Value::Variant(Box::new(Value::ObjectPath("/ac/1".into())))),
        );
        assert_eq!(decode_prop_str(&prop_str).as_deref(), Some("/ac/1"));

        let paths = wire_roundtrip(Message::method_return(4, None).arg(Value::Array {
            elem_sig: "o".to_string(),
            items: vec![
                Value::ObjectPath("/org/freedesktop/NetworkManager/Devices/1".into()),
                Value::ObjectPath("/org/freedesktop/NetworkManager/Devices/2".into()),
            ],
        }));
        assert_eq!(
            decode_object_path_array(&paths),
            vec![
                "/org/freedesktop/NetworkManager/Devices/1",
                "/org/freedesktop/NetworkManager/Devices/2",
            ]
        );
        let prop_paths = wire_roundtrip(Message::method_return(5, None).arg(Value::Variant(
            Box::new(Value::Array {
                elem_sig: "o".to_string(),
                items: vec![Value::ObjectPath("/ac/1".into())],
            }),
        )));
        assert_eq!(decode_prop_object_path_array(&prop_paths), vec!["/ac/1"]);

        let add_reply = wire_roundtrip(
            Message::method_return(6, None)
                .arg(Value::ObjectPath("/org/freedesktop/NetworkManager/Settings/11".into()))
                .arg(Value::ObjectPath(
                    "/org/freedesktop/NetworkManager/ActiveConnection/12".into(),
                )),
        );
        assert_eq!(
            decode_add_and_activate_reply(&add_reply).as_deref(),
            Some("/org/freedesktop/NetworkManager/Settings/11")
        );

        let act_reply =
            wire_roundtrip(Message::method_return(7, None).arg(Value::ObjectPath(
                "/org/freedesktop/NetworkManager/ActiveConnection/12".into(),
            )));
        assert_eq!(
            decode_activate_reply(&act_reply).as_deref(),
            Some("/org/freedesktop/NetworkManager/ActiveConnection/12")
        );
    }
}
