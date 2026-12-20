# `content-type-v1` — implementation plan

## Goal

Implement `content-type-v1`
(`/usr/share/wayland-protocols/staging/content-type/content-type-v1.xml`, already
generated in `src/protocol_generated.rs`) as a version 1 global:

| Interface | Requests (opcode) | Errors |
|---|---|---|
| `wp_content_type_manager_v1` | `destroy` (0), `get_surface_content_type(id: new_id<wp_content_type_v1>, surface: object<wl_surface>)` (1) | `already_constructed` = 0 |
| `wp_content_type_v1` | `destroy` (0), `set_content_type(content_type: uint enum type)` (1) | none |

Enum `wp_content_type_v1.type`: `none` = 0, `photo` = 1, `video` = 2, `game` = 3. No events.

What tema does with it:

1. The objects exist; the content type is double-buffered `wl_surface` state that
   travels in the commit queue's `ContentUpdate` and is applied with it (phase 1).
2. The connector `content type` KMS property follows the content type of the
   fullscreen window on that output, on connectors that have the property; a new
   `general.send_content_type` turns it off (phase 2). Writes are rate-limited to one
   per output per second, woken by a new `ContentTypeTimer` model (phase 3).
3. A VRR mode setting `general.vrr` / `[output.vrr]` with `"on"` (today's behavior,
   default), `"off"` and `"auto"`: in `auto`, adaptive sync is on only while the output
   shows a fullscreen window whose content type is video or game (phase 4).
4. IPC `Window.content_type`, a `temactl focused-window` line, ARCHITECTURE.md (phase 5).

**Prerequisite:** none beyond the tree as it is. The generated types already exist,
and `src/wayland_objects/mod.rs` already has the two `fake_obj!` stubs
`{ wp_content_type_manager_v1, WpContentTypeManagerV1 },` and
`{ wp_content_type_v1, WpContentTypeV1 },`. Phase 0 of `PROTOCOLS_ROUND2_PLAN.md`
does not touch them. `SINGLE_PIXEL_BUFFER_PLAN.md` runs before this plan and edits the
same lists in `mod.rs`, `globals.rs` and `security_context.rs`: insert next to the
named neighbors, not at fixed line numbers.

Do the phases **in order**, one commit per phase. After each: `cargo build` and
`cargo test` pass with **no new compiler warnings** (`cargo fmt` before committing).
Every design choice is made below; decisions marked **DEFAULT** are open questions for
the user (listed at the end): **implement the DEFAULT; do not wait.** If the code
differs from what this plan says (a function is gone, a signature differs, a block is
not near the hinted line), **stop and report** instead of improvising. Line numbers
are hints taken at commit `69d73c8`; search for the named symbol.

Reference implementations (behavior only):
- Hyprland `~/github/Hyprland/src/protocols/ContentType.cpp` (objects; manager error
  `already_constructed`), `src/render/Renderer.cpp:2588-2685`
  `handleFullscreenSettings` (`setContentType(NContentType::toDRM(fullscreen window's
  type or NONE))`, gated by `render:send_content_type`, default on),
  `src/protocols/types/ContentType.cpp:44` `toDRM` (none→Graphics, photo→Photo,
  video→Cinema, game→Game), `src/config/shared/monitor/MonitorRuleManager.cpp:250-258`
  (`misc:vrr` 2 = fullscreen, 3 = fullscreen with content type video or game).
- aquamarine `~/github/aquamarine/src/backend/drm/impl/Atomic.cpp:167` (writes
  `content type` only when the connector has the property) and
  `src/backend/drm/DRM.cpp:2008-2030` (a failed non-modeset commit is retried with
  `ALLOW_MODESET`: a content type change needs a modeset-capable commit).
- Linux `drivers/gpu/drm/drm_connector.c:1232` (property name `"content type"`, enum
  No Data=0, Graphics=1, Photo=2, Cinema=3, Game=4),
  `drivers/gpu/drm/i915/display/intel_atomic.c:142` and
  `drivers/gpu/drm/amd/display/amdgpu_dm/amdgpu_dm.c:8348` (a changed content type sets
  `mode_changed`, so the commit needs `DRM_MODE_ATOMIC_ALLOW_MODESET`).
- jay `~/github/jay/src/ifs/wp_content_type_v1.rs`, `wp_content_type_manager_v1.rs`,
  `src/ifs/wl_surface.rs:1700` (stores the type as double-buffered surface state only;
  an unknown value is a client error).

---

## Decisions (settled, do not revisit)

**Protocol**
- `already_constructed` is raised on the manager while the surface **currently** has a
  live `wp_content_type_v1` (Hyprland, jay). After that object is destroyed a new one
  may be created. Raised with
  `client.protocol_violation_disconnect(dispatcher, self.id.into(), wp_content_type_manager_v1::Error::AlreadyConstructed as u32, msg)`.
- `set_content_type` writes the surface's **pending** content type. The pending value
  is persistent (it is not reset after a commit), exactly like the tearing hint
  (`Pending::presentation_hint`). Each commit copies it into its `ContentUpdate`; the
  apply sets the surface's committed content type.
- `wp_content_type_v1.destroy` sets the pending content type to `none` (spec: "equivalent
  to setting the content type to none, including double buffering semantics"); the
  committed value changes at the next commit.
- An unknown `content_type` value: DEFAULT — `client.protocol_violation_disconnect(dispatcher, self.id.into(), wl_display::Error::InvalidMethod as u32, msg)`.
  (The spec has no error code for it; jay errors too; `zwp_text_input_v3` uses
  `InvalidMethod` for bad arguments.)
- Destroying the `wl_surface` makes the object inert (spec): later requests do nothing,
  `destroy` only deletes the id. Destroying the manager does not affect objects made
  through it.
- Synchronized subsurfaces cache the content type like any other commit state
  (`ContentUpdate::merge` keeps the newest).

**Sandbox** (user decision): `wp_content_type_manager_v1` is **allowed** for
sandboxed clients. It is a per-surface hint with no information leak and no global
effect beyond the client's own fullscreen window. (Hyprland's
`isGlobalPrivileged` whitelist does not list `contentType`, so Hyprland hides it;
tema differs on purpose so Flatpak games and video players can use it.)

**Which content type counts** (DRM property and VRR auto)
- The content type of an output is the committed content type of the **root
  `wl_surface`** of the fullscreen window of that output's active workspace
  (`workspace.layout.fullscreen`), the same lookup as `State::classify_tearing_candidate`.
  Subsurfaces' content types are stored but never read. No fullscreen window → `none`.
- While the session lock gates input (`state.session_lock.input_gated()`), the output
  shows the lock screen: content type `none`.
- A live workspace transition is **not** special-cased (DEFAULT: the active workspace
  already is the destination; avoids extra toggles).

**DRM `content type` property** (user decision 2)
- Mapping (DEFAULT for `none`): `none` → 0 "No Data", `photo` → 2 "Photo", `video` → 3
  "Cinema", `game` → 4 "Game". Hyprland sends 1 "Graphics" for `none`; tema sends the
  kernel default "No Data" instead, so "back to none" and "never touched" are the same
  connector state.
- Written only when the connector has the property (`"content type"` in the connector
  property list), like aquamarine.
- Written only on a change, like HDR (`hdr_property_update`): a connector that was never
  programmed and wants "No Data" is left alone, so a desktop that never shows typed
  fullscreen content never writes the property (no behavior change).
- A commit that writes it sets `ALLOW_MODESET` (the drivers flag `mode_changed`), on the
  render path and the direct-scanout path, like HDR (`hdr_needs_modeset`).
- A pending write blocks async (tearing) flips, reported as `AsyncFlipBlock::Color`
  (same family as the HDR infoframe).
- At most one write per output per second (`CONTENT_TYPE_WRITE_INTERVAL`): every write
  is an `ALLOW_MODESET` commit and the global is open to sandboxed clients, so a client
  toggling its type must not cause a modeset storm. A change inside that second is
  written when it ends, woken by a dedicated singleton timer model `ContentTypeTimer`
  (`src/content_type_timer.rs`, shaped like `CommitGateModel`; phase 3).
- A render commit that wrote it and failed with `EINVAL` is retried at once with the
  same plane options without it. Only when that retry succeeds is the output marked
  `content_type_rejected` (warn once; never written again on that output). The frame is
  committed by the retry. Direct scanout does not retry: its failure falls back to the
  composited render path in the same frame, which does.
- After a VT switch (`restore_output`) the programmed value is forgotten, so the next
  frame rewrites a non-"No Data" value another DRM master may have changed.
- `general.send_content_type` (DEFAULT `true`, Hyprland `render:send_content_type`):
  `false` makes every output want "No Data" (resets a previously written value, then
  leaves it). Applies on reload.

**VRR mode** (user decision 3)
- Today tema has **no** VRR setting: `Output::refresh_from_backend` sets
  `vrr_policy_enabled = vrr_capable` (`src/state.rs:449`) and the scheduler runs a
  variable clock whenever the output is capable and has an EDID range
  (`OutputScheduler::sync_mode_from_state`, `src/scheduler/output_scheduler.rs:179-200`).
  That is mode `on`.
- New config, same shape as tearing (`general.allow_tearing` + `[output.tearing]`):
  ```toml
  [general]
  vrr = "on"        # "on" (default, unchanged behavior), "off", "auto"

  [output.vrr]
  "DP-1" = "auto"   # per-connector override; names match wl_output.name, case-sensitive
  ```
  Values are case-insensitive and trimmed (like `general.renderer`); anything else is a
  config error (the load fails, a reload keeps the last good config).
- `off`: never variable. `on`: variable when capable (today). `auto`: variable when
  capable **and** the output's content type (above) is `video` or `game` (Hyprland
  `misc:vrr = 3`).
- The decision is taken where the scheduler already decides (`sync_mode_from_state`),
  so `FrameClockMode::Variable`/`Fixed` and `VRR_ENABLED` follow it through the
  existing path (`DrmOutputModel::render_frame` → `set_output_vrr_enabled`).
  `Output.vrr_policy_enabled` keeps meaning "capable" and is not changed.
- Reload: a change of `general.vrr`, `[output.vrr]` or `general.send_content_type`
  forces a full redraw of every output (so the next frame commits even with no damage)
  and requests a frame (already done for any change).
- A content type change on a fullscreen root forces a full redraw of its output and
  requests a frame, so `VRR_ENABLED` and `content type` are committed even when the
  client's commit had no damage.

**IPC** (user decision 4)
- `proto::Window` gets `#[serde(default = "default_content_type")] pub content_type: String`
  (last field), one of `"none"`, `"photo"`, `"video"`, `"game"`; X11 windows report
  `"none"`. `temactl focused-window` prints `  Content type: game` after the `Modal`
  line, only when it is not `"none"`.
- A content type change on a window's root surface calls `crate::ipc::mark_dirty`.

---

## Generated names (verified in `src/protocol_generated.rs:12792-12925`)

- Ids: `WpContentTypeManagerV1Id`, `WpContentTypeV1Id` (`crate::protocol_generated`).
- `wp_content_type_manager_v1::Request::{Destroy, GetSurfaceContentType { id: WpContentTypeV1Id, surface: WlSurfaceId }}`.
- `wp_content_type_manager_v1::Error::AlreadyConstructed` (= 0).
- `wp_content_type_v1::Request::{Destroy, SetContentType { content_type: u32 }}`.
- `wp_content_type_v1::Type::{None, Photo, Video, Game}` (= 0..3; derives `Clone`, not `Copy`;
  `Type::Video as u32` works on the path).
- `INTERFACE_NAME` / `INTERFACE_VERSION` through `Constants` on
  `crate::wayland_objects::wp_content_type_manager_v1::WpContentTypeManagerV1` and
  `crate::wayland_objects::wp_content_type_v1::WpContentTypeV1`: `"wp_content_type_manager_v1"`, 1
  and `"wp_content_type_v1"`, 1.

If any of these differ, stop and report.

---

## What already exists (reuse, do not rebuild)

- **Template — the tearing hint is the same shape** (manager + per-surface object +
  double-buffered persistent pending value):
  `src/wayland_objects/wp_tearing_control_manager_v1.rs` (global `:14-38`, manager `:40-87`,
  tests `:89-…`: `request`, `dispatch`, `display_error`, `closed` helpers `:113-170`,
  commit by dispatching `wl_surface` opcode 6 `:265`, subsurface test `:341`,
  client-disconnect test `:395`), `src/wayland_objects/wp_tearing_control_v1.rs`.
  Surface side in `src/wayland_objects/wl_surface.rs`: `PresentationHint` `:196`,
  field `tearing_control_object` `:288` (init `:761`), `Pending.presentation_hint` `:408`,
  `cleanup_extension_objects` `:951-971`, `set_/clear_/has_tearing_control_object`
  `:1654-1674`, `set_pending_presentation_hint` / `committed_presentation_hint` /
  `test_set_committed_presentation_hint` `:1898-1908`.
- Commit queue (ARCHITECTURE.md section 28): `ContentUpdate`
  (`src/wayland_objects/wl_surface/content_update.rs`, struct `:6-43`, `new` `:85-112`,
  `merge` `:125-195`; the file does `use super::*`), `WlSurface::capture_commit`
  (`wl_surface.rs:3204-3246`), `WlSurface::apply_content` (`:3014-3055`, `this` is
  resolved at its top). Merge test to copy:
  `repeated_synchronized_cache_updates_compose_latest_state` (`:8838`),
  `merged_cached_update_spans_both_commits` (`:8909`), `WlSurface::test_payload` (`:1044`).
- Post actions: `PostWlSurface` (`wl_surface.rs:99-119`) and its `execute` (`:121-…`);
  `dispatcher.dispatch_post_action(...)` (`src/clients.rs:3563`). They run with nothing
  grabbed.
- Fullscreen lookup: `State::classify_tearing_candidate` (`src/state.rs:3942-3979`):
  `active_workspace_for_output` → `workspaces.try_get(ws)?.layout.fullscreen.as_ref()?.window`
  → `window_root_surface(window)` → `surface.try_ref(self)`.
  `State::force_output_redraw` (`src/state.rs:5278`, private today).
  `crate::drm::request_output(state, output_id, dispatcher)` (`src/drm.rs:5763`).
- DRM: `DrmOutput` (`src/drm.rs:540-574`), HDR as the pattern for a connector property
  written on change: `ProgrammedHdr` / `hdr_property_update` (`:576-600`),
  `PendingColorBlobs` (`:636-643`), `set_output_hdr` (`:2378`), `hdr_needs_modeset`
  (`:2407`), `append_output_color_changes` (`:2413`, ends with
  `self.append_hdr_metadata(...)?; Ok(pending)`), `destroy_pending_color_blobs` and
  `finish_output_color_commit` (`:2586-2640`). Flags: render path
  `render_buffer_commit_flags(pending_modeset.is_some() || self.hdr_needs_modeset(drm_crtc_id))`
  (`:3769`), direct scanout `if self.hdr_needs_modeset(drm_crtc_id) { scanout_flags |= … }`
  (`:4041`). Failure arms: render `Err(error) => { self.destroy_pending_color_blobs(color_blobs); …`
  (`:3853`), scanout `if let Err(error) = self.fd.atomic_commit(scanout_flags, changes) {` (`:4045`).
  Async gate: `AsyncFlipGate` (`:1152`), `async_flip_block_reason` (`:1177`),
  `async_flip_gate` (`:3376`), test fixture `matching_async_gate` (`:12970`, module
  `presentation_timing_tests` `:12508`, explicit `use super::{…}` list).
  `DrmOutput` constructor literal (`:4640-4666`). Connector probe literal
  `Connector { … hdr: connector_hdr_properties(&props), }` (`:5170-5196`), struct
  `Connector` (`:2105-2125`). `force_full_redraw(drm_crtc_id)` (`:2228`).
  `DrmOutputModel::render_frame` (`:6455`): capture block that calls
  `output.pipeline.set_force_full_redraw(true)` (`:6492-6499`), then
  `let scene = state.build_scene_model();`; VRR decision (`:6574-6586`).
- Config: tearing as the pattern — `RuntimeConfig.output_tearing` (`src/config.rs:159`),
  `GeneralConfig.allow_tearing` (`:237`), `OutputConfigFile.tearing` (`:666`),
  `GeneralConfigFile.allow_tearing` (`:845`), compile (`:960-998`), `defaults_with_path`
  (`:1003-1028`), `output_allows_tearing` (`:1042`), `default_allow_tearing` (`:1161`),
  `impl Default for GeneralConfigFile` (`:1275`), `parse_renderer` (`:1289`),
  `reload_from_disk` (`:1591-1662`), tests `tearing_defaults_on_and_a_per_output_value_wins`
  (`:3539`), `reload_requests_a_frame_when_tearing_changes` (`:3746`),
  `output_frame_requested` helper (`:4536`). `RuntimeConfig::parse_for_test(input, &xkb)` (`:1101`).
- Scheduler: `OutputScheduler::sync_mode_from_state` (`src/scheduler/output_scheduler.rs:163-221`),
  test `vrr_capable_output_dispatches_variable_mode_render` (`:558-605`).
- Test support (`src/test_support.rs`): `state_for_tests`, `test_output`, `insert_window`
  (`:65`), `test_client_and_dispatcher`. Fullscreen fixture to copy: `mapped_root` +
  `async_fullscreen` in `src/drm.rs` `tearing_policy_tests` (`:14216-14240`).
  Session lock in tests: `state.session_lock.set_phase_for_tests(crate::session_lock::SessionLockPhase::Locked)` (`src/drm.rs:14569`).
- Globals: `Globals::initialize` list (`src/globals.rs:135-190`). Allow-list:
  `SANDBOX_ALLOWED_INTERFACES` and test `the_allow_list_uses_generated_interface_names`
  (`src/security_context.rs:21-63`, `:110-145`).
- IPC: `proto::Window` (`src/ipc/proto.rs:96-120`), `default_icon_size` (`:43`), fixture
  `window()` (`:358-372`), JSON strings `:448`, `:470`, `:498`; `snapshot::focused_window`
  (`src/ipc/snapshot.rs:41-77`), fixture `mapped_window` (`:459`);
  `temactl` `format_focused_window` (`src/bin/temactl.rs:338-375`), fixture `window()`
  (`:913-929`), format test (`:1240-1285`). `crate::ipc::mark_dirty` (`src/ipc/mod.rs:20`).

---

## Phase 1 — Objects, double-buffered content type, global

**Goal:** the global is advertised (also to sandboxed clients), the content type is
stored as committed surface state through the commit queue. Nothing reads it yet.

Dead code: `ContentType::name` (first used in phase 5) and
`WlSurface::committed_content_type` (first used in phase 2) are defined here; `src/main.rs`
starts with `#![allow(dead_code)]`, so they cause no warning.

`clear_failed_surface_commit` (`wl_surface.rs:2299`) resets the whole `Pending`, which
includes the new `pending.content_type`, exactly as it does for the tearing hint. That
is intended; do not special-case it.

### 1a. New module `src/wayland_objects/wp_content_type_v1.rs`

```rust
//! `wp_content_type_v1`: the double-buffered content type of one surface.
//! See `CONTENT_TYPE_PLAN.md`.

use crate::{
    clients::{Client, ClientDispatcher, RawRequest, Resolved},
    object::{Object, Parser, RequestResult},
    protocol_generated::{wl_display, wp_content_type_v1, WaylandId, WlSurfaceId, WpContentTypeV1Id},
    state::{GrabbedObject, State},
    wayland_objects::wl_display::WlDisplay,
};

/// Double-buffered `wp_content_type_v1` type of a surface. `None` is the protocol default.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum ContentType {
    #[default]
    None,
    Photo,
    Video,
    Game,
}

impl ContentType {
    /// `None` for a value the protocol does not define.
    pub(crate) fn from_wire(value: u32) -> Option<Self> {
        use wp_content_type_v1::Type;
        match value {
            v if v == Type::None as u32 => Some(Self::None),
            v if v == Type::Photo as u32 => Some(Self::Photo),
            v if v == Type::Video as u32 => Some(Self::Video),
            v if v == Type::Game as u32 => Some(Self::Game),
            _ => None,
        }
    }

    /// Lowercase protocol name, used by IPC.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Photo => "photo",
            Self::Video => "video",
            Self::Game => "game",
        }
    }
}

/// One `wp_content_type_v1`. Inert once its surface is destroyed.
#[derive(Debug)]
pub struct WpContentTypeV1 {
    id: WpContentTypeV1Id,
    surface: Resolved<WlSurfaceId>,
}

impl WpContentTypeV1 {
    pub(crate) fn new(id: WpContentTypeV1Id, surface: Resolved<WlSurfaceId>) -> Self {
        Self { id, surface }
    }
}

impl Object for WpContentTypeV1 {
    fn id(&self) -> WaylandId {
        self.id.into()
    }

    fn on(
        mut self: GrabbedObject<Self>,
        client: &mut Client,
        state: &mut State,
        req: RawRequest,
        dispatcher: &mut ClientDispatcher,
    ) -> RequestResult {
        use wp_content_type_v1::Request::*;

        match client.parse::<Self>(req, dispatcher)? {
            SetContentType { content_type } => {
                let Some(content_type) = ContentType::from_wire(content_type) else {
                    client.protocol_violation_disconnect(
                        dispatcher,
                        self.id.into(),
                        wl_display::Error::InvalidMethod as u32,
                        format!("unknown wp_content_type_v1 content type {content_type}"),
                    );
                    return Ok(());
                };
                // The surface may already be gone. The protocol makes this object inert then.
                let Some(mut surface) = self.surface.try_grab(state) else {
                    return Ok(());
                };
                surface.set_pending_content_type(content_type);
            }
            Destroy => {
                let this = client.resolve(self.id, state).unwrap();
                if let Some(mut surface) = self.surface.try_grab(state) {
                    surface.clear_content_type_object(this);
                }
                client.delete_id(&WlDisplay::default(), state, dispatcher, self.id.into());
            }
        }
        Ok(())
    }

    fn on_client_disconnect(
        &mut self,
        client: &mut Client,
        state: &mut State,
        _dispatcher: &mut ClientDispatcher,
    ) {
        let Some(object) = client.resolve(self.id, state) else {
            return;
        };
        if let Some(mut surface) = self.surface.try_grab(state) {
            surface.clear_content_type_object(object);
        }
    }
}
```
If `protocol_violation_disconnect`'s `message: impl AsRef<str>` does not accept a
`String`, pass `&format!(…)`; nothing else changes.

### 1b. New module `src/wayland_objects/wp_content_type_manager_v1.rs`

Copy the shape of `wp_tearing_control_manager_v1.rs` `:1-87`:
- `WpContentTypeManagerV1Global` (unit struct, `new() -> Box<dyn Global>`,
  `interface()` → `(WpContentTypeManagerV1::INTERFACE_NAME, WpContentTypeManagerV1::INTERFACE_VERSION)`,
  `bind` inserts `WpContentTypeManagerV1 { id: id.into() }`).
- `pub struct WpContentTypeManagerV1 { id: WpContentTypeManagerV1Id }`.
- `on`:
  ```rust
  use wp_content_type_manager_v1::Request::*;

  match client.parse::<Self>(req, dispatcher)? {
      Destroy => {
          client.delete_id(&WlDisplay::default(), state, dispatcher, self.id.into());
      }
      GetSurfaceContentType { id, surface } => {
          let surface = client.resolve_or_disconnect(surface, state, dispatcher)?;
          if surface.rref(state).has_content_type_object() {
              client.protocol_violation_disconnect(
                  dispatcher,
                  self.id.into(),
                  wp_content_type_manager_v1::Error::AlreadyConstructed as u32,
                  "wl_surface already has a wp_content_type_v1 object",
              );
              return Ok(());
          }
          let (content_type, _) =
              client.insert_object(state, WpContentTypeV1::new(id, surface));
          surface.grab(state).set_content_type_object(content_type);
      }
  }
  Ok(())
  ```
  Imports: `clients::{Client, ClientDispatcher, RawRequest}`, `globals::Global`,
  `object::{Object, Parser, RequestResult}`,
  `protocol_generated::{wp_content_type_manager_v1, Constants, NewId, WaylandId, WpContentTypeManagerV1Id}`,
  `state::{GrabbedObject, State}`,
  `wayland_objects::{wl_display::WlDisplay, wp_content_type_v1::WpContentTypeV1}`.
  Drop any import the compiler reports unused.

### 1c. `src/wayland_objects/mod.rs`

- Add `pub mod wp_content_type_manager_v1;` and `pub mod wp_content_type_v1;` between
  `pub mod wp_commit_timing_manager_v1;` and `pub mod wp_cursor_shape_device_v1;`.
- Delete the two stub lines `{ wp_content_type_manager_v1, WpContentTypeManagerV1 },`
  and `{ wp_content_type_v1, WpContentTypeV1 },` from `fake_obj! { … }`.

### 1d. `WlSurface` (`src/wayland_objects/wl_surface.rs`)

1. Imports: add `WpContentTypeV1Id` to the `protocol_generated::{…}` list, and
   `wp_content_type_v1::ContentType,` to the `wayland_objects::{…}` list.
   (`content_update.rs` sees `ContentType` through its `use super::*`.)
2. `struct Pending` (`:400`): after `presentation_hint: PresentationHint,` add
   ```rust
   /// `wp_content_type_v1.set_content_type`. Persistent like the tearing hint.
   content_type: ContentType,
   ```
   and in `impl Default for Pending` after `presentation_hint: PresentationHint::Vsync,`:
   `content_type: ContentType::None,`.
3. `struct WlSurface`: after `tearing_control_object: Option<Resolved<WpTearingControlV1Id>>,` (`:288`) add
   ```rust
   content_type_object: Option<Resolved<WpContentTypeV1Id>>,
   /// Content type of the last applied commit.
   committed_content_type: ContentType,
   ```
   and in `WlSurface::new` after `tearing_control_object: None,` (`:761`):
   `content_type_object: None, committed_content_type: ContentType::None,`.
4. `cleanup_extension_objects` (`:951`): after the `tearing_control_object` block add
   ```rust
   if self.content_type_object.take().is_some() {
       self.pending.content_type = ContentType::None;
   }
   ```
5. After `has_tearing_control_object` (`:1672-1674`) add
   ```rust
   /// The caller checked [`Self::has_content_type_object`] first.
   pub(crate) fn set_content_type_object(&mut self, object: Resolved<WpContentTypeV1Id>) {
       self.content_type_object = Some(object);
   }

   /// Destroying the object resets the pending type to `None` (double-buffered).
   pub(crate) fn clear_content_type_object(&mut self, object: Resolved<WpContentTypeV1Id>) {
       if self.content_type_object == Some(object) {
           self.content_type_object = None;
           self.pending.content_type = ContentType::None;
       }
   }

   pub(crate) fn has_content_type_object(&self) -> bool {
       self.content_type_object.is_some()
   }
   ```
6. After `test_set_committed_presentation_hint` (`:1906-1908`) add
   ```rust
   pub(crate) fn set_pending_content_type(&mut self, content_type: ContentType) {
       self.pending.content_type = content_type;
   }

   pub(crate) fn committed_content_type(&self) -> ContentType {
       self.committed_content_type
   }

   #[cfg(test)]
   pub(crate) fn test_set_committed_content_type(&mut self, content_type: ContentType) {
       self.committed_content_type = content_type;
   }
   ```
7. `capture_commit` (`:3204`): after `update.commit_target = self.pending.commit_target.take();` add
   `update.content_type = self.pending.content_type;` (copied, not taken).
8. `apply_content` (`:3014`): after
   `self.apply_xwayland_serial(client, this, update.xwayland_serial, dispatcher);` add
   `self.committed_content_type = update.content_type;`.

### 1e. `ContentUpdate` (`src/wayland_objects/wl_surface/content_update.rs`)

- Field after `commit_target`:
  ```rust
  /// The surface's `wp_content_type_v1` type at capture.
  pub(super) content_type: ContentType,
  ```
- `ContentUpdate::new`: `content_type: ContentType::None,` after `commit_target: None,`.
- `merge`: after `self.commit_target = self.commit_target.max(next.commit_target);` add
  `self.content_type = next.content_type;`.

### 1f. Global and allow-list

- `src/globals.rs`: import `wp_content_type_manager_v1::WpContentTypeManagerV1Global` in the
  `wayland_objects::{…}` list; append `WpContentTypeManagerV1Global::new,` as the
  **last** entry of the array in `Globals::initialize`.
- `src/security_context.rs`:
  - `SANDBOX_ALLOWED_INTERFACES`: insert `"wp_content_type_manager_v1",` right after
    `"wp_tearing_control_manager_v1",`.
  - test `the_allow_list_uses_generated_interface_names`: insert right after the
    `WpTearingControlManagerV1` line
    `<crate::wayland_objects::wp_content_type_manager_v1::WpContentTypeManagerV1 as Constants>::INTERFACE_NAME,`.
  - test `allowed_globals_are_visible`: add
    `assert!(sandbox_may_see("wp_content_type_manager_v1"));`.

### Tests

In `wp_content_type_manager_v1.rs` `#[cfg(test)] mod tests`: copy the helpers
`request`, `dispatch`, `display_error`, `closed` from
`wp_tearing_control_manager_v1.rs` tests (`:113-170`), with one change to `dispatch`:
drain post actions after the request:
```rust
let result = object.on(client, state, request(wire, opcode, args), &mut client_dispatcher);
client_dispatcher.drain_post_actions(client, state);
result
```
Ids: manager 3, surface 4, content type 5 (and 6, 7). `wl_surface.commit` is
`dispatch(…, surface, 6, &[])`. "get" is `dispatch(…, manager, 1, &[id, surface])`,
"set" is `dispatch(…, ct, 1, &[value])`, "destroy" is opcode 0 on either object.
Committed value: `client.resolve(surface, &state).unwrap().rref(&state).committed_content_type()`.

1. `the_global_is_advertised_at_version_one` — like the tearing one:
   `Globals::initialize` contains `WpContentTypeManagerV1::INTERFACE_NAME`; bind creates
   the manager; `.interface() == ("wp_content_type_manager_v1", 1)`.
2. `a_second_object_on_the_same_surface_is_already_constructed` — get 5 ok; get 6 →
   `Ok`, `!client.contains_object(WpContentTypeV1Id::from(6), &state)`,
   `display_error == Some((3, AlreadyConstructed as u32))`, `closed` true.
3. `get_rejects_a_non_surface` — like `get_tearing_control_rejects_a_non_surface`: `Err`, closed.
4. `the_type_applies_on_commit_and_stays_until_changed` — get 5; set `Type::Game as u32`
   → committed `None`; commit → `Game`; commit again → `Game`; set `Type::Video as u32`,
   commit → `Video`.
5. `an_unknown_type_disconnects_and_keeps_the_pending_type` — get 5; set Game; set 9 →
   `Ok`, `display_error == Some((5, wl_display::Error::InvalidMethod as u32))`, closed;
   commit → `Game`.
6. `destroy_reverts_to_none_on_the_next_commit` — get 5, set Game, commit → `Game`;
   destroy 5 → object gone, `!has_content_type_object()`, committed still `Game`;
   commit → `None`; get 7 on the same surface → ok, not closed.
7. `a_synchronized_subsurface_applies_the_type_when_the_parent_commits` — copy
   `a_synchronized_subsurface_applies_the_hint_when_the_parent_commits` (`:341`) with
   `WpContentTypeV1::new(control, child_resolved)` and
   `child_resolved.grab(&mut state).set_content_type_object(...)`: after the child
   commit the child's committed type is `None`, after the parent commit `Game`.
8. `destroying_the_surface_makes_the_object_inert` — get 5; destroy the surface exactly
   as `destroying_the_surface_leaves_an_inert_inhibitor` in
   `zwp_idle_inhibit_manager_v1.rs` (`grab_object::<WlSurface>` + `delete_self` +
   `drain_post_actions`); set Game on 5 → `Ok`, not closed; destroy 5 → `Ok`, object gone,
   not closed.
9. `destroying_the_manager_keeps_the_object` — get 5, destroy manager (opcode 0) → manager
   gone; set Game, commit → `Game`.
10. `client_disconnect_clears_the_surface_link` — copy the tearing test (`:395`) with
    `WpContentTypeV1`; after `on_client_disconnect` the surface's
    `has_content_type_object()` is false.

In `wl_surface.rs` tests:
11. `merged_cached_update_keeps_the_newest_content_type` — like
    `merged_cached_update_spans_both_commits`: first update `test_new(test_payload(None), …)`
    with `content_type = ContentType::Game`, merge; second `ContentUpdate::new(2, 0, …)`
    with `content_type = ContentType::Video`, merge →
    `cached_update.content_type == ContentType::Video`; third with `ContentType::None` →
    `ContentType::None`.

In `wp_content_type_v1.rs`:
12. `from_wire_knows_the_four_protocol_values` — 0..=3 map to None/Photo/Video/Game,
    4 and `u32::MAX` are `None` (the `Option`); `name()` returns the four strings.

**Done when:** build + tests green, no new warnings; the diff touches only
`src/wayland_objects/wp_content_type_v1.rs`, `src/wayland_objects/wp_content_type_manager_v1.rs`,
`src/wayland_objects/mod.rs`, `src/wayland_objects/wl_surface.rs`,
`src/wayland_objects/wl_surface/content_update.rs`, `src/globals.rs`,
`src/security_context.rs`.

**Commit** (stage only this phase's files by name; message exactly):
```
Advertise wp_content_type_manager_v1 and store the content type

Add the content-type-v1 global and wp_content_type_v1 objects. The content
type is double-buffered wl_surface state: each commit captures it into its
ContentUpdate and the apply makes it current. Sandboxed clients may bind
the global. Nothing acts on the content type yet.
```

---

## Phase 2 — Fullscreen content type and the connector `content type` property

**Goal:** the KMS connector `content type` follows the content type of the output's
fullscreen window, on connectors that have the property. `general.send_content_type`
turns it off.

### 2a. `ContentType` helpers (`src/wayland_objects/wp_content_type_v1.rs`)

Add to `impl ContentType`:
```rust
/// `DRM_MODE_CONTENT_TYPE_*` for the connector `content type` property.
/// `None` is 0 "No Data", the kernel default (Hyprland sends 1 "Graphics").
pub(crate) fn drm_value(self) -> u64 {
    match self {
        Self::None => 0,
        Self::Photo => 2,
        Self::Video => 3,
        Self::Game => 4,
    }
}
```
and the post-action target, as a free function after the `impl Object` block:
```rust
/// A surface's committed content type changed. Outputs showing it as their
/// fullscreen root redraw in full, so the next frame commits the connector
/// content type and the VRR state even when the commit had no damage.
pub(crate) fn content_type_applied(
    state: &mut State,
    dispatcher: &mut crate::runner::Dispatcher,
    surface: Resolved<WlSurfaceId>,
) {
    let outputs: Vec<_> = state
        .outputs
        .iter()
        .map(|(output_id, _)| output_id)
        .filter(|output_id| state.output_fullscreen_root(*output_id) == Some(surface))
        .collect();
    for output_id in outputs {
        state.force_output_redraw(output_id);
        crate::drm::request_output(state, output_id, dispatcher);
    }
}
```

### 2b. Surface apply sends the post action (`src/wayland_objects/wl_surface.rs`)

1. `enum PostWlSurface` (`:99`): add
   ```rust
   ContentTypeChanged {
       surface: Resolved<WlSurfaceId>,
   },
   ```
   and in `execute` the arm:
   ```rust
   PostWlSurface::ContentTypeChanged { surface } => {
       crate::wayland_objects::wp_content_type_v1::content_type_applied(
           state, dispatcher, surface,
       );
   }
   ```
2. In `apply_content`, replace the phase 1 line
   `self.committed_content_type = update.content_type;` with
   ```rust
   if update.content_type != self.committed_content_type {
       self.committed_content_type = update.content_type;
       dispatcher.dispatch_post_action(PostWlSurface::ContentTypeChanged { surface: this });
   }
   ```

### 2c. `State` (`src/state.rs`)

1. `fn force_output_redraw` (`:5278`): make it `pub(crate) fn`.
2. After `classify_tearing_candidate` (ends `:3979`) add:
   ```rust
   /// Root surface of the fullscreen window on the output's active workspace.
   pub(crate) fn output_fullscreen_root(&self, output_id: OutputId) -> Option<Resolved<WlSurfaceId>> {
       let workspace_id = self.active_workspace_for_output(output_id)?;
       let window = self
           .workspaces
           .try_get(workspace_id)?
           .layout
           .fullscreen
           .as_ref()?
           .window;
       self.window_root_surface(window)
   }

   /// Committed content type of the output's fullscreen root. `None` without a
   /// fullscreen window and while the session lock hides the desktop.
   pub(crate) fn output_fullscreen_content_type(
       &self,
       output_id: OutputId,
   ) -> crate::wayland_objects::wp_content_type_v1::ContentType {
       use crate::wayland_objects::wp_content_type_v1::ContentType;
       if self.session_lock.input_gated() {
           return ContentType::None;
       }
       self.output_fullscreen_root(output_id)
           .and_then(|surface| surface.try_ref(self))
           .map_or(ContentType::None, |surface| surface.committed_content_type())
   }
   ```
   If `workspaces.try_get(...)` does not return an `Option` usable with `?` here, use the
   same `.and_then` chain as `classify_tearing_candidate`.

### 2d. Config `general.send_content_type` (`src/config.rs`)

1. `GeneralConfig` (`:230`): `pub send_content_type: bool,` after `allow_tearing`.
2. `GeneralConfigFile` (`:838`): `send_content_type: bool,` after `allow_tearing`.
3. Compile (`:967`): `send_content_type: parsed.general.send_content_type,` after
   `allow_tearing: parsed.general.allow_tearing,`.
4. `defaults_with_path` (`:1014`): `send_content_type: GeneralConfig::default_send_content_type(),`
   after `allow_tearing: true,`.
5. `impl GeneralConfig` after `default_allow_tearing` (`:1161`):
   ```rust
   pub fn default_send_content_type() -> bool {
       true
   }
   ```
6. `impl Default for GeneralConfigFile` (`:1284`):
   `send_content_type: GeneralConfig::default_send_content_type(),`.
7. `reload_from_disk` (`:1591`): right after
   `let session_management_changed = next.session_management != state.config.session_management;` add
   ```rust
   // Settings read at render time only: the next frame must commit even without damage.
   let output_policy_changed =
       next.general.send_content_type != state.config.general.send_content_type;
   ```
   and right after `apply_output_settings(state, dispatcher);` add
   ```rust
   if output_policy_changed {
       let output_ids: Vec<_> = state.outputs.iter().map(|(output_id, _)| output_id).collect();
       for output_id in output_ids {
           state.force_output_redraw(output_id);
       }
   }
   ```
   (`changed` is then true, so the existing `request_outputs` for every output follows.)
8. `config.toml.example`, `[general]`, right after `allow_tearing = true`:
   ```toml

   # Send the content type of each output's fullscreen window (wp_content_type_v1) to the
   # display through the connector "content type" property, so a TV can switch to its game
   # or cinema mode. A change needs a modeset-capable commit; turn this off if the screen
   # blanks when a game or a video goes fullscreen. Applies on reload.
   send_content_type = true
   ```

### 2e. DRM (`src/drm.rs`)

Two guards around the write in this phase, both on `DrmOutput` (phase 3 adds the third,
a once-per-second rate limit):
- **write on change** (`content_type_property_update`, like `hdr_property_update`);
- **EINVAL attribution**: on the render path each plane attempt that writes the
  property is followed by the same attempt without it. The property is marked
  rejected only when the attempt without it succeeds right after the one with it
  failed with `EINVAL`. That retry commits the frame, so it is not lost.

1. Constants and pure helpers, next to `hdr_property_update` (`:586`):
   ```rust
   /// `DRM_MODE_CONTENT_TYPE_NO_DATA`, the kernel default of the connector `content type`.
   const DRM_CONTENT_TYPE_NO_DATA: u64 = 0;

   /// Value to write to the connector `content type`, or `None` to leave it alone: a
   /// connector never programmed that wants "No Data", or one already showing the value.
   fn content_type_property_update(programmed: Option<u64>, desired: u64) -> Option<u64> {
       match programmed {
           None if desired == DRM_CONTENT_TYPE_NO_DATA => None,
           Some(current) if current == desired => None,
           _ => Some(desired),
       }
   }

   /// Commit attempts of a render-buffer frame as (damage clips, in-fence, content type).
   /// When the frame writes `content type`, every plane attempt is tried with it and then
   /// once without it, so an EINVAL it causes is told apart from the optional plane props.
   fn render_commit_attempts(
       want_damage_clips: bool,
       want_in_fence: bool,
       writes_content_type: bool,
   ) -> Vec<(bool, bool, bool)> {
       optional_plane_attempts(want_damage_clips, want_in_fence)
           .into_iter()
           .flat_map(|(damage, fence)| {
               writes_content_type
                   .then_some((damage, fence, true))
                   .into_iter()
                   .chain(std::iter::once((damage, fence, false)))
           })
           .collect()
   }

   /// The attempt that succeeded is the retry without `content type` of the plane
   /// configuration that just failed with EINVAL while writing it.
   fn content_type_was_rejected(
       einval_with_content_type: Option<(bool, bool)>,
       attempt: (bool, bool, bool),
   ) -> bool {
       let (damage, fence, content_type) = attempt;
       !content_type && einval_with_content_type == Some((damage, fence))
   }
   ```
2. `struct Connector` (`:2105`): after `pub hdr: Option<ConnectorHdrProperties>,` add
   ```rust
   /// Connector `"content type"` enum property. Absent when the driver does not expose it.
   pub content_type_prop: Option<control::property::Handle>,
   ```
   Probe literal (`:5195`): after `hdr: connector_hdr_properties(&props),` add
   `content_type_prop: props.get("content type").map(|(_, info)| info.handle()),`.
3. `struct DrmOutput` (`:540`): after `hdr_kms_rejected: bool,` add
   ```rust
   /// `content type` value the output should show. "No Data" by default.
   desired_content_type: u64,
   /// Last value a successful commit wrote. `None` means not written since this output
   /// was created or restored after a VT switch.
   programmed_content_type: Option<u64>,
   /// The driver refused `content type` (EINVAL that a retry without it fixed).
   content_type_rejected: bool,
   ```
   Constructor literal (`:4665`), after `hdr_kms_rejected: …,`:
   ```rust
   desired_content_type: DRM_CONTENT_TYPE_NO_DATA,
   programmed_content_type: None,
   content_type_rejected: false,
   ```
4. `impl DrmOutput` (the block with `fn output_name`, `:1672`):
   ```rust
   /// The value `content type` should change to. Phase 3 adds a rate limit on top.
   fn pending_content_type(&self) -> Option<u64> {
       if self.content_type_rejected || self.in_use.connector.content_type_prop.is_none() {
           return None;
       }
       content_type_property_update(self.programmed_content_type, self.desired_content_type)
   }

   /// Value the next non-async commit writes to `content type`, if any.
   fn content_type_update(&self) -> Option<u64> {
       self.pending_content_type()
   }
   ```
5. `impl Drm`, after `set_output_hdr` (`:2378-2399`):
   ```rust
   /// Queues the connector `content type` value.
   pub fn set_output_content_type(&mut self, drm_crtc_id: u32, value: u64) {
       if let Some(output) = self.output_mut(drm_crtc_id) {
           output.desired_content_type = value;
       }
   }

   /// A commit now would write `content type`.
   fn output_content_type_due(&self, drm_crtc_id: u32) -> bool {
       self.output(drm_crtc_id)
           .is_some_and(|output| output.content_type_update().is_some())
   }

   fn note_content_type_rejected(&mut self, drm_crtc_id: u32) {
       if let Some(output) = self.output_mut(drm_crtc_id) {
           if !output.content_type_rejected {
               log::warn!(
                   "output {}: the driver rejected the connector content type; it is no longer set",
                   output.output_name()
               );
           }
           output.content_type_rejected = true;
       }
   }
   ```
6. `PendingColorBlobs` (`:637`): add field `content_type_applied: Option<u64>,`.
7. `append_output_color_changes` (`:2414`): add a parameter
   `include_content_type: bool` after `changes`, and replace the final
   `self.append_hdr_metadata(drm_crtc_id, changes, &mut pending)?;` + `Ok(pending)` with
   ```rust
   self.append_hdr_metadata(drm_crtc_id, changes, &mut pending)?;
   if include_content_type {
       if let Some(output) = self.output(drm_crtc_id) {
           if let (Some(value), Some(property)) =
               (output.content_type_update(), output.in_use.connector.content_type_prop)
           {
               changes.add_property(
                   output.in_use.connector.handler,
                   property,
                   control::property::Value::Unknown(value),
               );
               pending.content_type_applied = Some(value);
           }
       }
   }
   Ok(pending)
   ```
   The direct-scanout caller (`:4028`) passes `true`.
8. `finish_output_color_commit` (`:2596`): inside the block that starts
   `let output = self.output_mut(drm_crtc_id).unwrap();`, just before the block's final
   `(old_gamma_blob, old_ctm_blob, old_hdr_blob)`, add
   ```rust
   if let Some(value) = blobs.content_type_applied {
       output.programmed_content_type = Some(value);
   }
   ```
9. `ALLOW_MODESET` follows what the commit actually writes:
   - render path (`:3769`): the argument becomes
     `pending_modeset.is_some() || self.hdr_needs_modeset(drm_crtc_id) || color_blobs.content_type_applied.is_some()`;
   - direct scanout (`:4041`): `if self.hdr_needs_modeset(drm_crtc_id) || color_blobs.content_type_applied.is_some() {`.
10. Render-path attempt loop in `submit_render_buffer` (`:3647-3875`):
    - Just before `let mut last_error = None;` (`:3646`) add
      ```rust
      let writes_content_type = self
          .output(drm_crtc_id)
          .is_some_and(|output| output.content_type_update().is_some());
      // Plane options of the last attempt that failed with EINVAL while writing it.
      let mut content_type_einval: Option<(bool, bool)> = None;
      ```
    - Loop header: replace
      `for (use_damage_clips, use_in_fence) in optional_plane_attempts(want_damage_clips, want_in_fence)`
      with
      `for (use_damage_clips, use_in_fence, use_content_type) in render_commit_attempts(want_damage_clips, want_in_fence, writes_content_type)`.
    - `self.append_output_color_changes(drm_crtc_id, &mut changes)` (`:3756`) becomes
      `self.append_output_color_changes(drm_crtc_id, &mut changes, use_content_type)`.
    - `Ok(())` arm: right after `self.finish_output_color_commit(drm_crtc_id, color_blobs);` add
      ```rust
      if content_type_was_rejected(
          content_type_einval,
          (use_damage_clips, use_in_fence, use_content_type),
      ) {
          self.note_content_type_rejected(drm_crtc_id);
      }
      ```
    - `Err(error)` arm (`:3853`): make its first statement
      `let content_type_written = color_blobs.content_type_applied.is_some();`
      (before `self.destroy_pending_color_blobs(color_blobs);`), and replace the
      `let retryable = …;` statement with
      ```rust
      let einval = error.raw_os_error() == Some(libc::EINVAL);
      if einval && content_type_written {
          content_type_einval = Some((use_damage_clips, use_in_fence));
      }
      let retryable = einval
          && (content_type_written
              || (want_damage_clips && use_damage_clips)
              || (want_in_fence && use_in_fence));
      ```
      and add `content_type_written` to the `log::warn!` that follows (format string
      `"… (damage_clips={}, in_fence={}, content_type={}) on {}: {:?}"`). Every attempt
      with `content type` is followed by one without it, so `continue` always has a
      next attempt.
11. Direct-scanout failure arm (`:4045`): **no retry and no rejection there.** When
    `submit_direct_scanout` fails, `render_frame` falls through to the composited render
    path in the same frame (`:6669-6700`), and that path does the retry and the
    attribution. Only `append_output_color_changes(…, true)` and the flag change of
    step 9 touch the scanout path.
12. Async gate: `struct AsyncFlipGate` (`:1152`) add `content_type_dirty: bool,` after
    `hdr_dirty: bool,`; `async_flip_block_reason` change the color line to
    `if gate.gamma_dirty || gate.ctm_dirty || gate.hdr_dirty || gate.content_type_dirty {`;
    `async_flip_gate` (`:3386`) add
    `content_type_dirty: output.content_type_update().is_some(),` after `hdr_dirty: …,`;
    test fixture `matching_async_gate` (`:12982`) add `content_type_dirty: false,`.
13. VT switch: `restore_output` (`:2807`), in the block that sets
    `output.configured_mode = configured_mode;` (`:2859`), add right after that line
    ```rust
    // Another DRM master may have changed it while tema was away.
    output.programmed_content_type = None;
    ```
    The next frame then writes the desired value again, unless it is "No Data" (the
    write-on-change rule leaves an unknown connector at "No Data" alone, the same
    trade-off as at startup). Not unit-tested: `restore_output` needs a DRM device; the
    manual check in ARCHITECTURE.md covers it.
14. `DrmOutputModel::render_frame` (`:6455`): right after the
    `if crate::capture::output_capture_pending(state, self.output_id) { … }` block
    (`:6492-6499`) and before `let scene = state.build_scene_model();`, insert
    ```rust
    let content_type = if state.config.general.send_content_type {
        state.output_fullscreen_content_type(self.output_id)
    } else {
        crate::wayland_objects::wp_content_type_v1::ContentType::None
    };
    {
        let drm = state.drm.get_mut(self.drm_id);
        drm.set_output_content_type(drm_crtc_id, content_type.drm_value());
        if drm.output_content_type_due(drm_crtc_id) {
            // Before planning, so a frame with no damage still commits the write.
            drm.force_full_redraw(drm_crtc_id);
        }
    }
    ```

### 2f. Test support (`src/test_support.rs`)

Add after `insert_window`:
```rust
/// Registers `surface` as a root, gives it a window, and makes that window the
/// fullscreen window of its workspace. Insert the output first.
pub fn make_fullscreen_root(
    state: &mut State,
    surface: Resolved<WlSurfaceId>,
) -> crate::window::WindowId {
    state.register_root_surface(surface);
    let window = insert_window(state, surface);
    let workspace_id = state.root_surface_workspace(surface).unwrap();
    assert!(state
        .workspaces
        .try_get_mut(workspace_id)
        .unwrap()
        .layout
        .set_fullscreen(Some(window)));
    window
}
```

### Tests

In `wp_content_type_v1.rs` `#[cfg(test)] mod tests` (new), helpers:
- `bare_root(state, raw) -> Resolved<WlSurfaceId>`:
  `let (_, object_id) = state.insert_object(WlSurface::new(WlSurfaceId::from(raw), ClientId::from_raw(1), 6));`
  `Resolved::new(ClientId::from_raw(1), WlSurfaceId::from(raw), object_id)`.
- `set_committed(state, surface, ContentType)`:
  `state.objects.get_mut(surface.object_id()).downcast_mut::<WlSurface>().unwrap().test_set_committed_content_type(t)`
  (pattern of `set_async_hint`, `src/drm.rs:14211`).
- `output(state) -> OutputId`: `state.insert_output(test_output(BackendOutputRef::new(DrmId::from(0usize)), 1, 0, 0, 100, 100, "DP-1"))`.
- `output_frame_requested` copied from `src/config.rs:4536`.

1. `drm_values_follow_the_kernel_enum` — None 0, Photo 2, Video 3, Game 4.
2. `the_fullscreen_root_gives_the_output_its_content_type` — output; root 41 =
   `bare_root`; before `make_fullscreen_root`: set Game →
   `output_fullscreen_content_type == None` (not fullscreen); `make_fullscreen_root` →
   `Game`; `output_fullscreen_root == Some(root)`.
3. `a_session_lock_hides_the_content_type` — fullscreen Game root;
   `state.session_lock.set_phase_for_tests(SessionLockPhase::Locked)` → `None`.
4. `a_change_on_the_fullscreen_root_requests_its_output` — fullscreen root 41 and a second
   non-fullscreen root 42 (`register_root_surface` + `insert_window` only);
   `content_type_applied(&mut state, &mut Dispatcher::default(), root42)` →
   `!output_frame_requested`; same with root 41 on a fresh `Dispatcher` →
   `output_frame_requested`.
5. `a_commit_that_changes_the_type_requests_the_output` — end to end with the client:
   `let (mut client, mut dispatcher) = test_client_and_dispatcher(1);` output; surface
   `client.insert_object(&mut state, WlSurface::new(WlSurfaceId::from(4), client.client_id(), 6))`
   → `make_fullscreen_root`; insert `WpContentTypeV1::new(WpContentTypeV1Id::from(5), surface)`
   with `client.insert_object` and `surface.grab(&mut state).set_content_type_object(...)`;
   dispatch set Game (opcode 1) on 5, then `wl_surface.commit` (opcode 6) on 4 **with**
   `drain_post_actions` (copy the phase 1 `dispatch` helper) →
   `output_frame_requested(&dispatcher, output)`. Then on a fresh `Dispatcher` (replace
   `dispatcher` with `Dispatcher::default()`), commit again with no change →
   `!output_frame_requested`. A role-less registered root commits fine in tests: the
   tearing test `a_synchronized_subsurface_applies_the_hint_when_the_parent_commits`
   (`wp_tearing_control_manager_v1.rs:341`) commits one.

In `src/drm.rs` `presentation_timing_tests` (add `content_type_property_update`,
`render_commit_attempts`, `content_type_was_rejected`, `DRM_CONTENT_TYPE_NO_DATA` to its
`use super::{…}` list):
6. `content_type_is_written_only_when_it_changes` —
   `content_type_property_update(None, DRM_CONTENT_TYPE_NO_DATA) == None`;
   `(None, 4) == Some(4)`; `(Some(4), 4) == None`; `(Some(4), 0) == Some(0)`;
   `(Some(0), 0) == None`.
7. `each_attempt_is_retried_once_without_the_content_type` —
   `render_commit_attempts(true, true, false)` equals
   `optional_plane_attempts(true, true)` with `false` appended to each tuple;
   `render_commit_attempts(true, false, true) == vec![(true, false, true), (true, false, false), (false, false, true), (false, false, false)]`;
   `render_commit_attempts(false, false, true) == vec![(false, false, true), (false, false, false)]`.
8. `only_the_retry_without_it_proves_a_rejection` —
   `content_type_was_rejected(Some((true, true)), (true, true, false))` is true;
   false for `(true, true, true)`, for `(false, true, false)` (another plane option
   changed too) and for `None`.
9. In `async_flip_allowed_requires_every_gate`, add
   `let mut content = matching_async_gate(); content.content_type_dirty = true;`
   `assert_eq!(async_flip_block_reason(&content), Some(AsyncFlipBlock::Color));`.

In `src/config.rs` tests:
10. `send_content_type_defaults_on_and_parses_off` — `parse_for_test("")` → true;
   `"[general]\nsend_content_type = false\n"` → false.
11. `reload_requests_a_frame_when_send_content_type_changes` — copy
    `reload_requests_a_frame_when_tearing_changes`; files
    `"[general]\nsend_content_type = true\n"` → `"[general]\nsend_content_type = false\n"`;
    `changed`, `!state.config.general.send_content_type`, `output_frame_requested`.

**Done when:** build + tests green, no new warnings; `example_config_*` tests still pass
(they load `config.toml.example`).

**Commit** (stage only this phase's files by name; message exactly):
```
Set the connector content type from the fullscreen window

The content type of each output's fullscreen window is written to the KMS
connector "content type" property when it changes, with ALLOW_MODESET, on
connectors that have it. A commit failing with EINVAL is retried without it.
general.send_content_type (default on) turns this off.
```

---

## Phase 3 — Rate-limit the content type write with a timer

**Goal:** at most one `content type` write per output per second. Every write is an
`ALLOW_MODESET` commit and the global is open to sandboxed clients, so a client that
toggles its type must not cause a modeset storm. A value that changes inside the second
is written when the second ends, woken by a new singleton timer model,
`ContentTypeTimer`. It is modelled on `CommitGateModel` (`src/commit_gate.rs:357-448`).
No other timer is reused: the output scheduler's `ScheduleAnimation` would set a
`min_next_present` hint that holds every frame of the output back, and the idle
scheduler only fires for its own notifications.

### 3a. Rate limit (`src/drm.rs`)

1. Next to `content_type_property_update`:
   ```rust
   /// Minimum time between two writes of `content type` on one output. Each write is a
   /// modeset-capable commit.
   const CONTENT_TYPE_WRITE_INTERVAL: Duration = Duration::from_secs(1);

   /// When a pending `content type` write may happen.
   #[derive(Clone, Copy, Debug, PartialEq, Eq)]
   enum ContentTypeWrite {
       /// Nothing to write.
       Idle,
       /// Write on this frame's commit.
       Now,
       /// Rate-limited: write at this time.
       At(Instant),
   }

   fn content_type_write_plan(
       update: Option<u64>,
       last_write: Option<Instant>,
       now: Instant,
   ) -> ContentTypeWrite {
       if update.is_none() {
           return ContentTypeWrite::Idle;
       }
       match last_write.map(|at| at + CONTENT_TYPE_WRITE_INTERVAL) {
           Some(ready) if ready > now => ContentTypeWrite::At(ready),
           _ => ContentTypeWrite::Now,
       }
   }
   ```
   (`Duration` and `Instant` are imported at the top of `drm.rs`, `:7`.)
2. `DrmOutput`: field after `programmed_content_type`:
   ```rust
   /// When a successful commit last wrote `content type` (rate limit).
   last_content_type_write: Option<Instant>,
   ```
   constructor literal: `last_content_type_write: None,` after `programmed_content_type: None,`.
3. `impl DrmOutput`: replace the phase 2 `content_type_update` with
   ```rust
   fn content_type_write(&self, now: Instant) -> ContentTypeWrite {
       content_type_write_plan(self.pending_content_type(), self.last_content_type_write, now)
   }

   /// Value a commit made `now` writes to `content type`, if any.
   fn content_type_update(&self, now: Instant) -> Option<u64> {
       (self.content_type_write(now) == ContentTypeWrite::Now)
           .then(|| self.pending_content_type())
           .flatten()
   }
   ```
   and change the doc of `pending_content_type` to "ignoring the rate limit".
4. Pass `Instant::now()` at the three phase 2 call sites of `content_type_update()`:
   `append_output_color_changes` (`output.content_type_update(Instant::now())`), the
   `writes_content_type` computation in `submit_render_buffer`, and `async_flip_gate`
   (`content_type_dirty: output.content_type_update(Instant::now()).is_some()`; a
   rate-limited value is not dirty, so async flips go on until its write is due).
5. `impl Drm`: replace `output_content_type_due` with
   ```rust
   fn output_content_type_write(&self, drm_crtc_id: u32, now: Instant) -> ContentTypeWrite {
       self.output(drm_crtc_id)
           .map_or(ContentTypeWrite::Idle, |output| output.content_type_write(now))
   }
   ```
6. `finish_output_color_commit`: in the phase 2 `if let Some(value) = blobs.content_type_applied {`
   block add `output.last_content_type_write = Some(Instant::now());`.
7. `render_frame`: replace the phase 2 `if drm.output_content_type_due(drm_crtc_id) { … }`
   with
   ```rust
   // `content_type_update(now)` is evaluated again at append, at the modeset flag and
   // at the async gate, each with its own `Instant::now()`. Time only moves forward, so
   // a value can only go from `At` to `Now` between them: the worst case is one frame
   // that writes without a forced full redraw, or one deferred to the timer. Both are
   // harmless.
   match drm.output_content_type_write(drm_crtc_id, Instant::now()) {
       ContentTypeWrite::Idle => {}
       // Before planning, so a frame with no damage still commits the write.
       ContentTypeWrite::Now => drm.force_full_redraw(drm_crtc_id),
       ContentTypeWrite::At(at) => dispatcher
           .dispatch(crate::content_type_timer::ContentTypeTimerAction::Arm { at }),
   }
   ```
   (An `Arm` for a time that is already armed or later is a no-op in the timer, so
   dispatching it on every frame of the deferral is cheap.)
8. New free function, after `request_output` (`:5763`):
   ```rust
   /// `ContentTypeTimer` wakeup: outputs whose rate-limited `content type` write is due
   /// redraw in full and get a frame. Returns the earliest write still deferred.
   pub(crate) fn flush_deferred_content_types(
       state: &mut State,
       dispatcher: &mut Dispatcher,
       now: Instant,
   ) -> Option<Instant> {
       let mut due = Vec::new();
       let mut next: Option<Instant> = None;
       for (output_id, output) in state.outputs.iter() {
           let Some(drm) = state.drm.try_get(output.backend.drm_id) else {
               continue;
           };
           match drm.output_content_type_write(output.drm_crtc_id, now) {
               ContentTypeWrite::Idle => {}
               ContentTypeWrite::Now => due.push(output_id),
               ContentTypeWrite::At(at) => next = Some(next.map_or(at, |next| next.min(at))),
           }
       }
       for output_id in due {
           state.force_output_redraw(output_id);
           request_output(state, output_id, dispatcher);
       }
       next
   }
   ```
   (`state.drm.try_get(drm_id)` returns an `Option`, as in `src/dmabuf_feedback.rs:128`.)

### 3b. New module `src/content_type_timer.rs`

```rust
//! One timer that wakes rate-limited connector `content type` writes. Same shape as
//! `CommitGateModel`. See `CONTENT_TYPE_PLAN.md`.

use std::{
    os::fd::{AsFd, AsRawFd},
    time::{Duration, Instant},
};

use nix::sys::timerfd::{self, Expiration, TimerFd, TimerFlags, TimerSetTimeFlags};

use crate::{
    io_uring::{model::IoUringAction, ring::RingId},
    runner::{Dispatcher, Model, ModelFailure, Redispatcher},
    state::State,
};

pub(crate) struct ContentTypeTimer {
    fd: TimerFd,
    read: Option<RingId>,
    /// Time the fd is set for. `None` when unset or after it fired.
    armed: Option<Instant>,
    stopped: bool,
}

pub(crate) enum ContentTypeTimerAction {
    /// Wake at `at` (or sweep at once when it is due).
    Arm { at: Instant },
    Fired,
    Stop,
}

/// What an `Arm { at }` does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ArmStep {
    /// `at` is due: sweep now.
    Sweep,
    /// The fd already fires at or before `at`; the sweep then re-arms for `at`.
    Keep,
    /// Set the fd for this time.
    Set(Instant),
}

/// The armed time only moves earlier, so it is always `min(armed, at)`.
fn arm_step(armed: Option<Instant>, at: Instant, now: Instant) -> ArmStep {
    if at <= now {
        return ArmStep::Sweep;
    }
    match armed {
        Some(current) if current <= at => ArmStep::Keep,
        _ => ArmStep::Set(at),
    }
}

impl ContentTypeTimer {
    pub(crate) fn new() -> Self {
        let fd = TimerFd::new(
            timerfd::ClockId::CLOCK_MONOTONIC,
            TimerFlags::TFD_CLOEXEC | TimerFlags::TFD_NONBLOCK,
        )
        .expect("failed to create content type timerfd");
        Self { fd, read: None, armed: None, stopped: false }
    }

    fn arm(&mut self, state: &mut State, dispatcher: &mut Dispatcher, at: Instant) {
        let now = Instant::now();
        match arm_step(self.armed, at, now) {
            ArmStep::Keep => {}
            ArmStep::Sweep => self.sweep(state, dispatcher),
            ArmStep::Set(at) => self.set(dispatcher, at, now),
        }
    }

    /// Requests the due outputs and arms for the earliest write still deferred.
    fn sweep(&mut self, state: &mut State, dispatcher: &mut Dispatcher) {
        if let Some(next) =
            crate::drm::flush_deferred_content_types(state, dispatcher, Instant::now())
        {
            self.arm(state, dispatcher, next);
        }
    }

    fn set(&mut self, dispatcher: &mut Dispatcher, at: Instant, now: Instant) {
        let wait = at.saturating_duration_since(now).max(Duration::from_micros(1));
        if let Err(error) =
            self.fd.set(Expiration::OneShot(wait.into()), TimerSetTimeFlags::empty())
        {
            log::warn!("failed to arm content type timer: {error}");
        }
        self.armed = Some(at);
        if self.read.is_none() {
            let id = RingId::fresh();
            self.read = Some(id);
            dispatcher.dispatch(IoUringAction::Read {
                id: Some(id),
                fd: self.fd.as_fd().as_raw_fd(),
                offset: 0,
                length: std::mem::size_of::<u64>(),
                dispatch_to: Redispatcher::to::<ContentTypeTimer>(|_| {
                    ContentTypeTimerAction::Fired
                }),
            });
        }
    }
}

impl Model for ContentTypeTimer {
    type Action = ContentTypeTimerAction;

    const STOP: Option<Self::Action> = Some(ContentTypeTimerAction::Stop);

    fn process(
        &mut self,
        state: &mut State,
        action: Self::Action,
        dispatcher: &mut Dispatcher,
    ) -> Result<(), ModelFailure> {
        if self.stopped {
            if matches!(action, ContentTypeTimerAction::Fired) {
                self.read = None;
            }
            return Ok(());
        }
        match action {
            ContentTypeTimerAction::Arm { at } => self.arm(state, dispatcher, at),
            ContentTypeTimerAction::Fired => {
                self.read = None;
                self.armed = None;
                self.sweep(state, dispatcher);
            }
            ContentTypeTimerAction::Stop => {
                self.stopped = true;
                self.armed = None;
                let _ = self.fd.unset();
                if let Some(id) = self.read.take() {
                    dispatcher.dispatch(IoUringAction::Cancel { target: id });
                }
            }
        }
        Ok(())
    }
}
```
`sweep` recursion ends: `flush_deferred_content_types` returns only times after its
`now`, so the next `arm` sweeps again only if that time passed in between.

### 3c. Registration

- `src/main.rs`: `mod content_type_timer;` right after `mod config;` (`:176`), and
  `runner.add_model(Box::new(content_type_timer::ContentTypeTimer::new()));` right
  after `runner.add_model(Box::new(commit_gate::CommitGateModel::new()));` (`:377`).
- `src/runner.rs`: right after the
  `self.stop_loaded_singleton::<crate::commit_gate::CommitGateModel>(&mut dispatcher);`
  statement (`:674-676`) add
  `self.stop_loaded_singleton::<crate::content_type_timer::ContentTypeTimer>(&mut dispatcher);`.

### Tests

`src/content_type_timer.rs` `#[cfg(test)] mod tests`:
1. `arm_moves_only_earlier_and_sweeps_when_due` — `let now = Instant::now(); let s = Duration::from_secs(1);`
   `arm_step(None, now + s, now) == ArmStep::Set(now + s)`;
   `arm_step(Some(now + s), now + 2 * s, now) == ArmStep::Keep`;
   `arm_step(Some(now + 2 * s), now + s, now) == ArmStep::Set(now + s)`;
   `arm_step(Some(now + s), now + s, now) == ArmStep::Keep`;
   `arm_step(None, now, now) == ArmStep::Sweep`;
   `arm_step(Some(now + s), now, now) == ArmStep::Sweep`.
2. `a_future_arm_reads_once_and_a_due_arm_does_not_read` — `state_for_tests()` (no
   outputs, so the sweep returns `None`), `ContentTypeTimer::new()`,
   `Dispatcher::default()`. `process(Arm { at: Instant::now() })` → no
   `IoUringAction::Read` queued (count with
   `dispatcher.test_for_each_queued_action::<IoUringAction>`), `armed` is `None`.
   `process(Arm { at: Instant::now() + Duration::from_secs(5) })` → one `Read`,
   `armed` is `Some`; a second `Arm` 10 s ahead → still one `Read`, `armed` unchanged;
   `process(Fired)` → `armed` is `None` (no output, nothing re-armed).

`src/drm.rs` `presentation_timing_tests` (add `content_type_write_plan`,
`ContentTypeWrite`, `CONTENT_TYPE_WRITE_INTERVAL` to its `use super::{…}` list):
3. `content_type_writes_are_rate_limited` — with `let now = Instant::now();`:
   `content_type_write_plan(None, None, now) == ContentTypeWrite::Idle`;
   `(Some(4), None, now) == Now`;
   `(Some(4), Some(now), now) == At(now + CONTENT_TYPE_WRITE_INTERVAL)`;
   `(Some(4), Some(now), now + Duration::from_millis(999)) == At(now + CONTENT_TYPE_WRITE_INTERVAL)`;
   `(Some(4), Some(now), now + CONTENT_TYPE_WRITE_INTERVAL) == Now`;
   `(None, Some(now), now) == Idle`.

`flush_deferred_content_types` is not unit-tested: it needs a `Drm` with outputs. It
is a filter over `output_content_type_write`, covered by test 3.

**Done when:** build + tests green, no new warnings; the diff touches only
`src/drm.rs`, `src/content_type_timer.rs`, `src/main.rs`, `src/runner.rs`.

**Commit** (stage only this phase's files by name; message exactly):
```
Rate-limit connector content type writes to one per second

Each content type write is a modeset-capable commit, so a client that keeps
changing its type must not trigger one per frame. A change inside the second
after a write is deferred, and a new ContentTypeTimer model wakes the output
when the write is allowed again.
```

---

## Phase 4 — VRR mode `on` / `off` / `auto`

**Goal:** `general.vrr` and `[output.vrr]` choose when variable refresh is used. The
default `"on"` keeps today's behavior.

### 4a. Config (`src/config.rs`)

1. Near `OutputScaleSetting` (`:44`):
   ```rust
   /// `general.vrr` and `[output.vrr]`.
   #[derive(Clone, Copy, Debug, PartialEq, Eq)]
   pub enum VrrMode {
       /// Never variable.
       Off,
       /// Variable whenever the output supports it (the behavior before this setting).
       On,
       /// Variable only while the output's fullscreen window has content type video or game.
       Auto,
   }
   ```
2. `GeneralConfig`: `pub vrr: VrrMode,` after `send_content_type`.
   `GeneralConfigFile`: `vrr: String,` after `send_content_type`.
   `impl GeneralConfig`: `pub fn default_vrr() -> VrrMode { VrrMode::On }`.
   `impl Default for GeneralConfigFile`: `vrr: "on".to_string(),`.
   `defaults_with_path`: `vrr: GeneralConfig::default_vrr(),`.
3. `RuntimeConfig` (`:146`): `output_vrr: BTreeMap<String, VrrMode>,` after `output_tearing`;
   `defaults_with_path`: `output_vrr: BTreeMap::new(),` after `output_tearing: BTreeMap::new(),`.
4. `OutputConfigFile` (`:662`): after the `tearing` field
   ```rust
   #[serde(default)]
   vrr: BTreeMap<String, String>,
   ```
5. After `parse_renderer` (`:1289-1298`):
   ```rust
   fn parse_vrr_mode(raw: &str, key: &str) -> anyhow::Result<VrrMode> {
       match raw.trim().to_ascii_lowercase().as_str() {
           "off" => Ok(VrrMode::Off),
           "on" => Ok(VrrMode::On),
           "auto" => Ok(VrrMode::Auto),
           _ => bail!("invalid {key} `{raw}`; expected \"on\", \"off\", or \"auto\""),
       }
   }
   ```
6. Compile: after the `output_scales` loop (`:916-921`) add
   ```rust
   let mut output_vrr = BTreeMap::new();
   for (name, value) in parsed.output.vrr {
       let mode = parse_vrr_mode(&value, &format!("output.vrr value for `{name}`"))?;
       output_vrr.insert(name, mode);
   }
   ```
   In `GeneralConfig { … }` of the compile: `vrr: parse_vrr_mode(&parsed.general.vrr, "general.vrr")?,`.
   In `Ok(Self { … })`: `output_vrr,` after `output_tearing: parsed.output.tearing,`.
   (`parsed.output` is moved field by field there already; if the borrow checker objects
   to the order, move the `output_vrr` loop next to the other `parsed.output.*` uses.)
7. After `output_allows_tearing` (`:1042-1047`):
   ```rust
   /// Per-output override when present, otherwise `general.vrr`.
   /// `output_name` is the connector name, the same key `[output.tearing]` uses.
   pub fn output_vrr(&self, output_name: &str) -> VrrMode {
       self.output_vrr.get(output_name).copied().unwrap_or(self.general.vrr)
   }
   ```
8. `reload_from_disk`: extend the phase 2 `output_policy_changed` expression to
   ```rust
   let output_policy_changed = next.general.send_content_type
       != state.config.general.send_content_type
       || next.general.vrr != state.config.general.vrr
       || next.output_vrr != state.config.output_vrr;
   ```
9. `config.toml.example`, `[general]`, after `send_content_type = true`:
   ```toml

   # Variable refresh rate on outputs that support it. "on" keeps it on, "off" never uses
   # it, "auto" uses it only while the output shows a fullscreen window whose content type
   # (wp_content_type_v1) is video or game. A per-output value under [output.vrr] replaces
   # this for that connector. Applies on reload.
   vrr = "on"
   ```
   and at the **end of the file**, after the commented `[output.color]` block (the
   last line is `# "eDP-1" = { mode = "hdr", bitdepth = 10 }`). The `[output.*]` tables
   in the example are all commented out and come last in the file (`[output.scales]`,
   `[output.tearing]`, `[output.color]`), so `[output.vrr]` follows them:
   ```toml

   # Optional: replace general.vrr for one connector. Names match wl_output.name.
   # [output.vrr]
   # "DP-1" = "auto"
   # "eDP-1" = "off"
   ```

### 4b. Policy (`src/state.rs`)

After `output_fullscreen_content_type` add:
```rust
/// `general.vrr` / `[output.vrr]` allow variable refresh on this output now.
/// Capability and the EDID range are checked by the scheduler.
pub(crate) fn output_vrr_allowed(&self, output_id: OutputId) -> bool {
    let Some(output) = self.outputs.try_get(output_id) else {
        return false;
    };
    match self.config.output_vrr(&output.name) {
        crate::config::VrrMode::Off => false,
        crate::config::VrrMode::On => true,
        crate::config::VrrMode::Auto => matches!(
            self.output_fullscreen_content_type(output_id),
            crate::wayland_objects::wp_content_type_v1::ContentType::Video
                | crate::wayland_objects::wp_content_type_v1::ContentType::Game
        ),
    }
}
```

### 4c. Scheduler (`src/scheduler/output_scheduler.rs`)

In `sync_mode_from_state`, right after the
`let (nominal_refresh_millihz, vrr_capable, vrr_policy_enabled, vrr_range) = state … .unwrap_or((60_000, false, false, None));`
statement add
```rust
let vrr_policy_enabled = vrr_policy_enabled && state.output_vrr_allowed(self.output_id);
```
Nothing else changes: `mode` and `update_vrr_state` already use `vrr_policy_enabled`, and
`render_frame` turns `VRR_ENABLED` on or off from the decision's mode.

### Tests

`src/config.rs`:
1. `vrr_defaults_on_and_a_per_output_value_wins` — `parse_for_test("")`:
   `general.vrr == VrrMode::On`, `output_vrr("DP-1") == On`. Then
   `"[general]\nvrr = \"auto\"\n\n[output.vrr]\n\"DP-1\" = \"OFF\"\n"`:
   `general.vrr == Auto`, `output_vrr("DP-1") == Off`, `output_vrr("eDP-1") == Auto`,
   `output_vrr("dp-1") == Auto`.
2. `an_unknown_vrr_value_is_an_error` — `"[general]\nvrr = \"maybe\"\n"` →
   `format!("{error:#}")` contains ``invalid general.vrr `maybe` ``;
   `"[output.vrr]\n\"DP-1\" = \"fast\"\n"` → contains `` `DP-1` ``.
3. `reload_requests_a_frame_when_vrr_changes` — copy the tearing reload test; files
   `"[general]\nvrr = \"on\"\n"` → `"[general]\nvrr = \"on\"\n\n[output.vrr]\n\"DP-1\" = \"auto\"\n"`;
   `changed`, `state.config.output_vrr("DP-1") == VrrMode::Auto`, `output_frame_requested`.

`src/wayland_objects/wp_content_type_v1.rs` tests (helpers from phase 2):
4. `vrr_auto_follows_the_fullscreen_content_type` — output "DP-1";
   `state.config.general.vrr = VrrMode::Auto`; no fullscreen → `!output_vrr_allowed`;
   fullscreen root with `None` → false; `Photo` → false; `Video` → true; `Game` → true;
   session locked → false.
5. `vrr_on_and_off_ignore_the_content_type` — `general.vrr = On` with no fullscreen →
   true; `general.vrr = Off` with a fullscreen `Game` root → false. Then the per-output
   override (`output_vrr` is private to `config.rs`, so set it through the parser):
   `state.config = RuntimeConfig::parse_for_test("[output.vrr]\n\"DP-1\" = \"off\"\n", &state.xkb).unwrap();`
   → false for the "DP-1" output even with `general.vrr` back at its default `On`.

`src/scheduler/output_scheduler.rs` tests:
6. `vrr_off_dispatches_fixed_mode_render` — copy
   `vrr_capable_output_dispatches_variable_mode_render`, add
   `state.config.general.vrr = crate::config::VrrMode::Off;` before the scheduler →
   `DrmAction::RenderFrame { decision }` with `decision.mode == FrameClockMode::Fixed`.
7. `vrr_auto_turns_variable_for_a_fullscreen_game` — same capable output,
   `vrr = Auto`; first `RequestFrame` → `Fixed`. Then a bare root 41
   (`state.insert_object(WlSurface::new(...))` + `Resolved::new(...)`),
   `crate::test_support::make_fullscreen_root`, committed `Game` via
   `test_set_committed_content_type`; then a **fresh**
   `OutputScheduler::new(DrmId::from(0usize), output_id)` and a fresh
   `Dispatcher::default()`, one `RequestFrame` → `Variable`. (A fresh scheduler avoids
   the first render still counting as dispatched.)

**Done when:** build + tests green, no new warnings; the existing
`vrr_capable_output_dispatches_variable_mode_render` passes unchanged.

**Commit** (stage only this phase's files by name; message exactly):
```
Add a VRR mode with an auto setting driven by content type

general.vrr and [output.vrr] take "on", "off" or "auto". "on" is the
default and keeps variable refresh on whenever the output supports it, as
before. "auto" turns it on only while the output shows a fullscreen window
whose content type is video or game. Changes apply on reload.
```

---

## Phase 5 — IPC `content_type`, `temactl`, ARCHITECTURE.md

1. `src/ipc/proto.rs`: after `fn one()` (`:47-49`) add
   ```rust
   fn default_content_type() -> String {
       "none".to_string()
   }
   ```
   `Window`: append after `sandbox`:
   ```rust
   /// `wp_content_type_v1` of the window's surface: "none", "photo", "video" or "game".
   /// Absent on older clients.
   #[serde(default = "default_content_type")]
   pub content_type: String,
   ```
   Fixture `window()` (`:358`): `content_type: "none".to_string(),`. In the three JSON
   strings (`:448`, `:470`, `:498`) replace `"sandbox":null}` with
   `"sandbox":null,"content_type":"none"}`. Those are the only three occurrences of
   `"sandbox":null}` in `proto.rs`; `temactl.rs` has none. Leave the `older` string
   (`:500`) unchanged.
2. `src/ipc/snapshot.rs` `focused_window`: after the `sandbox: …` field add
   `content_type: window_content_type(state, window),` and below the function:
   ```rust
   /// Content type of the window's root surface. X11 windows have none.
   fn window_content_type(state: &State, window: crate::window::WindowId) -> String {
       state
           .window_root_surface(window)
           .and_then(|root| root.try_ref(state))
           .map_or(
               crate::wayland_objects::wp_content_type_v1::ContentType::None,
               |surface| surface.committed_content_type(),
           )
           .name()
           .to_string()
   }
   ```
3. `src/wayland_objects/wp_content_type_v1.rs` `content_type_applied`: make the first
   statement
   ```rust
   if state.window_for_root(surface).is_some() {
       crate::ipc::mark_dirty(state, dispatcher);
   }
   ```
4. `src/bin/temactl.rs` `format_focused_window`: after the `if window.modal { … }` block:
   ```rust
   if window.content_type != "none" {
       text.push_str(&format!("  Content type: {}\n", window.content_type));
   }
   ```
   Fixture `window()` (`:913`): `content_type: "none".to_string(),`.
5. `ARCHITECTURE.md`:
   - Section 26, after the paragraph starting `` `Window.modal` is true ``: add
     "`Window.content_type` is the `wp_content_type_v1` type of the focused window's
     root surface (`none`, `photo`, `video`, `game`; always `none` for X11 windows). A
     change of a window root's committed type marks the snapshot dirty."
   - Section 28, paragraph starting `` `capture_commit` builds the payload ``: after the
     sentence about the xwayland serial add "It copies the pending content type, which
     stays pending for the next commit."
   - New section at the end of the file. Its number is the highest existing `## N.`
     heading plus 1 (other plans append sections too; at `69d73c8` the last is
     `## 29.`, so this would be 30). Below it is written as `N`:
     ```markdown
     ## N. Content type and variable refresh

     `wp_content_type_manager_v1` (`src/wayland_objects/wp_content_type_manager_v1.rs`,
     `wp_content_type_v1.rs`) is a version 1 global, visible to sandboxed clients. A
     surface has at most one `wp_content_type_v1`; a second one is `already_constructed`
     while the first is alive. `set_content_type` writes `WlSurface.pending.content_type`,
     which stays set across commits. `capture_commit` copies it into
     `ContentUpdate.content_type`, a synchronized merge keeps the newest, and
     `apply_content` makes it `committed_content_type`. Destroying the object sets the
     pending type to `none`; a destroyed surface leaves the object inert.

     An output's content type is the committed type of the root surface of the fullscreen
     window on its active workspace (`State::output_fullscreen_content_type`), `none`
     without one and while the session lock is up. A change of a root's committed type
     queues `PostWlSurface::ContentTypeChanged`; outputs showing that root redraw in full
     and request a frame, and the window's IPC snapshot is marked dirty.

     `DrmOutputModel::render_frame` hands that type to `Drm::set_output_content_type`
     unless `general.send_content_type` is false (then "No Data"). The connector
     `content type` property is written only on connectors that have it, only when the
     value changes (a connector never written that wants "No Data" is left alone), in
     the color step of the render and direct-scanout commits, with `ALLOW_MODESET`
     because amdgpu and i915 flag a mode change for it. `none` is "No Data", `photo`
     "Photo", `video` "Cinema", `game` "Game". A pending write blocks async flips
     (reported as color). Writes are at most one per output per second; a change inside
     that second is written when it ends, woken by `ContentTypeTimer`
     (`src/content_type_timer.rs`), which calls `flush_deferred_content_types` and
     re-arms for the earliest write still deferred. A render commit that writes it and fails with
     EINVAL is retried at once without it; if that retry succeeds the output sets
     `content_type_rejected` and never writes it again. After a VT switch the
     programmed value is forgotten and written again.

     `general.vrr` and `[output.vrr]` take `on` (default: variable whenever the output
     is capable and has an EDID range, as before), `off`, or `auto`.
     `OutputScheduler::sync_mode_from_state` asks `State::output_vrr_allowed`; in
     `auto` that is true only while the output's content type is video or game. The
     frame clock mode then drives `VRR_ENABLED` as before. A reload that changes
     `general.vrr`, `[output.vrr]` or `general.send_content_type` forces a full redraw
     of every output.

     ### Manual check

     1. `wayland-info | grep wp_content_type_manager_v1` lists version 1.
     2. Fullscreen mpv (`--vo=gpu-next`, which sets `video`) on a TV:
        `temactl focused-window` shows `Content type: video`; `drm_info | grep -A1 "content type"`
        on that connector shows `Cinema`; leaving fullscreen shows `No Data`.
     3. With `vrr = "auto"` on a VRR monitor: `drm_info | grep VRR_ENABLED` on that CRTC
        reads 1 only while the fullscreen video plays (the monitor OSD agrees).
     ```

### Tests

1. Updated `proto.rs` JSON round trips and `temactl` fixture.
2. `temactl.rs` format test: add
   `let mut game = window(); game.content_type = "game".to_string();`
   `assert!(format_focused_window(Some(&game)).ends_with("  Fullscreen: no\n  Content type: game\n"));`
   `assert!(!format_focused_window(Some(&window())).contains("Content type"));`
3. `proto.rs`: in the same test, right after
   `assert_eq!(serde_json::from_str::<Window>(older).unwrap().sandbox, None);` (`:501`) add
   `assert_eq!(serde_json::from_str::<Window>(older).unwrap().content_type, "none");`.
4. `snapshot.rs`: `focused_window_reports_the_content_type_of_its_root` — `mapped_window`
   fixture → `"none"`; then
   `let root = fixture.state.window_root_surface(fixture.window).unwrap();`
   `fixture.state.objects.get_mut(root.object_id()).downcast_mut::<WlSurface>().unwrap().test_set_committed_content_type(ContentType::Game);`
   → `build(&fixture.state).focused_window.unwrap().content_type == "game"`.
5. `wp_content_type_v1.rs`: `a_change_on_a_window_root_marks_ipc_dirty` — a root with a
   window (`register_root_surface` + `insert_window`) and a bare non-root surface;
   `state.ipc_enabled = true; state.ipc_dirty = false;` →
   `content_type_applied(non_root)` leaves `ipc_dirty` false;
   `content_type_applied(root)` sets it true.

**Done when:** build + tests green, no new warnings; diff touches `src/ipc/proto.rs`,
`src/ipc/snapshot.rs`, `src/bin/temactl.rs`, `src/wayland_objects/wp_content_type_v1.rs`,
`ARCHITECTURE.md`.

**Commit** (stage only this phase's files by name; message exactly):
```
Report the content type over IPC and document it

The IPC Window gains content_type, the wp_content_type_v1 type of the
focused window's surface ("none" for X11 windows and older clients).
temactl prints it when set. ARCHITECTURE.md describes the protocol, the
connector content type property and the VRR auto mode.
```

---

## Open questions (implement the DEFAULT; answers may change it later)

- **Q1 — `none` on the connector.** DEFAULT: "No Data" (kernel default, never written
  when nothing was typed). Alternative: "Graphics" like Hyprland, which writes the
  property on the first commit of every connector.
- **Q2 — `general.send_content_type`.** DEFAULT: present, `true` (Hyprland
  `render:send_content_type`), as an escape hatch: the content type change needs an
  `ALLOW_MODESET` commit and some driver/monitor pairs may blank briefly. Alternative:
  no option.
- **Q3 — unknown enum value.** DEFAULT: `wl_display.invalid_method` and disconnect.
  Alternative: ignore the request, or `wl_display.implementation` without disconnect
  like tema's tearing hint.
- **Q4 — X11 games in `vrr = "auto"`.** Xwayland does not send a content type, so a
  fullscreen X11/Proton game gets no VRR in `auto`. Hyprland mode 3 has the same
  limit and offers a window rule (`content`) to force a type. DEFAULT: no override; the
  user keeps `vrr = "on"` for such games. A later window rule could set it.
- **Q5 — subsurfaces.** DEFAULT: only the root surface's type counts (Hyprland: the
  window's main surface). A video in a subsurface of a browser does not count.
- **Q6 — workspace transitions.** DEFAULT: not special-cased.
