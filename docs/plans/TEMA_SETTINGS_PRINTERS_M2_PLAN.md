# Tema Settings — Printers M2 Plan (Printers Page, Ink Levels, Active Jobs & Add Printer)

Add the **Printers** page to `tema-settings` under the **Hardware** sidebar section, with scrollable sidebar navigation, reusable scrollable modal body + multi-field focus in `SettingsModal`, full printer cards (status badge, Default pill, ink/toner supply bars, Set Default / Enable-Pause / Test Page / inline two-step Remove confirmation), active print jobs controls (Hold/Resume, Cancel, Restart for `processing-stopped` jobs), and the **Add Printer** modal (IPP Everywhere discovery via `DevicesGet` + manual `ipp://`/`ipps://` URI entry).

## Prerequisites

- M1 complete and reviewed (commits `9154a0b`, `3f66498`, `a202e60` on branch `printers` in `.claude/worktrees/printers`).
- Design doc: `docs/designs/TEMA_SETTINGS_PRINTERS_DESIGN.md`.

## Read first

- `docs/designs/TEMA_SETTINGS_PRINTERS_DESIGN.md` — Contract 4, Decisions D4, D6, D7, Milestone M2.
- `crates/tema-shell/src/printers/mod.rs` — `PrintersState`, `PrinterInfo`, `MarkerSupply`, `PrintJob`, `JobState`, `DiscoveredDevice`, `PrinterCommand`.
- `crates/tema-shell/src/ui/settings/chrome.rs` — `build_chrome_tree`, `nav_section_label`, `nav_pill`.
- `crates/tema-shell/src/ui/settings/mod.rs` — `SettingsPage`, `SettingsModal`, `SettingsAction`, `SettingsView`, `wifi_list_layout` / `HIT_WIFI_LIST_SLOT` scroll pattern, `handle_key`, `scroll_by`, `scroll_axis_smooth`, `hit_test`, `hover_target_at`, `paint_laid_out`.
- `crates/tema-shell/src/ui/settings/pages.rs` — `build_page_content_with_options`.
- `crates/tema-shell/src/ui/settings/widgets.rs` — reusable card/row/pill/toggle/modal helpers (`build_wifi_password_modal`, `card_row`, `grouped_card`, `pill_button`, `section_group`, `setting_header`).
- `crates/tema-shell/src/bin/tema-settings.rs` — exhaustive `SettingsAction` match sites (`apply_shell_action` around line 427 and `apply_compositor_action` around line 865; lines 1127 and 1851 have wildcard arms) and main event loop (`spinner_frame`, `dbus.send_*`).

## What it is, and what it is not

- **What works when M2 is done:**
  - Scrollable sidebar in `tema-settings` with **Printers** under **Hardware** (fits cleanly at 640px and 480px heights).
  - Reusable scrollable modal body slot (`HIT_MODAL_BODY_SLOT`) + multi-field text focus in `SettingsModal`.
  - Printers page displaying CUPS status / error / notice banners, configured printer cards with status pills, Default badge, ink/toner supply level bars, Set Default, Enable/Pause, Print Test Page, and inline two-step Remove confirmation, plus active print jobs with Hold/Resume, Cancel, and Restart (`processing-stopped` only).
  - Add Printer modal with live discovery (`DevicesGet`, graceful non-blocking fallback if Polkit is dismissed), manual `ipp://`/`ipps://` URI entry, Queue Name + Location inputs, validation, and IPP Everywhere (`everywhere`) creation.
  - Full event-loop wiring in `tema-settings.rs` (auto-refresh on page open, 2s job polling while active jobs exist on the Printers page, spinner animation while busy/discovering).
- **What is out of scope (deferred to M3):**
  - Printing Options modal (`media`, `sides`, `print-color-mode`, `orientation-requested`, `print-quality`, `printer-resolution`).
  - Printer Details modal (editable info/location/URI, sharing toggle, searchable PPD/driver picker) and non-IPP (`socket://`/`lpd://`/legacy USB) PPD creation in Add Printer.

## Decisions this plan relies on

| ID | Summary |
|---|---|
| D4 | Printers placed under **Hardware**; sidebar navigation becomes vertically scrollable so all 16 items remain accessible at 640px and 480px heights. |
| D6 | M2 Add Printer supports IPP Everywhere (`ipp://`, `ipps://`, `dnssd://`, `ippusb://`); non-IPP URIs and PPD selection are added in M3. |
| D7 | Remove confirmation is an inline two-step confirm button on the printer card (`Remove` → `Confirm Remove` / `Cancel`), keeping 3 modals total. |

## Versions

No new dependencies.

## Phase Dependency Graph

```
Phase 1 (Scrollable sidebar + scrollable modal slot + SettingsPage::Printers nav)
   │
   ▼
Phase 2 (Printers page UI: cards, ink bars, inline remove confirm, active jobs)
   │
   ▼
Phase 3 (Add Printer modal: multi-field focus, discovery list, manual URI, validation)
   │
   ▼
Phase 4 (tema-settings.rs event loop, command dispatch & job polling)
```

| Phase | Files created / edited |
|---|---|
| Phase 1 | `crates/tema-shell/src/ui/settings/chrome.rs` (edit), `crates/tema-shell/src/ui/settings/mod.rs` (edit), `crates/tema-shell/src/ui/settings/pages.rs` (edit) |
| Phase 2 | `crates/tema-shell/src/ui/settings/printers.rs` (create), `crates/tema-shell/src/ui/settings/mod.rs` (edit), `crates/tema-shell/src/ui/settings/pages.rs` (edit), `crates/tema-shell/src/bin/tema-settings.rs` (edit: temporary exhaustive-match arms, replaced in Phase 4) |
| Phase 3 | `crates/tema-shell/src/ui/settings/printers.rs` (edit), `crates/tema-shell/src/ui/settings/mod.rs` (edit) |
| Phase 4 | `crates/tema-shell/src/bin/tema-settings.rs` (edit) |

---

## Phase 1 — Scrollable Sidebar, Scrollable Modal Slot & `SettingsPage::Printers` Nav

**Goal:** Add `SettingsPage::Printers` under **Hardware**, make the sidebar navigation vertically scrollable, and add a reusable scrollable modal body slot to `SettingsView` without breaking existing modals or tests.

**Edit:**
- `crates/tema-shell/src/ui/settings/chrome.rs`
- `crates/tema-shell/src/ui/settings/mod.rs`
- `crates/tema-shell/src/ui/settings/pages.rs`

### Contracts

In `crates/tema-shell/src/ui/settings/mod.rs`:
- Add `SettingsPage::Printers` variant with `title() => "Printers"`.
- Add reserved hit IDs matching the existing `< 100` slot range (`HIT_MODAL_BACKDROP = 90`, `HIT_MODAL_CARD = 91`, `HIT_WIFI_LIST_SLOT = 95`):
  - `const HIT_SIDEBAR_NAV_SLOT: HitId = HitId(96);`
  - `const HIT_MODAL_BODY_SLOT: HitId = HitId(97);`
  - `const FIRST_SIDEBAR_NAV_HIT_ID: u64 = 8000;`
  - `const FIRST_MODAL_BODY_HIT_ID: u64 = 9000;`
- Add scrollable sidebar state fields to `SettingsView`:
  - `sidebar_nav_rect: Option<RectF>`
  - `sidebar_nav_layout: LayoutOutput`
  - `sidebar_nav_hits: HashMap<HitId, SettingsAction>`
  - `sidebar_scroll: f32`
  - `sidebar_max_scroll: f32`
  - `laid_out_sidebar_scroll: f32`
- Add scrollable modal body state fields to `SettingsView`:
  - `modal_body_rect: Option<RectF>`
  - `modal_body_layout: LayoutOutput`
  - `modal_body_hits: HashMap<HitId, SettingsAction>`
  - `modal_scroll: f32`
  - `modal_max_scroll: f32`
  - `laid_out_modal_scroll: f32`
- Add `pub(super) fn build_sidebar_nav_tree(...) -> UiNode` in `chrome.rs` (containing the 4 section labels and 16 `nav_pill` items, with **Printers** (`"\u{f042a}"`) right after **Keyboard & Shortcuts** under **HARDWARE**).
- In `chrome.rs::build_chrome_tree`: replace inline `nav_body` with a `flex_grow: 1.0, flex_basis: 0.0` placeholder `UiNode` carrying `hit_id: Some(HIT_SIDEBAR_NAV_SLOT)`.

### Steps

1. Define `HIT_SIDEBAR_NAV_SLOT = HitId(96)`, `HIT_MODAL_BODY_SLOT = HitId(97)`, `FIRST_SIDEBAR_NAV_HIT_ID = 8000`, and `FIRST_MODAL_BODY_HIT_ID = 9000` in `crates/tema-shell/src/ui/settings/mod.rs`.
2. In `chrome.rs`:
   - Extract the sidebar nav items into `pub(super) fn build_sidebar_nav_tree(...) -> UiNode` (using `FIRST_SIDEBAR_NAV_HIT_ID`, width = `sidebar_w - border_w`, `height: auto`, same padding and `2.0 * s` vertical gap), adding `nav_pill("\u{f042a}", "Printers", SettingsPage::Printers, ...)` under `HARDWARE` after `Keyboard & Shortcuts`.
   - Keep `brand_header` fixed at the top of `sidebar_inner` and place a `HIT_SIDEBAR_NAV_SLOT` placeholder (`flex_grow: 1.0`, `flex_basis: Dimension::length(0.0)`, `min_size.height: LengthPercentageAuto::length(0.0)`) below it.
3. In `ui/settings/mod.rs`:
   - Add `SettingsPage::Printers` (and `"Printers"` in `title()`).
   - In `SettingsView::layout`:
     - Extract and remove `HIT_SIDEBAR_NAV_SLOT` from `chrome_layout.hit_rects` into `self.sidebar_nav_rect`, lay out `build_sidebar_nav_tree` unbounded (`CONTENT_UNBOUNDED_HEIGHT_LOGICAL * s`), compute `natural_h = measure_layout_bottom(&sidebar_nav_layout) + 8.0 * s` (preserving bottom padding), `self.sidebar_max_scroll = (natural_h - slot.height).max(0.0)`, clamp `self.sidebar_scroll`, offset `sidebar_nav_layout` by `(slot.x, slot.y - self.sidebar_scroll)`, and record `laid_out_sidebar_scroll`.
     - Reset `self.modal_body_rect = None`, `self.modal_body_layout = LayoutOutput::default()`, `self.modal_body_hits.clear()`, `self.modal_max_scroll = 0.0` at the top of `layout()`. Wire the full `HIT_MODAL_BODY_SLOT` extraction (removing `HIT_MODAL_BODY_SLOT` from `modal_layout.hit_rects`), `natural_h = measure_layout_bottom(&modal_body_layout) + 8.0 * s`, clamping, `sync_cached_scroll_offsets`, clipped painting + scrollbar thumb (proportional to `clip.height / (clip.height + self.modal_max_scroll)`), `hit_test`, `hover_target_at`, and `scroll_by` / `scroll_axis_smooth` right now so Phase 3 just supplies the body `UiNode`.
   - In `sync_cached_scroll_offsets`: apply deltas for `sidebar_scroll` (to `sidebar_nav_layout`) and `modal_scroll` (to `modal_body_layout`).
   - In `paint_laid_out`:
     - Paint `sidebar_nav_layout` clipped to `sidebar_nav_rect` (before `content_layout`).
     - When `self.modal.is_some()`: paint `modal_layout`, then if `let Some(clip) = self.modal_body_rect`, clip to `clip`, paint `modal_body_layout`, draw a subtle scrollbar thumb if `modal_max_scroll > 0.0` (sized using `clip.height + self.modal_max_scroll`), and clear clip.
   - In `hit_test` and `hover_target_at`:
     - When `self.modal.is_some()`: if `modal_body_rect` contains `(phys_x, phys_y)`, check `modal_body_layout.hit_test` / `modal_body_hits` first before falling through to `modal_layout` / `modal_hits`.
     - When `self.modal.is_none()`: if `sidebar_nav_rect` contains `(phys_x, phys_y)`, check `sidebar_nav_layout.hit_test` / `sidebar_nav_hits` before falling through to `chrome_layout`.
   - In `scroll_by` and `scroll_axis_smooth`:
     - When `self.modal.is_some()`: if `self.modal_max_scroll > 0.0`, scroll `self.modal_scroll` clamped to `0.0..=self.modal_max_scroll`, call `if self.layout_valid { self.sync_cached_scroll_offsets(); }`, and return `true` if changed (`false` otherwise) — ALWAYS returning before content/sidebar scroll logic (preserving existing tests for non-scrollable modals like `WifiPassword`).
     - When `self.modal.is_none()` in `scroll_axis_smooth`: if `self.sidebar_nav_rect.is_some_and(|r| rect_contains(r, pointer_x, pointer_y))`, scroll `self.sidebar_scroll` clamped to `0.0..=self.sidebar_max_scroll`, call `if self.layout_valid { self.sync_cached_scroll_offsets(); }`, and **always return** (`true` if changed, `false` at boundaries — never fall through to the right-hand content pane).
   - Reset `self.modal_scroll = 0.0` at every site that opens or closes `self.modal` (including `close_modal`, `open_*`, `handle_key` Escape/Enter closes, and `sync_bluetooth_pairing_modal`).
   - Update test helper `hit_center` (`mod.rs:1576-1591`) to also chain `view.sidebar_nav_hits`/`view.sidebar_nav_layout.hit_rects` and `view.modal_body_hits`/`view.modal_body_layout.hit_rects`, and update `sidebar_groups_include_wifi_hardware_and_tema` (`mod.rs:2213-2321`) to inspect `chrome::build_sidebar_nav_tree(...)`, include `SettingsPage::Printers`, and scroll the sidebar when testing items below `640.0`.
4. In `ui/settings/pages.rs`: add a temporary `SettingsPage::Printers => vec![setting_header(theme, "Printers", Some("Manage local and network printers."), s)]` arm so all exhaustive matches compile cleanly.

### Tests (`crates/tema-shell/src/ui/settings/mod.rs`)

- `sidebar_scrolls_to_reach_all_pages_at_min_height`: lays out `SettingsView` at `720x480` (`MIN_WINDOW_HEIGHT`), verifies `sidebar_max_scroll > 0.0`, scrolls sidebar, and confirms `SettingsPage::Printers` and the bottom `Tiling & Gaps` item are hit-testable.
- `select_printers_page_sets_active_page_and_title`: clicks `Printers` in sidebar and verifies `active_page() == SettingsPage::Printers`.
- Existing modal scroll test (`WifiPassword` returns `false` on `scroll_by`) continues to pass unchanged.

### Done when

```bash
cargo test -p tema-shell -- ui::settings
cargo clippy -p tema-shell --all-targets --no-deps 2>&1 | rg 'src/ui/settings/'
cargo fmt -- --check
```

**Commit:** `tema-shell: add scrollable sidebar, scrollable modal slot, and Printers nav entry`

---

## Phase 2 — Printers Page UI (Cards, Ink Levels, Inline Remove Confirm, Active Jobs)

**Goal:** Implement the complete Printers settings page (`crates/tema-shell/src/ui/settings/printers.rs`) displaying printer cards with status/default/ink bars/actions, inline two-step remove confirmation, active print jobs, and CUPS status banners.

**Edit:**
- `crates/tema-shell/src/ui/settings/printers.rs` (create)
- `crates/tema-shell/src/ui/settings/mod.rs` (edit: declare `mod printers;`, add M2 `SettingsAction` variants, add `confirming_remove_printer: Option<String>` state & helpers on `SettingsView`)
- `crates/tema-shell/src/ui/settings/pages.rs` (edit: wire `SettingsPage::Printers` to `super::printers::build_printers_page`)
- `crates/tema-shell/src/bin/tema-settings.rs` (edit: add new M2 `SettingsAction` variants to the exhaustive match arms as temporary no-ops so all targets compile cleanly before Phase 4 wires them)

### Contracts

New `SettingsAction` variants in `crates/tema-shell/src/ui/settings/mod.rs`:
```rust
    RefreshPrinters,
    OpenAddPrinterModal,
    DiscoverPrinters,
    SelectDiscoveredPrinter { uri: String, info: String, location: String },
    FocusAddPrinterField(AddPrinterField),
    SubmitAddPrinter,
    SetDefaultPrinter(String),
    SetPrinterEnabled { name: String, enabled: bool },
    PrintTestPage(String),
    RequestRemovePrinter(String),
    CancelRemovePrinter,
    ConfirmRemovePrinter(String),
    CancelPrintJob(i32),
    HoldPrintJob(i32),
    ResumePrintJob(i32),
    RestartPrintJob(i32),
    DismissPrinterFeedback,
```

New `AddPrinterField` enum in `crates/tema-shell/src/ui/settings/mod.rs` (used in Phase 3, defined here so `SettingsAction` compiles in Phase 2):
```rust
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum AddPrinterField {
    #[default]
    Uri,
    Name,
    Location,
}
```

In `crates/tema-shell/src/ui/settings/printers.rs`:
```rust
#[allow(clippy::too_many_arguments)]
pub(super) fn build_printers_page(
    theme: &ThemeConfig,
    state: &PrintersState,
    confirming_remove: Option<&str>,
    hovered: Option<&HoverTarget>,
    s: f32,
    border_w: f32,
    spinner_frame: u8,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> Vec<UiNode>;

const WARNING_AMBER: Rgba = Rgba::rgb(0xE8, 0xB8, 0x4B);
pub(super) fn parse_hex_rgb(hex: &str) -> Option<Rgba>;
```

### Steps

1. Add `AddPrinterField`, the M2 `SettingsAction` variants, `confirming_remove_printer: Option<String>` field on `SettingsView` (with `set_confirming_remove_printer(&mut self, name: Option<String>)` and cleared on `set_active_page`), and `mod printers;` in `ui/settings/mod.rs`.
2. Create `crates/tema-shell/src/ui/settings/printers.rs` implementing `build_printers_page`:
   - **Header row:** `setting_header(theme, "Printers", Some("Manage local and network printers via CUPS."), s)` with right-aligned `Refresh` (shows spinner char when `state.busy || state.discovering`) and `Add Printer` pill buttons (`RefreshPrinters`, `OpenAddPrinterModal`).
   - **Feedback banners (when present):**
     - `state.last_error`: tinted error card with message and `Dismiss` pill (`DismissPrinterFeedback`).
     - `state.last_notice`: tinted accent notice card with message and `Dismiss` pill (`DismissPrinterFeedback`).
     - `state.service_status == PrintersServiceStatus::CupsUnavailable`: clear warning card (`WARNING_AMBER` border/accent) explaining CUPS (`/run/cups/cups.sock`) is not running, with hint `systemctl start cups` and escape-hatch note `http://localhost:631`.
     - `state.service_status == PrintersServiceStatus::Uninitialized`: subtle loading card (`"Connecting to CUPS..."`).
     - `state.cups_pk_helper_available == Some(false)`: subtle info card noting `cups-pk-helper` is not installed (read-only view; configure via `http://localhost:631`).
   - **Configured Printers section:**
     - If `state.printers.is_empty()` and `matches!(state.service_status, PrintersServiceStatus::Available | PrintersServiceStatus::Error)`: friendly empty-state card ("No printers configured — click Add Printer to discover IPP/AirPrint printers or enter a URI.").
     - For each `printer` in `&state.printers`, render a `grouped_card`:
       - **Top row:** printer name (bold), `Default` badge pill when `printer.is_default`, status pill (`Ready` `theme.success` when `Idle && is_accepting_jobs`, `Printing` `theme.highlight` when `Processing`, `Paused` `WARNING_AMBER` when `Stopped || !is_accepting_jobs`, `Unknown` `theme.muted` when `PrinterState::Unknown(_)`), subtitle with `make_and_model` and `location` (and `state_message` if non-empty).
       - **Ink / Toner Supply Levels row (when `!printer.markers.is_empty()`):** filter markers with `0 <= m.level <= 100`; for each marker render label (`"{name} {level}%"`) and a rounded progress bar track + filled bar using `parse_hex_rgb(&m.color).unwrap_or(theme.highlight)`.
       - **Actions row (flex-wrap):**
         - If `!printer.is_default`: `Set Default` pill (`SetDefaultPrinter(name)`).
         - Pause / Resume toggle pill: if `printer.state == PrinterState::Stopped`, show `Resume` (`SetPrinterEnabled { name, enabled: true }`); else show `Pause` (`SetPrinterEnabled { name, enabled: false }`).
         - `Test Page` pill (`PrintTestPage(name)`).
         - Inline two-step Remove: if `confirming_remove == Some(printer.name.as_str())`, show a local `danger_pill_button` (`theme.danger` fill/border) `"Confirm Remove"` (`ConfirmRemovePrinter(name)`) + `"Cancel"` (`CancelRemovePrinter`); else show `"Remove"` (`RequestRemovePrinter(name)`).
   - **Active Print Jobs section (shown when `!state.jobs.is_empty()`):**
     - `section_group("Active Print Jobs", ...)` with one row per `job`:
       - Left: job title (fallback `"Job #{id}"` if empty), subtitle `"{printer_name} · {user} · {state_label}"`.
       - Right controls:
         - If `job.state == JobState::PendingHeld`: `Resume` pill (`ResumePrintJob(job.id)`).
         - Else if `matches!(job.state, JobState::Pending | JobState::Processing)`: `Hold` pill (`HoldPrintJob(job.id)`).
         - If `job.state == JobState::ProcessingStopped`: `Restart` pill (`RestartPrintJob(job.id)`).
         - `Cancel` pill (`CancelPrintJob(job.id)`).
3. Update `build_page_content_with_options` in `ui/settings/pages.rs` to accept `confirming_remove_printer: Option<&str>` (passing `None` in the `#[cfg(test)] build_page_content` wrapper and `self.confirming_remove_printer.as_deref()` from `SettingsView::layout`) and wire `SettingsPage::Printers` to `super::printers::build_printers_page(...)`.
4. Add the new M2 `SettingsAction` variants to the two exhaustive `match` sites (`apply_shell_action` and `apply_compositor_action`) in `crates/tema-shell/src/bin/tema-settings.rs` as temporary no-ops (Phase 4 wires full dispatch).

### Tests (`crates/tema-shell/src/ui/settings/printers.rs`)

- `printers_page_renders_cards_markers_and_inline_remove_confirm`: verifies default badge, ink bar rendering, `RequestRemovePrinter` switching to `ConfirmRemovePrinter` + `CancelRemovePrinter`.
- `printers_page_jobs_show_restart_only_for_processing_stopped`: verifies `Pending` shows `Hold`+`Cancel` (no `Restart`), `PendingHeld` shows `Resume`+`Cancel`, and `ProcessingStopped` shows `Restart`+`Cancel`.
- `printers_page_renders_cups_unavailable_and_empty_states`: verifies both banners emit cleanly without panicking.
- `parse_hex_rgb_parses_valid_and_rejects_invalid`: tests `"#00FFFF"`, `"#000000"`, `"none"`, `""`.

### Done when

```bash
cargo test -p tema-shell -- printers
cargo clippy -p tema-shell --all-targets --no-deps 2>&1 | rg 'src/ui/settings/'
cargo fmt -- --check
```

**Commit:** `tema-shell: add Printers settings page with ink bars and active jobs`

---

## Phase 3 — Add Printer Modal (IPP Everywhere Discovery & Manual URI)

**Goal:** Add `SettingsModal::AddPrinter` with multi-field text focus (`Tab`/`Shift+Tab` + click-to-focus), live discovered-device selection, manual `ipp://`/`ipps://` URI entry, validation, and scrollable modal body rendering.

**Edit:**
- `crates/tema-shell/src/ui/settings/printers.rs`
- `crates/tema-shell/src/ui/settings/mod.rs`

### Contracts

In `crates/tema-shell/src/ui/settings/mod.rs`:
- Add variant to `SettingsModal`:
  ```rust
    AddPrinter {
        uri: TextInput,
        name: TextInput,
        location: TextInput,
        selected_info: String,
        name_auto_filled: bool,
        focused: AddPrinterField,
        error: Option<String>,
    },
  ```
- Add helper methods on `SettingsView`:
  - `pub fn open_add_printer_modal(&mut self)` — opens `SettingsModal::AddPrinter` (`uri: TextInput::new(256)`, `name: TextInput::new(64)`, `location: TextInput::new(128)`, `selected_info: String::new()`, `name_auto_filled: true`, `focused: AddPrinterField::Uri`, `error: None`), resets `modal_scroll = 0.0`, `hovered = None`, `layout_valid = false`.
  - `pub fn focus_add_printer_field(&mut self, field: AddPrinterField)`
  - `pub fn select_discovered_printer(&mut self, uri: &str, info: &str, location: &str)` — sets `uri` text, sets `selected_info = info.to_string()`, sets `name` to `sanitize_queue_name(info)` (if `name.text().is_empty() || *name_auto_filled`) keeping `*name_auto_filled = true`, sets `location` text, clears `error`, focuses `AddPrinterField::Name`.
  - Extend existing `SettingsView::set_modal_error(&mut self, msg: String)` to also match `SettingsModal::AddPrinter { error: slot, .. }`.
  - `pub fn take_add_printer_submission(&mut self) -> Result<(String, String, String, String), String>` — validates `uri` (must start with `ipp://`, `ipps://`, `dnssd://`, or `ippusb://`; otherwise sets `error` and returns `Err("M2 supports IPP Everywhere URIs (ipp://, ipps://, dnssd://, ippusb://)".into())`) and `name` (non-empty, no whitespace, `/`, `#`, or `?`), computes `info = if selected_info.trim().is_empty() { name.clone() } else { selected_info.clone() }`, closes the modal (`self.modal = None; self.modal_scroll = 0.0; self.hovered = None; self.layout_valid = false;`), and returns `Ok((name, uri, info, location))`.
- Add pure helper `pub fn sanitize_queue_name(raw: &str) -> String` in `ui/settings/printers.rs` (replaces whitespace and `/#?` with `_`, trims leading/trailing `_`, truncates to 64 chars, falls back to `"printer"` if empty).

### Steps

1. In `ui/settings/printers.rs`:
   - Implement `sanitize_queue_name(raw: &str) -> String`.
   - Implement `build_add_printer_modal(...) -> (UiNode, UiNode)` returning `(modal_shell, modal_body)`:
     - `modal_shell`: dimmed backdrop (`hit_id: Some(HIT_MODAL_BACKDROP)` → `CancelModal`), centered card (`hit_id: Some(HIT_MODAL_CARD)` so clicking empty space inside the card never dismisses the modal; width `Dimension::length((500.0 * s).min(w - 32.0 * s))`, **fixed height** `Dimension::length((520.0 * s).min(h - 32.0 * s))` so Taffy allocates the remaining height to the flex body slot instead of collapsing to `0px`) containing:
       - Fixed header: `"Add Printer"` title + `Scan Again` pill button (`DiscoverPrinters`, showing spinner when `state.discovering`).
       - Scrollable body placeholder (`hit_id: Some(HIT_MODAL_BODY_SLOT)`, `flex_grow: 1.0`, `flex_basis: Dimension::length(0.0)`, `min_size.height: LengthPercentageAuto::length(0.0)`).
       - Fixed footer: error banner (if `error.is_some()`), `Cancel` (`CancelModal`) and `Add Printer` (`SubmitAddPrinter`) pill buttons.
     - `modal_body` (using `FIRST_MODAL_BODY_HIT_ID`, laid out unbounded inside `HIT_MODAL_BODY_SLOT` and scrolled via `modal_scroll`):
       - **Discovered Printers** subsection:
         - If `state.discovering`: `"Scanning for local and network printers..."`.
         - If `let Some(err) = &state.discovery_error`: non-blocking `WARNING_AMBER` notice (`"{err} — you can still enter an IPP URI manually below."`).
         - If `!state.discovered.is_empty()`: list of discovered devices; IPP Everywhere devices (`d.supports_everywhere()`) are clickable rows emitting `SelectDiscoveredPrinter { uri, info, location }` (highlighted when matching current `uri` text); non-IPP devices render muted with subtitle `"Requires PPD driver (coming in M3)"` (not clickable in M2).
         - If `!state.discovering && state.discovered.is_empty() && state.discovery_error.is_none()`: `"No printers discovered yet — click Scan Again or enter a URI below."`.
       - **Manual Setup (IPP Everywhere)** subsection:
         - Three clickable labeled input boxes emitting `FocusAddPrinterField(AddPrinterField::Uri | Name | Location)`, highlighting the active border for `focused`. Focused field renders `{before}|{after}` in `theme.text`; unfocused empty field renders placeholder in `theme.muted`; unfocused non-empty renders `input.text()` in `theme.text`:
           - **Printer URI** (placeholder `"ipp://192.168.1.50/ipp/print"`)
           - **Queue Name** (placeholder `"Office_Printer"`)
           - **Location (optional)** (placeholder `"Desk / Home Office"`)
2. In `ui/settings/mod.rs`:
   - Wire `SettingsModal::AddPrinter` in `layout()` (populating `modal_layout` + extracting & removing `HIT_MODAL_BODY_SLOT` into `modal_body_rect` / `modal_body_layout` / `modal_max_scroll`), `handle_key()` (`Escape` → close + reset `modal_scroll = 0.0`, `Enter` → `SettingsAction::SubmitAddPrinter`, `Tab` → cycle `Uri -> Name -> Location -> Uri`, `Shift+Tab` (`KEY_ISO_Left_Tab` or `KEY_Tab && modifiers.shift`) → reverse cycle, otherwise forward key to the focused `TextInput`, clearing `error` on `TextInputEvent::Changed` and setting `*name_auto_filled = false` whenever `focused == AddPrinterField::Name` changes).

### Tests (`crates/tema-shell/src/ui/settings/mod.rs` & `printers.rs`)

- `sanitize_queue_name_cleans_invalid_cups_chars`: tests spaces, `/`, `#`, `?`, empty string.
- `add_printer_modal_cycles_focus_with_tab_and_shift_tab`: verifies `Uri -> Name -> Location -> Uri` and reverse, and typing routes to the focused input only.
- `add_printer_modal_select_discovered_autofills_and_validates`: verifies `select_discovered_printer`, invalid URI/name error messages, and valid submission returning `Ok((name, uri, ...))` and closing modal.
- `add_printer_modal_body_scrolls_at_min_height`: populates 12 discovered devices at `720x480`, verifies `modal_max_scroll > 0.0` and `scroll_by(32.0)` returns `true` and advances `modal_scroll`.

### Done when

```bash
cargo test -p tema-shell -- ui::settings
cargo clippy -p tema-shell --all-targets --no-deps 2>&1 | rg 'src/ui/settings/'
cargo fmt -- --check
```

**Commit:** `tema-shell: add Add Printer modal with IPP Everywhere discovery and multi-field focus`

---

## Phase 4 — `tema-settings.rs` Event Loop, Command Dispatch & Job Polling

**Goal:** Wire all M2 printer actions, initial page refresh, Add Printer discovery trigger, spinner animation, and lightweight active-job polling in `crates/tema-shell/src/bin/tema-settings.rs`.

**Edit:**
- `crates/tema-shell/src/bin/tema-settings.rs`

### Steps

1. In `crates/tema-shell/src/bin/tema-settings.rs`:
   - When `SettingsAction::SelectPage(SettingsPage::Printers)` is handled: send `dbus.send_printer(PrinterCommand::Refresh)` and reset `last_printer_jobs_poll = Instant::now()`.
   - Wire all M2 `SettingsAction` variants in the action handler:
     - `RefreshPrinters` → `dbus.send_printer(PrinterCommand::Refresh)`
     - `OpenAddPrinterModal` → clear `window.dragging_slider = None`, call `window.view.open_add_printer_modal()`; if `dbus_snap.printers.discovered.is_empty() && !dbus_snap.printers.discovering` and `dbus_snap.printers.discovery_error.is_none()`, send `dbus.send_printer(PrinterCommand::DiscoverDevices)` (one-shot auto-scan; does NOT re-prompt in a loop if user previously cancelled Polkit).
     - `DiscoverPrinters` → `dbus.send_printer(PrinterCommand::DiscoverDevices)`
     - `SelectDiscoveredPrinter { uri, info, location }` → `window.view.select_discovered_printer(&uri, &info, &location)`
     - `FocusAddPrinterField(field)` → `window.view.focus_add_printer_field(field)`
     - `SubmitAddPrinter` → call `window.view.take_add_printer_submission()`; on `Ok((name, uri, info, location))` send `dbus.send_printer(PrinterCommand::AddPrinter { name, uri, ppd: "everywhere".to_string(), info, location })`.
     - `SetDefaultPrinter(name)` → `dbus.send_printer(PrinterCommand::SetDefault { name })`
     - `SetPrinterEnabled { name, enabled }` → `dbus.send_printer(PrinterCommand::SetEnabled { name, enabled })`
     - `PrintTestPage(name)` → `dbus.send_printer(PrinterCommand::PrintTestPage { name })`
     - `RequestRemovePrinter(name)` → `window.view.set_confirming_remove_printer(Some(name))`
     - `CancelRemovePrinter` → `window.view.set_confirming_remove_printer(None)`
     - `ConfirmRemovePrinter(name)` → `window.view.set_confirming_remove_printer(None); dbus.send_printer(PrinterCommand::DeletePrinter { name })`
     - `CancelPrintJob(job_id)` → `dbus.send_printer(PrinterCommand::CancelJob { job_id })`
     - `HoldPrintJob(job_id)` → `dbus.send_printer(PrinterCommand::HoldJob { job_id })`
     - `ResumePrintJob(job_id)` → `dbus.send_printer(PrinterCommand::ResumeJob { job_id })`
     - `RestartPrintJob(job_id)` → `dbus.send_printer(PrinterCommand::RestartJob { job_id })`
     - `DismissPrinterFeedback` → `dbus.send_printer(PrinterCommand::ClearFeedback)`
   - Include `window.view.active_page() == SettingsPage::Printers && (dbus_snap.printers.busy || dbus_snap.printers.discovering)` in the existing spinner-tick condition so the Refresh / Scan Again buttons animate smoothly.
   - Add a lightweight 2-second job refresh timer (`last_printer_jobs_poll: Instant`) in the main loop (the existing loop already caps `poll()` timeout at `<= 100ms`): when `window.view.active_page() == SettingsPage::Printers && !dbus_snap.printers.jobs.is_empty()` and `now.duration_since(last_printer_jobs_poll) >= Duration::from_secs(2)`, send `dbus.send_printer(PrinterCommand::RefreshJobs)` and update `last_printer_jobs_poll = now`.
   - Ensure `SettingsKeyOutcome::Action(action)` routes `SettingsAction::SubmitAddPrinter` through the same handler (so pressing `Enter` in the Add Printer modal submits cleanly!).

### Tests (`crates/tema-shell/src/bin/tema-settings.rs`)

- `printer_action_maps_to_expected_command`: unit-test a pure `printer_command_for_action(&SettingsAction) -> Option<PrinterCommand>` helper covering `RefreshPrinters`, `DiscoverPrinters`, `SetDefaultPrinter`, `SetPrinterEnabled`, `PrintTestPage`, `ConfirmRemovePrinter`, `CancelPrintJob`, `HoldPrintJob`, `ResumePrintJob`, `RestartPrintJob`, `DismissPrinterFeedback`.

### Done when

```bash
cargo test -p tema-shell
cargo clippy -p tema-shell --all-targets --no-deps 2>&1 | rg 'src/ui/settings/|src/bin/tema-settings\.rs'
cargo fmt -- --check
```

**Commit:** `tema-shell: wire Printers page actions and job polling in tema-settings`
