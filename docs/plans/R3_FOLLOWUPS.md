# Round 3: deferred items and manual tests

## Deferred code fixes (apply after the transient-seat plan, Track A)
1. `ime.rs` per-seat `reposition_popups`: skip damage and `RefreshSurfaceOutputs` when a popup's new placement equals its stored `global` and `cursor_in_popup`. (Text-input review, finding 1.)
2. `zwp_text_input_v3.rs` `set_entered(Some(_))`: call `discard_pending()` so requests sent between `leave` and the next `enter` are dropped. (Text-input review, finding 2.)
3. Known pre-existing leak: a screencopy or ext-image-copy job whose frame is destroyed while Queued or Rendering stays in jobs and samples until the client disconnects.
4. No unit test for "toplevel with no powered output gives SHM only": `capture_dmabuf_override` bypasses `dmabuf_constraints`.
5. Optional capture hardening:
   - the toplevel dma-buf path waits on scene acquires before the client import;
   - the `failed(..)` toplevel results do a needless offscreen render for a dma-buf job whose buffer is gone.
6. Two-seat test gaps (Phase 7–8 review):
   - `ImeCommit` on seat1;
   - keyboard grab and popups per seat;
   - virtual keyboard on seat1;
   - primary selection and ext data-control on seat1.

7. Two-seat test gaps (Phase 9 review):
   - a virtual pointer on seat1 (routing, and `virtual_pointers` going 1→0);
   - a lock/unlock restoring seat1's focus;
   - `create_notification` on a dead seat is never pushed.
   Also clear seat1's stale `pre_lock_keyboard_focus` in `release_lock(unlock=false)`.
8. Known limitations to state in the docs (Phase 14):
   - one shortcuts inhibitor per surface rather than per (surface, seat); this is Decision 4;
   - a workspace switch releases only the triggering seat's pointer capture.

9. Design question, not applied: `xdg_popup.grab` ignores the serial (`request_popup_grab`, src/seat.rs). Existing tests `popup_grab_accepts_untracked_serial` and `popup_grab_accepts_matching_serial` require that. With several seats, any client could grab another seat's keyboard focus. A real check needs to record every serial sent to a client, or to accept "any recent serial of this seat"; menus open on button release, so the implicit-grab check is too strict.
10. Not gated: a later pointer refresh could give pointer focus back to a seat that has no pointer device.

## Manual tests on real hardware (each on GLES and Vulkan)
- GLES smoke test: `cargo test an_unrenderable_import -- --ignored` on a machine with a render node.
- Text input: fcitx5 with GTK4 and Qt6. Check that enable-as-reset (deactivate+activate) does not drop the preedit.
- ext-image-copy-capture with grim ≥1.5, xdg-desktop-portal-wlr and OBS PipeWire, checking:
  - no flipped image, correct colors, cursor placement on scaled and rotated outputs;
  - LINEAR and tiled modifiers;
  - HDR and PQ, 10-bit outputs;
  - mode change and rotation during a capture;
  - multi-GPU;
  - direct scanout;
  - repeated start and stop (GPU memory released, no stuck full redraw);
  - lock, VT switch and unplug during a capture;
  - quitting promptly while a capture is active;
  - fences with and without explicit sync.
- wlr-screencopy:
  - `wf-recorder --dmabuf`, `wf-recorder -g` region, wl-screenrec (VAAPI), OBS wlrobs, and a Firefox/Chromium portal screencast;
  - no `failed` storms, no flipped rows, `overlay_cursor` 0 and 1, the `copy_with_damage` loop;
  - killing the client, mode change, DPMS, unplug and destroying the buffer mid-capture;
  - shutdown or VT switch during a recording;
  - long-recording memory.
- Multi-seat and transient seat: two mice and keyboards assigned to different seats; wayvnc on a transient seat.
- wayvnc / transient seats (final review checklist):
  - one viewer gives `transient-1` with no devices;
  - viewer input and local input are independent;
  - a new local window keeps seat0's focus;
  - a second viewer gets `transient-2`, with per-seat clipboard;
  - a second cursor shows locally;
  - swayidle does not blank while the user works over VNC;
  - disconnecting or killing wayvnc removes the seats (`global_remove`);
  - names are never reused;
  - sandboxed clients see neither the manager nor the transient `wl_seat`s;
  - a launcher takes VNC keystrokes;
  - a `transient-` name is rejected in config and IPC;
  - the 9th viewer is denied gracefully.
- Multi-seat cursors (Phase 12 review), on opengl and vulkan:
  - two seats' cursors move independently with no trails, on one output and on two outputs of different scales; no ghost when crossing outputs;
  - direct scanout and tearing drop only while seat1's cursor is on that output;
  - moving all mice to seat1 hides seat0's cursor including the hardware plane, and it comes back;
  - a client-surface cursor and an animated cursor on seat1, including subsurfaces;
  - removing seat1 while its cursor is visible: no GL errors or validation warnings;
  - a drag icon on seat1, and simultaneous drags on two seats;
  - enter/leave events on seat1's cursor and drag-icon surfaces;
  - captures with and without paint-cursors (seat1's cursor is always present);
  - lock screen: the blank frame has no cursors;
  - Vulkan validation layers on.
