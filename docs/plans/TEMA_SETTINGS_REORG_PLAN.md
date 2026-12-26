# Plan: Settings Reorganization — Power & Displays Brightness + Dedicated Firmware Page

## Summary

Clean up two organizational overlaps in `tema-settings`:
1. Move all display brightness controls (both internal laptop backlight and external DDC/CI monitors) exclusively to the **Displays** page and rename **Power & Brightness** → **Power** (matching GNOME / macOS).
2. Move **Firmware Updates** (`fwupd`) out of **Users & About** into its own dedicated **Firmware** page under the **HARDWARE** sidebar group (right below **Devices**), keeping **Users & About** focused on user accounts, fingerprint enrollment, and system specs.

## Prerequisites

- Base commit: `wip` (after committing the current live-test polish fixes on `wip`).
- No new crate dependencies.

## Read first

- `crates/tema-shell/src/ui/settings/mod.rs` (`SettingsPage`, `from_cli_name`, `title`, tests)
- `crates/tema-shell/src/ui/settings/chrome.rs` (sidebar navigation groups & items)
- `crates/tema-shell/src/ui/settings/pages.rs` (`build_page_content`, `SettingsPage::Power`, `SettingsPage::Displays`, `SettingsPage::UsersAbout`)
- `crates/tema-shell/src/ui/settings/power.rs` (`build_power_page`)
- `crates/tema-shell/src/ui/settings/displays.rs` (`build_displays_page`)
- `crates/tema-shell/src/ui/settings/firmware.rs` (`build_firmware_section`)
- `crates/tema-shell/src/bin/tema-settings.rs` (`initial_page`, DDC rediscovery triggers, `firmware_action_to_command`, `SettingsPage::UsersAbout` / `SettingsPage::Power` / `SettingsPage::Displays` branches)

## What it is, and what it is not

- **In scope:**
  - Remove internal backlight and external DDC/CI brightness sliders (and `DDC_PERMISSION_HINT`) from `power.rs`; rename `Power & Brightness` → `Power` in `mod.rs`, `chrome.rs`, and `power.rs`.
  - Render internal laptop backlight slider (`SettingsSlider::Brightness`) on the **Displays** page when the selected display is an internal connector (`is_internal_connector(&selected.name)`) and `brightness.device.is_some()` (alongside the existing external DDC/CI slider when an external display is selected).
  - Add `SettingsPage::Firmware` (`"firmware"` / `"fwupd"` CLI aliases, title `"Firmware"`, sidebar item under `HARDWARE` right after `Devices`).
  - Move `build_firmware_section` (plus `Refresh` / `RefreshMetadata` / `InstallUpdates` triggers and busy spinner wakeup) from `SettingsPage::UsersAbout` to `SettingsPage::Firmware`.
- **Out of scope:**
  - Control Center brightness sliders (untouched).
  - `fwupd` D-Bus worker protocol or `fwupdmgr` invocation (untouched).

## Decisions this plan relies on

| ID | Summary |
|---|---|
| User choice — Brightness Option A | Brightness lives only in **Displays**; rename **Power & Brightness** → **Power**. |
| User choice — Firmware Option 1 | Dedicated **Firmware** page under **HARDWARE** sidebar group (right below **Devices**), removed from **Users & About**. |

## Versions

None.

## Dependency graph

```text
Phase 1 (Power → Displays brightness + rename) ──▶ Phase 2 (Dedicated Firmware page)
```

---

## Phase 1: Move Brightness exclusively to Displays & rename `Power & Brightness` → `Power`

**Goal:** Remove brightness sliders from `Power`, add internal laptop backlight slider to `Displays` (matching external DDC/CI), and rename `Power & Brightness` → `Power`.

**Edit:**
- `crates/tema-shell/src/ui/settings/power.rs`
- `crates/tema-shell/src/ui/settings/displays.rs`
- `crates/tema-shell/src/ui/settings/pages.rs`
- `crates/tema-shell/src/ui/settings/chrome.rs`
- `crates/tema-shell/src/ui/settings/mod.rs`
- `crates/tema-shell/src/bin/tema-settings.rs`

### Steps
1. In `crates/tema-shell/src/ui/settings/mod.rs` (`SettingsPage::title`, `L184`) and `crates/tema-shell/src/ui/settings/chrome.rs` (`L455`), rename `"Power & Brightness"` to `"Power"`.
2. In `crates/tema-shell/src/ui/settings/power.rs`:
   - Remove `brightness: &BrightnessState` and `ddc: &DdcSnapshot` parameters (and `brightness_rows`, `MAX_DDC_SLIDERS`, `DDC_PERMISSION_HINT`, `DdcSnapshot`, `BrightnessState`, `slider_block`, `text_node`, `SettingsSlider` imports/items) from `build_power_page`.
   - Keep `Battery`, `Power Profile`, `Idle & Sleep`, `Lid & Suspend`, and `Battery Alerts`. Update the empty-state fallback title to `"Power"` and subtitle to `"No battery or power profile controls detected."`.
3. In `crates/tema-shell/src/ui/settings/displays.rs`:
   - Pass `brightness: &BrightnessState` into `build_displays_page` and `build_selected_output_card`.
   - Structure the brightness block (`L593–627`) as:
     - `if is_internal_connector(&selected.name)`: if `let Some(device) = brightness.device.as_deref()`, render `card_row(vec![slider_block(theme, "Brightness", Some(&format!("Backlight: {device} (5%–100%)")), format!("{pct}%"), SettingsSlider::Brightness, ((pct.clamp(5, 100) as f32 - 5.0) / 95.0).clamp(0.0, 1.0), hovered, s, border_w)], s)`.
     - `else if let Some((idx, display)) = ddc.displays.iter().enumerate().find(...)`: keep the existing external DDC/CI `slider_block` (`SettingsSlider::DdcBrightness(idx)`).
     - `else if ddc.permission_denied`: keep the existing `DDC_PERMISSION_HINT` row.
4. In `crates/tema-shell/src/ui/settings/pages.rs`, update the `SettingsPage::Power` and `SettingsPage::Displays` calls to match the updated signatures.
5. In `crates/tema-shell/src/bin/tema-settings.rs`:
   - Narrow DDC rediscovery triggers (`L2977`, `L3111`, `L3501–3516`) from `Power | Displays` to `Displays` only.
   - Move `dbus.send_system(SystemCommand::RefreshBrightness);` from the `page == SettingsPage::Power` branch (`L3502`) to the `page == SettingsPage::Displays` branch (`L3510–3516`), keeping `dbus.send_system(SystemCommand::RefreshPowerProfile);` on `SettingsPage::Power`.
6. Update existing unit tests in `crates/tema-shell/src/ui/settings/mod.rs` (`sidebar_groups_include_wifi_hardware_and_tema`, `power_page_emits_brightness_slider_and_power_profile_actions`, `power_page_emits_idle_timeout_actions` (`L6914` empty-state subtitle), `power_and_displays_pages_render_ddc_sliders_and_permission_hint`) to assert `"Power"` in sidebar, internal + DDC brightness sliders on `SettingsPage::Displays`, and no brightness sliders on `SettingsPage::Power`.

### Tests
- `ui::settings::tests::sidebar_groups_include_wifi_hardware_and_tema`
- `ui::settings::tests::power_page_emits_brightness_slider_and_power_profile_actions` (updated for `Power` without brightness + `Displays` with internal backlight)
- `ui::settings::tests::power_page_emits_idle_timeout_actions` (updated empty-state subtitle assertion)
- `ui::settings::tests::power_and_displays_pages_render_ddc_sliders_and_permission_hint` (updated so DDC slider + hint appear on `Displays` only)

### Done when
```bash
cargo fmt -- --check && cargo test -p tema-shell --lib ui::settings::tests && cargo test -p tema-shell --bin tema-settings && cargo check -p tema-shell --all-targets
```

**Commit:** `refactor(tema-settings): move all brightness sliders to Displays and rename Power page`

---

## Phase 2: Dedicated `Firmware` page under `HARDWARE`

**Goal:** Add `SettingsPage::Firmware` under the `HARDWARE` sidebar group (right after `Devices`), move `fwupd` UI and refresh hooks out of `Users & About` into `Firmware`, and show a clean empty/unavailable state when `fwupd` has no devices or is unavailable.

**Edit:**
- `crates/tema-shell/src/ui/settings/mod.rs`
- `crates/tema-shell/src/ui/settings/chrome.rs`
- `crates/tema-shell/src/ui/settings/pages.rs`
- `crates/tema-shell/src/ui/settings/firmware.rs`
- `crates/tema-shell/src/bin/tema-settings.rs`

### Steps
1. In `crates/tema-shell/src/ui/settings/mod.rs`:
   - Add `Firmware` variant to `SettingsPage` right after `Devices`.
   - Map `"firmware" | "fwupd"` → `Some(Self::Firmware)` in `SettingsPage::from_cli_name`.
   - Map `Self::Firmware => "Firmware"` in `SettingsPage::title`.
2. In `crates/tema-shell/src/ui/settings/chrome.rs`:
   - Add a `"Firmware"` nav item (`SettingsPage::Firmware`, Material Design chip icon `"\u{f035b}"` (`nf-md-memory`)) in the `HARDWARE` sidebar group right after `Devices`.
3. In `crates/tema-shell/src/ui/settings/firmware.rs`:
   - Import `setting_header` from `super::widgets` (alongside the existing widget imports at `L15–18`).
   - Keep `build_firmware_section` intact (as a private `fn` so existing unit tests at `L404`, `L481`, `L543` continue working unchanged, including its `"No firmware-updatable devices reported by fwupd."` empty-device card when `fw.available == true`).
   - Add:
     ```rust
     #[allow(clippy::too_many_arguments)]
     pub(super) fn build_firmware_page(
         fw: &FirmwareState,
         spinner_frame: u8,
         theme: &ThemeConfig,
         hovered: Option<&HoverTarget>,
         s: f32,
         border_w: f32,
         next_hit_id: &mut u64,
         hits: &mut HashMap<HitId, SettingsAction>,
     ) -> Vec<UiNode>
     ```
     - If `let Some(section) = build_firmware_section(fw, spinner_frame, theme, hovered, s, border_w, next_hit_id, hits)`: return `vec![section]`.
     - Otherwise (`!fw.available`): return `vec![section_header_row(theme, "Firmware Updates", None, s), grouped_card(theme, vec![card_row(vec![setting_header(theme, "Firmware Updates", Some(if !fw.initialized { "Checking fwupd service…" } else { "fwupd service is not available on this system." }), s)], s)], s, border_w)]`.
4. In `crates/tema-shell/src/ui/settings/pages.rs`:
   - Remove the `super::firmware::build_firmware_section(...)` block from `SettingsPage::UsersAbout`.
   - Add `SettingsPage::Firmware => super::firmware::build_firmware_page(&dbus.firmware, spinner_frame, theme, hovered, s, border_w, &mut next_hit_id, hits)`.
5. In `crates/tema-shell/src/bin/tema-settings.rs`:
   - Add `FirmwareState` to `use tema_shell::dbus::{...}` at `L33–36`.
   - Keep all `FingerprintCommand` hooks (`Refresh` at `L2961` / `L3521`, `CancelAndRelease` at `L3487`) on `SettingsPage::UsersAbout`.
   - Move `FirmwareCommand::Refresh` out of `SettingsPage::UsersAbout`:
     - At `L2961` (startup `opts.initial_page`, before `dbus_snap` is constructed at `L2969`): if `opts.initial_page == Some(SettingsPage::Firmware)`, call `dbus.send_firmware(FirmwareCommand::Refresh)` unconditionally.
     - At `L3521` (`SelectPage`): add a dedicated `else if should_refresh_firmware_on_page_select(page, &dbus_snap.firmware)` branch that calls `dbus.send_firmware(FirmwareCommand::Refresh)`, where `fn should_refresh_firmware_on_page_select(page: SettingsPage, fw: &FirmwareState) -> bool { page == SettingsPage::Firmware && !fw.initialized && !fw.busy }`.
   - Switch the `dbus_snap.firmware.busy` spinner poll check (`L3066`) from `SettingsPage::UsersAbout` to `SettingsPage::Firmware`.
6. Update tests in `crates/tema-shell/src/ui/settings/firmware.rs` (keep `L424` on `SettingsPage::UsersAbout` asserting firmware is absent there; switch `L578` to `SettingsPage::Firmware`; add explicit `SettingsPage::Firmware` assertions for `!fw.available` covering both `!fw.initialized` `"Checking fwupd service…"` and `fw.initialized` `"fwupd service is not available on this system."`), `crates/tema-shell/src/ui/settings/mod.rs` (`sidebar_groups_include_wifi_hardware_and_tema`, `users_about_page_renders_user_and_system_info`), and `crates/tema-shell/src/bin/tema-settings.rs` (`cli_parses_page_flag_and_rejects_unknown_page` for `"firmware"`/`"fwupd"`, plus unit test for `should_refresh_firmware_on_page_select`).

### Tests
- `ui::settings::firmware::tests::*`
- `ui::settings::tests::sidebar_groups_include_wifi_hardware_and_tema`
- `ui::settings::tests::users_about_page_renders_user_and_system_info`
- `tema-settings` bin tests (`cli_parses_page_flag_and_rejects_unknown_page`, `should_refresh_firmware_on_page_select`)

### Done when
```bash
cargo fmt -- --check && cargo test -p tema-shell --lib ui::settings:: && cargo test -p tema-shell --bin tema-settings && cargo check -p tema-shell --all-targets
```

**Commit:** `feat(tema-settings): move Firmware Updates into dedicated Firmware page under Hardware`
