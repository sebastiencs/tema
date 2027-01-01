//! Pure, zero-I/O message builders and reply/signal decoders for
//! `org.freedesktop.DBus` and `org.freedesktop.DBus.ObjectManager`.

use std::collections::BTreeMap;

use crate::wire::{Message, MessageType, Value, WireError};

pub const DBUS_NAME: &str = "org.freedesktop.DBus";
pub const DBUS_PATH: &str = "/org/freedesktop/DBus";
pub const DBUS_INTERFACE: &str = "org.freedesktop.DBus";
pub const OBJECT_MANAGER_INTERFACE: &str = "org.freedesktop.DBus.ObjectManager";

pub const NAME_FLAG_ALLOW_REPLACEMENT: u32 = 0x1;
pub const NAME_FLAG_REPLACE_EXISTING: u32 = 0x2;
pub const NAME_FLAG_DO_NOT_QUEUE: u32 = 0x4;

pub const REQUEST_NAME_REPLY_PRIMARY_OWNER: u32 = 1;
pub const REQUEST_NAME_REPLY_IN_QUEUE: u32 = 2;
pub const REQUEST_NAME_REPLY_EXISTS: u32 = 3;
pub const REQUEST_NAME_REPLY_ALREADY_OWNER: u32 = 4;

pub const RELEASE_NAME_REPLY_RELEASED: u32 = 1;
pub const RELEASE_NAME_REPLY_NON_EXISTENT: u32 = 2;
pub const RELEASE_NAME_REPLY_NOT_OWNER: u32 = 3;

/// Decoded `org.freedesktop.DBus.NameOwnerChanged(name, old_owner, new_owner)` signal payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NameOwnerChanged {
    pub name: String,
    pub old_owner: String,
    pub new_owner: String,
}

/// `a{sa{sv}}` — interface name -> (property name -> unwrapped variant value).
///
/// Each `a{sv}` property entry unwraps one [`Value::Variant`] layer into its inner [`Value`]
/// so callers can match `Value::String`, `Value::Boolean`, etc. directly.
pub type InterfaceProperties = BTreeMap<String, BTreeMap<String, Value>>;

/// `a{oa{sa{sv}}}` — object path -> (interface name -> (property name -> unwrapped variant value)).
pub type ManagedObjects = BTreeMap<String, InterfaceProperties>;

/// Decoded `org.freedesktop.DBus.ObjectManager.InterfacesAdded(object_path, interfaces)` signal.
#[derive(Debug, Clone, PartialEq)]
pub struct InterfacesAdded {
    pub object_path: String,
    pub interfaces: InterfaceProperties,
}

/// Decoded `org.freedesktop.DBus.ObjectManager.InterfacesRemoved(object_path, interfaces)` signal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InterfacesRemoved {
    pub object_path: String,
    pub interfaces: Vec<String>,
}

/// Builds an `org.freedesktop.DBus.RequestName` method call.
pub fn request_name(name: &str, flags: u32) -> Message {
    Message::method_call(DBUS_NAME, DBUS_PATH, DBUS_INTERFACE, "RequestName")
        .arg(name)
        .arg(flags)
}

/// Builds an `org.freedesktop.DBus.ReleaseName` method call.
pub fn release_name(name: &str) -> Message {
    Message::method_call(DBUS_NAME, DBUS_PATH, DBUS_INTERFACE, "ReleaseName").arg(name)
}

/// Builds an `org.freedesktop.DBus.GetNameOwner` method call.
pub fn get_name_owner(name: &str) -> Message {
    Message::method_call(DBUS_NAME, DBUS_PATH, DBUS_INTERFACE, "GetNameOwner").arg(name)
}

/// Builds an `org.freedesktop.DBus.ListNames` method call.
pub fn list_names() -> Message {
    Message::method_call(DBUS_NAME, DBUS_PATH, DBUS_INTERFACE, "ListNames")
}

/// Builds an `org.freedesktop.DBus.NameHasOwner` method call.
pub fn name_has_owner(name: &str) -> Message {
    Message::method_call(DBUS_NAME, DBUS_PATH, DBUS_INTERFACE, "NameHasOwner").arg(name)
}

/// Builds an `org.freedesktop.DBus.ListActivatableNames` method call.
pub fn list_activatable_names() -> Message {
    Message::method_call(DBUS_NAME, DBUS_PATH, DBUS_INTERFACE, "ListActivatableNames")
}

/// Builds an `org.freedesktop.DBus.AddMatch` method call.
pub fn add_match(rule: &str) -> Message {
    Message::method_call(DBUS_NAME, DBUS_PATH, DBUS_INTERFACE, "AddMatch").arg(rule)
}

/// Builds an `org.freedesktop.DBus.RemoveMatch` method call.
pub fn remove_match(rule: &str) -> Message {
    Message::method_call(DBUS_NAME, DBUS_PATH, DBUS_INTERFACE, "RemoveMatch").arg(rule)
}

/// Builds an `org.freedesktop.DBus.ObjectManager.GetManagedObjects` method call.
pub fn get_managed_objects(dest: &str, path: &str) -> Message {
    Message::method_call(dest, path, OBJECT_MANAGER_INTERFACE, "GetManagedObjects")
}

/// Decodes a single `BOOLEAN` (`b`) reply body (such as `NameHasOwner`).
pub fn decode_bool_reply(msg: &Message) -> Result<bool, WireError> {
    match msg.body.as_slice() {
        [Value::Boolean(b)] => Ok(*b),
        _ => Err(WireError::InvalidSignature(
            "expected single boolean body argument (b)".to_string(),
        )),
    }
}

/// Decodes a single `UINT32` (`u`) reply body (such as `RequestName` or `ReleaseName`).
pub fn decode_u32_reply(msg: &Message) -> Result<u32, WireError> {
    match msg.body.as_slice() {
        [Value::Uint32(v)] => Ok(*v),
        _ => Err(WireError::InvalidSignature("expected single u32 body argument (u)".to_string())),
    }
}

/// Decodes a single `STRING` (`s`) reply body (such as `GetNameOwner`).
pub fn decode_string_reply(msg: &Message) -> Result<String, WireError> {
    match msg.body.as_slice() {
        [Value::String(s)] => Ok(s.clone()),
        _ => {
            Err(WireError::InvalidSignature("expected single string body argument (s)".to_string()))
        }
    }
}

/// Decodes a single `ARRAY` of `STRING` (`as`) reply body (such as `ListNames`).
pub fn decode_string_array_reply(msg: &Message) -> Result<Vec<String>, WireError> {
    match msg.body.as_slice() {
        [Value::Array { elem_sig, items }] if elem_sig == "s" => decode_string_vec(items),
        _ => {
            Err(WireError::InvalidSignature("expected string array body argument (as)".to_string()))
        }
    }
}

/// Decodes an `org.freedesktop.DBus.NameOwnerChanged` signal, returning `None` if `msg` is not
/// that signal or does not carry 3 `STRING` arguments.
pub fn decode_name_owner_changed(msg: &Message) -> Option<NameOwnerChanged> {
    if msg.kind != MessageType::Signal
        || msg.interface.as_deref() != Some(DBUS_INTERFACE)
        || msg.member.as_deref() != Some("NameOwnerChanged")
    {
        return None;
    }
    match msg.body.as_slice() {
        [Value::String(name), Value::String(old_owner), Value::String(new_owner)] => {
            Some(NameOwnerChanged {
                name: name.clone(),
                old_owner: old_owner.clone(),
                new_owner: new_owner.clone(),
            })
        }
        _ => None,
    }
}

/// Decode an `org.freedesktop.DBus.NameLost(STRING name)` unicast signal.
pub fn decode_name_lost(msg: &Message) -> Option<&str> {
    if msg.kind != MessageType::Signal
        || msg.interface.as_deref() != Some(DBUS_INTERFACE)
        || msg.member.as_deref() != Some("NameLost")
    {
        return None;
    }
    match msg.body.as_slice() {
        [Value::String(name)] => Some(name.as_str()),
        _ => None,
    }
}

/// Decodes an `org.freedesktop.DBus.ObjectManager.GetManagedObjects` reply (`a{oa{sa{sv}}}`).
///
/// Each property value inside `a{sv}` has one [`Value::Variant`] layer unwrapped into its inner
/// [`Value`] so callers can match `Value::String`, `Value::Boolean`, etc. directly.
pub fn decode_managed_objects(msg: &Message) -> Result<ManagedObjects, WireError> {
    let [Value::Array { elem_sig, items }] = msg.body.as_slice() else {
        return Err(WireError::InvalidSignature(
            "expected GetManagedObjects body (a{oa{sa{sv}}})".to_string(),
        ));
    };
    if elem_sig != "{oa{sa{sv}}}" {
        return Err(WireError::InvalidSignature(format!(
            "expected array element signature {{oa{{sa{{sv}}}}}}, got {elem_sig}"
        )));
    }

    let mut objects = ManagedObjects::new();
    for item in items {
        let Value::DictEntry(key, val) = item else {
            return Err(WireError::InvalidSignature(
                "expected DictEntry in a{oa{sa{sv}}}".to_string(),
            ));
        };
        let Value::ObjectPath(path) = key.as_ref() else {
            return Err(WireError::InvalidSignature(
                "expected ObjectPath key in a{oa{sa{sv}}}".to_string(),
            ));
        };
        let ifaces = decode_interface_properties(val.as_ref())?;
        objects.insert(path.clone(), ifaces);
    }
    Ok(objects)
}

/// Decodes an `org.freedesktop.DBus.ObjectManager.InterfacesAdded` signal (`oa{sa{sv}}`).
///
/// Returns `None` if `msg` is not an `org.freedesktop.DBus.ObjectManager.InterfacesAdded` signal.
/// Each property value inside `a{sv}` has one [`Value::Variant`] layer unwrapped.
pub fn decode_interfaces_added(msg: &Message) -> Option<Result<InterfacesAdded, WireError>> {
    if msg.kind != MessageType::Signal
        || msg.interface.as_deref() != Some(OBJECT_MANAGER_INTERFACE)
        || msg.member.as_deref() != Some("InterfacesAdded")
    {
        return None;
    }

    Some(match msg.body.as_slice() {
        [Value::ObjectPath(object_path), ifaces] => decode_interface_properties(ifaces)
            .map(|interfaces| InterfacesAdded { object_path: object_path.clone(), interfaces }),
        _ => Err(WireError::InvalidSignature(
            "expected InterfacesAdded body (oa{sa{sv}})".to_string(),
        )),
    })
}

/// Decodes an `org.freedesktop.DBus.ObjectManager.InterfacesRemoved` signal (`oas`).
///
/// Returns `None` if `msg` is not an `org.freedesktop.DBus.ObjectManager.InterfacesRemoved` signal.
pub fn decode_interfaces_removed(msg: &Message) -> Option<Result<InterfacesRemoved, WireError>> {
    if msg.kind != MessageType::Signal
        || msg.interface.as_deref() != Some(OBJECT_MANAGER_INTERFACE)
        || msg.member.as_deref() != Some("InterfacesRemoved")
    {
        return None;
    }

    Some(match msg.body.as_slice() {
        [Value::ObjectPath(object_path), Value::Array { elem_sig, items }] if elem_sig == "s" => {
            decode_string_vec(items).map(|interfaces| InterfacesRemoved {
                object_path: object_path.clone(),
                interfaces,
            })
        }
        _ => Err(WireError::InvalidSignature("expected InterfacesRemoved body (oas)".to_string())),
    })
}

fn decode_string_vec(items: &[Value]) -> Result<Vec<String>, WireError> {
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Value::String(s) = item else {
            return Err(WireError::InvalidSignature(
                "expected String element in string array".to_string(),
            ));
        };
        out.push(s.clone());
    }
    Ok(out)
}

fn decode_interface_properties(value: &Value) -> Result<InterfaceProperties, WireError> {
    let Value::Array { elem_sig, items } = value else {
        return Err(WireError::InvalidSignature(
            "expected interface dictionary (a{sa{sv}})".to_string(),
        ));
    };
    if elem_sig != "{sa{sv}}" {
        return Err(WireError::InvalidSignature(format!(
            "expected array element signature {{sa{{sv}}}}, got {elem_sig}"
        )));
    }

    let mut interfaces = InterfaceProperties::new();
    for item in items {
        let Value::DictEntry(iface_key, props_val) = item else {
            return Err(WireError::InvalidSignature("expected DictEntry in a{sa{sv}}".to_string()));
        };
        let Value::String(iface_name) = iface_key.as_ref() else {
            return Err(WireError::InvalidSignature(
                "expected String interface key in a{sa{sv}}".to_string(),
            ));
        };
        let props = decode_property_dict(props_val.as_ref())?;
        interfaces.insert(iface_name.clone(), props);
    }
    Ok(interfaces)
}

fn decode_property_dict(value: &Value) -> Result<BTreeMap<String, Value>, WireError> {
    let Value::Array { elem_sig, items } = value else {
        return Err(WireError::InvalidSignature(
            "expected property dictionary (a{sv})".to_string(),
        ));
    };
    if elem_sig != "{sv}" {
        return Err(WireError::InvalidSignature(format!(
            "expected array element signature {{sv}}, got {elem_sig}"
        )));
    }

    let mut props = BTreeMap::new();
    for item in items {
        let Value::DictEntry(prop_key, prop_val) = item else {
            return Err(WireError::InvalidSignature("expected DictEntry in a{sv}".to_string()));
        };
        let Value::String(prop_name) = prop_key.as_ref() else {
            return Err(WireError::InvalidSignature(
                "expected String property key in a{sv}".to_string(),
            ));
        };
        let Value::Variant(inner) = prop_val.as_ref() else {
            return Err(WireError::InvalidSignature(
                "expected Variant property value in a{sv}".to_string(),
            ));
        };
        props.insert(prop_name.clone(), inner.as_ref().clone());
    }
    Ok(props)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip(msg: Message) -> Message {
        let bytes = msg.encode().expect("message should encode");
        let (decoded, consumed) = Message::decode(&bytes).expect("message should decode");
        assert_eq!(consumed, bytes.len());
        decoded
    }

    fn iface_properties_value(entries: Vec<(&str, Vec<(String, Value)>)>) -> Value {
        Value::Array {
            elem_sig: "{sa{sv}}".to_string(),
            items: entries
                .into_iter()
                .map(|(iface, props)| {
                    Value::DictEntry(
                        Box::new(Value::String(iface.to_string())),
                        Box::new(Value::dict_sv(props)),
                    )
                })
                .collect(),
        }
    }

    #[test]
    fn request_release_owner_list_and_match_builders_encode_valid_messages() {
        let req = round_trip(request_name(
            "org.example.Service",
            NAME_FLAG_ALLOW_REPLACEMENT | NAME_FLAG_DO_NOT_QUEUE,
        ));
        assert_eq!(req.kind, MessageType::MethodCall);
        assert_eq!(req.destination.as_deref(), Some(DBUS_NAME));
        assert_eq!(req.path(), Some(DBUS_PATH));
        assert_eq!(req.interface(), Some(DBUS_INTERFACE));
        assert_eq!(req.member(), Some("RequestName"));
        assert_eq!(
            req.body(),
            &[
                Value::String("org.example.Service".to_string()),
                Value::Uint32(NAME_FLAG_ALLOW_REPLACEMENT | NAME_FLAG_DO_NOT_QUEUE),
            ]
        );

        let rel = round_trip(release_name("org.example.Service"));
        assert_eq!(rel.member(), Some("ReleaseName"));
        assert_eq!(rel.body(), &[Value::String("org.example.Service".to_string())]);

        let owner = round_trip(get_name_owner("org.example.Service"));
        assert_eq!(owner.member(), Some("GetNameOwner"));
        assert_eq!(owner.body(), &[Value::String("org.example.Service".to_string())]);

        let names = round_trip(list_names());
        assert_eq!(names.member(), Some("ListNames"));
        assert!(names.body().is_empty());

        let rule = "type='signal',interface='org.freedesktop.DBus',member='NameOwnerChanged'";
        let add = round_trip(add_match(rule));
        assert_eq!(add.member(), Some("AddMatch"));
        assert_eq!(add.body(), &[Value::String(rule.to_string())]);

        let rem = round_trip(remove_match(rule));
        assert_eq!(rem.member(), Some("RemoveMatch"));
        assert_eq!(rem.body(), &[Value::String(rule.to_string())]);

        let gmo = round_trip(get_managed_objects("org.bluez", "/"));
        assert_eq!(gmo.destination.as_deref(), Some("org.bluez"));
        assert_eq!(gmo.path(), Some("/"));
        assert_eq!(gmo.interface(), Some(OBJECT_MANAGER_INTERFACE));
        assert_eq!(gmo.member(), Some("GetManagedObjects"));
        assert!(gmo.body().is_empty());

        let u32_reply = round_trip(
            Message::method_return(1, Some(":1.5".to_string()))
                .arg(REQUEST_NAME_REPLY_PRIMARY_OWNER),
        );
        assert_eq!(decode_u32_reply(&u32_reply), Ok(REQUEST_NAME_REPLY_PRIMARY_OWNER));
        assert!(matches!(
            decode_u32_reply(&Message::method_return(1, None)),
            Err(WireError::InvalidSignature(_))
        ));
        assert!(matches!(
            decode_u32_reply(&Message::method_return(1, None).arg("not-a-u32")),
            Err(WireError::InvalidSignature(_))
        ));

        let str_reply =
            round_trip(Message::method_return(2, Some(":1.5".to_string())).arg(":1.42"));
        assert_eq!(decode_string_reply(&str_reply), Ok(":1.42".to_string()));
        assert!(matches!(decode_string_reply(&u32_reply), Err(WireError::InvalidSignature(_))));

        let arr_reply = round_trip(Message::method_return(3, Some(":1.5".to_string())).arg(
            Value::string_array(vec!["org.freedesktop.DBus".to_string(), ":1.42".to_string()]),
        ));
        assert_eq!(
            decode_string_array_reply(&arr_reply),
            Ok(vec!["org.freedesktop.DBus".to_string(), ":1.42".to_string()])
        );
        assert!(matches!(
            decode_string_array_reply(
                &Message::method_return(3, None)
                    .arg(Value::Array { elem_sig: "u".to_string(), items: vec![] })
            ),
            Err(WireError::InvalidSignature(_))
        ));

        let has_owner = round_trip(name_has_owner("org.fcitx.Fcitx5"));
        assert_eq!(has_owner.kind, MessageType::MethodCall);
        assert_eq!(has_owner.destination.as_deref(), Some(DBUS_NAME));
        assert_eq!(has_owner.path(), Some(DBUS_PATH));
        assert_eq!(has_owner.interface(), Some(DBUS_INTERFACE));
        assert_eq!(has_owner.member(), Some("NameHasOwner"));
        assert_eq!(has_owner.body(), &[Value::String("org.fcitx.Fcitx5".to_string())]);

        let activatable = round_trip(list_activatable_names());
        assert_eq!(activatable.kind, MessageType::MethodCall);
        assert_eq!(activatable.destination.as_deref(), Some(DBUS_NAME));
        assert_eq!(activatable.path(), Some(DBUS_PATH));
        assert_eq!(activatable.interface(), Some(DBUS_INTERFACE));
        assert_eq!(activatable.member(), Some("ListActivatableNames"));
        assert!(activatable.body().is_empty());

        let bool_true = round_trip(Message::method_return(4, Some(":1.5".to_string())).arg(true));
        assert_eq!(decode_bool_reply(&bool_true), Ok(true));
        let bool_false = round_trip(Message::method_return(5, Some(":1.5".to_string())).arg(false));
        assert_eq!(decode_bool_reply(&bool_false), Ok(false));
        assert!(matches!(
            decode_bool_reply(&Message::method_return(4, None)),
            Err(WireError::InvalidSignature(_))
        ));
        assert!(matches!(decode_bool_reply(&str_reply), Err(WireError::InvalidSignature(_))));
    }

    #[test]
    fn decodes_name_owner_changed_and_ignores_other_signals() {
        let sig = round_trip(
            Message::signal(DBUS_PATH, DBUS_INTERFACE, "NameOwnerChanged")
                .arg("org.example.App")
                .arg(":1.10")
                .arg(":1.11"),
        );
        assert_eq!(
            decode_name_owner_changed(&sig),
            Some(NameOwnerChanged {
                name: "org.example.App".to_string(),
                old_owner: ":1.10".to_string(),
                new_owner: ":1.11".to_string(),
            })
        );

        let wrong_member =
            round_trip(Message::signal(DBUS_PATH, DBUS_INTERFACE, "NameAcquired").arg(":1.11"));
        assert_eq!(decode_name_owner_changed(&wrong_member), None);

        let wrong_iface = round_trip(
            Message::signal(DBUS_PATH, "org.example.Other", "NameOwnerChanged")
                .arg("a")
                .arg("b")
                .arg("c"),
        );
        assert_eq!(decode_name_owner_changed(&wrong_iface), None);

        let not_signal = round_trip(
            Message::method_call(DBUS_NAME, DBUS_PATH, DBUS_INTERFACE, "NameOwnerChanged")
                .arg("a")
                .arg("b")
                .arg("c"),
        );
        assert_eq!(decode_name_owner_changed(&not_signal), None);

        let wrong_args = round_trip(
            Message::signal(DBUS_PATH, DBUS_INTERFACE, "NameOwnerChanged")
                .arg("org.example.App")
                .arg(42u32)
                .arg(":1.11"),
        );
        assert_eq!(decode_name_owner_changed(&wrong_args), None);
    }

    #[test]
    fn decodes_name_lost_and_ignores_other_signals() {
        let sig = round_trip(
            Message::signal(DBUS_PATH, DBUS_INTERFACE, "NameLost").arg("org.example.App"),
        );
        assert_eq!(decode_name_lost(&sig), Some("org.example.App"));

        let wrong_member =
            round_trip(Message::signal(DBUS_PATH, DBUS_INTERFACE, "NameAcquired").arg(":1.11"));
        assert_eq!(decode_name_lost(&wrong_member), None);

        let wrong_iface =
            round_trip(Message::signal(DBUS_PATH, "org.example.Other", "NameLost").arg("a"));
        assert_eq!(decode_name_lost(&wrong_iface), None);

        let not_signal = round_trip(
            Message::method_call(DBUS_NAME, DBUS_PATH, DBUS_INTERFACE, "NameLost").arg("a"),
        );
        assert_eq!(decode_name_lost(&not_signal), None);

        let no_args = round_trip(Message::signal(DBUS_PATH, DBUS_INTERFACE, "NameLost"));
        assert_eq!(decode_name_lost(&no_args), None);

        let two_args = round_trip(
            Message::signal(DBUS_PATH, DBUS_INTERFACE, "NameLost")
                .arg("a")
                .arg("b"),
        );
        assert_eq!(decode_name_lost(&two_args), None);

        let wrong_arg_type =
            round_trip(Message::signal(DBUS_PATH, DBUS_INTERFACE, "NameLost").arg(42u32));
        assert_eq!(decode_name_lost(&wrong_arg_type), None);
    }

    #[test]
    fn decodes_managed_objects_interfaces_added_and_interfaces_removed() {
        let objects_val = Value::Array {
            elem_sig: "{oa{sa{sv}}}".to_string(),
            items: vec![
                Value::DictEntry(
                    Box::new(Value::ObjectPath("/org/bluez/hci0".to_string())),
                    Box::new(iface_properties_value(vec![(
                        "org.bluez.Adapter1",
                        vec![
                            ("Powered".to_string(), Value::Boolean(true)),
                            ("Alias".to_string(), Value::String("Desktop Adapter".to_string())),
                            ("Nested".to_string(), Value::Variant(Box::new(Value::Uint32(7)))),
                        ],
                    )])),
                ),
                Value::DictEntry(
                    Box::new(Value::ObjectPath("/org/bluez/empty".to_string())),
                    Box::new(iface_properties_value(vec![])),
                ),
            ],
        };

        let managed_reply =
            round_trip(Message::method_return(10, Some(":1.5".to_string())).arg(objects_val));
        let decoded = decode_managed_objects(&managed_reply).expect("valid GetManagedObjects");
        assert_eq!(decoded.len(), 2);
        let hci0 = &decoded["/org/bluez/hci0"]["org.bluez.Adapter1"];
        assert_eq!(hci0.get("Powered"), Some(&Value::Boolean(true)));
        assert_eq!(hci0.get("Alias"), Some(&Value::String("Desktop Adapter".to_string())));
        assert_eq!(hci0.get("Nested"), Some(&Value::Variant(Box::new(Value::Uint32(7)))));
        assert!(decoded["/org/bluez/empty"].is_empty());

        assert!(matches!(
            decode_managed_objects(&Message::method_return(10, None)),
            Err(WireError::InvalidSignature(_))
        ));

        let added_sig = round_trip(
            Message::signal("/", OBJECT_MANAGER_INTERFACE, "InterfacesAdded")
                .arg(Value::ObjectPath("/org/bluez/hci0/dev_AA".to_string()))
                .arg(iface_properties_value(vec![(
                    "org.bluez.Device1",
                    vec![
                        ("Connected".to_string(), Value::Boolean(false)),
                        ("Address".to_string(), Value::String("AA:BB:CC".to_string())),
                    ],
                )])),
        );
        let added = decode_interfaces_added(&added_sig)
            .expect("should match InterfacesAdded")
            .expect("valid InterfacesAdded payload");
        assert_eq!(added.object_path, "/org/bluez/hci0/dev_AA");
        assert_eq!(
            added.interfaces["org.bluez.Device1"].get("Connected"),
            Some(&Value::Boolean(false))
        );
        assert_eq!(
            added.interfaces["org.bluez.Device1"].get("Address"),
            Some(&Value::String("AA:BB:CC".to_string()))
        );

        let bad_added = round_trip(
            Message::signal("/", OBJECT_MANAGER_INTERFACE, "InterfacesAdded").arg("not-an-objpath"),
        );
        assert!(matches!(
            decode_interfaces_added(&bad_added),
            Some(Err(WireError::InvalidSignature(_)))
        ));
        assert!(decode_interfaces_added(&Message::signal(
            "/",
            OBJECT_MANAGER_INTERFACE,
            "OtherSignal"
        ))
        .is_none());

        let removed_sig = round_trip(
            Message::signal("/", OBJECT_MANAGER_INTERFACE, "InterfacesRemoved")
                .arg(Value::ObjectPath("/org/bluez/hci0/dev_AA".to_string()))
                .arg(Value::string_array(vec![
                    "org.bluez.Device1".to_string(),
                    "org.freedesktop.DBus.Properties".to_string(),
                ])),
        );
        let removed = decode_interfaces_removed(&removed_sig)
            .expect("should match InterfacesRemoved")
            .expect("valid InterfacesRemoved payload");
        assert_eq!(
            removed,
            InterfacesRemoved {
                object_path: "/org/bluez/hci0/dev_AA".to_string(),
                interfaces: vec![
                    "org.bluez.Device1".to_string(),
                    "org.freedesktop.DBus.Properties".to_string(),
                ],
            }
        );

        let bad_removed = round_trip(
            Message::signal("/", OBJECT_MANAGER_INTERFACE, "InterfacesRemoved")
                .arg(Value::ObjectPath("/org/bluez/hci0".to_string()))
                .arg(42u32),
        );
        assert!(matches!(
            decode_interfaces_removed(&bad_removed),
            Some(Err(WireError::InvalidSignature(_)))
        ));
        assert!(decode_interfaces_removed(&added_sig).is_none());
    }
}
