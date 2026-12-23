# `tema-shell` M6 Plan — System Tray (`StatusNotifierItem` + `DBusMenu`) & Icon Theme Resolver

Build the shared freedesktop icon-theme lookup & decoder (`icons.rs`: PNG/WebP/JPEG via `image`, SVG via `resvg 0.51.0`, and ARGB32 network-byte-order `IconPixmap` decoding), implement the `org.kde.StatusNotifierWatcher` D-Bus service + `StatusNotifierItem` client + `com.canonical.dbusmenu` (`DBusMenu`) client (`tray.rs`), build the themed right-click `TrayMenuView` (`ui/tray_menu.rs`), and wire live tray icons (hidden when no visible items exist) + left-click activate + right-click `DBusMenu` popup into `BarView` and `tema-shell`.

## Prerequisites

- Design doc: `docs/plans/TEMA_SHELL_DESIGN.md` (Sections 2.3, D7, D8, and M6).
- Base branch: `tema-shell` (`c98e1cc`, M5b complete with `zbus 6.8.0` + `dbus.rs` shared runtime).

## Read first

- `docs/plans/TEMA_SHELL_DESIGN.md` (M6)
- `crates/tema-shell/Cargo.toml`, `crates/tema-shell/src/lib.rs`
- `crates/tema-shell/src/dbus.rs` (`DbusRuntime`, `DbusSnapshot`)
- `crates/tema-shell/src/ui/{bar,backdrop,layout,wallpaper}.rs`
- `crates/tema-shell/src/bin/tema-shell.rs`

## What it is, and what it is not

**What works when M6 is done:**
- Shared freedesktop icon resolver (`icons.rs`, also reused by M7 Notifications):
  - Resolves icon names across `$XDG_DATA_HOME/icons`, `/usr/share/icons/{hicolor,Adwaita,breeze}`, and `/usr/share/pixmaps` (plus absolute file paths and custom `IconThemePath`).
  - Decodes PNG/JPEG/WebP via `image::ImageReader` and SVG via `resvg 0.51.0` (`usvg::Tree::from_data(svg, &Options::default(), &Resolvers::default())` → `resvg::render(&tree, transform, &mut pixmap.as_mut())` → `PremultipliedColorU8::demultiply()` into straight `RGBA8` ready for `GlesRenderer::upload_rgba_texture`).
  - Decodes SNI `IconPixmap` `(i32, i32, Vec<u8>)` (big-endian ARGB32) into straight `RGBA8`.
- `org.kde.StatusNotifierWatcher` D-Bus service + `org.kde.StatusNotifierItem` client + `com.canonical.dbusmenu` client (`tray.rs`) plugged into `DbusRuntime`:
  - Exports `/StatusNotifierWatcher` **before** requesting `org.kde.StatusNotifierWatcher` (`RequestNameFlags::ALLOW_REPLACEMENT | RequestNameFlags::DO_NOT_QUEUE`), tracks registered items (cleaning up vanished owners via `NameOwnerChanged`), fetches `Id`, `Title`, `IconName`, `IconThemePath`, `IconPixmap`, `Menu` object path, `Status`, and resolves `IconName` on the **D-Bus background thread** via `icons::load_icon` when `IconPixmap` is absent (zero blocking I/O on the render thread!).
  - Supports `Activate(x, y)` (left-click), lazy `AboutToShow(0)` + `GetLayout(0, -1, [])` (`(u(ia{sv}av))` decoded with `zbus::OwnedVariant`), and `Event(id, "clicked", zbus::Variant::from(""), 0u32)` (`(isvu)`) on menu item click.
- Bar **Tray** pill (`BarModule::Tray`): omitted completely when no non-passive items exist (`items.iter().all(|i| i.passive)`), shows clickable per-item slots with icon textures (`tray_icon_rects`) or 2-char monogram fallback when populated; left-click (`0x110`) calls `Activate`, right-click (`0x111`) opens `TrayMenuView` + `PopupBackdrop` with full popup mutual exclusion.

**What is out of scope:**
- Notifications daemon (M7 — reuses `icons.rs`), Control Center (M8a/M8b), Polkit (M10a).
- Live `NewIcon`/`NewTitle`/`NewStatus` signal subscriptions per item can be added cleanly as a follow-up (initial fetch on registration + re-fetch on `OpenMenu` covers all standard apps).

## Versions

| Crate | Exact Version | Where | Why |
|---|---|---|---|
| `resvg` | `0.51.0` | `crates/tema-shell/Cargo.toml` | Pure-Rust SVG icon rasterization (`usvg` + `tiny_skia` re-exported) |

## Dependency graph

- **Phase 1** (`resvg 0.51.0` dep + `icons.rs` shared icon theme resolver/decoder + `tray.rs` SNI/DBusMenu data model & pure layout parser)
  - Touches: `Cargo.lock`, `crates/tema-shell/Cargo.toml`, `crates/tema-shell/src/lib.rs`, `crates/tema-shell/src/icons.rs`, `crates/tema-shell/src/tray.rs`
- **Phase 2** (`dbus.rs` SNI watcher + item/menu D-Bus wiring + `ui/tray_menu.rs` themed DBusMenu popup view) — depends on Phase 1
  - Touches: `crates/tema-shell/src/dbus.rs`, `crates/tema-shell/src/ui/tray_menu.rs`, `crates/tema-shell/src/ui/mod.rs`
- **Phase 3** (Bar `Tray` pill hidden-when-empty + left-click activate + right-click `TrayMenuView` popup in `ui/bar.rs` and `bin/tema-shell.rs`) — depends on Phase 2
  - Touches: `crates/tema-shell/src/ui/bar.rs`, `crates/tema-shell/src/bin/tema-shell.rs`

---

## Phase 1: Shared icon resolver (`icons.rs`) & SNI/DBusMenu data model (`tray.rs`)

- **Goal:** Add `resvg = "0.51.0"`, implement the shared freedesktop icon lookup & PNG/SVG/ARGB32-pixmap decoder (`icons.rs`), and define `TrayItem`, `TrayState`, `TrayCommand`, `MenuItem`, and pure `DBusMenu` layout parser (`tray.rs`).
- **Edit:**
  - `Cargo.lock`
  - `crates/tema-shell/Cargo.toml`
  - `crates/tema-shell/src/lib.rs`
  - `crates/tema-shell/src/icons.rs` (create)
  - `crates/tema-shell/src/tray.rs` (create)

### Contracts

In `crates/tema-shell/src/icons.rs`:
- `pub struct DecodedIcon { pub width: u32, pub height: u32, pub rgba: Vec<u8> }` (straight `RGBA8` ready for `GlesRenderer::upload_rgba_texture`).
- `pub fn decode_argb32_pixmap(width: i32, height: i32, data: &[u8]) -> Option<DecodedIcon>`: validates `width > 0 && height > 0 && data.len() == (width as usize) * (height as usize) * 4`, converts big-endian `[a, r, g, b]` → `[r, g, b, a]`.
- `pub fn decode_svg_bytes(svg: &[u8], target_px: u32) -> Result<DecodedIcon, String>`:
  - Uses exact `resvg 0.51.0` 3-arg API: `resvg::usvg::Tree::from_data(svg, &resvg::usvg::Options::default(), &resvg::usvg::Resolvers::default())`.
  - Renders via `resvg::render(&tree, transform, &mut pixmap.as_mut())` into a `target_px × target_px` `resvg::tiny_skia::Pixmap` with aspect-preserving fit transform.
  - Converts `pixmap.pixels()` (`PremultipliedColorU8`) via `.demultiply()` into straight `RGBA8` (`[c.red(), c.green(), c.blue(), c.alpha()]`).
- `pub fn find_icon_path(name: &str, size_px: u32, extra_dir: Option<&Path>) -> Option<PathBuf>`: checks absolute path first, then `extra_dir`, then `$XDG_DATA_HOME/icons`, `/usr/share/icons/{hicolor,Adwaita,breeze}`, `/usr/share/pixmaps` for matching `.svg` / `.png`.
- `pub fn load_icon(name: &str, size_px: u32, extra_dir: Option<&Path>) -> Option<DecodedIcon>` (dispatches `.svg` → `decode_svg_bytes`, raster → `image::ImageReader`).

In `crates/tema-shell/src/tray.rs`:
```rust
#[derive(Clone, Debug, PartialEq)]
pub struct TrayItem {
    pub service: String,
    pub bus_name: String,
    pub object_path: String,
    pub id: String,
    pub title: String,
    pub icon_name: String,
    pub icon_theme_path: Option<String>,
    pub icon_pixmap: Option<(u32, u32, Vec<u8>)>, // straight RGBA8 (from SNI IconPixmap or icons::load_icon on D-Bus thread)
    pub menu_path: Option<String>,
    pub passive: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct TrayState {
    pub items: Vec<TrayItem>,
    pub open_menu: Option<OpenTrayMenu>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct OpenTrayMenu {
    pub bus_name: String,
    pub menu_path: String,
    pub revision: u32,
    pub items: Vec<MenuItem>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MenuItem {
    pub id: i32,
    pub label: String,
    pub enabled: bool,
    pub visible: bool,
    pub is_separator: bool,
    pub toggle_type: Option<String>,
    pub toggle_state: i32,
    pub children: Vec<MenuItem>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TrayCommand {
    Activate { bus_name: String, object_path: String, x: i32, y: i32 },
    OpenMenu { bus_name: String, menu_path: String },
    ClickMenuItem { bus_name: String, menu_path: String, id: i32 },
    CloseMenu,
}
```
Pure helpers:
- `pub fn parse_sni_service(service: &str, sender: &str) -> (String, String)`: splits `":1.42/org/ayatana/..."` or `"/StatusNotifierItem"` (using `sender` as `bus_name` when service starts with `'/'`) into `(bus_name, object_path)`.
- `pub fn strip_mnemonic(raw: &str) -> String`: converts `"_Quit"` → `"Quit"`, `"A__B"` → `"A_B"`.
- `pub fn parse_dbusmenu_node(id: i32, props: &HashMap<String, zbus::OwnedVariant>, children: &[zbus::OwnedVariant]) -> MenuItem`:
  - Extracts `"label"` (`strip_mnemonic`), `"enabled"` (default `true`), `"visible"` (default `true`), `"type"` (`== "separator"`), `"toggle-type"` (`"checkmark"` / `"radio"`), `"toggle-state"` (`i32`, default `-1`).
  - Recursively parses each child in `children` by matching `zbus::Variant::Structure(fields)` with `(i32, HashMap<String, OwnedVariant>, Vec<OwnedVariant>)` (depth-capped at 8).

### Tests

- `icons_decodes_argb32_pixmap_and_renders_inline_svg`
- `tray_parses_sni_service_strips_mnemonics_and_parses_dbusmenu_tree`

### Done when

- `cargo fmt -- --check`, `cargo test -p tema-shell icons::`, `cargo test -p tema-shell tray::`, and `cargo check --workspace --bins` pass with 0 warnings.

### Commit

`Add shared freedesktop icon resolver (resvg) and SNI/DBusMenu data model`

---

## Phase 2: `StatusNotifierWatcher` D-Bus service & `TrayMenuView` (`ui/tray_menu.rs`)

- **Goal:** Wire `org.kde.StatusNotifierWatcher` + `StatusNotifierItem` + `com.canonical.dbusmenu` into `DbusRuntime` (`dbus.rs`), and build the themed `TrayMenuView` popup (`ui/tray_menu.rs`).
- **Edit:**
  - `crates/tema-shell/src/dbus.rs`
  - `crates/tema-shell/src/ui/tray_menu.rs` (create)
  - `crates/tema-shell/src/ui/mod.rs`

### Contracts

In `crates/tema-shell/src/dbus.rs`:
- Add `pub tray: TrayState` to `DbusSnapshot` and `pub fn send_tray(&self, cmd: TrayCommand)` to `DbusRuntime`.
- Export `#[zbus::interface(name = "org.kde.StatusNotifierWatcher")]` at `/StatusNotifierWatcher` via `conn.object_server().at("/StatusNotifierWatcher", watcher).await` **before** requesting name `org.kde.StatusNotifierWatcher` with `RequestNameFlags::ALLOW_REPLACEMENT | RequestNameFlags::DO_NOT_QUEUE` (graceful warning if another watcher owns it).
  - `register_status_notifier_item(&self, #[zbus(header)] header: zbus::message::Header<'_>, service: String)`: extracts `header.sender()`, sends registration to the runtime loop via `async_channel`.
  - Implements `register_status_notifier_host`, `registered_status_notifier_items`, `is_status_notifier_host_registered` (`true`), `protocol_version` (`0i32`).
- On item registration (and `NameOwnerChanged` removal when owner disappears):
  - Fetches `org.kde.StatusNotifierItem` properties (`Id`, `Title`, `IconName`, `IconThemePath`, `IconPixmap`, `Menu`, `Status`).
  - Resolves icon on the **D-Bus background thread**: prefers `IconPixmap` via `icons::decode_argb32_pixmap`, else calls `icons::load_icon(&icon_name, 24, icon_theme_path.as_deref().map(Path::new))` to populate `TrayItem.icon_pixmap`.
- Handles `TrayCommand`:
  - `Activate`: calls `org.kde.StatusNotifierItem::Activate(x, y)`.
  - `OpenMenu`: calls `com.canonical.dbusmenu::AboutToShow(0i32)` (best-effort), then `GetLayout(0i32, -1i32, Vec::<&str>::new())` deserializing `(u32, (i32, HashMap<String, zbus::OwnedVariant>, Vec<zbus::OwnedVariant>))`, parses via `tray::parse_dbusmenu_node`, and stores `OpenTrayMenu` in `snapshot.tray.open_menu`.
  - `ClickMenuItem`: calls `com.canonical.dbusmenu::Event(id, "clicked", zbus::Variant::from(""), 0u32)` (**exact `(isvu)` signature!**) and clears `open_menu`.
  - `CloseMenu`: clears `snapshot.tray.open_menu = None`.

In `crates/tema-shell/src/ui/tray_menu.rs`:
- `pub enum TrayMenuAction { ClickItem(i32) }`
- `pub struct TrayMenuView`:
  - `pub fn new() -> Self` + `impl Default`
  - `pub fn set_hovered(&mut self, id: Option<i32>) -> bool`
  - `pub fn preferred_size(items: &[MenuItem]) -> (u32, u32)`
  - `pub fn layout(&mut self, config: &ShellConfig, items: &[MenuItem], phys_w: f32, phys_h: f32, scale: f32, text: &mut TextEngine)`
  - `pub fn build_and_render(&mut self, config: &ShellConfig, items: &[MenuItem], phys_w: f32, phys_h: f32, scale: f32, renderer: &mut GlesRenderer, text: &mut TextEngine)`
  - `pub fn hit_test(&self, phys_x: f32, phys_y: f32) -> Option<TrayMenuAction>`
  - Renders visible `MenuItem`s in a vertical Clear Navy card: separator lines (`theme.accent`), disabled items (`theme.muted`, non-clickable), check/radio markers (`[x]` / `(o)`), hover highlight on hovered item, and indented submenu children.

### Tests

- `tray_menu_view_layouts_items_skips_hidden_and_hit_tests_enabled_only`
- Extend `dbus::tests::dbus_snapshot_defaults_are_empty_and_absent` to assert `tray.items.is_empty()` and `tray.open_menu.is_none()`.

### Done when

- `cargo fmt -- --check`, `cargo test -p tema-shell ui::tray_menu::`, `cargo test -p tema-shell dbus::`, and `cargo check --workspace --bins` pass with 0 warnings.

### Commit

`Add StatusNotifierWatcher/DBusMenu D-Bus wiring and TrayMenuView popup`

---

## Phase 3: Live `Tray` bar pill & `DBusMenu` popup in `tema-shell`

- **Goal:** Hide `BarModule::Tray` when no visible items exist, render clickable per-item tray slots with icons/monograms when populated, and wire left-click activate + right-click `TrayMenuView` popup + shared `PopupBackdrop` mutual exclusion into `tema-shell`.
- **Edit:**
  - `crates/tema-shell/src/ui/bar.rs`
  - `crates/tema-shell/src/bin/tema-shell.rs`

### Steps

1. In `ui/bar.rs`:
   - Filter visible tray items as `visible_items: Vec<&TrayItem> = self.dbus.tray.items.iter().filter(|i| !i.passive).collect()`.
   - Omit `BarModule::Tray` (returning `None` from `build_pill_node` / `build_inner_module_node`) when `visible_items.is_empty()`.
   - When non-empty, render one clickable slot per visible item (`tray_hit_items: HashMap<HitId, usize>` mapping `HitId` → index in `self.dbus.tray.items`; expose `pub fn tray_item_for_hit(&self, id: HitId) -> Option<&TrayItem>` and `pub fn tray_icon_rects(&self) -> &[(RectF, String)]` using reserved sentinel `HitId`s stripped from `last_layout.hit_rects`). Emit an icon placeholder when `item.icon_pixmap.is_some()`, else a 2-char monogram fallback.
   - **Update the 5 existing `ui/bar.rs` unit tests** whose `hit_rects.len()` / index expectations assumed placeholder `Tray` was always present (shift by `-1` since `Tray` is hidden when empty!), and add a new test `bar_view_hides_empty_tray_and_renders_visible_tray_items`.
2. In `bin/tema-shell.rs`:
   - Maintain `tray_icon_textures: HashMap<String, GlesTexture>` (cleared & dropped before `gpu` on shutdown), uploading `item.icon_pixmap` on D-Bus updates and painting `bar.view.tray_icon_rects()` via `gpu.renderer.draw_texture(...)` between `bar.view.build_and_render(...)` and `gpu.renderer.end_frame()`.
   - On `PointerButton` over a bar `HitId` with `bar.view.tray_item_for_hit(hit)`:
     - `0x110` (`BTN_LEFT`) → `dbus.send_tray(TrayCommand::Activate { bus_name, object_path, x, y })`.
     - `0x111` (`BTN_RIGHT`) → if `menu_path.is_some()`, close `monitor_popup`/`preview_popup` and call `dbus.send_tray(TrayCommand::OpenMenu { bus_name, menu_path })`.
   - Maintain `tray_menu_popup: Option<TrayMenuSurface>` (`targets` before `swapchain`, dropped before `gpu`): map alongside `PopupBackdrop` when `dbus.snapshot().tray.open_menu.is_some()`, handle `PointerMotion` hover, `BTN_LEFT` → `ClickMenuItem`, and mutual exclusion/dismissal (opening `monitor_popup` closes `tray_menu_popup` + `CloseMenu`; clicking `backdrop`, `Escape`, or `LayerClosed` closes `tray_menu_popup` + `backdrop` + `CloseMenu`).
3. Run full `cargo fmt -- --check`, `cargo test -p tema-ipc`, `cargo test -p tema-shell`, and `cargo build --workspace --bins`.

### Done when

- All tests and workspace binaries build with 0 warnings.

### Commit

`Wire live StatusNotifierItem tray pill and DBusMenu popup in tema-shell`
