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
    super::{
        extract_bytes, extract_str,
        network_wire::{
            decode_active_conn_props, decode_ap_props, decode_connection_settings,
            decode_device_props, decode_device_state_changed, decode_ip4_config,
            decode_object_path_array, decode_prop_bool, decode_prop_object_path_array,
            decode_prop_str, decode_prop_u32, decode_properties_changed_has_key, decode_u32_pair,
            is_valid_object_path, match_device_props, match_device_state_changed,
            msg_delete_connection, msg_get_all_access_points, msg_get_all_props, msg_get_devices,
            msg_get_prop, msg_get_settings, msg_list_connections, ParsedApProps, ParsedDeviceProps,
            ParsedSavedConnection, SavedVpn as WireSavedVpn, DBUS_PROPS_IFACE,
            MATCH_NM_ACTIVE_CONN_STATE, MATCH_NM_ROOT_PROPS, MATCH_NM_VPN_STATE,
        },
        session_worker::{
            SessionState, SessionWorkerAction, SessionWorkerModel, DBUS_CALL_TIMEOUT,
        },
        unwrap_variant, update_snapshot, DbusSnapshot,
    },
    crate::network::{
        classify_ap_security, decode_ssid, dedup_and_sort_aps, format_ipv4_nm_u32,
        format_nm_vpn_reason, format_vpn_type, reconcile_wifi_connection_state,
        run_command_with_timeout, ActiveNetworkDetails, NetworkCommand, VpnBusyOp, VpnConnection,
        VpnConnectionState, WifiAccessPoint, WifiConnectionStage, WifiErrorUpdate,
        WifiReconcileInput, WifiSecurity, WifiState, WiredDeviceState, WiredState,
        NM_ACTIVE_CONN_IFACE, NM_AP_IFACE, NM_DEST, NM_DEVICE_IFACE, NM_DEVICE_STATE_ACTIVATED,
        NM_DEVICE_STATE_DISCONNECTED, NM_DEVICE_STATE_FAILED, NM_DEVICE_STATE_PREPARE,
        NM_DEVICE_STATE_UNAVAILABLE, NM_DEVICE_STATE_UNMANAGED, NM_DEVICE_TYPE_ETHERNET,
        NM_DEVICE_TYPE_WIFI, NM_IFACE, NM_IP4CONFIG_IFACE, NM_PATH, NM_SETTINGS_CONN_IFACE,
        NM_SETTINGS_IFACE, NM_SETTINGS_PATH, NM_WIRELESS_IFACE,
    },
    tema_dbus::{
        bus,
        connection::{CallResult, DbusAction, DbusConnectionId},
        wire::{Message, MessageType},
    },
    tema_runner::{Dispatcher, Redispatcher},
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

#[allow(dead_code)]
#[derive(Debug)]
pub(super) enum NetworkAction {
    MatchRuleReply {
        label: &'static str,
        result: CallResult,
    },
    OnlineStateReply {
        gen: u64,
        is_initial: bool,
        result: CallResult,
    },
    OnlineConnectivityReply {
        gen: u64,
        is_initial: bool,
        result: CallResult,
    },
    RefreshWirelessEnabled {
        gen: u64,
        result: CallResult,
    },
    RefreshWirelessHwEnabled {
        gen: u64,
        result: CallResult,
    },
    RefreshDevices {
        gen: u64,
        result: CallResult,
    },
    RefreshDeviceProps {
        gen: u64,
        path: String,
        result: CallResult,
    },
    RefreshSavedList {
        gen: u64,
        result: CallResult,
    },
    RefreshSavedSettings {
        gen: u64,
        path: String,
        result: CallResult,
    },
    RefreshActiveConns {
        gen: u64,
        result: CallResult,
    },
    RefreshActiveConnProps {
        gen: u64,
        path: String,
        result: CallResult,
    },
    RefreshActiveVpnState {
        gen: u64,
        conn_path: String,
        active_path: String,
        ac_state: u32,
        ip4_path: Option<String>,
        result: CallResult,
    },
    RefreshActiveVpnIp4 {
        gen: u64,
        conn_path: String,
        active_path: String,
        vpn_state: VpnConnectionState,
        result: CallResult,
    },
    RefreshWiredIp4 {
        gen: u64,
        result: CallResult,
    },
    RefreshWifiActiveAp {
        gen: u64,
        result: CallResult,
    },
    RefreshWifiDevState {
        gen: u64,
        result: CallResult,
    },
    RefreshWifiActiveConn {
        gen: u64,
        result: CallResult,
    },
    RefreshWifiConnectingId {
        gen: u64,
        result: CallResult,
    },
    RefreshWifiAps {
        gen: u64,
        result: CallResult,
    },
    RefreshWifiApProps {
        gen: u64,
        path: String,
        result: CallResult,
    },
    RefreshWifiIp4 {
        gen: u64,
        result: CallResult,
    },
    DeleteBrokenProfileReply {
        path: String,
        result: CallResult,
    },
}

#[allow(dead_code)]
#[derive(Default)]
struct NetworkTracker {
    connecting_started: Option<Instant>,
    vpn_busy_started: Option<Instant>,
    last_failure_reason: Option<u32>,
    newly_created_profile: Option<(String, String)>,
}

#[allow(dead_code)]
#[derive(Default)]
struct PendingRefresh {
    clear_scanning: bool,
    query_online: bool,
    cmd_error: Option<String>,
    vpn_cmd_error: Option<String>,
}

#[allow(dead_code)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RefreshStage {
    Stage1Discovery,
    Stage2WifiAndWired,
    Stage3WifiIp4,
}

#[allow(dead_code)]
struct RefreshSession {
    gen: u64,
    stage: RefreshStage,
    pending_calls: usize,
    clear_scanning: bool,
    cmd_error: Option<String>,
    vpn_cmd_error: Option<String>,
    enabled: bool,
    hardware_blocked: bool,
    device_paths: Vec<String>,
    device_props: HashMap<String, ParsedDeviceProps>,
    saved_wifi_ssids: Vec<String>,
    saved_vpns: Vec<WireSavedVpn>,
    active_vpns: HashMap<String, (String, VpnConnectionState, Option<String>)>,
    wired_base: Option<WiredState>,
    wired_ipv4: Option<String>,
    wifi_device_path: Option<String>,
    wifi_dev_state_discovered: u32,
    wifi_hw_address: Option<String>,
    wifi_ip4_path: Option<String>,
    active_ap_path: Option<String>,
    wifi_dev_state: u32,
    nm_connecting_ssid: Option<String>,
    ap_paths: Vec<String>,
    ap_props: HashMap<String, ParsedApProps>,
    wifi_state_partial: Option<WifiState>,
}

#[allow(dead_code)]
struct WiredCandidate {
    device_path: String,
    state: WiredDeviceState,
    device_name: Option<String>,
    mac: Option<String>,
    ip4_path: Option<String>,
}

#[allow(dead_code)]
#[derive(Default)]
pub(super) struct NetworkManager {
    tracker: NetworkTracker,
    subscribed_wifi_device: Option<String>,
    subscribed_wired_device: Option<String>,
    next_gen: u64,
    active_refresh: Option<RefreshSession>,
    pending_refresh: Option<PendingRefresh>,
    online_gen: u64,
    initial_online_done: bool,
}

#[allow(dead_code)]
fn dispatch_nm_call<F>(
    conn_id: DbusConnectionId<SessionState>,
    dispatcher: &mut Dispatcher<SessionState>,
    msg: Message,
    map: F,
) where
    F: Fn(CallResult) -> NetworkAction + 'static,
{
    dispatcher.dispatch_to(
        conn_id,
        DbusAction::Call {
            msg,
            fds: Vec::new(),
            timeout: DBUS_CALL_TIMEOUT,
            dispatch_to: Redispatcher::to::<SessionWorkerModel>(move |result| {
                SessionWorkerAction::Network(map(result))
            }),
        },
    );
}

#[allow(dead_code)]
fn dispatch_nm_match(
    conn_id: DbusConnectionId<SessionState>,
    dispatcher: &mut Dispatcher<SessionState>,
    msg: Message,
    label: &'static str,
) {
    dispatch_nm_call(conn_id, dispatcher, msg, move |result| NetworkAction::MatchRuleReply {
        label,
        result,
    });
}

#[allow(dead_code)]
fn apply_nm_vpn_state_changed_fields(
    state_val: u32,
    reason: u32,
    sig_path: Option<&str>,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&OwnedFd>,
) {
    if state_val == 6 {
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
    } else if state_val == 7 {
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

#[allow(dead_code)]
fn apply_nm_active_conn_state_changed_fields(
    state_val: u32,
    reason: u32,
    sig_path: Option<&str>,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&OwnedFd>,
) {
    if state_val != 4 {
        return;
    }
    let Some(sig_path) = sig_path else {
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

#[allow(dead_code)]
fn apply_wifi_state_changed_fields(
    new_state: u32,
    reason: u32,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&OwnedFd>,
    last_failure_reason: &mut Option<u32>,
) -> bool {
    if new_state == NM_DEVICE_STATE_FAILED {
        *last_failure_reason = Some(reason);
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
            | NM_DEVICE_STATE_DISCONNECTED
            | NM_DEVICE_STATE_UNAVAILABLE
            | NM_DEVICE_STATE_UNMANAGED
            | NM_DEVICE_STATE_PREPARE
    )
}

#[allow(dead_code)]
#[allow(clippy::too_many_arguments)]
fn apply_wifi_fetch_result_v2(
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&OwnedFd>,
    mut tracker: Option<&mut NetworkTracker>,
    mut next: WifiState,
    wifi_dev_state: u32,
    nm_connecting_ssid: Option<String>,
    clear_scanning: bool,
    cmd_error: Option<String>,
    vpn_cmd_error: Option<String>,
) -> Option<String> {
    let mut broken_profile: Option<String> = None;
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

#[allow(dead_code)]
fn insert_active_vpn(
    active_vpns: &mut HashMap<String, (String, VpnConnectionState, Option<String>)>,
    conn_path: String,
    active_path: String,
    vpn_state: VpnConnectionState,
    ipv4: Option<String>,
) {
    let should_insert = !active_vpns.contains_key(&conn_path)
        || !matches!(
            vpn_state,
            VpnConnectionState::Deactivating | VpnConnectionState::Disconnected
        );
    if should_insert {
        active_vpns.insert(conn_path, (active_path, vpn_state, ipv4));
    }
}

#[allow(dead_code)]
impl NetworkManager {
    pub(super) fn setup(
        &mut self,
        state: &SessionState,
        conn_id: Option<DbusConnectionId<SessionState>>,
        dispatcher: &mut Dispatcher<SessionState>,
    ) {
        let Some(cid) = conn_id else {
            self.handle_disconnect();
            apply_wifi_fetch_result_v2(
                &state.snapshot,
                state.wakeup_write_fd.as_deref(),
                Some(&mut self.tracker),
                WifiState::default(),
                0,
                None,
                false,
                None,
                None,
            );
            return;
        };

        dispatch_nm_match(cid, dispatcher, bus::add_match(MATCH_NM_ROOT_PROPS), "nm-root-props");
        dispatch_nm_match(cid, dispatcher, bus::add_match(MATCH_NM_VPN_STATE), "nm-vpn-state");
        dispatch_nm_match(
            cid,
            dispatcher,
            bus::add_match(MATCH_NM_ACTIVE_CONN_STATE),
            "nm-active-conn-state",
        );

        self.schedule_refresh(state, Some(cid), dispatcher, false, true, None, None);
    }

    pub(super) fn handle_disconnect(&mut self) {
        self.active_refresh = None;
        self.pending_refresh = None;
        self.subscribed_wifi_device = None;
        self.subscribed_wired_device = None;
    }

    pub(super) fn handle_signal(
        &mut self,
        state: &SessionState,
        conn_id: DbusConnectionId<SessionState>,
        dispatcher: &mut Dispatcher<SessionState>,
        msg: &Message,
    ) {
        if msg.kind != MessageType::Signal {
            return;
        }
        match (msg.path(), msg.interface(), msg.member()) {
            (Some(NM_PATH), Some(DBUS_PROPS_IFACE), Some("PropertiesChanged")) => {
                self.schedule_refresh(state, Some(conn_id), dispatcher, false, true, None, None);
            }
            (Some(path), Some(DBUS_PROPS_IFACE), Some("PropertiesChanged"))
                if self.subscribed_wifi_device.as_deref() == Some(path) =>
            {
                let clear_scanning = decode_properties_changed_has_key(msg, "LastScan");
                self.schedule_refresh(
                    state,
                    Some(conn_id),
                    dispatcher,
                    clear_scanning,
                    false,
                    None,
                    None,
                );
            }
            (Some(path), Some(NM_DEVICE_IFACE), Some("StateChanged"))
                if self.subscribed_wifi_device.as_deref() == Some(path) =>
            {
                let Some((new_state, _old_state, reason)) = decode_device_state_changed(msg) else {
                    return;
                };
                if apply_wifi_state_changed_fields(
                    new_state,
                    reason,
                    &state.snapshot,
                    state.wakeup_write_fd.as_deref(),
                    &mut self.tracker.last_failure_reason,
                ) {
                    self.schedule_refresh(
                        state,
                        Some(conn_id),
                        dispatcher,
                        false,
                        false,
                        None,
                        None,
                    );
                }
            }
            (Some(path), Some(DBUS_PROPS_IFACE), Some("PropertiesChanged"))
                if self.subscribed_wired_device.as_deref() == Some(path) =>
            {
                self.schedule_refresh(state, Some(conn_id), dispatcher, false, false, None, None);
            }
            (sig_path, Some(NM_VPN_CONN_IFACE), Some("VpnStateChanged")) => {
                let Some((vpn_state, reason)) = decode_u32_pair(msg) else {
                    return;
                };
                apply_nm_vpn_state_changed_fields(
                    vpn_state,
                    reason,
                    sig_path,
                    &state.snapshot,
                    state.wakeup_write_fd.as_deref(),
                );
                self.schedule_refresh(state, Some(conn_id), dispatcher, false, false, None, None);
            }
            (sig_path, Some(NM_ACTIVE_CONN_IFACE), Some("StateChanged")) => {
                let Some((ac_state, reason)) = decode_u32_pair(msg) else {
                    return;
                };
                apply_nm_active_conn_state_changed_fields(
                    ac_state,
                    reason,
                    sig_path,
                    &state.snapshot,
                    state.wakeup_write_fd.as_deref(),
                );
                self.schedule_refresh(state, Some(conn_id), dispatcher, false, false, None, None);
            }
            _ => {}
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn schedule_refresh(
        &mut self,
        state: &SessionState,
        conn_id: Option<DbusConnectionId<SessionState>>,
        dispatcher: &mut Dispatcher<SessionState>,
        clear_scanning: bool,
        query_online: bool,
        cmd_error: Option<String>,
        vpn_cmd_error: Option<String>,
    ) {
        let Some(cid) = conn_id else {
            self.handle_disconnect();
            apply_wifi_fetch_result_v2(
                &state.snapshot,
                state.wakeup_write_fd.as_deref(),
                Some(&mut self.tracker),
                WifiState::default(),
                0,
                None,
                clear_scanning,
                cmd_error,
                vpn_cmd_error,
            );
            return;
        };

        if self.active_refresh.is_some() {
            let pending = self
                .pending_refresh
                .get_or_insert_with(PendingRefresh::default);
            pending.clear_scanning |= clear_scanning;
            pending.query_online |= query_online;
            if cmd_error.is_some() {
                pending.cmd_error = cmd_error;
            }
            if vpn_cmd_error.is_some() {
                pending.vpn_cmd_error = vpn_cmd_error;
            }
            return;
        }

        self.start_refresh(cid, dispatcher, clear_scanning, query_online, cmd_error, vpn_cmd_error);
    }

    fn start_refresh(
        &mut self,
        conn_id: DbusConnectionId<SessionState>,
        dispatcher: &mut Dispatcher<SessionState>,
        clear_scanning: bool,
        query_online: bool,
        cmd_error: Option<String>,
        vpn_cmd_error: Option<String>,
    ) {
        self.next_gen += 1;
        let gen = self.next_gen;
        self.active_refresh = Some(RefreshSession {
            gen,
            stage: RefreshStage::Stage1Discovery,
            pending_calls: 5,
            clear_scanning,
            cmd_error,
            vpn_cmd_error,
            enabled: false,
            hardware_blocked: false,
            device_paths: Vec::new(),
            device_props: HashMap::new(),
            saved_wifi_ssids: Vec::new(),
            saved_vpns: Vec::new(),
            active_vpns: HashMap::new(),
            wired_base: None,
            wired_ipv4: None,
            wifi_device_path: None,
            wifi_dev_state_discovered: 0,
            wifi_hw_address: None,
            wifi_ip4_path: None,
            active_ap_path: None,
            wifi_dev_state: 0,
            nm_connecting_ssid: None,
            ap_paths: Vec::new(),
            ap_props: HashMap::new(),
            wifi_state_partial: None,
        });

        dispatch_nm_call(
            conn_id,
            dispatcher,
            msg_get_prop(NM_PATH, NM_IFACE, "WirelessEnabled"),
            move |result| NetworkAction::RefreshWirelessEnabled { gen, result },
        );
        dispatch_nm_call(
            conn_id,
            dispatcher,
            msg_get_prop(NM_PATH, NM_IFACE, "WirelessHardwareEnabled"),
            move |result| NetworkAction::RefreshWirelessHwEnabled { gen, result },
        );
        dispatch_nm_call(conn_id, dispatcher, msg_get_devices(), move |result| {
            NetworkAction::RefreshDevices { gen, result }
        });
        dispatch_nm_call(conn_id, dispatcher, msg_list_connections(), move |result| {
            NetworkAction::RefreshSavedList { gen, result }
        });
        dispatch_nm_call(
            conn_id,
            dispatcher,
            msg_get_prop(NM_PATH, NM_IFACE, "ActiveConnections"),
            move |result| NetworkAction::RefreshActiveConns { gen, result },
        );

        if query_online {
            self.query_nm_online(conn_id, dispatcher, !self.initial_online_done);
        }
    }

    fn query_nm_online(
        &mut self,
        conn_id: DbusConnectionId<SessionState>,
        dispatcher: &mut Dispatcher<SessionState>,
        is_initial: bool,
    ) {
        self.online_gen += 1;
        let gen = self.online_gen;
        dispatch_nm_call(
            conn_id,
            dispatcher,
            msg_get_prop(NM_PATH, NM_IFACE, "State"),
            move |result| NetworkAction::OnlineStateReply { gen, is_initial, result },
        );
    }

    fn apply_online_result(&mut self, state: &SessionState, is_initial: bool, online: bool) {
        self.initial_online_done = true;
        update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
            let was_online = snap.network_online;
            if was_online != online {
                snap.network_online = online;
                if !is_initial && !was_online && online {
                    snap.network_reconnect_seq = snap.network_reconnect_seq.wrapping_add(1);
                }
                true
            } else {
                false
            }
        });
    }

    fn sync_device_match_rules(
        &mut self,
        conn_id: Option<DbusConnectionId<SessionState>>,
        state: &SessionState,
        dispatcher: &mut Dispatcher<SessionState>,
    ) {
        let (current_dev_path, current_wired_path) = state
            .snapshot
            .lock()
            .map(|s| (s.wifi.device_path.clone(), s.wifi.wired.device_path.clone()))
            .unwrap_or_else(|poisoned| {
                let guard = poisoned.into_inner();
                (guard.wifi.device_path.clone(), guard.wifi.wired.device_path.clone())
            });

        if self.subscribed_wifi_device != current_dev_path {
            if let Some(old) = self.subscribed_wifi_device.take() {
                if let Some(cid) = conn_id {
                    dispatch_nm_match(
                        cid,
                        dispatcher,
                        bus::remove_match(&match_device_props(&old)),
                        "remove-wifi-props",
                    );
                    dispatch_nm_match(
                        cid,
                        dispatcher,
                        bus::remove_match(&match_device_state_changed(&old)),
                        "remove-wifi-state",
                    );
                }
            }
            if let (Some(cid), Some(new_path)) = (conn_id, current_dev_path) {
                dispatch_nm_match(
                    cid,
                    dispatcher,
                    bus::add_match(&match_device_props(&new_path)),
                    "add-wifi-props",
                );
                dispatch_nm_match(
                    cid,
                    dispatcher,
                    bus::add_match(&match_device_state_changed(&new_path)),
                    "add-wifi-state",
                );
                self.subscribed_wifi_device = Some(new_path);
            }
        }

        if self.subscribed_wired_device != current_wired_path {
            if let Some(old) = self.subscribed_wired_device.take() {
                if let Some(cid) = conn_id {
                    dispatch_nm_match(
                        cid,
                        dispatcher,
                        bus::remove_match(&match_device_props(&old)),
                        "remove-wired-props",
                    );
                }
            }
            if let (Some(cid), Some(new_path)) = (conn_id, current_wired_path) {
                dispatch_nm_match(
                    cid,
                    dispatcher,
                    bus::add_match(&match_device_props(&new_path)),
                    "add-wired-props",
                );
                self.subscribed_wired_device = Some(new_path);
            }
        }
    }

    pub(super) fn handle_action(
        &mut self,
        state: &SessionState,
        conn_id: Option<DbusConnectionId<SessionState>>,
        dispatcher: &mut Dispatcher<SessionState>,
        action: NetworkAction,
    ) {
        match action {
            NetworkAction::MatchRuleReply { label, result } => {
                if let Err(err) = result {
                    log::debug!("networkmanager match rule ({label}) failed: {err}");
                }
            }
            NetworkAction::DeleteBrokenProfileReply { path, result } => {
                if let Err(err) = result {
                    log::debug!("networkmanager Delete broken profile {path} failed: {err}");
                }
            }
            NetworkAction::OnlineStateReply { gen, is_initial, result } => {
                if gen != self.online_gen {
                    return;
                }
                let nm_state = result
                    .ok()
                    .and_then(|r| decode_prop_u32(&r.msg))
                    .unwrap_or(0);
                if nm_state < 60 {
                    self.apply_online_result(state, is_initial, false);
                } else if let Some(cid) = conn_id {
                    dispatch_nm_call(
                        cid,
                        dispatcher,
                        msg_get_prop(NM_PATH, NM_IFACE, "Connectivity"),
                        move |res| NetworkAction::OnlineConnectivityReply {
                            gen,
                            is_initial,
                            result: res,
                        },
                    );
                } else {
                    self.apply_online_result(state, is_initial, false);
                }
            }
            NetworkAction::OnlineConnectivityReply { gen, is_initial, result } => {
                if gen != self.online_gen {
                    return;
                }
                let connectivity = result
                    .ok()
                    .and_then(|r| decode_prop_u32(&r.msg))
                    .unwrap_or(0);
                self.apply_online_result(state, is_initial, connectivity != 1);
            }
            NetworkAction::RefreshWirelessEnabled { gen, result } => {
                let Some(session) = self.active_refresh.as_mut() else {
                    return;
                };
                if session.gen != gen || session.stage != RefreshStage::Stage1Discovery {
                    return;
                }
                session.pending_calls = session.pending_calls.saturating_sub(1);
                session.enabled = match result {
                    Ok(reply) => decode_prop_bool(&reply.msg).unwrap_or(false),
                    Err(err) => {
                        log::debug!("networkmanager WirelessEnabled unavailable: {err}");
                        false
                    }
                };
                self.maybe_advance_refresh(state, conn_id, dispatcher);
            }
            NetworkAction::RefreshWirelessHwEnabled { gen, result } => {
                let Some(session) = self.active_refresh.as_mut() else {
                    return;
                };
                if session.gen != gen || session.stage != RefreshStage::Stage1Discovery {
                    return;
                }
                session.pending_calls = session.pending_calls.saturating_sub(1);
                session.hardware_blocked = match result {
                    Ok(reply) => !decode_prop_bool(&reply.msg).unwrap_or(true),
                    Err(err) => {
                        log::debug!("networkmanager WirelessHardwareEnabled unavailable: {err}");
                        false
                    }
                };
                self.maybe_advance_refresh(state, conn_id, dispatcher);
            }
            NetworkAction::RefreshDevices { gen, result } => {
                let Some(session) = self.active_refresh.as_ref() else {
                    return;
                };
                if session.gen != gen || session.stage != RefreshStage::Stage1Discovery {
                    return;
                }
                let paths = match result {
                    Ok(reply) => decode_object_path_array(&reply.msg),
                    Err(err) => {
                        log::debug!("networkmanager GetDevices failed: {err}");
                        let aborted = self.active_refresh.take().unwrap();
                        let broken_profile = apply_wifi_fetch_result_v2(
                            &state.snapshot,
                            state.wakeup_write_fd.as_deref(),
                            Some(&mut self.tracker),
                            WifiState::default(),
                            0,
                            None,
                            aborted.clear_scanning,
                            aborted.cmd_error,
                            aborted.vpn_cmd_error,
                        );
                        if let (Some(cid), Some(path)) = (conn_id, broken_profile) {
                            dispatch_nm_call(
                                cid,
                                dispatcher,
                                msg_delete_connection(&path),
                                move |res| NetworkAction::DeleteBrokenProfileReply {
                                    path: path.clone(),
                                    result: res,
                                },
                            );
                        }
                        self.sync_device_match_rules(conn_id, state, dispatcher);
                        if let Some(pending) = self.pending_refresh.take() {
                            self.schedule_refresh(
                                state,
                                conn_id,
                                dispatcher,
                                pending.clear_scanning,
                                pending.query_online,
                                pending.cmd_error,
                                pending.vpn_cmd_error,
                            );
                        }
                        return;
                    }
                };
                let valid_paths: Vec<String> = paths
                    .into_iter()
                    .filter(|p| p != "/" && is_valid_object_path(p))
                    .collect();
                {
                    let session = self.active_refresh.as_mut().unwrap();
                    session.pending_calls = session.pending_calls.saturating_sub(1);
                    session.device_paths = valid_paths.clone();
                    if let Some(cid) = conn_id {
                        for dev_path in valid_paths {
                            session.pending_calls += 1;
                            dispatch_nm_call(
                                cid,
                                dispatcher,
                                msg_get_all_props(&dev_path, NM_DEVICE_IFACE),
                                move |res| NetworkAction::RefreshDeviceProps {
                                    gen,
                                    path: dev_path.clone(),
                                    result: res,
                                },
                            );
                        }
                    }
                }
                self.maybe_advance_refresh(state, conn_id, dispatcher);
            }
            NetworkAction::RefreshDeviceProps { gen, path, result } => {
                let Some(session) = self.active_refresh.as_mut() else {
                    return;
                };
                if session.gen != gen || session.stage != RefreshStage::Stage1Discovery {
                    return;
                }
                session.pending_calls = session.pending_calls.saturating_sub(1);
                if let Ok(reply) = result {
                    if let Some(props) = decode_device_props(&reply.msg) {
                        session.device_props.insert(path, props);
                    }
                }
                self.maybe_advance_refresh(state, conn_id, dispatcher);
            }
            NetworkAction::RefreshSavedList { gen, result } => {
                let Some(session) = self.active_refresh.as_mut() else {
                    return;
                };
                if session.gen != gen || session.stage != RefreshStage::Stage1Discovery {
                    return;
                }
                session.pending_calls = session.pending_calls.saturating_sub(1);
                match result {
                    Ok(reply) => {
                        let paths: Vec<String> = decode_object_path_array(&reply.msg)
                            .into_iter()
                            .filter(|p| p != "/" && is_valid_object_path(p))
                            .collect();
                        if let Some(cid) = conn_id {
                            for conn_path in paths {
                                session.pending_calls += 1;
                                dispatch_nm_call(
                                    cid,
                                    dispatcher,
                                    msg_get_settings(&conn_path),
                                    move |res| NetworkAction::RefreshSavedSettings {
                                        gen,
                                        path: conn_path.clone(),
                                        result: res,
                                    },
                                );
                            }
                        }
                    }
                    Err(err) => {
                        log::warn!("networkmanager ListConnections failed: {err}");
                    }
                }
                self.maybe_advance_refresh(state, conn_id, dispatcher);
            }
            NetworkAction::RefreshSavedSettings { gen, path, result } => {
                let Some(session) = self.active_refresh.as_mut() else {
                    return;
                };
                if session.gen != gen || session.stage != RefreshStage::Stage1Discovery {
                    return;
                }
                session.pending_calls = session.pending_calls.saturating_sub(1);
                if let Ok(reply) = result {
                    match decode_connection_settings(&path, &reply.msg) {
                        ParsedSavedConnection::Wifi { ssid, .. } => {
                            session.saved_wifi_ssids.push(ssid);
                        }
                        ParsedSavedConnection::Vpn(vpn) => {
                            session.saved_vpns.push(vpn);
                        }
                        ParsedSavedConnection::Other => {}
                    }
                }
                self.maybe_advance_refresh(state, conn_id, dispatcher);
            }
            NetworkAction::RefreshActiveConns { gen, result } => {
                let Some(session) = self.active_refresh.as_mut() else {
                    return;
                };
                if session.gen != gen || session.stage != RefreshStage::Stage1Discovery {
                    return;
                }
                session.pending_calls = session.pending_calls.saturating_sub(1);
                if let Ok(reply) = result {
                    let paths: Vec<String> = decode_prop_object_path_array(&reply.msg)
                        .into_iter()
                        .filter(|p| p != "/" && is_valid_object_path(p))
                        .collect();
                    if let Some(cid) = conn_id {
                        for active_path in paths {
                            session.pending_calls += 1;
                            dispatch_nm_call(
                                cid,
                                dispatcher,
                                msg_get_all_props(&active_path, NM_ACTIVE_CONN_IFACE),
                                move |res| NetworkAction::RefreshActiveConnProps {
                                    gen,
                                    path: active_path.clone(),
                                    result: res,
                                },
                            );
                        }
                    }
                }
                self.maybe_advance_refresh(state, conn_id, dispatcher);
            }
            NetworkAction::RefreshActiveConnProps { gen, path, result } => {
                let Some(session) = self.active_refresh.as_mut() else {
                    return;
                };
                if session.gen != gen || session.stage != RefreshStage::Stage1Discovery {
                    return;
                }
                session.pending_calls = session.pending_calls.saturating_sub(1);
                if let Ok(reply) = result {
                    if let Some(ac) = decode_active_conn_props(&reply.msg) {
                        if ac.is_vpn {
                            if let Some(conn_path) = ac.connection_path {
                                let valid_ip4 = ac
                                    .ip4_config
                                    .filter(|p| p != "/" && is_valid_object_path(p));
                                if ac.has_vpn_iface {
                                    if let Some(cid) = conn_id {
                                        session.pending_calls += 1;
                                        let active_path_for_msg = path.clone();
                                        dispatch_nm_call(
                                            cid,
                                            dispatcher,
                                            msg_get_prop(&path, NM_VPN_CONN_IFACE, "VpnState"),
                                            move |res| NetworkAction::RefreshActiveVpnState {
                                                gen,
                                                conn_path: conn_path.clone(),
                                                active_path: active_path_for_msg.clone(),
                                                ac_state: ac.state,
                                                ip4_path: valid_ip4.clone(),
                                                result: res,
                                            },
                                        );
                                    }
                                } else {
                                    let vpn_state = VpnConnectionState::from_nm(ac.state, None);
                                    if let (Some(cid), Some(ip4_path)) = (conn_id, valid_ip4) {
                                        session.pending_calls += 1;
                                        dispatch_nm_call(
                                            cid,
                                            dispatcher,
                                            msg_get_all_props(&ip4_path, NM_IP4CONFIG_IFACE),
                                            move |res| NetworkAction::RefreshActiveVpnIp4 {
                                                gen,
                                                conn_path: conn_path.clone(),
                                                active_path: path.clone(),
                                                vpn_state,
                                                result: res,
                                            },
                                        );
                                    } else {
                                        insert_active_vpn(
                                            &mut session.active_vpns,
                                            conn_path,
                                            path,
                                            vpn_state,
                                            None,
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
                self.maybe_advance_refresh(state, conn_id, dispatcher);
            }
            NetworkAction::RefreshActiveVpnState {
                gen,
                conn_path,
                active_path,
                ac_state,
                ip4_path,
                result,
            } => {
                let Some(session) = self.active_refresh.as_mut() else {
                    return;
                };
                if session.gen != gen || session.stage != RefreshStage::Stage1Discovery {
                    return;
                }
                session.pending_calls = session.pending_calls.saturating_sub(1);
                let raw_vpn_state = result.ok().and_then(|r| decode_prop_u32(&r.msg));
                let vpn_state = VpnConnectionState::from_nm(ac_state, raw_vpn_state);
                let valid_ip4 = ip4_path.filter(|p| p != "/" && is_valid_object_path(p));
                if let (Some(cid), Some(ip4)) = (conn_id, valid_ip4) {
                    session.pending_calls += 1;
                    dispatch_nm_call(
                        cid,
                        dispatcher,
                        msg_get_all_props(&ip4, NM_IP4CONFIG_IFACE),
                        move |res| NetworkAction::RefreshActiveVpnIp4 {
                            gen,
                            conn_path: conn_path.clone(),
                            active_path: active_path.clone(),
                            vpn_state,
                            result: res,
                        },
                    );
                } else {
                    insert_active_vpn(
                        &mut session.active_vpns,
                        conn_path,
                        active_path,
                        vpn_state,
                        None,
                    );
                }
                self.maybe_advance_refresh(state, conn_id, dispatcher);
            }
            NetworkAction::RefreshActiveVpnIp4 {
                gen,
                conn_path,
                active_path,
                vpn_state,
                result,
            } => {
                let Some(session) = self.active_refresh.as_mut() else {
                    return;
                };
                if session.gen != gen || session.stage != RefreshStage::Stage1Discovery {
                    return;
                }
                session.pending_calls = session.pending_calls.saturating_sub(1);
                let ipv4 = result.ok().and_then(|r| decode_ip4_config(&r.msg).ipv4);
                insert_active_vpn(
                    &mut session.active_vpns,
                    conn_path,
                    active_path,
                    vpn_state,
                    ipv4,
                );
                self.maybe_advance_refresh(state, conn_id, dispatcher);
            }
            NetworkAction::RefreshWiredIp4 { gen, result } => {
                let Some(session) = self.active_refresh.as_mut() else {
                    return;
                };
                if session.gen != gen || session.stage != RefreshStage::Stage2WifiAndWired {
                    return;
                }
                session.pending_calls = session.pending_calls.saturating_sub(1);
                session.wired_ipv4 = result.ok().and_then(|r| decode_ip4_config(&r.msg).ipv4);
                self.maybe_advance_refresh(state, conn_id, dispatcher);
            }
            NetworkAction::RefreshWifiActiveAp { gen, result } => {
                let Some(session) = self.active_refresh.as_mut() else {
                    return;
                };
                if session.gen != gen || session.stage != RefreshStage::Stage2WifiAndWired {
                    return;
                }
                session.pending_calls = session.pending_calls.saturating_sub(1);
                session.active_ap_path = result
                    .ok()
                    .and_then(|r| decode_prop_str(&r.msg))
                    .filter(|p| !p.is_empty() && p != "/");
                self.maybe_advance_refresh(state, conn_id, dispatcher);
            }
            NetworkAction::RefreshWifiDevState { gen, result } => {
                let Some(session) = self.active_refresh.as_mut() else {
                    return;
                };
                if session.gen != gen || session.stage != RefreshStage::Stage2WifiAndWired {
                    return;
                }
                session.pending_calls = session.pending_calls.saturating_sub(1);
                session.wifi_dev_state = result
                    .ok()
                    .and_then(|r| decode_prop_u32(&r.msg))
                    .unwrap_or(session.wifi_dev_state_discovered);
                self.maybe_advance_refresh(state, conn_id, dispatcher);
            }
            NetworkAction::RefreshWifiActiveConn { gen, result } => {
                let Some(session) = self.active_refresh.as_mut() else {
                    return;
                };
                if session.gen != gen || session.stage != RefreshStage::Stage2WifiAndWired {
                    return;
                }
                session.pending_calls = session.pending_calls.saturating_sub(1);
                if let Some(ac_path) = result
                    .ok()
                    .and_then(|r| decode_prop_str(&r.msg))
                    .filter(|p| p != "/" && is_valid_object_path(p))
                {
                    if let Some(cid) = conn_id {
                        session.pending_calls += 1;
                        dispatch_nm_call(
                            cid,
                            dispatcher,
                            msg_get_prop(&ac_path, NM_ACTIVE_CONN_IFACE, "Id"),
                            move |res| NetworkAction::RefreshWifiConnectingId { gen, result: res },
                        );
                    }
                }
                self.maybe_advance_refresh(state, conn_id, dispatcher);
            }
            NetworkAction::RefreshWifiConnectingId { gen, result } => {
                let Some(session) = self.active_refresh.as_mut() else {
                    return;
                };
                if session.gen != gen || session.stage != RefreshStage::Stage2WifiAndWired {
                    return;
                }
                session.pending_calls = session.pending_calls.saturating_sub(1);
                session.nm_connecting_ssid = result
                    .ok()
                    .and_then(|r| decode_prop_str(&r.msg))
                    .filter(|s| !s.is_empty());
                self.maybe_advance_refresh(state, conn_id, dispatcher);
            }
            NetworkAction::RefreshWifiAps { gen, result } => {
                let Some(session) = self.active_refresh.as_mut() else {
                    return;
                };
                if session.gen != gen || session.stage != RefreshStage::Stage2WifiAndWired {
                    return;
                }
                session.pending_calls = session.pending_calls.saturating_sub(1);
                match result {
                    Ok(reply) => {
                        let ap_paths: Vec<String> = decode_object_path_array(&reply.msg)
                            .into_iter()
                            .filter(|p| p != "/" && is_valid_object_path(p))
                            .collect();
                        session.ap_paths = ap_paths.clone();
                        if let Some(cid) = conn_id {
                            for ap_path in ap_paths {
                                session.pending_calls += 1;
                                dispatch_nm_call(
                                    cid,
                                    dispatcher,
                                    msg_get_all_props(&ap_path, NM_AP_IFACE),
                                    move |res| NetworkAction::RefreshWifiApProps {
                                        gen,
                                        path: ap_path.clone(),
                                        result: res,
                                    },
                                );
                            }
                        }
                    }
                    Err(err) => {
                        log::debug!("networkmanager GetAllAccessPoints failed: {err}");
                    }
                }
                self.maybe_advance_refresh(state, conn_id, dispatcher);
            }
            NetworkAction::RefreshWifiApProps { gen, path, result } => {
                let Some(session) = self.active_refresh.as_mut() else {
                    return;
                };
                if session.gen != gen || session.stage != RefreshStage::Stage2WifiAndWired {
                    return;
                }
                session.pending_calls = session.pending_calls.saturating_sub(1);
                if let Ok(reply) = result {
                    if let Some(ap) = decode_ap_props(&reply.msg) {
                        session.ap_props.insert(path, ap);
                    }
                }
                self.maybe_advance_refresh(state, conn_id, dispatcher);
            }
            NetworkAction::RefreshWifiIp4 { gen, result } => {
                let Some(session) = self.active_refresh.as_mut() else {
                    return;
                };
                if session.gen != gen || session.stage != RefreshStage::Stage3WifiIp4 {
                    return;
                }
                session.pending_calls = session.pending_calls.saturating_sub(1);
                let ip4 = result.ok().map(|r| decode_ip4_config(&r.msg)).unwrap_or(
                    super::network_wire::ParsedIp4Config {
                        ipv4: None,
                        gateway: None,
                        dns: Vec::new(),
                    },
                );
                let mut next = session.wifi_state_partial.take().unwrap_or_default();
                next.active_details = Some(ActiveNetworkDetails {
                    ipv4: ip4.ipv4,
                    gateway: ip4.gateway,
                    dns: ip4.dns,
                    mac: session.wifi_hw_address.clone(),
                });
                let wifi_dev_state = session.wifi_dev_state;
                let nm_connecting_ssid = session.nm_connecting_ssid.clone();
                self.finalize_refresh(
                    state,
                    conn_id,
                    dispatcher,
                    next,
                    wifi_dev_state,
                    nm_connecting_ssid,
                );
            }
        }
    }

    fn maybe_advance_refresh(
        &mut self,
        state: &SessionState,
        conn_id: Option<DbusConnectionId<SessionState>>,
        dispatcher: &mut Dispatcher<SessionState>,
    ) {
        let Some(session) = self.active_refresh.as_ref() else {
            return;
        };
        if session.pending_calls > 0 {
            return;
        }
        match session.stage {
            RefreshStage::Stage1Discovery => self.enter_stage2(state, conn_id, dispatcher),
            RefreshStage::Stage2WifiAndWired => {
                self.finish_stage2_or_enter_stage3(state, conn_id, dispatcher);
            }
            RefreshStage::Stage3WifiIp4 => {}
        }
    }

    fn enter_stage2(
        &mut self,
        state: &SessionState,
        conn_id: Option<DbusConnectionId<SessionState>>,
        dispatcher: &mut Dispatcher<SessionState>,
    ) {
        let Some(session) = self.active_refresh.as_mut() else {
            return;
        };
        let gen = session.gen;
        let mut wifi_device_path: Option<String> = None;
        let mut wifi_device_managed = false;
        let mut wifi_dev_state_discovered: u32 = 0;
        let mut wifi_hw_address: Option<String> = None;
        let mut wifi_ip4_path: Option<String> = None;
        let mut wired_candidates: Vec<WiredCandidate> = Vec::new();

        for path in &session.device_paths {
            let Some(props) = session.device_props.get(path) else {
                continue;
            };
            if props.device_type == Some(NM_DEVICE_TYPE_WIFI) {
                let is_managed = props.state != NM_DEVICE_STATE_UNMANAGED;
                if wifi_device_path.is_none() || (!wifi_device_managed && is_managed) {
                    wifi_hw_address = props.hw_address.clone();
                    wifi_ip4_path = props.ip4_config.clone();
                    wifi_device_path = Some(path.clone());
                    wifi_device_managed = is_managed;
                    wifi_dev_state_discovered = props.state;
                }
            } else if props.device_type == Some(NM_DEVICE_TYPE_ETHERNET) {
                wired_candidates.push(WiredCandidate {
                    device_path: path.clone(),
                    state: WiredDeviceState::from_nm_device_state(props.state),
                    device_name: props.interface.clone(),
                    mac: props.hw_address.clone(),
                    ip4_path: props.ip4_config.clone(),
                });
            }
        }

        let best_wired = wired_candidates.into_iter().max_by_key(|c| {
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
        });

        session.stage = RefreshStage::Stage2WifiAndWired;
        session.pending_calls = 0;
        session.wifi_device_path = wifi_device_path.clone();
        session.wifi_dev_state_discovered = wifi_dev_state_discovered;
        session.wifi_dev_state = wifi_dev_state_discovered;
        session.wifi_hw_address = wifi_hw_address;
        session.wifi_ip4_path = wifi_ip4_path;

        if let Some(best) = best_wired {
            let connected = best.state == WiredDeviceState::Connected;
            let wired_ip4_path = if connected {
                best.ip4_path
                    .filter(|p| p != "/" && is_valid_object_path(p))
            } else {
                None
            };
            session.wired_base = Some(WiredState {
                available: true,
                connected,
                state: best.state,
                device_path: Some(best.device_path),
                device_name: best.device_name,
                ipv4: None,
                mac: best.mac,
            });
            if let (Some(cid), Some(ip4_path)) = (conn_id, wired_ip4_path) {
                session.pending_calls += 1;
                dispatch_nm_call(
                    cid,
                    dispatcher,
                    msg_get_all_props(&ip4_path, NM_IP4CONFIG_IFACE),
                    move |res| NetworkAction::RefreshWiredIp4 { gen, result: res },
                );
            }
        } else {
            session.wired_base = Some(WiredState::default());
        }

        if session.enabled {
            if let (Some(cid), Some(dev_path)) = (conn_id, wifi_device_path.as_deref()) {
                session.pending_calls += 4;
                dispatch_nm_call(
                    cid,
                    dispatcher,
                    msg_get_prop(dev_path, NM_WIRELESS_IFACE, "ActiveAccessPoint"),
                    move |res| NetworkAction::RefreshWifiActiveAp { gen, result: res },
                );
                dispatch_nm_call(
                    cid,
                    dispatcher,
                    msg_get_prop(dev_path, NM_DEVICE_IFACE, "State"),
                    move |res| NetworkAction::RefreshWifiDevState { gen, result: res },
                );
                dispatch_nm_call(
                    cid,
                    dispatcher,
                    msg_get_prop(dev_path, NM_DEVICE_IFACE, "ActiveConnection"),
                    move |res| NetworkAction::RefreshWifiActiveConn { gen, result: res },
                );
                dispatch_nm_call(
                    cid,
                    dispatcher,
                    msg_get_all_access_points(dev_path),
                    move |res| NetworkAction::RefreshWifiAps { gen, result: res },
                );
            }
        }

        if session.pending_calls == 0 {
            self.finish_stage2_or_enter_stage3(state, conn_id, dispatcher);
        }
    }

    fn finish_stage2_or_enter_stage3(
        &mut self,
        state: &SessionState,
        conn_id: Option<DbusConnectionId<SessionState>>,
        dispatcher: &mut Dispatcher<SessionState>,
    ) {
        let Some(session) = self.active_refresh.as_mut() else {
            return;
        };
        let gen = session.gen;
        let mut wired = session.wired_base.take().unwrap_or_default();
        wired.ipv4 = session.wired_ipv4.take();

        let mut saved_ssids = std::mem::take(&mut session.saved_wifi_ssids);
        saved_ssids.sort();
        saved_ssids.dedup();

        let mut vpns: Vec<VpnConnection> = session
            .saved_vpns
            .drain(..)
            .map(|saved| {
                let active_entry = session.active_vpns.remove(&saved.path);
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
                    connection_path: saved.path,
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

        let Some(dev_path) = session.wifi_device_path.clone() else {
            let next = WifiState {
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
            };
            self.finalize_refresh(state, conn_id, dispatcher, next, 0, None);
            return;
        };

        if !session.enabled {
            let discovered = session.wifi_dev_state_discovered;
            let next = WifiState {
                nm_available: true,
                available: true,
                enabled: false,
                hardware_blocked: session.hardware_blocked,
                device_path: Some(dev_path),
                device_state: discovered,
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
            };
            self.finalize_refresh(state, conn_id, dispatcher, next, discovered, None);
            return;
        }

        let mut raw_aps = Vec::with_capacity(session.ap_paths.len());
        let mut active_ssid: Option<String> = None;
        for ap_path in &session.ap_paths {
            let Some(ap) = session.ap_props.get(ap_path) else {
                continue;
            };
            let security = classify_ap_security(ap.flags, ap.wpa_flags, ap.rsn_flags);
            let secured = security != WifiSecurity::Open;
            let active = session.wifi_dev_state == NM_DEVICE_STATE_ACTIVATED
                && session.active_ap_path.as_deref() == Some(ap_path.as_str());
            if active && active_ssid.is_none() {
                active_ssid = Some(ap.ssid.clone());
            }
            let saved = saved_ssids.binary_search(&ap.ssid).is_ok();
            raw_aps.push(WifiAccessPoint {
                ssid: ap.ssid.clone(),
                strength: ap.strength,
                secured,
                active,
                saved,
                ap_path: ap_path.clone(),
                security,
            });
        }

        let mut next = WifiState {
            nm_available: true,
            available: true,
            enabled: true,
            hardware_blocked: session.hardware_blocked,
            device_path: Some(dev_path),
            device_state: session.wifi_dev_state,
            active_ssid: active_ssid.clone(),
            saved_ssids,
            access_points: dedup_and_sort_aps(raw_aps),
            scanning: false,
            connecting_ssid: None,
            connecting_stage: WifiConnectionStage::from_nm_device_state(session.wifi_dev_state),
            last_error: None,
            active_details: None,
            wired,
            vpns,
            busy_vpn: None,
            vpn_last_error: None,
        };

        let valid_ip4 = session
            .wifi_ip4_path
            .clone()
            .filter(|p| p != "/" && is_valid_object_path(p));
        if active_ssid.is_some() {
            if let (Some(cid), Some(ip4_path)) = (conn_id, valid_ip4) {
                session.wifi_state_partial = Some(next);
                session.stage = RefreshStage::Stage3WifiIp4;
                session.pending_calls = 1;
                dispatch_nm_call(
                    cid,
                    dispatcher,
                    msg_get_all_props(&ip4_path, NM_IP4CONFIG_IFACE),
                    move |res| NetworkAction::RefreshWifiIp4 { gen, result: res },
                );
                return;
            }
            next.active_details = Some(ActiveNetworkDetails {
                ipv4: None,
                gateway: None,
                dns: Vec::new(),
                mac: session.wifi_hw_address.clone(),
            });
        }

        let wifi_dev_state = session.wifi_dev_state;
        let nm_connecting_ssid = session.nm_connecting_ssid.clone();
        self.finalize_refresh(state, conn_id, dispatcher, next, wifi_dev_state, nm_connecting_ssid);
    }

    fn finalize_refresh(
        &mut self,
        state: &SessionState,
        conn_id: Option<DbusConnectionId<SessionState>>,
        dispatcher: &mut Dispatcher<SessionState>,
        next: WifiState,
        wifi_dev_state: u32,
        nm_connecting_ssid: Option<String>,
    ) {
        let Some(finished) = self.active_refresh.take() else {
            return;
        };
        let broken_profile = apply_wifi_fetch_result_v2(
            &state.snapshot,
            state.wakeup_write_fd.as_deref(),
            Some(&mut self.tracker),
            next,
            wifi_dev_state,
            nm_connecting_ssid,
            finished.clear_scanning,
            finished.cmd_error,
            finished.vpn_cmd_error,
        );
        if let (Some(cid), Some(path)) = (conn_id, broken_profile) {
            dispatch_nm_call(cid, dispatcher, msg_delete_connection(&path), move |res| {
                NetworkAction::DeleteBrokenProfileReply { path: path.clone(), result: res }
            });
        }
        self.sync_device_match_rules(conn_id, state, dispatcher);
        if let Some(pending) = self.pending_refresh.take() {
            self.schedule_refresh(
                state,
                conn_id,
                dispatcher,
                pending.clear_scanning,
                pending.query_online,
                pending.cmd_error,
                pending.vpn_cmd_error,
            );
        }
    }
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

    fn nm_test_state() -> SessionState {
        SessionState {
            snapshot: Arc::new(Mutex::new(DbusSnapshot::default())),
            wakeup_write_fd: None,
        }
    }

    fn take_nm_calls(dispatcher: &mut Dispatcher<SessionState>) -> Vec<(Message, Duration)> {
        use super::super::session_worker::SYSTEM_CONN_ID;
        dispatcher
            .test_take_actions_for::<DbusAction, _>(SYSTEM_CONN_ID)
            .into_iter()
            .map(|action| match action {
                DbusAction::Call { msg, timeout, .. } => (msg, timeout),
                other => panic!("unexpected DbusAction: {:?}", std::mem::discriminant(&other)),
            })
            .collect()
    }

    fn ok_reply(msg: Message) -> CallResult {
        Ok(tema_dbus::ReceivedMessage { msg, fds: Vec::new() })
    }

    fn wire_dict(entries: Vec<(&str, tema_dbus::wire::Value)>) -> tema_dbus::wire::Value {
        tema_dbus::wire::Value::dict_sv(
            entries
                .into_iter()
                .map(|(k, v)| (k.to_string(), v))
                .collect(),
        )
    }

    fn wire_settings(
        sections: Vec<(&str, Vec<(&str, tema_dbus::wire::Value)>)>,
    ) -> tema_dbus::wire::Value {
        use tema_dbus::wire::Value;
        Value::Array {
            elem_sig: "{sa{sv}}".to_string(),
            items: sections
                .into_iter()
                .map(|(sec, entries)| {
                    Value::DictEntry(
                        Box::new(Value::String(sec.to_string())),
                        Box::new(wire_dict(entries)),
                    )
                })
                .collect(),
        }
    }

    fn wire_obj_array(paths: &[&str]) -> tema_dbus::wire::Value {
        use tema_dbus::wire::Value;
        Value::Array {
            elem_sig: "o".to_string(),
            items: paths
                .iter()
                .map(|p| Value::ObjectPath((*p).to_string()))
                .collect(),
        }
    }

    fn wire_bytes(bytes: &[u8]) -> tema_dbus::wire::Value {
        use tema_dbus::wire::Value;
        Value::Array {
            elem_sig: "y".to_string(),
            items: bytes.iter().copied().map(Value::Byte).collect(),
        }
    }

    fn wire_ip4_msg(addr: &str, prefix: u32, gw: Option<&str>, dns: &[&str]) -> Message {
        use tema_dbus::wire::Value;
        let mut entries = vec![(
            "AddressData",
            Value::Array {
                elem_sig: "a{sv}".to_string(),
                items: vec![wire_dict(vec![
                    ("address", Value::String(addr.to_string())),
                    ("prefix", Value::Uint32(prefix)),
                ])],
            },
        )];
        if let Some(g) = gw {
            entries.push(("Gateway", Value::String(g.to_string())));
        }
        if !dns.is_empty() {
            entries.push((
                "NameserverData",
                Value::Array {
                    elem_sig: "a{sv}".to_string(),
                    items: dns
                        .iter()
                        .map(|d| wire_dict(vec![("address", Value::String((*d).to_string()))]))
                        .collect(),
                },
            ));
        }
        Message::method_return(1, None).arg(wire_dict(entries))
    }

    #[test]
    fn network_manager_refresh_fanout_builds_wifi_wired_and_vpn_state_and_subscribes_device_matches(
    ) {
        use {super::super::session_worker::SYSTEM_CONN_ID, tema_dbus::wire::Value};

        let state = nm_test_state();
        let mut mgr = NetworkManager::default();
        let mut dispatcher = Dispatcher::default();

        mgr.setup(&state, Some(SYSTEM_CONN_ID), &mut dispatcher);
        let calls = take_nm_calls(&mut dispatcher);
        assert_eq!(calls.len(), 9);
        assert_eq!(calls[0].0.member(), Some("AddMatch"));
        assert_eq!(calls[1].0.member(), Some("AddMatch"));
        assert_eq!(calls[2].0.member(), Some("AddMatch"));
        assert_eq!(calls[3].0.member(), Some("Get")); // WirelessEnabled
        assert_eq!(calls[4].0.member(), Some("Get")); // WirelessHardwareEnabled
        assert_eq!(calls[5].0.member(), Some("GetDevices"));
        assert_eq!(calls[6].0.member(), Some("ListConnections"));
        assert_eq!(calls[7].0.member(), Some("Get")); // ActiveConnections
        assert_eq!(calls[8].0.member(), Some("Get")); // State (online)

        let gen = mgr.active_refresh.as_ref().unwrap().gen;
        let online_gen = mgr.online_gen;

        // Drive initial online check.
        mgr.handle_action(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            NetworkAction::OnlineStateReply {
                gen: online_gen,
                is_initial: true,
                result: ok_reply(
                    Message::method_return(1, None)
                        .arg(Value::Variant(Box::new(Value::Uint32(70)))),
                ),
            },
        );
        let conn_calls = take_nm_calls(&mut dispatcher);
        assert_eq!(conn_calls.len(), 1);
        assert_eq!(conn_calls[0].0.member(), Some("Get"));
        mgr.handle_action(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            NetworkAction::OnlineConnectivityReply {
                gen: online_gen,
                is_initial: true,
                result: ok_reply(
                    Message::method_return(2, None).arg(Value::Variant(Box::new(Value::Uint32(4)))),
                ),
            },
        );
        {
            let snap = state.snapshot.lock().unwrap();
            assert!(snap.network_online);
            assert_eq!(snap.network_reconnect_seq, 0);
        }

        // Stage 1 replies.
        mgr.handle_action(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            NetworkAction::RefreshWirelessEnabled {
                gen,
                result: ok_reply(
                    Message::method_return(3, None)
                        .arg(Value::Variant(Box::new(Value::Boolean(true)))),
                ),
            },
        );
        mgr.handle_action(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            NetworkAction::RefreshWirelessHwEnabled {
                gen,
                result: ok_reply(
                    Message::method_return(4, None)
                        .arg(Value::Variant(Box::new(Value::Boolean(true)))),
                ),
            },
        );

        let wifi_unmanaged = "/org/freedesktop/NetworkManager/Devices/1";
        let wifi_managed = "/org/freedesktop/NetworkManager/Devices/2";
        let eth_dev = "/org/freedesktop/NetworkManager/Devices/3";
        mgr.handle_action(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            NetworkAction::RefreshDevices {
                gen,
                result: ok_reply(Message::method_return(5, None).arg(wire_obj_array(&[
                    wifi_unmanaged,
                    wifi_managed,
                    eth_dev,
                ]))),
            },
        );
        let dev_calls = take_nm_calls(&mut dispatcher);
        assert_eq!(dev_calls.len(), 3);
        assert!(dev_calls.iter().all(|(m, _)| m.member() == Some("GetAll")));

        // Deliver device props out of order; managed wifi_managed must beat wifi_unmanaged.
        mgr.handle_action(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            NetworkAction::RefreshDeviceProps {
                gen,
                path: eth_dev.to_string(),
                result: ok_reply(Message::method_return(6, None).arg(wire_dict(vec![
                    ("DeviceType", Value::Uint32(NM_DEVICE_TYPE_ETHERNET)),
                    ("State", Value::Uint32(NM_DEVICE_STATE_ACTIVATED)),
                    ("Interface", Value::String("eth0".to_string())),
                    ("HwAddress", Value::String("11:22:33:44:55:66".to_string())),
                    (
                        "Ip4Config",
                        Value::ObjectPath(
                            "/org/freedesktop/NetworkManager/IP4Config/3".to_string(),
                        ),
                    ),
                ]))),
            },
        );
        mgr.handle_action(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            NetworkAction::RefreshDeviceProps {
                gen,
                path: wifi_managed.to_string(),
                result: ok_reply(Message::method_return(7, None).arg(wire_dict(vec![
                    ("DeviceType", Value::Uint32(NM_DEVICE_TYPE_WIFI)),
                    ("State", Value::Uint32(NM_DEVICE_STATE_ACTIVATED)),
                    ("HwAddress", Value::String("aa:bb:cc:dd:ee:ff".to_string())),
                    (
                        "Ip4Config",
                        Value::ObjectPath(
                            "/org/freedesktop/NetworkManager/IP4Config/2".to_string(),
                        ),
                    ),
                ]))),
            },
        );
        mgr.handle_action(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            NetworkAction::RefreshDeviceProps {
                gen,
                path: wifi_unmanaged.to_string(),
                result: ok_reply(Message::method_return(8, None).arg(wire_dict(vec![
                    ("DeviceType", Value::Uint32(NM_DEVICE_TYPE_WIFI)),
                    ("State", Value::Uint32(NM_DEVICE_STATE_UNMANAGED)),
                ]))),
            },
        );

        let c_wifi = "/org/freedesktop/NetworkManager/Settings/1";
        let c_vpn = "/org/freedesktop/NetworkManager/Settings/2";
        let c_wg = "/org/freedesktop/NetworkManager/Settings/3";
        mgr.handle_action(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            NetworkAction::RefreshSavedList {
                gen,
                result: ok_reply(
                    Message::method_return(9, None).arg(wire_obj_array(&[c_wifi, c_vpn, c_wg])),
                ),
            },
        );
        let settings_calls = take_nm_calls(&mut dispatcher);
        assert_eq!(settings_calls.len(), 3);
        assert!(settings_calls
            .iter()
            .all(|(m, _)| m.member() == Some("GetSettings")));

        mgr.handle_action(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            NetworkAction::RefreshSavedSettings {
                gen,
                path: c_wifi.to_string(),
                result: ok_reply(Message::method_return(10, None).arg(wire_settings(vec![
                    (
                        "connection",
                        vec![
                            ("id", Value::String("HomeNet".into())),
                            ("type", Value::String("802-11-wireless".into())),
                        ],
                    ),
                    ("802-11-wireless", vec![("ssid", wire_bytes(b"HomeNet"))]),
                ]))),
            },
        );
        mgr.handle_action(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            NetworkAction::RefreshSavedSettings {
                gen,
                path: c_vpn.to_string(),
                result: ok_reply(Message::method_return(11, None).arg(wire_settings(vec![
                    (
                        "connection",
                        vec![
                            ("id", Value::String("WorkVPN".into())),
                            ("uuid", Value::String("uuid-vpn".into())),
                            ("type", Value::String("vpn".into())),
                        ],
                    ),
                    (
                        "vpn",
                        vec![(
                            "service-type",
                            Value::String("org.freedesktop.NetworkManager.openvpn".into()),
                        )],
                    ),
                ]))),
            },
        );
        mgr.handle_action(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            NetworkAction::RefreshSavedSettings {
                gen,
                path: c_wg.to_string(),
                result: ok_reply(Message::method_return(12, None).arg(wire_settings(vec![(
                    "connection",
                    vec![
                        ("id", Value::String("LabWG".into())),
                        ("uuid", Value::String("uuid-wg".into())),
                        ("type", Value::String("wireguard".into())),
                    ],
                )]))),
            },
        );

        let ac_vpn = "/org/freedesktop/NetworkManager/ActiveConnection/1";
        let ac_wg = "/org/freedesktop/NetworkManager/ActiveConnection/2";
        mgr.handle_action(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            NetworkAction::RefreshActiveConns {
                gen,
                result: ok_reply(
                    Message::method_return(13, None)
                        .arg(Value::Variant(Box::new(wire_obj_array(&[ac_vpn, ac_wg])))),
                ),
            },
        );
        let ac_calls = take_nm_calls(&mut dispatcher);
        assert_eq!(ac_calls.len(), 2);

        mgr.handle_action(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            NetworkAction::RefreshActiveConnProps {
                gen,
                path: ac_vpn.to_string(),
                result: ok_reply(Message::method_return(14, None).arg(wire_dict(vec![
                    ("Vpn", Value::Boolean(true)),
                    ("Connection", Value::ObjectPath(c_vpn.to_string())),
                    ("State", Value::Uint32(2)),
                    (
                        "Ip4Config",
                        Value::ObjectPath(
                            "/org/freedesktop/NetworkManager/IP4Config/10".to_string(),
                        ),
                    ),
                ]))),
            },
        );
        mgr.handle_action(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            NetworkAction::RefreshActiveConnProps {
                gen,
                path: ac_wg.to_string(),
                result: ok_reply(Message::method_return(15, None).arg(wire_dict(vec![
                    ("Vpn", Value::Boolean(false)),
                    ("Type", Value::String("wireguard".to_string())),
                    ("Connection", Value::ObjectPath(c_wg.to_string())),
                    ("State", Value::Uint32(2)),
                    (
                        "Ip4Config",
                        Value::ObjectPath(
                            "/org/freedesktop/NetworkManager/IP4Config/11".to_string(),
                        ),
                    ),
                ]))),
            },
        );
        let vpn_followup = take_nm_calls(&mut dispatcher);
        assert_eq!(vpn_followup.len(), 2);
        assert_eq!(vpn_followup[0].0.member(), Some("Get")); // VpnState
        assert_eq!(vpn_followup[1].0.member(), Some("GetAll")); // wg IP4Config

        mgr.handle_action(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            NetworkAction::RefreshActiveVpnState {
                gen,
                conn_path: c_vpn.to_string(),
                active_path: ac_vpn.to_string(),
                ac_state: 2,
                ip4_path: Some("/org/freedesktop/NetworkManager/IP4Config/10".to_string()),
                result: ok_reply(
                    Message::method_return(16, None)
                        .arg(Value::Variant(Box::new(Value::Uint32(5)))),
                ),
            },
        );
        assert_eq!(take_nm_calls(&mut dispatcher).len(), 1);

        mgr.handle_action(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            NetworkAction::RefreshActiveVpnIp4 {
                gen,
                conn_path: c_wg.to_string(),
                active_path: ac_wg.to_string(),
                vpn_state: VpnConnectionState::Activated,
                result: ok_reply(wire_ip4_msg("10.9.0.2", 24, None, &[])),
            },
        );
        assert!(take_nm_calls(&mut dispatcher).is_empty());

        // Final Stage 1 reply triggers Stage 2.
        mgr.handle_action(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            NetworkAction::RefreshActiveVpnIp4 {
                gen,
                conn_path: c_vpn.to_string(),
                active_path: ac_vpn.to_string(),
                vpn_state: VpnConnectionState::Activated,
                result: ok_reply(wire_ip4_msg("10.8.0.2", 24, None, &[])),
            },
        );

        let stage2_calls = take_nm_calls(&mut dispatcher);
        assert_eq!(stage2_calls.len(), 5);
        assert_eq!(stage2_calls[0].0.path(), Some("/org/freedesktop/NetworkManager/IP4Config/3"));
        assert_eq!(stage2_calls[1].0.path(), Some(wifi_managed));
        assert_eq!(stage2_calls[4].0.member(), Some("GetAllAccessPoints"));

        let ap1 = "/org/freedesktop/NetworkManager/AccessPoint/1";
        let ap2 = "/org/freedesktop/NetworkManager/AccessPoint/2";
        mgr.handle_action(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            NetworkAction::RefreshWiredIp4 {
                gen,
                result: ok_reply(wire_ip4_msg("192.168.10.50", 24, None, &[])),
            },
        );
        mgr.handle_action(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            NetworkAction::RefreshWifiActiveAp {
                gen,
                result: ok_reply(
                    Message::method_return(17, None)
                        .arg(Value::Variant(Box::new(Value::ObjectPath(ap1.to_string())))),
                ),
            },
        );
        mgr.handle_action(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            NetworkAction::RefreshWifiDevState {
                gen,
                result: ok_reply(
                    Message::method_return(18, None)
                        .arg(Value::Variant(Box::new(Value::Uint32(NM_DEVICE_STATE_ACTIVATED)))),
                ),
            },
        );
        mgr.handle_action(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            NetworkAction::RefreshWifiActiveConn {
                gen,
                result: ok_reply(Message::method_return(19, None).arg(Value::Variant(Box::new(
                    Value::ObjectPath(
                        "/org/freedesktop/NetworkManager/ActiveConnection/9".to_string(),
                    ),
                )))),
            },
        );
        let ac_id_calls = take_nm_calls(&mut dispatcher);
        assert_eq!(ac_id_calls.len(), 1);
        mgr.handle_action(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            NetworkAction::RefreshWifiConnectingId {
                gen,
                result: ok_reply(
                    Message::method_return(20, None)
                        .arg(Value::Variant(Box::new(Value::String("HomeNet".to_string())))),
                ),
            },
        );

        mgr.handle_action(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            NetworkAction::RefreshWifiAps {
                gen,
                result: ok_reply(Message::method_return(21, None).arg(wire_obj_array(&[ap1, ap2]))),
            },
        );
        assert_eq!(take_nm_calls(&mut dispatcher).len(), 2);

        mgr.handle_action(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            NetworkAction::RefreshWifiApProps {
                gen,
                path: ap1.to_string(),
                result: ok_reply(Message::method_return(22, None).arg(wire_dict(vec![
                    ("Ssid", wire_bytes(b"HomeNet")),
                    ("Strength", Value::Byte(85)),
                    ("Flags", Value::Uint32(1)),
                    ("WpaFlags", Value::Uint32(0x0100)),
                    ("RsnFlags", Value::Uint32(0x0100)),
                ]))),
            },
        );
        mgr.handle_action(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            NetworkAction::RefreshWifiApProps {
                gen,
                path: ap2.to_string(),
                result: ok_reply(Message::method_return(23, None).arg(wire_dict(vec![
                    ("Ssid", wire_bytes(b"CafeOpen")),
                    ("Strength", Value::Byte(60)),
                    ("Flags", Value::Uint32(0)),
                    ("WpaFlags", Value::Uint32(0)),
                    ("RsnFlags", Value::Uint32(0)),
                ]))),
            },
        );

        // Stage 3: Wi-Fi IP4Config.
        let stage3_calls = take_nm_calls(&mut dispatcher);
        assert_eq!(stage3_calls.len(), 1);
        assert_eq!(stage3_calls[0].0.path(), Some("/org/freedesktop/NetworkManager/IP4Config/2"));
        mgr.handle_action(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            NetworkAction::RefreshWifiIp4 {
                gen,
                result: ok_reply(wire_ip4_msg(
                    "192.168.1.42",
                    24,
                    Some("192.168.1.1"),
                    &["1.1.1.1"],
                )),
            },
        );

        {
            let snap = state.snapshot.lock().unwrap();
            assert!(snap.wifi.nm_available);
            assert!(snap.wifi.available);
            assert!(snap.wifi.enabled);
            assert_eq!(snap.wifi.device_path.as_deref(), Some(wifi_managed));
            assert_eq!(snap.wifi.active_ssid.as_deref(), Some("HomeNet"));
            assert_eq!(snap.wifi.saved_ssids, vec!["HomeNet".to_string()]);
            assert_eq!(snap.wifi.access_points.len(), 2);
            assert!(snap.wifi.access_points[0].active);
            assert!(snap.wifi.access_points[0].saved);
            assert_eq!(
                snap.wifi.active_details,
                Some(ActiveNetworkDetails {
                    ipv4: Some("192.168.1.42/24".to_string()),
                    gateway: Some("192.168.1.1".to_string()),
                    dns: vec!["1.1.1.1".to_string()],
                    mac: Some("aa:bb:cc:dd:ee:ff".to_string()),
                })
            );
            assert!(snap.wifi.wired.connected);
            assert_eq!(snap.wifi.wired.device_path.as_deref(), Some(eth_dev));
            assert_eq!(snap.wifi.wired.ipv4.as_deref(), Some("192.168.10.50/24"));
            assert_eq!(snap.wifi.vpns.len(), 2);
            assert_eq!(snap.wifi.vpns[0].name, "LabWG");
            assert_eq!(snap.wifi.vpns[0].ipv4.as_deref(), Some("10.9.0.2/24"));
            assert_eq!(snap.wifi.vpns[1].name, "WorkVPN");
            assert_eq!(snap.wifi.vpns[1].ipv4.as_deref(), Some("10.8.0.2/24"));
        }

        // Verify per-device AddMatch rules installed.
        let match_calls = take_nm_calls(&mut dispatcher);
        assert_eq!(match_calls.len(), 3);
        assert!(match_calls
            .iter()
            .all(|(m, _)| m.member() == Some("AddMatch")));
        assert_eq!(mgr.subscribed_wifi_device.as_deref(), Some(wifi_managed));
        assert_eq!(mgr.subscribed_wired_device.as_deref(), Some(eth_dev));

        // If GetDevices later fails, old per-device matches are removed and state resets.
        mgr.schedule_refresh(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            false,
            false,
            None,
            None,
        );
        let _ = take_nm_calls(&mut dispatcher);
        let gen2 = mgr.active_refresh.as_ref().unwrap().gen;
        mgr.handle_action(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            NetworkAction::RefreshDevices {
                gen: gen2,
                result: Err(tema_dbus::DbusError::TimedOut),
            },
        );
        let cleanup_calls = take_nm_calls(&mut dispatcher);
        assert_eq!(cleanup_calls.len(), 3);
        assert!(cleanup_calls
            .iter()
            .all(|(m, _)| m.member() == Some("RemoveMatch")));
        assert!(mgr.subscribed_wifi_device.is_none());
        assert!(mgr.subscribed_wired_device.is_none());
        assert!(!state.snapshot.lock().unwrap().wifi.nm_available);
    }

    #[test]
    fn network_manager_single_flight_coalesces_overlapping_refresh_requests() {
        use {super::super::session_worker::SYSTEM_CONN_ID, tema_dbus::wire::Value};

        let state = nm_test_state();
        let mut mgr = NetworkManager::default();
        let mut dispatcher = Dispatcher::default();

        mgr.subscribed_wifi_device = Some("/dev/wifi0".to_string());
        mgr.schedule_refresh(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            false,
            false,
            None,
            None,
        );
        assert_eq!(take_nm_calls(&mut dispatcher).len(), 5);
        let gen1 = mgr.active_refresh.as_ref().unwrap().gen;

        // Overlapping signals while gen1 is in flight must coalesce without dispatching calls.
        let sig_wifi_props = Message::signal("/dev/wifi0", DBUS_PROPS_IFACE, "PropertiesChanged")
            .arg(NM_WIRELESS_IFACE)
            .arg(wire_dict(vec![("Bitrate", Value::Uint32(100))]))
            .arg(Value::string_array(Vec::new()));
        let sig_nm_root = Message::signal(NM_PATH, DBUS_PROPS_IFACE, "PropertiesChanged")
            .arg(NM_IFACE)
            .arg(wire_dict(vec![("State", Value::Uint32(70))]))
            .arg(Value::string_array(Vec::new()));
        let sig_last_scan = Message::signal("/dev/wifi0", DBUS_PROPS_IFACE, "PropertiesChanged")
            .arg(NM_WIRELESS_IFACE)
            .arg(wire_dict(vec![("LastScan", Value::Int64(12345))]))
            .arg(Value::string_array(Vec::new()));

        mgr.handle_signal(&state, SYSTEM_CONN_ID, &mut dispatcher, &sig_wifi_props);
        mgr.handle_signal(&state, SYSTEM_CONN_ID, &mut dispatcher, &sig_nm_root);
        mgr.handle_signal(&state, SYSTEM_CONN_ID, &mut dispatcher, &sig_last_scan);
        assert!(take_nm_calls(&mut dispatcher).is_empty());

        let pending = mgr.pending_refresh.as_ref().unwrap();
        assert!(pending.clear_scanning);
        assert!(pending.query_online);

        // Stale-gen reply is ignored.
        mgr.handle_action(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            NetworkAction::RefreshDevices {
                gen: gen1 + 99,
                result: Err(tema_dbus::DbusError::TimedOut),
            },
        );
        assert!(mgr.active_refresh.is_some());

        // Complete gen1 (no devices).
        mgr.handle_action(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            NetworkAction::RefreshWirelessEnabled {
                gen: gen1,
                result: ok_reply(
                    Message::method_return(1, None)
                        .arg(Value::Variant(Box::new(Value::Boolean(false)))),
                ),
            },
        );
        mgr.handle_action(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            NetworkAction::RefreshWirelessHwEnabled {
                gen: gen1,
                result: ok_reply(
                    Message::method_return(2, None)
                        .arg(Value::Variant(Box::new(Value::Boolean(true)))),
                ),
            },
        );
        mgr.handle_action(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            NetworkAction::RefreshDevices {
                gen: gen1,
                result: ok_reply(Message::method_return(3, None).arg(wire_obj_array(&[]))),
            },
        );
        mgr.handle_action(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            NetworkAction::RefreshSavedList {
                gen: gen1,
                result: ok_reply(Message::method_return(4, None).arg(wire_obj_array(&[]))),
            },
        );
        mgr.handle_action(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            NetworkAction::RefreshActiveConns {
                gen: gen1,
                result: ok_reply(
                    Message::method_return(5, None)
                        .arg(Value::Variant(Box::new(wire_obj_array(&[])))),
                ),
            },
        );

        // Coalesced follow-up refresh starts immediately (5 discovery + 1 State online check + 2 RemoveMatch for /dev/wifi0).
        let followup = take_nm_calls(&mut dispatcher);
        assert_eq!(
            followup
                .iter()
                .filter(|(m, _)| m.member() == Some("RemoveMatch"))
                .count(),
            2
        );
        assert_eq!(
            followup
                .iter()
                .filter(|(m, _)| m.member() != Some("RemoveMatch"))
                .count(),
            6
        );
        assert!(mgr.pending_refresh.is_none());
        let active2 = mgr.active_refresh.as_ref().unwrap();
        assert_eq!(active2.gen, gen1 + 1);
        assert!(active2.clear_scanning);
    }

    #[test]
    fn network_manager_online_transition_increments_reconnect_seq() {
        use {super::super::session_worker::SYSTEM_CONN_ID, tema_dbus::wire::Value};

        let state = nm_test_state();
        let mut mgr = NetworkManager::default();
        let mut dispatcher = Dispatcher::default();

        // Initial check: State=70, Connectivity=4 -> online=true, reconnect_seq stays 0.
        mgr.query_nm_online(SYSTEM_CONN_ID, &mut dispatcher, true);
        let _ = take_nm_calls(&mut dispatcher);
        let g1 = mgr.online_gen;
        mgr.handle_action(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            NetworkAction::OnlineStateReply {
                gen: g1,
                is_initial: true,
                result: ok_reply(
                    Message::method_return(1, None)
                        .arg(Value::Variant(Box::new(Value::Uint32(70)))),
                ),
            },
        );
        assert_eq!(take_nm_calls(&mut dispatcher).len(), 1);
        mgr.handle_action(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            NetworkAction::OnlineConnectivityReply {
                gen: g1,
                is_initial: true,
                result: ok_reply(
                    Message::method_return(2, None).arg(Value::Variant(Box::new(Value::Uint32(4)))),
                ),
            },
        );
        {
            let snap = state.snapshot.lock().unwrap();
            assert!(snap.network_online);
            assert_eq!(snap.network_reconnect_seq, 0);
        }

        // Drop offline: State=20 -> online=false, reconnect_seq stays 0.
        mgr.query_nm_online(SYSTEM_CONN_ID, &mut dispatcher, false);
        let _ = take_nm_calls(&mut dispatcher);
        let g2 = mgr.online_gen;
        mgr.handle_action(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            NetworkAction::OnlineStateReply {
                gen: g2,
                is_initial: false,
                result: ok_reply(
                    Message::method_return(3, None)
                        .arg(Value::Variant(Box::new(Value::Uint32(20)))),
                ),
            },
        );
        assert!(take_nm_calls(&mut dispatcher).is_empty());
        {
            let snap = state.snapshot.lock().unwrap();
            assert!(!snap.network_online);
            assert_eq!(snap.network_reconnect_seq, 0);
        }

        // Reconnect: false -> true increments network_reconnect_seq to 1.
        mgr.query_nm_online(SYSTEM_CONN_ID, &mut dispatcher, false);
        let _ = take_nm_calls(&mut dispatcher);
        let g3 = mgr.online_gen;
        mgr.handle_action(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            NetworkAction::OnlineStateReply {
                gen: g3,
                is_initial: false,
                result: ok_reply(
                    Message::method_return(4, None)
                        .arg(Value::Variant(Box::new(Value::Uint32(70)))),
                ),
            },
        );
        let _ = take_nm_calls(&mut dispatcher);
        mgr.handle_action(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            NetworkAction::OnlineConnectivityReply {
                gen: g3,
                is_initial: false,
                result: ok_reply(
                    Message::method_return(5, None).arg(Value::Variant(Box::new(Value::Uint32(4)))),
                ),
            },
        );
        {
            let snap = state.snapshot.lock().unwrap();
            assert!(snap.network_online);
            assert_eq!(snap.network_reconnect_seq, 1);
        }
    }

    #[test]
    fn network_manager_handle_signal_routes_wifi_state_vpn_and_last_scan_without_sender_filter() {
        use {
            super::super::session_worker::SYSTEM_CONN_ID,
            crate::network::{
                NM_DEVICE_STATE_CONFIG, NM_DEVICE_STATE_IP_CONFIG, NM_DEVICE_STATE_REASON_NONE,
                NM_DEVICE_STATE_REASON_NO_SECRETS,
            },
            tema_dbus::wire::Value,
        };

        let state = nm_test_state();
        {
            let mut snap = state.snapshot.lock().unwrap();
            snap.wifi.connecting_ssid = Some("CorpNet".to_string());
            snap.wifi.connecting_stage = Some(WifiConnectionStage::Connecting);
            snap.wifi.busy_vpn = Some(("/vpn/1".to_string(), VpnBusyOp::Connecting));
        }

        let mut mgr = NetworkManager::default();
        mgr.subscribed_wifi_device = Some("/dev/wifi0".to_string());
        let mut dispatcher = Dispatcher::default();

        // Unique bus name sender `:1.42` (never well-known name) must still be accepted.
        let ip_cfg_sig = Message::signal("/dev/wifi0", NM_DEVICE_IFACE, "StateChanged")
            .with_sender(":1.42")
            .arg(NM_DEVICE_STATE_IP_CONFIG)
            .arg(NM_DEVICE_STATE_CONFIG)
            .arg(NM_DEVICE_STATE_REASON_NONE);
        mgr.handle_signal(&state, SYSTEM_CONN_ID, &mut dispatcher, &ip_cfg_sig);
        assert!(take_nm_calls(&mut dispatcher).is_empty());
        {
            let snap = state.snapshot.lock().unwrap();
            assert_eq!(snap.wifi.device_state, NM_DEVICE_STATE_IP_CONFIG);
            assert_eq!(snap.wifi.connecting_stage, Some(WifiConnectionStage::ObtainingIp));
        }

        // FAILED records failure reason and schedules refresh.
        let fail_sig = Message::signal("/dev/wifi0", NM_DEVICE_IFACE, "StateChanged")
            .with_sender(":1.42")
            .arg(NM_DEVICE_STATE_FAILED)
            .arg(NM_DEVICE_STATE_CONFIG)
            .arg(NM_DEVICE_STATE_REASON_NO_SECRETS);
        mgr.handle_signal(&state, SYSTEM_CONN_ID, &mut dispatcher, &fail_sig);
        assert_eq!(mgr.tracker.last_failure_reason, Some(NM_DEVICE_STATE_REASON_NO_SECRETS));
        assert_eq!(take_nm_calls(&mut dispatcher).len(), 5);
        mgr.active_refresh = None;

        // LastScan PropertiesChanged schedules refresh with clear_scanning = true.
        let last_scan_sig = Message::signal("/dev/wifi0", DBUS_PROPS_IFACE, "PropertiesChanged")
            .with_sender(":1.42")
            .arg(NM_WIRELESS_IFACE)
            .arg(wire_dict(vec![("LastScan", Value::Int64(999))]))
            .arg(Value::string_array(Vec::new()));
        mgr.handle_signal(&state, SYSTEM_CONN_ID, &mut dispatcher, &last_scan_sig);
        assert_eq!(take_nm_calls(&mut dispatcher).len(), 5);
        assert!(mgr.active_refresh.as_ref().unwrap().clear_scanning);
        mgr.active_refresh = None;

        // VpnStateChanged(6, 9) clears busy_vpn, sets vpn_last_error, and schedules refresh.
        let vpn_fail_sig = Message::signal(
            "/org/freedesktop/NetworkManager/ActiveConnection/5",
            NM_VPN_CONN_IFACE,
            "VpnStateChanged",
        )
        .with_sender(":1.99")
        .arg(6u32)
        .arg(9u32);
        mgr.handle_signal(&state, SYSTEM_CONN_ID, &mut dispatcher, &vpn_fail_sig);
        assert_eq!(take_nm_calls(&mut dispatcher).len(), 5);
        {
            let snap = state.snapshot.lock().unwrap();
            assert_eq!(snap.wifi.busy_vpn, None);
            assert_eq!(
                snap.wifi.vpn_last_error.as_deref(),
                Some("VPN credentials required (no secrets)")
            );
        }
        mgr.active_refresh = None;

        // ActiveConnection StateChanged(4, 13) clears busy_vpn and sets vpn_last_error.
        {
            let mut snap = state.snapshot.lock().unwrap();
            snap.wifi.busy_vpn = Some(("/vpn/wg".to_string(), VpnBusyOp::Connecting));
            snap.wifi.vpn_last_error = None;
            snap.wifi.vpns = vec![VpnConnection {
                name: "WorkWG".to_string(),
                connection_path: "/vpn/wg".to_string(),
                active_path: Some(
                    "/org/freedesktop/NetworkManager/ActiveConnection/10".to_string(),
                ),
                ..Default::default()
            }];
        }
        let ac_fail_sig = Message::signal(
            "/org/freedesktop/NetworkManager/ActiveConnection/10",
            NM_ACTIVE_CONN_IFACE,
            "StateChanged",
        )
        .with_sender(":1.99")
        .arg(4u32)
        .arg(13u32);
        mgr.handle_signal(&state, SYSTEM_CONN_ID, &mut dispatcher, &ac_fail_sig);
        assert_eq!(take_nm_calls(&mut dispatcher).len(), 5);
        let snap = state.snapshot.lock().unwrap();
        assert_eq!(snap.wifi.busy_vpn, None);
        assert_eq!(snap.wifi.vpn_last_error.as_deref(), Some("VPN device failed to initialize"));
    }
}
