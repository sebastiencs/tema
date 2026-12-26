//! Compositor-side XDG GlobalShortcuts trigger parser and registry.

use std::collections::BTreeMap;

use {tema_ipc::GlobalShortcutSpec, xkbcommon::xkb};

pub const MOD_CTRL: u32 = 1;
pub const MOD_ALT: u32 = 2;
pub const MOD_SHIFT: u32 = 4;
pub const MOD_LOGO: u32 = 8;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ParsedTrigger {
    pub mods: u32,
    pub keysym: u32,
}

/// Normalize a raw XKB keysym for case-insensitive shortcut matching.
pub fn normalize_keysym(keysym: u32) -> u32 {
    if keysym == xkb::keysyms::KEY_ISO_Left_Tab {
        return xkb::keysyms::KEY_Tab;
    }
    match keysym {
        0x0041..=0x005a | 0x00c0..=0x00d6 | 0x00d8..=0x00de => keysym + 0x20,
        _ => keysym,
    }
}

/// Translate XKB effective modifier bits into [`MOD_CTRL`]/[`MOD_ALT`]/[`MOD_SHIFT`]/[`MOD_LOGO`],
/// ignoring CapsLock, NumLock, and other unmapped modifiers.
pub fn xkb_mods_to_shortcut_mods(keymap: &xkb::Keymap, effective_mods: u32) -> u32 {
    const MOD_MAP: [(&str, u32); 4] = [
        (xkb::MOD_NAME_CTRL, MOD_CTRL),
        (xkb::MOD_NAME_ALT, MOD_ALT),
        (xkb::MOD_NAME_SHIFT, MOD_SHIFT),
        (xkb::MOD_NAME_LOGO, MOD_LOGO),
    ];

    let mut mods = 0u32;
    for (name, bit) in MOD_MAP {
        let index = keymap.mod_get_index(name);
        if index != xkb::MOD_INVALID && index < u32::BITS && (effective_mods & (1u32 << index)) != 0
        {
            mods |= bit;
        }
    }
    mods
}

/// Parse an XDG shortcut trigger string (e.g. `"CTRL+ALT+k"`, `"SUPER+SHIFT+m"`, `"XF86AudioMute"`).
pub fn parse_xdg_trigger(trigger: &str) -> Option<ParsedTrigger> {
    let tokens: Vec<&str> = trigger.split('+').map(str::trim).collect();
    if tokens
        .iter()
        .any(|token| token.is_empty() || token.contains('\0'))
    {
        return None;
    }
    let (&key_token, mod_tokens) = tokens.split_last()?;

    let mut mods = 0u32;
    for &mod_token in mod_tokens {
        match mod_token.to_ascii_uppercase().as_str() {
            "CTRL" | "CONTROL" => mods |= MOD_CTRL,
            "ALT" => mods |= MOD_ALT,
            "SHIFT" => mods |= MOD_SHIFT,
            "LOGO" | "SUPER" | "META" => mods |= MOD_LOGO,
            _ => return None,
        }
    }

    let keysym = xkb::keysym_from_name(key_token, xkb::KEYSYM_CASE_INSENSITIVE);
    if keysym.raw() == xkb::keysyms::KEY_NoSymbol {
        return None;
    }

    Some(ParsedTrigger { mods, keysym: normalize_keysym(keysym.raw()) })
}

#[derive(Debug, Default)]
pub struct GlobalShortcutRegistry {
    sessions: BTreeMap<String, Vec<(String, ParsedTrigger)>>,
    active_keys: BTreeMap<u32, (String, String)>,
}

impl GlobalShortcutRegistry {
    pub fn register_session(&mut self, session_id: String, shortcuts: Vec<GlobalShortcutSpec>) {
        let mut parsed = Vec::new();
        for spec in shortcuts {
            if let Some(trigger) = parse_xdg_trigger(&spec.trigger) {
                parsed.push((spec.id, trigger));
            }
        }
        self.active_keys.retain(|_, (sid, _)| sid != &session_id);
        if parsed.is_empty() {
            self.sessions.remove(&session_id);
        } else {
            self.sessions.insert(session_id, parsed);
        }
    }

    pub fn unregister_session(&mut self, session_id: &str) {
        self.sessions.remove(session_id);
        self.active_keys.retain(|_, (sid, _)| sid != session_id);
    }

    pub fn match_press(
        &mut self,
        keycode: u32,
        active_mods: u32,
        raw_keysym: u32,
    ) -> Option<(String, String)> {
        if raw_keysym == xkb::keysyms::KEY_NoSymbol {
            return None;
        }
        let keysym = normalize_keysym(raw_keysym);
        for (session_id, shortcuts) in &self.sessions {
            for (shortcut_id, trigger) in shortcuts {
                if trigger.mods == active_mods && trigger.keysym == keysym {
                    self.active_keys
                        .insert(keycode, (session_id.clone(), shortcut_id.clone()));
                    return Some((session_id.clone(), shortcut_id.clone()));
                }
            }
        }
        None
    }

    pub fn match_release(&mut self, keycode: u32) -> Option<(String, String)> {
        self.active_keys.remove(&keycode)
    }
}

#[cfg(test)]
mod tests {
    use {super::*, crate::xkb::Xkb};

    #[test]
    fn parse_xdg_trigger_parses_modifiers_and_keysyms() {
        assert_eq!(
            parse_xdg_trigger("CTRL+ALT+k"),
            Some(ParsedTrigger { mods: MOD_CTRL | MOD_ALT, keysym: xkb::keysyms::KEY_k })
        );
        assert_eq!(
            parse_xdg_trigger("control+shift+K"),
            Some(ParsedTrigger { mods: MOD_CTRL | MOD_SHIFT, keysym: xkb::keysyms::KEY_k })
        );
        assert_eq!(
            parse_xdg_trigger("SUPER+SHIFT+m"),
            Some(ParsedTrigger { mods: MOD_LOGO | MOD_SHIFT, keysym: xkb::keysyms::KEY_m })
        );
        assert_eq!(
            parse_xdg_trigger("LOGO+p"),
            Some(ParsedTrigger { mods: MOD_LOGO, keysym: xkb::keysyms::KEY_p })
        );
        assert_eq!(
            parse_xdg_trigger("meta+Tab"),
            Some(ParsedTrigger { mods: MOD_LOGO, keysym: xkb::keysyms::KEY_Tab })
        );
        assert_eq!(
            parse_xdg_trigger("F9"),
            Some(ParsedTrigger { mods: 0, keysym: xkb::keysyms::KEY_F9 })
        );
        assert_eq!(
            parse_xdg_trigger("XF86AudioMute"),
            Some(ParsedTrigger { mods: 0, keysym: xkb::keysyms::KEY_XF86AudioMute })
        );

        assert_eq!(normalize_keysym(xkb::keysyms::KEY_ISO_Left_Tab), xkb::keysyms::KEY_Tab);
        assert_eq!(normalize_keysym(0x0041), 0x0061);
        assert_eq!(normalize_keysym(0x005a), 0x007a);
        assert_eq!(normalize_keysym(0x00c0), 0x00e0);
        assert_eq!(normalize_keysym(0x00d6), 0x00f6);
        assert_eq!(normalize_keysym(0x00d8), 0x00f8);
        assert_eq!(normalize_keysym(0x00de), 0x00fe);
        assert_eq!(normalize_keysym(0x00d7), 0x00d7);

        assert_eq!(parse_xdg_trigger(""), None);
        assert_eq!(parse_xdg_trigger("   "), None);
        assert_eq!(parse_xdg_trigger("CTRL+"), None);
        assert_eq!(parse_xdg_trigger("+k"), None);
        assert_eq!(parse_xdg_trigger("CTRL++k"), None);
        assert_eq!(parse_xdg_trigger("\0"), None);
        assert_eq!(parse_xdg_trigger("CTRL+a\0b"), None);
        assert_eq!(parse_xdg_trigger("CTRL\0+k"), None);
        assert_eq!(parse_xdg_trigger("BOGUSMOD+k"), None);
        assert_eq!(parse_xdg_trigger("CTRL+NoSuchKeysymXYZ"), None);
    }

    #[test]
    fn registry_matches_shifted_press_and_release_and_unregisters_cleanly() {
        let xkb = Xkb::new();
        let keymap = xkb.keymap();
        let ctrl_idx = keymap.mod_get_index(xkb::MOD_NAME_CTRL);
        let shift_idx = keymap.mod_get_index(xkb::MOD_NAME_SHIFT);
        let caps_idx = keymap.mod_get_index(xkb::MOD_NAME_CAPS);
        let effective = (1u32 << ctrl_idx) | (1u32 << shift_idx) | (1u32 << caps_idx);
        assert_eq!(xkb_mods_to_shortcut_mods(keymap, effective), MOD_CTRL | MOD_SHIFT);

        let mut registry = GlobalShortcutRegistry::default();
        registry.register_session(
            "sess-a".to_string(),
            vec![
                GlobalShortcutSpec { id: "bad".to_string(), trigger: "CTRL+\0k".to_string() },
                GlobalShortcutSpec {
                    id: "shift_k".to_string(),
                    trigger: "CTRL+SHIFT+k".to_string(),
                },
                GlobalShortcutSpec {
                    id: "shift_tab".to_string(),
                    trigger: "SHIFT+Tab".to_string(),
                },
            ],
        );

        // Shifted press sends uppercase KEY_K, normalized to KEY_k.
        assert_eq!(
            registry.match_press(37, MOD_CTRL | MOD_SHIFT, xkb::keysyms::KEY_K),
            Some(("sess-a".to_string(), "shift_k".to_string()))
        );
        // Shift+Tab produces KEY_ISO_Left_Tab, normalized to KEY_Tab.
        assert_eq!(
            registry.match_press(15, MOD_SHIFT, xkb::keysyms::KEY_ISO_Left_Tab),
            Some(("sess-a".to_string(), "shift_tab".to_string()))
        );
        // Unmatched key returns None.
        assert_eq!(registry.match_press(38, 0, xkb::keysyms::KEY_l), None);

        // Release returns the active shortcut once, then None.
        assert_eq!(registry.match_release(37), Some(("sess-a".to_string(), "shift_k".to_string())));
        assert_eq!(registry.match_release(37), None);

        // Re-registering replaces prior bindings and clears stale active keys for that session.
        registry.register_session(
            "sess-a".to_string(),
            vec![GlobalShortcutSpec { id: "mute".to_string(), trigger: "F9".to_string() }],
        );
        assert_eq!(registry.match_release(15), None);
        assert_eq!(registry.match_press(37, MOD_CTRL | MOD_SHIFT, xkb::keysyms::KEY_K), None);
        assert_eq!(
            registry.match_press(67, 0, xkb::keysyms::KEY_F9),
            Some(("sess-a".to_string(), "mute".to_string()))
        );

        // Unregistering clears bindings and active keys.
        registry.unregister_session("sess-a");
        assert_eq!(registry.match_release(67), None);
        assert_eq!(registry.match_press(67, 0, xkb::keysyms::KEY_F9), None);
    }
}
