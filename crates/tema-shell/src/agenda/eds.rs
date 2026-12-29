use std::time::{Duration, Instant};

use tema_dbus::{
    blocking::{BlockingClient, DbusError},
    bus,
    wire::{Message, Value},
};

pub const EDS_SOURCES_DEST: &str = "org.gnome.evolution.dataserver.Sources5";
pub const EDS_SOURCES_PATH: &str = "/org/gnome/evolution/dataserver/SourceManager";
pub const EDS_SOURCE_IFACE: &str = "org.gnome.evolution.dataserver.Source";
pub const EDS_CALENDAR_DEST: &str = "org.gnome.evolution.dataserver.Calendar8";
pub const EDS_CALENDAR_FACTORY_PATH: &str = "/org/gnome/evolution/dataserver/CalendarFactory";
pub const EDS_CALENDAR_FACTORY_IFACE: &str = "org.gnome.evolution.dataserver.CalendarFactory";
pub const EDS_CALENDAR_IFACE: &str = "org.gnome.evolution.dataserver.Calendar";

const EDS_TIMEOUT_SECS: u64 = 5;
const EDS_CLOSE_TIMEOUT_MS: u64 = 500;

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

fn extract_variant_str(mut v: &Value) -> Option<&str> {
    while let Value::Variant(inner) = v {
        v = inner.as_ref();
    }
    match v {
        Value::String(s) => Some(s.as_str()),
        _ => None,
    }
}

fn remaining(deadline: Instant) -> Option<Duration> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|d| !d.is_zero())
}

fn close_eds_calendar(client: &mut BlockingClient, bus_name: &str, object_path: &str) {
    let _ = client.call(
        Message::method_call(bus_name, object_path, EDS_CALENDAR_IFACE, "Close"),
        &[],
        Duration::from_millis(EDS_CLOSE_TIMEOUT_MS),
    );
}

/// Queries the session bus for enabled EDS calendars and fetches their `VEVENT` ICS blobs
/// (`(display_name, vec_of_ics_strings)`), bounded by a 5-second timeout.
/// Degrades silently (returning `Ok(Vec::new())`) when EDS is not running or has no calendars.
pub fn fetch_eds_calendars_blocking() -> Result<Vec<(String, Vec<String>)>, String> {
    let deadline = Instant::now() + Duration::from_secs(EDS_TIMEOUT_SECS);
    let Some(rem) = remaining(deadline) else {
        return Ok(Vec::new());
    };

    let mut client = match BlockingClient::connect_session(rem) {
        Ok(client) => client,
        Err(err) => {
            log::debug!("EDS session D-Bus unavailable: {err}");
            return Ok(Vec::new());
        }
    };

    let Some(rem) = remaining(deadline) else {
        log::debug!("EDS calendar fetch timed out after {EDS_TIMEOUT_SECS}s");
        return Ok(Vec::new());
    };

    let reply =
        match client.call(bus::get_managed_objects(EDS_SOURCES_DEST, EDS_SOURCES_PATH), &[], rem) {
            Ok(reply) => reply,
            Err(DbusError::TimedOut) => {
                log::debug!("EDS calendar fetch timed out after {EDS_TIMEOUT_SECS}s");
                return Ok(Vec::new());
            }
            Err(err) => {
                log::debug!("EDS GetManagedObjects failed: {err}");
                return Ok(Vec::new());
            }
        };

    let objects = match bus::decode_managed_objects(&reply.msg) {
        Ok(objs) => objs,
        Err(err) => {
            log::debug!("EDS GetManagedObjects invalid reply: {err}");
            return Ok(Vec::new());
        }
    };

    let mut sources = Vec::new();
    for ifaces in objects.values() {
        let Some(props) = ifaces.get(EDS_SOURCE_IFACE) else {
            continue;
        };

        let Some(uid) = props
            .get("UID")
            .and_then(extract_variant_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
        else {
            continue;
        };
        let Some(data) = props.get("Data").and_then(extract_variant_str) else {
            continue;
        };
        let Some(display_name) = parse_eds_source_ini(data) else {
            continue;
        };

        sources.push(EdsCalendarSource { uid, display_name });
    }

    sources.sort_by(|a, b| (&a.display_name, &a.uid).cmp(&(&b.display_name, &b.uid)));

    let mut calendars = Vec::with_capacity(sources.len());
    for source in sources {
        let Some(rem) = remaining(deadline) else {
            log::debug!("EDS calendar fetch timed out after {EDS_TIMEOUT_SECS}s");
            return Ok(Vec::new());
        };

        let open_factory = match client.call(
            Message::method_call(
                EDS_CALENDAR_DEST,
                EDS_CALENDAR_FACTORY_PATH,
                EDS_CALENDAR_FACTORY_IFACE,
                "OpenCalendar",
            )
            .arg(source.uid.as_str()),
            &[],
            rem,
        ) {
            Ok(reply) => reply,
            Err(DbusError::TimedOut) => {
                log::debug!("EDS calendar fetch timed out after {EDS_TIMEOUT_SECS}s");
                return Ok(Vec::new());
            }
            Err(err) => {
                log::debug!("EDS OpenCalendar({}) failed: {err}", source.uid);
                continue;
            }
        };

        let (object_path, bus_name) = match open_factory.msg.body() {
            [Value::String(obj), Value::String(bus)] => (obj.clone(), bus.clone()),
            _ => {
                log::debug!("EDS OpenCalendar({}) invalid reply", source.uid);
                continue;
            }
        };
        if object_path.is_empty() || bus_name.is_empty() {
            continue;
        }

        let Some(rem) = remaining(deadline) else {
            close_eds_calendar(&mut client, &bus_name, &object_path);
            log::debug!("EDS calendar fetch timed out after {EDS_TIMEOUT_SECS}s");
            return Ok(Vec::new());
        };

        if let Err(err) = client.call(
            Message::method_call(
                bus_name.as_str(),
                object_path.as_str(),
                EDS_CALENDAR_IFACE,
                "Open",
            ),
            &[],
            rem,
        ) {
            close_eds_calendar(&mut client, &bus_name, &object_path);
            if matches!(err, DbusError::TimedOut) {
                log::debug!("EDS calendar fetch timed out after {EDS_TIMEOUT_SECS}s");
                return Ok(Vec::new());
            }
            log::debug!("EDS Calendar.Open({}) failed: {err}", source.uid);
            continue;
        }

        let Some(rem) = remaining(deadline) else {
            close_eds_calendar(&mut client, &bus_name, &object_path);
            log::debug!("EDS calendar fetch timed out after {EDS_TIMEOUT_SECS}s");
            return Ok(Vec::new());
        };

        let list_res = client.call(
            Message::method_call(
                bus_name.as_str(),
                object_path.as_str(),
                EDS_CALENDAR_IFACE,
                "GetObjectList",
            )
            .arg("#t"),
            &[],
            rem,
        );

        close_eds_calendar(&mut client, &bus_name, &object_path);

        let list_reply = match list_res {
            Ok(reply) => reply,
            Err(DbusError::TimedOut) => {
                log::debug!("EDS calendar fetch timed out after {EDS_TIMEOUT_SECS}s");
                return Ok(Vec::new());
            }
            Err(err) => {
                log::debug!("EDS Calendar.GetObjectList({}) failed: {err}", source.uid);
                continue;
            }
        };

        let ics_objects = match bus::decode_string_array_reply(&list_reply.msg) {
            Ok(objs) => objs,
            Err(err) => {
                log::debug!("EDS Calendar.GetObjectList({}) invalid reply: {err}", source.uid);
                continue;
            }
        };

        calendars.push((source.display_name, ics_objects));
    }

    Ok(calendars)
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
        let direct = Value::String("abc".to_string());
        assert_eq!(extract_variant_str(&direct), Some("abc"));

        let nested = Value::Variant(Box::new(Value::String("xyz".to_string())));
        assert_eq!(extract_variant_str(&nested), Some("xyz"));

        let non_str = Value::Uint32(42);
        assert_eq!(extract_variant_str(&non_str), None);
    }
}
