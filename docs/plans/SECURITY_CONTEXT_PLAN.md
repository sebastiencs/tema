# security-context-v1 — implementation plan

## Goal

Implement in tema, as a version 1 global, `security-context-v1`
(`/usr/share/wayland-protocols/staging/security-context/security-context-v1.xml`):

| Interface | What tema does with it |
|---|---|
| `wp_security_context_manager_v1` | a sandbox engine (Flatpak) hands tema a listening socket + a close fd |
| `wp_security_context_v1` | carries `sandbox_engine` / `app_id` / `instance_id`; on `commit` tema starts accepting on the socket |

Every client accepted on such a socket is **sandboxed**: it carries the metadata,
and a fixed list of privileged globals is hidden from it (never advertised,
binding them is a protocol error). The metadata is shown in IPC and `temactl`.

Prerequisite: `PROTOCOLS_PLAN.md` Phase 0 is done (generated types
`wp_security_context_manager_v1::*`, `wp_security_context_v1::*`,
`WpSecurityContextManagerV1Id`, `WpSecurityContextV1Id` exist, and the two
`fake_obj!` stubs `{ wp_security_context_manager_v1, WpSecurityContextManagerV1 }`,
`{ wp_security_context_v1, WpSecurityContextV1 }` are in `src/wayland_objects/mod.rs`).

**Open questions:** for every "DEFAULT — awaiting answer Qn" below, implement
the DEFAULT exactly as written. Do not wait for answers; a later plan revision
will say if a default changed.

Each phase compiles on its own, ships with tests, and leaves `cargo build` and
`cargo test` green. One commit per phase, in order. Every design choice is made
below. If something here is wrong against the code, stop and report instead of
improvising. Line numbers are from commit `87edeac`; search the named symbol.

Reference implementations (behavior only, not code):
- wlroots `~/github/wlroots/types/wlr_security_context_v1.c` (fd validation,
  commit, close-fd handling, error codes).
- sway `~/github/sway/sway/server.c:98-150` (`is_privileged` / `filter_global`:
  the list of globals hidden from sandboxed clients).
- jay `~/github/jay/src/security_context_acceptor.rs`,
  `src/ifs/wp_security_context_v1.rs` (acceptor lifetime, close-fd poll).

---

## Decisions (settled, do not revisit)

**Protocol behavior**
- Global `wp_security_context_manager_v1`, version 1, always advertised to
  non-sandboxed clients (no config switch).
- `create_listener(id, listen_fd, close_fd)` validates `listen_fd` **at that
  request** (like wlroots): it must be a socket (`fstat` → `S_IFSOCK`), of family
  `AF_UNIX` (`getsockopt(SO_DOMAIN)`), and listening (`getsockopt(SO_ACCEPTCONN)`
  ≠ 0). Any failure → `wp_security_context_manager_v1.error.invalid_listen_fd`
  (code 1) on the **manager** object, client disconnected. `AF_UNIX` is a tema
  addition (wlroots does not check it): a TCP listener would let network peers
  become Wayland clients, and `SO_PEERCRED` only works on unix sockets.
  `close_fd` is not validated.
- If the client that sends `create_listener` is itself sandboxed →
  `wp_security_context_manager_v1.error.nested` (code 2) on the manager, raised
  **at `create_listener`** (wlroots raises it at `commit`; tema differs on
  purpose: it fails before any fd is kept). This is defense in depth: a
  sandboxed client never sees the manager global (it is not on the allow list), and
  binding a hidden global already disconnects it.
- `set_sandbox_engine` / `set_app_id` / `set_instance_id`: each may be called
  once. Second call of the same request → `already_set` (code 2). The string is
  stored **as given**. A null string and `""` both arrive as `""` from
  `Arguments::string` and are both stored as `Some(String::new())` (they count
  as "set").
  `invalid_metadata` (code 3) is **never** sent (tema does no engine-specific
  validation).
- `commit`: the context's fds are handed to the `ClientManager`, which starts
  accepting. Any request other than `destroy` after `commit` → `already_used`
  (code 1), including a second `commit`. A commit with no metadata set is
  allowed (all three fields `None`).
- `destroy` before `commit`: the object and both fds are dropped (closed).
  `destroy` after `commit`: only the object goes away; the listener keeps
  running. The same holds when the creating client disconnects (spec: "must
  continue to accept connections … when the Wayland client which created the
  security context disconnects").

**Listener lifetime**
- A listener stops when `close_fd` reports **any** poll completion, or when
  `accept` on `listen_fd` fails with `EBADF`, `EINVAL`, `ENOTSOCK` or
  `EOPNOTSUPP`. `EMFILE` / `ENFILE` **pause** the listener (see limits below).
  Other accept errors (for example `ECONNABORTED`) are logged and the accept is
  re-armed, the same as the main socket.
  - The close poll reuses tema's existing `IoUringAction::Poll` (multishot,
    `POLLIN`). `PollCompleted` carries no event mask, so **every completion is
    treated as hangup**.
  - Flatpak passes the **write end** of a pipe as `close_fd`. A pipe write end
    never reports `POLLIN`; the poll completes (with `POLLERR`, always reported)
    once every reader of the pipe is gone, i.e. when the sandbox exits. That is
    the intended case.
  - A `close_fd` that can become readable (socket, eventfd, pipe read end,
    regular file) stops the listener at its first readable event (a regular
    file: immediately). This is accepted, and differs from wlroots and jay, which
    only react to hangup/error.
- Stopping a listener: stop accepting, cancel its pending accept, remove its
  close poll. **Clients already accepted on it stay connected** and stay
  sandboxed.
- The listener's two fds are kept open by `Rc<OwnedFd>` clones captured in the
  io_uring callbacks, so normally a fd is not closed while an op that names it
  may still be submitted; the fds close when the last op referencing them
  completes or is cancelled (or at shutdown `Drain`). Known pre-existing
  limitation, not fixed here: if the kernel ends the multishot close poll on its
  own (a completion without `IORING_CQE_F_MORE`), the io_uring model still keeps
  the op in `pending` (`model.rs:510-514`) and the fd stays open until the
  `PollRemove` this plan sends on the first completion; nothing else relies on
  it.
- An accepted fd whose completion io_uring ignores (cancelled accept that raced
  with success, or a completion during `Drain`) is closed by the io_uring model
  (Phase 2 step 0). Before this plan it leaked; this also fixes the main socket.
- Limits:
  - At most **128** live listeners in the whole compositor
    (`MAX_SECURITY_LISTENERS`). A `commit` beyond that logs a warning and drops
    the fds (the sandbox sees connection refused). No protocol error.
  - At most **256** live clients per listener
    (`MAX_CLIENTS_PER_SECURITY_LISTENER`). At the cap the listener is **paused**:
    its accept is not re-armed; pending connections wait in the socket backlog.
  - `EMFILE` / `ENFILE` from accept also pause the listener instead of
    re-arming (re-arming would spin).
  - Every client close (any client, sandboxed or not, since it frees an fd)
    un-pauses every paused listener that is below its client cap and re-arms its
    accept.
- Flatpak listens with a backlog of 1; that is fine (tema accepts one at a time
  and re-arms immediately).
- Compositor shutdown (`ClientManager::stop`) stops every listener before the
  clients are closed.

**Sandboxed clients — global visibility**
- A client is sandboxed iff it was accepted on a security-context listener. It
  holds `Rc<SecurityContextMetadata>` for its whole life.
- Visibility is an **allow list** keyed by interface name
  (`SANDBOX_ALLOWED_INTERFACES` in the new `src/security_context.rs`), modelled
  on Hyprland's `isGlobalPrivileged` whitelist
  (`~/github/Hyprland/src/managers/ProtocolManager.cpp` ≈`:351-405`). A
  sandboxed client sees a global **only if** its interface name is on the list.
  Every other global — including any global added in the future — is hidden:
  the policy **fails closed**. (User decision; settles former Q1/Q2.)
- **Rule for future protocol work:** a new global is hidden from sandboxed
  clients until its interface name is added to `SANDBOX_ALLOWED_INTERFACES`
  (and to the table below). Every plan that adds an app-facing global must say
  whether it goes on the list.
- The list is **not configurable**.
- Classification of every global tema advertises today, plus the six from
  `PROTOCOLS_PLAN.md` (H = in Hyprland's whitelist):

  | Interface | Sandboxed | Reason |
  |---|---|---|
  | `wl_compositor` | allowed | core (H) |
  | `wl_subcompositor` | allowed | core (H) |
  | `wl_shm` | allowed | core (H) |
  | `wl_seat` | allowed | core (H) |
  | `wl_output` | allowed | core (H, dynamic) |
  | `wl_data_device_manager` | allowed | clipboard (H) |
  | `wl_fixes` | allowed | core |
  | `xdg_wm_base` | allowed | shell (H) |
  | `zxdg_decoration_manager_v1` | allowed | decorations (H) |
  | `zxdg_output_manager_v1` | allowed | geometry (see below) |
  | `xdg_activation_v1` | allowed | focus (H) |
  | `xdg_system_bell_v1` | allowed | cosmetic (H) |
  | `xdg_toplevel_tag_manager_v1` | allowed | cosmetic (H) |
  | `xdg_toplevel_icon_manager_v1` | allowed | cosmetic |
  | `xdg_toplevel_drag_manager_v1` | allowed | tabs |
  | `xdg_session_manager_v1` | allowed | restore |
  | `zwp_linux_dmabuf_v1` | allowed | buffers (H) |
  | `wp_linux_drm_syncobj_manager_v1` | allowed | sync (H, dynamic) |
  | `wp_presentation` | allowed | timing (H) |
  | `wp_viewporter` | allowed | scaling (H) |
  | `wp_fractional_scale_manager_v1` | allowed | scaling (H) |
  | `wp_alpha_modifier_v1` | allowed | rendering (H) |
  | `wp_color_manager_v1` | allowed | color (H) |
  | `wp_color_representation_manager_v1` | allowed | color |
  | `wp_tearing_control_manager_v1` | allowed | games (H) |
  | `ext_background_effect_manager_v1` | allowed | blur (H) |
  | `zwp_primary_selection_device_manager_v1` | allowed | clipboard (H) |
  | `wp_cursor_shape_manager_v1` | allowed | cursor (H) |
  | `zwp_relative_pointer_manager_v1` | allowed | games (H) |
  | `zwp_pointer_constraints_v1` | allowed | games (H) |
  | `zwp_text_input_manager_v3` | allowed | IME (H) |
  | `zwp_idle_inhibit_manager_v1` | allowed | video (H) |
  | `zwp_pointer_gestures_v1` (new) | allowed | touchpad (H) |
  | `zwp_keyboard_shortcuts_inhibit_manager_v1` (new) | allowed | VMs (H; user decision) |
  | `wp_fifo_manager_v1` (new) | allowed | vsync (H) |
  | `wp_commit_timing_manager_v1` (new) | allowed | timing (H) |
  | `xdg_wm_dialog_v1` (new) | allowed | dialogs (H) |
  | `wp_security_context_manager_v1` (new) | hidden | nesting |
  | `ext_idle_notifier_v1` | hidden | privacy (Hyprland allows it; tema does not: it reports user activity) |
  | `ext_session_lock_manager_v1` | hidden | lockscreen |
  | `zwlr_layer_shell_v1` | hidden | overlays |
  | `zwlr_screencopy_manager_v1` | hidden | capture |
  | `ext_image_copy_capture_manager_v1` | hidden | capture |
  | `ext_output_image_capture_source_manager_v1` | hidden | capture |
  | `ext_foreign_toplevel_image_capture_source_manager_v1` | hidden | capture |
  | `ext_foreign_toplevel_list_v1` | hidden | enumeration |
  | `zwlr_foreign_toplevel_manager_v1` | hidden | control |
  | `zwlr_data_control_manager_v1` | hidden | clipboard-snooping |
  | `ext_data_control_manager_v1` | hidden | clipboard-snooping |
  | `zwp_virtual_keyboard_manager_v1` | hidden | injection |
  | `zwp_input_method_manager_v2` | hidden | keylogging |
  | `zwlr_gamma_control_manager_v1` | hidden | display |
  | `hyprland_ctm_control_manager_v1` | hidden | display |
  | `ext_workspace_manager_v1` | hidden | desktop |
  | `xwayland_shell_v1` | hidden | Xwayland-only |

- **xdg-output: allowed.** Hyprland and sway hide it, tema does not.
  `zxdg_output_v1` only reports the logical position/size and name/description
  of outputs; the allowed `wl_output` (v4) already gives the name, description,
  mode and scale, so xdg-output reveals nothing new beyond the logical layout.
  Hiding it breaks real sandboxed apps: SDL/games, Chromium/Electron and older
  GTK/Qt read logical output geometry from it, and Flatpak'd apps are the main
  sandboxed clients.
- Hidden means exactly what `xwayland_only` means today: not sent in
  `wl_registry.global` (initial announce and later additions), no
  `global_remove` for it, and `wl_registry.bind` on its name →
  `wl_display.error.invalid_object` "invalid global name", client disconnected.
- Only globals are filtered. Nothing else changes for sandboxed clients.
  Flatpak X11 apps (through Xwayland) are not covered.

**IPC** (DEFAULT — awaiting answer Q3)
- `proto::Window` gains `sandbox: Option<WindowSandbox>` (`#[serde(default)]`),
  `WindowSandbox { engine, app_id, instance_id }`, each `Option<String>`, copied
  from the metadata of the client owning the window's root surface. `None` for
  non-sandboxed clients and X windows.
- `temactl focused-window` prints one extra line when present:
  `  Sandbox: <engine> app=<app_id> instance=<instance_id>` (missing fields print
  `-`).
- The compositor log line `new client_id=… command=… xwayland=…` gains
  `sandbox=…` (the metadata `Debug`, or `None`).

---

## What already exists (reuse, do not rebuild)

- Main socket: `ClientManager` `src/clients.rs:147` (`fd: UnixListener`,
  `accept_op_id`, `accepting`), `dispatch_accept` `:284` (the pattern to copy:
  `IoUringAction::Accept` with `Redispatcher::to::<Self>(|result| …)`),
  `close_client` `:305`, `stop` `:330`, `impl Model for ClientManager` `:360`,
  `NewClient` arm `:384` (fd adoption via `OwnedFd::from_raw_fd`), `Close`/`Stop`
  arms `:553-554`. `ClientManagerAction` enum `:188` (derives `Debug`).
  `ClientOrigin` `:163` (stays `Copy`; not changed by this plan).
  `client_for_adoption` `:563`.
- `Client` struct `:603`, `Client::new` `:834`, `new_for_tests` `:851`,
  `new_xwayland_for_tests` `:857`, `is_xwayland` `:862`,
  `protocol_violation_disconnect` `:951`. Registry broadcast handling:
  `handle_registry_global_added` `:2321` and `handle_registry_global_removed`
  `:2346` (both call `state.globals.is_xwayland_only(..) && !self.is_xwayland()`
  at `:2330` and `:2353`). Client `Start` arm `:3306` (calls
  `state.set_client_process_info(self.id, …)` at `:3308`), `Close` arm `:3697`
  (calls `state.clear_client_process_info(self.id)` at `:3701`).
- fd request arguments are generated as `Rc<OwnedFd>`
  (`RawRequest::fd` `src/clients.rs:4120`). `Arguments::string` maps a null
  string to `""` (`:4207`).
- io_uring: `IoUringAction::{Accept, Poll, PollRemove, Cancel}`
  `src/io_uring/model.rs:25-78`; `AcceptCompleted { fd, new_client: RawFd }` and
  `PollCompleted {}` `src/io_uring/ring.rs:87-93`. `Poll` is multishot `POLLIN`
  (`ring.rs:432-437`); a completion re-inserts the op (`model.rs:510-514`).
  `Cancel` and `PollRemove` mark the target ignored, so its final completion is
  dropped without calling back (`model.rs:231-234`, `306-310`, `426-434`); the
  dropped op drops its `Redispatcher`, and with it any captured `Rc`.
  `Redispatcher::to::<M>(impl Fn(R) -> M::Action + 'static)` `src/runner.rs:495`
  accepts capturing closures.
- Globals: `Global` trait `src/globals.rs:85` (`xwayland_only` `:89`),
  `Globals::iter_for(xwayland: bool)` `:176`, `is_xwayland_only(name)` `:181`,
  `initialize` (list) ≈`:118-161`, `contains_interface`, `name_for_interface`,
  `try_grab_global`. `Grab<K, V>` derefs to `V` (`src/indexmap.rs:123`), so
  `&**global` on a grabbed global is `&dyn Global`.
- Registry: `WlRegistry::announce(registry, state, dispatcher, xwayland: bool)`
  `src/wayland_objects/wl_registry.rs:33`, bind check `:82`, tests in the same
  file (`registry`, `sent`, `offered`, `request`, `dispatch_request` helpers,
  test `a_normal_registry_hides_an_xwayland_global_and_the_xwayland_registry_lists_it`).
  Only caller of `announce`: `src/wayland_objects/wl_display.rs:53`.
- Per-client state keyed by `ClientId` in `State`: `client_process_info`
  `src/state.rs:1107`, init `:1271`, `set_client_process_info` `:4358`,
  `clear_client_process_info` `:4374` — the pattern to copy.
- Template global + object + tests: `src/wayland_objects/zwp_idle_inhibit_manager_v1.rs`
  (`Global` impl, `Destroy` via `client.delete_id(&WlDisplay::default(), …)`,
  `Fixture`, `request`, `dispatch`, `closed`). Error-code test helper to copy:
  `display_error` in `src/wayland_objects/wp_tearing_control_manager_v1.rs:142`.
  Test that passes fds in a `RawRequest`: `zwp_linux_buffer_params_v1.rs:398`.
- ClientManager tests: module `socket_shutdown_tests` in `src/clients.rs`
  (`temp_socket` `:4637`, `record_ids`, test
  `adopting_a_socket_starts_a_client_and_returns_its_id` ≈`:4879`). Dispatcher
  test helpers: `test_has_queued_action`, `test_has_queued_action_for`,
  `test_for_each_queued_action`, `test_stop_queued` (`src/runner.rs:315-430`).
- IPC: `proto::Window` `src/ipc/proto.rs:97`; built in `focused_window`
  `src/ipc/snapshot.rs:41`; `state.window_root_surface(window)`
  `src/window.rs:171` (root surface → `.client_id()`). `temactl`:
  `format_focused_window` `src/bin/temactl.rs:338`, test fixture `window()`
  `:902`.
- Modules are declared in `src/main.rs:170-222` (alphabetical `mod …;`).

---

## Phase 1 — Sandboxed clients and per-client global visibility

**Goal:** a `Client` can carry security-context metadata, and global visibility
is decided by one function that knows about both Xwayland and sandboxing. No
protocol object, no listener yet. Normal and Xwayland clients behave exactly as
before.

### 1a. New module `src/security_context.rs`

Add `mod security_context;` to `src/main.rs` between `mod seat;` and
`mod session;`.

```rust
//! security-context-v1: metadata of sandboxed clients and the globals hidden from them.

/// Metadata of one committed `wp_security_context_v1`. Shared by every client
/// accepted on its listener. Strings are stored exactly as the client sent them.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct SecurityContextMetadata {
    pub(crate) sandbox_engine: Option<String>,
    pub(crate) app_id: Option<String>,
    pub(crate) instance_id: Option<String>,
}

/// Live security-context listeners allowed in the compositor at once.
pub(crate) const MAX_SECURITY_LISTENERS: usize = 128;

/// The only globals a sandboxed client may see and bind. Everything else,
/// including globals added later, is hidden (fail closed). A new global is
/// hidden from sandboxed clients until its interface is added here.
pub(crate) const SANDBOX_ALLOWED_INTERFACES: &[&str] = &[
    // core
    "wl_compositor",
    "wl_subcompositor",
    "wl_shm",
    "wl_seat",
    "wl_output",
    "wl_data_device_manager",
    "wl_fixes",
    // shell
    "xdg_wm_base",
    "zxdg_decoration_manager_v1",
    "zxdg_output_manager_v1",
    "xdg_activation_v1",
    "xdg_wm_dialog_v1",
    "xdg_system_bell_v1",
    "xdg_toplevel_tag_manager_v1",
    "xdg_toplevel_icon_manager_v1",
    "xdg_toplevel_drag_manager_v1",
    "xdg_session_manager_v1",
    // buffers, presentation, color
    "zwp_linux_dmabuf_v1",
    "wp_linux_drm_syncobj_manager_v1",
    "wp_presentation",
    "wp_viewporter",
    "wp_fractional_scale_manager_v1",
    "wp_alpha_modifier_v1",
    "wp_color_manager_v1",
    "wp_color_representation_manager_v1",
    "wp_tearing_control_manager_v1",
    "wp_fifo_manager_v1",
    "wp_commit_timing_manager_v1",
    "ext_background_effect_manager_v1",
    // input
    "zwp_primary_selection_device_manager_v1",
    "wp_cursor_shape_manager_v1",
    "zwp_relative_pointer_manager_v1",
    "zwp_pointer_constraints_v1",
    "zwp_pointer_gestures_v1",
    "zwp_keyboard_shortcuts_inhibit_manager_v1",
    "zwp_text_input_manager_v3",
    "zwp_idle_inhibit_manager_v1",
];

/// `true` only when a sandboxed client may see a global with this interface.
pub(crate) fn sandbox_may_see(interface: &str) -> bool {
    SANDBOX_ALLOWED_INTERFACES.contains(&interface)
}
```

### 1b. `src/globals.rs`

Add, after the `Global` trait:

```rust
/// What decides which globals a client may see.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ClientClass {
    /// The Xwayland client.
    pub xwayland: bool,
    /// Accepted on a security-context listener.
    pub sandboxed: bool,
}

impl ClientClass {
    pub fn may_see(self, global: &dyn Global) -> bool {
        (self.xwayland || !global.xwayland_only())
            && (!self.sandboxed
                || crate::security_context::sandbox_may_see(global.interface().0))
    }
}
```

In `impl Globals`:
- Replace `iter_for(&self, xwayland: bool)` with
  ```rust
  /// Globals this client may hear about.
  pub fn iter_for(&self, class: ClientClass) -> impl Iterator<Item = (GlobalName, &Box<dyn Global>)> {
      self.iter().filter(move |(_, global)| class.may_see(&***global))
  }
  ```
  (`global` is `&&Box<dyn Global>` inside the filter closure; `&***global` is
  `&dyn Global`. If the compiler disagrees on the number of derefs, use the
  form that yields `&dyn Global`; that is not a design change.)
- Replace `is_xwayland_only(&self, name)` with
  ```rust
  /// `true` when `name` is a known global this client class may not see.
  /// Unknown names return `false`, like `is_xwayland_only` did.
  pub fn is_hidden_from(&self, name: GlobalName, class: ClientClass) -> bool {
      let Some(&slot_id) = self.slots_by_name.get(&name) else {
          return false;
      };
      self.map
          .try_get(slot_id)
          .is_some_and(|global| !class.may_see(&**global))
  }
  ```
  Delete `is_xwayland_only` (its only callers are the two lines changed in 1c).
  Run `git grep is_xwayland_only -- src` afterwards: it must return nothing
  (plain `rg`/`grep` also hits the untracked editor file
  `src/#%2Aediff-merge%2A#DjmEsE#`; ignore that file, do not delete it).

### 1c. `src/clients.rs`

- `Client` struct: add field (after `wire_scale`):
  ```rust
  /// Set when this client was accepted on a security-context listener.
  security_context: Option<Rc<SecurityContextMetadata>>,
  ```
  `Client::new` initializes it to `None`. Import
  `crate::security_context::SecurityContextMetadata` and
  `crate::globals::ClientClass`.
- New methods on `impl Client` (next to `is_xwayland`):
  ```rust
  /// Mark a freshly built client as sandboxed. Called before its model starts.
  pub(crate) fn with_security_context(mut self, metadata: Rc<SecurityContextMetadata>) -> Self {
      self.security_context = Some(metadata);
      self
  }

  pub(crate) fn security_context(&self) -> Option<&Rc<SecurityContextMetadata>> {
      self.security_context.as_ref()
  }

  pub(crate) fn global_class(&self) -> ClientClass {
      ClientClass { xwayland: self.xwayland, sandboxed: self.security_context.is_some() }
  }

  #[cfg(test)]
  pub(crate) fn new_sandboxed_for_tests(
      client_id: ClientId,
      metadata: SecurityContextMetadata,
  ) -> Self {
      Self::new_for_tests(client_id).with_security_context(Rc::new(metadata))
  }
  ```
- `handle_registry_global_removed` (`:2353`): replace
  `if state.globals.is_xwayland_only(global_name) && !self.is_xwayland() {`
  with `if state.globals.is_hidden_from(global_name, self.global_class()) {`.
- `handle_registry_global_added` (`:2330`): replace the same condition with
  ```rust
  let class = self.global_class();
  if state.globals.is_hidden_from(global_name, class)
      || (class.sandboxed && !crate::security_context::sandbox_may_see(&interface))
  {
  ```
  The interface check closes a fail-open: `is_hidden_from` returns `false` for a
  name that is no longer in `Globals` (added then removed before this action is
  processed), and the sandboxed client would otherwise be sent an interface
  that is not on the allow list.

### 1d. Registry

- `src/wayland_objects/wl_registry.rs` `announce`: parameter
  `xwayland: bool` → `class: crate::globals::ClientClass`; body uses
  `.iter_for(class)`.
- `src/wayland_objects/wl_display.rs:53`: pass `client.global_class()` instead of
  `client.is_xwayland()`.
- Bind (`wl_registry.rs:82`): replace
  `if global.xwayland_only() && !client.is_xwayland() {` with
  `if !client.global_class().may_see(&**global) {`. The body (drop, disconnect
  with `InvalidObject` "invalid global name", return) is unchanged.

### Tests

In `src/wayland_objects/wl_registry.rs` tests (reuse `registry`, `sent`,
`offered`, `request`, `dispatch_request`). Add, next to `XwaylandOnlyGlobal`
and built the same way (empty `bind`):
```rust
struct HiddenGlobal;

impl Global for HiddenGlobal {
    fn interface(&self) -> (&'static str, u32) {
        ("zwlr_gamma_control_manager_v1", 1)
    }

    fn bind(
        &mut self,
        _client: &mut Client,
        _state: &mut State,
        _id: NewId,
        _version: u32,
        _dispatcher: &mut ClientDispatcher,
    ) {
    }
}
```
- `a_sandboxed_registry_hides_unlisted_globals`: `state_for_tests()` (globals
  initialized); a `Client::new_sandboxed_for_tests(ClientId::from_raw(1),
  SecurityContextMetadata::default())` and a normal client 2. After `registry`:
  sandboxed: `!sent(.., "zwlr_layer_shell_v1")`, `!sent(.., "ext_session_lock_manager_v1")`,
  `!sent(.., "ext_idle_notifier_v1")`, `sent(.., "wl_compositor")`, `sent(.., "xdg_wm_base")`,
  `sent(.., "zxdg_output_manager_v1")`; the layer-shell name
  (`state.globals.name_for_interface("zwlr_layer_shell_v1").unwrap()`) is not
  `offered`. Normal client: `sent(.., "zwlr_layer_shell_v1")`.
- `a_sandboxed_client_binding_a_hidden_global_is_disconnected`: bind the layer
  shell name from the sandboxed client (same request layout as
  `binding_an_xwayland_global_disconnects_a_normal_client`) → a
  `ClientManagerAction::Close` for that client is queued, and the global is still
  grabbable (`try_grab_global(name).is_some()`).
- `a_sandboxed_client_never_sees_an_xwayland_only_global`: insert
  `XwaylandOnlyGlobal`; the sandboxed registry does not offer it.
- `a_hidden_global_added_later_is_not_sent_to_a_sandboxed_client`: insert
  `HiddenGlobal` after the registries exist; process
  `ClientAction::RegistryGlobalAdded { name, interface: "zwlr_gamma_control_manager_v1".into(), version: 1 }`
  on both clients; the sandboxed one has it not `offered` and
  `!sent(.., "zwlr_gamma_control_manager_v1")`, the normal one `offered`.
- `a_hidden_interface_announced_for_a_vanished_global_is_not_sent_to_a_sandboxed_client`:
  insert `HiddenGlobal`, then `state.globals.remove(name)` so the name is
  unknown; process the same `RegistryGlobalAdded` on a sandboxed client →
  `!sent(.., "zwlr_gamma_control_manager_v1")`. On a normal client the same
  action still sends it (behavior unchanged).

In `src/security_context.rs` (`#[cfg(test)] mod tests`):
- `the_allow_list_uses_generated_interface_names`: build a `Vec<&str>` of
  `<T as crate::protocol_generated::Constants>::INTERFACE_NAME` for every entry
  of `SANDBOX_ALLOWED_INTERFACES`, in the same order, and `assert_eq!` it with
  the const slice. `T` is `crate::wayland_objects::<interface>::<CamelCase>`
  (the same paths `protocol_generated.rs` uses in its `impl Constants for …`
  lines, e.g. `crate::wayland_objects::wl_compositor::WlCompositor`,
  `crate::wayland_objects::xdg_wm_dialog_v1::XdgWmDialogV1`; Phase 0 stubs have
  `Constants` impls too). This catches typos.
- `hidden_globals_from_the_decision_table_are_hidden`: `sandbox_may_see` is
  `false` for every "hidden" row of the Decisions table (all 18 names, written
  as literals).
- `an_unknown_interface_is_hidden`: `sandbox_may_see("zwlr_output_manager_v1")`,
  `sandbox_may_see("wp_drm_lease_device_v1")` and
  `sandbox_may_see("some_future_global_v1")` are all `false`.
- `allowed_globals_are_visible`: `sandbox_may_see` is `true` for
  `"wl_compositor"`, `"wl_output"`, `"xdg_wm_base"`, `"zwp_linux_dmabuf_v1"`,
  `"zxdg_output_manager_v1"`, `"zwp_keyboard_shortcuts_inhibit_manager_v1"`.

In `src/wayland_objects/wl_registry.rs` tests, additionally:
- `a_sandboxed_client_does_not_see_an_unknown_global`: insert a test global
  whose `interface()` is `("test-global", 1)` (copy `HiddenGlobal` with that
  name, call it `UnlistedGlobal`) → the sandboxed registry neither `sent` nor
  `offered` it; the normal registry did.

Existing registry tests must pass unchanged (only the `announce` call signature
moved).

**Done when:** build + tests green; `git grep is_xwayland_only -- src` is
empty; no behavior change for non-sandboxed clients.

**Commit** (stage only this phase's files by name; message exactly):
```
Decide global visibility per client, with an allow-list for sandboxes

A Client can carry security-context metadata, and one function now decides
which globals a client sees, replacing is_xwayland_only. Sandboxed clients
see only allow-listed globals, so a global missing from the list stays
hidden. Nothing creates a sandboxed client yet: no behavior change.
```

---

## Phase 2 — Security-context listeners in `ClientManager`

**Goal:** `ClientManager` can own listeners, accept sandboxed clients on them,
and stop them on close-fd hangup. Metadata of live clients is mirrored into
`State` for IPC. Still no protocol object: the only way in is the new
`ClientManagerAction::AddSecurityListener`, exercised by tests.

### 2-0. Close ignored accepted fds (`src/io_uring/model.rs`)

In `IoUringState::process_completed` (`:423`), the early return
```rust
if self.draining || self.ignored_completions.remove(&id) {
    return;
}
```
drops a successful `Operation::Accept` completion, leaking the accepted fd
(`result` is the new fd). Replace it with:
```rust
if self.draining || self.ignored_completions.remove(&id) {
    if let Operation::Accept { .. } = op {
        if result >= 0 {
            // Nobody will adopt this connection; close it instead of leaking it.
            drop(unsafe { OwnedFd::from_raw_fd(result) });
        }
    }
    return;
}
```
(import `std::os::fd::{FromRawFd, OwnedFd}` if not already in scope.)

Test in `drain_tests` (same file, `:689`):
`an_ignored_accept_completion_closes_the_accepted_fd`: `let Ok(mut ring) =
IoUringState::try_new() else { return; };` (same guard as the existing tests);
make a `UnixStream::pair()`, `into_raw_fd()` one end as `raw`; insert
`Operation::Accept { id, fd: -1, dispatch_to: Redispatcher::None }` into
`ring.pending` under a fresh `RingId` `id`, insert `id` into
`ring.ignored_completions`; call
`ring.process_completed(Completed { user_data: 0, id, result: raw }, &mut Dispatcher::default())`;
then `poll()` the other end with `POLLIN`, timeout 0 → `POLLHUP` is set (the
accepted end was closed). (Child test modules can read the private fields.)

### 2a. `State` mirror (`src/state.rs`)

- Field after `client_process_info` (`:1107`):
  `pub(crate) client_security_contexts: BTreeMap<ClientId, Rc<crate::security_context::SecurityContextMetadata>>,`
  initialized `Default::default()` next to `client_process_info` (`:1271`).
- Methods next to `clear_client_process_info` (`:4374`):
  ```rust
  pub(crate) fn set_client_security_context(
      &mut self,
      client_id: ClientId,
      metadata: Option<Rc<crate::security_context::SecurityContextMetadata>>,
  ) {
      match metadata {
          Some(metadata) => {
              self.client_security_contexts.insert(client_id, metadata);
          }
          None => {
              self.client_security_contexts.remove(&client_id);
          }
      }
  }

  pub(crate) fn client_security_context(
      &self,
      client_id: ClientId,
  ) -> Option<&Rc<crate::security_context::SecurityContextMetadata>> {
      self.client_security_contexts.get(&client_id)
  }
  ```
- `Client::process` `Start` arm (`src/clients.rs:3308`): right after
  `state.set_client_process_info(self.id, self.info.clone());` add
  `state.set_client_security_context(self.id, self.security_context.clone());`
  and extend the following `log::info!` to
  `"new client_id={:?} command={:?} xwayland={} sandbox={:?}"` with
  `self.security_context.as_deref()` as the extra argument.
- `Close` arm (`:3701`): right after `state.clear_client_process_info(self.id);`
  add `state.set_client_security_context(self.id, None);`.

### 2b. Listener types (`src/clients.rs`, next to `ClientManager`)

```rust
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct SecurityListenerId(u64);

struct SecurityListener {
    listen_fd: Rc<OwnedFd>,
    close_fd: Rc<OwnedFd>,
    metadata: Rc<SecurityContextMetadata>,
    accept_op_id: Option<RingId>,
    close_poll_id: RingId,
    /// Live clients accepted on this listener.
    clients: BTreeSet<ClientId>,
    /// Accept not re-armed: client cap reached, or `EMFILE`/`ENFILE`.
    paused: bool,
}
```

`ClientManager` gains fields (initialized in `bind`):
```rust
security_listeners: BTreeMap<SecurityListenerId, SecurityListener>, // BTreeMap::new()
next_security_listener: u64,                                         // 0
/// Listener each live sandboxed client came from.
security_client_listener: BTreeMap<ClientId, SecurityListenerId>,    // BTreeMap::new()
```

Add to `src/security_context.rs`:
```rust
/// Live clients one security-context listener may have at once.
pub(crate) const MAX_CLIENTS_PER_SECURITY_LISTENER: usize = 256;
```

`ClientManagerAction` gains (place them after `AdoptClient`):
```rust
/// A committed `wp_security_context_v1`. Start accepting sandboxed clients.
AddSecurityListener {
    listen_fd: Rc<OwnedFd>,
    close_fd: Rc<OwnedFd>,
    metadata: Rc<SecurityContextMetadata>,
},
SecurityClientAccepted {
    listener: SecurityListenerId,
    new_client: RawFd,
},
SecurityAcceptFailed {
    listener: SecurityListenerId,
    errno: Option<i32>,
},
/// `close_fd` hung up (or the poll failed). Stop that listener.
SecurityListenerClosed {
    listener: SecurityListenerId,
},
```

### 2c. Listener logic (`impl ClientManager`)

```rust
fn add_security_listener(
    &mut self,
    dispatcher: &mut Dispatcher,
    listen_fd: Rc<OwnedFd>,
    close_fd: Rc<OwnedFd>,
    metadata: Rc<SecurityContextMetadata>,
) {
    if !self.accepting {
        return; // dropping the Rcs closes the fds
    }
    if self.security_listeners.len() >= crate::security_context::MAX_SECURITY_LISTENERS {
        log::warn!("security context listener refused, limit reached: {metadata:?}");
        return;
    }
    let listener = SecurityListenerId(self.next_security_listener);
    self.next_security_listener += 1;
    let close_poll_id = RingId::fresh();
    let keep_close_fd = close_fd.clone();
    dispatcher.dispatch(IoUringAction::Poll {
        id: Some(close_poll_id),
        fd: close_fd.as_raw_fd(),
        dispatch_to: Redispatcher::to::<Self>(move |_result| {
            let _keep_open = &keep_close_fd;
            ClientManagerAction::SecurityListenerClosed { listener }
        }),
    });
    log::info!("security context listener {listener:?} started: {metadata:?}");
    self.security_listeners.insert(
        listener,
        SecurityListener {
            listen_fd,
            close_fd,
            metadata,
            accept_op_id: None,
            close_poll_id,
            clients: BTreeSet::new(),
            paused: false,
        },
    );
    self.dispatch_security_accept(dispatcher, listener);
}

fn dispatch_security_accept(&mut self, dispatcher: &mut Dispatcher, listener: SecurityListenerId) {
    if !self.accepting {
        return;
    }
    let Some(entry) = self.security_listeners.get_mut(&listener) else {
        return;
    };
    if entry.paused || entry.accept_op_id.is_some() {
        return;
    }
    let accept_op_id = RingId::fresh();
    entry.accept_op_id = Some(accept_op_id);
    let keep_listen_fd = entry.listen_fd.clone();
    dispatcher.dispatch(IoUringAction::Accept {
        id: Some(accept_op_id),
        fd: entry.listen_fd.as_raw_fd(),
        dispatch_to: Redispatcher::to::<Self>(move |result| {
            let _keep_open = &keep_listen_fd;
            match result {
                Ok(AcceptCompleted { fd: _, new_client }) => {
                    ClientManagerAction::SecurityClientAccepted { listener, new_client }
                }
                Err(error) => ClientManagerAction::SecurityAcceptFailed {
                    listener,
                    errno: error.raw_os_error(),
                },
            }
        }),
    });
}

fn remove_security_listener(&mut self, dispatcher: &mut Dispatcher, listener: SecurityListenerId) {
    let Some(entry) = self.security_listeners.remove(&listener) else {
        return;
    };
    if let Some(target) = entry.accept_op_id {
        dispatcher.dispatch(IoUringAction::Cancel { target });
    }
    dispatcher.dispatch(IoUringAction::PollRemove { target: entry.close_poll_id });
    // Its clients stay connected; they just no longer count against a listener.
    for client_id in &entry.clients {
        self.security_client_listener.remove(client_id);
    }
    log::info!("security context listener {listener:?} stopped: {:?}", entry.metadata);
    // `entry` drops here; the io_uring callbacks still hold the fds until their ops end.
}

/// A client went away: forget it, then un-pause every paused listener that is
/// below its client cap (the close also freed an fd, which ends `EMFILE`).
fn security_client_closed(&mut self, dispatcher: &mut Dispatcher, id: ClientId) {
    if let Some(listener) = self.security_client_listener.remove(&id) {
        if let Some(entry) = self.security_listeners.get_mut(&listener) {
            entry.clients.remove(&id);
        }
    }
    let resumable = self
        .security_listeners
        .iter_mut()
        .filter(|(_, entry)| {
            entry.paused
                && entry.clients.len() < crate::security_context::MAX_CLIENTS_PER_SECURITY_LISTENER
        })
        .map(|(listener, entry)| {
            entry.paused = false;
            *listener
        })
        .collect::<Vec<_>>();
    for listener in resumable {
        self.dispatch_security_accept(dispatcher, listener);
    }
}
```

`close_client` (`:305`): add `self.security_client_closed(dispatcher, id);` as
its **last** statement (it runs for every close path: `Close`, and `stop`, where
`accepting` is already `false` so nothing is re-armed).

`process` arms:
```rust
AddSecurityListener { listen_fd, close_fd, metadata } => {
    self.add_security_listener(dispatcher, listen_fd, close_fd, metadata);
}
SecurityClientAccepted { listener, new_client } => {
    let fd = unsafe { OwnedFd::from_raw_fd(new_client) };
    let metadata = match self.security_listeners.get_mut(&listener) {
        Some(entry) => {
            entry.accept_op_id = None;
            entry.metadata.clone()
        }
        None => return Ok(()), // listener already stopped: `fd` drops, closed
    };
    if !self.accepting {
        return Ok(());
    }
    let client_id = self.next_id();
    self.set.insert(client_id);
    self.security_client_listener.insert(client_id, listener);
    let entry = self.security_listeners.get_mut(&listener).expect("listener checked above");
    entry.clients.insert(client_id);
    if entry.clients.len() >= crate::security_context::MAX_CLIENTS_PER_SECURITY_LISTENER {
        entry.paused = true;
        log::warn!("security context listener {listener:?} paused: client limit reached");
    }
    self.dispatch_security_accept(dispatcher, listener); // no-op when paused
    dispatcher.start_model(client_id, client_for_security_context(client_id, fd, metadata));
    log::trace!("sandboxed client id={client_id:?} listener={listener:?}");
}
SecurityAcceptFailed { listener, errno } => {
    let Some(entry) = self.security_listeners.get_mut(&listener) else {
        return Ok(());
    };
    entry.accept_op_id = None;
    match errno {
        Some(libc::EBADF | libc::EINVAL | libc::ENOTSOCK | libc::EOPNOTSUPP) => {
            log::warn!("security context listener {listener:?} accept failed: errno {errno:?}");
            self.remove_security_listener(dispatcher, listener);
        }
        Some(libc::EMFILE | libc::ENFILE) => {
            // Re-arming would fail again at once; wait for a client to close.
            entry.paused = true;
            log::warn!("security context listener {listener:?} paused: errno {errno:?}");
        }
        _ => {
            log::error!("security context listener {listener:?} accept failed: errno {errno:?}");
            self.dispatch_security_accept(dispatcher, listener);
        }
    }
}
SecurityListenerClosed { listener } => self.remove_security_listener(dispatcher, listener),
```

Free function next to `client_for_adoption`:
```rust
/// A client accepted on a security-context listener.
fn client_for_security_context(
    client_id: ClientId,
    fd: OwnedFd,
    metadata: Rc<SecurityContextMetadata>,
) -> Client {
    Client::new(client_id, fd, ClientOrigin { xwayland: false, pid: None })
        .with_security_context(metadata)
}
```

`stop` (`:330`): after the main accept is cancelled and **before** the loop that
closes clients, add:
```rust
for listener in self.security_listeners.keys().copied().collect::<Vec<_>>() {
    self.remove_security_listener(dispatcher, listener);
}
```

Imports in `clients.rs` as needed: `crate::security_context::SecurityContextMetadata`,
`std::os::fd::AsRawFd` (already used), `libc`.

### Tests (`socket_shutdown_tests` in `src/clients.rs`)

Helpers to add in that module:
```rust
fn listening_unix_socket() -> (mktemp::Temp, Rc<OwnedFd>) {
    let (dir, path) = temp_socket();
    let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
    (dir, Rc::new(OwnedFd::from(listener)))
}
fn close_pair() -> (Rc<OwnedFd>, UnixStream) {
    let (ours, peer) = UnixStream::pair().unwrap();
    (Rc::new(OwnedFd::from(ours)), peer)
}
fn metadata() -> Rc<SecurityContextMetadata> {
    Rc::new(SecurityContextMetadata {
        sandbox_engine: Some("org.flatpak".into()),
        app_id: Some("org.example.App".into()),
        instance_id: Some("42".into()),
    })
}
```
Every test below follows one rhythm: before each step, drain the queue with
`dispatcher.test_take_queued_actions::<IoUringAction>()` (and
`::<ClientAction>()` / per-instance helpers where needed), run the step, then
assert **exactly** the new actions listed. The close poll's id is read from the
`IoUringAction::Poll { id: Some(id), .. }` queued by `AddSecurityListener`, the
accept id from the queued `IoUringAction::Accept { id: Some(id), .. }`.

Tests:
- `adding_a_security_listener_polls_close_fd_and_accepts`: process
  `AddSecurityListener` → exactly two new io_uring actions: one
  `IoUringAction::Poll` whose `fd` is the close fd's raw fd, one
  `IoUringAction::Accept` whose `fd` is the listen fd's raw fd.
- `a_security_accept_starts_a_sandboxed_client_and_rearms`: after adding (queue
  drained), process `SecurityClientAccepted { listener: SecurityListenerId(0), new_client }`
  with `new_client` from `UnixStream::pair()` (`into_raw_fd`) → `ClientAction::Start`
  queued for `ClientId(0)` and exactly one new `IoUringAction::Accept` on the
  listen fd.
- `a_security_client_carries_the_metadata`:
  `client_for_security_context(ClientId(5), fd, metadata())` →
  `client.security_context()` equals the metadata and
  `client.global_class() == ClientClass { xwayland: false, sandboxed: true }`.
- `closing_the_close_fd_stops_the_listener_and_keeps_its_clients`: add, accept one
  client, drain, process `SecurityListenerClosed { listener: SecurityListenerId(0) }`
  → exactly one `IoUringAction::Cancel` (target = the pending accept id) and one
  `IoUringAction::PollRemove` (target = the poll id); then another
  `SecurityClientAccepted` for that listener starts no client (no
  `ClientAction::Start` for `ClientId(1)`, its fd is closed); `ClientId(0)` was
  not stopped (`!dispatcher.test_stop_queued(ClientId(0))`).
- `fatal_accept_errors_stop_the_listener_others_rearm`:
  `errno: Some(libc::ECONNABORTED)` → exactly one new `Accept`; then
  `errno: Some(libc::EINVAL)` → exactly one `PollRemove`; a later
  `SecurityListenerClosed` for it queues nothing.
- `a_listener_at_its_client_cap_stops_accepting_until_one_closes`: add a listener;
  accept `MAX_CLIENTS_PER_SECURITY_LISTENER` clients (each `new_client` from its
  own `UnixStream::pair()`; drain after each) → after the last one, **no** new
  `Accept`. Process `ClientManagerAction::Close { id: ClientId(0) }` → exactly
  one new `Accept` on the listen fd.
- `emfile_pauses_the_listener_until_a_client_closes`: add a listener, accept one
  client (`ClientId(0)`), drain; `SecurityAcceptFailed { errno: Some(libc::EMFILE) }`
  → no new io_uring action; `Close { id: ClientId(0) }` → exactly one new
  `Accept`. Repeat with `ENFILE` on a second manager.
- `the_listener_limit_drops_extra_contexts`: create **one** listening socket and
  **one** `close_pair()`, and pass `Rc` clones of them in
  `MAX_SECURITY_LISTENERS + 1` `AddSecurityListener` actions → exactly
  `MAX_SECURITY_LISTENERS` `Poll` actions queued in total (the last add queues
  nothing).
- `stopping_the_manager_stops_security_listeners`: add a listener, drain,
  process `ClientManagerAction::Stop` → a `PollRemove` with the poll id is
  queued; a later `AddSecurityListener` queues no io_uring action.
- `client_start_and_close_mirror_the_security_context`: a
  `Client::new_sandboxed_for_tests` processing `ClientAction::Start` (Start runs
  in unit tests, see the test at `src/clients.rs:5060`) →
  `state.client_security_context(id)` is `Some`; after `ClientAction::Close` →
  `None`.

**Done when:** build + tests green; the only new entry point is
`AddSecurityListener`.

**Commit** (stage only this phase's files by name; message exactly):
```
Accept sandboxed clients on security-context listeners

ClientManager can own a listening socket with its close fd, accept clients
on it as sandboxed, and stop when the close fd hangs up. Listeners (128) and
clients per listener (256) are capped, and accepting pauses on EMFILE. Also
close accepted fds whose io_uring completion was ignored, instead of leaking.
```

---

## Phase 3 — Protocol objects and the global

**Goal:** `wp_security_context_manager_v1` is advertised and works end to end.

### 3a. Files

- Delete the two `fake_obj!` stubs for `wp_security_context_manager_v1` and
  `wp_security_context_v1` in `src/wayland_objects/mod.rs`; add
  `pub mod wp_security_context_manager_v1;` and `pub mod wp_security_context_v1;`
  at the top, alphabetically (after `pub mod wp_presentation_feedback;`).
- `src/globals.rs` `initialize`: append `WpSecurityContextManagerV1Global::new,`
  as the **last** entry of the list (after `XwaylandShellV1Global::new,`), plus
  the import.

### 3b. `src/wayland_objects/wp_security_context_manager_v1.rs`

- `WpSecurityContextManagerV1Global` (unit struct, `new() -> Box<dyn Global>`),
  `interface()` → `(WpSecurityContextManagerV1::INTERFACE_NAME,
  WpSecurityContextManagerV1::INTERFACE_VERSION)`; `bind` inserts
  `WpSecurityContextManagerV1 { id: WpSecurityContextManagerV1Id::from(id) }`.
  Same shape as `ZwpIdleInhibitManagerV1Global`.
- `on`:
  - `Destroy` → `client.delete_id(&WlDisplay::default(), state, dispatcher, self.id.into())`.
  - `CreateListener { id, listen_fd, close_fd }`:
    1. if `client.security_context().is_some()` →
       `client.protocol_violation_disconnect(dispatcher, self.id.into(),
       wp_security_context_manager_v1::Error::Nested as u32,
       "nested security contexts are forbidden")`; return `Ok(())`.
    2. `if let Err(message) = crate::security_context::validate_listen_fd(listen_fd.as_raw_fd())`
       → `protocol_violation_disconnect(.., Error::InvalidListenFd as u32, message)`;
       return `Ok(())`.
    3. insert `WpSecurityContextV1::new(WpSecurityContextV1Id::from(id), listen_fd, close_fd)`.

Add to `src/security_context.rs`:
```rust
/// `listen_fd` must be a listening `AF_UNIX` socket.
pub(crate) fn validate_listen_fd(fd: std::os::fd::RawFd) -> Result<(), &'static str> {
    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    if unsafe { libc::fstat(fd, stat.as_mut_ptr()) } != 0 {
        return Err("invalid listen_fd");
    }
    let stat = unsafe { stat.assume_init() };
    if stat.st_mode & libc::S_IFMT != libc::S_IFSOCK {
        return Err("listen_fd is not a socket");
    }
    let int_opt = |option: libc::c_int| -> Option<libc::c_int> {
        let mut value: libc::c_int = 0;
        let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        let result = unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                option,
                &mut value as *mut libc::c_int as *mut libc::c_void,
                &mut len,
            )
        };
        (result == 0).then_some(value)
    };
    match int_opt(libc::SO_DOMAIN) {
        Some(libc::AF_UNIX) => {}
        Some(_) => return Err("listen_fd is not a unix socket"),
        None => return Err("invalid listen_fd"),
    }
    match int_opt(libc::SO_ACCEPTCONN) {
        Some(0) => Err("listen_fd is not a listening socket"),
        Some(_) => Ok(()),
        None => Err("invalid listen_fd"),
    }
}
```

### 3c. `src/wayland_objects/wp_security_context_v1.rs`

```rust
#[derive(Debug)]
pub struct WpSecurityContextV1 {
    id: WpSecurityContextV1Id,
    /// `None` after `commit`: the fds went to the `ClientManager`.
    fds: Option<(Rc<OwnedFd>, Rc<OwnedFd>)>, // (listen_fd, close_fd)
    metadata: SecurityContextMetadata,
}

impl WpSecurityContextV1 {
    pub fn new(id: WpSecurityContextV1Id, listen_fd: Rc<OwnedFd>, close_fd: Rc<OwnedFd>) -> Self {
        Self { id, fds: Some((listen_fd, close_fd)), metadata: SecurityContextMetadata::default() }
    }
}
```

`on` (use `wp_security_context_v1::Request::*` and `wp_security_context_v1::Error`):
- `Destroy` → `client.delete_id(&WlDisplay::default(), state, dispatcher, self.id.into())`.
  (Before commit this drops the fds with the object.)
- For every other request, first: if `self.fds.is_none()` →
  `protocol_violation_disconnect(.., Error::AlreadyUsed as u32,
  "security context already committed")`, return `Ok(())`.
- `SetSandboxEngine { name }` / `SetAppId { app_id }` / `SetInstanceId { instance_id }`:
  if the matching `self.metadata.<field>` is `Some` →
  `Error::AlreadySet`, messages `"sandbox engine already set"`,
  `"app id already set"`, `"instance id already set"`; else store `Some(value)`.
- `Commit`: `let (listen_fd, close_fd) = self.fds.take().unwrap();`
  `dispatcher.dispatch(ClientManagerAction::AddSecurityListener { listen_fd, close_fd,
  metadata: Rc::new(std::mem::take(&mut self.metadata)) });`

No `on_client_disconnect` override: removing the object drops uncommitted fds.

### Tests

Opcodes (request ids in `RawRequest`): manager `destroy` = 0,
`create_listener` = 1; context `destroy` = 0, `set_sandbox_engine` = 1,
`set_app_id` = 2, `set_instance_id` = 3, `commit` = 4.

`wp_security_context_manager_v1.rs` tests (Fixture like the idle-inhibit
template: state, test client 1, manager inserted at wire id 6). Build
`create_listener` requests by hand:
`RawRequest { object_id: 6, request_id: 1, arguments: Arguments::from_words([7].into()), fds: Some(&mut fds) }`
with `fds: VecDeque<OwnedFd>` = `[listen_fd, close_fd]` (pattern:
`zwp_linux_buffer_params_v1.rs:398`). Copy `display_error` from
`wp_tearing_control_manager_v1.rs:142`.
- `the_global_is_advertised_at_version_one`: `Globals::initialize` contains
  `"wp_security_context_manager_v1"`; `interface()` is
  `("wp_security_context_manager_v1", 1)`.
- `a_listening_unix_socket_creates_a_context`: a bound `UnixListener` + one end of
  `UnixStream::pair()` → object 7 exists, not closed.
- `a_non_listening_socket_is_invalid`: `UnixStream::pair()` end as listen fd →
  `display_error == Some((6, 1))`, client closed, no object 7.
- `a_non_socket_is_invalid`: `File::open("/dev/null")` as listen fd → `(6, 1)`.
- `a_tcp_listener_is_invalid`: `std::net::TcpListener::bind("127.0.0.1:0")` →
  `(6, 1)`.
- `a_sandboxed_client_gets_nested`: the fixture client built with
  `Client::new_sandboxed_for_tests` → `(6, 2)`.

`wp_security_context_v1.rs` tests (insert the object directly at wire id 7 with
real fds; `string_words` helper encodes a wire string: length word including
the NUL, then the bytes padded to 4 with zeros, as native-endian words):
- `metadata_then_commit_hands_the_listener_to_the_client_manager`: set engine
  `"org.flatpak"`, app id `"org.example.App"`, instance `"42"`, commit → exactly one
  queued `ClientManagerAction::AddSecurityListener` whose metadata equals those
  three `Some` values.
- `commit_without_metadata_is_allowed`: commit → one `AddSecurityListener` with
  all fields `None`.
- `setting_a_field_twice_is_already_set`: app id twice → `(7, 2)`.
- `any_request_after_commit_is_already_used`: commit then `set_app_id` → `(7, 1)`;
  separate test: commit twice → `(7, 1)`.
- `destroy_after_commit_keeps_the_listener`: commit, then destroy → the object is
  gone, no protocol error, the queued `AddSecurityListener` still holds fds that
  are open (`fcntl(raw, F_GETFD) != -1` on the listen fd taken from the action).
- `destroy_before_commit_closes_the_fds`: `close_fd` is one end of
  `UnixStream::pair()`; destroy; then `poll()` on the kept peer end with
  `POLLIN` and timeout 0 reports `POLLHUP` (the other end was closed).

**Done when:** build + tests green; `WAYLAND_DISPLAY=tema-0 wayland-info` lists
`wp_security_context_manager_v1`.

**Commit** (stage only this phase's files by name; message exactly):
```
Advertise wp_security_context_manager_v1

Sandbox engines such as Flatpak can now create a security context, set the
engine, app id and instance id, and commit it: tema then accepts clients on
the given socket. Those clients see only allow-listed globals and never the
manager itself, so a sandbox cannot nest another context.
```

Manual check (report the result, do not block on it): `flatpak run` any app with
`--socket=wayland` (flatpak ≥ 1.15.6 uses the protocol when advertised). In the
compositor log, a `security context listener … started` line, then
`new client_id=… sandbox=Some(SecurityContextMetadata { sandbox_engine:
Some("org.flatpak"), app_id: Some("<app id>"), instance_id: Some("<n>") })`.
`flatpak run --command=sh <app>` then `WAYLAND_DEBUG=1` on any client inside
shows no `zwlr_layer_shell_v1`.

---

## Phase 4 — IPC and `temactl`

**Goal:** the focused window shows its sandbox metadata.

- `src/ipc/proto.rs`: after `Window`:
  ```rust
  #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
  pub struct WindowSandbox {
      pub engine: Option<String>,
      pub app_id: Option<String>,
      pub instance_id: Option<String>,
  }
  ```
  `Window` gains, as its last field:
  ```rust
  /// Absent on older clients. `None` unless the window's client is sandboxed.
  #[serde(default)]
  pub sandbox: Option<WindowSandbox>,
  ```
  (Use the same derives as `WindowIconInfo`.)
- `src/ipc/snapshot.rs` `focused_window`: add
  ```rust
  sandbox: state
      .window_root_surface(window)
      .and_then(|root| state.client_security_context(root.client_id()))
      .map(|metadata| proto::WindowSandbox {
          engine: metadata.sandbox_engine.clone(),
          app_id: metadata.app_id.clone(),
          instance_id: metadata.instance_id.clone(),
      }),
  ```
- Every other `proto::Window { … }` literal gets `sandbox: None`. Known: the
  `window()` fixture in `src/ipc/proto.rs` tests (`:345`) and the `window()`
  fixture in `src/bin/temactl.rs` (`:902`); fix any other the compiler reports.
- `src/ipc/proto.rs` tests: in the three expected-JSON strings at `:433`, `:455`
  and `:483`, replace `"icon":null}` with `"icon":null,"sandbox":null}`. Do
  **not** add `skip_serializing_if`: `sandbox` always serializes, as `null`
  when absent (same as `icon`).
- `src/bin/temactl.rs` `format_focused_window`: after the `description` block:
  ```rust
  if let Some(sandbox) = &window.sandbox {
      let field = |value: &Option<String>| value.clone().unwrap_or_else(|| "-".to_string());
      text.push_str(&format!(
          "  Sandbox: {} app={} instance={}\n",
          field(&sandbox.engine),
          field(&sandbox.app_id),
          field(&sandbox.instance_id)
      ));
  }
  ```

### Tests
- `snapshot.rs`: `focused_window_reports_the_sandbox_of_its_client`: use the
  existing fixture that maps a focused toplevel (the one used by the test that
  asserts `window.app_id == "Alacritty"`, ≈`:370`; its client is
  `test_client_and_dispatcher(1)`), then
  `state.set_client_security_context(ClientId::from_raw(1), Some(metadata))` → the
  snapshot's `window.sandbox` equals the three values. A second assertion with
  no metadata → `None`.
- `temactl.rs`: `focused_window_prints_the_sandbox_line`: `window()` with
  `sandbox: Some(WindowSandbox { engine: Some("org.flatpak"), app_id: Some("org.example.App"), instance_id: None })`
  → output contains `"  Sandbox: org.flatpak app=org.example.App instance=-\n"`;
  `window()` unchanged → no `"Sandbox:"`.
- `proto.rs` (or wherever existing serde round-trip tests live): a `Window` JSON
  without `"sandbox"` deserializes with `sandbox == None`.

**Done when:** build + tests green.

**Commit** (stage only this phase's files by name; message exactly):
```
Show sandbox metadata of the focused window over IPC

The IPC Window gains a sandbox field with the engine, app id and instance id
of a client that connected through a security context, absent for normal
clients. temactl prints a sandbox line for the focused window when it is
set.
```

---

## Open questions (defaults are already written above)

- **Q1, Q2 — settled** (user): allow list as in Decisions, not configurable;
  keyboard-shortcuts-inhibit allowed.
- **Q3 — IPC exposure.** Default: `Window.sandbox` + one `temactl` line + log.
  Alternative: log only (drop Phase 4).
