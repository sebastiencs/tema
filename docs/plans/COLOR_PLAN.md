# tema: alpha-modifier-v1, color-management-v1 and color-representation-v1 — implementation plan

## Goal

Support three staging protocols:

| Protocol | Global | What it lets a client do |
|---|---|---|
| `alpha-modifier-v1` | `wp_alpha_modifier_v1` v1 | Multiply a surface's alpha by a factor without redrawing (mpv/OBS/video players fading). |
| `color-management-v1` | `wp_color_manager_v1` v3 | Tag a surface with an image description (primaries, transfer function, luminances); query output and preferred descriptions. |
| `color-representation-v1` | `wp_color_representation_manager_v1` v1 | Declare alpha mode (premultiplied electrical/optical, straight), YCbCr matrix coefficients + range, chroma siting. |

Each phase below is meant to be handed to an implementer **one at a time**.
Every phase must leave the tree building, `cargo test` green, and the
compositor usable. Phases are ordered; do not skip ahead.

## Decisions (settled, do not revisit)

- **Both renderers.** Color conversion lands in **both** the GLES renderer
  (`src/render/gles/`, shaders in `src/shaders/`) and the Vulkan renderer
  (`src/render/vulkan/`, shaders in `src/render/vulkan/shaders/`). The GLSL
  color math lives once in a shared snippet (Phase 5) and both renderers
  include it. `src/render/vulkan/compare.rs` (GL vs Vulkan pixel comparison)
  is the parity test harness and gets new cases for every shader phase.
- **SDR first, HDR later.** Phases 1–17 deliver everything on an 8-bit SDR
  output: tagged content (including PQ/HDR content) is converted *down* to the
  output's SDR description. HDR output (10-bit scanout, PQ, `Colorspace`,
  `HDR_OUTPUT_METADATA`, EDID CTA-861 parsing, tone mapping) is Part F, phases
  18–22, done later.
- **New client buffer formats:** 10-bit RGB, FP16 RGB, and YUV (NV12, P010) —
  Part D. YUV gets real color-representation support (BT.601/709/2020,
  limited/full range, chroma siting) with conversion in **our** shaders, not
  the driver's.
- **Blend in the output encoding.** Each surface is converted to the output's
  image description in its own draw and blended directly into the
  framebuffer, as today. No intermediate FP16 blend buffer (optional Phase 22).
- **Default description for untagged content:** sRGB primaries, **gamma 2.2**
  TF, luminances min 0.2 / max 80 / reference 80 cd/m². The default SDR output
  description is the same. So untagged content on a default output is an
  identity transform and must take the **existing shader path with zero extra
  cost** (this is the case for >99% of frames — protect it).
  (jay and KWin do the same; Hyprland defaults to piecewise sRGB.)
- **Spec-exact protocol errors.** Use the error enums from each XML (jay sends a
  generic `wl_display` error for everything; don't copy that). Objects whose
  `wl_surface` is gone become inert and raise the protocol's `inert` error
  where the XML defines one.
- **Surface state is double-buffered** through tema's existing commit
  machinery, exactly like `presentation_hint` (tearing-control). Hyprland gets
  this wrong (applies image descriptions immediately) — don't copy it.
- **No ICC.** `icc_v2_v4` is not advertised; `create_icc_creator` raises
  `unsupported_feature`.
- **No HLG and no xvYCC** in the first pass (not advertised). jay does the same.
- **Render intents:** advertise `perceptual`, `relative`, `relative_bpc`,
  `absolute_no_adaptation` (v≥2). Without tone mapping, perceptual behaves like
  `relative_bpc` (jay does exactly this). `saturation` and `absolute` are not
  advertised and raise `render_intent`.
- **Alpha multiplier precision:** keep the raw `u32` protocol value
  (`u32::MAX` = 1.0) all the way to the renderer. Don't round it into the
  existing `u8` alpha.
- **Input is not affected by the alpha multiplier** (a fully transparent
  surface still receives input). The spec says nothing; Hyprland drops input
  at alpha 0, jay doesn't. Keep it simple.

## References

| What | jay (`~/github/jay`) | Hyprland (`~/github/Hyprland/src`) |
|---|---|---|
| Alpha modifier | `src/ifs/wp_alpha_modifier_v1.rs`, `src/ifs/wl_surface/wp_alpha_modifier_surface_v1.rs` | `protocols/AlphaModifier.cpp` |
| Color manager global, capabilities | `src/ifs/color_management/wp_color_manager_v1.rs` (`send_capabilities` l.98-142) | `protocols/ColorManagement.cpp:13-69` |
| Parametric creator | `src/ifs/color_management/wp_image_description_creator_params_v1.rs` | `protocols/ColorManagement.cpp:541-743` |
| Image description / info | `wp_image_description_v1.rs`, `wp_image_description_info_v1.rs` | `ColorManagement.cpp:763-865` |
| Description interning, ids | `src/cmm/cmm_manager.rs`, `cmm_description.rs` | `helpers/cm/ColorManagement.cpp:87-100` (never frees — don't copy) |
| Primaries / matrices / Bradford | `src/cmm/cmm_transform.rs:230-276`, tests `src/cmm/cmm_tests.rs` | `helpers/cm/ColorManagement.cpp:180-216` |
| Luminance mapping | `src/cmm/cmm_luminance.rs:88-119` (`white_balance`) | `render/Renderer.cpp:2138-2216` |
| TF shader code | `src/gfx_apis/vulkan/shaders/eotfs.glsl`, `tex.frag:17-49` | `shaders/glsl/cm_helpers.glsl`, `CM.glsl`, `tonemap.glsl` |
| Color representation | `src/ifs/wp_color_representation_manager_v1.rs`, `wl_surface/wp_color_representation_surface_v1.rs` | not implemented |
| Surface pending/merge | `src/ifs/wl_surface.rs` `PendingState` l.555-634, `apply_state` l.1460-1495 | — |
| Output description | `src/tree/output.rs:2075-2137` | `output/Monitor.cpp:514-591`, `2406-2426` |
| HDR KMS props | `backends/metal/transaction.rs:777-830` | aquamarine `src/backend/drm/impl/Atomic.cpp:150-160, 402-420` |
| Alpha modifier integration test | `src/it/tests/t2024_03_18_alpha_modifier.rs` | — |

Protocol XMLs (host): `/usr/share/wayland-protocols/staging/{alpha-modifier,color-management,color-representation}/*.xml`.
**Read the XML for each interface before implementing it**; it is the source
of truth for enum values, error codes and `since` versions. The primaries
chromaticities and TF definitions in the XML descriptions are authoritative
over the tables below.

## What already exists in tema (reuse, do not rebuild)

- **Protocol codegen:** `src/protocol.rs` has the three XML paths commented out
  (around l.404-406). Uncomment and run
  `cargo test regenerate_protocol_generated -- --ignored` to rewrite
  `src/protocol_generated.rs`.
- **Global registration:** `src/globals.rs` `Globals::initialize`.
- **Template for a per-surface extension object:**
  `src/wayland_objects/wp_tearing_control_manager_v1.rs` +
  `wp_tearing_control_v1.rs`. `WlSurface` keeps
  `tearing_control_object: Option<Resolved<WpTearingControlV1Id>>`
  (`wl_surface.rs:219`, setters at l.1276-1310), and a double-buffered value
  `presentation_hint` that flows through **every** state carrier:
  `Pending` (l.252) → `SurfaceCommitPayload` (l.293) → `CachedCommit`
  (subsurface sync, merge at ~l.1704) → `BlockedSurfaceState` (l.391, acquire
  fence wait) → `OnScreen` (l.328). **Every new double-buffered field must be
  added at every place `presentation_hint` appears** (`rg presentation_hint
  src/wayland_objects/wl_surface.rs` — about 20 sites, including tests).
- **Render snapshot:** `SurfaceRenderState` (`wl_surface.rs:376`) is what the
  scene reads per surface. It is built in `wl_surface.rs` (~l.3001) and in
  `capture.rs` (~l.1778-1800, capture has its own snapshot path — keep both in
  sync).
- **Scene → recipe:** `src/drm.rs`: surface snapshots become `SceneItem`
  (l.292; built ~l.7090-7175), then `scene_item_to_texture_element`
  (l.8413) → `TextureElement` (`src/render/recipe.rs`). `TextureElement`
  already carries `alpha: u8` (window opacity/fade) and `blend: bool`.
- **Alpha in shaders:** Vulkan `src/render/vulkan/shaders/texture.frag`
  (`color *= draw.alpha`, uniform block `Draw`), GLES
  `src/shaders/texture_clip.frag` (GLSL ES 1.00), set up in
  `src/render/gles/pipeline.rs` (~l.300 enables blending when
  `blend || alpha < 255`; shaders loaded at l.1101) and
  `src/render/vulkan/draw.rs` (~l.383-431, 655-800).
- **Direct scanout gating:** `drm.rs` ~l.7110-7135
  (`surface_allows_direct_scanout(root_clip, alpha)`, `!buffer.format().has_alpha`, …).
- **Formats:** `src/drm.rs` l.76-124 (`Format`, `ARGB8888`, `XRGB8888`,
  `FORMATS`, `FORMATS_MAP`, `KNOWN_FORMATS`), `wl_shm.rs:20` (`SHM_FORMATS`),
  `zwp_linux_buffer_params_v1.rs:77`, GLES `render/gles/import.rs`
  (`gl_upload_format`, EGL import, `TEXTURE_EXTERNAL_OES` when external-only),
  GLES dmabuf plane keys `render/gles/context.rs:149-183`, format query
  `context.rs:258`, Vulkan `render/vulkan/format.rs` (`query_formats`,
  `vk_format`), Vulkan import `render/vulkan/texture.rs` (already handles
  disjoint multi-plane memory, l.142-169).
- **EDID:** `edid-rs` is parsed in `drm.rs` ~l.4331; `edid.color` gives the
  base-block chromaticities (red/green/blue/white xy). No CTA-861 extension
  parsing exists.
- **Per-output config:** `[output.scales]` / `[output.tearing]` keyed by
  connector (`config.toml.example` l.182-190, `src/config.rs`).
- **Existing CTM protocol:** `hyprland_ctm_control_manager_v1` programs the
  KMS CTM. It is orthogonal; leave it alone.

---

## Reference: color math (all phases use this)

### Transfer functions (decode = encoded → linear, normalized so SDR white = 1.0)

All gamma-type functions are **sign-preserving** (`sign(x) * f(|x|)`) so
extended-range values survive.

| TF | decode (EOTF) | encode (inverse) |
|---|---|---|
| `gamma22` | `x^2.2` | `x^(1/2.2)` |
| `gamma28` | `x^2.8` | `x^(1/2.8)` |
| `compound_power_2_4` (and v1 `srgb`) | `x ≤ 0.04045 ? x/12.92 : ((x+0.055)/1.055)^2.4` | `x ≤ 0.0031308 ? 12.92x : 1.055x^(1/2.4) − 0.055` |
| `bt1886` | `L = a·max(V+b,0)^2.4` with `a=(Lw^(1/2.4)−Lb^(1/2.4))^2.4`, `b=Lb^(1/2.4)/(Lw^(1/2.4)−Lb^(1/2.4))`, normalized by Lw. With `Lb=0` it is plain `V^2.4`. | inverse of that |
| `st240` | `V < 0.0913 ? V/4 : ((V+0.1115)/1.1115)^(1/0.45)` | inverse |
| `ext_linear` | identity | identity |
| `log_100` | `V ≤ 0 ? 0 : 10^((V−1)·2)` | `L < 0.01 ? 0 : 1 + log10(L)/2` |
| `log_316` | `V ≤ 0 ? 0 : 10^((V−1)·2.5)` | `L < sqrt(10)/1000 ? 0 : 1 + log10(L)/2.5` |
| `st428` | `V^2.6 · 52.37/48` | inverse |
| `st2084_pq` | `m1=0.1593017578125, m2=78.84375, c1=0.8359375, c2=18.8515625, c3=18.6875`; `p=E^(1/m2)`; `Y = (max(p−c1,0)/(c2−c3·p))^(1/m1)`; result in units of 10000 cd/m² | `Y^m1` → `((c1+c2·y)/(1+c3·y))^m2` |
| `tf_power` (custom exponent, feature `set_tf_power`) | `x^e`, `e ∈ [1.0, 10.0]` | `x^(1/e)` |

Shader TF code works in **relative** units: after decode, the value is
mapped to cd/m² using the description's luminances (see "Luminance mapping").
For PQ, decoded `Y·10000` is already cd/m².

### Named primaries (CIE 1931 xy; copy from the XML to be safe)

| name | R | G | B | white |
|---|---|---|---|---|
| srgb | .64,.33 | .30,.60 | .15,.06 | D65 .3127,.3290 |
| pal_m | .67,.33 | .21,.71 | .14,.08 | C .310,.316 |
| pal | .64,.33 | .29,.60 | .15,.06 | D65 |
| ntsc | .630,.340 | .310,.595 | .155,.070 | D65 |
| generic_film | .681,.319 | .243,.692 | .145,.049 | C .310,.316 |
| bt2020 | .708,.292 | .170,.797 | .131,.046 | D65 |
| cie1931_xyz | 1,0 | 0,1 | 0,0 | E 1/3,1/3 |
| dci_p3 | .680,.320 | .265,.690 | .150,.060 | .314,.351 |
| display_p3 | .680,.320 | .265,.690 | .150,.060 | D65 |
| adobe_rgb | .64,.33 | .21,.71 | .15,.06 | D65 |

### Matrices

- `rgb_to_xyz(primaries)`: standard construction from xy chromaticities
  (columns = XYZ of each primary, scaled so the white point maps to `Y = 1`).
- Bradford chromatic adaptation between white points:
  `M_B = [[0.8951, 0.2664, −0.1614], [−0.7502, 1.7135, 0.0367], [0.0389, −0.0685, 1.0296]]`;
  `adapt = M_B⁻¹ · diag(dst_lms / src_lms) · M_B`.
- Full linear transform (3×4, the 4th column is the black offset):
  `M = xyz_to_rgb(dst) · white_balance(lum) · adapt(src_wp → dst_wp) · rgb_to_xyz(src)`.
  Skip `adapt` for `absolute_no_adaptation`.
- Cache by `(src linear id, dst linear id, intent)`.
- Unit-test the matrices against known values: sRGB→XYZ, sRGB↔BT.2020,
  and sRGB↔Display P3. jay's `src/cmm/cmm_tests.rs` has reference values.

### Luminance mapping (jay's `white_balance`, same approach as KWin)

With `from = (min, max, white)` and `to = (min, max, white)` in cd/m²:

- `a = (from.max − from.min)/(to.max − to.min) · (to.white − to.min)/(from.white − from.min)`
  (reference white maps to reference white),
- black offset `d = (from.min − to.min)/(to.max − to.min)`, applied along the
  target white point. It is **skipped** for intents with black-point
  compensation (`perceptual`, `relative_bpc`).

The first pass does no tone mapping: HDR content shown on SDR is scaled so its
reference white (203 cd/m² for PQ) lands on SDR white, and everything above
that clips when the value is encoded. This is acceptable until Phase 21.

### Per-pixel shader pipeline (both renderers; from jay `tex.frag:17-49`)

```
c = sample(texture)                       // or YUV → RGB (Part D/E)
if (needs_color_path) {                   // compile-time variant
    rgb = c.rgb
    if (src_has_alpha && mode == PREMUL_ELECTRICAL) rgb /= max(c.a, eps)
    rgb = decode(src_tf, rgb)
    if (src_has_alpha && mode == PREMUL_OPTICAL)   rgb /= max(c.a, eps)
    if (has_matrix) rgb = (M * vec4(rgb, 1)).rgb
    rgb = encode(dst_tf, rgb)
    c.rgb = src_has_alpha ? rgb * c.a : rgb       // re-premultiply in output encoding
} else if (mode == STRAIGHT && src_has_alpha) {
    c.rgb *= c.a
}
c *= alpha * multiplier                   // window opacity × alpha-modifier, last
```

Blending stays premultiplied: `ONE, ONE_MINUS_SRC_ALPHA`.

### YCbCr → RGB (Part D/E)

- Coefficients (Kr, Kb): BT.601 (0.299, 0.114), BT.709 (0.2126, 0.0722),
  BT.2020 (0.2627, 0.0593). `Kg = 1 − Kr − Kb`.
  - `R = Y + 2(1−Kr)·Cr`
  - `B = Y + 2(1−Kb)·Cb`
  - `G = Y − (2Kb(1−Kb)/Kg)·Cb − (2Kr(1−Kr)/Kg)·Cr`
- Range, with `n` = bit depth (8 for NV12, 10 for P010) and `code` = the integer sample value:
  - limited: `Y = (code − 16·2^(n−8)) / (219·2^(n−8))`, `C = (code − 128·2^(n−8)) / (224·2^(n−8))`
  - full: `Y = code / (2^n − 1)`, `C = (code − 2^(n−1)) / (2^n − 1)`
- Sampling returns normalized floats. Recover `code` per container:
  - R8 / GR88 planes: `code = v·255`.
  - P010 R16 / GR1616 planes: data is MSB-aligned, so `code10 = v·65535/64`.
- Fold scale and offset into one 3×4 matrix built on the CPU, so the shader
  does a single `M · vec4(y, cb, cr, 1)`.
- Chroma siting for 4:2:0 (offset in chroma texels, added to the chroma
  texcoord):
  - horizontally co-sited (left): `+0.25`; center: `0`;
  - vertical top: `+0.25`; center: `0`; bottom: `−0.25`.
  - Map the protocol's `chroma_location` enum (H.273 types 0–5) to these. Read
    the XML for its numbering.

---

## Part A — Codegen and alpha-modifier

### Phase 1 — Generate protocol code for all three protocols

- In `src/protocol.rs`, uncomment the three staging XML paths
  (`alpha-modifier-v1.xml`, `color-management-v1.xml`,
  `color-representation-v1.xml`).
- Run `cargo test regenerate_protocol_generated -- --ignored`. This must run
  where `/usr/share/wayland-protocols/staging/` exists (on the host, not in a
  sandbox).
- Check that the generated code has `wp_color_manager_v1` at version 3, and
  that the `uint`/`int` encodings of `set_primaries`, `set_luminances` and the
  64-bit `ready2(hi, lo)` came out correctly.
- `cargo build` and `cargo test`. No behavior change.
- **Done when:** the generated modules exist and the tree builds.

### Phase 2 — `wp_alpha_modifier_v1` protocol objects and double-buffered state

New files: `src/wayland_objects/wp_alpha_modifier_v1.rs` (global + manager)
and `wp_alpha_modifier_surface_v1.rs`. Model them on the tearing-control pair.

- Global v1, registered in `globals.rs`.
- `get_surface(id, surface)`:
  - If the surface already has a live alpha-modifier object, raise
    `wp_alpha_modifier_v1.error.already_constructed`.
  - Store `alpha_modifier_object: Option<Resolved<…>>` on `WlSurface`.
- `set_multiplier(factor: u32)`:
  - If the `wl_surface` is gone, raise
    `wp_alpha_modifier_surface_v1.error.no_surface`.
  - Otherwise set `pending.alpha_multiplier = factor`.
- `destroy`: clear the slot and set `pending.alpha_multiplier = u32::MAX`, so
  the reset applies on the next commit.
- When the `wl_surface` is destroyed, the object must survive in a detached
  state so `set_multiplier` can raise `no_surface`.
- Add `alpha_multiplier: u32` (default `u32::MAX`) to `Pending`,
  `SurfaceCommitPayload`, `BlockedSurfaceState` and `OnScreen`, plus the
  cached-commit merge. Follow every `presentation_hint` site.
- A changed multiplier must damage the whole surface on commit (find how a
  buffer change produces damage and add full-surface damage when only the
  multiplier changed).
- Add `alpha_multiplier: u32` to `SurfaceRenderState`, filled from `OnScreen`,
  in both `wl_surface.rs` and `capture.rs` snapshot builders.
- Tests (unit, in-module, like `wp_tearing_control_manager_v1.rs`):
  - a double `get_surface` raises an error;
  - a value set without a commit is not applied;
  - commit applies it;
  - destroy then commit resets it to `u32::MAX`;
  - on a synchronized subsurface, the value is cached until the parent commits;
  - `set_multiplier` after `wl_surface.destroy` raises `no_surface`.
- **Done when:** state is correct and visible in `SurfaceRenderState`. It does
  not render yet.

### Phase 3 — Render the alpha multiplier (both renderers)

- `SceneItem` and `SceneItemState` (`drm.rs:273-307`): add
  `alpha_multiplier: u32`. It takes part in the scene diff, so a change gives
  damage.
- `TextureElement` (`render/recipe.rs`): add `alpha_multiplier: u32`.
  - Default `u32::MAX` in every constructor: cursor plane, smoke, compare,
    mock, vulkan/mod.rs, draw.rs.
  - `scene_item_to_texture_element` copies it.
- Compute effective alpha `= (alpha as f32 / 255) · (mult as f64 / u32::MAX as f64) as f32` in **one helper** shared by both renderers.
  - Vulkan `draw.rs`: the `alpha` uniform takes the effective value.
  - GLES `pipeline.rs`: same.
  - Blending is enabled when `blend || alpha < 255 || mult < u32::MAX`
    (`gles/pipeline.rs:300`; Vulkan pipeline selection likewise).
  - For opaque formats with a multiplier, output `vec4(rgb·m, m)`; the current
    `color *= alpha` already does this when the sampled alpha is 1.
- **Occlusion:** an item with `alpha_multiplier < u32::MAX` must not be treated
  as opaque. Set `opaque = false` and use an empty `opaque_region`, matching
  what happens for `alpha < 255` (check `scene/visibility.rs` and
  `drm.rs` ~l.7137).
- **Direct scanout:** block when `alpha_multiplier < u32::MAX`, next to
  `surface_allows_direct_scanout(root_clip, alpha)`.
- **Hardware cursor plane:** if the cursor surface has a multiplier, it still
  goes to the cursor plane, but the cursor image upload must apply it, or the
  cursor must fall back to software. Choose whichever is simpler in
  `drm.rs` (`cursor_plane_recipe`). Document the choice.
- Tests:
  - `render/vulkan/compare.rs` gets a case with multiplier `0.51 · u32::MAX`
    on ARGB and on XRGB; GLES and Vulkan must match.
  - Scene tests: the multiplier blocks scanout and is not opaque.
- **Manual check:** `mpv --vo=gpu-next` does not use it; test with
  `weston-simple-shm`-like client or a small test client. Optional:
  Firefox/Chromium video with opacity.
- **Done when:** alpha-modifier works end to end on both renderers.

---

## Part B — Color core (no protocol yet)

### Phase 4 — Pure color math module `src/color/`

No rendering, no protocol. Pure Rust plus unit tests.

- `src/color/mod.rs` and submodules:
  - `tf.rs`: `enum TransferFunction { Gamma22, Gamma28, CompoundPower24, Bt1886 { lb_over_lw: f32 }, St240, ExtLinear, Log100, Log316, St428, St2084Pq, Power(f32) }`, with CPU `decode`/`encode` (f64) matching the table above.
  - `primaries.rs`: `enum NamedPrimaries`, `struct Primaries { r, g, b, w: (f64, f64) }`, named table, `rgb_to_xyz`, `xyz_to_rgb`, Bradford.
  - `luminance.rs`: `struct Luminances { min, max, white }` with per-TF defaults (from jay):
    - PQ: 0 / 10000 / 203, with max forced to `min + 10000`;
    - BT1886: 0.01 / 100 / 100;
    - everything else: 0.2 / 80 / 80.
  - `description.rs`: `struct ImageDescriptionParams { tf, primaries, named_primaries: Option<_>, luminances, target_primaries, target_luminances: (min, max), max_cll: Option<f64>, max_fall: Option<f64> }`.
  - `manager.rs`: `ColorManager` that **interns** descriptions.
    - Keep a `HashMap<key, Weak<ImageDescription>>` so equal params return the same `Rc` and the same identity.
    - Hand out `u64` ids that never repeat and are never 0.
    - Clean up dead `Weak` entries lazily: when the map holds more than 16 entries and over half are dead (jay `cmm_manager.rs` `gc!`).
    - Also intern a "linear part" (everything except TF) so matrices are cached per linear pair.
    - Prebuilt descriptions: `srgb_gamma22()` (the default), `windows_scrgb()`, `windows_bt2100()`. Parameters are in the "References" section and in jay `cmm_manager.rs`.
  - `transform.rs`: `ColorTransform::between(src, dst, intent) -> Option<ColorTransform>`.
    - Returns `None` when the src linear part equals the dst linear part and the TFs are equal, so the identity case is detectable.
    - Otherwise returns the 3×4 matrix plus src/dst TF, cached per `(src_linear_id, dst_linear_id, intent)`.
  - `intent.rs`: `RenderIntent`, with `from_wayland(value, version)`.
- Hang one `ColorManager` off `State`.
- Tests: TF round trips; matrix reference values; interning identity (same params give the same id, different params give different ids); GC.
- **Done when:** `cargo test color::` is green. Nothing calls it yet.

### Phase 5 — Shared GLSL color snippet and shader variant plumbing (identity only)

- Create `src/render/shaders_common/color.glsl` with:
  - `decode_tf(int tf, vec3)` and `encode_tf(int tf, vec3)` for every TF in the table;
  - the pipeline function from "Per-pixel shader pipeline".
  - Write it so it compiles both as Vulkan GLSL 450 and as **GLSL ES 1.00** (the
    GLES shaders have no `#version`). Avoid `uint`, bit operations, `switch`
    and arrays of structs; use `float`/`int` uniforms and `if` chains.
  - Alternatively, move the GLES texture shader to `#version 300 es` if every
    supported GLES context is 3.0. Check `render/gles/context.rs` and decide;
    note the decision in the phase PR.
- **Vulkan:**
  - `build.rs` compiles shaders with shaderc. Add an include callback
    (`CompileOptions::set_include_callback`) so `texture.frag` can
    `#include "color.glsl"`, and add `cargo:rerun-if-changed` for the snippet.
  - Use **specialization constants** for `src_tf`, `dst_tf`, `has_matrix`,
    `alpha_mode` and `yuv_mode`.
  - Extend the pipeline cache in `vulkan/pipeline.rs` with a
    `TexturePipelineKey { blend, src_tf, dst_tf, has_matrix, alpha_mode, yuv_mode }`.
  - Pipelines are created lazily.
  - The matrix and TF parameters go in the `Draw` uniform block (or a second
    UBO).
- **GLES:**
  - Build the fragment source as `"#define SRC_TF n\n#define DST_TF m\n…" + color.glsl + texture_clip.frag` and compile it lazily.
  - Cache programs in a `HashMap<TexturePipelineKey, Program>` in `gles/pipeline.rs`.
- **Recipe:** add `color: Option<Rc<ColorTransform>>` to `TextureElement`.
  `None` means identity and selects **exactly the current shader/pipeline**.
  Keep the key with no defines the default.
- Nothing sets `color` yet.
- Tests: the existing compare tests still pass. Add a test that the identity
  key compiles to the same program as today.
- **Done when:** the plumbing exists and behavior is unchanged.

### Phase 6 — TF + matrix conversion in the Vulkan renderer

- Implement the `has_matrix` / `src_tf` / `dst_tf` variants in
  `vulkan/shaders/texture.frag` through `color.glsl`.
- Upload the 3×4 matrix (std140: three `vec4` rows) and TF parameters:
  Bt1886 `a` and `b`, and the power exponent.
- Solid-color effect elements (border, shadow, dim) stay in sRGB. They only
  need conversion when the output description is not the default (Phase 8).
  Convert their RGBA on the CPU with `src/color` and leave the shaders alone
  (jay `apply_to_color`).
- Tests (compare/readback): render a known pixel through a few transforms and
  compare to CPU `src/color` output within ±1/255. Use these transforms:
  - sRGB → Display P3;
  - PQ (203 nits white) → sRGB, with white staying white;
  - ext_linear (scRGB 1.0) → sRGB.

### Phase 7 — Same conversion in the GLES renderer, plus parity tests

- Same as Phase 6 in `src/shaders/texture_clip.frag` and `gles/pipeline.rs`.
- Add `compare.rs` cases for each transform from Phase 6, running on GL and
  Vulkan, with a maximum difference of 1/255.
- **Done when:** both renderers produce the same pixels for color transforms.

### Phase 8 — Output image descriptions

- Each output gets an `Rc<ImageDescription>` computed from config:
  - New per-output config `[output.color]`, keyed by connector like
    `[output.tearing]`:
    - `tf = "gamma22" | "srgb"` (default gamma22);
    - `primaries = "srgb" | "edid"` (default srgb). `edid` uses `edid.color`
      from `edid-rs` and falls back to srgb when it is absent or nonsense;
    - `sdr_white = 80`, the luminance reference (keep it simple: min 0.2,
      max = white).
  - Document all of these in `config.toml.example`.
  - Recompute on hotplug and config reload. When the id changes, damage the
    whole output and fire an internal "output description changed"
    notification. Phase 10 uses it for `image_description_changed`;
    feedback objects use it too.
- The frame builder passes the output description to recipe building.
  `TextureElement.color` stays `None` for surfaces for now, but solid effect
  colors are converted when the output is non-default.
- Screen capture (`capture.rs`, screencopy, ext-image-copy-capture) reads the
  output-encoded buffer. Capture clients get output-encoded pixels and no
  conversion is done. Document that.
- **Done when:** `primaries = "edid"` on a wide-gamut screen makes borders and
  shadows convert, and untagged surfaces stay passthrough. This is a known,
  intended limit: untagged surfaces only get converted once Phase 11 lands.

---

## Part C — color-management-v1 protocol

### Phase 9 — `wp_color_manager_v1` global, parametric creator, image descriptions

New directory `src/wayland_objects/color_management/`:

- `wp_color_manager_v1.rs`: global **v3**, exposed when `[color_management] enabled = true` (default **true**; new config section).
  - On bind, send the supported intents (see Decisions).
  - Send features: `parametric`, `set_primaries`, `set_tf_power`, `set_luminances`, `set_mastering_display_primaries`, `extended_target_volume`, `windows_scrgb`, and `windows_bt2100` (v≥3).
  - Send transfer functions: bt1886, gamma22, gamma28, st240, ext_linear, log_100, log_316, st2084_pq, st428.
    - v1 only: `srgb` and `ext_srgb`. Map both to `CompoundPower24` internally; ext_srgb is sign-mirrored, which the TF already handles.
    - v≥2: `compound_power_2_4`.
  - Send all ten named primaries, then `done`.
  - Requests:
    - `create_parametric_creator`.
    - `create_windows_scrgb` and `create_windows_bt2100`: return a prebuilt description immediately ready.
    - `create_icc_creator`: raises `unsupported_feature`.
    - `get_image_description(reference)` (v≥2): see the reference object below.
    - `get_output`, `get_surface` and `get_surface_feedback` are created in Phase 10. This phase can raise a TODO protocol error, or Phases 9 and 10 can ship together.
- `wp_image_description_creator_params_v1.rs`:
  - Each `set_*` can only be called once; a second call raises the matching `already_set` error.
  - Validate ranges and raise:
    - `invalid_tf` for an unknown or unadvertised TF;
    - `invalid_primaries_named`;
    - `invalid_luminance` when `max ≤ min` or `white ≤ min`. `min` is in units of 1e-4 cd/m²; primaries are in units of 1e-6.
  - `set_tf_power`: the exponent is ×10000 and must be in [10000, 100000]. Collapse 1.0, 2.2 and 2.8 to named TFs.
  - `create`:
    - Requires TF and primaries, or raises `incomplete_set`.
    - Default luminances come from the TF.
    - Target primaries and luminance default to the primaries and luminances.
    - A `max_cll` or `max_fall` of 0 means unset.
    - Interns through `ColorManager`, creates `wp_image_description_v1`, sends `ready` / `ready2` **synchronously**, and destroys the creator.
- `wp_image_description_v1.rs`:
  - Holds `Option<Rc<ImageDescription>>`; `None` means failed.
  - v1 sends `ready(u32)`; if the id does not fit in 32 bits, send `failed(low_version)`, as Hyprland does. v≥2 sends `ready2(hi, lo)`.
  - `get_information`:
    - Allowed only for descriptions that came from an output, from feedback, or from a reference copy; otherwise `no_information`. On a failed object: `not_ready`.
    - Sends `primaries`, `primaries_named`, `tf_named` or `tf_power`, `luminances`, `target_primaries`, `target_luminance`, `target_max_cll` and `target_max_fall` if set, then `done`. This order follows the XML.
- `wp_image_description_info_v1.rs`: an object that only sends events, destroyed after `done`.
- `wp_image_description_reference_v1.rs` (v≥2): holds the `Rc`. `get_image_description(reference)` copies the description and its "information allowed" flag.
- Tests: every error path; interning (equal params give equal identity); v1 vs v2 event shapes.

### Phase 10 — Output, surface and feedback objects (double-buffered surface state)

- `wp_color_management_output_v1`:
  - `get_image_description` returns the output's current description, with information allowed. If the `wl_output` global is gone, send `failed(no_output)`.
  - Send `image_description_changed` on the Phase 8 notification.
- `wp_color_management_surface_v1`:
  - `get_surface` raises `surface_exists` if the surface already has one.
  - `set_image_description(desc, intent)`:
    - Unsupported intent → `render_intent`.
    - Failed or not-ready description → `image_description`.
    - Otherwise `pending.color = Some(Some((desc, intent)))`.
  - `unset_image_description` and `destroy` set `pending.color = Some(None)`.
  - Use the same outer `Option` meaning "changed this commit" as jay's `PendingState`, so the cached-commit merge is latest-wins.
  - Requests after the `wl_surface` is destroyed raise `inert`.
  - Add the field to every state carrier, like `alpha_multiplier`.
  - `OnScreen.color: Option<(Rc<ImageDescription>, RenderIntent)>`.
  - `SurfaceRenderState` gets `color_description: Rc<ImageDescription>`, defaulting to `srgb_gamma22`, and `render_intent`.
  - A changed description id must damage the whole surface.
- `wp_color_management_surface_feedback_v1`:
  - `get_preferred` and `get_preferred_parametric` return the preferred description, information allowed, ready synchronously. If the surface is gone, raise `inert`.
  - The preferred description is the description of the surface's primary output (`active_output` in `WlSurface`), or the default when there is none.
  - Send `preferred_changed` (v1, u32 id) or `preferred_changed2` (v≥2, u64) when the surface's primary output changes to one with a different description id, or when that output's description changes. Hook this where `preferred_buffer_scale_sent` is handled; keep a `preferred_description_sent: Option<u64>` field.
- Tests: double-buffering, including the synchronized subsurface case; errors; `inert`; a feedback event on output change.

### Phase 11 — Render tagged surfaces

- In `drm.rs`, surface snapshot → `SceneItem` → `TextureElement`: set
  `color = ColorTransform::between(surface_desc, output_desc, intent)`, with
  `None` for identity. The scene diff key includes the src description id
  (output description changes already fully damage the output).
- Untagged surfaces on a non-default output now also convert (default
  description → output description). That completes Phase 8.
- **Direct scanout:** block when `color.is_some()`, i.e. the surface
  description is not identical to the output description. KMS color pipelines
  are out of scope.
- **Opaque/occlusion:** unchanged; a conversion does not change coverage.
- Capture paths: same as Phase 8. Captured frames stay in the output encoding.
- Manual test:
  - `mpv --vo=gpu-next --target-colorspace-hint=yes` on HDR10 content: should
    look correctly exposed (tone-scaled) on SDR.
  - Chromium or Firefox with `--enable-features=WaylandWpColorManagerV1`.
  - `weston-color` test clients if available.
  - Also use `wayland-info` to confirm the advertised capabilities.
- **Done when:** color-management-v1 is complete for SDR outputs.

---

## Part D — New client buffer formats

### Phase 12 — Format table refactor

- Turn `Format` (`drm.rs:76`) into a richer description:
  - `name`, `drm: DrmFourcc`, `wayland_shm_id: Option<u32>`;
  - `kind: FormatKind { Rgb8, Rgb10, Fp16, Yuv { planes: u8, sub_x: u8, sub_y: u8, bits: u8 } }`;
  - `has_alpha`, `bpp` (for single-plane formats), `external_only_guess`.
- Split the lists:
  - `CLIENT_FORMATS`: what clients may submit;
  - `OUTPUT_FORMATS`: what tema renders into or scans out. It is still only XRGB8888/ARGB8888 until Part F.
  - Replace `KNOWN_FORMATS` uses with the right list. Callers: `gbm.rs:346`, `drm.rs:2473/2501/4244/4262`, `zwp_linux_buffer_params_v1.rs:77`, `gles/context.rs:258`, `wl_shm.rs`.
- The dmabuf formats advertised to clients (`zwp_linux_dmabuf_v1` / feedback)
  must be the intersection of `CLIENT_FORMATS` and what the **active renderer**
  can sample:
  - GLES: `eglQueryDmaBufFormatsEXT` / modifiers;
  - Vulkan: `query_formats` in `vulkan/format.rs`.
  - Add a `Renderer::sampleable_formats()` method if one does not exist.
- No new formats yet. This is a pure refactor and behavior is unchanged.

### Phase 13 — 10-bit RGB (`ARGB2101010`, `XRGB2101010`, `ABGR2101010`, `XBGR2101010`)

- dmabuf:
  - GLES: EGL import handles these formats when the driver lists them.
  - Vulkan `vk_format`:
    - `A2R10G10B10_UNORM_PACK32` for ARGB2101010 and XRGB2101010;
    - `A2B10G10R10_UNORM_PACK32` for ABGR2101010 and XBGR2101010;
    - for X formats, swizzle alpha to ONE (`resources.rs:531` `component_mapping(opaque_alpha)` already exists).
- wl_shm:
  - GLES upload `GL_RGB10_A2` / `GL_UNSIGNED_INT_2_10_10_10_REV`. This is ABGR order in memory, so ARGB variants need an R/B swizzle (`GL_TEXTURE_SWIZZLE_*` on ES3, or swap in the shader).
  - Vulkan: the formats above.
- Direct scanout keeps working when the primary plane supports the format,
  because the plane format check is generic.
- Tests: compare-test a 10-bit gradient on both renderers.

### Phase 14 — FP16 (`ABGR16161616F`, `XBGR16161616F`)

- Vulkan: `R16G16B16A16_SFLOAT`.
- GLES: `RGBA16F` sampling is core in ES 3.0. For wl_shm upload `GL_HALF_FLOAT`. Gate on the GL version or extension and do not advertise the format when it is missing.
- Values above 1.0 must reach the shader unclamped. Only the final encode clamps.
- Typical producers: scRGB clients (`create_windows_scrgb` + FP16) and games via Proton/DXVK HDR.
- Tests: an FP16 surface tagged `windows_scrgb` with value 1.0 must equal sRGB white on the output.

### Phase 15 — YUV import (NV12, P010) with shader conversion

- dmabuf only. YUV on wl_shm is optional; skip it.
- **Import each plane as its own single-channel texture**, so tema controls the conversion matrix instead of the driver.
  - GLES: one EGLImage per plane, using DRM formats `R8` + `GR88` for NV12 and `R16` + `GR1616` for P010, with each plane's own fd/offset/pitch/modifier. Bind both as `TEXTURE_2D`; there is no external OES.
  - Vulkan: import the multi-planar image (`G8_B8R8_2PLANE_420_UNORM`, `G10X6_B10X6R10X6_2PLANE_420_UNORM_3PACK16`). Create **per-plane image views** (`VK_IMAGE_ASPECT_PLANE_0/1_BIT` with `R8_UNORM` / `R8G8_UNORM` or `R16_UNORM` / `R16G16_UNORM`) with `MUTABLE_FORMAT` + `EXTENDED_USAGE`. Do **not** use `VkSamplerYcbcrConversion`, so both renderers share the same math. If per-plane views turn out impossible on a driver, fall back to not advertising YUV on Vulkan.
  - Texture trait: a `Texture` can now carry 1 or 2 sampled planes. Add a second sampler binding to both pipelines (`yuv_mode` variant from Phase 5).
- Shader: when `yuv_mode != 0`, sample Y from plane 0 and CbCr from plane 1 at the chroma-offset texcoord, apply the YCbCr matrix, then continue with the color pipeline. The source TF defaults to the surface description.
- Default representation when the client says nothing: **BT.709, limited range, chroma left/center (type 0)** for all YUV. Note: Mesa's EGL default is BT.601. Pick BT.709 and document it; color-representation lets clients override it.
- YUV is always opaque (no alpha plane in NV12/P010). `has_alpha = false`.
- **Direct scanout:** block for YUV (planes would need `COLOR_ENCODING` / `COLOR_RANGE`; later work).
- Tests: compare-test NV12 and P010 buffers with known Y/Cb/Cr values (BT.709 limited) against CPU-computed RGB on both renderers; check chroma siting with a 2×2 checker.

---

## Part E — color-representation-v1

### Phase 16 — `wp_color_representation_manager_v1` + surface + rendering

- Global v1. On bind, send:
  - `supported_alpha_mode` for `premultiplied_electrical`, `premultiplied_optical` and `straight` (both renderers support all three through the Phase 5 shader);
  - `supported_coefficients_and_ranges` for:
    - `identity`/`full` (RGB),
    - `bt601`/`limited`, `bt601`/`full`,
    - `bt709`/`limited`, `bt709`/`full`,
    - `bt2020`/`limited`, `bt2020`/`full`.
    Only send pairs the shader implements. Do not advertise `fcc`, `smpte240`, `bt2020_cl` or `ictcp`.
  - Then `done`.
- `get_surface`: `surface_exists` if the surface already has one.
- Requests on `wp_color_representation_surface_v1`:
  - `set_alpha_mode`: an unadvertised mode raises `alpha_mode`.
  - `set_coefficients_and_range`: an unadvertised pair raises `coefficients`.
  - `set_chroma_location`: an invalid value raises `chroma_location`.
  - After `wl_surface` destroy: `inert`.
  - `destroy` resets all three fields to unset on the next commit.
- Double-buffered fields (outer `Option` = "changed"):
  `alpha_mode`, `coefficients_and_range`, `chroma_location`. Add them to every
  state carrier, plus `SurfaceRenderState`.
- **Commit-time validation:** the XML defines an error when the committed
  buffer's format is incompatible with the coefficients, e.g. a YUV matrix on
  an RGB buffer or `identity` on YUV. Check the exact error name and the
  wording on when it applies. Validate in the commit path where the buffer
  format is known.
- Rendering:
  - `alpha_mode` → shader `alpha_mode`. Opaque formats force premultiplied
    electrical in the pipeline key.
  - Coefficients/range → the CPU-built YCbCr matrix.
  - Chroma location → texcoord offset.
  - Unset fields use the Phase 15 defaults.
- **Direct scanout:** block unless `alpha_mode == premultiplied_electrical`
  or the buffer is opaque (jay `prepare_direct_scanout`).
- Tests:
  - errors;
  - straight vs premultiplied: a half-transparent red pixel must give identical output;
  - optical premultiplication with a non-identity TF;
  - BT.601 vs BT.709 on the same NV12 buffer give different, CPU-matching results.
- **Done when:** all three protocols work on SDR outputs. Advertise in README.

### Phase 17 — Hardening pass

- Fuzz-ish unit tests on the parametric creator: extreme primaries, NaN-inducing chromaticities with y = 0, and luminance edge cases. Reject with `invalid_*` errors; never panic. Guard every matrix inversion: a singular matrix raises `invalid_primaries`, or the closest matching error from the XML.
- Bound memory: interning `Weak` GC works under a client creating 100k descriptions.
- Pipeline/program cache bounded or keyed on a small enum space. Confirm the key space is finite.
- Check every new state carrier is covered by the subsurface-sync and blocked-commit tests.
- Profile: the untagged, default-output path must have no measurable cost compared to before Part B.

---

## Part F — HDR output (later; each phase optional and independent where possible)

### Phase 18 — EDID CTA-861 parsing

- Parse the CTA extension blocks, either in `edid-rs` (the user's fork) or in a small module in tema:
  - **HDR Static Metadata Data Block** (extended tag 6): supported EOTFs (SDR, HDR, PQ, HLG), desired max luminance, max frame-average luminance and min luminance. The luminance encodings are `50·2^(cv/32)` for max and FALL, and `max·(cv/255)²/100` for min.
  - **Colorimetry Data Block** (extended tag 5): the BT2020_RGB / BT2020_YCC bits.
- Store the results on the connector (`drm.rs` ~l.4331).
- Unit tests with real EDID dumps (collect a few under `tests/data/edid/`).

### Phase 19 — 10-bit output buffers

- Add `XRGB2101010` and `XBGR2101010` to `OUTPUT_FORMATS`. Prefer them when an output is in HDR mode, or when a per-output `bitdepth = 10` is set.
- Set the connector `max bpc` property.
- Both renderers render into 10-bit targets: GLES GBM surface format, Vulkan `A2R10G10B10`.
- On allocation failure or a failed atomic test, fall back to 8-bit.
- Capture: screencopy formats must follow the output format or convert. Check `capture.rs` / screencopy format negotiation.

### Phase 20 — HDR (PQ) output mode

- Per-output config: `[output.color] mode = "sdr" | "hdr"`, plus `sdr_white` (default 203 in HDR) and optional luminance overrides.
- HDR output description: PQ, BT.2020 primaries, luminances 0.005 / EDID max / 203, and target primaries from the EDID chromaticities. This follows jay `output.rs:2075-2137` and Hyprland `getHDRImageDescription`.
- KMS:
  - connector `Colorspace = BT2020_RGB`;
  - `HDR_OUTPUT_METADATA` blob: eotf = 2 (PQ), primaries and white ×50000, max mastering luminance in nits, min ×10000, maxCLL and maxFALL from the EDID;
  - blob 0 for SDR. **Never** send an SDR metadata blob (jay e8309ea0).
  - Only change the blob when it actually differs, because any change forces a modeset (Hyprland 8a24bb3bb had an inverted equality check that modeset every frame).
- Only allow HDR when the EDID says PQ + BT2020 and the connector has both properties.
- Untagged SDR content maps reference white to `sdr_white` through the normal transform. The luminance mapping already handles that.
- Feedback and preferred descriptions now report the HDR description. Fire output description changes.
- Direct scanout of a PQ BT.2020 surface on an HDR output is identity, so it works automatically.

### Phase 21 — Tone mapping

- Add a `tonemap` shader variant used when the source max luminance (target max luminance or max_cll) is above `1.01 ×` the destination max. Use Hyprland's PQ-ICtCp curve (`tonemap.glsl`) or a simple BT.2390 EETF. Do it in both renderers with compare tests.
- `perceptual` uses tone mapping; the relative intents clip.

### Phase 22 (optional) — FP16 linear blend buffer

- An FP16 intermediate with a final conversion pass, for correct translucency in HDR. Use jay's region-based elision (`elide_blend_buffer1/2`, `create_regions`) so opaque-only areas skip it.

## Out of scope

- ICC profiles: both the client ICC creator and output ICC/VCGT.
- KMS plane color pipelines (colorops) for color-converting direct scanout.
- HLG and xvYCC transfer functions. HLG output metadata.
- YUV direct scanout (`COLOR_ENCODING` / `COLOR_RANGE` plane properties).
- Auto-HDR (switching an output to HDR when a fullscreen HDR client appears; Hyprland `cm_auto_hdr`).
- Tagging captured frames with a color description (xx-image-capture color management).
