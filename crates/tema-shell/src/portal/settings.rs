use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use zbus::{object_server::SignalEmitter, OwnedVariant, Structure, Variant};

use crate::config::ShellConfig;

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
}
