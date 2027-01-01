use std::path::PathBuf;

use crate::config::ConfigError;

mod ast;
mod compositor;
mod shell;

pub use {
    ast::write_atomic_preserving_symlink,
    compositor::{
        apply_compositor_patch_to_str, default_tema_config_path, edit_compositor_config_file,
        read_compositor_settings, AccelProfile, CompositorSettings, CompositorSettingsPatch,
        KeyBindingEntry, OutputScaleSetting, ScrollMethod, VrrMode, DEFAULT_KEYBOARD_REPEAT_DELAY,
        DEFAULT_KEYBOARD_REPEAT_RATE, DEFAULT_NIGHT_TEMPERATURE_KELVIN, MAX_INCLUDE_DEPTH,
        MAX_KEYBOARD_REPEAT_DELAY, MAX_KEYBOARD_REPEAT_RATE, MAX_NIGHT_BRIGHTNESS,
        MAX_NIGHT_TEMPERATURE_KELVIN, MAX_OUTPUT_COORD, MIN_KEYBOARD_REPEAT_DELAY,
        MIN_KEYBOARD_REPEAT_RATE, MIN_NIGHT_BRIGHTNESS, MIN_NIGHT_TEMPERATURE_KELVIN,
    },
    shell::{
        apply_shell_patch_to_str, apply_unified_shell_patch_to_str, edit_shell_config_file,
        edit_unified_shell_config_file, ShellSettingsPatch,
    },
};

#[derive(Debug, thiserror::Error)]
pub enum SettingsEditError {
    #[error("failed I/O on {}: {source}", path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("KDL parse error: {0}")]
    KdlParse(String),
    #[error("invalid setting `{field}`: {message}")]
    InvalidValue { field: String, message: String },
    #[error("shell config validation failed: {0}")]
    ShellValidation(#[from] ConfigError),
    #[error("include resolution error: {0}")]
    Include(String),
}

#[cfg(test)]
mod tests {
    use {
        super::{ast::TMP_SEQ, *},
        crate::config::{
            parse_kdl, AnimationStyle, BarModule, BarPosition, LauncherLayout,
            LockScreenNotificationMode, NotificationAppMode, NotificationAppRule,
            NotificationMonitor, NotificationPosition, NotificationSoundPreset, SwitcherAnimation,
            SwitcherStyle, ThemePreset, WallpaperMode,
        },
        std::{
            collections::BTreeMap,
            fs,
            os::unix::fs::symlink,
            path::Path,
            sync::atomic::Ordering,
            time::{SystemTime, UNIX_EPOCH},
        },
    };

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("clock")
                .as_nanos();
            let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir()
                .join(format!("tema-shell-kdl-edit-{label}-{}-{nanos}-{seq}", std::process::id()));
            fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn shell_patch_preserves_comments_and_unrelated_sections() {
        let source = r#"// Top user comment
theme preset="clear_navy" // inline comment

// Wallpaper setup
wallpaper mode="image" path="/tmp/bg.png"

output "DP-1" {
    bar position="top" height=30
}

bar position="bottom" height=38 radius=8 {
    left "tray"
}
"#;
        let patch = ShellSettingsPatch {
            theme_preset: Some(ThemePreset::TokyoNight),
            bar_height: Some(44),
            ..Default::default()
        };

        let updated = apply_shell_patch_to_str(source, &patch).expect("apply patch");

        assert!(updated.contains("// Top user comment"));
        assert!(updated.contains("// inline comment"));
        assert!(updated.contains("// Wallpaper setup"));
        assert!(updated.contains(r#"wallpaper mode="image" path="/tmp/bg.png""#));
        assert!(updated.contains(r#"output "DP-1" {"#));
        assert!(updated.contains(r#"left "tray""#));

        let cfg = parse_kdl(&updated).expect("parse updated");
        assert_eq!(cfg.theme.preset, ThemePreset::TokyoNight);
        assert_eq!(cfg.bar.height, 44);
        assert_eq!(cfg.bar.position, BarPosition::Bottom);
        assert_eq!(cfg.bar.radius, 8);
        assert_eq!(cfg.bar.left, vec![BarModule::Tray]);
        assert_eq!(cfg.wallpaper, WallpaperMode::Image(PathBuf::from("/tmp/bg.png")));
        assert_eq!(cfg.outputs.len(), 1);
        assert_eq!(cfg.outputs[0].name, "DP-1");
    }

    #[test]
    fn shell_patch_creates_missing_nodes_from_empty_file() {
        let patch = ShellSettingsPatch {
            theme_preset: Some(ThemePreset::GraphiteIce),
            animations_style: Some(AnimationStyle::Spring),
            launcher_layout: Some(LauncherLayout::Bento),
            ..Default::default()
        };

        let updated = apply_shell_patch_to_str("", &patch).expect("apply patch");
        let cfg = parse_kdl(&updated).expect("parse updated");
        assert_eq!(cfg.theme.preset, ThemePreset::GraphiteIce);
        assert_eq!(cfg.animations.style, AnimationStyle::Spring);
        assert_eq!(cfg.launcher.layout, LauncherLayout::Bento);
    }

    #[test]
    fn shell_patch_updates_underscore_property_without_duplicating() {
        let source = "launcher max_results=6 show_actions=#false\n";
        let patch = ShellSettingsPatch {
            launcher_max_results: Some(12),
            launcher_show_actions: Some(true),
            ..Default::default()
        };

        let updated = apply_shell_patch_to_str(source, &patch).expect("apply patch");
        assert_eq!(
            updated.matches("max_results").count() + updated.matches("max-results").count(),
            1
        );
        assert_eq!(
            updated.matches("show_actions").count() + updated.matches("show-actions").count(),
            1
        );

        let cfg = parse_kdl(&updated).expect("parse updated");
        assert_eq!(cfg.launcher.max_results, 12);
        assert!(cfg.launcher.show_actions);
    }

    #[test]
    fn shell_patch_removes_terminal_property_on_auto_detect() {
        let source = r#"launcher layout="palette" terminal="alacritty -e"
"#;
        let patch_set = ShellSettingsPatch {
            launcher_terminal: Some(Some("foot -e".into())),
            ..Default::default()
        };
        let with_foot = apply_shell_patch_to_str(source, &patch_set).expect("set terminal");
        assert_eq!(parse_kdl(&with_foot).unwrap().launcher.terminal.as_deref(), Some("foot -e"));

        let patch_remove =
            ShellSettingsPatch { launcher_terminal: Some(None), ..Default::default() };
        let removed = apply_shell_patch_to_str(&with_foot, &patch_remove).expect("remove terminal");
        assert!(!removed.contains("terminal"));
        assert_eq!(parse_kdl(&removed).unwrap().launcher.terminal, None);
    }

    #[test]
    fn shell_patch_rejects_out_of_bounds_values() {
        let cases = [
            ShellSettingsPatch { bar_height: Some(20), ..Default::default() },
            ShellSettingsPatch { bar_radius: Some(40), ..Default::default() },
            ShellSettingsPatch { launcher_max_results: Some(0), ..Default::default() },
            ShellSettingsPatch {
                launcher_terminal: Some(Some("  ".into())),
                ..Default::default()
            },
        ];

        for patch in cases {
            let err = apply_shell_patch_to_str("", &patch).unwrap_err();
            assert!(
                matches!(err, SettingsEditError::InvalidValue { .. }),
                "expected InvalidValue, got {err:?}"
            );
        }
    }

    #[test]
    fn atomic_write_preserves_symlink_and_creates_missing_parent_dirs() {
        let dir = TempDir::new("symlink");
        let target_dir = dir.path().join("target");
        let link_dir = dir.path().join("link");
        fs::create_dir_all(&target_dir).unwrap();
        fs::create_dir_all(&link_dir).unwrap();

        let real_path = target_dir.join("real.kdl");
        fs::write(&real_path, "theme preset=\"clear_navy\"\n").unwrap();
        let link_path = link_dir.join("config.kdl");
        symlink(&real_path, &link_path).unwrap();

        let patch = ShellSettingsPatch {
            theme_preset: Some(ThemePreset::TokyoNight),
            ..Default::default()
        };
        let updated = edit_shell_config_file(&link_path, &patch).expect("edit via symlink");

        assert!(fs::symlink_metadata(&link_path)
            .unwrap()
            .file_type()
            .is_symlink());
        let real_contents = fs::read_to_string(&real_path).unwrap();
        assert_eq!(real_contents, updated);
        assert_eq!(parse_kdl(&real_contents).unwrap().theme.preset, ThemePreset::TokyoNight);

        let nested_path = dir.path().join("nested/a/b/config.kdl");
        let nested_updated = edit_shell_config_file(&nested_path, &patch).expect("nested write");
        assert_eq!(fs::read_to_string(&nested_path).unwrap(), nested_updated);
        assert_eq!(parse_kdl(&nested_updated).unwrap().theme.preset, ThemePreset::TokyoNight);
    }

    #[test]
    fn shell_patch_handles_unterminated_comments_and_duplicate_launcher_nodes() {
        let comment_only = "// my config";
        let patch = ShellSettingsPatch {
            theme_preset: Some(ThemePreset::TokyoNight),
            ..Default::default()
        };
        let out_comment = apply_shell_patch_to_str(comment_only, &patch).expect("comment only");
        assert!(out_comment.starts_with("// my config\n"));
        assert_eq!(parse_kdl(&out_comment).unwrap().theme.preset, ThemePreset::TokyoNight);

        let eof_comment = "theme preset=\"clear_navy\" // foo; bar";
        let out_eof = apply_shell_patch_to_str(
            eof_comment,
            &ShellSettingsPatch { bar_height: Some(42), ..Default::default() },
        )
        .expect("eof comment");
        assert_eq!(parse_kdl(&out_eof).unwrap().bar.height, 42);

        let dup_launcher = "launcher terminal=\"kitty -e\"\nlauncher terminal=\"foot -e\"\n";
        let cleared = apply_shell_patch_to_str(
            dup_launcher,
            &ShellSettingsPatch { launcher_terminal: Some(None), ..Default::default() },
        )
        .expect("remove terminal from all launcher nodes");
        assert!(!cleared.contains("terminal"));
        assert_eq!(parse_kdl(&cleared).unwrap().launcher.terminal, None);
    }

    #[test]
    fn atomic_write_handles_dangling_symlink_chain_and_symlink_loop() {
        let dir = TempDir::new("dangling");
        let missing = dir.path().join("missing/target.kdl");
        let hop_b = dir.path().join("b.kdl");
        let hop_a = dir.path().join("a.kdl");
        symlink(&missing, &hop_b).unwrap();
        symlink(&hop_b, &hop_a).unwrap();

        let patch =
            ShellSettingsPatch { bar_position: Some(BarPosition::Top), ..Default::default() };
        let updated = edit_shell_config_file(&hop_a, &patch).expect("write through dangling chain");
        assert!(fs::symlink_metadata(&hop_a)
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(fs::symlink_metadata(&hop_b)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(fs::read_to_string(&missing).unwrap(), updated);
        assert_eq!(parse_kdl(&updated).unwrap().bar.position, BarPosition::Top);

        let loop_a = dir.path().join("loop_a.kdl");
        let loop_b = dir.path().join("loop_b.kdl");
        symlink(&loop_b, &loop_a).unwrap();
        symlink(&loop_a, &loop_b).unwrap();
        let err =
            write_atomic_preserving_symlink(&loop_a, "theme preset=\"clear_navy\"\n").unwrap_err();
        assert!(matches!(err, SettingsEditError::Io { .. }), "expected Io error, got {err:?}");
    }

    #[test]
    fn compositor_patch_preserves_comments_binds_and_untouched_sections() {
        let source = r#"// Compositor config header
general {
    // Keep existing cursor settings
    cursor-theme "Adwaita"
    outer-gap 4
    inner-gap 4
    vrr "on"
}

night-light {
    enabled #false
    temperature 4000
    night-brightness 0.8
}

input {
    touchpad {
        tap #true
        natural-scroll #false
    }
}

output "DP-1" {
    scale 1.25
    vrr "auto"
}

binds {
    Super+Return { spawn "kitty" }
}
"#;

        let mut output_scales = BTreeMap::new();
        output_scales.insert("DP-1".to_string(), OutputScaleSetting::Factor(1.5));

        let patch = CompositorSettingsPatch {
            outer_gap: Some(12),
            vrr: Some(VrrMode::Auto),
            night_light_enabled: Some(true),
            night_light_temperature: Some(3200),
            night_light_brightness: Some(0.7_f32),
            touchpad_natural_scroll: Some(true),
            output_scales,
            ..Default::default()
        };

        let updated =
            apply_compositor_patch_to_str(source, &patch).expect("apply compositor patch");

        assert!(updated.contains("// Compositor config header"));
        assert!(updated.contains("// Keep existing cursor settings"));
        assert!(updated.contains(r#"cursor-theme "Adwaita""#));
        assert!(updated.contains("tap #true"));
        assert!(updated.contains("night-brightness 0.7\n"));
        assert!(updated.contains("binds {\n    Super+Return { spawn \"kitty\" }\n}"));

        let dir = TempDir::new("compositor-preserve");
        let cfg_path = dir.path().join("config.kdl");
        fs::write(&cfg_path, &updated).unwrap();
        let readback = read_compositor_settings(&cfg_path).expect("readback");
        assert_eq!(readback.outer_gap, 12);
        assert_eq!(readback.inner_gap, 4);
        assert_eq!(readback.vrr, VrrMode::Auto);
        assert!(readback.night_light_enabled);
        assert_eq!(readback.night_light_temperature, 3200);
        assert_eq!(readback.night_light_brightness, 0.7);
        assert!(readback.touchpad_natural_scroll);
        assert_eq!(readback.output_scales.get("DP-1"), Some(&OutputScaleSetting::Factor(1.5)));
    }

    #[test]
    fn compositor_patch_supports_auto_and_numeric_output_scale() {
        let initial = r#"output "eDP-1" {
    scale 1.5
}
"#;
        let to_auto = CompositorSettingsPatch {
            output_scales: BTreeMap::from([("eDP-1".to_string(), OutputScaleSetting::Auto)]),
            ..Default::default()
        };
        let auto_str = apply_compositor_patch_to_str(initial, &to_auto).expect("set auto");
        let dir = TempDir::new("scale");
        let cfg_path = dir.path().join("config.kdl");
        fs::write(&cfg_path, &auto_str).unwrap();
        assert_eq!(
            read_compositor_settings(&cfg_path)
                .unwrap()
                .output_scales
                .get("eDP-1"),
            Some(&OutputScaleSetting::Auto)
        );

        let to_numeric = CompositorSettingsPatch {
            output_scales: BTreeMap::from([("eDP-1".to_string(), OutputScaleSetting::Factor(2.0))]),
            ..Default::default()
        };
        let numeric_str = apply_compositor_patch_to_str(&auto_str, &to_numeric).expect("set 2.0");
        fs::write(&cfg_path, &numeric_str).unwrap();
        assert_eq!(
            read_compositor_settings(&cfg_path)
                .unwrap()
                .output_scales
                .get("eDP-1"),
            Some(&OutputScaleSetting::Factor(2.0))
        );
    }

    #[test]
    fn compositor_reader_follows_includes_later_overrides_earlier() {
        let dir = TempDir::new("includes");
        let base_path = dir.path().join("base.kdl");
        let root_path = dir.path().join("config.kdl");

        fs::write(
            &base_path,
            r#"general {
    outer-gap 16
    inner-gap 8
    vrr "off"
}
night-light {
    enabled #false
    temperature 4500
    night-brightness 0.5
}
output "eDP-1" {
    scale "1.25"
}
"#,
        )
        .unwrap();

        fs::write(
            &root_path,
            r#"include "base.kdl"
include "missing.kdl" optional=#true

general {
    inner-gap 6
}
"#,
        )
        .unwrap();

        let initial = read_compositor_settings(&root_path).expect("read with includes");
        assert_eq!(initial.outer_gap, 16);
        assert_eq!(initial.inner_gap, 6);
        assert_eq!(initial.vrr, VrrMode::Off);
        assert!(!initial.night_light_enabled);
        assert_eq!(initial.night_light_temperature, 4500);
        assert_eq!(initial.night_light_brightness, 0.5);
        assert_eq!(initial.output_scales.get("eDP-1"), Some(&OutputScaleSetting::Factor(1.25)));

        let patch = CompositorSettingsPatch {
            night_light_enabled: Some(true),
            touchpad_natural_scroll: Some(true),
            ..Default::default()
        };
        let updated = edit_compositor_config_file(&root_path, &patch).expect("patch root");
        let include_pos = updated.find(r#"include "base.kdl""#).unwrap();
        let night_pos = updated.find("night-light {").unwrap();
        assert!(night_pos > include_pos);

        let after = read_compositor_settings(&root_path).expect("re-read with includes");
        assert!(after.night_light_enabled);
        assert_eq!(after.night_light_temperature, 4500);
        assert!(after.touchpad_natural_scroll);
        assert_eq!(after.outer_gap, 16);
        assert_eq!(after.inner_gap, 6);
    }

    #[test]
    fn compositor_reader_detects_include_cycle() {
        let dir = TempDir::new("cycle");
        let a = dir.path().join("a.kdl");
        let b = dir.path().join("b.kdl");
        fs::write(&a, "include \"b.kdl\"\n").unwrap();
        fs::write(&b, "include \"a.kdl\"\n").unwrap();

        let err = read_compositor_settings(&a).unwrap_err();
        assert!(
            matches!(err, SettingsEditError::Include(_)),
            "expected Include cycle error, got {err:?}"
        );
    }

    #[test]
    fn compositor_patch_rejects_invalid_bounds() {
        let cases = [
            CompositorSettingsPatch { outer_gap: Some(200), ..Default::default() },
            CompositorSettingsPatch { inner_gap: Some(129), ..Default::default() },
            CompositorSettingsPatch { night_light_temperature: Some(500), ..Default::default() },
            CompositorSettingsPatch { night_light_brightness: Some(0.05), ..Default::default() },
            CompositorSettingsPatch {
                night_light_brightness: Some(f32::NAN),
                ..Default::default()
            },
            CompositorSettingsPatch {
                output_scales: BTreeMap::from([(
                    "DP-1".to_string(),
                    OutputScaleSetting::Factor(0.1),
                )]),
                ..Default::default()
            },
            CompositorSettingsPatch {
                output_scales: BTreeMap::from([(String::new(), OutputScaleSetting::Auto)]),
                ..Default::default()
            },
        ];

        for patch in cases {
            let err = apply_compositor_patch_to_str("", &patch).unwrap_err();
            assert!(
                matches!(err, SettingsEditError::InvalidValue { .. }),
                "expected InvalidValue, got {err:?}"
            );
        }
    }

    #[test]
    fn compositor_reader_handles_gap_clamping_and_i128_overflow() {
        let dir = TempDir::new("gaps");
        let cfg = dir.path().join("config.kdl");
        fs::write(&cfg, "general {\n    outer-gap -5\n    inner-gap 10\n    vrr \" AUTO \"\n}\n")
            .unwrap();
        let settings = read_compositor_settings(&cfg).expect("clamped gaps");
        assert_eq!(settings.outer_gap, 0);
        assert_eq!(settings.inner_gap, 10);
        assert_eq!(settings.vrr, VrrMode::Auto);

        fs::write(&cfg, "general {\n    outer-gap 99999999999999999999\n}\n").unwrap();
        let err = read_compositor_settings(&cfg).unwrap_err();
        assert!(
            matches!(err, SettingsEditError::InvalidValue { .. }),
            "expected InvalidValue on i128 overflow, got {err:?}"
        );
    }

    #[test]
    fn unified_shell_patch_preserves_compositor_sections_and_appends_after_include() {
        let source = "include \"base.kdl\"\ngeneral {\n    outer-gap 10\n}\n";
        let patch = ShellSettingsPatch {
            theme_preset: Some(ThemePreset::TokyoNight),
            switcher_style: Some(SwitcherStyle::Dock),
            ..Default::default()
        };

        let updated =
            apply_unified_shell_patch_to_str(source, &patch).expect("apply unified patch");

        assert!(updated.contains("include \"base.kdl\""));
        assert!(updated.contains("general {\n    outer-gap 10\n}"));
        let include_pos = updated.find("include \"base.kdl\"").unwrap();
        let shell_pos = updated.find("shell {").unwrap();
        assert!(shell_pos > include_pos);

        let (cfg, saw_shell) =
            crate::config::parse_unified_kdl(&updated).expect("parse unified kdl");
        assert!(saw_shell);
        assert_eq!(cfg.theme.preset, ThemePreset::TokyoNight);
        assert_eq!(cfg.switcher.style, SwitcherStyle::Dock);
    }

    #[test]
    fn unified_shell_patch_updates_existing_shell_block_in_place() {
        let source = r#"// User header comment
general {
    outer-gap 12
}

shell {
    // Keep bar comment
    bar position="bottom" height=38
    launcher layout="palette" terminal="foot -e"
}
"#;
        let patch = ShellSettingsPatch {
            bar_height: Some(44),
            theme_preset: Some(ThemePreset::GraphiteIce),
            launcher_terminal: Some(None),
            ..Default::default()
        };

        let updated =
            apply_unified_shell_patch_to_str(source, &patch).expect("update existing shell block");

        assert!(updated.contains("// User header comment"));
        assert!(updated.contains("// Keep bar comment"));
        assert!(updated.contains("general {\n    outer-gap 12\n}"));
        assert!(!updated.contains("terminal="));

        let (cfg, saw_shell) =
            crate::config::parse_unified_kdl(&updated).expect("parse unified kdl");
        assert!(saw_shell);
        assert_eq!(cfg.bar.position, BarPosition::Bottom);
        assert_eq!(cfg.bar.height, 44);
        assert_eq!(cfg.theme.preset, ThemePreset::GraphiteIce);
        assert_eq!(cfg.launcher.layout, LauncherLayout::Palette);
        assert_eq!(cfg.launcher.terminal, None);

        // Empty patch and terminal-removal-only patch without an existing `shell` block
        // must NOT create an empty `shell {}` block.
        let no_shell_source = "general {\n    outer-gap 8\n}\n";
        let after_noop =
            apply_unified_shell_patch_to_str(no_shell_source, &ShellSettingsPatch::default())
                .expect("noop patch");
        assert!(!after_noop.contains("shell"));
        let (_, saw_after_noop) = crate::config::parse_unified_kdl(&after_noop).unwrap();
        assert!(!saw_after_noop);

        let after_remove_only = apply_unified_shell_patch_to_str(
            no_shell_source,
            &ShellSettingsPatch { launcher_terminal: Some(None), ..Default::default() },
        )
        .expect("terminal removal without shell block");
        assert!(!after_remove_only.contains("shell"));
        let (_, saw_after_remove) = crate::config::parse_unified_kdl(&after_remove_only).unwrap();
        assert!(!saw_after_remove);
    }

    #[test]
    fn shell_patch_sets_switcher_animation_standalone_and_unified() {
        let standalone_out = apply_shell_patch_to_str(
            "",
            &ShellSettingsPatch {
                switcher_animation: Some(SwitcherAnimation::Glide),
                ..Default::default()
            },
        )
        .expect("standalone switcher animation patch");
        assert!(
            standalone_out.contains("animation=\"glide\"")
                || standalone_out.contains("animation=glide"),
            "unexpected standalone output: {standalone_out}"
        );
        let standalone_cfg = parse_kdl(&standalone_out).expect("parse standalone");
        assert_eq!(standalone_cfg.switcher.animation, SwitcherAnimation::Glide);

        let unified_source = "general {\n    outer-gap 8\n}\n";
        let unified_out = apply_unified_shell_patch_to_str(
            unified_source,
            &ShellSettingsPatch {
                switcher_animation: Some(SwitcherAnimation::Both),
                ..Default::default()
            },
        )
        .expect("unified switcher animation patch");
        assert!(
            unified_out.contains("animation=\"both\"") || unified_out.contains("animation=both"),
            "unexpected unified output: {unified_out}"
        );
        let (unified_cfg, saw_shell) =
            crate::config::parse_unified_kdl(&unified_out).expect("parse unified");
        assert!(saw_shell);
        assert_eq!(unified_cfg.switcher.animation, SwitcherAnimation::Both);
    }

    #[test]
    fn unified_notifications_patch_roundtrips_and_preserves_comments() {
        let source = r#"// Unified config header
general {
    outer-gap 10
}

shell {
    // Keep theme comment
    theme preset="tokyo_night"
    notifications {
        // Keep existing notif comment
        enabled #true
        width 360
    }
}
"#;
        let patch = ShellSettingsPatch {
            notifications_enabled: Some(false),
            notifications_position: Some(NotificationPosition::TopCenter),
            notifications_monitor: Some(NotificationMonitor::Focused),
            notifications_width: Some(440),
            notifications_max_visible: Some(2),
            notifications_history_limit: Some(100),
            notifications_timeout_low_ms: Some(3_000),
            notifications_timeout_normal_ms: Some(7_500),
            notifications_critical_bypass_dnd: Some(false),
            notifications_silence_in_fullscreen: Some(true),
            notifications_show_countdown: Some(false),
            notifications_hide_body: Some(true),
            notifications_pause_on_hover: Some(false),
            ..Default::default()
        };

        let updated = apply_unified_shell_patch_to_str(source, &patch)
            .expect("apply unified notifications patch");

        assert!(updated.contains("// Unified config header"));
        assert!(updated.contains("// Keep theme comment"));
        assert!(updated.contains("// Keep existing notif comment"));
        assert!(updated.contains("general {\n    outer-gap 10\n}"));

        let (cfg, saw_shell) =
            crate::config::parse_unified_kdl(&updated).expect("parse updated unified kdl");
        assert!(saw_shell);
        assert_eq!(cfg.theme.preset, ThemePreset::TokyoNight);
        assert!(!cfg.notifications.enabled);
        assert_eq!(cfg.notifications.position, NotificationPosition::TopCenter);
        assert_eq!(cfg.notifications.monitor, NotificationMonitor::Focused);
        assert_eq!(cfg.notifications.width, 440);
        assert_eq!(cfg.notifications.max_visible, 2);
        assert_eq!(cfg.notifications.history_limit, 100);
        assert_eq!(cfg.notifications.timeout_low_ms, 3_000);
        assert_eq!(cfg.notifications.timeout_normal_ms, 7_500);
        assert!(!cfg.notifications.critical_bypass_dnd);
        assert!(cfg.notifications.silence_in_fullscreen);
        assert!(!cfg.notifications.show_countdown);
        assert!(cfg.notifications.hide_body);
        assert!(!cfg.notifications.pause_on_hover);

        // Also test creating `shell { notifications { ... } }` from scratch without an existing shell block.
        let fresh = apply_unified_shell_patch_to_str(
            "general {\n    outer-gap 4\n}\n",
            &ShellSettingsPatch {
                notifications_position: Some(NotificationPosition::BottomLeft),
                notifications_width: Some(300),
                ..Default::default()
            },
        )
        .expect("create shell notifications block");
        let (fresh_cfg, fresh_saw_shell) =
            crate::config::parse_unified_kdl(&fresh).expect("parse fresh unified kdl");
        assert!(fresh_saw_shell);
        assert_eq!(fresh_cfg.notifications.position, NotificationPosition::BottomLeft);
        assert_eq!(fresh_cfg.notifications.width, 300);
    }

    #[test]
    fn notifications_patch_rejects_out_of_bounds() {
        let cases = [
            ShellSettingsPatch { notifications_width: Some(239), ..Default::default() },
            ShellSettingsPatch { notifications_width: Some(601), ..Default::default() },
            ShellSettingsPatch { notifications_max_visible: Some(0), ..Default::default() },
            ShellSettingsPatch { notifications_max_visible: Some(9), ..Default::default() },
            ShellSettingsPatch { notifications_history_limit: Some(201), ..Default::default() },
            ShellSettingsPatch {
                notifications_timeout_low_ms: Some(60_001),
                ..Default::default()
            },
            ShellSettingsPatch {
                notifications_timeout_normal_ms: Some(60_001),
                ..Default::default()
            },
        ];

        for patch in cases {
            let err = apply_unified_shell_patch_to_str("", &patch).unwrap_err();
            assert!(
                matches!(err, SettingsEditError::InvalidValue { .. }),
                "expected InvalidValue, got {err:?}"
            );
        }
    }

    #[test]
    fn compositor_patch_roundtrips_touchpad_and_mouse_input_settings() {
        // Patching only mouse must not create an empty `touchpad {}` block.
        let mouse_only = apply_compositor_patch_to_str(
            "",
            &CompositorSettingsPatch { mouse_natural_scroll: Some(true), ..Default::default() },
        )
        .expect("mouse-only patch");
        assert!(mouse_only.contains("mouse {"));
        assert!(!mouse_only.contains("touchpad"));

        // Patching only touchpad must not create an empty `mouse {}` block.
        let touchpad_only = apply_compositor_patch_to_str(
            "",
            &CompositorSettingsPatch { touchpad_tap: Some(false), ..Default::default() },
        )
        .expect("touchpad-only patch");
        assert!(touchpad_only.contains("touchpad {"));
        assert!(!touchpad_only.contains("mouse"));

        // Full round-trip of all touchpad and mouse settings, preserving unknown siblings.
        let source = r#"input {
    touchpad {
        middle-emulation #true
    }
    device name="Trackball" {
        natural-scroll #false
    }
}
"#;
        let patch = CompositorSettingsPatch {
            touchpad_tap: Some(false),
            touchpad_natural_scroll: Some(true),
            touchpad_dwt: Some(false),
            touchpad_left_handed: Some(true),
            touchpad_scroll_method: Some(ScrollMethod::Edge),
            touchpad_accel_profile: Some(AccelProfile::Flat),
            touchpad_accel_speed: Some(0.35),
            mouse_natural_scroll: Some(true),
            mouse_left_handed: Some(true),
            mouse_accel_profile: Some(AccelProfile::Flat),
            mouse_accel_speed: Some(-0.25),
            ..Default::default()
        };

        let updated =
            apply_compositor_patch_to_str(source, &patch).expect("apply full input patch");
        assert!(updated.contains("middle-emulation #true"));
        assert!(updated.contains(r#"device name="Trackball""#));
        assert!(updated.contains("tap #false"));
        assert!(updated.contains("dwt #false"));
        assert!(
            updated.contains(r#"scroll-method "edge""#) || updated.contains("scroll-method edge"),
            "unexpected scroll-method in:\n{updated}"
        );
        assert!(
            updated.contains(r#"accel-profile "flat""#) || updated.contains("accel-profile flat"),
            "unexpected accel-profile in:\n{updated}"
        );
        assert!(updated.contains("accel-speed 0.35"));
        assert!(updated.contains("accel-speed -0.25"));

        let dir = TempDir::new("input-roundtrip");
        let cfg_path = dir.path().join("config.kdl");
        fs::write(&cfg_path, &updated).unwrap();
        let readback = read_compositor_settings(&cfg_path).expect("readback full input settings");
        assert!(!readback.touchpad_tap);
        assert!(readback.touchpad_natural_scroll);
        assert!(!readback.touchpad_dwt);
        assert!(readback.touchpad_left_handed);
        assert_eq!(readback.touchpad_scroll_method, ScrollMethod::Edge);
        assert_eq!(readback.touchpad_accel_profile, AccelProfile::Flat);
        assert_eq!(readback.touchpad_accel_speed, 0.35);
        assert!(readback.mouse_natural_scroll);
        assert!(readback.mouse_left_handed);
        assert_eq!(readback.mouse_accel_profile, AccelProfile::Flat);
        assert_eq!(readback.mouse_accel_speed, -0.25);

        // Verify -0.001 normalizes to +0.0 (not "-0.0") and integer accel-speed reads back cleanly.
        let neg_zero = apply_compositor_patch_to_str(
            "",
            &CompositorSettingsPatch { touchpad_accel_speed: Some(-0.001), ..Default::default() },
        )
        .expect("normalize -0.0");
        assert!(!neg_zero.contains("-0.0"));

        let int_cfg = dir.path().join("int.kdl");
        fs::write(
            &int_cfg,
            "input {\n    touchpad {\n        accel-speed 1\n        scroll-method \"on-button-down\"\n    }\n    mouse {\n        accel-speed -1\n        accel-profile \"adaptive\"\n    }\n}\n",
        )
        .unwrap();
        let int_read = read_compositor_settings(&int_cfg).expect("read integer accel-speed");
        assert_eq!(int_read.touchpad_accel_speed, 1.0);
        assert_eq!(int_read.touchpad_scroll_method, ScrollMethod::OnButtonDown);
        assert_eq!(int_read.mouse_accel_speed, -1.0);
        assert_eq!(int_read.mouse_accel_profile, AccelProfile::Adaptive);

        // Out-of-range accel_speed and unknown enum strings must return InvalidValue.
        for bad_patch in [
            CompositorSettingsPatch { touchpad_accel_speed: Some(1.5), ..Default::default() },
            CompositorSettingsPatch { mouse_accel_speed: Some(-1.5), ..Default::default() },
            CompositorSettingsPatch { mouse_accel_speed: Some(f32::NAN), ..Default::default() },
        ] {
            let err = apply_compositor_patch_to_str("", &bad_patch).unwrap_err();
            assert!(
                matches!(err, SettingsEditError::InvalidValue { .. }),
                "expected InvalidValue, got {err:?}"
            );
        }

        let bad_kdl = dir.path().join("bad.kdl");
        for bad_src in [
            "input { touchpad { scroll-method \"diagonal\" } }\n",
            "input { mouse { accel-profile \"fast\" } }\n",
            "input { mouse { accel-speed 1.5 } }\n",
        ] {
            fs::write(&bad_kdl, bad_src).unwrap();
            let err = read_compositor_settings(&bad_kdl).unwrap_err();
            assert!(
                matches!(err, SettingsEditError::InvalidValue { .. }),
                "expected InvalidValue for `{bad_src}`, got {err:?}"
            );
        }
    }

    #[test]
    fn shell_patch_updates_bar_clock_format_standalone_and_unified() {
        // 1. Existing `clock` child node is updated in place, preserving siblings.
        let existing_src = r#"bar position="bottom" height=38 {
    right {
        stats
        clock format="%H:%M"
        control-center
    }
}
"#;
        let updated_existing = apply_shell_patch_to_str(
            existing_src,
            &ShellSettingsPatch {
                bar_clock_format: Some("%I:%M %p".into()),
                ..Default::default()
            },
        )
        .expect("update existing clock");
        let cfg_existing = parse_kdl(&updated_existing).expect("parse updated existing");
        assert_eq!(
            cfg_existing.bar.right,
            vec![
                BarModule::Stats {
                    interval_ms: None,
                    quantize: true,
                    show_cpu: true,
                    show_memory: true,
                    show_temp: true,
                    show_net: true,
                },
                BarModule::Clock { format: "%I:%M %p".into() },
                BarModule::ControlCenter,
            ]
        );

        // 2. `clock` nested inside `pill { ... }` in `left` / `center` / `right` is updated.
        let pill_src = r#"bar {
    left {
        pill spacing=8 {
            clock format="%H:%M"
        }
    }
}
"#;
        let updated_pill = apply_shell_patch_to_str(
            pill_src,
            &ShellSettingsPatch {
                bar_clock_format: Some("%I:%M %p".into()),
                ..Default::default()
            },
        )
        .expect("update clock inside pill");
        let cfg_pill = parse_kdl(&updated_pill).expect("parse updated pill");
        assert_eq!(
            cfg_pill.bar.left,
            vec![BarModule::Pill {
                spacing: 8,
                children: vec![BarModule::Clock { format: "%I:%M %p".into() }],
            }]
        );

        // 3. Positional `"clock"` shorthand is converted into a child `clock format="..."` node
        //    without duplicate `clock` entries.
        let shorthand_src = r#"bar {
    right "stats" "clock" "control-center"
}
"#;
        let updated_shorthand = apply_shell_patch_to_str(
            shorthand_src,
            &ShellSettingsPatch {
                bar_clock_format: Some("%I:%M %p".into()),
                ..Default::default()
            },
        )
        .expect("convert positional clock");
        let cfg_shorthand = parse_kdl(&updated_shorthand).expect("parse converted shorthand");
        assert_eq!(
            cfg_shorthand.bar.right,
            vec![
                BarModule::Stats {
                    interval_ms: None,
                    quantize: true,
                    show_cpu: true,
                    show_memory: true,
                    show_temp: true,
                    show_net: true,
                },
                BarModule::ControlCenter,
                BarModule::Clock { format: "%I:%M %p".into() },
            ]
        );

        // 4. Existing `bar` with `right` lacking `clock` appends `clock` inside `right`.
        let right_no_clock = r#"bar {
    right {
        stats
        control-center
    }
}
"#;
        let updated_right = apply_shell_patch_to_str(
            right_no_clock,
            &ShellSettingsPatch {
                bar_clock_format: Some("%I:%M %p".into()),
                ..Default::default()
            },
        )
        .expect("append clock to existing right");
        let cfg_right = parse_kdl(&updated_right).expect("parse appended right");
        assert_eq!(
            cfg_right.bar.right,
            vec![
                BarModule::Stats {
                    interval_ms: None,
                    quantize: true,
                    show_cpu: true,
                    show_memory: true,
                    show_temp: true,
                    show_net: true,
                },
                BarModule::ControlCenter,
                BarModule::Clock { format: "%I:%M %p".into() },
            ]
        );

        // 5. Missing `bar` or missing `bar.right` creates `bar { right { ... } }` with the
        //    full default right module set (standalone + unified).
        let created_standalone = apply_shell_patch_to_str(
            "bar position=\"top\" {\n    left \"tray\"\n}\n",
            &ShellSettingsPatch {
                bar_clock_format: Some("%I:%M %p".into()),
                ..Default::default()
            },
        )
        .expect("create missing bar.right standalone");
        let cfg_created_standalone =
            parse_kdl(&created_standalone).expect("parse created standalone");
        assert_eq!(cfg_created_standalone.bar.position, BarPosition::Top);
        assert_eq!(cfg_created_standalone.bar.left, vec![BarModule::Tray]);
        assert_eq!(
            cfg_created_standalone.bar.right,
            vec![
                BarModule::Drives,
                BarModule::Stats {
                    interval_ms: None,
                    quantize: true,
                    show_cpu: true,
                    show_memory: true,
                    show_temp: true,
                    show_net: true,
                },
                BarModule::Pill {
                    spacing: 12,
                    children: vec![
                        BarModule::Audio { step: 3 },
                        BarModule::Battery { warn_below: 20 },
                    ],
                },
                BarModule::Clock { format: "%I:%M %p".into() },
                BarModule::ControlCenter,
            ]
        );

        let unified_src = "general {\n    outer-gap 8\n}\n";
        let created_unified = apply_unified_shell_patch_to_str(
            unified_src,
            &ShellSettingsPatch {
                bar_clock_format: Some("%I:%M %p".into()),
                ..Default::default()
            },
        )
        .expect("create missing bar.right unified");
        let (cfg_unified, saw_shell) =
            crate::config::parse_unified_kdl(&created_unified).expect("parse created unified");
        assert!(saw_shell);
        assert_eq!(
            cfg_unified.bar.right,
            vec![
                BarModule::Drives,
                BarModule::Stats {
                    interval_ms: None,
                    quantize: true,
                    show_cpu: true,
                    show_memory: true,
                    show_temp: true,
                    show_net: true,
                },
                BarModule::Pill {
                    spacing: 12,
                    children: vec![
                        BarModule::Audio { step: 3 },
                        BarModule::Battery { warn_below: 20 },
                    ],
                },
                BarModule::Clock { format: "%I:%M %p".into() },
                BarModule::ControlCenter,
            ]
        );

        // 6. Empty / whitespace format is rejected.
        for bad_fmt in ["", "   "] {
            let err = apply_shell_patch_to_str(
                "",
                &ShellSettingsPatch {
                    bar_clock_format: Some(bad_fmt.into()),
                    ..Default::default()
                },
            )
            .unwrap_err();
            assert!(
                matches!(err, SettingsEditError::InvalidValue { .. }),
                "expected InvalidValue for {bad_fmt:?}, got {err:?}"
            );
        }
    }

    #[test]
    fn compositor_patch_roundtrips_output_mode_position_and_enabled() {
        let source = r#"// Monitor configuration
output "DP-1" {
    scale 1.25
    vrr "auto"
    position 1920 0
}
"#;

        let patch = CompositorSettingsPatch {
            output_modes: BTreeMap::from([
                ("DP-1".to_string(), " 2560x1440@144 ".to_string()),
                ("HDMI-A-1".to_string(), "1920x1080@60".to_string()),
            ]),
            output_positions: BTreeMap::from([
                ("DP-1".to_string(), (0, 0)),
                ("HDMI-A-1".to_string(), (-1920, 120)),
            ]),
            output_enabled: BTreeMap::from([
                ("DP-1".to_string(), true),
                ("HDMI-A-1".to_string(), false),
            ]),
            ..Default::default()
        };

        let updated = apply_compositor_patch_to_str(source, &patch).expect("apply output patch");
        assert!(updated.contains("// Monitor configuration"));
        assert!(updated.contains("scale 1.25"));
        assert!(updated.contains("vrr \"auto\""));
        assert!(!updated.contains("position 1920 0"));
        assert!(updated.contains("position x=0 y=0"));
        assert!(updated.contains("position x=-1920 y=120"));
        assert!(updated.contains("mode \"2560x1440@144\""));
        assert!(updated.contains("enabled #true"));
        assert!(updated.contains("enabled #false"));

        let dir = TempDir::new("output-roundtrip");
        let cfg_path = dir.path().join("config.kdl");
        fs::write(&cfg_path, &updated).unwrap();
        let readback = read_compositor_settings(&cfg_path).expect("readback output settings");
        assert_eq!(readback.output_scales.get("DP-1"), Some(&OutputScaleSetting::Factor(1.25)));
        assert_eq!(readback.output_modes.get("DP-1").map(String::as_str), Some("2560x1440@144"));
        assert_eq!(readback.output_modes.get("HDMI-A-1").map(String::as_str), Some("1920x1080@60"));
        assert_eq!(readback.output_positions.get("DP-1"), Some(&(0, 0)));
        assert_eq!(readback.output_positions.get("HDMI-A-1"), Some(&(-1920, 120)));
        assert_eq!(readback.output_enabled.get("DP-1"), Some(&true));
        assert_eq!(readback.output_enabled.get("HDMI-A-1"), Some(&false));

        // Reading positional `position` directly still works.
        let positional_cfg = dir.path().join("positional.kdl");
        fs::write(
            &positional_cfg,
            "output \"eDP-1\" {\n    mode \" 1920x1200@60 \"\n    position -1920 1080\n    enabled #false\n}\n",
        )
        .unwrap();
        let pos_read = read_compositor_settings(&positional_cfg).expect("read positional");
        assert_eq!(pos_read.output_modes.get("eDP-1").map(String::as_str), Some("1920x1200@60"));
        assert_eq!(pos_read.output_positions.get("eDP-1"), Some(&(-1920, 1080)));
        assert_eq!(pos_read.output_enabled.get("eDP-1"), Some(&false));

        // Invalid patch values must return InvalidValue.
        for bad_patch in [
            CompositorSettingsPatch {
                output_modes: BTreeMap::from([(String::new(), "1920x1080@60".to_string())]),
                ..Default::default()
            },
            CompositorSettingsPatch {
                output_modes: BTreeMap::from([("DP-1".to_string(), "   ".to_string())]),
                ..Default::default()
            },
            CompositorSettingsPatch {
                output_positions: BTreeMap::from([(String::new(), (0, 0))]),
                ..Default::default()
            },
            CompositorSettingsPatch {
                output_positions: BTreeMap::from([("DP-1".to_string(), (MAX_OUTPUT_COORD + 1, 0))]),
                ..Default::default()
            },
            CompositorSettingsPatch {
                output_positions: BTreeMap::from([(
                    "DP-1".to_string(),
                    (0, -MAX_OUTPUT_COORD - 1),
                )]),
                ..Default::default()
            },
            CompositorSettingsPatch {
                output_enabled: BTreeMap::from([(String::new(), true)]),
                ..Default::default()
            },
        ] {
            let err = apply_compositor_patch_to_str("", &bad_patch).unwrap_err();
            assert!(
                matches!(err, SettingsEditError::InvalidValue { .. }),
                "expected InvalidValue, got {err:?}"
            );
        }

        // Invalid KDL forms must return InvalidValue.
        let bad_kdl = dir.path().join("bad-output.kdl");
        for bad_src in [
            "output \"DP-1\" { mode \"   \" }\n",
            "output \"DP-1\" { position 0 x=1 }\n",
            "output \"DP-1\" { position x=1 }\n",
            "output \"DP-1\" { position x=1 x=2 }\n",
            "output \"DP-1\" { position x=1 y=2 z=3 }\n",
            "output \"DP-1\" { position 100 }\n",
            "output \"DP-1\" { position x=0 y=0 { child 1 } }\n",
            "output \"DP-1\" { enabled \"yes\" }\n",
        ] {
            fs::write(&bad_kdl, bad_src).unwrap();
            let err = read_compositor_settings(&bad_kdl).unwrap_err();
            assert!(
                matches!(err, SettingsEditError::InvalidValue { .. }),
                "expected InvalidValue for `{bad_src}`, got {err:?}"
            );
        }
    }

    #[test]
    fn compositor_patch_roundtrips_idle_timeouts_preserving_custom_entries() {
        let dir = TempDir::new("idle-timeouts");
        let cfg_path = dir.path().join("config.kdl");

        // 1. Upsert all three managed timeouts into an existing `idle` block with custom entries.
        let source = r#"// Idle configuration
idle {
    before-sleep { spawn "swaylock -f"; }
    timeout 60 {
        on-timeout { spawn "my-dim"; }
    }
}
"#;
        let upsert_patch = CompositorSettingsPatch {
            idle_screen_blank_secs: Some(Some(300)),
            idle_lock_secs: Some(Some(600)),
            idle_suspend_secs: Some(Some(1800)),
            ..Default::default()
        };
        let upserted = apply_compositor_patch_to_str(source, &upsert_patch).expect("upsert idle");
        assert!(upserted.contains("// Idle configuration"));
        assert!(upserted.contains(r#"before-sleep { spawn "swaylock -f"; }"#));
        assert!(upserted.contains(r#"spawn "my-dim""#));
        assert!(upserted.contains("on-timeout { power-off-outputs; }"));
        assert!(upserted.contains("on-resume { power-on-outputs; }"));
        assert!(upserted.contains(r#"on-timeout { spawn "loginctl lock-session"; }"#));
        assert!(upserted.contains(r#"on-timeout { spawn "systemctl suspend"; }"#));

        fs::write(&cfg_path, &upserted).unwrap();
        let readback = read_compositor_settings(&cfg_path).expect("readback upserted");
        assert_eq!(readback.idle_screen_blank_secs, Some(300));
        assert_eq!(readback.idle_lock_secs, Some(600));
        assert_eq!(readback.idle_suspend_secs, Some(1800));

        // 2. Update existing managed timeouts in place and remove one (`Some(None)`),
        //    preserving custom hooks, custom timeouts, and untouched managed timeouts.
        let update_patch = CompositorSettingsPatch {
            idle_screen_blank_secs: Some(Some(120)),
            idle_lock_secs: Some(None),
            ..Default::default()
        };
        let updated =
            apply_compositor_patch_to_str(&upserted, &update_patch).expect("update/remove idle");
        assert!(updated.contains(r#"before-sleep { spawn "swaylock -f"; }"#));
        assert!(updated.contains(r#"spawn "my-dim""#));
        assert!(!updated.contains("loginctl lock-session"));
        assert!(updated.contains("timeout 120 {"));
        assert!(updated.contains("on-resume { power-on-outputs; }"));
        assert!(updated.contains(r#"spawn "systemctl suspend""#));

        fs::write(&cfg_path, &updated).unwrap();
        let readback = read_compositor_settings(&cfg_path).expect("readback updated");
        assert_eq!(readback.idle_screen_blank_secs, Some(120));
        assert_eq!(readback.idle_lock_secs, None);
        assert_eq!(readback.idle_suspend_secs, Some(1800));

        // 3. Removing on a file without `idle` does not create an empty `idle {}` block.
        let no_idle_removed = apply_compositor_patch_to_str(
            "general {\n    outer-gap 8\n}\n",
            &CompositorSettingsPatch { idle_suspend_secs: Some(None), ..Default::default() },
        )
        .expect("remove without idle block");
        assert!(!no_idle_removed.contains("idle"));

        // 4. Reject `Some(Some(0))` for all three idle timeout fields.
        for bad_patch in [
            CompositorSettingsPatch { idle_screen_blank_secs: Some(Some(0)), ..Default::default() },
            CompositorSettingsPatch { idle_lock_secs: Some(Some(0)), ..Default::default() },
            CompositorSettingsPatch { idle_suspend_secs: Some(Some(0)), ..Default::default() },
        ] {
            let err = apply_compositor_patch_to_str("", &bad_patch).unwrap_err();
            assert!(
                matches!(err, SettingsEditError::InvalidValue { ref field, .. } if field.starts_with("idle.")),
                "expected InvalidValue on idle.*, got {err:?}"
            );
        }

        // 5. Included file timeouts are overridden only if a later `idle` block defines `timeout`.
        let base_path = dir.path().join("base.kdl");
        let root_path = dir.path().join("root.kdl");
        fs::write(
            &base_path,
            "idle {\n    timeout 300 { on-timeout { power-off-outputs; } }\n    timeout 600 { on-timeout { spawn \"loginctl lock-session\"; } }\n}\n",
        )
        .unwrap();
        fs::write(
            &root_path,
            "include \"base.kdl\"\nidle {\n    before-sleep { spawn \"swaylock -f\"; }\n}\n",
        )
        .unwrap();
        let hook_only = read_compositor_settings(&root_path).expect("hook-only idle override");
        assert_eq!(hook_only.idle_screen_blank_secs, Some(300));
        assert_eq!(hook_only.idle_lock_secs, Some(600));

        fs::write(
            &root_path,
            "include \"base.kdl\"\nidle {\n    timeout 60 { on-timeout { spawn \"my-dim\"; } }\n}\n",
        )
        .unwrap();
        let timeout_override = read_compositor_settings(&root_path).expect("timeout idle override");
        assert_eq!(timeout_override.idle_screen_blank_secs, None);
        assert_eq!(timeout_override.idle_lock_secs, None);
        assert_eq!(timeout_override.idle_suspend_secs, None);
    }

    #[test]
    fn compositor_patch_roundtrips_input_keyboard() {
        // Patching keyboard alone must not create empty `touchpad {}` or `mouse {}` blocks.
        let kb_only = apply_compositor_patch_to_str(
            "",
            &CompositorSettingsPatch {
                keyboard_layout: Some("fr".to_string()),
                ..Default::default()
            },
        )
        .expect("keyboard-only patch");
        assert!(kb_only.contains("keyboard {"));
        assert!(!kb_only.contains("touchpad"));
        assert!(!kb_only.contains("mouse"));

        // Preserve sibling `touchpad`, `mouse`, and `device` blocks while trimming whitespace
        // and supporting empty `variant` / `options`.
        let source = r#"input {
    touchpad {
        tap #true
    }
    mouse {
        natural-scroll #true
    }
    device name="Trackball" {
        left-handed #true
    }
}
"#;
        let patch = CompositorSettingsPatch {
            keyboard_layout: Some(" de ".to_string()),
            keyboard_variant: Some(" nodeadkeys ".to_string()),
            keyboard_options: Some(" ctrl:nocaps ".to_string()),
            keyboard_repeat_rate: Some(40),
            keyboard_repeat_delay: Some(300),
            ..Default::default()
        };
        let updated = apply_compositor_patch_to_str(source, &patch).expect("apply keyboard patch");
        assert!(updated.contains("tap #true"));
        assert!(updated.contains("natural-scroll #true"));
        assert!(updated.contains(r#"device name="Trackball""#));
        assert!(updated.contains("left-handed #true"));
        assert!(
            updated.contains(r#"layout "de""#) || updated.contains("layout de"),
            "unexpected layout in:\n{updated}"
        );
        assert!(
            updated.contains(r#"variant "nodeadkeys""#) || updated.contains("variant nodeadkeys"),
            "unexpected variant in:\n{updated}"
        );
        assert!(
            updated.contains(r#"options "ctrl:nocaps""#) || updated.contains("options ctrl:nocaps"),
            "unexpected options in:\n{updated}"
        );
        assert!(updated.contains("repeat-rate 40"));
        assert!(updated.contains("repeat-delay 300"));

        let dir = TempDir::new("keyboard-roundtrip");
        let cfg_path = dir.path().join("config.kdl");
        fs::write(&cfg_path, &updated).unwrap();
        let readback = read_compositor_settings(&cfg_path).expect("readback keyboard settings");
        assert_eq!(readback.keyboard_layout, "de");
        assert_eq!(readback.keyboard_variant, "nodeadkeys");
        assert_eq!(readback.keyboard_options, "ctrl:nocaps");
        assert_eq!(readback.keyboard_repeat_rate, 40);
        assert_eq!(readback.keyboard_repeat_delay, 300);
        assert!(readback.touchpad_tap);
        assert!(readback.mouse_natural_scroll);

        // Clearing `variant` / `options` with empty or whitespace-only strings trims to `""`.
        let cleared = apply_compositor_patch_to_str(
            &updated,
            &CompositorSettingsPatch {
                keyboard_variant: Some(String::new()),
                keyboard_options: Some("   ".to_string()),
                ..Default::default()
            },
        )
        .expect("clear variant and options");
        fs::write(&cfg_path, &cleared).unwrap();
        let cleared_read = read_compositor_settings(&cfg_path).expect("readback cleared");
        assert_eq!(cleared_read.keyboard_layout, "de");
        assert_eq!(cleared_read.keyboard_variant, "");
        assert_eq!(cleared_read.keyboard_options, "");
        assert_eq!(cleared_read.keyboard_repeat_rate, 40);
        assert_eq!(cleared_read.keyboard_repeat_delay, 300);

        // Defaults when no `input.keyboard` block exists.
        let empty_cfg = dir.path().join("empty.kdl");
        fs::write(&empty_cfg, "").unwrap();
        let defaults = read_compositor_settings(&empty_cfg).expect("defaults");
        assert_eq!(defaults.keyboard_layout, "us");
        assert_eq!(defaults.keyboard_variant, "");
        assert_eq!(defaults.keyboard_options, "");
        assert_eq!(defaults.keyboard_repeat_rate, DEFAULT_KEYBOARD_REPEAT_RATE);
        assert_eq!(defaults.keyboard_repeat_delay, DEFAULT_KEYBOARD_REPEAT_DELAY);

        // Invalid patch values must return InvalidValue with expected field names.
        let bad_patches = [
            (
                "input.keyboard.layout",
                CompositorSettingsPatch {
                    keyboard_layout: Some(String::new()),
                    ..Default::default()
                },
            ),
            (
                "input.keyboard.layout",
                CompositorSettingsPatch {
                    keyboard_layout: Some("   ".to_string()),
                    ..Default::default()
                },
            ),
            (
                "input.keyboard.layout",
                CompositorSettingsPatch {
                    keyboard_layout: Some("us\0".to_string()),
                    ..Default::default()
                },
            ),
            (
                "input.keyboard.variant",
                CompositorSettingsPatch {
                    keyboard_variant: Some("in\0tl".to_string()),
                    ..Default::default()
                },
            ),
            (
                "input.keyboard.options",
                CompositorSettingsPatch {
                    keyboard_options: Some("ctrl:nocaps\0".to_string()),
                    ..Default::default()
                },
            ),
            (
                "input.keyboard.repeat-rate",
                CompositorSettingsPatch {
                    keyboard_repeat_rate: Some(MIN_KEYBOARD_REPEAT_RATE - 1),
                    ..Default::default()
                },
            ),
            (
                "input.keyboard.repeat-rate",
                CompositorSettingsPatch {
                    keyboard_repeat_rate: Some(MAX_KEYBOARD_REPEAT_RATE + 1),
                    ..Default::default()
                },
            ),
            (
                "input.keyboard.repeat-delay",
                CompositorSettingsPatch {
                    keyboard_repeat_delay: Some(MIN_KEYBOARD_REPEAT_DELAY - 1),
                    ..Default::default()
                },
            ),
            (
                "input.keyboard.repeat-delay",
                CompositorSettingsPatch {
                    keyboard_repeat_delay: Some(MAX_KEYBOARD_REPEAT_DELAY + 1),
                    ..Default::default()
                },
            ),
        ];
        for (expected_field, bad_patch) in bad_patches {
            let err = apply_compositor_patch_to_str("", &bad_patch).unwrap_err();
            match err {
                SettingsEditError::InvalidValue { field, .. } => {
                    assert_eq!(field, expected_field);
                }
                other => panic!("expected InvalidValue for {expected_field}, got {other:?}"),
            }
        }

        // Invalid KDL values on read must return InvalidValue with expected field names.
        let bad_kdl = dir.path().join("bad-keyboard.kdl");
        let bad_sources = [
            ("input.keyboard.layout", "input { keyboard { layout \"\" } }\n"),
            ("input.keyboard.layout", "input { keyboard { layout \"   \" } }\n"),
            ("input.keyboard.layout", "input { keyboard { layout \"us\\u{0}\" } }\n"),
            ("input.keyboard.variant", "input { keyboard { variant \"in\\u{0}tl\" } }\n"),
            ("input.keyboard.options", "input { keyboard { options \"ctrl\\u{0}:nocaps\" } }\n"),
            ("input.keyboard.repeat-rate", "input { keyboard { repeat-rate 0 } }\n"),
            ("input.keyboard.repeat-rate", "input { keyboard { repeat-rate 201 } }\n"),
            (
                "input.keyboard.repeat-rate",
                "input { keyboard { repeat-rate 99999999999999999999 } }\n",
            ),
            ("input.keyboard.repeat-delay", "input { keyboard { repeat-delay 49 } }\n"),
            ("input.keyboard.repeat-delay", "input { keyboard { repeat-delay 5001 } }\n"),
            (
                "input.keyboard.repeat-delay",
                "input { keyboard { repeat-delay 99999999999999999999 } }\n",
            ),
        ];
        for (expected_field, bad_src) in bad_sources {
            fs::write(&bad_kdl, bad_src).unwrap();
            let err = read_compositor_settings(&bad_kdl).unwrap_err();
            match err {
                SettingsEditError::InvalidValue { field, .. } => {
                    assert_eq!(field, expected_field, "for `{bad_src}`");
                }
                other => panic!("expected InvalidValue for `{bad_src}`, got {other:?}"),
            }
        }
    }

    #[test]
    fn compositor_patch_rebinds_shortcut_preserving_action_and_comments() {
        let dir = TempDir::new("binds-rebind");
        let base_path = dir.path().join("base.kdl");
        let root_path = dir.path().join("config.kdl");

        // 1. Reading `binds` across includes, including float arg `dim 0.5` and `#null` unbind.
        fs::write(
            &base_path,
            r#"binds {
    Super+Return { spawn "xterm"; }
    Super+Space { close; }
}
"#,
        )
        .unwrap();
        let root_src = r#"include "base.kdl"

// Key bindings section
binds {
    // Launch terminal
    Super+Return { spawn "alacritty"; }
    Super+Q { close; }
    Super+D { dim 0.5; }
    Super+Space #null
}
"#;
        fs::write(&root_path, root_src).unwrap();

        let initial = read_compositor_settings(&root_path).expect("read binds with includes");
        assert_eq!(
            initial.bindings,
            vec![
                KeyBindingEntry {
                    combo: "Super+Return".into(),
                    action: "spawn \"alacritty\"".into(),
                },
                KeyBindingEntry { combo: "Super+Q".into(), action: "close".into() },
                KeyBindingEntry { combo: "Super+D".into(), action: "dim 0.5".into() },
            ]
        );

        // 2. Rebind `"Super+Return"` -> `"Super+Shift+Return"` preserving `{ spawn "alacritty"; }`
        //    and surrounding comments.
        let updated = apply_compositor_patch_to_str(
            root_src,
            &CompositorSettingsPatch {
                rebind: Some(("Super+Return".into(), "Super+Shift+Return".into())),
                ..Default::default()
            },
        )
        .expect("rebind Super+Return");
        assert!(updated.contains("// Key bindings section"));
        assert!(updated.contains("// Launch terminal"));
        assert!(updated.contains("Super+Shift+Return { spawn \"alacritty\"; }"));
        assert!(updated.contains("Super+Q { close; }"));
        assert!(updated.contains("Super+D { dim 0.5; }"));
        assert!(updated.contains("Super+Space #null"));
        assert!(!updated.contains("Super+Return {"));

        fs::write(&root_path, &updated).unwrap();
        let after = read_compositor_settings(&root_path).expect("readback rebound binds");
        assert_eq!(
            after.bindings,
            vec![
                KeyBindingEntry {
                    combo: "Super+Return".into(),
                    action: "spawn \"xterm\"".into(),
                },
                KeyBindingEntry {
                    combo: "Super+Shift+Return".into(),
                    action: "spawn \"alacritty\"".into(),
                },
                KeyBindingEntry { combo: "Super+Q".into(), action: "close".into() },
                KeyBindingEntry { combo: "Super+D".into(), action: "dim 0.5".into() },
            ]
        );

        // 3. `old == new` is a no-op (even if not present in root doc, e.g. with whitespace).
        let noop = apply_compositor_patch_to_str(
            &updated,
            &CompositorSettingsPatch {
                rebind: Some((" Super+Q ".into(), "Super+Q".into())),
                ..Default::default()
            },
        )
        .expect("old == new noop");
        assert_eq!(noop, updated);

        // 4. Reject duplicate target `"Super+Q"`, missing source, `#null`-only source, and invalid strings.
        for bad_rebind in [
            ("Super+Shift+Return", "Super+Q"),
            ("Super+Missing", "Super+M"),
            ("Super+Space", "Super+S"),
            ("", "Super+X"),
            ("Super+Q", "   "),
            ("Super+Q", "Super+\0X"),
        ] {
            let err = apply_compositor_patch_to_str(
                &updated,
                &CompositorSettingsPatch {
                    rebind: Some((bad_rebind.0.into(), bad_rebind.1.into())),
                    ..Default::default()
                },
            )
            .unwrap_err();
            assert!(
                matches!(err, SettingsEditError::InvalidValue { ref field, .. } if field == "binds"),
                "expected InvalidValue on binds for {bad_rebind:?}, got {err:?}"
            );
        }
    }

    #[test]
    fn shell_patch_updates_devices_toggles_preserving_existing_children() {
        // 1. Standalone `devices { ... }`: override a pre-existing child-node toggle
        //    (`auto-mount #false`) and underscore property (`notify_mtp=#false`), while
        //    preserving a non-patched child node (`file-manager "thunar"`).
        let standalone_src = r#"// Devices config
devices notify_mtp=#false {
    auto-mount #false
    file-manager "thunar"
}
"#;
        let patch = ShellSettingsPatch {
            devices_auto_mount: Some(true),
            devices_auto_open: Some(true),
            devices_notify_storage: Some(false),
            devices_notify_monitors: Some(false),
            devices_notify_usb_audio: Some(false),
            devices_auto_switch_usb_audio: Some(true),
            devices_notify_mtp: Some(true),
            devices_notify_gamepads: Some(false),
            ..Default::default()
        };
        let standalone_out =
            apply_shell_patch_to_str(standalone_src, &patch).expect("apply standalone devices");
        assert!(standalone_out.contains("// Devices config"));
        assert!(standalone_out.contains(r#"file-manager "thunar""#));
        assert!(!standalone_out.contains("auto-mount #false"));

        let standalone_cfg = parse_kdl(&standalone_out).expect("parse standalone devices");
        assert!(standalone_cfg.devices.auto_mount);
        assert!(standalone_cfg.devices.auto_open);
        assert!(!standalone_cfg.devices.notify_storage);
        assert!(!standalone_cfg.devices.notify_monitors);
        assert!(!standalone_cfg.devices.notify_usb_audio);
        assert!(standalone_cfg.devices.auto_switch_usb_audio);
        assert!(standalone_cfg.devices.notify_mtp);
        assert!(!standalone_cfg.devices.notify_gamepads);
        assert_eq!(standalone_cfg.devices.file_manager.as_deref(), Some("thunar"));

        // 2. Unified `shell { devices { ... } }`: overrides child-node toggle, preserves
        //    unrelated child (`file-manager "thunar"`), and creates missing toggles cleanly.
        let unified_src = r#"general {
    outer-gap 8
}

shell {
    devices {
        auto-mount #false
        auto_switch_usb_audio #false
        file-manager "thunar"
    }
}
"#;
        let unified_out =
            apply_unified_shell_patch_to_str(unified_src, &patch).expect("apply unified devices");
        assert!(unified_out.contains("general {\n    outer-gap 8\n}"));
        assert!(unified_out.contains(r#"file-manager "thunar""#));
        assert!(!unified_out.contains("auto-mount #false"));
        assert!(!unified_out.contains("auto_switch_usb_audio #false"));

        let (unified_cfg, saw_shell) =
            crate::config::parse_unified_kdl(&unified_out).expect("parse unified devices");
        assert!(saw_shell);
        assert!(unified_cfg.devices.auto_mount);
        assert!(unified_cfg.devices.auto_open);
        assert!(!unified_cfg.devices.notify_storage);
        assert!(!unified_cfg.devices.notify_monitors);
        assert!(!unified_cfg.devices.notify_usb_audio);
        assert!(unified_cfg.devices.auto_switch_usb_audio);
        assert!(unified_cfg.devices.notify_mtp);
        assert!(!unified_cfg.devices.notify_gamepads);
        assert_eq!(unified_cfg.devices.file_manager.as_deref(), Some("thunar"));

        // 3. Unified config without a `shell` block creates `shell { devices ... }`.
        let created_out = apply_unified_shell_patch_to_str(
            "general {\n    outer-gap 4\n}\n",
            &ShellSettingsPatch { devices_auto_mount: Some(true), ..Default::default() },
        )
        .expect("create shell.devices in unified");
        let (created_cfg, created_saw_shell) =
            crate::config::parse_unified_kdl(&created_out).expect("parse created unified");
        assert!(created_saw_shell);
        assert!(created_cfg.devices.auto_mount);
    }

    #[test]
    fn notification_app_rule_upsert_update_and_remove_roundtrip() {
        let source = r#"// Unified header
general {
    outer-gap 8
}

shell {
    // Shell comment
    notifications {
        // Keep notification comment
        enabled #true
        app "Slack" mode="default" bypass-dnd=#false
    }
}
"#;

        // 1. Upsert a new rule ("Firefox").
        let with_firefox = apply_unified_shell_patch_to_str(
            source,
            &ShellSettingsPatch {
                notifications_app_rule_upsert: Some(NotificationAppRule {
                    app_name: "Firefox".to_string(),
                    mode: NotificationAppMode::Silent,
                    bypass_dnd: false,
                    sound: None,
                }),
                ..Default::default()
            },
        )
        .expect("upsert Firefox rule");
        assert!(with_firefox.contains("// Unified header"));
        assert!(with_firefox.contains("// Shell comment"));
        assert!(with_firefox.contains("// Keep notification comment"));

        let (cfg1, saw1) = crate::config::parse_unified_kdl(&with_firefox).expect("parse 1");
        assert!(saw1);
        assert!(cfg1.notifications.enabled);
        assert_eq!(
            cfg1.notifications.app_rules,
            vec![
                NotificationAppRule {
                    app_name: "Slack".to_string(),
                    mode: NotificationAppMode::Default,
                    bypass_dnd: false,
                    sound: None,
                },
                NotificationAppRule {
                    app_name: "Firefox".to_string(),
                    mode: NotificationAppMode::Silent,
                    bypass_dnd: false,
                    sound: None,
                },
            ]
        );

        // 2. Update existing rule case-insensitively ("firefox") without duplicating.
        let updated_firefox = apply_unified_shell_patch_to_str(
            &with_firefox,
            &ShellSettingsPatch {
                notifications_app_rule_upsert: Some(NotificationAppRule {
                    app_name: "firefox".to_string(),
                    mode: NotificationAppMode::Default,
                    bypass_dnd: true,
                    sound: None,
                }),
                ..Default::default()
            },
        )
        .expect("update Firefox rule case-insensitively");
        assert_eq!(
            updated_firefox.matches("Firefox").count() + updated_firefox.matches("firefox").count(),
            1
        );
        let (cfg2, _) = crate::config::parse_unified_kdl(&updated_firefox).expect("parse 2");
        assert_eq!(
            cfg2.notifications.app_rules,
            vec![
                NotificationAppRule {
                    app_name: "Slack".to_string(),
                    mode: NotificationAppMode::Default,
                    bypass_dnd: false,
                    sound: None,
                },
                NotificationAppRule {
                    app_name: "Firefox".to_string(),
                    mode: NotificationAppMode::Default,
                    bypass_dnd: true,
                    sound: None,
                },
            ]
        );

        // 3. Remove "FIREFOX" without disturbing sibling nodes or comments.
        let removed_firefox = apply_unified_shell_patch_to_str(
            &updated_firefox,
            &ShellSettingsPatch {
                notifications_app_rule_remove: Some("FIREFOX".to_string()),
                ..Default::default()
            },
        )
        .expect("remove Firefox rule");
        assert!(removed_firefox.contains("// Unified header"));
        assert!(removed_firefox.contains("// Shell comment"));
        assert!(removed_firefox.contains("// Keep notification comment"));
        assert!(!removed_firefox.to_ascii_lowercase().contains("firefox"));
        let (cfg3, _) = crate::config::parse_unified_kdl(&removed_firefox).expect("parse 3");
        assert!(cfg3.notifications.enabled);
        assert_eq!(
            cfg3.notifications.app_rules,
            vec![NotificationAppRule {
                app_name: "Slack".to_string(),
                mode: NotificationAppMode::Default,
                bypass_dnd: false,
                sound: None,
            }]
        );

        // 4. Removing from a file without a `shell` block is a no-op.
        let no_shell = "general {\n    outer-gap 8\n}\n";
        let after_noop_remove = apply_unified_shell_patch_to_str(
            no_shell,
            &ShellSettingsPatch {
                notifications_app_rule_remove: Some("Firefox".to_string()),
                ..Default::default()
            },
        )
        .expect("remove without shell block");
        assert_eq!(after_noop_remove, no_shell);
        assert!(!after_noop_remove.contains("shell"));

        // 5. Rejects empty/whitespace app name on upsert and remove.
        for bad_patch in [
            ShellSettingsPatch {
                notifications_app_rule_upsert: Some(NotificationAppRule {
                    app_name: "   ".to_string(),
                    mode: NotificationAppMode::Blocked,
                    bypass_dnd: false,
                    sound: None,
                }),
                ..Default::default()
            },
            ShellSettingsPatch {
                notifications_app_rule_remove: Some(String::new()),
                ..Default::default()
            },
        ] {
            let err = apply_unified_shell_patch_to_str(no_shell, &bad_patch).unwrap_err();
            assert!(
                matches!(err, SettingsEditError::InvalidValue { ref field, .. } if field == "notifications.app"),
                "expected InvalidValue on notifications.app, got {err:?}"
            );
        }
    }

    #[test]
    fn notification_sound_patch_and_file_removal_roundtrip() {
        let source = r#"// Unified header
general {
    outer-gap 8
}

shell {
    // Keep shell comment
    notifications {
        // Keep notification comment
        enabled #true
        app "Slack" mode="default" bypass-dnd=#false
    }
}
"#;

        // 1. Upsert all sound fields + per-app sound override.
        let with_sound = apply_unified_shell_patch_to_str(
            source,
            &ShellSettingsPatch {
                notifications_sound_enabled: Some(false),
                notifications_sound_preset: Some(NotificationSoundPreset::Custom),
                notifications_sound_file: Some(Some("  /tmp/chime.ogg  ".to_string())),
                notifications_sound_volume: Some(45),
                notifications_app_rule_upsert: Some(NotificationAppRule {
                    app_name: "Slack".to_string(),
                    mode: NotificationAppMode::Default,
                    bypass_dnd: false,
                    sound: Some(false),
                }),
                ..Default::default()
            },
        )
        .expect("upsert sound fields and app sound");
        assert!(with_sound.contains("// Unified header"));
        assert!(with_sound.contains("// Keep shell comment"));
        assert!(with_sound.contains("// Keep notification comment"));

        let (cfg1, saw1) = crate::config::parse_unified_kdl(&with_sound).expect("parse 1");
        assert!(saw1);
        assert!(!cfg1.notifications.sound_enabled);
        assert_eq!(cfg1.notifications.sound_preset, NotificationSoundPreset::Custom);
        assert_eq!(cfg1.notifications.sound_file, Some(PathBuf::from("/tmp/chime.ogg")));
        assert_eq!(cfg1.notifications.sound_volume, 45);
        assert_eq!(
            cfg1.notifications.app_rules,
            vec![NotificationAppRule {
                app_name: "Slack".to_string(),
                mode: NotificationAppMode::Default,
                bypass_dnd: false,
                sound: Some(false),
            }]
        );

        // 2. Remove `sound-file` via Some(None) and clear per-app `sound` via None.
        let without_file = apply_unified_shell_patch_to_str(
            &with_sound,
            &ShellSettingsPatch {
                notifications_sound_file: Some(None),
                notifications_app_rule_upsert: Some(NotificationAppRule {
                    app_name: "slack".to_string(),
                    mode: NotificationAppMode::Default,
                    bypass_dnd: true,
                    sound: None,
                }),
                ..Default::default()
            },
        )
        .expect("remove sound-file and clear app sound");
        assert!(without_file.contains("// Unified header"));
        assert!(without_file.contains("// Keep shell comment"));
        assert!(without_file.contains("// Keep notification comment"));
        assert!(!without_file.contains("sound-file"));

        let (cfg2, _) = crate::config::parse_unified_kdl(&without_file).expect("parse 2");
        assert_eq!(cfg2.notifications.sound_preset, NotificationSoundPreset::Custom);
        assert_eq!(cfg2.notifications.sound_file, None);
        assert_eq!(
            cfg2.notifications.app_rules,
            vec![NotificationAppRule {
                app_name: "Slack".to_string(),
                mode: NotificationAppMode::Default,
                bypass_dnd: true,
                sound: None,
            }]
        );

        // 3. Standalone `notifications_sound_file: Some(None)` removes only `sound-file`.
        let standalone_source = "shell {\n    notifications {\n        sound-preset \"custom\"\n        sound-file \"/tmp/a.wav\"\n    }\n}\n";
        let standalone_removed = apply_unified_shell_patch_to_str(
            standalone_source,
            &ShellSettingsPatch { notifications_sound_file: Some(None), ..Default::default() },
        )
        .expect("standalone sound-file removal");
        assert!(!standalone_removed.contains("sound-file"));
        let (cfg3, _) = crate::config::parse_unified_kdl(&standalone_removed).expect("parse 3");
        assert_eq!(cfg3.notifications.sound_preset, NotificationSoundPreset::Custom);
        assert_eq!(cfg3.notifications.sound_file, None);

        // 4. Removing `sound-file` when there is no `shell` block is a no-op.
        let no_shell = "general {\n    outer-gap 8\n}\n";
        let noop = apply_unified_shell_patch_to_str(
            no_shell,
            &ShellSettingsPatch { notifications_sound_file: Some(None), ..Default::default() },
        )
        .expect("noop sound-file removal");
        assert_eq!(noop, no_shell);

        // 5. Rejects out-of-range volume and empty/whitespace sound-file.
        for bad_patch in [
            ShellSettingsPatch { notifications_sound_volume: Some(101), ..Default::default() },
            ShellSettingsPatch {
                notifications_sound_file: Some(Some("   ".to_string())),
                ..Default::default()
            },
        ] {
            let err = apply_unified_shell_patch_to_str(no_shell, &bad_patch).unwrap_err();
            assert!(
                matches!(err, SettingsEditError::InvalidValue { .. }),
                "expected InvalidValue, got {err:?}"
            );
        }
    }

    #[test]
    fn lock_screen_notification_patch_roundtrip() {
        let source = r#"// Unified header
general {
    outer-gap 8
}

shell {
    // Keep shell comment
    notifications {
        // Keep notification comment
        enabled #true
    }
}
"#;

        for mode in [
            LockScreenNotificationMode::Full,
            LockScreenNotificationMode::Off,
            LockScreenNotificationMode::Private,
        ] {
            let updated = apply_unified_shell_patch_to_str(
                source,
                &ShellSettingsPatch { notifications_lock_screen: Some(mode), ..Default::default() },
            )
            .expect("apply lock_screen patch");
            assert!(updated.contains("// Unified header"));
            assert!(updated.contains("// Keep shell comment"));
            assert!(updated.contains("// Keep notification comment"));

            let (cfg, saw_shell) =
                crate::config::parse_unified_kdl(&updated).expect("parse unified");
            assert!(saw_shell);
            assert!(cfg.notifications.enabled);
            assert_eq!(cfg.notifications.lock_screen, mode);
        }

        // Also creates `shell { notifications { lock-screen ... } }` when none existed.
        let no_shell = "general {\n    outer-gap 8\n}\n";
        let created = apply_unified_shell_patch_to_str(
            no_shell,
            &ShellSettingsPatch {
                notifications_lock_screen: Some(LockScreenNotificationMode::Full),
                ..Default::default()
            },
        )
        .expect("create shell.notifications.lock-screen");
        let (cfg, saw_shell) = crate::config::parse_unified_kdl(&created).expect("parse created");
        assert!(saw_shell);
        assert_eq!(cfg.notifications.lock_screen, LockScreenNotificationMode::Full);
    }
}
