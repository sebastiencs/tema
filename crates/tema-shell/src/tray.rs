use std::{collections::HashMap, sync::Arc};

use tema_dbus::wire::Value;

pub const MAX_DBUSMENU_DEPTH: usize = 8;

/// Snapshot of a single registered `StatusNotifierItem`.
#[derive(Clone, Debug, PartialEq)]
pub struct TrayItem {
    pub service: String,
    pub bus_name: String,
    pub object_path: String,
    pub id: String,
    pub title: String,
    pub icon_name: String,
    pub icon_theme_path: Option<String>,
    pub icon_pixmap: Option<(u32, u32, Vec<u8>)>,
    pub menu_path: Option<String>,
    pub passive: bool,
}

/// Combined SNI tray state published from the D-Bus runtime to the UI thread.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TrayState {
    pub items: Vec<TrayItem>,
    pub open_menu: Option<OpenTrayMenu>,
}

/// Currently open `com.canonical.dbusmenu` tree for a tray item.
#[derive(Clone, Debug, PartialEq)]
pub struct OpenTrayMenu {
    pub bus_name: String,
    pub menu_path: String,
    pub revision: u32,
    pub items: Vec<MenuItem>,
}

/// Single node in a `com.canonical.dbusmenu` hierarchy.
#[derive(Clone, Debug, PartialEq)]
pub struct MenuItem {
    pub id: i32,
    pub label: String,
    pub enabled: bool,
    pub visible: bool,
    pub is_separator: bool,
    pub toggle_type: Option<String>,
    pub toggle_state: i32,
    pub icon_name: Option<String>,
    pub icon_data: Option<Arc<[u8]>>,
    pub shortcut: Option<String>,
    pub children_display: Option<String>,
    pub children: Vec<MenuItem>,
}

impl MenuItem {
    /// Returns `true` when this item represents a submenu parent (either has parsed children
    /// or advertises `children-display == "submenu"` for lazy population).
    pub fn is_submenu(&self) -> bool {
        !self.is_separator
            && (!self.children.is_empty() || self.children_display.as_deref() == Some("submenu"))
    }
}

/// Commands dispatched from the UI thread to the D-Bus runtime for tray actions.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TrayCommand {
    Activate { bus_name: String, object_path: String, x: i32, y: i32 },
    OpenMenu { bus_name: String, menu_path: String },
    PrepareSubmenu { bus_name: String, menu_path: String, id: i32 },
    ClickMenuItem { bus_name: String, menu_path: String, id: i32 },
    CloseMenu,
}

/// Split an SNI `RegisterStatusNotifierItem(service)` argument and D-Bus sender into `(bus_name, object_path)`.
pub fn parse_sni_service(service: &str, sender: &str) -> (String, String) {
    if service.starts_with('/') {
        return (sender.to_string(), service.to_string());
    }
    if let Some((bus, path)) = service.split_once('/') {
        return (bus.to_string(), format!("/{path}"));
    }
    let bus_name = if service.is_empty() { sender } else { service };
    (bus_name.to_string(), "/StatusNotifierItem".to_string())
}

/// Strip DBusMenu/GTK mnemonic underscores (`"_Quit"` -> `"Quit"`, `"A__B"` -> `"A_B"`).
pub fn strip_mnemonic(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        if c == '_' {
            if let Some(next) = chars.next() {
                out.push(next);
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Parse a `com.canonical.dbusmenu` `GetLayout` node `(ia{sv}av)` into a [`MenuItem`] tree (depth-capped at 8).
pub fn parse_dbusmenu_node(
    id: i32,
    props: &HashMap<String, Value>,
    children: &[Value],
) -> MenuItem {
    parse_dbusmenu_node_depth(id, props, children, 0)
}

fn unwrap_value(mut v: &Value) -> &Value {
    while let Value::Variant(inner) = v {
        v = inner.as_ref();
    }
    v
}

fn value_as_str(v: &Value) -> Option<&str> {
    match unwrap_value(v) {
        Value::String(s) => Some(s.as_str()),
        _ => None,
    }
}

fn value_as_bool(v: &Value) -> Option<bool> {
    match unwrap_value(v) {
        Value::Boolean(b) => Some(*b),
        _ => None,
    }
}

fn value_as_i32(v: &Value) -> Option<i32> {
    match unwrap_value(v) {
        Value::Int32(i) => Some(*i),
        _ => None,
    }
}

fn format_shortcut_token(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mapped = match trimmed.to_ascii_lowercase().as_str() {
        "control" | "ctrl" => "Ctrl".to_string(),
        "alt" => "Alt".to_string(),
        "shift" => "Shift".to_string(),
        "super" | "meta" => "Super".to_string(),
        "return" | "enter" => "Enter".to_string(),
        "escape" | "esc" => "Esc".to_string(),
        "space" => "Space".to_string(),
        "backspace" => "Backspace".to_string(),
        "delete" | "del" => "Del".to_string(),
        "tab" => "Tab".to_string(),
        _ if trimmed.chars().count() == 1 => trimmed.to_ascii_uppercase(),
        _ => trimmed.to_string(),
    };
    Some(mapped)
}

fn parse_dbusmenu_shortcut(v: &Value) -> Option<String> {
    let Value::Array { items: chords, .. } = unwrap_value(v) else {
        return None;
    };
    for chord in chords {
        let Value::Array { items: keys, .. } = unwrap_value(chord) else {
            continue;
        };
        let parts: Vec<String> = keys
            .iter()
            .filter_map(value_as_str)
            .filter_map(format_shortcut_token)
            .collect();
        if !parts.is_empty() {
            return Some(parts.join("+"));
        }
    }
    None
}

fn parse_dbusmenu_icon_data(v: &Value) -> Option<Arc<[u8]>> {
    let Value::Array { items, .. } = unwrap_value(v) else {
        return None;
    };
    let bytes: Option<Vec<u8>> = items
        .iter()
        .map(|item| match unwrap_value(item) {
            Value::Byte(b) => Some(*b),
            _ => None,
        })
        .collect();
    let bytes = bytes?;
    (!bytes.is_empty()).then(|| Arc::from(bytes.into_boxed_slice()))
}

fn parse_dbusmenu_node_depth(
    id: i32,
    props: &HashMap<String, Value>,
    children: &[Value],
    depth: usize,
) -> MenuItem {
    let label = props
        .get("label")
        .and_then(value_as_str)
        .map(strip_mnemonic)
        .unwrap_or_default();

    let enabled = props.get("enabled").and_then(value_as_bool).unwrap_or(true);

    let visible = props.get("visible").and_then(value_as_bool).unwrap_or(true);

    let is_separator = props
        .get("type")
        .and_then(value_as_str)
        .is_some_and(|t| t == "separator");

    let toggle_type = props
        .get("toggle-type")
        .and_then(value_as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    let toggle_state = props
        .get("toggle-state")
        .and_then(value_as_i32)
        .unwrap_or(-1);

    let icon_name = props
        .get("icon-name")
        .and_then(value_as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    let icon_data = props.get("icon-data").and_then(parse_dbusmenu_icon_data);

    let shortcut = props.get("shortcut").and_then(parse_dbusmenu_shortcut);

    let children_display = props
        .get("children-display")
        .and_then(value_as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    let parsed_children = if depth < MAX_DBUSMENU_DEPTH {
        children
            .iter()
            .filter_map(|child| parse_child_value(child, depth + 1))
            .collect()
    } else {
        Vec::new()
    };

    MenuItem {
        id,
        label,
        enabled,
        visible,
        is_separator,
        toggle_type,
        toggle_state,
        icon_name,
        icon_data,
        shortcut,
        children_display,
        children: parsed_children,
    }
}

fn parse_child_value(child: &Value, depth: usize) -> Option<MenuItem> {
    let Value::Struct(fields) = unwrap_value(child) else {
        return None;
    };
    if fields.len() < 3 {
        return None;
    }

    let child_id = value_as_i32(&fields[0])?;

    let child_props: HashMap<String, Value> = match unwrap_value(&fields[1]) {
        Value::Array { items, .. } => items
            .iter()
            .filter_map(|entry| {
                let Value::DictEntry(k, v) = entry else {
                    return None;
                };
                let Value::String(key) = unwrap_value(k) else {
                    return None;
                };
                Some((key.clone(), unwrap_value(v).clone()))
            })
            .collect(),
        _ => HashMap::new(),
    };

    let child_children: Vec<Value> = match unwrap_value(&fields[2]) {
        Value::Array { items, .. } => items.clone(),
        _ => Vec::new(),
    };

    Some(parse_dbusmenu_node_depth(child_id, &child_props, &child_children, depth))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_props_dict(entries: Vec<(&str, Value)>) -> Value {
        Value::dict_sv(
            entries
                .into_iter()
                .map(|(k, v)| (k.to_string(), v))
                .collect(),
        )
    }

    fn make_node_structure(id: i32, props: Value, children: Vec<Value>) -> Value {
        let items = children
            .into_iter()
            .map(|child| match child {
                v @ Value::Variant(_) => v,
                other => Value::Variant(Box::new(other)),
            })
            .collect();
        Value::Struct(vec![
            Value::Int32(id),
            props,
            Value::Array { elem_sig: "v".to_string(), items },
        ])
    }

    #[test]
    fn tray_parses_sni_service_strips_mnemonics_and_parses_dbusmenu_tree() {
        assert_eq!(
            parse_sni_service("/StatusNotifierItem", ":1.42"),
            (":1.42".to_string(), "/StatusNotifierItem".to_string())
        );
        assert_eq!(
            parse_sni_service(":1.42/org/ayatana/NotificationItem/nm_applet", ":1.99"),
            (":1.42".to_string(), "/org/ayatana/NotificationItem/nm_applet".to_string())
        );
        assert_eq!(
            parse_sni_service("org.kde.StatusNotifierItem-7-1", ":1.42"),
            ("org.kde.StatusNotifierItem-7-1".to_string(), "/StatusNotifierItem".to_string())
        );

        assert_eq!(strip_mnemonic("_Quit"), "Quit");
        assert_eq!(strip_mnemonic("A__B"), "A_B");
        assert_eq!(strip_mnemonic("Save _As"), "Save As");
        assert_eq!(strip_mnemonic("Plain"), "Plain");

        // Build a DBusMenu tree including nested Value::Variant wrappers and submenus
        let grand_props = make_props_dict(vec![
            ("label", Value::Variant(Box::new(Value::from("_Connect")))),
            ("toggle-type", Value::from("radio")),
            ("toggle-state", Value::Int32(1)),
        ]);
        let grandchild = Value::Variant(Box::new(make_node_structure(11, grand_props, vec![])));

        let submenu_props = make_props_dict(vec![("label", Value::from("Wi-_Fi"))]);
        let submenu =
            Value::Variant(Box::new(make_node_structure(10, submenu_props, vec![grandchild])));

        let sep_props = make_props_dict(vec![("type", Value::from("separator"))]);
        let separator = make_node_structure(20, sep_props, vec![]);

        let quit_props = make_props_dict(vec![
            ("label", Value::from("_Quit")),
            ("enabled", Value::Boolean(false)),
            ("visible", Value::Boolean(false)),
        ]);
        let quit = make_node_structure(30, quit_props, vec![]);

        let root_children =
            vec![submenu, separator, quit, Value::String("ignored-non-struct".to_string())];

        let root = parse_dbusmenu_node(0, &HashMap::new(), &root_children);
        assert_eq!(root.id, 0);
        assert!(root.enabled);
        assert!(root.visible);
        assert_eq!(root.children.len(), 3);

        assert_eq!(root.children[0].id, 10);
        assert_eq!(root.children[0].label, "Wi-Fi");
        assert_eq!(root.children[0].children.len(), 1);
        assert_eq!(root.children[0].children[0].id, 11);
        assert_eq!(root.children[0].children[0].label, "Connect");
        assert_eq!(root.children[0].children[0].toggle_type.as_deref(), Some("radio"));
        assert_eq!(root.children[0].children[0].toggle_state, 1);

        assert!(root.children[1].is_separator);

        assert_eq!(root.children[2].label, "Quit");
        assert!(!root.children[2].enabled);
        assert!(!root.children[2].visible);

        // Verify depth cap at 8 stops cleanly without overflowing
        let mut deep_node =
            make_node_structure(99, make_props_dict(vec![("label", Value::from("leaf"))]), vec![]);
        for depth in (1..=12).rev() {
            deep_node = make_node_structure(
                depth,
                make_props_dict(vec![("label", Value::from("lvl"))]),
                vec![deep_node],
            );
        }
        let deep_root = parse_dbusmenu_node(0, &HashMap::new(), &[deep_node]);
        let mut cur = &deep_root;
        let mut reached = 0;
        while let Some(next) = cur.children.first() {
            cur = next;
            reached += 1;
        }
        assert_eq!(reached, MAX_DBUSMENU_DEPTH);
    }

    fn make_shortcut_value(chords: Vec<Vec<&str>>) -> Value {
        Value::Array {
            elem_sig: "as".to_string(),
            items: chords
                .into_iter()
                .map(|chord| Value::string_array(chord.into_iter().map(str::to_owned).collect()))
                .collect(),
        }
    }

    fn make_bytes_value(bytes: Vec<u8>) -> Value {
        Value::Array {
            elem_sig: "y".to_string(),
            items: bytes.into_iter().map(Value::Byte).collect(),
        }
    }

    #[test]
    fn tray_parses_icon_name_icon_data_shortcut_and_submenu_flag() {
        let mut props: HashMap<String, Value> = HashMap::new();
        props.insert("icon-name".to_string(), Value::from("media-playback-start"));
        props.insert("icon-data".to_string(), make_bytes_value(vec![0x89u8, b'P', b'N', b'G']));
        props.insert("shortcut".to_string(), make_shortcut_value(vec![vec!["Control", "q"]]));
        props.insert("children-display".to_string(), Value::from("submenu"));

        let item = parse_dbusmenu_node(1, &props, &[]);
        assert_eq!(item.icon_name.as_deref(), Some("media-playback-start"));
        assert_eq!(item.icon_data.as_deref(), Some(&[0x89u8, b'P', b'N', b'G'][..]));
        assert_eq!(item.shortcut.as_deref(), Some("Ctrl+Q"));
        assert_eq!(item.children_display.as_deref(), Some("submenu"));
        assert!(item.is_submenu());

        // Empty icon-name, empty icon-data, empty shortcut chord, and multi-modifier shortcut.
        let mut empty_props: HashMap<String, Value> = HashMap::new();
        empty_props.insert("icon-name".to_string(), Value::from(""));
        empty_props.insert("icon-data".to_string(), make_bytes_value(Vec::new()));
        empty_props.insert("shortcut".to_string(), make_shortcut_value(vec![vec![]]));
        let empty_item = parse_dbusmenu_node(2, &empty_props, &[]);
        assert_eq!(empty_item.icon_name, None);
        assert_eq!(empty_item.icon_data, None);
        assert_eq!(empty_item.shortcut, None);
        assert!(!empty_item.is_submenu());

        let mut multi_shortcut_props: HashMap<String, Value> = HashMap::new();
        multi_shortcut_props.insert(
            "shortcut".to_string(),
            make_shortcut_value(vec![vec!["Control", "Shift", "s"]]),
        );
        let multi_item = parse_dbusmenu_node(3, &multi_shortcut_props, &[]);
        assert_eq!(multi_item.shortcut.as_deref(), Some("Ctrl+Shift+S"));

        // Separator with children-display="submenu" is not a submenu.
        let mut sep_props: HashMap<String, Value> = HashMap::new();
        sep_props.insert("type".to_string(), Value::from("separator"));
        sep_props.insert("children-display".to_string(), Value::from("submenu"));
        let sep_item = parse_dbusmenu_node(4, &sep_props, &[]);
        assert!(sep_item.is_separator);
        assert!(!sep_item.is_submenu());
    }
}
