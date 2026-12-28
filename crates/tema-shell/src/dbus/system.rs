use std::{
    collections::HashMap,
    os::fd::OwnedFd,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
};

use zbus::{
    fdo::{PropertiesChangedStream, PropertiesProxy},
    names::InterfaceName,
    Connection, MatchRule, OwnedObjectPath, OwnedVariant, Variant,
};

use {
    super::{extract_str, unwrap_variant, update_snapshot, DbusSnapshot},
    crate::{
        battery::{apply_upower_properties, UPOWER_DEST, UPOWER_DEVICE_IFACE, UPOWER_DISPLAY_PATH},
        system::{
            apply_upower_root_properties, read_system_backlight, DateTimeState, PowerAction,
            PowerCapabilities, PowerProfileState, SystemCommand, LOGIN1_DEST, LOGIN1_MANAGER_IFACE,
            LOGIN1_MANAGER_PATH, LOGIN1_SESSION_AUTO_PATH, LOGIN1_SESSION_IFACE, PPD_HADESS_DEST,
            PPD_HADESS_IFACE, PPD_HADESS_PATH, PPD_UPOWER_DEST, PPD_UPOWER_IFACE, PPD_UPOWER_PATH,
            SD_LOGIND_SKIP_INHIBITORS, TIMEDATE1_DEST, TIMEDATE1_IFACE, TIMEDATE1_PATH,
        },
    },
};

pub(super) const UPOWER_IFACE_NAME: InterfaceName<'static> =
    InterfaceName::from_static_str_unchecked(UPOWER_DEVICE_IFACE);
const UPOWER_ROOT_PATH: &str = "/org/freedesktop/UPower";
const UPOWER_IFACE: &str = "org.freedesktop.UPower";
pub(super) const UPOWER_ROOT_IFACE_NAME: InterfaceName<'static> =
    InterfaceName::from_static_str_unchecked(UPOWER_IFACE);
const UPOWER_DEVICE_TYPE_GAMING_INPUT: u32 = 12;
const PPD_UPOWER_IFACE_NAME: InterfaceName<'static> =
    InterfaceName::from_static_str_unchecked(PPD_UPOWER_IFACE);
const PPD_HADESS_IFACE_NAME: InterfaceName<'static> =
    InterfaceName::from_static_str_unchecked(PPD_HADESS_IFACE);
const TIMEDATE1_IFACE_NAME: InterfaceName<'static> =
    InterfaceName::from_static_str_unchecked(TIMEDATE1_IFACE);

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

pub(super) async fn setup_upower_root(
    conn: &Connection,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_fd: Option<&OwnedFd>,
) -> Option<PropertiesChangedStream> {
    let proxy = match PropertiesProxy::builder(conn)
        .destination(UPOWER_DEST)
        .path(UPOWER_ROOT_PATH)
        .build()
        .await
    {
        Ok(p) => p,
        Err(err) => {
            log::debug!("upower root properties proxy unavailable: {err}");
            return None;
        }
    };

    match proxy.get_all(UPOWER_ROOT_IFACE_NAME).await {
        Ok(props) => {
            update_snapshot(snapshot, wakeup_fd, |snap| {
                apply_upower_root_properties(
                    &mut snap.upower_root,
                    props.iter().map(|(k, v)| (k.as_str(), &**v)),
                )
            });
        }
        Err(err) => {
            log::debug!("upower root get_all failed: {err}");
        }
    }

    match proxy.receive_properties_changed().await {
        Ok(stream) => Some(stream),
        Err(err) => {
            log::debug!("upower root receive_properties_changed failed: {err}");
            None
        }
    }
}

static POWER_ERROR_SEQ: AtomicU64 = AtomicU64::new(1);

fn next_power_error_seq() -> u64 {
    POWER_ERROR_SEQ.fetch_add(1, Ordering::Relaxed)
}

async fn query_login1_can(conn: &Connection, method: &str) -> bool {
    let Ok(reply) = conn
        .call_method(
            Some(LOGIN1_DEST),
            LOGIN1_MANAGER_PATH,
            Some(LOGIN1_MANAGER_IFACE),
            method,
            &(),
        )
        .await
    else {
        return false;
    };
    let Ok(res) = reply.body().deserialize::<String>() else {
        return false;
    };
    res.as_str() == "yes"
}

pub async fn query_power_capabilities(conn: &zbus::Connection) -> PowerCapabilities {
    PowerCapabilities {
        can_suspend: query_login1_can(conn, "CanSuspend").await,
        can_hibernate: query_login1_can(conn, "CanHibernate").await,
        can_hybrid_sleep: query_login1_can(conn, "CanHybridSleep").await,
    }
}

fn record_power_error(
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&OwnedFd>,
    action: PowerAction,
    message: String,
) {
    let seq = next_power_error_seq();
    update_snapshot(snapshot, wakeup_write_fd, |snap| {
        snap.last_power_error = Some((seq, action, message));
        true
    });
}

pub(super) async fn acquire_lid_inhibitor(conn: &Connection) -> Option<zbus::OwnedFd> {
    let reply = match conn
        .call_method(
            Some(LOGIN1_DEST),
            LOGIN1_MANAGER_PATH,
            Some(LOGIN1_MANAGER_IFACE),
            "Inhibit",
            &("handle-lid-switch", "tema-shell", "Managing lid-close policy", "block"),
        )
        .await
    {
        Ok(r) => r,
        Err(err) => {
            log::warn!("login1 Manager.Inhibit(handle-lid-switch) failed: {err}");
            return None;
        }
    };

    match reply.body().deserialize::<zbus::OwnedFd>() {
        Ok(fd) => Some(fd),
        Err(err) => {
            log::warn!("login1 Manager.Inhibit(handle-lid-switch) FD deserialize failed: {err}");
            None
        }
    }
}

pub(super) async fn setup_upower_devices_stream(conn: &Connection) -> Option<zbus::MessageStream> {
    let rule = match MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender(UPOWER_DEST)
        .build()
    {
        Ok(rule) => rule,
        Err(err) => {
            log::debug!("upower devices match rule failed: {err}");
            return None;
        }
    };
    zbus::MessageStream::for_match_rule(rule, conn, None)
        .await
        .ok()
}

pub(super) fn should_refresh_gaming_batteries(msg: &zbus::Message) -> bool {
    let header = msg.header();
    let iface = header.interface().map(|i| i.as_str());
    let member = header.member().map(|m| m.as_str());
    if iface == Some(UPOWER_IFACE) {
        return matches!(member, Some("DeviceAdded" | "DeviceRemoved"));
    }
    if iface == Some("org.freedesktop.DBus.Properties") && member == Some("PropertiesChanged") {
        let Some(path) = header.path().map(|p| p.as_str()) else {
            return false;
        };
        return path.starts_with("/org/freedesktop/UPower/devices/") && path != UPOWER_DISPLAY_PATH;
    }
    false
}

pub(super) async fn fetch_gaming_batteries(conn: &Connection) -> Vec<super::PeripheralBattery> {
    let reply = match conn
        .call_method(
            Some(UPOWER_DEST),
            UPOWER_ROOT_PATH,
            Some(UPOWER_IFACE),
            "EnumerateDevices",
            &(),
        )
        .await
    {
        Ok(r) => r,
        Err(err) => {
            log::debug!("upower EnumerateDevices failed: {err}");
            return Vec::new();
        }
    };

    let paths: Vec<OwnedObjectPath> = match reply.body().deserialize() {
        Ok(p) => p,
        Err(err) => {
            log::debug!("upower EnumerateDevices deserialize failed: {err}");
            return Vec::new();
        }
    };

    let mut out = Vec::new();
    for path in paths {
        let Ok(proxy) = PropertiesProxy::builder(conn)
            .destination(UPOWER_DEST)
            .path(path.as_str())
            .build()
            .await
        else {
            continue;
        };
        let Ok(props) = proxy.get_all(UPOWER_IFACE_NAME).await else {
            continue;
        };
        let is_gaming_input = props.get("Type").and_then(|v| u32::try_from(&**v).ok())
            == Some(UPOWER_DEVICE_TYPE_GAMING_INPUT);
        if !is_gaming_input {
            continue;
        }
        let is_present = props
            .get("IsPresent")
            .and_then(|v| bool::try_from(&**v).ok())
            .unwrap_or(false);
        if !is_present {
            continue;
        }
        let Some(model) = props
            .get("Model")
            .and_then(|v| extract_str(v))
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let Some(pct) = props
            .get("Percentage")
            .and_then(|v| f64::try_from(&**v).ok())
        else {
            continue;
        };
        let percentage = pct.round().clamp(0.0, 100.0) as u8;
        out.push(super::PeripheralBattery { model, percentage });
    }
    out
}

pub(super) async fn refresh_gaming_batteries(
    system_conn: Option<&Connection>,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&OwnedFd>,
) {
    let next = match system_conn {
        Some(conn) => fetch_gaming_batteries(conn).await,
        None => Vec::new(),
    };
    update_snapshot(snapshot, wakeup_write_fd, |snap| {
        if snap.gaming_batteries != next {
            snap.gaming_batteries = next;
            true
        } else {
            false
        }
    });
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

async fn resolve_ppd_endpoint(
    conn: &Connection,
) -> Option<(&'static str, &'static str, InterfaceName<'static>)> {
    let candidates = [
        (PPD_UPOWER_DEST, PPD_UPOWER_PATH, PPD_UPOWER_IFACE_NAME),
        (PPD_HADESS_DEST, PPD_HADESS_PATH, PPD_HADESS_IFACE_NAME),
    ];
    for (dest, path, iface) in candidates {
        let Ok(proxy) = PropertiesProxy::builder(conn)
            .destination(dest)
            .path(path)
            .build()
            .await
        else {
            continue;
        };
        if proxy.get(iface.clone(), "ActiveProfile").await.is_ok() {
            return Some((dest, path, iface));
        }
    }
    None
}

async fn fetch_power_profile(conn: &Connection) -> PowerProfileState {
    let Some((dest, path, iface)) = resolve_ppd_endpoint(conn).await else {
        return PowerProfileState::default();
    };
    let Ok(proxy) = PropertiesProxy::builder(conn)
        .destination(dest)
        .path(path)
        .build()
        .await
    else {
        return PowerProfileState::default();
    };
    let Ok(active_val) = proxy.get(iface.clone(), "ActiveProfile").await else {
        return PowerProfileState::default();
    };
    let Some(active) = extract_str(&active_val) else {
        return PowerProfileState::default();
    };

    let mut profiles = Vec::new();
    if let Ok(profiles_val) = proxy.get(iface.clone(), "Profiles").await {
        if let Some(entries) = unwrap_variant(&profiles_val)
            .try_to_owned()
            .ok()
            .and_then(|ov| Vec::<HashMap<String, OwnedVariant>>::try_from(ov).ok())
        {
            for entry in entries {
                if let Some(name) = entry.get("Profile").and_then(|v| extract_str(v)) {
                    if !name.is_empty() && !profiles.contains(&name) {
                        profiles.push(name);
                    }
                }
            }
        }
    }
    if profiles.is_empty() {
        profiles =
            vec!["power-saver".to_string(), "balanced".to_string(), "performance".to_string()];
    }

    PowerProfileState { available: true, active, profiles }
}

pub(super) async fn setup_power_profiles(
    conn: &Connection,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&OwnedFd>,
) -> Option<PropertiesChangedStream> {
    let Some((dest, path, _)) = resolve_ppd_endpoint(conn).await else {
        return None;
    };
    refresh_power_profile(Some(conn), snapshot, wakeup_write_fd).await;
    let proxy = match PropertiesProxy::builder(conn)
        .destination(dest)
        .path(path)
        .build()
        .await
    {
        Ok(p) => p,
        Err(err) => {
            log::debug!("power-profiles properties proxy unavailable: {err}");
            return None;
        }
    };
    match proxy.receive_properties_changed().await {
        Ok(stream) => Some(stream),
        Err(err) => {
            log::debug!("power-profiles receive_properties_changed failed: {err}");
            None
        }
    }
}

pub(super) async fn refresh_power_profile(
    system_conn: Option<&Connection>,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&OwnedFd>,
) {
    let next = match system_conn {
        Some(conn) => fetch_power_profile(conn).await,
        None => PowerProfileState::default(),
    };
    update_snapshot(snapshot, wakeup_write_fd, |snap| {
        if snap.power_profile != next {
            snap.power_profile = next;
            true
        } else {
            false
        }
    });
}

async fn fetch_datetime(conn: &Connection) -> DateTimeState {
    let Ok(proxy) = PropertiesProxy::builder(conn)
        .destination(TIMEDATE1_DEST)
        .path(TIMEDATE1_PATH)
        .build()
        .await
    else {
        return DateTimeState::default();
    };
    let Ok(ntp_val) = proxy.get(TIMEDATE1_IFACE_NAME, "NTP").await else {
        return DateTimeState::default();
    };
    let ntp = bool::try_from(&*ntp_val).unwrap_or(false);
    let Ok(tz_val) = proxy.get(TIMEDATE1_IFACE_NAME, "Timezone").await else {
        return DateTimeState::default();
    };
    let timezone = extract_str(&tz_val).unwrap_or_default();
    DateTimeState { available: true, ntp, timezone, last_error: None }
}

pub(super) async fn refresh_datetime(
    system_conn: Option<&Connection>,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&OwnedFd>,
) {
    let next = match system_conn {
        Some(conn) => fetch_datetime(conn).await,
        None => DateTimeState::default(),
    };
    update_snapshot(snapshot, wakeup_write_fd, |snap| {
        if snap.datetime != next {
            snap.datetime = next;
            true
        } else {
            false
        }
    });
}

async fn finish_datetime_command(
    system_conn: Option<&Connection>,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&OwnedFd>,
    cmd_error: Option<String>,
) {
    let mut next = match system_conn {
        Some(conn) => fetch_datetime(conn).await,
        None => DateTimeState::default(),
    };
    next.last_error = cmd_error;
    update_snapshot(snapshot, wakeup_write_fd, |snap| {
        if snap.datetime != next {
            snap.datetime = next;
            true
        } else {
            false
        }
    });
}

static DATETIME_OP_LOCK: Mutex<()> = Mutex::new(());

#[derive(Clone, Debug, PartialEq, Eq)]
enum DateTimeOp {
    SetNtp(bool),
    SetTimezone(String),
}

async fn execute_datetime_op(
    system_interactive_conn: Option<&Connection>,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&OwnedFd>,
    op: DateTimeOp,
) {
    let mut cmd_error: Option<String> = None;
    match op {
        DateTimeOp::SetNtp(enabled) => {
            if let Some(conn) = system_interactive_conn {
                if let Err(err) = conn
                    .call_method(
                        Some(TIMEDATE1_DEST),
                        TIMEDATE1_PATH,
                        Some(TIMEDATE1_IFACE),
                        "SetNTP",
                        &(enabled, true),
                    )
                    .await
                {
                    log::warn!("timedate1 SetNTP({enabled}, true) failed: {err}");
                    cmd_error = Some(format!("Failed to update automatic time: {err}"));
                }
            } else {
                log::warn!("timedate1 SetNTP skipped: system D-Bus unavailable");
                cmd_error = Some("System D-Bus unavailable".to_string());
            }
        }
        DateTimeOp::SetTimezone(tz) => {
            if let Some(conn) = system_interactive_conn {
                if let Err(err) = conn
                    .call_method(
                        Some(TIMEDATE1_DEST),
                        TIMEDATE1_PATH,
                        Some(TIMEDATE1_IFACE),
                        "SetTimezone",
                        &(tz.as_str(), true),
                    )
                    .await
                {
                    log::warn!("timedate1 SetTimezone({tz:?}, true) failed: {err}");
                    cmd_error = Some(format!("Failed to set time zone \"{tz}\": {err}"));
                }
            } else {
                log::warn!("timedate1 SetTimezone skipped: system D-Bus unavailable");
                cmd_error = Some("System D-Bus unavailable".to_string());
            }
        }
    }
    finish_datetime_command(system_interactive_conn, snapshot, wakeup_write_fd, cmd_error).await;
}

fn spawn_datetime_op(
    system_interactive_conn: Option<Connection>,
    snapshot: Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<Arc<OwnedFd>>,
    op: DateTimeOp,
) {
    let snap_bg = Arc::clone(&snapshot);
    let wake_bg = wakeup_write_fd.clone();
    if let Err(err) = std::thread::Builder::new()
        .name("tema-datetime-op".to_string())
        .spawn(move || {
            let _guard = DATETIME_OP_LOCK
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            zbus::block_on(execute_datetime_op(
                system_interactive_conn.as_ref(),
                &snap_bg,
                wake_bg.as_deref(),
                op,
            ));
        })
    {
        log::warn!("failed to spawn tema-datetime-op thread: {err}");
        update_snapshot(&snapshot, wakeup_write_fd.as_deref(), |snap| {
            snap.datetime.last_error = Some("Failed to start time settings worker".to_string());
            true
        });
    }
}

pub(super) async fn handle_system_command(
    system_conn: Option<&Connection>,
    system_interactive_conn: Option<&Connection>,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&Arc<OwnedFd>>,
    daemon: bool,
    lid_inhibitor: &mut Option<zbus::OwnedFd>,
    cmd: SystemCommand,
) {
    let wakeup = wakeup_write_fd.map(Arc::as_ref);
    match cmd {
        SystemCommand::RefreshBrightness => {
            refresh_brightness(snapshot, wakeup);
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
            refresh_brightness(snapshot, wakeup);
        }
        SystemCommand::RefreshPowerProfile => {
            refresh_power_profile(system_conn, snapshot, wakeup).await;
        }
        SystemCommand::RefreshDateTime => {
            refresh_datetime(system_conn, snapshot, wakeup).await;
        }
        SystemCommand::SetNtp(enabled) => {
            spawn_datetime_op(
                system_interactive_conn.cloned(),
                Arc::clone(snapshot),
                wakeup_write_fd.cloned(),
                DateTimeOp::SetNtp(enabled),
            );
        }
        SystemCommand::SetTimezone(tz) => {
            spawn_datetime_op(
                system_interactive_conn.cloned(),
                Arc::clone(snapshot),
                wakeup_write_fd.cloned(),
                DateTimeOp::SetTimezone(tz),
            );
        }
        SystemCommand::SetPowerProfile(profile) => {
            if let Some(conn) = system_conn {
                if let Some((dest, path, iface)) = resolve_ppd_endpoint(conn).await {
                    match PropertiesProxy::builder(conn)
                        .destination(dest)
                        .path(path)
                        .build()
                        .await
                    {
                        Ok(proxy) => {
                            let value = Variant::from(profile.as_str());
                            if let Err(err) =
                                proxy.set(iface.clone(), "ActiveProfile", &value).await
                            {
                                log::warn!(
                                    "power-profiles Set ActiveProfile({profile}) failed: {err}"
                                );
                            }
                        }
                        Err(err) => {
                            log::warn!("power-profiles proxy build failed: {err}");
                        }
                    }
                } else {
                    log::debug!(
                        "power-profiles SetPowerProfile({profile}) skipped: service unavailable"
                    );
                }
            } else {
                log::warn!("power-profiles SetPowerProfile skipped: system D-Bus unavailable");
            }
            refresh_power_profile(system_conn, snapshot, wakeup).await;
        }
        SystemCommand::Power(action) => {
            let Some(method) = action.login1_method() else {
                return;
            };
            let Some(conn) = system_conn else {
                log::warn!("login1 {method} skipped: system D-Bus unavailable");
                record_power_error(
                    snapshot,
                    wakeup,
                    action,
                    "system D-Bus unavailable".to_string(),
                );
                return;
            };
            match conn
                .call_method(
                    Some(LOGIN1_DEST),
                    LOGIN1_MANAGER_PATH,
                    Some(LOGIN1_MANAGER_IFACE),
                    method,
                    &(false,),
                )
                .await
            {
                Ok(_) => {
                    update_snapshot(snapshot, wakeup, |snap| {
                        snap.last_power_error.take().is_some()
                    });
                }
                Err(err) => {
                    log::warn!("login1 Manager.{method}(false) failed: {err}");
                    record_power_error(snapshot, wakeup, action, err.to_string());
                }
            }
        }
        SystemCommand::PowerWithFlags { action, skip_inhibitors } => {
            let Some(method) = action.login1_method() else {
                return;
            };
            let Some(conn) = system_conn else {
                log::warn!("login1 {method} skipped: system D-Bus unavailable");
                record_power_error(
                    snapshot,
                    wakeup,
                    action,
                    "system D-Bus unavailable".to_string(),
                );
                return;
            };
            if skip_inhibitors {
                if let Some(wf_method) = action.login1_with_flags_method() {
                    match conn
                        .call_method(
                            Some(LOGIN1_DEST),
                            LOGIN1_MANAGER_PATH,
                            Some(LOGIN1_MANAGER_IFACE),
                            wf_method,
                            &(SD_LOGIND_SKIP_INHIBITORS,),
                        )
                        .await
                    {
                        Ok(_) => {
                            update_snapshot(snapshot, wakeup, |snap| {
                                snap.last_power_error.take().is_some()
                            });
                            return;
                        }
                        Err(err) => {
                            log::warn!(
                                "login1 Manager.{wf_method}({SD_LOGIND_SKIP_INHIBITORS:#x}) failed, falling back to {method}(false): {err}"
                            );
                        }
                    }
                }
            }
            match conn
                .call_method(
                    Some(LOGIN1_DEST),
                    LOGIN1_MANAGER_PATH,
                    Some(LOGIN1_MANAGER_IFACE),
                    method,
                    &(false,),
                )
                .await
            {
                Ok(_) => {
                    update_snapshot(snapshot, wakeup, |snap| {
                        snap.last_power_error.take().is_some()
                    });
                }
                Err(err) => {
                    log::warn!("login1 Manager.{method}(false) failed: {err}");
                    record_power_error(snapshot, wakeup, action, err.to_string());
                }
            }
        }
        SystemCommand::SetLidInhibit(enable) => {
            if !daemon {
                log::debug!("ignoring SetLidInhibit({enable}) in settings-client mode");
                return;
            }
            if enable {
                if lid_inhibitor.is_none() {
                    if let Some(conn) = system_conn {
                        *lid_inhibitor = acquire_lid_inhibitor(conn).await;
                    } else {
                        log::warn!("login1 Inhibit skipped: system D-Bus unavailable");
                    }
                }
            } else {
                *lid_inhibitor = None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use {super::*, crate::dbus::create_wakeup_pipe, std::os::fd::AsRawFd};

    fn drain_fd(read_fd: &OwnedFd) -> usize {
        let mut buf = [0u8; 64];
        let mut total = 0;
        loop {
            let rc = unsafe { libc::read(read_fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            if rc > 0 {
                total += rc as usize;
            } else {
                break;
            }
        }
        total
    }

    #[test]
    fn execute_datetime_op_reports_unavailable_without_connection() {
        let snapshot = Arc::new(Mutex::new(DbusSnapshot::default()));
        {
            let mut snap = snapshot.lock().unwrap();
            snap.datetime.available = true;
            snap.datetime.ntp = true;
            snap.datetime.timezone = "Europe/Paris".to_string();
        }
        let (read_fd, write_fd) = create_wakeup_pipe().unwrap();

        zbus::block_on(execute_datetime_op(
            None,
            &snapshot,
            Some(&write_fd),
            DateTimeOp::SetNtp(true),
        ));
        {
            let snap = snapshot.lock().unwrap();
            assert!(!snap.datetime.available);
            assert_eq!(snap.datetime.last_error, Some("System D-Bus unavailable".to_string()));
        }
        assert!(drain_fd(&read_fd) > 0);

        {
            let mut snap = snapshot.lock().unwrap();
            snap.datetime = DateTimeState {
                available: true,
                ntp: false,
                timezone: "America/New_York".to_string(),
                last_error: None,
            };
        }

        zbus::block_on(execute_datetime_op(
            None,
            &snapshot,
            Some(&write_fd),
            DateTimeOp::SetTimezone("UTC".to_string()),
        ));
        {
            let snap = snapshot.lock().unwrap();
            assert!(!snap.datetime.available);
            assert_eq!(snap.datetime.last_error, Some("System D-Bus unavailable".to_string()));
        }
        assert!(drain_fd(&read_fd) > 0);
    }

    #[test]
    fn power_command_records_error_when_system_dbus_unavailable() {
        let snapshot = Arc::new(Mutex::new(DbusSnapshot::default()));
        let (read_fd, write_fd) = create_wakeup_pipe().unwrap();
        let wake = Some(Arc::new(write_fd));
        let mut lid_inhibitor = None;

        zbus::block_on(handle_system_command(
            None,
            None,
            &snapshot,
            wake.as_ref(),
            true,
            &mut lid_inhibitor,
            SystemCommand::Power(PowerAction::Suspend),
        ));

        {
            let snap = snapshot.lock().unwrap();
            let err = snap
                .last_power_error
                .as_ref()
                .expect("last_power_error should be set");
            assert_eq!(err.1, PowerAction::Suspend);
            assert_eq!(err.2, "system D-Bus unavailable");
        }
        assert!(drain_fd(&read_fd) > 0);
    }

    #[test]
    fn should_refresh_gaming_batteries_filters_device_signals_and_excludes_display_device() {
        let signal = |path: &str, iface: &str, member: &str| {
            zbus::Message::signal(path, iface, member)
                .build(&())
                .expect("build signal")
        };

        assert!(should_refresh_gaming_batteries(&signal(
            "/org/freedesktop/UPower",
            UPOWER_IFACE,
            "DeviceAdded",
        )));
        assert!(should_refresh_gaming_batteries(&signal(
            "/org/freedesktop/UPower",
            UPOWER_IFACE,
            "DeviceRemoved",
        )));
        assert!(!should_refresh_gaming_batteries(&signal(
            "/org/freedesktop/UPower",
            UPOWER_IFACE,
            "NotifyResume",
        )));
        assert!(should_refresh_gaming_batteries(&signal(
            "/org/freedesktop/UPower/devices/mouse_hidpp_battery_0",
            "org.freedesktop.DBus.Properties",
            "PropertiesChanged",
        )));
        assert!(!should_refresh_gaming_batteries(&signal(
            UPOWER_DISPLAY_PATH,
            "org.freedesktop.DBus.Properties",
            "PropertiesChanged",
        )));
        assert!(!should_refresh_gaming_batteries(&signal(
            UPOWER_ROOT_PATH,
            "org.freedesktop.DBus.Properties",
            "PropertiesChanged",
        )));
        assert!(!should_refresh_gaming_batteries(&signal(
            "/org/freedesktop/UPower/devices/mouse_hidpp_battery_0",
            "org.freedesktop.DBus.Properties",
            "OtherSignal",
        )));
    }
}
