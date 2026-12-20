---
name: vrr frame clock rewrite
overview: Redesign frame scheduling around a single per-scanout-timeline FrameClock timing authority, a thin per-scanout-timeline OutputScheduler runtime shell with its own timerfd wakeup, a separate output pipeline state machine, an explicit output-local frame-completion path, and one presentation subsystem with output-local state. The plan preserves current DRM correctness while making timing policy explicit, mixed refresh outputs natural, and VRR a first-class mode of the scheduler rather than the organizing principle.
todos:
  - id: define-target-architecture
    content: Specify the new scheduler/pipeline/presentation module boundaries and the invariants each owns.
    status: completed
  - id: add-frame-clock-model
    content: Introduce a per-scanout-timeline FrameClock with explicit timing policy, present history, and deadline computation, without owning in-flight submission truth.
    status: completed
  - id: add-output-scheduler
    content: Make FrameClock the single timing authority per output and keep OutputScheduler as a thin runtime shell that only owns timerfd wakeups, arming, redispatch, and pipeline handshakes.
    status: completed
  - id: split-output-pipeline
    content: Extract the current per-scanout-timeline DRM submission/flip logic into a separate OutputPipeline state machine, owned by the DRM model layer and solely responsible for in-flight truth.
    status: completed
  - id: wire-per-output-models
    content: Implement one OutputScheduler per scanout/present timeline, each with its own timerfd and io_uring wakeup path, instead of a global repaint timer.
    status: completed
  - id: integrate-vrr-and-protocols
    content: Thread VRR capability/state and wp_presentation semantics through the frame clock as one scheduling mode, without leaking VRR policy into unrelated modules.
    status: completed
  - id: define-client-pacing-policy
    content: Freeze current wl_surface.frame and presentation behavior behind one explicit compatibility contract during the scheduler extraction, and defer policy churn to a follow-up phase.
    status: completed
  - id: define-edge-behavior
    content: Specify startup, hotplug, DPMS, modeset, invalid timestamp, session suspend/resume, and flip-timeout recovery behavior for the new scheduler.
    status: completed
  - id: migrate-in-stages
    content: Move existing logic incrementally out of drm.rs behind stable interfaces, preserving behavior while swapping in the new scheduler.
    status: completed
  - id: validate-and-compare
    content: Add targeted tests and runtime instrumentation, then compare behavior against Mutter and Weston scheduling expectations.
    status: completed
isProject: false
---

# Clean Frame Scheduling Rewrite

## Goal
Replace the current damage-triggered DRM loop with a scheduler architecture where timing policy is explicit, per scanout timeline, and structurally clean. The target shape is a Mutter-inspired per-timeline frame clock, separated from a DRM output pipeline, with one `OutputScheduler` per scanout/present timeline owning its own timerfd wakeup. VRR is a first-class operating mode of that scheduler, but not the primary decomposition axis.

## Why Rewrite
Current code in [/home/sebastien/travaux/my_wayland/src/drm.rs](/home/sebastien/travaux/my_wayland/src/drm.rs) already has a valid one-flip-in-flight state machine, but it mixes four concerns in one place:
- scheduling policy
- render/submit state
- presentation feedback bookkeeping
- timer-driven animation pacing

The current model also exposes refresh rates through [/home/sebastien/travaux/my_wayland/src/state.rs](/home/sebastien/travaux/my_wayland/src/state.rs) and [/home/sebastien/travaux/my_wayland/src/wayland_objects/wl_output.rs](/home/sebastien/travaux/my_wayland/src/wayland_objects/wl_output.rs), but does not use them as first-class scheduling inputs. The fixed `16 ms` animation timer in [/home/sebastien/travaux/my_wayland/src/drm.rs](/home/sebastien/travaux/my_wayland/src/drm.rs) is the clearest symptom.

## Architectural Position

The cleanest architecture here is not “a VRR subsystem plus some scheduling around it”. It is:
- one explicit frame scheduling subsystem for all outputs
- per-scanout-timeline timing state owned by frame clocks
- one output pipeline responsible only for render/submit/flip mechanics
- one output-local frame completion path that advances pipeline, presentation, and clock state in one ordered place
- one presentation subsystem responsible only for client-facing present truth
- VRR represented as a scheduler mode inside the frame clock

That means the rewrite should be organized around frame scheduling first, then mixed refresh and VRR naturally fall out of the same model.

Refined decomposition:
- keep `FrameClock` as the single timing authority per scanout timeline
- keep `OutputScheduler` thin: timerfd ownership, arming/disarming, redispatch, and handshake with `OutputPipeline`
- keep `OutputPipeline` as the sole DRM/submit state machine
- keep one output-local completion function or path that orders pipeline completion, presentation finalization, timestamp normalization, clock update, and next wakeup
- keep presentation as one subsystem with output-local state internally, not two peer timing authorities

It should also stay inside the existing asynchronous execution model already used in the compositor:
- `Model` instances own long-lived scheduler and pipeline state
- `Dispatcher` remains the only cross-subsystem wakeup and handoff mechanism
- timerfd wakeups and other asynchronous readiness notifications should continue to flow through `IoUringAction`

The rewrite should not introduce a second event loop or a parallel timing runtime.

Chosen runtime shape:
- one `OutputScheduler` per scanout/present timeline
- one timerfd per `OutputScheduler`
- no compositor-wide repaint timer in the common path
- optional lightweight scheduler registry/helper module for output lookup and shared utilities only

This is a deliberate change from the earlier global-coordinator direction. It fits the existing model-per-thing architecture more naturally, keeps timing ownership local to each output, and still supports mixed refresh and VRR cleanly.

## Target Architecture

```mermaid
flowchart LR
    Damage[DamageAndStateChanges] --> Clock
    Input[InputAndAnimations] --> Clock
    SurfacePolicy[PrimaryOutputAndFramePolicy] --> Clock
    Clock[FrameClock] --> Scheduler
    PipelineState[OutputPipelineState] --> Complete
    Scheduler[OutputSchedulerPerOutput] --> RenderPlan
    RenderPlan[RenderPlanner] --> Pipeline
    Pipeline[OutputPipeline] --> KMS[DRM/KMSCommit]
    KMS --> Present
    Present[FlipOrPresentOutcome] --> Complete
    Complete[CompleteFrameForTimeline] --> Clock
    Presentation[PresentationSubsystem] --> Clients[wp_presentationAndwl_output]
    Complete --> Presentation
```

### 1. `FrameClock` per output
New responsibility: decide when an output should attempt the next frame.

Owns:
- timing mode: `Fixed`, `Variable`, optionally `Passive`
- nominal mode timings from `OutputMode.refresh_millihz`
- VRR range and whether VRR is enabled for the current mode/output
- present history and budget estimation
- explicit deadlines for the current target:
  - `target_present`
  - `latest_render_start`
  - `latest_submit_or_commit`
- missed-frame accounting
- normalized pending-work state and timing hints, not deep semantic reasons

Does not own:
- in-flight submission truth
- pipeline blocked/unblocked state
- GPU readiness or explicit-sync readiness
- timerfd or runtime dispatch plumbing

This is the core abstraction to borrow from Mutter. The important part is not Clutter itself, but the fact that all frame timing policy lives in one place and VRR is represented as a clock mode, not as special logic buried in the DRM path.

Suggested Rust shape:

```rust
pub enum FrameClockMode {
    Fixed,
    Variable,
    Passive,
}

pub struct FrameClock {
    mode: FrameClockMode,
    nominal_refresh_millihz: u32,
    vrr: Option<VrrRange>,
    last_present: Option<PresentSample>,
    next_target_present: Option<Instant>,
    latest_render_start: Option<Instant>,
    latest_submit_or_commit: Option<Instant>,
    pending_work: bool,
}
```

### 2. `OutputScheduler` runtime integration
New responsibility: own the live runtime shell for one output.

Each output gets its own model instance that:
- stores one `FrameClock`
- owns a `TimerFd`
- arms or disarms the timer from `FrameClock` deadlines
- reacts to timer fires by asking `FrameClock` for the current scheduling decision
- redispatches render work through the existing model/dispatcher system

This keeps the architecture explicit without creating a second timing authority next to the clock.

### 3. `OutputPipeline`
New responsibility: own the actual render/submit/flip state machine and nothing else.

This should absorb the existing `DrmOutput` transition logic currently embedded in [/home/sebastien/travaux/my_wayland/src/drm.rs](/home/sebastien/travaux/my_wayland/src/drm.rs):
- `request_frame`
- `begin_render`
- `mark_frame_submitted`
- `finish_page_flip`
- in-flight submission tracking
- buffer rotation and release handling
- direct scanout and cursor-plane commit paths

Suggested shape:

```rust
pub enum PipelinePhase {
    Idle,
    Rendering,
    WaitingForFlip,
}

pub struct OutputPipeline {
    phase: PipelinePhase,
    in_flight: Option<InFlightFrame>,
    pending: Option<PreparedFrame>,
}
```

Key invariant:
- The clock decides when a frame is due.
- The per-scanout-timeline scheduler runtime decides whether the targeted frame should start now.
- The pipeline decides whether a started frame can actually be submitted and remains the only owner of in-flight truth.
- No timing heuristics live inside the pipeline.

### 4. `PresentationSubsystem`
New responsibility: authoritative presentation bookkeeping and protocol reporting.

Owns:
- submitted-frame to presented/discarded feedback mapping
- output-local sequence and timestamp normalization internally
- per-surface monotonic sequence handling
- `wp_presentation` object dispatch and shared Wayland-object plumbing

### 5. `complete_frame_for_timeline()`
New responsibility: one ordered output-local completion choke point.

This path owns the ordered handling of one flip/present outcome for one scanout timeline:
1. advance `OutputPipeline`
2. finalize or discard presentation feedback
3. sanitize timestamp and sequence data
4. feed the present outcome into `FrameClock`
5. compute and arm the next wakeup through `OutputScheduler`

This is the closest analogue to Weston’s `weston_output_finish_frame()` style discipline and exists to keep edge-case recovery from fragmenting across multiple modules.

## Scheduling Design

### Core principles
- Treat every output as an independent presentation timeline.
- Make all render wakeups come from frame-clock decisions or flip-complete feedback, never ad hoc direct redispatch from damage paths.
- Keep “when should we try to render” separate from “can we currently submit”.
- Treat presentation timestamps as the source of truth for future scheduling corrections.
- Make mixed refresh an ordinary case, not a special feature.

### Baseline operating modes
- `Fixed`: nominal periodic scheduling using output mode refresh.
- `Variable`: VRR-aware scheduling within the allowed output timing range.
- `Passive`: externally paced scheduling for future non-DRM or delegated timing paths.

The clean frame scheduling logic should be fully usable in `Fixed` mode before `Variable` mode is introduced. That keeps the rewrite grounded and prevents VRR from distorting the primary architecture.

## Concrete Ownership

### `FrameClock`
Owns only timing policy and “should this output try to produce another frame”.

Must own:
- normalized pending-work state and timing hints aggregated from damage, animation, input, protocol, and explicit wakeups
- output timing mode and nominal refresh data
- measured present history and budget estimation
- explicit deadlines:
  - `target_present`
  - `latest_render_start`
  - `latest_submit_or_commit`
- VRR capability, enable state, and allowed interval range
- miss accounting
- policy knobs such as safety margins and deadline strategy
- scheduling decisions derived from the above timing state

Must not own:
- GL objects
- framebuffer/buffer rotation
- in-flight KMS submission state
- direct scanout decisions beyond exposing timing hints
- protocol objects directly
- timerfd ownership or runtime dispatch plumbing

### `OutputPipeline`
Owns only render/submit/flip mechanics for one output.

Must own:
- pipeline phase
- prepared frame awaiting submit if any
- in-flight frame identity and associated release bookkeeping
- cursor plane / direct scanout submission result handling
- framebuffer rotation and buffer age state
- sole truth for “blocked waiting for flip / present completion”

Must not own:
- repaint deadlines
- VRR policy
- animation cadence
- protocol refresh reporting logic

### `RenderPlanner`
Owns frame construction and submission inputs.

Must own:
- scene snapshot selection for one output
- damage computation inputs
- direct scanout candidate selection
- cursor plane candidate selection
- prepared frame packaging for pipeline submission

Must not own:
- wakeup timing
- flip completion logic
- protocol presentation semantics

### `OutputScheduler`
Owns only the live per-scanout-timeline scheduler loop around `FrameClock`.

Must own:
- one `TimerFd`
- timer arm/disarm logic for that output
- model action dispatch for local wakeups and retry-after-present flows
- thin orchestration around `FrameClock` decisions
- tearing / immediate-present permission as an input forwarded into the clock when allowed

Must not own:
- DRM submission state
- render planning details
- timing truth beyond what is already owned by `FrameClock`

### `PresentationSubsystem`
Owns presentation bookkeeping and protocol dispatch.

Must own:
- submitted-frame to presented/discarded feedback mapping
- output-local presentation state internally
- `wp_presentation` object dispatch
- protocol-side cross-output monotonicity glue

Must not own:
- frame scheduling policy
- scheduler policy
- in-flight submission state

### Scheduler identity
The scheduler key is not an abstract `wl_output` or logical output object. It is the scanout/present timeline that:
- receives present events
- owns one in-flight commit path
- corresponds to one independently paced presentation stream

This is the unit that owns one `FrameClock`, one `OutputScheduler`, and one `OutputPipeline`.

### Integration with existing `io_uring` models
The new scheduler should be implemented as first-class models in the existing runner architecture, not as ad hoc objects hidden inside DRM code.

Recommended mapping:
- one per-scanout-timeline `OutputScheduler`
- one retained per-scanout-timeline `OutputPipeline` owned by the existing DRM/output model layer
- one `PresentationSubsystem` with output-local state internally

Recommended async primitives:
- use `TimerFd` plus `IoUringAction::Read` for each `OutputScheduler`, matching the current timer style
- keep DRM fd readiness and flip-complete dispatch in the existing io_uring-driven flow
- continue using redispatch through model actions rather than invoking render work directly from low-level callbacks

This keeps the rewrite native to the codebase and avoids architectural drift away from the current executor model.

## Concrete Rust Interfaces

These are the interfaces I would aim for so the architecture is explicit in code and testable without DRM side effects.

### `FrameClock` API

```rust
pub enum FrameClockMode {
    Fixed,
    Variable,
    Passive,
}

pub enum RequestFrameReason {
    Damage,
    Animation,
    Input,
    SurfaceCommit,
    ModeChange,
    RetryAfterPresent,
    Explicit,
}

pub struct ClockTarget {
    pub target_present_time: Option<Instant>,
    pub latest_render_start: Instant,
    pub latest_submit_or_commit: Instant,
    pub mode: FrameClockMode,
}

pub struct PresentSample {
    pub present_time: Instant,
    pub sequence: u64,
    pub flags: PresentFlags,
}

impl FrameClock {
    pub fn request_frame(&mut self, reason: RequestFrameReason);
    pub fn update_mode(&mut self, mode: FrameClockMode, nominal_refresh_millihz: u32);
    pub fn update_vrr_state(&mut self, vrr: Option<VrrRange>, enabled: bool);
    pub fn update_timing_hints(&mut self, hints: TimingHints);
    pub fn notify_presented(&mut self, sample: PresentSample);
    pub fn next_deadline(&self) -> Option<Instant>;
    pub fn decide(&mut self, now: Instant) -> ClockDecision;
}
```

### `OutputPipeline` API

```rust
pub enum PipelinePhase {
    Idle,
    Rendering,
    WaitingForFlip,
}

pub enum SubmitResult {
    Submitted(InFlightFrameId),
    NoDamage,
    Failed(SubmitError),
}

impl OutputPipeline {
    pub fn can_begin_render(&self) -> bool;
    pub fn begin_render(&mut self) -> bool;
    pub fn submit_prepared(&mut self, frame: PreparedFrame) -> SubmitResult;
    pub fn notify_flip_complete(&mut self, event: FlipCompleteEvent) -> CompletedFrame;
    pub fn mark_render_failed(&mut self);
    pub fn phase(&self) -> PipelinePhase;
}
```

### `OutputScheduler` API

```rust
pub struct OutputScheduler {
    timeline_id: OutputTimelineId,
    clock: FrameClock,
    timer_fd: TimerFd,
    read_op_id: Option<RingId>,
}

impl OutputScheduler {
    pub fn request_frame(&mut self, reason: RequestFrameReason, dispatcher: &mut Dispatcher);
    pub fn arm_from_clock(&mut self, dispatcher: &mut Dispatcher);
    pub fn on_timer_fired(&mut self, now: Instant) -> ClockDecision;
    pub fn on_frame_completed(&mut self, outcome: FrameCompletionOutcome, dispatcher: &mut Dispatcher);
}
```

```rust
pub struct ClockDecision {
    pub target_present: Option<Instant>,
    pub latest_render_start: Instant,
    pub latest_submit_or_commit: Instant,
    pub disposition: ClockDisposition,
}

pub enum ClockDisposition {
    RenderNow,
    WaitUntil(Instant),
    MissedTarget,
    Skip,
}
```

### Model/action shape

The implementation should fit the current `Model` pattern, for example:

```rust
pub enum OutputSchedulerAction {
    Start,
    RequestFrame { reason: RequestFrameReason },
    Arm,
    FrameCompleted(FrameCompletionOutcome),
    ModeUpdated(OutputTimingInfo),
    SessionChanged { active: bool },
    Fired,
    Failed { error: std::io::Error },
    Stop,
}
```

This keeps wakeups, failure handling, and redispatch behavior explicit and consistent with the rest of the compositor.

### `PresentationSubsystem` API

```rust
impl PresentationSubsystem {
    pub fn register_submission(&mut self, timeline: OutputTimelineId, submission: SubmissionRecord);
    pub fn complete(&mut self, timeline: OutputTimelineId, event: PresentEvent) -> PresentedSubmission;
    pub fn discard_timeline(&mut self, timeline: OutputTimelineId) -> Vec<DiscardedFeedback>;
    pub fn dispatch_presented(&mut self, presented: &PresentedSubmission);
    pub fn dispatch_discarded(&mut self, discarded: &[DiscardedFeedback]);
}
```

### `complete_frame_for_timeline()` contract

```rust
pub fn complete_frame_for_timeline(
    pipeline: &mut OutputPipeline,
    presentation: &mut PresentationSubsystem,
    clock: &mut FrameClock,
    outcome: FrameCompletionOutcome,
) -> CompletedFrameStep;
```

This function or equivalent path is the single output-local completion choke point.

## State Machines

### `FrameClock` state model

The clock should have an explicit state model, even if implemented with compact fields.

```mermaid
stateDiagram-v2
    [*] --> Idle
    Idle --> Armed: requestFrame
    Armed --> Due: deadlineReached
    Due --> Armed: renderDeferred
    Due --> Idle: noWork
```

Interpretation:
- `Idle`: no pending work, no deadline armed
- `Armed`: pending work exists, deadline computed
- `Due`: eligible to render now

Important constraint:
- `FrameClock` does not own “a frame is currently in flight” state
- once a target/deadline is handed to the per-scanout-timeline scheduler runtime, the pipeline becomes the sole owner of blocked/in-flight truth

### `OutputPipeline` state model

```mermaid
stateDiagram-v2
    [*] --> Idle
    Idle --> Rendering: beginRender
    Rendering --> WaitingForFlip: submitSuccess
    Rendering --> Idle: noDamageOrRenderFailed
    WaitingForFlip --> Idle: flipCompleteNoPending
    WaitingForFlip --> Rendering: flipCompleteAndPendingWork
```

Interpretation:
- `Idle`: no render active, no submitted frame in flight
- `Rendering`: frame content is being built/rendered
- `WaitingForFlip`: commit accepted, waiting for flip/present completion

The key separation is that the clock may want a frame while the pipeline remains in `WaitingForFlip`; this should only set pending reasons and targets, not create a second in-flight state in the clock itself.

## Runtime Data Placement

To avoid recreating the current entanglement, place runtime state explicitly:

- `State.outputs` in [/home/sebastien/travaux/my_wayland/src/state.rs](/home/sebastien/travaux/my_wayland/src/state.rs)
  - topology, modes, logical output mapping, persistent output metadata
- `State.frame_scheduler` or equivalent new store
  - immutable `FrameClockStateSnapshot` data only, for inspection/debugging/tests
  - optional scheduler metrics store
- `State.drm`
  - backend resources and KMS objects
  - `HashMap<crtc_id, OutputPipeline>`
  - render buffers and submit machinery
- `PresentationSubsystem`
  - presentation bookkeeping with output-local state internally
  - protocol dispatch helper only, not another mutable scheduler truth

The intent is that these stores are still driven by the current runner/model system:
- per-scanout-timeline scheduler timer readiness via io_uring
- DRM event readiness via io_uring
- all transitions expressed as model actions dispatched through `Dispatcher`

## Client Pacing And Output Ownership

### `wl_surface.frame` policy
For the scheduler extraction, freeze current `wl_surface.frame` behavior behind one explicit compatibility contract.

Chosen policy:
- `wl_surface.frame` completion continues to happen when the compositor has accepted the frame for submission, not when the frame is actually presented
- `wp_presentation` remains the source of truth for actual presentation timing
- the scheduler uses flip/present timing, not `wl_surface.frame`, for deadline correction

Rationale:
- preserves current client throttling behavior during the scheduling rewrite
- isolates timing-architecture changes from callback-semantics changes
- avoids mixing “scheduler correctness” work with “client pacing policy” work in the same rewrite

Any policy change to callback ownership or sequence synthesis should happen in a follow-up phase after the new scheduler/presentation path is stable.

### Primary output policy for surfaces
Every visible surface must have one authoritative output for frame callbacks and presentation sequencing.

Compatibility policy during extraction:
- choose the output with the largest visible area of the surface as primary
- tie-break using the previous primary output when still visible
- final tie-break using the lowest stable output id

Effects:
- `wl_surface.frame` is emitted based on the primary output only
- `wp_presentation` sequence monotonicity is preserved when a surface moves between outputs
- surfaces visible on multiple outputs do not get duplicate frame callbacks from non-primary outputs

### Cross-output presentation sequence policy
Preserve a stable monotonic sequence contract during extraction:
- keep a compositor-side monotonic presentation sequence per surface
- when remaining on the same output, advance by hardware sequence delta when valid
- when moving to a different output, advance by at least one and preserve monotonicity
- invalid hardware sequences fall back to monotonic synthetic advancement

## Edge Cases And Recovery

### Startup bootstrap
- before the first valid present sample, `FrameClock` operates in bootstrap mode
- first frame request on an enabled output renders immediately
- subsequent deadlines in bootstrap mode are derived from nominal mode refresh
- if the backend requires coordinated first commit or modeset behavior across outputs, bootstrap explicitly allows a one-time synchronized startup path before normal per-scanout-timeline independence takes over

### Invalid or missing present timestamps
- mark the sample invalid
- keep the pipeline progressing
- use `Instant::now()` plus nominal refresh as fallback timing input
- do not let invalid hardware timestamps stall or poison the scheduler

### Hotplug / output enable / disable
- on output creation: start a new `OutputScheduler` in bootstrap mode
- on output disable or disconnect: stop that model, disarm its timerfd, discard pending presentation feedbacks
- on re-enable: recreate or reset the model and force one bootstrap frame if the output is dirty

### Modeset / mode refresh change
- reset learned timing history and render-budget estimates
- keep pending frame reasons
- recompute deadlines from the new nominal mode immediately

### Session inactive / active and DPMS
- while inactive or DPMS-off: disarm the timerfd and suppress new scheduled renders
- retain enough pending state to resume cleanly
- on resume: reset timing history, clear invalid in-flight assumptions, and bootstrap the next required frame

### Flip timeout / missing completion
- add an explicit flip-timeout/watchdog path in the pipeline layer
- if a submitted frame does not complete in time, transition out of `WaitingForFlip` safely, discard affected presentation feedbacks, and re-bootstrap the output clock
- timeout recovery must not deadlock the output scheduler

### Tearing / immediate-present policy
- treat tearing / async present / immediate-present permission as an explicit scheduler input
- when allowed, `FrameClock` may bypass ordinary deadline waiting and force immediate `RenderNow`
- this policy must remain outside `OutputPipeline`; the pipeline only reports submit results and presentation outcomes

## Scheduling Inputs And Content Policy

### Narrow timing hints first
The scheduler should not begin with a broad semantic taxonomy.

Start with narrower timing-oriented hints:
- `wants_low_latency: bool`
- `min_next_present: Option<Instant>`
- `max_next_present: Option<Instant>`
- `cadence_hint: Option<Duration>`

Ownership:
- computed near the frame-request path from scene/state signals
- passed into the per-scanout-timeline scheduler runtime as advisory timing hints
- kept narrow so policy remains timing-driven rather than reason-taxonomy-driven

Interactions:
- fullscreen direct scanout content may set `cadence_hint` or a tighter `max_next_present`
- interactive pointer/key-driven updates may set `wants_low_latency`
- static scenes may leave wide scheduling slack

### Adaptive render budget
Budget estimation should be concrete from the start and owned by explicit measurement ingestion inside `FrameClock`, not inferred implicitly elsewhere.

Track at least these timing components per output:
- scene/build time on CPU
- GPU render completion or explicit fence readiness time
- submit-to-flip latency
- safety margin including vblank lead time

Keep separate histories for:
- composited frames
- direct-scanout frames

Use a Mutter-like dual-window approach:
- short-term rolling max for recent spikes
- long-term rolling max for stable upper bound

`FrameClock` ingests these measurements and uses them to derive:
- `target_present`
- `latest_render_start`
- `latest_submit_or_commit`

This explicit deadline conversion is part of the scheduling contract, not an implementation detail hidden in DRM paths.

## File-By-File Migration Map

### First extraction pass from [/home/sebastien/travaux/my_wayland/src/drm.rs](/home/sebastien/travaux/my_wayland/src/drm.rs)

Move into `src/drm/output_pipeline.rs`:
- `DrmOutput::request_frame`
- `DrmOutput::begin_render`
- `DrmOutput::mark_render_failed`
- `DrmOutput::mark_frame_idle`
- `DrmOutput::mark_frame_submitted`
- `DrmOutput::finish_page_flip`
- in-flight frame structs and buffer rotation helpers

Move into output-local presentation timeline and shared protocol modules:
- `dispatch_presentation_feedback_presented`
- `dispatch_presentation_feedback_discarded`
- `presentation_refresh_interval_ns`
- `refresh_interval_ns_for_output`
- timestamp/sequence sanitization helpers used only for presentation reporting

Move into `src/drm/render_planner.rs`:
- `collect_output_render_plan`
- `build_frame_plan`
- scene/damage aggregation helpers
- direct scanout candidate assembly that is currently mixed with scheduling

Move into `src/scheduler/output_scheduler.rs`:
- per-scanout-timeline timerfd ownership
- io_uring read-arm/read-complete logic for the output scheduler timer
- per-scanout-timeline scheduler wakeup handling
- the output-local completion entrypoint that feeds `FrameClock` after pipeline/presentation completion

### Second pass from scheduling call sites

Update [/home/sebastien/travaux/my_wayland/src/wayland_objects/wl_surface.rs](/home/sebastien/travaux/my_wayland/src/wayland_objects/wl_surface.rs):
- keep geometry/output selection helpers
- replace direct `schedule_output` intent with “request frame on output clock”

Update input-triggered paths such as:
- [/home/sebastien/travaux/my_wayland/src/input/grab.rs](/home/sebastien/travaux/my_wayland/src/input/grab.rs)
- [/home/sebastien/travaux/my_wayland/src/input/focus.rs](/home/sebastien/travaux/my_wayland/src/input/focus.rs)

These should keep deciding *which outputs* are affected, but should stop directly implying *render immediately*.

### Animation migration

Current behavior:
- window animation progression is paced by a fixed `16 ms` timer
- cursor animation has a per-output delay field mixed into DRM logic

Target behavior:
- animation system exposes “next desired visual update” per output or per damaged region
- `FrameClock` turns that into deadlines using output timing mode
- animation timers become scheduler inputs, not render drivers

## Execution Order

If implemented, the rewrite should happen in this order:

1. Extract `OutputPipeline` with behavior unchanged.
2. Extract output-local presentation bookkeeping and shared presentation protocol dispatch with behavior unchanged.
3. Extract `RenderPlanner` with behavior unchanged.
4. Define model/action boundaries for per-scanout-timeline `OutputScheduler` instances using the existing `Dispatcher` and `IoUringAction` flow.
5. Make `OutputScheduler` own private timing history, explicit deadline conversion, and admission logic, and make `OutputPipeline` the sole owner of in-flight truth.
6. Freeze `wl_surface.frame`, primary-output ownership, and cross-output sequence behavior behind one compatibility contract during extraction.
7. Add a `FrameClock` in `Fixed` mode but keep current direct wakeup flow.
9. Move wakeups onto per-scanout-timeline `OutputScheduler` timerfds.
9. Migrate animation pacing onto frame-clock deadlines.
10. Add edge-case handling for bootstrap, hotplug, modeset, suspend/resume, and flip timeout.
11. Add `Variable` mode and VRR policy.
12. Tune adaptive render-budget estimation and deadline conversion.

This order ensures the biggest architectural cleanup happens before the hardest timing-policy work.

## Acceptance Criteria Per Subsystem

### `FrameClock`
- no direct DRM access
- deterministic fixed-mode deadline tests
- explicit `Fixed` and `Variable` modes
- pending reasons can be coalesced without losing wakeups
- no ownership of in-flight flip/present state
- single owner of timing history, budget estimation, deadline derivation, and miss accounting

### `OutputPipeline`
- one-flip-in-flight invariant preserved
- no deadline logic remains inside pipeline code
- submit failures do not corrupt in-flight accounting
- sole owner of blocked-by-flip truth

### `OutputScheduler`
- each output owns its own timerfd wakeup in the common path
- mixed-refresh outputs are naturally independent
- wakeup is implemented with the existing timerfd + io_uring model path, not a separate async runtime
- timer arm/disarm behavior remains local to the owning output model
- remains a thin runtime shell rather than a second timing authority

### `PresentationSubsystem`
- presentation history remains output-local internally
- shared protocol dispatch does not become a second timing authority
- presentation reporting remains correct if outputs change mode or a surface moves outputs
- frame completion ordering flows through one output-local completion path

## VRR Design

### Policy model
Treat VRR as one scheduler mode, not just a DRM bit and not a separate subsystem.

For each output, the clock should know:
- whether the connector supports VRR
- whether the current mode/output configuration allows it
- whether the current content policy wants it enabled
- min and max refresh interval bounds

Proposed rules:
- `Fixed` mode: target presentation is aligned to the nominal refresh period.
- `Variable` mode: target presentation is chosen within the allowed interval window, based on damage arrival, interactive latency needs, and animation cadence.
- `Passive` mode: external timing source controls the next update, useful for future non-DRM or screencast paths.

### Timing-hint policy
Do not bury VRR enablement in low-level submit code. Start with narrow timing-oriented hints instead of a broad semantic taxonomy:
- `wants_low_latency: bool`
- `min_next_present: Option<Instant>`
- `max_next_present: Option<Instant>`
- `cadence_hint: Option<Duration>`

External call sites may still use a very small request-reason enum for ergonomics, but `FrameClock` should normalize that immediately into pending-work state plus these timing hints and constraints.

### Protocol behavior
Mirror Mutter’s semantics:
- when VRR is active, `wp_presentation` refresh reporting must respect protocol rules and may need to report `0` for older versions
- presentation timestamps remain the source of truth for actual cadence
- `wl_output` continues to advertise nominal mode refresh, not real-time VRR fluctuations

## Module Layout
I recommend splitting [/home/sebastien/travaux/my_wayland/src/drm.rs](/home/sebastien/travaux/my_wayland/src/drm.rs) into a new subtree such as:
- [/home/sebastien/travaux/my_wayland/src/scheduler/mod.rs](/home/sebastien/travaux/my_wayland/src/scheduler/mod.rs)
- [/home/sebastien/travaux/my_wayland/src/scheduler/frame_clock.rs](/home/sebastien/travaux/my_wayland/src/scheduler/frame_clock.rs)
- [/home/sebastien/travaux/my_wayland/src/scheduler/output_scheduler.rs](/home/sebastien/travaux/my_wayland/src/scheduler/output_scheduler.rs)
- [/home/sebastien/travaux/my_wayland/src/scheduler/presentation.rs](/home/sebastien/travaux/my_wayland/src/scheduler/presentation.rs)
- [/home/sebastien/travaux/my_wayland/src/scheduler/completion.rs](/home/sebastien/travaux/my_wayland/src/scheduler/completion.rs)
- [/home/sebastien/travaux/my_wayland/src/drm/output_pipeline.rs](/home/sebastien/travaux/my_wayland/src/drm/output_pipeline.rs)
- [/home/sebastien/travaux/my_wayland/src/drm/render_planner.rs](/home/sebastien/travaux/my_wayland/src/drm/render_planner.rs)
- [/home/sebastien/travaux/my_wayland/src/drm/kms_submit.rs](/home/sebastien/travaux/my_wayland/src/drm/kms_submit.rs)

Keep [/home/sebastien/travaux/my_wayland/src/state.rs](/home/sebastien/travaux/my_wayland/src/state.rs) focused on output topology/mode/config data, not per-frame runtime scheduling internals.

## Data Flow

### Frame request path
1. Damage, input, or animation marks an output as needing attention.
2. The owning `OutputScheduler` forwards the request into `FrameClock`, which normalizes it into pending-work state and timing hints.
3. That `OutputScheduler` arms or re-arms its own timerfd from the clock deadline.
4. When the timer fires, the scheduler asks `FrameClock` for the current timing decision.
5. If the decision is `RenderNow`, the existing DRM/output orchestration path invokes `RenderPlanner`.
6. `OutputPipeline` then submits the prepared frame if the phase allows.

### Present path
1. DRM flip completion arrives.
2. `complete_frame_for_timeline()` runs as the one ordered completion choke point for that scanout timeline.
3. It advances `OutputPipeline`, finalizes presentation feedback, normalizes timestamp/sequence data, and feeds the sample into `FrameClock`.
4. `OutputScheduler` re-arms or disarms its timerfd according to the new clock state.

## Migration Strategy

### Phase 1: Carve out boundaries without changing behavior
- Extract the existing `DrmOutput` frame state transitions into `OutputPipeline` while preserving current semantics.
- Extract presentation feedback helpers into `PresentationSubsystem` without changing reporting behavior.
- Keep current immediate scheduling behavior during this phase.

### Phase 2: Introduce `FrameClock` in fixed mode only
- Populate the clock from `OutputMode.refresh_millihz` and flip-complete timestamps.
- Compute `target_present`, `latest_render_start`, and `latest_submit_or_commit` in fixed mode.
- Route current `ScheduleFrame` requests through the clock rather than directly to render.
- Replace the hard-coded window animation `16 ms` reschedule with deadline queries from the output clocks.

### Phase 3: Add per-scanout-timeline `OutputScheduler`
- Move output wakeups onto one timerfd per scanout-timeline model.
- Stop direct render redispatch from arbitrary damage paths.
- Make `RenderFrame` execution contingent on `FrameClock` decisions surfaced through the thin runtime shell.

### Phase 4: Add `complete_frame_for_timeline()`
- Introduce one ordered output-local completion choke point.
- Make pipeline transition, presentation finalization, timestamp normalization, clock update, and next wakeup happen through that single path.

### Phase 5: Add VRR mode and policy
- Introduce explicit `Fixed` and `Variable` clock modes.
- Add connector/output VRR capabilities and current enable state.
- Define a scheduler policy for when VRR should be used versus fixed cadence.
- Add the narrow submit-time handshake that applies chosen VRR state to KMS.
- Update protocol reporting for VRR-aware presentation feedback.

### Phase 6: Improve estimation and adaptive pacing
- Replace static render budget assumptions with measured rolling estimates.
- Track render-to-submit and submit-to-present timing.
- Add safeguards for invalid timestamps and missed deadlines.

## Current Code To Rehome
These areas of [/home/sebastien/travaux/my_wayland/src/drm.rs](/home/sebastien/travaux/my_wayland/src/drm.rs) should move first:
- `DrmOutput` frame state and in-flight submission tracking
- `DrmOutputModel::schedule_frame`, `render_frame`, `handle_flip_complete`
- cursor/window animation timers and their scheduling hooks
- presentation refresh calculation and feedback dispatch
- flip-complete bookkeeping and reschedule logic

These paths in [/home/sebastien/travaux/my_wayland/src/wayland_objects/wl_surface.rs](/home/sebastien/travaux/my_wayland/src/wayland_objects/wl_surface.rs) should become clock-facing instead of directly render-facing:
- `schedule_output`
- `schedule_outputs`
- geometry-driven output scheduling helpers

## Testing and Instrumentation
Add focused tests around the new architecture instead of broad integration-only coverage.

### Scheduler tests
- fixed 60 Hz output computes stable repaint deadlines
- mixed 60 Hz and 144 Hz outputs produce independent deadlines
- variable mode keeps presentation targets within allowed VRR bounds
- missed frame samples widen budgets without deadlocking scheduling

### Pipeline tests
- one flip in flight invariant is preserved
- damage arriving during `WaitingForFlip` requests another frame but does not double-submit
- direct scanout fallback preserves present accounting

### Protocol tests
- `wl_output` still reports nominal refresh correctly
- `wp_presentation` refresh is `0` where required for VRR protocol semantics
- cross-output presentation sequence remains monotonic when surfaces move outputs

### Runtime instrumentation
Add per-output debug counters/logging for:
- scheduler mode
- predicted present time
- actual present time
- repaint deadline miss amount
- render budget estimate
- VRR enabled/disabled transitions

## Comparison Targets
Use these upstream designs as reference points during implementation:
- Mutter: per-output frame clock modes and VRR-aware present semantics
- Weston: explicit present/repaint targets and recovery behavior around invalid timing paths

Use them to validate architecture choices, not to copy subsystem-specific details like Clutter or libweston internals.

## Risks And Mitigations
- `drm.rs` is currently highly entangled: mitigate by extracting the pipeline first and leaving behavior unchanged before changing timing policy.
- VRR can leak into too many layers: mitigate by confining VRR policy to `FrameClock` plus output capability/config plumbing.
- Client pacing regressions are easy to introduce: mitigate by separating `wp_presentation` truth from `wl_surface.frame` policy and adding targeted tests before changing callback timing semantics.
- Mixed-refresh outputs can accidentally collapse into one rate: mitigate by making per-scanout-timeline clocks the only source of deadlines and forbidding global fixed-period timers for render pacing.

## Red Lines And Review Checks

These are the implementation guardrails for keeping the rewrite clean. If a phase violates these, the architecture is drifting and should be corrected before proceeding.

### Red lines
- Do not reintroduce direct damage-site `ScheduleFrame -> RenderFrame` shortcuts that bypass the `OutputScheduler`.
- Do not let `FrameClock` read DRM/KMS objects, framebuffer state, or protocol resources directly.
- Do not let `OutputPipeline` compute repaint deadlines, VRR policy, or animation cadence.
- Do not let output presentation timelines or shared presentation protocol helpers become a second scheduler.
- Do not let `OutputScheduler` accumulate timing heuristics that belong in `FrameClock`.
- Do not add a second async runtime, custom polling loop, or side-channel timer system outside `Model` / `Dispatcher` / `IoUringAction`.
- Do not reintroduce fixed global animation pacing such as a hard-coded `16 ms` render driver.
- Do not emit `wl_surface.frame` from multiple outputs for the same visible surface state.
- Do not spread VRR enable/disable heuristics across unrelated modules; keep them centralized in frame-clock policy plus output capability/config plumbing.

### Architectural smells
- An `OutputScheduler` patch needs to inspect render buffers or KMS plane state to make timing decisions.
- A timing or budget policy change requires editing `OutputScheduler` instead of `FrameClock`.
- An `OutputPipeline` patch starts depending on request reasons, output policy classification, or timing-hint interpretation.
- Presentation protocol changes require editing render-planning code.
- New scheduler timers appear outside the per-scanout-timeline frame-clock models.
- Hotplug, DPMS, or suspend/resume handling is implemented by ad hoc resets in multiple modules instead of one explicit recovery path.
- A surface visible on two outputs can receive duplicate frame callbacks or inconsistent presentation sequencing.
- Direct scanout fallback requires scheduler logic to special-case buffer ownership details rather than consuming a clean submit result.

### Invariants to preserve in every phase
- One scanout/present timeline, one owning `OutputScheduler`, one local timerfd.
- One submitted frame in flight per output pipeline unless a future architecture change explicitly broadens this.
- `wl_surface.frame` stays submit-oriented until a later dedicated pacing-policy project changes it.
- `wp_presentation` remains the authoritative source for actual presentation timing.
- Mixed-refresh outputs must remain independent in both timing state and wakeup behavior.
- Invalid timestamps or missing flip completions must degrade gracefully and never stall the output permanently.
- VRR is a mode of the frame clock, not a separate parallel scheduling system.

### Review questions for each phase
- Did this phase reduce coupling, or just move the same coupling into a new file?
- Can the timing policy now be tested without constructing DRM submission state?
- Can flip/present recovery now be tested without invoking full render planning?
- Are output wakeups still flowing only through the intended `OutputScheduler` path?
- Did this phase preserve current client pacing semantics unless the phase explicitly targeted them?
- Did this change make mixed-refresh or VRR behavior more explicit, or did it hide it behind implicit heuristics?

## Deliverable Definition
The rewrite is complete when:
- frame scheduling no longer depends on ad hoc `ScheduleFrame -> RenderFrame` redispatch from damage sites
- each output owns an explicit frame clock with at least fixed and variable modes
- DRM submission state is isolated in an output pipeline module
- VRR enablement and reporting are cleanly represented in the architecture
- each output model wakes itself from explicit deadlines rather than fixed animation timers
- behavior is validated against mixed-refresh and VRR-focused test scenarios
