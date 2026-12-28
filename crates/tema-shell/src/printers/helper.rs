use std::collections::{BTreeMap, HashMap};

use super::{DiscoveredDevice, PrintersError};

pub const CUPS_PK_HELPER_DEST: &str = "org.opensuse.CupsPkHelper.Mechanism";
pub const CUPS_PK_HELPER_PATH: &str = "/";
pub const CUPS_PK_HELPER_IFACE: &str = "org.opensuse.CupsPkHelper.Mechanism";

/// Parses the flat `a{ss}` device map returned by `DevicesGet` (`"device-uri:0"`, etc.)
/// into sorted [`DiscoveredDevice`] entries, skipping file-pseudo and empty-URI entries.
pub fn parse_devices_map(raw: &HashMap<String, String>) -> Vec<DiscoveredDevice> {
    let mut by_index: BTreeMap<usize, DiscoveredDevice> = BTreeMap::new();
    for (key, value) in raw {
        let Some((field, idx_str)) = key.rsplit_once(':') else {
            continue;
        };
        let Ok(idx) = idx_str.parse::<usize>() else {
            continue;
        };
        let entry = by_index.entry(idx).or_default();
        match field {
            "device-uri" => entry.uri = value.clone(),
            "device-class" => entry.class = value.clone(),
            "device-info" => entry.info = value.clone(),
            "device-make-and-model" => entry.make_and_model = value.clone(),
            "device-id" => entry.device_id = value.clone(),
            "device-location" => entry.location = value.clone(),
            _ => {}
        }
    }

    let mut devices: Vec<DiscoveredDevice> = by_index
        .into_values()
        .filter(|dev| {
            dev.uri.contains("://") && dev.class != "file" && !dev.uri.starts_with("file://")
        })
        .collect();

    devices.sort_by(|a, b| {
        (!a.supports_everywhere(), a.info.to_lowercase(), &a.uri).cmp(&(
            !b.supports_everywhere(),
            b.info.to_lowercase(),
            &b.uri,
        ))
    });

    devices
}

/// Classifies D-Bus / `cups-pk-helper` error strings into domain [`PrintersError`] variants.
pub fn classify_helper_error(err: &str) -> PrintersError {
    // Match specific D-Bus activation errors rather than generic "NotFound",
    // which would collide with CUPS's "client-error-not-found".
    if err.contains("ServiceUnknown")
        || err.contains("NameHasNoOwner")
        || err.contains("org.freedesktop.DBus.Error.Spawn.")
    {
        return PrintersError::HelperUnavailable(err.to_string());
    }

    let lower = err.to_ascii_lowercase();
    if lower.contains("dismissed") || lower.contains("cancelled") || lower.contains("canceled") {
        return PrintersError::AuthCancelled;
    }

    if lower.contains("notauthorized")
        || lower.contains("not authorized")
        || lower.contains("notprivileged")
    {
        return PrintersError::AuthDenied(err.to_string());
    }

    PrintersError::OperationFailed(err.to_string())
}

fn check_reply_error(err_str: String) -> Result<(), PrintersError> {
    if err_str.is_empty() {
        Ok(())
    } else {
        Err(classify_helper_error(&err_str))
    }
}

async fn call_helper_with_auth<B, R>(
    conn: &zbus::Connection,
    method: &str,
    body: &B,
) -> Result<R, PrintersError>
where
    B: serde::ser::Serialize + zbus::zvariant::DynamicType,
    R: for<'d> zbus::zvariant::DynamicDeserialize<'d>,
{
    let proxy = zbus::proxy::Builder::<zbus::Proxy<'_>>::new(conn)
        .destination(CUPS_PK_HELPER_DEST)
        .path(CUPS_PK_HELPER_PATH)
        .interface(CUPS_PK_HELPER_IFACE)
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await
        .map_err(|err| classify_helper_error(&err.to_string()))?;
    let reply: Option<R> = proxy
        .call_with_flags(method, zbus::proxy::MethodFlags::ALLOW_INTERACTIVE_AUTH, body)
        .await
        .map_err(|err| classify_helper_error(&err.to_string()))?;
    reply.ok_or_else(|| {
        PrintersError::OperationFailed(format!("cups-pk-helper {method} returned no reply"))
    })
}

async fn call_helper_status<B>(
    conn: &zbus::Connection,
    method: &str,
    body: &B,
) -> Result<(), PrintersError>
where
    B: serde::ser::Serialize + zbus::zvariant::DynamicType,
{
    let err_str: String = call_helper_with_auth(conn, method, body).await?;
    check_reply_error(err_str)
}

/// Checks whether `org.opensuse.CupsPkHelper.Mechanism` is currently owned or D-Bus-activatable
/// without invoking any Polkit-gated method.
pub async fn check_helper_available(conn: &zbus::Connection) -> bool {
    let Ok(bus_name) = zbus::names::BusName::try_from(CUPS_PK_HELPER_DEST) else {
        return false;
    };
    let Ok(dbus) = zbus::fdo::DBusProxy::new(conn).await else {
        return false;
    };
    if matches!(dbus.name_has_owner(bus_name).await, Ok(true)) {
        return true;
    }
    match dbus.list_activatable_names().await {
        Ok(names) => names
            .iter()
            .any(|name| name.as_str() == CUPS_PK_HELPER_DEST),
        Err(_) => false,
    }
}

/// Discovers local and network printers via `DevicesGet`.
pub async fn devices_get(
    conn: &zbus::Connection,
    timeout_secs: i32,
) -> Result<Vec<DiscoveredDevice>, PrintersError> {
    let (err_str, raw_map): (String, HashMap<String, String>) = call_helper_with_auth(
        conn,
        "DevicesGet",
        &(timeout_secs, 0i32, Vec::<String>::new(), Vec::<String>::new()),
    )
    .await?;
    check_reply_error(err_str)?;
    Ok(parse_devices_map(&raw_map))
}

/// Adds a new printer queue and immediately enables it and sets it to accept jobs.
pub async fn printer_add_and_enable(
    conn: &zbus::Connection,
    name: &str,
    uri: &str,
    ppd: &str,
    info: &str,
    location: &str,
) -> Result<(), PrintersError> {
    call_helper_status(conn, "PrinterAdd", &(name, uri, ppd, info, location)).await?;
    printer_set_enabled(conn, name, true).await?;
    printer_set_accept_jobs(conn, name, true).await
}

/// Removes a configured printer queue.
pub async fn printer_delete(conn: &zbus::Connection, name: &str) -> Result<(), PrintersError> {
    call_helper_status(conn, "PrinterDelete", &(name,)).await
}

/// Sets the system-wide default printer queue.
pub async fn printer_set_default(conn: &zbus::Connection, name: &str) -> Result<(), PrintersError> {
    call_helper_status(conn, "PrinterSetDefault", &(name,)).await
}

/// Enables or pauses a printer queue.
pub async fn printer_set_enabled(
    conn: &zbus::Connection,
    name: &str,
    enabled: bool,
) -> Result<(), PrintersError> {
    call_helper_status(conn, "PrinterSetEnabled", &(name, enabled)).await
}

/// Sets whether a printer queue accepts incoming print jobs.
pub async fn printer_set_accept_jobs(
    conn: &zbus::Connection,
    name: &str,
    accepting: bool,
) -> Result<(), PrintersError> {
    call_helper_status(conn, "PrinterSetAcceptJobs", &(name, accepting, "")).await
}

/// Sets whether a printer queue is shared on the network.
pub async fn printer_set_shared(
    conn: &zbus::Connection,
    name: &str,
    shared: bool,
) -> Result<(), PrintersError> {
    call_helper_status(conn, "PrinterSetShared", &(name, shared)).await
}

/// Updates printer metadata, device URI, sharing state, and optionally replaces its PPD/driver.
pub async fn printer_update_details(
    conn: &zbus::Connection,
    name: &str,
    info: &str,
    location: &str,
    device_uri: &str,
    shared: bool,
    new_ppd: Option<&str>,
) -> Result<(), PrintersError> {
    if let Some(ppd) = new_ppd {
        call_helper_status(conn, "PrinterAdd", &(name, device_uri, ppd, info, location)).await?;
        if info.is_empty() {
            call_helper_status(conn, "PrinterSetInfo", &(name, "")).await?;
        }
        if location.is_empty() {
            call_helper_status(conn, "PrinterSetLocation", &(name, "")).await?;
        }
        printer_set_shared(conn, name, shared).await
    } else {
        call_helper_status(conn, "PrinterSetInfo", &(name, info)).await?;
        call_helper_status(conn, "PrinterSetLocation", &(name, location)).await?;
        call_helper_status(conn, "PrinterSetDevice", &(name, device_uri)).await?;
        printer_set_shared(conn, name, shared).await
    }
}

/// Applies per-printer default option updates (`Some(val)`) or removals (`None`).
pub async fn printer_save_options(
    conn: &zbus::Connection,
    name: &str,
    changes: &BTreeMap<String, Option<String>>,
) -> Result<(), PrintersError> {
    for (option, value) in changes {
        match value {
            Some(val) => {
                call_helper_status(
                    conn,
                    "PrinterAddOptionDefault",
                    &(name, option.as_str(), vec![val.as_str()]),
                )
                .await?;
            }
            None => {
                call_helper_status(conn, "PrinterDeleteOptionDefault", &(name, option.as_str()))
                    .await?;
            }
        }
    }
    Ok(())
}

/// Cancels a print job without purging its history.
pub async fn job_cancel(conn: &zbus::Connection, job_id: i32) -> Result<(), PrintersError> {
    call_helper_status(conn, "JobCancelPurge", &(job_id, false)).await
}

/// Places an indefinite hold on a print job.
pub async fn job_hold(conn: &zbus::Connection, job_id: i32) -> Result<(), PrintersError> {
    call_helper_status(conn, "JobSetHoldUntil", &(job_id, "indefinite")).await
}

/// Releases a held print job.
pub async fn job_resume(conn: &zbus::Connection, job_id: i32) -> Result<(), PrintersError> {
    call_helper_status(conn, "JobSetHoldUntil", &(job_id, "no-hold")).await
}

/// Restarts a stopped print job.
pub async fn job_restart(conn: &zbus::Connection, job_id: i32) -> Result<(), PrintersError> {
    call_helper_status(conn, "JobRestart", &(job_id,)).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_devices_map_groups_by_index_filters_file_and_sorts_ipp_first() {
        let mut raw = HashMap::new();
        // Index 0: file URI should be filtered out
        raw.insert("device-uri:0".into(), "file".into());
        raw.insert("device-class:0".into(), "file".into());
        raw.insert("device-info:0".into(), "File Printer".into());

        // Index 1: socket printer (not driverless everywhere)
        raw.insert("device-uri:1".into(), "socket://192.168.1.50:9100".into());
        raw.insert("device-class:1".into(), "network".into());
        raw.insert("device-info:1".into(), "Alpha Socket Printer".into());
        raw.insert("device-make-and-model:1".into(), "Generic PCL".into());

        // Index 2: IPP printer (supports_everywhere == true, should sort before socket)
        raw.insert("device-uri:2".into(), "ipp://printer.local/ipp/print".into());
        raw.insert("device-class:2".into(), "network".into());
        raw.insert("device-info:2".into(), "Zebra IPP".into());
        raw.insert("device-make-and-model:2".into(), "Zebra Laser".into());
        raw.insert("device-id:2".into(), "MFG:Zebra;MDL:Laser;".into());
        raw.insert("device-location:2".into(), "Room 101".into());

        // Index 3: dnssd printer with earlier alphabetical info than index 2
        raw.insert("device-uri:3".into(), "dnssd://Brother._ipp._tcp.local/".into());
        raw.insert("device-class:3".into(), "network".into());
        raw.insert("device-info:3".into(), "brother MFC".into());

        // Index 4: class == "file" with non-file URI should also be filtered out
        raw.insert("device-uri:4".into(), "cups-pdf:/".into());
        raw.insert("device-class:4".into(), "file".into());
        raw.insert("device-info:4".into(), "PDF".into());

        // Index 5: missing device-uri (empty URI) should be filtered out
        raw.insert("device-class:5".into(), "direct".into());
        raw.insert("device-info:5".into(), "No URI".into());

        // Index 6..7: bare CUPS backend scheme placeholders (no "://") should be filtered out
        raw.insert("device-uri:6".into(), "socket".into());
        raw.insert("device-class:6".into(), "network".into());
        raw.insert("device-info:6".into(), "AppSocket/HP JetDirect".into());

        raw.insert("device-uri:7".into(), "ipp".into());
        raw.insert("device-class:7".into(), "network".into());
        raw.insert("device-info:7".into(), "Internet Printing Protocol (ipp)".into());

        // Malformed keys should be ignored without panicking
        raw.insert("no-colon".into(), "ignored".into());
        raw.insert("device-uri:abc".into(), "ipp://ignored".into());

        let devices = parse_devices_map(&raw);
        assert_eq!(devices.len(), 3);

        assert_eq!(devices[0].uri, "dnssd://Brother._ipp._tcp.local/");
        assert_eq!(devices[0].info, "brother MFC");
        assert!(devices[0].supports_everywhere());

        assert_eq!(devices[1].uri, "ipp://printer.local/ipp/print");
        assert_eq!(devices[1].class, "network");
        assert_eq!(devices[1].info, "Zebra IPP");
        assert_eq!(devices[1].make_and_model, "Zebra Laser");
        assert_eq!(devices[1].device_id, "MFG:Zebra;MDL:Laser;");
        assert_eq!(devices[1].location, "Room 101");
        assert!(devices[1].supports_everywhere());

        assert_eq!(devices[2].uri, "socket://192.168.1.50:9100");
        assert!(!devices[2].supports_everywhere());
    }

    #[test]
    fn classify_helper_error_distinguishes_auth_missing_and_cups_errors() {
        assert!(matches!(
            classify_helper_error("org.freedesktop.DBus.Error.ServiceUnknown: not provided"),
            PrintersError::HelperUnavailable(_)
        ));
        assert!(matches!(
            classify_helper_error("org.freedesktop.DBus.Error.NameHasNoOwner: no owner"),
            PrintersError::HelperUnavailable(_)
        ));
        assert!(matches!(
            classify_helper_error("org.freedesktop.DBus.Error.Spawn.ExecFailed: failed"),
            PrintersError::HelperUnavailable(_)
        ));

        // Generic "NotFound" / CUPS "client-error-not-found" must NOT map to HelperUnavailable.
        assert!(matches!(
            classify_helper_error("client-error-not-found"),
            PrintersError::OperationFailed(msg) if msg == "client-error-not-found"
        ));

        assert!(matches!(
            classify_helper_error("Authentication dialog was dismissed"),
            PrintersError::AuthCancelled
        ));
        assert!(matches!(
            classify_helper_error("User Cancelled the operation"),
            PrintersError::AuthCancelled
        ));
        assert!(matches!(
            classify_helper_error("Action canceled by user"),
            PrintersError::AuthCancelled
        ));

        assert!(matches!(
            classify_helper_error("org.opensuse.CupsPkHelper.Mechanism.NotAuthorized"),
            PrintersError::AuthDenied(_)
        ));
        assert!(matches!(
            classify_helper_error("User is not authorized to perform this action"),
            PrintersError::AuthDenied(_)
        ));
        assert!(matches!(
            classify_helper_error("NotPrivileged: polkit rejected"),
            PrintersError::AuthDenied(_)
        ));

        assert!(matches!(
            classify_helper_error("server-error-internal-error"),
            PrintersError::OperationFailed(msg) if msg == "server-error-internal-error"
        ));
    }
}
