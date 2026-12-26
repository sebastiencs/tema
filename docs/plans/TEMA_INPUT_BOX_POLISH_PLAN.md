# Plan: Active Input Box Polish Across Modals, Settings, and System Monitor

## Summary

Bring the same active text-input polish recently added to Clipboard History & Emoji Picker (zero-jitter 1.5 px accent blinking caret bar even when empty, I-beam `SHAPE_TEXT` cursor on hover, recessed dark inset fill, crisp `theme.highlight` focus border, and eye-toggle hover highlight) to **Polkit**, **Pinentry**, and **LUKS** modals in `tema-shell`, plus modal text inputs in `tema-settings` and search boxes in `tema-monitor`.

## Prerequisites

- Base commit: `wip` (after committing the current live-test polish fixes on `wip`).
- `wp_cursor_shape_device_v1::SHAPE_TEXT` (`9`) already exists in `crates/tema-shell/src/wayland/proto.rs`.

## Read first

- `crates/tema-shell/src/ui/polkit_modal.rs` (`PolkitModalView`, `build_password_field`, `L484–583`)
- `crates/tema-shell/src/ui/pinentry_modal.rs` (`PinentryModalView`, `build_input_field`, `L681–783`)
- `crates/tema-shell/src/ui/luks_modal.rs` (`LuksModalView`, `build_password_field`, `L425–525`)
- `crates/tema-shell/src/bin/tema-shell.rs` (`PolkitModalSurface`, `PinentryModalSurface`, `LuksModalSurface`, `polkit_hit_is_interactive`, `luks_hit_is_interactive`, `POPUP_CARET_BLINK_INTERVAL`, poll timeout & tick around `L15956`, `L16609`, pointer handlers around `L20180`, `L21305`)
- `crates/tema-shell/src/ui/settings/widgets.rs` (modal `TextInput` fields)
- `crates/tema-shell/src/bin/tema-settings.rs` (`PointerEnter` / `PointerMotion` cursor shape handling)
- `crates/tema-shell/src/ui/monitor_app.rs` & `crates/tema-shell/src/bin/tema-monitor.rs` (search input & cursor shape)

## What it is, and what it is not

- **In scope:**
  - Zero-jitter 1.5 px vertical `RoundedRect` caret bar (blinking at 530 ms, visible even when empty, hidden while submitting or unfocused) in `PolkitModalView`, `PinentryModalView`, and `LuksModalView`.
  - `is_over_input(phys_x, phys_y) -> bool` (excluding the eye reveal toggle button) and eye-toggle hover color (`theme.text` when hovered) in all 3 modal views.
  - `SHAPE_TEXT` I-beam cursor over password inputs, `SHAPE_POINTER` over eye toggle and active buttons, and 530 ms `caret_blink_next` timer (resetting to visible on key input) in `tema-shell.rs`.
  - Recessed inset fill + focused `theme.highlight` border + zero-jitter caret bar + `SHAPE_TEXT` cursor on text inputs in `tema-settings` modals and `tema-monitor` search bars.
- **Out of scope:**
  - `tema-lock` / `tema-greeter` (separate binaries with their own dedicated full-screen password cards).
  - Mouse text selection / click-to-position cursor inside inputs.

## Decisions this plan relies on

| ID | Summary |
|---|---|
| Consistent active input language | Matches Clipboard History & Emoji Picker: `1.5 * s` vertical `RoundedRect` caret bar (`theme.highlight` when visible, transparent when hidden -> zero text jitter), `SHAPE_TEXT` on input hover, `SHAPE_POINTER` on buttons/eye toggle, `530 ms` blink interval reset on typing. |

## Versions

None.

## Dependency graph

```text
Phase 1 (polkit_modal + pinentry_modal + luks_modal) ──▶ Phase 2 (tema-shell.rs wiring)
Phase 3a (settings modal inputs + tema-settings cursor) — independent, parallel
Phase 3b (monitor search inputs + tema-monitor cursor)  — independent, parallel
```

---

## Phase 1: Active caret bar, input hit-rect, and eye hover in Polkit, Pinentry, and LUKS modals

**Goal:** Add `caret_visible`, `is_over_input`, eye-toggle hover highlight, `clear_hover`, and zero-jitter 1.5 px caret bar rendering to `PolkitModalView`, `PinentryModalView`, and `LuksModalView`.

**Edit:**
- `crates/tema-shell/src/ui/polkit_modal.rs`
- `crates/tema-shell/src/ui/pinentry_modal.rs`
- `crates/tema-shell/src/ui/luks_modal.rs`

### Contracts

On `PolkitModalView`, `PinentryModalView`, and `LuksModalView`:
```rust
pub fn set_caret_visible(&mut self, visible: bool) -> bool
pub fn caret_visible(&self) -> bool
pub fn is_over_input(&self, phys_x: f32, phys_y: f32) -> bool
pub fn set_hover(&mut self, phys_x: f32, phys_y: f32) -> bool
pub fn clear_hover(&mut self) -> bool
```

Reserved sentinel `HitId`s (extracted into `input_rect: Option<RectF>` **after** `self.motion.apply_to_layout(&mut self.last_layout, w, h, s)` so the rect reflects open/shake transforms, and removed from `hit_rects` so `hit_test()` is unaffected; for `PinentryModalView`, `HIT_FOCUS_PRIMARY` and `HIT_FOCUS_REPEAT` already exist on the two input pills so `is_over_input` checks whether `hit_test` returns `FocusPrimary | FocusRepeat`):
- `polkit_modal.rs`: `const HIT_INPUT_BOX: HitId = HitId(u64::MAX - 10);`
- `luks_modal.rs`: `const HIT_INPUT_BOX: HitId = HitId(u64::MAX - 11);`

### Steps
1. In `crates/tema-shell/src/ui/polkit_modal.rs`:
   - Import `RectF` from `crate::render` and add `fn rect_contains(rect: RectF, x: f32, y: f32) -> bool`.
   - Add `caret_visible: bool` (default `true`), `input_rect: Option<RectF>`, and `eye_hovered: bool` to `PolkitModalView`.
   - Attach `hit_id: Some(HIT_INPUT_BOX)` to the password field container in `build_password_field`; **after** `self.motion.apply_to_layout(&mut self.last_layout, w, h, s)`, extract and remove `HIT_INPUT_BOX` into `self.input_rect`.
   - Inside `build_password_field`, wrap the text content in a `FlexDirection::Row` (`AlignItems::CENTER`, `flex_grow: 1.0`, `flex_shrink: 1.0`) containing:
     - When `password.is_submitting()`: `"Authenticating..."` text only (no caret).
     - When `password.is_empty()`: vertical `1.5 * s × 15.0 * s` `RoundedRect` caret bar (`radius: 0.75 * s`, `flex_shrink: 0.0`, `theme.highlight` if `caret_visible` else transparent, `margin.right = 2.0 * s`), followed by placeholder text (`theme.muted`).
     - When `!password.is_empty()`: password dots / revealed tail text, followed immediately by the vertical caret bar (`1.5 * s × 15.0 * s`, `radius: 0.75 * s`, `flex_shrink: 0.0`, `margin.left = 1.0 * s`).
   - Color the eye icon `theme.text` when `eye_hovered` else `theme.muted`.
   - Implement `set_caret_visible`, `caret_visible`, `is_over_input(phys_x, phys_y)` (returns `false` when `self.motion.is_closing()`, otherwise `self.input_rect.is_some_and(|r| rect_contains(r, phys_x, phys_y)) && self.hit_test(phys_x, phys_y) != Some(PolkitModalAction::ToggleReveal)`), `set_hover(phys_x, phys_y) -> bool` (updates `eye_hovered`), and `clear_hover(&mut self) -> bool` (clears `eye_hovered`, returning `true` if previously `true`).
2. In `crates/tema-shell/src/ui/luks_modal.rs`:
   - Apply the exact same changes as Step 1 (`RectF`, `rect_contains`, `HIT_INPUT_BOX` extracted after `apply_to_layout`, `caret_visible`, `input_rect`, `eye_hovered`, caret bar in `build_password_field` keeping `"Unlocking..."` when `password.is_submitting()`, `is_over_input` returning `false` when `self.motion.is_closing()`, `set_hover`, `clear_hover`).
3. In `crates/tema-shell/src/ui/pinentry_modal.rs`:
   - Add `caret_visible: bool` (default `true`) and `eye_hovered: bool` to `PinentryModalView`.
   - In `build_input_field`: only show the vertical caret bar when `focused` is `true` (so when Pinentry has both Primary and Repeat fields, only the focused field shows the blinking caret). When `input.is_empty()`, caret sits before placeholder; when `!input.is_empty()`, caret sits right after dots/revealed text.
   - Color the eye icon `theme.text` when `eye_hovered` else `theme.muted`.
   - Implement `set_caret_visible`, `caret_visible`, `is_over_input(phys_x, phys_y)` (returns `false` when `self.motion.is_closing()`, otherwise `matches!(self.hit_test(phys_x, phys_y), Some(PinentryModalAction::FocusPrimary | PinentryModalAction::FocusRepeat))`), `set_hover(phys_x, phys_y) -> bool` (updates `eye_hovered`), and `clear_hover(&mut self) -> bool`.
4. Add unit tests in each of the 3 modules verifying `is_over_input` (true on input box, false on eye button, Cancel/Submit buttons, and when closing), `set_caret_visible`, and `set_hover`/`clear_hover`.

### Tests
- `ui::polkit_modal::tests::*`
- `ui::pinentry_modal::tests::*`
- `ui::luks_modal::tests::*`

### Done when
```bash
cargo fmt -- --check && cargo test -p tema-shell --lib -- ui::polkit_modal::tests ui::pinentry_modal::tests ui::luks_modal::tests && cargo check -p tema-shell --all-targets
```

**Commit:** `feat(tema-shell): add blinking caret bar and input hit-testing to polkit, pinentry, and luks modals`

---

## Phase 2: Wire `SHAPE_TEXT` cursor, eye hover, and 530 ms caret blink for Polkit, Pinentry, and LUKS in `tema-shell.rs`

**Goal:** Connect `PolkitModalSurface`, `PinentryModalSurface`, and `LuksModalSurface` in `tema-shell.rs` to `SHAPE_TEXT` I-beam cursors, eye-button hover repaints, and the 530 ms caret blink timer.

**Edit:**
- `crates/tema-shell/src/bin/tema-shell.rs`

### Steps
1. Add `caret_blink_next: Instant` to `PolkitModalSurface`, `PinentryModalSurface`, and `LuksModalSurface`, initialized to `Instant::now() + POPUP_CARET_BLINK_INTERVAL` when each modal opens.
2. Add cursor-shape helpers `polkit_cursor_shape`, `pinentry_cursor_shape`, and `luks_cursor_shape` with exact priority:
   - Interactive button or eye toggle -> `wp_cursor_shape_device_v1::SHAPE_POINTER`
   - `view.is_over_input(phys_x, phys_y)` -> `wp_cursor_shape_device_v1::SHAPE_TEXT`
   - Otherwise -> `wp_cursor_shape_device_v1::SHAPE_DEFAULT`
3. Use those helpers in `PointerEnter` and `PointerMotion` for all 3 modals, and call `modal.view.set_hover(phys_x, phys_y)` (re-presenting if `true`); clear hover on `PointerLeave`.
4. Reset `modal.view.set_caret_visible(true)` and `modal.caret_blink_next = Instant::now() + POPUP_CARET_BLINK_INTERVAL` on key input for each modal (and on `FocusPrimary` / `FocusRepeat` click in Pinentry).
5. Clamp `timeout_ms` in the poll loop with `modal.caret_blink_next` whenever any of the 3 modals is open and not closing/submitting (and for `pinentry_modal`, ONLY when `modal.request.kind == PinentryKind::GetPin` so `Confirm`/`Message` dialogs without text inputs do not wake every 530 ms), and toggle `caret_visible` + re-present in the post-poll tick when `now >= modal.caret_blink_next`.

### Tests
- `cargo test -p tema-shell --bin tema-shell`

### Done when
```bash
cargo fmt -- --check && cargo check -p tema-shell --all-targets && cargo test -p tema-shell --bin tema-shell
```

**Commit:** `feat(tema-shell): wire I-beam cursor and caret blink for polkit, pinentry, and luks modals`

---

## Phase 3a: Active input polish & `SHAPE_TEXT` cursor in `tema-settings` modals

**Goal:** Give all modal `TextInput` fields in `tema-settings` the recessed inset fill, crisp `theme.highlight` focused border, static zero-jitter `1.5 * s` accent caret bar (with mid-string `split_at_cursor()` support), and `SHAPE_TEXT` I-beam cursor on hover.

**Edit:**
- `crates/tema-shell/src/ui/settings/widgets.rs`
- `crates/tema-shell/src/ui/settings/autostart.rs`
- `crates/tema-shell/src/ui/settings/datetime.rs`
- `crates/tema-shell/src/ui/settings/firewall.rs`
- `crates/tema-shell/src/ui/settings/printers.rs`
- `crates/tema-shell/src/ui/settings/mod.rs`
- `crates/tema-shell/src/bin/tema-settings.rs`

### Contracts

In `crates/tema-shell/src/ui/settings/widgets.rs`:
```rust
pub(super) fn recessed_input_fill(bg: Rgba) -> Rgba {
    Rgba::new(
        (f32::from(bg.r) * 0.72).round().clamp(0.0, 255.0) as u8,
        (f32::from(bg.g) * 0.72).round().clamp(0.0, 255.0) as u8,
        (f32::from(bg.b) * 0.72).round().clamp(0.0, 255.0) as u8,
        245,
    )
}
```
Static caret bar (no 530 ms blink timer in `tema-settings`): `1.5 * s × 15.0 * s` `RoundedRect` (`theme.highlight`, `radius: 0.75 * s`, `flex_shrink: 0.0`).
- When `focused && input.is_empty()`: `[caret_bar (margin.right = 2.0 * s), placeholder_text_node]`.
- When `focused && !input.is_empty()`: `[before_text (if !empty), caret_bar, after_text (if !empty)]` (using `input.split_at_cursor()`, or masked `•` dots split at `input.cursor()` for password inputs).
- When `!focused`: plain text or placeholder without caret bar.

On `SettingsView` (`crates/tema-shell/src/ui/settings/mod.rs`):
```rust
pub fn is_over_text_input(&self, phys_x: f32, phys_y: f32) -> bool
pub fn is_over_interactive(&self, phys_x: f32, phys_y: f32) -> bool
```

### Steps
1. In `crates/tema-shell/src/ui/settings/widgets.rs`:
   - Add `pub(super) fn recessed_input_fill(bg: Rgba) -> Rgba` and a shared `pub(super) fn modal_input_content(theme: &ThemeConfig, input: &TextInput, placeholder: &str, focused: bool, masked: bool, s: f32) -> UiNode` implementing the exact static caret bar contract above.
   - Update all modal `TextInput` boxes in `widgets.rs` (`L1581`, `L1813`, `L2240`, `L2398`, `L2556`), `autostart.rs` (`L425–470`), `datetime.rs` (`L481–525`), `firewall.rs` (`L356–405`), and `printers.rs` (`L1975–2030`) to use `recessed_input_fill(theme.background)`, `(1.5 * s).max(1.5)` `theme.highlight` border when focused, and `modal_input_content(...)`.
   - For single-field modals that currently set `hit_id: None` on `input_box` (`widgets.rs`, `datetime.rs`, `firewall.rs`), attach reserved sentinel `const HIT_MODAL_TEXT_INPUT: HitId = HitId(u64::MAX - 20);` (which `SettingsView::layout` extracts **only** from `modal_layout.hit_rects` into `modal_input_rects: Vec<RectF>` and removes from `modal_layout.hit_rects` so `hit_test()` is unchanged). Do **not** cache scrollable `modal_body_layout` rects in `modal_input_rects`.
2. In `crates/tema-shell/src/ui/settings/mod.rs`:
   - Add `modal_input_rects: Vec<RectF>` on `SettingsView` (cleared on `layout()` / `close_modal()`).
   - Implement `is_over_text_input(&self, phys_x: f32, phys_y: f32) -> bool`: return `false` if `self.modal.is_none()`, otherwise return `true` if `self.modal_input_rects.iter().any(|r| rect_contains(*r, phys_x, phys_y))` OR `matches!(self.hover_target_at(phys_x, phys_y), Some(HoverTarget::Action(SettingsAction::FocusAddAutostartField(_) | SettingsAction::FocusAddPrinterField(_) | SettingsAction::FocusPrinterDetailsField(_))))` (this automatically respects `modal_body_rect` clipping and in-place `sync_cached_scroll_offsets()` scrolling for `AddPrinter`/`EditPrinter`).
   - Implement `is_over_interactive(&self, phys_x: f32, phys_y: f32) -> bool` using `self.hover_target_at(phys_x, phys_y).is_some()` (which already excludes modal/dropdown backdrops and includes buttons, toggles, sliders, and scrollbars!).
3. In `crates/tema-shell/src/bin/tema-settings.rs`:
   - Add `pointer_enter_serial: Option<u32>` and `last_cursor_shape: Option<u32>` to the settings window struct (clearing both on `PointerLeave`).
   - Add `fn settings_cursor_shape(view: &SettingsView, phys_x: f32, phys_y: f32) -> u32`:
     - `view.is_dragging_scrollbar()` -> `SHAPE_GRABBING`
     - `view.is_over_text_input(phys_x, phys_y)` -> `SHAPE_TEXT`
     - `view.is_over_interactive(phys_x, phys_y)` -> `SHAPE_POINTER`
     - Otherwise -> `SHAPE_DEFAULT`
   - Call `client.set_cursor_shape(serial, shape)` on `PointerEnter`, `PointerMotion` (when changed), and scrollbar drag start/end.

### Tests
- `ui::settings::tests::*` (plus test asserting `is_over_text_input` is true on modal input box and false on backdrop/buttons)
- `cargo test -p tema-shell --bin tema-settings`

### Done when
```bash
cargo fmt -- --check && cargo test -p tema-shell --lib ui::settings::tests && cargo test -p tema-shell --bin tema-settings && cargo check -p tema-shell --all-targets
```

**Commit:** `feat(tema-settings): polish modal text inputs with caret bar and I-beam cursor`

---

## Phase 3b: Active search input polish & `SHAPE_TEXT` cursor in `tema-monitor`

**Goal:** Give the Processes and Services search boxes in `tema-monitor` the recessed inset fill, crisp `theme.highlight` focused border, static zero-jitter `1.5 * s` accent caret bar, and `SHAPE_TEXT` I-beam cursor on hover.

**Edit:**
- `crates/tema-shell/src/ui/monitor_app.rs`
- `crates/tema-shell/src/ui/monitor_services.rs`
- `crates/tema-shell/src/bin/tema-monitor.rs`

### Contracts

On `MonitorAppView` (`crates/tema-shell/src/ui/monitor_app.rs`):
```rust
pub fn is_over_search_box(&self, phys_x: f32, phys_y: f32) -> bool
pub fn is_over_interactive(&self, phys_x: f32, phys_y: f32) -> bool
```

Static caret bar (no 530 ms blink timer in `tema-monitor`): `1.5 * s × 14.5 * s` `RoundedRect` (`theme.highlight`, `radius: 0.75 * s`, `flex_shrink: 0.0`), rendered using `split_at_cursor()` when focused (`[caret_bar, placeholder]` when empty; `[before, caret_bar, after]` when non-empty).

### Steps
1. In `crates/tema-shell/src/ui/monitor_app.rs` and `crates/tema-shell/src/ui/monitor_services.rs` (`build_services_toolbar`, `L126–182`):
   - Define `pub(super) fn recessed_input_fill(bg: Rgba) -> Rgba` (0.72 RGB, alpha 245) in `monitor_app.rs`.
   - Upgrade both the Processes search box (`monitor_app.rs`) and Services search box (`monitor_services.rs`) to use `recessed_input_fill(theme.background)`, `(1.5 * s).max(1.5)` `theme.highlight` border when focused, and the static vertical `1.5 * s` accent caret bar.
   - Implement `is_over_search_box(&self, phys_x: f32, phys_y: f32) -> bool` as `matches!(self.hit_test(phys_x, phys_y), Some(MonitorAppAction::FocusSearch))` (no `search_box_rect` field needed; works on both Processes and Services tabs and automatically returns `false` when `self.modal.is_some()`).
   - Implement `is_over_interactive(&self, phys_x: f32, phys_y: f32) -> bool`:
     - When `self.modal.is_some()`: check `self.modal_layout.hit_test(phys_x, phys_y)` and return `false` for `HIT_MODAL_BACKDROP` and `HIT_MODAL_CARD`, `true` for any other hit in `self.modal_hits` (so the modal `"Cancel"` button still gets `SHAPE_POINTER` while the backdrop gets `SHAPE_DEFAULT`).
     - When `self.modal.is_none()`: return `self.hit_test(phys_x, phys_y).is_some_and(|a| !matches!(a, MonitorAppAction::FocusSearch))`.
2. In `crates/tema-shell/src/bin/tema-monitor.rs`:
   - Add `pointer_enter_serial: Option<u32>` and `last_cursor_shape: Option<u32>` to the monitor window struct (clearing both on `PointerLeave`).
   - On `PointerEnter` and `PointerMotion`, set `SHAPE_TEXT` when `is_over_search_box`, `SHAPE_POINTER` when `is_over_interactive`, and `SHAPE_DEFAULT` otherwise.

### Tests
- `ui::monitor_app::tests::*`
- `ui::monitor_services::tests::*`
- `cargo test -p tema-shell --bin tema-monitor`

### Done when
```bash
cargo fmt -- --check && cargo test -p tema-shell --lib -- ui::monitor_app::tests ui::monitor_services::tests && cargo test -p tema-shell --bin tema-monitor && cargo check -p tema-shell --all-targets
```

**Commit:** `feat(tema-monitor): polish search inputs with caret bar and I-beam cursor`
