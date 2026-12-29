use std::{
    collections::{BTreeMap, HashMap},
    time::Duration,
};

use tema_dbus::{
    blocking::BlockingClient,
    wire::{Message, Value},
};

use super::{DiscoveredDevice, PrintersError};

pub const CUPS_PK_HELPER_DEST: &str = "org.opensuse.CupsPkHelper.Mechanism";
pub const CUPS_PK_HELPER_PATH: &str = "/";
pub const CUPS_PK_HELPER_IFACE: &str = "org.opensuse.CupsPkHelper.Mechanism";

const HELPER_CALL_TIMEOUT: Duration = Duration::from_secs(120);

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

fn call_helper_with_auth(
    client: &mut BlockingClient,
    method: &str,
    args: Vec<Value>,
) -> Result<Message, PrintersError> {
    let mut msg = Message::method_call(
        CUPS_PK_HELPER_DEST,
        CUPS_PK_HELPER_PATH,
        CUPS_PK_HELPER_IFACE,
        method,
    )
    .allow_interactive_auth();
    for arg in args {
        msg.add_value(arg);
    }
    let reply = client
        .call(msg, &[], HELPER_CALL_TIMEOUT)
        .map_err(|err| classify_helper_error(&err.to_string()))?;
    Ok(reply.msg)
}

fn call_helper_status(
    client: &mut BlockingClient,
    method: &str,
    args: Vec<Value>,
) -> Result<(), PrintersError> {
    let reply = call_helper_with_auth(client, method, args)?;
    let err_str = tema_dbus::bus::decode_string_reply(&reply).map_err(|err| {
        PrintersError::OperationFailed(format!(
            "cups-pk-helper {method} returned invalid reply: {err}"
        ))
    })?;
    check_reply_error(err_str)
}

fn decode_devices_get_reply(
    reply: &Message,
) -> Result<(String, HashMap<String, String>), PrintersError> {
    let [Value::String(err_str), Value::Array { elem_sig, items }] = reply.body() else {
        return Err(PrintersError::OperationFailed(
            "cups-pk-helper DevicesGet returned invalid reply".to_string(),
        ));
    };
    if elem_sig != "{ss}" {
        return Err(PrintersError::OperationFailed(
            "cups-pk-helper DevicesGet returned invalid reply".to_string(),
        ));
    }
    let mut raw_map = HashMap::with_capacity(items.len());
    for item in items {
        let Value::DictEntry(k, v) = item else {
            return Err(PrintersError::OperationFailed(
                "cups-pk-helper DevicesGet returned invalid reply".to_string(),
            ));
        };
        let (Value::String(key), Value::String(val)) = (k.as_ref(), v.as_ref()) else {
            return Err(PrintersError::OperationFailed(
                "cups-pk-helper DevicesGet returned invalid reply".to_string(),
            ));
        };
        raw_map.insert(key.clone(), val.clone());
    }
    Ok((err_str.clone(), raw_map))
}

/// Checks whether `org.opensuse.CupsPkHelper.Mechanism` is currently owned or D-Bus-activatable
/// without invoking any Polkit-gated method.
pub fn check_helper_available(client: &mut BlockingClient) -> bool {
    if let Ok(reply) =
        client.call(tema_dbus::bus::name_has_owner(CUPS_PK_HELPER_DEST), &[], HELPER_CALL_TIMEOUT)
    {
        if matches!(tema_dbus::bus::decode_bool_reply(&reply.msg), Ok(true)) {
            return true;
        }
    }
    let Ok(reply) = client.call(tema_dbus::bus::list_activatable_names(), &[], HELPER_CALL_TIMEOUT)
    else {
        return false;
    };
    match tema_dbus::bus::decode_string_array_reply(&reply.msg) {
        Ok(names) => names.iter().any(|name| name == CUPS_PK_HELPER_DEST),
        Err(_) => false,
    }
}

/// Discovers local and network printers via `DevicesGet`.
pub fn devices_get(
    client: &mut BlockingClient,
    timeout_secs: i32,
) -> Result<Vec<DiscoveredDevice>, PrintersError> {
    let reply = call_helper_with_auth(
        client,
        "DevicesGet",
        vec![
            Value::Int32(timeout_secs),
            Value::Int32(0),
            Value::string_array(Vec::new()),
            Value::string_array(Vec::new()),
        ],
    )?;
    let (err_str, raw_map) = decode_devices_get_reply(&reply)?;
    check_reply_error(err_str)?;
    Ok(parse_devices_map(&raw_map))
}

/// Adds a new printer queue and immediately enables it and sets it to accept jobs.
pub fn printer_add_and_enable(
    client: &mut BlockingClient,
    name: &str,
    uri: &str,
    ppd: &str,
    info: &str,
    location: &str,
) -> Result<(), PrintersError> {
    call_helper_status(
        client,
        "PrinterAdd",
        vec![name.into(), uri.into(), ppd.into(), info.into(), location.into()],
    )?;
    printer_set_enabled(client, name, true)?;
    printer_set_accept_jobs(client, name, true)
}

/// Removes a configured printer queue.
pub fn printer_delete(client: &mut BlockingClient, name: &str) -> Result<(), PrintersError> {
    call_helper_status(client, "PrinterDelete", vec![name.into()])
}

/// Sets the system-wide default printer queue.
pub fn printer_set_default(client: &mut BlockingClient, name: &str) -> Result<(), PrintersError> {
    call_helper_status(client, "PrinterSetDefault", vec![name.into()])
}

/// Enables or pauses a printer queue.
pub fn printer_set_enabled(
    client: &mut BlockingClient,
    name: &str,
    enabled: bool,
) -> Result<(), PrintersError> {
    call_helper_status(client, "PrinterSetEnabled", vec![name.into(), enabled.into()])
}

/// Sets whether a printer queue accepts incoming print jobs.
pub fn printer_set_accept_jobs(
    client: &mut BlockingClient,
    name: &str,
    accepting: bool,
) -> Result<(), PrintersError> {
    call_helper_status(
        client,
        "PrinterSetAcceptJobs",
        vec![name.into(), accepting.into(), "".into()],
    )
}

/// Sets whether a printer queue is shared on the network.
pub fn printer_set_shared(
    client: &mut BlockingClient,
    name: &str,
    shared: bool,
) -> Result<(), PrintersError> {
    call_helper_status(client, "PrinterSetShared", vec![name.into(), shared.into()])
}

/// Updates printer metadata, device URI, sharing state, and optionally replaces its PPD/driver.
pub fn printer_update_details(
    client: &mut BlockingClient,
    name: &str,
    info: &str,
    location: &str,
    device_uri: &str,
    shared: bool,
    new_ppd: Option<&str>,
) -> Result<(), PrintersError> {
    if let Some(ppd) = new_ppd {
        call_helper_status(
            client,
            "PrinterAdd",
            vec![name.into(), device_uri.into(), ppd.into(), info.into(), location.into()],
        )?;
        if info.is_empty() {
            call_helper_status(client, "PrinterSetInfo", vec![name.into(), "".into()])?;
        }
        if location.is_empty() {
            call_helper_status(client, "PrinterSetLocation", vec![name.into(), "".into()])?;
        }
        printer_set_shared(client, name, shared)
    } else {
        call_helper_status(client, "PrinterSetInfo", vec![name.into(), info.into()])?;
        call_helper_status(client, "PrinterSetLocation", vec![name.into(), location.into()])?;
        call_helper_status(client, "PrinterSetDevice", vec![name.into(), device_uri.into()])?;
        printer_set_shared(client, name, shared)
    }
}

/// Applies per-printer default option updates (`Some(val)`) or removals (`None`).
pub fn printer_save_options(
    client: &mut BlockingClient,
    name: &str,
    changes: &BTreeMap<String, Option<String>>,
) -> Result<(), PrintersError> {
    for (option, value) in changes {
        match value {
            Some(val) => {
                call_helper_status(
                    client,
                    "PrinterAddOptionDefault",
                    vec![
                        name.into(),
                        option.as_str().into(),
                        Value::string_array(vec![val.clone()]),
                    ],
                )?;
            }
            None => {
                call_helper_status(
                    client,
                    "PrinterDeleteOptionDefault",
                    vec![name.into(), option.as_str().into()],
                )?;
            }
        }
    }
    Ok(())
}

/// Cancels a print job without purging its history.
pub fn job_cancel(client: &mut BlockingClient, job_id: i32) -> Result<(), PrintersError> {
    call_helper_status(client, "JobCancelPurge", vec![job_id.into(), false.into()])
}

/// Places an indefinite hold on a print job.
pub fn job_hold(client: &mut BlockingClient, job_id: i32) -> Result<(), PrintersError> {
    call_helper_status(client, "JobSetHoldUntil", vec![job_id.into(), "indefinite".into()])
}

/// Releases a held print job.
pub fn job_resume(client: &mut BlockingClient, job_id: i32) -> Result<(), PrintersError> {
    call_helper_status(client, "JobSetHoldUntil", vec![job_id.into(), "no-hold".into()])
}

/// Restarts a stopped print job.
pub fn job_restart(client: &mut BlockingClient, job_id: i32) -> Result<(), PrintersError> {
    call_helper_status(client, "JobRestart", vec![job_id.into()])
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

    fn read_frame(stream: &mut std::os::unix::net::UnixStream) -> Message {
        use std::io::Read;
        let mut hdr = [0u8; 16];
        stream.read_exact(&mut hdr).unwrap();
        let frame_len = Message::peek_frame_len(&hdr).unwrap().unwrap();
        let mut full = vec![0u8; frame_len];
        full[..16].copy_from_slice(&hdr);
        stream.read_exact(&mut full[16..]).unwrap();
        let (msg, consumed) = Message::decode(&full).unwrap();
        assert_eq!(consumed, frame_len);
        msg
    }

    fn mock_client() -> (BlockingClient, std::os::unix::net::UnixStream) {
        use std::{collections::VecDeque, os::unix::net::UnixStream};
        let (client_stream, server_stream) = UnixStream::pair().unwrap();
        let client = BlockingClient::from_handshake(tema_dbus::handshake::HandshakeResult {
            stream: client_stream,
            unique_name: ":1.99".to_string(),
            unix_fds_supported: false,
            buffered_bytes: Vec::new(),
            buffered_fds: VecDeque::new(),
        });
        (client, server_stream)
    }

    #[test]
    fn blocking_helper_wire_calls_set_interactive_auth_and_decode_replies() {
        use {
            std::{io::Write, thread},
            tema_dbus::wire::{MessageType, FLAG_ALLOW_INTERACTIVE_AUTHORIZATION},
        };

        let (mut client, mut server) = mock_client();
        let server_thread = thread::spawn(move || {
            // 1. check_helper_available: NameHasOwner -> false, ListActivatableNames -> [CUPS_PK_HELPER_DEST]
            let req1 = read_frame(&mut server);
            assert_eq!(req1.member(), Some("NameHasOwner"));
            assert_eq!(req1.body(), &[Value::String(CUPS_PK_HELPER_DEST.into())]);
            server
                .write_all(
                    &Message::method_return(req1.serial(), Some(":1.99".into()))
                        .arg(false)
                        .encode()
                        .unwrap(),
                )
                .unwrap();

            let req2 = read_frame(&mut server);
            assert_eq!(req2.member(), Some("ListActivatableNames"));
            server
                .write_all(
                    &Message::method_return(req2.serial(), Some(":1.99".into()))
                        .arg(Value::string_array(vec![CUPS_PK_HELPER_DEST.to_string()]))
                        .encode()
                        .unwrap(),
                )
                .unwrap();

            // 2. devices_get: sets ALLOW_INTERACTIVE_AUTH and returns (s, a{ss})
            let req3 = read_frame(&mut server);
            assert_eq!(req3.kind, MessageType::MethodCall);
            assert_ne!(req3.flags & FLAG_ALLOW_INTERACTIVE_AUTHORIZATION, 0);
            assert_eq!(req3.destination(), Some(CUPS_PK_HELPER_DEST));
            assert_eq!(req3.path(), Some(CUPS_PK_HELPER_PATH));
            assert_eq!(req3.interface(), Some(CUPS_PK_HELPER_IFACE));
            assert_eq!(req3.member(), Some("DevicesGet"));
            assert_eq!(
                req3.body(),
                &[
                    Value::Int32(10),
                    Value::Int32(0),
                    Value::string_array(Vec::new()),
                    Value::string_array(Vec::new()),
                ]
            );
            let devices_map = Value::Array {
                elem_sig: "{ss}".to_string(),
                items: vec![
                    Value::DictEntry(
                        Box::new(Value::String("device-uri:0".into())),
                        Box::new(Value::String("ipp://printer.local/ipp/print".into())),
                    ),
                    Value::DictEntry(
                        Box::new(Value::String("device-info:0".into())),
                        Box::new(Value::String("Office Printer".into())),
                    ),
                ],
            };
            server
                .write_all(
                    &Message::method_return(req3.serial(), Some(":1.99".into()))
                        .arg("")
                        .arg(devices_map)
                        .encode()
                        .unwrap(),
                )
                .unwrap();

            // 3. printer_set_enabled: sets ALLOW_INTERACTIVE_AUTH and checks empty error string
            let req4 = read_frame(&mut server);
            assert_ne!(req4.flags & FLAG_ALLOW_INTERACTIVE_AUTHORIZATION, 0);
            assert_eq!(req4.member(), Some("PrinterSetEnabled"));
            assert_eq!(req4.body(), &[Value::String("Office".into()), Value::Boolean(true)]);
            server
                .write_all(
                    &Message::method_return(req4.serial(), Some(":1.99".into()))
                        .arg("")
                        .encode()
                        .unwrap(),
                )
                .unwrap();
        });

        assert!(check_helper_available(&mut client));
        let devices = devices_get(&mut client, 10).unwrap();
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].uri, "ipp://printer.local/ipp/print");
        assert_eq!(devices[0].info, "Office Printer");
        printer_set_enabled(&mut client, "Office", true).unwrap();
        server_thread.join().unwrap();
    }
}
