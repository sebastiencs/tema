use std::{
    collections::{BTreeMap, HashMap},
    os::fd::OwnedFd,
    sync::{Arc, Mutex},
};

use {
    tema_dbus::{
        server::{
            CallContext, CallOutcome, InterfaceHandler, PropertyError, ERR_FAILED, ERR_INVALID_ARGS,
        },
        wire::Value,
    },
    tema_runner::Dispatcher,
    zbus::{object_server::SignalEmitter, OwnedVariant, Structure, Variant},
};

use {
    super::{
        server::{arg_str, arg_string_array, PortalServerState, SETTINGS_IFACE},
        PORTAL_OBJECT_PATH,
    },
    crate::config::ShellConfig,
};

pub const APPEARANCE_NAMESPACE: &str = "org.freedesktop.appearance";
pub const KEY_COLOR_SCHEME: &str = "color-scheme";
pub const KEY_ACCENT_COLOR: &str = "accent-color";
pub const KEY_CONTRAST: &str = "contrast";

#[derive(Clone, Debug, PartialEq)]
pub struct AppearanceSettings {
    /// `0` = No preference, `1` = Prefer dark, `2` = Prefer light.
    pub color_scheme: u32,
    /// sRGB `[0.0, 1.0]` triple from `ThemeConfig.highlight`.
    pub accent_color: (f64, f64, f64),
    /// `0` = Normal contrast, `1` = Higher contrast.
    pub contrast: u32,
}

impl AppearanceSettings {
    /// Derives `org.freedesktop.appearance` settings from `ShellConfig.theme`.
    pub fn from_shell_config(config: &ShellConfig) -> Self {
        let bg = config.theme.background;
        let luminance = 0.2126 * (f64::from(bg.r) / 255.0)
            + 0.7152 * (f64::from(bg.g) / 255.0)
            + 0.0722 * (f64::from(bg.b) / 255.0);
        let color_scheme = if luminance < 0.5 { 1 } else { 2 };

        let h = config.theme.highlight;
        let accent_color = (f64::from(h.r) / 255.0, f64::from(h.g) / 255.0, f64::from(h.b) / 255.0);

        Self { color_scheme, accent_color, contrast: 0 }
    }

    fn accent_variant(&self) -> OwnedVariant {
        OwnedVariant::try_from(Structure::from(self.accent_color))
            .expect("valid accent-color tuple")
    }

    /// Returns `(key, OwnedVariant)` pairs for every key that differs from `previous`.
    pub fn diff_changed(&self, previous: &Self) -> Vec<(&'static str, OwnedVariant)> {
        let mut changed = Vec::new();
        if self.color_scheme != previous.color_scheme {
            changed.push((KEY_COLOR_SCHEME, OwnedVariant::from(self.color_scheme)));
        }
        if self.accent_color != previous.accent_color {
            changed.push((KEY_ACCENT_COLOR, self.accent_variant()));
        }
        if self.contrast != previous.contrast {
            changed.push((KEY_CONTRAST, OwnedVariant::from(self.contrast)));
        }
        changed
    }

    /// Serializes all `org.freedesktop.appearance` keys into a D-Bus variant map.
    pub fn to_variant_map(&self) -> HashMap<String, OwnedVariant> {
        HashMap::from([
            (KEY_COLOR_SCHEME.to_string(), OwnedVariant::from(self.color_scheme)),
            (KEY_ACCENT_COLOR.to_string(), self.accent_variant()),
            (KEY_CONTRAST.to_string(), OwnedVariant::from(self.contrast)),
        ])
    }

    /// Reads a single key within `org.freedesktop.appearance`.
    pub fn read_key(&self, key: &str) -> Option<OwnedVariant> {
        match key {
            KEY_COLOR_SCHEME => Some(OwnedVariant::from(self.color_scheme)),
            KEY_ACCENT_COLOR => Some(self.accent_variant()),
            KEY_CONTRAST => Some(OwnedVariant::from(self.contrast)),
            _ => None,
        }
    }

    /// Encodes `accent-color` as a D-Bus `(ddd)` `Value::Struct`.
    pub fn accent_value(&self) -> Value {
        Value::Struct(vec![
            Value::Double(self.accent_color.0),
            Value::Double(self.accent_color.1),
            Value::Double(self.accent_color.2),
        ])
    }

    /// Reads a single key within `org.freedesktop.appearance` as a `tema_dbus::wire::Value`.
    pub fn read_key_value(&self, key: &str) -> Option<Value> {
        match key {
            KEY_COLOR_SCHEME => Some(Value::Uint32(self.color_scheme)),
            KEY_ACCENT_COLOR => Some(self.accent_value()),
            KEY_CONTRAST => Some(Value::Uint32(self.contrast)),
            _ => None,
        }
    }

    /// Returns `(key, Value)` pairs for every key that differs from `previous`.
    pub fn diff_changed_values(&self, previous: &Self) -> Vec<(&'static str, Value)> {
        let mut changed = Vec::new();
        if self.color_scheme != previous.color_scheme {
            changed.push((KEY_COLOR_SCHEME, Value::Uint32(self.color_scheme)));
        }
        if self.accent_color != previous.accent_color {
            changed.push((KEY_ACCENT_COLOR, self.accent_value()));
        }
        if self.contrast != previous.contrast {
            changed.push((KEY_CONTRAST, Value::Uint32(self.contrast)));
        }
        changed
    }

    /// Serializes all `org.freedesktop.appearance` keys into a `a{sv}` `Value`.
    pub fn to_value_dict(&self) -> Value {
        Value::dict_sv(vec![
            (KEY_COLOR_SCHEME.into(), Value::Uint32(self.color_scheme)),
            (KEY_ACCENT_COLOR.into(), self.accent_value()),
            (KEY_CONTRAST.into(), Value::Uint32(self.contrast)),
        ])
    }
}

/// Matches a namespace against the `ReadAll` filter list per `org.freedesktop.impl.portal.Settings.xml`:
/// - empty `patterns` or any `""` matches all;
/// - trailing `".*"` (`pattern.ends_with(".*")`) matches `namespace.starts_with(&pattern[..pattern.len() - 1])`
///   (keeping the trailing `.`, so `"org.freedesktop.*"` matches `"org.freedesktop.appearance"` but NOT `"org.freedesktop"` or `"org.freedesktop2"`, and `"*"` alone does not match);
/// - otherwise exact equality `namespace == pattern`.
pub fn namespace_matches(namespace: &str, patterns: &[String]) -> bool {
    if patterns.is_empty() {
        return true;
    }
    patterns.iter().any(|pattern| {
        if pattern.is_empty() {
            true
        } else if pattern.ends_with(".*") {
            let prefix = &pattern[..pattern.len() - 1];
            namespace.starts_with(prefix)
        } else {
            namespace == pattern
        }
    })
}

/// D-Bus implementation of `org.freedesktop.impl.portal.Settings` (backend v1, serving frontend v2).
#[derive(Clone)]
pub struct SettingsPortal {
    inner: Arc<Mutex<AppearanceSettings>>,
}

impl SettingsPortal {
    /// Creates a new `SettingsPortal` initialized with `initial` appearance settings.
    pub fn new(initial: AppearanceSettings) -> Self {
        Self { inner: Arc::new(Mutex::new(initial)) }
    }

    /// Updates the stored settings and returns `(key, OwnedVariant)` pairs for modified keys.
    pub fn update_and_diff(&self, next: AppearanceSettings) -> Vec<(&'static str, OwnedVariant)> {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let diff = next.diff_changed(&guard);
        *guard = next;
        diff
    }
}

#[zbus::interface(name = "org.freedesktop.impl.portal.Settings")]
impl SettingsPortal {
    #[zbus(property, name = "version")]
    fn version(&self) -> u32 {
        1
    }

    fn read_all(&self, namespaces: Vec<String>) -> HashMap<String, HashMap<String, OwnedVariant>> {
        if !namespace_matches(APPEARANCE_NAMESPACE, &namespaces) {
            return HashMap::new();
        }
        let settings = self.inner.lock().unwrap_or_else(|p| p.into_inner()).clone();
        HashMap::from([(APPEARANCE_NAMESPACE.to_string(), settings.to_variant_map())])
    }

    fn read(&self, namespace: String, key: String) -> zbus::fdo::Result<OwnedVariant> {
        if namespace != APPEARANCE_NAMESPACE {
            return Err(zbus::fdo::Error::Failed(format!("unknown setting {namespace}.{key}")));
        }
        let guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        guard
            .read_key(&key)
            .ok_or_else(|| zbus::fdo::Error::Failed(format!("unknown setting {namespace}.{key}")))
    }

    #[zbus(signal)]
    pub async fn setting_changed(
        ctxt: &SignalEmitter<'_>,
        namespace: &str,
        key: &str,
        value: Variant<'_>,
    ) -> zbus::Result<()>;
}

const SETTINGS_INTROSPECTION_XML: &str = "\
    <method name=\"ReadAll\">\n\
      <arg type=\"as\" name=\"namespaces\" direction=\"in\"/>\n\
      <arg type=\"a{sa{sv}}\" name=\"value\" direction=\"out\"/>\n\
    </method>\n\
    <method name=\"Read\">\n\
      <arg type=\"s\" name=\"namespace\" direction=\"in\"/>\n\
      <arg type=\"s\" name=\"key\" direction=\"in\"/>\n\
      <arg type=\"v\" name=\"value\" direction=\"out\"/>\n\
    </method>\n\
    <signal name=\"SettingChanged\">\n\
      <arg type=\"s\" name=\"namespace\"/>\n\
      <arg type=\"s\" name=\"key\"/>\n\
      <arg type=\"v\" name=\"value\"/>\n\
    </signal>\n\
    <property name=\"version\" type=\"u\" access=\"read\"/>";

/// `tema-dbus` `InterfaceHandler` for `org.freedesktop.impl.portal.Settings`.
#[derive(Clone)]
pub struct SettingsPortalHandler {
    inner: Arc<Mutex<AppearanceSettings>>,
}

impl SettingsPortalHandler {
    /// Creates a new `SettingsPortalHandler` initialized with `initial` appearance settings.
    pub fn new(initial: AppearanceSettings) -> Self {
        Self { inner: Arc::new(Mutex::new(initial)) }
    }

    /// Updates the stored settings and emits `SettingChanged` signals for modified keys.
    pub fn update_and_emit(
        &self,
        next: AppearanceSettings,
        emitter: tema_dbus::server::SignalEmitter<PortalServerState>,
        dispatcher: &mut Dispatcher<PortalServerState>,
    ) {
        let changed = {
            let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            let diff = next.diff_changed_values(&guard);
            *guard = next;
            diff
        };
        for (key, val) in changed {
            emitter.emit(
                dispatcher,
                PORTAL_OBJECT_PATH,
                SETTINGS_IFACE,
                "SettingChanged",
                vec![
                    Value::String(APPEARANCE_NAMESPACE.into()),
                    Value::String(key.into()),
                    Value::Variant(Box::new(val)),
                ],
            );
        }
    }
}

impl InterfaceHandler<PortalServerState> for SettingsPortalHandler {
    fn call(
        &mut self,
        _state: &mut PortalServerState,
        _ctx: &mut CallContext<'_, PortalServerState>,
        member: &str,
        args: Vec<Value>,
        _fds: Vec<OwnedFd>,
    ) -> CallOutcome {
        match member {
            "ReadAll" => {
                let Some(namespaces) = arg_string_array(&args, 0) else {
                    return CallOutcome::Error {
                        name: ERR_INVALID_ARGS.into(),
                        message: "expected (as)".into(),
                    };
                };
                if !namespace_matches(APPEARANCE_NAMESPACE, &namespaces) {
                    return CallOutcome::Reply(vec![Value::Array {
                        elem_sig: "{sa{sv}}".into(),
                        items: Vec::new(),
                    }]);
                }
                let settings = self.inner.lock().unwrap_or_else(|p| p.into_inner()).clone();
                CallOutcome::Reply(vec![Value::Array {
                    elem_sig: "{sa{sv}}".into(),
                    items: vec![Value::DictEntry(
                        Box::new(Value::String(APPEARANCE_NAMESPACE.into())),
                        Box::new(settings.to_value_dict()),
                    )],
                }])
            }
            "Read" => {
                let (Some(namespace), Some(key)) = (arg_str(&args, 0), arg_str(&args, 1)) else {
                    return CallOutcome::Error {
                        name: ERR_INVALID_ARGS.into(),
                        message: "expected (ss)".into(),
                    };
                };
                if namespace != APPEARANCE_NAMESPACE {
                    return CallOutcome::Error {
                        name: ERR_FAILED.into(),
                        message: format!("unknown setting {namespace}.{key}"),
                    };
                }
                let guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
                match guard.read_key_value(key) {
                    Some(val) => CallOutcome::Reply(vec![Value::Variant(Box::new(val))]),
                    None => CallOutcome::Error {
                        name: ERR_FAILED.into(),
                        message: format!("unknown setting {namespace}.{key}"),
                    },
                }
            }
            _ => CallOutcome::UnknownMethod,
        }
    }

    fn get_property(&self, _state: &PortalServerState, name: &str) -> Result<Value, PropertyError> {
        match name {
            "version" => Ok(Value::Uint32(1)),
            _ => Err(PropertyError::UnknownProperty),
        }
    }

    fn get_all_properties(&self, _state: &PortalServerState) -> BTreeMap<String, Value> {
        BTreeMap::from([("version".to_string(), Value::Uint32(1))])
    }

    fn introspection_xml(&self) -> Option<&str> {
        Some(SETTINGS_INTROSPECTION_XML)
    }
}

#[cfg(test)]
mod tests {
    use {super::*, crate::config::Rgba};

    #[test]
    fn appearance_from_dark_and_light_configs_sets_color_scheme_and_accent() {
        let mut dark = ShellConfig::default();
        dark.theme.background = Rgba::rgb(0x14, 0x19, 0x23);
        dark.theme.highlight = Rgba::rgb(0x6B, 0xA4, 0xFF);
        let dark_appearance = AppearanceSettings::from_shell_config(&dark);
        assert_eq!(dark_appearance.color_scheme, 1);
        assert_eq!(dark_appearance.contrast, 0);
        assert!((dark_appearance.accent_color.0 - (107.0 / 255.0)).abs() < 1e-12);
        assert!((dark_appearance.accent_color.1 - (164.0 / 255.0)).abs() < 1e-12);
        assert!((dark_appearance.accent_color.2 - 1.0).abs() < 1e-12);

        let mut light = ShellConfig::default();
        light.theme.background = Rgba::rgb(0xF5, 0xF7, 0xFA);
        light.theme.highlight = Rgba::rgb(0x00, 0x80, 0x40);
        let light_appearance = AppearanceSettings::from_shell_config(&light);
        assert_eq!(light_appearance.color_scheme, 2);
        assert_eq!(light_appearance.contrast, 0);
        assert!((light_appearance.accent_color.0 - 0.0).abs() < 1e-12);
        assert!((light_appearance.accent_color.1 - (128.0 / 255.0)).abs() < 1e-12);
        assert!((light_appearance.accent_color.2 - (64.0 / 255.0)).abs() < 1e-12);
    }

    #[test]
    fn appearance_diff_changed_emits_only_modified_keys() {
        let base =
            AppearanceSettings { color_scheme: 1, accent_color: (0.2, 0.4, 0.6), contrast: 0 };
        assert!(base.diff_changed(&base).is_empty());

        let only_scheme = AppearanceSettings { color_scheme: 2, ..base.clone() };
        let diff = only_scheme.diff_changed(&base);
        assert_eq!(diff.len(), 1);
        assert_eq!(diff[0].0, KEY_COLOR_SCHEME);
        assert_eq!(u32::try_from(&diff[0].1).unwrap(), 2);

        let accent_and_contrast =
            AppearanceSettings { accent_color: (0.9, 0.1, 0.2), contrast: 1, ..base.clone() };
        let diff2 = accent_and_contrast.diff_changed(&base);
        assert_eq!(diff2.len(), 2);
        assert_eq!(diff2[0].0, KEY_ACCENT_COLOR);
        assert_eq!(diff2[0].1.value_signature().to_string(), "(ddd)");
        assert_eq!(diff2[1].0, KEY_CONTRAST);
        assert_eq!(u32::try_from(&diff2[1].1).unwrap(), 1);
    }

    #[test]
    fn namespace_matches_supports_empty_exact_and_trailing_glob() {
        assert!(namespace_matches(APPEARANCE_NAMESPACE, &[]));
        assert!(namespace_matches(APPEARANCE_NAMESPACE, &[String::new()]));
        assert!(namespace_matches(APPEARANCE_NAMESPACE, &[APPEARANCE_NAMESPACE.to_string()],));
        assert!(namespace_matches(APPEARANCE_NAMESPACE, &["org.freedesktop.*".to_string()],));

        // Negative cases required by the org.freedesktop.impl.portal.Settings globbing spec.
        assert!(!namespace_matches(APPEARANCE_NAMESPACE, &["*".to_string()]));
        assert!(!namespace_matches("org.freedesktop", &["org.freedesktop.*".to_string()],));
        assert!(!namespace_matches("org.freedesktop2", &["org.freedesktop.*".to_string()],));
        assert!(!namespace_matches(
            APPEARANCE_NAMESPACE,
            &["org.freedesktop.appearance.*".to_string()],
        ));
        assert!(!namespace_matches(
            APPEARANCE_NAMESPACE,
            &["org.gnome.desktop.interface".to_string()],
        ));
    }

    #[test]
    fn settings_read_returns_error_on_unknown_namespace_or_key() {
        let initial = AppearanceSettings::from_shell_config(&ShellConfig::default());
        let portal = SettingsPortal::new(initial.clone());

        assert_eq!(portal.version(), 1);

        let scheme = portal
            .read(APPEARANCE_NAMESPACE.to_string(), KEY_COLOR_SCHEME.to_string())
            .unwrap();
        assert_eq!(u32::try_from(&scheme).unwrap(), initial.color_scheme);

        let accent = portal
            .read(APPEARANCE_NAMESPACE.to_string(), KEY_ACCENT_COLOR.to_string())
            .unwrap();
        assert_eq!(accent.value_signature().to_string(), "(ddd)");

        let contrast = portal
            .read(APPEARANCE_NAMESPACE.to_string(), KEY_CONTRAST.to_string())
            .unwrap();
        assert_eq!(u32::try_from(&contrast).unwrap(), 0);

        let err_ns = portal
            .read("org.example.unknown".to_string(), KEY_COLOR_SCHEME.to_string())
            .unwrap_err();
        assert!(matches!(err_ns, zbus::fdo::Error::Failed(_)));

        let err_key = portal
            .read(APPEARANCE_NAMESPACE.to_string(), "unknown-key".to_string())
            .unwrap_err();
        assert!(matches!(err_key, zbus::fdo::Error::Failed(_)));

        let all = portal.read_all(vec!["org.freedesktop.*".to_string()]);
        assert!(all.contains_key(APPEARANCE_NAMESPACE));
        let none = portal.read_all(vec!["*".to_string()]);
        assert!(none.is_empty());
    }

    fn received_settings_call(
        serial: u32,
        interface: &str,
        member: &str,
        body: Vec<Value>,
    ) -> tema_dbus::ReceivedMessage {
        let mut msg = tema_dbus::wire::Message::method_call(
            "org.freedesktop.impl.portal.desktop.tema",
            PORTAL_OBJECT_PATH,
            interface,
            member,
        );
        msg.serial = serial;
        msg.sender = Some(":1.42".to_string());
        msg.body = body;
        tema_dbus::ReceivedMessage { msg, fds: Vec::new() }
    }

    fn take_settings_sends(
        dispatcher: &mut Dispatcher<PortalServerState>,
        conn_id: tema_dbus::connection::DbusConnectionId<PortalServerState>,
    ) -> Vec<tema_dbus::wire::Message> {
        dispatcher
            .test_take_actions_for::<tema_dbus::connection::DbusAction, _>(conn_id)
            .into_iter()
            .map(|action| match action {
                tema_dbus::connection::DbusAction::Send { msg, .. } => msg,
                other => panic!("unexpected DbusAction: {:?}", std::mem::discriminant(&other)),
            })
            .collect()
    }

    #[test]
    fn settings_handler_version_read_all_read_and_errors_via_object_server() {
        use tema_dbus::{
            connection::DbusConnectionId,
            server::{
                ObjectServer, ERR_UNKNOWN_METHOD, INTROSPECTABLE_INTERFACE, PROPERTIES_INTERFACE,
            },
            wire::MessageType,
        };

        let conn_id = DbusConnectionId::<PortalServerState>::new(1);
        let mut server = ObjectServer::new(conn_id);
        let mut state = PortalServerState::new();
        let mut dispatcher = Dispatcher::<PortalServerState>::default();

        let initial = AppearanceSettings {
            color_scheme: 1,
            accent_color: (0.25, 0.5, 0.75),
            contrast: 0,
        };
        server.at(PORTAL_OBJECT_PATH, SETTINGS_IFACE, SettingsPortalHandler::new(initial.clone()));

        // Properties.Get("version")
        server.dispatch_method_call(
            &mut state,
            received_settings_call(
                1,
                PROPERTIES_INTERFACE,
                "Get",
                vec![Value::String(SETTINGS_IFACE.into()), Value::String("version".into())],
            ),
            &mut dispatcher,
        );
        // Introspect
        server.dispatch_method_call(
            &mut state,
            received_settings_call(2, INTROSPECTABLE_INTERFACE, "Introspect", vec![]),
            &mut dispatcher,
        );
        // ReadAll: matching glob
        server.dispatch_method_call(
            &mut state,
            received_settings_call(
                3,
                SETTINGS_IFACE,
                "ReadAll",
                vec![Value::string_array(vec!["org.freedesktop.*".into()])],
            ),
            &mut dispatcher,
        );
        // ReadAll: empty list
        server.dispatch_method_call(
            &mut state,
            received_settings_call(4, SETTINGS_IFACE, "ReadAll", vec![Value::string_array(vec![])]),
            &mut dispatcher,
        );
        // ReadAll: non-matching "*"
        server.dispatch_method_call(
            &mut state,
            received_settings_call(
                5,
                SETTINGS_IFACE,
                "ReadAll",
                vec![Value::string_array(vec!["*".into()])],
            ),
            &mut dispatcher,
        );
        // ReadAll: invalid args
        server.dispatch_method_call(
            &mut state,
            received_settings_call(6, SETTINGS_IFACE, "ReadAll", vec![Value::Uint32(1)]),
            &mut dispatcher,
        );
        // Read: valid keys
        server.dispatch_method_call(
            &mut state,
            received_settings_call(
                7,
                SETTINGS_IFACE,
                "Read",
                vec![
                    Value::String(APPEARANCE_NAMESPACE.into()),
                    Value::String(KEY_COLOR_SCHEME.into()),
                ],
            ),
            &mut dispatcher,
        );
        server.dispatch_method_call(
            &mut state,
            received_settings_call(
                8,
                SETTINGS_IFACE,
                "Read",
                vec![
                    Value::String(APPEARANCE_NAMESPACE.into()),
                    Value::String(KEY_ACCENT_COLOR.into()),
                ],
            ),
            &mut dispatcher,
        );
        server.dispatch_method_call(
            &mut state,
            received_settings_call(
                9,
                SETTINGS_IFACE,
                "Read",
                vec![
                    Value::String(APPEARANCE_NAMESPACE.into()),
                    Value::String(KEY_CONTRAST.into()),
                ],
            ),
            &mut dispatcher,
        );
        // Read: unknown namespace
        server.dispatch_method_call(
            &mut state,
            received_settings_call(
                10,
                SETTINGS_IFACE,
                "Read",
                vec![
                    Value::String("org.example.unknown".into()),
                    Value::String(KEY_COLOR_SCHEME.into()),
                ],
            ),
            &mut dispatcher,
        );
        // Read: unknown key
        server.dispatch_method_call(
            &mut state,
            received_settings_call(
                11,
                SETTINGS_IFACE,
                "Read",
                vec![Value::String(APPEARANCE_NAMESPACE.into()), Value::String("missing".into())],
            ),
            &mut dispatcher,
        );
        // Read: invalid args
        server.dispatch_method_call(
            &mut state,
            received_settings_call(
                12,
                SETTINGS_IFACE,
                "Read",
                vec![Value::String(APPEARANCE_NAMESPACE.into())],
            ),
            &mut dispatcher,
        );
        // Unknown method
        server.dispatch_method_call(
            &mut state,
            received_settings_call(13, SETTINGS_IFACE, "Bogus", vec![]),
            &mut dispatcher,
        );

        let sent = take_settings_sends(&mut dispatcher, conn_id);
        assert_eq!(sent.len(), 13);

        assert_eq!(sent[0].kind, MessageType::MethodReturn);
        assert_eq!(sent[0].body, vec![Value::Variant(Box::new(Value::Uint32(1)))]);

        let Value::String(xml) = &sent[1].body[0] else {
            panic!("expected introspection xml string");
        };
        assert!(xml.contains("<method name=\"ReadAll\">"));
        assert!(xml.contains("<method name=\"Read\">"));
        assert!(xml.contains("<signal name=\"SettingChanged\">"));
        assert!(xml.contains("<property name=\"version\" type=\"u\" access=\"read\"/>"));

        let expected_dict = vec![Value::Array {
            elem_sig: "{sa{sv}}".into(),
            items: vec![Value::DictEntry(
                Box::new(Value::String(APPEARANCE_NAMESPACE.into())),
                Box::new(initial.to_value_dict()),
            )],
        }];
        assert_eq!(sent[2].kind, MessageType::MethodReturn);
        assert_eq!(sent[2].body, expected_dict);
        assert_eq!(sent[3].kind, MessageType::MethodReturn);
        assert_eq!(sent[3].body, expected_dict);
        assert_eq!(sent[4].kind, MessageType::MethodReturn);
        assert_eq!(
            sent[4].body,
            vec![Value::Array { elem_sig: "{sa{sv}}".into(), items: Vec::new() }]
        );

        assert_eq!(sent[5].kind, MessageType::Error);
        assert_eq!(sent[5].error_name.as_deref(), Some(ERR_INVALID_ARGS));

        assert_eq!(sent[6].kind, MessageType::MethodReturn);
        assert_eq!(sent[6].body, vec![Value::Variant(Box::new(Value::Uint32(1)))]);
        assert_eq!(sent[7].kind, MessageType::MethodReturn);
        assert_eq!(sent[7].body, vec![Value::Variant(Box::new(initial.accent_value()))]);
        assert_eq!(sent[8].kind, MessageType::MethodReturn);
        assert_eq!(sent[8].body, vec![Value::Variant(Box::new(Value::Uint32(0)))]);

        assert_eq!(sent[9].kind, MessageType::Error);
        assert_eq!(sent[9].error_name.as_deref(), Some(ERR_FAILED));
        assert_eq!(sent[10].kind, MessageType::Error);
        assert_eq!(sent[10].error_name.as_deref(), Some(ERR_FAILED));
        assert_eq!(sent[11].kind, MessageType::Error);
        assert_eq!(sent[11].error_name.as_deref(), Some(ERR_INVALID_ARGS));
        assert_eq!(sent[12].kind, MessageType::Error);
        assert_eq!(sent[12].error_name.as_deref(), Some(ERR_UNKNOWN_METHOD));
    }

    #[test]
    fn settings_handler_update_and_emit_sends_setting_changed_signals() {
        use tema_dbus::{connection::DbusConnectionId, server::ObjectServer, wire::MessageType};

        let conn_id = DbusConnectionId::<PortalServerState>::new(2);
        let server = ObjectServer::new(conn_id);
        let mut dispatcher = Dispatcher::<PortalServerState>::default();

        let base =
            AppearanceSettings { color_scheme: 1, accent_color: (0.2, 0.4, 0.6), contrast: 0 };
        let handler = SettingsPortalHandler::new(base.clone());

        // No-op update emits nothing.
        handler.update_and_emit(base.clone(), server.signal_emitter(), &mut dispatcher);
        assert!(take_settings_sends(&mut dispatcher, conn_id).is_empty());

        // Single change emits one SettingChanged signal.
        let next_scheme = AppearanceSettings { color_scheme: 2, ..base.clone() };
        handler.update_and_emit(next_scheme.clone(), server.signal_emitter(), &mut dispatcher);
        let sent = take_settings_sends(&mut dispatcher, conn_id);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].kind, MessageType::Signal);
        assert_eq!(sent[0].path.as_deref(), Some(PORTAL_OBJECT_PATH));
        assert_eq!(sent[0].interface.as_deref(), Some(SETTINGS_IFACE));
        assert_eq!(sent[0].member.as_deref(), Some("SettingChanged"));
        assert_eq!(
            sent[0].body,
            vec![
                Value::String(APPEARANCE_NAMESPACE.into()),
                Value::String(KEY_COLOR_SCHEME.into()),
                Value::Variant(Box::new(Value::Uint32(2))),
            ]
        );

        // Multiple changes emit one signal per modified key.
        let next_multi =
            AppearanceSettings { accent_color: (0.9, 0.1, 0.3), contrast: 1, ..next_scheme };
        handler.update_and_emit(next_multi.clone(), server.signal_emitter(), &mut dispatcher);
        let sent_multi = take_settings_sends(&mut dispatcher, conn_id);
        assert_eq!(sent_multi.len(), 2);
        assert_eq!(
            sent_multi[0].body,
            vec![
                Value::String(APPEARANCE_NAMESPACE.into()),
                Value::String(KEY_ACCENT_COLOR.into()),
                Value::Variant(Box::new(next_multi.accent_value())),
            ]
        );
        assert_eq!(
            sent_multi[1].body,
            vec![
                Value::String(APPEARANCE_NAMESPACE.into()),
                Value::String(KEY_CONTRAST.into()),
                Value::Variant(Box::new(Value::Uint32(1))),
            ]
        );
    }
}
