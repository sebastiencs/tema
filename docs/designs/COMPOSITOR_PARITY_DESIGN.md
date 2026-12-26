# Compositor Feature Parity Design

Bring `tema` (and `tema-shell`) to full desktop-class feature parity with `wlroots`/`sway`, `Hyprland`, `jay`, `smithay`, `weston`, and `mutter` across seven missing capabilities: XWayland keyboard grabs, App-Not-Responding (ANR) handling, DRM leasing, headless/virtual outputs, logical output mirroring, hardware overlay planes + DRM plane color pipelines, and native EIS + `xdg-desktop-portal` integration.

## Goals

- Allow XWayland applications (VMs, remote desktops, games) to request global keyboard grabs safely with compositor escape-hatch protection.
- Detect unresponsive Wayland and XWayland windows and offer a native `tema-shell` Wait / Force Quit modal.
- Support VR headsets and other non-desktop DRM displays via `wp-drm-lease-v1` with clean revocation on hot-unplug, GPU loss, and client disconnect.
- Support headless and virtual outputs (configured in KDL and created/removed at runtime via `tema-ipc`/`temactl`, then managed like normal outputs via `zwlr-output-manager-v1`), including zero-physical-monitor operation and capture compatibility.
- Support logical output mirroring across mixed resolutions, refresh rates, and GPUs.
- Offload eligible opaque/video/YUV surfaces onto KMS hardware `OVERLAY` planes via pure-Rust atomic `TEST_ONLY` allocation, and offload per-plane color transforms onto kernel `COLOR_PIPELINE` (`DrmColorop`) hardware when available.
- Provide a native EIS (`libei`) server in `tema` and a dedicated `tema-portal` `xdg-desktop-portal` backend covering `ScreenCast` (PipeWire + zero-copy DMABUF capture), `Screenshot`, `RemoteDesktop`, `InputCapture`, and `GlobalShortcuts`, backed by a native `tema-shell` source picker modal.

## Non-Goals

- Touch (`wl_touch`) and stylus/tablet (`zwp-tablet-v2`) input — tracked separately.
- Accessibility (`org.freedesktop.a11y.Manager` / AT-SPI) — out of scope for this design.
- Nested Wayland/X11 compositor backends or software/Pixman compositor rendering — out of scope.
- Hardware CRTC cloning (single CRTC driving two identical-mode connectors) — superseded by logical mirroring.
- Linking external C libraries (`libliftoff`) for plane allocation — keep KMS logic in-tree and pure Rust.
- `hyprland-global-shortcuts-v1` Wayland protocol (M10 backs standard `xdg-desktop-portal` `GlobalShortcuts` only).
- Workspace-level `ScreenCast` capture (upstream `ext-image-copy-capture-v1` supports outputs and foreign toplevels; `ScreenCast` targets monitors and windows).
- Runtime C++/Lua compositor plugin APIs or live compositor re-exec.

---

## Architecture & Contracts

The work spans four loosely coupled layers with explicit transport boundaries:

```
┌─────────────────────────────────────────────────────────────────────────┐
│                            tema-shell / temactl                         │
│  • ANR Wait/Force-Quit modal        • Portal picker / screenshot socket │
│  • temactl output create/remove/mirror & ANR commands                   │
└───────────────────┬───────────────────────────────────────▲─────────────┘
                    │ tema-ipc (JSON stream, no FDs)        │ portal-ui sock
                    │                                       │ (req/reply JSON)
┌───────────────────▼───────────────────────┐   ┌───────────┴─────────────┐
│             tema (Compositor)             │   │       tema-portal       │
│  • XWayland grab (xwayland-keyboard-grab) │   │  • ScreenCast (PipeWire)│
│  • ANR ping/pong (xdg + _NET_WM_PING)     │◄──┤  • Screenshot           │
│  • DRM lease (wp-drm-lease-v1)            │   │  • RemoteDesktop (EIS)  │
│  • Virtual outputs + Logical mirroring    │   │  • InputCapture (EIS)   │
│  • KMS overlays + DRM color pipelines     │   │  • GlobalShortcuts      │
│  • Native EIS server & capture barriers   │   └─────────────────────────┘
└───────────────────────────────────────────┘
         ▲
         └── tema-eis.sock (0600, SCM_RIGHTS FD passing for EIS + barriers)
```

### Transport & Trust Boundaries

- **`tema-ipc` (`$TEMA_SOCK`, `0600`):** Remains a newline-delimited JSON request/reply + broadcast-event stream with **no** ancillary FD passing. Used by `temactl`, `tema-shell`, and `tema-portal` (for window/output/session-lock queries, `SessionLock` events, and `GlobalShortcuts` registration/dispatch).
- **EIS Control Socket (`$XDG_RUNTIME_DIR/tema-eis.sock`, `0600`):** Dedicated Unix socket supporting `sendmsg`/`recvmsg` + `SCM_RIGHTS` FD passing so `tema-portal` can request authorized EIS client FDs (`ConnectToEIS`) and manage `InputCapture` barriers without complicating `tema-ipc`.
- **Shell Portal UI Socket (`$XDG_RUNTIME_DIR/tema-shell-portal.sock`, `0600`):** Dedicated request/reply Unix socket hosted by `tema-shell` (following the existing `pinentry-tema` → `tema-shell-pinentry.sock` pattern) so `tema-portal` can invoke interactive modals (ScreenCast/RemoteDesktop/InputCapture consent & source picker, interactive Screenshot region selection) and receive the user's choice or cancellation directly.
- **Privilege model:** All three host sockets (`tema-ipc`, `tema-eis.sock`, `tema-shell-portal.sock`) are same-UID `0600` sockets outside sandboxed container mounts. Sandboxed applications (`wp-security-context-v1` / Flatpak) cannot access host sockets directly and must go through `xdg-desktop-portal` over session D-Bus.

### Subsystem Contracts

1. **XWayland Keyboard Grab**
   - Protocol: `zwp-xwayland-keyboard-grab-v1`, advertised exclusively via `xwayland_only()` (same visibility gate as `xwayland-shell-v1`, hidden from normal and sandboxed Wayland clients).
   - Contract: A grab on the focused XWayland surface routes compositor keybindings (except the existing `toggle-shortcuts-inhibit` escape hatch and VT-switch/emergency binds) to XWayland, reusing `zwp-keyboard-shortcuts-inhibit-v1` inhibition semantics. Automatically deactivates when focus leaves the grabbed surface or the surface/grab is destroyed.

2. **ANR Detection & Modal**
   - Compositor contract: Track per-window ping state for Wayland (`xdg_wm_base.ping` / `pong`) and XWayland (`_NET_WM_PING` client messages). Trigger pings on user interaction (focus, close request, pointer click) and periodic liveness checks while active. If no pong arrives within the configurable timeout (default `5s`), emit an `Anr` event over `tema-ipc` with window identity (`window_id`, `app_id`, `title`, `pid`, `xwayland`). Automatically dismiss the ANR state if a late pong arrives or the window closes.
   - `KillWindow` safety contract:
     - **XWayland windows:** Terminate via X11 `KillClient` (and/or validated `_NET_WM_PID`), **never** sending `SIGKILL` to the shared `Xwayland` server PID.
     - **Wayland windows:** Send `SIGKILL` to the Wayland client PID (which terminates all windows belonging to that process; the modal warns the user accordingly).
   - Shell contract: `tema-ipc` exposes `Anr` events plus `WaitWindow` (snooze/reset timer) and `KillWindow` requests. `tema-shell` implements the Centered Hero Sheet ANR modal in a dedicated UI module (matching Polkit/Pinentry) with minimal shell-entrypoint glue.

3. **DRM Lease**
   - Protocol: `wp-drm-lease-v1` (one `wp_drm_lease_device_v1` global per DRM device, hidden from sandboxed `wp-security-context-v1` clients).
   - Contract: Connectors with `non_desktop == 1` are withheld from desktop output management and advertised as leaseable `wp_drm_lease_connector_v1` objects. On lease request, the compositor allocates a free CRTC + primary plane on the same DRM device, invokes `DRM_IOCTL_MODE_CREATE_LEASE`, stores the `lessee_id`, and hands the leased FD to the client.
   - Revocation & VT-switch contract: Leases are revoked via `DRM_IOCTL_MODE_REVOKE_LEASE` (and `finished` emitted) on client drop, connector hot-unplug, or GPU device loss. Across VT switches, `tema` relies on the kernel's DRM master drop (performed by logind before `PauseDevice`) to deactivate the lease while VT-inactive and restore it on VT return — keeping `wp_drm_lease_v1` alive without racing `EACCES` on master drop.

4. **Headless & Virtual Outputs**
   - Output contract: Decouple logical outputs, render planning, and frame scheduling from physical DRM CRTCs so virtual outputs coexist cleanly with physical DRM outputs. Virtual outputs appear as normal `wl_output` / `xdg_output` / `zwlr-output-manager-v1` outputs with full workspace, tiling, input, and capture (`ext-image-copy-capture-v1`, `wlr-screencopy-v1`) support.
   - Rendering & pacing contract: Backed by offscreen GPU render targets on a chosen/primary DRM render node and paced by a configurable timer-driven synthetic vblank (default 60 Hz). Works both alongside physical monitors and when zero physical monitors are attached.
   - Control contract: Created and removed declaratively in KDL (`virtual-output "<name>" { mode ...; scale ...; position ...; }`) and dynamically via `tema-ipc` / `temactl` (`create-output`, `remove-output`). Once created, virtual outputs are configured (enable/disable, mode, position, scale, transform) via both KDL/`temactl` and `zwlr-output-manager-v1`.

5. **Logical Output Mirroring**
   - Output contract: Any output (physical or virtual) may declare `mirror "<source-output>"` in KDL or via `temactl`.
   - Graph invariants: Self-mirrors (`A -> A`), cycles (`A -> B -> A`), and chained mirrors (`A -> B -> C`) are rejected with a config/IPC error (only direct mirroring of a non-mirror source is valid).
   - Semantics: A mirror output owns no workspaces, hosts no independent windows, and is excluded from workspace assignment and pointer layout transitions. While an output has one or more active mirrors, `<source-output>` inhibits direct scanout and overlay plane offload so a composited source framebuffer is always produced. On every frame rendered by `<source-output>`, the compositor blits/scales that framebuffer (preserving aspect ratio with letterbox/pillarbox if aspect ratios differ) onto the mirror output's swapchain, supporting mixed resolutions, refresh rates, and cross-GPU blits, and presents the cursor on the mirror mapped through the same scale/letterbox transform (via the mirror's cursor plane or software cursor pass). `zwlr-output-manager-v1` may still adjust a mirror's mode/scale/transform/enable state (re-blitting at the new mode). Output capture on a mirror captures the mirror's rendered frame. If `<source-output>` disconnects, the mirror clears to blank and reattaches automatically if the source returns.

6. **Overlay Plane Offloading**
   - Plane contract: After extracting KMS plane-state and atomic submission out of the DRM monolith, build a candidate plane assignment (primary plane + available `OVERLAY` planes + hardware cursor plane) from the frame's scene graph before falling back to full GPU composition.
   - Validation contract: Validate candidate assignments with atomic KMS `TEST_ONLY` commits (respecting format/modifier, scaling limits, alpha/occlusion, rounded-clip/blur exclusions, and `COLOR_ENCODING` / `COLOR_RANGE` properties for YUV video buffers). Any surface that fails `TEST_ONLY` or requires shader effects falls back seamlessly to GPU composition with zero visual artifacts.

7. **DRM Plane Color Pipelines**
   - Kernel contract: Opt into `DRM_CLIENT_CAP_PLANE_COLOR_PIPELINE` when supported by the running kernel/driver, and enumerate each plane's advertised `COLOR_PIPELINE` chains and `DrmColorop` nodes (1D curve/LUT, 3D LUT, CTM, multiplier).
   - Fallback contract: When a surface's `wp-color-management-v1` transform to the output's target color space matches an available hardware pipeline on its assigned plane (direct scanout or overlay), program the plane's `COLOR_PIPELINE` + colorop blobs directly; otherwise fall back to `tema`'s existing GPU shader color pipeline.

8. **EIS Server & Input Capture**
   - EIS contract: `tema` hosts a native EIS (`libei`) server negotiated over `tema-eis.sock`. Emulated pointer, keyboard, and scroll events from authorized EIS clients feed into `tema`'s seat pipeline; an EIS session may either target the default seat or request an EIS-session-scoped transient seat directly inside `tema` (destroyed automatically when the EIS session closes).
   - Barrier contract: `tema` supports pointer barrier edges (`InputCapture` zones) that intercept pointer motion hitting a configured screen edge, lock/hide the local cursor, and forward relative pointer + keyboard input to the active EIS client until released or escaped via compositor keybind.

9. **`tema-portal` (`xdg-desktop-portal` Backend)**
   - Deployment contract: Standalone workspace binary `tema-portal` registering `org.freedesktop.impl.portal.desktop.tema` on the session D-Bus (accompanied by a `.portal` descriptor).
   - Portal interfaces:
     - `ScreenCast`: Captures monitors (`CaptureTarget::Output`) and individual windows (`CaptureTarget::Toplevel`) via `ext-image-copy-capture-v1` (zero-copy DMABUF with SHM fallback) and streams frames into PipeWire.
     - `Screenshot`: Captures outputs/regions/windows via `ext-image-copy-capture-v1` (using `tema-shell-portal.sock` for interactive region selection).
     - `RemoteDesktop`: Combines `ScreenCast` with an authorized `tema` EIS session (over `tema-eis.sock`) and optional EIS-session-scoped transient seat.
     - `InputCapture`: Negotiates barrier zones and EIS FD handoff over `tema-eis.sock`.
     - `GlobalShortcuts`: Registers portal shortcut sessions with `tema` over `tema-ipc` so compositor key handling dispatches matched shortcuts back to `tema-portal`; registrations are scoped to the registering IPC connection and automatically unregistered if `tema-portal` disconnects.
   - Picker contract: `ScreenCast` / `RemoteDesktop` / `InputCapture` consent and source selection invoke a dedicated `tema-shell` UI modal over `tema-shell-portal.sock` (displaying live thumbnails/outputs/windows). `tema-portal` and `tema-shell` observe `tema-ipc` session-lock state to reject/cancel interactive portal modals while locked.

### Session Lock Security Contract (`ext-session-lock-v1`)

While `session_lock` is active (`input_gated() == true`):
- **XWayland keyboard grab (M1):** Suspended/ignored; all physical input goes strictly to the lock surface.
- **ANR modal (M2):** Suppressed/deferred while locked; re-evaluated on unlock if the window is still unresponsive.
- **Logical mirroring (M5):** Mirror outputs display the same lock/blanked frame as their source (never stale pre-lock content).
- **EIS & InputCapture (M8):** All EIS emulated input is blocked/dropped while locked, and active `InputCapture` barriers are immediately released/disabled on lock.
- **Portal picker & ScreenCast (M9):** Interactive portal requests (picker, screenshot) are rejected while locked; active `ScreenCast` streams follow existing protected-capture rules (toplevel captures stopped, output captures blanked).
- **GlobalShortcuts (M10):** Never fire while locked; also respect active `zwp-keyboard-shortcuts-inhibit-v1` / XWayland keyboard grabs.

---

## Decisions & Trade-offs

| ID | Decision | Alternatives Rejected | Why |
|---|---|---|---|
| D1 | **XWayland keyboard grab** gated via `xwayland_only()` and integrated with `toggle-shortcuts-inhibit` | Unrestricted global or separate escape hatch | Matches security model (`xwayland-shell-v1` pattern) and gives users one consistent escape keybind. |
| D2 | **Native `tema-shell` ANR modal** in its own UI module, driven via `tema-ipc` | External helper binary (`zenity`/Qt) | Consistent visual identity with Polkit/Pinentry modals, zero extra runtime dependencies. |
| D3 | **DRM lease** limited to `non_desktop == 1` connectors; VT-switch relies on kernel master drop | Revoking on `PauseDevice` (races logind master drop) or leasing desktop outputs | Prevents `EACCES` on `PauseDevice`, preserves VR sessions across VT switch, and avoids accidental desktop loss. |
| D4 | **Virtual outputs** created/removed via KDL + `tema-ipc`/`temactl`, configured via `zwlr-output-manager-v1` | Runtime-only IPC | Supports persistent headless setups (Sunshine/CI/remote desktop) as well as ad-hoc outputs, while respecting `zwlr-output-manager-v1` protocol limits. |
| D5 | **Logical output mirroring** via framebuffer blit/scale (direct non-chained mirrors only) | Hardware KMS CRTC cloning or arbitrary mirror chains | Works across mixed resolutions, refresh rates, transforms, and GPUs while keeping mirror topology acyclic and simple. |
| D6 | **Pure-Rust atomic `TEST_ONLY` overlay allocator** | Linking `libliftoff` C library | Preserves `tema`'s zero-C-deps in-tree KMS architecture and gives full control over YUV/color-pipeline interactions. |
| D7 | **Hardware `DrmColorop` pipelines** with automatic GPU shader fallback | Shader-only color management | Matches Linux 6.19+ kernel direction (`jay`'s `metal_cm`) for power-efficient HDR/wide-gamut video offload without breaking older kernels. |
| D8 | **Dedicated `tema-eis.sock` (`SCM_RIGHTS`) + `tema-shell-portal.sock`** alongside `tema-ipc` | Extending `tema-ipc` with `SCM_RIGHTS` and client-to-client brokering | Keeps `tema-ipc` simple and matches the existing `pinentry-tema` socket pattern cleanly. |
| D9 | **Native `tema-portal` binary + in-compositor EIS** | Relying on `xdg-desktop-portal-wlr` + external tools | Unified `ScreenCast`/`RemoteDesktop`/`InputCapture`/`GlobalShortcuts`/`Screenshot` support with native `tema-shell` source picker and zero-copy DMABUF PipeWire streaming. |

## Open Questions

None blocking — all key architectural choices were confirmed by the user (`1A`, `2A`, `3A`, `4A`, `5A`, `6A`, `6C`, `7A`). Crate choice for EIS wire protocol in M8 (`reis` vs small in-tree wire codec) and PipeWire bindings in M9b (reusing the `pipewire` crate already in `tema-shell`) will be verified at plan time.

---

## Milestones

Each milestone delivers one cohesive, shippable capability sized for a single 3–6 phase plan (easy to cold-review in 1–2 rounds). Large refactors of existing >2k LOC modules (`src/drm.rs`, `src/state.rs`, `src/drm/render_planner.rs`) are explicitly separated into behavior-preserving `a` sub-milestones before the `b` feature milestones that build on them.

### M1: XWayland Keyboard Grab
- **Delivers:** Full `zwp-xwayland-keyboard-grab-v1` support (`xwayland_only()`) with automatic release on focus loss/destroy, session-lock suspension, and `toggle-shortcuts-inhibit` escape hatch.
- **Depends on:** Nothing.
- **Leaves out:** ANR, KMS, portals.

### M2: ANR Detection & `tema-shell` Modal
- **Delivers:** Wayland (`xdg_wm_base.ping`) and XWayland (`_NET_WM_PING`) responsiveness monitoring with configurable timeout, `tema-ipc` `Anr` events + safe `WaitWindow`/`KillWindow` commands (X11 `KillClient` for XWayland, `SIGKILL` for Wayland), session-lock suppression, and a native `tema-shell` Centered Hero Sheet modal in its own UI module.
- **Depends on:** Nothing (independent of M1).
- **Leaves out:** Automatic process crash reporting / coredump inspection.

### M3: DRM Lease (`wp-drm-lease-v1`)
- **Delivers:** Per-GPU `wp_drm_lease_device_v1` global advertising `non_desktop == 1` connectors, real `DRM_IOCTL_MODE_CREATE_LEASE` handoff + `lessee_id` tracking, and `DRM_IOCTL_MODE_REVOKE_LEASE` revocation on client drop, hot-unplug, or GPU loss (with kernel master-drop deactivation across VT switches).
- **Depends on:** Nothing (independent of M1–M2).
- **Leaves out:** Desktop connector leasing override.

### M4a: Output Backend Abstraction *(Behavior-Preserving Refactor)*
- **Delivers:** Clean separation of logical `Output`, render planning, and frame scheduling from physical DRM CRTCs so non-DRM output backends can plug in cleanly, with all existing physical DRM behavior and tests unchanged.
- **Depends on:** Nothing.
- **Leaves out:** Virtual outputs themselves (M4b).

### M4b: Headless & Virtual Outputs
- **Delivers:** Virtual outputs backed by offscreen GPU targets + timer-driven synthetic vblank, created/removed via KDL and `tema-ipc`/`temactl`, configured via `zwlr-output-manager-v1`, supporting zero-physical-monitor operation and live capture (`ext-image-copy-capture-v1`, `wlr-screencopy-v1`).
- **Depends on:** M4a.
- **Leaves out:** Output mirroring (M5), PipeWire streaming (M9b).

### M5: Logical Output Mirroring / Cloning
- **Delivers:** `mirror "<source-output>"` in KDL and `temactl` (rejecting self/cycle/chained mirrors), blitting/scaling the source output's rendered frame onto the mirror output across mixed resolutions, refresh rates, and GPUs, respecting session lock and handling source disconnect/reconnect cleanly.
- **Depends on:** M4b.
- **Leaves out:** Hardware CRTC cloning.

### M6a: KMS Plane & Atomic Submission Extraction *(Behavior-Preserving Refactor)*
- **Delivers:** Clean extraction of KMS plane-state management and atomic submission from the DRM monolith into focused KMS modules, with all existing direct-scanout and cursor-plane behavior and tests unchanged.
- **Depends on:** Nothing (best sequenced after M4a/M5 to avoid churn in DRM output plumbing).
- **Leaves out:** Multi-plane overlay allocation (M6b).

### M6b: Hardware Overlay Plane Offloading
- **Delivers:** Pure-Rust atomic KMS `TEST_ONLY` plane allocator promoting eligible opaque/video/YUV surfaces to hardware `OVERLAY` planes (with `COLOR_ENCODING` and `COLOR_RANGE` properties) and seamless GPU fallback.
- **Depends on:** M6a.
- **Leaves out:** Kernel `COLOR_PIPELINE` / `DrmColorop` hardware color transforms (M7).

### M7: DRM Plane Color Pipelines
- **Delivers:** `DRM_CLIENT_CAP_PLANE_COLOR_PIPELINE` opt-in, `DrmColorop` enumeration (1D LUT, 3D LUT, CTM, multiplier), and hardware color-transform offloading on direct-scanout and overlay planes with automatic fallback to `tema`'s GPU shader pipeline.
- **Depends on:** M6b.
- **Leaves out:** Monitor ICC calibration UI.

### M8: Native EIS Server & Input Capture Barriers in `tema`
- **Delivers:** Privileged `tema-eis.sock` (`SCM_RIGHTS`) EIS server in `tema` injecting authorized emulated pointer/keyboard/scroll events into `tema`'s seat pipeline (blocked during session lock), plus screen-edge `InputCapture` barrier zones with automatic release on session lock or escape keybind.
- **Depends on:** Nothing (independent of M1–M7).
- **Leaves out:** `tema-portal` D-Bus daemon and PipeWire streaming (M9a–M10).

### M9a: `tema-portal` Core, `Screenshot` & `tema-shell` Source Picker
- **Delivers:** `tema-ipc` `SessionLock` query/event, standalone `tema-portal` workspace binary + D-Bus daemon (`org.freedesktop.impl.portal.desktop.tema`) + `.portal` descriptor, `Screenshot` portal interface, and `tema-shell-portal.sock` + native `tema-shell` source picker / consent modal (in its own UI module, rejected while locked).
- **Depends on:** Nothing (independent of M1–M8).
- **Leaves out:** PipeWire `ScreenCast` streaming (M9b) and input portals (M10).

### M9b: `tema-portal` `ScreenCast` (PipeWire + Zero-Copy DMABUF)
- **Delivers:** `ScreenCast` portal interface capturing monitors and individual windows via `ext-image-copy-capture-v1` (zero-copy DMABUF with SHM fallback) and streaming frames into PipeWire, wired to M9a's `tema-shell` source picker and respecting session-lock capture protection.
- **Depends on:** M9a (optional virtual monitor streams also benefit from M4b).
- **Leaves out:** `RemoteDesktop`, `InputCapture`, and `GlobalShortcuts` (M10).

### M10: `tema-portal` Input Portals — `RemoteDesktop`, `InputCapture` & `GlobalShortcuts`
- **Delivers:** `RemoteDesktop` (combining M9b `ScreenCast` + M8 EIS + transient seat), `InputCapture` (barrier zones + EIS FD handoff via `tema-eis.sock`), and `GlobalShortcuts` (compositor keybind registration/dispatch over `tema-ipc`, respecting session lock and shortcuts inhibition) in `tema-portal` and `tema`.
- **Depends on:** M8 and M9b.
- **Leaves out:** `hyprland-global-shortcuts-v1` and non-compositor portals (`FileChooser`, `Settings`, `Notifications`).
