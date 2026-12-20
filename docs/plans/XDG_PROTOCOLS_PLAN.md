# Five xdg staging protocols — implementation plan

## Goal

Implement in tema, as version 1 globals:

| Protocol | Interfaces | What tema does with it |
|---|---|---|
| `xdg-system-bell-v1` | `xdg_system_bell_v1` | IPC `bell` event |
| `xdg-toplevel-tag-v1` | `xdg_toplevel_tag_manager_v1` | tag + description on the window, in IPC |
| `xdg-toplevel-icon-v1` | `xdg_toplevel_icon_manager_v1`, `xdg_toplevel_icon_v1` | icon name + pixels on the window, in IPC, `temactl window-icon` |
| `xdg-session-management-v1` | `xdg_session_manager_v1`, `xdg_session_v1`, `xdg_toplevel_session_v1` | persist and restore workspace / output / floating geometry / fullscreen |
| `xdg-toplevel-drag-v1` | `xdg_toplevel_drag_manager_v1`, `xdg_toplevel_drag_v1` | a window follows a DnD drag; tiled windows reuse tema's tiled drag |

Each phase below is small, compiles on its own, ships with tests and leaves the
tree green. Do them **in order**, one commit per phase (phase 11 is two commits).
Every design choice is already made in this document. If something here turns
out to be wrong against the code, stop and report it rather than improvising.

Reference implementations (for behavior, not for code):

- jay `~/github/jay`: session management (`src/sm.rs`, `src/ifs/xdg_session_*`),
  icon (`src/ifs/wl_surface/xdg_surface/xdg_toplevel/xdg_toplevel_icon_*`),
  tag (`src/ifs/xdg_toplevel_tag_manager_v1.rs`), drag
  (`src/ifs/xdg_toplevel_drag_*.rs`). jay has **no** system bell and always
  sends `IMPLEMENTATION` errors; tema sends the protocol's own error codes.
- Hyprland `~/github/Hyprland`: only bell (`src/protocols/XDGBell.cpp`) and tag
  (`src/protocols/XDGTag.cpp`).
- Spec XMLs: `/usr/share/wayland-protocols/staging/<name>/<name>.xml`
  (wayland-protocols 1.49 on the host).

---

## Decisions (settled, do not revisit)

**General**
- Codegen reads the five XMLs from `/usr/share/wayland-protocols`. Nothing is
  vendored.
- Protocol errors always use the spec's enum codes, through
  `client.protocol_violation_disconnect(dispatcher, object_id, code as u32, msg)`
  (`src/clients.rs:874`). Never code `-1`, never `IMPLEMENTATION`.
- X windows are untouched. New `Toplevel` trait methods get defaults returning
  `None`; only `XdgToplevel` overrides them.

**Bell**
- A ring only emits an IPC `bell` event. No sound, no urgency, no config.
- Throttle: one event per `Option<WindowId>` per 100 ms.

**Tag**
- Tag and description are stored on `XdgToplevel` as `Option<String>` (an empty
  string from the client is stored as `None`), applied immediately (the spec does
  not double-buffer them), exposed in IPC `Window`. No window rules.

**Icon**
- `set_icon` is double-buffered: applied on the toplevel's next `wl_surface.commit`
  (spec; jay and Hyprland apply immediately, tema does not).
- Pixels are **copied** at `add_buffer` time. Accepted: wl_shm `ARGB8888` and
  `XRGB8888` (alpha forced to 0xff). Other shm formats are ignored with a debug
  log. Non-shm or non-square → `invalid_buffer`. `scale < 1` → `invalid_buffer`.
  Buffers larger than **256×256** are ignored (debug log); at most 16 pixmaps per
  icon (extras ignored). `no_buffer` is never raised (pixels are copied).
- `icon_size` events on bind: 16, 24, 32, 48, 64, 128, then `done`.
- Icon names are stored and exposed, never resolved by tema.
- IPC: `Window.icon` summary + a `window_icon` request returning base64 pixels.
  256×256 max keeps a reply ≈ 350 KB, under the IPC 1 MiB outgoing queue
  (`MAX_QUEUED`, `src/ipc/connection.rs:38`), which stays unchanged.

**Session management**
- File: `$XDG_STATE_HOME/tema/sessions.json`, fallback
  `$HOME/.local/state/tema/sessions.json`. If neither variable is set, session
  management is disabled (log a warning).
- Stored per toplevel: output connector name, workspace name, floating geometry
  (relative to the output origin) or `null` for tiled, fullscreen.
- A workspace is identified by `(output connector name, workspace name)`; names are
  only unique per output group.
- Restore: see phase 8 for the exact algorithm. Tiled windows go to their workspace
  and tile normally; their place in the tile tree is not remembered. tema never
  creates a workspace for a restore and never activates one.
- The store is always loaded at startup and the flush model always registered.
  `[session_management] enabled` (default `true`) only controls whether the
  `xdg_session_manager_v1` global is advertised. Config reload adds/withdraws it.
- A null or empty `session_id` means "new session". A non-empty unknown id also
  means "new session" (spec). `invalid_session_id` is therefore never raised
  (invalid UTF-8 is already rejected by the wire parser with `invalid_method`).
- A toplevel name that exists only in the store (previous run) is overwritten by
  `add_toplevel` instead of raising `name_in_use` (jay does the same; strict
  reading breaks apps that reuse names — wayland-protocols work item 317).
- Saves are debounced 5 s, plus a synchronous save at shutdown.

**Toplevel drag**
- Placement mirrors "as if `xdg_toplevel.move` ended" (spec):
  - **already tiled** window: picked up immediately as tema's tiled-drag preview;
    on drop inserted into the tile tree under the pointer; on cancel back to its
    old tile. Same workspace rules as today's tiled drag (it stays on its
    workspace even when dropped over another output — existing tests
    `src/seat.rs:5243`, `:5538`).
  - **already floating** window: follows the pointer at the client's offset; on
    drop stays where it is; on cancel returns to its start position. Workspace
    unchanged.
  - **new** window (unmapped when attached): floats and follows the pointer. On
    drop it is first moved to the active workspace of the output under the
    pointer, then: if the drag's source window (`start_drag` `origin` → root →
    window) was **floating** it stays floating there; otherwise (tiled, or no
    source window) it is inserted into that workspace's tile tree under the pointer.
    On cancel it is left as is (clients destroy it).
- "Drop" includes a button release over no accepting target (tema's
  `complete_drag_drop` cancel branch). Browsers tearing a tab onto the desktop end
  that way and keep the new window, so it must be placed like a drop. Only the
  other cancel paths count as cancel.
- Escape does **not** cancel a DnD in tema; nothing changes there.
- Session pause cancels the drag (today it replays button releases first, which
  turns into a drop — phase 9 fixes the order).

---

## What already exists (reuse, do not rebuild)

- Codegen: `src/protocol.rs` `gen()` (paths list ≈`:396-470`). Regenerate with
  `cargo test regenerate_protocol_generated -- --ignored` **on the host** (inside
  a toolbox the XMLs are under `/run/host/usr/share/...`).
- Stubs: `fake_obj!` in `src/wayland_objects/mod.rs`.
- Template for a global + object + tests: `zwp_idle_inhibit_manager_v1.rs`,
  `zwp_idle_inhibitor_v1.rs` (`Fixture`, `dispatch`, `closed` helpers).
- Globals: `Globals::initialize` (`src/globals.rs`). Dynamic add/withdraw:
  `src/udev.rs:815-830` and `:470-475` (`state.insert_global` /
  `state.remove_global` + `ClientManagerAction::RegistryGlobalAdded/Removed`).
- Manager handler touching a toplevel: `zxdg_decoration_manager_v1.rs:68-118`
  (`client.resolve_or_disconnect(toplevel, …)?`, then `try_ref` / `try_ref_mut` /
  `grab`). `try_ref*` panic if that object is currently grabbed — fine from a
  manager, never from inside the toplevel's own handler (use `self` there).
- `XdgToplevel`: struct `src/wayland_objects/xdg_surface.rs:756`, `window()`
  `:1104`, handlers from `:1640` (`Destroy` `:1651`, `SetTitle` `:1731`,
  `SetFullscreen` `:1866`), `on_client_disconnect` `:1915`, `send_initial_configure`
  `:1000`, `schedule_configure` `:955`, `send_interactive_resize_configure`.
  `XdgSurface::apply_commit_role_changes` `:377-416` runs after every accepted
  commit (initial and later) with the `XdgSurface` grabbed and the toplevel free.
  `XdgSurface::initial_commit_complete()` `:119`. Initial commit: `:449-494`.
- `wl_surface` commit: map/unmap `src/wayland_objects/wl_surface.rs:2615-2697`,
  `PostWlSurface` enum `:82` + `execute` `:98` (post-actions run with the surface
  ungrabbed).
- Windows: `src/window.rs` (`Toplevel` trait `:83`, `insert_window`,
  `destroy_window` `:144`, `toplevel(w)` `:169`, `toplevel_mut(w)` `:175`).
- Layout state (`src/state.rs`): `ManagedWindowState` `:581`,
  `RememberedFloatingState` `:600`, `fresh_managed_window` `:1391`,
  `take_window_floating_restore` `:1459`, `prepare_window_initial_layout` `:1486`,
  `assign_root_surface_to_workspace` `:1900`, `assign_window_to_workspace` `:1947`,
  `workspace_output_id` `:2018`, `workspace_is_active` `:2034`,
  `committed_root_geometry` `:2079`, `frame_insets` `:2386`,
  `set_window_floating` `:3228`, `float_window_for_drag` `:3297`,
  `retile_window_after_drag` `:3334`, `retile_root_surface_after_drag` `:3347`,
  `set_window_fullscreen` `:3352`, `restore_root_surface_floating_state` `:3564`
  (private), `raise_window` `:3835`, `active_output_id` `:3928`, `output_bounds`
  `:3954`, `active_workspace_for_output` `:1289`, `output_workspace_groups`.
  Usable bounds: `zwlr_layer_surface_v1::output_usable_bounds(state, output_id)`
  (`:1071`). Root geometry types: `src/root_geometry.rs:41`
  (`CommittedRootGeometry`: `root_pos`, `layout_rect_global`,
  `logical_window_local`, …).
- DnD: `wl_data_device::start_drag` `src/wayland_objects/wl_data_device.rs:220`,
  `set_selection` `:163`, `DragState` `src/state.rs:1049`, motion branches
  `src/seat.rs:1512` and `:1685`, drop `src/seat.rs:1572` →
  `complete_drag_drop` `:2170`, `finish_active_drag` `:1987`, `cancel_active_drag`
  `:2005`, `gate_for_session_lock` `:1705`, `quiesce_for_session_pause` `:1729`,
  `SeatState::remove_client` `:1033`, `clear_device_state` `:457`,
  `refresh_drag_focus` `src/input/focus.rs:655`, picking `src/input/pick.rs`
  (`scene_pick_at` `:18`, `pick_roots` `:86`, `surface_focus_pick_at` `:136`).
  `WlDataSource` `src/wayland_objects/wl_data_source.rs:24`, `SourceUse` `:17`,
  `clear_selection_source` `:191`.
- Tiled drag: `src/input/grab.rs` (`settle_pointer_interactive_grab` `:258`,
  `settle_tiled_drag` `:287`, `place_dragged_window` `:325`,
  `restore_tiled_drag_origin` `:347`, `tiled_drag_tracks_surface` `:363`,
  `start_tiled_drag` `:539`, `pickup_tiled_drag` `:584`,
  `preview_root_for_pointer` `:682`, `place_grabbed_root` `:746`,
  `begin_compositor_pointer_grab` `:877`), `ActiveGrab::MoveTiled`
  `src/input/types.rs:142`, `SeatState.tiled_drag_origin` `src/seat.rs:336`,
  tests `src/seat.rs:4755-5440`. `WorkspaceLayout::place_dragged_tiled_leaf`
  `src/tiling.rs:327` works for a window that is not in `window_leaves`.
- Shm: `WlBuffer` backing enum `src/wayland_objects/wl_buffer.rs:17-30`,
  `begin_capture_write` `:298` (validation order), `test_argb8888_shm` `:368`,
  `crate::drm::{ARGB8888, XRGB8888}`, `SharedMemory::bytes_at`
  (`wl_shm_pool.rs:228`).
- IPC: `src/ipc/proto.rs`, `snapshot.rs` (`focused_window` `:39`, `topic` `:27`),
  `server.rs` (`IpcServerAction` `:70`, `refresh` `:245`), `connection.rs`
  (`subscribe` `:202`, `handle_line` `:267`, `initial_topics` `:288`,
  `request_error` `:300`), `ipc::mark_dirty` (`src/ipc/mod.rs:18`). Capture records:
  `src/capture.rs` (`ToplevelRecord` `:115`, `map_window` `:2881`,
  `update_window_detail` `:2933`, `ToplevelInfo`/`toplevel_info` `:3099-3116`).
  `temactl`: `src/bin/temactl.rs` (`USAGE` `:19`, `parse_args` `:106`, `execute`
  `:149`, `format_focused_window` `:286`, `protocol_name` `:707`, test
  `subscribe_accepts_every_topic_name` `:919`).
- Runner: `Model` trait `src/runner.rs:916`, `add_model` `:633`, shutdown block
  `:661`. timerfd template: `src/scheduler/idle_scheduler.rs:131-168,201-223`.
- Config: `XwaylandConfig` / `XwaylandConfigFile` pattern
  (`src/config.rs:106`, `:543`, defaults `:897`, `:903`), `ConfigFile` `:225`,
  `RuntimeConfig` `:50`, `compile` ≈`:650`, `defaults_with_path` ≈`:697`,
  `reload_from_disk` `:1238`, `default_config_path` `:1777` (env fallback pattern).

---

## Phase 0 — Codegen and a nullable-string parser fix

**Goal:** generated types exist, everything compiles with stubs, and a null
`string` argument no longer aborts the compositor.

1. `src/protocol.rs` `gen()`: uncomment `xdg-session-management-v1.xml`,
   `xdg-system-bell-v1.xml`, `xdg-toplevel-icon-v1.xml`, `xdg-toplevel-tag-v1.xml`,
   `xdg-toplevel-drag-v1.xml` (all `staging/`). Keep the list order.
2. Regenerate `src/protocol_generated.rs` on the host.
3. `fake_obj!` in `src/wayland_objects/mod.rs`: add stubs
   `{ xdg_session_manager_v1, XdgSessionManagerV1 }`, `{ xdg_session_v1, XdgSessionV1 }`,
   `{ xdg_toplevel_session_v1, XdgToplevelSessionV1 }`,
   `{ xdg_system_bell_v1, XdgSystemBellV1 }`,
   `{ xdg_toplevel_icon_manager_v1, XdgToplevelIconManagerV1 }`,
   `{ xdg_toplevel_icon_v1, XdgToplevelIconV1 }`,
   `{ xdg_toplevel_tag_manager_v1, XdgToplevelTagManagerV1 }`,
   `{ xdg_toplevel_drag_manager_v1, XdgToplevelDragManagerV1 }`,
   `{ xdg_toplevel_drag_v1, XdgToplevelDragV1 }`. Delete the comment
   `// xdg-toplevel-drag not in protocol_generated`.
4. **Parser fix** in `Arguments::string` (`src/clients.rs:3850`). Today a null
   string (length word 0) computes `len - 1` and aborts in debug builds (wraps in
   release). `get_session(session_id)` is nullable, and so is the existing
   `wl_data_offer.accept(mime_type)`. Change it to:
   ```rust
   pub fn string(&mut self) -> Result<String, ParserError> {
       let len = self.uint()? as usize;
       if len == 0 {
           return Ok(String::new()); // null string; handlers treat "" as null
       }
       let nwords = len.next_multiple_of(4) / 4;
       let mut bytes = Vec::with_capacity(nwords * 4);
       for _ in 0..nwords {
           bytes.extend(u32::to_ne_bytes(self.pop()?));
       }
       if bytes[len - 1] != 0 || bytes[..len - 1].contains(&0) {
           return Err(ParserError::InvalidString);
       }
       bytes.truncate(len - 1);
       String::from_utf8(bytes).map_err(|_| ParserError::InvalidString)
   }
   ```
   The generator is **not** changed (every `string` stays `String`; nullable means
   `""`). `wl_data_offer.accept` already maps `""` to `None` (`wl_data_offer.rs:225`).
5. The test `arguments_string_rejects_invalid_utf8` (`src/clients.rs` ≈`:3980`)
   lacks `#[test]`; add the attribute. Add tests: null string → `""`; missing
   terminator → `InvalidString`; embedded NUL → `InvalidString`; normal string
   round trip with the writer `string()` at `:3670`.

**Done when:** `cargo build` and `cargo test` pass; the diff is only `protocol.rs`,
`protocol_generated.rs`, `wayland_objects/mod.rs`, `clients.rs`.

---

## Phase 1 — `xdg-system-bell-v1` + IPC `bell` event

### 1a. IPC (`src/ipc/`)

1. `proto.rs`:
   - `Topic::Bell` (serializes `"bell"`).
   - `Event::Bell { window: Option<u64> }` → `{"event":"bell","window":12}` /
     `{"event":"bell","window":null}`.
   - `PROTOCOL_VERSION` stays 1.
2. `snapshot.rs`: change `pub(crate) fn topic(snapshot, topic) -> proto::Event` to
   return `Option<proto::Event>`, `None` for `Topic::Bell`. Update both callers:
   `connection.rs` `subscribe` skips `None`; `server.rs` `refresh` never asks for
   `Bell` (`changed_topics` does not produce it) — use `expect` there with a
   message.
3. `server.rs`: add `IpcServerAction::Bell { window: Option<u64> }`, handled by:
   ```rust
   fn bell(&self, window: Option<u64>, dispatcher: &mut Dispatcher) {
       if self.subscribers.is_empty() { return; }
       let bytes: Rc<[u8]> = Rc::from(proto::encode_line(&proto::Event::Bell { window }));
       for (id, topics) in &self.subscribers {
           if topics.is_empty() || topics.contains(&proto::Topic::Bell) {
               dispatcher.dispatch_to(*id, IpcConnectionAction::Send(Rc::clone(&bytes)));
           }
       }
   }
   ```
   It does not touch `self.last` or `ipc_dirty`.
4. `src/ipc/mod.rs`:
   ```rust
   pub(crate) fn bell(state: &mut State, dispatcher: &mut Dispatcher, window: Option<WindowId>, now: Instant) {
       if !state.ipc_enabled { return; }
       if let Some(last) = state.bell_last.get(&window) {
           if now.saturating_duration_since(*last) < Duration::from_millis(100) { return; }
       }
       state.bell_last.insert(window, now);
       dispatcher.dispatch(IpcServerAction::Bell { window: window.map(WindowId::as_u64) });
   }
   ```
5. `State`: `pub(crate) bell_last: BTreeMap<Option<WindowId>, Instant>` next to
   `ipc_enabled` (`src/state.rs:1126`), initialized empty in `State::new`;
   `destroy_window` (`src/window.rs:144`) does `self.bell_last.remove(&Some(id));`.
6. `temactl`: add `Bell => "bell"` to `protocol_name` (`:707`), `bell` to the
   `TOPIC is …` line in `USAGE`, and `Bell` to `subscribe_accepts_every_topic_name`.

### 1b. Protocol object

New `src/wayland_objects/xdg_system_bell_v1.rs` (replace the stub):
- `XdgSystemBellV1Global` (version 1) → `XdgSystemBellV1 { id }`. Add
  `XdgSystemBellV1Global::new` to `Globals::initialize`.
- `Destroy` → `client.delete_id(...)`.
- `Ring { surface }`:
  - `surface` is the null id → `window = None`.
  - else `let surface = client.resolve_or_disconnect(surface, state, dispatcher)?;`
    `let root = state.root_surface_for_surface(surface).unwrap_or(surface);`
    `let window = state.window_for_root(root);` (popups/subsurfaces resolve to
    their toplevel; layer/cursor/role-less surfaces give `None`).
  - `crate::ipc::bell(state, dispatcher, window, Instant::now());`
  - No protocol error in any case.

### Tests

- Global advertised at version 1.
- `ring(null)` → `None`; toplevel surface → its window; subsurface → parent window;
  layer surface → `None`; unknown surface id → disconnect.
- Throttle: same key within 100 ms → one event; after 100 ms → two; distinct
  windows → two; `destroy_window` clears the entry.
- proto golden JSON for both `Event::Bell` forms; `"bell"` parses as `Topic::Bell`.
- `subscribe ["bell"]` writes `{"ok":"subscribed"}` and no other line.
- `IpcServerAction::Bell` reaches a `bell` subscriber and an all-topics
  subscriber, not a `focused_window`-only subscriber.

**Done when:** tests pass; `temactl subscribe bell` prints one line per ring from a
client that uses the protocol.

---

## Phase 2 — `xdg-toplevel-tag-v1`

### Capture/IPC plumbing (also used by phase 4)

1. `src/capture.rs` `ToplevelRecord` (`:115`): add
   `tag: Option<String>, description: Option<String>, icon: Option<IconSummary>`.
   Define in `capture.rs`:
   ```rust
   #[derive(Clone, Debug, PartialEq, Eq)]
   pub(crate) struct IconSummary { pub name: Option<String>, pub sizes: Vec<(u32, u32)> /* (size, scale) */ }
   ```
   (`icon` stays `None` until phase 4.)
2. `map_window` (`:2881`) seeds `tag` and `description` from
   `state.toplevel(window)` like it seeds title and app id.
3. New function:
   ```rust
   pub(crate) fn note_window_metadata(
       state: &mut State, dispatcher: &mut Dispatcher, window: WindowId,
       tag: Option<String>, description: Option<String>, icon: Option<IconSummary>,
   ) {
       let Some(key) = state.capture.by_window.get(&window).copied() else { return };
       let Some(record) = state.capture.toplevels.get_mut(&key) else { return };
       if record.closed { return; }
       if record.tag == tag && record.description == description && record.icon == icon { return; }
       record.tag = tag; record.description = description; record.icon = icon;
       crate::ipc::mark_dirty(state, dispatcher);
   }
   ```
   It sends nothing to foreign-toplevel clients.
4. `ToplevelInfo` (`:3099`): add `tag: Option<&'a str>, description: Option<&'a str>,
   icon: Option<&'a IconSummary>`; fill them in `toplevel_info`.

### Toplevel side

5. `Toplevel` trait (`src/window.rs:83`): add defaulted
   `fn tag(&self) -> Option<&str> { None }` and
   `fn description(&self) -> Option<&str> { None }`.
6. `XdgToplevel`: fields `tag: Option<String>`, `description: Option<String>`
   (initialized `None`); override the two trait methods; add
   `pub(crate) fn set_tag(&mut self, tag: Option<String>) -> bool` and
   `set_description(...)` returning whether the value changed; add
   `pub(crate) fn metadata(&self) -> (Option<String>, Option<String>, Option<IconSummary>)`
   (icon part returns `None` until phase 4).

### Protocol object

7. `src/wayland_objects/xdg_toplevel_tag_manager_v1.rs` (replace stub), global
   version 1 in `Globals::initialize`.
   - `Destroy` → `delete_id`. Values already set stay.
   - `SetToplevelTag { toplevel, tag }` / `SetToplevelDescription { toplevel, description }`:
     ```rust
     let toplevel = client.resolve_or_disconnect(toplevel, state, dispatcher)?;
     let value = (!tag.is_empty()).then_some(tag);
     let changed = toplevel.try_ref_mut(state).map(|t| t.set_tag(value)).unwrap_or(false);
     if changed {
         let t = toplevel.rref(state);
         let (window, (tag, description, icon)) = (t.window(), t.metadata());
         crate::capture::note_window_metadata(state, dispatcher, window, tag, description, icon);
     }
     ```
     No validation, no errors.

### IPC

8. `proto::Window` (`proto.rs:76`): append
   `pub tag: Option<String>, pub description: Option<String>` (missing fields parse
   as `None`). Update every `Window` literal: `proto.rs:224`, `temactl.rs:716`,
   `snapshot.rs:45`, and the golden JSON strings in `proto.rs` tests (`:300`, `:311`,
   `:336`, `:368`) — the new fields serialize last as `"tag":null,"description":null`.
9. `snapshot.rs` `focused_window`: fill from `info.tag` / `info.description`.
10. `temactl` `format_focused_window` (`:286`): print `tag: …` and
    `description: …` lines only when `Some`.

### Tests

- Tag set before first commit, then map → snapshot shows it (seeded by `map_window`).
- Tag change after map → `mark_dirty` dispatched, snapshot differs.
- Same tag twice → no `mark_dirty`. Empty string clears to `None`.
- Description independent of tag. Destroying the manager keeps values.
- Unknown toplevel id → disconnect.
- proto: JSON `Window` without the new fields parses.

**Done when:** `temactl focused-window` shows the tag of a client that sets one.

---

## Phase 3 — `xdg-toplevel-icon-v1`, protocol side

### Data model: new `src/toplevel_icon.rs` (add `mod toplevel_icon;` in `main.rs`)

```rust
#[derive(Debug)]
pub struct IconPixmap { pub size: u32, pub scale: u32, pub argb8888: Box<[u8]> } // premultiplied, stride = size*4, little-endian BGRA bytes
#[derive(Debug, Default)]
pub struct ToplevelIcon { pub name: Option<String>, pub pixmaps: Vec<IconPixmap> } // sorted by (size*scale, scale)
impl ToplevelIcon {
    pub fn is_empty(&self) -> bool { self.name.is_none() && self.pixmaps.is_empty() }
    pub fn summary(&self) -> crate::capture::IconSummary { /* name clone, (size, scale) of each pixmap */ }
    /// Exact `size*scale` match, else the smallest larger, else the largest smaller.
    /// Ties: the pixmap whose `scale` is closest to `scale`, then the smaller scale.
    pub fn best(&self, size: u32, scale: u32) -> Option<&IconPixmap>;
}
```

### Buffer copy: `impl WlBuffer` in `wl_buffer.rs`

```rust
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IconBufferError { Destroyed, NotShm, Format, NotSquare, Stride, Overflow }

pub(crate) fn copy_shm_square_argb(&self) -> Result<(u32, Vec<u8>), IconBufferError> {
    if self.destroyed { return Err(IconBufferError::Destroyed); }
    let BufferBacking::Shm { offset, width, height, stride, format, mem } = &self.backing
        else { return Err(IconBufferError::NotShm) };
    if format.drm != crate::drm::ARGB8888.drm && format.drm != crate::drm::XRGB8888.drm {
        return Err(IconBufferError::Format);
    }
    if *width == 0 || width != height { return Err(IconBufferError::NotSquare); }
    let row = width.checked_mul(4).ok_or(IconBufferError::Overflow)?;
    if *stride < row { return Err(IconBufferError::Stride); }
    let len = stride.checked_mul(*height).ok_or(IconBufferError::Overflow)?;
    let end = offset.checked_add(len).ok_or(IconBufferError::Overflow)?;
    if end > mem.len() { return Err(IconBufferError::Overflow); }
    let src = mem.bytes_at(*offset, len);
    let mut out = Vec::with_capacity(row * height);
    for y in 0..*height { let s = y * stride; out.extend_from_slice(&src[s..s + row]); }
    if format.drm == crate::drm::XRGB8888.drm {
        for px in out.chunks_exact_mut(4) { px[3] = 0xff; }
    }
    Ok((u32::try_from(*width).map_err(|_| IconBufferError::Overflow)?, out))
}
```

### Objects

1. `xdg_toplevel_icon_manager_v1.rs` (replace stub), global version 1 in
   `Globals::initialize`.
   - Bind: create the object, then send `icon_size` 16, 24, 32, 48, 64, 128 and `done`.
   - `Destroy` → `delete_id`.
   - `CreateIcon { id }` → `XdgToplevelIconV1 { id, icon: ToplevelIcon::default(), frozen: None }`.
   - `SetIcon { toplevel, icon }`:
     - `let toplevel = client.resolve_or_disconnect(toplevel, …)?;`
     - icon null id → `pending = None`; else resolve the icon (disconnect on unknown),
       call `icon_obj.freeze() -> Rc<ToplevelIcon>` (first call moves `icon` into an
       `Rc` stored in `frozen`; later calls clone it), and
       `pending = (!rc.is_empty()).then_some(rc)`.
     - `toplevel.try_ref_mut(state).unwrap().set_pending_icon(pending)` which stores
       `pending_icon = Some(pending)`.
2. `xdg_toplevel_icon_v1.rs` (replace stub):
   - `SetName { icon_name }`: frozen → `immutable` (2). Else
     `icon.name = (!icon_name.is_empty()).then_some(icon_name)`.
   - `AddBuffer { buffer, scale }`:
     - frozen → `immutable` (2).
     - `let buffer = client.resolve_or_disconnect(buffer, …)?;`
     - `scale < 1` → `invalid_buffer` (1).
     - `match buffer.rref(state).copy_shm_square_argb()`:
       `Err(NotShm | NotSquare)` → `invalid_buffer` (1);
       `Err(Format)` → `log::debug!` and return `Ok(())`;
       `Err(Destroyed | Stride | Overflow)` → `invalid_buffer` (1);
       `Ok((size, _))` with `size > 256` → `log::debug!`, return;
       `Ok((size, pixels))` → replace an existing `(size, scale)` pixmap or push if
       fewer than 16; re-sort.
     - Never send `wl_buffer.release`; never raise `no_buffer`.
   - `Destroy` → `delete_id` (toplevels keep their `Rc`).
3. `XdgToplevel`: fields `icon: Option<Rc<ToplevelIcon>>`,
   `pending_icon: Option<Option<Rc<ToplevelIcon>>>`. Methods:
   `set_pending_icon(Option<Rc<ToplevelIcon>>)`, and
   `apply_pending_icon(&mut self) -> bool` (moves `pending_icon` into `icon`,
   returns whether it was `Some`). `metadata()` now returns
   `self.icon.as_ref().map(|i| i.summary())` for the icon part.
   `Toplevel` trait: defaulted `fn icon(&self) -> Option<&Rc<ToplevelIcon>> { None }`,
   overridden by `XdgToplevel`. `map_window` seeds `record.icon` from it.
4. Apply on commit in `XdgSurface::apply_commit_role_changes`
   (`xdg_surface.rs:377`), right after the window-geometry block (≈`:395`); rename
   the `_dispatcher` parameter to `dispatcher`:
   ```rust
   if let RoleObject::Toplevel(id) = self.role_object {
       let applied = id.try_grab(state).and_then(|mut t| t.apply_pending_icon().then(|| (t.window(), t.metadata())));
       if let Some((window, (tag, description, icon))) = applied {
           crate::capture::note_window_metadata(state, dispatcher, window, tag, description, icon);
       }
   }
   ```
   (On the initial commit the window is not mapped yet, so `note_window_metadata`
   returns early and `map_window` seeds the record.)

### Tests

- Bind sends 6 × `icon_size` then `done`, in that order.
- `add_buffer`: non-square shm → `invalid_buffer`; dmabuf → `invalid_buffer`;
  `scale 0` → `invalid_buffer`; 512×512 → ignored, no error; 17th pixmap ignored.
- `set_name` / `add_buffer` after `set_icon` → `immutable`.
- `set_icon` not visible before the toplevel's commit, visible after.
- `set_icon(null)` and an empty icon both clear on commit.
- Destroying the icon object and the `wl_buffer` after `set_icon` keeps pixels.
- XRGB alpha forced to 0xff; same `(size, scale)` replaces.
- `best()`: exact, smallest larger, largest smaller, scale tie-break.

**Done when:** tests pass; a Qt 6.8+ app that sets an icon is not disconnected
(`WAYLAND_DEBUG=1`).

---

## Phase 4 — Icons over IPC + `temactl window-icon`

1. `proto.rs`:
   - Append to `Window`: `pub icon: Option<WindowIconInfo>` with
     `#[derive(…Serialize, Deserialize…)] pub struct WindowIconInfo { pub name: Option<String>, pub sizes: Vec<IconSize> }`
     and `pub struct IconSize { pub size: u32, pub scale: u32 }`. Update the same
     literals and golden strings as in phase 2 (`"icon":null`).
   - `Request::WindowIcon { id: u64, #[serde(default = "default_icon_size")] size: u32, #[serde(default = "one")] scale: u32 }`
     (defaults 32 and 1) → `{"request":"window_icon","id":12,"size":32,"scale":1}`.
   - `Response::WindowIcon(WindowIcon)` →
     `{"ok":{"window_icon":{"id":12,"name":"firefox","size":32,"scale":1,"format":"argb8888_premultiplied","data":"<base64>"}}}`
     with `pub struct WindowIcon { pub id: u64, pub name: Option<String>, pub size: Option<u32>, pub scale: Option<u32>, pub format: String, pub data: Option<String> }`.
     When the window has an icon with no pixmaps (name only) or no icon at all:
     `size`, `scale`, `data` are `null`, `name` is the name or `null`. `format` is
     always `"argb8888_premultiplied"` (bytes are little-endian B,G,R,A).
   - `pub fn base64_encode(&[u8]) -> String` and
     `pub fn base64_decode(&str) -> Result<Vec<u8>, ()>`: standard alphabet with
     `=` padding, std only.
2. `src/window.rs` `impl State`:
   ```rust
   pub(crate) fn window_from_ipc_id(&self, id: u64) -> Option<WindowId> {
       let w = WindowId(id);
       self.windows.contains_key(&w).then_some(w)
   }
   ```
3. `snapshot.rs`: `pub(crate) fn window_icon(state: &State, id: u64, size: u32, scale: u32) -> Result<proto::WindowIcon, String>`:
   `window_from_ipc_id` → `Err("no such window")`; `state.toplevel(window)` →
   `Err("no such window")` if `None`; then fill from `icon()` / `best(size, scale)`.
   (Safe: IPC runs as a model action, nothing is grabbed.)
   `focused_window` fills `Window.icon` from `info.icon`.
4. `connection.rs` `handle_line`: `Ok(Request::WindowIcon { id, size, scale })` →
   `match snapshot::window_icon(...) { Ok(icon) => Reply::Ok(Response::WindowIcon(icon)), Err(e) => Reply::Error(e) }`.
   Add `"window_icon"` to the `request_error` known-name list.
5. `temactl` (`USAGE`, `parse_args`, `execute`):
   - `temactl window-icon ID [--size N] [--scale S] [-o FILE] [-j]`. Flags parsed by a
     helper like `parse_waybar_flags`. `ID` is the `id` from `focused-window -j`.
   - Without `-o`: print `name: …`, `size: …`, `scale: …` (or `no pixels`).
     With `-j`: the JSON ok-value, like the other commands.
   - With `-o FILE`: decode base64, un-premultiply (`c = min(255, c*255/a)` for
     `a > 0`, else 0), reorder BGRA → RGBA, write a PNG: signature, `IHDR`
     (8-bit, color type 6), one `IDAT` holding a zlib stream (`0x78 0x01`, stored
     deflate blocks of ≤ 65535 bytes, each row prefixed by filter byte 0, Adler-32
     trailer), `IEND`; CRC-32 (poly 0xEDB88320) per chunk. All in `temactl.rs`, std
     only. No pixels → `temactl: window has no icon pixels`, exit 1.

### Tests

- base64 round trip for lengths 0–5 and a known vector (`"foobar"` → `"Zm9vYmFy"`).
- `window_icon`: unknown id → error; no icon → all `null`; name only; pixmap
  chosen by `best`.
- PNG: for 1×1 and 3×2 images, check signature, IHDR fields, chunk CRCs and the
  Adler-32 by re-computing them in the test.
- `parse_args` cases for `window-icon`.

**Done when:** `temactl window-icon $(temactl focused-window -j | jq .focused_window.id) -o /tmp/i.png`
opens in an image viewer for an app that sends icon buffers (`-j` prints the ok
value, `{"focused_window":{…}}`).

---

## Phase 5 — Session store (no Wayland)

New module directory `src/session_store/` (`mod.rs`, `model.rs`), `mod session_store;`
in `main.rs`.

### File format

```json
{
  "version": 1,
  "sessions": {
    "<64 hex chars>": {
      "created": 1762700000,
      "last_used": 1762700000,
      "toplevels": {
        "<name>": {
          "last_used": 1762700000,
          "output": "DP-1",
          "workspace": "2",
          "floating": { "x": 40, "y": 30, "width": 900, "height": 700,
                        "frame_x": 39, "frame_y": 29, "frame_width": 902, "frame_height": 702 },
          "fullscreen": false
        }
      }
    }
  }
}
```
- `floating.x/y`: `root_pos` minus the output origin. `width/height`: configure size
  (`project_configure_geometry(geometry).size`). `frame_*`: `layout_rect_global`
  minus the output origin. Together they rebuild a `RememberedFloatingState`.
- Times are Unix seconds (`SystemTime::now()`).
- Serde structs: `StoreFile { version: u32, sessions: BTreeMap<String, SessionRecord> }`,
  `SessionRecord { created: u64, last_used: u64, toplevels: BTreeMap<String, ToplevelRecord> }`,
  `ToplevelRecord { last_used: u64, output: Option<String>, workspace: Option<String>, floating: Option<FloatingRecord>, fullscreen: bool }`,
  `FloatingRecord { x, y, width, height, frame_x, frame_y, frame_width, frame_height: i32 }`.
  `#[serde(default)]` on every struct.

### API (`session_store/mod.rs`)

```rust
pub(crate) struct SessionStore { path: PathBuf, file: StoreFile, dirty: bool }
impl SessionStore {
    pub fn default_path() -> Option<PathBuf>;   // $XDG_STATE_HOME/tema/sessions.json, else $HOME/.local/state/tema/sessions.json, else None (copy the pattern of config::default_config_path)
    pub fn load(path: PathBuf) -> Self;         // missing → empty; unreadable/invalid JSON/version != 1 → log::warn, rename file to `sessions.json.corrupt`, empty
    pub fn new_session_id() -> String;          // 32 bytes from `rand::random::<[u8; 32]>()`, lowercase hex
    pub fn has_session(&self, id: &str) -> bool;
    pub fn touch_session(&mut self, id: &str, now: u64);           // create if missing (created = now), last_used = now
    pub fn remove_session(&mut self, id: &str);
    pub fn toplevel(&self, id: &str, name: &str) -> Option<&ToplevelRecord>;
    pub fn put_toplevel(&mut self, id: &str, name: &str, record: ToplevelRecord); // record.last_used set by caller
    pub fn remove_toplevel(&mut self, id: &str, name: &str);
    pub fn rename_toplevel(&mut self, id: &str, from: &str, to: &str); // moves record, overwrites `to`; no-op if `from` missing
    pub fn gc(&mut self, now: u64);
    pub fn is_dirty(&self) -> bool;
    pub fn save(&mut self, now: u64) -> io::Result<()>; // gc, create dir 0700, write `sessions.json.tmp` 0600, fsync, rename, dirty = false
}
```
Every mutating method sets `dirty = true` (also when nothing actually changed —
simpler; saving identical content is harmless).

GC: drop sessions with `last_used` older than 90 days; then keep the 256 most
recently used sessions; inside each session keep the 128 most recently used
toplevels.

### Flush model (`session_store/model.rs`)

```rust
pub(crate) struct SessionStoreModel { fd: TimerFd, read: Option<RingId>, armed: bool }
pub(crate) enum SessionStoreAction { Arm, Fired, Stop }
impl Model for SessionStoreModel {
    type Action = SessionStoreAction;
    const STOP: Option<Self::Action> = Some(SessionStoreAction::Stop);
    // START stays None
    fn process(&mut self, state: &mut State, action: SessionStoreAction, dispatcher: &mut Dispatcher) -> Result<()> {
        match action {
            Arm => if !self.armed {
                self.armed = true;
                self.fd.set(Expiration::OneShot(Duration::from_secs(5).into()), TimerSetTimeFlags::empty())?;
                if self.read.is_none() {
                    let id = RingId::fresh();
                    self.read = Some(id);
                    dispatcher.dispatch(IoUringAction::Read { id: Some(id), fd: self.fd.as_fd().as_raw_fd(), offset: 0, length: 8,
                        dispatch_to: Redispatcher::to::<SessionStoreModel>(|_| SessionStoreAction::Fired) });
                }
            },
            Fired => { self.read = None; if self.armed { self.armed = false; save_now(state); } }
            Stop => {
                self.armed = false;
                let _ = self.fd.unset();
                if let Some(id) = self.read.take() { dispatcher.dispatch(IoUringAction::Cancel { target: id }); }
                save_now(state);
            }
        }
        Ok(())
    }
}
```
(Mirror the exact timerfd/io_uring calls of `idle_scheduler.rs:131-168,201-223`.)

- `pub(crate) fn save_now(state: &mut State)`: if `state.session_store` is `Some` and
  dirty, `save(now)`; log a warning on error.
- `pub(crate) fn note_dirty(state: &State, dispatcher: &mut Dispatcher)`: if
  `state.session_store.as_ref().is_some_and(|s| s.is_dirty())`, dispatch
  `SessionStoreAction::Arm`.
- `State`: `pub(crate) session_store: Option<SessionStore>` initialized `None` in
  `State::new`.
- `main.rs`, after `State::new` (next to `state.ipc_enabled = …`):
  `state.session_store = SessionStore::default_path().map(SessionStore::load);`
  and, when `Some`, `runner.add_model(Box::new(SessionStoreModel::new()?))` with the
  other `add_model` calls. No `start`.
- `src/runner.rs` shutdown block (`:661`): first line inside `if !ingress_stopped`:
  `self.stop_loaded_singleton::<crate::session_store::model::SessionStoreModel>(&mut dispatcher);`
  so the final save happens before clients are disconnected.

### Tests (use `mktemp`)

- Save → load round trip; file mode `0600`; directory created.
- Missing file → empty; invalid JSON → empty + `.corrupt` exists; `version: 2` → same.
- GC: age limit, 256-session cap, 128-toplevel cap, LRU order.
- `rename_toplevel` overwrite and missing-source cases.
- `new_session_id` is 64 lowercase hex chars and differs between calls.
- Model: `Arm` twice dispatches one read; `Stop` saves a dirty store.

**Done when:** `cargo test session_store` passes; nothing calls the store yet
besides startup and shutdown.

---

## Phase 6 — Config switch for session management

1. `src/config.rs`, following the `[xwayland]` pattern:
   - `#[derive(Clone, Copy, Debug, PartialEq, Eq)] pub struct SessionManagementConfig { pub enabled: bool }`,
     `Default` → `enabled: true`.
   - `#[derive(Debug, Deserialize)] #[serde(default, deny_unknown_fields)] struct SessionManagementConfigFile { enabled: bool }`
     with `Default` from the runtime default.
   - `session_management: SessionManagementConfigFile` in `ConfigFile`;
     `pub session_management: SessionManagementConfig` in `RuntimeConfig`; fill it
     in `compile` and `defaults_with_path`.
2. `State`: `pub(crate) session_manager_global: Option<GlobalName>`.
3. `pub(crate) fn sync_session_manager_global(state: &mut State, dispatcher: &mut Dispatcher)`
   in `src/session.rs` (new file; `mod session;` in `main.rs`). It names
   `XdgSessionManagerV1Global`, which phase 7 creates, so in **this** phase write the
   function and its test against a private test-only `Global`, and add **no call
   site** yet. Phase 7 switches it to the real global and adds the call sites
   (step 4). Behavior:
   - want = `state.config.session_management.enabled && state.session_store.is_some()`.
   - want and none → `state.insert_global(XdgSessionManagerV1Global::new())`, store
     the name, dispatch `RegistryGlobalAdded { name, interface, version }`.
   - not want and some → `state.remove_global(name)`, dispatch
     `RegistryGlobalRemoved { name }`, clear the field.
4. (Done in phase 7.) Call it once in `main.rs` right after the store is loaded,
   and in `reload_from_disk` when `next.session_management != state.config.session_management`
   (compute the flag before `state.config = next`, call after
   `apply_general_settings`).
5. `config.toml.example`: after `[xwayland]`:
   ```toml
   # xdg-session-management: apps can ask tema to remember where their windows were.
   # Data lives in $XDG_STATE_HOME/tema/sessions.json. Disabling hides the protocol
   # from new clients; stored data is kept. Applies on reload.
   [session_management]
   enabled = true
   ```

### Tests

- Config parses with and without the section; unknown key rejected.
- `sync_session_manager_global` adds then withdraws (test-only global).

**Done when:** tests pass; nothing calls `sync_session_manager_global` yet, so no
client can bind the global.

---

## Phase 7 — Session management protocol objects

Point `sync_session_manager_global` at `XdgSessionManagerV1Global` and add its two
call sites (phase 6 step 4), so the global is advertised.

### Runtime state (`src/session.rs`, created in phase 6)

```rust
pub(crate) struct LiveSession {
    pub client: ClientId,
    pub object: Resolved<XdgSessionV1Id>,
    pub reason: SessionReason,                       // Launch | Recover | SessionRestore
    pub toplevels: BTreeMap<String, LiveToplevel>,   // by name
}
pub(crate) struct LiveToplevel { pub object: Resolved<XdgToplevelSessionV1Id>, pub window: WindowId }
// on State:
pub(crate) live_sessions: BTreeMap<String /*session id*/, LiveSession>,
```

Objects:
- `XdgSessionV1 { id, session_id: String, inert: bool }`.
- `XdgToplevelSessionV1 { id, session_id: String, name: String, toplevel: Option<Resolved<XdgToplevelId>>, inert: bool }`.
- `XdgToplevel` gains `session: Option<Resolved<XdgToplevelSessionV1Id>>` and
  `pending_session_restore: Option<(String /*session id*/, store::ToplevelRecord)>`.

"Make inert" = set `inert = true`, clear `toplevel` on the toplevel-session and the
toplevel's `session` field; the objects stay until the client destroys them (no
`delete_id`, same reasoning as `ZwpIdleInhibitorV1`). An inert object ignores
every request except `destroy` (and `remove` on a session, which then only deletes
the object).

Helper `fn sample_into_store(state: &mut State, session_id: &str, name: &str, window: WindowId)`
calls phase 8's `sample(state, window)` and `put_toplevel`. In this phase
`sample` returns a record with all fields `None`/`false` and is replaced in phase 8.

### `xdg_session_manager_v1`

- `Destroy` → `delete_id`; sessions unaffected.
- `GetSession { id, reason, session_id }`:
  1. `reason` not 1/2/3 → `invalid_reason` (3).
  2. `session_id` empty (null) → new id.
  3. else if `live_sessions[session_id]` exists:
     - same client → `in_use` (1);
     - other client → send `replaced` on the old `xdg_session_v1`, make it and all
       its toplevel sessions inert (sample each into the store first), remove the
       live entry; continue with step 4.
  4. if `store.has_session(session_id)` → reuse, send `restored` after creating the
     object; else new id from `new_session_id()` and send `created(new_id)`.
  5. `touch_session`, insert `LiveSession`, `note_dirty`.

### `xdg_session_v1`

- `Destroy`: if not inert, sample every live toplevel, make them inert, remove the
  live session. `delete_id`.
- `Remove`: if not inert, make toplevels inert, remove live session,
  `store.remove_session`. `delete_id`. `note_dirty`.
- `AddToplevel { id, toplevel, name }` / `RestoreToplevel { id, toplevel, name }`:
  1. `let toplevel = client.resolve_or_disconnect(toplevel, …)?;`
  2. Session inert → create an inert `XdgToplevelSessionV1`, return.
  3. `name` empty → `invalid_name` (3).
  4. `toplevel.rref(state).session.is_some()` → `already_added` (4).
  5. `name` in `live_sessions[sid].toplevels` → `name_in_use` (1).
  6. Restore only: the toplevel's xdg_surface `initial_commit_complete()` →
     `already_mapped` (2).
  7. Create the object, set `toplevel.session`, insert `LiveToplevel`.
  8. Restore with a stored record → `toplevel.pending_session_restore = Some((sid, record.clone()))`.
     Add (or restore with no record) → if the window is mapped, `sample_into_store`
     now; else nothing (sampled on map through the phase 8 hooks).
  9. `note_dirty`.
- `RemoveToplevel { name }`: if live, make that toplevel session inert and remove it
  from the live map; `store.remove_toplevel`; `note_dirty`. Unknown → no-op.

### `xdg_toplevel_session_v1`

- `Destroy`: if not inert, sample, remove from the live map, clear the toplevel's
  `session`. `delete_id`.
- `Rename { name }`: inert → ignore. `xdg_toplevel_session_v1` has no error enum,
  so its errors are `xdg_session_v1` codes sent on the **parent `xdg_session_v1`
  object** (store `parent: Resolved<XdgSessionV1Id>` on `XdgToplevelSessionV1`):
  empty name → `invalid_name` (3); same name → no-op; name live in the session →
  `name_in_use` (1). Otherwise `store.rename_toplevel`, re-key the live map, update
  `name`, `note_dirty`.

### Lifetimes

- `xdg_toplevel` `Destroy` (`xdg_surface.rs:1651`) and `on_client_disconnect`
  (`:1915`): before `state.destroy_window(self.window)`, if `self.session` is set,
  call `crate::session::toplevel_gone(state, client, self.session, self.window)`:
  sample, make the toplevel session inert, remove it from the live map. The
  toplevel is grabbed there, so `toplevel_gone` must not call `state.toplevel(window)`;
  `sample` only reads layout state (`managed_window_state`,
  `committed_root_geometry`, workspaces, outputs) — make sure it does.
- `XdgSessionV1::on_client_disconnect`: sample all its toplevels, remove the live
  session. `XdgToplevelSessionV1::on_client_disconnect`: nothing extra.

### Tests

- Every error: `invalid_reason`, `in_use`, `name_in_use` (add and rename),
  `already_mapped`, `invalid_name`, `already_added`.
- Null id → `created` with 64 hex chars; known id → `restored`; unknown id →
  `created` with a **different** id.
- Another client opening a live id → first object gets `replaced`, its toplevel
  sessions inert (requests ignored, no error).
- `remove` deletes the store entry; `destroy` keeps it.
- Config toggle withdraws and re-adds the global.

**Done when:** a test client can create, reopen and remove sessions; the JSON file
shows toplevel names 5 s later.

---

## Phase 8 — Session state capture and restore

### Capture: `pub(crate) fn sample(state: &State, window: WindowId) -> Option<ToplevelRecord>` in `src/session.rs`

- `workspace_id = state.managed_window_state(window)?.workspace_id`.
- `output_id = state.workspace_output_id(workspace_id)`; `output` = that output's
  `name`; `origin` = `state.output_bounds(output_id)` x/y (or `(0,0)` if none).
- `workspace` = `state.workspaces[workspace_id].name`.
- `fullscreen = state.window_is_fullscreen(window)`.
- `floating`:
  - mode `Floating` and not fullscreen: from `state.committed_root_geometry(root)`:
    `x,y = root_pos - origin`, `width,height = project_configure_geometry(g).size`,
    `frame_* = layout_rect_global - origin`.
  - mode `Floating` and fullscreen: from `managed.remembered_floating_state`
    (`root_pos`, `configure_size`, `layout_rect`), minus origin; `None` if absent.
  - mode `Tiled`: `None`.
- `last_used = now`.

### Hooks: `pub(crate) fn note_window_changed(state: &mut State, dispatcher: &mut Dispatcher)`

Re-samples **every** live toplevel (there are few) into the store and calls
`note_dirty`. Cheap enough; only memory changes until the timer fires. Call it from:
1. The `ClientManagerAction::WorkspaceStateChanged` handler, `src/clients.rs:490-497`,
   next to `ipc::mark_dirty`. Covers workspace moves, float/fullscreen toggles,
   map/unmap, workspace activation.
2. `settle_pointer_interactive_grab` (`src/input/grab.rs:258`), after
   `clear_pointer_interactive_grab()` — floating move/resize end dispatches no
   `WorkspaceStateChanged`.
Output hotplug (`State::move_workspace_to_group_output`, `src/state.rs:3482`) is
**not** hooked: it is followed by a `WorkspaceStateChanged`, which hook 1 catches.

### Restore, at the initial commit

In `xdg_surface.rs` initial-commit path (≈`:466`), **before**
`initial_root_geometry_for_surface`, with the `XdgSurface` grabbed and the toplevel
free:

```rust
let restore = id.try_ref_mut(state).and_then(|t| t.pending_session_restore.take()
    .map(|(sid, rec)| (t.window(), t.parent_window().is_some(), t.session, sid, rec)));
let restored = restore.and_then(|(window, has_parent, ts, sid, rec)|
    crate::session::apply_restore(state, window, has_parent, sid, &rec).then_some(ts)).flatten();
```

`pub(crate) fn apply_restore(state: &mut State, window, has_parent: bool, session_id: String, rec: &ToplevelRecord) -> bool`:

1. Child toplevel (`has_parent`) and `rec.floating.is_none() && !rec.fullscreen` →
   return `false`.
2. Saved output: `out = state.outputs.iter().find(|(_, o)| o.enabled && o.name == rec.output?)`.
3. Saved workspace: in `state.output_workspace_groups[out]`'s group, the workspace
   whose `name == rec.workspace`.
4. Reason (`live_sessions[session_id].reason`):
   - `Recover`: target = saved workspace if found.
   - `Launch` / `SessionRestore`: target = saved workspace if found **and**
     `state.workspace_is_active(ws)`.
   - Otherwise target = `state.active_workspace_for_output(out)` if `out` found.
   - Otherwise target = none (keep tema's placement).
5. If target is `Some(ws)` and differs: `state.assign_window_to_workspace(window, ws)`.
   Never activate it.
6. Floating (`rec.floating = Some(f)`):
   - `target_out = state.workspace_output_id(current workspace)`,
     `bounds = output_usable_bounds(state, target_out)` (fallback `output_bounds`).
   - If the saved output is that output: `root_pos = origin + (f.x, f.y)`,
     `layout_rect = origin + frame`. Else (different/missing output): center the
     frame in `bounds` and shift `root_pos` by the same delta.
   - Clamp: shift so at least 64×64 logical px of `layout_rect` stays inside
     `bounds` (apply the same shift to `root_pos`).
   - `state.managed_window_state_mut(window).unwrap().remembered_floating_state = Some(RememberedFloatingState { root_pos, configure_size: (f.width, f.height), layout_rect });`
   - `state.set_window_floating(window, true)` — this sets
     `restore_floating_state_on_next_configure`, positions the root via
     `restore_root_surface_floating_state`, and clears `awaiting_initial_layout`.
7. Fullscreen (`rec.fullscreen`): `state.set_window_fullscreen(window, true)` and
   `state.toplevel_mut(window).unwrap().set_requested_fullscreen(true)` (same as
   `zwlr_foreign_toplevel_handle_v1.rs:194-196`). Order: after step 6.
8. Return `true`.

Then, still before the configure:

- `prepare_window_initial_layout` (`src/state.rs:1486`): change the guard to
  `if (managed.mode != ManagedWindowMode::Tiled && !managed.fullscreen) || managed.mapped { return false; }`
  so a floating+fullscreen restore gets the fullscreen initial configure. Run the
  whole test suite: no Wayland window is floating before map today, and X windows
  do not use this path for their configure — confirm with the X tests.
- Floating initial configure: compute, before `id.grab(state)` (≈`:484`),
  ```rust
  let floating_restore = if initial_tiled_geometry.is_none() {
      id.try_ref(state).map(|t| t.window())
        .filter(|w| !state.window_is_fullscreen(*w))
        .and_then(|w| state.take_window_floating_restore(w))
  } else { None };
  ```
  and add a parameter `floating_restore: Option<RememberedFloatingState>` to
  `send_initial_configure`. In its `else` branch: `Some(r)` →
  `self.send_interactive_resize_configure(client, state, configure_bounds, xdg_surface, r.configure_size.0, r.configure_size.1, false, dispatcher)`;
  `None` → `schedule_configure` as today. Its only caller is
  `xdg_surface.rs:485`.
- If `restored` is `Some(ts)`: send `xdg_toplevel_session_v1.restored` on `ts`
  **before** `send_initial_configure` (spec: before the first configure).

### Tests

- Floating: store → reopen with `restore_toplevel` → event order is `restored`
  then `configure(w, h)`; after the first buffer the root is at the saved position.
- Tiled record: lands on the saved workspace when active, tiles; no position set.
- Saved workspace not active: `launch` → active workspace of the saved output;
  `recover` → the saved (hidden) workspace.
- Saved output missing → tema's normal workspace; floating frame centered.
- Clamp: saved position far outside the output → 64×64 px visible.
- Child toplevel with tiled record → no restore, no `restored`.
- Fullscreen record (tiled and floating) → initial configure has the Fullscreen
  state and the output size.
- `restore_toplevel` with an unknown name → no `restored`, normal placement.
- Sampling: move a floating window (interactive move) → store updated after the
  grab ends; toggle fullscreen → `fullscreen: true`; destroy → last state kept.

**Done when:** a test client reopens a floating window at the same place after
restarting the client and after restarting tema.

---

## Phase 9 — Toplevel drag: objects, DnD wiring, end reasons (no movement)

### Types (`src/input/toplevel_drag.rs`, new; export from `src/input/mod.rs`)

```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ToplevelDragEnd { Dropped, ReleasedWithoutTarget, Cancelled }

pub(crate) struct AttachedToplevel {
    pub toplevel: Resolved<XdgToplevelId>,
    pub window: WindowId,
    pub offset: (i32, i32),
    pub was_mapped_at_attach: bool,
    pub start_root_pos: Option<(i32, i32)>,          // floating windows: position at drag start
    pub tiled: Option<TiledDragSession>,             // phase 11
    pub tiled_origin: Option<ExtractedTiledLeaf>,    // phase 11
}
pub(crate) struct ToplevelDragState {
    pub drag: Resolved<XdgToplevelDragV1Id>,
    pub source: Resolved<WlDataSourceId>,
    pub source_window_floating: bool,                // decided at start_drag
    pub attached: Option<AttachedToplevel>,
}
```
`SeatState` (`src/seat.rs`): `pub(crate) toplevel_drag: Option<ToplevelDragState>`,
default `None`.

Objects:
- `WlDataSource`: field `toplevel_drag: Option<Resolved<XdgToplevelDragV1Id>>` with
  `toplevel_drag()` / `set_toplevel_drag()`.
- `XdgToplevelDragV1 { id, source: Option<Resolved<WlDataSourceId>>, pending: Option<(Resolved<XdgToplevelId>, (i32, i32))>, phase: DragObjPhase }`
  with `enum DragObjPhase { NotStarted, Active, Ended }`. `pending` holds the
  attachment before `start_drag`.
- `XdgToplevel`: field `toplevel_drag: Option<Resolved<XdgToplevelDragV1Id>>`.

### `xdg_toplevel_drag_manager_v1` (global v1 in `Globals::initialize`)

- `Destroy` → `delete_id`.
- `GetXdgToplevelDrag { id, data_source }`: resolve source; `used() != SourceUse::Unused`
  → `invalid_source` (0) on the manager; `toplevel_drag().is_some()` → `invalid_source`
  (0); else create the object (`NotStarted`) and `set_toplevel_drag`.

### `wl_data_device.set_selection` (`wl_data_device.rs:188-206`)

After resolving the source: if it has a toplevel drag →
`client.protocol_violation_disconnect(dispatcher, source.wayland_id().into(), wl_data_source::Error::InvalidSource as u32, "source is used for xdg_toplevel_drag")`.

### `xdg_toplevel_drag_v1`

- `Attach { toplevel, x_offset, y_offset }`:
  1. Resolve toplevel.
  2. `phase == Ended` → ignore.
  3. That toplevel's `toplevel_drag` is `Some(other)` with `other != this` →
     `toplevel_attached` (0).
  4. A currently attached toplevel (in `pending` if `NotStarted`, else in
     `state.seat.toplevel_drag.attached`) that still exists and is mapped →
     `toplevel_attached` (0). An unmapped or destroyed one is replaced (clear its
     `toplevel_drag`).
  5. Set `toplevel.toplevel_drag = Some(this)`. `NotStarted` → `pending = Some(...)`.
     `Active` → `crate::input::toplevel_drag::attach(state, dispatcher, toplevel, offset)`.
- `Destroy`: `phase == Active` → `ongoing_drag` (1). Else clear links on source and
  toplevel, `delete_id`.

### Start (`wl_data_device::start_drag`, after `set_active_drag` at `:278`)

If the source has a toplevel drag object: set it `Active`; compute
`source_window_floating` = `state.window_for_root(root of origin).is_some_and(|w| managed mode == Floating)`;
set `state.seat.toplevel_drag = Some(ToplevelDragState { …, attached: None })`;
then if `pending` is set, call `toplevel_drag::attach(...)`.

`toplevel_drag::attach` in this phase only records `AttachedToplevel` (window,
offset, `was_mapped_at_attach` = root has a committed buffer, `start_root_pos` =
current root position if mapped and floating). Movement comes in phase 10.

### End: `pub(crate) fn end(state, dispatcher, how: ToplevelDragEnd)`

Takes `state.seat.toplevel_drag`; if `None` return. Marks the object `Ended`.
Placement is a no-op in this phase (phases 10–12 fill it). Clears the toplevel's
`toplevel_drag` link. Call sites:
- `complete_drag_drop` (`src/seat.rs:2170`): success branch →
  `end(Dropped)` right after `set_active_drag_phase(DropSent)`; else branch →
  `end(ReleasedWithoutTarget)` **before** `cancel_active_drag`.
- `cancel_active_drag` (`:2005`) and `finish_active_drag` (`:1987`): `end(Cancelled)`
  at the top (no-op when already ended).
- `quiesce_for_session_pause` (`:1729`): move the existing
  `cancel_active_drag(state, dispatcher, None)` line to the top of the function,
  before the button replay, so a pause cancels instead of dropping. Add a test that
  a plain DnD gets `cancelled` (not `dnd_drop_performed`) on pause.
- `libinput.rs:435` (Stop): call `crate::input::toplevel_drag::end(state, dispatcher, ToplevelDragEnd::Cancelled)`
  before `clear_device_state`.
- `SeatState::remove_client` (`:1033`): if `toplevel_drag`'s source or attached
  toplevel belongs to the removed client, set `toplevel_drag = None` (no placement;
  the windows are going away).

### Detach on unmap / destroy

- `wl_surface.rs:2694` (`if !is_mapped` block): if
  `crate::input::toplevel_drag::tracks_root(state, resolved_surface)`, dispatch new
  `PostWlSurface::DetachToplevelDrag { root }`, whose `execute` calls
  `toplevel_drag::detach(state, dispatcher, root)`: clear `attached` (phase 11 adds:
  settle a tiled session as cancel first) and the toplevel's `toplevel_drag`.
- `xdg_surface.rs` `Destroy` (`:1651`) and `on_client_disconnect` (`:1915`): if
  `self.toplevel_drag` is set, clear `state.seat.toplevel_drag.attached` when it is
  this toplevel (do not touch `self` through `state`).
- Data source destroy goes through `clear_selection_source` → `cancel_active_drag`
  → `end(Cancelled)`; also clear the drag object's `source`.

### Tests

- Errors: `invalid_source` (used source, second drag object), selection misuse,
  `toplevel_attached` (other drag; mapped previous attachment), `ongoing_drag`.
- Attach after drop → ignored. Destroy after `cancelled` → fine.
- End reasons: drop on accepting target → `Dropped`; release over nothing →
  `ReleasedWithoutTarget`; new `start_drag` / source destroy / lock → `Cancelled`;
  pause → `Cancelled` and the source sees `cancelled`.
- Unmap detaches; toplevel destroy mid-drag keeps the DnD running.

**Done when:** a browser using the protocol is not disconnected when tearing a tab.

---

## Phase 10 — Toplevel drag: floating and new windows follow the pointer

### Placement math

```rust
fn root_for_pointer(state: &State, root: Resolved<WlSurfaceId>, pointer: (f64, f64), offset: (i32, i32)) -> Option<(i32, i32)> {
    let g = state.committed_root_geometry(root)?;
    let (wx, wy) = g.logical_window_local.map(|r| (r.x, r.y)).unwrap_or((0, 0));
    Some(((pointer.0 - offset.0 as f64).round() as i32 - wx,
          (pointer.1 - offset.1 as f64).round() as i32 - wy))
}
```
Frame insets sit outside the window geometry and do not change `root_pos`.

Placing: make `place_grabbed_root` (`grab.rs:746`) `pub(crate)` and change it to
return `bool` (false when `try_grab` fails) instead of calling
`abort_pointer_interactive_grab`; its existing caller aborts on `false`.

### Attach / start

`toplevel_drag::attach` additionally:
- window mapped and **tiled** → phase 11 (in this phase: treat like floating —
  replaced in phase 11).
- window mapped and floating → `state.raise_window(window)`, then place at
  `root_for_pointer`.
- window not mapped → `state.set_window_floating(window, true)` (gives a 0×0
  initial configure: the client picks its size, `prepare_window_initial_layout`
  returns false for floating). If the initial commit already happened, nothing
  else is needed; the map hook places it.

### Map hook

`wl_surface.rs` map branch (≈`:2648`, after `FocusNewToplevel` post-action): if
`toplevel_drag::tracks_root(state, resolved_surface)`, dispatch
`PostWlSurface::ToplevelDragMapped { root }` → `toplevel_drag::on_mapped`: raise and
place at `root_for_pointer`.

### Motion

`src/seat.rs:1512` and `:1685`: inside the `if … refresh_drag_focus(...)` branch is
too late (the pick must see the moved window). Insert **before** the
`refresh_drag_focus` call, guarded the same way:
```rust
if !state.session_lock.input_gated() {
    crate::input::toplevel_drag::motion(state, dispatcher);
}
```
`motion` does nothing without an attached mapped window; for floating/new windows
it calls `place_grabbed_root(root_for_pointer(...))`.

### Not a drop target

`src/input/pick.rs`: add
`pub(crate) fn surface_focus_pick_at_excluding(state: &State, pos: (f64, f64), excluded: Option<Resolved<WlSurfaceId>>) -> Option<SurfaceFocusPick>`
and `scene_pick_at_excluding`, filtering `root_surface != excluded` in both root
iterators of `scene_pick_at` (`:28`, `:37-45`); the old functions call the new ones
with `None`. `refresh_drag_focus` (`focus.rs:668`) uses
`surface_focus_pick_at_excluding(state, pos, toplevel_drag::dragged_root(state))`.

### End (floating and new windows)

- `Dropped` / `ReleasedWithoutTarget`: floating window stays; new window: phase 12
  (in this phase it stays floating).
- `Cancelled`: `start_root_pos = Some(p)` → `place_grabbed_root(p)`; new window → as is.
- No workspace change for an already-mapped window.
- During the drag, no other code path sends size configures to a floating window,
  so nothing to suppress.

### Tests

- Floating window follows motion with offset, with and without
  `set_window_geometry`, with border size 0 and 3.
- New window: initial configure 0×0; maps under the pointer at the offset; on top.
- Dragged window is never the drag target though topmost.
- Cancel restores a floating window; drop keeps it.

**Done when:** a torn-out browser tab follows the pointer and stays where dropped
(tiled cases in phases 11–12).

---

## Phase 11 — Toplevel drag: tiled windows use the tiled-drag preview

### Commit 1: refactor, no behavior change

In `src/input/grab.rs` (keep it there):
```rust
#[derive(Clone, Copy, Debug)]
pub(crate) struct TiledDragSession {
    pub window: WindowId, pub root_surface: Resolved<WlSurfaceId>,
    pub size_constraints: InteractiveSizeConstraints, pub decoration_mode: ToplevelDecorationMode,
    pub origin_pointer: (f64, f64), pub threshold: i32, pub picked_up: bool,
    pub grab_pointer: (f64, f64), pub grab_geometry: WindowTargetGeometry,
    pub preview_size: (i32, i32), pub frame_from_root: (i32, i32),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TiledDragEnd { Drop, Cancel }

pub(crate) fn tiled_drag_session_new(state: &State, window: WindowId, root_surface: Resolved<WlSurfaceId>,
    size_constraints: InteractiveSizeConstraints, decoration_mode: ToplevelDecorationMode,
    grab_geometry: WindowTargetGeometry, threshold: i32) -> TiledDragSession;
/// Ok(origin) after pickup. Err(()) → the owner must abort.
pub(crate) fn tiled_drag_pickup(state: &mut State, dispatcher: &mut Dispatcher,
    session: &mut TiledDragSession) -> Result<Option<ExtractedTiledLeaf>, ()>;
/// Threshold check, pickup, or preview placement (`preview_root_for_pointer` + `place_grabbed_root`).
pub(crate) fn tiled_drag_motion(state: &mut State, dispatcher: &mut Dispatcher,
    session: &mut TiledDragSession, origin: &mut Option<ExtractedTiledLeaf>) -> Result<(), ()>;
/// Body of today's `settle_tiled_drag`. Never touches the compositor pointer grab.
pub(crate) fn tiled_drag_settle(state: &mut State, dispatcher: &mut Dispatcher,
    session: TiledDragSession, origin: Option<ExtractedTiledLeaf>, end: TiledDragEnd);
```
- `ActiveGrab::MoveTiled(TiledDragSession)` (`types.rs:142`); `ActiveGrab` stays `Copy`.
- `state.seat.tiled_drag_origin` stays the origin store for the interactive grab.
- `start_tiled_drag`, `apply_pointer_interactive_grab` (MoveTiled arms),
  `pickup_tiled_drag`, `settle_pointer_interactive_grab` become thin wrappers that
  own `begin/end_compositor_pointer_grab` and abort on `Err`.
- All tests in `src/seat.rs:4755-5440` and the tiled-drag tests in `grab.rs` pass
  unchanged (update only pattern matches on `MoveTiled { .. }` →
  `MoveTiled(session)` in tests).

### Commit 2: use it from toplevel drag

- `toplevel_drag::attach` for a mapped **tiled** window (`state.window_is_tiled(window)`):
  ```rust
  let geometry = crate::root_geometry::project_window_target_geometry(state.committed_root_geometry(root)?, None);
  let t = state.toplevel(window)?;
  let mut s = tiled_drag_session_new(state, window, root, t.size_constraints(), t.decoration_mode(), geometry, 0);
  ```
  then `tiled_drag_pickup` immediately (threshold ignored); store `s` and the
  returned origin in `AttachedToplevel.tiled` / `tiled_origin`. On `Err`, leave
  `tiled = None` and treat the window as not attached (log debug).
  Read the size constraints and decoration mode through `state.toplevel(window)`
  — `attach` runs from the drag object's handler or from `start_drag`, where the
  toplevel is not grabbed.
- Never call `begin_compositor_pointer_grab`, `end_compositor_pointer_grab`,
  `prepare_window_for_pointer_grab`, `abort_pointer_interactive_grab` or
  `finish_pointer_interactive_grab` from toplevel drag: they send pointer
  enter/leave and change the cursor during a DnD.
- `motion`: `tiled = Some(s)` → `tiled_drag_motion(state, d, &mut s, &mut origin)`
  (the preview is centered on the pointer; the client offset is ignored here);
  `Err` → settle as `Cancel` and clear `tiled`.
- `end`: `Dropped` / `ReleasedWithoutTarget` → `tiled_drag_settle(.., Drop)`;
  `Cancelled` → `tiled_drag_settle(.., Cancel)`.
- `detach` (unmap): tiled session → `tiled_drag_settle(.., Cancel)` first (it only
  retiles when unmapped).
- `tiled_drag_tracks_surface` (`grab.rs:363`) also returns true for
  `state.seat.toplevel_drag.attached.tiled` with that root; the existing
  `PostWlSurface::CancelTiledDrag` then must not abort the interactive grab for
  that case — make `CancelTiledDrag` only act on the interactive grab, and rely on
  `DetachToplevelDrag` for toplevel drags (both are dispatched; each handles its own).

### Tests

- Tiled window attached at drag start: picked up immediately (no threshold), floats
  as the scaled preview, centered on the pointer.
- Drop over a tile → split by `precise_mouse_move` rules; release over nothing →
  same as drop; cancel (lock) → old split restored.
- Unmap mid-drag → no restore into the tree, no panic.
- Cursor image and pointer focus unchanged by the toplevel drag.

**Done when:** dragging a tiled browser window by a tab behaves like a mod+drag of
that window.

---

## Phase 12 — Toplevel drag: "follow the source window" for new windows

At `end(Dropped | ReleasedWithoutTarget)` for an attached window with
`was_mapped_at_attach == false` that is mapped now:

1. `let out = state.output_at_point(px.round() as i32, py.round() as i32).or(state.active_output_id())`,
   `let ws = state.active_workspace_for_output(out?)` (no output → skip steps 1–3).
   If `ws` differs from the window's workspace: `state.assign_window_to_workspace(window, ws)`.
2. `source_window_floating == true` → stays floating (already positioned). Dispatch
   `WorkspaceStateChanged`.
3. Otherwise:
   ```rust
   let (px, py) = state.seat.pointer_pos;
   let precise = state.config.tiling.drag.precise_mouse_move;
   let ratio = state.config.tiling.drag.split_ratio.get();
   let placed = state.workspaces.try_get_mut(ws)
       .is_some_and(|w| w.layout.place_dragged_tiled_leaf(window, px, py, precise, ratio));
   state.retile_window_after_drag(window); // tiles it; if not placed, insert_tiled puts it next to the focused leaf
   dispatcher.dispatch(ClientManagerAction::WorkspaceStateChanged);
   ```
   (`place_dragged_tiled_leaf` returns false on a workspace with no tiles; then
   `retile_window_after_drag` makes it the root tile.) The next layout configure
   gives it the tile size.
4. `Cancelled` → nothing (the client destroys or keeps it; it stays floating).

### Tests

- Source tiled → new window tiled at the pointer's split; workspace = active
  workspace of the pointer's output.
- Source floating → new window floating at the drop point.
- No source window → tiled.
- Empty target workspace → new window becomes the only tile.
- Client destroys the new window mid-drag (re-dock) → no placement, no panic.

**Done when:** tearing a tab out of a tiled browser tiles the new window where it
was dropped; from a floating browser it floats.

---

## Phase 13 — Documentation

1. `ARCHITECTURE.md`: new section "27. xdg staging protocols", one subsection per
   protocol in the house style (short declarative sentences: what is stored where,
   lifetimes, error cases, a "Manual check" list). In §26 (IPC) mention the `bell`
   topic, the `window_icon` request and the new `Window` fields.
2. `config.toml.example`: already has `[session_management]` (phase 6); check the
   comment matches the shipped behavior.
3. `README.md`: list the five protocols if it lists supported protocols.

**Done when:** docs match the code; no code changes.

---

## Out of scope / later

- Window rules on tag / description / app id.
- Drawing icons; icon-theme lookup in the compositor.
- Bell sound or urgency.
- An IPC request listing all windows.
- Remembering tile positions for session restore.
- Session management for X windows.
- Cancelling a DnD with Escape.
