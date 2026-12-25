use std::{
    collections::HashMap,
    os::fd::OwnedFd,
    sync::{Arc, Mutex},
};

use zbus::{
    fdo::{PropertiesChangedStream, PropertiesProxy},
    names::InterfaceName,
    Connection, ObjectPath, OwnedObjectPath, OwnedVariant, Variant,
};

use {
    super::{extract_bytes, extract_str, update_snapshot, DbusSnapshot},
    crate::network::{
        ap_is_secured, decode_ssid, dedup_and_sort_aps, NetworkCommand, WifiAccessPoint, WifiState,
        NM_AP_IFACE, NM_DEST, NM_DEVICE_IFACE, NM_DEVICE_TYPE_WIFI, NM_IFACE, NM_PATH,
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

async fn list_saved_wifi_connections(conn: &Connection) -> Vec<(OwnedObjectPath, String)> {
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
            return Vec::new();
        }
    };

    let conn_paths: Vec<OwnedObjectPath> = match list_reply.body().deserialize() {
        Ok(paths) => paths,
        Err(err) => {
            log::warn!("networkmanager ListConnections deserialize failed: {err}");
            return Vec::new();
        }
    };

    let mut saved = Vec::new();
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
        let Some(ssid_bytes) = settings
            .get("802-11-wireless")
            .and_then(|wireless| wireless.get("ssid"))
            .and_then(|v| extract_bytes(v))
        else {
            continue;
        };
        if let Some(ssid) = decode_ssid(&ssid_bytes) {
            saved.push((conn_path, ssid));
        }
    }
    saved
}

async fn fetch_wifi_state(conn: &Connection) -> WifiState {
    let nm_props = match PropertiesProxy::builder(conn)
        .destination(NM_DEST)
        .path(NM_PATH)
        .build()
        .await
    {
        Ok(p) => p,
        Err(err) => {
            log::debug!("networkmanager properties proxy unavailable: {err}");
            return WifiState::default();
        }
    };

    let enabled = match nm_props.get(NM_IFACE_NAME, "WirelessEnabled").await {
        Ok(val) => bool::try_from(&*val).unwrap_or(false),
        Err(err) => {
            log::debug!("networkmanager WirelessEnabled unavailable: {err}");
            return WifiState::default();
        }
    };

    let devices_reply = match conn
        .call_method(Some(NM_DEST), NM_PATH, Some(NM_IFACE), "GetDevices", &())
        .await
    {
        Ok(r) => r,
        Err(err) => {
            log::debug!("networkmanager GetDevices failed: {err}");
            return WifiState::default();
        }
    };

    let device_paths: Vec<OwnedObjectPath> = match devices_reply.body().deserialize() {
        Ok(paths) => paths,
        Err(err) => {
            log::debug!("networkmanager GetDevices deserialize failed: {err}");
            return WifiState::default();
        }
    };

    let mut wifi_device_path: Option<OwnedObjectPath> = None;
    for dev_path in device_paths {
        let Ok(dev_props) = PropertiesProxy::builder(conn)
            .destination(NM_DEST)
            .path(dev_path.as_str())
            .build()
            .await
        else {
            continue;
        };
        let Ok(dev_type) = dev_props.get(NM_DEVICE_IFACE_NAME, "DeviceType").await else {
            continue;
        };
        if u32::try_from(&*dev_type).ok() == Some(NM_DEVICE_TYPE_WIFI) {
            wifi_device_path = Some(dev_path);
            break;
        }
    }

    let Some(dev_path) = wifi_device_path else {
        return WifiState::default();
    };

    let mut saved_ssids: Vec<String> = list_saved_wifi_connections(conn)
        .await
        .into_iter()
        .map(|(_, ssid)| ssid)
        .collect();
    saved_ssids.sort();
    saved_ssids.dedup();

    if !enabled {
        return WifiState {
            available: true,
            enabled: false,
            device_path: Some(dev_path.to_string()),
            active_ssid: None,
            saved_ssids,
            access_points: Vec::new(),
            last_error: None,
        };
    }

    let active_ap_path = match PropertiesProxy::builder(conn)
        .destination(NM_DEST)
        .path(dev_path.as_str())
        .build()
        .await
    {
        Ok(wireless_props) => wireless_props
            .get(NM_WIRELESS_IFACE_NAME, "ActiveAccessPoint")
            .await
            .ok()
            .and_then(|v| extract_str(&v))
            .filter(|p| !p.is_empty() && p != "/"),
        Err(_) => None,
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
        raw_aps.push(WifiAccessPoint { ssid, strength, secured, active, saved });
    }

    WifiState {
        available: true,
        enabled: true,
        device_path: Some(dev_path.to_string()),
        active_ssid,
        saved_ssids,
        access_points: dedup_and_sort_aps(raw_aps),
        last_error: None,
    }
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

pub(super) async fn refresh_wifi(
    system_conn: Option<&Connection>,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&OwnedFd>,
) {
    let mut next = match system_conn {
        Some(conn) => fetch_wifi_state(conn).await,
        None => WifiState::default(),
    };
    update_snapshot(snapshot, wakeup_write_fd, |snap| {
        next.last_error = if (next.active_ssid.is_some()
            && next.active_ssid != snap.wifi.active_ssid)
            || !next.enabled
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
                let options: HashMap<&str, Variant<'_>> = HashMap::new();
                if let Err(err) = conn
                    .call_method(
                        Some(NM_DEST),
                        dev_path,
                        Some(NM_WIRELESS_IFACE),
                        "RequestScan",
                        &(&options,),
                    )
                    .await
                {
                    log::debug!("networkmanager RequestScan on {dev_path} failed: {err}");
                }
            }
        }
        NetworkCommand::ConnectSsid(ssid) => {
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
    }

    let mut next = match system_conn {
        Some(conn) => fetch_wifi_state(conn).await,
        None => WifiState::default(),
    };
    next.last_error = cmd_error;
    update_snapshot(snapshot, wakeup_write_fd, |snap| {
        if snap.wifi != next {
            snap.wifi = next;
            true
        } else {
            false
        }
    });
}
