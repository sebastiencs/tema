# Round 3: seats, input timestamps, text-input, DMA-BUF capture (index and shared Phase 0)

## Goal

| Work | Protocol / area | Plan |
|---|---|---|
| input-timestamps | `zwp_input_timestamps_manager_v1`, `zwp_input_timestamps_v1` (`wayland-protocols/unstable/input-timestamps/input-timestamps-unstable-v1.xml`) | `INPUT_TIMESTAMPS_PLAN.md` |
| text-input-v3 audit | `zwp_text_input_manager_v3`, `zwp_text_input_v3`. Stays at **version 1**: fix the gaps compared to the spec, jay and Hyprland. Version 2 is out of scope. | `TEXT_INPUT_V3_PLAN.md` |
| Multi-seat | `wl_seat` and every per-seat protocol. Multiple seats like jay: `[[seat]]` config plus an IPC command to move devices, per-seat focus over a shared tiling tree, per-seat clipboard, primary selection and drag-and-drop, all seats' cursors drawn (seat0 on the hardware cursor plane) | `MULTI_SEAT_PLAN.md` |
| ext-transient-seat | `ext_transient_seat_manager_v1`, `ext_transient_seat_v1` (`wayland-protocols/staging/ext-transient-seat/ext-transient-seat-v1.xml`). Hidden from sandboxed clients. | `TRANSIENT_SEAT_PLAN.md` |
| DMA-BUF capture (shared core + ext-image-copy-capture) | `ext_image_copy_capture_session_v1` advertises `dmabuf_device` / `dmabuf_format`; GLES **and** Vulkan copy into the client's DMA-BUF | `CAPTURE_DMABUF_PLAN.md` |
| DMA-BUF capture for wlr-screencopy | `zwlr_screencopy_frame_v1.linux_dmabuf` (v3), using the core from the plan above | `SCREENCOPY_DMABUF_PLAN.md` |

XML paths are relative to `/usr/share/` on the host (`/run/host/usr/share/` inside the toolbox).

## Decisions taken with the user (do not revisit)

- Full multi-seat, as in jay. Devices are assigned with `[[seat]]` config rules plus an IPC command; unmatched devices go to `seat0`.
- Per-seat focus over one shared tiling tree. Focus and workspace bindings act on the seat that triggered them. A window is "activated" while any seat focuses it; borders show seat0's focus.
- Clipboard, primary selection and drag-and-drop are per seat. Xwayland follows seat0.
- Every seat with a pointer has a visible cursor, transient seats included. seat0 keeps the hardware cursor plane; other seats' cursors are composited.
- ext-transient-seat is hidden from sandboxed (security-context) clients, as in jay.
- text-input-v3 stays at version 1.
- Decided after the multi-seat final review:
  - A newly mapped window takes the focus only of seats whose current output is the window's output (and whose focus is on that workspace, or which have no focus).
  - Exclusive layer surfaces still grab every seat's keyboard, as in jay.
  - Pointer lock/confine and keyboard-shortcuts inhibitors are per (surface, seat). This replaces multi-seat Decision 4.
  - A new seat's pointer still starts at the centre of seat0's output.
  - Input on a transient seat also resets seat0's idle.
  - Transient wl_seat globals are hidden from sandboxed clients only; Xwayland sees every seat.
- DMA-BUF capture works on both the GLES and the Vulkan renderer. SHM stays the fallback.

## Order and parallelism

There are two independent **tracks**. They touch different subsystems: the seat and input code, and the capture and renderer code. They can run **at the same time in two separate git worktrees**. Inside a track, plans run **one at a time, in the order listed**.

**Phase 0 below runs first, once, before either track starts** (on the base branch). Both worktrees branch from the commit Phase 0 creates.

### Track A: seat and input (worktree `tema-wt-seat`, branch `plan/r3-seat`)

1. `INPUT_TIMESTAMPS_PLAN.md`: small. It adds timestamp fan-out at the points where keyboard, pointer and touch events are sent.
2. `TEXT_INPUT_V3_PLAN.md`: small. Spec-conformance fixes in `zwp_text_input_v3.rs` and its IME glue.
3. `MULTI_SEAT_PLAN.md`: large. It turns the single `SeatState` into a map of seats. It is written assuming plans 1 and 2 have landed, so it moves their code along with the rest.
4. `TRANSIENT_SEAT_PLAN.md`: needs the seat map, the dynamic `wl_seat` globals and the virtual-device-to-seat binding from plan 3.

Why this order: 1 and 2 are small and touch the event-send paths that plan 3 rewrites. Landing them first means plan 3 carries them over, instead of 1 and 2 having to be redone against new code. Plan 4 cannot exist without plan 3.

### Track B: DMA-BUF capture (worktree `tema-wt-capture`, branch `plan/r3-capture`)

5. `CAPTURE_DMABUF_PLAN.md`: shared core (format and modifier negotiation, importing the client's buffer as a render target, the GLES and Vulkan copy paths, release fences) plus ext-image-copy-capture.
6. `SCREENCOPY_DMABUF_PLAN.md`: wires wlr-screencopy onto that core.

### Merging the two tracks

Merge track B into track A (or the reverse) only after both are finished. The expected conflicts are small and mechanical: `src/wayland_objects/mod.rs`, `src/globals.rs`, the security-context allow-list, and `src/capture.rs` cursor lookups. After the multi-seat plan, the cursor captured by ext-image-copy-capture belongs to a specific seat; `MULTI_SEAT_PLAN.md` names the function that replaces the single-seat cursor lookup. When resolving conflicts in `capture.rs`, keep track B's DMA-BUF code and switch its cursor lookup to the multi-seat accessor. Run `cargo build`, `cargo test` and `cargo fmt -- --check` after the merge.

Exact names for the merge:
- `MULTI_SEAT_PLAN.md` replaces `capture::cursor_snapshot(state, scale)` with `capture::cursor_snapshot_for_seat(state, seat, scale)` and gives `cursor_placement` a seat parameter. A dead seat yields no cursor (it never falls back to seat0).
- `CAPTURE_DMABUF_PLAN.md` adds `capture::toplevel_cursor_image` (it calls `cursor_snapshot`) and reuses `drm::capture_cursor_overlay` for output copies. After the merge, `toplevel_cursor_image` must call `cursor_snapshot_for_seat` with the seat of the frame's pointer. For a capture with no pointer, which is the case for every painted output copy and screencopy `overlay_cursor` (multi-seat Decision 5), it uses `SeatId::SEAT0`.
- ARCHITECTURE.md sections: 5.7 input timestamps (Track A), 5.8 DMA-BUF capture (Track B), 5.9 Seats and 5.10 Transient seats (Track A). Each is inserted right before `## 6.`, so after the merge put them back in numeric order.

Commit messages: the multi-seat and transient-seat plans write the message to `/tmp/ms_commit_msg.txt` and run `git commit -F /tmp/ms_commit_msg.txt`. The other plans use any temporary file with `git commit -F`.

## Rules for the implementer (all plans)

- Every design choice is made in the plans. If a plan is wrong against the code (a function moved, a type differs, the described code is not near the hinted line), **stop and report** instead of improvising. Line numbers are hints taken before earlier plans landed; search for the named symbol.
- Inside a plan, do the phases **in order**. Keep the tree green after each one: `cargo build` with no new warnings, then `cargo test`. Commit as soon as a phase's "Done when" holds, with the exact message from the **Commit** block that follows it. Use `git commit -F <file>` so the line breaks survive, and add no attribution lines. Stage only the files the phase changed, by name, never with `git add -A`: the tree has unrelated untracked files. The pre-commit hook runs `cargo fmt -- --check`, so run `cargo fmt` first. Never use `--no-verify`.
- Protocol errors use the spec's enum codes through `client.protocol_violation_disconnect(dispatcher, object_id, code as u32, msg)` (`src/clients.rs`). Never use `-1`, and never `IMPLEMENTATION` unless a plan says so.
- Template for a global, an object and their tests: `src/wayland_objects/zwp_idle_inhibit_manager_v1.rs` and `zwp_idle_inhibitor_v1.rs`.
- Known failing tests in the toolbox that are not caused by you: the 10 `x11::gen::xml::tests` (there is no `/usr/share/xcb`), and sometimes one `xwayland::xwm::selection_tests` test (timing). Any other failure must be fixed or reported. If rustc dies with SIGSEGV (a nightly LLVM bug), rerun.

---

## Phase 0: codegen for input-timestamps and ext-transient-seat

**Goal:** the generated types exist and everything compiles with stubs. No behavior changes and no global is advertised.

1. In `src/protocol.rs`, `gen()`: uncomment exactly these two lines. Keep the list order and do not touch any other line.
   - `"/usr/share/wayland-protocols/staging/ext-transient-seat/ext-transient-seat-v1.xml",`
   - `"/usr/share/wayland-protocols/unstable/input-timestamps/input-timestamps-unstable-v1.xml",`
2. Regenerate `src/protocol_generated.rs`:
   - On the host: `cargo test regenerate_protocol_generated -- --ignored`.
   - Inside a toolbox, `/usr/share/wayland-protocols` does not exist; the XMLs are under `/run/host/usr/share/`. Temporarily rewrite every path string in the `gen()` list from `"/usr/share/` to `"/run/host/usr/share/` and run the command above. Then restore the paths so that `git diff src/protocol.rs` shows only the two uncommented lines. `grep -c /run/host src/protocol_generated.rs` must print 0.
   - Then format the generated file, because the generator does not: `rustfmt --edition 2021 src/protocol_generated.rs`.
3. In `src/wayland_objects/mod.rs`, inside the existing `fake_obj! { … }` block, append these stubs after the last entry (`{ zwp_tablet_seat_v2, ZwpTabletSeatV2 },`):
   ```rust
   { ext_transient_seat_manager_v1, ExtTransientSeatManagerV1 },
   { ext_transient_seat_v1, ExtTransientSeatV1 },
   { zwp_input_timestamps_manager_v1, ZwpInputTimestampsManagerV1 },
   { zwp_input_timestamps_v1, ZwpInputTimestampsV1 },
   ```
   `INPUT_TIMESTAMPS_PLAN.md` and `TRANSIENT_SEAT_PLAN.md` each delete their own two stub lines when they add the real modules.
4. If the generated file references a type the stubs do not cover (compile error `cannot find type … in module wayland_objects::…`), stop and report.

**Done when:** `cargo build` and `cargo test` pass, and the diff touches only `src/protocol.rs`, `src/protocol_generated.rs` and `src/wayland_objects/mod.rs`.

**Commit** (stage only this phase's files by name; use this message exactly):
```
Generate input-timestamps and ext-transient-seat

Uncomment both XMLs in gen(), regenerate protocol_generated.rs and
format it with rustfmt. Add fake_obj! stubs for their four interfaces.
No global is advertised yet, so behavior is unchanged.
```

After this commit, create the two worktrees from it:
```
git worktree add ../tema-wt-seat -b plan/r3-seat
git worktree add ../tema-wt-capture -b plan/r3-capture
```
