---
name: compositor-feature-roadmap
overview: Implement the missing protocol and desktop-integration features identified in the compositor review, ordered by user impact and dependency risk. The plan starts with near-complete features already present in the codebase, then moves into shell, scaling, input, and capture support.
todos:
  - id: phase-1-dmabuf
    content: Expose and validate `zwp_linux_dmabuf_v1` using the existing DRM/EGL import path.
    status: pending
  - id: phase-2-layer-shell
    content: Add `zwlr_layer_shell_v1` and integrate layer-surface roles into surface state, focus, and output placement.
    status: pending
  - id: phase-3-fractional-scale
    content: Implement real `wp_fractional_scale_manager_v1` support tied to output scale and surface assignment.
    status: completed
  - id: phase-4-touch
    content: Implement `wl_touch`, touch capability advertisement, and libinput touch event routing.
    status: pending
  - id: phase-5-screencopy
    content: Add a screencopy protocol and minimal output frame capture flow.
    status: pending
  - id: phase-6-followups
    content: "Implement the next compatibility tier: text-input-v3, primary selection, pointer constraints, relative pointer, xdg-decoration, idle inhibit, session lock, and later Xwayland."
    status: pending
isProject: false
---

# Compositor Feature Roadmap

## Goal

Bring `my_wayland` from a solid core compositor to a more usable modern desktop compositor by implementing the missing feature set we identified:

- `zwp_linux_dmabuf_v1`
- `zwlr_layer_shell_v1`
- `wp_fractional_scale_manager_v1`
- `wl_touch`
- Screencopy protocol
- Then follow-up desktop protocols: `text-input-v3`, primary selection, pointer constraints / relative pointer, `xdg-decoration`, and eventually Xwayland

## Implementation Order

### Phase 1: Enable `zwp_linux_dmabuf_v1`

This is the highest-value first step because most of the plumbing is already present.

Relevant code:

- `[/home/sebastien/travaux/my_wayland/src/globals.rs](/home/sebastien/travaux/my_wayland/src/globals.rs)`
- `[/home/sebastien/travaux/my_wayland/src/wayland_objects/zwp_linux_dmabuf_v1.rs](/home/sebastien/travaux/my_wayland/src/wayland_objects/zwp_linux_dmabuf_v1.rs)`
- `[/home/sebastien/travaux/my_wayland/src/wayland_objects/zwp_linux_buffer_params_v1.rs](/home/sebastien/travaux/my_wayland/src/wayland_objects/zwp_linux_buffer_params_v1.rs)`
- `[/home/sebastien/travaux/my_wayland/src/wl_buffer.rs](/home/sebastien/travaux/my_wayland/src/wayland_objects/wl_buffer.rs)`
- `[/home/sebastien/travaux/my_wayland/src/drm.rs](/home/sebastien/travaux/my_wayland/src/drm.rs)`
- `[/home/sebastien/travaux/my_wayland/src/egl.rs](/home/sebastien/travaux/my_wayland/src/egl.rs)`

Essential current state:

```rust
// src/globals.rs
WpViewporterGlobal::new,
// ZwpLinuxDmabufV1Global::new,
WpCursorShapeManagerV1Global::new,
```

Work:

- Un-comment and advertise `ZwpLinuxDmabufV1Global` from the registry.
- Verify that the bind path in `zwp_linux_dmabuf_v1.rs` advertises formats/modifiers correctly for all active DRM devices.
- Audit `zwp_linux_buffer_params_v1.rs` and `wl_buffer.rs` for protocol correctness, lifecycle, and validation of plane/modifier constraints.
- Keep feedback requests unsupported initially if needed, but ensure versioning and errors are compliant.
- Add focused runtime validation with existing EGL/DRM clients.

Comparison references:

- `[/home/sebastien/github/weston/libweston/linux-dmabuf.c](/home/sebastien/github/weston/libweston/linux-dmabuf.c)`
- `[/home/sebastien/github/smithay/src/wayland/dmabuf/mod.rs](/home/sebastien/github/smithay/src/wayland/dmabuf/mod.rs)`

## Phase 2: Add `zwlr_layer_shell_v1`

This is the feature that unlocks panels, bars, launchers, notifications, background surfaces, and lock-screen style overlays.

Relevant code:

- `[/home/sebastien/travaux/my_wayland/src/protocol.rs](/home/sebastien/travaux/my_wayland/src/protocol.rs)`
- `[/home/sebastien/travaux/my_wayland/src/wayland_objects/xdg_surface.rs](/home/sebastien/travaux/my_wayland/src/wayland_objects/xdg_surface.rs)`
- `[/home/sebastien/travaux/my_wayland/src/wayland_objects/wl_surface.rs](/home/sebastien/travaux/my_wayland/src/wayland_objects/wl_surface.rs)`
- `[/home/sebastien/travaux/my_wayland/src/state.rs](/home/sebastien/travaux/my_wayland/src/state.rs)`
- `[/home/sebastien/travaux/my_wayland/src/seat.rs](/home/sebastien/travaux/my_wayland/src/seat.rs)`
- `[/home/sebastien/travaux/my_wayland/src/udev.rs](/home/sebastien/travaux/my_wayland/src/udev.rs)`

Work:

- Add `wlr-layer-shell-unstable-v1.xml` to protocol generation.
- Introduce `zwlr_layer_shell_v1` and `zwlr_layer_surface_v1` objects under `src/wayland_objects/`.
- Add a layer-surface role to `wl_surface` state, with exclusive role validation alongside existing xdg-shell roles.
- Model layer surfaces in compositor state: output assignment, layer enum, anchor, margins, exclusive zone, desired size, keyboard interactivity.
- Integrate configure/ack_configure/commit handling similarly to xdg-shell.
- Extend focus and stacking rules in `seat.rs` and rendering/output placement in `state.rs` or output management code.

Comparison references:

- `[/home/sebastien/github/smithay/src/wayland/shell/wlr_layer/mod.rs](/home/sebastien/github/smithay/src/wayland/shell/wlr_layer/mod.rs)`
- `[/home/sebastien/github/jay/src/ifs/zwlr_layer_shell_v1.rs](/home/sebastien/github/jay/src/ifs/zwlr_layer_shell_v1.rs)`
- `[/home/sebastien/github/Hyprland/src/protocols/LayerShell.hpp](/home/sebastien/github/Hyprland/src/protocols/LayerShell.hpp)`

## Phase 3: Implement `wp_fractional_scale_manager_v1`

This improves correctness on HiDPI outputs and complements the existing `zxdg_output_v1` support.

Relevant code:

- `[/home/sebastien/travaux/my_wayland/src/protocol.rs](/home/sebastien/travaux/my_wayland/src/protocol.rs)`
- `[/home/sebastien/travaux/my_wayland/src/wayland_objects/mod.rs](/home/sebastien/travaux/my_wayland/src/wayland_objects/mod.rs)`
- `[/home/sebastien/travaux/my_wayland/src/wayland_objects/wl_output.rs](/home/sebastien/travaux/my_wayland/src/wayland_objects/wl_output.rs)`
- `[/home/sebastien/travaux/my_wayland/src/wayland_objects/zxdg_output_v1.rs](/home/sebastien/travaux/my_wayland/src/wayland_objects/zxdg_output_v1.rs)`
- `[/home/sebastien/travaux/my_wayland/src/wayland_objects/wl_surface.rs](/home/sebastien/travaux/my_wayland/src/wayland_objects/wl_surface.rs)`
- `[/home/sebastien/travaux/my_wayland/src/state.rs](/home/sebastien/travaux/my_wayland/src/state.rs)`

Current indicator:

- `wp_fractional_scale_manager_v1` and `wp_fractional_scale_v1` now have real object implementations and are advertised from `globals.rs`.
- `wl_surface` tracks a per-surface fractional-scale object and sends preferred scale updates when output assignment or scale changes.
- Coverage exists for preferred-scale emission and surface movement between outputs.

Work:

- Replace the fake objects with real globals and object implementations.
- Track preferred fractional scale per surface from its target output / logical monitor.
- Send preferred-scale events when output assignment or output scale changes.
- Reconcile surface logical size, buffer scale, and xdg-output geometry so clients render sharply.
- Add targeted tests around output changes and surface migration between outputs.

Comparison references:

- `[/home/sebastien/github/mutter/src/wayland/meta-wayland-fractional-scale.c](/home/sebastien/github/mutter/src/wayland/meta-wayland-fractional-scale.c)`
- `[/home/sebastien/github/wlroots/include/wlr/types/wlr_fractional_scale_v1.h](/home/sebastien/github/wlroots/include/wlr/types/wlr_fractional_scale_v1.h)`

## Phase 4: Implement `wl_touch`

This closes a hard input gap and removes a `todo!()` in a core protocol path.

Relevant code:

- `[/home/sebastien/travaux/my_wayland/src/wayland_objects/wl_seat.rs](/home/sebastien/travaux/my_wayland/src/wayland_objects/wl_seat.rs)`
- `[/home/sebastien/travaux/my_wayland/src/input.rs](/home/sebastien/travaux/my_wayland/src/input.rs)`
- `[/home/sebastien/travaux/my_wayland/src/seat.rs](/home/sebastien/travaux/my_wayland/src/seat.rs)`
- `[/home/sebastien/travaux/my_wayland/src/wayland_objects/wl_surface.rs](/home/sebastien/travaux/my_wayland/src/wayland_objects/wl_surface.rs)`

Essential current state:

```rust
// src/wayland_objects/wl_seat.rs
GetTouch { id } => todo!(),
```

Work:

- Add a real `wl_touch` object and advertise touch capability conditionally from `wl_seat`.
- Extend libinput handling in `input.rs` for touch down/up/motion/frame/cancel.
- Add touch focus and serial handling in `seat.rs`, likely paralleling pointer focus tracking where possible.
- Route touch events to the correct surface coordinates, including transformed output coordinates.
- Add tests for touch capability advertisement and event delivery.

Comparison references:

- Use the seat and input structure of existing projects conceptually; the closest match will be their libinput integration and seat focus logic rather than one small standalone file.

## Phase 5: Add a Screencopy Protocol

This enables screenshots, screen sharing, and portal integrations.

Relevant code:

- `[/home/sebastien/travaux/my_wayland/src/protocol.rs](/home/sebastien/travaux/my_wayland/src/protocol.rs)`
- `[/home/sebastien/travaux/my_wayland/src/drm.rs](/home/sebastien/travaux/my_wayland/src/drm.rs)`
- `[/home/sebastien/travaux/my_wayland/src/udev.rs](/home/sebastien/travaux/my_wayland/src/udev.rs)`
- `[/home/sebastien/travaux/my_wayland/src/state.rs](/home/sebastien/travaux/my_wayland/src/state.rs)`
- output and buffer-handling paths already used for presentation and client buffers

Work:

- Choose protocol: start with `zwlr_screencopy_manager_v1` for ecosystem compatibility.
- Add protocol XML and implement screencopy manager/frame objects.
- Capture output frames from the renderer path, with a minimal first version that handles full-output copies before damage-aware optimization.
- Support shm and, if practical later, dmabuf-backed export.
- Decide cursor inclusion semantics and output selection behavior early.

Comparison references:

- `[/home/sebastien/github/Hyprland/src/protocols/Screencopy.hpp](/home/sebastien/github/Hyprland/src/protocols/Screencopy.hpp)`
- `[/home/sebastien/github/jay/src/ifs/zwlr_screencopy_manager_v1.rs](/home/sebastien/github/jay/src/ifs/zwlr_screencopy_manager_v1.rs)`
- `[/home/sebastien/github/smithay/src/wayland/image_copy_capture/mod.rs](/home/sebastien/github/smithay/src/wayland/image_copy_capture/mod.rs)`

## Phase 6: Follow-up Protocols After The Core Five

Once the five major items above land, implement the next compatibility tier.

Priority order:

- `text-input-unstable-v3`
- primary selection
- pointer constraints
- relative pointer
- `xdg-decoration`
- idle inhibit
- keyboard shortcuts inhibit
- session lock
- Xwayland

Rationale:

- `text-input-v3` and primary selection improve day-to-day desktop usability quickly.
- pointer constraints / relative pointer are important for games, remote desktop, and 3D apps.
- `xdg-decoration` reduces toolkit fallback issues.
- Xwayland is high value but significantly larger and should follow once the native Wayland protocol surface is stronger.

## Architecture Notes

### Suggested dependency flow

```mermaid
flowchart TD
    dmabuf[DmabufGlobal] --> layerShell[LayerShell]
    dmabuf --> screencopy[Screencopy]
    layerShell --> desktopShell[DesktopComponents]
    fractionalScale[FractionalScale] --> desktopPolish[HiDPICorrectness]
    wlTouch[WlTouch] --> inputCompleteness[InputCompleteness]
    screencopy --> portals[ScreenShareAndScreenshots]
    desktopShell --> followUps[TextInputPrimarySelectionDecorations]
    desktopPolish --> followUps
    inputCompleteness --> followUps
```



### Cross-cutting rules

- Reuse the xdg-shell patterns in `[/home/sebastien/travaux/my_wayland/src/wayland_objects/xdg_surface.rs](/home/sebastien/travaux/my_wayland/src/wayland_objects/xdg_surface.rs)` for configure / ack / pending-state machinery where possible instead of inventing a new lifecycle model.
- Centralize new surface-role state in `[/home/sebastien/travaux/my_wayland/src/wayland_objects/wl_surface.rs](/home/sebastien/travaux/my_wayland/src/wayland_objects/wl_surface.rs)` so protocol roles remain mutually exclusive and commit-time behavior stays coherent.
- Keep new globals versioned conservatively at first, then expand once runtime validation is stable.
- For each added protocol, compare behavior with at least one of: Weston, Smithay, Jay, Hyprland, or Mutter before finalizing semantics.

## Verification Strategy

- After each phase, run focused client-side validation rather than waiting until the end.
- Prefer small protocol-specific tests where your tree already has nearby coverage patterns, especially for seat, popup, and data-device style object interactions.
- For graphics-path features like dmabuf and screencopy, validate with real clients and output hardware early because protocol-level correctness alone is not enough.

## Success Criteria

- Modern Wayland clients can bind `linux-dmabuf` and render through the fast path.
- A bar / notification surface can run through layer-shell.
- HiDPI clients receive usable fractional scale hints.
- Touch-capable hardware works without protocol panics.
- Screenshot / screen-share tooling has a supported capture path.
- Follow-up protocols then close the remaining daily-desktop compatibility gaps.

