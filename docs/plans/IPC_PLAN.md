# tema IPC + `temactl` — implementation plan

## Goal

Give external programs (first of all Waybar) a way to read compositor state that
no Wayland protocol exposes: the focused window's title and app id, and a
JSON view of workspaces and outputs, with a live event stream.

Waybar uses it through its generic `custom` module. **Waybar is not modified.**

```jsonc
// ~/.config/waybar/config.jsonc
"custom/window": {
  "exec": "temactl waybar window",
  "return-type": "json",
  "max-length": 60
}
```

Workspaces and the taskbar keep using Waybar's `ext/workspaces` and
`wlr/taskbar`, which tema already supports over Wayland protocols.

## Decisions (already settled, do not revisit)

- **Wire format: newline-delimited JSON (niri-style).** One JSON object per
  line in both directions, UTF-8, `\n` terminated. One Unix stream socket for
  requests and events. A `subscribe` request turns the connection into an event
  stream. This needs `serde_json` as a new dependency. Nothing else new.
- **Separate `temactl` binary** at `src/bin/temactl.rs`. It must not link to
  anything heavy. It shares **only** the wire module (`src/ipc/proto.rs`), which
  it pulls in with `#[path = "../ipc/proto.rs"] mod proto;`. So `proto.rs` may
  only depend on `std`, `serde` and `serde_json`, never on `crate::…`.
  The crate has no `[lib]`. Do not add one.
- **Scope of v1:** read-only queries, event subscription, and a Waybar output
  mode in `temactl`. **No** commands or actions over IPC, **no** keyboard
  layout, **no** binding modes. Those come later and the protocol must leave
  room for them (see "Forward compatibility").
- **Socket path:** `$XDG_RUNTIME_DIR/<WAYLAND_DISPLAY_NAME>.ipc.sock`, so
  `/run/user/1000/tema-0.ipc.sock` today. Fall back to `/tmp` like
  `ClientManager::new` does. Children get it in `TEMA_SOCK`. `temactl` reads
  `TEMA_SOCK` first and falls back to the same computed path.
- **Access control:** the socket is created with mode `0600`, and the runtime
  dir is `0700`. No SO_PEERCRED checks.
- **Change tracking is snapshot + diff**, not event plumbing at every call
  site. A few hook points mark IPC state dirty. The server rebuilds a small
  snapshot once per dirty batch and sends one event for each topic that changed.
  This keeps the risk of missing an update low and makes duplicate events
  impossible.
- **Tests:** unit tests with the existing `test_support::state_for_tests` and
  `Dispatcher` helpers, plus pure tests for `proto.rs` and `temactl`'s
  formatting. Each phase ends with `cargo build` and `cargo test` green
  (nightly toolchain, as the rest of the repo).

## What already exists (reuse, do not rebuild)

- **Socket accept loop pattern:** `src/clients.rs`. `ClientManager::bind`
  (stale-socket removal, `UnixListener::bind`), `dispatch_accept` with
  `IoUringAction::Accept`, `stop` and `unlink_socket`, and per-connection model
  instances through `dispatcher.start_model(id, model)` / `stop_model(id)` /
  `dispatch_to(id, action)`. Instance ids are declared with
  `model_instance_id!` (see `ClientReaderId` in `src/clients.rs`, `DbusReaderId`
  in `src/dbus.rs`).
- **Socket I/O through io_uring:** `IoUringAction::{ReadSome, Recvmsg, Sendmsg,
  Write, Cancel, Accept}` in `src/io_uring/model.rs`. Completions come back
  through `Redispatcher::to::<Model>` or `to_instance`. A small single-instance
  model to copy for start/stop shape: `ConfigWatcher` in `src/config.rs`
  (`impl Model for ConfigWatcher`).
- **Model registration:** `src/main.rs` `start_compositor` (`runner.add_model`,
  `dispatcher.start::<…>()`).
- **Child environment:** `src/process/mod.rs` `session_variables()` feeds both
  `default_environment()` (every spawn) and `activation_environment()` (D-Bus
  and systemd). `WAYLAND_DISPLAY_NAME` is in `src/clients.rs`.
- **State to read:**
  - `State.outputs: IndexMap<OutputId, Output>`, with `Output.name`, `make`,
    `model`, `description`, `enabled`, `x`, `y`, `scale`, `current_mode`, …
    (`src/state.rs` ~line 294).
  - `State.workspace_groups` (`WorkspaceGroup { outputs, workspaces,
    active_workspace, … }`) and `State.workspaces` (`Workspace { stable_id,
    name, coordinates, group, root_surfaces, … }`), `state.workspace_is_active(id)`.
  - `state.focused_window() -> Option<WindowId>`. `state.managed_window_state(window)`
    gives `workspace_id`, `mode` (tiled/floating) and `fullscreen`.
  - Titles and app ids are already cached per window in `src/capture.rs`
    `CaptureRegistry` (`by_window: BTreeMap<WindowId, ToplevelKey>`,
    `toplevels`, `ToplevelRecord { title, app_id, activated, fullscreen, … }`).
    Those fields are private, so add one `pub(crate)` read accessor (Phase 2).
- **Natural hook points for change tracking** (Phase 4):
  - `ClientManagerAction::WorkspaceStateChanged` handler in `src/clients.rs`
    (~line 488). It is dispatched after every workspace publish (activation,
    window moved, window mapped or unmapped). See
    `publish_workspace_state_changed` in
    `src/wayland_objects/ext_workspace_manager_v1.rs`.
  - `ClientManagerAction::OutputStateChanged` / `OutputRemoved` handlers in
    `src/clients.rs`.
  - `src/capture.rs`: `apply_activated` (keyboard-focus changes),
    `update_window_detail` (title / app id changes), `announce_toplevel`,
    `close_toplevel`, `note_window_state` (fullscreen / maximized).

---

## Protocol v1 (reference for all phases)

Every message is one JSON object on one line.

### Requests (client → tema)

```json
{"request":"version"}
{"request":"outputs"}
{"request":"workspaces"}
{"request":"focused_window"}
{"request":"subscribe","events":["focused_window","workspaces","outputs"]}
```

Serde shape: `#[serde(tag = "request", rename_all = "snake_case")] enum Request`.
`subscribe.events` is a list of `Topic` (`snake_case` enum). An empty list
means all topics.

### Replies (tema → client, exactly one per request, in order)

```json
{"ok":{"version":{"compositor":"0.1.0","protocol":1}}}
{"ok":{"outputs":[Output, …]}}
{"ok":{"workspaces":[Workspace, …]}}
{"ok":{"focused_window":Window}}      // or {"ok":{"focused_window":null}}
{"ok":"subscribed"}
{"error":"unknown request `foo`"}
```

Serde shape: `enum Reply { Ok(Response), Error(String) }` with
`#[serde(rename_all = "snake_case")]`, and `Response` externally tagged and
`snake_case`. A malformed line or unknown request gets an `error` reply and the
connection **stays open**.

### Events (tema → subscribed client)

Right after `{"ok":"subscribed"}`, tema sends one event per subscribed topic
with the **current** state. Clients never have to race a query against the
stream. After that, an event is sent only when that topic's value actually
changed.

```json
{"event":"focused_window","window":Window|null}
{"event":"workspaces","workspaces":[Workspace, …]}
{"event":"outputs","outputs":[Output, …]}
```

Serde shape: `#[serde(tag = "event", rename_all = "snake_case")] enum Event`.
After `subscribe`, further requests on that connection get an `error` reply
(`"connection is subscribed"`). Clients open a second connection for queries.

### Objects

```jsonc
// Window
{
  "id": 12,                 // WindowId as u64 (index_map_id `as_u64`), stable while the window lives
  "title": "nvim — ~/src",
  "app_id": "Alacritty",
  "workspace": "ws-1-2",    // Workspace.stable_id, null if unmanaged
  "output": "DP-1",         // output name of that workspace's group (first), null if none
  "floating": false,
  "fullscreen": false
}
// Workspace (sorted by output name, then by order in WorkspaceGroup.workspaces)
{
  "id": "ws-1-2",           // stable_id
  "name": "2",
  "index": 2,               // 1-based position in its group, matching `workspace-index` bindings
  "coordinates": [1],
  "outputs": ["DP-1"],      // names of the group's outputs, sorted; [] when not in a group
  "active": true,           // state.workspace_is_active
  "focused": true,          // contains the focused window
  "windows": 3              // root_surfaces.len()
}
// Output (sorted by name, enabled and disabled both listed)
{
  "name": "DP-1", "make": "…", "model": "…", "description": "…",
  "enabled": true,
  "x": 0, "y": 0,           // logical position
  "width": 2560, "height": 1440,   // current mode in physical pixels
  "refresh_mhz": 239960,
  "scale": 1.25,
  "active_workspace": "ws-1-2"     // or null
}
```

Do **not** include anything that changes with pointer motion (for example
`State::active_output_id`, which follows the pointer). Otherwise subscribers
get an event storm.

### Forward compatibility

- Clients ignore unknown fields and unknown events. `proto.rs` deserializes
  without `deny_unknown_fields`.
- `protocol` in `version` is bumped only for breaking changes. Adding requests,
  events, topics or fields is not breaking.
- A later `{"request":"action", …}` (running `CompositorAction`s) and a
  `keyboard_layout` topic are planned. Keep `Request`, `Topic` and `Event` as
  plain enums so they can be extended.

### Limits

- Max request line: 64 KiB. A longer line closes the connection.
- Max pending outgoing bytes per connection: 1 MiB. A subscriber that stops
  reading and goes past that is disconnected with a `log::warn!`.
- Max simultaneous connections: 64. Extra accepts are closed immediately.
- One write in flight per connection. Further output is queued and flushed when
  the write completes.

---

## Phase 1 — Wire module `src/ipc/proto.rs` + dependency

**Goal:** the shared, pure protocol types. No I/O, nothing from `crate::`.

1. Add `serde_json = "1"` to `[dependencies]` in `Cargo.toml`.
2. Create `src/ipc/mod.rs` (`pub(crate) mod proto;` for now) and add
   `mod ipc;` to `src/main.rs`.
3. `src/ipc/proto.rs` contains:
   - `pub const PROTOCOL_VERSION: u32 = 1;`
   - `Request`, `Topic`, `Reply`, `Response`, `Event`, `Window`,
     `Workspace`, `Output`, `Version`, exactly as described in "Protocol v1".
     Derive `Serialize, Deserialize, Debug, Clone, PartialEq`.
   - `pub fn encode_line<T: Serialize>(value: &T) -> Vec<u8>`: JSON plus `\n`.
     `serde_json` never emits raw newlines, so a line is always one message.
   - `pub struct LineBuffer` with `push(&mut self, bytes: &[u8])`,
     `next_line(&mut self) -> Result<Option<String>, LineError>` and
     `LineError::{TooLong, InvalidUtf8}`, enforcing `MAX_LINE = 64 * 1024`.
     The compositor and `temactl` both use it.
   - `pub fn socket_path() -> PathBuf`: `$TEMA_SOCK` if set and non-empty,
     else `$XDG_RUNTIME_DIR` (or `/tmp`) joined with
     `format!("{DISPLAY_NAME}.ipc.sock")`. `proto.rs` cannot see `crate::clients`,
     so define `pub const DISPLAY_NAME: &str = "tema-0";` there and add a
     test (in `src/ipc/mod.rs`, which may use `crate::`) asserting it equals
     `crate::clients::WAYLAND_DISPLAY_NAME`.
   - `pub const SOCKET_ENV: &str = "TEMA_SOCK";`
4. Tests, in `proto.rs` under `#[cfg(test)]`:
   - Golden strings: each request in the reference serializes or parses to
     exactly the JSON shown above (field order as listed).
   - Round-trip for every `Event` and `Reply` variant.
   - Unknown fields are ignored. An unknown `request` tag is an error.
   - `LineBuffer`: split across pushes, several lines in one push, `\r\n`
     tolerated (strip the `\r`), too-long line, invalid UTF-8.
   - `socket_path` with and without `TEMA_SOCK`. Tests that set env vars
     must hold a shared mutex, because tests run in parallel.

**Done when:** `cargo test ipc::` passes and nothing outside `src/ipc/` changed
except `Cargo.toml` and the `mod ipc;` line.

---

## Phase 2 — Snapshot builder `src/ipc/snapshot.rs`

**Goal:** a pure function from `&State` to the protocol objects. No I/O.

1. In `src/capture.rs`, add one read accessor and keep the fields private:

   ```rust
   pub(crate) struct ToplevelInfo<'a> { pub title: &'a str, pub app_id: &'a str, pub fullscreen: bool }
   pub(crate) fn toplevel_info(state: &State, window: WindowId) -> Option<ToplevelInfo<'_>>
   ```

   It returns `None` for unknown or `closed` records.
2. `src/ipc/snapshot.rs`:

   ```rust
   #[derive(Clone, Debug, PartialEq, Default)]
   pub(crate) struct IpcSnapshot {
       pub focused_window: Option<proto::Window>,
       pub workspaces: Vec<proto::Workspace>,
       pub outputs: Vec<proto::Output>,
   }
   pub(crate) fn build(state: &State) -> IpcSnapshot
   pub(crate) fn topic(snapshot: &IpcSnapshot, topic: proto::Topic) -> proto::Event
   ```

   - `focused_window`: `state.focused_window()`, then `capture::toplevel_info`
     for title, app id and fullscreen, and `state.managed_window_state` for
     workspace and floating. The output is the first (sorted) output name of
     that workspace's group.
   - `workspaces` and `outputs`: follow the field rules and sort orders in
     "Objects". Use `WorkspaceGroup.workspaces` order for `index`.
   - Output size is `current_mode` (look at `OutputMode` for the field names).
     For `scale`, convert `FractionalScale` to `f64` with its existing helper
     (grep `impl FractionalScale`).
   - Must be deterministic: no `HashMap` iteration order in the output.
3. Tests (`#[cfg(test)]` in `snapshot.rs`, using `state_for_tests` and the
   helpers other tests already use to add outputs and map windows; grep
   `fn .*for_tests` and existing tests in `src/state.rs` / `src/tiling.rs`):
   - Empty state gives no focus and empty lists.
   - One output with its four default workspaces: indexes 1..4, exactly one
     `active`.
   - A mapped and focused window shows up as `focused_window` with the right
     title, app id and workspace, and that workspace is `focused` with
     `windows == 1`. Use `test_set_identity` from `src/wayland_objects/xdg_surface.rs`
     to set the title and app id.
   - `build` called twice on the same state gives equal snapshots.

**Done when:** tests pass, and `snapshot.rs` has no I/O and no dispatcher use.

---

## Phase 3 — IPC server model (queries only)

**Goal:** tema listens on the IPC socket and answers `version`, `outputs`,
`workspaces` and `focused_window`. `subscribe` replies
`{"error":"not implemented"}` for now.

1. `src/ipc/server.rs`:
   - `pub struct IpcServer` (single model) holds the `UnixListener`, path,
     `accept_op_id`, `accepting`, `unlinked`, the set of live
     `IpcConnectionId`s, and `next_id`. Copy the shape of `ClientManager`
     (`bind`, `dispatch_accept`, `stop`, `unlink_socket`).
   - `IpcServer::new() -> Result<Box<Self>, IpcBindError>`: path from
     `proto::socket_path()` **ignoring** `TEMA_SOCK` (tema decides the path;
     add `proto::default_socket_path()` for this). Remove a stale socket, bind,
     then `chmod 0600` (`std::fs::set_permissions`).
   - `pub enum IpcServerAction { Start, NewConnection { fd: RawFd }, RearmAccept, ConnectionClosed { id: IpcConnectionId }, Stop }`.
     `Refresh` is added in Phase 4.
   - Over 64 connections: close the new fd and `log::warn!` once per burst.
2. `src/ipc/connection.rs`:
   - `model_instance_id!(pub(crate) IpcConnectionId => IpcConnection);`
   - `IpcConnection { id, fd: OwnedFd, read_buf: Box<[u8]>, lines: proto::LineBuffer, out_queue: VecDeque<u8>, write_in_flight: bool, closing: bool, subscribed: Option<BTreeSet<Topic>> }`.
   - Reads: `IoUringAction::ReadSome` (or `Recvmsg`; follow what
     `ClientReader` does for its socket) into a 4 KiB buffer, with
     `Redispatcher::to_instance`. A read of 0 bytes, or an error, closes the
     connection.
   - For each complete line: parse a `proto::Request`, build the reply from
     `snapshot::build(state)`, and `encode_line` it into `out_queue`. A parse
     error gives an `error` reply. `LineError::TooLong` closes the connection.
   - Writes: one `Sendmsg` with no fds (or `Write`, whichever the codebase
     already uses on stream sockets) for the queued bytes. On completion, drop
     the written prefix (handle short writes) and send the rest. Over 1 MiB
     queued, close.
   - Close: cancel the in-flight ops (`IoUringAction::Cancel`), then
     `dispatcher.dispatch(IpcServerAction::ConnectionClosed { id })`. The
     server calls `stop_model(id)`. Make sure a late completion cannot reach a
     stopped instance. Look at how `ClientReader` and `ClientManager::close_client`
     handle this, and do the same.
3. Wire it up:
   - `src/main.rs`: create it after `ClientManager::new()`. A bind failure is
     **not** fatal: `log::error!` and continue without IPC. Then
     `runner.add_model(...)` and `dispatcher.start::<ipc::IpcServer>()`.
   - Stopping: `IpcServer` has `const STOP`, like `ConfigWatcher`, so the
     runner stops it on shutdown and the socket is unlinked.
   - `src/process/mod.rs` `session_variables()`: add
     `(proto::SOCKET_ENV, default_socket_path())`. Update the existing test
     `default_environment_is_wayland_and_leaves_display_unset`, which lists
     the expected keys.
4. Tests:
   - Line handling as a pure function, for example
     `fn handle_line(state: &State, line: &str) -> Vec<u8>`: each query
     returns the right reply JSON, garbage returns an `error` and nothing
     panics.
   - Connection state machine: `out_queue` accounting with short writes, and
     the over-limit close. Test the logic as plain methods without a real ring.
5. Manual check, documented in the PR description, not automated:

   ```
   printf '{"request":"workspaces"}\n' | socat - UNIX-CONNECT:$TEMA_SOCK
   ```

**Done when:** tests pass. A nested or real tema answers all four queries over
`socat`, the socket is `0600`, and it disappears on quit.

---

## Phase 4 — Change tracking and `subscribe`

**Goal:** subscribers receive the initial state, then one event each time a
topic's value changes.

1. Dirty flag in `State`: `pub ipc_dirty: bool`. Add it to `State::new` and to
   the test constructors. In `src/ipc/mod.rs`:

   ```rust
   pub(crate) fn mark_dirty(state: &mut State, dispatcher: &mut Dispatcher) {
       if !state.ipc_dirty {
           state.ipc_dirty = true;
           dispatcher.dispatch(IpcServerAction::Refresh);
       }
   }
   ```

   Many changes in one runner turn produce one `Refresh`. If the IPC server
   failed to start, the action must be dropped harmlessly. Check what the
   runner does with an action for a model that isn't registered. If it logs
   or panics, keep an `ipc_enabled` flag in `State` and skip the dispatch.
2. Call `ipc::mark_dirty` from these places:
   - `src/clients.rs`: the `WorkspaceStateChanged`, `OutputStateChanged`
     and `OutputRemoved` handlers in `ClientManager::process`.
   - `src/capture.rs`: `apply_activated` (only when `changes` is non-empty, or
     always, because the diff absorbs it), `update_window_detail`,
     `announce_toplevel`, `close_toplevel`, `note_window_state`.
   - If a test in step 5 shows a missed case (for example, a floating toggle
     doesn't reach `WorkspaceStateChanged`), add a call where that state
     changes and note it in a code comment.
3. `IpcServer` keeps `last: IpcSnapshot`. On `Refresh`:
   - Clear `state.ipc_dirty` and build a new snapshot.
   - For each topic whose part changed, build the `Event` once with
     `encode_line`, then `dispatch_to` each subscribed connection whose topic
     set contains it: `IpcConnectionAction::Send(Rc<[u8]>)`.
   - Store the new snapshot.
   - Skip all this work when there are no subscribers, but still update `last`.
4. `subscribe` in `IpcConnection`: store the topic set (empty means all),
   reply `"subscribed"`, then queue the initial event for each topic from a
   fresh `snapshot::build(state)`. Later requests on that connection get
   `{"error":"connection is subscribed"}`. The connection also tells the server
   it subscribed (`IpcServerAction::Subscribed { id, topics }`), so the server
   knows whom to send events to.
5. Tests:
   - The `Refresh` diff: changing only a title produces only a `focused_window`
     event, and calling `Refresh` again with no change produces nothing.
   - `mark_dirty` twice in a turn queues exactly one `Refresh` (inspect the
     test `Dispatcher` queue the way other tests do).
   - Integration-style through the real hook points, using the same helpers as
     Phase 2: map and focus a window, change its title, switch workspace,
     close the window. After draining the dispatcher, the events are exactly
     the expected sequence.

**Done when:** tests pass, and `temactl`-less manual check works:

```
printf '{"request":"subscribe","events":[]}\n' | socat - UNIX-CONNECT:$TEMA_SOCK
```

That command prints the initial state, then live updates on focus, title and
workspace changes, and nothing while the mouse merely moves.

---

## Phase 5 — `temactl` binary (generic CLI)

**Goal:** a small std-only CLI. No clap: parse arguments by hand.

1. `src/bin/temactl.rs` with `#[path = "../ipc/proto.rs"] mod proto;`. Check
   that `cargo build --bin temactl` doesn't compile the compositor modules.
   Blocking `std::os::unix::net::UnixStream` I/O and `std::io::BufRead::lines`
   are fine here.
2. Commands:

   ```
   temactl version                 # client + compositor + protocol versions
   temactl outputs        [-j]
   temactl workspaces     [-j]
   temactl focused-window [-j]
   temactl subscribe [TOPIC…]      # raw JSON event lines on stdout, flush each line
   temactl waybar …                # Phase 6
   temactl -h | --help
   ```

   - Without `-j`, print a short human-readable table or text.
   - With `-j`, print the `ok` payload as one line of compact JSON, so it
     pipes straight into `jq`.
   - On an `error` reply: print to stderr, exit 1. Can't connect: print
     `temactl: cannot connect to <path>: <err> (is tema running?)`, exit 2.
   - Bad usage: exit 64 with usage text.
3. Tests (`#[cfg(test)]` in `temactl.rs`): argument parsing, and the
   human-readable formatting of fixed `proto` values.

**Done when:** `cargo build --release` produces `target/release/temactl` and
the commands work against a running tema.

---

## Phase 6 — Waybar mode (`temactl waybar …`)

**Goal:** output that Waybar's `custom` module with `"return-type": "json"`
consumes directly. Nothing to change in Waybar.

1. `temactl waybar window [--format FMT] [--tooltip-format FMT] [--empty TEXT] [--no-escape] [--once]`
   - Subscribes to `focused_window`. For each event, prints one line:
     `{"text":…, "tooltip":…, "alt":app_id, "class":[…]}`.
   - The format placeholders are `{title}`, `{app_id}`, `{workspace}` and
     `{output}`. The defaults are `--format '{title}'` and
     `--tooltip-format '{app_id}: {title}'`.
   - `class` contains `"empty"` when there is no focused window, `"fullscreen"`
     and/or `"floating"` when they apply, and the app id lowercased, with
     anything outside `[a-z0-9_-]` turned into `-`, so users can style per
     app in CSS.
   - With no focus, `text` is `--empty` (default `""`). Waybar hides a custom
     module whose text is empty.
   - Pango-escape `&`, `<`, `>`, `'` and `"` in the substituted values, unless
     `--no-escape` is given. Waybar parses `text` as markup, and window titles
     contain these characters.
   - Print a line only when it differs from the previous one, and flush stdout
     after each line.
   - `--once`: print the current state once and exit. This is for Waybar
     `interval` setups and for tests.
2. **Reconnect:** if the socket closes or can't be reached, print one "empty"
   line (so the bar doesn't show a stale title), then retry every 1 s forever.
   That way tema restarts and a Waybar started before tema both just work.
   `--once` doesn't retry: exit 2.
3. Ignore `SIGPIPE`-style write errors on stdout by exiting 0. Waybar
   closing the pipe is normal.
4. Tests: placeholder substitution, escaping, class computation, the "print
   only on change" logic, and `--once` output, all with fixed `proto::Window`
   values.

**Done when:** this config shows the focused title live in a real Waybar on
tema, and it survives restarting tema:

```jsonc
"custom/window": { "exec": "temactl waybar window", "return-type": "json", "max-length": 60 }
```

---

## Phase 7 — Documentation

1. `README.md`: an "IPC and status bars" section with the socket path,
   `TEMA_SOCK`, `temactl` commands, and the Waybar snippet. Recommend
   `ext/workspaces` + `wlr/taskbar` + `custom/window`.
2. `ARCHITECTURE.md`: a short section on the IPC models (`IpcServer`,
   `IpcConnection` instances, dirty flag, snapshot diff, hook points) and how
   to add a new topic: field in `IpcSnapshot`, `Topic` and `Event` variant,
   and a `mark_dirty` call where that state changes.
3. `config.toml.example`: nothing (IPC has no config in v1).

**Done when:** the docs match the shipped behaviour. Spot-check every command
and JSON example in them by running them.

---

## Out of scope / later

- `{"request":"action", …}` that reuses `config::compositor_action_from_file`,
  so `temactl action workspace-index 2` works for Waybar `on-click` and
  scripts.
- Keyboard layouts: `xkb.rs` hardcodes `"us"`. That needs config for layouts,
  a switch action, and then a `keyboard_layout` topic plus
  `temactl waybar language`.
- `windows` query (all windows). `wlr/taskbar` covers it for Waybar today.
- `ext-workspace`: send the `id` event and `urgent` state. That's separate
  work in `src/wayland_objects/ext_workspace_handle_v1.rs`.
- `ext_background_effect_manager_v1` for Waybar's `blur` option.
