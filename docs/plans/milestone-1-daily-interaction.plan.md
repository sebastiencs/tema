---
name: milestone 1 daily interaction
overview: Make ordinary native Wayland use possible by delivering pointer scrolling to the focused client and adding close, focus, floating, fullscreen, and direct workspace controls. Existing quit, reload, spawn, and adjacent-workspace bindings stay.
todos:
  - id: pointer-scroll
    content: "Phase 1: deliver wheel and touchpad scroll to the pointer-focused client."
    status: pending
  - id: window-actions
    content: "Phase 2: add protocol close, focus cycling, and floating/fullscreen toggles."
    status: pending
  - id: workspace-actions
    content: "Phase 3: add direct workspace selection and move-window-with-focus."
    status: pending
  - id: bindings-validation
    content: "Phase 4: add the chosen default bindings and validate the full interaction set."
    status: pending
isProject: false
---

# Milestone 1: Complete Daily Interaction

## Decisions
- Keep the existing quit, reload, spawn, and workspace next/previous bindings.
- Add `Super+Q` close, `Super+Tab` / `Super+Shift+Tab` focus, `Super+Space` floating, `Super+F` fullscreen, `Super+1` through `Super+4` workspace selection, and `Super+Shift+1` through `Super+Shift+4` move-to-workspace.
- Close sends `xdg_toplevel.close`. The compositor does not force-destroy the client.
- Moving a window activates the destination workspace and leaves keyboard focus on that window.
- Scroll is delivered to the pointer-focused client. This milestone adds no compositor scroll bindings.
- Relative pointer, pointer constraints, touch, and session recovery stay in later milestones.

## Phase 1 — Pointer scrolling
`src/libinput.rs` currently handles motion and buttons, then drops every other pointer event. Extend that path through `src/seat.rs`, client seat-event delivery, and `src/wayland_objects/wl_pointer.rs`.

- Accept wheel, finger, and continuous scroll events. Preserve the existing frame boundary so each scroll burst ends with `wl_pointer.frame`.
- Send events in the order used by Jay and wlroots: source, high-resolution or discrete detail, axis value, stop when a finger or continuous scroll ends, then frame.
- Gate source, stop, and discrete events to pointer version 5 or newer, and high-resolution value120 events to version 8 or newer. Leave physical-direction events out of this milestone.
- Convert wheel clicks to the conventional Wayland degree values and touchpad or continuous motion to pixel values. Send no client events when the pointer has no focus.
- Compare the event sequence with Sway's `dispatch_cursor_axis` and Jay's pointer scroll assembly.

Exit: a terminal and a browser can scroll with both a mouse wheel and a touchpad, and older pointer clients still receive a valid basic axis event.

## Phase 2 — Window actions
Add actions to `CompositorAction` in `src/config.rs` and route them through the existing binding dispatch. No action runs when no managed window is focused, and none destroys a client directly.

- Close resolves the focused managed root to its `xdg_toplevel` and sends the existing `Close` event. Do not start the retained closing snapshot from the key binding; that snapshot starts when the client actually unmaps or destroys the window.
- Focus next and previous use `build_workspace_focus_order` for the active workspace, wrap at either end, raise the selected root, and move keyboard focus to it.
- Floating and fullscreen toggle the existing `State::set_root_surface_floating` and `State::set_root_surface_fullscreen` behavior.

Exit: the focused window can be asked to close, focus cycles through the visible workspace, and floating and fullscreen states toggle without changing layout ownership.

## Phase 3 — Workspace actions
Each output already starts with four workspaces. Direct selection addresses those positions on the active output group.

- Workspace selection activates the numbered workspace through the same state publication and animation kick already used by adjacent workspace changes. An absent index does nothing.
- Move-to-workspace assigns the focused root with `assign_root_surface_to_workspace`, activates the destination, raises that root, and gives it keyboard focus. Moving a window onto its current workspace does nothing.
- Mark both the old and new workspaces for layout and damage, and publish the workspace-manager state change.

Exit: `Super+1` through `Super+4` select workspaces, and moving a window follows it onto the destination workspace.

## Phase 4 — Defaults and validation
Update `config.toml.example` with the chosen bindings while preserving the current quit, reload, spawn, workspace, and mouse bindings.

- Test scroll event ordering, version gating, and the no-focus case.
- Test close event delivery, empty-focus behavior, focus wrapping, and both toggles.
- Test valid and invalid workspace indexes, move-follows-focus, and a no-op move within the same workspace.
- Test that the new bindings parse and swallow both key press and release, matching current compositor bindings.
- Run formatting, the focused interaction tests, the full offline test suite, and an offline release build.

Exit: the example configuration can drive the complete daily interaction set, and the automated checks pass without warnings.
