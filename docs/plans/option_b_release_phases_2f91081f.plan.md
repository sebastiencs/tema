---
name: option b release milestones
overview: Deliver a native-Wayland-only daily-driver MVP for the current machine through ten outcome-oriented milestones. The plan defines responsibilities, boundaries, and release gates without prescribing low-level implementation details.
todos:
  - id: baseline-boundaries
    content: "Milestone 0: freeze the baseline, scope, protocol boundaries, and acceptance criteria."
    status: pending
  - id: daily-interaction
    content: "Milestone 1: complete scrolling and essential window/workspace controls."
    status: pending
  - id: graceful-lifecycle
    content: "Milestone 2: add controlled failure handling and orderly shutdown."
    status: pending
  - id: session-resume
    content: "Milestone 3: make logind pause/resume restore input and rendering reliably."
    status: pending
  - id: native-pointer-capture
    content: "Milestone 4: support relative pointer motion, lock, and confinement."
    status: pending
  - id: idle-management
    content: "Milestone 5: support idle notification and visible-client inhibition."
    status: pending
  - id: secure-lock
    content: "Milestone 6: provide fail-closed session locking and exclusive lock input."
    status: pending
  - id: screenshots
    content: "Milestone 7: provide lock-safe native output and region screenshots."
    status: pending
  - id: release-productization
    content: "Milestone 8: add reproducible builds, MIT licensing, session integration, diagnostics, CI, and rollback."
    status: pending
  - id: mvp-release-gate
    content: "Milestone 9: pass target-machine acceptance and soak tests, then release v0.1.0."
    status: pending
isProject: false
---

# Option B: Native Daily-Driver MVP

## Scope
The MVP targets the current single-GPU, fixed-monitor machine and native Wayland applications. It includes everyday input and window control, reliable session lifecycle, native pointer capture, idle management, secure locking, screenshots, reproducible releases, and hardware validation.

Deferred beyond this MVP: XWayland, portals/PipeWire, touch and tablet support, IME, connector hotplug, multi-GPU support, and general output-management protocols.

## Milestone 0 — Baseline and boundaries
- Freeze the current green test/build baseline.
- Record the MVP acceptance criteria and supported hardware scope.
- Prepare the required protocol surface without exposing incomplete functionality.
- Classify crash-prone paths so later milestones distinguish recoverable failures from true internal invariants.

Outcome: a stable starting point, explicit scope, and measurable release bar.

## Milestone 1 — Complete daily interaction
- Add complete mouse-wheel and touchpad scrolling behavior.
- Add the essential window and workspace actions needed to operate the desktop efficiently: close, focus navigation, floating/fullscreen toggles, direct workspace selection, and moving windows between workspaces.
- Provide practical default bindings and preserve configurable behavior.

Outcome: terminal, browser, and ordinary window-management workflows are usable without missing fundamental controls.

## Milestone 2 — Graceful failure and shutdown
- Replace normal-use process-abort paths with controlled error handling.
- Introduce one orderly shutdown path shared by quit actions, process signals, and unrecoverable runtime failures.
- Ensure clients, devices, outputs, the Wayland socket, logs, and session ownership are released consistently.

Outcome: expected errors do not crash the session abruptly, and restarting the compositor does not require manual cleanup.

## Milestone 3 — Session pause and resume
- Complete the compositor’s logind device lifecycle.
- Suspend input and rendering while the session is inactive.
- Restore input devices, display state, scheduling, and a fresh rendered frame when the session becomes active again.
- Treat failure to restore an output as a recoverable output failure when possible, with controlled shutdown if no usable output remains.

Outcome: VT switching and suspend/resume work repeatedly without restarting the compositor.

## Milestone 4 — Native pointer capture
- Support relative pointer motion and pointer lock/confinement for native Wayland applications.
- Keep pointer focus, lock lifetime, confinement regions, and cleanup coherent with the existing seat model.
- Ensure applications cannot leave the compositor with a stuck pointer grab after exit or failure.

Outcome: native games and other captured-pointer applications work reliably.

## Milestone 5 — Idle notification and inhibition
- Add a compositor-owned notion of user activity and idle time.
- Let idle-aware clients receive idle/resume notifications.
- Let visible applications inhibit idle behavior when appropriate, while ensuring stale, hidden, or disconnected clients cannot keep the session active indefinitely.

Outcome: external idle tools and video-style inhibition behave predictably.

## Milestone 6 — Secure session lock
- Add a dedicated lock lifecycle with locking, locked, abandoned, and unlocked behavior.
- While locked, show only a secure blank background and lock surfaces, and route input exclusively to the locker.
- Fail closed if the locker crashes, while allowing a replacement locker to recover the session.
- Integrate locking with idle inhibition, output composition, focus, and later capture behavior.

Outcome: the machine can be left unattended without exposing desktop contents or input to normal clients.

## Milestone 7 — Screenshots
- Add full-output and region capture for standard native screenshot tools.
- Derive captured pixels from the same output composition used for display rather than from animation-specific snapshots.
- Define secure lock behavior so capture never leaks the pre-lock desktop.
- Keep the MVP focused on reliable shared-memory capture; richer zero-copy and streaming paths remain deferred.

Outcome: standard native screenshot workflows work safely.

## Milestone 8 — Product and release engineering
- Rename the product and binary consistently to `my-wayland` while preserving existing config and development socket conventions.
- Pin the build inputs needed for reproducible releases.
- Add MIT licensing, user documentation, a Wayland session entry, installation and diagnostic tooling, persistent logs, and automated format/test/release checks.
- Store versioned builds with separate current and last-known-good selections so a bad release can be rolled back immediately.

Outcome: a fresh checkout produces an identifiable, installable, diagnosable, and reversible release.

## Milestone 9 — Hardware validation and release
- Validate complete daily workflows on the target machine, including cold start, clean shutdown, scrolling, clipboard, window management, pointer capture, idle/inhibit, lock recovery, screenshots, VT switching, suspend/resume, client failure, config reload, restart, and rollback.
- Run active-use and idle/lock soak tests.
- Promote a build to last-known-good only after it passes the acceptance suite; tag the first MVP only after the final soak gate.
- Publish the exact supported hardware scope and deferred functionality.

Outcome: `v0.1.0` is an honest native-Wayland daily-driver release for the tested machine.

## Cross-milestone rules
- Complete and validate one milestone before depending on it in the next.
- Advertise a protocol only when its behavior, failure handling, and cleanup are complete.
- Preserve the existing compositor timing, scene-composition, and state-ownership boundaries.
- Compare each subsystem with the local mature compositor references before finalizing its behavior.
- Keep every milestone independently testable and reviewable so the daily-use binary can remain on the previous known-good milestone.