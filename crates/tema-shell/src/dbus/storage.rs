use std::{collections::VecDeque, sync::Arc};

use {
    tema_dbus::{
        bus,
        connection::{CallResult, DbusAction, DbusConnectionId},
        wire::{Message, MessageType, Value, WireError},
        DbusError,
    },
    tema_runner::{Dispatcher, Model, ModelAction, ModelFailure, Redispatcher},
};

use {
    super::{
        session_worker::{SessionState, DBUS_CALL_TIMEOUT, DBUS_INTERACTIVE_TIMEOUT},
        update_snapshot,
    },
    crate::storage::{
        assemble_removable_storage, decode_udisks_mount_points, RawUdisksBlock, RawUdisksDrive,
        RemovableDrive, RemovableVolume, StorageCommand, StorageFeedbackKind, StorageOpFeedback,
        VolumeKind,
    },
};

const UDISKS_DEST: &str = "org.freedesktop.UDisks2";
const UDISKS_ROOT_PATH: &str = "/org/freedesktop/UDisks2";
const UDISKS_PATH_PREFIX: &str = "/org/freedesktop/UDisks2/";
const PROPERTIES_IFACE: &str = "org.freedesktop.DBus.Properties";
const IFACE_DRIVE: &str = "org.freedesktop.UDisks2.Drive";
const IFACE_BLOCK: &str = "org.freedesktop.UDisks2.Block";
const IFACE_FILESYSTEM: &str = "org.freedesktop.UDisks2.Filesystem";
const IFACE_ENCRYPTED: &str = "org.freedesktop.UDisks2.Encrypted";

const MATCH_INTERFACES_ADDED: &str = "type='signal',sender='org.freedesktop.UDisks2',path='/org/freedesktop/UDisks2',interface='org.freedesktop.DBus.ObjectManager',member='InterfacesAdded'";
const MATCH_INTERFACES_REMOVED: &str = "type='signal',sender='org.freedesktop.UDisks2',path='/org/freedesktop/UDisks2',interface='org.freedesktop.DBus.ObjectManager',member='InterfacesRemoved'";
const MATCH_DRIVE_PROPS_CHANGED: &str = "type='signal',sender='org.freedesktop.UDisks2',interface='org.freedesktop.DBus.Properties',member='PropertiesChanged',arg0='org.freedesktop.UDisks2.Drive'";
const MATCH_BLOCK_PROPS_CHANGED: &str = "type='signal',sender='org.freedesktop.UDisks2',interface='org.freedesktop.DBus.Properties',member='PropertiesChanged',arg0='org.freedesktop.UDisks2.Block'";
const MATCH_FILESYSTEM_PROPS_CHANGED: &str = "type='signal',sender='org.freedesktop.UDisks2',interface='org.freedesktop.DBus.Properties',member='PropertiesChanged',arg0='org.freedesktop.UDisks2.Filesystem'";
const MATCH_ENCRYPTED_PROPS_CHANGED: &str = "type='signal',sender='org.freedesktop.UDisks2',interface='org.freedesktop.DBus.Properties',member='PropertiesChanged',arg0='org.freedesktop.UDisks2.Encrypted'";

#[derive(Clone, Debug)]
pub(super) struct PowerOffChain {
    drive_path: String,
    drive_name: String,
    unmount_targets: VecDeque<(String, String)>,
    lock_targets: VecDeque<(String, String)>,
    power_method: Option<&'static str>,
}

#[derive(Debug)]
pub(super) enum StorageAction {
    Start,
    Command(StorageCommand),
    Signal(Arc<Message>),
    MatchRuleReply(CallResult),
    GetManagedObjectsReply(CallResult),
    MountReply {
        object_path: String,
        drive_path: String,
        label: String,
        open_after: bool,
        result: CallResult,
    },
    UnmountReply {
        object_path: String,
        label: String,
        result: CallResult,
    },
    UnlockReply {
        object_path: String,
        drive_path: String,
        label: String,
        mount_after: bool,
        open_after: bool,
        result: CallResult,
    },
    UnlockMountReply {
        object_path: String,
        cleartext_path: String,
        drive_path: String,
        label: String,
        open_after: bool,
        result: CallResult,
    },
    PowerOffUnmountReply {
        vol_path: String,
        target_name: String,
        chain: PowerOffChain,
        result: CallResult,
    },
    PowerOffLockReply {
        vol_path: String,
        target_name: String,
        chain: PowerOffChain,
        result: CallResult,
    },
    PowerOffDriveReply {
        chain: PowerOffChain,
        result: CallResult,
    },
    Stop,
}

impl ModelAction for StorageAction {}

fn unwrap_variant(mut v: &Value) -> &Value {
    while let Value::Variant(inner) = v {
        v = inner.as_ref();
    }
    v
}

fn extract_str(v: &Value) -> Option<String> {
    match unwrap_variant(v) {
        Value::String(s) | Value::ObjectPath(s) => Some(s.clone()),
        _ => None,
    }
}

fn extract_bool(v: &Value) -> Option<bool> {
    match unwrap_variant(v) {
        Value::Boolean(b) => Some(*b),
        _ => None,
    }
}

fn extract_u64(v: &Value) -> Option<u64> {
    match unwrap_variant(v) {
        Value::Uint64(n) => Some(*n),
        Value::Uint32(n) => Some(*n as u64),
        Value::Uint16(n) => Some(*n as u64),
        Value::Byte(n) => Some(*n as u64),
        _ => None,
    }
}

fn extract_bytes(v: &Value) -> Option<Vec<u8>> {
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

fn extract_nul_terminated_str(v: &Value) -> Option<String> {
    let bytes = extract_bytes(v)?;
    let mut slice = bytes.as_slice();
    while let Some(rest) = slice.strip_suffix(&[0]) {
        slice = rest;
    }
    if slice.is_empty() {
        return None;
    }
    Some(String::from_utf8_lossy(slice).into_owned())
}

fn extract_byte_array_vec(v: &Value) -> Vec<Vec<u8>> {
    let Value::Array { elem_sig, items } = unwrap_variant(v) else {
        return Vec::new();
    };
    if elem_sig != "ay" {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        if let Some(bytes) = extract_bytes(item) {
            out.push(bytes);
        }
    }
    out
}

fn contains_busy_phrase(lower: &str) -> bool {
    lower.contains("target is busy")
        || lower.contains("is busy")
        || lower.contains("still in use")
        || lower.contains("device or resource busy")
}

fn is_busy_udisks_error(err: &DbusError) -> bool {
    if let DbusError::RemoteError { name, message } = err {
        if name == "org.freedesktop.UDisks2.Error.DeviceBusy" {
            return true;
        }
        if contains_busy_phrase(&message.to_ascii_lowercase()) {
            return true;
        }
    }
    let text = err.to_string().to_ascii_lowercase();
    text.contains("devicebusy") || contains_busy_phrase(&text)
}

fn is_not_mounted_udisks_error(err: &DbusError) -> bool {
    matches!(
        err,
        DbusError::RemoteError { name, .. }
            if name == "org.freedesktop.UDisks2.Error.NotMounted"
    )
}

fn is_auth_dismissed_udisks_error(err: &DbusError) -> bool {
    matches!(
        err,
        DbusError::RemoteError { name, .. }
            if name == "org.freedesktop.UDisks2.Error.NotAuthorizedDismissed"
    )
}

fn format_udisks_error(err: &DbusError) -> String {
    if let DbusError::RemoteError { message, .. } = err {
        let trimmed = message.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    err.to_string()
}

fn unlock_err_message(err: &DbusError) -> String {
    if is_auth_dismissed_udisks_error(err) {
        "Authentication canceled".to_string()
    } else {
        format_udisks_error(err)
    }
}

pub(super) fn object_path_fallback(path: &str) -> String {
    path.rsplit('/')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(path)
        .to_string()
}

fn classify_lock_error(
    object_path: String,
    target_name: String,
    err: &DbusError,
) -> StorageFeedbackKind {
    let message = format_udisks_error(err);
    if is_busy_udisks_error(err) {
        StorageFeedbackKind::Busy { target_name, message }
    } else {
        StorageFeedbackKind::Error { object_path: Some(object_path), target_name, message }
    }
}

fn volume_context(
    object_path: &str,
    drives: &[RemovableDrive],
    volumes: &[RemovableVolume],
) -> (String, String) {
    let vol = volumes.iter().find(|v| v.object_path == object_path);
    let drive_path = vol.map(|v| v.drive_path.clone()).unwrap_or_default();
    let drive_name = drives
        .iter()
        .find(|d| d.object_path == drive_path)
        .map(|d| d.display_name());
    let label = vol
        .map(|v| v.display_label(drive_name.as_deref()))
        .unwrap_or_else(|| object_path_fallback(object_path));
    (drive_path, label)
}

pub(super) fn storage_command_error_target(
    cmd: &StorageCommand,
    drives: &[RemovableDrive],
    volumes: &[RemovableVolume],
) -> Option<(Option<String>, String)> {
    match cmd {
        StorageCommand::Refresh => None,
        StorageCommand::Mount { object_path, .. }
        | StorageCommand::Unmount { object_path }
        | StorageCommand::Unlock { object_path, .. } => {
            let (_, label) = volume_context(object_path, drives, volumes);
            Some((Some(object_path.clone()), label))
        }
        StorageCommand::PowerOffDrive { drive_path } => {
            let drive_name = drives
                .iter()
                .find(|d| d.object_path == *drive_path)
                .map(|d| d.display_name())
                .unwrap_or_else(|| object_path_fallback(drive_path));
            Some((Some(drive_path.clone()), drive_name))
        }
    }
}

fn empty_options() -> Value {
    Value::dict_sv(Vec::new())
}

fn decode_object_path_reply(msg: &Message) -> Result<String, DbusError> {
    match msg.body.as_slice() {
        [Value::ObjectPath(path)] => Ok(path.clone()),
        _ => Err(DbusError::Wire(WireError::InvalidSignature(
            "expected single object path body argument (o)".to_string(),
        ))),
    }
}

fn parse_managed_objects(
    objects: &bus::ManagedObjects,
) -> (Vec<RemovableDrive>, Vec<RemovableVolume>) {
    let mut raw_drives = Vec::new();
    let mut raw_blocks = Vec::new();

    for (path_str, ifaces) in objects {
        if let Some(props) = ifaces.get(IFACE_DRIVE) {
            raw_drives.push(RawUdisksDrive {
                object_path: path_str.clone(),
                vendor: props
                    .get("Vendor")
                    .and_then(extract_str)
                    .unwrap_or_default(),
                model: props.get("Model").and_then(extract_str).unwrap_or_default(),
                connection_bus: props
                    .get("ConnectionBus")
                    .and_then(extract_str)
                    .unwrap_or_default(),
                removable: props
                    .get("Removable")
                    .and_then(extract_bool)
                    .unwrap_or(false),
                media_removable: props
                    .get("MediaRemovable")
                    .and_then(extract_bool)
                    .unwrap_or(false),
                ejectable: props
                    .get("Ejectable")
                    .and_then(extract_bool)
                    .unwrap_or(false),
                can_power_off: props
                    .get("CanPowerOff")
                    .and_then(extract_bool)
                    .unwrap_or(false),
                optical: props.get("Optical").and_then(extract_bool).unwrap_or(false),
                size_bytes: props.get("Size").and_then(extract_u64).unwrap_or(0),
            });
        }

        if let Some(props) = ifaces.get(IFACE_BLOCK) {
            let fs_props = ifaces.get(IFACE_FILESYSTEM);
            let enc_props = ifaces.get(IFACE_ENCRYPTED);

            let mount_points = fs_props
                .and_then(|p| p.get("MountPoints"))
                .map(|v| decode_udisks_mount_points(&extract_byte_array_vec(v)))
                .unwrap_or_default();
            let cleartext_path = enc_props
                .and_then(|p| p.get("CleartextDevice"))
                .and_then(extract_str)
                .unwrap_or_default();

            raw_blocks.push(RawUdisksBlock {
                object_path: path_str.clone(),
                drive_path: props.get("Drive").and_then(extract_str).unwrap_or_default(),
                crypto_backing_path: props
                    .get("CryptoBackingDevice")
                    .and_then(extract_str)
                    .unwrap_or_default(),
                device_path: props
                    .get("Device")
                    .and_then(extract_nul_terminated_str)
                    .unwrap_or_default(),
                label: props
                    .get("IdLabel")
                    .and_then(extract_str)
                    .unwrap_or_default(),
                uuid: props
                    .get("IdUUID")
                    .and_then(extract_str)
                    .unwrap_or_default(),
                fs_type: props
                    .get("IdType")
                    .and_then(extract_str)
                    .unwrap_or_default(),
                size_bytes: props.get("Size").and_then(extract_u64).unwrap_or(0),
                hint_system: props
                    .get("HintSystem")
                    .and_then(extract_bool)
                    .unwrap_or(false),
                hint_ignore: props
                    .get("HintIgnore")
                    .and_then(extract_bool)
                    .unwrap_or(false),
                has_filesystem: fs_props.is_some(),
                mount_points,
                has_encrypted: enc_props.is_some(),
                cleartext_path,
            });
        }
    }

    assemble_removable_storage(&raw_drives, &raw_blocks)
}

fn is_udisks_signal(msg: &Message) -> bool {
    if msg.kind != MessageType::Signal {
        return false;
    }
    if !msg
        .path()
        .is_some_and(|p| p == UDISKS_ROOT_PATH || p.starts_with(UDISKS_PATH_PREFIX))
    {
        return false;
    }
    match (msg.interface(), msg.member()) {
        (Some(bus::OBJECT_MANAGER_INTERFACE), Some("InterfacesAdded" | "InterfacesRemoved")) => {
            true
        }
        (Some(PROPERTIES_IFACE), Some("PropertiesChanged")) => {
            matches!(
                msg.body().first(),
                Some(Value::String(iface))
                    if matches!(
                        iface.as_str(),
                        IFACE_DRIVE | IFACE_BLOCK | IFACE_FILESYSTEM | IFACE_ENCRYPTED
                    )
            )
        }
        _ => false,
    }
}

fn dispatch_add_match(
    conn_id: DbusConnectionId<SessionState>,
    dispatcher: &mut Dispatcher<SessionState>,
    rule: &str,
) {
    dispatcher.dispatch_to(
        conn_id,
        DbusAction::Call {
            msg: bus::add_match(rule),
            fds: Vec::new(),
            timeout: DBUS_CALL_TIMEOUT,
            dispatch_to: Redispatcher::to::<StorageModel>(StorageAction::MatchRuleReply),
        },
    );
}

#[derive(Default)]
pub(super) struct StorageModel {
    refresh_in_flight: bool,
    refresh_queued: bool,
    in_flight_feedback: Vec<StorageFeedbackKind>,
    queued_feedback: Vec<StorageFeedbackKind>,
    feedback_seq: u64,
}

impl Model for StorageModel {
    type State = SessionState;
    type Action = StorageAction;
    const START: Option<Self::Action> = Some(StorageAction::Start);
    const STOP: Option<Self::Action> = Some(StorageAction::Stop);

    fn process(
        &mut self,
        state: &mut SessionState,
        action: Self::Action,
        dispatcher: &mut Dispatcher<SessionState>,
    ) -> Result<(), ModelFailure> {
        match action {
            StorageAction::Start => {
                self.setup(state, state.system_conn_id(), dispatcher);
            }
            StorageAction::Command(cmd) => {
                self.handle_command(state, state.system_conn_id(), dispatcher, cmd);
            }
            StorageAction::Signal(msg) => {
                if let Some(conn_id) = state.system_conn_id() {
                    self.handle_signal(conn_id, dispatcher, &msg);
                }
            }
            StorageAction::Stop => {}
            other => {
                self.handle_action(state, state.system_conn_id(), dispatcher, other);
            }
        }
        Ok(())
    }
}

impl StorageModel {
    pub(super) fn setup(
        &mut self,
        state: &SessionState,
        conn_id: Option<DbusConnectionId<SessionState>>,
        dispatcher: &mut Dispatcher<SessionState>,
    ) {
        let Some(cid) = conn_id else {
            update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                if !snap.storage.initial_sync_done {
                    snap.storage.initial_sync_done = true;
                    true
                } else {
                    false
                }
            });
            return;
        };

        dispatch_add_match(cid, dispatcher, MATCH_INTERFACES_ADDED);
        dispatch_add_match(cid, dispatcher, MATCH_INTERFACES_REMOVED);
        for rule in [
            MATCH_DRIVE_PROPS_CHANGED,
            MATCH_BLOCK_PROPS_CHANGED,
            MATCH_FILESYSTEM_PROPS_CHANGED,
            MATCH_ENCRYPTED_PROPS_CHANGED,
        ] {
            dispatch_add_match(cid, dispatcher, rule);
        }
        self.request_refresh(cid, dispatcher, None);
    }

    pub(super) fn handle_signal(
        &mut self,
        conn_id: DbusConnectionId<SessionState>,
        dispatcher: &mut Dispatcher<SessionState>,
        msg: &Message,
    ) {
        if is_udisks_signal(msg) {
            self.request_refresh(conn_id, dispatcher, None);
        }
    }

    pub(super) fn handle_command(
        &mut self,
        state: &SessionState,
        conn_id: Option<DbusConnectionId<SessionState>>,
        dispatcher: &mut Dispatcher<SessionState>,
        cmd: StorageCommand,
    ) {
        let (drives, volumes) = state
            .snapshot
            .lock()
            .map(|s| (s.storage.drives.clone(), s.storage.volumes.clone()))
            .unwrap_or_else(|poisoned| {
                let guard = poisoned.into_inner();
                (guard.storage.drives.clone(), guard.storage.volumes.clone())
            });

        let Some(cid) = conn_id else {
            if matches!(cmd, StorageCommand::Refresh) {
                return;
            }
            let Some((err_obj, err_name)) = storage_command_error_target(&cmd, &drives, &volumes)
            else {
                return;
            };
            self.feedback_seq += 1;
            let seq = self.feedback_seq;
            update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                snap.storage.push_feedback(StorageOpFeedback {
                    seq,
                    kind: StorageFeedbackKind::Error {
                        object_path: err_obj,
                        target_name: err_name,
                        message: "System D-Bus unavailable".to_string(),
                    },
                });
                true
            });
            return;
        };

        match cmd {
            StorageCommand::Refresh => {
                self.request_refresh(cid, dispatcher, None);
            }
            StorageCommand::Mount { object_path, open_after } => {
                let (drive_path, label) = volume_context(&object_path, &drives, &volumes);
                let msg = Message::method_call(
                    UDISKS_DEST,
                    object_path.as_str(),
                    IFACE_FILESYSTEM,
                    "Mount",
                )
                .arg(empty_options());
                dispatcher.dispatch_to(
                    cid,
                    DbusAction::Call {
                        msg,
                        fds: Vec::new(),
                        timeout: DBUS_INTERACTIVE_TIMEOUT,
                        dispatch_to: Redispatcher::to::<StorageModel>(move |result| {
                            StorageAction::MountReply {
                                object_path: object_path.clone(),
                                drive_path: drive_path.clone(),
                                label: label.clone(),
                                open_after,
                                result,
                            }
                        }),
                    },
                );
            }
            StorageCommand::Unmount { object_path } => {
                let (_drive_path, label) = volume_context(&object_path, &drives, &volumes);
                let msg = Message::method_call(
                    UDISKS_DEST,
                    object_path.as_str(),
                    IFACE_FILESYSTEM,
                    "Unmount",
                )
                .arg(empty_options());
                dispatcher.dispatch_to(
                    cid,
                    DbusAction::Call {
                        msg,
                        fds: Vec::new(),
                        timeout: DBUS_INTERACTIVE_TIMEOUT,
                        dispatch_to: Redispatcher::to::<StorageModel>(move |result| {
                            StorageAction::UnmountReply {
                                object_path: object_path.clone(),
                                label: label.clone(),
                                result,
                            }
                        }),
                    },
                );
            }
            StorageCommand::Unlock { object_path, passphrase, mount_after, open_after } => {
                let (drive_path, label) = volume_context(&object_path, &drives, &volumes);
                let msg = Message::method_call(
                    UDISKS_DEST,
                    object_path.as_str(),
                    IFACE_ENCRYPTED,
                    "Unlock",
                )
                .arg(passphrase.as_str())
                .arg(empty_options());
                drop(passphrase);
                dispatcher.dispatch_to(
                    cid,
                    DbusAction::Call {
                        msg,
                        fds: Vec::new(),
                        timeout: DBUS_INTERACTIVE_TIMEOUT,
                        dispatch_to: Redispatcher::to::<StorageModel>(move |result| {
                            StorageAction::UnlockReply {
                                object_path: object_path.clone(),
                                drive_path: drive_path.clone(),
                                label: label.clone(),
                                mount_after,
                                open_after,
                                result,
                            }
                        }),
                    },
                );
            }
            StorageCommand::PowerOffDrive { drive_path } => {
                let drive = drives.iter().find(|d| d.object_path == drive_path);
                let drive_name = drive
                    .map(|d| d.display_name())
                    .unwrap_or_else(|| object_path_fallback(&drive_path));

                let unmount_targets: VecDeque<(String, String)> = volumes
                    .iter()
                    .filter(|v| v.drive_path == drive_path && v.is_mounted())
                    .map(|v| (v.object_path.clone(), v.display_label(Some(&drive_name))))
                    .collect();
                let lock_targets: VecDeque<(String, String)> = volumes
                    .iter()
                    .filter(|v| {
                        v.drive_path == drive_path && v.kind == VolumeKind::Encrypted && !v.locked
                    })
                    .map(|v| (v.object_path.clone(), v.display_label(Some(&drive_name))))
                    .collect();
                let power_method = if drive.is_some_and(|d| d.can_power_off) {
                    Some("PowerOff")
                } else if drive.is_some_and(|d| d.ejectable) {
                    Some("Eject")
                } else {
                    None
                };

                let chain = PowerOffChain {
                    drive_path,
                    drive_name,
                    unmount_targets,
                    lock_targets,
                    power_method,
                };
                self.advance_power_off_chain(state, Some(cid), dispatcher, chain);
            }
        }
    }

    pub(super) fn handle_action(
        &mut self,
        state: &SessionState,
        conn_id: Option<DbusConnectionId<SessionState>>,
        dispatcher: &mut Dispatcher<SessionState>,
        action: StorageAction,
    ) {
        match action {
            StorageAction::Start
            | StorageAction::Command(_)
            | StorageAction::Signal(_)
            | StorageAction::Stop => {}
            StorageAction::MatchRuleReply(result) => {
                if let Err(err) = result {
                    log::debug!("udisks2 match rule failed: {err}");
                }
            }
            StorageAction::GetManagedObjectsReply(result) => {
                let refreshed = match result {
                    Ok(reply) => match bus::decode_managed_objects(&reply.msg) {
                        Ok(objects) => Some(parse_managed_objects(&objects)),
                        Err(err) => {
                            log::debug!("udisks2 GetManagedObjects decode failed: {err}");
                            None
                        }
                    },
                    Err(err) => {
                        log::debug!("udisks2 refresh failed: {err}");
                        None
                    }
                };

                let feedbacks = std::mem::take(&mut self.in_flight_feedback);
                self.publish_refresh_and_feedback(state, refreshed, feedbacks);

                if self.refresh_queued {
                    self.refresh_queued = false;
                    self.in_flight_feedback = std::mem::take(&mut self.queued_feedback);
                    if let Some(cid) = conn_id {
                        self.dispatch_get_managed_objects(cid, dispatcher);
                    } else {
                        self.refresh_in_flight = false;
                        let orphaned = std::mem::take(&mut self.in_flight_feedback);
                        self.publish_refresh_and_feedback(state, None, orphaned);
                    }
                } else {
                    self.refresh_in_flight = false;
                }
            }
            StorageAction::MountReply { object_path, drive_path, label, open_after, result } => {
                let feedback = match result {
                    Ok(reply) => match bus::decode_string_reply(&reply.msg) {
                        Ok(mount_point) => Some(StorageFeedbackKind::Mounted {
                            object_path,
                            crypto_backing_path: None,
                            drive_path,
                            label,
                            mount_point,
                            open_after,
                        }),
                        Err(err) => Some(StorageFeedbackKind::Error {
                            object_path: Some(object_path),
                            target_name: label,
                            message: DbusError::Wire(err).to_string(),
                        }),
                    },
                    Err(err) if is_auth_dismissed_udisks_error(&err) => None,
                    Err(err) => Some(StorageFeedbackKind::Error {
                        object_path: Some(object_path),
                        target_name: label,
                        message: format_udisks_error(&err),
                    }),
                };
                self.finish_op(state, conn_id, dispatcher, feedback);
            }
            StorageAction::UnmountReply { object_path, label, result } => {
                let feedback = match result {
                    Ok(_) => Some(StorageFeedbackKind::Unmounted { object_path, label }),
                    Err(err) if is_auth_dismissed_udisks_error(&err) => None,
                    Err(err) if is_busy_udisks_error(&err) => Some(StorageFeedbackKind::Busy {
                        target_name: label,
                        message: format_udisks_error(&err),
                    }),
                    Err(err) => Some(StorageFeedbackKind::Error {
                        object_path: Some(object_path),
                        target_name: label,
                        message: format_udisks_error(&err),
                    }),
                };
                self.finish_op(state, conn_id, dispatcher, feedback);
            }
            StorageAction::UnlockReply {
                object_path,
                drive_path,
                label,
                mount_after,
                open_after,
                result,
            } => match result {
                Ok(reply) => match decode_object_path_reply(&reply.msg) {
                    Ok(cleartext_path) if mount_after => {
                        let Some(cid) = conn_id else {
                            self.finish_op(
                                state,
                                None,
                                dispatcher,
                                Some(StorageFeedbackKind::Error {
                                    object_path: Some(object_path),
                                    target_name: label,
                                    message: "System D-Bus unavailable".to_string(),
                                }),
                            );
                            return;
                        };
                        let msg = Message::method_call(
                            UDISKS_DEST,
                            cleartext_path.as_str(),
                            IFACE_FILESYSTEM,
                            "Mount",
                        )
                        .arg(empty_options());
                        dispatcher.dispatch_to(
                            cid,
                            DbusAction::Call {
                                msg,
                                fds: Vec::new(),
                                timeout: DBUS_INTERACTIVE_TIMEOUT,
                                dispatch_to: Redispatcher::to::<StorageModel>(move |res| {
                                    StorageAction::UnlockMountReply {
                                        object_path: object_path.clone(),
                                        cleartext_path: cleartext_path.clone(),
                                        drive_path: drive_path.clone(),
                                        label: label.clone(),
                                        open_after,
                                        result: res,
                                    }
                                }),
                            },
                        );
                    }
                    Ok(cleartext_path) => {
                        self.finish_op(
                            state,
                            conn_id,
                            dispatcher,
                            Some(StorageFeedbackKind::Unlocked {
                                object_path,
                                cleartext_path,
                                label,
                            }),
                        );
                    }
                    Err(err) => {
                        self.finish_op(
                            state,
                            conn_id,
                            dispatcher,
                            Some(StorageFeedbackKind::Error {
                                object_path: Some(object_path),
                                target_name: label,
                                message: format_udisks_error(&err),
                            }),
                        );
                    }
                },
                Err(err) => {
                    self.finish_op(
                        state,
                        conn_id,
                        dispatcher,
                        Some(StorageFeedbackKind::Error {
                            object_path: Some(object_path),
                            target_name: label,
                            message: unlock_err_message(&err),
                        }),
                    );
                }
            },
            StorageAction::UnlockMountReply {
                object_path,
                cleartext_path,
                drive_path,
                label,
                open_after,
                result,
            } => {
                let feedback = match result {
                    Ok(reply) => match bus::decode_string_reply(&reply.msg) {
                        Ok(mount_point) => StorageFeedbackKind::Mounted {
                            object_path: cleartext_path,
                            crypto_backing_path: Some(object_path),
                            drive_path,
                            label,
                            mount_point,
                            open_after,
                        },
                        Err(err) => StorageFeedbackKind::Error {
                            object_path: Some(object_path),
                            target_name: label,
                            message: format_udisks_error(&DbusError::Wire(err)),
                        },
                    },
                    Err(err) => StorageFeedbackKind::Error {
                        object_path: Some(object_path),
                        target_name: label,
                        message: unlock_err_message(&err),
                    },
                };
                self.finish_op(state, conn_id, dispatcher, Some(feedback));
            }
            StorageAction::PowerOffUnmountReply { vol_path, target_name, chain, result } => {
                match result {
                    Ok(_) => self.advance_power_off_chain(state, conn_id, dispatcher, chain),
                    Err(err) if is_not_mounted_udisks_error(&err) => {
                        self.advance_power_off_chain(state, conn_id, dispatcher, chain)
                    }
                    Err(err) if is_auth_dismissed_udisks_error(&err) => {
                        self.finish_op(state, conn_id, dispatcher, None);
                    }
                    Err(err) if is_busy_udisks_error(&err) => {
                        self.finish_op(
                            state,
                            conn_id,
                            dispatcher,
                            Some(StorageFeedbackKind::Busy {
                                target_name,
                                message: format_udisks_error(&err),
                            }),
                        );
                    }
                    Err(err) => {
                        self.finish_op(
                            state,
                            conn_id,
                            dispatcher,
                            Some(StorageFeedbackKind::Error {
                                object_path: Some(vol_path),
                                target_name,
                                message: format_udisks_error(&err),
                            }),
                        );
                    }
                }
            }
            StorageAction::PowerOffLockReply { vol_path, target_name, chain, result } => {
                match result {
                    Ok(_) => self.advance_power_off_chain(state, conn_id, dispatcher, chain),
                    Err(err) if is_auth_dismissed_udisks_error(&err) => {
                        self.finish_op(state, conn_id, dispatcher, None);
                    }
                    Err(err) => {
                        self.finish_op(
                            state,
                            conn_id,
                            dispatcher,
                            Some(classify_lock_error(vol_path, target_name, &err)),
                        );
                    }
                }
            }
            StorageAction::PowerOffDriveReply { chain, result } => {
                let feedback = match result {
                    Ok(_) => Some(StorageFeedbackKind::Ejected {
                        drive_path: chain.drive_path,
                        drive_name: chain.drive_name,
                    }),
                    Err(err) if is_auth_dismissed_udisks_error(&err) => None,
                    Err(err) if is_busy_udisks_error(&err) => Some(StorageFeedbackKind::Busy {
                        target_name: chain.drive_name,
                        message: format_udisks_error(&err),
                    }),
                    Err(err) => Some(StorageFeedbackKind::Error {
                        object_path: Some(chain.drive_path),
                        target_name: chain.drive_name,
                        message: format_udisks_error(&err),
                    }),
                };
                self.finish_op(state, conn_id, dispatcher, feedback);
            }
        }
    }

    fn advance_power_off_chain(
        &mut self,
        state: &SessionState,
        conn_id: Option<DbusConnectionId<SessionState>>,
        dispatcher: &mut Dispatcher<SessionState>,
        mut chain: PowerOffChain,
    ) {
        if let Some((vol_path, target_name)) = chain.unmount_targets.pop_front() {
            let Some(cid) = conn_id else {
                self.finish_op(
                    state,
                    None,
                    dispatcher,
                    Some(StorageFeedbackKind::Error {
                        object_path: Some(vol_path),
                        target_name,
                        message: "System D-Bus unavailable".to_string(),
                    }),
                );
                return;
            };
            let msg =
                Message::method_call(UDISKS_DEST, vol_path.as_str(), IFACE_FILESYSTEM, "Unmount")
                    .arg(empty_options());
            dispatcher.dispatch_to(
                cid,
                DbusAction::Call {
                    msg,
                    fds: Vec::new(),
                    timeout: DBUS_INTERACTIVE_TIMEOUT,
                    dispatch_to: Redispatcher::to::<StorageModel>(move |result| {
                        StorageAction::PowerOffUnmountReply {
                            vol_path: vol_path.clone(),
                            target_name: target_name.clone(),
                            chain: chain.clone(),
                            result,
                        }
                    }),
                },
            );
            return;
        }

        if let Some((vol_path, target_name)) = chain.lock_targets.pop_front() {
            let Some(cid) = conn_id else {
                self.finish_op(
                    state,
                    None,
                    dispatcher,
                    Some(StorageFeedbackKind::Error {
                        object_path: Some(vol_path),
                        target_name,
                        message: "System D-Bus unavailable".to_string(),
                    }),
                );
                return;
            };
            let msg = Message::method_call(UDISKS_DEST, vol_path.as_str(), IFACE_ENCRYPTED, "Lock")
                .arg(empty_options());
            dispatcher.dispatch_to(
                cid,
                DbusAction::Call {
                    msg,
                    fds: Vec::new(),
                    timeout: DBUS_INTERACTIVE_TIMEOUT,
                    dispatch_to: Redispatcher::to::<StorageModel>(move |result| {
                        StorageAction::PowerOffLockReply {
                            vol_path: vol_path.clone(),
                            target_name: target_name.clone(),
                            chain: chain.clone(),
                            result,
                        }
                    }),
                },
            );
            return;
        }

        if let Some(method) = chain.power_method.take() {
            let Some(cid) = conn_id else {
                self.finish_op(
                    state,
                    None,
                    dispatcher,
                    Some(StorageFeedbackKind::Error {
                        object_path: Some(chain.drive_path),
                        target_name: chain.drive_name,
                        message: "System D-Bus unavailable".to_string(),
                    }),
                );
                return;
            };
            let msg =
                Message::method_call(UDISKS_DEST, chain.drive_path.as_str(), IFACE_DRIVE, method)
                    .arg(empty_options());
            dispatcher.dispatch_to(
                cid,
                DbusAction::Call {
                    msg,
                    fds: Vec::new(),
                    timeout: DBUS_INTERACTIVE_TIMEOUT,
                    dispatch_to: Redispatcher::to::<StorageModel>(move |result| {
                        StorageAction::PowerOffDriveReply { chain: chain.clone(), result }
                    }),
                },
            );
            return;
        }

        self.finish_op(
            state,
            conn_id,
            dispatcher,
            Some(StorageFeedbackKind::Ejected {
                drive_path: chain.drive_path,
                drive_name: chain.drive_name,
            }),
        );
    }

    fn finish_op(
        &mut self,
        state: &SessionState,
        conn_id: Option<DbusConnectionId<SessionState>>,
        dispatcher: &mut Dispatcher<SessionState>,
        feedback: Option<StorageFeedbackKind>,
    ) {
        if let Some(cid) = conn_id {
            self.request_refresh(cid, dispatcher, feedback);
            return;
        }
        if let Some(kind) = feedback {
            self.publish_refresh_and_feedback(state, None, vec![kind]);
        }
    }

    fn request_refresh(
        &mut self,
        conn_id: DbusConnectionId<SessionState>,
        dispatcher: &mut Dispatcher<SessionState>,
        feedback: Option<StorageFeedbackKind>,
    ) {
        if self.refresh_in_flight {
            self.refresh_queued = true;
            if let Some(fb) = feedback {
                self.queued_feedback.push(fb);
            }
            return;
        }
        if let Some(fb) = feedback {
            self.in_flight_feedback.push(fb);
        }
        self.dispatch_get_managed_objects(conn_id, dispatcher);
    }

    fn dispatch_get_managed_objects(
        &mut self,
        conn_id: DbusConnectionId<SessionState>,
        dispatcher: &mut Dispatcher<SessionState>,
    ) {
        self.refresh_in_flight = true;
        dispatcher.dispatch_to(
            conn_id,
            DbusAction::Call {
                msg: bus::get_managed_objects(UDISKS_DEST, UDISKS_ROOT_PATH),
                fds: Vec::new(),
                timeout: DBUS_CALL_TIMEOUT,
                dispatch_to: Redispatcher::to::<StorageModel>(
                    StorageAction::GetManagedObjectsReply,
                ),
            },
        );
    }

    fn publish_refresh_and_feedback(
        &mut self,
        state: &SessionState,
        refreshed: Option<(Vec<RemovableDrive>, Vec<RemovableVolume>)>,
        feedbacks: Vec<StorageFeedbackKind>,
    ) {
        let sequenced: Vec<StorageOpFeedback> = feedbacks
            .into_iter()
            .map(|kind| {
                self.feedback_seq += 1;
                StorageOpFeedback { seq: self.feedback_seq, kind }
            })
            .collect();

        update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
            let mut changed = false;
            if !snap.storage.initial_sync_done {
                snap.storage.initial_sync_done = true;
                changed = true;
            }
            if let Some((drives, volumes)) = refreshed {
                if snap.storage.drives != drives || snap.storage.volumes != volumes {
                    snap.storage.drives = drives;
                    snap.storage.volumes = volumes;
                    changed = true;
                }
            }
            for fb in sequenced {
                snap.storage.push_feedback(fb);
                changed = true;
            }
            changed
        });
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{Arc, Mutex},
        time::Duration,
    };

    use tema_dbus::ReceivedMessage;

    use {
        super::{
            super::{session_worker::SYSTEM_CONN_ID, DbusSnapshot},
            *,
        },
        crate::storage::ZeroizePassphrase,
    };

    fn test_state() -> SessionState {
        SessionState::new_for_test(Arc::new(Mutex::new(DbusSnapshot::default())), None)
    }

    fn take_calls(dispatcher: &mut Dispatcher<SessionState>) -> Vec<(Message, Duration)> {
        dispatcher
            .test_take_actions_for::<DbusAction, _>(SYSTEM_CONN_ID)
            .into_iter()
            .map(|action| match action {
                DbusAction::Call { msg, timeout, .. } => (msg, timeout),
                other => panic!("unexpected DbusAction: {:?}", std::mem::discriminant(&other)),
            })
            .collect()
    }

    fn empty_managed_objects_reply(serial: u32) -> CallResult {
        Ok(ReceivedMessage {
            msg: Message::method_return(serial, None)
                .arg(Value::Array { elem_sig: "{oa{sa{sv}}}".to_string(), items: Vec::new() }),
            fds: Vec::new(),
        })
    }

    #[test]
    fn extract_byte_array_vec_decodes_udisks_aay_mount_points() {
        let raw: Vec<Vec<u8>> =
            vec![b"/run/media/alice/USB\0".to_vec(), b"/mnt/backup\0\0".to_vec(), b"\0".to_vec()];
        let val = Value::Array {
            elem_sig: "ay".to_string(),
            items: raw
                .into_iter()
                .map(|bytes| Value::Array {
                    elem_sig: "y".to_string(),
                    items: bytes.into_iter().map(Value::Byte).collect(),
                })
                .collect(),
        };
        let extracted = extract_byte_array_vec(&val);
        assert_eq!(
            decode_udisks_mount_points(&extracted),
            vec!["/run/media/alice/USB".to_string(), "/mnt/backup".to_string()]
        );
    }

    #[test]
    fn is_busy_udisks_error_recognizes_device_busy() {
        let busy_err = DbusError::RemoteError {
            name: "org.freedesktop.UDisks2.Error.DeviceBusy".to_string(),
            message: "Device is busy".to_string(),
        };
        assert!(is_busy_udisks_error(&busy_err));

        let target_busy_err = DbusError::RemoteError {
            name: "org.freedesktop.UDisks2.Error.Failed".to_string(),
            message: "Error unmounting /dev/sdb1: target is busy".to_string(),
        };
        assert!(is_busy_udisks_error(&target_busy_err));

        let unrelated_err = DbusError::RemoteError {
            name: "org.freedesktop.UDisks2.Error.Failed".to_string(),
            message: "Permission denied".to_string(),
        };
        assert!(!is_busy_udisks_error(&unrelated_err));
    }

    #[test]
    fn classify_lock_error_distinguishes_busy_from_hard_error() {
        let busy_err = DbusError::RemoteError {
            name: "org.freedesktop.UDisks2.Error.DeviceBusy".to_string(),
            message: "Cleartext device is still in use".to_string(),
        };
        assert_eq!(
            classify_lock_error(
                "/org/freedesktop/UDisks2/block_devices/sdb1".to_string(),
                "Vault".to_string(),
                &busy_err,
            ),
            StorageFeedbackKind::Busy {
                target_name: "Vault".to_string(),
                message: "Cleartext device is still in use".to_string(),
            }
        );

        let hard_err = DbusError::RemoteError {
            name: "org.freedesktop.UDisks2.Error.Failed".to_string(),
            message: "Not authorized to perform operation".to_string(),
        };
        assert_eq!(
            classify_lock_error(
                "/org/freedesktop/UDisks2/block_devices/sdb1".to_string(),
                "Vault".to_string(),
                &hard_err,
            ),
            StorageFeedbackKind::Error {
                object_path: Some("/org/freedesktop/UDisks2/block_devices/sdb1".to_string()),
                target_name: "Vault".to_string(),
                message: "Not authorized to perform operation".to_string(),
            }
        );
    }

    #[test]
    fn is_busy_udisks_error_recognizes_lock_and_poweroff_failed_messages() {
        let still_in_use = DbusError::RemoteError {
            name: "org.freedesktop.UDisks2.Error.Failed".to_string(),
            message: "Error locking /dev/sdb1: Cleartext device /dev/dm-0 is Still In Use"
                .to_string(),
        };
        assert!(is_busy_udisks_error(&still_in_use));
        assert_eq!(
            classify_lock_error(
                "/org/freedesktop/UDisks2/block_devices/sdb1".to_string(),
                "Vault".to_string(),
                &still_in_use,
            ),
            StorageFeedbackKind::Busy {
                target_name: "Vault".to_string(),
                message: "Error locking /dev/sdb1: Cleartext device /dev/dm-0 is Still In Use"
                    .to_string(),
            }
        );

        let resource_busy = DbusError::RemoteError {
            name: "org.freedesktop.UDisks2.Error.Failed".to_string(),
            message: "Error powering off /dev/sdb: Error opening /dev/sdb: Device or resource busy"
                .to_string(),
        };
        assert!(is_busy_udisks_error(&resource_busy));

        let unrelated = DbusError::RemoteError {
            name: "org.freedesktop.UDisks2.Error.Failed".to_string(),
            message: "Input/output error".to_string(),
        };
        assert!(!is_busy_udisks_error(&unrelated));
    }

    #[test]
    fn is_not_mounted_and_auth_dismissed_udisks_errors() {
        let not_mounted = DbusError::RemoteError {
            name: "org.freedesktop.UDisks2.Error.NotMounted".to_string(),
            message: "Device /dev/sdb1 is not mounted".to_string(),
        };
        assert!(is_not_mounted_udisks_error(&not_mounted));
        assert!(!is_auth_dismissed_udisks_error(&not_mounted));

        let dismissed = DbusError::RemoteError {
            name: "org.freedesktop.UDisks2.Error.NotAuthorizedDismissed".to_string(),
            message: "The authentication dialog was dismissed".to_string(),
        };
        assert!(is_auth_dismissed_udisks_error(&dismissed));
        assert!(!is_not_mounted_udisks_error(&dismissed));

        let not_auth = DbusError::RemoteError {
            name: "org.freedesktop.UDisks2.Error.NotAuthorized".to_string(),
            message: "Not authorized".to_string(),
        };
        assert!(!is_not_mounted_udisks_error(&not_auth));
        assert!(!is_auth_dismissed_udisks_error(&not_auth));
    }

    #[test]
    fn setup_and_signal_coalescing_sync_storage_state() {
        // Without connection: marks initial_sync_done immediately.
        let state_none = test_state();
        let mut mgr_none = StorageModel::default();
        let mut dispatcher_none = Dispatcher::default();
        mgr_none.setup(&state_none, None, &mut dispatcher_none);
        assert!(
            state_none
                .snapshot
                .lock()
                .unwrap()
                .storage
                .initial_sync_done
        );
        assert!(take_calls(&mut dispatcher_none).is_empty());

        // With connection: installs 6 match rules and dispatches 5s GetManagedObjects.
        let state = test_state();
        let mut mgr = StorageModel::default();
        let mut dispatcher = Dispatcher::default();
        mgr.setup(&state, Some(SYSTEM_CONN_ID), &mut dispatcher);

        let calls = take_calls(&mut dispatcher);
        assert_eq!(calls.len(), 7);
        for call in &calls[..6] {
            assert_eq!(call.0.member(), Some("AddMatch"));
        }
        assert_eq!(calls[6].0.member(), Some("GetManagedObjects"));
        assert_eq!(calls[6].1, DBUS_CALL_TIMEOUT);
        assert!(!state.snapshot.lock().unwrap().storage.initial_sync_done);

        // Multiple UDisks2 signals while refresh is in flight coalesce to one follow-up refresh.
        let sig1 = Message::signal(
            "/org/freedesktop/UDisks2",
            bus::OBJECT_MANAGER_INTERFACE,
            "InterfacesAdded",
        );
        let sig2 = Message::signal(
            "/org/freedesktop/UDisks2/block_devices/sdb1",
            PROPERTIES_IFACE,
            "PropertiesChanged",
        )
        .arg(IFACE_BLOCK);
        let job_sig = Message::signal(
            "/org/freedesktop/UDisks2/jobs/1",
            PROPERTIES_IFACE,
            "PropertiesChanged",
        )
        .arg("org.freedesktop.UDisks2.Job");
        let unrelated =
            Message::signal("/org/freedesktop/UPower", PROPERTIES_IFACE, "PropertiesChanged");
        assert!(is_udisks_signal(&sig2));
        assert!(!is_udisks_signal(&job_sig));
        mgr.handle_signal(SYSTEM_CONN_ID, &mut dispatcher, &unrelated);
        mgr.handle_signal(SYSTEM_CONN_ID, &mut dispatcher, &job_sig);
        mgr.handle_signal(SYSTEM_CONN_ID, &mut dispatcher, &sig1);
        mgr.handle_signal(SYSTEM_CONN_ID, &mut dispatcher, &sig2);
        assert!(take_calls(&mut dispatcher).is_empty());

        mgr.handle_action(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            StorageAction::GetManagedObjectsReply(empty_managed_objects_reply(1)),
        );
        assert!(state.snapshot.lock().unwrap().storage.initial_sync_done);
        let followup = take_calls(&mut dispatcher);
        assert_eq!(followup.len(), 1);
        assert_eq!(followup[0].0.member(), Some("GetManagedObjects"));

        mgr.handle_action(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            StorageAction::GetManagedObjectsReply(Err(DbusError::TimedOut)),
        );
        assert!(take_calls(&mut dispatcher).is_empty());
        assert!(!mgr.refresh_in_flight);
    }

    #[test]
    fn unavailable_system_bus_records_feedback_for_mutating_commands_only() {
        let state = test_state();
        let mut mgr = StorageModel::default();
        let mut dispatcher = Dispatcher::default();

        mgr.handle_command(&state, None, &mut dispatcher, StorageCommand::Refresh);
        assert!(state
            .snapshot
            .lock()
            .unwrap()
            .storage
            .recent_feedback
            .is_empty());

        mgr.handle_command(
            &state,
            None,
            &mut dispatcher,
            StorageCommand::Mount {
                object_path: "/org/freedesktop/UDisks2/block_devices/sdb1".to_string(),
                open_after: true,
            },
        );
        let snap = state.snapshot.lock().unwrap();
        assert_eq!(snap.storage.recent_feedback.len(), 1);
        assert_eq!(
            snap.storage.recent_feedback[0].kind,
            StorageFeedbackKind::Error {
                object_path: Some("/org/freedesktop/UDisks2/block_devices/sdb1".to_string()),
                target_name: "sdb1".to_string(),
                message: "System D-Bus unavailable".to_string(),
            }
        );
    }

    #[test]
    fn unlock_and_poweroff_chains_execute_and_preserve_error_nuances() {
        let state = test_state();
        {
            let mut snap = state.snapshot.lock().unwrap();
            snap.storage.drives.push(RemovableDrive {
                object_path: "/org/freedesktop/UDisks2/drives/USB".to_string(),
                vendor: "Acme".to_string(),
                model: "Vault".to_string(),
                connection_bus: "usb".to_string(),
                removable: true,
                media_removable: true,
                ejectable: true,
                can_power_off: true,
                optical: false,
                size_bytes: 1024,
            });
            snap.storage.volumes.push(RemovableVolume {
                object_path: "/org/freedesktop/UDisks2/block_devices/sdb1".to_string(),
                drive_path: "/org/freedesktop/UDisks2/drives/USB".to_string(),
                crypto_backing_path: None,
                cleartext_path: None,
                device_path: "/dev/sdb1".to_string(),
                label: "Secret".to_string(),
                uuid: "1234".to_string(),
                fs_type: "crypto_LUKS".to_string(),
                size_bytes: 1024,
                kind: VolumeKind::Encrypted,
                mount_points: vec!["/run/media/u/Secret".to_string()],
                locked: false,
            });
        }
        let mut mgr = StorageModel::default();
        let mut dispatcher = Dispatcher::default();

        // Unlock with NotAuthorizedDismissed preserves "Authentication canceled" feedback.
        mgr.handle_command(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            StorageCommand::Unlock {
                object_path: "/org/freedesktop/UDisks2/block_devices/sdb1".to_string(),
                passphrase: ZeroizePassphrase::new("pw".to_string()),
                mount_after: true,
                open_after: false,
            },
        );
        let calls = take_calls(&mut dispatcher);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0.member(), Some("Unlock"));
        assert_eq!(calls[0].1, DBUS_INTERACTIVE_TIMEOUT);

        mgr.handle_action(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            StorageAction::UnlockReply {
                object_path: "/org/freedesktop/UDisks2/block_devices/sdb1".to_string(),
                drive_path: "/org/freedesktop/UDisks2/drives/USB".to_string(),
                label: "Secret".to_string(),
                mount_after: true,
                open_after: false,
                result: Err(DbusError::RemoteError {
                    name: "org.freedesktop.UDisks2.Error.NotAuthorizedDismissed".to_string(),
                    message: "dismissed".to_string(),
                }),
            },
        );
        let refresh_calls = take_calls(&mut dispatcher);
        assert_eq!(refresh_calls.len(), 1);
        assert_eq!(refresh_calls[0].0.member(), Some("GetManagedObjects"));
        mgr.handle_action(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            StorageAction::GetManagedObjectsReply(empty_managed_objects_reply(2)),
        );
        assert_eq!(
            state
                .snapshot
                .lock()
                .unwrap()
                .storage
                .recent_feedback
                .last()
                .unwrap()
                .kind,
            StorageFeedbackKind::Error {
                object_path: Some("/org/freedesktop/UDisks2/block_devices/sdb1".to_string()),
                target_name: "Secret".to_string(),
                message: "Authentication canceled".to_string(),
            }
        );

        // Unlock with mount_after: true chains Mount on cleartext path and records Mounted.
        mgr.handle_action(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            StorageAction::UnlockReply {
                object_path: "/org/freedesktop/UDisks2/block_devices/sdb1".to_string(),
                drive_path: "/org/freedesktop/UDisks2/drives/USB".to_string(),
                label: "Secret".to_string(),
                mount_after: true,
                open_after: true,
                result: Ok(ReceivedMessage {
                    msg: Message::method_return(3, None).arg(Value::ObjectPath(
                        "/org/freedesktop/UDisks2/block_devices/dm_2d0".to_string(),
                    )),
                    fds: Vec::new(),
                }),
            },
        );
        let calls = take_calls(&mut dispatcher);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0.path(), Some("/org/freedesktop/UDisks2/block_devices/dm_2d0"));
        assert_eq!(calls[0].0.member(), Some("Mount"));
        assert_eq!(calls[0].1, DBUS_INTERACTIVE_TIMEOUT);

        mgr.handle_action(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            StorageAction::UnlockMountReply {
                object_path: "/org/freedesktop/UDisks2/block_devices/sdb1".to_string(),
                cleartext_path: "/org/freedesktop/UDisks2/block_devices/dm_2d0".to_string(),
                drive_path: "/org/freedesktop/UDisks2/drives/USB".to_string(),
                label: "Secret".to_string(),
                open_after: true,
                result: Ok(ReceivedMessage {
                    msg: Message::method_return(4, None).arg("/run/media/u/Secret"),
                    fds: Vec::new(),
                }),
            },
        );
        assert_eq!(take_calls(&mut dispatcher).len(), 1);
        mgr.handle_action(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            StorageAction::GetManagedObjectsReply(empty_managed_objects_reply(5)),
        );
        assert_eq!(
            state
                .snapshot
                .lock()
                .unwrap()
                .storage
                .recent_feedback
                .last()
                .unwrap()
                .kind,
            StorageFeedbackKind::Mounted {
                object_path: "/org/freedesktop/UDisks2/block_devices/dm_2d0".to_string(),
                crypto_backing_path: Some(
                    "/org/freedesktop/UDisks2/block_devices/sdb1".to_string()
                ),
                drive_path: "/org/freedesktop/UDisks2/drives/USB".to_string(),
                label: "Secret".to_string(),
                mount_point: "/run/media/u/Secret".to_string(),
                open_after: true,
            }
        );

        // PowerOffDrive chains Unmount -> Lock -> PowerOff -> GetManagedObjects.
        {
            let mut snap = state.snapshot.lock().unwrap();
            snap.storage.drives.push(RemovableDrive {
                object_path: "/org/freedesktop/UDisks2/drives/USB".to_string(),
                vendor: "Acme".to_string(),
                model: "Vault".to_string(),
                connection_bus: "usb".to_string(),
                removable: true,
                media_removable: true,
                ejectable: true,
                can_power_off: true,
                optical: false,
                size_bytes: 1024,
            });
            snap.storage.volumes.push(RemovableVolume {
                object_path: "/org/freedesktop/UDisks2/block_devices/sdb1".to_string(),
                drive_path: "/org/freedesktop/UDisks2/drives/USB".to_string(),
                crypto_backing_path: None,
                cleartext_path: None,
                device_path: "/dev/sdb1".to_string(),
                label: "Secret".to_string(),
                uuid: "1234".to_string(),
                fs_type: "crypto_LUKS".to_string(),
                size_bytes: 1024,
                kind: VolumeKind::Encrypted,
                mount_points: vec!["/run/media/u/Secret".to_string()],
                locked: false,
            });
        }
        mgr.handle_command(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            StorageCommand::PowerOffDrive {
                drive_path: "/org/freedesktop/UDisks2/drives/USB".to_string(),
            },
        );
        let calls = take_calls(&mut dispatcher);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0.member(), Some("Unmount"));
        assert_eq!(calls[0].1, DBUS_INTERACTIVE_TIMEOUT);

        let chain = PowerOffChain {
            drive_path: "/org/freedesktop/UDisks2/drives/USB".to_string(),
            drive_name: "Acme Vault".to_string(),
            unmount_targets: VecDeque::new(),
            lock_targets: VecDeque::from([(
                "/org/freedesktop/UDisks2/block_devices/sdb1".to_string(),
                "Secret".to_string(),
            )]),
            power_method: Some("PowerOff"),
        };
        mgr.handle_action(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            StorageAction::PowerOffUnmountReply {
                vol_path: "/org/freedesktop/UDisks2/block_devices/sdb1".to_string(),
                target_name: "Secret".to_string(),
                chain,
                result: Err(DbusError::RemoteError {
                    name: "org.freedesktop.UDisks2.Error.NotMounted".to_string(),
                    message: "not mounted".to_string(),
                }),
            },
        );
        let calls = take_calls(&mut dispatcher);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0.member(), Some("Lock"));
    }
}
