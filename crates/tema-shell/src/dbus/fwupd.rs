#[cfg(test)]
use std::process::Output;
use std::{collections::HashMap, os::fd::OwnedFd, sync::Arc, thread, time::Duration};

use {
    tema_dbus::{
        blocking::BlockingClient,
        bus,
        connection::{CallResult, DbusAction, DbusConnectionId},
        wire::{Message, MessageType, Value, WireError},
        DbusError,
    },
    tema_runner::{Dispatcher, Model, ModelAction, ModelFailure, Redispatcher},
};

use super::{
    notify_wakeup,
    session_worker::{SessionState, DBUS_CALL_TIMEOUT},
    update_snapshot, SharedDbusSnapshot,
};

pub const FWUPD_DEST: &str = "org.freedesktop.fwupd";
pub const FWUPD_PATH: &str = "/";
pub const FWUPD_IFACE: &str = "org.freedesktop.fwupd";
const DBUS_PROPS_IFACE: &str = "org.freedesktop.DBus.Properties";
const MATCH_FWUPD_PROPS: &str = "type='signal',sender='org.freedesktop.fwupd',path='/',interface='org.freedesktop.DBus.Properties',member='PropertiesChanged',arg0='org.freedesktop.fwupd'";

const FWUPD_DEVICE_FLAG_UPDATABLE: u64 = 1u64 << 1;
const FWUPD_UPDATE_STATE_NEEDS_REBOOT: u64 = 4;
const FWUPDMGR_TIMEOUT: Duration = Duration::from_secs(180);
const FWUPD_DBUS_TIMEOUT: Duration = Duration::from_secs(120);

/// Available firmware release metadata parsed from `org.freedesktop.fwupd.GetUpgrades`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FirmwareRelease {
    pub version: String,
    pub summary: String,
}

/// Firmware-updatable hardware device parsed from `org.freedesktop.fwupd.GetDevices`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FirmwareDevice {
    pub device_id: String,
    pub name: String,
    pub vendor: String,
    pub current_version: String,
    pub updatable: bool,
    pub needs_reboot: bool,
    pub available_update: Option<FirmwareRelease>,
}

/// Snapshot of lazy `org.freedesktop.fwupd` device state and active `fwupdmgr` operation progress.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FirmwareState {
    pub initialized: bool,
    pub available: bool,
    pub busy: bool,
    pub percentage: u32,
    pub status_label: String,
    pub reboot_required: bool,
    pub devices: Vec<FirmwareDevice>,
    pub last_error: Option<String>,
}

/// Commands handled by the lazy `fwupd` + `fwupdmgr` worker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FirmwareCommand {
    /// Query `GetDevices` + `GetUpgrades` via D-Bus.
    Refresh,
    /// Run `fwupdmgr refresh --force` then re-query D-Bus.
    RefreshMetadata,
    /// Run `fwupdmgr update -y --no-reboot-check` (or for a specific `device_id`) then re-query D-Bus.
    InstallUpdates { device_id: Option<String> },
}

/// Maps upstream `libfwupd` `FwupdStatus` enum codes to user-facing labels.
pub fn fwupd_status_label(code: u32) -> &'static str {
    match code {
        0 => "",
        1 => "Idle",
        2 => "Loading",
        3 => "Decompressing",
        4 => "Restarting device",
        5 => "Writing",
        6 => "Verifying",
        7 => "Scheduling",
        8 => "Downloading",
        9 => "Reading device",
        10 => "Erasing",
        11 => "Waiting for authentication",
        12 => "Device busy",
        13 => "Shutting down",
        14 => "Waiting for user",
        _ => "Working",
    }
}

fn unwrap_variant(mut v: &Value) -> &Value {
    while let Value::Variant(inner) = v {
        v = inner.as_ref();
    }
    v
}

fn extract_str(v: &Value) -> Option<&str> {
    match unwrap_variant(v) {
        Value::String(s) | Value::ObjectPath(s) => Some(s.as_str()),
        _ => None,
    }
}

fn extract_non_empty_str(dict: &HashMap<String, Value>, key: &str) -> Option<String> {
    dict.get(key)
        .and_then(extract_str)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn extract_u64(v: &Value) -> Option<u64> {
    match unwrap_variant(v) {
        Value::Uint64(n) => Some(*n),
        Value::Uint32(n) => Some(u64::from(*n)),
        _ => None,
    }
}

fn extract_u32(v: &Value) -> Option<u32> {
    match unwrap_variant(v) {
        Value::Uint32(n) => Some(*n),
        _ => None,
    }
}

/// Parses an `org.freedesktop.fwupd.GetDevices` dictionary entry into a [`FirmwareDevice`].
pub fn parse_fwupd_device(dict: &HashMap<String, Value>) -> Option<FirmwareDevice> {
    let device_id = extract_non_empty_str(dict, "DeviceId")?;
    let name = extract_non_empty_str(dict, "Name")?;
    let vendor = extract_non_empty_str(dict, "Vendor").unwrap_or_default();
    let current_version = extract_non_empty_str(dict, "Version").unwrap_or_default();
    let flags = dict.get("Flags").and_then(extract_u64).unwrap_or(0);
    let update_state = dict.get("UpdateState").and_then(extract_u64).unwrap_or(0);

    Some(FirmwareDevice {
        device_id,
        name,
        vendor,
        current_version,
        updatable: (flags & FWUPD_DEVICE_FLAG_UPDATABLE) != 0,
        needs_reboot: update_state == FWUPD_UPDATE_STATE_NEEDS_REBOOT,
        available_update: None,
    })
}

/// Parses an `org.freedesktop.fwupd.GetUpgrades` dictionary entry into a [`FirmwareRelease`].
pub fn parse_fwupd_release(dict: &HashMap<String, Value>) -> Option<FirmwareRelease> {
    let version = extract_non_empty_str(dict, "Version")?;
    let summary = extract_non_empty_str(dict, "Summary")
        .or_else(|| extract_non_empty_str(dict, "Description"))
        .unwrap_or_default();

    Some(FirmwareRelease { version, summary })
}

/// Applies `org.freedesktop.fwupd` `PropertiesChanged` fields (`Percentage`, `Status`) into `state`.
pub fn apply_fwupd_properties<'a, I>(state: &mut FirmwareState, props: I) -> bool
where
    I: IntoIterator<Item = (&'a str, &'a Value)>,
{
    let prev_percentage = state.percentage;
    let prev_status = state.status_label.clone();

    for (key, value) in props {
        match key {
            "Percentage" => {
                if let Some(pct) = extract_u32(value) {
                    state.percentage = pct.min(100);
                }
            }
            "Status" => {
                if let Some(code) = extract_u32(value) {
                    state.status_label = fwupd_status_label(code).to_string();
                }
            }
            _ => {}
        }
    }

    state.percentage != prev_percentage || state.status_label != prev_status
}

/// Builds CLI arguments for `fwupdmgr`, always passing `--no-reboot-check` for updates.
pub fn build_fwupdmgr_args(cmd: &FirmwareCommand) -> Option<Vec<String>> {
    match cmd {
        FirmwareCommand::Refresh => None,
        FirmwareCommand::RefreshMetadata => {
            Some(vec!["refresh".to_string(), "--force".to_string()])
        }
        FirmwareCommand::InstallUpdates { device_id: None } => {
            Some(vec!["update".to_string(), "-y".to_string(), "--no-reboot-check".to_string()])
        }
        FirmwareCommand::InstallUpdates { device_id: Some(id) } => Some(vec![
            "update".to_string(),
            id.clone(),
            "-y".to_string(),
            "--no-reboot-check".to_string(),
        ]),
    }
}

fn parse_fwupdmgr_text(
    cmd: &FirmwareCommand,
    exit_code: Option<i32>,
    stdout: &str,
    stderr: &str,
) -> (Option<String>, bool) {
    if matches!(exit_code, Some(0) | Some(2)) {
        let mentions_reboot = matches!(cmd, FirmwareCommand::InstallUpdates { .. })
            && exit_code == Some(0)
            && (stdout.to_ascii_lowercase().contains("reboot")
                || stdout.to_ascii_lowercase().contains("restart")
                || stderr.to_ascii_lowercase().contains("reboot")
                || stderr.to_ascii_lowercase().contains("restart"));
        (None, mentions_reboot)
    } else {
        let err_msg = if !stderr.trim().is_empty() {
            stderr.trim().to_string()
        } else if !stdout.trim().is_empty() {
            stdout.trim().to_string()
        } else if let Some(code) = exit_code {
            format!("fwupdmgr exited with status {code}")
        } else {
            "fwupdmgr terminated by signal".to_string()
        };
        (Some(err_msg), false)
    }
}

#[cfg(test)]
fn parse_fwupdmgr_output(cmd: &FirmwareCommand, out: &Output) -> (Option<String>, bool) {
    parse_fwupdmgr_text(
        cmd,
        out.status.code(),
        &String::from_utf8_lossy(&out.stdout),
        &String::from_utf8_lossy(&out.stderr),
    )
}

fn decode_props_refs(val: &Value) -> Option<Vec<(&str, &Value)>> {
    let Value::Array { elem_sig, items } = val else {
        return None;
    };
    if elem_sig != "{sv}" {
        return None;
    }
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Value::DictEntry(key, val) = item else {
            return None;
        };
        let Value::String(k) = key.as_ref() else {
            return None;
        };
        out.push((k.as_str(), val.as_ref()));
    }
    Some(out)
}

fn decode_dict_sv(val: &Value) -> Result<HashMap<String, Value>, DbusError> {
    let Value::Array { elem_sig, items } = val else {
        return Err(DbusError::Wire(WireError::InvalidSignature(
            "expected dictionary (a{sv})".to_string(),
        )));
    };
    if elem_sig != "{sv}" {
        return Err(DbusError::Wire(WireError::InvalidSignature(format!(
            "expected dictionary element signature {{sv}}, got {elem_sig}"
        ))));
    }
    let mut dict = HashMap::with_capacity(items.len());
    for item in items {
        let Value::DictEntry(key, val) = item else {
            return Err(DbusError::Wire(WireError::InvalidSignature(
                "expected DictEntry in a{sv}".to_string(),
            )));
        };
        let Value::String(key_str) = key.as_ref() else {
            return Err(DbusError::Wire(WireError::InvalidSignature(
                "expected String key in a{sv}".to_string(),
            )));
        };
        dict.insert(key_str.clone(), val.as_ref().clone());
    }
    Ok(dict)
}

fn decode_aa_sv_reply(msg: &Message) -> Result<Vec<HashMap<String, Value>>, DbusError> {
    let [Value::Array { elem_sig, items }] = msg.body() else {
        return Err(DbusError::Wire(WireError::InvalidSignature(
            "expected array of dictionaries (aa{sv})".to_string(),
        )));
    };
    if elem_sig != "a{sv}" {
        return Err(DbusError::Wire(WireError::InvalidSignature(format!(
            "expected array element signature a{{sv}}, got {elem_sig}"
        ))));
    }
    items.iter().map(decode_dict_sv).collect()
}

#[derive(Debug)]
pub(super) enum FwupdAction {
    Command(FirmwareCommand),
    MatchRuleReply(CallResult),
    Signal(Arc<Message>),
    Disconnected,
    Stop,
}

impl ModelAction for FwupdAction {}

/// Lazy `org.freedesktop.fwupd` signal subscription model.
#[derive(Default)]
pub(super) struct FwupdModel {
    subscribed: bool,
}

impl Model for FwupdModel {
    type State = SessionState;
    type Action = FwupdAction;
    const START: Option<Self::Action> = None;
    const STOP: Option<Self::Action> = Some(FwupdAction::Stop);

    fn process(
        &mut self,
        state: &mut SessionState,
        action: Self::Action,
        dispatcher: &mut Dispatcher<SessionState>,
    ) -> Result<(), ModelFailure> {
        match action {
            FwupdAction::Command(cmd) => {
                self.handle_command(state, state.system_conn_id(), dispatcher, cmd);
            }
            FwupdAction::MatchRuleReply(result) => {
                self.handle_match_reply(result);
            }
            FwupdAction::Signal(msg) => {
                self.handle_signal(state, &msg);
            }
            FwupdAction::Disconnected => {
                self.handle_disconnect();
            }
            FwupdAction::Stop => {}
        }
        Ok(())
    }
}

impl FwupdModel {
    pub(super) fn handle_command(
        &mut self,
        state: &SessionState,
        conn_id: Option<DbusConnectionId<SessionState>>,
        dispatcher: &mut Dispatcher<SessionState>,
        cmd: FirmwareCommand,
    ) {
        if !self.subscribed {
            if let Some(conn_id) = conn_id {
                self.subscribed = true;
                dispatcher.dispatch_to(
                    conn_id,
                    DbusAction::Call {
                        msg: bus::add_match(MATCH_FWUPD_PROPS),
                        fds: Vec::new(),
                        timeout: DBUS_CALL_TIMEOUT,
                        dispatch_to: Redispatcher::to::<FwupdModel>(FwupdAction::MatchRuleReply),
                    },
                );
            }
        }
        spawn_fwupd_command(Arc::clone(&state.snapshot), state.wakeup_write_fd.clone(), cmd);
    }

    pub(super) fn handle_match_reply(&mut self, result: CallResult) {
        if let Err(err) = result {
            log::debug!("fwupd PropertiesChanged match rule failed: {err}");
        }
    }

    pub(super) fn handle_signal(&self, state: &SessionState, msg: &Message) {
        if msg.kind != MessageType::Signal
            || msg.path() != Some(FWUPD_PATH)
            || msg.interface() != Some(DBUS_PROPS_IFACE)
            || msg.member() != Some("PropertiesChanged")
        {
            return;
        }
        let [Value::String(iface), changed_val, ..] = msg.body() else {
            return;
        };
        if iface != FWUPD_IFACE {
            return;
        }
        let Some(changed_props) = decode_props_refs(changed_val) else {
            return;
        };
        update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
            apply_fwupd_properties(&mut snap.firmware, changed_props)
        });
    }

    pub(super) fn handle_disconnect(&mut self) {
        self.subscribed = false;
    }
}

/// Spawns a detached worker thread (`"tema-fwupd-op"`) to execute a firmware command
/// without blocking the D-Bus runtime loop or `DbusRuntime::drop()`.
pub(super) fn spawn_fwupd_command(
    snapshot: SharedDbusSnapshot,
    wakeup_fd: Option<Arc<OwnedFd>>,
    cmd: FirmwareCommand,
) {
    let started = {
        let mut guard = snapshot
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.firmware.busy {
            false
        } else {
            let snap = Arc::make_mut(&mut *guard);
            snap.firmware.busy = true;
            snap.firmware.last_error = None;
            snap.firmware.percentage = 0;
            snap.firmware.status_label.clear();
            true
        }
    };
    if !started {
        return;
    }
    notify_wakeup(wakeup_fd.as_deref());

    let snap_bg = Arc::clone(&snapshot);
    let wake_bg = wakeup_fd.clone();
    if let Err(err) = thread::Builder::new()
        .name("tema-fwupd-op".to_string())
        .spawn(move || {
            execute_fwupd_command(&snap_bg, wake_bg.as_deref(), cmd);
        })
    {
        log::warn!("failed to spawn tema-fwupd-op thread: {err}");
        update_snapshot(&snapshot, wakeup_fd.as_deref(), |snap| {
            snap.firmware.busy = false;
            snap.firmware.percentage = 0;
            snap.firmware.status_label.clear();
            true
        });
    }
}

fn is_ignorable_get_upgrades_error(err: &DbusError) -> bool {
    if let DbusError::RemoteError { name, .. } = err {
        return name.ends_with(".NothingToDo") || name.ends_with(".NotSupported");
    }
    false
}

fn fetch_fwupd_devices(client: &mut BlockingClient) -> Result<Vec<FirmwareDevice>, String> {
    let msg = Message::method_call(FWUPD_DEST, FWUPD_PATH, FWUPD_IFACE, "GetDevices");
    let reply = client
        .call(msg, &[], FWUPD_DBUS_TIMEOUT)
        .map_err(|err| format!("fwupd GetDevices failed: {err}"))?;
    let dicts = decode_aa_sv_reply(&reply.msg)
        .map_err(|err| format!("fwupd GetDevices deserialize failed: {err}"))?;

    Ok(dicts.iter().filter_map(parse_fwupd_device).collect())
}

fn apply_fwupd_devices_error(
    snapshot: &SharedDbusSnapshot,
    wakeup_fd: Option<&OwnedFd>,
    cmd: &FirmwareCommand,
    op_error: Option<String>,
    cmd_mentions_reboot: bool,
    dbus_error: String,
) {
    update_snapshot(snapshot, wakeup_fd, |snap| {
        snap.firmware.initialized = true;
        snap.firmware.busy = false;
        snap.firmware.percentage = 0;
        snap.firmware.status_label.clear();
        if matches!(cmd, FirmwareCommand::Refresh) {
            snap.firmware.available = false;
            snap.firmware.last_error = Some(dbus_error);
        } else {
            snap.firmware.reboot_required |= cmd_mentions_reboot;
            snap.firmware.last_error = op_error.or(Some(dbus_error));
        }
        true
    });
}

fn query_pending_reboot(client: &mut BlockingClient) -> bool {
    let msg = Message::property_get(FWUPD_DEST, FWUPD_PATH, FWUPD_IFACE, "PendingReboot");
    let Ok(reply) = client.call(msg, &[], FWUPD_DBUS_TIMEOUT) else {
        return false;
    };
    match reply.msg.body() {
        [val] => matches!(unwrap_variant(val), Value::Boolean(true)),
        _ => false,
    }
}

pub(super) fn execute_fwupd_command(
    snapshot: &SharedDbusSnapshot,
    wakeup_fd: Option<&OwnedFd>,
    cmd: FirmwareCommand,
) {
    let mut op_error: Option<String> = None;
    let mut cmd_mentions_reboot = false;

    if let Some(args) = build_fwupdmgr_args(&cmd) {
        let args_refs: Vec<&str> = args.iter().map(String::as_str).collect();
        match crate::network::run_command_with_timeout_code(
            "fwupdmgr",
            &args_refs,
            FWUPDMGR_TIMEOUT,
        ) {
            Ok((exit_code, stdout, stderr)) => {
                let (err, mentions_reboot) = parse_fwupdmgr_text(&cmd, exit_code, &stdout, &stderr);
                op_error = err;
                cmd_mentions_reboot = mentions_reboot;
            }
            Err(err) => {
                op_error = Some(err);
            }
        }
    }

    let mut client = match BlockingClient::connect_system(FWUPD_DBUS_TIMEOUT) {
        Ok(client) => client,
        Err(err) => {
            log::debug!("fwupd system D-Bus unavailable: {err}");
            apply_fwupd_devices_error(
                snapshot,
                wakeup_fd,
                &cmd,
                op_error,
                cmd_mentions_reboot,
                format!("fwupd system D-Bus unavailable: {err}"),
            );
            return;
        }
    };

    execute_fwupd_with_client(
        &mut client,
        snapshot,
        wakeup_fd,
        &cmd,
        op_error,
        cmd_mentions_reboot,
    );
}

fn execute_fwupd_with_client(
    client: &mut BlockingClient,
    snapshot: &SharedDbusSnapshot,
    wakeup_fd: Option<&OwnedFd>,
    cmd: &FirmwareCommand,
    op_error: Option<String>,
    cmd_mentions_reboot: bool,
) {
    let mut devices = match fetch_fwupd_devices(client) {
        Ok(devices) => devices,
        Err(err) => {
            log::debug!("{err}");
            apply_fwupd_devices_error(snapshot, wakeup_fd, cmd, op_error, cmd_mentions_reboot, err);
            return;
        }
    };

    for device in &mut devices {
        if !device.updatable {
            continue;
        }
        let msg = Message::method_call(FWUPD_DEST, FWUPD_PATH, FWUPD_IFACE, "GetUpgrades")
            .arg(device.device_id.as_str());
        match client.call(msg, &[], FWUPD_DBUS_TIMEOUT) {
            Ok(reply) => {
                if let Ok(dicts) = decode_aa_sv_reply(&reply.msg) {
                    device.available_update = dicts.iter().find_map(parse_fwupd_release);
                }
            }
            Err(err) => {
                if !is_ignorable_get_upgrades_error(&err) {
                    log::debug!("fwupd GetUpgrades for {} failed: {err}", device.device_id);
                }
            }
        }
    }

    let pending_reboot = query_pending_reboot(client);

    update_snapshot(snapshot, wakeup_fd, |snap| {
        let reboot_required =
            pending_reboot || devices.iter().any(|d| d.needs_reboot) || cmd_mentions_reboot;
        snap.firmware.initialized = true;
        snap.firmware.available = true;
        snap.firmware.busy = false;
        snap.firmware.percentage = 0;
        snap.firmware.status_label.clear();
        snap.firmware.devices = devices;
        snap.firmware.reboot_required = reboot_required;
        snap.firmware.last_error = op_error;
        true
    });
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::dbus::create_wakeup_pipe,
        std::os::{
            fd::{AsRawFd, FromRawFd},
            unix::process::ExitStatusExt,
        },
    };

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

    fn str_var(s: &str) -> Value {
        Value::Variant(Box::new(Value::String(s.to_string())))
    }

    #[test]
    fn parse_device_and_release_extract_flags_and_versions() {
        let flags = FWUPD_DEVICE_FLAG_UPDATABLE;
        let device_dict = HashMap::from([
            ("DeviceId".to_string(), str_var("abc123")),
            ("Name".to_string(), str_var("System Firmware")),
            ("Vendor".to_string(), str_var("Framework")),
            ("Version".to_string(), str_var("03.05")),
            ("Flags".to_string(), Value::Variant(Box::new(Value::Uint64(flags)))),
            ("UpdateState".to_string(), Value::Variant(Box::new(Value::Uint32(4u32)))),
        ]);

        let parsed = parse_fwupd_device(&device_dict).expect("valid device should parse");
        assert_eq!(
            parsed,
            FirmwareDevice {
                device_id: "abc123".to_string(),
                name: "System Firmware".to_string(),
                vendor: "Framework".to_string(),
                current_version: "03.05".to_string(),
                updatable: true,
                needs_reboot: true,
                available_update: None,
            }
        );

        // Missing DeviceId or Name filters out the entry.
        let missing_name = HashMap::from([("DeviceId".to_string(), str_var("abc123"))]);
        assert_eq!(parse_fwupd_device(&missing_name), None);
        let missing_id = HashMap::from([("Name".to_string(), str_var("BIOS"))]);
        assert_eq!(parse_fwupd_device(&missing_id), None);

        // Release prefers Summary and falls back to Description.
        let rel_summary = HashMap::from([
            ("Version".to_string(), str_var("03.06")),
            ("Summary".to_string(), str_var("Security fixes")),
            ("Description".to_string(), str_var("Long description")),
        ]);
        assert_eq!(
            parse_fwupd_release(&rel_summary),
            Some(FirmwareRelease {
                version: "03.06".to_string(),
                summary: "Security fixes".to_string(),
            })
        );

        let rel_desc = HashMap::from([
            ("Version".to_string(), str_var("03.07")),
            ("Description".to_string(), str_var("Fallback description")),
        ]);
        assert_eq!(
            parse_fwupd_release(&rel_desc),
            Some(FirmwareRelease {
                version: "03.07".to_string(),
                summary: "Fallback description".to_string(),
            })
        );

        let rel_missing_ver = HashMap::from([("Summary".to_string(), str_var("No version"))]);
        assert_eq!(parse_fwupd_release(&rel_missing_ver), None);
    }

    #[test]
    fn parse_device_needs_reboot_uses_update_state_not_capability_flag() {
        let capability_only = HashMap::from([
            ("DeviceId".to_string(), str_var("uefi-cap")),
            ("Name".to_string(), str_var("System Firmware")),
            (
                "Flags".to_string(),
                Value::Variant(Box::new(Value::Uint64(FWUPD_DEVICE_FLAG_UPDATABLE | (1u64 << 8)))),
            ),
        ]);
        let parsed = parse_fwupd_device(&capability_only).expect("valid device should parse");
        assert!(parsed.updatable);
        assert!(!parsed.needs_reboot);

        let non_reboot_state = HashMap::from([
            ("DeviceId".to_string(), str_var("uefi-success")),
            ("Name".to_string(), str_var("System Firmware")),
            ("Flags".to_string(), Value::Variant(Box::new(Value::Uint64(1u64 << 8)))),
            ("UpdateState".to_string(), Value::Variant(Box::new(Value::Uint32(2u32)))),
        ]);
        let parsed = parse_fwupd_device(&non_reboot_state).expect("valid device should parse");
        assert!(!parsed.needs_reboot);

        let needs_reboot_u64 = HashMap::from([
            ("DeviceId".to_string(), str_var("uefi-reboot")),
            ("Name".to_string(), str_var("System Firmware")),
            ("UpdateState".to_string(), Value::Variant(Box::new(Value::Uint64(4u64)))),
        ]);
        let parsed = parse_fwupd_device(&needs_reboot_u64).expect("valid device should parse");
        assert!(parsed.needs_reboot);
    }

    #[test]
    fn fwupd_status_label_covers_codes_11_to_14() {
        assert_eq!(fwupd_status_label(11), "Waiting for authentication");
        assert_eq!(fwupd_status_label(12), "Device busy");
        assert_eq!(fwupd_status_label(13), "Shutting down");
        assert_eq!(fwupd_status_label(14), "Waiting for user");
        assert_eq!(fwupd_status_label(15), "Working");
    }

    #[test]
    fn build_fwupdmgr_args_always_includes_no_reboot_check() {
        assert_eq!(build_fwupdmgr_args(&FirmwareCommand::Refresh), None);
        assert_eq!(
            build_fwupdmgr_args(&FirmwareCommand::RefreshMetadata),
            Some(vec!["refresh".to_string(), "--force".to_string()])
        );
        assert_eq!(
            build_fwupdmgr_args(&FirmwareCommand::InstallUpdates { device_id: None }),
            Some(vec!["update".to_string(), "-y".to_string(), "--no-reboot-check".to_string(),])
        );
        assert_eq!(
            build_fwupdmgr_args(&FirmwareCommand::InstallUpdates {
                device_id: Some("dev-42".to_string()),
            }),
            Some(vec![
                "update".to_string(),
                "dev-42".to_string(),
                "-y".to_string(),
                "--no-reboot-check".to_string(),
            ])
        );
    }

    #[test]
    fn apply_fwupd_properties_updates_percentage_and_status() {
        let mut state = FirmwareState::default();
        let v_pct = Value::Variant(Box::new(Value::Uint32(65u32)));
        let v_status = Value::Variant(Box::new(Value::Uint32(5u32)));
        assert!(apply_fwupd_properties(
            &mut state,
            [("Percentage", &v_pct), ("Status", &v_status)]
        ));
        assert_eq!(state.percentage, 65);
        assert_eq!(state.status_label, "Writing");

        // Re-applying identical values returns false.
        assert!(!apply_fwupd_properties(
            &mut state,
            [("Percentage", &v_pct), ("Status", &v_status)]
        ));

        // Percentage clamps to 100 and unknown status maps to "Working".
        let v_over = Value::Variant(Box::new(Value::Uint32(140u32)));
        let v_unknown = Value::Variant(Box::new(Value::Uint32(99u32)));
        assert!(apply_fwupd_properties(
            &mut state,
            [("Percentage", &v_over), ("Status", &v_unknown)]
        ));
        assert_eq!(state.percentage, 100);
        assert_eq!(state.status_label, "Working");

        // Status 0 clears label.
        let v_idle_zero = Value::Variant(Box::new(Value::Uint32(0u32)));
        assert!(apply_fwupd_properties(&mut state, [("Status", &v_idle_zero)]));
        assert_eq!(state.status_label, "");
    }

    #[test]
    fn fwupdmgr_output_handles_exit_codes_and_reboot_mentions() {
        let make_out = |code: i32, stdout: &str, stderr: &str| Output {
            status: std::process::ExitStatus::from_raw(code << 8),
            stdout: stdout.as_bytes().to_vec(),
            stderr: stderr.as_bytes().to_vec(),
        };

        let install_all = FirmwareCommand::InstallUpdates { device_id: None };
        let (err, reboot) =
            parse_fwupdmgr_output(&install_all, &make_out(0, "Restart required to apply", ""));
        assert_eq!(err, None);
        assert!(reboot);

        // Exit code 2 ("nothing to do") is non-fatal and does not trigger reboot banner.
        let (err, reboot) =
            parse_fwupdmgr_output(&install_all, &make_out(2, "No upgrades available", ""));
        assert_eq!(err, None);
        assert!(!reboot);

        // Non-zero exit (other than 2) captures trimmed stderr.
        let (err, reboot) = parse_fwupdmgr_output(
            &install_all,
            &make_out(1, "", "  Polkit authorization failed \n"),
        );
        assert_eq!(err.as_deref(), Some("Polkit authorization failed"));
        assert!(!reboot);
    }

    #[test]
    fn parse_fwupdmgr_text_handles_success_nothing_to_do_reboot_and_errors() {
        let install_all = FirmwareCommand::InstallUpdates { device_id: None };
        let refresh_meta = FirmwareCommand::RefreshMetadata;

        // Exit 0 on InstallUpdates detects reboot/restart in stdout or stderr.
        assert_eq!(
            parse_fwupdmgr_text(
                &install_all,
                Some(0),
                "Successfully installed; reboot required",
                ""
            ),
            (None, true)
        );
        assert_eq!(
            parse_fwupdmgr_text(&install_all, Some(0), "", "Please restart your system"),
            (None, true)
        );
        // RefreshMetadata never sets reboot_required even if output mentions reboot.
        assert_eq!(
            parse_fwupdmgr_text(&refresh_meta, Some(0), "Metadata updated (no reboot)", ""),
            (None, false)
        );
        // Exit code 2 ("nothing to do") is non-fatal and does not request reboot.
        assert_eq!(
            parse_fwupdmgr_text(&install_all, Some(2), "Devices already up to date; reboot", ""),
            (None, false)
        );
        // Non-zero exit falls back from stderr -> stdout -> numeric status -> signal.
        assert_eq!(
            parse_fwupdmgr_text(&install_all, Some(1), "stdout msg", "  stderr err \n"),
            (Some("stderr err".to_string()), false)
        );
        assert_eq!(
            parse_fwupdmgr_text(&install_all, Some(3), "  stdout err \n", "   "),
            (Some("stdout err".to_string()), false)
        );
        assert_eq!(
            parse_fwupdmgr_text(&install_all, Some(127), "", ""),
            (Some("fwupdmgr exited with status 127".to_string()), false)
        );
        assert_eq!(
            parse_fwupdmgr_text(&install_all, None, "", ""),
            (Some("fwupdmgr terminated by signal".to_string()), false)
        );
    }

    #[test]
    fn get_devices_error_resets_busy_and_preserves_op_error_and_reboot() {
        use crate::dbus::{new_shared_snapshot, with_snapshot_mut_for_test, DbusSnapshot};
        let snapshot = new_shared_snapshot(DbusSnapshot::default());
        with_snapshot_mut_for_test(&snapshot, |snap| {
            snap.firmware.available = true;
            snap.firmware.busy = true;
            snap.firmware.percentage = 75;
            snap.firmware.status_label = "Writing".to_string();
        });
        let (read_fd, write_fd) = create_wakeup_pipe().unwrap();

        apply_fwupd_devices_error(
            &snapshot,
            Some(&write_fd),
            &FirmwareCommand::InstallUpdates { device_id: None },
            Some("fwupdmgr failed: not found".to_string()),
            true,
            "fwupd GetDevices failed: ServiceUnknown".to_string(),
        );

        let snap = snapshot.lock().unwrap();
        assert!(snap.firmware.initialized);
        assert!(!snap.firmware.busy);
        assert_eq!(snap.firmware.percentage, 0);
        assert!(snap.firmware.status_label.is_empty());
        assert!(snap.firmware.reboot_required);
        assert_eq!(snap.firmware.last_error.as_deref(), Some("fwupdmgr failed: not found"));
        assert!(drain_fd(&read_fd) > 0);
    }

    #[test]
    fn spawn_fwupd_command_ignores_overlapping_calls_when_busy() {
        use crate::dbus::{new_shared_snapshot, with_snapshot_mut_for_test, DbusSnapshot};
        let snapshot = new_shared_snapshot(DbusSnapshot::default());
        with_snapshot_mut_for_test(&snapshot, |snap| {
            snap.firmware.busy = true;
        });
        let (read_fd, write_fd) = create_wakeup_pipe().unwrap();
        let write_arc = Arc::new(unsafe { OwnedFd::from_raw_fd(write_fd.as_raw_fd()) });
        std::mem::forget(write_fd);

        spawn_fwupd_command(Arc::clone(&snapshot), Some(write_arc), FirmwareCommand::Refresh);
        assert_eq!(drain_fd(&read_fd), 0);
        assert!(snapshot.lock().unwrap().firmware.busy);
        assert!(!snapshot.lock().unwrap().firmware.initialized);
    }

    #[test]
    fn fwupd_manager_subscribes_lazily_handles_signal_and_resets_on_disconnect() {
        use crate::dbus::{new_shared_snapshot, with_snapshot_mut_for_test, DbusSnapshot};
        let (read_fd, write_fd) = create_wakeup_pipe().unwrap();
        let state = SessionState::new_for_test(
            new_shared_snapshot(DbusSnapshot::default()),
            Some(Arc::new(write_fd)),
        );
        // Mark busy so handle_command tests lazy AddMatch without spawning a background bus probe.
        with_snapshot_mut_for_test(&state.snapshot, |snap| {
            snap.firmware.busy = true;
        });
        let conn_id = DbusConnectionId::new(2);
        let mut dispatcher = Dispatcher::default();
        let mut mgr = FwupdModel::default();

        mgr.handle_command(&state, Some(conn_id), &mut dispatcher, FirmwareCommand::Refresh);
        let actions = dispatcher.test_take_actions_for::<DbusAction, _>(conn_id);
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            DbusAction::Call { msg, .. } => {
                assert_eq!(msg.interface(), Some("org.freedesktop.DBus"));
                assert_eq!(msg.member(), Some("AddMatch"));
                assert_eq!(msg.body(), &[Value::String(MATCH_FWUPD_PROPS.to_string())]);
            }
            _ => panic!("unexpected DbusAction"),
        }

        // Second command while subscribed does not re-issue AddMatch.
        mgr.handle_command(&state, Some(conn_id), &mut dispatcher, FirmwareCommand::Refresh);
        assert!(dispatcher
            .test_take_actions_for::<DbusAction, _>(conn_id)
            .is_empty());

        // PropertiesChanged on org.freedesktop.fwupd updates percentage & status_label.
        let sig = Message::signal(FWUPD_PATH, DBUS_PROPS_IFACE, "PropertiesChanged")
            .with_sender(":1.55")
            .arg(FWUPD_IFACE)
            .arg(Value::dict_sv(vec![
                ("Percentage".to_string(), Value::Uint32(42)),
                ("Status".to_string(), Value::Uint32(8)),
            ]))
            .arg(Value::string_array(Vec::new()));
        mgr.handle_signal(&state, &sig);
        assert!(drain_fd(&read_fd) > 0);
        {
            let snap = state.snapshot.lock().unwrap();
            assert_eq!(snap.firmware.percentage, 42);
            assert_eq!(snap.firmware.status_label, "Downloading");
        }

        // PropertiesChanged for a different interface is ignored.
        let other_sig = Message::signal(FWUPD_PATH, DBUS_PROPS_IFACE, "PropertiesChanged")
            .with_sender(":1.55")
            .arg("org.example.Other")
            .arg(Value::dict_sv(vec![("Percentage".to_string(), Value::Uint32(99))]))
            .arg(Value::string_array(Vec::new()));
        mgr.handle_signal(&state, &other_sig);
        assert_eq!(drain_fd(&read_fd), 0);
        assert_eq!(state.snapshot.lock().unwrap().firmware.percentage, 42);

        // Disconnect resets subscribed so the next command re-installs AddMatch.
        mgr.handle_disconnect();
        mgr.handle_command(&state, Some(conn_id), &mut dispatcher, FirmwareCommand::Refresh);
        assert_eq!(
            dispatcher
                .test_take_actions_for::<DbusAction, _>(conn_id)
                .len(),
            1
        );
    }

    #[test]
    fn execute_fwupd_with_client_populates_devices_upgrades_and_pending_reboot() {
        use {
            std::{
                collections::VecDeque,
                io::{Read, Write},
                os::unix::net::UnixStream,
            },
            tema_dbus::handshake::HandshakeResult,
        };

        fn read_frame(stream: &mut UnixStream) -> Message {
            let mut hdr = [0u8; 16];
            stream.read_exact(&mut hdr).unwrap();
            let frame_len = Message::peek_frame_len(&hdr).unwrap().unwrap();
            let mut frame = vec![0u8; frame_len];
            frame[..16].copy_from_slice(&hdr);
            stream.read_exact(&mut frame[16..]).unwrap();
            Message::decode(&frame).unwrap().0
        }

        let (client_stream, mut peer_stream) = UnixStream::pair().unwrap();
        peer_stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut client = BlockingClient::from_handshake(HandshakeResult {
            stream: client_stream,
            unique_name: ":1.77".to_string(),
            unix_fds_supported: false,
            buffered_bytes: Vec::new(),
            buffered_fds: VecDeque::new(),
        });

        let server = thread::spawn(move || {
            let req = read_frame(&mut peer_stream);
            assert_eq!(req.member(), Some("GetDevices"));
            let devices_val = Value::Array {
                elem_sig: "a{sv}".to_string(),
                items: vec![
                    Value::dict_sv(vec![
                        ("DeviceId".to_string(), Value::String("dev-1".to_string())),
                        ("Name".to_string(), Value::String("UEFI BIOS".to_string())),
                        ("Vendor".to_string(), Value::String("Framework".to_string())),
                        ("Version".to_string(), Value::String("03.05".to_string())),
                        ("Flags".to_string(), Value::Uint64(FWUPD_DEVICE_FLAG_UPDATABLE)),
                        ("UpdateState".to_string(), Value::Uint32(2)),
                    ]),
                    Value::dict_sv(vec![
                        ("DeviceId".to_string(), Value::String("dev-2".to_string())),
                        ("Name".to_string(), Value::String("NVMe SSD".to_string())),
                        ("Flags".to_string(), Value::Uint64(FWUPD_DEVICE_FLAG_UPDATABLE)),
                    ]),
                ],
            };
            peer_stream
                .write_all(
                    &Message::method_return(req.serial, req.sender)
                        .arg(devices_val)
                        .encode()
                        .unwrap(),
                )
                .unwrap();

            let req = read_frame(&mut peer_stream);
            assert_eq!(req.member(), Some("GetUpgrades"));
            assert_eq!(req.body(), &[Value::String("dev-1".to_string())]);
            let upgrades_val = Value::Array {
                elem_sig: "a{sv}".to_string(),
                items: vec![Value::dict_sv(vec![
                    ("Version".to_string(), Value::String("03.06".to_string())),
                    ("Summary".to_string(), Value::String("Security update".to_string())),
                ])],
            };
            peer_stream
                .write_all(
                    &Message::method_return(req.serial, req.sender)
                        .arg(upgrades_val)
                        .encode()
                        .unwrap(),
                )
                .unwrap();

            let req = read_frame(&mut peer_stream);
            assert_eq!(req.member(), Some("GetUpgrades"));
            assert_eq!(req.body(), &[Value::String("dev-2".to_string())]);
            peer_stream
                .write_all(
                    &Message::error(req.serial, "org.freedesktop.fwupd.NothingToDo", req.sender)
                        .arg("No updates available")
                        .encode()
                        .unwrap(),
                )
                .unwrap();

            let req = read_frame(&mut peer_stream);
            assert_eq!(req.interface(), Some(DBUS_PROPS_IFACE));
            assert_eq!(req.member(), Some("Get"));
            peer_stream
                .write_all(
                    &Message::method_return(req.serial, req.sender)
                        .arg(Value::Variant(Box::new(Value::Boolean(true))))
                        .encode()
                        .unwrap(),
                )
                .unwrap();
        });

        use crate::dbus::{new_shared_snapshot, DbusSnapshot};
        let snapshot = new_shared_snapshot(DbusSnapshot::default());
        let (read_fd, write_fd) = create_wakeup_pipe().unwrap();
        execute_fwupd_with_client(
            &mut client,
            &snapshot,
            Some(&write_fd),
            &FirmwareCommand::Refresh,
            None,
            false,
        );
        server.join().unwrap();

        assert!(drain_fd(&read_fd) > 0);
        let snap = snapshot.lock().unwrap();
        assert!(snap.firmware.initialized);
        assert!(snap.firmware.available);
        assert!(!snap.firmware.busy);
        assert!(snap.firmware.reboot_required);
        assert_eq!(snap.firmware.last_error, None);
        assert_eq!(snap.firmware.devices.len(), 2);
        assert_eq!(
            snap.firmware.devices[0].available_update,
            Some(FirmwareRelease {
                version: "03.06".to_string(),
                summary: "Security update".to_string(),
            })
        );
        assert_eq!(snap.firmware.devices[1].available_update, None);
    }
}
