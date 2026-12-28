use std::{
    collections::HashMap,
    os::fd::OwnedFd,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use zbus::{
    fdo::{PropertiesChangedStream, PropertiesProxy},
    names::InterfaceName,
    Connection, MatchRule, ObjectPath, OwnedObjectPath, OwnedVariant, Variant,
};

use {
    super::{extract_bytes, extract_str, unwrap_variant, update_snapshot, DbusSnapshot},
    crate::network::{
        classify_ap_security, decode_ssid, dedup_and_sort_aps, format_ipv4_nm_u32,
        format_nm_vpn_reason, format_vpn_type, reconcile_wifi_connection_state,
        run_command_with_timeout, ActiveNetworkDetails, NetworkCommand, VpnBusyOp, VpnConnection,
        VpnConnectionState, WifiAccessPoint, WifiConnectionStage, WifiErrorUpdate,
        WifiReconcileInput, WifiSecurity, WifiState, WiredDeviceState, WiredState,
        NM_ACTIVE_CONN_IFACE, NM_AP_IFACE, NM_DEST, NM_DEVICE_IFACE, NM_DEVICE_STATE_ACTIVATED,
        NM_DEVICE_STATE_FAILED, NM_DEVICE_STATE_UNMANAGED, NM_DEVICE_TYPE_ETHERNET,
        NM_DEVICE_TYPE_WIFI, NM_IFACE, NM_IP4CONFIG_IFACE, NM_PATH, NM_SETTINGS_CONN_IFACE,
        NM_SETTINGS_IFACE, NM_SETTINGS_PATH, NM_WIRELESS_IFACE,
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
const NM_VPN_CONN_IFACE: &str = "org.freedesktop.NetworkManager.VPN.Connection";
const NM_VPN_CONN_IFACE_NAME: InterfaceName<'static> =
    InterfaceName::from_static_str_unchecked(NM_VPN_CONN_IFACE);
const VPN_BUSY_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Default)]
pub(super) struct WifiTracker {
    pub(super) device_path: Option<String>,
    pub(super) wired_device_path: Option<String>,
    pub(super) connecting_started: Option<Instant>,
    pub(super) vpn_busy_started: Option<Instant>,
    pub(super) last_failure_reason: Option<u32>,
    /// Profile created by `AddAndActivateConnection` in the current attempt;
    /// deleted automatically if this attempt fails with an auth reason so
    /// retrying opens the password modal again.
    pub(super) newly_created_profile: Option<(String, OwnedObjectPath)>,
}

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
) -> HashMap<String, (String, VpnConnectionState, Option<String>)> {
    let mut active_vpns: HashMap<String, (String, VpnConnectionState, Option<String>)> =
        HashMap::new();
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
        let has_vpn_iface = props
            .get("Vpn")
            .and_then(|v| bool::try_from(unwrap_variant(v)).ok())
            .unwrap_or(false);
        let is_vpn = has_vpn_iface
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
            let ac_state = props
                .get("State")
                .and_then(|v| u32::try_from(unwrap_variant(v)).ok())
                .unwrap_or(0);
            let raw_vpn_state = if has_vpn_iface {
                active_props
                    .get(NM_VPN_CONN_IFACE_NAME, "VpnState")
                    .await
                    .ok()
                    .and_then(|v| u32::try_from(unwrap_variant(&v)).ok())
            } else {
                None
            };
            let vpn_state = VpnConnectionState::from_nm(ac_state, raw_vpn_state);
            let should_insert = !active_vpns.contains_key(&conn_path)
                || !matches!(
                    vpn_state,
                    VpnConnectionState::Deactivating | VpnConnectionState::Disconnected
                );
            if should_insert {
                let ipv4 = match props
                    .get("Ip4Config")
                    .and_then(|v| extract_str(v))
                    .filter(|p| !p.is_empty() && p != "/")
                {
                    Some(ip4_path) => fetch_ip4_config(conn, &ip4_path).await.0,
                    None => None,
                };
                active_vpns.insert(conn_path, (active_path.to_string(), vpn_state, ipv4));
            }
        }
    }

    active_vpns
}

async fn fetch_wifi_state(conn: &Connection) -> (WifiState, u32, Option<String>) {
    let nm_props = match PropertiesProxy::builder(conn)
        .destination(NM_DEST)
        .path(NM_PATH)
        .build()
        .await
    {
        Ok(p) => p,
        Err(err) => {
            log::debug!("networkmanager properties proxy unavailable: {err}");
            return (WifiState::default(), 0, None);
        }
    };

    let enabled = match nm_props.get(NM_IFACE_NAME, "WirelessEnabled").await {
        Ok(val) => bool::try_from(unwrap_variant(&val)).unwrap_or(false),
        Err(err) => {
            log::debug!("networkmanager WirelessEnabled unavailable: {err}");
            false
        }
    };

    let hardware_blocked = match nm_props.get(NM_IFACE_NAME, "WirelessHardwareEnabled").await {
        Ok(val) => !bool::try_from(unwrap_variant(&val)).unwrap_or(true),
        Err(err) => {
            log::debug!("networkmanager WirelessHardwareEnabled unavailable: {err}");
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
            return (WifiState::default(), 0, None);
        }
    };

    let device_paths: Vec<OwnedObjectPath> = match devices_reply.body().deserialize() {
        Ok(paths) => paths,
        Err(err) => {
            log::debug!("networkmanager GetDevices deserialize failed: {err}");
            return (WifiState::default(), 0, None);
        }
    };

    struct WiredCandidate {
        device_path: String,
        state: WiredDeviceState,
        device_name: Option<String>,
        mac: Option<String>,
        ip4_path: Option<String>,
    }

    let mut wifi_device_path: Option<OwnedObjectPath> = None;
    let mut wifi_device_managed = false;
    let mut wifi_dev_state_discovered: u32 = 0;
    let mut wifi_hw_address: Option<String> = None;
    let mut wifi_ip4_path: Option<String> = None;
    let mut wired_candidates: Vec<WiredCandidate> = Vec::new();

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
        if dev_type == Some(NM_DEVICE_TYPE_WIFI) {
            let state = props
                .get("State")
                .and_then(|v| u32::try_from(unwrap_variant(v)).ok())
                .unwrap_or(0);
            let is_managed = state != NM_DEVICE_STATE_UNMANAGED;
            if wifi_device_path.is_none() || (!wifi_device_managed && is_managed) {
                wifi_hw_address = props
                    .get("HwAddress")
                    .and_then(|v| extract_str(v))
                    .filter(|s| !s.is_empty());
                wifi_ip4_path = props.get("Ip4Config").and_then(|v| extract_str(v));
                wifi_device_path = Some(dev_path);
                wifi_device_managed = is_managed;
                wifi_dev_state_discovered = state;
            }
        } else if dev_type == Some(NM_DEVICE_TYPE_ETHERNET) {
            let dev_state = props
                .get("State")
                .and_then(|v| u32::try_from(unwrap_variant(v)).ok())
                .unwrap_or(0);
            let state = WiredDeviceState::from_nm_device_state(dev_state);
            let device_name = props
                .get("Interface")
                .and_then(|v| extract_str(v))
                .filter(|s| !s.is_empty());
            let mac = props
                .get("HwAddress")
                .and_then(|v| extract_str(v))
                .filter(|s| !s.is_empty());
            let ip4_path = props.get("Ip4Config").and_then(|v| extract_str(v));
            wired_candidates.push(WiredCandidate {
                device_path: dev_path.to_string(),
                state,
                device_name,
                mac,
                ip4_path,
            });
        }
    }

    let wired = if let Some(best) = wired_candidates.into_iter().max_by_key(|c| {
        (
            c.state == WiredDeviceState::Connected,
            c.state == WiredDeviceState::Connecting,
            c.state != WiredDeviceState::Unmanaged,
            c.state != WiredDeviceState::Unavailable,
            std::cmp::Reverse(
                c.device_name
                    .clone()
                    .unwrap_or_else(|| "\u{10ffff}".to_string()),
            ),
        )
    }) {
        let connected = best.state == WiredDeviceState::Connected;
        let ipv4 = if connected {
            match best.ip4_path.as_deref() {
                Some(ip4_path) => fetch_ip4_config(conn, ip4_path).await.0,
                None => None,
            }
        } else {
            None
        };
        WiredState {
            available: true,
            connected,
            state: best.state,
            device_path: Some(best.device_path),
            device_name: best.device_name,
            ipv4,
            mac: best.mac,
        }
    } else {
        WiredState::default()
    };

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
            let (active_path, vpn_state, ipv4) = match active_entry {
                Some((ap, st, ip)) => (Some(ap), st, ip),
                None => (None, VpnConnectionState::Disconnected, None),
            };
            let active = vpn_state == VpnConnectionState::Activated;
            VpnConnection {
                name: saved.name,
                uuid: saved.uuid,
                active,
                state: vpn_state,
                connection_path: conn_path_str,
                active_path,
                vpn_type: saved.vpn_type,
                autoconnect: saved.autoconnect,
                ipv4,
            }
        })
        .collect();
    vpns.sort_by(|a, b| {
        b.active
            .cmp(&a.active)
            .then_with(|| b.state.is_connecting().cmp(&a.state.is_connecting()))
            .then_with(|| a.name.cmp(&b.name))
    });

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
            None,
        );
    };

    if !enabled {
        return (
            WifiState {
                nm_available: true,
                available: true,
                enabled: false,
                hardware_blocked,
                device_path: Some(dev_path.to_string()),
                device_state: wifi_dev_state_discovered,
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
                vpn_last_error: None,
            },
            wifi_dev_state_discovered,
            None,
        );
    }

    let (active_ap_path, wifi_dev_state, active_conn_path) = match PropertiesProxy::builder(conn)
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
                .unwrap_or(wifi_dev_state_discovered);
            let active_conn = dev_props
                .get(NM_DEVICE_IFACE_NAME, "ActiveConnection")
                .await
                .ok()
                .and_then(|v| extract_str(&v))
                .filter(|p| !p.is_empty() && p != "/");
            (ap, state, active_conn)
        }
        Err(_) => (None, wifi_dev_state_discovered, None),
    };

    let nm_connecting_ssid = if let Some(ac_path) = active_conn_path.as_deref() {
        match PropertiesProxy::builder(conn)
            .destination(NM_DEST)
            .path(ac_path)
            .build()
            .await
        {
            Ok(ac_props) => ac_props
                .get(NM_ACTIVE_CONN_IFACE_NAME, "Id")
                .await
                .ok()
                .and_then(|v| extract_str(&v))
                .filter(|s| !s.is_empty()),
            Err(_) => None,
        }
    } else {
        None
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
        let security = classify_ap_security(flags, wpa_flags, rsn_flags);
        let secured = security != WifiSecurity::Open;
        let active = wifi_dev_state == NM_DEVICE_STATE_ACTIVATED
            && active_ap_path.as_deref() == Some(ap_path.as_str());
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
            ap_path: ap_path.to_string(),
            security,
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
            hardware_blocked,
            device_path: Some(dev_path.to_string()),
            device_state: wifi_dev_state,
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
            vpn_last_error: None,
        },
        wifi_dev_state,
        nm_connecting_ssid,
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

pub(super) async fn setup_wifi_state_stream(
    conn: &Connection,
    device_path: &str,
) -> Option<zbus::proxy::SignalStream<'static>> {
    let path = OwnedObjectPath::try_from(device_path).ok()?;
    zbus::Proxy::new(conn, NM_DEST, path, NM_DEVICE_IFACE)
        .await
        .ok()?
        .receive_signal("StateChanged")
        .await
        .ok()
}

pub(super) async fn setup_wired_device_stream(
    conn: &Connection,
    dev_path: &str,
) -> Option<PropertiesChangedStream> {
    let path = ObjectPath::try_from(dev_path).ok()?;
    let proxy = PropertiesProxy::builder(conn)
        .destination(NM_DEST)
        .path(path)
        .build()
        .await
        .ok()?;
    proxy.receive_properties_changed().await.ok()
}

pub(super) async fn setup_nm_vpn_signal_stream(conn: &Connection) -> Option<zbus::MessageStream> {
    let rule = match MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender(NM_DEST)
        .interface(NM_VPN_CONN_IFACE)
        .member("VpnStateChanged")
        .build()
    {
        Ok(rule) => rule,
        Err(err) => {
            log::debug!("nm vpn VpnStateChanged match rule failed: {err}");
            return None;
        }
    };
    zbus::MessageStream::for_match_rule(rule, conn, None)
        .await
        .ok()
}

pub(super) async fn setup_nm_active_conn_signal_stream(
    conn: &Connection,
) -> Option<zbus::MessageStream> {
    let rule = match MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender(NM_DEST)
        .interface(NM_ACTIVE_CONN_IFACE)
        .member("StateChanged")
        .build()
    {
        Ok(rule) => rule,
        Err(err) => {
            log::debug!("nm active conn StateChanged match rule failed: {err}");
            return None;
        }
    };
    zbus::MessageStream::for_match_rule(rule, conn, None)
        .await
        .ok()
}

fn vpn_signal_matches_busy(snap: &DbusSnapshot, signal_path: Option<&str>) -> bool {
    let Some((key, _)) = snap.wifi.busy_vpn.as_ref() else {
        return false;
    };
    if let Some(path) = signal_path {
        if snap.wifi.vpns.iter().any(|v| {
            v.connection_path != *key
                && v.active_path.as_deref() != Some(key.as_str())
                && v.active_path.as_deref() == Some(path)
        }) {
            return false;
        }
        if let Some(busy_entry) =
            snap.wifi.vpns.iter().find(|v| {
                v.connection_path == *key || v.active_path.as_deref() == Some(key.as_str())
            })
        {
            if let Some(ap) = busy_entry.active_path.as_deref() {
                if ap != path && key != path {
                    return false;
                }
            }
        }
    }
    true
}

pub(super) fn handle_nm_vpn_state_changed_signal(
    msg: &zbus::Message,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&OwnedFd>,
) {
    let Ok((state, reason)) = msg.body().deserialize::<(u32, u32)>() else {
        return;
    };
    let header = msg.header();
    let sig_path = header.path().map(|p| p.as_str());
    if state == 6 {
        let err_msg = format_nm_vpn_reason(reason).to_string();
        update_snapshot(snapshot, wakeup_write_fd, |snap| {
            let matches_busy = vpn_signal_matches_busy(snap, sig_path);
            let matches_idle_vpn = snap.wifi.busy_vpn.is_none()
                && sig_path.is_some_and(|p| {
                    snap.wifi
                        .vpns
                        .iter()
                        .any(|v| v.active_path.as_deref() == Some(p))
                });
            if !matches_busy && !matches_idle_vpn {
                return false;
            }
            let mut changed = false;
            if matches_busy && snap.wifi.busy_vpn.take().is_some() {
                changed = true;
            }
            let next_err = Some(err_msg);
            if snap.wifi.vpn_last_error != next_err {
                snap.wifi.vpn_last_error = next_err;
                changed = true;
            }
            changed
        });
    } else if state == 7 {
        update_snapshot(snapshot, wakeup_write_fd, |snap| {
            if !matches!(snap.wifi.busy_vpn, Some((_, VpnBusyOp::Connecting)))
                || !vpn_signal_matches_busy(snap, sig_path)
            {
                return false;
            }
            let mut changed = snap.wifi.busy_vpn.take().is_some();
            if reason != 0 && reason != 2 {
                let next_err = Some(format_nm_vpn_reason(reason).to_string());
                if snap.wifi.vpn_last_error != next_err {
                    snap.wifi.vpn_last_error = next_err;
                    changed = true;
                }
            }
            changed
        });
    }
}

pub(super) fn handle_nm_active_conn_state_changed_signal(
    msg: &zbus::Message,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&OwnedFd>,
) {
    let Ok((state, reason)) = msg.body().deserialize::<(u32, u32)>() else {
        return;
    };
    if state != 4 {
        return;
    }
    let header = msg.header();
    let Some(sig_path) = header.path().map(|p| p.as_str()) else {
        return;
    };
    update_snapshot(snapshot, wakeup_write_fd, |snap| {
        let matched_op = snap.wifi.busy_vpn.as_ref().and_then(|(key, op)| {
            let matches = key == sig_path
                || snap.wifi.vpns.iter().any(|v| {
                    (v.connection_path == *key || v.active_path.as_deref() == Some(key.as_str()))
                        && v.active_path.as_deref() == Some(sig_path)
                });
            matches.then_some(*op)
        });
        let Some(op) = matched_op else {
            return false;
        };
        snap.wifi.busy_vpn = None;
        if op == VpnBusyOp::Connecting && reason != 0 && reason != 2 {
            snap.wifi.vpn_last_error = Some(format_nm_vpn_reason(reason).to_string());
        }
        true
    });
}

pub(super) fn handle_wifi_state_changed_signal(
    msg: &zbus::Message,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&OwnedFd>,
    tracker: &mut WifiTracker,
) -> bool {
    let Ok((new_state, _old_state, reason)) = msg.body().deserialize::<(u32, u32, u32)>() else {
        return false;
    };
    if new_state == NM_DEVICE_STATE_FAILED {
        tracker.last_failure_reason = Some(reason);
    }
    update_snapshot(snapshot, wakeup_write_fd, |snap| {
        let mut changed = false;
        if snap.wifi.device_state != new_state {
            snap.wifi.device_state = new_state;
            changed = true;
        }
        let next_stage = if let Some(stage) = WifiConnectionStage::from_nm_device_state(new_state) {
            Some(stage)
        } else if snap.wifi.connecting_ssid.is_none() {
            None
        } else {
            snap.wifi.connecting_stage
        };
        if snap.wifi.connecting_stage != next_stage {
            snap.wifi.connecting_stage = next_stage;
            changed = true;
        }
        changed
    });
    matches!(
        new_state,
        NM_DEVICE_STATE_ACTIVATED
            | NM_DEVICE_STATE_FAILED
            | crate::network::NM_DEVICE_STATE_DISCONNECTED
            | crate::network::NM_DEVICE_STATE_UNAVAILABLE
            | NM_DEVICE_STATE_UNMANAGED
            | crate::network::NM_DEVICE_STATE_PREPARE
    )
}

#[allow(clippy::too_many_arguments)]
fn apply_wifi_fetch_result(
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&OwnedFd>,
    mut tracker: Option<&mut WifiTracker>,
    mut next: WifiState,
    wifi_dev_state: u32,
    nm_connecting_ssid: Option<String>,
    clear_scanning: bool,
    cmd_error: Option<String>,
    vpn_cmd_error: Option<String>,
) -> Option<OwnedObjectPath> {
    let mut broken_profile: Option<OwnedObjectPath> = None;
    let connecting_elapsed = tracker
        .as_deref()
        .and_then(|t| t.connecting_started.map(|s| s.elapsed()));
    let vpn_busy_elapsed = tracker
        .as_deref()
        .and_then(|t| t.vpn_busy_started.map(|s| s.elapsed()));
    let last_failure_reason = tracker.as_deref().and_then(|t| t.last_failure_reason);

    update_snapshot(snapshot, wakeup_write_fd, |snap| {
        next.scanning =
            if clear_scanning || !next.available || !next.enabled || next.hardware_blocked {
                false
            } else {
                snap.wifi.scanning
            };

        let vpn_timed_out =
            snap.wifi.busy_vpn.is_some() && vpn_busy_elapsed.is_some_and(|e| e >= VPN_BUSY_TIMEOUT);
        next.busy_vpn = if !next.nm_available || vpn_cmd_error.is_some() || vpn_timed_out {
            None
        } else {
            snap.wifi.busy_vpn.as_ref().and_then(|(key, op)| {
                let vpn = next.vpns.iter().find(|vpn| {
                    vpn.connection_path == *key || vpn.active_path.as_deref() == Some(key.as_str())
                })?;
                let reached = match op {
                    VpnBusyOp::Connecting => {
                        matches!(
                            vpn.state,
                            VpnConnectionState::Activated | VpnConnectionState::Failed
                        ) || (vpn.state == VpnConnectionState::Disconnected
                            && snap
                                .wifi
                                .vpns
                                .iter()
                                .find(|prev| prev.connection_path == vpn.connection_path)
                                .is_some_and(|prev| prev.state != VpnConnectionState::Disconnected))
                    }
                    VpnBusyOp::Disconnecting => matches!(
                        vpn.state,
                        VpnConnectionState::Disconnected | VpnConnectionState::Failed
                    ),
                };
                (!reached).then(|| (key.clone(), *op))
            })
        };

        let any_vpn_activated = next.vpns.iter().any(|vpn| {
            vpn.active
                && snap
                    .wifi
                    .vpns
                    .iter()
                    .find(|prev| prev.connection_path == vpn.connection_path)
                    .is_some_and(|prev| !prev.active)
        });
        next.vpn_last_error = if let Some(err) = vpn_cmd_error {
            Some(err)
        } else if vpn_timed_out {
            Some("VPN connection timed out".to_string())
        } else if any_vpn_activated {
            None
        } else {
            snap.wifi.vpn_last_error.clone()
        };

        let out = reconcile_wifi_connection_state(WifiReconcileInput {
            prev_connecting_ssid: snap.wifi.connecting_ssid.as_deref(),
            prev_connecting_stage: snap.wifi.connecting_stage,
            connecting_elapsed,
            next_available: next.available,
            next_enabled: next.enabled,
            next_hardware_blocked: next.hardware_blocked,
            next_active_ssid: next.active_ssid.as_deref(),
            nm_connecting_ssid: nm_connecting_ssid.as_deref(),
            wifi_dev_state,
            last_failure_reason,
            cmd_error,
        });

        next.connecting_ssid = out.connecting_ssid;
        next.connecting_stage = out.connecting_stage;
        next.last_error = match out.error {
            WifiErrorUpdate::Set(msg) => Some(msg),
            WifiErrorUpdate::Clear => None,
            WifiErrorUpdate::Keep => {
                if (next.active_ssid.is_some() && next.active_ssid != snap.wifi.active_ssid)
                    || (next.available && next.enabled && !next.hardware_blocked)
                        != (snap.wifi.available && snap.wifi.enabled && !snap.wifi.hardware_blocked)
                {
                    None
                } else {
                    snap.wifi.last_error.clone()
                }
            }
        };

        if let Some(t) = tracker.as_deref_mut() {
            if next.busy_vpn.is_none() {
                t.vpn_busy_started = None;
            }
            if let Some(failed_ssid) = out.auth_failed_ssid.as_deref() {
                if t.newly_created_profile
                    .as_ref()
                    .is_some_and(|(s, _)| s == failed_ssid)
                {
                    if let Some((ssid_owned, profile_path)) = t.newly_created_profile.take() {
                        next.saved_ssids.retain(|s| s != &ssid_owned);
                        for ap in &mut next.access_points {
                            if ap.ssid == ssid_owned {
                                ap.saved = false;
                            }
                        }
                        broken_profile = Some(profile_path);
                    }
                }
            }
            if out.clear_tracker {
                t.connecting_started = None;
                t.last_failure_reason = None;
                t.newly_created_profile = None;
            }
        }

        if snap.wifi != next {
            snap.wifi = next;
            true
        } else {
            false
        }
    });

    broken_profile
}

async fn delete_broken_profile(conn: Option<&Connection>, path: Option<OwnedObjectPath>) {
    let (Some(conn), Some(path)) = (conn, path) else {
        return;
    };
    if let Err(err) = conn
        .call_method(Some(NM_DEST), path.as_str(), Some(NM_SETTINGS_CONN_IFACE), "Delete", &())
        .await
    {
        log::debug!("networkmanager Delete broken profile {} failed: {err}", path.as_str());
    }
}

pub(super) async fn refresh_wifi(
    system_conn: Option<&Connection>,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&OwnedFd>,
    tracker: &mut WifiTracker,
    clear_scanning: bool,
) {
    let (next, wifi_dev_state, nm_connecting_ssid) = match system_conn {
        Some(conn) => fetch_wifi_state(conn).await,
        None => (WifiState::default(), 0, None),
    };
    let broken_profile = apply_wifi_fetch_result(
        snapshot,
        wakeup_write_fd,
        Some(tracker),
        next,
        wifi_dev_state,
        nm_connecting_ssid,
        clear_scanning,
        None,
        None,
    );
    delete_broken_profile(system_conn, broken_profile).await;
}

async fn add_and_activate_wifi(
    conn: &Connection,
    dev_path_str: &str,
    ap_path: Option<&str>,
    ssid: &str,
    password: Option<&str>,
    security: WifiSecurity,
) -> Result<OwnedObjectPath, String> {
    let dev_path = ObjectPath::try_from(dev_path_str).map_err(|err| {
        log::warn!("invalid Wi-Fi device path {dev_path_str:?}: {err}");
        format!("Invalid Wi-Fi device path: {err}")
    })?;
    let specific_object = ap_path
        .filter(|p| !p.is_empty())
        .and_then(|p| ObjectPath::try_from(p).ok())
        .unwrap_or_else(|| ObjectPath::from_static_str_unchecked("/"));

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
        security_section
            .insert("key-mgmt", Variant::from(security.nm_key_mgmt().unwrap_or("wpa-psk")));
        security_section.insert("psk", Variant::from(psk));
        settings.insert("802-11-wireless-security", security_section);
    }

    let reply = conn
        .call_method(
            Some(NM_DEST),
            NM_PATH,
            Some(NM_IFACE),
            "AddAndActivateConnection",
            &(&settings, &dev_path, &specific_object),
        )
        .await
        .map_err(|err| {
            log::warn!("networkmanager AddAndActivateConnection for SSID {ssid:?} failed: {err}");
            format!("Failed to connect to \"{ssid}\": {err}")
        })?;

    let (conn_path, _active_path): (OwnedObjectPath, OwnedObjectPath) =
        reply.body().deserialize().map_err(|err| {
            log::warn!("networkmanager AddAndActivateConnection reply deserialize failed: {err}");
            format!("Failed to connect to \"{ssid}\": {err}")
        })?;

    Ok(conn_path)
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
        let (next, wifi_dev_state, nm_connecting_ssid) = fetch_wifi_state(conn).await;
        apply_wifi_fetch_result(
            snapshot,
            wakeup_write_fd,
            None,
            next,
            wifi_dev_state,
            nm_connecting_ssid,
            false,
            None,
            err_msg,
        );
    } else {
        let next_err = err_msg.or_else(|| Some("NetworkManager unavailable".to_string()));
        update_snapshot(snapshot, wakeup_write_fd, |snap| {
            if snap.wifi.vpn_last_error != next_err {
                snap.wifi.vpn_last_error = next_err;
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
            let prev = snap.wifi.vpn_last_error.clone();
            snap.wifi.vpn_last_error = Some(err_msg);
            snap.wifi.vpn_last_error != prev
        });
    }
}

fn spawn_nm_vpn_op<F, Fut>(
    conn: Option<&Connection>,
    fast_conn: Option<&Connection>,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&Arc<OwnedFd>>,
    on_error_clear_busy: bool,
    op_future: F,
) where
    F: FnOnce(Connection) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = Result<(), String>> + Send,
{
    let Some(conn_bg) = conn.cloned() else {
        update_snapshot(snapshot, wakeup_write_fd.map(Arc::as_ref), |snap| {
            let mut changed = false;
            if on_error_clear_busy && snap.wifi.busy_vpn.take().is_some() {
                changed = true;
            }
            let next_err = Some("System D-Bus unavailable".to_string());
            if snap.wifi.vpn_last_error != next_err {
                snap.wifi.vpn_last_error = next_err;
                changed = true;
            }
            changed
        });
        return;
    };
    let fast_bg = fast_conn.cloned().or_else(|| Some(conn_bg.clone()));
    let snap_bg = Arc::clone(snapshot);
    let wake_bg = wakeup_write_fd.cloned();
    if let Err(err) = std::thread::Builder::new()
        .name("tema-nm-vpn-op".to_string())
        .spawn(move || {
            let vpn_cmd_error = zbus::block_on(op_future(conn_bg)).err();
            if let Some(fetch_conn) = fast_bg.as_ref() {
                let (next, wifi_dev_state, nm_connecting_ssid) =
                    zbus::block_on(fetch_wifi_state(fetch_conn));
                apply_wifi_fetch_result(
                    &snap_bg,
                    wake_bg.as_deref(),
                    None,
                    next,
                    wifi_dev_state,
                    nm_connecting_ssid,
                    false,
                    None,
                    vpn_cmd_error,
                );
            }
        })
    {
        log::warn!("failed to spawn tema-nm-vpn-op thread: {err}");
        update_snapshot(snapshot, wakeup_write_fd.map(Arc::as_ref), |snap| {
            let mut changed = false;
            if on_error_clear_busy && snap.wifi.busy_vpn.take().is_some() {
                changed = true;
            }
            let next_err = Some(format!("Failed to start VPN worker: {err}"));
            if snap.wifi.vpn_last_error != next_err {
                snap.wifi.vpn_last_error = next_err;
                changed = true;
            }
            changed
        });
    }
}

pub(super) async fn handle_network_command(
    system_conn: Option<&Connection>,
    system_interactive_conn: Option<&Connection>,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&Arc<OwnedFd>>,
    tracker: &mut WifiTracker,
    cmd: NetworkCommand,
) {
    let wakeup_fd = wakeup_write_fd.map(Arc::as_ref);
    let mut cmd_error: Option<String> = None;

    match cmd {
        NetworkCommand::Refresh => {}
        NetworkCommand::SetWifiEnabled(enabled) => {
            if !enabled {
                update_snapshot(snapshot, wakeup_fd, |snap| {
                    let changed =
                        snap.wifi.connecting_ssid.is_some() || snap.wifi.connecting_stage.is_some();
                    snap.wifi.connecting_ssid = None;
                    snap.wifi.connecting_stage = None;
                    changed
                });
                tracker.connecting_started = None;
                tracker.last_failure_reason = None;
                tracker.newly_created_profile = None;
            }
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
                            cmd_error = Some(format!("Failed to change Wi-Fi state: {err}"));
                        }
                    }
                    Err(err) => {
                        log::warn!("networkmanager properties proxy failed: {err}");
                        cmd_error = Some(format!("Failed to change Wi-Fi state: {err}"));
                    }
                }
            } else {
                cmd_error = Some("System D-Bus unavailable".to_string());
            }
        }
        NetworkCommand::Scan => {
            let device_path = snapshot
                .lock()
                .map(|s| s.wifi.device_path.clone())
                .unwrap_or_else(|poisoned| poisoned.into_inner().wifi.device_path.clone());
            if let (Some(conn), Some(dev_path)) = (system_conn, device_path.as_deref()) {
                update_snapshot(snapshot, wakeup_fd, |snap| {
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
            update_snapshot(snapshot, wakeup_fd, |snap| {
                snap.wifi.connecting_ssid = Some(ssid.clone());
                snap.wifi.connecting_stage = Some(WifiConnectionStage::Connecting);
                snap.wifi.last_error = None;
                true
            });
            tracker.connecting_started = Some(Instant::now());
            tracker.last_failure_reason = None;
            tracker.newly_created_profile = None;
            let (device_path, ap_path, security) = {
                let guard = snapshot
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let ap = guard.wifi.access_points.iter().find(|ap| ap.ssid == ssid);
                (
                    guard.wifi.device_path.clone(),
                    ap.map(|a| a.ap_path.clone()),
                    ap.map(|a| a.security),
                )
            };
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
                } else if security == Some(WifiSecurity::Open) {
                    if let Err(err) = add_and_activate_wifi(
                        conn,
                        dev_path_str,
                        ap_path.as_deref(),
                        &ssid,
                        None,
                        WifiSecurity::Open,
                    )
                    .await
                    {
                        cmd_error = Some(err);
                    }
                } else if security == Some(WifiSecurity::Enterprise) {
                    cmd_error = Some(
                        "Enterprise (802.1X) networks must be configured in NetworkManager"
                            .to_string(),
                    );
                } else {
                    log::debug!("no saved NetworkManager connection found for SSID {ssid:?}");
                    cmd_error = Some(format!("No saved profile for \"{ssid}\""));
                }
            } else {
                cmd_error = Some("Wi-Fi device unavailable".to_string());
            }
        }
        NetworkCommand::ConnectWithPassword { ssid, password } => {
            update_snapshot(snapshot, wakeup_fd, |snap| {
                snap.wifi.connecting_ssid = Some(ssid.clone());
                snap.wifi.connecting_stage = Some(WifiConnectionStage::Connecting);
                snap.wifi.last_error = None;
                true
            });
            tracker.connecting_started = Some(Instant::now());
            tracker.last_failure_reason = None;
            tracker.newly_created_profile = None;
            let (device_path, ap_path, security) = {
                let guard = snapshot
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let ap = guard.wifi.access_points.iter().find(|ap| ap.ssid == ssid);
                (
                    guard.wifi.device_path.clone(),
                    ap.map(|a| a.ap_path.clone()),
                    ap.map(|a| a.security).unwrap_or(WifiSecurity::WpaPsk),
                )
            };
            if let (Some(conn), Some(dev_path_str)) = (system_conn, device_path.as_deref()) {
                let stale_matches: Vec<OwnedObjectPath> = list_saved_wifi_connections(conn)
                    .await
                    .into_iter()
                    .filter_map(|(path, s)| if s == ssid { Some(path) } else { None })
                    .collect();
                for conn_path in stale_matches {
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
                        log::debug!(
                            "networkmanager Delete stale connection {} for SSID {ssid:?} failed: {err}",
                            conn_path.as_str()
                        );
                    }
                }
                match add_and_activate_wifi(
                    conn,
                    dev_path_str,
                    ap_path.as_deref(),
                    &ssid,
                    Some(&password),
                    security,
                )
                .await
                {
                    Ok(conn_path) => {
                        tracker.newly_created_profile = Some((ssid, conn_path));
                    }
                    Err(err) => {
                        cmd_error = Some(err);
                    }
                }
            } else {
                cmd_error = Some("Wi-Fi device unavailable".to_string());
            }
        }
        NetworkCommand::ForgetSsid(ssid) => {
            let mut cleared_connecting = false;
            update_snapshot(snapshot, wakeup_fd, |snap| {
                if snap.wifi.connecting_ssid.as_deref() == Some(ssid.as_str()) {
                    snap.wifi.connecting_ssid = None;
                    snap.wifi.connecting_stage = None;
                    cleared_connecting = true;
                    true
                } else {
                    false
                }
            });
            if cleared_connecting {
                tracker.connecting_started = None;
                tracker.last_failure_reason = None;
                tracker.newly_created_profile = None;
            }
            if tracker
                .newly_created_profile
                .as_ref()
                .is_some_and(|(s, _)| s == &ssid)
            {
                tracker.newly_created_profile = None;
            }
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
        NetworkCommand::Disconnect | NetworkCommand::CancelConnect => {
            update_snapshot(snapshot, wakeup_fd, |snap| {
                let changed =
                    snap.wifi.connecting_ssid.is_some() || snap.wifi.connecting_stage.is_some();
                snap.wifi.connecting_ssid = None;
                snap.wifi.connecting_stage = None;
                changed
            });
            tracker.connecting_started = None;
            tracker.last_failure_reason = None;
            tracker.newly_created_profile = None;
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
                    cmd_error = Some(format!("Failed to disconnect Wi-Fi: {err}"));
                }
            }
        }
        NetworkCommand::ClearError => {
            update_snapshot(snapshot, wakeup_fd, |snap| {
                if snap.wifi.last_error.is_some() {
                    snap.wifi.last_error = None;
                    true
                } else {
                    false
                }
            });
            return;
        }
        NetworkCommand::ConnectVpn(conn_path) => {
            let conn_path_bg = conn_path.clone();
            update_snapshot(snapshot, wakeup_fd, |snap| {
                snap.wifi.busy_vpn = Some((conn_path, VpnBusyOp::Connecting));
                snap.wifi.vpn_last_error = None;
                true
            });
            tracker.vpn_busy_started = Some(Instant::now());
            let vpn_conn = system_interactive_conn.or(system_conn);
            let snap_ac = Arc::clone(snapshot);
            spawn_nm_vpn_op(
                vpn_conn,
                system_conn,
                snapshot,
                wakeup_write_fd,
                true,
                move |conn| async move {
                    let path = ObjectPath::try_from(conn_path_bg.as_str()).map_err(|err| {
                        log::warn!("invalid VPN connection path {conn_path_bg:?}: {err}");
                        format!("Invalid VPN connection path: {err}")
                    })?;
                    let root = ObjectPath::from_static_str_unchecked("/");
                    let reply = conn
                        .call_method(
                            Some(NM_DEST),
                            NM_PATH,
                            Some(NM_IFACE),
                            "ActivateConnection",
                            &(&path, &root, &root),
                        )
                        .await
                        .map_err(|err| {
                            log::warn!(
                                "networkmanager ActivateConnection for VPN {conn_path_bg:?} failed: {err}"
                            );
                            format!("Failed to connect VPN: {err}")
                        })?;
                    if let Ok(ac_path) = reply.body().deserialize::<OwnedObjectPath>() {
                        let ac_str = ac_path.to_string();
                        let mut snap = snap_ac
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        if let Some(vpn) = snap
                            .wifi
                            .vpns
                            .iter_mut()
                            .find(|v| v.connection_path == conn_path_bg)
                        {
                            vpn.active_path = Some(ac_str);
                        }
                    }
                    Ok(())
                },
            );
            return;
        }
        NetworkCommand::DisconnectVpn(active_path) => {
            update_snapshot(snapshot, wakeup_fd, |snap| {
                let key = snap
                    .wifi
                    .vpns
                    .iter()
                    .find(|vpn| vpn.active_path.as_deref() == Some(active_path.as_str()))
                    .map(|vpn| vpn.connection_path.clone())
                    .unwrap_or_else(|| active_path.clone());
                snap.wifi.busy_vpn = Some((key, VpnBusyOp::Disconnecting));
                snap.wifi.vpn_last_error = None;
                true
            });
            tracker.vpn_busy_started = Some(Instant::now());
            let vpn_conn = system_interactive_conn.or(system_conn);
            spawn_nm_vpn_op(
                vpn_conn,
                system_conn,
                snapshot,
                wakeup_write_fd,
                true,
                move |conn| async move {
                    let path = ObjectPath::try_from(active_path.as_str()).map_err(|err| {
                        log::warn!("invalid active VPN path {active_path:?}: {err}");
                        format!("Invalid active VPN path: {err}")
                    })?;
                    conn.call_method(
                        Some(NM_DEST),
                        NM_PATH,
                        Some(NM_IFACE),
                        "DeactivateConnection",
                        &(&path,),
                    )
                    .await
                    .map_err(|err| {
                        log::warn!(
                            "networkmanager DeactivateConnection for VPN {active_path:?} failed: {err}"
                        );
                        format!("Failed to disconnect VPN: {err}")
                    })?;
                    Ok(())
                },
            );
            return;
        }
        NetworkCommand::CancelVpnConnect(key) => {
            let mut active_path: Option<String> = None;
            update_snapshot(snapshot, wakeup_fd, |snap| {
                active_path = snap
                    .wifi
                    .vpns
                    .iter()
                    .find(|vpn| {
                        vpn.connection_path == key
                            || vpn.active_path.as_deref() == Some(key.as_str())
                    })
                    .and_then(|vpn| vpn.active_path.clone());
                snap.wifi.busy_vpn.take().is_some()
            });
            tracker.vpn_busy_started = None;
            if let Some(ap) = active_path {
                let vpn_conn = system_interactive_conn.or(system_conn);
                spawn_nm_vpn_op(
                    vpn_conn,
                    system_conn,
                    snapshot,
                    wakeup_write_fd,
                    false,
                    move |conn| async move {
                        if let Ok(path) = ObjectPath::try_from(ap.as_str()) {
                            let _ = conn
                                .call_method(
                                    Some(NM_DEST),
                                    NM_PATH,
                                    Some(NM_IFACE),
                                    "DeactivateConnection",
                                    &(&path,),
                                )
                                .await;
                        }
                        Ok(())
                    },
                );
            }
            return;
        }
        NetworkCommand::ClearVpnError => {
            update_snapshot(snapshot, wakeup_fd, |snap| {
                if snap.wifi.vpn_last_error.is_some() {
                    snap.wifi.vpn_last_error = None;
                    true
                } else {
                    false
                }
            });
            return;
        }
        NetworkCommand::ImportVpn { path, kind } => {
            spawn_nmcli_vpn_op(
                system_conn,
                snapshot,
                wakeup_fd,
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
                wakeup_fd,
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
            let vpn_conn = system_interactive_conn.or(system_conn);
            spawn_nm_vpn_op(
                vpn_conn,
                system_conn,
                snapshot,
                wakeup_write_fd,
                false,
                move |conn| async move {
                    let path = ObjectPath::try_from(conn_path.as_str()).map_err(|err| {
                        log::warn!("invalid VPN connection path {conn_path:?}: {err}");
                        format!("Invalid VPN connection path: {err}")
                    })?;
                    conn.call_method(
                        Some(NM_DEST),
                        path,
                        Some(NM_SETTINGS_CONN_IFACE),
                        "Delete",
                        &(),
                    )
                    .await
                    .map_err(|err| {
                        log::warn!("networkmanager Delete for VPN {conn_path:?} failed: {err}");
                        format!("Failed to delete VPN: {err}")
                    })?;
                    Ok(())
                },
            );
            return;
        }
    }

    let (next, wifi_dev_state, nm_connecting_ssid) = match system_conn {
        Some(conn) => fetch_wifi_state(conn).await,
        None => (WifiState::default(), 0, None),
    };
    let broken_profile = apply_wifi_fetch_result(
        snapshot,
        wakeup_fd,
        Some(tracker),
        next,
        wifi_dev_state,
        nm_connecting_ssid,
        true,
        cmd_error,
        None,
    );
    delete_broken_profile(system_conn, broken_profile).await;
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::network::{
            NM_DEVICE_STATE_CONFIG, NM_DEVICE_STATE_DISCONNECTED, NM_DEVICE_STATE_IP_CONFIG,
            NM_DEVICE_STATE_REASON_NONE, NM_DEVICE_STATE_REASON_NO_SECRETS,
        },
    };

    #[test]
    fn apply_wifi_fetch_result_preserves_busy_vpn_scanning_and_last_error() {
        let snapshot = Arc::new(Mutex::new(DbusSnapshot::default()));
        {
            let mut snap = snapshot.lock().unwrap();
            snap.wifi.available = true;
            snap.wifi.enabled = true;
            snap.wifi.scanning = true;
            snap.wifi.connecting_ssid = Some("TargetNet".to_string());
            snap.wifi.connecting_stage = Some(WifiConnectionStage::Authenticating);
            snap.wifi.last_error = Some("Previous error".to_string());
            snap.wifi.busy_vpn = Some(("/vpn/1".to_string(), VpnBusyOp::Connecting));
        }

        let next = WifiState {
            nm_available: true,
            available: true,
            enabled: true,
            device_state: NM_DEVICE_STATE_IP_CONFIG,
            vpns: vec![VpnConnection {
                name: "WorkVPN".to_string(),
                connection_path: "/vpn/1".to_string(),
                active: false,
                ..Default::default()
            }],
            ..Default::default()
        };

        let broken = apply_wifi_fetch_result(
            &snapshot,
            None,
            None,
            next,
            NM_DEVICE_STATE_IP_CONFIG,
            Some("TargetNet".to_string()),
            false,
            None,
            None,
        );
        assert!(broken.is_none());

        {
            let snap = snapshot.lock().unwrap();
            assert!(snap.wifi.scanning);
            assert_eq!(snap.wifi.busy_vpn, Some(("/vpn/1".to_string(), VpnBusyOp::Connecting)));
            assert_eq!(snap.wifi.last_error.as_deref(), Some("Previous error"));
            assert_eq!(snap.wifi.connecting_ssid.as_deref(), Some("TargetNet"));
            assert_eq!(snap.wifi.connecting_stage, Some(WifiConnectionStage::ObtainingIp));
        }

        // Once VPN becomes active and clear_scanning is true, both clear while keeping error.
        let next_vpn_active = WifiState {
            nm_available: true,
            available: true,
            enabled: true,
            device_state: NM_DEVICE_STATE_IP_CONFIG,
            vpns: vec![VpnConnection {
                name: "WorkVPN".to_string(),
                connection_path: "/vpn/1".to_string(),
                active: true,
                state: VpnConnectionState::Activated,
                ..Default::default()
            }],
            ..Default::default()
        };
        apply_wifi_fetch_result(
            &snapshot,
            None,
            None,
            next_vpn_active,
            NM_DEVICE_STATE_IP_CONFIG,
            Some("TargetNet".to_string()),
            true,
            None,
            None,
        );
        let snap = snapshot.lock().unwrap();
        assert!(!snap.wifi.scanning);
        assert_eq!(snap.wifi.busy_vpn, None);
        assert_eq!(snap.wifi.last_error.as_deref(), Some("Previous error"));
    }

    #[test]
    fn apply_wifi_fetch_result_returns_broken_profile_on_auth_failure() {
        let snapshot = Arc::new(Mutex::new(DbusSnapshot::default()));
        {
            let mut snap = snapshot.lock().unwrap();
            snap.wifi.available = true;
            snap.wifi.enabled = true;
            snap.wifi.connecting_ssid = Some("CorpNet".to_string());
            snap.wifi.connecting_stage = Some(WifiConnectionStage::Authenticating);
        }

        let profile_path =
            OwnedObjectPath::try_from("/org/freedesktop/NetworkManager/Settings/42").unwrap();
        let mut tracker = WifiTracker {
            device_path: Some("/org/freedesktop/NetworkManager/Devices/2".to_string()),
            connecting_started: Some(Instant::now()),
            last_failure_reason: Some(NM_DEVICE_STATE_REASON_NO_SECRETS),
            newly_created_profile: Some(("CorpNet".to_string(), profile_path.clone())),
            ..Default::default()
        };

        let next = WifiState {
            nm_available: true,
            available: true,
            enabled: true,
            device_path: tracker.device_path.clone(),
            device_state: NM_DEVICE_STATE_FAILED,
            saved_ssids: vec!["CorpNet".to_string(), "Home".to_string()],
            access_points: vec![WifiAccessPoint {
                ssid: "CorpNet".to_string(),
                strength: 80,
                secured: true,
                saved: true,
                security: WifiSecurity::WpaPsk,
                ..Default::default()
            }],
            ..Default::default()
        };

        let broken = apply_wifi_fetch_result(
            &snapshot,
            None,
            Some(&mut tracker),
            next,
            NM_DEVICE_STATE_FAILED,
            None,
            false,
            None,
            None,
        );
        assert_eq!(broken, Some(profile_path));
        assert!(tracker.connecting_started.is_none());
        assert!(tracker.last_failure_reason.is_none());
        assert!(tracker.newly_created_profile.is_none());

        let snap = snapshot.lock().unwrap();
        assert_eq!(snap.wifi.connecting_ssid, None);
        assert_eq!(snap.wifi.connecting_stage, None);
        assert_eq!(
            snap.wifi.last_error.as_deref(),
            Some("Authentication failed for \"CorpNet\" (wrong password or rejected)")
        );
        assert_eq!(snap.wifi.saved_ssids, vec!["Home".to_string()]);
        assert!(!snap.wifi.access_points[0].saved);
    }

    #[test]
    fn handle_wifi_state_changed_signal_updates_stage_and_records_failure_reason() {
        let snapshot = Arc::new(Mutex::new(DbusSnapshot::default()));
        {
            let mut snap = snapshot.lock().unwrap();
            snap.wifi.connecting_ssid = Some("CorpNet".to_string());
            snap.wifi.connecting_stage = Some(WifiConnectionStage::Connecting);
        }
        let mut tracker = WifiTracker::default();

        let ip_cfg_msg = zbus::Message::signal(
            "/org/freedesktop/NetworkManager/Devices/2",
            NM_DEVICE_IFACE,
            "StateChanged",
        )
        .build(&(NM_DEVICE_STATE_IP_CONFIG, NM_DEVICE_STATE_CONFIG, NM_DEVICE_STATE_REASON_NONE))
        .unwrap();
        assert!(!handle_wifi_state_changed_signal(&ip_cfg_msg, &snapshot, None, &mut tracker));
        {
            let snap = snapshot.lock().unwrap();
            assert_eq!(snap.wifi.device_state, NM_DEVICE_STATE_IP_CONFIG);
            assert_eq!(snap.wifi.connecting_stage, Some(WifiConnectionStage::ObtainingIp));
        }

        // Transient DISCONNECTED while connecting_ssid is Some must not clobber connecting_stage.
        let disc_msg = zbus::Message::signal(
            "/org/freedesktop/NetworkManager/Devices/2",
            NM_DEVICE_IFACE,
            "StateChanged",
        )
        .build(&(
            NM_DEVICE_STATE_DISCONNECTED,
            NM_DEVICE_STATE_IP_CONFIG,
            NM_DEVICE_STATE_REASON_NONE,
        ))
        .unwrap();
        assert!(handle_wifi_state_changed_signal(&disc_msg, &snapshot, None, &mut tracker));
        {
            let snap = snapshot.lock().unwrap();
            assert_eq!(snap.wifi.device_state, NM_DEVICE_STATE_DISCONNECTED);
            assert_eq!(snap.wifi.connecting_stage, Some(WifiConnectionStage::ObtainingIp));
        }

        // FAILED records failure reason and triggers full refresh.
        let fail_msg = zbus::Message::signal(
            "/org/freedesktop/NetworkManager/Devices/2",
            NM_DEVICE_IFACE,
            "StateChanged",
        )
        .build(&(NM_DEVICE_STATE_FAILED, NM_DEVICE_STATE_CONFIG, NM_DEVICE_STATE_REASON_NO_SECRETS))
        .unwrap();
        assert!(handle_wifi_state_changed_signal(&fail_msg, &snapshot, None, &mut tracker));
        assert_eq!(tracker.last_failure_reason, Some(NM_DEVICE_STATE_REASON_NO_SECRETS));
    }

    #[test]
    fn vpn_error_clears_busy_vpn_without_aborting_wifi_connect() {
        let snapshot = Arc::new(Mutex::new(DbusSnapshot::default()));
        {
            let mut snap = snapshot.lock().unwrap();
            snap.wifi.available = true;
            snap.wifi.enabled = true;
            snap.wifi.connecting_ssid = Some("HomeNet".to_string());
            snap.wifi.connecting_stage = Some(WifiConnectionStage::ObtainingIp);
            snap.wifi.busy_vpn = Some(("/vpn/1".to_string(), VpnBusyOp::Connecting));
            snap.wifi.vpns = vec![VpnConnection {
                name: "WorkVPN".to_string(),
                connection_path: "/vpn/1".to_string(),
                active: false,
                state: VpnConnectionState::Disconnected,
                ..Default::default()
            }];
        }

        let mut tracker = WifiTracker {
            device_path: Some("/org/freedesktop/NetworkManager/Devices/2".to_string()),
            connecting_started: Some(Instant::now()),
            vpn_busy_started: Some(Instant::now()),
            ..Default::default()
        };

        let next = WifiState {
            nm_available: true,
            available: true,
            enabled: true,
            device_path: tracker.device_path.clone(),
            device_state: NM_DEVICE_STATE_IP_CONFIG,
            vpns: vec![VpnConnection {
                name: "WorkVPN".to_string(),
                connection_path: "/vpn/1".to_string(),
                active: false,
                state: VpnConnectionState::Disconnected,
                ..Default::default()
            }],
            ..Default::default()
        };

        apply_wifi_fetch_result(
            &snapshot,
            None,
            Some(&mut tracker),
            next,
            NM_DEVICE_STATE_IP_CONFIG,
            Some("HomeNet".to_string()),
            false,
            None,
            Some("Failed to connect VPN: polkit denied".to_string()),
        );

        {
            let snap = snapshot.lock().unwrap();
            assert_eq!(snap.wifi.busy_vpn, None);
            assert!(tracker.vpn_busy_started.is_none());
            assert_eq!(
                snap.wifi.vpn_last_error.as_deref(),
                Some("Failed to connect VPN: polkit denied")
            );
            assert_eq!(snap.wifi.connecting_ssid.as_deref(), Some("HomeNet"));
            assert_eq!(snap.wifi.connecting_stage, Some(WifiConnectionStage::ObtainingIp));
            assert_eq!(snap.wifi.last_error, None);
            assert!(tracker.connecting_started.is_some());
        }

        // Transitioning !active -> active clears vpn_last_error without touching Wi-Fi last_error.
        let next_active = WifiState {
            nm_available: true,
            available: true,
            enabled: true,
            device_path: tracker.device_path.clone(),
            device_state: NM_DEVICE_STATE_IP_CONFIG,
            vpns: vec![VpnConnection {
                name: "WorkVPN".to_string(),
                connection_path: "/vpn/1".to_string(),
                active: true,
                state: VpnConnectionState::Activated,
                ..Default::default()
            }],
            ..Default::default()
        };
        apply_wifi_fetch_result(
            &snapshot,
            None,
            Some(&mut tracker),
            next_active,
            NM_DEVICE_STATE_IP_CONFIG,
            Some("HomeNet".to_string()),
            false,
            None,
            None,
        );
        let snap = snapshot.lock().unwrap();
        assert_eq!(snap.wifi.vpn_last_error, None);
        assert_eq!(snap.wifi.connecting_ssid.as_deref(), Some("HomeNet"));
    }

    #[test]
    fn nm_vpn_state_changed_failed_sets_vpn_last_error_and_clears_busy() {
        let snapshot = Arc::new(Mutex::new(DbusSnapshot::default()));
        {
            let mut snap = snapshot.lock().unwrap();
            snap.wifi.busy_vpn = Some(("/vpn/1".to_string(), VpnBusyOp::Connecting));
        }

        let connect_msg = zbus::Message::signal(
            "/org/freedesktop/NetworkManager/ActiveConnection/5",
            NM_VPN_CONN_IFACE,
            "VpnStateChanged",
        )
        .build(&(3u32, 0u32))
        .unwrap();
        handle_nm_vpn_state_changed_signal(&connect_msg, &snapshot, None);
        {
            let snap = snapshot.lock().unwrap();
            assert_eq!(snap.wifi.busy_vpn, Some(("/vpn/1".to_string(), VpnBusyOp::Connecting)));
            assert_eq!(snap.wifi.vpn_last_error, None);
        }

        let failed_msg = zbus::Message::signal(
            "/org/freedesktop/NetworkManager/ActiveConnection/5",
            NM_VPN_CONN_IFACE,
            "VpnStateChanged",
        )
        .build(&(6u32, 9u32))
        .unwrap();
        handle_nm_vpn_state_changed_signal(&failed_msg, &snapshot, None);
        {
            let snap = snapshot.lock().unwrap();
            assert_eq!(snap.wifi.busy_vpn, None);
            assert_eq!(
                snap.wifi.vpn_last_error.as_deref(),
                Some("VPN credentials required (no secrets)")
            );
        }
    }

    #[test]
    fn active_conn_deactivated_clears_wireguard_busy_vpn_and_ignores_other_vpns() {
        let snapshot = Arc::new(Mutex::new(DbusSnapshot::default()));
        {
            let mut snap = snapshot.lock().unwrap();
            snap.wifi.vpns = vec![
                VpnConnection {
                    name: "WorkWG".to_string(),
                    connection_path: "/vpn/wg".to_string(),
                    active_path: Some(
                        "/org/freedesktop/NetworkManager/ActiveConnection/10".to_string(),
                    ),
                    ..Default::default()
                },
                VpnConnection {
                    name: "OtherVPN".to_string(),
                    connection_path: "/vpn/other".to_string(),
                    active_path: Some(
                        "/org/freedesktop/NetworkManager/ActiveConnection/20".to_string(),
                    ),
                    ..Default::default()
                },
            ];
            snap.wifi.busy_vpn = Some(("/vpn/wg".to_string(), VpnBusyOp::Connecting));
        }

        let activating_msg = zbus::Message::signal(
            "/org/freedesktop/NetworkManager/ActiveConnection/10",
            NM_ACTIVE_CONN_IFACE,
            "StateChanged",
        )
        .build(&(1u32, 0u32))
        .unwrap();
        handle_nm_active_conn_state_changed_signal(&activating_msg, &snapshot, None);
        {
            let snap = snapshot.lock().unwrap();
            assert_eq!(snap.wifi.busy_vpn, Some(("/vpn/wg".to_string(), VpnBusyOp::Connecting)));
            assert_eq!(snap.wifi.vpn_last_error, None);
        }

        let other_deactivated_msg = zbus::Message::signal(
            "/org/freedesktop/NetworkManager/ActiveConnection/20",
            NM_ACTIVE_CONN_IFACE,
            "StateChanged",
        )
        .build(&(4u32, 13u32))
        .unwrap();
        handle_nm_active_conn_state_changed_signal(&other_deactivated_msg, &snapshot, None);
        {
            let snap = snapshot.lock().unwrap();
            assert_eq!(snap.wifi.busy_vpn, Some(("/vpn/wg".to_string(), VpnBusyOp::Connecting)));
            assert_eq!(snap.wifi.vpn_last_error, None);
        }

        let wg_failed_msg = zbus::Message::signal(
            "/org/freedesktop/NetworkManager/ActiveConnection/10",
            NM_ACTIVE_CONN_IFACE,
            "StateChanged",
        )
        .build(&(4u32, 13u32))
        .unwrap();
        handle_nm_active_conn_state_changed_signal(&wg_failed_msg, &snapshot, None);
        {
            let snap = snapshot.lock().unwrap();
            assert_eq!(snap.wifi.busy_vpn, None);
            assert_eq!(
                snap.wifi.vpn_last_error.as_deref(),
                Some("VPN device failed to initialize")
            );
        }

        {
            let mut snap = snapshot.lock().unwrap();
            snap.wifi.busy_vpn = Some(("/vpn/wg".to_string(), VpnBusyOp::Connecting));
            snap.wifi.vpn_last_error = None;
        }
        let wg_cancelled_msg = zbus::Message::signal(
            "/org/freedesktop/NetworkManager/ActiveConnection/10",
            NM_ACTIVE_CONN_IFACE,
            "StateChanged",
        )
        .build(&(4u32, 2u32))
        .unwrap();
        handle_nm_active_conn_state_changed_signal(&wg_cancelled_msg, &snapshot, None);
        {
            let snap = snapshot.lock().unwrap();
            assert_eq!(snap.wifi.busy_vpn, None);
            assert_eq!(snap.wifi.vpn_last_error, None);
        }

        // Ignored when busy_vpn is None
        handle_nm_active_conn_state_changed_signal(&wg_failed_msg, &snapshot, None);
        {
            let snap = snapshot.lock().unwrap();
            assert_eq!(snap.wifi.busy_vpn, None);
            assert_eq!(snap.wifi.vpn_last_error, None);
        }
    }

    #[test]
    fn nm_vpn_state_changed_ignores_unrelated_path_and_handles_disconnect_while_connecting() {
        let snapshot = Arc::new(Mutex::new(DbusSnapshot::default()));
        {
            let mut snap = snapshot.lock().unwrap();
            snap.wifi.vpns = vec![
                VpnConnection {
                    name: "WorkVPN".to_string(),
                    connection_path: "/vpn/1".to_string(),
                    active_path: Some(
                        "/org/freedesktop/NetworkManager/ActiveConnection/5".to_string(),
                    ),
                    ..Default::default()
                },
                VpnConnection {
                    name: "OtherVPN".to_string(),
                    connection_path: "/vpn/2".to_string(),
                    active_path: Some(
                        "/org/freedesktop/NetworkManager/ActiveConnection/6".to_string(),
                    ),
                    ..Default::default()
                },
            ];
            snap.wifi.busy_vpn = Some(("/vpn/1".to_string(), VpnBusyOp::Connecting));
        }

        let other_failed = zbus::Message::signal(
            "/org/freedesktop/NetworkManager/ActiveConnection/6",
            NM_VPN_CONN_IFACE,
            "VpnStateChanged",
        )
        .build(&(6u32, 10u32))
        .unwrap();
        handle_nm_vpn_state_changed_signal(&other_failed, &snapshot, None);
        {
            let snap = snapshot.lock().unwrap();
            assert_eq!(snap.wifi.busy_vpn, Some(("/vpn/1".to_string(), VpnBusyOp::Connecting)));
            assert_eq!(snap.wifi.vpn_last_error, None);
        }

        let unrelated_failed = zbus::Message::signal(
            "/org/freedesktop/NetworkManager/ActiveConnection/99",
            NM_VPN_CONN_IFACE,
            "VpnStateChanged",
        )
        .build(&(6u32, 10u32))
        .unwrap();
        handle_nm_vpn_state_changed_signal(&unrelated_failed, &snapshot, None);
        {
            let snap = snapshot.lock().unwrap();
            assert_eq!(snap.wifi.busy_vpn, Some(("/vpn/1".to_string(), VpnBusyOp::Connecting)));
            assert_eq!(snap.wifi.vpn_last_error, None);
        }

        let cancelled_msg = zbus::Message::signal(
            "/org/freedesktop/NetworkManager/ActiveConnection/5",
            NM_VPN_CONN_IFACE,
            "VpnStateChanged",
        )
        .build(&(7u32, 2u32))
        .unwrap();
        handle_nm_vpn_state_changed_signal(&cancelled_msg, &snapshot, None);
        {
            let snap = snapshot.lock().unwrap();
            assert_eq!(snap.wifi.busy_vpn, None);
            assert_eq!(snap.wifi.vpn_last_error, None);
        }

        {
            let mut snap = snapshot.lock().unwrap();
            snap.wifi.busy_vpn = Some(("/vpn/1".to_string(), VpnBusyOp::Connecting));
        }
        let disconnect_err_msg = zbus::Message::signal(
            "/org/freedesktop/NetworkManager/ActiveConnection/5",
            NM_VPN_CONN_IFACE,
            "VpnStateChanged",
        )
        .build(&(7u32, 12u32))
        .unwrap();
        handle_nm_vpn_state_changed_signal(&disconnect_err_msg, &snapshot, None);
        {
            let snap = snapshot.lock().unwrap();
            assert_eq!(snap.wifi.busy_vpn, None);
            assert_eq!(snap.wifi.vpn_last_error.as_deref(), Some("VPN dependency failed"));
        }

        {
            let mut snap = snapshot.lock().unwrap();
            snap.wifi.vpn_last_error = None;
        }
        let idle_failed = zbus::Message::signal(
            "/org/freedesktop/NetworkManager/ActiveConnection/5",
            NM_VPN_CONN_IFACE,
            "VpnStateChanged",
        )
        .build(&(6u32, 14u32))
        .unwrap();
        handle_nm_vpn_state_changed_signal(&idle_failed, &snapshot, None);
        {
            let snap = snapshot.lock().unwrap();
            assert_eq!(snap.wifi.vpn_last_error.as_deref(), Some("VPN device removed"));
        }
    }
}
