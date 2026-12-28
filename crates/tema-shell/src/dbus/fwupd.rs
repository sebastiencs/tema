#[cfg(test)]
use std::process::Output;
use std::{
    collections::HashMap,
    os::fd::OwnedFd,
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};

use zbus::{
    fdo::{PropertiesChangedStream, PropertiesProxy},
    names::InterfaceName,
    OwnedVariant, Variant,
};

use super::{extract_str, notify_wakeup, unwrap_variant, update_snapshot, DbusSnapshot};

pub const FWUPD_DEST: &str = "org.freedesktop.fwupd";
pub const FWUPD_PATH: &str = "/";
pub const FWUPD_IFACE: &str = "org.freedesktop.fwupd";
pub(super) const FWUPD_IFACE_NAME: InterfaceName<'static> =
    InterfaceName::from_static_str_unchecked(FWUPD_IFACE);

const FWUPD_DEVICE_FLAG_UPDATABLE: u64 = 1u64 << 1;
const FWUPD_UPDATE_STATE_NEEDS_REBOOT: u64 = 4;
const FWUPDMGR_TIMEOUT: Duration = Duration::from_secs(180);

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

fn extract_non_empty_str(dict: &HashMap<String, OwnedVariant>, key: &str) -> Option<String> {
    dict.get(key)
        .and_then(|v| extract_str(v))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn extract_u64(v: &Variant<'_>) -> Option<u64> {
    let inner = unwrap_variant(v);
    u64::try_from(inner)
        .ok()
        .or_else(|| u32::try_from(inner).ok().map(u64::from))
}

/// Parses an `org.freedesktop.fwupd.GetDevices` dictionary entry into a [`FirmwareDevice`].
pub fn parse_fwupd_device(dict: &HashMap<String, OwnedVariant>) -> Option<FirmwareDevice> {
    let device_id = extract_non_empty_str(dict, "DeviceId")?;
    let name = extract_non_empty_str(dict, "Name")?;
    let vendor = extract_non_empty_str(dict, "Vendor").unwrap_or_default();
    let current_version = extract_non_empty_str(dict, "Version").unwrap_or_default();
    let flags = dict.get("Flags").and_then(|v| extract_u64(v)).unwrap_or(0);
    let update_state = dict
        .get("UpdateState")
        .and_then(|v| extract_u64(v))
        .unwrap_or(0);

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
pub fn parse_fwupd_release(dict: &HashMap<String, OwnedVariant>) -> Option<FirmwareRelease> {
    let version = extract_non_empty_str(dict, "Version")?;
    let summary = extract_non_empty_str(dict, "Summary")
        .or_else(|| extract_non_empty_str(dict, "Description"))
        .unwrap_or_default();

    Some(FirmwareRelease { version, summary })
}

/// Applies `org.freedesktop.fwupd` `PropertiesChanged` fields (`Percentage`, `Status`) into `state`.
pub fn apply_fwupd_properties<'a, I>(state: &mut FirmwareState, props: I) -> bool
where
    I: IntoIterator<Item = (&'a str, &'a Variant<'a>)>,
{
    let prev_percentage = state.percentage;
    let prev_status = state.status_label.clone();

    for (key, value) in props {
        let inner = unwrap_variant(value);
        match key {
            "Percentage" => {
                if let Ok(pct) = u32::try_from(inner) {
                    state.percentage = pct.min(100);
                }
            }
            "Status" => {
                if let Ok(code) = u32::try_from(inner) {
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

pub(super) async fn setup_fwupd_stream(conn: &zbus::Connection) -> Option<PropertiesChangedStream> {
    let proxy = match PropertiesProxy::builder(conn)
        .destination(FWUPD_DEST)
        .path(FWUPD_PATH)
        .build()
        .await
    {
        Ok(p) => p,
        Err(err) => {
            log::debug!("fwupd properties proxy unavailable: {err}");
            return None;
        }
    };

    match proxy.receive_properties_changed().await {
        Ok(stream) => Some(stream),
        Err(err) => {
            log::debug!("fwupd receive_properties_changed failed: {err}");
            None
        }
    }
}

/// Spawns a detached worker thread (`"tema-fwupd-op"`) to execute a firmware command
/// without blocking the D-Bus runtime loop or `DbusRuntime::drop()`.
pub(super) fn spawn_fwupd_command(
    conn: Option<zbus::Connection>,
    snapshot: Arc<Mutex<DbusSnapshot>>,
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
            guard.firmware.busy = true;
            guard.firmware.last_error = None;
            guard.firmware.percentage = 0;
            guard.firmware.status_label.clear();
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
            zbus::block_on(execute_fwupd_command(conn, &snap_bg, wake_bg.as_deref(), cmd));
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

fn is_ignorable_get_upgrades_error(err: &zbus::Error) -> bool {
    if let zbus::Error::MethodError(name, _, _) = err {
        let name_str = name.as_str();
        return name_str.ends_with(".NothingToDo") || name_str.ends_with(".NotSupported");
    }
    false
}

async fn fetch_fwupd_devices(conn: &zbus::Connection) -> Result<Vec<FirmwareDevice>, String> {
    let reply = conn
        .call_method(Some(FWUPD_DEST), FWUPD_PATH, Some(FWUPD_IFACE), "GetDevices", &())
        .await
        .map_err(|err| format!("fwupd GetDevices failed: {err}"))?;
    let dicts: Vec<HashMap<String, OwnedVariant>> = reply
        .body()
        .deserialize()
        .map_err(|err| format!("fwupd GetDevices deserialize failed: {err}"))?;

    Ok(dicts.iter().filter_map(parse_fwupd_device).collect())
}

fn apply_fwupd_devices_error(
    snapshot: &Arc<Mutex<DbusSnapshot>>,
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

async fn query_pending_reboot(conn: &zbus::Connection) -> bool {
    let Ok(proxy) = PropertiesProxy::builder(conn)
        .destination(FWUPD_DEST)
        .path(FWUPD_PATH)
        .build()
        .await
    else {
        return false;
    };
    let Ok(val) = proxy.get(FWUPD_IFACE_NAME, "PendingReboot").await else {
        return false;
    };
    bool::try_from(unwrap_variant(&val)).unwrap_or(false)
}

pub(super) async fn execute_fwupd_command(
    conn: Option<zbus::Connection>,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_fd: Option<&OwnedFd>,
    cmd: FirmwareCommand,
) {
    let Some(conn) = conn.as_ref() else {
        update_snapshot(snapshot, wakeup_fd, |snap| {
            snap.firmware.initialized = true;
            snap.firmware.available = false;
            snap.firmware.busy = false;
            snap.firmware.percentage = 0;
            snap.firmware.status_label.clear();
            true
        });
        return;
    };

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

    let mut devices = match fetch_fwupd_devices(conn).await {
        Ok(devices) => devices,
        Err(err) => {
            log::debug!("{err}");
            apply_fwupd_devices_error(
                snapshot,
                wakeup_fd,
                &cmd,
                op_error,
                cmd_mentions_reboot,
                err,
            );
            return;
        }
    };

    for device in &mut devices {
        if !device.updatable {
            continue;
        }
        match conn
            .call_method(
                Some(FWUPD_DEST),
                FWUPD_PATH,
                Some(FWUPD_IFACE),
                "GetUpgrades",
                &(&device.device_id,),
            )
            .await
        {
            Ok(reply) => {
                if let Ok(dicts) = reply
                    .body()
                    .deserialize::<Vec<HashMap<String, OwnedVariant>>>()
                {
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

    let pending_reboot = query_pending_reboot(conn).await;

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

    fn str_var(s: &str) -> OwnedVariant {
        OwnedVariant::from(zbus::Str::from(s.to_string()))
    }

    #[test]
    fn parse_device_and_release_extract_flags_and_versions() {
        let flags = FWUPD_DEVICE_FLAG_UPDATABLE;
        let device_dict = HashMap::from([
            ("DeviceId".to_string(), str_var("abc123")),
            ("Name".to_string(), str_var("System Firmware")),
            ("Vendor".to_string(), str_var("Framework")),
            ("Version".to_string(), str_var("03.05")),
            ("Flags".to_string(), OwnedVariant::from(flags)),
            ("UpdateState".to_string(), OwnedVariant::from(4u32)),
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
            ("Flags".to_string(), OwnedVariant::from(FWUPD_DEVICE_FLAG_UPDATABLE | (1u64 << 8))),
        ]);
        let parsed = parse_fwupd_device(&capability_only).expect("valid device should parse");
        assert!(parsed.updatable);
        assert!(!parsed.needs_reboot);

        let non_reboot_state = HashMap::from([
            ("DeviceId".to_string(), str_var("uefi-success")),
            ("Name".to_string(), str_var("System Firmware")),
            ("Flags".to_string(), OwnedVariant::from(1u64 << 8)),
            ("UpdateState".to_string(), OwnedVariant::from(2u32)),
        ]);
        let parsed = parse_fwupd_device(&non_reboot_state).expect("valid device should parse");
        assert!(!parsed.needs_reboot);

        let needs_reboot_u64 = HashMap::from([
            ("DeviceId".to_string(), str_var("uefi-reboot")),
            ("Name".to_string(), str_var("System Firmware")),
            ("UpdateState".to_string(), OwnedVariant::from(4u64)),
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
        let v_pct = Variant::from(65u32);
        let v_status = Variant::from(5u32);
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
        let v_over = Variant::from(140u32);
        let v_unknown = Variant::from(99u32);
        assert!(apply_fwupd_properties(
            &mut state,
            [("Percentage", &v_over), ("Status", &v_unknown)]
        ));
        assert_eq!(state.percentage, 100);
        assert_eq!(state.status_label, "Working");

        // Status 0 clears label.
        let v_idle_zero = Variant::from(0u32);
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
        let snapshot = Arc::new(Mutex::new(DbusSnapshot::default()));
        {
            let mut snap = snapshot.lock().unwrap();
            snap.firmware.available = true;
            snap.firmware.busy = true;
            snap.firmware.percentage = 75;
            snap.firmware.status_label = "Writing".to_string();
        }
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
        let snapshot = Arc::new(Mutex::new(DbusSnapshot::default()));
        snapshot.lock().unwrap().firmware.busy = true;
        let (read_fd, write_fd) = create_wakeup_pipe().unwrap();
        let write_arc = Arc::new(unsafe { OwnedFd::from_raw_fd(write_fd.as_raw_fd()) });
        std::mem::forget(write_fd);

        spawn_fwupd_command(None, Arc::clone(&snapshot), Some(write_arc), FirmwareCommand::Refresh);
        assert_eq!(drain_fd(&read_fd), 0);
        assert!(snapshot.lock().unwrap().firmware.busy);
        assert!(!snapshot.lock().unwrap().firmware.initialized);
    }
}
