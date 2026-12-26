use std::{thread, time::Duration};

use zbus::fdo::ObjectManagerProxy;

pub const EDS_SOURCES_DEST: &str = "org.gnome.evolution.dataserver.Sources5";
pub const EDS_SOURCES_PATH: &str = "/org/gnome/evolution/dataserver/SourceManager";
pub const EDS_SOURCE_IFACE: &str = "org.gnome.evolution.dataserver.Source";
pub const EDS_CALENDAR_DEST: &str = "org.gnome.evolution.dataserver.Calendar8";
pub const EDS_CALENDAR_FACTORY_PATH: &str = "/org/gnome/evolution/dataserver/CalendarFactory";
pub const EDS_CALENDAR_FACTORY_IFACE: &str = "org.gnome.evolution.dataserver.CalendarFactory";
pub const EDS_CALENDAR_IFACE: &str = "org.gnome.evolution.dataserver.Calendar";

const EDS_TIMEOUT_SECS: u64 = 5;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EdsCalendarSource {
    pub uid: String,
    pub display_name: String,
}

/// Parses an EDS `Source.Data` GKeyFile INI string, returning `Some(display_name)` iff the
/// source is enabled (`Enabled=true` or omitted) and has a `[Calendar]` section.
pub fn parse_eds_source_ini(ini: &str) -> Option<String> {
    let mut in_data_source = false;
    let mut has_calendar = false;
    let mut enabled = true;
    let mut display_name: Option<String> = None;

    for raw_line in ini.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            let section = line[1..line.len() - 1].trim();
            in_data_source = section == "Data Source";
            if section == "Calendar" {
                has_calendar = true;
            }
            continue;
        }
        if !in_data_source {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let value = value.trim();
        match key {
            "DisplayName" => {
                display_name = Some(value.to_string());
            }
            "Enabled" => {
                enabled = match value.to_ascii_lowercase().as_str() {
                    "true" | "1" => true,
                    "false" | "0" => false,
                    _ => enabled,
                };
            }
            _ => {}
        }
    }

    if has_calendar && enabled {
        Some(
            display_name
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| "Calendar".to_string()),
        )
    } else {
        None
    }
}

fn extract_variant_str(v: &zbus::Variant<'_>) -> Option<String> {
    let mut cur = v;
    while let zbus::Variant::Variant(inner) = cur {
        cur = inner.as_ref();
    }
    match cur {
        zbus::Variant::Str(s) => Some(s.as_str().to_string()),
        _ => None,
    }
}

async fn close_eds_calendar(conn: &zbus::Connection, bus_name: &str, object_path: &str) {
    let _ = conn
        .call_method(Some(bus_name), object_path, Some(EDS_CALENDAR_IFACE), "Close", &())
        .await;
}

async fn fetch_eds_calendars_async() -> Vec<(String, Vec<String>)> {
    let Ok(conn) = zbus::Connection::session().await else {
        log::debug!("EDS session D-Bus unavailable");
        return Vec::new();
    };

    let obj_mgr = match ObjectManagerProxy::builder(&conn)
        .destination(EDS_SOURCES_DEST)
        .path(EDS_SOURCES_PATH)
        .build()
        .await
    {
        Ok(proxy) => proxy,
        Err(err) => {
            log::debug!("EDS ObjectManagerProxy unavailable: {err}");
            return Vec::new();
        }
    };

    let objects = match obj_mgr.get_managed_objects().await {
        Ok(objs) => objs,
        Err(err) => {
            log::debug!("EDS GetManagedObjects failed: {err}");
            return Vec::new();
        }
    };

    let mut sources = Vec::new();
    for (_obj_path, ifaces) in &objects {
        let Some((_, props)) = ifaces
            .iter()
            .find(|(iface, _)| iface.as_str() == EDS_SOURCE_IFACE)
        else {
            continue;
        };

        let Some(uid) = props
            .get("UID")
            .and_then(|v| extract_variant_str(&**v))
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let Some(data) = props.get("Data").and_then(|v| extract_variant_str(&**v)) else {
            continue;
        };
        let Some(display_name) = parse_eds_source_ini(&data) else {
            continue;
        };

        sources.push(EdsCalendarSource { uid, display_name });
    }

    sources.sort_by(|a, b| (&a.display_name, &a.uid).cmp(&(&b.display_name, &b.uid)));

    let mut calendars = Vec::with_capacity(sources.len());
    for source in sources {
        let open_factory = match conn
            .call_method(
                Some(EDS_CALENDAR_DEST),
                EDS_CALENDAR_FACTORY_PATH,
                Some(EDS_CALENDAR_FACTORY_IFACE),
                "OpenCalendar",
                &(source.uid.as_str(),),
            )
            .await
        {
            Ok(msg) => msg,
            Err(err) => {
                log::debug!("EDS OpenCalendar({}) failed: {err}", source.uid);
                continue;
            }
        };

        let (object_path, bus_name): (String, String) = match open_factory.body().deserialize() {
            Ok(pair) => pair,
            Err(err) => {
                log::debug!("EDS OpenCalendar({}) invalid reply: {err}", source.uid);
                continue;
            }
        };
        if object_path.is_empty() || bus_name.is_empty() {
            continue;
        }

        if let Err(err) = conn
            .call_method(
                Some(bus_name.as_str()),
                object_path.as_str(),
                Some(EDS_CALENDAR_IFACE),
                "Open",
                &(),
            )
            .await
        {
            log::debug!("EDS Calendar.Open({}) failed: {err}", source.uid);
            close_eds_calendar(&conn, &bus_name, &object_path).await;
            continue;
        }

        let list_res = conn
            .call_method(
                Some(bus_name.as_str()),
                object_path.as_str(),
                Some(EDS_CALENDAR_IFACE),
                "GetObjectList",
                &("#t",),
            )
            .await;

        close_eds_calendar(&conn, &bus_name, &object_path).await;

        let list_msg = match list_res {
            Ok(msg) => msg,
            Err(err) => {
                log::debug!("EDS Calendar.GetObjectList({}) failed: {err}", source.uid);
                continue;
            }
        };

        let ics_objects: Vec<String> = match list_msg.body().deserialize() {
            Ok(objs) => objs,
            Err(err) => {
                log::debug!("EDS Calendar.GetObjectList({}) invalid reply: {err}", source.uid);
                continue;
            }
        };

        calendars.push((source.display_name, ics_objects));
    }

    calendars
}

/// Queries the session bus for enabled EDS calendars and fetches their `VEVENT` ICS blobs
/// (`(display_name, vec_of_ics_strings)`), bounded by a 5-second timeout.
/// Degrades silently (returning `Ok(Vec::new())`) when EDS is not running or has no calendars.
pub fn fetch_eds_calendars_blocking() -> Result<Vec<(String, Vec<String>)>, String> {
    zbus::block_on(async {
        let (timeout_tx, timeout_rx) = async_channel::bounded::<()>(1);
        let _ = thread::Builder::new()
            .name("tema-eds-timeout".into())
            .spawn(move || {
                thread::sleep(Duration::from_secs(EDS_TIMEOUT_SECS));
                let _ = timeout_tx.try_send(());
            });

        enum WaitOutcome {
            Done(Vec<(String, Vec<String>)>),
            Timeout,
        }

        let outcome = futures_lite::future::or(
            async { WaitOutcome::Done(fetch_eds_calendars_async().await) },
            async {
                let _ = timeout_rx.recv().await;
                WaitOutcome::Timeout
            },
        )
        .await;

        match outcome {
            WaitOutcome::Done(calendars) => Ok(calendars),
            WaitOutcome::Timeout => {
                log::debug!("EDS calendar fetch timed out after {EDS_TIMEOUT_SECS}s");
                Ok(Vec::new())
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_eds_source_ini_filters_enabled_calendars() {
        let enabled_explicit = "\
# EDS source
[Data Source]
DisplayName=Work Calendar
Enabled=true

[Calendar]
BackendName=caldav
";
        assert_eq!(parse_eds_source_ini(enabled_explicit), Some("Work Calendar".to_string()));

        let enabled_omitted = "\
[Data Source]
DisplayName = Personal
DisplayName[fr] = Personnel

[Calendar]
BackendName=local
";
        assert_eq!(parse_eds_source_ini(enabled_omitted), Some("Personal".to_string()));

        let disabled_false = "\
[Data Source]
DisplayName=Hidden
Enabled=false

[Calendar]
BackendName=local
";
        assert_eq!(parse_eds_source_ini(disabled_false), None);

        let disabled_zero = "\
[Data Source]
DisplayName=Disabled Zero
Enabled=0

[Calendar]
BackendName=local
";
        assert_eq!(parse_eds_source_ini(disabled_zero), None);

        let address_book = "\
[Data Source]
DisplayName=Contacts
Enabled=true

[Address Book]
BackendName=local
";
        assert_eq!(parse_eds_source_ini(address_book), None);

        let calendar_first_no_name = "\
[Calendar]
BackendName=local

[Data Source]
Enabled=true
";
        assert_eq!(parse_eds_source_ini(calendar_first_no_name), Some("Calendar".to_string()));

        assert_eq!(parse_eds_source_ini(""), None);
    }

    #[test]
    fn extract_variant_str_handles_direct_and_nested_variants() {
        let direct = zbus::Variant::from("abc");
        assert_eq!(extract_variant_str(&direct), Some("abc".to_string()));

        let nested = zbus::Variant::Variant(Box::new(zbus::Variant::from("xyz")));
        assert_eq!(extract_variant_str(&nested), Some("xyz".to_string()));

        let non_str = zbus::Variant::from(42u32);
        assert_eq!(extract_variant_str(&non_str), None);
    }
}
