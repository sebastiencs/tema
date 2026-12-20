---
name: full-animation-architecture
overview: Build a full compositor-owned visual-animation architecture for my_wayland that keeps FrameClock and OutputScheduler as the only timing authority, uses live workspace transitions, separates interactive/protocol/render visibility semantics, supports retained closing snapshots and richer retargetable animation tracks, and scales to Hyprland-style animation families without turning into a generic animation framework. Prefer replacement over coexistence: remove deprecated animation code promptly once each new slice becomes authoritative.
todos:
  - id: define-architecture-boundaries
    content: Freeze the final architecture boundaries between scheduler timing, visual-animation state, scene/render assembly, workspace transitions, and protocol visibility semantics.
    status: completed
  - id: split-visibility-semantics
    content: Replace root_surface_is_visible with explicit interactive visibility, protocol/output visibility, and render participation queries before any workspace-transition rendering changes.
    status: completed
  - id: add-visual-module
    content: Introduce a dedicated visual-animation module that owns progress sampling, visual state resolution, lifecycle animations, workspace-group transitions, and scheduler integration hooks.
    status: completed
  - id: migrate-window-visuals
    content: Replace the current narrow focus-only window animation state with a compositional window visual model derived at sample time.
    status: completed
  - id: integrate-live-workspace-transitions
    content: Implement live WorkspaceGroupTransition rendering so outgoing and incoming workspaces can both participate visually while preserving clean interaction semantics.
    status: completed
  - id: define-close-ownership
    content: Add explicit close-animation ownership through retained closing snapshots, with explicit skips when capture is unsupported, instead of relying on ad hoc unmap-time exceptions.
    status: completed
  - id: align-damage-and-caches
    content: Keep any previous-frame damage or bounds history output-local and integrate animation invalidation with the existing output pipeline caches.
    status: completed
  - id: clean-legacy-animation-path
    content: Remove the old WindowAnimationValues, WindowAnimationState, advance_window_visual_animations, window_animation_target_values, and WindowAnimationManager naming as soon as each new slice becomes authoritative, rather than letting legacy and new models coexist for long.
    status: completed
isProject: false
---

# Full Animation Architecture

## Goal
Implement a full animation architecture for `my_wayland` that is:

- compositor-owned rather than toolkit-owned
- expressive enough to support window open/close, focus fades, and live workspace transitions
- compatible with the current `FrameClock` and `OutputScheduler` rewrite
- explicit about visibility and protocol semantics
- extensible toward richer Hyprland-style animation families later
- not over-engineered into a generic animation framework before the compositor actually needs one

This plan explicitly chooses **live workspace transitions**, not snapshot-based workspace transitions.

## Architecture Position
The cleanest full architecture for this codebase is a hybrid of:

- **Hyprland’s ownership discipline**
  - windows and workspaces own animation-relevant state
  - animation is a first-class compositor concern
- **Weston’s explicit transition object style**
  - transitions are explicit and have a clear lifecycle
- **the current `my_wayland` scheduler rewrite**
  - `FrameClock`, `OutputScheduler`, and completion remain the only timing authority

It should **not** copy:

- Mutter’s plugin and actor-stack complexity
- Hyprland’s fully generalized animated-variable/config tree on day one
- a toolkit-style assumption that render primitives alone are the animation architecture

## Non-Goals
This plan does **not** attempt to build:

- a generic user-scriptable animation DSL
- a full Hyprland-compatible config surface immediately
- snapshot-based workspace switching in v1
- a second timing runtime outside `FrameClock` and `OutputScheduler`

## External Findings
### Hyprland
Useful ideas to borrow:

- animation is compositor-owned, not bolted on at the edges
- windows and workspaces are explicit animation owners
- animation engine and choreography/policy are separate concerns

Useful ideas to avoid over-copying:

- a large animated-variable ecosystem before the compositor needs it
- a very broad policy/config surface as the starting point

Primary references:

- [`/home/sebastien/github/Hyprland/src/managers/animation/AnimationManager.cpp`](/home/sebastien/github/Hyprland/src/managers/animation/AnimationManager.cpp)
- [`/home/sebastien/github/Hyprland/src/managers/animation/DesktopAnimationManager.cpp`](/home/sebastien/github/Hyprland/src/managers/animation/DesktopAnimationManager.cpp)
- [`/home/sebastien/github/Hyprland/src/helpers/AnimatedVariable.hpp`](/home/sebastien/github/Hyprland/src/helpers/AnimatedVariable.hpp)
- [`/home/sebastien/github/Hyprland/src/config/shared/animation/AnimationTree.cpp`](/home/sebastien/github/Hyprland/src/config/shared/animation/AnimationTree.cpp)

### Weston
Useful ideas to borrow:

- explicit transition objects are clean
- output repaint / output-local timing integration is a good fit
- shell effects can be full-featured without a giant framework

Primary references:

- [`/home/sebastien/github/weston/libweston/animation.c`](/home/sebastien/github/weston/libweston/animation.c)
- [`/home/sebastien/github/weston/libweston/compositor.c`](/home/sebastien/github/weston/libweston/compositor.c)
- [`/home/sebastien/github/weston/desktop-shell/shell.c`](/home/sebastien/github/weston/desktop-shell/shell.c)

### Mutter
Useful ideas to borrow:

- compositor lifecycle and animation policy should be clearly separated
- animation completion should feed back into object lifecycle explicitly

Ideas not to copy directly:

- plugin architecture
- Clutter actor model

Primary references:

- [`/home/sebastien/github/mutter/src/compositor/meta-window-actor.c`](/home/sebastien/github/mutter/src/compositor/meta-window-actor.c)
- [`/home/sebastien/github/mutter/src/compositor/plugins/default.c`](/home/sebastien/github/mutter/src/compositor/plugins/default.c)

### wlroots / Smithay / Sway
Main lesson:

- scene/render libraries expose primitives
- the compositor owns animation policy, timing requests, and animated state

Primary references:

- [`/home/sebastien/github/wlroots/include/wlr/types/wlr_scene.h`](/home/sebastien/github/wlroots/include/wlr/types/wlr_scene.h)
- [`/home/sebastien/github/smithay/src/backend/renderer/element/mod.rs`](/home/sebastien/github/smithay/src/backend/renderer/element/mod.rs)
- [`/home/sebastien/github/sway/sway/desktop/transaction.c`](/home/sebastien/github/sway/sway/desktop/transaction.c)

## Target Architecture

```mermaid
flowchart LR
    logicalState[LogicalState]
    layoutState[WorkspaceLayout]
    visualModule[VisualAnimationModule]
    sceneAssembly[SceneAndRenderAssembly]
    visibility[VisibilityQueries]
    inputPolicy[InputAndFocusPolicy]
    protocolPolicy[WaylandProtocolPolicy]
    outputScheduler[OutputScheduler]
    frameClock[FrameClock]
    completion[CompletionPath]
    presentation[ProtocolPresentation]

    logicalState --> visibility
    logicalState --> visualModule
    layoutState --> visualModule
    visibility --> inputPolicy
    visibility --> protocolPolicy
    visibility --> sceneAssembly
    visualModule --> sceneAssembly
    sceneAssembly --> outputScheduler
    frameClock --> outputScheduler
    outputScheduler --> completion
    completion --> frameClock
    completion --> presentation
    protocolPolicy --> presentation
```

## Core Principles
### 1. Scheduler owns time
Only the scheduler stack decides output cadence.

That means:

- `FrameClock` decides deadlines, disposition, and timing mode
- `OutputScheduler` decides wakeup and dispatch
- completion feeds timing truth back into the clock
- the visual-animation system can request work, but not own cadence policy

Primary files:

- [`/home/sebastien/travaux/my_wayland/src/scheduler/frame_clock.rs`](/home/sebastien/travaux/my_wayland/src/scheduler/frame_clock.rs)
- [`/home/sebastien/travaux/my_wayland/src/scheduler/output_scheduler.rs`](/home/sebastien/travaux/my_wayland/src/scheduler/output_scheduler.rs)
- [`/home/sebastien/travaux/my_wayland/src/scheduler/completion.rs`](/home/sebastien/travaux/my_wayland/src/scheduler/completion.rs)

### 2. Layout stays authoritative
Animations do not mutate `WorkspaceLayout` or logical workspace ownership to create motion.

That means:

- no fake layout positions for animation
- no delaying logical activation just to simplify rendering
- no animation-specific hacks in tiling allocation logic

Primary file:

- [`/home/sebastien/travaux/my_wayland/src/tiling.rs`](/home/sebastien/travaux/my_wayland/src/tiling.rs)

### 3. Visual state is sampled, not authoritative
Animations change draw modifiers, not logical truth.

That means:

- geometry still comes from state/layout
- animation contributes alpha, translation, and later optional transform modifiers
- final visual state is resolved at sample time

### 4. Visibility semantics must be explicit
One boolean cannot honestly represent all of:

- focus/input participation
- protocol/output visibility
- render participation

The architecture must split these concerns before live workspace transitions.

### 5. Output-local history stays output-local
Any previous-frame or last-drawn history used for damage or animation invalidation must stay attached to output-local render state or output-local caches, not be recorded globally per window.

### 6. Presentation timing must stay explicit
Live render participation, `wl_surface.frame`, and `wp_presentation` feedback are related but not identical concerns.

That means:

- the compositor must define explicit policy for frame-done and presentation feedback during live transitions
- clients that are still composited during an outgoing transition must not accidentally fall into undefined pacing semantics
- presentation behavior should remain aligned with actual rendered/presented content rather than only logical workspace activity

### 7. Prefer replacement over coexistence
The cleanest architecture is not one where old and new animation systems coexist indefinitely behind wrappers.

That means:

- migrate behavior in vertical slices
- once a slice is proven on the new architecture, delete the deprecated path promptly
- avoid compatibility layers that preserve the old conceptual model longer than necessary
- keep short-lived shims only when they materially reduce migration risk

### 8. Tiling must not read resolved visuals
Resolved visual state exists only for drawing and animation, not for layout authority.

That means:

- tiling and allocation logic must never read resolved visual transforms to decide geometry
- input-space and logical geometry stay authoritative unless an explicit mapping layer is introduced

## Components
### 1. VisualAnimationModule
Create a dedicated module rather than stretching the current narrow animation code indefinitely.

Recommended location:

- [`/home/sebastien/travaux/my_wayland/src/render/visual_animation.rs`](/home/sebastien/travaux/my_wayland/src/render/visual_animation.rs)

or:

- [`/home/sebastien/travaux/my_wayland/src/visual_animation/mod.rs`](/home/sebastien/travaux/my_wayland/src/visual_animation/mod.rs)

Responsibilities:

- define visual state types
- sample progress from monotonic time
- resolve window and workspace visuals
- manage lifecycle of transitions and retained closing snapshots
- compute animation-driven damage requests
- request frames or scheduled animation wakeups through the scheduler

Must not own:

- presentation protocol bookkeeping
- output cadence policy
- layout truth
- protocol visibility policy

### 2. Window visual model
Use a compositional model rather than a single giant effect enum.

Recommended conceptual shape:

- `WindowVisualBase`
  - derived from logical state at sample time
  - focused/inactive style
  - dim/focus-related appearance
- `WindowLifecycleAnim`
  - `Idle`
  - `Opening`
- closing fade is not a window-lifecycle state; `RetainedClosingSnapshot` owns it
- optional focus/base-style transition state
- `ResolvedWindowVisual`
  - final sampled modifiers consumed by rendering

This avoids enum explosion such as:

- `OpeningButInactive`
- `ClosingWhileFocusChanged`
- `OpeningInsideWorkspaceTransition`

Instead, those become compositional contributions resolved at sample time.

### 3. WorkspaceGroupTransition
Workspace transitions should be anchored on `WorkspaceGroup`, not spread as idle visual state across every workspace.

Recommended shape:

- add `transition: Option<WorkspaceGroupTransition>` to `WorkspaceGroup`

Suggested fields:

- `from: WorkspaceId`
- `to: WorkspaceId`
- `started_at`
- `duration`
- `direction`
- optional mode/style later

Derived at sample time:

- outgoing workspace translation
- outgoing workspace alpha
- incoming workspace translation
- incoming workspace alpha

This matches the actual ownership model already present in:

- [`/home/sebastien/travaux/my_wayland/src/state.rs`](/home/sebastien/travaux/my_wayland/src/state.rs)

### Workspace-group scope across outputs
`WorkspaceGroupTransition` is group-scoped, not output-scoped.

Recommended v1 policy:

- one logical transition lives on the `WorkspaceGroup`
- all outputs in that group share the same transition progress and semantic state
- rendering, damage, and frame requests remain output-local
- per-output progress divergence is not part of v1

This keeps semantics coherent while still fitting the per-output scheduler and output-local damage model.

Progress rule:

- `WorkspaceGroupTransition` progress is sampled purely from time and transition state
- per-output completion or `KickOutput` paths may request renders, but must not mutably advance shared transition progress
- this avoids multi-output double-advance or divergence for a group-scoped transition

### 4. RetainedClosingSnapshot
Close animation has one owner. The compositor does not keep a detached live surface tree after unmap.

`RetainedClosingSnapshot` is that owner.

Recommended shape:

- `RetainedClosingSnapshot`

Owned by:

- the visual-animation module

Created:

- before teardown destroys the last drawable contents
- from a controlled snapshot or frozen renderable image path

Contains:

- output-agnostic or explicitly output-qualified frozen visual content
- immutable geometry and clip information needed to draw the close effect
- progress/timing state
- enough metadata to release resources deterministically

Must integrate with:

- output-local damage and render invalidation
- close-animation ownership rules
- cleanup/lifetime policy

### 5. RetargetableTrack
Do not start with a huge generic animation engine, but do not constrain the architecture to one-shot timelines either.

Recommended base primitive:

- `RetargetableTrack` with two operating modes:
  - `Timed`
  - `Driven`

Required capabilities:

- start from the current sampled value
- retarget while running
- change goal without tearing down the owning animation object
- support both timed transitions and interactive/driven progress
- expose a stable sampled value at `now`
- expose completion and interruption state

This is needed for:

- rapid focus flips
- repeated workspace switches
- swipe / cancel / reverse behavior
- later Hyprland-style in-flight retargeting behavior

Recommended use:

- `Timed` mode for focus fades, window open/close, and ordinary workspace transitions
- `Driven` mode for future gesture-controlled or externally driven transitions

This keeps the architecture clean while avoiding a redesign later when gesture-driven workspace motion arrives.

### 6. Closing ownership policy
`RetainedClosingSnapshot` is the only close-animation path.

Shipped rule:

- capture a window-local frozen image before teardown destroys the last drawable contents
- animate that texture's alpha on the visual-animation pump
- release the texture when the fade finishes
- skip the animation when capture is unsupported: no buffer, unmapped, zero close duration, inactive session, a role that is not a managed toplevel, or a surface that spans more than one DRM device

Live detached-content closing is intentionally unsupported. It is not a fallback and it is not a later phase of this architecture.

Must not require:

- delaying all teardown unconditionally just to preserve fade-out

### 7. Choreography / policy layer
The compositor needs a small layer that decides when animations start and which slot/style applies.

This layer can live inside the visual-animation module or just above it, but conceptually it is separate from interpolation.

Responsibilities:

- start opening animation on map
- start focus transition on focus change
- start closing animation on detach/unmap
- start workspace group transition on workspace switch
- choose timing/easing slot from config

This is the part most analogous to Hyprland’s `DesktopAnimationManager`, but it should remain thinner.

## Visibility Semantics
### Why split visibility
With live workspace transitions, the outgoing workspace is still drawn while logically inactive. One boolean cannot represent that safely.

### Required visibility model
Split the current `root_surface_is_visible()` semantics into:

- `root_surface_is_interactively_visible()`
  - focus
  - keyboard/pointer interaction
  - hit-testing semantics
- `root_surface_is_protocol_visible()`
  - output membership
  - configure and protocol-facing visibility behavior
  - continuity for surfaces still visually present during transition
- `root_surface_is_render_participant()`
  - whether scene/render assembly should include the root this frame

### Child-surface and shell-role rules
The visibility split must define how non-root roles follow or diverge from the root.

Recommended v1 policy:

- **subsurfaces** inherit all three visibilities from their root surface
- **xdg popups** inherit from their parent/root for interactive visibility, protocol visibility, and render participation
- **layer-shell surfaces** do not inherit from workspace-root rules by default; they remain governed by explicit output/shell policy

Why:

- subsurfaces and xdg popups are semantically attached to a root tree
- layer-shell surfaces are output/shell-scoped and should not be accidentally treated as workspace children

### Layer-shell workspace-transition policy
For v1, layer-shell surfaces should not implicitly animate with workspace transitions.

Recommended v1 policy:

- workspace transitions apply to managed workspace content
- output-scoped layer-shell surfaces remain governed by explicit output/shell policy
- if layer animations are added later, they should use their own animation family and explicit ownership rather than piggybacking on workspace transition rules

### `root_surface_workspace == None` fallback
Today, the old visibility path effectively treats `root_surface_workspace == None` as visible by default.

Phase 2 must inventory and document what this branch currently means, including cases such as:

- unmanaged roots
- teardown/destroy edges
- roots temporarily outside normal workspace ownership

Rule for migration:

- do not accidentally flip `None -> true` behavior just because visibility is being split
- preserve current behavior intentionally first, then narrow it only with explicit evidence

### Protocol rule for live transitions
Because live workspace transitions keep outgoing roots on screen, protocol/output visibility may need to remain temporarily stable for transition participants until the transition ends.

That avoids cases like:

- client receives output leave or visibility change while still being drawn
- configure/output semantics change while the surface is visibly sliding out

This is a deliberate compositor policy choice for transition coherence, not an assumption that all protocol-facing state naturally moves together forever. The broad `root_surface_is_protocol_visible()` bucket is kept for now, but may need to split further later.

### Frame callbacks and presentation policy
Live transitions also require explicit policy for compositor pacing signals:

- `wl_surface.frame` should follow actual compositor render participation rather than only logical workspace activity
- `wp_presentation` feedback should continue to reflect actual presented content
- if an outgoing surface is still rendered during transition, its frame/presentation behavior must be intentional rather than accidental

### Fullscreen and focus policy during transition
Live transitions must define how fullscreen and focus behave across the outgoing and incoming workspaces.

Recommended v1 policy:

- the incoming workspace owns interactive focus immediately
- fullscreen ordering is still respected within each workspace’s own scene ordering
- the outgoing workspace remains visually live but is not interactively authoritative
- if fullscreen state changes mid-transition, the compositor should prefer stable transition semantics over re-opening outgoing interactive authority

### Input geometry policy
For v1, pointer hit-testing, DnD, tablet tools, resize edges, and similar interaction paths should continue to use logical geometry rather than transition-transformed visual geometry.

Reason:

- users should interact with the logically active workspace immediately
- outgoing visual transforms are presentation effects, not a new input-space mapping model

### Files impacted
- [`/home/sebastien/travaux/my_wayland/src/state.rs`](/home/sebastien/travaux/my_wayland/src/state.rs)
- [`/home/sebastien/travaux/my_wayland/src/clients.rs`](/home/sebastien/travaux/my_wayland/src/clients.rs)
- [`/home/sebastien/travaux/my_wayland/src/wayland_objects/wl_surface.rs`](/home/sebastien/travaux/my_wayland/src/wayland_objects/wl_surface.rs)
- [`/home/sebastien/travaux/my_wayland/src/input/focus.rs`](/home/sebastien/travaux/my_wayland/src/input/focus.rs)

## Live Workspace Transition Design
### Decision
Workspace transitions are **live**, not snapshot-based.

That means:

- both source and destination workspaces participate in rendering during transition
- logical active workspace switches immediately
- outgoing workspace remains a render participant temporarily
- interactive visibility moves to the destination workspace immediately
- protocol visibility is handled explicitly rather than overloaded through one `visible` boolean

### Rendering model
During a workspace transition:

- scene enumeration must include the source and destination workspaces for that group
- outgoing surfaces get derived translation/alpha from `WorkspaceGroupTransition`
- incoming surfaces get derived translation/alpha from `WorkspaceGroupTransition`
- fullscreen and stacking rules must continue to be respected within each workspace’s own scene ordering

Current-model override required:

- the current active-workspace-only scene enumeration is not sufficient
- the architecture needs an explicit transition-participant enumeration path for outputs/groups
- this path decides when both source and destination workspaces are included and in what top-level ordering

Recommended v1 policy:

- incoming workspace visuals dominate outgoing workspace visuals at the top transition-composition level
- each workspace still preserves its own internal stacking/fullscreen rules
- disruptive state changes mid-transition may finish or abort the transition early in v1 instead of supporting every edge case

### Pause and resume policy
Visual transitions must define behavior when scanout/presentation stops temporarily.

Recommended v1 policy:

- when session inactivity, VT switch, DPMS, or equivalent conditions stop normal presentation, transition progression should pause by default
- hard reset or teardown paths may snap transitions to a safe terminal state when required
- transitions should not silently continue “in the background” purely on wall-clock time while no presentation is happening

### Required scene/render hooks
Primary hooks:

- [`/home/sebastien/travaux/my_wayland/src/tiling.rs`](/home/sebastien/travaux/my_wayland/src/tiling.rs)
- [`/home/sebastien/travaux/my_wayland/src/state.rs`](/home/sebastien/travaux/my_wayland/src/state.rs)
- [`/home/sebastien/travaux/my_wayland/src/wayland_objects/zwlr_layer_surface_v1.rs`](/home/sebastien/travaux/my_wayland/src/wayland_objects/zwlr_layer_surface_v1.rs)
- [`/home/sebastien/travaux/my_wayland/src/drm.rs`](/home/sebastien/travaux/my_wayland/src/drm.rs)
- [`/home/sebastien/travaux/my_wayland/src/drm/render_planner.rs`](/home/sebastien/travaux/my_wayland/src/drm/render_planner.rs)

## Window Behaviors
### Focus fade
Use the new compositional visual model to replace the current narrow focus-only path.

Behavior:

- base style derives from logical focus/inactive state
- focus transition contributes interpolated alpha or dim contribution
- resolved visual is assembled at sample time

### Window open
V1 behavior:

- fade in from alpha 0 to alpha 1
- no scale in the first implementation

Reason:

- keeps architecture clean
- avoids transform/damage complexity too early
- still gives a clear visible result

Intentional non-goal for v1:

- this is not yet Hyprland-equivalent geometry animation for map/unmap
- slide / popin / scale parity can be added later on the same architecture

### Window close
Shipped behavior:

- fade out a retained closing snapshot
- skip the fade when snapshot capture is unsupported

There is no live detached-content close path.

## What a “retained snapshot” means
For close animation, a **retained snapshot** means:

- when a window is being unmapped or destroyed, the compositor copies or renders the last visible contents of that window into an image or texture
- after the real live surface is gone, the compositor keeps animating that frozen image

Why people do this:

- the live surface may disappear too early to finish a smooth animate-out

Why it is expensive:

- texture/image ownership
- snapshot timing
- stale content
- cleanup and lifetime rules
- interaction with damage and output-local rendering

So a retained snapshot is not “just keeping the window around.” It is explicitly converting the live surface into a frozen visual asset that the compositor animates after the client-side surface is no longer driving it.

This plan **does** include retained snapshots as part of the close-animation architecture, because they are the cleanest way to make close animation ownership explicit across teardown paths without forcing all live surfaces to remain drawable until fade completes.

## Scheduler Integration
### Existing timing foundation
Timing must continue to flow through:

- [`/home/sebastien/travaux/my_wayland/src/scheduler/frame_clock.rs`](/home/sebastien/travaux/my_wayland/src/scheduler/frame_clock.rs)
- [`/home/sebastien/travaux/my_wayland/src/scheduler/output_scheduler.rs`](/home/sebastien/travaux/my_wayland/src/scheduler/output_scheduler.rs)
- [`/home/sebastien/travaux/my_wayland/src/scheduler/completion.rs`](/home/sebastien/travaux/my_wayland/src/scheduler/completion.rs)

### Integration contract
The visual-animation system may:

- sample state from monotonic time
- request immediate animation frames with `RequestFrameReason::Animation`
- request delayed wakeups through the scheduler’s animation path

It must not:

- decide refresh cadence itself
- own another timer runtime
- predict deadlines independently of `FrameClock`

### Animation pump
There must be one explicit animation pump.

Current shape already includes:

- frame completion
- output-local kick
- animation advancement
- scheduler request

The new architecture must either preserve that loop explicitly or replace it with a different single documented loop. It must not accidentally double-advance animation state.

Primary invariant:

- there must be one named function or one documented scheduler phase that is the sole place monotonic animation state advances
- output-local completion may trigger scheduling and sampling, but must not create a second mutable-advance path

## Render Integration
### Visual resolution entry point
The single best place to assemble final draw modifiers remains:

- `root_surface_visual_state`

Primary file:

- [`/home/sebastien/travaux/my_wayland/src/state.rs`](/home/sebastien/travaux/my_wayland/src/state.rs)

That function should eventually combine:

- committed logical geometry
- resolved window visual modifiers
- style/effect-related workspace transition contributions
- dim/focus appearance

Important limit:

- `root_surface_visual_state()` should not be treated as the whole translation solution for live workspace slides
- workspace translation/composition must also exist at the scene-item or render-placement layer, because current render items are built from geometry and snapshots that assume current placement

### Scene and frame recipe
Scene/render assembly should consume resolved visual state, not inspect animation internals directly.

For live workspace transitions, scene/render assembly also needs an explicit placement/composition layer that can:

- apply workspace translation to scene items
- disable or recompute fast paths that assume untransformed bounds
- keep transition composition explicit rather than smuggling translation through style-only structs

### Capture and debugging policy
Any screencopy, shm export, or debugging path that is intended to reflect “what is on screen” should align with render participation rather than only logical visibility.

Recommended rule:

- visible-on-screen capture/debug paths should follow what was actually painted during transition
- they should not silently drop outgoing render participants just because those roots are no longer logically active

Primary files:

- [`/home/sebastien/travaux/my_wayland/src/drm.rs`](/home/sebastien/travaux/my_wayland/src/drm.rs)
- [`/home/sebastien/travaux/my_wayland/src/drm/render_planner.rs`](/home/sebastien/travaux/my_wayland/src/drm/render_planner.rs)
- [`/home/sebastien/travaux/my_wayland/src/render/recipe.rs`](/home/sebastien/travaux/my_wayland/src/render/recipe.rs)
- [`/home/sebastien/travaux/my_wayland/src/render/visual.rs`](/home/sebastien/travaux/my_wayland/src/render/visual.rs)

## Damage And Output-Local History
### Rule
Do not store a global per-window “last presented bounds” fact.

Reason:

- the compositor is output-local for scheduling and presentation
- mixed refresh and multi-output rendering mean previous presented state is not a single global truth

### Recommended policy
- if previous-frame history is needed, attach it to output-local caches or output-local pipeline state
- otherwise stay conservative and compute damage from sampled current bounds plus transition movement

Primary output-local hook:

- [`/home/sebastien/travaux/my_wayland/src/drm/output_pipeline.rs`](/home/sebastien/travaux/my_wayland/src/drm/output_pipeline.rs)

## Config Surface
The shipped controls live under `[animations.window]` and `[animations.workspace]`.

- `animations.window.duration_msec` is the focus fade
- `animations.window.open_duration_msec` is the opening fade
- `animations.window.close_duration_msec` is the retained-snapshot fade
- `animations.workspace.duration_msec` is the live workspace slide
- `animations.workspace.fade` enables or disables the workspace alpha fade

A duration of zero disables that animation. Easing is linear. Named animation families and per-slot easing stay deferred.

Primary config file:

- [`/home/sebastien/travaux/my_wayland/src/config.rs`](/home/sebastien/travaux/my_wayland/src/config.rs)

## Implementation Phases
### Phase 1. Freeze architecture boundaries
Goals:

- confirm the module and ownership boundaries
- confirm live workspace transitions
- confirm the visibility split
- confirm retained-snapshot closing ownership

Tasks:

- inventory all animation call sites and state
- inventory all `root_surface_is_visible()` call sites and categorize them by semantic purpose
- freeze the visual-animation module boundary
- freeze the scheduler integration contract

Exit criteria:

- one architecture document and one naming scheme describe the system consistently

### Phase 2. Split visibility semantics
Goals:

- stop overloading `root_surface_is_visible()`

Tasks:

- add interactive visibility query
- add protocol visibility query
- add render participation query
- migrate callers to the correct query
- document child-surface inheritance rules for subsurfaces, popups, and layer-shell
- inventory and preserve the current `root_surface_workspace == None` fallback intentionally before narrowing behavior
- document frame callback / presentation policy for outgoing transition participants
- add regression tests where feasible for pure visibility query behavior on synthetic state

Exit criteria:

- no critical path depends on an overloaded single visibility meaning
- child-surface, popup, and layer-shell behavior is explicit rather than inferred
- the old `None -> visible` fallback has been intentionally preserved or intentionally narrowed with a documented reason
- frame and presentation behavior for outgoing transition participants is explicitly documented

### Phase 3. Add visual-animation module
Goals:

- create the new subsystem without yet changing all behavior

Tasks:

- add module and core types
- add `RetargetableTrack` with `Timed` and `Driven` modes, or an equivalent richer track primitive
- add `WindowVisualBase`, `WindowLifecycleAnim`, `ResolvedWindowVisual`
- add `WorkspaceGroupTransition`
- add `RetainedClosingSnapshot` as the only close owner
- add one minimal real integration path so the module is exercised before behavior migration begins

Recommended minimal integration:

- route a no-op or behavior-preserving call through `root_surface_visual_state` or an equivalent real visual-resolution path
- ensure the new module participates in compilation and a live code path before the focus migration phase

Exit criteria:

- the new module can represent focus, opening, closing, and workspace transition state
- the module is wired into at least one real call path and is not a dead compile-only island
- one function or one documented scheduler phase is named as the sole place that advances monotonic animation state

### Phase 4. Migrate focus animation
Goals:

- prove the new compositional window model with existing behavior

Tasks:

- route current focus animation through the new model
- keep behavior equivalent
- keep scheduler integration equivalent
- remove or demote the old focus-only path immediately once the new path is authoritative for focus visuals
- add pure tests for retargetable track sampling where feasible

Exit criteria:

- old focus-only state is no longer authoritative
- deprecated focus-only helpers are deleted or reduced to short-lived shims scheduled for immediate follow-up removal

### Phase 5. Integrate window opening
Goals:

- implement opening fade using the new architecture

Tasks:

- trigger `WindowLifecycleAnim::Opening`
- integrate with resolved visual assembly
- request animation frames correctly through the scheduler
- remove any opening-animation logic that still relies on the legacy narrow model once the new path is correct

Exit criteria:

- opening windows fade in cleanly without layout hacks

### Phase 6. Integrate window closing
Goals:

- implement clean close ownership

Tasks:

- capture a retained closing snapshot at the unmap or destroy boundary
- fade that frozen window-local image on the visual-animation pump
- release the snapshot when the fade finishes
- explicitly skip unsupported capture paths rather than implying every close fades

Exit criteria:

- close behavior is a retained snapshot with explicit ownership and cleanup
- unsupported capture paths skip the animation
- live detached closing is documented as unsupported

### Phase 7. Integrate live workspace transitions
Goals:

- render both outgoing and incoming workspaces live

Tasks:

- add `WorkspaceGroupTransition`
- hook transition lifecycle to workspace switching
- include both workspaces in render participation
- derive outgoing/incoming alpha and translation from transition progress
- keep interactive visibility on the destination workspace
- keep protocol/output visibility stable for outgoing transition participants until the transition ends
- apply one shared logical transition progress across all outputs in the workspace group
- keep layer-shell behavior explicit rather than implicitly inheriting workspace transition rules
- add an explicit transition-participant scene-order path that augments the current active-workspace-only model
- delete any temporary transition hacks that try to overload the old single-visibility model once the split visibility APIs are in place
- pause transitions cleanly when scanout/presentation is inactive and resume or terminate them according to the documented policy

Exit criteria:

- live workspace slide+fade works without reusing one overloaded visibility query

### Phase 8. Align damage and output caches
Goals:

- keep animation invalidation correct in a per-output world

Tasks:

- decide whether output-local previous bounds history is needed
- integrate animation invalidation with output pipeline state
- avoid global previous-bounds storage on logical window state
- document how capture/debug paths align with render participation during transitions

Exit criteria:

- no damage logic relies on a false global “last presented” fact
- capture/debug-visible paths follow actual rendered transition output where applicable

### Phase 9. Clean legacy animation path
Goals:

- remove any remaining legacy narrow abstractions that were intentionally left behind during the earlier slice migrations
- remove temporary wrappers and compatibility shims that were only acceptable during migration

Targets to remove or rename:

- `WindowAnimationValues`
- `WindowAnimationState`
- `advance_window_visual_animations`
- `window_animation_target_values`
- `WindowAnimationManager` naming
- migration-only wrapper helpers that preserve the old conceptual model longer than necessary

Primary files:

- [`/home/sebastien/travaux/my_wayland/src/render/animation.rs`](/home/sebastien/travaux/my_wayland/src/render/animation.rs)
- [`/home/sebastien/travaux/my_wayland/src/state.rs`](/home/sebastien/travaux/my_wayland/src/state.rs)
- [`/home/sebastien/travaux/my_wayland/src/drm.rs`](/home/sebastien/travaux/my_wayland/src/drm.rs)

Exit criteria:

- code reads as one coherent visual-animation architecture, not layered historical paths
- there is no significant deprecated animation logic left in place “just in case”

## Files Most Likely To Change
- [`/home/sebastien/travaux/my_wayland/src/state.rs`](/home/sebastien/travaux/my_wayland/src/state.rs)
- [`/home/sebastien/travaux/my_wayland/src/drm.rs`](/home/sebastien/travaux/my_wayland/src/drm.rs)
- [`/home/sebastien/travaux/my_wayland/src/drm/render_planner.rs`](/home/sebastien/travaux/my_wayland/src/drm/render_planner.rs)
- [`/home/sebastien/travaux/my_wayland/src/drm/output_pipeline.rs`](/home/sebastien/travaux/my_wayland/src/drm/output_pipeline.rs)
- [`/home/sebastien/travaux/my_wayland/src/render/animation.rs`](/home/sebastien/travaux/my_wayland/src/render/animation.rs)
- [`/home/sebastien/travaux/my_wayland/src/render/visual.rs`](/home/sebastien/travaux/my_wayland/src/render/visual.rs)
- [`/home/sebastien/travaux/my_wayland/src/render/recipe.rs`](/home/sebastien/travaux/my_wayland/src/render/recipe.rs)
- [`/home/sebastien/travaux/my_wayland/src/tiling.rs`](/home/sebastien/travaux/my_wayland/src/tiling.rs)
- [`/home/sebastien/travaux/my_wayland/src/clients.rs`](/home/sebastien/travaux/my_wayland/src/clients.rs)
- [`/home/sebastien/travaux/my_wayland/src/input/focus.rs`](/home/sebastien/travaux/my_wayland/src/input/focus.rs)
- [`/home/sebastien/travaux/my_wayland/src/wayland_objects/wl_surface.rs`](/home/sebastien/travaux/my_wayland/src/wayland_objects/wl_surface.rs)
- [`/home/sebastien/travaux/my_wayland/src/wayland_objects/zwlr_layer_surface_v1.rs`](/home/sebastien/travaux/my_wayland/src/wayland_objects/zwlr_layer_surface_v1.rs)
- [`/home/sebastien/travaux/my_wayland/src/config.rs`](/home/sebastien/travaux/my_wayland/src/config.rs)

## Validation Strategy
At each stage, verify:

- disabled animations preserve current logical behavior
- no second timing authority appears outside the scheduler
- focus/input behavior switches correctly during live workspace transitions
- protocol/output visibility stays coherent for outgoing transition participants
- render participation includes the right roots during transition
- close animation ownership is explicit and leak-free
- mixed-refresh outputs maintain correct animation duration
- output-local damage remains correct
- frame completion and animation pump do not double-advance state
- pure progress/visibility helper tests exist where feasible
- screencopy/debug-visible paths reflect actual rendered transition output where applicable
- pause/resume behavior under session inactivity, VT/DPMS, or equivalent states is coherent

## Cross-References
This document assumes the scheduler remains authoritative for timing and pacing details.

Related local plan:

- [`/home/sebastien/travaux/my_wayland/.cursor/plans/vrr_frame_clock_rewrite_0ff52515.plan.md`](/home/sebastien/travaux/my_wayland/.cursor/plans/vrr_frame_clock_rewrite_0ff52515.plan.md)

External compositor references in `/home/sebastien/github/...` are local clone paths used as design references.

## Final Recommendation
This architecture is the recommended “full but not over-engineered” design for `my_wayland`:

- scheduler-owned timing
- compositional per-window visuals
- explicit group-scoped workspace transitions
- live workspace transitions
- explicit visibility semantics
- output-local damage/history
- explicit close-animation ownership
- modest config surface with room to grow
