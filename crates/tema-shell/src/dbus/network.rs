use std::{
    collections::HashMap,
    os::fd::OwnedFd,
    sync::{Arc, Mutex},
    time::Duration,
};

use zbus::{
    fdo::{PropertiesChangedStream, PropertiesProxy},
    names::InterfaceName,
    Connection, ObjectPath, OwnedObjectPath, OwnedVariant, Variant,
};

use {
    super::{extract_bytes, extract_str, unwrap_variant, update_snapshot, DbusSnapshot},
    crate::network::{
        ap_is_secured, decode_ssid, dedup_and_sort_aps, format_ipv4_nm_u32, format_vpn_type,
        run_command_with_timeout, ActiveNetworkDetails, NetworkCommand, VpnBusyOp, VpnConnection,
        WifiAccessPoint, WifiConnectionStage, WifiState, WiredState, NM_ACTIVE_CONN_IFACE,
        NM_AP_IFACE, NM_DEST, NM_DEVICE_IFACE, NM_DEVICE_STATE_ACTIVATED, NM_DEVICE_STATE_FAILED,
        NM_DEVICE_TYPE_ETHERNET, NM_DEVICE_TYPE_WIFI, NM_IFACE, NM_IP4CONFIG_IFACE, NM_PATH,
        NM_SETTINGS_CONN_IFACE, NM_SETTINGS_IFACE, NM_SETTINGS_PATH, NM_WIRELESS_IFACE,
    },
};

const NM_IFACE_NAME: InterfaceName<'static> = InterfaceName::from_static_str_unchecked(NM_IFACE);
const NM_DEVICE_IFACE_NAME: InterfaceName<'static> =
    InterfaceName::from_static_str_unchecked(NM_DEVICE_IFACE);
const NM_WIRELESS_IFACE_NAME: InterfaceName<'static> =
    InterfaceName::from_static_str_unchecked(NM_WIRELESS_IFACE);
const NM_AP_IFACE_NAME: InterfaceName<'static> =
    InterfaceName::from_static_str_unchecked(NM_AP_IFACE);
const NM_IP4CONFIG_IFACE_NAME: InterfaceName<'static> =
    InterfaceName::from_static_str_unchecked(NM_IP4CONFIG_IFACE);
const NM_ACTIVE_CONN_IFACE_NAME: InterfaceName<'static> =
    InterfaceName::from_static_str_unchecked(NM_ACTIVE_CONN_IFACE);

struct SavedVpn {
    path: OwnedObjectPath,
    name: String,
    uuid: String,
    vpn_type: String,
    autoconnect: bool,
}

async fn list_saved_connections(
    conn: &Connection,
) -> (Vec<(OwnedObjectPath, String)>, Vec<SavedVpn>) {
    let list_reply = match conn
        .call_method(
            Some(NM_DEST),
            NM_SETTINGS_PATH,
            Some(NM_SETTINGS_IFACE),
            "ListConnections",
            &(),
        )
        .await
    {
        Ok(r) => r,
        Err(err) => {
            log::warn!("networkmanager ListConnections failed: {err}");
            return (Vec::new(), Vec::new());
        }
    };

    let conn_paths: Vec<OwnedObjectPath> = match list_reply.body().deserialize() {
        Ok(paths) => paths,
        Err(err) => {
            log::warn!("networkmanager ListConnections deserialize failed: {err}");
            return (Vec::new(), Vec::new());
        }
    };

    let mut wifi = Vec::new();
    let mut vpns = Vec::new();
    for conn_path in conn_paths {
        let Ok(reply) = conn
            .call_method(
                Some(NM_DEST),
                conn_path.as_str(),
                Some(NM_SETTINGS_CONN_IFACE),
                "GetSettings",
                &(),
            )
            .await
        else {
            continue;
        };
        let Ok(settings) = reply
            .body()
            .deserialize::<HashMap<String, HashMap<String, OwnedVariant>>>()
        else {
            continue;
        };
        if let Some(ssid_bytes) = settings
            .get("802-11-wireless")
            .and_then(|wireless| wireless.get("ssid"))
            .and_then(|v| extract_bytes(v))
        {
            if let Some(ssid) = decode_ssid(&ssid_bytes) {
                wifi.push((conn_path, ssid));
            }
            continue;
        }
        if let Some(conn_section) = settings.get("connection") {
            let conn_type = conn_section.get("type").and_then(|v| extract_str(v));
            if matches!(conn_type.as_deref(), Some("vpn" | "wireguard")) {
                let uuid = conn_section
                    .get("uuid")
                    .and_then(|v| extract_str(v))
                    .unwrap_or_default();
                let name = conn_section
                    .get("id")
                    .and_then(|v| extract_str(v))
                    .filter(|s| !s.is_empty())
                    .or_else(|| if !uuid.is_empty() { Some(uuid.clone()) } else { None });
                if let Some(name) = name {
                    let service_type = settings
                        .get("vpn")
                        .and_then(|s| s.get("service-type"))
                        .and_then(|v| extract_str(v));
                    let vpn_type = format_vpn_type(conn_type.as_deref(), service_type.as_deref());
                    let autoconnect = conn_section
                        .get("autoconnect")
                        .and_then(|v| bool::try_from(unwrap_variant(v)).ok())
                        .unwrap_or(true);
                    vpns.push(SavedVpn { path: conn_path, name, uuid, vpn_type, autoconnect });
                }
            }
        }
    }
    (wifi, vpns)
}

async fn list_saved_wifi_connections(conn: &Connection) -> Vec<(OwnedObjectPath, String)> {
    list_saved_connections(conn).await.0
}

async fn fetch_ip4_config(
    conn: &Connection,
    ip4_path: &str,
) -> (Option<String>, Option<String>, Vec<String>) {
    if ip4_path.is_empty() || ip4_path == "/" {
        return (None, None, Vec::new());
    }
    let Ok(proxy) = PropertiesProxy::builder(conn)
        .destination(NM_DEST)
        .path(ip4_path)
        .build()
        .await
    else {
        return (None, None, Vec::new());
    };
    let Ok(props) = proxy.get_all(NM_IP4CONFIG_IFACE_NAME).await else {
        return (None, None, Vec::new());
    };

    let ipv4 = props
        .get("AddressData")
        .and_then(|v| unwrap_variant(v).try_to_owned().ok())
        .and_then(|ov| Vec::<HashMap<String, OwnedVariant>>::try_from(ov).ok())
        .and_then(|entries| {
            entries.into_iter().find_map(|entry| {
                let addr = entry
                    .get("address")
                    .and_then(|v| extract_str(v))
                    .filter(|s| !s.is_empty())?;
                let prefix = entry
                    .get("prefix")
                    .and_then(|v| u32::try_from(unwrap_variant(v)).ok());
                Some(match prefix {
                    Some(p) => format!("{addr}/{p}"),
                    None => addr,
                })
            })
        });

    let gateway = props
        .get("Gateway")
        .and_then(|v| extract_str(v))
        .filter(|s| !s.is_empty());

    let mut dns: Vec<String> = props
        .get("NameserverData")
        .and_then(|v| unwrap_variant(v).try_to_owned().ok())
        .and_then(|ov| Vec::<HashMap<String, OwnedVariant>>::try_from(ov).ok())
        .map(|entries| {
            entries
                .into_iter()
                .filter_map(|entry| {
                    entry
                        .get("address")
                        .and_then(|v| extract_str(v))
                        .filter(|s| !s.is_empty())
                })
                .collect()
        })
        .unwrap_or_default();

    if dns.is_empty() {
        if let Some(raw_ns) = props
            .get("Nameservers")
            .and_then(|v| unwrap_variant(v).try_to_owned().ok())
            .and_then(|ov| Vec::<u32>::try_from(ov).ok())
        {
            dns = raw_ns.into_iter().map(format_ipv4_nm_u32).collect();
        }
    }

    (ipv4, gateway, dns)
}

async fn fetch_active_vpn_map(
    conn: &Connection,
    nm_props: &PropertiesProxy<'_>,
) -> HashMap<String, (String, Option<String>)> {
    let mut active_vpns = HashMap::new();
    let active_paths: Vec<OwnedObjectPath> = nm_props
        .get(NM_IFACE_NAME, "ActiveConnections")
        .await
        .ok()
        .and_then(|v| unwrap_variant(&v).try_to_owned().ok())
        .and_then(|ov| Vec::<OwnedObjectPath>::try_from(ov).ok())
        .unwrap_or_default();

    for active_path in active_paths {
        let Ok(active_props) = PropertiesProxy::builder(conn)
            .destination(NM_DEST)
            .path(active_path.as_str())
            .build()
            .await
        else {
            continue;
        };
        let Ok(props) = active_props.get_all(NM_ACTIVE_CONN_IFACE_NAME).await else {
            continue;
        };
        let is_vpn = props
            .get("Vpn")
            .and_then(|v| bool::try_from(unwrap_variant(v)).ok())
            .unwrap_or(false)
            || matches!(
                props.get("Type").and_then(|v| extract_str(v)).as_deref(),
                Some("vpn" | "wireguard")
            );
        if !is_vpn {
            continue;
        }
        if let Some(conn_path) = props
            .get("Connection")
            .and_then(|v| extract_str(v))
            .filter(|s| !s.is_empty())
        {
            let ipv4 = match props
                .get("Ip4Config")
                .and_then(|v| extract_str(v))
                .filter(|p| !p.is_empty() && p != "/")
            {
                Some(ip4_path) => fetch_ip4_config(conn, &ip4_path).await.0,
                None => None,
            };
            active_vpns.insert(conn_path, (active_path.to_string(), ipv4));
        }
    }

    active_vpns
}

async fn fetch_wifi_state(conn: &Connection) -> (WifiState, u32) {
    let nm_props = match PropertiesProxy::builder(conn)
        .destination(NM_DEST)
        .path(NM_PATH)
        .build()
        .await
    {
        Ok(p) => p,
        Err(err) => {
            log::debug!("networkmanager properties proxy unavailable: {err}");
            return (WifiState::default(), 0);
        }
    };

    let enabled = match nm_props.get(NM_IFACE_NAME, "WirelessEnabled").await {
        Ok(val) => bool::try_from(unwrap_variant(&val)).unwrap_or(false),
        Err(err) => {
            log::debug!("networkmanager WirelessEnabled unavailable: {err}");
            false
        }
    };

    let devices_reply = match conn
        .call_method(Some(NM_DEST), NM_PATH, Some(NM_IFACE), "GetDevices", &())
        .await
    {
        Ok(r) => r,
        Err(err) => {
            log::debug!("networkmanager GetDevices failed: {err}");
            return (WifiState::default(), 0);
        }
    };

    let device_paths: Vec<OwnedObjectPath> = match devices_reply.body().deserialize() {
        Ok(paths) => paths,
        Err(err) => {
            log::debug!("networkmanager GetDevices deserialize failed: {err}");
            return (WifiState::default(), 0);
        }
    };

    let mut wifi_device_path: Option<OwnedObjectPath> = None;
    let mut wifi_hw_address: Option<String> = None;
    let mut wifi_ip4_path: Option<String> = None;
    let mut wired = WiredState::default();

    for dev_path in device_paths {
        let Ok(dev_props) = PropertiesProxy::builder(conn)
            .destination(NM_DEST)
            .path(dev_path.as_str())
            .build()
            .await
        else {
            continue;
        };
        let Ok(props) = dev_props.get_all(NM_DEVICE_IFACE_NAME).await else {
            continue;
        };
        let dev_type = props
            .get("DeviceType")
            .and_then(|v| u32::try_from(unwrap_variant(v)).ok());
        if dev_type == Some(NM_DEVICE_TYPE_WIFI) && wifi_device_path.is_none() {
            wifi_hw_address = props
                .get("HwAddress")
                .and_then(|v| extract_str(v))
                .filter(|s| !s.is_empty());
            wifi_ip4_path = props.get("Ip4Config").and_then(|v| extract_str(v));
            wifi_device_path = Some(dev_path);
        } else if dev_type == Some(NM_DEVICE_TYPE_ETHERNET) && !wired.available {
            let device_name = props
                .get("Interface")
                .and_then(|v| extract_str(v))
                .filter(|s| !s.is_empty());
            let connected = props
                .get("State")
                .and_then(|v| u32::try_from(unwrap_variant(v)).ok())
                == Some(NM_DEVICE_STATE_ACTIVATED);
            let mac = props
                .get("HwAddress")
                .and_then(|v| extract_str(v))
                .filter(|s| !s.is_empty());
            let ipv4 = if connected {
                match props.get("Ip4Config").and_then(|v| extract_str(v)) {
                    Some(ip4_path) => fetch_ip4_config(conn, &ip4_path).await.0,
                    None => None,
                }
            } else {
                None
            };
            wired = WiredState { available: true, connected, device_name, ipv4, mac };
        }
        if wifi_device_path.is_some() && wired.available {
            break;
        }
    }

    let (saved_wifi, saved_vpns) = list_saved_connections(conn).await;
    let mut saved_ssids: Vec<String> = saved_wifi.into_iter().map(|(_, ssid)| ssid).collect();
    saved_ssids.sort();
    saved_ssids.dedup();

    let mut active_vpns = fetch_active_vpn_map(conn, &nm_props).await;
    let mut vpns: Vec<VpnConnection> = saved_vpns
        .into_iter()
        .map(|saved| {
            let conn_path_str = saved.path.to_string();
            let active_entry = active_vpns.remove(&conn_path_str);
            let active = active_entry.is_some();
            let (active_path, ipv4) = match active_entry {
                Some((ap, ip)) => (Some(ap), ip),
                None => (None, None),
            };
            VpnConnection {
                name: saved.name,
                uuid: saved.uuid,
                active,
                connection_path: conn_path_str,
                active_path,
                vpn_type: saved.vpn_type,
                autoconnect: saved.autoconnect,
                ipv4,
            }
        })
        .collect();
    vpns.sort_by(|a, b| b.active.cmp(&a.active).then_with(|| a.name.cmp(&b.name)));

    let Some(dev_path) = wifi_device_path else {
        return (
            WifiState {
                nm_available: true,
                available: false,
                enabled: false,
                device_path: None,
                active_ssid: None,
                saved_ssids,
                access_points: Vec::new(),
                scanning: false,
                connecting_ssid: None,
                connecting_stage: None,
                last_error: None,
                active_details: None,
                wired,
                vpns,
                busy_vpn: None,
                ..Default::default()
            },
            0,
        );
    };

    if !enabled {
        return (
            WifiState {
                nm_available: true,
                available: true,
                enabled: false,
                device_path: Some(dev_path.to_string()),
                active_ssid: None,
                saved_ssids,
                access_points: Vec::new(),
                scanning: false,
                connecting_ssid: None,
                connecting_stage: None,
                last_error: None,
                active_details: None,
                wired,
                vpns,
                busy_vpn: None,
                ..Default::default()
            },
            0,
        );
    }

    let (active_ap_path, wifi_dev_state) = match PropertiesProxy::builder(conn)
        .destination(NM_DEST)
        .path(dev_path.as_str())
        .build()
        .await
    {
        Ok(dev_props) => {
            let ap = dev_props
                .get(NM_WIRELESS_IFACE_NAME, "ActiveAccessPoint")
                .await
                .ok()
                .and_then(|v| extract_str(&v))
                .filter(|p| !p.is_empty() && p != "/");
            let state = dev_props
                .get(NM_DEVICE_IFACE_NAME, "State")
                .await
                .ok()
                .and_then(|v| u32::try_from(unwrap_variant(&v)).ok())
                .unwrap_or(0);
            (ap, state)
        }
        Err(_) => (None, 0),
    };

    let ap_paths: Vec<OwnedObjectPath> = match conn
        .call_method(
            Some(NM_DEST),
            dev_path.as_str(),
            Some(NM_WIRELESS_IFACE),
            "GetAllAccessPoints",
            &(),
        )
        .await
    {
        Ok(reply) => reply.body().deserialize().unwrap_or_default(),
        Err(err) => {
            log::debug!("networkmanager GetAllAccessPoints failed: {err}");
            Vec::new()
        }
    };

    let mut raw_aps = Vec::with_capacity(ap_paths.len());
    let mut active_ssid: Option<String> = None;

    for ap_path in ap_paths {
        let Ok(ap_props_proxy) = PropertiesProxy::builder(conn)
            .destination(NM_DEST)
            .path(ap_path.as_str())
            .build()
            .await
        else {
            continue;
        };
        let Ok(props) = ap_props_proxy.get_all(NM_AP_IFACE_NAME).await else {
            continue;
        };
        let Some(raw_ssid) = props.get("Ssid").and_then(|v| extract_bytes(v)) else {
            continue;
        };
        let Some(ssid) = decode_ssid(&raw_ssid) else {
            continue;
        };
        let strength = props
            .get("Strength")
            .and_then(|v| u8::try_from(&**v).ok())
            .unwrap_or(0)
            .min(100);
        let flags = props
            .get("Flags")
            .and_then(|v| u32::try_from(&**v).ok())
            .unwrap_or(0);
        let wpa_flags = props
            .get("WpaFlags")
            .and_then(|v| u32::try_from(&**v).ok())
            .unwrap_or(0);
        let rsn_flags = props
            .get("RsnFlags")
            .and_then(|v| u32::try_from(&**v).ok())
            .unwrap_or(0);
        let secured = ap_is_secured(flags, wpa_flags, rsn_flags);
        let active = active_ap_path.as_deref() == Some(ap_path.as_str());
        if active && active_ssid.is_none() {
            active_ssid = Some(ssid.clone());
        }
        let saved = saved_ssids.binary_search(&ssid).is_ok();
        raw_aps.push(WifiAccessPoint {
            ssid,
            strength,
            secured,
            active,
            saved,
            ..Default::default()
        });
    }

    let active_details = if active_ssid.is_some() {
        let (ipv4, gateway, dns) = match wifi_ip4_path.as_deref() {
            Some(path) => fetch_ip4_config(conn, path).await,
            None => (None, None, Vec::new()),
        };
        Some(ActiveNetworkDetails { ipv4, gateway, dns, mac: wifi_hw_address })
    } else {
        None
    };

    (
        WifiState {
            nm_available: true,
            available: true,
            enabled: true,
            device_path: Some(dev_path.to_string()),
            active_ssid,
            saved_ssids,
            access_points: dedup_and_sort_aps(raw_aps),
            scanning: false,
            connecting_ssid: None,
            connecting_stage: WifiConnectionStage::from_nm_device_state(wifi_dev_state),
            last_error: None,
            active_details,
            wired,
            vpns,
            busy_vpn: None,
            ..Default::default()
        },
        wifi_dev_state,
    )
}

pub(super) async fn setup_network_stream(conn: &Connection) -> Option<PropertiesChangedStream> {
    let proxy = PropertiesProxy::builder(conn)
        .destination(NM_DEST)
        .path(NM_PATH)
        .build()
        .await
        .ok()?;
    proxy.receive_properties_changed().await.ok()
}

pub async fn query_nm_online(conn: &Connection) -> bool {
    let Ok(nm_props) = PropertiesProxy::builder(conn)
        .destination(NM_DEST)
        .path(NM_PATH)
        .build()
        .await
    else {
        return false;
    };
    let state = nm_props
        .get(NM_IFACE_NAME, "State")
        .await
        .ok()
        .and_then(|v| u32::try_from(unwrap_variant(&v)).ok())
        .unwrap_or(0);
    if state < 60 {
        return false;
    }
    let connectivity = nm_props
        .get(NM_IFACE_NAME, "Connectivity")
        .await
        .ok()
        .and_then(|v| u32::try_from(unwrap_variant(&v)).ok())
        .unwrap_or(0);
    connectivity != 1
}

pub(super) async fn setup_wifi_device_stream(
    conn: &Connection,
    device_path: &str,
) -> Option<PropertiesChangedStream> {
    let path = ObjectPath::try_from(device_path).ok()?;
    let proxy = PropertiesProxy::builder(conn)
        .destination(NM_DEST)
        .path(path)
        .build()
        .await
        .ok()?;
    proxy.receive_properties_changed().await.ok()
}

pub(super) async fn refresh_wifi(
    system_conn: Option<&Connection>,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&OwnedFd>,
    clear_scanning: bool,
) {
    let (mut next, wifi_dev_state) = match system_conn {
        Some(conn) => fetch_wifi_state(conn).await,
        None => (WifiState::default(), 0),
    };
    update_snapshot(snapshot, wakeup_write_fd, |snap| {
        next.scanning = if clear_scanning || !next.available || !next.enabled {
            false
        } else {
            snap.wifi.scanning
        };
        let mut connect_failed_err: Option<String> = None;
        if let Some(target) = snap.wifi.connecting_ssid.clone() {
            if !next.available
                || !next.enabled
                || next.active_ssid.as_deref() == Some(target.as_str())
            {
                next.connecting_ssid = None;
                next.connecting_stage = None;
            } else if next.connecting_stage.is_some() {
                next.connecting_ssid = Some(target);
            } else if wifi_dev_state == NM_DEVICE_STATE_FAILED {
                next.connecting_ssid = None;
                next.connecting_stage = None;
                connect_failed_err = Some(format!("Failed to connect to \"{target}\""));
            } else if snap.wifi.connecting_stage == Some(WifiConnectionStage::Connecting) {
                next.connecting_ssid = Some(target);
                next.connecting_stage = Some(WifiConnectionStage::Connecting);
            } else {
                next.connecting_ssid = None;
                next.connecting_stage = None;
            }
        }
        next.busy_vpn = snap.wifi.busy_vpn.as_ref().and_then(|(key, op)| {
            if !next.nm_available {
                return None;
            }
            let vpn = next.vpns.iter().find(|vpn| {
                vpn.connection_path == *key || vpn.active_path.as_deref() == Some(key.as_str())
            })?;
            let reached = match op {
                VpnBusyOp::Connecting => vpn.active,
                VpnBusyOp::Disconnecting => !vpn.active,
            };
            (!reached).then(|| (key.clone(), *op))
        });
        next.last_error = if let Some(err) = connect_failed_err {
            Some(err)
        } else if (next.active_ssid.is_some() && next.active_ssid != snap.wifi.active_ssid)
            || (next.available && next.enabled) != (snap.wifi.available && snap.wifi.enabled)
        {
            None
        } else {
            snap.wifi.last_error.clone()
        };
        if snap.wifi != next {
            snap.wifi = next;
            true
        } else {
            false
        }
    });
}

async fn add_and_activate_wifi(
    conn: &Connection,
    dev_path_str: &str,
    ssid: &str,
    password: Option<&str>,
) -> Option<String> {
    let dev_path = match ObjectPath::try_from(dev_path_str) {
        Ok(path) => path,
        Err(err) => {
            log::warn!("invalid Wi-Fi device path {dev_path_str:?}: {err}");
            return Some(format!("Invalid Wi-Fi device path: {err}"));
        }
    };

    let mut connection_section: HashMap<&str, Variant<'_>> = HashMap::new();
    connection_section.insert("id", Variant::from(ssid));
    connection_section.insert("type", Variant::from("802-11-wireless"));

    let mut wireless_section: HashMap<&str, Variant<'_>> = HashMap::new();
    wireless_section.insert("ssid", Variant::from(ssid.as_bytes().to_vec()));
    wireless_section.insert("mode", Variant::from("infrastructure"));

    let mut settings: HashMap<&str, HashMap<&str, Variant<'_>>> = HashMap::new();
    settings.insert("connection", connection_section);
    settings.insert("802-11-wireless", wireless_section);

    if let Some(psk) = password {
        let mut security_section: HashMap<&str, Variant<'_>> = HashMap::new();
        security_section.insert("key-mgmt", Variant::from("wpa-psk"));
        security_section.insert("psk", Variant::from(psk));
        settings.insert("802-11-wireless-security", security_section);
    }

    if let Err(err) = conn
        .call_method(
            Some(NM_DEST),
            NM_PATH,
            Some(NM_IFACE),
            "AddAndActivateConnection",
            &(&settings, &dev_path, ObjectPath::from_static_str_unchecked("/")),
        )
        .await
    {
        log::warn!("networkmanager AddAndActivateConnection for SSID {ssid:?} failed: {err}");
        return Some(format!("Failed to connect to \"{ssid}\": {err}"));
    }

    None
}

fn first_non_empty(primary: String, secondary: String, fallback: &str) -> String {
    let primary_trimmed = primary.trim();
    if !primary_trimmed.is_empty() {
        return primary_trimmed.to_string();
    }
    let secondary_trimmed = secondary.trim();
    if !secondary_trimmed.is_empty() {
        return secondary_trimmed.to_string();
    }
    fallback.to_string()
}

async fn refresh_after_nmcli(
    conn_bg: Option<Connection>,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&OwnedFd>,
    err_msg: Option<String>,
) {
    if let Some(conn) = conn_bg.as_ref() {
        let (mut next, _) = fetch_wifi_state(conn).await;
        next.last_error = err_msg;
        update_snapshot(snapshot, wakeup_write_fd, |snap| {
            if snap.wifi != next {
                snap.wifi = next;
                true
            } else {
                false
            }
        });
    } else {
        let next_err = err_msg.or_else(|| Some("NetworkManager unavailable".to_string()));
        update_snapshot(snapshot, wakeup_write_fd, |snap| {
            if snap.wifi.last_error != next_err {
                snap.wifi.last_error = next_err;
                true
            } else {
                false
            }
        });
    }
}

fn spawn_nmcli_vpn_op(
    system_conn: Option<&Connection>,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&OwnedFd>,
    fallback_err: &'static str,
    op: impl FnOnce() -> Result<(bool, String, String), String> + Send + 'static,
) {
    let conn_bg = system_conn.cloned();
    let snap_bg = Arc::clone(snapshot);
    let wake_bg = wakeup_write_fd.and_then(|fd| fd.try_clone().ok());
    if let Err(err) = std::thread::Builder::new()
        .name("tema-nmcli-vpn".to_string())
        .spawn(move || {
            let err_msg = match op() {
                Ok((true, _, _)) => None,
                Ok((false, out, err)) => Some(first_non_empty(err, out, fallback_err)),
                Err(e) => Some(e),
            };
            zbus::block_on(refresh_after_nmcli(conn_bg, &snap_bg, wake_bg.as_ref(), err_msg));
        })
    {
        log::warn!("failed to spawn tema-nmcli-vpn thread: {err}");
        let err_msg = format!("Failed to run nmcli: {err}");
        update_snapshot(snapshot, wakeup_write_fd, |snap| {
            let prev = snap.wifi.last_error.clone();
            snap.wifi.last_error = Some(err_msg);
            snap.wifi.last_error != prev
        });
    }
}

pub(super) async fn handle_network_command(
    system_conn: Option<&Connection>,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&OwnedFd>,
    cmd: NetworkCommand,
) {
    let mut cmd_error: Option<String> = None;

    match cmd {
        NetworkCommand::Refresh => {}
        NetworkCommand::SetWifiEnabled(enabled) => {
            if let Some(conn) = system_conn {
                match PropertiesProxy::builder(conn)
                    .destination(NM_DEST)
                    .path(NM_PATH)
                    .build()
                    .await
                {
                    Ok(proxy) => {
                        if let Err(err) = proxy
                            .set(NM_IFACE_NAME, "WirelessEnabled", &Variant::from(enabled))
                            .await
                        {
                            log::warn!(
                                "networkmanager set WirelessEnabled={enabled} failed: {err}"
                            );
                        }
                    }
                    Err(err) => {
                        log::warn!("networkmanager properties proxy failed: {err}");
                    }
                }
            }
        }
        NetworkCommand::Scan => {
            let device_path = snapshot
                .lock()
                .map(|s| s.wifi.device_path.clone())
                .unwrap_or_else(|poisoned| poisoned.into_inner().wifi.device_path.clone());
            if let (Some(conn), Some(dev_path)) = (system_conn, device_path.as_deref()) {
                update_snapshot(snapshot, wakeup_write_fd, |snap| {
                    if !snap.wifi.scanning {
                        snap.wifi.scanning = true;
                        true
                    } else {
                        false
                    }
                });
                let options: HashMap<&str, Variant<'_>> = HashMap::new();
                match conn
                    .call_method(
                        Some(NM_DEST),
                        dev_path,
                        Some(NM_WIRELESS_IFACE),
                        "RequestScan",
                        &(&options,),
                    )
                    .await
                {
                    Ok(_) => return,
                    Err(err) => {
                        log::debug!("networkmanager RequestScan on {dev_path} failed: {err}");
                    }
                }
            }
        }
        NetworkCommand::ConnectSsid(ssid) => {
            update_snapshot(snapshot, wakeup_write_fd, |snap| {
                snap.wifi.connecting_ssid = Some(ssid.clone());
                snap.wifi.connecting_stage = Some(WifiConnectionStage::Connecting);
                snap.wifi.last_error = None;
                true
            });
            let (device_path, is_open) = snapshot
                .lock()
                .map(|s| {
                    (
                        s.wifi.device_path.clone(),
                        s.wifi
                            .access_points
                            .iter()
                            .find(|ap| ap.ssid == ssid)
                            .is_some_and(|ap| !ap.secured),
                    )
                })
                .unwrap_or_else(|poisoned| {
                    let s = poisoned.into_inner();
                    (
                        s.wifi.device_path.clone(),
                        s.wifi
                            .access_points
                            .iter()
                            .find(|ap| ap.ssid == ssid)
                            .is_some_and(|ap| !ap.secured),
                    )
                });
            if let (Some(conn), Some(dev_path_str)) = (system_conn, device_path.as_deref()) {
                let matched_conn = list_saved_wifi_connections(conn)
                    .await
                    .into_iter()
                    .find(|(_, s)| s == &ssid)
                    .map(|(path, _)| path);

                if let Some(conn_path) = matched_conn {
                    match ObjectPath::try_from(dev_path_str) {
                        Ok(dev_path) => {
                            if let Err(err) = conn
                                .call_method(
                                    Some(NM_DEST),
                                    NM_PATH,
                                    Some(NM_IFACE),
                                    "ActivateConnection",
                                    &(
                                        &conn_path,
                                        &dev_path,
                                        ObjectPath::from_static_str_unchecked("/"),
                                    ),
                                )
                                .await
                            {
                                log::warn!(
                                    "networkmanager ActivateConnection for SSID {ssid:?} failed: {err}"
                                );
                                cmd_error = Some(format!("Failed to connect to \"{ssid}\": {err}"));
                            }
                        }
                        Err(err) => {
                            log::warn!("invalid Wi-Fi device path {dev_path_str:?}: {err}");
                            cmd_error = Some(format!("Invalid Wi-Fi device path: {err}"));
                        }
                    }
                } else if is_open {
                    cmd_error = add_and_activate_wifi(conn, dev_path_str, &ssid, None).await;
                } else {
                    log::debug!("no saved NetworkManager connection found for SSID {ssid:?}");
                    cmd_error = Some(format!("No saved profile for \"{ssid}\""));
                }
            } else {
                cmd_error = Some("Wi-Fi device unavailable".to_string());
            }
        }
        NetworkCommand::ConnectWithPassword { ssid, password } => {
            update_snapshot(snapshot, wakeup_write_fd, |snap| {
                snap.wifi.connecting_ssid = Some(ssid.clone());
                snap.wifi.connecting_stage = Some(WifiConnectionStage::Connecting);
                snap.wifi.last_error = None;
                true
            });
            let device_path = snapshot
                .lock()
                .map(|s| s.wifi.device_path.clone())
                .unwrap_or_else(|poisoned| poisoned.into_inner().wifi.device_path.clone());
            if let (Some(conn), Some(dev_path_str)) = (system_conn, device_path.as_deref()) {
                cmd_error = add_and_activate_wifi(conn, dev_path_str, &ssid, Some(&password)).await;
            } else {
                cmd_error = Some("Wi-Fi device unavailable".to_string());
            }
        }
        NetworkCommand::ForgetSsid(ssid) => {
            if let Some(conn) = system_conn {
                let matches: Vec<OwnedObjectPath> = list_saved_wifi_connections(conn)
                    .await
                    .into_iter()
                    .filter_map(|(path, s)| if s == ssid { Some(path) } else { None })
                    .collect();
                for conn_path in matches {
                    if let Err(err) = conn
                        .call_method(
                            Some(NM_DEST),
                            conn_path.as_str(),
                            Some(NM_SETTINGS_CONN_IFACE),
                            "Delete",
                            &(),
                        )
                        .await
                    {
                        log::warn!(
                            "networkmanager Delete connection {} for SSID {ssid:?} failed: {err}",
                            conn_path.as_str()
                        );
                        cmd_error = Some(format!("Failed to forget \"{ssid}\": {err}"));
                    }
                }
            } else {
                cmd_error = Some("System D-Bus unavailable".to_string());
            }
        }
        NetworkCommand::Disconnect => {
            update_snapshot(snapshot, wakeup_write_fd, |snap| {
                snap.wifi.connecting_ssid = None;
                snap.wifi.connecting_stage = None;
                true
            });
            let device_path = snapshot
                .lock()
                .map(|s| s.wifi.device_path.clone())
                .unwrap_or_else(|poisoned| poisoned.into_inner().wifi.device_path.clone());
            if let (Some(conn), Some(dev_path)) = (system_conn, device_path.as_deref()) {
                if let Err(err) = conn
                    .call_method(Some(NM_DEST), dev_path, Some(NM_DEVICE_IFACE), "Disconnect", &())
                    .await
                {
                    log::warn!("networkmanager Device.Disconnect on {dev_path} failed: {err}");
                }
            }
        }
        NetworkCommand::ConnectVpn(conn_path) => {
            update_snapshot(snapshot, wakeup_write_fd, |snap| {
                snap.wifi.busy_vpn = Some((conn_path.clone(), VpnBusyOp::Connecting));
                snap.wifi.last_error = None;
                true
            });
            if let Some(conn) = system_conn {
                match ObjectPath::try_from(conn_path.as_str()) {
                    Ok(path) => {
                        let root = ObjectPath::from_static_str_unchecked("/");
                        if let Err(err) = conn
                            .call_method(
                                Some(NM_DEST),
                                NM_PATH,
                                Some(NM_IFACE),
                                "ActivateConnection",
                                &(&path, &root, &root),
                            )
                            .await
                        {
                            log::warn!(
                                "networkmanager ActivateConnection for VPN {conn_path:?} failed: {err}"
                            );
                            cmd_error = Some(format!("Failed to connect VPN: {err}"));
                        }
                    }
                    Err(err) => {
                        log::warn!("invalid VPN connection path {conn_path:?}: {err}");
                        cmd_error = Some(format!("Invalid VPN connection path: {err}"));
                    }
                }
            } else {
                cmd_error = Some("System D-Bus unavailable".to_string());
            }
        }
        NetworkCommand::DisconnectVpn(active_path) => {
            update_snapshot(snapshot, wakeup_write_fd, |snap| {
                let key = snap
                    .wifi
                    .vpns
                    .iter()
                    .find(|vpn| vpn.active_path.as_deref() == Some(active_path.as_str()))
                    .map(|vpn| vpn.connection_path.clone())
                    .unwrap_or_else(|| active_path.clone());
                snap.wifi.busy_vpn = Some((key, VpnBusyOp::Disconnecting));
                snap.wifi.last_error = None;
                true
            });
            if let Some(conn) = system_conn {
                match ObjectPath::try_from(active_path.as_str()) {
                    Ok(path) => {
                        if let Err(err) = conn
                            .call_method(
                                Some(NM_DEST),
                                NM_PATH,
                                Some(NM_IFACE),
                                "DeactivateConnection",
                                &(&path,),
                            )
                            .await
                        {
                            log::warn!(
                                "networkmanager DeactivateConnection for VPN {active_path:?} failed: {err}"
                            );
                            cmd_error = Some(format!("Failed to disconnect VPN: {err}"));
                        }
                    }
                    Err(err) => {
                        log::warn!("invalid active VPN path {active_path:?}: {err}");
                        cmd_error = Some(format!("Invalid active VPN path: {err}"));
                    }
                }
            } else {
                cmd_error = Some("System D-Bus unavailable".to_string());
            }
        }
        NetworkCommand::ImportVpn { path, kind } => {
            spawn_nmcli_vpn_op(
                system_conn,
                snapshot,
                wakeup_write_fd,
                "nmcli import failed",
                move || {
                    run_command_with_timeout(
                        "nmcli",
                        &["connection", "import", "type", kind.nmcli_type(), "file", &path],
                        Duration::from_secs(10),
                    )
                },
            );
            return;
        }
        NetworkCommand::SetVpnAutoconnect { uuid, autoconnect } => {
            spawn_nmcli_vpn_op(
                system_conn,
                snapshot,
                wakeup_write_fd,
                "nmcli connection modify failed",
                move || {
                    let val = if autoconnect { "yes" } else { "no" };
                    run_command_with_timeout(
                        "nmcli",
                        &["connection", "modify", &uuid, "connection.autoconnect", val],
                        Duration::from_secs(10),
                    )
                },
            );
            return;
        }
        NetworkCommand::DeleteVpn(conn_path) => {
            if let Some(conn) = system_conn {
                match ObjectPath::try_from(conn_path.as_str()) {
                    Ok(path) => {
                        if let Err(err) = conn
                            .call_method(
                                Some(NM_DEST),
                                path,
                                Some(NM_SETTINGS_CONN_IFACE),
                                "Delete",
                                &(),
                            )
                            .await
                        {
                            log::warn!("networkmanager Delete for VPN {conn_path:?} failed: {err}");
                            cmd_error = Some(format!("Failed to delete VPN: {err}"));
                        }
                    }
                    Err(err) => {
                        log::warn!("invalid VPN connection path {conn_path:?}: {err}");
                        cmd_error = Some(format!("Invalid VPN connection path: {err}"));
                    }
                }
            } else {
                cmd_error = Some("System D-Bus unavailable".to_string());
            }
        }
    }

    let (mut next, _) = match system_conn {
        Some(conn) => fetch_wifi_state(conn).await,
        None => (WifiState::default(), 0),
    };
    next.last_error = cmd_error;
    update_snapshot(snapshot, wakeup_write_fd, |snap| {
        if next.last_error.is_none() && next.available && next.enabled {
            if let Some(target) = snap.wifi.connecting_ssid.clone() {
                if next.active_ssid.as_deref() != Some(target.as_str()) {
                    next.connecting_ssid = Some(target);
                    next.connecting_stage = next
                        .connecting_stage
                        .or(Some(WifiConnectionStage::Connecting));
                } else {
                    next.connecting_ssid = None;
                    next.connecting_stage = None;
                }
            }
        } else {
            next.connecting_ssid = None;
            next.connecting_stage = None;
        }
        if snap.wifi != next {
            snap.wifi = next;
            true
        } else {
            false
        }
    });
}
