# Six missing protocols — index and shared Phase 0

## Goal

Implement in tema:

| Protocol | XML (`/usr/share/wayland-protocols/…`) | Interfaces | Plan |
|---|---|---|---|
| pointer-gestures | `unstable/pointer-gestures/pointer-gestures-unstable-v1.xml` | `zwp_pointer_gestures_v1` (v3), `zwp_pointer_gesture_swipe_v1`, `zwp_pointer_gesture_pinch_v1`, `zwp_pointer_gesture_hold_v1` | `POINTER_GESTURES_PLAN.md` |
| keyboard-shortcuts-inhibit | `unstable/keyboard-shortcuts-inhibit/keyboard-shortcuts-inhibit-unstable-v1.xml` | `zwp_keyboard_shortcuts_inhibit_manager_v1`, `zwp_keyboard_shortcuts_inhibitor_v1` | `SHORTCUTS_INHIBIT_PLAN.md` |
| fifo | `staging/fifo/fifo-v1.xml` | `wp_fifo_manager_v1`, `wp_fifo_v1` | `COMMIT_QUEUE_PLAN.md` then `FIFO_COMMIT_TIMING_PLAN.md` |
| commit-timing | `staging/commit-timing/commit-timing-v1.xml` | `wp_commit_timing_manager_v1`, `wp_commit_timer_v1` | `COMMIT_QUEUE_PLAN.md` then `FIFO_COMMIT_TIMING_PLAN.md` |
| security-context | `staging/security-context/security-context-v1.xml` | `wp_security_context_manager_v1`, `wp_security_context_v1` | `SECURITY_CONTEXT_PLAN.md` |
| xdg-dialog | `staging/xdg-dialog/xdg-dialog-v1.xml` | `xdg_wm_dialog_v1`, `xdg_dialog_v1` | `XDG_DIALOG_PLAN.md` |

## Order

1. **Phase 0 below** (once, before any plan).
2. The plans are independent of each other. Suggested order (smallest risk
   first): `XDG_DIALOG_PLAN.md`, `SHORTCUTS_INHIBIT_PLAN.md`,
   `POINTER_GESTURES_PLAN.md`, `SECURITY_CONTEXT_PLAN.md`,
   `COMMIT_QUEUE_PLAN.md` (a refactor with no new protocol: per-surface commit
   queue, replaces the single blocked-buffer slot of explicit sync), then
   `FIFO_COMMIT_TIMING_PLAN.md` (requires the commit queue).
3. Inside a plan, do the phases **in order**, one commit per phase, tree green
   (`cargo build`, `cargo test`) after each. Commit as soon as a phase's "Done
   when" holds, with the exact message in the **Commit** block that follows it
   (`git commit -F <file>`, so the line breaks survive; no attribution lines).
   Stage only the files the phase changed, by name, never `git add -A`: the
   tree has unrelated untracked files. The pre-commit hook runs
   `cargo fmt -- --check`, so run `cargo fmt` first; never `--no-verify`.

## Rules for the implementer (all plans)

- Every design choice is made in the plans. If a plan is wrong against the code
  (a function moved, a type differs, a line number is off by more than a few
  lines and the described code is not nearby), **stop and report** instead of
  improvising.
- Line numbers are hints taken at commit `87edeac`; search for the named symbol.
- Protocol errors use the spec's enum codes through
  `client.protocol_violation_disconnect(dispatcher, object_id, code as u32, msg)`
  (`src/clients.rs`). Never `-1`, never `IMPLEMENTATION`, unless a plan says so.
- Template for a global + object + tests: `src/wayland_objects/zwp_idle_inhibit_manager_v1.rs`
  and `zwp_idle_inhibitor_v1.rs` (`Fixture`, `dispatch`, `closed` helpers).

---

## Phase 0 — Codegen for all six protocols

**Status: DONE** in commit `40249ee` ("Generate the six missing protocols and
stub their objects"). Start at the first plan in "Order". Note for any future
regeneration: the generator's output is not formatted, so run
`rustfmt --edition 2021 src/protocol_generated.rs` afterwards. Otherwise the
diff is about 40k lines and the pre-commit `cargo fmt -- --check` fails.

**Goal:** the generated types exist and everything compiles with stubs. No
behavior change, no global advertised.

1. `src/protocol.rs` `gen()`: uncomment exactly these six lines (keep the list
   order, do not touch any other line):
   - `"/usr/share/wayland-protocols/staging/commit-timing/commit-timing-v1.xml"`
   - `"/usr/share/wayland-protocols/staging/fifo/fifo-v1.xml"`
   - `"/usr/share/wayland-protocols/staging/security-context/security-context-v1.xml"`
   - `"/usr/share/wayland-protocols/staging/xdg-dialog/xdg-dialog-v1.xml"`
   - `"/usr/share/wayland-protocols/unstable/keyboard-shortcuts-inhibit/keyboard-shortcuts-inhibit-unstable-v1.xml"`
   - `"/usr/share/wayland-protocols/unstable/pointer-gestures/pointer-gestures-unstable-v1.xml"`
2. Regenerate `src/protocol_generated.rs` **on the host** (inside a toolbox the
   XMLs live under `/run/host/usr/share/...` and the generator fails):
   `cargo test regenerate_protocol_generated -- --ignored`.
   The host has wayland-protocols 1.50.
3. `src/wayland_objects/mod.rs`, inside the existing `fake_obj! { … }` block,
   append these stubs (after the last existing entry):
   ```rust
   { zwp_pointer_gestures_v1, ZwpPointerGesturesV1 },
   { zwp_pointer_gesture_swipe_v1, ZwpPointerGestureSwipeV1 },
   { zwp_pointer_gesture_pinch_v1, ZwpPointerGesturePinchV1 },
   { zwp_pointer_gesture_hold_v1, ZwpPointerGestureHoldV1 },
   { zwp_keyboard_shortcuts_inhibit_manager_v1, ZwpKeyboardShortcutsInhibitManagerV1 },
   { zwp_keyboard_shortcuts_inhibitor_v1, ZwpKeyboardShortcutsInhibitorV1 },
   { wp_fifo_manager_v1, WpFifoManagerV1 },
   { wp_fifo_v1, WpFifoV1 },
   { wp_commit_timing_manager_v1, WpCommitTimingManagerV1 },
   { wp_commit_timer_v1, WpCommitTimerV1 },
   { wp_security_context_manager_v1, WpSecurityContextManagerV1 },
   { wp_security_context_v1, WpSecurityContextV1 },
   { xdg_wm_dialog_v1, XdgWmDialogV1 },
   { xdg_dialog_v1, XdgDialogV1 },
   ```
   Each plan later deletes its own stub lines when it adds the real module
   (`pub mod <name>;` at the top of `mod.rs`, alphabetical).
4. If the generated file references a type the stubs do not cover (compile error
   `cannot find type … in module wayland_objects::…`), stop and report.

**Done when:** `cargo build` and `cargo test` pass; the diff touches only
`src/protocol.rs`, `src/protocol_generated.rs`, `src/wayland_objects/mod.rs`.
