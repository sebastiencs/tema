# hyprland-toplevel-export-v1: implementation plan

## Goal

Implement `hyprland_toplevel_export_manager_v1` and `hyprland_toplevel_export_frame_v1`
at **version 2** (`protocols/hyprland-protocols/protocols/hyprland-toplevel-export-v1.xml`),
so that xdg-desktop-portal-hyprland (and OBS, Discord, browsers through it) can share a
single window. The frame is wlr-screencopy's frame with a toplevel as source. It runs
entirely on tema's existing capture core (`src/capture.rs`, `src/capture_dmabuf.rs`):
the toplevel image, the render path (SHM readback and GPU copy into a client dma-buf, GLES
and Vulkan), damage, cursor painting and job lifetime are the ones ext-image-copy-capture
already uses for a foreign-toplevel source. The only render-path change is Phase 4: a toplevel
job can ask for the client window box (no decorations), which `drm::sample_pending_toplevel_captures`
draws by passing no visual state to the existing toplevel recipe. Otherwise `src/drm.rs` only gets
two `publish_hyprland_export` calls next to the existing publish calls.

This is round 4, track A, plan 2 of 2 (`PROTOCOLS_ROUND4_PLAN.md`). It starts after
round 4 Phase 0 (codegen and stubs) and after `TOPLEVEL_MAPPING_PLAN.md`. From the mapping
plan it uses only `WindowId::hyprland_handle32()` (`src/window.rs`), given verbatim in the
index's "Cross-plan contracts". It owns the lookup from a `u32` handle to a live window.

Five phases, one commit each, tree green after each:

1. Objects, global, SHM copy, damage, frame bookkeeping (and the R3 leak fix for queued jobs).
   The image is still ext-image-copy's toplevel image (decorations included) until Phase 4.
2. Toplevel closed and session lock fail open frames.
3. DMA-BUF: `linux_dmabuf` offer, dma-buf `copy`, and a frame destroyed while its GPU copy runs.
4. Spec image: the window geometry box, no server-side decorations, popups clipped (decision 1).
5. Documentation (ARCHITECTURE.md 5.12).

Read `R3_EXECUTOR_RULES.md` first. Every shell command starts with
`cd WORKDIR && export SHADERC_LIB_PATH=/usr/lib/x86_64-linux-gnu/libshaderc.so.1 LIBCLANG_PATH=/usr/lib/llvm-18/lib && …`.

## Generated names (from Phase 0, `src/protocol_generated.rs`)

Ids: `HyprlandToplevelExportManagerV1Id`, `HyprlandToplevelExportFrameV1Id`, plus the existing
`ZwlrForeignToplevelHandleV1Id`, `WlBufferId`.

`hyprland_toplevel_export_manager_v1`:
- `INTERFACE_NAME = "hyprland_toplevel_export_manager_v1"`, `INTERFACE_VERSION = 2`
  (through `Constants` on `wayland_objects::hyprland_toplevel_export_manager_v1::HyprlandToplevelExportManagerV1`).
- `pub const CAPTURE_TOPLEVEL_WITH_WLR_TOPLEVEL_HANDLE_SINCE: u32 = 2;`
- `enum Request`: opcode 0 `CaptureToplevel { frame: HyprlandToplevelExportFrameV1Id, overlay_cursor: i32, handle: u32 }`,
  opcode 1 `Destroy`, opcode 2 `CaptureToplevelWithWlrToplevelHandle { frame: HyprlandToplevelExportFrameV1Id, overlay_cursor: i32, handle: ZwlrForeignToplevelHandleV1Id }`.
- No events, no error enum.

`hyprland_toplevel_export_frame_v1`:
- `INTERFACE_VERSION = 2`. No `*_SINCE` constant (every frame message is version 1).
- `enum Request`: opcode 0 `Copy { buffer: WlBufferId, ignore_damage: i32 }`, opcode 1 `Destroy`.
- `enum Event` (wire opcode in brackets): `Buffer { format: u32, width: u32, height: u32, stride: u32 }` [0],
  `Damage { x: u32, y: u32, width: u32, height: u32 }` [1], `Flags { flags: u32 }` [2],
  `Ready { tv_sec_hi: u32, tv_sec_lo: u32, tv_nsec: u32 }` [3], `Failed` [4],
  `LinuxDmabuf { format: u32, width: u32, height: u32 }` [5], `BufferDone` [6].
- `enum Error { AlreadyUsed = 0, InvalidBuffer = 1 }`, `enum Flags { YInvert = 1 }` (unused: tema never sets it).

## Decisions

Each normative sentence of the XML maps to one of these.

1. **Image (decided with the user: follow the spec and Hyprland).** From Phase 4 on, the frame
   is the client's **window geometry box** (`xdg_surface.set_window_geometry`, or the surface tree
   when unset; the root surface for an X window), from `CommittedRootGeometry::logical_window_rect_global`
   (new `capture::toplevel_window_box`), at the scale of the window's primary output
   (`toplevel_capture_scale`, as ext uses): buffer = box size × scale (new
   `capture::toplevel_export_pixel_size`). It has **no** server-side decorations: no border, no
   shadow, no rounding clip, no window opacity, no blur (the job carries `ToplevelImage::WindowBox`
   and `drm::sample_pending_toplevel_captures` passes `visual: None` to the toplevel recipe).
   Subsurfaces and popups are drawn but clipped to the box, because the render target is the box.
   This is Hyprland's `renderWindow(.., standalone = true)` with the window-size buffer
   (`ScreenshareFrame.cpp`, `ScreenshareSession.cpp`). ext-image-copy toplevel capture keeps its
   image (`ToplevelImage::Rendered`, decorations and whole popups); `submit_toplevel_capture` is
   unchanged and the new `submit_toplevel_window_capture` queues the box. Consequences: opening a
   popup no longer changes the frame size; a client resize does (decision 7). Phases 1–3 still
   send ext's image; that intermediate state is never released alone.
2. **`capture_toplevel(handle)`** resolves `handle` through the new
   `capture::toplevel_key_for_hyprland_handle`: the mapped window (key of
   `CaptureRegistry::by_window`) whose `WindowId::hyprland_handle32() == handle`. Two mapped
   windows sharing the low 32 bits (needs 2^32 windows): the oldest `WindowId` wins
   (`BTreeMap` order). Only mapped windows are in `by_window`, so a window that has not
   committed a buffer yet, or was unmapped, is unknown.
3. **`capture_toplevel_with_wlr_toplevel_handle`** (v2): on a version 1 manager it is
   `wl_display.invalid_method` ("… requires version 2"), like screencopy's
   `copy_with_damage` on v1. A `handle` id that is not a live `zwlr_foreign_toplevel_handle_v1`
   of this client is `wl_display.invalid_object` (same as
   `ext_foreign_toplevel_image_capture_source_manager_v1.create_source`). A live handle that
   is closed (`is_closed()`) is an unknown toplevel (decision 4).
4. **Unknown, closed or protected toplevel** (unknown handle, closed wlr handle, toplevel no
   longer open, or the session locked, `state.session_lock.input_gated()`): the frame object
   is still created and gets `failed` immediately, and nothing is tracked. Hyprland logs
   and creates no object at all for an unknown handle, which leaves the client's new_id
   dangling; tema follows the XML ("failed … can happen anytime before ready").
   A toplevel whose image has no size (`source_pixel_size`, from Phase 4
   `toplevel_export_pixel_size`, is `None`) also gets `failed`
   right after being tracked (the idle slot goes away when the frame is destroyed or the
   toplevel closes; a later `fail` is a no-op).
5. **Buffer offer.** One `buffer` per SHM capture format, in `crate::drm::shm_capture_formats()`
   order (ARGB8888 then XRGB8888, `wl_shm` codes 0 and 1), width × height of decision 1,
   stride width × 4, exactly as tema's wlr-screencopy does (Hyprland sends one). Clients that
   keep only one `buffer` event (xdg-desktop-portal-hyprland) take the last, XRGB8888. Then (Phase 3)
   at most one `linux_dmabuf`, then `buffer_done`. The XML guarantees SHM; tema always sends it.
6. **`linux_dmabuf`.** One event, format chosen like screencopy's
   (`capture_dmabuf::screencopy_dmabuf_format` → new shared `single_dmabuf_format`): XRGB8888
   when the toplevel's device can draw it, else the first capture format, and **only when that
   device is the linux-dmabuf main device**, because the protocol names no device (same reason as
   screencopy, ARCHITECTURE.md 5.8). The device is `capture_dmabuf::toplevel_dmabuf_device` (the
   window's primary output's GPU) and needs an enabled, powered output on it
   (`toplevel_dmabuf_render_output`), as for ext toplevel sessions. No modifier list exists, so
   `copy` checks size and format only (`validate_capture_dmabuf(.., false)`).
7. **`copy` validation**, in this order:
   - a second `copy` → `error.already_used` ("hyprland_toplevel_export_frame_v1.copy was already requested"), disconnect;
   - `buffer` not a live `wl_buffer` → `wl_display.invalid_object`, disconnect (as tema's screencopy);
   - the frame already got `failed` (decision 4, or decision 9 before the copy): the copy is
     ignored (no event; it still counts as the one allowed `copy`);
   - the image size now differs from the advertised one (window resized between `buffer` and
     `copy`) or the toplevel closed → `failed` (not the client's fault; it makes a new frame,
     as with Hyprland's `ERROR_BUFFER_SIZE`);
   - (Phase 3) a dma-buf linux-dmabuf rejected (`import_rejected`) → `failed`; a correctly sized
     dma-buf after the toplevel stopped offering dma-buf → `failed`;
   - wrong size, stride ≠ width × 4, unsupported SHM format, a dma-buf in Phases 1–2, or a
     dma-buf whose size/format does not fit → `error.invalid_buffer` ("hyprland_toplevel_export_frame_v1
     copy buffer has the wrong size, format, or stride"), disconnect (tema's screencopy rule;
     Hyprland sends `failed` for a wrong size, which hides client bugs);
   - then `capture::submit_toplevel_capture`; its errors map as in screencopy: `Buffer`/`BufferGone`/`Dmabuf(_)`
     → `invalid_buffer`; `Dmabuf(NoDevice)` (Phase 3), `SourceGone`, `EmptyRegion`, `BufferBusy`,
     `Protected` → `failed`.
8. **Damage and `ignore_damage`.** tema never waits for damage: `submit_toplevel_capture` asks
   the toplevel's outputs for a frame (`drm::request_outputs`), and the copy completes after that
   render (Hyprland forces a monitor damage only for `ignore_damage`; its other copies complete on
   the next frame of the window's monitor, which is the same in practice). `ignore_damage != 0`
   only suppresses `damage` events (`with_damage = ignore_damage == 0`). With damage, the first copy
   reports the whole image and later ones the toplevel's damage since that client's previous
   with-damage copy (`take_toplevel_damage`, keyed by client, toplevel and cursor mode, shared with
   ext-image-copy sessions of the same client on the same toplevel: the XML says "derived from the
   current screencopy manager instance"; a client using both protocols on one window would get
   damage in the other image's coordinates, which is not a real case and is not handled). Events: `flags`, then each `damage`, then `ready` (XML: flags before ready, damage right
   before ready; same order as Hyprland and tema's screencopy). Cost: a client that re-copies
   right after each `ready` (xdg-desktop-portal-hyprland does) makes the window's outputs redraw
   every refresh even when the window is idle; accepted for now, same as ext-image-copy.
9. **Flags and time.** `flags` is always 0 (rows are written top first for SHM and dma-buf, as in
   screencopy): `y_invert` is never set. `ready` carries the copy time (CLOCK_MONOTONIC,
   `capture_timestamp_now`), as every tema capture.
10. **`overlay_cursor != 0`** → `CaptureCursor::Painted`: seat0's cursor, through
    `toplevel_cursor_image` / `cursor_snapshot_for_seat(SEAT0)` (multi-seat Decision 5, same as an
    ext toplevel session with `paint_cursors`). Nothing is painted while locked or while seat0 has
    no pointer (`drm::seat0_draws_cursor`).
11. **Lifetimes.**
    - Manager `destroy`: frames stay valid (they do not reference the manager).
    - Two clients routinely use the same frame id: a frame's slot is always matched by its
      `Resolved` id (client and object), never by the bare wayland id
      (`bind_hyprland_export_job` takes a `Resolved`; tema's `bind_screencopy_job` matches the bare
      id, a bug not fixed here).
    - Frame `destroy` / client disconnect: `CaptureRegistry::forget_hyprland_export` removes the slot
      **and its job whatever the status** (Queued, Written, Failed); a job still `Rendering` on the GPU
      (Phase 3) is moved to `orphaned_jobs` and freed by `publish_hyprland_export` once its fence
      signalled. This is the fix for `R3_FOLLOWUPS.md` item 3 for this frame type (screencopy and
      ext frames keep the old behaviour; not this plan's scope). `drop_client` drops slots and orphans.
    - Window unmapped / destroyed (xdg or managed X window; `capture::close_toplevel`): every frame of
      that toplevel without a job gets `failed` (`fail_idle_hyprland_exports`); a queued job is failed
      by the existing `fail_queued_jobs` and reported as `failed` through `publish_hyprland_export`;
      a dma-buf copy already on the GPU still reports `ready` when its fence signals.
    - Session locked (`stop_protected_toplevel_captures`): same for every toplevel. New frames and
      copies while locked get `failed`. After unlock, new frames work.
    - VT switch / DPMS off: nothing special. As for ext toplevel capture, a queued job waits for the
      next render of one of its outputs.
    - Output removed: nothing special (same as ext toplevel capture).
12. **Hidden windows.** Same as ext toplevel capture, which tema follows: a window on another
    workspace keeps its layout position and buffers and is captured from them (`toplevel_rendered_bounds`;
    a job on no output is rendered by the active output). tema has no minimize state
    (`set_minimized` is ignored). Override-redirect X windows have no `WindowId`, so no handle names them.
   A window whose geometry box is empty gets `failed` (decision 4).
13. **Permission.** tema applies no consent prompt to screencopy or toplevel capture
    (`src/capture.rs` header: "Hyprland's screencopy permission prompt is intentionally not copied"),
    so none here. The only gate is the sandbox: the global is hidden from security-context clients
    (tema's fail-closed default, `SANDBOX_ALLOWED_INTERFACES` is **not** changed) and Phase 1 adds the
    interface to the `hidden_globals_from_the_decision_table_are_hidden` test (index decision).
14. **Multiple seats.** Only the cursor (decision 10) is seat-dependent; it is seat0's.
15. **Publishing.** Finished jobs are reported by the new `capture::publish_hyprland_export`, called
    wherever `publish_ext_frames` is called today: `finish_dmabuf_capture` (capture.rs) and the two
    sites in `src/drm.rs`, plus at the end of `close_toplevel` and `stop_protected_toplevel_captures`.

## What already exists (read, do not change unless a step says so)

- `src/wayland_objects/zwlr_screencopy_manager_v1.rs`, `zwlr_screencopy_frame_v1.rs`: the model for
  both new objects (advertise, copy validation, `ready`).
- `src/wayland_objects/ext_image_copy_capture_frame_v1.rs`: the toplevel branch of `queue_capture`
  calls `capture::submit_toplevel_capture(state, dispatcher, key, buffer, cursor, true)`.
- `src/capture.rs`: `CaptureRegistry` (slots, `jobs`, `samples`, `pending`, `by_window`),
  `submit_toplevel_capture` (~2029), `source_pixel_size` (~995), `target_is_live` (~537),
  `publish_screencopy` / `publish_ext_frames` (~900/937), `deliver` (~2917), `close_toplevel` (~2543),
  `stop_protected_toplevel_captures` (~2068), `apply_rendered_toplevel` / `apply_dmabuf_toplevel`
  (~2247/2316, called by `drm::sample_pending_toplevel_captures`), `finish_dmabuf_capture` (~711).
  Test helpers in `mod tests`: `client_state`, `insert_output`, `mapped_window` (a 38×40
  toplevel at scale 1), `shm_capture_buffer`, `insert_dmabuf_buffer`, `xrgb_constraints`,
  `screencopy_device`, `pipe_pair`, `attached_wlr_handle`, `window_for_key`; module helpers
  `test_request`, `test_dispatch`, `test_sent_opcodes`, `test_sent_arg`, `test_closed`, `test_deliver`.
- `src/capture_dmabuf.rs`: `dmabuf_constraints`, `screencopy_dmabuf_format` (~296), `validate_capture_dmabuf`.
- `src/wayland_objects/zwlr_foreign_toplevel_handle_v1.rs`: `key()`, `is_closed()`.
- `src/main.rs` has `#![allow(dead_code)]`.

---

## Phase 1: objects, global, SHM copy and damage

After this phase the global is advertised, both requests create frames, a frame offers SHM
buffers and copies the toplevel into an SHM buffer with `flags`/`damage`/`ready`. A dma-buf
buffer is `invalid_buffer` (no `linux_dmabuf` is offered yet). Destroying a frame frees its job.

#### Step 1.0: precondition (TOPLEVEL_MAPPING_PLAN.md Phase 1 has landed)

Run `rg -n 'fn hyprland_handle32' src/window.rs`. It must print exactly one line. If it prints
nothing, **STOP** and report `BLOCKED: TOPLEVEL_MAPPING_PLAN.md Phase 1 is missing` (this plan
does not add that helper). Also check `rg -n 'Round 4, track B' src/globals.rs` prints one line
and `rg -n 'hyprland_toplevel_export_frame_v1, HyprlandToplevelExportFrameV1' src/wayland_objects/mod.rs`
prints one line (the Phase 0 stub); otherwise STOP.

Steps 1.3 onwards are text replacements: find the quoted text exactly (whitespace included),
replace it, nothing else. A line hint is where the text starts once the earlier steps of the
same phase are applied (measured on `wip` + Phase 0, before the mapping plan, which may shift them
by a few lines); the quoted text is the truth. Run `cargo fmt` only after the last step of a phase:
it reflows some of the inserted lines; that is expected. Each step's anchor is chosen so that it
is still unique after the earlier steps.

About test counts below: with the `rtk` hook, `cargo test X` prints a summary such as
`cargo test: 11 passed`; the raw form (`rtk proxy cargo test X`) prints `test result: ok. 11 passed`.
Either form with the stated number of passed tests and 0 failed is a pass.

#### Step 1.1: new file `src/wayland_objects/hyprland_toplevel_export_manager_v1.rs`

Create it with exactly this content:

```rust
//! `hyprland_toplevel_export_manager_v1`, advertised at version 2 (ARCHITECTURE.md 5.12).
//! `capture_toplevel` names a window by `WindowId::hyprland_handle32`; version 2 adds
//! `capture_toplevel_with_wlr_toplevel_handle`. An unknown, closed or protected toplevel
//! still gets its frame, which is sent `failed` at once.

use crate::{
    capture::{self, CaptureTarget, ToplevelKey},
    clients::{Client, ClientDispatcher, RawRequest},
    globals::Global,
    object::{Object, Parser, RequestResult},
    protocol_generated::{
        hyprland_toplevel_export_manager_v1, wl_display, Constants,
        HyprlandToplevelExportFrameV1Id, HyprlandToplevelExportManagerV1Id, NewId, WaylandId,
    },
    state::{GrabbedObject, State},
    wayland_objects::{
        hyprland_toplevel_export_frame_v1::HyprlandToplevelExportFrameV1, wl_display::WlDisplay,
    },
};

#[derive(Debug)]
pub struct HyprlandToplevelExportManagerV1Global;

impl HyprlandToplevelExportManagerV1Global {
    pub fn new() -> Box<dyn Global> {
        Box::new(Self)
    }
}

impl Global for HyprlandToplevelExportManagerV1Global {
    fn interface(&self) -> (&'static str, u32) {
        (
            HyprlandToplevelExportManagerV1::INTERFACE_NAME,
            HyprlandToplevelExportManagerV1::INTERFACE_VERSION,
        )
    }

    fn bind(
        &mut self,
        client: &mut Client,
        state: &mut State,
        id: NewId,
        version: u32,
        _dispatcher: &mut ClientDispatcher,
    ) {
        let id = HyprlandToplevelExportManagerV1Id::from(id);
        let _ = client.insert_object(state, HyprlandToplevelExportManagerV1::new(id, version));
    }
}

#[derive(Debug)]
pub struct HyprlandToplevelExportManagerV1 {
    id: HyprlandToplevelExportManagerV1Id,
    version: u32,
}

impl HyprlandToplevelExportManagerV1 {
    pub fn new(id: HyprlandToplevelExportManagerV1Id, version: u32) -> Self {
        Self { id, version }
    }
}

impl Object for HyprlandToplevelExportManagerV1 {
    fn id(&self) -> WaylandId {
        self.id.into()
    }

    fn on(
        self: GrabbedObject<Self>,
        client: &mut Client,
        state: &mut State,
        req: RawRequest,
        dispatcher: &mut ClientDispatcher,
    ) -> RequestResult {
        use hyprland_toplevel_export_manager_v1::Request::*;
        match client.parse::<Self>(req, dispatcher)? {
            // Frames stay valid: they do not refer to the manager.
            Destroy => {
                client.delete_id(&WlDisplay::default(), state, dispatcher, self.id.into());
            }
            CaptureToplevel { frame, overlay_cursor, handle } => {
                let key = capture::toplevel_key_for_hyprland_handle(state, handle);
                start_frame(client, state, dispatcher, frame, overlay_cursor != 0, key);
            }
            CaptureToplevelWithWlrToplevelHandle { frame, overlay_cursor, handle } => {
                if self.version
                    < hyprland_toplevel_export_manager_v1::CAPTURE_TOPLEVEL_WITH_WLR_TOPLEVEL_HANDLE_SINCE
                {
                    client.protocol_violation_disconnect(
                        dispatcher,
                        self.id.into(),
                        wl_display::Error::InvalidMethod as u32,
                        "hyprland_toplevel_export_manager_v1.capture_toplevel_with_wlr_toplevel_handle requires version 2",
                    );
                    return Ok(());
                }
                let Some(handle) = client.resolve(handle, state) else {
                    client.protocol_violation_disconnect(
                        dispatcher,
                        self.id.into(),
                        wl_display::Error::InvalidObject as u32,
                        "toplevel export requires a live zwlr_foreign_toplevel_handle_v1",
                    );
                    return Ok(());
                };
                let key = {
                    let handle = handle.rref(state);
                    (!handle.is_closed()).then(|| handle.key())
                };
                start_frame(client, state, dispatcher, frame, overlay_cursor != 0, key);
            }
        }
        Ok(())
    }
}

/// Create the frame. A live, unprotected toplevel gets its `buffer` events and
/// `buffer_done`; anything else gets `failed`.
fn start_frame(
    client: &mut Client,
    state: &mut State,
    dispatcher: &mut ClientDispatcher,
    frame: HyprlandToplevelExportFrameV1Id,
    overlay_cursor: bool,
    key: Option<ToplevelKey>,
) {
    let key = key.filter(|key| {
        capture::target_is_live(state, CaptureTarget::Toplevel(*key))
            && !state.session_lock.input_gated()
    });
    let (resolved, _) =
        client.insert_object(state, HyprlandToplevelExportFrameV1::new(frame, key, overlay_cursor));
    let Some(key) = key else {
        if let Some(frame) = resolved.try_ref_mut(state) {
            frame.fail(dispatcher);
        }
        return;
    };
    state.capture.track_hyprland_export(resolved, key);
    let size = capture::source_pixel_size(state, CaptureTarget::Toplevel(key));
    let Some(frame) = resolved.try_ref_mut(state) else {
        return;
    };
    match size {
        Some((width, height)) => frame.advertise(width, height, dispatcher),
        None => frame.fail(dispatcher),
    }
}
```

#### Step 1.2: new file `src/wayland_objects/hyprland_toplevel_export_frame_v1.rs`

Create it with exactly this content:

```rust
//! One `hyprland_toplevel_export_frame_v1` (ARCHITECTURE.md 5.12). The image is the one
//! ext-image-copy captures for a toplevel (`capture::submit_toplevel_capture`). `copy` is
//! accepted once and queued on the shared capture backend. `ready` or `failed` is sent once.

use crate::{
    capture::{self, CaptureCursor, CaptureQueueError, CaptureSample, CaptureTarget, ToplevelKey},
    clients::{Client, ClientDispatcher, EventWriter, RawRequest},
    object::{Object, Parser, RequestResult},
    protocol_generated::{
        hyprland_toplevel_export_frame_v1, wl_display, HyprlandToplevelExportFrameV1Id, WaylandId,
        WlBufferId,
    },
    state::{GrabbedObject, State},
    wayland_objects::wl_display::WlDisplay,
};

#[derive(Debug)]
pub struct HyprlandToplevelExportFrameV1 {
    id: HyprlandToplevelExportFrameV1Id,
    /// `None` when the handle named no live, unprotected toplevel: the frame failed at once.
    key: Option<ToplevelKey>,
    overlay_cursor: bool,
    /// Size sent in the `buffer` events.
    advertised: Option<(i32, i32)>,
    /// `copy` was received.
    used: bool,
    /// `ready` or `failed` was sent.
    finished: bool,
}

impl HyprlandToplevelExportFrameV1 {
    pub(crate) fn new(
        id: HyprlandToplevelExportFrameV1Id,
        key: Option<ToplevelKey>,
        overlay_cursor: bool,
    ) -> Self {
        Self {
            id,
            key,
            overlay_cursor,
            advertised: None,
            used: false,
            finished: false,
        }
    }

    pub(crate) fn fail(&mut self, dispatcher: &mut ClientDispatcher) {
        if self.finished {
            return;
        }
        self.finished = true;
        self.send_event(hyprland_toplevel_export_frame_v1::Event::Failed, dispatcher);
    }

    /// One `buffer` per SHM capture format (ARGB8888 first, like wlr-screencopy), then
    /// `buffer_done`. The size is the toplevel image in buffer pixels.
    pub(crate) fn advertise(&mut self, width: i32, height: i32, dispatcher: &mut ClientDispatcher) {
        let (Ok(wire_width), Ok(wire_height)) = (u32::try_from(width), u32::try_from(height))
        else {
            self.fail(dispatcher);
            return;
        };
        let stride = wire_width.saturating_mul(4);
        for format in crate::drm::shm_capture_formats().filter_map(|format| format.wayland_shm_id) {
            self.send_event(
                hyprland_toplevel_export_frame_v1::Event::Buffer {
                    format,
                    width: wire_width,
                    height: wire_height,
                    stride,
                },
                dispatcher,
            );
        }
        self.send_event(hyprland_toplevel_export_frame_v1::Event::BufferDone, dispatcher);
        self.advertised = Some((width, height));
    }

    /// `flags`, then one `damage` per rect when `copy` did not set `ignore_damage`, then `ready`.
    pub(crate) fn ready(&mut self, sample: &CaptureSample, dispatcher: &mut ClientDispatcher) {
        if self.finished {
            return;
        }
        self.finished = true;
        self.send_event(
            hyprland_toplevel_export_frame_v1::Event::Flags { flags: sample.flags },
            dispatcher,
        );
        for rect in &sample.damage {
            if rect.width <= 0 || rect.height <= 0 || rect.x < 0 || rect.y < 0 {
                continue;
            }
            self.send_event(
                hyprland_toplevel_export_frame_v1::Event::Damage {
                    x: rect.x as u32,
                    y: rect.y as u32,
                    width: rect.width as u32,
                    height: rect.height as u32,
                },
                dispatcher,
            );
        }
        self.send_event(
            hyprland_toplevel_export_frame_v1::Event::Ready {
                tv_sec_hi: sample.tv_sec_hi,
                tv_sec_lo: sample.tv_sec_lo,
                tv_nsec: sample.tv_nsec,
            },
            dispatcher,
        );
    }

    fn delete_self(
        &self,
        client: &mut Client,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
    ) {
        if let Some(frame) = client.resolve(self.id, state) {
            state.capture.forget_hyprland_export(frame);
        }
        client.delete_id(&WlDisplay::default(), state, dispatcher, self.id.into());
    }

    fn invalid_buffer(&self, client: &mut Client, dispatcher: &mut ClientDispatcher) {
        client.protocol_violation_disconnect(
            dispatcher,
            self.id.into(),
            hyprland_toplevel_export_frame_v1::Error::InvalidBuffer as u32,
            "hyprland_toplevel_export_frame_v1 copy buffer has the wrong size, format, or stride",
        );
    }

    fn copy(
        &mut self,
        client: &mut Client,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
        buffer: WlBufferId,
        ignore_damage: i32,
    ) {
        if self.used {
            client.protocol_violation_disconnect(
                dispatcher,
                self.id.into(),
                hyprland_toplevel_export_frame_v1::Error::AlreadyUsed as u32,
                "hyprland_toplevel_export_frame_v1.copy was already requested",
            );
            return;
        }
        let Some(buffer) = client.resolve::<WlBufferId>(buffer, state) else {
            client.protocol_violation_disconnect(
                dispatcher,
                self.id.into(),
                wl_display::Error::InvalidObject as u32,
                "hyprland_toplevel_export_frame_v1.copy requires a live wl_buffer",
            );
            return;
        };
        self.used = true;
        if self.finished {
            // `failed` was already sent; the client should destroy the frame.
            return;
        }
        let (Some(key), Some((width, height))) = (self.key, self.advertised) else {
            self.fail(dispatcher);
            return;
        };
        if capture::source_pixel_size(state, CaptureTarget::Toplevel(key)) != Some((width, height))
        {
            // Closed, or resized since `buffer`: not the client's fault. It starts a new frame.
            self.fail(dispatcher);
            return;
        }
        let Some(buffer_ref) = buffer.try_ref(state) else {
            self.invalid_buffer(client, dispatcher);
            return;
        };
        let content = buffer_ref.content().clone();
        let buffer_matches = if content.dmabuf().is_some() {
            // No `linux_dmabuf` event was sent.
            false
        } else {
            match content.begin_capture_write(width, height) {
                Ok(write) => write.stride_bytes() == (width as usize).saturating_mul(4),
                Err(_) => false,
            }
        };
        if !buffer_matches {
            self.invalid_buffer(client, dispatcher);
            return;
        }
        let cursor =
            if self.overlay_cursor { CaptureCursor::Painted } else { CaptureCursor::Hidden };
        match capture::submit_toplevel_capture(
            state,
            dispatcher,
            key,
            buffer,
            cursor,
            ignore_damage == 0,
        ) {
            Ok(job) => {
                if let Some(frame) = client.resolve(self.id, state) {
                    state.capture.bind_hyprland_export_job(frame, job);
                }
            }
            Err(
                CaptureQueueError::Buffer(_)
                | CaptureQueueError::BufferGone
                | CaptureQueueError::Dmabuf(_),
            ) => self.invalid_buffer(client, dispatcher),
            Err(
                CaptureQueueError::SourceGone
                | CaptureQueueError::EmptyRegion
                | CaptureQueueError::BufferBusy
                | CaptureQueueError::Protected,
            ) => self.fail(dispatcher),
        }
    }
}

impl Object for HyprlandToplevelExportFrameV1 {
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
        use hyprland_toplevel_export_frame_v1::Request::*;
        match client.parse::<Self>(req, dispatcher)? {
            Destroy => self.delete_self(client, state, dispatcher),
            Copy { buffer, ignore_damage } => {
                self.copy(client, state, dispatcher, buffer, ignore_damage);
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
        if let Some(frame) = client.resolve(self.id, state) {
            state.capture.forget_hyprland_export(frame);
        }
    }
}
```

#### Step 1.3: `src/capture.rs`, the `use crate::{ … protocol_generated::{ … } }` list at the top: add `HyprlandToplevelExportFrameV1Id`

Hint: `src/capture.rs:22`. Find this exact text (it occurs once):
```rust
        ExtImageCopyCaptureSessionV1Id, WlBufferId, WlOutputId, WlPointerId, WlSurfaceId,
```
Replace it with:
```rust
        ExtImageCopyCaptureSessionV1Id, HyprlandToplevelExportFrameV1Id, WlBufferId, WlOutputId,
        WlPointerId, WlSurfaceId,
```

#### Step 1.4: `src/capture.rs`: add `HyprlandExportSlot` after `struct ScreencopySlot`

Hint: `src/capture.rs:231`. Find this exact text (it occurs once):
```rust
#[derive(Clone, Copy, Debug)]
struct ScreencopySlot {
    frame: Resolved<ZwlrScreencopyFrameV1Id>,
    output_id: OutputId,
    job: Option<CaptureJobId>,
    reported: bool,
}
```
Replace it with:
```rust
#[derive(Clone, Copy, Debug)]
struct ScreencopySlot {
    frame: Resolved<ZwlrScreencopyFrameV1Id>,
    output_id: OutputId,
    job: Option<CaptureJobId>,
    reported: bool,
}

/// One `hyprland_toplevel_export_frame_v1` that was advertised for a live toplevel.
#[derive(Clone, Copy, Debug)]
struct HyprlandExportSlot {
    frame: Resolved<HyprlandToplevelExportFrameV1Id>,
    key: ToplevelKey,
    job: Option<CaptureJobId>,
    reported: bool,
}
```

#### Step 1.5: `src/capture.rs`, `enum Pending`: add two variants after `FinishScreencopy`

Hint: `src/capture.rs:258`. Find this exact text (it occurs once):
```rust
    FinishScreencopy {
        frame: Resolved<ZwlrScreencopyFrameV1Id>,
        job: CaptureJobId,
    },
```
Replace it with:
```rust
    FinishScreencopy {
        frame: Resolved<ZwlrScreencopyFrameV1Id>,
        job: CaptureJobId,
    },
    FailHyprlandExport(Resolved<HyprlandToplevelExportFrameV1Id>),
    FinishHyprlandExport {
        frame: Resolved<HyprlandToplevelExportFrameV1Id>,
        job: CaptureJobId,
    },
```

#### Step 1.6: `src/capture.rs`, `struct CaptureRegistry`: add the `hyprland_export` field

Hint: `src/capture.rs:318`. Find this exact text (it occurs once):
```rust
    screencopy: Vec<ScreencopySlot>,
    subscribers: Vec<ToplevelSubscriber>,
```
Replace it with:
```rust
    screencopy: Vec<ScreencopySlot>,
    hyprland_export: Vec<HyprlandExportSlot>,
    subscribers: Vec<ToplevelSubscriber>,
```

#### Step 1.7: `src/capture.rs`, `impl CaptureRegistry`: add `track_hyprland_export` and `bind_hyprland_export_job` after `bind_screencopy_job`

Hint: `src/capture.rs:387`. Find this exact text (it occurs once):
```rust
            .screencopy
            .iter_mut()
            .find(|slot| slot.frame.wayland_id() == frame)
        {
            slot.job = Some(job);
        }
    }
```
Replace it with:
```rust
            .screencopy
            .iter_mut()
            .find(|slot| slot.frame.wayland_id() == frame)
        {
            slot.job = Some(job);
        }
    }

    pub(crate) fn track_hyprland_export(
        &mut self,
        frame: Resolved<HyprlandToplevelExportFrameV1Id>,
        key: ToplevelKey,
    ) {
        self.hyprland_export
            .push(HyprlandExportSlot { frame, key, job: None, reported: false });
    }

    /// Matches the resolved frame (client and id): two clients may use the same frame id.
    pub(crate) fn bind_hyprland_export_job(
        &mut self,
        frame: Resolved<HyprlandToplevelExportFrameV1Id>,
        job: CaptureJobId,
    ) {
        if let Some(slot) = self
            .hyprland_export
            .iter_mut()
            .find(|slot| slot.frame == frame)
        {
            slot.job = Some(job);
        }
    }
```

#### Step 1.8: `src/capture.rs`, `impl CaptureRegistry`: add `forget_hyprland_export` after `forget_screencopy`

Hint: `src/capture.rs:487`. Find this exact text (it occurs once):
```rust
        self.screencopy.retain(|slot| slot.frame != frame);
        self.retain_pending(|item| !matches!(item, Pending::FailScreencopy(id) if *id == frame));
    }
```
Replace it with:
```rust
        self.screencopy.retain(|slot| slot.frame != frame);
        self.retain_pending(|item| !matches!(item, Pending::FailScreencopy(id) if *id == frame));
    }

    /// Forget a destroyed frame and its job, whatever the job's status, so nothing is left
    /// behind until the client disconnects (R3_FOLLOWUPS.md item 3).
    pub(crate) fn forget_hyprland_export(
        &mut self,
        frame: Resolved<HyprlandToplevelExportFrameV1Id>,
    ) {
        let jobs: Vec<CaptureJobId> = self
            .hyprland_export
            .iter()
            .filter(|slot| slot.frame == frame)
            .filter_map(|slot| slot.job)
            .collect();
        for job in jobs {
            self.jobs.remove(&job);
            self.samples.remove(&job);
        }
        self.hyprland_export.retain(|slot| slot.frame != frame);
        self.retain_pending(|item| {
            !matches!(
                item,
                Pending::FailHyprlandExport(id) | Pending::FinishHyprlandExport { frame: id, .. }
                    if *id == frame
            )
        });
    }
```

#### Step 1.9: `src/capture.rs`, `CaptureRegistry::drop_client`: forget the client's frames

Hint: `src/capture.rs:545`. Find this exact text (it occurs once):
```rust
        self.screencopy
            .retain(|slot| slot.frame.client_id() != client_id);
        self.subscribers
```
Replace it with:
```rust
        self.screencopy
            .retain(|slot| slot.frame.client_id() != client_id);
        self.hyprland_export
            .retain(|slot| slot.frame.client_id() != client_id);
        self.subscribers
```

#### Step 1.10: `src/capture.rs`, `finish_dmabuf_capture`: publish Hyprland frames too

Hint: `src/capture.rs:792`. Find this exact text (it occurs once):
```rust
    job.fence = None;
    publish_screencopy(state, dispatcher);
    publish_ext_frames(state, dispatcher);
}
```
Replace it with:
```rust
    job.fence = None;
    publish_screencopy(state, dispatcher);
    publish_ext_frames(state, dispatcher);
    publish_hyprland_export(state, dispatcher);
}
```

#### Step 1.11: `src/capture.rs`: add `publish_hyprland_export` and `toplevel_key_for_hyprland_handle` between `publish_ext_frames` and `ext_failure_reason`

Hint: `src/capture.rs:1039`. Find this exact text (it occurs once):
```rust
    dispatch_deliver(dispatcher, clients);
}

/// Pixel size a client must allocate for this session. Cursor sessions use the cursor image.
fn ext_failure_reason(state: &State, job_id: CaptureJobId) -> u32 {
```
Replace it with:
```rust
    dispatch_deliver(dispatcher, clients);
}

/// Send `flags`, `damage` and `ready`, or `failed`, for Hyprland export frames whose job
/// finished.
pub(crate) fn publish_hyprland_export(state: &mut State, dispatcher: &mut Dispatcher) {
    let finished: Vec<_> = state
        .capture
        .hyprland_export
        .iter()
        .filter_map(|slot| {
            if slot.reported {
                return None;
            }
            let job = slot.job?;
            let status = state.capture.jobs.get(&job)?.status;
            if matches!(status, CaptureJobStatus::Queued | CaptureJobStatus::Rendering) {
                return None;
            }
            Some((slot.frame, job))
        })
        .collect();
    let mut clients = BTreeSet::new();
    for (frame, job) in finished {
        if let Some(slot) = state
            .capture
            .hyprland_export
            .iter_mut()
            .find(|slot| slot.frame == frame)
        {
            slot.reported = true;
        }
        let client_id = frame.client_id();
        state
            .capture
            .enqueue(client_id, Pending::FinishHyprlandExport { frame, job });
        clients.insert(client_id);
    }
    dispatch_deliver(dispatcher, clients);
}

/// The mapped toplevel named by a `hyprland_toplevel_export_manager_v1.capture_toplevel`
/// handle: the window whose `WindowId::hyprland_handle32` equals it. Should two mapped
/// windows share the low 32 bits, the oldest window wins.
pub(crate) fn toplevel_key_for_hyprland_handle(state: &State, handle: u32) -> Option<ToplevelKey> {
    state
        .capture
        .by_window
        .iter()
        .find(|(window, _)| window.hyprland_handle32() == handle)
        .map(|(_, key)| *key)
}

/// Pixel size a client must allocate for this session. Cursor sessions use the cursor image.
fn ext_failure_reason(state: &State, job_id: CaptureJobId) -> u32 {
```

#### Step 1.12: `src/capture.rs`, `pub fn deliver`, the second `match item` loop: add two arms after the `Pending::FinishScreencopy` arm

Hint: `src/capture.rs:3107`. Find this exact text (it occurs once):
```rust
                state.capture.jobs.remove(&job);
                state.capture.samples.remove(&job);
            }
            Pending::CloseHandle(handle) => {
```
Replace it with:
```rust
                state.capture.jobs.remove(&job);
                state.capture.samples.remove(&job);
            }
            Pending::FailHyprlandExport(frame) => {
                if let Some(frame) = frame.try_ref_mut(state) {
                    frame.fail(dispatcher);
                }
            }
            Pending::FinishHyprlandExport { frame, job } => {
                let status = state.capture.jobs.get(&job).map(|job| job.status);
                let sample = state.capture.samples.get(&job).cloned();
                if let Some(frame) = frame.try_ref_mut(state) {
                    if let (Some(CaptureJobStatus::Written), Some(sample)) = (status, sample) {
                        frame.ready(&sample, dispatcher);
                    } else {
                        frame.fail(dispatcher);
                    }
                }
                state.capture.jobs.remove(&job);
                state.capture.samples.remove(&job);
            }
            Pending::CloseHandle(handle) => {
```

#### Step 1.13: `src/capture.rs`, end of the file (end of `mod tests`): add the test module `hyprland_export`

Hint: `src/capture.rs:8148`. Find this exact text (it occurs once):
```rust
        assert!(cursor_snapshot_for_seat(&mut state, SeatId::TOMBSTONE, scale).is_none());
        assert!(state.seats.tombstone_is_pristine());
    }
}
```
Replace it with:
```rust
        assert!(cursor_snapshot_for_seat(&mut state, SeatId::TOMBSTONE, scale).is_none());
        assert!(state.seats.tombstone_is_pristine());
    }

    /// hyprland-toplevel-export (TOPLEVEL_EXPORT_PLAN.md). `mapped_window` gives a 38x40
    /// toplevel at scale 1.
    mod hyprland_export {
        use super::*;
        use crate::{
            protocol_generated::{
                HyprlandToplevelExportFrameV1Id, HyprlandToplevelExportManagerV1Id,
            },
            wayland_objects::hyprland_toplevel_export_manager_v1::HyprlandToplevelExportManagerV1,
        };

        const MANAGER: u32 = 95;
        const FRAME: u32 = 96;
        const SHM: u32 = 97;

        fn export_manager(client: &mut crate::clients::Client, state: &mut State, version: u32) {
            client.insert_object(
                state,
                HyprlandToplevelExportManagerV1::new(
                    HyprlandToplevelExportManagerV1Id::from(MANAGER),
                    version,
                ),
            );
        }

        fn capture_by_handle(
            client: &mut crate::clients::Client,
            state: &mut State,
            dispatcher: &mut Dispatcher,
            frame: u32,
            overlay_cursor: i32,
            handle: u32,
        ) {
            let mut event = test_request(MANAGER, 0, 3);
            event.id(HyprlandToplevelExportFrameV1Id::from(frame));
            event.int(overlay_cursor);
            event.uint(handle);
            test_dispatch(
                client,
                state,
                dispatcher,
                HyprlandToplevelExportManagerV1Id::from(MANAGER),
                event,
            );
        }

        fn capture_by_wlr_handle(
            client: &mut crate::clients::Client,
            state: &mut State,
            dispatcher: &mut Dispatcher,
            frame: u32,
            handle_id: u32,
        ) {
            let mut event = test_request(MANAGER, 2, 3);
            event.id(HyprlandToplevelExportFrameV1Id::from(frame));
            event.int(0);
            event.id(ZwlrForeignToplevelHandleV1Id::from(handle_id));
            test_dispatch(
                client,
                state,
                dispatcher,
                HyprlandToplevelExportManagerV1Id::from(MANAGER),
                event,
            );
        }

        fn copy(
            client: &mut crate::clients::Client,
            state: &mut State,
            dispatcher: &mut Dispatcher,
            frame: u32,
            buffer: u32,
            ignore_damage: i32,
        ) {
            let mut event = with_id(test_request(frame, 0, 2), WlBufferId::from(buffer));
            event.int(ignore_damage);
            test_dispatch(
                client,
                state,
                dispatcher,
                HyprlandToplevelExportFrameV1Id::from(frame),
                event,
            );
        }

        fn destroy_frame(
            client: &mut crate::clients::Client,
            state: &mut State,
            dispatcher: &mut Dispatcher,
            frame: u32,
        ) {
            test_dispatch(
                client,
                state,
                dispatcher,
                HyprlandToplevelExportFrameV1Id::from(frame),
                test_request(frame, 1, 0),
            );
        }

        fn handle_of(state: &State, key: ToplevelKey) -> u32 {
            window_for_key(state, key).hyprland_handle32()
        }

        fn shm_38x40(client: &mut crate::clients::Client, state: &mut State, id: u32) {
            shm_capture_buffer(client, state, id, 38, 40, 152, vec![0; 6080], crate::drm::ARGB8888);
        }

        /// The job of the only Hyprland export frame that queued a copy.
        fn queued_job(state: &State) -> CaptureJobId {
            state
                .capture
                .hyprland_export
                .iter()
                .find_map(|slot| slot.job)
                .expect("queued hyprland export job")
        }

        fn render_shm(state: &mut State, key: ToplevelKey, job: CaptureJobId) {
            apply_rendered_toplevel(
                &mut state.capture,
                &state.objects,
                key,
                38,
                40,
                &[],
                RenderedOutputCopy { job_id: job, bytes: vec![0x11; 6080], stride: 152, read_ok: true },
                CaptureTimestamp { sec: 9, nsec: 3 },
            );
        }

        #[test]
        fn an_unknown_handle_gets_a_failed_frame_and_copy_is_used_once() {
            let (mut client, mut dispatcher, mut state) = client_state();
            export_manager(&mut client, &mut state, 2);
            capture_by_handle(&mut client, &mut state, &mut dispatcher, FRAME, 0, 0xdead_beef);
            assert_eq!(test_sent_opcodes(&dispatcher, FRAME), vec![4]);
            assert!(state.capture.hyprland_export.is_empty());
            shm_38x40(&mut client, &mut state, SHM);
            copy(&mut client, &mut state, &mut dispatcher, FRAME, SHM, 0);
            assert!(!test_closed(&dispatcher, &client));
            assert_eq!(test_sent_opcodes(&dispatcher, FRAME), vec![4]);
            copy(&mut client, &mut state, &mut dispatcher, FRAME, SHM, 0);
            assert!(test_closed(&dispatcher, &client));
        }

        #[test]
        fn capture_toplevel_copies_shm_with_flags_damage_and_ready() {
            let (mut client, mut dispatcher, mut state) = client_state();
            let (_surface, key) = mapped_window(&mut client, &mut state, &mut dispatcher);
            export_manager(&mut client, &mut state, 1);
            let handle = handle_of(&state, key);
            capture_by_handle(&mut client, &mut state, &mut dispatcher, FRAME, 0, handle);
            assert_eq!(test_sent_opcodes(&dispatcher, FRAME), vec![0, 0, 6]);
            assert!(test_sent_arg(&dispatcher, FRAME, 0, 0));
            assert!(test_sent_arg(&dispatcher, FRAME, 0, 1));
            shm_38x40(&mut client, &mut state, SHM);
            copy(&mut client, &mut state, &mut dispatcher, FRAME, SHM, 0);
            assert!(!test_closed(&dispatcher, &client));
            let job = queued_job(&state);
            assert_eq!(capture_job_cursor(&state, job), Some(CaptureCursor::Hidden));
            render_shm(&mut state, key, job);
            publish_hyprland_export(&mut state, &mut dispatcher);
            test_deliver(&mut client, &mut state, &mut dispatcher);
            // buffer, buffer, buffer_done, flags, damage (the whole image first), ready
            assert_eq!(test_sent_opcodes(&dispatcher, FRAME), vec![0, 0, 6, 2, 1, 3]);
            assert!(test_sent_arg(&dispatcher, FRAME, 2, 0));
            assert!(test_sent_arg(&dispatcher, FRAME, 3, 0));
            assert!(state.capture.jobs.is_empty());
            assert!(state.capture.samples.is_empty());
            let stored = client
                .resolve(WlBufferId::from(SHM), &state)
                .unwrap()
                .rref(&state)
                .content()
                .begin_capture_write(38, 40)
                .unwrap();
            assert_eq!(stored.as_slice()[..4], [0x11, 0x11, 0x11, 0x11]);
        }

        #[test]
        fn ignore_damage_sends_no_damage_and_overlay_cursor_paints() {
            let (mut client, mut dispatcher, mut state) = client_state();
            let (_surface, key) = mapped_window(&mut client, &mut state, &mut dispatcher);
            export_manager(&mut client, &mut state, 2);
            let handle = handle_of(&state, key);
            capture_by_handle(&mut client, &mut state, &mut dispatcher, FRAME, 1, handle);
            shm_38x40(&mut client, &mut state, SHM);
            copy(&mut client, &mut state, &mut dispatcher, FRAME, SHM, 1);
            let job = queued_job(&state);
            assert_eq!(capture_job_cursor(&state, job), Some(CaptureCursor::Painted));
            render_shm(&mut state, key, job);
            publish_hyprland_export(&mut state, &mut dispatcher);
            test_deliver(&mut client, &mut state, &mut dispatcher);
            assert_eq!(test_sent_opcodes(&dispatcher, FRAME), vec![0, 0, 6, 2, 3]);
            copy(&mut client, &mut state, &mut dispatcher, FRAME, SHM, 1);
            assert!(test_closed(&dispatcher, &client));
        }

        #[test]
        fn a_buffer_of_the_wrong_size_is_invalid_buffer() {
            let (mut client, mut dispatcher, mut state) = client_state();
            let (_surface, key) = mapped_window(&mut client, &mut state, &mut dispatcher);
            export_manager(&mut client, &mut state, 2);
            let handle = handle_of(&state, key);
            capture_by_handle(&mut client, &mut state, &mut dispatcher, FRAME, 0, handle);
            shm_capture_buffer(
                &mut client,
                &mut state,
                SHM,
                2,
                2,
                8,
                vec![0; 16],
                crate::drm::ARGB8888,
            );
            copy(&mut client, &mut state, &mut dispatcher, FRAME, SHM, 0);
            assert!(test_closed(&dispatcher, &client));
            assert!(state.capture.jobs.is_empty());
        }

        #[test]
        fn a_resize_between_buffer_and_copy_fails_the_frame() {
            let (mut client, mut dispatcher, mut state) = client_state();
            let (surface, key) = mapped_window(&mut client, &mut state, &mut dispatcher);
            export_manager(&mut client, &mut state, 2);
            let handle = handle_of(&state, key);
            capture_by_handle(&mut client, &mut state, &mut dispatcher, FRAME, 0, handle);
            surface
                .ref_mut(&mut state)
                .test_map(crate::state::ObjectId::from(1usize), 10, 20, 60, 40);
            state.mark_root_geometry_dirty(surface);
            assert_eq!(source_pixel_size(&state, CaptureTarget::Toplevel(key)), Some((60, 40)));
            shm_38x40(&mut client, &mut state, SHM);
            copy(&mut client, &mut state, &mut dispatcher, FRAME, SHM, 0);
            assert!(!test_closed(&dispatcher, &client));
            assert_eq!(test_sent_opcodes(&dispatcher, FRAME), vec![0, 0, 6, 4]);
            assert!(state.capture.jobs.is_empty());
        }

        #[test]
        fn the_wlr_handle_request_needs_version_2() {
            let (mut client, mut dispatcher, mut state) = client_state();
            let (_key, _handle, handle_id) =
                attached_wlr_handle(&mut client, &mut state, &mut dispatcher);
            export_manager(&mut client, &mut state, 1);
            capture_by_wlr_handle(&mut client, &mut state, &mut dispatcher, FRAME, handle_id);
            assert!(test_closed(&dispatcher, &client));
        }

        #[test]
        fn a_wlr_handle_capture_advertises_and_a_closed_handle_fails() {
            let (mut client, mut dispatcher, mut state) = client_state();
            let (key, handle, handle_id) =
                attached_wlr_handle(&mut client, &mut state, &mut dispatcher);
            export_manager(&mut client, &mut state, 2);
            capture_by_wlr_handle(&mut client, &mut state, &mut dispatcher, FRAME, handle_id);
            assert_eq!(test_sent_opcodes(&dispatcher, FRAME), vec![0, 0, 6]);
            close_toplevel(&mut state, &mut dispatcher, key);
            test_deliver(&mut client, &mut state, &mut dispatcher);
            assert!(handle.rref(&state).is_closed());
            capture_by_wlr_handle(&mut client, &mut state, &mut dispatcher, FRAME + 2, handle_id);
            assert_eq!(test_sent_opcodes(&dispatcher, FRAME + 2), vec![4]);
            assert!(!test_closed(&dispatcher, &client));
        }

        #[test]
        fn a_frame_requested_while_locked_fails() {
            let (mut client, mut dispatcher, mut state) = client_state();
            let (_surface, key) = mapped_window(&mut client, &mut state, &mut dispatcher);
            export_manager(&mut client, &mut state, 2);
            let lock = client
                .insert_object(
                    &mut state,
                    crate::wayland_objects::ext_session_lock_v1::ExtSessionLockV1::new(
                        crate::protocol_generated::ExtSessionLockV1Id::from(91),
                        client.client_id(),
                    ),
                )
                .0;
            state.session_lock.install(
                client.client_id(),
                lock,
                false,
                crate::session_lock::PreLockFocus::default(),
                [],
            );
            let handle = handle_of(&state, key);
            capture_by_handle(&mut client, &mut state, &mut dispatcher, FRAME, 0, handle);
            assert_eq!(test_sent_opcodes(&dispatcher, FRAME), vec![4]);
            assert!(state.capture.hyprland_export.is_empty());
        }

        #[test]
        fn two_clients_with_the_same_frame_id_keep_their_own_jobs() {
            let (mut client, mut dispatcher, mut state) = client_state();
            let (_surface, key) = mapped_window(&mut client, &mut state, &mut dispatcher);
            let (mut client2, mut dispatcher2) = test_client_and_dispatcher(2);
            export_manager(&mut client, &mut state, 2);
            export_manager(&mut client2, &mut state, 2);
            let handle = handle_of(&state, key);
            capture_by_handle(&mut client, &mut state, &mut dispatcher, FRAME, 0, handle);
            capture_by_handle(&mut client2, &mut state, &mut dispatcher2, FRAME, 0, handle);
            shm_38x40(&mut client2, &mut state, SHM);
            copy(&mut client2, &mut state, &mut dispatcher2, FRAME, SHM, 0);
            assert_eq!(state.capture.hyprland_export.len(), 2);
            assert!(state.capture.hyprland_export.iter().all(|slot| {
                (slot.frame.client_id() == client2.client_id()) == slot.job.is_some()
            }));
        }

        #[test]
        fn a_wlr_handle_id_that_is_not_a_live_handle_is_invalid_object() {
            let (mut client, mut dispatcher, mut state) = client_state();
            let (_surface, _key) = mapped_window(&mut client, &mut state, &mut dispatcher);
            export_manager(&mut client, &mut state, 2);
            capture_by_wlr_handle(&mut client, &mut state, &mut dispatcher, FRAME, 12345);
            assert!(test_closed(&dispatcher, &client));
            assert!(state.capture.hyprland_export.is_empty());
        }

        #[test]
        fn destroying_a_frame_with_a_queued_copy_frees_its_job() {
            let (mut client, mut dispatcher, mut state) = client_state();
            let (_surface, key) = mapped_window(&mut client, &mut state, &mut dispatcher);
            export_manager(&mut client, &mut state, 2);
            let handle = handle_of(&state, key);
            capture_by_handle(&mut client, &mut state, &mut dispatcher, FRAME, 0, handle);
            shm_38x40(&mut client, &mut state, SHM);
            copy(&mut client, &mut state, &mut dispatcher, FRAME, SHM, 0);
            let job = queued_job(&state);
            destroy_frame(&mut client, &mut state, &mut dispatcher, FRAME);
            assert!(state.capture.hyprland_export.is_empty());
            assert!(state.capture.jobs.is_empty());
            render_shm(&mut state, key, job);
            assert!(state.capture.samples.is_empty());
        }
    }
}
```

#### Step 1.14: `src/drm.rs`, first publish site (24-space indentation, inside the blocked-pipeline branch, ~`drm.rs:7498`)

Hint: `src/drm.rs:7498`. Find this exact text (it occurs once):
```rust
                        crate::capture::publish_screencopy(state, dispatcher);
                        crate::capture::publish_ext_frames(state, dispatcher);
```
Replace it with:
```rust
                        crate::capture::publish_screencopy(state, dispatcher);
                        crate::capture::publish_ext_frames(state, dispatcher);
                        crate::capture::publish_hyprland_export(state, dispatcher);
```

#### Step 1.15: `src/drm.rs`, second publish site (8-space indentation, end of the frame handler, ~`drm.rs:7972`)

Hint: `src/drm.rs:7973`. Find this exact text (it occurs once):
```rust
        crate::capture::publish_screencopy(state, dispatcher);
        crate::capture::publish_ext_frames(state, dispatcher);
        if !crate::capture::dmabuf_jobs_pending(&state.capture, self.drm_id) {
```
Replace it with:
```rust
        crate::capture::publish_screencopy(state, dispatcher);
        crate::capture::publish_ext_frames(state, dispatcher);
        crate::capture::publish_hyprland_export(state, dispatcher);
        if !crate::capture::dmabuf_jobs_pending(&state.capture, self.drm_id) {
```

#### Step 1.16: `src/wayland_objects/mod.rs`, the alphabetical `pub mod` list

Hint: `src/wayland_objects/mod.rs:29`. Find this exact text (it occurs once):
```rust
pub mod hyprland_ctm_control_manager_v1;
```
Replace it with:
```rust
pub mod hyprland_ctm_control_manager_v1;
pub mod hyprland_toplevel_export_frame_v1;
pub mod hyprland_toplevel_export_manager_v1;
```

#### Step 1.17: `src/wayland_objects/mod.rs`, `fake_obj!` block: delete the two export stub lines (keep the `// Round 4, track A (…)` comment and the mapping lines, if any)

Hint: `src/wayland_objects/mod.rs:253`. Find this exact text (it occurs once):
```rust
    { hyprland_toplevel_export_manager_v1, HyprlandToplevelExportManagerV1 },
    { hyprland_toplevel_export_frame_v1, HyprlandToplevelExportFrameV1 },
```
Delete it (replace it with nothing).

#### Step 1.18: `src/globals.rs`, the `use crate::{ … wayland_objects::{ … } }` list

Hint: `src/globals.rs:15`. Find this exact text (it occurs once):
```rust
        ext_workspace_manager_v1::ExtWorkspaceManagerV1Global,
```
Replace it with:
```rust
        ext_workspace_manager_v1::ExtWorkspaceManagerV1Global,
        hyprland_toplevel_export_manager_v1::HyprlandToplevelExportManagerV1Global,
```

#### Step 1.19: `src/globals.rs`, `Globals::initialize`: directly above the track B marker

Hint: `src/globals.rs:226`. Find this exact text (it occurs once):
```rust
            // Round 4, track B: LOCK_NOTIFY_PLAN.md, FOCUS_GRAB_PLAN.md, GLOBAL_SHORTCUTS_PLAN.md
```
Replace it with:
```rust
            HyprlandToplevelExportManagerV1Global::new,
            // Round 4, track B: LOCK_NOTIFY_PLAN.md, FOCUS_GRAB_PLAN.md, GLOBAL_SHORTCUTS_PLAN.md
```

#### Step 1.20: `src/security_context.rs`, test `hidden_globals_from_the_decision_table_are_hidden`

Hint: `src/security_context.rs:190`. Find this exact text (it occurs once):
```rust
            "hyprland_ctm_control_manager_v1",
```
Replace it with:
```rust
            "hyprland_ctm_control_manager_v1",
            "hyprland_toplevel_export_manager_v1",
```

#### Step 1.21: format

Run `cargo fmt`.

### Tests added in Phase 1 (all in `src/capture.rs`, module `capture::tests::hyprland_export`)

Every test fails without this phase (the objects, the global, `publish_hyprland_export` do not exist).
In addition:
1. `an_unknown_handle_gets_a_failed_frame_and_copy_is_used_once`: handle `0xdead_beef` → only `failed`
   (opcode 4), nothing tracked; a `copy` after it sends nothing and does not disconnect; a second
   `copy` disconnects (`already_used`). Fails if the frame were not created, or if the first copy were
   treated as `already_used`.
2. `capture_toplevel_copies_shm_with_flags_damage_and_ready`: v1 manager, real window handle →
   `buffer`(ARGB8888), `buffer`(XRGB8888), `buffer_done`; a 38×40 SHM copy queues a `Hidden` job;
   after the render the frame gets `flags 0`, `damage` (whole image, x = 0), `ready`, in that order,
   the pixels are written and the job and sample are freed.
3. `ignore_damage_sends_no_damage_and_overlay_cursor_paints`: `overlay_cursor 1` queues a `Painted`
   job; `ignore_damage 1` gives `flags`, `ready` and no `damage`; a second `copy` is `already_used`.
4. `a_buffer_of_the_wrong_size_is_invalid_buffer`: 2×2 buffer → disconnect, no job.
5. `a_resize_between_buffer_and_copy_fails_the_frame`: the root grows to 60 px after `buffer_done`
   → `failed`, no disconnect, no job.
6. `the_wlr_handle_request_needs_version_2`: opcode 2 on a v1 manager disconnects.
7. `a_wlr_handle_capture_advertises_and_a_closed_handle_fails`: a live wlr handle advertises; after
   `close_toplevel` the same (closed) handle gives a frame with only `failed`.
8. `a_frame_requested_while_locked_fails`: with a session lock installed → only `failed`, nothing tracked.
9. `two_clients_with_the_same_frame_id_keep_their_own_jobs`: two clients both create frame 96;
   only client 2 copies; the job lands on client 2's slot only. Fails if the slot is matched by
   the bare wayland id.
10. `a_wlr_handle_id_that_is_not_a_live_handle_is_invalid_object`: id 12345 → disconnect, nothing tracked.
11. `destroying_a_frame_with_a_queued_copy_frees_its_job`: destroying the frame while its job is
   Queued removes the slot and the job at once (fails with screencopy's `forget`, which keeps
   Queued jobs: R3_FOLLOWUPS.md item 3); a later render records no sample.

The sandbox assertion runs in `security_context::tests::hidden_globals_from_the_decision_table_are_hidden`.

**Done when:**
- `cargo fmt -- --check` passes; `cargo build` prints no warning;
- `cargo test hyprland_export` reports 11 passed, 0 failed for the main test binary;
- `cargo test security_context` passes;
- `cargo test` shows only the known failures (`R3_EXECUTOR_RULES.md`);
- `rg -n 'HyprlandToplevelExportManagerV1Global::new,' src/globals.rs` prints one line, located after
  the `// Round 4, track A:` marker and before the `// Round 4, track B:` marker;
- `rg -c 'hyprland_toplevel_export' src/wayland_objects/mod.rs` prints `2` (the two `pub mod` lines;
  the two stubs are gone);
- `rg -c 'publish_hyprland_export' src/drm.rs` prints `2`;
- `rg -n '"hyprland_toplevel_export_manager_v1"' src/security_context.rs` prints one line;
- `git status --short | grep -v '^??'` lists only the files of the commit below.

**Commit** (stage exactly `src/capture.rs src/drm.rs src/globals.rs src/security_context.rs src/wayland_objects/mod.rs src/wayland_objects/hyprland_toplevel_export_frame_v1.rs src/wayland_objects/hyprland_toplevel_export_manager_v1.rs` by name; message exactly):
```
Add hyprland-toplevel-export with SHM copies

Advertise hyprland_toplevel_export_manager_v1 at version 2. A handle
names the mapped window whose WindowId::hyprland_handle32 matches, or a
zwlr foreign-toplevel handle at version 2. Frames offer the SHM capture
formats and copy the toplevel through the shared capture queue, with
flags, damage unless ignore_damage, and ready. An unknown, closed or
locked toplevel gets failed. Destroying a frame frees its job at once.
Hidden from sandboxed clients.
```

---

## Phase 2: toplevel closed and session lock

Unmapping the toplevel or locking the session fails the frames of that toplevel (all toplevels
for the lock): frames without a job get `failed` and lose their slot; frames with a queued job get
`failed` through `publish_hyprland_export` (the existing `fail_queued_jobs` /
`stop_protected_toplevel_captures` already mark the job failed). Only `src/capture.rs` changes.
Run `cargo fmt` after the last step.

#### Step 2.1: `src/capture.rs`, end of `stop_protected_toplevel_captures`: fail idle frames, publish, and add the helper `fail_idle_hyprland_exports` after the function

Hint: `src/capture.rs:2251`. Find this exact text (it occurs once):
```rust
    state
        .capture
        .ext_frames
        .retain(|slot| !matches!(slot.target, CaptureTarget::Toplevel(_)));
    dispatch_deliver(dispatcher, clients);
}
```
Replace it with:
```rust
    state
        .capture
        .ext_frames
        .retain(|slot| !matches!(slot.target, CaptureTarget::Toplevel(_)));
    fail_idle_hyprland_exports(state, None, &mut clients);
    dispatch_deliver(dispatcher, clients);
    publish_hyprland_export(state, dispatcher);
}

/// Fail the Hyprland export frames of `key` (of every toplevel when `None`) that have not
/// queued a copy, and forget their slots. A frame with a job keeps its slot: the caller
/// already failed a queued job, `publish_hyprland_export` reports it, and a dma-buf copy
/// still on the GPU is reported when its fence signals.
fn fail_idle_hyprland_exports(
    state: &mut State,
    key: Option<ToplevelKey>,
    clients: &mut BTreeSet<ClientId>,
) {
    let idle: Vec<_> = state
        .capture
        .hyprland_export
        .iter()
        .filter(|slot| slot.job.is_none() && key.is_none_or(|key| slot.key == key))
        .map(|slot| slot.frame)
        .collect();
    for frame in &idle {
        state
            .capture
            .enqueue(frame.client_id(), Pending::FailHyprlandExport(*frame));
        clients.insert(frame.client_id());
    }
    state
        .capture
        .hyprland_export
        .retain(|slot| !idle.contains(&slot.frame));
}
```

#### Step 2.2: `src/capture.rs`, end of `close_toplevel`

Hint: `src/capture.rs:2774`. Find this exact text (it occurs once):
```rust
    clients.extend(clear_parent_references(state, dispatcher, key));
    crate::ipc::mark_dirty(state, dispatcher);
    dispatch_deliver(dispatcher, clients);
}
```
Replace it with:
```rust
    fail_idle_hyprland_exports(state, Some(key), &mut clients);
    clients.extend(clear_parent_references(state, dispatcher, key));
    crate::ipc::mark_dirty(state, dispatcher);
    dispatch_deliver(dispatcher, clients);
    publish_hyprland_export(state, dispatcher);
}
```

#### Step 2.3: `src/capture.rs`, test module `hyprland_export`: add two tests at its end

Hint: `src/capture.rs:8529`. Find this exact text (it occurs once):
```rust
            render_shm(&mut state, key, job);
            assert!(state.capture.samples.is_empty());
        }
    }
}
```
Replace it with:
```rust
            render_shm(&mut state, key, job);
            assert!(state.capture.samples.is_empty());
        }

        #[test]
        fn closing_the_toplevel_fails_idle_and_queued_frames() {
            let (mut client, mut dispatcher, mut state) = client_state();
            let (_surface, key) = mapped_window(&mut client, &mut state, &mut dispatcher);
            export_manager(&mut client, &mut state, 2);
            let handle = handle_of(&state, key);
            capture_by_handle(&mut client, &mut state, &mut dispatcher, FRAME, 0, handle);
            capture_by_handle(&mut client, &mut state, &mut dispatcher, FRAME + 2, 0, handle);
            shm_38x40(&mut client, &mut state, SHM);
            copy(&mut client, &mut state, &mut dispatcher, FRAME + 2, SHM, 0);
            let window = window_for_key(&state, key);
            unmap_window(&mut state, &mut dispatcher, window);
            test_deliver(&mut client, &mut state, &mut dispatcher);
            assert_eq!(test_sent_opcodes(&dispatcher, FRAME), vec![0, 0, 6, 4]);
            assert_eq!(test_sent_opcodes(&dispatcher, FRAME + 2), vec![0, 0, 6, 4]);
            assert!(state.capture.jobs.is_empty());
            assert!(state.capture.samples.is_empty());
            assert!(!test_closed(&dispatcher, &client));
        }

        #[test]
        fn locking_fails_idle_and_queued_frames() {
            let (mut client, mut dispatcher, mut state) = client_state();
            let (_surface, key) = mapped_window(&mut client, &mut state, &mut dispatcher);
            export_manager(&mut client, &mut state, 2);
            let handle = handle_of(&state, key);
            capture_by_handle(&mut client, &mut state, &mut dispatcher, FRAME, 0, handle);
            capture_by_handle(&mut client, &mut state, &mut dispatcher, FRAME + 2, 0, handle);
            shm_38x40(&mut client, &mut state, SHM);
            copy(&mut client, &mut state, &mut dispatcher, FRAME + 2, SHM, 0);
            let lock = client
                .insert_object(
                    &mut state,
                    crate::wayland_objects::ext_session_lock_v1::ExtSessionLockV1::new(
                        crate::protocol_generated::ExtSessionLockV1Id::from(91),
                        client.client_id(),
                    ),
                )
                .0;
            state.session_lock.install(
                client.client_id(),
                lock,
                false,
                crate::session_lock::PreLockFocus::default(),
                [],
            );
            stop_protected_toplevel_captures(&mut state, &mut dispatcher);
            test_deliver(&mut client, &mut state, &mut dispatcher);
            assert_eq!(test_sent_opcodes(&dispatcher, FRAME), vec![0, 0, 6, 4]);
            assert_eq!(test_sent_opcodes(&dispatcher, FRAME + 2), vec![0, 0, 6, 4]);
            assert!(state.capture.jobs.is_empty());
            assert!(state
                .capture
                .hyprland_export
                .iter()
                .all(|slot| slot.job.is_some()));
        }
    }
}
```

#### Step 2.4: format

Run `cargo fmt`.

### Tests added in Phase 2

1. `closing_the_toplevel_fails_idle_and_queued_frames`: one idle frame and one with a queued SHM
   copy; `unmap_window` → both end with `failed` (opcodes `[0, 0, 6, 4]`), no job left, no
   disconnect. Without the phase the idle frame gets nothing and the queued job's failure is
   never published.
2. `locking_fails_idle_and_queued_frames`: same with a lock and `stop_protected_toplevel_captures`;
   the idle slot is gone, the reported one stays until the frame is destroyed.

**Done when:** `cargo fmt -- --check`; `cargo build` without warnings; `cargo test hyprland_export`
reports 13 passed, 0 failed; `cargo test` only known failures;
`rg -c 'fail_idle_hyprland_exports' src/capture.rs` prints `3`;
`git status --short | grep -v '^??'` lists only `src/capture.rs`.

**Commit** (stage `src/capture.rs` only; message exactly):
```
Fail Hyprland toplevel export frames on unmap and lock

Unmapping a toplevel or locking the session sends failed to its
hyprland_toplevel_export_frame_v1 objects: frames without a copy at
once, frames with a queued copy when the failed job is published.
```

---

## Phase 3: DMA-BUF

A frame offers one `linux_dmabuf` (decision 6) and `copy` accepts a client dma-buf, drawn on the
GPU by the existing toplevel dma-buf path (`drm::render_prepared_toplevels`,
`capture::apply_dmabuf_toplevel`, `CaptureFenceWaiter`). A frame destroyed while its copy is
`Rendering` leaves its job in `orphaned_jobs` until the fence signals. Steps 3.1 and 3.2 replace
both new files whole; steps 3.3 onwards are text replacements. Run `cargo fmt` after the last step.

#### Step 3.1: overwrite `src/wayland_objects/hyprland_toplevel_export_manager_v1.rs`

Replace the whole file with exactly this content (only `start_frame` changes: it passes the dma-buf format to `advertise`):

```rust
//! `hyprland_toplevel_export_manager_v1`, advertised at version 2 (ARCHITECTURE.md 5.12).
//! `capture_toplevel` names a window by `WindowId::hyprland_handle32`; version 2 adds
//! `capture_toplevel_with_wlr_toplevel_handle`. An unknown, closed or protected toplevel
//! still gets its frame, which is sent `failed` at once.

use crate::{
    capture::{self, CaptureTarget, ToplevelKey},
    clients::{Client, ClientDispatcher, RawRequest},
    globals::Global,
    object::{Object, Parser, RequestResult},
    protocol_generated::{
        hyprland_toplevel_export_manager_v1, wl_display, Constants,
        HyprlandToplevelExportFrameV1Id, HyprlandToplevelExportManagerV1Id, NewId, WaylandId,
    },
    state::{GrabbedObject, State},
    wayland_objects::{
        hyprland_toplevel_export_frame_v1::HyprlandToplevelExportFrameV1, wl_display::WlDisplay,
    },
};

#[derive(Debug)]
pub struct HyprlandToplevelExportManagerV1Global;

impl HyprlandToplevelExportManagerV1Global {
    pub fn new() -> Box<dyn Global> {
        Box::new(Self)
    }
}

impl Global for HyprlandToplevelExportManagerV1Global {
    fn interface(&self) -> (&'static str, u32) {
        (
            HyprlandToplevelExportManagerV1::INTERFACE_NAME,
            HyprlandToplevelExportManagerV1::INTERFACE_VERSION,
        )
    }

    fn bind(
        &mut self,
        client: &mut Client,
        state: &mut State,
        id: NewId,
        version: u32,
        _dispatcher: &mut ClientDispatcher,
    ) {
        let id = HyprlandToplevelExportManagerV1Id::from(id);
        let _ = client.insert_object(state, HyprlandToplevelExportManagerV1::new(id, version));
    }
}

#[derive(Debug)]
pub struct HyprlandToplevelExportManagerV1 {
    id: HyprlandToplevelExportManagerV1Id,
    version: u32,
}

impl HyprlandToplevelExportManagerV1 {
    pub fn new(id: HyprlandToplevelExportManagerV1Id, version: u32) -> Self {
        Self { id, version }
    }
}

impl Object for HyprlandToplevelExportManagerV1 {
    fn id(&self) -> WaylandId {
        self.id.into()
    }

    fn on(
        self: GrabbedObject<Self>,
        client: &mut Client,
        state: &mut State,
        req: RawRequest,
        dispatcher: &mut ClientDispatcher,
    ) -> RequestResult {
        use hyprland_toplevel_export_manager_v1::Request::*;
        match client.parse::<Self>(req, dispatcher)? {
            // Frames stay valid: they do not refer to the manager.
            Destroy => {
                client.delete_id(&WlDisplay::default(), state, dispatcher, self.id.into());
            }
            CaptureToplevel { frame, overlay_cursor, handle } => {
                let key = capture::toplevel_key_for_hyprland_handle(state, handle);
                start_frame(client, state, dispatcher, frame, overlay_cursor != 0, key);
            }
            CaptureToplevelWithWlrToplevelHandle { frame, overlay_cursor, handle } => {
                if self.version
                    < hyprland_toplevel_export_manager_v1::CAPTURE_TOPLEVEL_WITH_WLR_TOPLEVEL_HANDLE_SINCE
                {
                    client.protocol_violation_disconnect(
                        dispatcher,
                        self.id.into(),
                        wl_display::Error::InvalidMethod as u32,
                        "hyprland_toplevel_export_manager_v1.capture_toplevel_with_wlr_toplevel_handle requires version 2",
                    );
                    return Ok(());
                }
                let Some(handle) = client.resolve(handle, state) else {
                    client.protocol_violation_disconnect(
                        dispatcher,
                        self.id.into(),
                        wl_display::Error::InvalidObject as u32,
                        "toplevel export requires a live zwlr_foreign_toplevel_handle_v1",
                    );
                    return Ok(());
                };
                let key = {
                    let handle = handle.rref(state);
                    (!handle.is_closed()).then(|| handle.key())
                };
                start_frame(client, state, dispatcher, frame, overlay_cursor != 0, key);
            }
        }
        Ok(())
    }
}

/// Create the frame. A live, unprotected toplevel gets its `buffer` events and
/// `buffer_done`; anything else gets `failed`.
fn start_frame(
    client: &mut Client,
    state: &mut State,
    dispatcher: &mut ClientDispatcher,
    frame: HyprlandToplevelExportFrameV1Id,
    overlay_cursor: bool,
    key: Option<ToplevelKey>,
) {
    let key = key.filter(|key| {
        capture::target_is_live(state, CaptureTarget::Toplevel(*key))
            && !state.session_lock.input_gated()
    });
    let (resolved, _) =
        client.insert_object(state, HyprlandToplevelExportFrameV1::new(frame, key, overlay_cursor));
    let Some(key) = key else {
        if let Some(frame) = resolved.try_ref_mut(state) {
            frame.fail(dispatcher);
        }
        return;
    };
    state.capture.track_hyprland_export(resolved, key);
    let size = capture::source_pixel_size(state, CaptureTarget::Toplevel(key));
    let dmabuf_format = crate::capture_dmabuf::toplevel_export_dmabuf_format(state, key);
    let Some(frame) = resolved.try_ref_mut(state) else {
        return;
    };
    match size {
        Some((width, height)) => frame.advertise(width, height, dmabuf_format, dispatcher),
        None => frame.fail(dispatcher),
    }
}
```

#### Step 3.2: overwrite `src/wayland_objects/hyprland_toplevel_export_frame_v1.rs`

Replace the whole file with exactly this content (new field `advertised_dmabuf`, `advertise` takes `dmabuf_format`, `copy` accepts a dma-buf, one more error arm):

```rust
//! One `hyprland_toplevel_export_frame_v1` (ARCHITECTURE.md 5.12). The image is the one
//! ext-image-copy captures for a toplevel (`capture::submit_toplevel_capture`). `copy` is
//! accepted once and queued on the shared capture backend. `ready` or `failed` is sent once.

use crate::{
    capture::{self, CaptureCursor, CaptureQueueError, CaptureSample, CaptureTarget, ToplevelKey},
    clients::{Client, ClientDispatcher, EventWriter, RawRequest},
    object::{Object, Parser, RequestResult},
    protocol_generated::{
        hyprland_toplevel_export_frame_v1, wl_display, HyprlandToplevelExportFrameV1Id, WaylandId,
        WlBufferId,
    },
    state::{GrabbedObject, State},
    wayland_objects::wl_display::WlDisplay,
};

#[derive(Debug)]
pub struct HyprlandToplevelExportFrameV1 {
    id: HyprlandToplevelExportFrameV1Id,
    /// `None` when the handle named no live, unprotected toplevel: the frame failed at once.
    key: Option<ToplevelKey>,
    overlay_cursor: bool,
    /// Size sent in the `buffer` events.
    advertised: Option<(i32, i32)>,
    /// A `linux_dmabuf` event was sent.
    advertised_dmabuf: bool,
    /// `copy` was received.
    used: bool,
    /// `ready` or `failed` was sent.
    finished: bool,
}

impl HyprlandToplevelExportFrameV1 {
    pub(crate) fn new(
        id: HyprlandToplevelExportFrameV1Id,
        key: Option<ToplevelKey>,
        overlay_cursor: bool,
    ) -> Self {
        Self {
            id,
            key,
            overlay_cursor,
            advertised: None,
            advertised_dmabuf: false,
            used: false,
            finished: false,
        }
    }

    pub(crate) fn fail(&mut self, dispatcher: &mut ClientDispatcher) {
        if self.finished {
            return;
        }
        self.finished = true;
        self.send_event(hyprland_toplevel_export_frame_v1::Event::Failed, dispatcher);
    }

    /// One `buffer` per SHM capture format (ARGB8888 first, like wlr-screencopy), then one
    /// `linux_dmabuf` when the toplevel's device is the linux-dmabuf main device
    /// (`capture_dmabuf::toplevel_export_dmabuf_format`), then `buffer_done`. The size is
    /// the toplevel image in buffer pixels.
    pub(crate) fn advertise(
        &mut self,
        width: i32,
        height: i32,
        dmabuf_format: Option<u32>,
        dispatcher: &mut ClientDispatcher,
    ) {
        let (Ok(wire_width), Ok(wire_height)) = (u32::try_from(width), u32::try_from(height))
        else {
            self.fail(dispatcher);
            return;
        };
        let stride = wire_width.saturating_mul(4);
        for format in crate::drm::shm_capture_formats().filter_map(|format| format.wayland_shm_id) {
            self.send_event(
                hyprland_toplevel_export_frame_v1::Event::Buffer {
                    format,
                    width: wire_width,
                    height: wire_height,
                    stride,
                },
                dispatcher,
            );
        }
        if let Some(format) = dmabuf_format {
            self.advertised_dmabuf = true;
            self.send_event(
                hyprland_toplevel_export_frame_v1::Event::LinuxDmabuf {
                    format,
                    width: wire_width,
                    height: wire_height,
                },
                dispatcher,
            );
        }
        self.send_event(hyprland_toplevel_export_frame_v1::Event::BufferDone, dispatcher);
        self.advertised = Some((width, height));
    }

    /// `flags`, then one `damage` per rect when `copy` did not set `ignore_damage`, then `ready`.
    pub(crate) fn ready(&mut self, sample: &CaptureSample, dispatcher: &mut ClientDispatcher) {
        if self.finished {
            return;
        }
        self.finished = true;
        self.send_event(
            hyprland_toplevel_export_frame_v1::Event::Flags { flags: sample.flags },
            dispatcher,
        );
        for rect in &sample.damage {
            if rect.width <= 0 || rect.height <= 0 || rect.x < 0 || rect.y < 0 {
                continue;
            }
            self.send_event(
                hyprland_toplevel_export_frame_v1::Event::Damage {
                    x: rect.x as u32,
                    y: rect.y as u32,
                    width: rect.width as u32,
                    height: rect.height as u32,
                },
                dispatcher,
            );
        }
        self.send_event(
            hyprland_toplevel_export_frame_v1::Event::Ready {
                tv_sec_hi: sample.tv_sec_hi,
                tv_sec_lo: sample.tv_sec_lo,
                tv_nsec: sample.tv_nsec,
            },
            dispatcher,
        );
    }

    fn delete_self(
        &self,
        client: &mut Client,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
    ) {
        if let Some(frame) = client.resolve(self.id, state) {
            state.capture.forget_hyprland_export(frame);
        }
        client.delete_id(&WlDisplay::default(), state, dispatcher, self.id.into());
    }

    fn invalid_buffer(&self, client: &mut Client, dispatcher: &mut ClientDispatcher) {
        client.protocol_violation_disconnect(
            dispatcher,
            self.id.into(),
            hyprland_toplevel_export_frame_v1::Error::InvalidBuffer as u32,
            "hyprland_toplevel_export_frame_v1 copy buffer has the wrong size, format, or stride",
        );
    }

    fn copy(
        &mut self,
        client: &mut Client,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
        buffer: WlBufferId,
        ignore_damage: i32,
    ) {
        if self.used {
            client.protocol_violation_disconnect(
                dispatcher,
                self.id.into(),
                hyprland_toplevel_export_frame_v1::Error::AlreadyUsed as u32,
                "hyprland_toplevel_export_frame_v1.copy was already requested",
            );
            return;
        }
        let Some(buffer) = client.resolve::<WlBufferId>(buffer, state) else {
            client.protocol_violation_disconnect(
                dispatcher,
                self.id.into(),
                wl_display::Error::InvalidObject as u32,
                "hyprland_toplevel_export_frame_v1.copy requires a live wl_buffer",
            );
            return;
        };
        self.used = true;
        if self.finished {
            // `failed` was already sent; the client should destroy the frame.
            return;
        }
        let (Some(key), Some((width, height))) = (self.key, self.advertised) else {
            self.fail(dispatcher);
            return;
        };
        if capture::source_pixel_size(state, CaptureTarget::Toplevel(key)) != Some((width, height))
        {
            // Closed, or resized since `buffer`: not the client's fault. It starts a new frame.
            self.fail(dispatcher);
            return;
        }
        let Some(buffer_ref) = buffer.try_ref(state) else {
            self.invalid_buffer(client, dispatcher);
            return;
        };
        let content = buffer_ref.content().clone();
        if content.dmabuf().is_some() && content.import_rejected() {
            // linux-dmabuf refused this buffer: fail like wlr-screencopy, not a protocol error.
            self.fail(dispatcher);
            return;
        }
        let target = CaptureTarget::Toplevel(key);
        let dmabuf_format = crate::capture_dmabuf::toplevel_export_dmabuf_format(state, key);
        let dmabuf_constraints = content
            .dmabuf()
            .is_some()
            .then(|| crate::capture_dmabuf::dmabuf_constraints(state, target))
            .flatten();
        let content_size_matches = content
            .dmabuf()
            .is_some_and(|dmabuf| dmabuf.width == width && dmabuf.height == height);
        if self.advertised_dmabuf
            && content_size_matches
            && (dmabuf_format.is_none() || dmabuf_constraints.is_none())
        {
            // The toplevel stopped offering dma-buf after `linux_dmabuf` (it moved to an
            // output of another device): not the client's fault.
            self.fail(dispatcher);
            return;
        }
        let buffer_matches = if content.dmabuf().is_some() {
            dmabuf_format.is_some()
                && dmabuf_constraints.is_some_and(|constraints| {
                    crate::capture_dmabuf::validate_capture_dmabuf(
                        &content,
                        width,
                        height,
                        &constraints,
                        false,
                    )
                    .is_ok()
                })
        } else {
            match content.begin_capture_write(width, height) {
                Ok(write) => write.stride_bytes() == (width as usize).saturating_mul(4),
                Err(_) => false,
            }
        };
        if !buffer_matches {
            self.invalid_buffer(client, dispatcher);
            return;
        }
        let cursor =
            if self.overlay_cursor { CaptureCursor::Painted } else { CaptureCursor::Hidden };
        match capture::submit_toplevel_capture(
            state,
            dispatcher,
            key,
            buffer,
            cursor,
            ignore_damage == 0,
        ) {
            Ok(job) => {
                if let Some(frame) = client.resolve(self.id, state) {
                    state.capture.bind_hyprland_export_job(frame, job);
                }
            }
            // Defensive: `copy` checked the constraints above, in this same request.
            Err(CaptureQueueError::Dmabuf(crate::capture_dmabuf::CaptureDmabufError::NoDevice)) => {
                self.fail(dispatcher);
            }
            Err(
                CaptureQueueError::Buffer(_)
                | CaptureQueueError::BufferGone
                | CaptureQueueError::Dmabuf(_),
            ) => self.invalid_buffer(client, dispatcher),
            Err(
                CaptureQueueError::SourceGone
                | CaptureQueueError::EmptyRegion
                | CaptureQueueError::BufferBusy
                | CaptureQueueError::Protected,
            ) => self.fail(dispatcher),
        }
    }
}

impl Object for HyprlandToplevelExportFrameV1 {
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
        use hyprland_toplevel_export_frame_v1::Request::*;
        match client.parse::<Self>(req, dispatcher)? {
            Destroy => self.delete_self(client, state, dispatcher),
            Copy { buffer, ignore_damage } => {
                self.copy(client, state, dispatcher, buffer, ignore_damage);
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
        if let Some(frame) = client.resolve(self.id, state) {
            state.capture.forget_hyprland_export(frame);
        }
    }
}
```

#### Step 3.3: `src/capture_dmabuf.rs`, `screencopy_dmabuf_format`: move its body into `single_dmabuf_format` and add `toplevel_export_dmabuf_format`

Hint: `src/capture_dmabuf.rs:296`. Find this exact text (it occurs once):
```rust
pub(crate) fn screencopy_dmabuf_format(
    state: &State,
    output_id: crate::state::OutputId,
) -> Option<u32> {
    let constraints = dmabuf_constraints(state, CaptureTarget::Output(output_id))?;
```
Replace it with:
```rust
pub(crate) fn screencopy_dmabuf_format(
    state: &State,
    output_id: crate::state::OutputId,
) -> Option<u32> {
    single_dmabuf_format(state, CaptureTarget::Output(output_id))
}

/// The one `linux_dmabuf` format hyprland-toplevel-export offers for a toplevel. Same rule
/// as `screencopy_dmabuf_format`: the protocol names no device either.
pub(crate) fn toplevel_export_dmabuf_format(state: &State, key: ToplevelKey) -> Option<u32> {
    single_dmabuf_format(state, CaptureTarget::Toplevel(key))
}

fn single_dmabuf_format(state: &State, target: CaptureTarget) -> Option<u32> {
    let constraints = dmabuf_constraints(state, target)?;
```

#### Step 3.4: `src/capture.rs`, `struct CaptureRegistry`: add `orphaned_jobs` after `samples`

Hint: `src/capture.rs:324`. Find this exact text (it occurs once):
```rust
    jobs: BTreeMap<CaptureJobId, CaptureJob>,
    samples: BTreeMap<CaptureJobId, CaptureSample>,
```
Replace it with:
```rust
    jobs: BTreeMap<CaptureJobId, CaptureJob>,
    samples: BTreeMap<CaptureJobId, CaptureSample>,
    /// Jobs of destroyed Hyprland export frames whose dma-buf copy was still on the GPU.
    /// `publish_hyprland_export` frees each one once it is no longer `Rendering`.
    orphaned_jobs: BTreeSet<CaptureJobId>,
```

#### Step 3.5: `src/capture.rs`, `forget_hyprland_export`: keep a job that is still on the GPU

Hint: `src/capture.rs:506`. Find this exact text (it occurs once):
```rust
        for job in jobs {
            self.jobs.remove(&job);
            self.samples.remove(&job);
        }
        self.hyprland_export.retain(|slot| slot.frame != frame);
```
Replace it with:
```rust
        for job in jobs {
            match self.jobs.get(&job).map(|job| job.status) {
                // The GPU still writes the client buffer: free the job when its fence signals.
                Some(CaptureJobStatus::Rendering) => {
                    self.orphaned_jobs.insert(job);
                }
                Some(_) => {
                    self.jobs.remove(&job);
                    self.samples.remove(&job);
                }
                None => {}
            }
        }
        self.hyprland_export.retain(|slot| slot.frame != frame);
```

#### Step 3.6: `src/capture.rs`, `CaptureRegistry::drop_client`

Hint: `src/capture.rs:573`. Find this exact text (it occurs once):
```rust
        self.samples.retain(|id, _| self.jobs.contains_key(id));
```
Replace it with:
```rust
        self.samples.retain(|id, _| self.jobs.contains_key(id));
        self.orphaned_jobs
            .retain(|id| self.jobs.contains_key(id));
```

#### Step 3.7: `src/capture.rs`, start of `publish_hyprland_export`: free finished orphaned jobs

Hint: `src/capture.rs:1058`. Find this exact text (it occurs once):
```rust
pub(crate) fn publish_hyprland_export(state: &mut State, dispatcher: &mut Dispatcher) {
```
Replace it with:
```rust
pub(crate) fn publish_hyprland_export(state: &mut State, dispatcher: &mut Dispatcher) {
    let orphans_done: Vec<CaptureJobId> = state
        .capture
        .orphaned_jobs
        .iter()
        .copied()
        .filter(|job| {
            !state
                .capture
                .jobs
                .get(job)
                .is_some_and(|job| job.status == CaptureJobStatus::Rendering)
        })
        .collect();
    for job in orphans_done {
        state.capture.orphaned_jobs.remove(&job);
        state.capture.jobs.remove(&job);
        state.capture.samples.remove(&job);
    }
```

#### Step 3.8: `src/capture.rs`, test module `hyprland_export`: add five tests at its end

Hint: `src/capture.rs:8616`. Find this exact text (it occurs once):
```rust
            assert!(state
                .capture
                .hyprland_export
                .iter()
                .all(|slot| slot.job.is_some()));
        }
    }
}
```
Replace it with:
```rust
            assert!(state
                .capture
                .hyprland_export
                .iter()
                .all(|slot| slot.job.is_some()));
        }

        fn dmabuf_38x40(client: &mut crate::clients::Client, state: &mut State, id: u32) {
            insert_dmabuf_buffer(
                client,
                state,
                id,
                38,
                40,
                crate::drm::XRGB8888,
                crate::drm::Modifier::LINEAR,
            );
        }

        #[test]
        fn linux_dmabuf_is_offered_only_on_the_main_device() {
            let (mut client, mut dispatcher, mut state) = client_state();
            insert_output(&mut client, &mut state);
            let (_surface, key) = mapped_window(&mut client, &mut state, &mut dispatcher);
            export_manager(&mut client, &mut state, 2);
            screencopy_device(&mut state, xrgb_constraints(&[0]));
            let handle = handle_of(&state, key);
            capture_by_handle(&mut client, &mut state, &mut dispatcher, FRAME, 0, handle);
            assert_eq!(test_sent_opcodes(&dispatcher, FRAME), vec![0, 0, 5, 6]);
            assert!(test_sent_arg(&dispatcher, FRAME, 5, crate::drm::XRGB8888.drm as u32));
            state.dmabuf_main_device_override = Some(0);
            capture_by_handle(&mut client, &mut state, &mut dispatcher, FRAME + 2, 0, handle);
            assert_eq!(test_sent_opcodes(&dispatcher, FRAME + 2), vec![0, 0, 6]);
        }

        #[test]
        fn a_dmabuf_copy_is_drawn_and_reported() {
            let (mut client, mut dispatcher, mut state) = client_state();
            insert_output(&mut client, &mut state);
            let (_surface, key) = mapped_window(&mut client, &mut state, &mut dispatcher);
            export_manager(&mut client, &mut state, 2);
            screencopy_device(&mut state, xrgb_constraints(&[0]));
            let handle = handle_of(&state, key);
            capture_by_handle(&mut client, &mut state, &mut dispatcher, FRAME, 0, handle);
            dmabuf_38x40(&mut client, &mut state, 98);
            copy(&mut client, &mut state, &mut dispatcher, FRAME, 98, 0);
            assert!(!test_closed(&dispatcher, &client));
            let job = queued_job(&state);
            assert!(matches!(state.capture.jobs[&job].kind, CaptureBufferKind::Dmabuf { .. }));
            apply_dmabuf_toplevel(
                &mut state.capture,
                key,
                38,
                40,
                &[],
                job,
                Ok(None),
                CaptureTimestamp { sec: 1, nsec: 0 },
            );
            publish_hyprland_export(&mut state, &mut dispatcher);
            test_deliver(&mut client, &mut state, &mut dispatcher);
            assert_eq!(test_sent_opcodes(&dispatcher, FRAME), vec![0, 0, 5, 6, 2, 1, 3]);
            assert!(state.capture.jobs.is_empty());
        }

        #[test]
        fn a_dmabuf_of_the_wrong_size_is_invalid_buffer() {
            let (mut client, mut dispatcher, mut state) = client_state();
            insert_output(&mut client, &mut state);
            let (_surface, key) = mapped_window(&mut client, &mut state, &mut dispatcher);
            export_manager(&mut client, &mut state, 2);
            screencopy_device(&mut state, xrgb_constraints(&[0]));
            let handle = handle_of(&state, key);
            capture_by_handle(&mut client, &mut state, &mut dispatcher, FRAME, 0, handle);
            insert_dmabuf_buffer(
                &mut client,
                &mut state,
                98,
                40,
                40,
                crate::drm::XRGB8888,
                crate::drm::Modifier::LINEAR,
            );
            copy(&mut client, &mut state, &mut dispatcher, FRAME, 98, 0);
            assert!(test_closed(&dispatcher, &client));
        }

        #[test]
        fn a_dmabuf_withdrawn_after_buffer_done_fails_the_frame() {
            let (mut client, mut dispatcher, mut state) = client_state();
            insert_output(&mut client, &mut state);
            let (_surface, key) = mapped_window(&mut client, &mut state, &mut dispatcher);
            export_manager(&mut client, &mut state, 2);
            screencopy_device(&mut state, xrgb_constraints(&[0]));
            let handle = handle_of(&state, key);
            capture_by_handle(&mut client, &mut state, &mut dispatcher, FRAME, 0, handle);
            state.capture_dmabuf_override = None;
            dmabuf_38x40(&mut client, &mut state, 98);
            copy(&mut client, &mut state, &mut dispatcher, FRAME, 98, 0);
            assert!(!test_closed(&dispatcher, &client));
            assert_eq!(test_sent_opcodes(&dispatcher, FRAME), vec![0, 0, 5, 6, 4]);
        }

        #[test]
        fn a_frame_destroyed_while_its_dmabuf_copy_renders_frees_the_job_after_the_fence() {
            let (mut client, mut dispatcher, mut state) = client_state();
            insert_output(&mut client, &mut state);
            let (_surface, key) = mapped_window(&mut client, &mut state, &mut dispatcher);
            export_manager(&mut client, &mut state, 2);
            screencopy_device(&mut state, xrgb_constraints(&[0]));
            let handle = handle_of(&state, key);
            capture_by_handle(&mut client, &mut state, &mut dispatcher, FRAME, 0, handle);
            dmabuf_38x40(&mut client, &mut state, 98);
            copy(&mut client, &mut state, &mut dispatcher, FRAME, 98, 0);
            let job = queued_job(&state);
            let (fence, _writer) = pipe_pair();
            apply_dmabuf_toplevel(
                &mut state.capture,
                key,
                38,
                40,
                &[],
                job,
                Ok(Some(fence)),
                CaptureTimestamp { sec: 1, nsec: 0 },
            );
            assert_eq!(state.capture.jobs[&job].status, CaptureJobStatus::Rendering);
            destroy_frame(&mut client, &mut state, &mut dispatcher, FRAME);
            assert!(state.capture.jobs.contains_key(&job));
            assert!(state.capture.orphaned_jobs.contains(&job));
            finish_dmabuf_capture(&mut state, &mut dispatcher, job, true);
            assert!(state.capture.jobs.is_empty());
            assert!(state.capture.samples.is_empty());
            assert!(state.capture.orphaned_jobs.is_empty());
        }

        #[test]
        fn a_disconnect_drops_the_frames_and_an_orphaned_job_of_the_client() {
            let (mut client, mut dispatcher, mut state) = client_state();
            insert_output(&mut client, &mut state);
            let (_surface, key) = mapped_window(&mut client, &mut state, &mut dispatcher);
            export_manager(&mut client, &mut state, 2);
            screencopy_device(&mut state, xrgb_constraints(&[0]));
            let handle = handle_of(&state, key);
            capture_by_handle(&mut client, &mut state, &mut dispatcher, FRAME, 0, handle);
            dmabuf_38x40(&mut client, &mut state, 98);
            copy(&mut client, &mut state, &mut dispatcher, FRAME, 98, 0);
            let job = queued_job(&state);
            let (fence, _writer) = pipe_pair();
            apply_dmabuf_toplevel(
                &mut state.capture,
                key,
                38,
                40,
                &[],
                job,
                Ok(Some(fence)),
                CaptureTimestamp { sec: 1, nsec: 0 },
            );
            destroy_frame(&mut client, &mut state, &mut dispatcher, FRAME);
            assert!(state.capture.orphaned_jobs.contains(&job));
            capture_by_handle(&mut client, &mut state, &mut dispatcher, FRAME + 2, 0, handle);
            assert_eq!(state.capture.hyprland_export.len(), 1);
            state.capture.drop_client(client.client_id());
            assert!(state.capture.jobs.is_empty());
            assert!(state.capture.samples.is_empty());
            assert!(state.capture.orphaned_jobs.is_empty());
            assert!(state.capture.hyprland_export.is_empty());
        }
    }
}
```

#### Step 3.9: format

Run `cargo fmt`.

### Tests added in Phase 3

1. `linux_dmabuf_is_offered_only_on_the_main_device`: with the test dma-buf device as main device:
   `buffer, buffer, linux_dmabuf(XRGB8888), buffer_done`; with another main device: no `linux_dmabuf`.
2. `a_dmabuf_copy_is_drawn_and_reported`: a 38×40 XRGB8888 dma-buf queues a `Dmabuf` job; after
   `apply_dmabuf_toplevel` the frame gets `flags, damage, ready`. Fails in Phase 2 (`invalid_buffer`).
3. `a_dmabuf_of_the_wrong_size_is_invalid_buffer`: 40×40 → disconnect.
4. `a_dmabuf_withdrawn_after_buffer_done_fails_the_frame`: the device disappears after the offer →
   `failed`, no disconnect.
5. `a_frame_destroyed_while_its_dmabuf_copy_renders_frees_the_job_after_the_fence`: the job is
   `Rendering` (fence = a pipe), the frame is destroyed: the job stays (in `orphaned_jobs`) and is
   freed by `finish_dmabuf_capture`. Without the orphan set the job would be removed while the GPU
   still writes, or kept forever.
6. `a_disconnect_drops_the_frames_and_an_orphaned_job_of_the_client`: an orphaned `Rendering` job
   and a live idle frame; `drop_client` leaves no job, sample, orphan or slot.

**Done when:** `cargo fmt -- --check`; `cargo build` without warnings; `cargo test hyprland_export`
reports 19 passed, 0 failed; `cargo test screencopy` passes (the refactored
`screencopy_dmabuf_format`); `cargo test` only known failures;
`rg -n 'fn toplevel_export_dmabuf_format' src/capture_dmabuf.rs` prints one line;
`rg -c 'orphaned_jobs' src/capture.rs` prints at least `6`;
`git status --short | grep -v '^??'` lists only the four files below.

**Commit** (stage exactly `src/capture.rs src/capture_dmabuf.rs src/wayland_objects/hyprland_toplevel_export_frame_v1.rs src/wayland_objects/hyprland_toplevel_export_manager_v1.rs`; message exactly):
```
Copy Hyprland toplevel exports into dma-bufs

Offer one linux_dmabuf format when the toplevel's device is the
linux-dmabuf main device, chosen like wlr-screencopy's, and accept a
dma-buf copy drawn on the GPU by the existing toplevel path. A frame
destroyed while its copy is on the GPU frees the job when the fence
signals.
```

---

## Phase 4: spec image (window box, no decorations)

Decision 1. A toplevel job records what it draws (`ToplevelImage`). Hyprland export frames
queue `WindowBox` jobs; ext-image-copy keeps `Rendered`. The frame size becomes the window
geometry box; the render drops the visual state (decorations, rounding, opacity, blur). The
cursor overlay is placed in the same box. Steps are text replacements; run `cargo fmt` after the
last one.

#### Step 4.1: `src/capture.rs`: add `enum ToplevelImage` after `enum CaptureCursor`

Hint: `src/capture.rs:57`. Find this exact text (it occurs once):
```rust
pub enum CaptureCursor {
    Hidden,
    Painted,
}
```
Replace it with:
```rust
pub enum CaptureCursor {
    Hidden,
    Painted,
}

/// What a toplevel copy draws.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ToplevelImage {
    /// ext-image-copy: the window as tema draws it, decorations and whole popups included
    /// (`toplevel_rendered_bounds`).
    Rendered,
    /// hyprland-toplevel-export: the client window geometry box (`toplevel_window_box`),
    /// without decorations, rounding, opacity or blur. Subsurfaces and popups are drawn
    /// clipped to the box.
    WindowBox,
}
```

#### Step 4.2: `src/capture.rs`, `struct CaptureJob`: add `toplevel_image`

Hint: `src/capture.rs:147`. Find this exact text (it occurs once):
```rust
    /// The dma-buf could not be used as a render target: ext-image-copy reports
    /// `buffer_constraints`.
    buffer_rejected: bool,
}
```
Replace it with:
```rust
    /// The dma-buf could not be used as a render target: ext-image-copy reports
    /// `buffer_constraints`.
    buffer_rejected: bool,
    /// What a toplevel job draws. `Rendered` for an output job (unused there).
    toplevel_image: ToplevelImage,
}
```

#### Step 4.3: `src/capture.rs`, `submit_capture`: initialise `toplevel_image`

Hint: `src/capture.rs:732`. Find this exact text (it occurs once):
```rust
            fence: None,
            buffer_rejected: false,
        },
```
Replace it with:
```rust
            fence: None,
            buffer_rejected: false,
            toplevel_image: ToplevelImage::Rendered,
        },
```

#### Step 4.4: `src/capture.rs`, `toplevel_cursor_image`: take the image

Hint: `src/capture.rs:1254`. Find this exact text (it occurs once):
```rust
pub(crate) fn toplevel_cursor_image(
    state: &mut State,
    key: ToplevelKey,
) -> Option<CaptureCursorImage> {
    if state.session_lock.input_gated() || !crate::drm::seat0_draws_cursor(state) {
        return None;
    }
    let bounds = toplevel_rendered_bounds(state, key)?;
```
Replace it with:
```rust
pub(crate) fn toplevel_cursor_image(
    state: &mut State,
    key: ToplevelKey,
    image: ToplevelImage,
) -> Option<CaptureCursorImage> {
    if state.session_lock.input_gated() || !crate::drm::seat0_draws_cursor(state) {
        return None;
    }
    let bounds = toplevel_image_bounds(state, key, image)?;
```

#### Step 4.5: `src/capture.rs`, `paint_toplevel_cursor`: take the image

Hint: `src/capture.rs:1284`. Find this exact text (it occurs once):
```rust
pub(crate) fn paint_toplevel_cursor(
    state: &mut State,
    key: ToplevelKey,
    bytes: &mut [u8],
    stride: usize,
) {
    let Some(cursor) = toplevel_cursor_image(state, key) else {
```
Replace it with:
```rust
pub(crate) fn paint_toplevel_cursor(
    state: &mut State,
    key: ToplevelKey,
    image: ToplevelImage,
    bytes: &mut [u8],
    stride: usize,
) {
    let Some(cursor) = toplevel_cursor_image(state, key, image) else {
```

#### Step 4.6: `src/capture.rs`: add `capture_job_toplevel_image` after `queued_toplevel_job`

Hint: `src/capture.rs:2166`. Find this exact text (it occurs once):
```rust
    Some((key, job.width, job.height))
}
```
Replace it with:
```rust
    Some((key, job.width, job.height))
}

/// What a toplevel job draws. `Rendered` for a missing job.
pub(crate) fn capture_job_toplevel_image(state: &State, job_id: CaptureJobId) -> ToplevelImage {
    state
        .capture
        .jobs
        .get(&job_id)
        .map(|job| job.toplevel_image)
        .unwrap_or(ToplevelImage::Rendered)
}
```

#### Step 4.7: `src/capture.rs`, `submit_toplevel_capture`: split into the two public entry points and `submit_toplevel_image_capture`

Hint: `src/capture.rs:2205`. Find this exact text (it occurs once):
```rust
/// Queue a toplevel copy the size of the rendered window, including its tree and decorations.
pub(crate) fn submit_toplevel_capture(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    key: ToplevelKey,
    buffer: Resolved<WlBufferId>,
    cursor: CaptureCursor,
    with_damage: bool,
) -> Result<CaptureJobId, CaptureQueueError> {
    if state.session_lock.input_gated() {
        return Err(CaptureQueueError::Protected);
    }
    let Some(bounds) = toplevel_rendered_bounds(state, key) else {
        return Err(CaptureQueueError::SourceGone);
    };
```
Replace it with:
```rust
/// Queue a toplevel copy the size of the rendered window, including its tree and decorations.
pub(crate) fn submit_toplevel_capture(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    key: ToplevelKey,
    buffer: Resolved<WlBufferId>,
    cursor: CaptureCursor,
    with_damage: bool,
) -> Result<CaptureJobId, CaptureQueueError> {
    submit_toplevel_image_capture(
        state,
        dispatcher,
        key,
        buffer,
        cursor,
        with_damage,
        ToplevelImage::Rendered,
    )
}

/// Queue a copy of the toplevel's window geometry box (hyprland-toplevel-export).
pub(crate) fn submit_toplevel_window_capture(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    key: ToplevelKey,
    buffer: Resolved<WlBufferId>,
    cursor: CaptureCursor,
    with_damage: bool,
) -> Result<CaptureJobId, CaptureQueueError> {
    submit_toplevel_image_capture(
        state,
        dispatcher,
        key,
        buffer,
        cursor,
        with_damage,
        ToplevelImage::WindowBox,
    )
}

fn submit_toplevel_image_capture(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    key: ToplevelKey,
    buffer: Resolved<WlBufferId>,
    cursor: CaptureCursor,
    with_damage: bool,
    image: ToplevelImage,
) -> Result<CaptureJobId, CaptureQueueError> {
    if state.session_lock.input_gated() {
        return Err(CaptureQueueError::Protected);
    }
    let Some(bounds) = toplevel_image_bounds(state, key, image) else {
        return Err(CaptureQueueError::SourceGone);
    };
```

#### Step 4.8: `src/capture.rs`, end of the new `submit_toplevel_image_capture`: record the image

Hint: `src/capture.rs:2276`. Find this exact text (it occurs once):
```rust
        job.pixel_rect = Some(CapturePixelRect { x: 0, y: 0, width, height });
        job.with_damage = with_damage;
```
Replace it with:
```rust
        job.pixel_rect = Some(CapturePixelRect { x: 0, y: 0, width, height });
        job.with_damage = with_damage;
        job.toplevel_image = image;
```

#### Step 4.9: `src/capture.rs`: add `toplevel_window_box`, `toplevel_image_bounds` and `toplevel_export_pixel_size` before `toplevel_rendered_bounds`

Hint: `src/capture.rs:2394`. Find this exact text (it occurs once):
```rust
/// Bounds of the window as this compositor draws it: the surface tree, popups, and decoration box.
pub(crate) fn toplevel_rendered_bounds(
```
Replace it with:
```rust
/// The client window geometry box in global coordinates (`xdg_surface.set_window_geometry`,
/// or the surface tree when unset; the surface for an X window). Decorations are outside it.
pub(crate) fn toplevel_window_box(state: &State, key: ToplevelKey) -> Option<RectI> {
    let root = toplevel_root_surface(state, key)?;
    state
        .committed_root_geometry(root)?
        .logical_window_rect_global()
        .filter(|bounds| bounds.width > 0 && bounds.height > 0)
}

pub(crate) fn toplevel_image_bounds(
    state: &State,
    key: ToplevelKey,
    image: ToplevelImage,
) -> Option<RectI> {
    match image {
        ToplevelImage::Rendered => toplevel_rendered_bounds(state, key),
        ToplevelImage::WindowBox => toplevel_window_box(state, key),
    }
}

/// Buffer size of a hyprland-toplevel-export frame: the window box at the scale of the
/// window's primary output.
pub(crate) fn toplevel_export_pixel_size(state: &State, key: ToplevelKey) -> Option<(i32, i32)> {
    let bounds = toplevel_window_box(state, key)?;
    bounds.capture_pixel_size(toplevel_capture_scale(state, bounds))
}

/// Bounds of the window as this compositor draws it: the surface tree, popups, and decoration box.
pub(crate) fn toplevel_rendered_bounds(
```

#### Step 4.10: `src/capture.rs`, test module `hyprland_export`: add two tests at its end

Hint: `src/capture.rs:8878`. Find this exact text (it occurs once):
```rust
            assert!(state.capture.hyprland_export.is_empty());
        }
    }
}
```
Replace it with:
```rust
            assert!(state.capture.hyprland_export.is_empty());
        }

        /// Gives `mapped_window` the window geometry (0, 0, 30, 40): the subsurface at x 28
        /// (10 wide) then sticks out of the window box by 8 pixels.
        fn set_window_geometry_30x40(
            state: &mut State,
            surface: Resolved<crate::protocol_generated::WlSurfaceId>,
        ) {
            let xdg_surface = surface.rref(state).xdg_surface().expect("xdg surface");
            xdg_surface
                .ref_mut(state)
                .test_set_current_window_geometry(crate::region::RectI::new(0, 0, 30, 40));
            state.mark_root_geometry_dirty(surface);
        }

        #[test]
        fn the_frame_is_the_window_box_and_a_popup_does_not_change_it() {
            use crate::{
                protocol_generated::{XdgPopupId, XdgSurfaceId},
                wayland_objects::{
                    xdg_popup::XdgPopup, xdg_positioner::PositionerState, xdg_surface::XdgSurface,
                },
            };
            let (mut client, mut dispatcher, mut state) = client_state();
            let (surface, key) = mapped_window(&mut client, &mut state, &mut dispatcher);
            assert_eq!(toplevel_export_pixel_size(&state, key), Some((38, 40)));
            set_window_geometry_30x40(&mut state, surface);
            assert_eq!(
                toplevel_window_box(&state, key),
                crate::region::RectI::new(10, 20, 30, 40)
            );
            assert_eq!(toplevel_export_pixel_size(&state, key), Some((30, 40)));
            assert_eq!(source_pixel_size(&state, CaptureTarget::Toplevel(key)), Some((38, 40)));

            // A popup reaching 40 px right of and below the window.
            let parent_xdg = surface.rref(&state).xdg_surface().expect("xdg surface");
            let popup_surface = client
                .insert_object(
                    &mut state,
                    crate::wayland_objects::wl_surface::WlSurface::new(
                        crate::protocol_generated::WlSurfaceId::from(110),
                        client.client_id(),
                        6,
                    ),
                )
                .0;
            popup_surface
                .ref_mut(&mut state)
                .test_map(crate::state::ObjectId::from(3usize), 0, 0, 50, 50);
            let popup_xdg = client
                .insert_object(
                    &mut state,
                    XdgSurface::new(
                        XdgSurfaceId::from(111),
                        Resolved::new(
                            client.client_id(),
                            crate::protocol_generated::XdgWmBaseId::from(1u32),
                            crate::state::ObjectId::from(1usize),
                        ),
                        popup_surface,
                        7,
                    ),
                )
                .0;
            popup_surface
                .ref_mut(&mut state)
                .set_xdg_surface_impl(popup_xdg);
            let popup = client
                .insert_object(
                    &mut state,
                    XdgPopup::new(
                        XdgPopupId::from(112),
                        popup_xdg,
                        Some(parent_xdg),
                        PositionerState::default(),
                        7,
                    ),
                )
                .0;
            popup
                .ref_mut(&mut state)
                .apply_acked_configure(crate::region::RectI { x: 20, y: 30, width: 50, height: 50 });
            popup_xdg.ref_mut(&mut state).test_set_popup_role(popup);
            parent_xdg.ref_mut(&mut state).add_popup_child(popup);
            let rendered = toplevel_rendered_bounds(&state, key).expect("rendered");
            assert!(rendered.width > 38 && rendered.height > 40);
            assert_eq!(toplevel_export_pixel_size(&state, key), Some((30, 40)));
            assert_eq!(peek_toplevel_snapshots(&state, key).len(), 3);

            export_manager(&mut client, &mut state, 2);
            let handle = handle_of(&state, key);
            capture_by_handle(&mut client, &mut state, &mut dispatcher, FRAME, 0, handle);
            assert!(test_sent_arg(&dispatcher, FRAME, 0, 0));
            shm_capture_buffer(
                &mut client,
                &mut state,
                SHM,
                30,
                40,
                120,
                vec![0; 4800],
                crate::drm::ARGB8888,
            );
            copy(&mut client, &mut state, &mut dispatcher, FRAME, SHM, 0);
            assert!(!test_closed(&dispatcher, &client));
            let job = queued_job(&state);
            assert_eq!(capture_job_toplevel_image(&state, job), ToplevelImage::WindowBox);
            assert_eq!(
                (state.capture.jobs[&job].width, state.capture.jobs[&job].height),
                (30, 40)
            );
        }

        #[test]
        fn ext_toplevel_jobs_keep_the_rendered_image() {
            let (mut client, mut dispatcher, mut state) = client_state();
            let (surface, key) = mapped_window(&mut client, &mut state, &mut dispatcher);
            set_window_geometry_30x40(&mut state, surface);
            shm_38x40(&mut client, &mut state, SHM);
            let buffer = client.resolve(WlBufferId::from(SHM), &state).unwrap();
            let job = submit_toplevel_capture(
                &mut state,
                &mut dispatcher,
                key,
                buffer,
                CaptureCursor::Hidden,
                false,
            )
            .unwrap();
            assert_eq!(capture_job_toplevel_image(&state, job), ToplevelImage::Rendered);
        }
    }
}
```

#### Step 4.11: `src/drm.rs`, `sample_pending_toplevel_captures`: bounds and visual state follow the job's image

Hint: `src/drm.rs:6981`. Find this exact text (it occurs once):
```rust
        let bounds = crate::capture::toplevel_rendered_bounds(state, key);
        let scale = bounds
            .map(|bounds| crate::capture::toplevel_capture_scale(state, bounds))
            .unwrap_or(crate::state::FractionalScale::ONE);
        let snapshots = crate::capture::peek_toplevel_snapshots(state, key);
        let visual = crate::capture::toplevel_root_surface(state, key)
            .and_then(|root| state.root_surface_visual_state(root));
```
Replace it with:
```rust
        let image = crate::capture::capture_job_toplevel_image(state, job_id);
        let bounds = crate::capture::toplevel_image_bounds(state, key, image);
        let scale = bounds
            .map(|bounds| crate::capture::toplevel_capture_scale(state, bounds))
            .unwrap_or(crate::state::FractionalScale::ONE);
        let snapshots = crate::capture::peek_toplevel_snapshots(state, key);
        // The window box (hyprland-toplevel-export) has no decoration, shadow, rounding clip,
        // opacity or blur. Its target is the box, so subsurfaces and popups are clipped to it.
        let visual = match image {
            crate::capture::ToplevelImage::Rendered => crate::capture::toplevel_root_surface(
                state, key,
            )
            .and_then(|root| state.root_surface_visual_state(root)),
            crate::capture::ToplevelImage::WindowBox => None,
        };
```

#### Step 4.12: `src/drm.rs`, `sample_pending_toplevel_captures`: the dma-buf cursor follows the image

Hint: `src/drm.rs:7000`. Find this exact text (it occurs once):
```rust
        {
            crate::capture::toplevel_cursor_image(state, key)
        } else {
```
Replace it with:
```rust
        {
            crate::capture::toplevel_cursor_image(state, key, image)
        } else {
```

#### Step 4.13: `src/drm.rs`, `sample_pending_toplevel_captures`: the SHM cursor follows the image

Hint: `src/drm.rs:7038`. Find this exact text (it occurs once):
```rust
        if crate::capture::capture_job_cursor(state, item.copy.job_id)
            == Some(crate::capture::CaptureCursor::Painted)
        {
            crate::capture::paint_toplevel_cursor(
                state,
                item.key,
```
Replace it with:
```rust
        let image = crate::capture::capture_job_toplevel_image(state, item.copy.job_id);
        if crate::capture::capture_job_cursor(state, item.copy.job_id)
            == Some(crate::capture::CaptureCursor::Painted)
        {
            crate::capture::paint_toplevel_cursor(
                state,
                item.key,
                image,
```

#### Step 4.14: `src/wayland_objects/hyprland_toplevel_export_manager_v1.rs`, `start_frame`: advertise the window box

Hint: `src/wayland_objects/hyprland_toplevel_export_manager_v1.rs:140`. Find this exact text (it occurs once):
```rust
    let size = capture::source_pixel_size(state, CaptureTarget::Toplevel(key));
```
Replace it with:
```rust
    let size = capture::toplevel_export_pixel_size(state, key);
```

#### Step 4.15: `src/wayland_objects/hyprland_toplevel_export_frame_v1.rs`: module comment

Hint: `src/wayland_objects/hyprland_toplevel_export_frame_v1.rs:1`. Find this exact text (it occurs once):
```rust
//! One `hyprland_toplevel_export_frame_v1` (ARCHITECTURE.md 5.12). The image is the one
//! ext-image-copy captures for a toplevel (`capture::submit_toplevel_capture`). `copy` is
//! accepted once and queued on the shared capture backend. `ready` or `failed` is sent once.
```
Replace it with:
```rust
//! One `hyprland_toplevel_export_frame_v1` (ARCHITECTURE.md 5.12). The image is the
//! window geometry box without decorations (`capture::submit_toplevel_window_capture`).
//! `copy` is accepted once and queued on the shared capture backend. `ready` or `failed` is
//! sent once.
```

#### Step 4.16: `src/wayland_objects/hyprland_toplevel_export_frame_v1.rs`, `copy`: compare with the window box

Hint: `src/wayland_objects/hyprland_toplevel_export_frame_v1.rs:192`. Find this exact text (it occurs once):
```rust
        if capture::source_pixel_size(state, CaptureTarget::Toplevel(key)) != Some((width, height))
        {
```
Replace it with:
```rust
        if capture::toplevel_export_pixel_size(state, key) != Some((width, height)) {
```

#### Step 4.17: `src/wayland_objects/hyprland_toplevel_export_frame_v1.rs`, `copy`: queue a window-box job

Hint: `src/wayland_objects/hyprland_toplevel_export_frame_v1.rs:250`. Find this exact text (it occurs once):
```rust
        match capture::submit_toplevel_capture(
```
Replace it with:
```rust
        match capture::submit_toplevel_window_capture(
```

#### Step 4.18: `src/xwayland/xwm/capture_tests.rs`, end of the file: add a test

Hint: `src/xwayland/xwm/capture_tests.rs:1549`. Find this exact text (it occurs once):
```rust
fn blank() -> Property {
    Property {
        r#type: Atom(0),
        format: 0,
        data: Vec::new(),
        truncated: false,
    }
}
```
Replace it with:
```rust
fn blank() -> Property {
    Property {
        r#type: Atom(0),
        format: 0,
        data: Vec::new(),
        truncated: false,
    }
}

#[test]
fn the_hyprland_export_size_leaves_out_the_server_side_decoration() {
    let (mut wm, mut state, mut dispatcher, mut surfaces) = super::tests::open_wm();
    add_output(&mut state);
    let managed = manage(
        &mut wm,
        &mut state,
        &mut dispatcher,
        &mut surfaces,
        Window(0x50),
        80,
        1,
        "Term",
        "XTerm",
    );
    let key = test_toplevel_for_window(&state, managed.window)
        .expect("announced")
        .key;
    state.config.decorations.shadow.radius = 12;
    let scene = state.surface_scene_bounds(managed.surface).expect("scene");
    let rendered = toplevel_rendered_bounds(&state, key).expect("rendered");
    assert!(rendered.width > scene.width || rendered.height > scene.height);
    assert_eq!(crate::capture::toplevel_window_box(&state, key), Some(scene));
    assert_eq!(
        crate::capture::toplevel_export_pixel_size(&state, key),
        Some((scene.width, scene.height))
    );
}
```

#### Step 4.19: format

Run `cargo fmt`.

### Tests added in Phase 4

1. `the_frame_is_the_window_box_and_a_popup_does_not_change_it` (capture.rs): without window
   geometry the box is the surface tree (38×40); with geometry (0, 0, 30, 40) the export size is
   30×40 while ext's size stays 38×40; adding an xdg popup reaching past the window grows the
   rendered bounds but not the export size; a frame then advertises and queues a 30×40
   `WindowBox` job. Fails before this phase (the size follows the rendered bounds).
2. `ext_toplevel_jobs_keep_the_rendered_image` (capture.rs): `submit_toplevel_capture` still
   queues a `Rendered` job.
3. `the_hyprland_export_size_leaves_out_the_server_side_decoration`
   (`src/xwayland/xwm/capture_tests.rs`): a managed X window with a 12 px shadow: the rendered
   bounds are larger than the surface, the window box and export size equal the surface.

The render itself (no visual state in the recipe) needs a GPU; see Manual tests.

**Done when:** `cargo fmt -- --check`; `cargo build` without warnings; `cargo test hyprland_export`
reports 22 passed, 0 failed; `cargo test capture` and `cargo test xwm` pass;
`cargo test` only known failures;
`rg -n 'ToplevelImage::WindowBox => None' src/drm.rs` prints one line (check with `grep -c 'ToplevelImage::WindowBox => None' src/drm.rs`, which prints 1);
`rg -n 'submit_toplevel_window_capture' src/wayland_objects/hyprland_toplevel_export_frame_v1.rs` prints two lines (the module comment and the call; count them with `grep -c submit_toplevel_window_capture src/wayland_objects/hyprland_toplevel_export_frame_v1.rs`, which prints 2);
`git status --short | grep -v '^??'` lists only the files below.

**Commit** (stage exactly `src/capture.rs src/drm.rs src/xwayland/xwm/capture_tests.rs src/wayland_objects/hyprland_toplevel_export_frame_v1.rs src/wayland_objects/hyprland_toplevel_export_manager_v1.rs`; message exactly):
```
Export the window box without decorations to Hyprland clients

hyprland-toplevel-export frames now carry the client window geometry
box at the output scale, rendered without border, shadow, rounding,
opacity or blur, with subsurfaces and popups clipped to the box, as
Hyprland's standalone window render does. Toplevel capture jobs record
which image they draw; ext-image-copy keeps the decorated window.
```

---

## Phase 5: documentation

#### Step 5.1: `ARCHITECTURE.md` section 5.12

Anchor: the line `## 6. Linux Graphics Stack: The Lower Half`. Section 5.11 (from
`TOPLEVEL_MAPPING_PLAN.md`) is right above it. Directly above that `## 6.` line, insert exactly the
block below, so there is one blank line between the end of 5.11 and `## 5.12`, and one blank line
between the end of 5.12 and `## 6.`:

```markdown
## 5.12 Toplevel export

`hyprland_toplevel_export_manager_v1` (v2, `src/wayland_objects/hyprland_toplevel_export_manager_v1.rs`, frames in `hyprland_toplevel_export_frame_v1.rs`) lets xdg-desktop-portal-hyprland share one window. It is wlr-screencopy's frame with a toplevel as source, built on the toplevel path of the capture core (5.8). The image is the client's window geometry box (`capture::toplevel_window_box`: `set_window_geometry`, or the surface tree when unset; the surface of an X window) at the scale of the window's primary output, like Hyprland's standalone window render: no border, shadow, rounding clip, window opacity or blur, and subsurfaces and popups clipped to the box. The job carries `ToplevelImage::WindowBox` (`submit_toplevel_window_capture`), and `drm::sample_pending_toplevel_captures` then renders the toplevel recipe without visual state into a box-sized target. ext-image-copy toplevel capture keeps `ToplevelImage::Rendered` (decorations and whole popups).

`capture_toplevel(handle)` looks the handle up among mapped windows (`capture::toplevel_key_for_hyprland_handle`): the window whose `WindowId::hyprland_handle32()` (5.11) equals it. Version 2's `capture_toplevel_with_wlr_toplevel_handle` takes the key of a `zwlr_foreign_toplevel_handle_v1`; on a v1 manager it is `invalid_method`, and an id that is not a live handle is `invalid_object`. An unknown handle, a closed handle, or a request while the session is locked still creates the frame, which gets `failed` at once.

A new frame sends one `buffer` per SHM capture format (ARGB8888, XRGB8888) with stride width × 4, one `linux_dmabuf` when the toplevel's device is the linux-dmabuf main device (`capture_dmabuf::toplevel_export_dmabuf_format`, the screencopy rule, because the protocol names no device), then `buffer_done`. `copy` is accepted once (`already_used` after). A buffer of the wrong size, stride or format is `invalid_buffer`. An image that changed size or closed since `buffer`, a dma-buf linux-dmabuf rejected, or dma-buf withdrawn after `linux_dmabuf` gives `failed`. The copy completes after the next render of an output the toplevel is on; tema never waits for damage. `flags` is always 0. `damage` is sent only when `ignore_damage` is 0: the whole image on the first such copy, then the damage since that client's previous one (`toplevel_damage`, per client, toplevel and cursor mode). `ready` carries the copy time. A client that re-copies right after `ready` makes the output redraw every refresh even when the window is idle; accepted for now (same as ext-image-copy). `overlay_cursor` paints seat0's cursor, like an ext toplevel session with `paint_cursors`. There is no permission prompt (as for screencopy); sandboxed clients do not see the global.

The frames live in `CaptureRegistry::hyprland_export` and are reported by `publish_hyprland_export`, called wherever ext frames are published. Unmapping the window or locking the session fails its frames (`fail_idle_hyprland_exports` for frames without a copy, the failed job for a queued copy; a dma-buf copy already on the GPU still reports `ready`). Windows on other workspaces are captured from their buffers, like ext toplevel capture. Destroying the manager keeps its frames. Destroying a frame frees its job at once, or, for a dma-buf copy still on the GPU, when its fence signals (`orphaned_jobs`), so a destroyed frame leaves nothing behind (unlike screencopy and ext frames, R3_FOLLOWUPS.md item 3).

### Manual check

1. Run `xdg-desktop-portal-hyprland` (it needs this global and hyprland-toplevel-mapping) and share a single window from OBS (PipeWire source "Window") or Firefox/Chromium screen sharing: the picker lists windows, the stream shows the window, it follows resizes (a resize makes one frame fail and the next succeed).
2. With `WAYLAND_DEBUG=1` on the portal: `buffer` ×2, `linux_dmabuf`, `buffer_done`, then `copy`, `flags 0`, `damage`, `ready` per frame; no `failed` storm while the window is idle.
3. Toggle the cursor in the share dialog: the cursor appears only when asked.
4. The shared window has no border, shadow or rounded corners; opening one of its menus does not change the stream size and the menu is cut at the window edge.
5. Close the shared window, lock the screen, switch VT: the stream stops or freezes without a crash; after unlock a new share works.
6. Share an Xwayland window (`xterm`) and a window on another workspace.
```

**Done when:** `rg -n '^## 5.12 Toplevel export$' ARCHITECTURE.md` prints one line whose number is
greater than the line of `rg -n '^## 5.11 ' ARCHITECTURE.md` and smaller than the line of
`rg -n '^## 6\. ' ARCHITECTURE.md`; `git status --short | grep -v '^??'` lists only `ARCHITECTURE.md`;
`cargo build` and `cargo test hyprland_export` still pass (no code change).

**Commit** (stage `ARCHITECTURE.md` only; message exactly):
```
Document hyprland-toplevel-export in ARCHITECTURE.md
```

---

## Manual tests (need a display and a GPU; not runnable by the executor)

Run each on the GLES and on the Vulkan renderer:
- xdg-desktop-portal-hyprland window sharing from OBS (PipeWire "Window" source), Firefox and
  Chromium (WebRTC), Discord: correct colours, no flipped image, correct size on a scaled output
  (1.5) and a rotated output.
- DMA-BUF and SHM paths: the portal uses dma-buf when offered; force SHM by moving the window to an
  output on a second GPU that is not the main device (no `linux_dmabuf`).
- `overlay_cursor` 0 and 1; a second seat's cursor is never painted.
- The shared window has no border, shadow or rounded corners, is opaque even with window opacity
  set, shows no blur behind translucent parts; opening a menu does not change the stream size and
  the part of the menu outside the window is cut off; a GTK window with client-side shadows
  (window geometry smaller than the surface) is shared without its shadow margin.
- Resize the shared window continuously: occasional `failed`, then recovery, no stuck stream.
- Close the window, lock (hyprlock / swaylock), unlock, VT switch, DPMS off/on, unplug the output
  during a share; kill the portal mid-capture (no leaked GPU memory over minutes: watch
  `/sys/kernel/debug/dri/*/gem_names` or `intel_gpu_top`/`radeontop`).
- A sandboxed (flatpak, security-context) client does not see `hyprland_toplevel_export_manager_v1`.
- Long recording (30 min): memory of tema stays flat.

## Risks / things the executor must STOP on

- Step 1.0 fails (no `fn hyprland_handle32`): TOPLEVEL_MAPPING_PLAN.md Phase 1 has not landed. STOP.
- Any quoted anchor is not found exactly once (for example `src/capture.rs` or `src/drm.rs` changed
  since this plan, or a sibling plan touched `publish_ext_frames` call sites): STOP, do not adapt.
- In `src/wayland_objects/mod.rs` and `src/globals.rs` the mapping plan inserted its own lines right
  after `pub mod hyprland_ctm_control_manager_v1;`, after `ext_workspace_manager_v1::…Global,` and above
  the track B marker. This plan's anchors are single lines that survive that; `cargo fmt` sorts the
  `use` list. If `cargo fmt` reorders the `pub mod` lines, that is fine.
- In `src/security_context.rs` the mapping plan inserted `"hyprland_toplevel_mapping_manager_v1",`
  after the ctm line; this plan inserts its line directly after the ctm line too (order is irrelevant).
- `cargo test hyprland_export` counts other than 11 / 13 / 19 / 22: STOP and report the list of test names.
- A test about `test_sent_opcodes` fails because extra events are seen (for example a frame id clash
  with an object a fixture creates): STOP and report the actual opcode list. Ids used: manager 95,
  frames 96 and 98, SHM buffer 97, dma-buf 98 (a buffer and a frame never share an id in one test).
- Phase 4: if `cargo test hyprland_export` shows `the_frame_is_the_window_box_and_a_popup_does_not_change_it`
  failing on the window box (for example the box is 30x40 before `set_window_geometry_30x40`, or the
  snapshot count is not 3), STOP and report the values: the window geometry fallback differs from
  what this plan measured.
- Phase 4 changes `toplevel_cursor_image` and `paint_toplevel_cursor` signatures; if another caller
  exists besides `src/drm.rs` and `paint_toplevel_cursor`, STOP.
- Do not touch screencopy or ext-image-copy forget logic (`forget_screencopy`, `forget_ext_frame`):
  their leak (R3_FOLLOWUPS.md item 3) is out of scope.
- Do not add `#[allow]` anywhere; `src/main.rs` already allows dead code.
- A build failure in `build.rs` about libshaderc or libclang is an environment problem: STOP.
