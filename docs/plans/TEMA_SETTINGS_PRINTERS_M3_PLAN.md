# Tema Settings — Printers M3 Plan (Printing Options, Printer Details & Driver/PPD Picker)

Complete GNOME Control Center parity for the Printers page in `tema-settings`: add the **Printing Options** modal (per-printer IPP defaults for media, sides, color mode, orientation, quality, and resolution), the **Printer Details** modal (description, location, device URI, network sharing toggle, and searchable CUPS PPD/driver picker), and extend the **Add Printer** modal to support non-IPP URIs (`socket://`, `lpd://`, `usb://`) with the searchable PPD picker.

## Prerequisites

- M1 and M2 complete and reviewed on branch `printers` in `.claude/worktrees/printers` (`HEAD` at `3ff9494`).
- Design doc: `docs/designs/TEMA_SETTINGS_PRINTERS_DESIGN.md`.

## Read first

- `docs/designs/TEMA_SETTINGS_PRINTERS_DESIGN.md` — Contract 4, Decision D6, D8, Milestone M3.
- `crates/tema-shell/src/printers/mod.rs` — `PrinterInfo`, `PrinterOptions`, `PpdEntry`, `PpdCatalog`, `PrinterCommand` (`LoadPpds`, `LoadPrinterOptions`, `UpdateDetails`, `SaveOptions`, `AddPrinter`).
- `crates/tema-shell/src/ui/settings/printers.rs` — `build_printers_page`, `build_add_printer_modal`, `sanitize_queue_name`.
- `crates/tema-shell/src/ui/settings/mod.rs` — `SettingsModal`, `SettingsAction`, `AddPrinterField`, `SettingsView::layout`, `handle_key`, `open_add_printer_modal`, `take_add_printer_submission`, `set_modal_error`.
- `crates/tema-shell/src/bin/tema-settings.rs` — `apply_shell_action`, `apply_compositor_action`, `handle_printer_action`, `printer_command_for_action`, `ShellEvent::Key`, `ShellEvent::PointerButton`, `scanning_active`.

## What it is, and what it is not

- **What works when M3 is done:**
  - Every configured printer card exposes **Options** and **Details** actions.
  - **Printing Options** modal fetches supported/default IPP attributes (`media`, `sides`, `print-color-mode`, `orientation-requested`, `print-quality`, `printer-resolution`), renders human-friendly pill choices in the scrollable modal body, and saves only changed defaults via `PrinterCommand::SaveOptions`.
  - **Printer Details** modal edits description/info, location, device URI, and network sharing (`printer-is-shared`), and provides a searchable driver/PPD picker lazily loaded from `CUPS-Get-PPDs` (applying PPD changes via `PrinterCommand::UpdateDetails`).
  - **Add Printer** modal supports both IPP Everywhere (`everywhere`) and non-IPP URIs (`socket://`, `lpd://`, `usb://`) with the same searchable PPD picker, and uses `make_and_model` fallback when a discovered device's `info` is empty.
- **What is out of scope (Non-Goals):**
  - Printer queue rename (`PrinterRename`), printer classes, per-user ACLs, remote CUPS server administration.

## Decisions this plan relies on

| ID | Summary |
|---|---|
| D2 | PPD changes go through `PrinterCommand::UpdateDetails` (`cups-pk-helper` `PrinterAdd` + `PrinterSetShared`); option defaults use base option names (`"media"`, `"sides"`, `"print-color-mode"`, `"orientation-requested"`, `"print-quality"`, `"printer-resolution"`) via `PrinterCommand::SaveOptions`. |
| D6 | Add Printer defaults IPP/AirPrint URIs to `"everywhere"` unless a PPD is explicitly selected, and requires a selected PPD for non-IPP URIs (`socket://`, `lpd://`, `usb://`). |
| D8 | `CUPS-Get-PPDs` is fetched lazily via `PrinterCommand::LoadPpds` into `PpdCatalog` (`Arc<Vec<PpdEntry>>`), and the UI filters & caps rendered rows (`<= 40`) so Taffy never lays out thousands of rows. |

## Versions

No new dependencies.

## Phase Dependency Graph

```
Phase 1 (Printing Options modal + M3 SettingsAction variants + card buttons)
   │
   ▼
Phase 2 (Searchable PPD filter + Printer Details modal)
   │
   ▼
Phase 3 (Extend Add Printer modal for non-IPP URIs & PPD picker)
   │
   ▼
Phase 4 (Wire all M3 modals, commands & spinners in tema-settings.rs)
```

| Phase | Files created / edited |
|---|---|
| Phase 1 | `crates/tema-shell/src/ui/settings/printers.rs` (edit), `crates/tema-shell/src/ui/settings/mod.rs` (edit), `crates/tema-shell/src/bin/tema-settings.rs` (edit: permanent `return false` arms in `apply_shell_action` and `apply_compositor_action`) |
| Phase 2 | `crates/tema-shell/src/ui/settings/printers.rs` (edit), `crates/tema-shell/src/ui/settings/mod.rs` (edit) |
| Phase 3 | `crates/tema-shell/src/printers/mod.rs` (edit: add `pub fn uri_supports_everywhere`), `crates/tema-shell/src/ui/settings/printers.rs` (edit), `crates/tema-shell/src/ui/settings/mod.rs` (edit), `crates/tema-shell/src/bin/tema-settings.rs` (edit: update `take_add_printer_submission` tuple unpack) |
| Phase 4 | `crates/tema-shell/src/bin/tema-settings.rs` (edit) |

---

## Phase 1 — Printing Options Modal & M3 Action Variants

**Goal:** Add `Options` and `Details` buttons to printer cards, declare all M3 `SettingsAction` variants, and implement `SettingsModal::PrinterOptions` with dynamic IPP option pills and diff-based submission.

**Edit:**
- `crates/tema-shell/src/ui/settings/printers.rs`
- `crates/tema-shell/src/ui/settings/mod.rs`
- `crates/tema-shell/src/bin/tema-settings.rs` (add new M3 `SettingsAction` variants to the permanent `return false` exhaustive match arms in `apply_shell_action` and `apply_compositor_action`)

### Contracts

New enum in `crates/tema-shell/src/ui/settings/mod.rs`:
```rust
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum PrinterDetailsField {
    #[default]
    Info,
    Location,
    DeviceUri,
    PpdSearch,
}
```

New `SettingsAction` variants in `crates/tema-shell/src/ui/settings/mod.rs`:
```rust
    OpenPrinterOptions(String),
    SelectPrinterOption { key: String, value: String },
    SubmitPrinterOptions,
    OpenPrinterDetails(String),
    FocusPrinterDetailsField(PrinterDetailsField),
    TogglePrinterDetailsShared,
    SelectPrinterDetailsPpd(Option<String>),
    SubmitPrinterDetails,
    SelectAddPrinterPpd(Option<String>),
    LoadPrinterPpds,
```

New `SettingsModal` variant in `crates/tema-shell/src/ui/settings/mod.rs`:
```rust
    PrinterOptions {
        printer_name: String,
        pending: BTreeMap<String, String>,
        error: Option<String>,
    },
```

New methods on `SettingsView` in `crates/tema-shell/src/ui/settings/mod.rs` (import `std::collections::BTreeMap` in both `mod.rs` and `printers.rs`):
```rust
pub fn open_printer_options_modal(&mut self, printer_name: String);
pub fn select_printer_option(&mut self, key: String, value: String);
pub fn take_printer_options_submission(
    &mut self,
    loaded_options: &BTreeMap<String, crate::printers::PrinterOptions>,
) -> Option<(String, BTreeMap<String, Option<String>>)>;
```

New helpers in `crates/tema-shell/src/ui/settings/printers.rs`:
```rust
pub fn format_option_value_label(key: &str, value: &str) -> String;
#[allow(clippy::too_many_arguments)]
pub(super) fn build_printer_options_modal(
    theme: &ThemeConfig,
    printer_name: &str,
    pending: &BTreeMap<String, String>,
    error: Option<&str>,
    state: &PrintersState,
    hovered: Option<&HoverTarget>,
    w: f32,
    h: f32,
    s: f32,
    border_w: f32,
    spinner_frame: u8,
    modal_hits: &mut HashMap<HitId, SettingsAction>,
    body_hits: &mut HashMap<HitId, SettingsAction>,
) -> (UiNode, UiNode);
```

### Steps

1. In `crates/tema-shell/src/ui/settings/mod.rs`:
   - Import `std::collections::BTreeMap`.
   - Add `PrinterDetailsField`, the 10 M3 `SettingsAction` variants, and `SettingsModal::PrinterOptions`.
   - Extend `set_modal_error(&mut self, error: Option<String>)` to also match `SettingsModal::PrinterOptions { error: slot, .. }`.
   - Implement `open_printer_options_modal` (opens `SettingsModal::PrinterOptions { printer_name, pending: BTreeMap::new(), error: None }`, resets `self.modal_scroll = 0.0; self.hovered = None; self.layout_valid = false;`), `select_printer_option` (inserts `(key, value)` into `pending`, clears `*error = None`, sets `self.layout_valid = false`), and `take_printer_options_submission(loaded_options)`:
     - Looks up `let current = loaded_options.get(&printer_name);` and compares each `(key, new_val)` in `pending` against `current`'s existing default for `key` (`"media"` → `media_default`, `"sides"` → `sides_default`, `"print-color-mode"` → `color_mode_default`, `"orientation-requested"` → `orientation_default`, `"print-quality"` → `quality_default`, `"printer-resolution"` → `resolution_default`). Keeps only keys where `current_default.as_deref() != Some(new_val.as_str())`, mapping each to `Some(new_val)`. Closes the modal (`self.modal = None; self.modal_scroll = 0.0; self.hovered = None; self.layout_valid = false;`). Returns `Some((printer_name, changes))` if `!changes.is_empty()`, else `None`.
   - Wire `SettingsModal::PrinterOptions` in `layout()` (passing `(shell, Some(body))` for `HIT_MODAL_BODY_SLOT`) and `handle_key()` (`Escape` → close + reset `modal_scroll = 0.0` + `Redraw`; `Enter` → `SettingsKeyOutcome::Action(SettingsAction::SubmitPrinterOptions)`).
2. In `crates/tema-shell/src/ui/settings/printers.rs`:
   - Import `std::collections::BTreeMap`.
   - Add `"Options"` (`OpenPrinterOptions(printer.name.clone())`) and `"Details"` (`OpenPrinterDetails(printer.name.clone())`) pill buttons to `build_printer_card` actions row (before `Remove`).
   - Implement `format_option_value_label(key, value)`:
     - `"media"`: `"iso_a4_210x297mm"` → `"A4"`, `"iso_a5_148x210mm"` → `"A5"`, `"iso_a3_297x420mm"` → `"A3"`, `"na_letter_8.5x11in"` → `"Letter"`, `"na_legal_8.5x14in"` → `"Legal"`, `"na_executive_7.25x10.5in"` → `"Executive"`, `"na_index-4x6_4x6in"` → `"4×6 in"`; fallback: return `value.to_string()`.
     - `"sides"`: `"one-sided"` → `"Off"`, `"two-sided-long-edge"` → `"Long Edge"`, `"two-sided-short-edge"` → `"Short Edge"`.
     - `"print-color-mode"`: `"color"` → `"Color"`, `"monochrome"` → `"Monochrome"`, `"auto"` → `"Auto"`.
     - `"orientation-requested"`: `"3"` → `"Portrait"`, `"4"` → `"Landscape"`, `"5"` → `"Reverse Landscape"`, `"6"` → `"Reverse Portrait"`.
     - `"print-quality"`: `"3"` → `"Draft"`, `"4"` → `"Normal"`, `"5"` → `"High"`.
     - Otherwise return `value.to_string()`.
   - Implement `build_printer_options_modal` using the fixed-height modal shell (`min(500px, w - 32px)` × `min(520px, h - 32px)`, `HIT_MODAL_BACKDROP`, `HIT_MODAL_CARD`, `HIT_MODAL_BODY_SLOT`) and scrollable body:
     - Shows loading message with spinner when `state.options_loading_for.as_deref() == Some(printer_name)` and `!state.loaded_options.contains_key(printer_name)`.
     - Otherwise renders up to 6 flex-wrap pill groups with titles `"Paper Size"` (`"media"`), `"Two-Sided"` (`"sides"`), `"Color Mode"` (`"print-color-mode"`), `"Orientation"` (`"orientation-requested"`), `"Print Quality"` (`"print-quality"`), and `"Resolution"` (`"printer-resolution"`), skipping empty `*_supported` lists and highlighting the active choice (`pending.get(key).map(String::as_str).or(default.as_deref())`). If all 6 supported lists are empty, shows `"This printer does not report configurable IPP options."`.
     - Footer: optional error banner above buttons when `error.is_some()`, then `Cancel` (`CancelModal`) and `Save Options` (`SubmitPrinterOptions`).
3. In `crates/tema-shell/src/bin/tema-settings.rs`:
   - Add the 10 new M3 `SettingsAction` variants to the permanent `return false` match arms in `apply_shell_action` and `apply_compositor_action`.

### Tests (`crates/tema-shell/src/ui/settings/printers.rs` & `mod.rs`)

- `format_option_value_label_formats_known_ipp_values`: tests `media`, `sides`, `print-color-mode`, `orientation-requested`, `print-quality`, and passthrough resolution.
- `printer_options_modal_selects_and_diffs_changed_options`: opens modal, selects changed + unchanged options, verifies `take_printer_options_submission` emits only the changed keys and closes the modal.
- `printer_options_modal_scrolls_at_min_height`: populates 25 media sizes + all 6 option groups at `720x480`, verifies `modal_max_scroll > 0.0` and `scroll_by(32.0)` returns `true`.

### Done when

```bash
cargo test -p tema-shell -- ui::settings
cargo clippy -p tema-shell --all-targets --no-deps 2>&1 | rg 'src/ui/settings/printers\.rs'
cargo fmt -- --check
```

**Commit:** `tema-shell: add Printing Options modal and M3 printer action variants`

---

## Phase 2 — Searchable PPD Filter & Printer Details Modal

**Goal:** Add a fast, capped PPD search filter and `SettingsModal::PrinterDetails` supporting editable description, location, device URI, network sharing toggle, and searchable driver/PPD picker.

**Edit:**
- `crates/tema-shell/src/ui/settings/printers.rs`
- `crates/tema-shell/src/ui/settings/mod.rs`

### Contracts

In `crates/tema-shell/src/ui/settings/printers.rs`:
```rust
pub const MAX_VISIBLE_PPD_ROWS: usize = 40;

/// Filter `entries` by case-insensitive whitespace-separated terms matching
/// `make_and_model` or `name`, returning `(visible_slice_refs, total_match_count)`.
pub fn filter_ppds<'a>(
    entries: &'a [PpdEntry],
    query: &str,
    max_results: usize,
) -> (Vec<&'a PpdEntry>, usize);

#[allow(clippy::too_many_arguments)]
fn build_labeled_text_input(
    theme: &ThemeConfig,
    label: &str,
    placeholder: &str,
    input: &TextInput,
    is_focused: bool,
    focus_action: SettingsAction,
    hovered: Option<&HoverTarget>,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> UiNode;

#[allow(clippy::too_many_arguments)]
fn build_ppd_picker_section(
    theme: &ThemeConfig,
    state: &PrintersState,
    ppd_search: &TextInput,
    is_search_focused: bool,
    focus_search_action: SettingsAction,
    selected_ppd: Option<&str>,
    select_ppd_action: fn(Option<String>) -> SettingsAction,
    clear_label: &str,
    show_everywhere_shortcut: bool,
    hovered: Option<&HoverTarget>,
    s: f32,
    border_w: f32,
    spinner_frame: u8,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> Vec<UiNode>;
```

In `crates/tema-shell/src/ui/settings/mod.rs`:
```rust
    PrinterDetails {
        printer_name: String,
        info: TextInput,
        location: TextInput,
        device_uri: TextInput,
        shared: bool,
        ppd_search: TextInput,
        selected_ppd: Option<String>,
        focused: PrinterDetailsField,
        error: Option<String>,
    },
```

New methods on `SettingsView`:
```rust
pub fn open_printer_details_modal(&mut self, printer: &crate::printers::PrinterInfo);
pub fn focus_printer_details_field(&mut self, field: PrinterDetailsField);
pub fn toggle_printer_details_shared(&mut self);
pub fn select_printer_details_ppd(&mut self, ppd: Option<String>);
pub fn take_printer_details_submission(
    &mut self,
) -> Result<(String, String, String, String, bool, Option<String>), String>;
```
(Returns `Ok((name, info, location, device_uri, shared, new_ppd))`.)

### Steps

1. In `crates/tema-shell/src/ui/settings/printers.rs`:
   - Import `toggle_switch` from `super::widgets` (note: `toggle_switch` takes `action: SettingsAction` directly, not `Option<SettingsAction>`).
   - Generalize `build_labeled_text_input` to accept `is_focused: bool` and `focus_action: SettingsAction` (updating existing `AddPrinter` call sites to pass `focused == AddPrinterField::...` and `SettingsAction::FocusAddPrinterField(...)`).
   - Implement `filter_ppds`: splits `query` on ASCII whitespace into lowercase terms; an entry matches iff every term is a substring of `entry.make_and_model.to_lowercase()` or `entry.name.to_lowercase()`. Returns `(matches.into_iter().take(max_results).collect(), total_count)`.
   - Implement `build_ppd_picker_section`:
     - Renders the clickable `Search drivers...` input box (`build_labeled_text_input` with `is_search_focused` and `focus_search_action`), `"Load Drivers"` pill (`LoadPrinterPpds`) if `state.ppds.entries.is_empty() && !state.ppds_loading`, spinner text while `state.ppds_loading`, `WARNING_AMBER` notice if `state.ppds_error` is `Some`, `"IPP Everywhere (driverless)"` quick-select pill emitting `select_ppd_action(Some("everywhere".to_string()))` when `show_everywhere_shortcut` is `true`, `clear_label` pill emitting `select_ppd_action(None)` when `selected_ppd.is_some()`, and up to `MAX_VISIBLE_PPD_ROWS` clickable PPD rows emitting `select_ppd_action(Some(ppd.name.clone()))` showing `make_and_model` + muted `name`. When `state.ppds.entries` is non-empty and `total == 0`, displays `"No matching drivers found."`; when `total > shown`, displays `"Showing first {shown} of {total} matching drivers — type to refine"`.
   - Implement `build_printer_details_modal(...) -> (UiNode, UiNode)` using the fixed-height modal shell (`min(520px, w - 32px)` × `min(540px, h - 32px)`, `HIT_MODAL_BACKDROP`, `HIT_MODAL_CARD`, `HIT_MODAL_BODY_SLOT`) and scrollable body containing:
     - Editable `Description`, `Location`, `Device URI` input boxes (`FocusPrinterDetailsField`), `Share on local network` row with `toggle_switch` (`SettingsAction::TogglePrinterDetailsShared`), and `build_ppd_picker_section(..., FocusPrinterDetailsField(PrinterDetailsField::PpdSearch), selected_ppd, SettingsAction::SelectPrinterDetailsPpd, "Keep current driver", true, ...)`.
     - Footer: error banner (if any), `Cancel` (`CancelModal`), and `Save Details` (`SubmitPrinterDetails`).
2. In `crates/tema-shell/src/ui/settings/mod.rs`:
   - Add `SettingsModal::PrinterDetails`, extend `set_modal_error`, implement the 5 `SettingsView` methods:
     - `open_printer_details_modal`: initializes `info` (128), `location` (128), `device_uri` (256), `ppd_search` (128), pre-filling `info`/`location`/`device_uri` from `printer`, `shared = printer.is_shared`, `selected_ppd = None`, `focused = PrinterDetailsField::Info`, resets `modal_scroll = 0.0`, `hovered = None`, `layout_valid = false`.
     - `take_printer_details_submission`: validates `device_uri.trim().contains("://")` (setting `error` + `layout_valid = false` on failure), else closes modal and returns `Ok((printer_name, info, location, device_uri, shared, selected_ppd))`.
   - Wire `SettingsModal::PrinterDetails` in `layout()` and `handle_key()` (`Escape` → close + reset `modal_scroll`, `Enter` → `SubmitPrinterDetails`, `Tab`/`Shift+Tab` cycle `Info <-> Location <-> DeviceUri <-> PpdSearch`, typing routes to focused `TextInput` and clears `error`).

### Tests (`crates/tema-shell/src/ui/settings/printers.rs` & `mod.rs`)

- `filter_ppds_matches_multi_term_case_insensitive_and_caps_results`: tests multi-word query, case insensitivity, and cap + total count.
- `printer_details_modal_cycles_focus_toggles_shared_and_validates_uri`: tests `Tab`/`Shift+Tab` across all 4 fields, `toggle_printer_details_shared`, `select_printer_details_ppd`, invalid URI rejection, and valid submission.

### Done when

```bash
cargo test -p tema-shell -- ui::settings
cargo clippy -p tema-shell --all-targets --no-deps 2>&1 | rg 'src/ui/settings/printers\.rs'
cargo fmt -- --check
```

**Commit:** `tema-shell: add searchable PPD picker and Printer Details modal`

---

## Phase 3 — Extend Add Printer Modal for Non-IPP URIs & PPD Driver Selection

**Goal:** Enable non-IPP URIs (`socket://`, `lpd://`, `usb://`, etc.) and searchable PPD driver selection in the Add Printer modal, while keeping IPP Everywhere (`everywhere`) as the zero-config default for IPP/AirPrint printers.

**Edit:**
- `crates/tema-shell/src/printers/mod.rs` (add `pub fn uri_supports_everywhere(uri: &str) -> bool`)
- `crates/tema-shell/src/ui/settings/printers.rs`
- `crates/tema-shell/src/ui/settings/mod.rs`
- `crates/tema-shell/src/bin/tema-settings.rs` (update `take_add_printer_submission` call to unpack the new 5-tuple `(name, uri, ppd, info, location)`)

### Contracts

In `crates/tema-shell/src/printers/mod.rs`:
```rust
/// Returns `true` when CUPS's driverless `everywhere` model is expected to work for `uri`.
pub fn uri_supports_everywhere(uri: &str) -> bool {
    uri.starts_with("ipp://")
        || uri.starts_with("ipps://")
        || uri.starts_with("dnssd://")
        || uri.starts_with("ippusb://")
}
```
(`DiscoveredDevice::supports_everywhere(&self)` delegates to `uri_supports_everywhere(&self.uri)`.)

In `crates/tema-shell/src/ui/settings/mod.rs`:
- Add `PpdSearch` variant to `AddPrinterField` (`Uri`, `Name`, `Location`, `PpdSearch`).
- Extend `SettingsModal::AddPrinter` with:
  - `ppd_search: TextInput` (max 128)
  - `selected_ppd: Option<String>`
- Add `pub fn select_add_printer_ppd(&mut self, ppd: Option<String>)` on `SettingsView`.
- Update `take_add_printer_submission(&mut self)` return type to:
  ```rust
  pub fn take_add_printer_submission(
      &mut self,
  ) -> Result<(String, String, String, String, String), String>
  ```
  returning `Ok((name, uri, ppd, info, location))`.

In `crates/tema-shell/src/ui/settings/printers.rs`:
- Update `build_add_printer_modal` to accept `ppd_search: &TextInput` and `selected_ppd: Option<&str>` (17 args total, alongside `uri`, `name`, `location`, `focused`, `error`, `state`, `hovered`, `w`, `h`, `s`, `border_w`, `spinner_frame`, `modal_hits`, `body_hits`).

### Steps

1. In `crates/tema-shell/src/printers/mod.rs`:
   - Add `pub fn uri_supports_everywhere(uri: &str) -> bool` and have `DiscoveredDevice::supports_everywhere` call it.
2. In `crates/tema-shell/src/ui/settings/printers.rs`:
   - In `build_discovered_device_row`: make **all** discovered devices (both IPP and non-IPP `usb://`, `socket://`, `lpd://`) clickable rows emitting `SelectDiscoveredPrinter { uri, info, location }`, using `if device.info.trim().is_empty() { device.make_and_model.clone() } else { device.info.clone() }` for `info` (fixing empty-info fallback to `"printer"`). Show a subtle badge (`"IPP Everywhere"` vs `"Requires driver"`).
   - In `build_add_printer_modal`: update IPP-only copy (`"Select a discovered printer or enter a printer URI."`, `"{err} — you can still enter a printer URI manually below."`, `"Manual Setup"`), and add the **Driver / PPD** section in the scrollable body below the manual inputs, reusing `build_ppd_picker_section(..., FocusAddPrinterField(AddPrinterField::PpdSearch), selected_ppd, SettingsAction::SelectAddPrinterPpd, "Clear selection", uri_supports_everywhere(uri.text().trim()), ...)`. Show a clear hint: when `uri_supports_everywhere(uri.text().trim()) && selected_ppd.is_none()`, display `"Using IPP Everywhere (automatic) — or choose a specific driver below"`; when the URI is non-IPP (`!uri.text().trim().is_empty() && !uri_supports_everywhere(uri.text().trim())`) and `selected_ppd.is_none()`, display a `WARNING_AMBER` hint `"Non-IPP URI requires selecting a driver/PPD below"`.
   - Update `build_printer_card` Pause/Resume button condition to `printer.state == PrinterState::Stopped || !printer.is_accepting_jobs` (matching the `"Paused"` status pill consistently; Phase 4 ensures resuming also calls `SetAcceptJobs(true)`).
   - Update existing test `add_printer_modal_renders_ipp_clickable_and_non_ipp_muted` in `ui/settings/printers.rs` for the new 17-arg `build_add_printer_modal` signature, updated copy, and asserting that both IPP and non-IPP discovered devices are clickable.
3. In `crates/tema-shell/src/ui/settings/mod.rs`:
   - Update `AddPrinterField` (`PpdSearch`), `SettingsModal::AddPrinter` (`ppd_search`, `selected_ppd`), `open_add_printer_modal`, `select_add_printer_ppd`, `select_discovered_printer` (update pattern match and reset `*selected_ppd = None` when switching devices), and `handle_key` (`Tab`/`Shift+Tab` cycles all 4 fields).
   - Update `take_add_printer_submission`:
     - Validates `uri` contains `"://"` (error: `"Enter a valid printer URI (e.g. ipp://, socket://, lpd://, usb://)"`, keeping `"ipp://"` in the message).
     - Validates `name` (non-empty, no whitespace, `/`, `#`, `?`).
     - Resolves `ppd`: if `let Some(ppd) = selected_ppd.as_ref()` → `ppd.clone()`; else if `crate::printers::uri_supports_everywhere(&uri)` → `"everywhere".to_string()`; else sets `error = Some("Select a driver/PPD below for non-IPP printers".into())`, `self.layout_valid = false`, and returns `Err(...)`.
     - Closes modal and returns `Ok((name, uri, ppd, info, location))`.
   - Update existing M2 tests in `ui/settings/mod.rs` (`add_printer_modal_cycles_focus_with_tab_and_shift_tab`, `add_printer_modal_select_discovered_autofills_and_validates`, and `add_printer_modal_body_scrolls_at_min_height` — asserting against the bottom-most `AddPrinterField::PpdSearch` field after scrolling to `modal_max_scroll`).
4. In `crates/tema-shell/src/bin/tema-settings.rs`:
   - Update the `SubmitAddPrinter` arm to unpack `Ok((name, uri, ppd, info, location))` and pass `ppd` into `PrinterCommand::AddPrinter`.

### Tests (`crates/tema-shell/src/ui/settings/printers.rs` & `mod.rs`)

- `add_printer_modal_non_ipp_requires_ppd_and_accepts_selected_ppd`: tests `socket://192.168.1.50:9100` failing without PPD, then succeeding with `selected_ppd = Some("drv:///sample.drv/generic.ppd")` returning that PPD.
- `add_printer_modal_ipp_defaults_to_everywhere_or_uses_override`: tests `ipp://...` returning `"everywhere"` by default and custom PPD when overridden.

### Done when

```bash
cargo test -p tema-shell -- ui::settings
cargo clippy -p tema-shell --all-targets --no-deps 2>&1 | rg 'src/ui/settings/printers\.rs'
cargo fmt -- --check
```

**Commit:** `tema-shell: support non-IPP URIs and PPD selection in Add Printer modal`

---

## Phase 4 — Wire M3 Modals, Commands & Spinners in `tema-settings.rs`

**Goal:** Wire all M3 modal open/edit/submit actions, lazy PPD loading, keyboard Enter submission, and spinner ticks in `crates/tema-shell/src/bin/tema-settings.rs`.

**Edit:**
- `crates/tema-shell/src/bin/tema-settings.rs`

### Steps

1. In `crates/tema-shell/src/bin/tema-settings.rs`:
   - Update `printer_command_for_action`: add `SettingsAction::LoadPrinterPpds => Some(PrinterCommand::LoadPpds)`.
   - Update `handle_printer_action` (and `ShellEvent::PointerButton` match list) for all 10 M3 actions:
     - `OpenPrinterOptions(name)` → clear `window.dragging_slider = None`, call `window.view.open_printer_options_modal(name.clone())`, and send `dbus.send_printer(PrinterCommand::LoadPrinterOptions { name })`.
     - `SelectPrinterOption { key, value }` → `window.view.select_printer_option(key, value)`.
     - `SubmitPrinterOptions` → call `window.view.take_printer_options_submission(&dbus_snap.printers.loaded_options)`; on `Some((name, changes))` send `dbus.send_printer(PrinterCommand::SaveOptions { name, changes })`.
     - `OpenPrinterDetails(name)` → clear `window.dragging_slider = None`, find `printer` in `&dbus_snap.printers.printers`, call `window.view.open_printer_details_modal(printer)`, and if `dbus_snap.printers.ppds.entries.is_empty() && !dbus_snap.printers.ppds_loading && dbus_snap.printers.ppds_error.is_none()`, send `dbus.send_printer(PrinterCommand::LoadPpds)`.
     - `FocusPrinterDetailsField(field)` → `window.view.focus_printer_details_field(field)`.
     - `TogglePrinterDetailsShared` → `window.view.toggle_printer_details_shared()`.
     - `SelectPrinterDetailsPpd(ppd)` → `window.view.select_printer_details_ppd(ppd)`.
     - `SubmitPrinterDetails` → call `window.view.take_printer_details_submission()`; on `Ok((name, info, location, device_uri, shared, new_ppd))` send `dbus.send_printer(PrinterCommand::UpdateDetails { name, info, location, device_uri, shared, new_ppd })`.
     - `SelectAddPrinterPpd(ppd)` → `window.view.select_add_printer_ppd(ppd)`.
     - (`LoadPrinterPpds` is already dispatched via `printer_command_for_action` in the early-return block above — just include it in `ShellEvent::PointerButton`'s match list, no duplicate arm in `match action`.)
     - Inside the `if let Some(cmd) = printer_command_for_action(&action)` block right after `dbus.send_printer(cmd)` (same pattern as `ConfirmRemovePrinter`), also handle resuming non-accepting queues:
       ```rust
       if let SettingsAction::SetPrinterEnabled { name, enabled: true } = action {
           dbus.send_printer(PrinterCommand::SetAcceptJobs { name, accepting: true });
       }
       ```
       so `printer_command_for_action` and its existing test stay intact while both commands are sent on resume.
     - In `SelectDiscoveredPrinter { uri, .. }`: if `!tema_shell::printers::uri_supports_everywhere(&uri)` and `dbus_snap.printers.ppds.entries.is_empty() && !dbus_snap.printers.ppds_loading && dbus_snap.printers.ppds_error.is_none()`, automatically trigger `dbus.send_printer(PrinterCommand::LoadPpds)` so drivers are immediately ready!
   - Route `SettingsKeyOutcome::Action(SettingsAction::SubmitPrinterOptions | SettingsAction::SubmitPrinterDetails)` in `ShellEvent::Key` through `handle_printer_action`.
   - Extend `scanning_active` in `run_settings` so the spinner also animates while `dbus_snap.printers.ppds_loading || dbus_snap.printers.options_loading_for.is_some()`.

### Tests (`crates/tema-shell/src/bin/tema-settings.rs`)

- Update `printer_action_maps_to_expected_command` to also assert `SettingsAction::LoadPrinterPpds => Some(PrinterCommand::LoadPpds)` and `None` for modal-only M3 actions (`OpenPrinterOptions`, `OpenPrinterDetails`, `SelectPrinterOption`, `TogglePrinterDetailsShared`).

### Done when

```bash
cargo test -p tema-shell
cargo clippy -p tema-shell --all-targets --no-deps 2>&1 | rg 'src/ui/settings/printers\.rs|src/bin/tema-settings\.rs'
cargo fmt -- --check
```

**Commit:** `tema-shell: wire Printing Options, Printer Details, and PPD picker in tema-settings`
