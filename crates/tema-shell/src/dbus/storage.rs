use std::{collections::HashMap, thread};

use {
    futures_lite::future,
    zbus::{fdo::ObjectManagerProxy, Connection, MatchRule, OwnedObjectPath, Variant},
};

use {
    super::{extract_bytes, extract_str, next_opt, unwrap_variant},
    crate::storage::{
        assemble_removable_storage, decode_udisks_mount_points, RawUdisksBlock, RawUdisksDrive,
        RemovableDrive, RemovableVolume, StorageCommand, StorageFeedbackKind, VolumeKind,
    },
};

const UDISKS_DEST: &str = "org.freedesktop.UDisks2";
const UDISKS_ROOT_PATH: &str = "/org/freedesktop/UDisks2";
const IFACE_DRIVE: &str = "org.freedesktop.UDisks2.Drive";
const IFACE_BLOCK: &str = "org.freedesktop.UDisks2.Block";
const IFACE_FILESYSTEM: &str = "org.freedesktop.UDisks2.Filesystem";
const IFACE_ENCRYPTED: &str = "org.freedesktop.UDisks2.Encrypted";

#[derive(Debug)]
pub(super) enum StorageLoopEvent {
    ObjectsChanged,
    OpFinished(StorageFeedbackKind),
}

fn extract_bool(v: &Variant<'_>) -> Option<bool> {
    bool::try_from(unwrap_variant(v)).ok()
}

fn extract_u64(v: &Variant<'_>) -> Option<u64> {
    u64::try_from(unwrap_variant(v)).ok()
}

fn extract_nul_terminated_str(v: &Variant<'_>) -> Option<String> {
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

fn extract_byte_array_vec(v: &Variant<'_>) -> Vec<Vec<u8>> {
    let inner = unwrap_variant(v);
    if let Ok(owned) = inner.try_to_owned() {
        if let Ok(arrays) = Vec::<Vec<u8>>::try_from(owned) {
            return arrays;
        }
    }
    if let Variant::Array(outer) = inner {
        let mut out = Vec::with_capacity(outer.len());
        for elem in outer.iter() {
            if let Some(bytes) = extract_bytes(elem) {
                out.push(bytes);
            }
        }
        return out;
    }
    Vec::new()
}

fn contains_busy_phrase(lower: &str) -> bool {
    lower.contains("target is busy")
        || lower.contains("is busy")
        || lower.contains("still in use")
        || lower.contains("device or resource busy")
}

fn is_busy_udisks_error(err: &zbus::Error) -> bool {
    if let zbus::Error::MethodError(name, detail, _) = err {
        if name.as_str() == "org.freedesktop.UDisks2.Error.DeviceBusy" {
            return true;
        }
        if let Some(msg) = detail.as_deref() {
            if contains_busy_phrase(&msg.to_ascii_lowercase()) {
                return true;
            }
        }
    }
    let text = err.to_string().to_ascii_lowercase();
    text.contains("devicebusy") || contains_busy_phrase(&text)
}

fn is_not_mounted_udisks_error(err: &zbus::Error) -> bool {
    matches!(
        err,
        zbus::Error::MethodError(name, _, _)
            if name.as_str() == "org.freedesktop.UDisks2.Error.NotMounted"
    )
}

fn is_auth_dismissed_udisks_error(err: &zbus::Error) -> bool {
    matches!(
        err,
        zbus::Error::MethodError(name, _, _)
            if name.as_str() == "org.freedesktop.UDisks2.Error.NotAuthorizedDismissed"
    )
}

fn format_udisks_error(err: &zbus::Error) -> String {
    if let zbus::Error::MethodError(_, Some(detail), _) = err {
        let trimmed = detail.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    err.to_string()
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
    err: &zbus::Error,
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

fn empty_options() -> HashMap<&'static str, Variant<'static>> {
    HashMap::new()
}

pub(super) async fn refresh_storage(
    conn: &Connection,
) -> Result<(Vec<RemovableDrive>, Vec<RemovableVolume>), zbus::Error> {
    let obj_mgr = ObjectManagerProxy::builder(conn)
        .destination(UDISKS_DEST)
        .path(UDISKS_ROOT_PATH)
        .build()
        .await?;
    let objects = obj_mgr.get_managed_objects().await?;

    let mut raw_drives = Vec::new();
    let mut raw_blocks = Vec::new();

    for (obj_path, ifaces) in &objects {
        let path_str = obj_path.as_str().to_string();

        if let Some((_, props)) = ifaces
            .iter()
            .find(|(iface, _)| iface.as_str() == IFACE_DRIVE)
        {
            raw_drives.push(RawUdisksDrive {
                object_path: path_str.clone(),
                vendor: props
                    .get("Vendor")
                    .and_then(|v| extract_str(v))
                    .unwrap_or_default(),
                model: props
                    .get("Model")
                    .and_then(|v| extract_str(v))
                    .unwrap_or_default(),
                connection_bus: props
                    .get("ConnectionBus")
                    .and_then(|v| extract_str(v))
                    .unwrap_or_default(),
                removable: props
                    .get("Removable")
                    .and_then(|v| extract_bool(v))
                    .unwrap_or(false),
                media_removable: props
                    .get("MediaRemovable")
                    .and_then(|v| extract_bool(v))
                    .unwrap_or(false),
                ejectable: props
                    .get("Ejectable")
                    .and_then(|v| extract_bool(v))
                    .unwrap_or(false),
                can_power_off: props
                    .get("CanPowerOff")
                    .and_then(|v| extract_bool(v))
                    .unwrap_or(false),
                optical: props
                    .get("Optical")
                    .and_then(|v| extract_bool(v))
                    .unwrap_or(false),
                size_bytes: props.get("Size").and_then(|v| extract_u64(v)).unwrap_or(0),
            });
        }

        if let Some((_, props)) = ifaces
            .iter()
            .find(|(iface, _)| iface.as_str() == IFACE_BLOCK)
        {
            let fs_props = ifaces
                .iter()
                .find(|(iface, _)| iface.as_str() == IFACE_FILESYSTEM)
                .map(|(_, p)| p);
            let enc_props = ifaces
                .iter()
                .find(|(iface, _)| iface.as_str() == IFACE_ENCRYPTED)
                .map(|(_, p)| p);

            let mount_points = fs_props
                .and_then(|p| p.get("MountPoints"))
                .map(|v| decode_udisks_mount_points(&extract_byte_array_vec(v)))
                .unwrap_or_default();
            let cleartext_path = enc_props
                .and_then(|p| p.get("CleartextDevice"))
                .and_then(|v| extract_str(v))
                .unwrap_or_default();

            raw_blocks.push(RawUdisksBlock {
                object_path: path_str,
                drive_path: props
                    .get("Drive")
                    .and_then(|v| extract_str(v))
                    .unwrap_or_default(),
                crypto_backing_path: props
                    .get("CryptoBackingDevice")
                    .and_then(|v| extract_str(v))
                    .unwrap_or_default(),
                device_path: props
                    .get("Device")
                    .and_then(|v| extract_nul_terminated_str(v))
                    .unwrap_or_default(),
                label: props
                    .get("IdLabel")
                    .and_then(|v| extract_str(v))
                    .unwrap_or_default(),
                uuid: props
                    .get("IdUUID")
                    .and_then(|v| extract_str(v))
                    .unwrap_or_default(),
                fs_type: props
                    .get("IdType")
                    .and_then(|v| extract_str(v))
                    .unwrap_or_default(),
                size_bytes: props.get("Size").and_then(|v| extract_u64(v)).unwrap_or(0),
                hint_system: props
                    .get("HintSystem")
                    .and_then(|v| extract_bool(v))
                    .unwrap_or(false),
                hint_ignore: props
                    .get("HintIgnore")
                    .and_then(|v| extract_bool(v))
                    .unwrap_or(false),
                has_filesystem: fs_props.is_some(),
                mount_points,
                has_encrypted: enc_props.is_some(),
                cleartext_path,
            });
        }
    }

    Ok(assemble_removable_storage(&raw_drives, &raw_blocks))
}

pub(super) fn spawn_storage_watcher(conn: Connection, tx: async_channel::Sender<StorageLoopEvent>) {
    if let Err(err) = thread::Builder::new()
        .name("tema-udisks-watch".to_string())
        .spawn(move || {
            zbus::block_on(async move {
                let obj_mgr = match ObjectManagerProxy::builder(&conn)
                    .destination(UDISKS_DEST)
                    .path(UDISKS_ROOT_PATH)
                    .build()
                    .await
                {
                    Ok(proxy) => Some(proxy),
                    Err(err) => {
                        log::debug!("udisks2 ObjectManagerProxy unavailable: {err}");
                        None
                    }
                };

                let mut added_stream = match obj_mgr.as_ref() {
                    Some(proxy) => proxy.receive_interfaces_added().await.ok(),
                    None => None,
                };
                let mut removed_stream = match obj_mgr.as_ref() {
                    Some(proxy) => proxy.receive_interfaces_removed().await.ok(),
                    None => None,
                };
                let mut props_stream = match MatchRule::builder()
                    .msg_type(zbus::message::Type::Signal)
                    .sender(UDISKS_DEST)
                    .interface("org.freedesktop.DBus.Properties")
                    .member("PropertiesChanged")
                    .build()
                {
                    Ok(rule) => zbus::MessageStream::for_match_rule(rule, &conn, None)
                        .await
                        .ok(),
                    Err(err) => {
                        log::debug!("udisks2 PropertiesChanged match rule failed: {err}");
                        None
                    }
                };

                enum WatchEvent {
                    Added(Option<zbus::fdo::InterfacesAdded>),
                    Removed(Option<zbus::fdo::InterfacesRemoved>),
                    Props(Option<Result<zbus::Message, zbus::Error>>),
                }

                loop {
                    if added_stream.is_none() && removed_stream.is_none() && props_stream.is_none()
                    {
                        break;
                    }

                    let event = future::or(
                        async { WatchEvent::Added(next_opt(&mut added_stream).await) },
                        future::or(
                            async { WatchEvent::Removed(next_opt(&mut removed_stream).await) },
                            async { WatchEvent::Props(next_opt(&mut props_stream).await) },
                        ),
                    )
                    .await;

                    let changed = match event {
                        WatchEvent::Added(Some(_)) | WatchEvent::Removed(Some(_)) => true,
                        WatchEvent::Added(None) => {
                            added_stream = None;
                            false
                        }
                        WatchEvent::Removed(None) => {
                            removed_stream = None;
                            false
                        }
                        WatchEvent::Props(Some(Ok(_))) => true,
                        WatchEvent::Props(Some(Err(err))) => {
                            log::debug!("udisks2 properties stream error: {err}");
                            false
                        }
                        WatchEvent::Props(None) => {
                            props_stream = None;
                            false
                        }
                    };

                    if changed && tx.send(StorageLoopEvent::ObjectsChanged).await.is_err() {
                        break;
                    }
                }
            });
        })
    {
        log::warn!("failed to spawn tema-udisks-watch thread: {err}");
    }
}

async fn call_udisks_mount(conn: &Connection, object_path: &str) -> Result<String, zbus::Error> {
    let reply = conn
        .call_method(
            Some(UDISKS_DEST),
            object_path,
            Some(IFACE_FILESYSTEM),
            "Mount",
            &(empty_options(),),
        )
        .await?;
    reply.body().deserialize::<String>()
}

async fn call_udisks_unmount(conn: &Connection, object_path: &str) -> Result<(), zbus::Error> {
    conn.call_method(
        Some(UDISKS_DEST),
        object_path,
        Some(IFACE_FILESYSTEM),
        "Unmount",
        &(empty_options(),),
    )
    .await?;
    Ok(())
}

fn feedback_event(feedback: Option<StorageFeedbackKind>) -> StorageLoopEvent {
    match feedback {
        Some(fb) => StorageLoopEvent::OpFinished(fb),
        None => StorageLoopEvent::ObjectsChanged,
    }
}

pub(super) fn spawn_storage_command(
    conn: Connection,
    cmd: StorageCommand,
    snapshot_drives: Vec<RemovableDrive>,
    snapshot_volumes: Vec<RemovableVolume>,
    tx: async_channel::Sender<StorageLoopEvent>,
) {
    let spawn_err_target = storage_command_error_target(&cmd, &snapshot_drives, &snapshot_volumes);
    let tx_err = tx.clone();
    if let Err(err) = thread::Builder::new()
        .name("tema-udisks-op".to_string())
        .spawn(move || {
            zbus::block_on(async move {
                let find_drive =
                    |drive_path: &str| snapshot_drives.iter().find(|d| d.object_path == drive_path);

                let event = match cmd {
                    StorageCommand::Refresh => StorageLoopEvent::ObjectsChanged,
                    StorageCommand::Mount { object_path, open_after } => {
                        let (drive_path, label) =
                            volume_context(&object_path, &snapshot_drives, &snapshot_volumes);
                        let feedback = match call_udisks_mount(&conn, &object_path).await {
                            Ok(mount_point) => Some(StorageFeedbackKind::Mounted {
                                object_path,
                                crypto_backing_path: None,
                                drive_path,
                                label,
                                mount_point,
                                open_after,
                            }),
                            Err(err) if is_auth_dismissed_udisks_error(&err) => None,
                            Err(err) => Some(StorageFeedbackKind::Error {
                                object_path: Some(object_path),
                                target_name: label,
                                message: format_udisks_error(&err),
                            }),
                        };
                        feedback_event(feedback)
                    }
                    StorageCommand::Unmount { object_path } => {
                        let (_drive_path, label) =
                            volume_context(&object_path, &snapshot_drives, &snapshot_volumes);
                        let feedback = match call_udisks_unmount(&conn, &object_path).await {
                            Ok(()) => Some(StorageFeedbackKind::Unmounted { object_path, label }),
                            Err(err) if is_auth_dismissed_udisks_error(&err) => None,
                            Err(err) if is_busy_udisks_error(&err) => {
                                Some(StorageFeedbackKind::Busy {
                                    target_name: label,
                                    message: format_udisks_error(&err),
                                })
                            }
                            Err(err) => Some(StorageFeedbackKind::Error {
                                object_path: Some(object_path),
                                target_name: label,
                                message: format_udisks_error(&err),
                            }),
                        };
                        feedback_event(feedback)
                    }
                    StorageCommand::PowerOffDrive { drive_path } => {
                        let drive = find_drive(&drive_path);
                        let drive_name = drive
                            .map(|d| d.display_name())
                            .unwrap_or_else(|| object_path_fallback(&drive_path));

                        let feedback = 'eject: {
                            for vol in snapshot_volumes
                                .iter()
                                .filter(|v| v.drive_path == drive_path && v.is_mounted())
                            {
                                if let Err(err) = call_udisks_unmount(&conn, &vol.object_path).await
                                {
                                    if is_not_mounted_udisks_error(&err) {
                                        continue;
                                    }
                                    if is_auth_dismissed_udisks_error(&err) {
                                        break 'eject None;
                                    }
                                    let target_name = vol.display_label(Some(&drive_name));
                                    if is_busy_udisks_error(&err) {
                                        break 'eject Some(StorageFeedbackKind::Busy {
                                            target_name,
                                            message: format_udisks_error(&err),
                                        });
                                    }
                                    break 'eject Some(StorageFeedbackKind::Error {
                                        object_path: Some(vol.object_path.clone()),
                                        target_name,
                                        message: format_udisks_error(&err),
                                    });
                                }
                            }

                            for vol in snapshot_volumes.iter().filter(|v| {
                                v.drive_path == drive_path
                                    && v.kind == VolumeKind::Encrypted
                                    && !v.locked
                            }) {
                                if let Err(err) = conn
                                    .call_method(
                                        Some(UDISKS_DEST),
                                        vol.object_path.as_str(),
                                        Some(IFACE_ENCRYPTED),
                                        "Lock",
                                        &(empty_options(),),
                                    )
                                    .await
                                {
                                    if is_auth_dismissed_udisks_error(&err) {
                                        break 'eject None;
                                    }
                                    break 'eject Some(classify_lock_error(
                                        vol.object_path.clone(),
                                        vol.display_label(Some(&drive_name)),
                                        &err,
                                    ));
                                }
                            }

                            let power_method = if drive.is_some_and(|d| d.can_power_off) {
                                Some("PowerOff")
                            } else if drive.is_some_and(|d| d.ejectable) {
                                Some("Eject")
                            } else {
                                None
                            };

                            if let Some(method) = power_method {
                                if let Err(err) = conn
                                    .call_method(
                                        Some(UDISKS_DEST),
                                        drive_path.as_str(),
                                        Some(IFACE_DRIVE),
                                        method,
                                        &(empty_options(),),
                                    )
                                    .await
                                {
                                    if is_auth_dismissed_udisks_error(&err) {
                                        break 'eject None;
                                    }
                                    if is_busy_udisks_error(&err) {
                                        break 'eject Some(StorageFeedbackKind::Busy {
                                            target_name: drive_name,
                                            message: format_udisks_error(&err),
                                        });
                                    }
                                    break 'eject Some(StorageFeedbackKind::Error {
                                        object_path: Some(drive_path),
                                        target_name: drive_name,
                                        message: format_udisks_error(&err),
                                    });
                                }
                            }

                            Some(StorageFeedbackKind::Ejected { drive_path, drive_name })
                        };
                        feedback_event(feedback)
                    }
                    StorageCommand::Unlock { object_path, passphrase, mount_after, open_after } => {
                        let (drive_path, label) =
                            volume_context(&object_path, &snapshot_drives, &snapshot_volumes);
                        let unlock_res = conn
                            .call_method(
                                Some(UDISKS_DEST),
                                object_path.as_str(),
                                Some(IFACE_ENCRYPTED),
                                "Unlock",
                                &(passphrase.as_str(), empty_options()),
                            )
                            .await;
                        drop(passphrase);

                        let unlock_err_message = |err: &zbus::Error| {
                            if is_auth_dismissed_udisks_error(err) {
                                "Authentication canceled".to_string()
                            } else {
                                format_udisks_error(err)
                            }
                        };

                        let feedback = match unlock_res {
                            Ok(reply) => match reply.body().deserialize::<OwnedObjectPath>() {
                                Ok(cleartext_obj) => {
                                    let cleartext_path = cleartext_obj.as_str().to_string();
                                    if mount_after {
                                        match call_udisks_mount(&conn, &cleartext_path).await {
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
                                                message: unlock_err_message(&err),
                                            },
                                        }
                                    } else {
                                        StorageFeedbackKind::Unlocked {
                                            object_path,
                                            cleartext_path,
                                            label,
                                        }
                                    }
                                }
                                Err(err) => StorageFeedbackKind::Error {
                                    object_path: Some(object_path),
                                    target_name: label,
                                    message: format_udisks_error(&err),
                                },
                            },
                            Err(err) => StorageFeedbackKind::Error {
                                object_path: Some(object_path),
                                target_name: label,
                                message: unlock_err_message(&err),
                            },
                        };
                        StorageLoopEvent::OpFinished(feedback)
                    }
                };

                let _ = tx.send(event).await;
            });
        })
    {
        log::warn!("failed to spawn tema-udisks-op thread: {err}");
        if let Some((err_obj, err_name)) = spawn_err_target {
            let _ =
                tx_err.send_blocking(StorageLoopEvent::OpFinished(StorageFeedbackKind::Error {
                    object_path: err_obj,
                    target_name: err_name,
                    message: format!("Failed to start storage worker: {err}"),
                }));
        }
    }
}

#[cfg(test)]
mod tests {
    use zbus::names::OwnedErrorName;

    use super::*;

    #[test]
    fn extract_byte_array_vec_decodes_udisks_aay_mount_points() {
        let raw: Vec<Vec<u8>> =
            vec![b"/run/media/alice/USB\0".to_vec(), b"/mnt/backup\0\0".to_vec(), b"\0".to_vec()];
        let variant = Variant::from(raw);
        let extracted = extract_byte_array_vec(&variant);
        assert_eq!(
            decode_udisks_mount_points(&extracted),
            vec!["/run/media/alice/USB".to_string(), "/mnt/backup".to_string()]
        );
    }

    #[test]
    fn is_busy_udisks_error_recognizes_device_busy() {
        let dummy_msg = zbus::Message::method_call("/org/freedesktop/UDisks2", "Unmount")
            .build(&())
            .expect("valid dummy message");

        let busy_name = OwnedErrorName::try_from("org.freedesktop.UDisks2.Error.DeviceBusy")
            .expect("valid error name");
        let busy_err = zbus::Error::MethodError(
            busy_name,
            Some("Device is busy".to_string()),
            dummy_msg.clone(),
        );
        assert!(is_busy_udisks_error(&busy_err));

        let other_name =
            OwnedErrorName::try_from("org.freedesktop.UDisks2.Error.Failed").expect("valid name");
        let target_busy_err = zbus::Error::MethodError(
            other_name.clone(),
            Some("Error unmounting /dev/sdb1: target is busy".to_string()),
            dummy_msg.clone(),
        );
        assert!(is_busy_udisks_error(&target_busy_err));

        let unrelated_err =
            zbus::Error::MethodError(other_name, Some("Permission denied".to_string()), dummy_msg);
        assert!(!is_busy_udisks_error(&unrelated_err));
    }

    #[test]
    fn classify_lock_error_distinguishes_busy_from_hard_error() {
        let dummy_msg = zbus::Message::method_call("/org/freedesktop/UDisks2", "Lock")
            .build(&())
            .expect("valid dummy message");

        let busy_name = OwnedErrorName::try_from("org.freedesktop.UDisks2.Error.DeviceBusy")
            .expect("valid error name");
        let busy_err = zbus::Error::MethodError(
            busy_name,
            Some("Cleartext device is still in use".to_string()),
            dummy_msg.clone(),
        );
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

        let failed_name =
            OwnedErrorName::try_from("org.freedesktop.UDisks2.Error.Failed").expect("valid name");
        let hard_err = zbus::Error::MethodError(
            failed_name,
            Some("Not authorized to perform operation".to_string()),
            dummy_msg,
        );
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
        let dummy_msg = zbus::Message::method_call("/org/freedesktop/UDisks2", "Lock")
            .build(&())
            .expect("valid dummy message");
        let failed_name =
            OwnedErrorName::try_from("org.freedesktop.UDisks2.Error.Failed").expect("valid name");

        let still_in_use = zbus::Error::MethodError(
            failed_name.clone(),
            Some("Error locking /dev/sdb1: Cleartext device /dev/dm-0 is Still In Use".to_string()),
            dummy_msg.clone(),
        );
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

        let resource_busy = zbus::Error::MethodError(
            failed_name.clone(),
            Some(
                "Error powering off /dev/sdb: Error opening /dev/sdb: Device or resource busy"
                    .to_string(),
            ),
            dummy_msg.clone(),
        );
        assert!(is_busy_udisks_error(&resource_busy));

        let unrelated = zbus::Error::MethodError(
            failed_name,
            Some("Input/output error".to_string()),
            dummy_msg,
        );
        assert!(!is_busy_udisks_error(&unrelated));
    }

    #[test]
    fn is_not_mounted_and_auth_dismissed_udisks_errors() {
        let dummy_msg = zbus::Message::method_call("/org/freedesktop/UDisks2", "Unmount")
            .build(&())
            .expect("valid dummy message");

        let not_mounted = zbus::Error::MethodError(
            OwnedErrorName::try_from("org.freedesktop.UDisks2.Error.NotMounted")
                .expect("valid name"),
            Some("Device /dev/sdb1 is not mounted".to_string()),
            dummy_msg.clone(),
        );
        assert!(is_not_mounted_udisks_error(&not_mounted));
        assert!(!is_auth_dismissed_udisks_error(&not_mounted));

        let dismissed = zbus::Error::MethodError(
            OwnedErrorName::try_from("org.freedesktop.UDisks2.Error.NotAuthorizedDismissed")
                .expect("valid name"),
            Some("The authentication dialog was dismissed".to_string()),
            dummy_msg.clone(),
        );
        assert!(is_auth_dismissed_udisks_error(&dismissed));
        assert!(!is_not_mounted_udisks_error(&dismissed));

        let not_auth = zbus::Error::MethodError(
            OwnedErrorName::try_from("org.freedesktop.UDisks2.Error.NotAuthorized")
                .expect("valid name"),
            Some("Not authorized".to_string()),
            dummy_msg,
        );
        assert!(!is_not_mounted_udisks_error(&not_auth));
        assert!(!is_auth_dismissed_udisks_error(&not_auth));
    }
}
