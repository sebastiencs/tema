# Workspace Live Thumbnail Previews Plan (Option A)

Show live GPU-accelerated window thumbnail previews when hovering a workspace number in Quickshell's bar, using standard Wayland `ext-foreign-toplevel-list-v1` + `ext-foreign-toplevel-image-capture-source-manager-v1` + `ext-image-copy-capture-v1`, backed by `tema` IPC window metadata and click-to-focus.

## Prerequisites

- `tema` repo (`/home/sebastien/travaux/tema`, branch `wip`, `HEAD = 805092e`). Note: the main checkout currently has uncommitted `SwitchWorkspace` / `temactl workspace` edits not yet in `805092e`; Phase 1 runs in a fresh worktree cut from `805092e` and includes `SwitchWorkspace` cleanly in its commit.
- `quickshell` fork (`/home/sebastien/github/quickshell`, branch `master`, `HEAD = 9b0f339`).
- Quickshell config (`~/.config/quickshell/`).
- No new external dependencies (`wlp-ext-foreign-toplevel`, `wlp-image-capture-source`, and `wlp-image-copy-capture` are already configured and linked in `quickshell/src/wayland/screencopy/image_copy_capture/CMakeLists.txt`).

## Read first

**`tema` (`/home/sebastien/travaux/tema`):**
- `src/capture.rs` (`CaptureRegistry`, `ToplevelInfo`, `toplevel_info`, lines 288–305, 3575–3600; `ToplevelKey::identifier`, line 41)
- `src/wayland_objects/zwlr_foreign_toplevel_handle_v1.rs` (`ZwlrForeignToplevelHandleV1::activate`, lines 143–185, caller at line 289)
- `src/config.rs` (`select_workspace_index`, lines 2717–2740)
- `src/ipc/proto.rs` (`Request`, `Topic`, `Response`, `Event`, `Window`, lines 24–230)
- `src/ipc/snapshot.rs` (`IpcSnapshot`, `build`, `topic`, `window_info`, `workspace_index`, lines 13–145, 283–299)
- `src/ipc/connection.rs` (`IpcConnection::answer`, `handle_line`, `initial_topics`, `request_error`, lines 189–400)
- `src/ipc/server.rs` (`IpcServerAction`, `IpcServer::process`, `IpcServer::refresh`, `changed_topics`, and tests at lines 75–105, 255–360, 495–640)
- `src/bin/temactl.rs` (`USAGE`, `Command`, `parse_args`, `execute`, and tests `protocol_name` / `subscribe_accepts_every_topic_name` at lines 19–70, 130–295, 1050–1070, 1410–1435)

**`quickshell` (`/home/sebastien/github/quickshell`):**
- `src/wayland/screencopy/image_copy_capture/CMakeLists.txt`
- `src/wayland/screencopy/image_copy_capture/image_copy_capture.hpp` & `.cpp`
- `src/wayland/screencopy/manager.hpp` & `.cpp`
- `src/wayland/screencopy/view.hpp` & `.cpp`

**Quickshell QML (`~/.config/quickshell/`):**
- `shell.qml`
- `pill/Bar.qml`
- `pill/TrayMenu.qml` (for bar-offset margin pattern)
- `pill/Singletons/Theme.qml`, `pill/Singletons/Settings.qml`

## What it is, and what it is not

**What works when done:**
- `tema` IPC supports `Request::Windows`, `Topic::Windows`, `Request::FocusWindow { id }`, and `Request::SwitchWorkspace { index }`; `proto::Window` includes `workspace_index: Option<u32>` (1-based, `None` if ungrouped) and `foreign_toplevel_id: Option<String>` (the exact `ext-foreign-toplevel-list-v1` `identifier`).
- `temactl` supports `windows [-j]`, `focus-window <ID>`, `workspace <INDEX>`, and `subscribe windows`.
- Quickshell's `ScreencopyView` accepts `foreignToplevelIdentifier: "<id>"` and streams live GPU DMA-BUF frames via `ext-foreign-toplevel-list-v1` + `ext-foreign-toplevel-image-capture-source-manager-v1` + `ext-image-copy-capture-v1`, destroying the transient `ext_image_capture_source_v1` immediately after creating the session, automatically attaching when the handle arrives, and stopping cleanly when the window closes.
- Hovering any workspace number (`1..5`) in `Bar.qml` opens `WorkspacePreview.qml` offset cleanly outside the 38 px bar (`margins.top` / `margins.bottom: 46`) showing a horizontal strip of live `ScreencopyView` cards for all windows on that workspace (including inactive workspaces), with app badge + title and click-to-focus (`temactl focus-window <id>`).
- When not hovering any workspace number, `WorkspacePreview.qml` is hidden and `workspaceWindows` evaluates to `[]` (creating zero `ScreencopyView` instances and zero capture sessions).

**What is out of scope:**
- Drag-and-drop reordering of windows between workspaces from the preview strip.
- Close button on preview cards.
- Changes to `wlr-foreign-toplevel-management-v1` in Quickshell.

## Decisions this plan relies on

| ID | Summary |
|---|---|
| D1 | Match `tema` IPC windows to `ext-foreign-toplevel-list-v1` handles via `ToplevelKey::identifier()` (`proto::Window.foreign_toplevel_id`) — 100% exact, immune to duplicate titles or `app_id`s. |
| D2 | Expose `foreignToplevelIdentifier` directly on Quickshell's `ScreencopyView` so existing `import Quickshell.Wayland` works with zero QML module boilerplate and handles late arrival of `ext_foreign_toplevel_handle_v1` automatically. |
| D3 | Reuse `ZwlrForeignToplevelHandleV1::activate` (changed to `pub(crate)` and taking `&mut Dispatcher` instead of `&mut ClientDispatcher`; existing caller still compiles via `ClientDispatcher: DerefMut<Target = Dispatcher>`) for `Request::FocusWindow { id }`. |
| D4 | `Topic::Windows` is opt-in: `initial_topics(&[])` stays `[FocusedWindow, Workspaces, Outputs, NightLight]`, `changed_topics` includes `Topic::Windows` when `windows` changes, and `IpcServer::refresh` delivers `Topic::Windows` only to subscribers that explicitly included `Topic::Windows` (never to `subscribed.is_empty()`). |

## Versions

No new dependencies.

## Dependency graph

- **Phase 1 (`tema` IPC + `temactl`)** — in `/home/sebastien/travaux/tema` worktree (cut from `805092e`)
- **Phase 2 (`quickshell` C++ `ext-foreign-toplevel` capture)** — in `/home/sebastien/github/quickshell` — **independent of Phase 1, run in parallel!**
- **Phase 3 (Quickshell QML `WorkspacePreview.qml` + `Bar.qml` + `shell.qml`)** — depends on Phases 1 & 2.

---

## Phase 1: Add `windows`, `workspace`, and `focus-window` IPC support to `tema` and `temactl`

- **Goal:** Expose all mapped windows (with `workspace_index` and `foreign_toplevel_id`) over `tema` IPC (`windows` request + opt-in `windows` subscribe topic) and add `focus-window <ID>` + `workspace <INDEX>` commands.
- **Edit:**
  - `src/capture.rs`
  - `src/wayland_objects/zwlr_foreign_toplevel_handle_v1.rs`
  - `src/config.rs`
  - `src/ipc/proto.rs`
  - `src/ipc/snapshot.rs`
  - `src/ipc/connection.rs`
  - `src/ipc/server.rs`
  - `src/bin/temactl.rs`

### Contracts

In `src/capture.rs`:
```rust
pub(crate) struct ToplevelInfo<'a> {
    pub title: &'a str,
    pub app_id: &'a str,
    pub fullscreen: bool,
    pub tag: Option<&'a str>,
    pub description: Option<&'a str>,
    pub icon: Option<&'a IconSummary>,
    pub identifier: String,
}

pub(crate) fn toplevel_key_for_window(state: &State, window: WindowId) -> Option<ToplevelKey> {
    let key = state.capture.by_window.get(&window).copied()?;
    let record = state.capture.toplevels.get(&key)?;
    (!record.closed).then_some(key)
}

pub(crate) fn mapped_window_ids(state: &State) -> Vec<WindowId> {
    let mut ids: Vec<WindowId> = state
        .capture
        .by_window
        .iter()
        .filter_map(|(&window, &key)| {
            let record = state.capture.toplevels.get(&key)?;
            (!record.closed).then_some(window)
        })
        .collect();
    ids.sort_by_key(|id| id.as_u64());
    ids
}
```

In `src/wayland_objects/zwlr_foreign_toplevel_handle_v1.rs`:
```rust
    pub(crate) fn activate(
        key: ToplevelKey,
        state: &mut State,
        dispatcher: &mut crate::runner::Dispatcher,
        seat: SeatId,
    )
```

In `src/ipc/proto.rs`:
- On `pub enum Request`:
  - `Windows,`
  - `SwitchWorkspace { index: u32 },`
  - `FocusWindow { id: u64 },`
- On `pub enum Topic`:
  - `Windows,`
- On `pub enum Response`:
  - `Windows(Vec<Window>),`
- On `pub enum Event`:
  - `Windows { windows: Vec<Window> },`
- On `pub struct Window` (append at end to preserve existing field order in serialization):
  ```rust
    /// 1-based workspace index on the window's output group, if managed on a grouped workspace.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_index: Option<u32>,
    /// `ext_foreign_toplevel_list_v1` stable identifier for this mapped window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub foreign_toplevel_id: Option<String>,
  ```

### Steps

1. In `src/capture.rs`:
   - Add `pub identifier: String` to `ToplevelInfo<'a>`, populated with `key.identifier()` in `toplevel_info`.
   - Add `pub(crate) fn toplevel_key_for_window(state: &State, window: WindowId) -> Option<ToplevelKey>` and `pub(crate) fn mapped_window_ids(state: &State) -> Vec<WindowId>`.
2. In `src/wayland_objects/zwlr_foreign_toplevel_handle_v1.rs`:
   - Change `fn activate(key: ToplevelKey, state: &mut State, dispatcher: &mut ClientDispatcher, seat: SeatId)` to `pub(crate) fn activate(key: ToplevelKey, state: &mut State, dispatcher: &mut crate::runner::Dispatcher, seat: SeatId)`.
3. In `src/config.rs`:
   - Change `fn select_workspace_index(` to `pub(crate) fn select_workspace_index(`.
4. In `src/ipc/proto.rs`:
   - Add `Windows`, `SwitchWorkspace { index: u32 }`, `FocusWindow { id: u64 }` to `Request`.
   - Add `Windows` to `Topic`.
   - Add `Windows(Vec<Window>)` to `Response`.
   - Add `Windows { windows: Vec<Window> }` to `Event`.
   - Append `workspace_index: Option<u32>` and `foreign_toplevel_id: Option<String>` (both `#[serde(default, skip_serializing_if = "Option::is_none")]`) to `Window`.
   - Update exhaustive `proto::Window` test literals in `src/ipc/proto.rs` and `src/bin/temactl.rs` to set `workspace_index: None, foreign_toplevel_id: None` so existing reference JSON tests stay identical.
5. In `src/ipc/snapshot.rs`:
   - Add `pub windows: Vec<proto::Window>` to `IpcSnapshot`.
   - Populate `windows: windows(state)` in `build(state)` where `fn windows(state: &State) -> Vec<proto::Window>` maps `capture::mapped_window_ids(state)` through `window_info(state, window)`.
   - In `window_info`, set `workspace_index: workspace_id.map(|id| workspace_index(state, id)).filter(|&i| i > 0)` and `foreign_toplevel_id: Some(info.identifier)`.
   - In `topic(snapshot, topic)`, handle `proto::Topic::Windows => Some(proto::Event::Windows { windows: snapshot.windows.clone() })`.
6. In `src/ipc/connection.rs` and `src/ipc/server.rs`:
   - Add `SwitchWorkspace { index: u32 }` and `FocusWindow { id: u64 }` to `IpcServerAction`.
   - In `IpcConnection::answer`:
     - Handle `Request::SwitchWorkspace { index }` (reply `Reply::Error("workspace index must be >= 1".to_string())` if `index == 0`, else dispatch `IpcServerAction::SwitchWorkspace { index }` and reply `Reply::Ok(Response::Done)`).
     - Handle `Request::FocusWindow { id }`: check `state.window_from_ipc_id(id).and_then(|w| crate::capture::toplevel_key_for_window(state, w))`; if `None`, reply `Reply::Error("no such window".to_string())`; if `Some(_)`, dispatch `IpcServerAction::FocusWindow { id }` and reply `Reply::Ok(Response::Done)`.
   - In free function `handle_line(state, line)`:
     - Handle `Ok(Request::Windows) => Reply::Ok(Response::Windows(snapshot::build(state).windows))`.
     - Handle `Ok(Request::SwitchWorkspace { .. }) => Reply::Error("switch_workspace needs a connection".to_string())`.
     - Handle `Ok(Request::FocusWindow { .. }) => Reply::Error("focus_window needs a connection".to_string())`.
   - Add `"windows"`, `"switch_workspace"`, `"focus_window"` to `request_error`.
   - In `IpcServer::process`:
     - `IpcServerAction::SwitchWorkspace { index } => crate::config::select_workspace_index(state, dispatcher, crate::seats::SeatId::SEAT0, index)`.
     - `IpcServerAction::FocusWindow { id }`: look up `if let Some(key) = state.window_from_ipc_id(id).and_then(|w| crate::capture::toplevel_key_for_window(state, w))` and call `crate::wayland_objects::zwlr_foreign_toplevel_handle_v1::ZwlrForeignToplevelHandleV1::activate(key, state, dispatcher, crate::seats::SeatId::SEAT0)`.
   - In `changed_topics`: append `if previous.windows != next.windows { topics.push(proto::Topic::Windows); }`.
   - In `IpcServer::refresh`: change subscriber delivery filter from `if subscribed.is_empty() || subscribed.contains(&topic)` to `if (subscribed.is_empty() && topic != proto::Topic::Windows) || subscribed.contains(&topic)` (Decision D4: `Topic::Windows` is opt-in and `initial_topics(&[])` stays 4 topics).
   - Update `src/ipc/server.rs` tests for Decision D4:
     - In `refresh_after_a_title_change_sends_only_focused_window` and `hooks_emit_the_diff_for_map_focus_title_workspace_and_close`, update the two `changed_topics` assertions on title change to `vec![proto::Topic::FocusedWindow, proto::Topic::Windows]`.
     - In `expect_diff` (which tests an empty-subscribe connection), filter `.filter(|topic| *topic != proto::Topic::Windows)`.
7. In `src/bin/temactl.rs`:
   - Add `windows [-j]`, `workspace INDEX`, `focus-window ID`, and list `windows` in `USAGE` (`TOPIC is focused_window, windows, workspaces, outputs, night_light, or bell.`).
   - Add `Command::Windows { json: bool }`, `Command::Workspace { index: u32 }`, `Command::FocusWindow { id: u64 }`.
   - Parse `["windows"]`, `["windows", "-j"]`, `["workspace", index]` (reject `index == 0`), `["focus-window", id]` in `parse_args`.
   - Handle all three in `execute`; format `windows` text output as `<id>\tws:<workspace_index or ->\t<app_id>\t<title>`.
   - Update `protocol_name(topic: proto::Topic)` in `#[cfg(test)] mod tests` to map `proto::Topic::Windows => "windows"`, and add `proto::Topic::Windows` to `subscribe_accepts_every_topic_name`.

### Tests

- `src/ipc/server.rs`: add `windows_topic_reaches_explicit_subscribers_only` verifying an explicit `Topic::Windows` subscriber gets `Event::Windows` on map/retitle/unmap while an empty-subscribe client does not.
- `src/ipc/connection.rs`: test `Request::Windows`, `Request::SwitchWorkspace` (valid & `0` error), `Request::FocusWindow` (unknown window error & valid window dispatch).
- `src/bin/temactl.rs`: test `parse_args` for `windows`, `windows -j`, `workspace 2`, `workspace 0` error, `focus-window 42`, and `subscribe windows`.

### Done when

- `cargo fmt -- --check`, `cargo test --bin tema ipc::`, and `cargo test --bin temactl` all pass with 0 warnings.

### Commit

`Add windows, workspace, and focus-window IPC commands`

---

## Phase 2: Add `ext-foreign-toplevel` capture to Quickshell's `ScreencopyView`

- **Goal:** Bind `ext-foreign-toplevel-list-v1` and `ext-foreign-toplevel-image-capture-source-manager-v1` in Quickshell's `image_copy_capture` backend and expose `foreignToplevelIdentifier` on `ScreencopyView`.
- **Edit (in `/home/sebastien/github/quickshell`):**
  - `src/wayland/screencopy/image_copy_capture/image_copy_capture.hpp`
  - `src/wayland/screencopy/image_copy_capture/image_copy_capture.cpp`
  - `src/wayland/screencopy/manager.hpp`
  - `src/wayland/screencopy/manager.cpp`
  - `src/wayland/screencopy/view.hpp`
  - `src/wayland/screencopy/view.cpp`

### Contracts

In `src/wayland/screencopy/image_copy_capture/image_copy_capture.hpp`:
- Required includes: `<qhash.h>`, `<qobject.h>`, `<qscreen.h>`, `<qstring.h>`, `<qtmetamacros.h>`, `<qwayland-ext-foreign-toplevel-list-v1.h>`, `<qwayland-ext-image-capture-source-v1.h>`, `<qwayland-ext-image-copy-capture-v1.h>`, `<qwaylandclientextension.h>`.
- Classes in `namespace qs::wayland::screencopy::icc`:
  - `ExtForeignToplevelHandle : public QObject, public QtWayland::ext_foreign_toplevel_handle_v1` (with `Q_OBJECT`):
    - Stores `QString mIdentifier`.
    - `[[nodiscard]] const QString& identifier() const { return this->mIdentifier; }`
    - Destructor: `if (this->isInitialized()) this->destroy();`
    - Overrides `ext_foreign_toplevel_handle_v1_identifier(const QString& identifier)` (sets `mIdentifier`, emits `identifierReady(this)`) and `ext_foreign_toplevel_handle_v1_closed()` (emits `closed(this)`).
    - Signals: `void identifierReady(ExtForeignToplevelHandle* handle);`, `void closed(ExtForeignToplevelHandle* handle);`.
  - `ExtForeignToplevelList : public QWaylandClientExtensionTemplate<ExtForeignToplevelList>, public QtWayland::ext_foreign_toplevel_list_v1` (with `Q_OBJECT`):
    - Singleton `static ExtForeignToplevelList* instance();`.
    - Maintains `QHash<QString, ExtForeignToplevelHandle*> mHandles`.
    - `[[nodiscard]] ExtForeignToplevelHandle* findByIdentifier(const QString& identifier) const;`.
    - Signals: `void handleAdded(const QString& identifier);`, `void handleRemoved(const QString& identifier);`.
    - Overrides `ext_foreign_toplevel_list_v1_toplevel(::ext_foreign_toplevel_handle_v1* toplevel)`: creates `ExtForeignToplevelHandle` child, connects `identifierReady` (inserts into `mHandles` and emits `handleAdded(id)`) and `closed` (guards `if (!id.isEmpty() && this->mHandles.value(id) == handle)`, removes from `mHandles`, emits `handleRemoved(id)`, calls `handle->deleteLater()`).
    - Overrides `ext_foreign_toplevel_list_v1_finished()`: calls `if (this->isInitialized()) this->destroy();`.
  - `IccToplevelSourceManager : public QWaylandClientExtensionTemplate<IccToplevelSourceManager>, public QtWayland::ext_foreign_toplevel_image_capture_source_manager_v1`:
    - Singleton `static IccToplevelSourceManager* instance();`.
    - `ScreencopyContext* captureToplevel(const QString& identifier, bool paintCursors);`:
      - Ensures `ExtForeignToplevelList::instance()` is created/initialized.
      - If `!this->isActive()` or `!IccManager::instance()->isActive()`, returns `nullptr`.
      - Looks up `auto* handle = ExtForeignToplevelList::instance()->findByIdentifier(identifier);` — if `!handle`, returns `nullptr`.
      - Creates `auto* source = this->create_source(handle->object());`.
      - Calls `auto* ctx = IccManager::instance()->createSession(source, paintCursors);`.
      - Immediately destroys the transient Wayland source object via `ext_image_capture_source_v1_destroy(source);` (per `ext-image-capture-source-v1`, destroying the source leaves the created session valid and prevents leaking a Wayland object on every hover).
      - Returns `ctx`.

In `src/wayland/screencopy/manager.hpp`:
- Include `<qstring.h>`.
- Add `static ScreencopyContext* createToplevelContext(const QString& identifier, bool paintCursors);`.

In `src/wayland/screencopy/view.hpp`:
- Include `<qstring.h>`.
- Add:
  ```cpp
  Q_PROPERTY(QString foreignToplevelIdentifier READ foreignToplevelIdentifier WRITE setForeignToplevelIdentifier NOTIFY foreignToplevelIdentifierChanged);
  ```
- Getter/setter/signal: `foreignToplevelIdentifier()`, `setForeignToplevelIdentifier(const QString& identifier)`, `foreignToplevelIdentifierChanged()`.
- Private slots: `onForeignToplevelAdded(const QString& identifier)`, `onForeignToplevelRemoved(const QString& identifier)`.

### Steps

1. In `image_copy_capture.hpp` / `image_copy_capture.cpp`:
   - Implement `ExtForeignToplevelHandle`, `ExtForeignToplevelList`, and `IccToplevelSourceManager` per the contracts above.
   - Note: `IccOutputSourceManager::captureOutput` can stay unchanged or also destroy its transient `source`; for `IccToplevelSourceManager::captureToplevel`, definitely call `ext_image_capture_source_v1_destroy(source)` right after `createSession`.
2. In `manager.hpp` / `manager.cpp`:
   - Implement `ScreencopyManager::createToplevelContext(const QString& identifier, bool paintCursors)` guarded by `#if SCREENCOPY_ICC`, delegating to `icc::IccToplevelSourceManager::instance()->captureToplevel(identifier, paintCursors)` (returning `nullptr` when `SCREENCOPY_ICC` is off).
3. In `view.hpp` / `view.cpp`:
   - In `view.cpp`, add `#include "build.hpp"` and (under `#if SCREENCOPY_ICC`) `#include "image_copy_capture/image_copy_capture.hpp"`.
   - In `ScreencopyView::setForeignToplevelIdentifier(const QString& identifier)`:
     - Early-return if `identifier == this->mForeignToplevelIdentifier`.
     - `auto hadContext = this->context != nullptr;`
     - `this->destroyContext(false);`
     - `this->mForeignToplevelIdentifier = identifier;`
     - Under `#if SCREENCOPY_ICC`: if `!identifier.isEmpty()`, connect `icc::ExtForeignToplevelList::instance()`'s `handleAdded` / `handleRemoved` to `onForeignToplevelAdded` / `onForeignToplevelRemoved` with `Qt::UniqueConnection` so the list binds lazily on first use without duplicate connections.
     - If `!identifier.isEmpty() && this->completed`, call `this->createContext()`.
     - `if (!this->context && hadContext) this->update();`
     - `emit this->foreignToplevelIdentifierChanged();`
   - In `createContext()`:
     - If `!this->mForeignToplevelIdentifier.isEmpty()`: call `ScreencopyManager::createToplevelContext(this->mForeignToplevelIdentifier, this->mPaintCursors)`. If `nullptr`, return quietly (handle may still be arriving from `ext_foreign_toplevel_list_v1`).
     - Otherwise use existing `ScreencopyManager::createContext(this->mCaptureSource, this->mPaintCursors)` with its `qmlWarning` on null.
   - In `onForeignToplevelAdded(const QString& identifier)`: if `identifier == this->mForeignToplevelIdentifier && this->completed && !this->context`, call `this->createContext()`.
   - In `onForeignToplevelRemoved(const QString& identifier)`: if `identifier == this->mForeignToplevelIdentifier`, call `this->destroyContext()`.
   - In `onBuffersReady()`: call `this->createContext()` if `this->mCaptureSource != nullptr || !this->mForeignToplevelIdentifier.isEmpty()`.

### Tests / Done when

- `cmake --build /home/sebastien/github/quickshell/build` compiles cleanly with 0 errors.
- Sync modified files to `macbook-m4-aurora:~/github/quickshell/` and `cmake --build build` succeeds cleanly.

---

## Phase 3: Build `WorkspacePreview.qml` hover strip and wire into `Bar.qml` & `shell.qml`

- **Goal:** Display live GPU window thumbnail cards when hovering a workspace number in the bar, with click-to-focus and zero idle capture sessions when not hovering.
- **Edit (in `~/.config/quickshell/`):**
  - `pill/WorkspacePreview.qml` (new file)
  - `pill/Bar.qml`
  - `shell.qml`

### Steps

1. In `pill/Bar.qml`:
   - Update `temaSubscribeProcess` command to `subscribe focused_window workspaces windows`.
   - Maintain `property var windowsList: []`, updated when `msg.event === "windows" && Array.isArray(msg.windows)`.
   - Add:
     - `property int hoveredWorkspace: 0`
     - `property real hoveredWorkspaceX: 0`
     - `property bool previewHovered: false`
     - `Timer { id: workspaceHoverCloseTimer; interval: 180; onTriggered: if (!root.previewHovered) root.hoveredWorkspace = 0 }`
     - `onPreviewHoveredChanged: if (previewHovered) workspaceHoverCloseTimer.stop(); else if (hoveredWorkspace > 0) workspaceHoverCloseTimer.restart()`
   - On each `workspaceButton`, add `HoverHandler`:
     - When `hovered` becomes `true`: stop `workspaceHoverCloseTimer`, set `root.hoveredWorkspace = workspaceButton.workspace`, set `root.hoveredWorkspaceX = workspaceButton.mapToItem(null, workspaceButton.width / 2, 0).x`.
     - When `hovered` becomes `false`: if `root.hoveredWorkspace === workspaceButton.workspace`, restart `workspaceHoverCloseTimer`.
2. Create `pill/WorkspacePreview.qml`:
   - Imports: `import QtQuick`, `import Quickshell`, `import Quickshell.Wayland`, `import "Singletons"`.
   - `PanelWindow` with:
     - `anchors { top: Settings.barTop; bottom: !Settings.barTop; left: true; right: true }`
     - `margins.top: Settings.barTop ? 46 : 0`
     - `margins.bottom: Settings.barTop ? 0 : 46`
     - `exclusionMode: ExclusionMode.Ignore`
     - `WlrLayershell.layer: WlrLayer.Overlay`
     - `color: "transparent"`
     - `implicitHeight: 204`
     - Properties: `property int activeWorkspace: 0`, `property real anchorX: 0`, `property var windowsList: []`, `readonly property bool panelHovered: containerHover.hovered`, `signal dismissed()`.
     - `readonly property var workspaceWindows: root.activeWorkspace > 0 ? root.windowsList.filter(w => w.workspace_index === root.activeWorkspace) : []` (guarantees `Repeater.model` is `[]` and zero `ScreencopyView` sessions exist when `activeWorkspace <= 0`).
     - `visible: root.activeWorkspace > 0 && root.workspaceWindows.length > 0`
     - `mask: Region { item: cardContainer }`
   - `Rectangle { id: cardContainer }` positioned horizontally at `Math.max(12, Math.min(parent.width - width - 12, root.anchorX - width / 2))`, vertically at `Settings.barTop ? 0 : parent.height - height`, styled with Clear Navy/Slate (`Theme.background`, `Theme.accent` 1 px border, radius 16, padding 10), containing `HoverHandler { id: containerHover }` and a horizontal `Row` (`spacing: 10`) of `Repeater { model: root.workspaceWindows }`:
     - Each card (`width: 248`, `height: 184`, `radius: 12`, `color: Theme.surface`, border `cardHover.hovered ? Theme.highlight : Theme.accent`):
       - Top preview box (`width: 236`, `height: 136`, `radius: 8`, `color: Theme.background`, `clip: true`) containing:
         - `ScreencopyView { anchors.centerIn: parent; live: true; foreignToplevelIdentifier: modelData.foreign_toplevel_id || ""; constraintSize: Qt.size(236, 136) }`
         - Subtle app-id placeholder text when `!screencopy.hasContent`.
       - Bottom footer: elided `modelData.title` (`Theme.text`, 11 px) and `modelData.app_id` (`Theme.muted`, 10 px).
       - `MouseArea` `onClicked`: runs `Quickshell.execDetached(["sh", "-c", "exec \"$(command -v temactl || echo /home/sebastien/travaux/tema/target/release/temactl)\" focus-window " + modelData.id])` and emits `root.dismissed()`.
3. In `shell.qml`:
   - Add `Pill.WorkspacePreview`:
     ```qml
     Pill.WorkspacePreview {
         id: workspacePreview
         activeWorkspace: bar.hoveredWorkspace
         anchorX: bar.hoveredWorkspaceX
         windowsList: bar.windowsList
         onPanelHoveredChanged: bar.previewHovered = panelHovered
         onDismissed: bar.hoveredWorkspace = 0
     }
     ```
4. Sync `~/.config/quickshell/` to `macbook-m4-aurora:~/.config/quickshell/`.

### Done when

- `quickshell` loads with 0 QML errors on both desktop and `macbook-m4-aurora`.
- Hovering workspace `1` or `2` shows live GPU thumbnails of every window on that workspace (including inactive workspaces), clicking a card switches to that workspace and focuses the window, and moving the mouse away closes the popup cleanly with zero lingering capture sessions.
