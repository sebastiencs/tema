use std::{
    collections::HashMap,
    os::fd::OwnedFd,
    sync::{Arc, Mutex},
};

use zbus::{
    fdo::PropertiesProxy, names::InterfaceName, Connection, ObjectPath, OwnedObjectPath,
    OwnedVariant, Variant,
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

    if !enabled {
        return WifiState {
            available: true,
            enabled: false,
            device_path: Some(dev_path.to_string()),
            active_ssid: None,
            access_points: Vec::new(),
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
        raw_aps.push(WifiAccessPoint { ssid, strength, secured, active });
    }

    WifiState {
        available: true,
        enabled: true,
        device_path: Some(dev_path.to_string()),
        active_ssid,
        access_points: dedup_and_sort_aps(raw_aps),
    }
}

pub(super) async fn refresh_wifi(
    system_conn: Option<&Connection>,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&OwnedFd>,
) {
    let next = match system_conn {
        Some(conn) => fetch_wifi_state(conn).await,
        None => WifiState::default(),
    };
    update_snapshot(snapshot, wakeup_write_fd, |snap| {
        if snap.wifi != next {
            snap.wifi = next;
            true
        } else {
            false
        }
    });
}

pub(super) async fn handle_network_command(
    system_conn: Option<&Connection>,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&OwnedFd>,
    cmd: NetworkCommand,
) {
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
            let device_path = snapshot
                .lock()
                .map(|s| s.wifi.device_path.clone())
                .unwrap_or_else(|poisoned| poisoned.into_inner().wifi.device_path.clone());
            if let (Some(conn), Some(dev_path_str)) = (system_conn, device_path.as_deref()) {
                match ObjectPath::try_from(dev_path_str) {
                    Ok(dev_path) => {
                        let list_reply = conn
                            .call_method(
                                Some(NM_DEST),
                                NM_SETTINGS_PATH,
                                Some(NM_SETTINGS_IFACE),
                                "ListConnections",
                                &(),
                            )
                            .await;
                        let conn_paths: Vec<OwnedObjectPath> = match list_reply {
                            Ok(r) => r.body().deserialize().unwrap_or_default(),
                            Err(err) => {
                                log::warn!("networkmanager ListConnections failed: {err}");
                                Vec::new()
                            }
                        };

                        let mut matched_conn: Option<OwnedObjectPath> = None;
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
                            let is_match = settings
                                .get("802-11-wireless")
                                .and_then(|wireless| wireless.get("ssid"))
                                .and_then(|v| extract_bytes(v))
                                .is_some_and(|bytes| bytes == ssid.as_bytes());
                            if is_match {
                                matched_conn = Some(conn_path);
                                break;
                            }
                        }

                        if let Some(conn_path) = matched_conn {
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
                            }
                        } else {
                            log::debug!(
                                "no saved NetworkManager connection found for SSID {ssid:?}"
                            );
                        }
                    }
                    Err(err) => {
                        log::warn!("invalid Wi-Fi device path {dev_path_str:?}: {err}");
                    }
                }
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

    refresh_wifi(system_conn, snapshot, wakeup_write_fd).await;
}
