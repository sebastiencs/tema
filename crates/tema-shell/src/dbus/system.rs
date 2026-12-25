use std::{
    os::fd::OwnedFd,
    sync::{Arc, Mutex},
};

use zbus::{
    fdo::{PropertiesChangedStream, PropertiesProxy},
    names::InterfaceName,
    Connection,
};

use {
    super::{update_snapshot, DbusSnapshot},
    crate::{
        battery::{apply_upower_properties, UPOWER_DEST, UPOWER_DEVICE_IFACE, UPOWER_DISPLAY_PATH},
        system::{
            read_system_backlight, SystemCommand, LOGIN1_DEST, LOGIN1_MANAGER_IFACE,
            LOGIN1_MANAGER_PATH, LOGIN1_SESSION_AUTO_PATH, LOGIN1_SESSION_IFACE,
        },
    },
};

pub(super) const UPOWER_IFACE_NAME: InterfaceName<'static> =
    InterfaceName::from_static_str_unchecked(UPOWER_DEVICE_IFACE);

pub(super) async fn setup_upower(
    conn: &Connection,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    write_fd: Option<&OwnedFd>,
) -> Option<PropertiesChangedStream> {
    let proxy = match PropertiesProxy::builder(conn)
        .destination(UPOWER_DEST)
        .path(UPOWER_DISPLAY_PATH)
        .build()
        .await
    {
        Ok(p) => p,
        Err(err) => {
            log::debug!("upower properties proxy unavailable: {err}");
            return None;
        }
    };

    match proxy.get_all(UPOWER_IFACE_NAME).await {
        Ok(props) => {
            update_snapshot(snapshot, write_fd, |snap| {
                apply_upower_properties(
                    &mut snap.battery,
                    props.iter().map(|(k, v)| (k.as_str(), &**v)),
                )
            });
        }
        Err(err) => {
            log::debug!("upower DisplayDevice get_all failed: {err}");
        }
    }

    match proxy.receive_properties_changed().await {
        Ok(stream) => Some(stream),
        Err(err) => {
            log::debug!("upower receive_properties_changed failed: {err}");
            None
        }
    }
}

pub(super) fn refresh_brightness(
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&OwnedFd>,
) {
    let next = read_system_backlight();
    update_snapshot(snapshot, wakeup_write_fd, |snap| {
        if snap.brightness != next {
            snap.brightness = next;
            true
        } else {
            false
        }
    });
}

pub(super) async fn handle_system_command(
    system_conn: Option<&Connection>,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&OwnedFd>,
    cmd: SystemCommand,
) {
    match cmd {
        SystemCommand::RefreshBrightness => {
            refresh_brightness(snapshot, wakeup_write_fd);
        }
        SystemCommand::SetBrightnessPct(pct) => {
            let current_brightness = snapshot
                .lock()
                .map(|s| s.brightness.clone())
                .unwrap_or_else(|poisoned| poisoned.into_inner().brightness.clone());
            let Some(device) = current_brightness.device.as_deref() else {
                return;
            };
            let value = current_brightness.value_for_percent(pct);
            if let Some(conn) = system_conn {
                if let Err(err) = conn
                    .call_method(
                        Some(LOGIN1_DEST),
                        LOGIN1_SESSION_AUTO_PATH,
                        Some(LOGIN1_SESSION_IFACE),
                        "SetBrightness",
                        &("backlight", device, value),
                    )
                    .await
                {
                    log::warn!("login1 SetBrightness({device}, {value}) failed: {err}");
                }
            } else {
                log::warn!("login1 SetBrightness skipped: system D-Bus unavailable");
            }
            refresh_brightness(snapshot, wakeup_write_fd);
        }
        SystemCommand::Power(action) => {
            let Some(method) = action.login1_method() else {
                return;
            };
            let Some(conn) = system_conn else {
                log::warn!("login1 {method} skipped: system D-Bus unavailable");
                return;
            };
            if let Err(err) = conn
                .call_method(
                    Some(LOGIN1_DEST),
                    LOGIN1_MANAGER_PATH,
                    Some(LOGIN1_MANAGER_IFACE),
                    method,
                    &(false,),
                )
                .await
            {
                log::warn!("login1 Manager.{method}(false) failed: {err}");
            }
        }
    }
}
