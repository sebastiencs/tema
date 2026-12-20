# hyprland-surface-v1 — implementation plan

## Goal

Implement `hyprland_surface_manager_v1` and `hyprland_surface_v1` at
**version 2** (`set_opacity`, and `set_visible_region` since 2), so that
quickshell, AGS and other Hyprland-aware shells can fade their surfaces and
tell tema which part of a surface holds visible content.

Spec: `protocols/hyprland-protocols/protocols/hyprland-surface-v1.xml`.

This is track C, plan 2 of 2 of round 4 (`PROTOCOLS_ROUND4_PLAN.md`). It runs
after `SERVER_DECORATION_PLAN.md` in the worktree `../tema-wt-r4-surface`
(branch `plan/r4-surface`). Prerequisite: round 4 Phase 0 is committed (the
generated types exist; the two interfaces are `fake_obj!` stubs under
`// Round 4, track C (...)` in `src/wayland_objects/mod.rs`).

**Start state.** Begin only when all of these hold in the worktree:
`git status --short | grep -v '^??'` prints nothing (clean tree), and
`git log --oneline -3` shows the three `SERVER_DECORATION_PLAN.md` commits on
top (HEAD is that plan's last commit, its Phase 3 docs commit). If not, stop
and report.

Three phases, in order, one commit each, tree green after each
(`cargo fmt`, `cargo build` with no warnings, `cargo test`). Every design
choice is made below. If the code does not match what this plan describes,
**stop and report** (R3_EXECUTOR_RULES.md, "STOP AND ASK"). Line numbers are
hints taken at `wip` `9796077` + Phase 0; the quoted anchors are the truth.

Reference: Hyprland `~/github/Hyprland/src/protocols/HyprlandSurface.cpp/.hpp`
(state lives on `CHyprlandSurface`, copied into `Desktop::View::CWLSurface::
m_overallOpacity` / `m_visibleRegion` on every `wl_surface.commit`) and its
consumers `src/render/pass/SurfacePassElement.cpp` (`needsLiveBlur`,
`needsPrecomputeBlur`, `opaqueRegion`, `visibleRegion`) and
`src/render/ElementRenderer.cpp` `drawSurface` + `src/render/OpenGL.cpp`
(`renderTextureWithBlur`: blur alpha `* overallA`, blur and texture both
scissored by `clipRegion`).

The whole plan was prototyped on `wip` + Phase 0: each phase, applied exactly
as written, builds without warnings, and its tests pass.

---

## Generated names (from Phase 0; verify in `src/protocol_generated.rs`)

- Ids: `HyprlandSurfaceManagerV1Id`, `HyprlandSurfaceV1Id`, `WlRegionId`, `WlSurfaceId`.
- `hyprland_surface_manager_v1::Request::{GetHyprlandSurface { id: HyprlandSurfaceV1Id, surface: WlSurfaceId }, Destroy}`.
  Wire opcodes: `get_hyprland_surface` = 0 (args `id`, `surface`), `destroy` = 1.
- `hyprland_surface_manager_v1::Error::AlreadyConstructed` (= 0).
- `hyprland_surface_v1::Request::{SetOpacity { opacity: f32 }, Destroy, SetVisibleRegion { region: WlRegionId }}`.
  Wire opcodes: `set_opacity` = 0 (one `fixed`, parsed by `RawRequest::fixed` as
  `raw as f32 / 256.0`), `destroy` = 1, `set_visible_region` = 2 (nullable
  object; null is `region.to_opt() == None`).
- `hyprland_surface_v1::Error::{NoSurface, OutOfRange}` (= 0, 1).
- `hyprland_surface_v1::SET_VISIBLE_REGION_SINCE` (= 2).
- `Constants` for both objects: `INTERFACE_NAME` = `"hyprland_surface_manager_v1"` /
  `"hyprland_surface_v1"`, `INTERFACE_VERSION` = 2.
- No events.

If one differs or is missing, stop and report.

---

## Decisions (settled, do not revisit)

**Opacity: folded into the existing client multiplier**
- tema already carries one raw per-surface factor, `alpha_multiplier: u32`
  (`u32::MAX` is 1.0), from `wp_alpha_modifier_surface_v1` through
  `Pending` → `SurfaceCommitPayload` → `OnScreen` → `SurfaceRenderState` →
  `SceneItem`. The opacity is stored on the same scale in a new
  `Pending::hyprland_opacity: u32` (default `u32::MAX`), and
  `build_commit_payload` puts the **product** of the two into
  `payload.alpha_multiplier` (`combine_alpha_multipliers`,
  `(a * b) / u32::MAX` in `u64`; `u32::MAX` is the identity, so surfaces
  without this protocol keep their factor bit for bit).
- Everything downstream then follows with no renderer change, in **both** the
  GLES and Vulkan renderers:
  - final alpha = `effective_alpha(item.alpha, item.alpha_multiplier)`
    (`src/render/recipe.rs:47`), used by `src/render/gles/pipeline.rs:560` and
    `src/render/vulkan/draw.rs:738`. `item.alpha` is tema's compositor
    alpha (focus opacity `[effects.opacity]`, open/close/workspace animation
    alpha), so the result is compositor alpha × alpha-modifier × hyprland
    opacity — the same product Hyprland uses (`m_data.alpha * fadeAlpha *
    m_alphaModifier * m_overallOpacity`);
  - direct scanout / planes: `surface_allows_direct_scanout` requires
    `alpha_multiplier == u32::MAX` (`src/drm.rs:8853`) and
    `scene_item_requires_compositor_compositing` treats `< u32::MAX` as
    needing composition (`src/drm.rs:8846`); `state_has_alpha` is set
    (`src/drm.rs:9404`). A surface with opacity < 1 is never scanned out as
    opaque;
  - opaque-region optimisations: `multiplier_hides_opaque_region`
    (`src/drm.rs:8862`) drops the opaque region when the factor is < 1
    (Hyprland's `opaqueRegion()` returns empty when `ALPHA < 1`);
  - damage: `apply_surface_payload` computes `multiplier_changed` and damages
    the whole surface (`wl_surface.rs` ~2942); Hyprland damages the surface box;
  - blur: `client_blur_alpha(opacity, snapshot.alpha_multiplier)`
    (`src/drm.rs:9493`) multiplies the `ext-background-effect` blur by the
    factor, which is what the XML asks ("applies to visual effects such as
    blur behind the surface"; Hyprland: blur `a * overallA`);
  - capture (screencopy, image-copy, toplevel export) renders the same items,
    so captures show the faded surface, as in Hyprland.
- **Per surface only.** The opacity applies to the `wl_surface` it was created
  for. Subsurfaces and popups keep their own value (default 1.0). Hyprland
  stores it per `CWLSurface` and reads it per surface pass element; the XML
  says "the overall opacity of the surface". A client fades a whole tree by
  creating one object per surface.
- **Double-buffered and persistent.** `set_opacity` writes the pending value;
  it takes effect on `wl_surface.commit`, goes through the synchronized
  subsurface cache and the commit queue (fifo, commit-timing, acquire fences)
  with the rest of the commit, and stays until changed (like
  `wp_alpha_modifier`, and like Hyprland, which re-applies its stored value
  on each commit).
- Range check on the parsed `f32`: `!(0.0..=1.0).contains(&opacity)` raises
  `out_of_range`. The parsed value is exact for every `wl_fixed`
  (`raw / 256`), so `256` (1.0) and `0` are accepted and `257`, `-1` are not.
  Conversion: `opacity_to_multiplier` — `1.0 → u32::MAX`, `0.0 → 0`, else
  `round(opacity * u32::MAX)` (0.5 → `2_147_483_648`).
- Opacity 0 keeps the surface mapped and accepting input (Hyprland too).

**Visible region**
- Coordinates: **buffer-local**, as the XML says ("The visible region is
  specified in buffer-local coordinates"); Hyprland intersects it with the
  buffer size and maps it with the buffer UVs. (The task brief said
  surface-local; the XML wins.)
- Copy at request time: `WlSurface::snapshot_region_request` copies the
  `wl_region` when `set_visible_region` arrives, so the client may destroy it
  at once. NULL sets it to empty. Empty (the initial value) means "no hint".
- Double-buffered like the blur region: `Pending::visible_region:
  Option<RegionValue>` (`None` = unchanged this commit) → resolved in
  `build_commit_payload` against `LatestCommitted::visible_region` →
  `SurfaceCommitPayload::visible_region: RegionValue` → merged by
  `ContentUpdate::merge` for synchronized subsurfaces → stored on commit in a
  new `WlSurface::visible_region_hint: RegionValue` (buffer-local, as sent).
  It is a `WlSurface` field and not an `OnScreen` field so the six `OnScreen`
  struct literals stay untouched.
- **What it does in tema** (Phase 2). Hyprland uses the region as a scissor
  clip (`clipRegion`) for the surface texture **and** the blur drawn behind
  it, and skips the surface entirely when the region lies fully outside the
  buffer (`cancelRender`). The only *observable* effect of that for a client
  that keeps its promise (outside the region the content has alpha 0, XML
  "Visible content refers to content that has an alpha value greater than
  zero") is on the **blur behind the surface**: blur outside the visible
  content disappears. tema reproduces exactly that: `State::
  root_surface_blur_region` intersects the `ext_background_effect_v1` blur
  region with the visible region (mapped to surface-local through the
  committed buffer transform, scale and viewport, rounded outward like
  Hyprland's `expand(1)`). A region entirely outside the buffer gives no blur
  at all (Hyprland: nothing drawn).
- tema's config-driven window blur (`[effects.blur]`, `WindowBlurBackdrop`)
  is drawn under the frame ring between `frame_clip` and the content rect,
  never behind client content, so the visible region does not touch it.
  Shadow, border, input region, opaque region: unaffected (Hyprland does not
  use the visible region for them either).
- **DEFAULT (open question for the user): the surface texture itself is not
  clipped, and a surface whose region is fully outside its buffer is still
  drawn.** Hyprland scissors the texture and may skip it. For an honest
  client the pixels outside the region are fully transparent, so the screen
  is identical; only a client that lies would look different. tema's scene
  items support rounded-rect masks only (`SceneItemMask`), not arbitrary
  regions, in both renderers; adding a region scissor to GLES and Vulkan, the
  frame planner and capture is a separate, larger change for a pure
  optimisation. The XML makes skipping optional ("the compositor may avoid
  rendering").
- Only roots carry client blur in tema (`accepts_client_blur`: layer
  surfaces, xdg toplevels and popups). A subsurface may set a visible region;
  it is stored and has no effect (it has no blur to clip).

**Objects and errors**
- The surface holds the link: `WlSurface::hyprland_surface_object:
  Option<Resolved<HyprlandSurfaceV1Id>>`. A second `get_hyprland_surface`
  for the same surface, from any manager, while the link is set raises
  `already_constructed` on the **manager**. After the object is destroyed, a
  new one may be created at once (Hyprland reuses its pending state; in tema
  destroy already queued the reset and the new object's requests override
  it — same result).
- Every protocol error goes through `client.protocol_violation_disconnect`
  (round-4 rule). Note: the neighbouring `wp_alpha_modifier` and
  `ext_background_effect` objects use `send_protocol_error` without
  disconnecting; this plan does not copy that.
  | Request | Condition | Error (object) | Message |
  |---|---|---|---|
  | `get_hyprland_surface` | surface already linked | `hyprland_surface_manager_v1::Error::AlreadyConstructed` (manager) | `wl_surface already has a hyprland_surface_v1 object` |
  | `set_opacity` | surface destroyed | `hyprland_surface_v1::Error::NoSurface` (object) | `wl_surface was destroyed` |
  | `set_opacity` | opacity < 0.0 or > 1.0 | `hyprland_surface_v1::Error::OutOfRange` (object) | `opacity must be in the range 0.0 - 1.0 (inclusive)` |
  | `set_visible_region` | object version < 2 | `wl_display::Error::InvalidMethod` (object) | `hyprland_surface_v1.set_visible_region requires version >= 2` |
  | `set_visible_region` | surface destroyed | `hyprland_surface_v1::Error::NoSurface` (object) | `wl_surface was destroyed` |
  An unknown `surface` or `region` id disconnects through
  `resolve_or_disconnect` (tema's usual handling).
- Surface destroyed: the object stays, inert. `destroy` is accepted with no
  error (it is the one request the XML allows: "the hyprland surface object
  must be destroyed as well. All other operations are a protocol error").
  Hyprland only checks `set_opacity`; tema follows the XML for both requests.
  `WlSurface::cleanup_extension_objects` (run from surface destroy) drops the
  link.
- `destroy` of `hyprland_surface_v1`: removes the link and resets pending
  opacity to `u32::MAX` and pending visible region to empty; the reset takes
  effect "on the next wl_surface.commit" (XML).
- `destroy` of the manager: existing `hyprland_surface_v1` objects keep
  working (XML). The object remembers the manager's bound version.
- Client disconnect: `on_client_disconnect` drops the link (the surface goes
  with the client anyway).
- Session lock, VT switch, multiple seats: nothing to do; the protocol has no
  seat or output and the state is per surface. Lock surfaces may use it like
  `wp_alpha_modifier` (both are client-chosen alpha; tema already renders the
  lock blank behind lock surfaces). Xwayland surfaces do not use it.
- **Sandboxed clients: visible** (round-4 decision; Hyprland does not list it
  in `isGlobalPrivileged`). `"hyprland_surface_manager_v1"` is added to
  `SANDBOX_ALLOWED_INTERFACES` and to its test lists.
- The global is registered directly above the closing `] {` of the list in
  `Globals::initialize`, under the track C marker, with its full path (no new
  `use` line, so it does not collide with track A's imports at merge time).

---

## What already exists (reuse, do not rebuild)

- `src/wayland_objects/wp_alpha_modifier_v1.rs`, `wp_alpha_modifier_surface_v1.rs`:
  same shape (manager + per-surface object with a surface slot); its tests are
  the model for the tests below.
- `src/wayland_objects/ext_background_effect_surface_v1.rs`: copy-at-request
  region via `WlSurface::snapshot_region_request(client, state, dispatcher,
  region_id, null_region)` (`wl_surface.rs` ~2143).
- `WlSurface` plumbing for `alpha_multiplier` and `blur_region`
  (`Pending`, `LatestCommitted`, `SurfaceCommitPayload`, `build_commit_payload`,
  `apply_surface_payload`, `content_update.rs` `merge`).
- `transform::buffer_rect_to_surface_rect` (`src/transform.rs` ~312),
  `RectI::from_f32_bounds` (rounds outward), `RegionValue::{to_region_clipped,
  intersection, from_spec}`, `RegionSpec::add_rect`.
- `State::root_surface_blur_region` (`src/state.rs` ~3849), its tests
  `client_blur_follows_the_texture_only_while_blur_is_enabled` /
  `client_blur_ignores_a_subsurface` (`src/state.rs` ~7950).
- Test helpers: `test_support::{state_for_tests, test_client_and_dispatcher,
  insert_root_surface}`, `WlSurface::test_map`,
  `WlSurface::test_set_committed_blur_region`, `Client::test_dispatcher`,
  `Dispatcher::test_for_each_queued_action`, `test_has_queued_action`.

---

## Phase 1 — Objects, global, opacity and visible-region state

**Goal:** the global is advertised (also to sandboxed clients); objects are
created and destroyed with every protocol error; `set_opacity` changes the
committed `alpha_multiplier` (and so rendering, scanout, opaque region,
damage, blur alpha); `set_visible_region` is stored double-buffered (no
visible effect yet).

### 1a. `src/wayland_objects/mod.rs`

1. In the alphabetical `pub mod` list, directly after the line
   `pub mod hyprland_ctm_control_manager_v1;` (~line 29) insert:
   ```rust
   pub mod hyprland_surface_manager_v1;
   pub mod hyprland_surface_v1;
   ```
   (If `SERVER_DECORATION_PLAN.md` or another plan already added lines there,
   keep the list alphabetical: these two go right after
   `hyprland_ctm_control_manager_v1`.)
2. Inside `fake_obj! { … }`, under the comment
   `// Round 4, track C (SERVER_DECORATION_PLAN.md, HYPRLAND_SURFACE_PLAN.md)`,
   delete exactly these two lines (keep the comment and any other line):
   ```rust
       { hyprland_surface_manager_v1, HyprlandSurfaceManagerV1 },
       { hyprland_surface_v1, HyprlandSurfaceV1 },
   ```

### 1b. New file `src/wayland_objects/hyprland_surface_manager_v1.rs`

Full content:

```rust
use crate::{
    clients::{Client, ClientDispatcher, RawRequest},
    globals::Global,
    object::{Object, Parser, RequestResult},
    protocol_generated::{
        hyprland_surface_manager_v1, Constants, HyprlandSurfaceManagerV1Id, NewId, WaylandId,
    },
    state::{GrabbedObject, State},
    wayland_objects::{hyprland_surface_v1::HyprlandSurfaceV1, wl_display::WlDisplay},
};

/// `hyprland_surface_manager_v1`, advertised at version 2 (`set_opacity` and
/// `set_visible_region`). Visible to sandboxed clients, like in Hyprland.
#[derive(Debug)]
pub struct HyprlandSurfaceManagerV1Global;

impl HyprlandSurfaceManagerV1Global {
    pub fn new() -> Box<dyn Global> {
        Box::new(Self)
    }
}

impl Global for HyprlandSurfaceManagerV1Global {
    fn interface(&self) -> (&'static str, u32) {
        (HyprlandSurfaceManagerV1::INTERFACE_NAME, HyprlandSurfaceManagerV1::INTERFACE_VERSION)
    }

    fn bind(
        &mut self,
        client: &mut Client,
        state: &mut State,
        id: NewId,
        version: u32,
        _dispatcher: &mut ClientDispatcher,
    ) {
        client.insert_object(
            state,
            HyprlandSurfaceManagerV1::new(HyprlandSurfaceManagerV1Id::from(id), version),
        );
    }
}

#[derive(Debug)]
pub struct HyprlandSurfaceManagerV1 {
    id: HyprlandSurfaceManagerV1Id,
    /// Bound version. Each `hyprland_surface_v1` created here gets the same version.
    version: u32,
}

impl HyprlandSurfaceManagerV1 {
    pub(crate) fn new(id: HyprlandSurfaceManagerV1Id, version: u32) -> Self {
        Self { id, version }
    }
}

impl Object for HyprlandSurfaceManagerV1 {
    fn id(&self) -> WaylandId {
        self.id.into()
    }

    fn on(
        mut self: GrabbedObject<Self>,
        client: &mut Client,
        state: &mut State,
        req: RawRequest,
        dispatcher: &mut ClientDispatcher,
    ) -> RequestResult {
        use hyprland_surface_manager_v1::Request::*;

        match client.parse::<Self>(req, dispatcher)? {
            Destroy => {
                // Existing hyprland_surface_v1 objects keep working.
                client.delete_id(&WlDisplay::default(), state, dispatcher, self.id.into());
            }
            GetHyprlandSurface { id, surface } => {
                let surface = client.resolve_or_disconnect(surface, state, dispatcher)?;
                if surface.rref(state).has_hyprland_surface_object() {
                    client.protocol_violation_disconnect(
                        dispatcher,
                        self.id.into(),
                        hyprland_surface_manager_v1::Error::AlreadyConstructed as u32,
                        "wl_surface already has a hyprland_surface_v1 object",
                    );
                    return Ok(());
                }
                let (object, _) =
                    client.insert_object(state, HyprlandSurfaceV1::new(id, self.version, surface));
                surface
                    .ref_mut(state)
                    .set_hyprland_surface_object(object)
                    .expect("hyprland surface existence was checked before insertion");
            }
        }
        Ok(())
    }
}
```

### 1c. New file `src/wayland_objects/hyprland_surface_v1.rs`

Full content (object + all Phase 1 tests):

```rust
use crate::{
    clients::{Client, ClientDispatcher, RawRequest, Resolved},
    object::{Object, Parser, RequestResult},
    protocol_generated::{
        hyprland_surface_v1, wl_display, HyprlandSurfaceV1Id, WaylandId, WlSurfaceId,
    },
    region::RegionValue,
    state::{GrabbedObject, State},
    wayland_objects::{wl_display::WlDisplay, wl_surface::WlSurface},
};

/// `hyprland_surface_v1.set_opacity` as a `wp_alpha_modifier_v1`-style
/// multiplier, where `u32::MAX` is 1.0. `opacity` is already range-checked.
pub(crate) fn opacity_to_multiplier(opacity: f32) -> u32 {
    if opacity >= 1.0 {
        u32::MAX
    } else if opacity <= 0.0 {
        0
    } else {
        (f64::from(opacity) * f64::from(u32::MAX)).round() as u32
    }
}

/// One `hyprland_surface_v1`. The surface stores the link in
/// `WlSurface::hyprland_surface_object`, so a second object for the same
/// surface is refused. Once the surface is gone this object is inert: only
/// `destroy` is accepted, every other request raises `no_surface`.
#[derive(Debug)]
pub struct HyprlandSurfaceV1 {
    id: HyprlandSurfaceV1Id,
    version: u32,
    surface: Resolved<WlSurfaceId>,
}

impl HyprlandSurfaceV1 {
    pub fn new(id: HyprlandSurfaceV1Id, version: u32, surface: Resolved<WlSurfaceId>) -> Self {
        Self { id, version, surface }
    }

    fn no_surface(&self, client: &mut Client, dispatcher: &mut ClientDispatcher) {
        client.protocol_violation_disconnect(
            dispatcher,
            self.id.into(),
            hyprland_surface_v1::Error::NoSurface as u32,
            "wl_surface was destroyed",
        );
    }
}

impl Object for HyprlandSurfaceV1 {
    fn id(&self) -> WaylandId {
        self.id.into()
    }

    fn on(
        mut self: GrabbedObject<Self>,
        client: &mut Client,
        state: &mut State,
        req: RawRequest,
        dispatcher: &mut ClientDispatcher,
    ) -> RequestResult {
        use hyprland_surface_v1::Request::*;

        match client.parse::<Self>(req, dispatcher)? {
            SetOpacity { opacity } => {
                let Some(surface) = self.surface.try_ref_mut(state) else {
                    self.no_surface(client, dispatcher);
                    return Ok(());
                };
                if !(0.0..=1.0).contains(&opacity) {
                    client.protocol_violation_disconnect(
                        dispatcher,
                        self.id.into(),
                        hyprland_surface_v1::Error::OutOfRange as u32,
                        "opacity must be in the range 0.0 - 1.0 (inclusive)",
                    );
                    return Ok(());
                }
                surface.set_pending_hyprland_opacity(opacity_to_multiplier(opacity));
            }
            SetVisibleRegion { region } => {
                if self.version < hyprland_surface_v1::SET_VISIBLE_REGION_SINCE {
                    client.protocol_violation_disconnect(
                        dispatcher,
                        self.id.into(),
                        wl_display::Error::InvalidMethod as u32,
                        "hyprland_surface_v1.set_visible_region requires version >= 2",
                    );
                    return Ok(());
                }
                if !self.surface.exists(state) {
                    self.no_surface(client, dispatcher);
                    return Ok(());
                }
                // A NULL region sets the region to empty (no hint). A live
                // region is copied now, so the client may destroy it at once.
                let Some(region) = WlSurface::snapshot_region_request(
                    client,
                    state,
                    dispatcher,
                    region,
                    RegionValue::empty(),
                ) else {
                    return Ok(());
                };
                let Some(surface) = self.surface.try_ref_mut(state) else {
                    self.no_surface(client, dispatcher);
                    return Ok(());
                };
                surface.set_pending_visible_region(region);
            }
            Destroy => {
                // Allowed after the surface is gone. Otherwise the opacity and
                // the visible region return to their defaults on the next commit.
                let this = client.resolve(self.id, state).unwrap();
                if let Some(surface) = self.surface.try_ref_mut(state) {
                    surface.clear_hyprland_surface_object(this);
                }
                client.delete_id(&WlDisplay::default(), state, dispatcher, self.id.into());
            }
        }
        Ok(())
    }

    fn on_client_disconnect(
        &mut self,
        client: &mut Client,
        state: &mut State,
        _dispatcher: &mut ClientDispatcher,
    ) {
        let Some(object) = client.resolve(self.id, state) else {
            return;
        };
        if let Some(surface) = self.surface.try_ref_mut(state) {
            surface.clear_hyprland_surface_object(object);
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        clients::{Client, RawEvent},
        drm::ARGB8888,
        globals::{Global, Globals},
        io_uring::model::IoUringAction,
        object::{IdToObject, Object, RequestResult},
        protocol_generated::{
            hyprland_surface_manager_v1, hyprland_surface_v1, wl_display, Constants,
            HyprlandSurfaceManagerV1Id, HyprlandSurfaceV1Id, NewId, WaylandId, WlBufferId,
            WlRegionId, WlSubsurfaceId, WlSurfaceId, WpAlphaModifierSurfaceV1Id,
        },
        region::{RectI, RegionValue},
        runner::Dispatcher,
        state::State,
        test_support::{state_for_tests, test_client_and_dispatcher},
        wayland_objects::{
            hyprland_surface_manager_v1::{
                HyprlandSurfaceManagerV1, HyprlandSurfaceManagerV1Global,
            },
            wl_buffer::{NewWlBufferParams, WlBuffer},
            wl_region::WlRegion,
            wl_shm_pool::shared_memory_from_bytes,
            wl_subsurface::WlSubsurface,
            wl_surface::{combine_alpha_multipliers, WlSurface},
            wp_alpha_modifier_surface_v1::WpAlphaModifierSurfaceV1,
        },
    };

    use super::{opacity_to_multiplier, HyprlandSurfaceV1};

    const MANAGER: u32 = 3;
    const SURFACE: u32 = 4;
    const OBJECT: u32 = 5;
    const REGION: u32 = 8;
    /// `wl_fixed` 0.5.
    const HALF: u32 = 128;
    /// `wl_fixed` 1.0.
    const ONE: u32 = 256;

    fn request(
        object: WaylandId,
        opcode: u16,
        args: &[u32],
    ) -> crate::clients::RawRequest<'static> {
        let mut event = RawEvent::new(object, opcode, args.len());
        for arg in args {
            event.uint(*arg);
        }
        (&*event.into_bytes()).try_into().unwrap()
    }

    fn dispatch<K>(
        client: &mut Client,
        state: &mut State,
        dispatcher: &mut Dispatcher,
        id: K,
        opcode: u16,
        args: &[u32],
    ) -> RequestResult
    where
        K: IdToObject + Copy + Into<WaylandId>,
        K::Object: Object,
    {
        let wire: WaylandId = id.into();
        let mut client_dispatcher = client.test_dispatcher(dispatcher);
        client_dispatcher.set_requester_object_id_for_tests(wire);
        let mut object = client.grab_object(id, state);
        object.on(client, state, request(wire, opcode, args), &mut client_dispatcher)
    }

    /// Every `wl_display.error` queued so far, as `(object, code)`.
    fn display_errors(dispatcher: &Dispatcher) -> Vec<(u32, u32)> {
        let mut found = Vec::new();
        dispatcher.test_for_each_queued_action::<IoUringAction>(|action| {
            let IoUringAction::Sendmsg { buffer, .. } = action else {
                return;
            };
            let mut offset = 0;
            while offset + 16 <= buffer.len() {
                let object = u32::from_ne_bytes(buffer[offset..offset + 4].try_into().unwrap());
                let header = u32::from_ne_bytes(buffer[offset + 4..offset + 8].try_into().unwrap());
                let size = (header >> 16) as usize;
                if size < 8 || offset + size > buffer.len() {
                    break;
                }
                if object == 1 && size >= 16 {
                    let target =
                        u32::from_ne_bytes(buffer[offset + 8..offset + 12].try_into().unwrap());
                    let code =
                        u32::from_ne_bytes(buffer[offset + 12..offset + 16].try_into().unwrap());
                    found.push((target, code));
                }
                offset += size;
            }
        });
        found
    }

    fn closed(dispatcher: &Dispatcher, client: &Client) -> bool {
        dispatcher.test_has_queued_action::<crate::clients::ClientManagerAction>(|action| {
            matches!(
                action,
                crate::clients::ClientManagerAction::Close { id } if *id == client.client_id()
            )
        })
    }

    struct Fixture {
        state: State,
        client: Client,
        dispatcher: Dispatcher,
    }

    /// A manager bound at `version` (id 3) and a surface (id 4).
    fn fixture(client_id: u64, version: u32) -> Fixture {
        let mut state = state_for_tests();
        let (mut client, dispatcher) = test_client_and_dispatcher(client_id);
        client.insert_object(
            &mut state,
            HyprlandSurfaceManagerV1::new(HyprlandSurfaceManagerV1Id::from(MANAGER), version),
        );
        client.insert_object(
            &mut state,
            WlSurface::new(WlSurfaceId::from(SURFACE), client.client_id(), 6),
        );
        Fixture { state, client, dispatcher }
    }

    impl Fixture {
        fn send<K>(&mut self, id: K, opcode: u16, args: &[u32])
        where
            K: IdToObject + Copy + Into<WaylandId>,
            K::Object: Object,
        {
            dispatch(&mut self.client, &mut self.state, &mut self.dispatcher, id, opcode, args)
                .unwrap();
        }

        fn surface(&self) -> crate::clients::Resolved<WlSurfaceId> {
            self.client
                .resolve(WlSurfaceId::from(SURFACE), &self.state)
                .unwrap()
        }

        /// `get_hyprland_surface(id, surface 4)` on the manager.
        fn create(&mut self, id: u32) {
            self.send(HyprlandSurfaceManagerV1Id::from(MANAGER), 0, &[id, SURFACE]);
        }

        fn commit(&mut self, surface: u32) {
            self.send(WlSurfaceId::from(surface), 6, &[]);
        }

        /// Attach an 8x8 ARGB buffer (id `buffer`) to surface `surface` and commit.
        fn map(&mut self, surface: u32, buffer: u32) {
            let bytes = vec![0u8; 8 * 8 * 4];
            self.client.insert_object(
                &mut self.state,
                WlBuffer::new(NewWlBufferParams {
                    id: WlBufferId::from(buffer),
                    offset: 0,
                    width: 8,
                    height: 8,
                    stride: 32,
                    format: &ARGB8888,
                    mem: shared_memory_from_bytes(&bytes),
                })
                .unwrap(),
            );
            self.send(WlSurfaceId::from(surface), 1, &[buffer, 0, 0]);
            self.commit(surface);
        }

        /// A `wl_region` (id 8) holding one rectangle.
        fn region(&mut self, x: i32, y: i32, width: i32, height: i32) -> RegionValue {
            self.client
                .insert_object(&mut self.state, WlRegion::new(WlRegionId::from(REGION)));
            self.send(
                WlRegionId::from(REGION),
                1,
                &[x as u32, y as u32, width as u32, height as u32],
            );
            self.client
                .resolve(WlRegionId::from(REGION), &self.state)
                .unwrap()
                .rref(&self.state)
                .snapshot()
        }
    }

    #[test]
    fn the_global_is_advertised_at_version_two() {
        let mut globals = Globals::new();
        globals.initialize();
        assert!(globals.contains_interface(HyprlandSurfaceManagerV1::INTERFACE_NAME));
        assert_eq!(HyprlandSurfaceManagerV1Global.interface(), ("hyprland_surface_manager_v1", 2));

        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(1);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        let mut global = HyprlandSurfaceManagerV1Global;
        global.bind(&mut client, &mut state, NewId::from(6), 2, &mut client_dispatcher);
        assert!(client.contains_object(HyprlandSurfaceManagerV1Id::from(6), &state));
    }

    #[test]
    fn opacity_maps_onto_the_alpha_multiplier_scale() {
        assert_eq!(opacity_to_multiplier(1.0), u32::MAX);
        assert_eq!(opacity_to_multiplier(0.0), 0);
        assert_eq!(opacity_to_multiplier(0.5), 2_147_483_648);
        assert_eq!(combine_alpha_multipliers(u32::MAX, u32::MAX), u32::MAX);
        assert_eq!(combine_alpha_multipliers(7, u32::MAX), 7);
        assert_eq!(combine_alpha_multipliers(u32::MAX, 9), 9);
        assert_eq!(combine_alpha_multipliers(2_147_483_648, 2_147_483_648), 1_073_741_824);
        assert_eq!(combine_alpha_multipliers(0, u32::MAX), 0);
    }

    #[test]
    fn a_second_object_on_the_same_surface_raises_already_constructed() {
        let mut f = fixture(2, 2);
        f.create(OBJECT);
        assert!(f
            .client
            .contains_object(HyprlandSurfaceV1Id::from(OBJECT), &f.state));
        assert!(f.surface().rref(&f.state).has_hyprland_surface_object());

        f.create(6);
        assert!(!f
            .client
            .contains_object(HyprlandSurfaceV1Id::from(6), &f.state));
        assert_eq!(
            display_errors(&f.dispatcher),
            vec![(MANAGER, hyprland_surface_manager_v1::Error::AlreadyConstructed as u32)]
        );
        assert!(closed(&f.dispatcher, &f.client));
    }

    #[test]
    fn a_new_object_is_allowed_after_the_old_one_is_destroyed() {
        let mut f = fixture(3, 2);
        f.create(OBJECT);
        f.send(HyprlandSurfaceV1Id::from(OBJECT), 1, &[]);
        assert!(!f
            .client
            .contains_object(HyprlandSurfaceV1Id::from(OBJECT), &f.state));
        assert!(!f.surface().rref(&f.state).has_hyprland_surface_object());

        f.create(6);
        assert!(f
            .client
            .contains_object(HyprlandSurfaceV1Id::from(6), &f.state));
        assert!(display_errors(&f.dispatcher).is_empty());
    }

    #[test]
    fn opacity_applies_on_commit_and_damages_the_whole_surface() {
        let mut f = fixture(4, 2);
        f.create(OBJECT);
        f.map(SURFACE, 20);
        let surface = f.surface();
        surface
            .grab(&mut f.state)
            .take_render_state_at(surface, 0, 0)
            .unwrap();

        f.send(HyprlandSurfaceV1Id::from(OBJECT), 0, &[HALF]);
        assert_eq!(surface.rref(&f.state).committed_alpha_multiplier(), u32::MAX);
        assert!(surface
            .rref(&f.state)
            .render_state()
            .unwrap()
            .damage
            .rects()
            .is_empty());

        f.commit(SURFACE);
        let render = surface.rref(&f.state).render_state().unwrap();
        assert_eq!(render.alpha_multiplier, 2_147_483_648);
        assert_eq!(render.damage.rects(), &[RectI::new(0, 0, 8, 8).unwrap()]);

        // Persistent: a later commit without set_opacity keeps it.
        f.commit(SURFACE);
        assert_eq!(surface.rref(&f.state).committed_alpha_multiplier(), 2_147_483_648);
    }

    #[test]
    fn opacity_multiplies_with_the_alpha_modifier() {
        let mut f = fixture(5, 2);
        f.create(OBJECT);
        let surface = f.surface();
        let modifier = WpAlphaModifierSurfaceV1Id::from(9);
        f.client
            .insert_object(&mut f.state, WpAlphaModifierSurfaceV1::new(modifier, surface));
        surface
            .grab(&mut f.state)
            .set_alpha_modifier_object(f.client.resolve(modifier, &f.state).unwrap())
            .unwrap();
        f.map(SURFACE, 20);

        f.send(modifier, 1, &[2_147_483_648]);
        f.send(HyprlandSurfaceV1Id::from(OBJECT), 0, &[HALF]);
        f.commit(SURFACE);
        assert_eq!(surface.rref(&f.state).committed_alpha_multiplier(), 1_073_741_824);

        f.send(HyprlandSurfaceV1Id::from(OBJECT), 0, &[ONE]);
        f.commit(SURFACE);
        assert_eq!(surface.rref(&f.state).committed_alpha_multiplier(), 2_147_483_648);
    }

    #[test]
    fn opacity_above_one_raises_out_of_range() {
        let mut f = fixture(6, 2);
        f.create(OBJECT);
        f.send(HyprlandSurfaceV1Id::from(OBJECT), 0, &[ONE + 1]);
        assert_eq!(
            display_errors(&f.dispatcher),
            vec![(OBJECT, hyprland_surface_v1::Error::OutOfRange as u32)]
        );
        assert!(closed(&f.dispatcher, &f.client));
    }

    #[test]
    fn negative_opacity_raises_out_of_range() {
        let mut f = fixture(7, 2);
        f.create(OBJECT);
        f.send(HyprlandSurfaceV1Id::from(OBJECT), 0, &[(-1i32) as u32]);
        assert_eq!(
            display_errors(&f.dispatcher),
            vec![(OBJECT, hyprland_surface_v1::Error::OutOfRange as u32)]
        );
        assert!(closed(&f.dispatcher, &f.client));
    }

    #[test]
    fn opacity_zero_and_one_are_accepted() {
        let mut f = fixture(8, 2);
        f.create(OBJECT);
        f.send(HyprlandSurfaceV1Id::from(OBJECT), 0, &[0]);
        f.commit(SURFACE);
        assert_eq!(f.surface().rref(&f.state).committed_alpha_multiplier(), 0);
        f.send(HyprlandSurfaceV1Id::from(OBJECT), 0, &[ONE]);
        f.commit(SURFACE);
        assert_eq!(f.surface().rref(&f.state).committed_alpha_multiplier(), u32::MAX);
        assert!(display_errors(&f.dispatcher).is_empty());
        assert!(!closed(&f.dispatcher, &f.client));
    }

    #[test]
    fn destroy_resets_opacity_and_visible_region_on_the_next_commit() {
        let mut f = fixture(9, 2);
        f.create(OBJECT);
        let region = f.region(1, 2, 3, 4);
        f.send(HyprlandSurfaceV1Id::from(OBJECT), 0, &[HALF]);
        f.send(HyprlandSurfaceV1Id::from(OBJECT), 2, &[REGION]);
        f.commit(SURFACE);
        let surface = f.surface();
        assert_eq!(surface.rref(&f.state).committed_alpha_multiplier(), 2_147_483_648);
        assert_eq!(surface.rref(&f.state).test_visible_region_hint(), &region);

        f.send(HyprlandSurfaceV1Id::from(OBJECT), 1, &[]);
        assert!(!f
            .client
            .contains_object(HyprlandSurfaceV1Id::from(OBJECT), &f.state));
        assert!(!surface.rref(&f.state).has_hyprland_surface_object());
        assert_eq!(surface.rref(&f.state).committed_alpha_multiplier(), 2_147_483_648);
        assert_eq!(surface.rref(&f.state).test_visible_region_hint(), &region);

        f.commit(SURFACE);
        assert_eq!(surface.rref(&f.state).committed_alpha_multiplier(), u32::MAX);
        assert!(surface.rref(&f.state).test_visible_region_hint().is_empty());
    }

    #[test]
    fn the_visible_region_is_pending_until_commit_and_copied() {
        let mut f = fixture(10, 2);
        f.create(OBJECT);
        let region = f.region(0, 0, 10, 20);
        f.send(HyprlandSurfaceV1Id::from(OBJECT), 2, &[REGION]);
        // Copy semantics: the wl_region may go away before the commit.
        f.send(WlRegionId::from(REGION), 0, &[]);
        assert!(!f.client.contains_object(WlRegionId::from(REGION), &f.state));
        let surface = f.surface();
        assert!(surface.rref(&f.state).test_visible_region_hint().is_empty());

        f.commit(SURFACE);
        assert_eq!(surface.rref(&f.state).test_visible_region_hint(), &region);

        // Persistent across commits that do not set it.
        f.commit(SURFACE);
        assert_eq!(surface.rref(&f.state).test_visible_region_hint(), &region);

        // NULL sets it back to empty.
        f.send(HyprlandSurfaceV1Id::from(OBJECT), 2, &[0]);
        assert_eq!(surface.rref(&f.state).test_visible_region_hint(), &region);
        f.commit(SURFACE);
        assert!(surface.rref(&f.state).test_visible_region_hint().is_empty());
        assert!(display_errors(&f.dispatcher).is_empty());
    }

    #[test]
    fn set_visible_region_on_version_one_raises_invalid_method() {
        let mut f = fixture(11, 1);
        f.create(OBJECT);
        f.send(HyprlandSurfaceV1Id::from(OBJECT), 2, &[0]);
        assert_eq!(
            display_errors(&f.dispatcher),
            vec![(OBJECT, wl_display::Error::InvalidMethod as u32)]
        );
        assert!(closed(&f.dispatcher, &f.client));
    }

    #[test]
    fn requests_after_the_surface_is_destroyed_raise_no_surface() {
        let mut f = fixture(12, 2);
        f.create(OBJECT);
        {
            let mut client_dispatcher = f.client.test_dispatcher(&mut f.dispatcher);
            let mut surface_object = f
                .client
                .grab_object(WlSurfaceId::from(SURFACE), &mut f.state);
            surface_object.delete_self(&mut f.client, &mut f.state, &mut client_dispatcher);
        }
        assert!(!f
            .client
            .contains_object(WlSurfaceId::from(SURFACE), &f.state));
        assert!(f
            .client
            .contains_object(HyprlandSurfaceV1Id::from(OBJECT), &f.state));

        f.send(HyprlandSurfaceV1Id::from(OBJECT), 0, &[HALF]);
        f.send(HyprlandSurfaceV1Id::from(OBJECT), 2, &[0]);
        assert_eq!(
            display_errors(&f.dispatcher),
            vec![
                (OBJECT, hyprland_surface_v1::Error::NoSurface as u32),
                (OBJECT, hyprland_surface_v1::Error::NoSurface as u32),
            ]
        );
        assert!(closed(&f.dispatcher, &f.client));
    }

    #[test]
    fn destroy_after_the_surface_is_destroyed_is_not_an_error() {
        let mut f = fixture(13, 2);
        f.create(OBJECT);
        {
            let mut client_dispatcher = f.client.test_dispatcher(&mut f.dispatcher);
            let mut surface_object = f
                .client
                .grab_object(WlSurfaceId::from(SURFACE), &mut f.state);
            surface_object.delete_self(&mut f.client, &mut f.state, &mut client_dispatcher);
        }
        f.send(HyprlandSurfaceV1Id::from(OBJECT), 1, &[]);
        assert!(!f
            .client
            .contains_object(HyprlandSurfaceV1Id::from(OBJECT), &f.state));
        assert!(display_errors(&f.dispatcher).is_empty());
        assert!(!closed(&f.dispatcher, &f.client));
    }

    #[test]
    fn destroying_the_manager_keeps_the_surface_object_working() {
        let mut f = fixture(14, 2);
        f.create(OBJECT);
        f.send(HyprlandSurfaceManagerV1Id::from(MANAGER), 1, &[]);
        assert!(!f
            .client
            .contains_object(HyprlandSurfaceManagerV1Id::from(MANAGER), &f.state));
        f.send(HyprlandSurfaceV1Id::from(OBJECT), 0, &[HALF]);
        f.commit(SURFACE);
        assert_eq!(f.surface().rref(&f.state).committed_alpha_multiplier(), 2_147_483_648);
    }

    #[test]
    fn client_disconnect_clears_the_surface_link() {
        let mut f = fixture(15, 2);
        f.create(OBJECT);
        f.send(HyprlandSurfaceV1Id::from(OBJECT), 0, &[HALF]);
        {
            let mut object = f
                .client
                .grab_object(HyprlandSurfaceV1Id::from(OBJECT), &mut f.state);
            let mut client_dispatcher = f.client.test_dispatcher(&mut f.dispatcher);
            object.on_client_disconnect(&mut f.client, &mut f.state, &mut client_dispatcher);
        }
        let surface = f.surface();
        assert!(!surface.rref(&f.state).has_hyprland_surface_object());
        f.commit(SURFACE);
        assert_eq!(surface.rref(&f.state).committed_alpha_multiplier(), u32::MAX);
    }

    #[test]
    fn set_visible_region_with_an_unknown_region_disconnects_and_keeps_the_region() {
        let mut f = fixture(18, 2);
        f.create(OBJECT);
        let region = f.region(0, 0, 4, 4);
        f.send(HyprlandSurfaceV1Id::from(OBJECT), 2, &[REGION]);
        f.commit(SURFACE);
        // A destroyed id, then an id that never existed.
        f.send(WlRegionId::from(REGION), 0, &[]);
        f.send(HyprlandSurfaceV1Id::from(OBJECT), 2, &[REGION]);
        assert!(closed(&f.dispatcher, &f.client));
        f.send(HyprlandSurfaceV1Id::from(OBJECT), 2, &[99]);
        f.commit(SURFACE);
        assert_eq!(f.surface().rref(&f.state).test_visible_region_hint(), &region);
    }

    #[test]
    fn a_synchronized_subsurface_takes_the_newest_visible_region_on_parent_commit() {
        let mut f = fixture(16, 2);
        let parent = f.surface();
        f.state.register_root_surface(parent);
        let child = WlSurfaceId::from(20);
        let (child_resolved, _) = f
            .client
            .insert_object(&mut f.state, WlSurface::new(child, f.client.client_id(), 6));
        let (subsurface, _) = f.client.insert_object(
            &mut f.state,
            WlSubsurface::new(WlSubsurfaceId::from(21), child_resolved, parent),
        );
        child_resolved
            .grab(&mut f.state)
            .assign_subsurface(subsurface, parent);
        parent.grab(&mut f.state).add_pending_child(child_resolved);
        f.send(HyprlandSurfaceManagerV1Id::from(MANAGER), 0, &[OBJECT, 20]);

        let first = f.region(0, 0, 4, 4);
        f.send(HyprlandSurfaceV1Id::from(OBJECT), 2, &[REGION]);
        f.send(HyprlandSurfaceV1Id::from(OBJECT), 0, &[HALF]);
        f.commit(20);
        f.send(WlRegionId::from(REGION), 0, &[]);
        let second = f.region(1, 1, 2, 2);
        assert_ne!(first, second);
        f.send(HyprlandSurfaceV1Id::from(OBJECT), 2, &[REGION]);
        f.commit(20);
        assert!(child_resolved
            .rref(&f.state)
            .test_visible_region_hint()
            .is_empty());
        assert_eq!(child_resolved.rref(&f.state).committed_alpha_multiplier(), u32::MAX);

        f.commit(SURFACE);
        assert_eq!(child_resolved.rref(&f.state).test_visible_region_hint(), &second);
        assert_eq!(child_resolved.rref(&f.state).committed_alpha_multiplier(), 2_147_483_648);
        // Opacity is per surface: the parent is not affected.
        assert_eq!(parent.rref(&f.state).committed_alpha_multiplier(), u32::MAX);
    }
}
```

### 1d. `src/globals.rs`

In `Globals::initialize`, after `SERVER_DECORATION_PLAN.md` the list ends
with exactly these three lines:
```rust
            // Round 4, track C: SERVER_DECORATION_PLAN.md, HYPRLAND_SURFACE_PLAN.md
            OrgKdeKwinServerDecorationManagerGlobal::new,
        ] {
```
The line `        ] {` occurs exactly once in `src/globals.rs` (if not, stop).
Insert the new line directly above `        ] {`, i.e. directly below the
`OrgKdeKwinServerDecorationManagerGlobal::new,` line (12-space indentation):
```rust
            crate::wayland_objects::hyprland_surface_manager_v1::HyprlandSurfaceManagerV1Global::new,
```
The end of the list is then:
```rust
            // Round 4, track C: SERVER_DECORATION_PLAN.md, HYPRLAND_SURFACE_PLAN.md
            OrgKdeKwinServerDecorationManagerGlobal::new,
            crate::wayland_objects::hyprland_surface_manager_v1::HyprlandSurfaceManagerV1Global::new,
        ] {
```
Do not add a `use` line.

### 1e. `src/security_context.rs`

1. In `SANDBOX_ALLOWED_INTERFACES`, directly after the line
   `    "ext_background_effect_manager_v1",` insert:
   ```rust
       "hyprland_surface_manager_v1",
   ```
2. In test `the_allow_list_uses_generated_interface_names`, directly after the line
   ```rust
               <crate::wayland_objects::ext_background_effect_manager_v1::ExtBackgroundEffectManagerV1 as Constants>::INTERFACE_NAME,
   ```
   insert:
   ```rust
               <crate::wayland_objects::hyprland_surface_manager_v1::HyprlandSurfaceManagerV1 as Constants>::INTERFACE_NAME,
   ```
   (Both lists must keep the same order; that test compares them.)
3. In test `allowed_globals_are_visible`, directly after the line
   `        assert!(sandbox_may_see("zwp_input_timestamps_manager_v1"));` insert:
   ```rust
           assert!(sandbox_may_see("hyprland_surface_manager_v1"));
   ```

### 1f. `src/wayland_objects/wl_surface.rs`

Apply these edits in order. Each anchor occurs exactly once in the file; if
not, stop.

**1f.1** (new free function, directly above `struct Pending` (~line 444)) Anchor:

```rust
#[derive(Clone, Debug)]
struct Pending {
```

Replace with:

```rust
/// Product of two raw multipliers where `u32::MAX` is 1.0. `u32::MAX` is the
/// identity, so a surface without `hyprland_surface_v1` keeps its
/// `wp_alpha_modifier_v1` factor bit for bit.
pub(crate) fn combine_alpha_multipliers(a: u32, b: u32) -> u32 {
    ((u64::from(a) * u64::from(b)) / u64::from(u32::MAX)) as u32
}

#[derive(Clone, Debug)]
struct Pending {
```

**1f.2** (`Pending` fields (~line 456)) Anchor:

```rust
    /// `u32::MAX` is opaque. Kept as the raw protocol value.
    alpha_multiplier: u32,
```

Replace with:

```rust
    /// `u32::MAX` is opaque. Kept as the raw protocol value.
    alpha_multiplier: u32,
    /// `hyprland_surface_v1.set_opacity` on the same scale (`u32::MAX` is 1.0).
    /// Persistent like `alpha_multiplier`; the payload carries their product.
    hyprland_opacity: u32,
    /// `hyprland_surface_v1.set_visible_region`, buffer-local. `None` means
    /// this commit does not change it. `Some(empty)` clears the hint.
    visible_region: Option<RegionValue>,
```

**1f.3** (`impl Default for Pending` (~line 493)) Anchor:

```rust
            alpha_multiplier: u32::MAX,
            color: None,
```

Replace with:

```rust
            alpha_multiplier: u32::MAX,
            hyprland_opacity: u32::MAX,
            visible_region: None,
            color: None,
```

**1f.4** (`LatestCommitted` struct (~line 290)) Anchor:

```rust
    opaque_region: RegionValue,
    blur_region: Option<RegionValue>,
}

impl Default for LatestCommitted {
```

Replace with:

```rust
    opaque_region: RegionValue,
    blur_region: Option<RegionValue>,
    /// Buffer-local `hyprland_surface_v1` visible region. Empty is no hint.
    visible_region: RegionValue,
}

impl Default for LatestCommitted {
```

**1f.5** (`impl Default for LatestCommitted` (~line 301)) Anchor:

```rust
            opaque_region: RegionValue::empty(),
            blur_region: None,
        }
    }
}
```

Replace with:

```rust
            opaque_region: RegionValue::empty(),
            blur_region: None,
            visible_region: RegionValue::empty(),
        }
    }
}
```

**1f.6** (`SurfaceCommitPayload` fields (~line 521)) Anchor:

```rust
    /// Resolved blur region for this commit. `None` removes the effect.
    blur_region: Option<RegionValue>,
```

Replace with:

```rust
    /// Resolved blur region for this commit. `None` removes the effect.
    blur_region: Option<RegionValue>,
    /// Resolved `hyprland_surface_v1` visible region, buffer-local. Empty is no hint.
    visible_region: RegionValue,
```

**1f.7** (`WlSurface` fields (~line 334)) Anchor:

```rust
    background_effect_object: Option<Resolved<ExtBackgroundEffectSurfaceV1Id>>,
```

Replace with:

```rust
    background_effect_object: Option<Resolved<ExtBackgroundEffectSurfaceV1Id>>,
    hyprland_surface_object: Option<Resolved<crate::protocol_generated::HyprlandSurfaceV1Id>>,
    /// Committed `hyprland_surface_v1` visible region, buffer-local, as the
    /// client sent it. Empty (the initial value) means no hint.
    visible_region_hint: RegionValue,
```

**1f.8** (`WlSurface::new` initializer (~line 816)) Anchor:

```rust
            background_effect_object: None,
```

Replace with:

```rust
            background_effect_object: None,
            hyprland_surface_object: None,
            visible_region_hint: RegionValue::empty(),
```

**1f.9** (`cleanup_extension_objects` (~line 1064)) Anchor:

```rust
        if self.background_effect_object.take().is_some() {
            self.pending.blur_region = Some(None);
        }
```

Replace with:

```rust
        if self.background_effect_object.take().is_some() {
            self.pending.blur_region = Some(None);
        }

        if self.hyprland_surface_object.take().is_some() {
            self.pending.hyprland_opacity = u32::MAX;
            self.pending.visible_region = Some(RegionValue::empty());
        }
```

**1f.10** (new methods after `has_background_effect_object` (~line 1859)) Anchor:

```rust
    pub fn has_background_effect_object(&self) -> bool {
        self.background_effect_object.is_some()
    }
```

Replace with:

```rust
    pub fn has_background_effect_object(&self) -> bool {
        self.background_effect_object.is_some()
    }

    pub(crate) fn set_hyprland_surface_object(
        &mut self,
        object: Resolved<crate::protocol_generated::HyprlandSurfaceV1Id>,
    ) -> Result<(), ()> {
        if self.hyprland_surface_object.is_some() {
            return Err(());
        }
        self.hyprland_surface_object = Some(object);
        Ok(())
    }

    /// The object is gone: opacity and visible region return to their
    /// defaults on the next commit.
    pub(crate) fn clear_hyprland_surface_object(
        &mut self,
        object: Resolved<crate::protocol_generated::HyprlandSurfaceV1Id>,
    ) {
        if self.hyprland_surface_object == Some(object) {
            self.hyprland_surface_object = None;
            self.pending.hyprland_opacity = u32::MAX;
            self.pending.visible_region = Some(RegionValue::empty());
        }
    }

    pub(crate) fn has_hyprland_surface_object(&self) -> bool {
        self.hyprland_surface_object.is_some()
    }

    pub(crate) fn set_pending_hyprland_opacity(&mut self, multiplier: u32) {
        self.pending.hyprland_opacity = multiplier;
    }

    pub(crate) fn set_pending_visible_region(&mut self, region: RegionValue) {
        self.pending.visible_region = Some(region);
    }

    #[cfg(test)]
    pub(crate) fn test_visible_region_hint(&self) -> &RegionValue {
        &self.visible_region_hint
    }
```

**1f.11** (`build_commit_payload`: resolve the region (~line 2280)) Anchor:

```rust
        let blur_region = match self.pending.blur_region.take() {
            None => self.latest.blur_region.clone(),
            Some(next) => next,
        };
```

Replace with:

```rust
        let blur_region = match self.pending.blur_region.take() {
            None => self.latest.blur_region.clone(),
            Some(next) => next,
        };
        let visible_region = match self.pending.visible_region.take() {
            None => self.latest.visible_region.clone(),
            Some(next) => next,
        };
```

**1f.12** (`build_commit_payload`: payload literal (~line 2292)) Anchor:

```rust
            alpha_multiplier: self.pending.alpha_multiplier,
            blur_region,
```

Replace with:

```rust
            alpha_multiplier: combine_alpha_multipliers(
                self.pending.alpha_multiplier,
                self.pending.hyprland_opacity,
            ),
            blur_region,
            visible_region,
```

**1f.13** (`build_commit_payload`: latest (~line 2305)) Anchor:

```rust
        self.latest.blur_region = payload.blur_region.clone();
```

Replace with:

```rust
        self.latest.blur_region = payload.blur_region.clone();
        self.latest.visible_region = payload.visible_region.clone();
```

**1f.14** (`apply_surface_payload`: the recompute payload literal (~line 3036)) Anchor:

```rust
                    blur_region: payload.blur_region.clone(),
                    color: None,
```

Replace with:

```rust
                    blur_region: payload.blur_region.clone(),
                    visible_region: payload.visible_region.clone(),
                    color: None,
```

**1f.15** (`apply_surface_payload`: store the committed region (~line 3059)) Anchor:

```rust
        let blur_changed = payload.blur_region != self.on_screen.blur_region;
```

Replace with:

```rust
        let blur_changed = payload.blur_region != self.on_screen.blur_region;
        let visible_region_changed = payload.visible_region != self.visible_region_hint;
        self.visible_region_hint = payload.visible_region.clone();
```

**1f.16** (`apply_surface_payload`: return value (~line 3101)) Anchor:

```rust
            || blur_changed
    }
```

Replace with:

```rust
            || blur_changed
            || visible_region_changed
    }
```

**1f.17** (test literal in `mod tests` (~line 9574)) Anchor:

```rust
            alpha_multiplier: 9,
            blur_region: None,
```

Replace with:

```rust
            alpha_multiplier: 9,
            blur_region: None,
            visible_region: RegionValue::empty(),
```


### 1g. `src/wayland_objects/wl_surface/content_update.rs`

In `ContentUpdate::merge`, anchor (~line 156):
```rust
        cached.blur_region = payload.blur_region.clone();
```
Replace with:
```rust
        cached.blur_region = payload.blur_region.clone();
        cached.visible_region = payload.visible_region.clone();
```

### Phase 1 tests (all in 1c, module `hyprland_surface_v1::tests`)

| Test | Fails without |
|---|---|
| `the_global_is_advertised_at_version_two` | 1d (global missing from `Globals::initialize`) |
| `opacity_maps_onto_the_alpha_multiplier_scale` | the two helper functions |
| `a_second_object_on_the_same_surface_raises_already_constructed` | the slot check in the manager |
| `a_new_object_is_allowed_after_the_old_one_is_destroyed` | `clear_hyprland_surface_object` on destroy |
| `opacity_applies_on_commit_and_damages_the_whole_surface` | `hyprland_opacity` in `build_commit_payload` |
| `opacity_multiplies_with_the_alpha_modifier` | `combine_alpha_multipliers` (product, not replace) |
| `opacity_above_one_raises_out_of_range`, `negative_opacity_raises_out_of_range` | the range check |
| `opacity_zero_and_one_are_accepted` | inclusive bounds |
| `destroy_resets_opacity_and_visible_region_on_the_next_commit` | the reset in `clear_hyprland_surface_object` |
| `the_visible_region_is_pending_until_commit_and_copied` | the `visible_region` payload plumbing |
| `set_visible_region_on_version_one_raises_invalid_method` | the version check |
| `requests_after_the_surface_is_destroyed_raise_no_surface` | the `no_surface` checks |
| `destroy_after_the_surface_is_destroyed_is_not_an_error` | inert-object handling of `destroy` |
| `destroying_the_manager_keeps_the_surface_object_working` | (behaviour guard) |
| `client_disconnect_clears_the_surface_link` | `on_client_disconnect` |
| `set_visible_region_with_an_unknown_region_disconnects_and_keeps_the_region` | `snapshot_region_request` (`resolve_or_disconnect`) and the early `return` on `None` (a fallback to an empty region would clear the committed one) |
| `a_synchronized_subsurface_takes_the_newest_visible_region_on_parent_commit` | 1g (merge of the cached update) |

Plus the two `security_context` test edits in 1e (the list test fails if
only one of the two lists is edited).

**Done when:**
- `cargo fmt -- --check` passes; `cargo build` shows no warnings;
- `cargo test hyprland_surface` → 18 passed; `cargo test security_context` passes;
  `cargo test alpha_modifier` and `cargo test background_effect` pass;
  full `cargo test` shows only the known failures;
- `rg -n "hyprland_surface_manager_v1, HyprlandSurfaceManagerV1|hyprland_surface_v1, HyprlandSurfaceV1" src/wayland_objects/mod.rs` prints nothing;
- `rg -n "HyprlandSurfaceManagerV1Global::new" src/globals.rs` prints one line;
- `rg -n "combine_alpha_multipliers\(" src/wayland_objects/wl_surface.rs` prints 2 lines (definition and use in `build_commit_payload`);
- `git status --short | grep -v '^??'` lists exactly these five files:
  `src/globals.rs`, `src/security_context.rs`, `src/wayland_objects/mod.rs`,
  `src/wayland_objects/wl_surface.rs`,
  `src/wayland_objects/wl_surface/content_update.rs`; and `git status --short`
  shows the two new files as `??`:
  `src/wayland_objects/hyprland_surface_manager_v1.rs`,
  `src/wayland_objects/hyprland_surface_v1.rs`.

**Commit** (stage exactly these seven files by name:
`src/globals.rs src/security_context.rs src/wayland_objects/mod.rs
src/wayland_objects/wl_surface.rs src/wayland_objects/wl_surface/content_update.rs
src/wayland_objects/hyprland_surface_manager_v1.rs
src/wayland_objects/hyprland_surface_v1.rs`; message exactly):
```
Add hyprland-surface-v1 with per-surface opacity

Advertise hyprland_surface_manager_v1 at version 2, also to sandboxed
clients. set_opacity is double-buffered and multiplies the
wp_alpha_modifier factor, so rendering, direct scanout, opaque regions,
damage and client blur follow it in both renderers. set_visible_region
is copied, stored buffer-local and committed with the surface. Errors
disconnect the client.
```

---

## Phase 2 — The visible region clips the client blur

**Goal:** `ext_background_effect_v1` blur behind a root surface is limited to
the committed visible region (mapped from buffer-local to surface-local);
a region fully outside the buffer removes the blur.

### 2a. `src/wayland_objects/wl_surface.rs`

Anchor (~line 1870, unique):
```rust
    pub(crate) fn committed_blur_region(&self) -> Option<RegionValue> {
        self.on_screen.blur_region.clone()
    }
```
Replace with:
```rust
    pub(crate) fn committed_blur_region(&self) -> Option<RegionValue> {
        self.on_screen.blur_region.clone()
    }

    /// The committed `hyprland_surface_v1` visible region in surface-local
    /// coordinates, mapped from buffer-local through the committed buffer
    /// transform, scale and viewport, rounded outward. Parts outside the
    /// buffer are ignored. `None` when the client gave no hint (empty region)
    /// or no buffer is committed. `Some(empty)` when the whole region falls
    /// outside the buffer.
    pub(crate) fn committed_visible_region(&self) -> Option<RegionValue> {
        if self.visible_region_hint.is_empty() {
            return None;
        }
        let attached = self.on_screen.buffer.as_ref()?;
        let logical_size = self.on_screen.logical_size?;
        let (width, height) = attached.content.dimensions();
        let buffer_rect = RectI::new(0, 0, width, height)?;
        let buffer_size = SizeI { width, height };
        let mut spec = crate::region::RegionSpec::default();
        for rect in self
            .visible_region_hint
            .to_region_clipped(buffer_rect)
            .rects()
        {
            let Some(mapped) = transform::buffer_rect_to_surface_rect(
                transform::RectF {
                    x: rect.x as f32,
                    y: rect.y as f32,
                    width: rect.width as f32,
                    height: rect.height as f32,
                },
                logical_size,
                buffer_size,
                self.on_screen.buffer_transform,
                self.on_screen.buffer_scale,
                self.on_screen.viewport,
            ) else {
                continue;
            };
            // Outward, but an edge within 1/64 px of a whole pixel snaps to
            // it, so f32 error does not grow the region by a pixel.
            const SNAP: f32 = 1.0 / 64.0;
            let x1 = (mapped.x + SNAP).floor() as i32;
            let y1 = (mapped.y + SNAP).floor() as i32;
            let x2 = (mapped.x + mapped.width - SNAP).ceil() as i32;
            let y2 = (mapped.y + mapped.height - SNAP).ceil() as i32;
            if let Some(mapped) = RectI::from_extents(x1, y1, x2, y2) {
                spec.add_rect(mapped);
            }
        }
        Some(RegionValue::from_spec(spec))
    }

    #[cfg(test)]
    pub(crate) fn test_set_visible_region_hint(&mut self, region: RegionValue) {
        self.visible_region_hint = region;
    }
```

### 2b. `src/state.rs` — `State::root_surface_blur_region` (~line 3849)

Anchor (unique):
```rust
        let region = root.try_ref(self)?.committed_blur_region()?;
        if region.is_empty() {
            return None;
        }
```
Replace with:
```rust
        let wl_surface = root.try_ref(self)?;
        let mut region = wl_surface.committed_blur_region()?;
        // hyprland_surface_v1.set_visible_region: blur only behind visible
        // content, like Hyprland's surface clip region.
        if let Some(visible) = wl_surface.committed_visible_region() {
            region = region.intersection(&visible);
        }
        if region.is_empty() {
            return None;
        }
```
(The rest of the function, from `let surface_rect = self.root_texture_rect(root)?;`,
is unchanged. `wl_surface` is a shared borrow of `self`; the later `self.`
calls only take `&self`, so this compiles — it was prototyped.)

### 2c. `src/state.rs` tests

In the `#[cfg(test)] mod tests` of `src/state.rs`, directly before the line
```rust
    #[test]
    fn client_blur_ignores_a_subsurface() {
```
insert:
```rust
    #[test]
    fn client_blur_is_clipped_to_the_hyprland_visible_region() {
        let mut state = state_for_tests();
        state.config.effects.blur.enabled = true;
        let object_id = crate::test_support::insert_root_surface(&mut state, 75);
        let surface = root(&state, object_id);
        {
            let mut wl = state.objects.grab_object::<WlSurface>(object_id);
            wl.test_map(ObjectId::from(1usize), 8, 9, 20, 10);
            wl.set_layer_surface_impl(Resolved::new(
                ClientId::from_raw(1),
                ZwlrLayerSurfaceV1Id::from(76),
                ObjectId::from(76usize),
            ));
            wl.test_set_committed_blur_region(Some(crate::region::RegionValue::infinite()));
            let mut spec = crate::region::RegionSpec::default();
            spec.add_rect(RectI::new(2, 3, 5, 4).unwrap());
            wl.test_set_visible_region_hint(crate::region::RegionValue::from_spec(spec));
        }

        let blur = state.root_surface_blur_region(surface).unwrap();
        assert_eq!(blur.rects.as_ref(), &[RectI::new(10, 12, 5, 4).unwrap()]);
    }

    #[test]
    fn client_blur_is_dropped_when_the_visible_region_is_outside_the_buffer() {
        let mut state = state_for_tests();
        state.config.effects.blur.enabled = true;
        let object_id = crate::test_support::insert_root_surface(&mut state, 77);
        let surface = root(&state, object_id);
        {
            let mut wl = state.objects.grab_object::<WlSurface>(object_id);
            wl.test_map(ObjectId::from(1usize), 0, 0, 20, 10);
            wl.set_layer_surface_impl(Resolved::new(
                ClientId::from_raw(1),
                ZwlrLayerSurfaceV1Id::from(78),
                ObjectId::from(78usize),
            ));
            wl.test_set_committed_blur_region(Some(crate::region::RegionValue::infinite()));
            let mut spec = crate::region::RegionSpec::default();
            spec.add_rect(RectI::new(30, 30, 5, 5).unwrap());
            wl.test_set_visible_region_hint(crate::region::RegionValue::from_spec(spec));
        }

        assert!(state.root_surface_blur_region(surface).is_none());
    }
```
(`WlSurface`, `ObjectId`, `Resolved`, `ClientId`, `ZwlrLayerSurfaceV1Id`,
`RectI`, `root` and `state_for_tests` are already in scope there; the
neighbouring test `client_blur_follows_the_texture_only_while_blur_is_enabled`
uses all of them.)

### 2d. `src/wayland_objects/hyprland_surface_v1.rs` test

At the end of the `tests` module, the file ends with:
```rust
        // Opacity is per surface: the parent is not affected.
        assert_eq!(parent.rref(&f.state).committed_alpha_multiplier(), u32::MAX);
    }
}
```
Insert between the `    }` and the final `}` (i.e. as the last test of the module):
```rust
    #[test]
    fn the_visible_region_maps_from_buffer_to_surface_coordinates() {
        let mut f = fixture(17, 2);
        f.create(OBJECT);
        let surface = f.surface();
        assert_eq!(surface.rref(&f.state).committed_visible_region(), None);

        // An 8x8 buffer at scale 2 is a 4x4 surface.
        f.send(WlSurfaceId::from(SURFACE), 8, &[2]);
        f.region(2, 2, 4, 4);
        f.send(HyprlandSurfaceV1Id::from(OBJECT), 2, &[REGION]);
        f.map(SURFACE, 20);
        let mut expected = crate::region::RegionSpec::default();
        expected.add_rect(RectI::new(1, 1, 2, 2).unwrap());
        assert_eq!(
            surface.rref(&f.state).committed_visible_region(),
            Some(RegionValue::from_spec(expected))
        );

        // Entirely outside the buffer: an empty region, not "no hint".
        f.send(WlRegionId::from(REGION), 0, &[]);
        f.region(100, 100, 4, 4);
        f.send(HyprlandSurfaceV1Id::from(OBJECT), 2, &[REGION]);
        f.commit(SURFACE);
        assert_eq!(surface.rref(&f.state).committed_visible_region(), Some(RegionValue::empty()));
    }
```

### Phase 2 tests

| Test | Fails without |
|---|---|
| `state::tests::client_blur_is_clipped_to_the_hyprland_visible_region` | 2b (blur stays the full 20x10 texture) |
| `state::tests::client_blur_is_dropped_when_the_visible_region_is_outside_the_buffer` | 2b (blur would be drawn) |
| `hyprland_surface_v1::tests::the_visible_region_maps_from_buffer_to_surface_coordinates` | 2a (buffer scale 2 mapping, and "outside" gives `Some(empty)`) |

**Done when:**
- `cargo fmt -- --check`; `cargo build` with no warnings;
- `cargo test client_blur` → 5 passed (two new + three existing); `cargo test hyprland_surface` → 19 passed;
  full `cargo test` shows only the known failures;
- `rg -n "committed_visible_region\(\)" src/state.rs` prints one line;
- `git status --short | grep -v '^??'` lists exactly `src/state.rs`,
  `src/wayland_objects/hyprland_surface_v1.rs`, `src/wayland_objects/wl_surface.rs`.

**Commit** (stage exactly `src/state.rs src/wayland_objects/hyprland_surface_v1.rs
src/wayland_objects/wl_surface.rs`; message exactly):
```
Clip client blur to the hyprland-surface visible region

Map the committed visible region from buffer-local to surface-local
coordinates and intersect the ext-background-effect blur region with
it, so blur is drawn only behind visible content. A region entirely
outside the buffer removes the blur, as in Hyprland.
```

---

## Phase 3 — Documentation

### 3a. `ARCHITECTURE.md`

Insert directly before the line `## 6. Linux Graphics Stack: The Lower Half`
(after section 5.16 if `SERVER_DECORATION_PLAN.md` added it; keep one blank
line before and after):

```markdown
## 5.17 Hyprland surface

`hyprland_surface_manager_v1` (version 2) gives a client two properties of
one `wl_surface` through `hyprland_surface_v1`: an opacity and a visible
region. Sandboxed clients see the global too, as in Hyprland. A surface has
at most one object (`WlSurface::hyprland_surface_object`); a second one is
`already_constructed` on the manager. Both properties are double-buffered:
they take effect on `wl_surface.commit` and travel with the commit through
the synchronized-subsurface cache and the commit queue. Destroying the object
returns both to their defaults on the next commit. Once the surface is gone
the object is inert: `destroy` is accepted, `set_opacity` and
`set_visible_region` raise `no_surface`. An opacity outside 0.0 - 1.0 raises
`out_of_range`, and `set_visible_region` on a version 1 object is
`wl_display.invalid_method`. Every error disconnects the client.

The opacity is stored as a raw multiplier (`u32::MAX` is 1.0) in
`Pending::hyprland_opacity`. `build_commit_payload` multiplies it with the
`wp_alpha_modifier_v1` factor (`combine_alpha_multipliers`), and the product
is the surface's `alpha_multiplier`. Everything that already honours the
alpha modifier follows: both renderers draw with
`effective_alpha(item.alpha, alpha_multiplier)`, so the result is tema's own
window alpha (focus opacity, animations) times the alpha modifier times this
opacity; a factor below 1 disables direct scanout, hides the opaque region
and makes the item need compositing; a change damages the whole surface;
the client blur of `ext_background_effect_v1` is faded by the same factor.
The opacity applies to that surface only, not to its subsurfaces or popups.

The visible region is in buffer coordinates. It is copied when the request
arrives, NULL sets it to empty, and empty means "no hint". The committed
region is kept as sent in `WlSurface::visible_region_hint`;
`committed_visible_region` maps it to surface coordinates through the buffer
transform, scale and viewport, rounding outward. Its one effect is on client
blur: `State::root_surface_blur_region` intersects the blur region with it,
so blur is drawn only behind visible content, and a region entirely outside
the buffer removes the blur. Hyprland also scissors the surface texture with
it and may skip drawing the surface; tema draws the texture unclipped. For a
client that keeps the protocol's promise (no visible pixel outside the
region) the screen is the same. The config-driven window blur sits under the
frame ring, not behind content, and is not affected.
```

No config change (no `config.toml.example` edit). README has no protocol list.

**Done when:** `rg -n "^## 5.17 Hyprland surface" ARCHITECTURE.md` prints one
line, and it comes after `## 5.16` (if present) and before `## 6.`;
`git status --short | grep -v '^??'` lists exactly `ARCHITECTURE.md`.

**Commit** (stage exactly `ARCHITECTURE.md`; message exactly):
```
Document hyprland-surface-v1 in ARCHITECTURE.md

Add section 5.17: how the opacity folds into the alpha multiplier,
what the visible region does and does not do, object lifetime and
errors.
```

---

## Manual tests (need a real session; not runnable by the executor)

1. `WAYLAND_DEBUG=1` any client: the registry lists
   `hyprland_surface_manager_v1` version 2; a flatpak (security-context)
   client sees it too.
2. quickshell with a `PanelWindow` whose `opacity` animates (quickshell uses
   `hyprland_surface_v1.set_opacity` on Hyprland-protocol compositors): the
   bar fades, its blur (if it requests `ext-background-effect`) fades with it.
3. Same with `[effects.opacity] inactive_alpha` < 255 on a window that also
   sets opacity 0.5: the product is visible (darker than either alone).
4. A fullscreen client (e.g. mpv with a quickshell-like test client setting
   opacity 0.99 on it): `TEMA_LOG=debug` shows no direct scanout while < 1.0,
   scanout resumes at 1.0.
5. quickshell with a mask/visible region and blur enabled
   (`[effects.blur] enabled = true`): blur is drawn only behind the visible
   shapes, not over the transparent parts of the layer surface.
6. Kill the client mid-fade: no crash, no leftover state on reconnect.

---

## Risks / things the executor must STOP on

- `SERVER_DECORATION_PLAN.md` lands first in this worktree and also edits
  `src/security_context.rs` (`SANDBOX_ALLOWED_INTERFACES`, the
  generated-names test, `allowed_globals_are_visible`), `src/wayland_objects/mod.rs`,
  `src/globals.rs` and `ARCHITECTURE.md`. The anchors here
  (`"ext_background_effect_manager_v1",`, the `ExtBackgroundEffectManagerV1`
  test line, the `zwp_input_timestamps_manager_v1` assertion, the track-C
  marker / `] {`, `## 6.`) were chosen to survive its additions. If an anchor
  is missing or appears twice, stop.
- If `SERVER_DECORATION_PLAN.md` touched `wl_surface.rs` near `Pending`,
  `cleanup_extension_objects` or `has_background_effect_object`, an anchor of
  1f may have moved or changed: stop on any mismatch.
- `test_client_and_dispatcher` takes a `u64`; the fixture uses
  `client_id: u64`. If its signature differs, stop.
- If `cargo test hyprland_surface` counts differ from 18 (Phase 1) / 19
  (Phase 2), stop and report the list.
- `WlSurface::clear_failed_surface_commit` does `self.pending = Pending::default()`.
  This is present on purpose: it resets the new `hyprland_opacity` and
  `visible_region` fields exactly like `alpha_multiplier`, and it only runs
  after a protocol error on a surface whose client is being disconnected.
  **Do nothing** about it; it is not a stop condition.
- Do not touch the renderers (`src/render/**`, `src/drm.rs`): opacity reaches
  them through `alpha_multiplier`. If a build error points there, stop.
