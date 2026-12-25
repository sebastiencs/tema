use std::{
    os::fd::OwnedFd,
    sync::{Arc, Mutex},
};

use zbus::{
    fdo::{ObjectManagerProxy, PropertiesProxy},
    names::InterfaceName,
    Connection, ObjectPath, Variant,
};

use {
    super::{extract_str, update_snapshot, DbusSnapshot},
    crate::bluetooth::{
        sort_bt_devices, BluetoothCommand, BluetoothDevice, BluetoothState, BLUEZ_ADAPTER_IFACE,
        BLUEZ_DEST, BLUEZ_DEVICE_IFACE, BLUEZ_ROOT_PATH,
    },
};

const BLUEZ_ADAPTER_IFACE_NAME: InterfaceName<'static> =
    InterfaceName::from_static_str_unchecked(BLUEZ_ADAPTER_IFACE);

async fn fetch_bluetooth_state(conn: &Connection) -> BluetoothState {
    let obj_mgr = match ObjectManagerProxy::builder(conn)
        .destination(BLUEZ_DEST)
        .path(BLUEZ_ROOT_PATH)
        .build()
        .await
    {
        Ok(proxy) => proxy,
        Err(err) => {
            log::debug!("bluez ObjectManagerProxy unavailable: {err}");
            return BluetoothState::default();
        }
    };

    let objects = match obj_mgr.get_managed_objects().await {
        Ok(objs) => objs,
        Err(err) => {
            log::debug!("bluez GetManagedObjects failed: {err}");
            return BluetoothState::default();
        }
    };

    let mut selected_adapter: Option<(String, bool, bool)> = None;
    let mut devices = Vec::new();

    for (obj_path, ifaces) in &objects {
        let path_str = obj_path.as_str();
        if let Some((_, props)) = ifaces
            .iter()
            .find(|(iface, _)| iface.as_str() == BLUEZ_ADAPTER_IFACE)
        {
            let powered = props
                .get("Powered")
                .and_then(|v| bool::try_from(&**v).ok())
                .unwrap_or(false);
            let discovering = props
                .get("Discovering")
                .and_then(|v| bool::try_from(&**v).ok())
                .unwrap_or(false);
            if selected_adapter
                .as_ref()
                .is_none_or(|(best_path, _, _)| path_str < best_path.as_str())
            {
                selected_adapter = Some((path_str.to_string(), powered, discovering));
            }
        }

        if let Some((_, props)) = ifaces
            .iter()
            .find(|(iface, _)| iface.as_str() == BLUEZ_DEVICE_IFACE)
        {
            let address = props
                .get("Address")
                .and_then(|v| extract_str(v))
                .unwrap_or_default();
            let alias = props
                .get("Alias")
                .and_then(|v| extract_str(v))
                .filter(|s| !s.is_empty());
            let dev_name = props
                .get("Name")
                .and_then(|v| extract_str(v))
                .filter(|s| !s.is_empty());
            let name = alias.or(dev_name).unwrap_or_else(|| address.clone());
            let paired = props
                .get("Paired")
                .and_then(|v| bool::try_from(&**v).ok())
                .unwrap_or(false);
            let connected = props
                .get("Connected")
                .and_then(|v| bool::try_from(&**v).ok())
                .unwrap_or(false);
            devices.push(BluetoothDevice {
                object_path: path_str.to_string(),
                address,
                name,
                paired,
                connected,
            });
        }
    }

    let Some((adapter_path, powered, discovering)) = selected_adapter else {
        return BluetoothState::default();
    };

    sort_bt_devices(&mut devices);

    BluetoothState {
        available: true,
        powered,
        discovering,
        adapter_path: Some(adapter_path),
        devices,
    }
}

pub(super) async fn refresh_bluetooth(
    system_conn: Option<&Connection>,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&OwnedFd>,
) {
    let next = match system_conn {
        Some(conn) => fetch_bluetooth_state(conn).await,
        None => BluetoothState::default(),
    };
    update_snapshot(snapshot, wakeup_write_fd, |snap| {
        if snap.bluetooth != next {
            snap.bluetooth = next;
            true
        } else {
            false
        }
    });
}

pub(super) async fn handle_bluetooth_command(
    system_conn: Option<&Connection>,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&OwnedFd>,
    cmd: BluetoothCommand,
) {
    match cmd {
        BluetoothCommand::Refresh => {}
        BluetoothCommand::SetPowered(powered) => {
            let adapter_path = snapshot
                .lock()
                .map(|s| s.bluetooth.adapter_path.clone())
                .unwrap_or_else(|poisoned| poisoned.into_inner().bluetooth.adapter_path.clone());
            if let (Some(conn), Some(path)) = (system_conn, adapter_path.as_deref()) {
                match PropertiesProxy::builder(conn)
                    .destination(BLUEZ_DEST)
                    .path(path)
                    .build()
                    .await
                {
                    Ok(proxy) => {
                        if let Err(err) = proxy
                            .set(BLUEZ_ADAPTER_IFACE_NAME, "Powered", &Variant::from(powered))
                            .await
                        {
                            log::warn!("bluez set Powered={powered} on {path} failed: {err}");
                        }
                    }
                    Err(err) => {
                        log::warn!("bluez properties proxy failed for {path}: {err}");
                    }
                }
            }
        }
        BluetoothCommand::ToggleDiscovery => {
            let (adapter_path, discovering) = snapshot
                .lock()
                .map(|s| (s.bluetooth.adapter_path.clone(), s.bluetooth.discovering))
                .unwrap_or_else(|poisoned| {
                    let guard = poisoned.into_inner();
                    (guard.bluetooth.adapter_path.clone(), guard.bluetooth.discovering)
                });
            if let (Some(conn), Some(path)) = (system_conn, adapter_path.as_deref()) {
                let method = if discovering { "StopDiscovery" } else { "StartDiscovery" };
                if let Err(err) = conn
                    .call_method(Some(BLUEZ_DEST), path, Some(BLUEZ_ADAPTER_IFACE), method, &())
                    .await
                {
                    log::warn!("bluez Adapter1.{method} on {path} failed: {err}");
                }
            }
        }
        BluetoothCommand::Connect(path) => {
            call_bt_device_method(system_conn, &path, "Connect").await;
        }
        BluetoothCommand::Disconnect(path) => {
            call_bt_device_method(system_conn, &path, "Disconnect").await;
        }
    }

    refresh_bluetooth(system_conn, snapshot, wakeup_write_fd).await;
}

async fn call_bt_device_method(system_conn: Option<&Connection>, path: &str, method: &str) {
    let Some(conn) = system_conn else {
        return;
    };
    match ObjectPath::try_from(path) {
        Ok(dev_path) => {
            if let Err(err) = conn
                .call_method(Some(BLUEZ_DEST), dev_path, Some(BLUEZ_DEVICE_IFACE), method, &())
                .await
            {
                log::warn!("bluez Device1.{method} on {path} failed: {err}");
            }
        }
        Err(err) => {
            log::warn!("invalid BlueZ device object path {path:?}: {err}");
        }
    }
}
