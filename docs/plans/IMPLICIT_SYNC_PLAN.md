# Implicit-sync waits in the commit queue

## Goal

A client that attaches a dma-buf without explicit sync (most GL clients) commits
while the GPU may still be writing the buffer. Today tema applies that commit at
once. The renderer then makes its own GPU work wait for the client's fence
(`implicit_read_waits`, `src/render/vulkan/sync.rs:142`), so a late client delays
tema's frame for every output it is on.

jay and Hyprland instead keep such a commit in the surface's queue until the
buffer's write fences signal. While the client is late, its previous buffer
stays on screen and tema's frame is on time. This plan does the same.

Phase 1 first removes the "is this surface grabbed?" guards that the commit
queue and the fifo code added. They hide a broken invariant instead of stating
it, and they can stall a queue or report a wrong protocol error.

## Where to work

- Base: branch `plan/fifo-commit-timing` at `510d650` (it contains the commit
  queue and fifo/commit-timing work).
- Create the worktree and branch:
  ```bash
  cd /home/sebastien/travaux/tema
  git worktree add -b plan/implicit-sync ../tema-wt-implicit-sync plan/fifo-commit-timing
  ```
- Work only in `/home/sebastien/travaux/tema-wt-implicit-sync`.
- Builds and tests in a fresh worktree need the shader compiler path:
  `export SHADERC_LIB_PATH=/usr/lib/x86_64-linux-gnu/libshaderc.so.1`.
- All line numbers below are as of `510d650`. Find each place by the quoted code,
  not only by the number, because earlier phases shift lines.

## Order rule (every phase)

1. Make exactly the changes of the phase. Do not change anything else.
2. Run `cargo fmt`.
3. Run `cargo build --all-targets` and `cargo test`. Known failures that are not
   yours: the 10 `x11::gen::xml::tests` (they need `/usr/share/xcb`). These can
   fail under parallel load and pass alone:
   `xwayland::xwm::selection_tests::*`, `xwayland::tests::*`, `process::*`.
   Rerun such a failure alone with `cargo test <name> -- --test-threads=1`.
   Any other failure is yours to fix before committing. If rustc crashes with
   SIGSEGV, rerun the same command.
4. Stage only the files the phase lists, by path. Never `git add -A` or
   `git add .`.
5. Commit with `git commit -F <file>` using the phase's **Commit** message
   exactly. Never use `--no-verify`. No other lines in the message.

## Background you need

- `state.objects` is an `IndexMap` of protocol objects. `grab` takes an object
  out of its slot so it can be changed together with `&mut State`. While it is
  out, the slot is `Grabbed`. `try_get` and `try_get_mut` on a grabbed slot
  **panic** with `"invalid state"` (`src/indexmap.rs:347-364`). So
  `Resolved::try_ref`, `try_ref_mut`, `rref` and `ref_mut` all panic on a
  grabbed object. `is_grabbed` (`src/indexmap.rs:367`) tells whether a slot is
  grabbed. `exists` does not panic.
- A request handler runs with its own object grabbed and nothing else. Client
  actions (`ClientAction::*` in `src/clients.rs`) and model actions
  (`CommitGateAction`, `AcquireReadyWaiterAction`) run at the top of the event
  loop, with nothing grabbed.
- The commit queue: `src/wayland_objects/wl_surface/commit_queue.rs`. The update
  type: `src/wayland_objects/wl_surface/content_update.rs`. The capture:
  `WlSurface::capture_commit` in `src/wayland_objects/wl_surface.rs:3160`.
- `AcquireSync` (`src/sync.rs:62`) is `None`, `SyncFile(Rc<OwnedFd>)` or
  `TimelinePoint`. `is_ready_now` polls a sync file with a zero timeout.
- `AcquireReadyWaiter` (`src/sync.rs`) is a model that today only reads an
  eventfd armed by `syncobj_eventfd`. When it completes it sends
  `ClientAction::AcquireWaitDone`, which flushes the client's queues.
- io_uring poll: `IoUringAction::Poll { id, fd, dispatch_to }` arms a
  **multishot** `POLLIN` poll (`src/io_uring/ring.rs:432-437`). It stays armed
  after it fires until `IoUringAction::PollRemove { target: id }` is dispatched.
  The completion type is `crate::io_uring::ring::PollCompleted`. Examples:
  `src/libinput.rs:106` (arm) and `src/libinput.rs:419` (remove).

---

## Phase 1: Read surfaces only where nothing holds them

### Why

These guards were added because `try_ref` panics on a grabbed object:

| Place | Guard | What it does when hit |
|---|---|---|
| `commit_queue.rs:142` (`readiness`, child loop) | `is_grabbed(child)` → `Readiness::WaitSequence` | The update stays queued and **no wake-up is registered**. It moves only if something else flushes the client later. |
| `commit_queue.rs:272` (`try_apply_head`) | `is_grabbed(surface)` → `return false` | Same: the head stays, with no wake-up. |
| `commit_gate.rs:290` (`note_latched`) | grabbed surface skipped | The barrier misses the latch and waits for its 25–100 ms fallback. |
| `wp_fifo_v1.rs:28`, `wp_commit_timer_v1.rs:29` (`live_surface`) | grabbed surface treated as destroyed | The client is **disconnected** with `surface_destroyed` although its surface exists. |
| `wl_surface.rs:892`, `:899` (`detach_timing_objects`) | grabbed fifo/timer skipped | The object keeps a reference to a deleted surface. |

None of them can fire today: queue flushes and latch handling run with no
surface grabbed, and the fifo and timer handlers hold only their own object.
But a guard that cannot fire documents nothing, and if a later change breaks the
invariant, it turns a loud panic into a silent stall or a wrong disconnect.

This phase removes them and makes the invariant explicit. `note_latched` also
stops reading objects at all: it runs inside the DRM submit path, so it now
records only what the gate knows and leaves the object reads to the
`OutputLatched` action, which runs at the top of the event loop.

Two small behavior changes come with that, both intended. While any barrier
exists, every latch of every output now queues one `OutputLatched` action (and
its timerfd re-arm), not only latches that concern a barrier. And a surface's
active output is read when the action runs, a moment after the submit, instead
of during it.

### Changes

**1. `src/wayland_objects/wl_surface/commit_queue.rs`**

a. In `readiness`, the child loop (around line 138) is:
```rust
    for child in &update.children {
        if !child.surface.exists(state) {
            continue; // destroyed: discarded at apply
        }
        if state.objects.is_grabbed(child.surface.object_id()) {
            return Readiness::WaitSequence; // grabbed: try again later
        }
        let Some(c) = child.surface.try_ref(state) else {
            continue;
        };
```
Delete the three lines of the `is_grabbed` block. Leave the rest as is.

b. In `try_apply_head` (around line 270), replace:
```rust
    let next = {
        // A grabbed surface keeps its queue; it is tried again on a later flush.
        if state.objects.is_grabbed(surface.object_id()) {
            return false;
        }
        let Some(wl) = surface.try_ref(state) else {
```
with:
```rust
    let next = {
        let Some(wl) = surface.try_ref(state) else {
```

c. Replace the doc comment of `flush_client`:
```rust
/// Applies every queued update of `client` that is now ready, in order per
/// surface, until no more can be applied.
```
with:
```rust
/// Applies every queued update of `client` that is now ready, in order per
/// surface, until no more can be applied.
///
/// No `wl_surface` may be grabbed when this runs: it reads every queued
/// surface and the children their updates carry, and reading a grabbed object
/// panics. `submit` calls it only after releasing its own surface, and the
/// client actions call it at the top of the event loop.
```

d. Add this line to the doc comment of `readiness`, after the existing two
lines:
```rust
/// The children carried by `update` must not be grabbed (see `flush_client`).
```

**2. `src/wayland_objects/wl_surface.rs`**

a. Delete the test `grabbed_surface_is_not_forgotten` (around line 10326,
`fn grabbed_surface_is_not_forgotten()` with its `#[test]` line). It tests the
removed guard.

b. In `detach_timing_objects` (around line 890), replace the body:
```rust
        if let Some(fifo) = self.fifo_object.take() {
            if !state.objects.is_grabbed(fifo.object_id()) {
                if let Some(fifo) = fifo.try_ref_mut(state) {
                    fifo.mark_surface_destroyed();
                }
            }
        }
        if let Some(timer) = self.commit_timer_object.take() {
            if !state.objects.is_grabbed(timer.object_id()) {
                if let Some(timer) = timer.try_ref_mut(state) {
                    timer.mark_surface_destroyed();
                }
            }
        }
```
with:
```rust
        // Only this surface is grabbed here: the fifo and timer handlers never
        // delete a surface.
        if let Some(fifo) = self.fifo_object.take() {
            if let Some(fifo) = fifo.try_ref_mut(state) {
                fifo.mark_surface_destroyed();
            }
        }
        if let Some(timer) = self.commit_timer_object.take() {
            if let Some(timer) = timer.try_ref_mut(state) {
                timer.mark_surface_destroyed();
            }
        }
```

**3. `src/wayland_objects/wp_fifo_v1.rs`** — replace `live_surface` (line 25-29):
```rust
    /// The surface, while it is alive and not grabbed (a grabbed surface cannot be read here).
    fn live_surface(&self, state: &State) -> Option<Resolved<WlSurfaceId>> {
        let surface = self.surface?;
        (!state.objects.is_grabbed(surface.object_id()) && surface.exists(state)).then_some(surface)
    }
```
with:
```rust
    /// The surface, while it is alive. Only this object is grabbed in its
    /// handlers, so the surface can be read.
    fn live_surface(&self, state: &State) -> Option<Resolved<WlSurfaceId>> {
        let surface = self.surface?;
        surface.exists(state).then_some(surface)
    }
```

**4. `src/wayland_objects/wp_commit_timer_v1.rs`** — the same replacement in its
`live_surface` (around line 26-30). Use exactly the same new text as in step 3.

**5. `src/commit_gate.rs`** — classify latches in the action, not in the DRM path.

a. Add this type right after `pub(crate) enum LatchKind { ... }`:
```rust
/// A barrier as it was when a frame latched. `in_frame` tells whether the
/// barrier's surface was one of the frame's callback surfaces.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct NotedBarrier {
    pub(crate) surface: Resolved<WlSurfaceId>,
    pub(crate) seq: u64,
    pub(crate) in_frame: bool,
}
```

b. Replace the whole `note_latched` function (doc comment included, around
lines 274-307) with:
```rust
/// Called right after a frame was submitted or ended without presenting. It
/// runs inside the DRM submit path, so it reads only the gate: the barriers'
/// surfaces are read later, by the `OutputLatched` action. Each barrier's
/// sequence number is recorded now, so a barrier set after this latch is not
/// cleared by it.
pub(crate) fn note_latched(
    gate: &CommitGate,
    output_id: OutputId,
    surfaces: &[Resolved<WlSurfaceId>],
    kind: LatchKind,
    dispatcher: &mut Dispatcher,
) {
    if !gate.has_any_barrier() {
        return;
    }
    let barriers = gate
        .barriers()
        .map(|(surface, barrier)| NotedBarrier {
            surface,
            seq: barrier.seq,
            in_frame: surfaces.contains(&surface),
        })
        .collect();
    dispatcher.dispatch(CommitGateAction::OutputLatched { output_id, kind, barriers });
}

/// Which noted barriers this latch acts on, and how. A barrier whose surface is
/// in the frame latches with `kind` when the surface's active output is this
/// output or it has none. A barrier whose surface is on this output but not in
/// the frame (occluded) latches softly. Others are left alone.
fn classify_latch(
    state: &State,
    output_id: OutputId,
    kind: LatchKind,
    barriers: &[NotedBarrier],
) -> Vec<(Resolved<WlSurfaceId>, u64, LatchKind)> {
    barriers
        .iter()
        .filter_map(|noted| {
            let active = noted
                .surface
                .try_ref(state)
                .and_then(|surface| surface.active_output_id());
            let on_this_output = active == Some(output_id);
            if noted.in_frame && (on_this_output || active.is_none()) {
                Some((noted.surface, noted.seq, kind))
            } else if on_this_output {
                Some((noted.surface, noted.seq, LatchKind::Soft))
            } else {
                None
            }
        })
        .collect()
}
```

c. Change the `OutputLatched` variant of `CommitGateAction` (around line 340)
from:
```rust
    OutputLatched { output_id: OutputId, latched: Vec<(Resolved<WlSurfaceId>, u64, LatchKind)> },
```
to:
```rust
    OutputLatched { output_id: OutputId, kind: LatchKind, barriers: Vec<NotedBarrier> },
```

d. In `CommitGateModel::process` (around line 414), replace:
```rust
            CommitGateAction::OutputLatched { output_id, latched } => {
                let now = state.commit_gate.now();
                on_output_latched(state, dispatcher, output_id, latched, now);
                self.service(state, dispatcher);
            }
```
with:
```rust
            CommitGateAction::OutputLatched { output_id, kind, barriers } => {
                let now = state.commit_gate.now();
                let latched = classify_latch(state, output_id, kind, &barriers);
                on_output_latched(state, dispatcher, output_id, latched, now);
                self.service(state, dispatcher);
            }
```
`on_output_latched` itself does not change.

e. Imports at the top of `commit_gate.rs`: in the `use crate::{ ... }` block,
remove `indexmap::IndexMap`, `object::Object` and
`wayland_objects::wl_surface::WlSurface`, and change
`state::{ObjectId, OutputId, State}` to `state::{OutputId, State}`. Then, in
`mod tests` (its `use` block around line 433), change
`state::{BackendOutputRef, DrmId},` to `state::{BackendOutputRef, DrmId, ObjectId},`
because the test helper `key()` uses `ObjectId::from_parts`.

f. `CommitGateAction` has no `Debug` impl; none is needed.

**6. `src/drm.rs`** — four calls to `crate::commit_gate::note_latched` (around
lines 6642, 6719, 6891, 7076). In each one, delete the argument line
`&state.objects,` (the second argument). Change nothing else in them.

**7. Tests in `src/commit_gate.rs` `mod tests`.** Update the calls and
assertions:

- Every `note_latched(&state.commit_gate, &state.objects, X, ...)` becomes
  `note_latched(&state.commit_gate, X, ...)`.
- `hard_latch_clears_and_flushes`: replace the assertion on the queued action
  with:
  ```rust
        assert!(d.test_has_queued_action::<CommitGateAction>(|a| {
            matches!(a, CommitGateAction::OutputLatched { kind: LatchKind::Hard, barriers, .. }
                if barriers.as_slice() == [NotedBarrier { surface: s, seq, in_frame: true }])
        }));
        let latched = classify_latch(
            &state,
            out,
            LatchKind::Hard,
            &[NotedBarrier { surface: s, seq, in_frame: true }],
        );
        assert_eq!(latched, vec![(s, seq, LatchKind::Hard)]);
  ```
  and keep the rest of the test (the `on_output_latched` call and the checks).
- `tearing_latch_does_not_clear`: same pattern, with `LatchKind::Soft` in both
  the `matches!` and the `classify_latch` call, and
  `assert_eq!(latched, vec![(s, seq, LatchKind::Soft)]);`. Then pass `latched`
  to `on_output_latched` as the test does today.
- `occluded_surface_on_the_output_gets_a_soft_latch`: replace its assertion
  with:
  ```rust
        assert!(d.test_has_queued_action::<CommitGateAction>(|a| {
            matches!(a, CommitGateAction::OutputLatched { barriers, .. }
                if barriers.as_slice() == [NotedBarrier { surface: s, seq, in_frame: false }])
        }));
        let latched = classify_latch(
            &state,
            out,
            LatchKind::Hard,
            &[NotedBarrier { surface: s, seq, in_frame: false }],
        );
        assert_eq!(latched, vec![(s, seq, LatchKind::Soft)]);
  ```
- `latch_on_another_output_keeps_the_barrier`: the action is now always queued
  while a barrier exists. Replace
  `assert!(!d.test_has_queued_action::<CommitGateAction>(|_| true));` with:
  ```rust
        let seq = state.commit_gate.barrier(s).unwrap().seq;
        let latched = classify_latch(
            &state,
            other,
            LatchKind::Hard,
            &[NotedBarrier { surface: s, seq, in_frame: true }],
        );
        assert!(latched.is_empty());
  ```
  Keep `assert!(state.commit_gate.has_barrier(s));`.
- `note_latched_dispatches_nothing_without_barriers`: only the call changes.
- `stale_latch_keeps_a_newer_barrier` and `soft_latch_shortens_to_one_refresh`
  call `on_output_latched` directly and do not change.
- Add one test at the end of `mod tests`:
  ```rust
    #[test]
    fn a_barrier_set_after_the_latch_survives_it() {
        let mut state = state_for_tests();
        let out = test_out(&mut state, 1, 60_000);
        let s = surface_on(&mut state, out, 5);
        let now = state.commit_gate.now();
        state.commit_gate.insert_barrier(s, now + ms(500));
        let mut d = Dispatcher::default();
        note_latched(&state.commit_gate, out, &[s], LatchKind::Hard, &mut d);
        let newer = state.commit_gate.insert_barrier(s, now + ms(500));
        let barriers = d
            .test_take_queued_actions::<CommitGateAction>()
            .into_iter()
            .find_map(|a| match a {
                CommitGateAction::OutputLatched { barriers, .. } => Some(barriers),
                _ => None,
            })
            .unwrap();
        let latched = classify_latch(&state, out, LatchKind::Hard, &barriers);
        on_output_latched(&mut state, &mut d, out, latched, now);
        assert_eq!(state.commit_gate.barrier(s).unwrap().seq, newer);
    }
  ```
  If `Dispatcher::test_take_queued_actions` has a different signature than
  `fn test_take_queued_actions<T: 'static>(&mut self) -> Vec<T>`
  (`src/runner.rs:429`), stop and report instead of inventing another helper.

**8. `src/wayland_objects/wp_fifo_manager_v1.rs`**, test `fifo_pacing_round_trip`
(around line 299): replace
```rust
                crate::commit_gate::CommitGateAction::OutputLatched {
                    output_id: out,
                    latched: vec![(s, first, crate::commit_gate::LatchKind::Hard)],
                },
```
with
```rust
                crate::commit_gate::CommitGateAction::OutputLatched {
                    output_id: out,
                    kind: crate::commit_gate::LatchKind::Hard,
                    barriers: vec![crate::commit_gate::NotedBarrier {
                        surface: s,
                        seq: first,
                        in_frame: true,
                    }],
                },
```
The surface is on `out` in that test, so the latch still classifies as hard.

**9. `ARCHITECTURE.md`**, section 29 "Barrier lifetime": delete these three
sentences:
"A surface that is grabbed when a latch is noted is skipped for that latch, because it cannot be read. Its barrier then clears at its fallback deadline. The DRM submit paths do not run with a surface grabbed."
and put in their place:
"`note_latched` runs inside the DRM submit path and reads only the gate: it records each barrier's sequence number and whether its surface was in the frame. The `OutputLatched` action reads the surfaces' active outputs and applies the rules above. So while any barrier exists, every latch of every output queues one `OutputLatched` action, and a surface's active output is the one it has when the action runs."

### If a test panics with "invalid state"

That means a surface was read while grabbed, which this phase declares a bug.
Do not put a guard back. Stop and report the test name and the backtrace
(`RUST_BACKTRACE=1 cargo test <name>`).

### Files to stage

`src/wayland_objects/wl_surface/commit_queue.rs`, `src/wayland_objects/wl_surface.rs`,
`src/wayland_objects/wp_fifo_v1.rs`, `src/wayland_objects/wp_commit_timer_v1.rs`,
`src/commit_gate.rs`, `src/drm.rs`, `src/wayland_objects/wp_fifo_manager_v1.rs`,
`ARCHITECTURE.md`.

**Commit** (stage only this phase's files by name; message exactly):
```
Read surfaces in the commit queue only where nothing holds them

The queue, the fifo objects and the latch code skipped grabbed surfaces.
That could leave an update queued with no wake-up, or disconnect a client
with surface_destroyed. Nothing is grabbed there, so the guards go, and
note_latched now leaves every surface read to the OutputLatched action.
```

---

## Phase 2: Wait for sync-file acquires with a poll waiter

### Why

`AcquireSync::prepare_waiter_fd` returns `Ok(None)` for a `SyncFile`, so a
queue head blocked on a sync file has no waiter. It is checked again only when
something else flushes the client. Phase 3 makes sync files the common case, so
they need a real waiter: an io_uring poll on the sync file.

### Changes

**1. `src/sync.rs`**

a. Add, right after `impl Default for AcquireSync { ... }`:
```rust
/// What an `AcquireReadyWaiter` waits on.
#[derive(Debug)]
pub enum AcquireWaitFd {
    /// An eventfd armed by `syncobj_eventfd`: it is read once.
    Eventfd(OwnedFd),
    /// A sync file (a copy of the acquire's fd): it is polled for `POLLIN`.
    SyncFile(OwnedFd),
}
```

b. Replace `prepare_waiter_fd` (around line 154) with:
```rust
    pub fn prepare_waiter_fd(&self) -> io::Result<Option<AcquireWaitFd>> {
        match self {
            Self::None => Ok(None),
            Self::SyncFile(fd) => dup(fd.as_fd())
                .map(|fd| Some(AcquireWaitFd::SyncFile(fd)))
                .map_err(io::Error::from),
            Self::TimelinePoint { timeline, point } => {
                let raw = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
                if raw < 0 {
                    return Err(io::Error::last_os_error());
                }
                let eventfd = unsafe { OwnedFd::from_raw_fd(raw) };
                timeline
                    .drm()
                    .syncobj_eventfd(timeline.handle(), *point, eventfd.as_fd(), true)?;
                Ok(Some(AcquireWaitFd::Eventfd(eventfd)))
            }
        }
    }
```

c. Change the `AcquireReadyWaiter` struct to:
```rust
pub struct AcquireReadyWaiter {
    waiter_id: AcquireReadyWaiterId,
    surface: Resolved<WlSurfaceId>,
    wait_fd: AcquireWaitFd,
    /// The pending read (eventfd) or poll (sync file).
    op_id: Option<RingId>,
}
```
and `AcquireReadyWaiter::new` to:
```rust
    pub fn new(
        waiter_id: AcquireReadyWaiterId,
        surface: Resolved<WlSurfaceId>,
        wait_fd: AcquireWaitFd,
    ) -> Self {
        Self { waiter_id, surface, wait_fd, op_id: None }
    }
```

d. In `impl Model for AcquireReadyWaiter`, replace the `Start` arm with:
```rust
            AcquireReadyWaiterAction::Start => {
                let op_id = RingId::fresh();
                self.op_id = Some(op_id);
                match &self.wait_fd {
                    AcquireWaitFd::Eventfd(fd) => dispatcher.dispatch(IoUringAction::Read {
                        id: Some(op_id),
                        fd: fd.as_raw_fd(),
                        offset: 0,
                        length: std::mem::size_of::<u64>(),
                        dispatch_to: Redispatcher::to_instance(self.waiter_id, |result| {
                            match result {
                                Ok(_) => AcquireReadyWaiterAction::Ready,
                                Err(error) => {
                                    log::warn!("surface acquire waiter read failed: {:?}", error);
                                    AcquireReadyWaiterAction::Failed
                                }
                            }
                        }),
                    }),
                    AcquireWaitFd::SyncFile(fd) => dispatcher.dispatch(IoUringAction::Poll {
                        id: Some(op_id),
                        fd: fd.as_raw_fd(),
                        dispatch_to: Redispatcher::to_instance(
                            self.waiter_id,
                            |result: io::Result<crate::io_uring::ring::PollCompleted>| match result {
                                Ok(_) => AcquireReadyWaiterAction::Ready,
                                Err(error) => {
                                    log::warn!("surface acquire waiter poll failed: {:?}", error);
                                    AcquireReadyWaiterAction::Failed
                                }
                            },
                        ),
                    }),
                }
            }
```
If `crate::io_uring::ring::PollCompleted` is not visible from `src/sync.rs`,
use the path that `src/libinput.rs` uses for `PollCompleted` (look at its `use`
lines).

e. Replace the `Ready` arm with:
```rust
            AcquireReadyWaiterAction::Ready => {
                // A poll is multishot: remove it. A read has already completed.
                if let (Some(op_id), AcquireWaitFd::SyncFile(_)) = (self.op_id.take(), &self.wait_fd)
                {
                    dispatcher.dispatch(IoUringAction::PollRemove { target: op_id });
                }
                dispatcher.dispatch_to(
                    self.surface.client_id(),
                    crate::clients::ClientAction::AcquireWaitDone {
                        surface: self.surface,
                        waiter_id: self.waiter_id,
                        failed: false,
                    },
                );
                dispatcher.stop_model(self.waiter_id);
            }
```
In the `Failed` arm, replace `self.read_op_id = None;` with `self.op_id = None;`
(a failed operation is no longer pending, so nothing is removed). Leave the
rest of `Failed` unchanged.

f. Replace the `Stop` arm with:
```rust
            AcquireReadyWaiterAction::Stop => {
                if let Some(op_id) = self.op_id.take() {
                    match self.wait_fd {
                        AcquireWaitFd::Eventfd(_) => {
                            dispatcher.dispatch(IoUringAction::Cancel { target: op_id })
                        }
                        AcquireWaitFd::SyncFile(_) => {
                            dispatcher.dispatch(IoUringAction::PollRemove { target: op_id })
                        }
                    }
                }
            }
```

g. Remove any remaining use of the old field names `poll_fd` and `read_op_id`
in `src/sync.rs` (the compiler lists them).

**2. `src/wayland_objects/wl_surface/commit_queue.rs`**, in `try_apply_head`,
the `WaitAcquire` arm: replace the line
```rust
                    // A sync file is polled again on the next flush.
                    Ok(None) => {}
```
with
```rust
                    // `AcquireSync::None` never makes an update wait.
                    Ok(None) => {}
```
The `Ok(Some(fd))` arm compiles unchanged, because `AcquireReadyWaiter::new`
now takes the `AcquireWaitFd` that `prepare_waiter_fd` returns.

**3. Tests**

a. `src/wayland_objects/wl_surface.rs`: replace the test
`sync_file_update_waits_without_a_waiter_and_applies_once_signaled` (around
line 10448) with:
```rust
    #[test]
    fn sync_file_update_starts_a_waiter_and_applies_once_signaled() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(9);
        let surface = insert_plain_root(&mut client, &mut state, 1);
        let (read, write) = acquire_pipe();
        let update = acquire_gated_update(&client, &mut state, 90, 1, read);
        {
            let mut grabbed = surface.grab(&mut state);
            WlSurface::test_enqueue(&mut grabbed, &mut state, surface, update);
        }
        flush_queued_commits(&mut client, &mut state, &mut dispatcher);
        assert_eq!(surface.rref(&state).test_queue_len(), 1);
        let waiter = surface.rref(&state).acquire_waiter.expect("a sync-file waiter");

        signal_acquire(&write);
        client
            .process(
                &mut state,
                ClientAction::AcquireWaitDone { surface, waiter_id: waiter, failed: false },
                &mut dispatcher,
            )
            .unwrap();
        assert_eq!(surface.rref(&state).test_queue_len(), 0);
        assert_eq!(surface.rref(&state).test_applied_update_seq(), 1);
        assert!(surface.rref(&state).acquire_waiter.is_none());
        assert!(surface.rref(&state).on_screen.buffer.is_some());
    }
```

b. `src/sync.rs`: add at the end of the file (if the file already has a
`#[cfg(test)] mod tests`, add the two tests inside it and only the missing
`use` lines):
```rust
#[cfg(test)]
mod tests {
    use std::os::fd::FromRawFd;

    use super::*;
    use crate::{
        clients::{ClientAction, ClientId},
        runner::Model,
        state::ObjectId,
        test_support::state_for_tests,
    };

    fn pipe_read_end() -> (OwnedFd, OwnedFd) {
        let mut fds = [0; 2];
        assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
        unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) }
    }

    fn surface() -> Resolved<WlSurfaceId> {
        Resolved::new(ClientId::from_raw(3), WlSurfaceId::from(7), ObjectId::from(7usize))
    }

    #[test]
    fn a_sync_file_waiter_polls_and_removes_its_poll() {
        let mut state = state_for_tests();
        let mut d = Dispatcher::default();
        let (read, _write) = pipe_read_end();
        let id = AcquireReadyWaiterId::from(5u64);
        let mut waiter = AcquireReadyWaiter::new(id, surface(), AcquireWaitFd::SyncFile(read));
        waiter.process(&mut state, AcquireReadyWaiterAction::Start, &mut d).unwrap();
        assert!(d.test_has_queued_action::<IoUringAction>(|a| matches!(a, IoUringAction::Poll { .. })));
        waiter.process(&mut state, AcquireReadyWaiterAction::Ready, &mut d).unwrap();
        assert!(d.test_has_queued_action::<IoUringAction>(|a| {
            matches!(a, IoUringAction::PollRemove { .. })
        }));
        assert!(d.test_has_queued_action_for::<ClientAction, _>(ClientId::from_raw(3), |a| {
            matches!(a, ClientAction::AcquireWaitDone { failed: false, .. })
        }));
    }

    #[test]
    fn a_stopped_sync_file_waiter_removes_its_poll() {
        let mut state = state_for_tests();
        let mut d = Dispatcher::default();
        let (read, _write) = pipe_read_end();
        let id = AcquireReadyWaiterId::from(6u64);
        let mut waiter = AcquireReadyWaiter::new(id, surface(), AcquireWaitFd::SyncFile(read));
        waiter.process(&mut state, AcquireReadyWaiterAction::Start, &mut d).unwrap();
        waiter.process(&mut state, AcquireReadyWaiterAction::Stop, &mut d).unwrap();
        assert!(d.test_has_queued_action::<IoUringAction>(|a| {
            matches!(a, IoUringAction::PollRemove { .. })
        }));
    }
}
```
Notes for these tests:
- `test_has_queued_action` and `test_has_queued_action_for` are in
  `src/runner.rs:320` and `:381`. Read their signatures first and adapt only
  the call syntax if it differs (for example the order of the type parameters).
- `ClientId::from_raw`, `WlSurfaceId::from`, `ObjectId::from(usize)` and
  `Resolved::new(client, id, object)` are used the same way in
  `src/wayland_objects/wl_surface.rs` tests; copy their import paths from there
  if the ones above do not resolve.
- If `IoUringAction` does not implement the `matches!` pattern with `{ .. }`
  for `Poll`/`PollRemove` because a field is private, report it instead of
  changing `IoUringAction`.

**4. `ARCHITECTURE.md`**, section 28 "Explicit sync": replace the sentence
"A `SyncFile` acquire has no waiter, so the queue head is checked again on every flush."
with
"A timeline point is waited through an eventfd armed by `syncobj_eventfd`. A sync file is waited with an io_uring poll on a copy of its fd, which the waiter removes when it fires or stops."

### Files to stage

`src/sync.rs`, `src/wayland_objects/wl_surface/commit_queue.rs`,
`src/wayland_objects/wl_surface.rs`, `ARCHITECTURE.md`.

**Commit** (stage only this phase's files by name; message exactly):
```
Wait for sync-file acquires with an io_uring poll

A queue head blocked on a sync file had no waiter: it moved only when
something else flushed the client. The acquire waiter now polls a copy of
the sync file and removes its poll when it fires or stops. Timeline points
keep their eventfd.
```

---

## Phase 3: Capture implicit fences and wait for them

### Design

- At capture, a commit that attaches a dma-buf **without explicit sync**
  (`payload.sync.acquire` is `None`) snapshots each plane's write fences with
  `DMA_BUF_IOCTL_EXPORT_SYNC_FILE` and the `DMA_BUF_SYNC_READ` flag (the fences
  a reader must wait for). Fences that are already signaled are dropped at once.
  This is what jay and Hyprland do, and the same call the renderer already makes.
- The fences live in a new `ContentUpdate.implicit_fences` field, **not** in
  `payload.sync.acquire`. So the renderer, direct scanout, buffer release and
  explicit-sync validation see exactly what they see today. The renderer's own
  implicit wait stays: by the time it runs, the fence has signaled and the wait
  costs nothing.
- `readiness` treats an unsignaled implicit fence like an unsignaled explicit
  acquire: it returns `Readiness::WaitAcquire` with that fence as an
  `AcquireSync::SyncFile`. The existing waiter path (phase 2) waits for it.
  `forced` and `acquire_forced` skip it, as they skip explicit acquires.
- Carried children: `readiness` already recurses into each child update, so a
  child's implicit fence holds the parent, the same as a child's explicit
  acquire.
- Merge (synchronized commits): a newer commit that attaches a buffer replaces
  the fences; one that does not attach a buffer keeps them.
- Kernel without the export ioctl (before 5.20; `ENOTTY` or `EINVAL`): no fences
  are captured and the commit applies as today. A warning is logged once.
- Any other export error: warn and capture no fences for that commit. Never
  disconnect the client for it.
- SHM buffers, null attaches, commits without a buffer, and buffers whose import
  was rejected capture nothing.

### Changes

**1. `src/dmabuf.rs`** — add after `export_sync_file`:
```rust
/// Whether `error` from `export_sync_file` means the kernel has no export
/// ioctl (Linux before 5.20), rather than a failure of this buffer.
pub fn sync_file_export_unsupported(error: &io::Error) -> bool {
    matches!(error.raw_os_error(), Some(libc::ENOTTY) | Some(libc::EINVAL))
}
```

**2. `src/render/vulkan/sync.rs`** — replace the body of
`fn implicit_sync_unsupported(error: &io::Error) -> bool` (line 203) with:
```rust
    crate::dmabuf::sync_file_export_unsupported(error)
```

**3. `src/wayland_objects/wl_surface/content_update.rs`**

a. Add the field to `ContentUpdate`, right after `acquire_forced`:
```rust
    /// Write fences of the attached dma-buf, taken at capture when the commit
    /// has no explicit sync. Only unsignaled ones are kept. The update waits
    /// until all of them signal.
    pub(super) implicit_fences: Vec<Rc<OwnedFd>>,
```
Add `implicit_fences: Vec::new(),` right after `acquire_forced: false,` in
`ContentUpdate::new`.

b. In `merge`, inside the `if payload.buffer.is_some() {` block, add as its
first line:
```rust
            self.implicit_fences = next.implicit_fences;
```
(`next.implicit_fences` is a separate field of `next`, so this partial move
compiles next to the existing `let payload = next.payload;`. Do not use
`next.implicit_fences` anywhere else in `merge`.)

c. Add this function at the end of the file (before any `#[cfg(test)]` block):
```rust
/// The unsignaled write fences of the dma-buf `payload` attaches, when the
/// commit has no explicit sync. Empty for SHM buffers, for commits without a
/// buffer, for a rejected import, and when the kernel cannot export fences.
pub(super) fn implicit_fences(payload: &SurfaceCommitPayload) -> Vec<Rc<OwnedFd>> {
    if !payload.sync.acquire.is_none() {
        return Vec::new();
    }
    let Some(Some(buffer)) = payload.buffer.as_ref() else {
        return Vec::new();
    };
    if buffer.content.import_rejected() {
        return Vec::new();
    }
    let Some(dmabuf) = buffer.content.dmabuf() else {
        return Vec::new();
    };
    let mut fences = Vec::new();
    for plane in dmabuf.planes.iter() {
        match crate::dmabuf::export_sync_file(&plane.fd, crate::dmabuf::DMA_BUF_SYNC_READ) {
            Ok(fence) => {
                let fence = Rc::new(fence);
                if !crate::sync::AcquireSync::SyncFile(Rc::clone(&fence)).is_ready_now() {
                    fences.push(fence);
                }
            }
            Err(error) if crate::dmabuf::sync_file_export_unsupported(&error) => {
                static WARNED: std::sync::atomic::AtomicBool =
                    std::sync::atomic::AtomicBool::new(false);
                if !WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                    log::warn!(
                        "dma-buf fence export unsupported ({error}); commits without explicit sync apply without waiting"
                    );
                }
                return Vec::new();
            }
            Err(error) => {
                // Warn once; later failures would repeat at frame rate.
                static WARNED_FAILURE: std::sync::atomic::AtomicBool =
                    std::sync::atomic::AtomicBool::new(false);
                if !WARNED_FAILURE.swap(true, std::sync::atomic::Ordering::Relaxed) {
                    log::warn!("dma-buf fence export failed: {error}; applying without waiting");
                } else {
                    log::debug!("dma-buf fence export failed: {error}; applying without waiting");
                }
                return Vec::new();
            }
        }
    }
    fences
}
```
Imports: `content_update.rs` starts with `use super::*;`, which already brings
`Rc` into scope. Add `use std::os::fd::OwnedFd;` right below `use super::*;`.

**4. `src/wayland_objects/wl_surface.rs`**, in `capture_commit` (around line
3189), right after the line
```rust
        update.commit_target = self.pending.commit_target.take();
```
add:
```rust
        update.implicit_fences = content_update::implicit_fences(&update.payload);
```
If `content_update` is not in scope there, use
`super::wl_surface::content_update::implicit_fences` only if the compiler
suggests that path; `capture_commit` already uses
`content_update::ChildUpdate`, so `content_update::` should resolve.

**5. `src/wayland_objects/wl_surface/commit_queue.rs`**, in `readiness`, right
after the block
```rust
    if !forced
        && !update.payload.sync.acquire.is_none()
        && !update.payload.sync.acquire.is_ready_now()
    {
        return Readiness::WaitAcquire { acquire: update.payload.sync.acquire.clone() };
    }
```
add:
```rust
    if !forced {
        for fence in &update.implicit_fences {
            let acquire = crate::sync::AcquireSync::SyncFile(std::rc::Rc::clone(fence));
            if !acquire.is_ready_now() {
                return Readiness::WaitAcquire { acquire };
            }
        }
    }
```

**6. Tests**, in `src/wayland_objects/wl_surface.rs` `mod tests`, next to the
acquire tests (after `acquire_wait_failed_forces_the_head`). They reuse
`acquire_pipe`, `signal_acquire`, `insert_plain_root`, `insert_test_shm_buffer`
and `flush_queued_commits` from the same module.

Add this helper first:
```rust
    /// A captured update that shows SHM buffer `buffer_id` and waits for the
    /// implicit fence `fence`.
    fn implicit_gated_update(
        client: &Client,
        state: &mut State,
        buffer_id: u32,
        seq: u64,
        fence: std::os::fd::OwnedFd,
    ) -> ContentUpdate {
        let object =
            insert_test_shm_buffer(state, client.client_id(), WlBufferId::from(buffer_id), 2, 2);
        let buffer = crate::buffer_content::AttachedBuffer::resolve(
            state,
            Resolved::new(client.client_id(), WlBufferId::from(buffer_id), object),
        )
        .expect("test buffer is live");
        let mut update = ContentUpdate::new(
            seq,
            0,
            WlSurface::test_payload(Some(Some(buffer))),
            Vec::new(),
            Vec::new(),
        );
        update.implicit_fences.push(std::rc::Rc::new(fence));
        update
    }
```
Then these tests:

a. `readiness_waits_for_an_unsignaled_implicit_fence`: build
`implicit_gated_update(&client, &mut state, 90, 1, read)` from `acquire_pipe()`.
In tests a, b and c, write `super::commit_queue::readiness` and
`super::commit_queue::Readiness::...` in full, as the existing acquire tests do:
the test module imports named items from `super`, not `super::*`.
Assert `readiness(&state, surface, 0, &update, false, None)` is
`Readiness::WaitAcquire { .. }`; call `signal_acquire(&write)`; assert it is now
`Readiness::Ready`. (Copy the shape of `readiness_waits_for_an_unsignaled_acquire_point`.)

b. `forced_update_ignores_its_implicit_fence`: with an unsignaled fence, assert
`readiness(..., true, None)` is `Ready`, then set `update.acquire_forced = true`
and assert `readiness(..., false, None)` is `Ready`. (Copy the shape of
`forced_update_ignores_its_acquire_point`.)

c. `carried_child_implicit_fence_holds_the_parent`: copy
`readiness_waits_for_a_carried_child_acquire_point`, using
`implicit_gated_update` for the child update instead of `acquire_gated_update`.

d. `implicit_fence_update_applies_after_its_waiter_fires`: copy
`sync_file_update_starts_a_waiter_and_applies_once_signaled` (phase 2), using
`implicit_gated_update` instead of `acquire_gated_update`.

e. `merge_replaces_implicit_fences_only_with_a_buffer`:
```rust
    #[test]
    fn merge_replaces_implicit_fences_only_with_a_buffer() {
        let mut state = state_for_tests();
        let (client, _dispatcher) = test_client_and_dispatcher(9);
        let (read, _write) = acquire_pipe();
        let mut cached = implicit_gated_update(&client, &mut state, 90, 1, read);
        let mut retired = Vec::new();

        let no_buffer =
            ContentUpdate::new(2, 0, WlSurface::test_payload(None), Vec::new(), Vec::new());
        cached.merge(no_buffer, &mut retired);
        assert_eq!(cached.implicit_fences.len(), 1);

        let object =
            insert_test_shm_buffer(&mut state, client.client_id(), WlBufferId::from(91), 2, 2);
        let buffer = crate::buffer_content::AttachedBuffer::resolve(
            &state,
            Resolved::new(client.client_id(), WlBufferId::from(91), object),
        )
        .expect("test buffer is live");
        let with_buffer = ContentUpdate::new(
            3,
            0,
            WlSurface::test_payload(Some(Some(buffer))),
            Vec::new(),
            Vec::new(),
        );
        cached.merge(with_buffer, &mut retired);
        assert!(cached.implicit_fences.is_empty());
    }
```

f. `implicit_fences_are_taken_only_from_dma_bufs_without_explicit_sync`: checks
the capture function without a real GPU buffer. A pipe is not a dma-buf, so the
export ioctl fails with `ENOTTY`, which is the "unsupported" path.
```rust
    #[test]
    fn implicit_fences_are_taken_only_from_dma_bufs_without_explicit_sync() {
        let mut state = state_for_tests();
        let (client, _dispatcher) = test_client_and_dispatcher(9);

        // SHM: nothing.
        let object =
            insert_test_shm_buffer(&mut state, client.client_id(), WlBufferId::from(90), 2, 2);
        let shm = crate::buffer_content::AttachedBuffer::resolve(
            &state,
            Resolved::new(client.client_id(), WlBufferId::from(90), object),
        )
        .expect("test buffer is live");
        let payload = WlSurface::test_payload(Some(Some(shm)));
        assert!(super::content_update::implicit_fences(&payload).is_empty());

        // No buffer: nothing.
        assert!(super::content_update::implicit_fences(&WlSurface::test_payload(None)).is_empty());

        // A dma-buf whose fd cannot export fences: nothing, and no panic.
        let (plane_fd, _other) = acquire_pipe();
        let dmabuf = crate::dmabuf::DmaBuf {
            id: crate::dmabuf::DmaBufId::next(),
            width: 2,
            height: 2,
            format: crate::drm::ARGB8888,
            modifier: crate::drm::Modifier(0),
            planes: vec![crate::dmabuf::DmaBufPlane { offset: 0, stride: 8, fd: plane_fd }]
                .into_boxed_slice(),
            sampling_device: None,
        };
        let attached = crate::buffer_content::AttachedBuffer {
            object: Resolved::new(
                client.client_id(),
                WlBufferId::from(92),
                ObjectId::from(92usize),
            ),
            content: crate::buffer_content::BufferContent::new_dmabuf(dmabuf, false, false),
        };
        let mut payload = WlSurface::test_payload(Some(Some(attached)));
        assert!(super::content_update::implicit_fences(&payload).is_empty());

        // Explicit sync set: nothing, without trying an export.
        let (acquire, _signal) = acquire_pipe();
        payload.sync.acquire = crate::sync::AcquireSync::from_sync_file(acquire);
        assert!(super::content_update::implicit_fences(&payload).is_empty());
    }
```
If `crate::drm::ARGB8888` or `crate::drm::Modifier(0)` does not compile, look
at how `src/buffer_content.rs` imports `ARGB8888` and how
`src/render/vulkan/mod.rs` builds `crate::drm::Modifier(...)`, and use those
paths. If `ObjectId` is not in scope in this test module, use the path the
existing tests use for `ObjectId::from(9usize)` (search the file for
`ObjectId::from(`).

**7. `ARCHITECTURE.md`**

a. Section 28: add a new subsection right after "### Explicit sync" and its two
paragraphs:
```markdown
### Implicit sync

A commit that attaches a dma-buf without explicit sync takes a snapshot of the buffer's write fences at capture (`content_update::implicit_fences`). Each plane's fences are exported with `DMA_BUF_IOCTL_EXPORT_SYNC_FILE` and the read flag, and fences that already signaled are dropped. The rest go into `ContentUpdate.implicit_fences`, not into `payload.sync.acquire`, so the renderer, direct scanout and buffer release see the same state as before.

`readiness` treats an unsignaled implicit fence like an unsignaled acquire point: the update waits, through the same per-surface waiter, and a carried child's fence holds its parent. `acquire_forced` skips the fences too. A merged synchronized commit that attaches a new buffer replaces the fences; one without a buffer keeps them. jay and Hyprland wait the same way.

While a client's fence is pending, its previous buffer stays on screen and tema's frame does not wait for the client. The renderer's own implicit wait is kept; by then the fence has signaled. On a kernel without the export ioctl (before 5.20), no fences are taken, a warning is logged once, and commits apply at once as before.
```

b. Section 28 "### Limits": replace the sentence
"Queued updates hold no file descriptors."
with
"A queued update holds one file descriptor per unsignaled implicit fence of its buffer, and none otherwise."
and replace
"A waiter exists only per surface whose queue head waits on a timeline point."
with
"A waiter exists only per surface whose queue head waits on an acquire point or an implicit fence."

c. Section 28 "### Behavior changes": add a new item at the end of the list
(use the next number):
"Implicit sync: a commit whose dma-buf is still being written waits in the queue instead of making the renderer wait. Until its fence signals, the previous buffer stays on screen."

d. Section 28 "### Manual check": add an item at the end (next number):
"Run a GL client without explicit sync, such as `glxgears` under Xwayland or `weston-simple-egl`, next to a window that keeps tema busy. With `RUST_LOG=debug`, no frame of tema is late because of the client, and the log has no fence export warning on a current kernel."

### Files to stage

`src/dmabuf.rs`, `src/render/vulkan/sync.rs`,
`src/wayland_objects/wl_surface/content_update.rs`,
`src/wayland_objects/wl_surface.rs`,
`src/wayland_objects/wl_surface/commit_queue.rs`, `ARCHITECTURE.md`.

**Commit** (stage only this phase's files by name; message exactly):
```
Wait for implicit dma-buf fences in the commit queue

A dma-buf attached without explicit sync was applied at once, and the
renderer then waited for the client's GPU work, delaying tema's frame.
The capture now snapshots the buffer's unsignaled write fences, and the
update waits for them in its queue like jay and Hyprland do. Kernels
without the export ioctl keep the old behavior.
```

---

## Out of scope

- Removing the renderer's implicit wait (`implicit_read_waits`). It stays as a
  safety net and costs nothing once the queue has waited.
- Polling the dma-buf fd directly on kernels without the export ioctl (jay's
  fallback). Those kernels keep today's behavior.
- A timeout for a fence that never signals. A client whose GPU work hangs keeps
  its old buffer on screen, as with explicit sync today.
- Commit timing from the frame loop (a "before latch" hook). That is a separate
  plan.
- io_uring multishot polls: `src/io_uring/model.rs:510-514` puts a completed
  `Poll` back into `pending` without checking `IORING_CQE_F_MORE`. If the kernel
  ends a multishot poll itself, the later `PollRemove` gets `ENOENT` and a stale
  entry stays. libinput's poll already has this exposure; the new sync-file
  waiter adds one more user. Fixing it belongs to the io_uring layer.
