## Structure of the color path

Each surface carries an interned `ImageDescription` (`src/color/manager.rs`); untagged surfaces use a thread-local sRGB gamma 2.2 description. Per scene item, `surface_output_color` (`src/drm.rs:10924`) calls `ColorTransform::between(surface, output, intent)`, which returns `None` (identity shader, direct-scanout eligible) when the linear-part id and TF match. Otherwise it returns a 3x4 f64 matrix `dst.rgb_from_xyz · white_balance · bradford · src.xyz_from_rgb`, plus an optional ICtCp tone map for Perceptual. `render/color_pipeline.rs` turns that into a shader variant key (TF ids, has_matrix, alpha mode, yuv mode, tonemap) and row-vector uniforms. GLES and Vulkan upload the same rows in the same order and both run `color.glsl::apply_color` (unpremultiply, decode, matrix, tonemap, encode, premultiply). SDR outputs blend in the output encoding. PQ outputs route translucent regions through an FP16 linear buffer (`render/blend.rs`) and encode them back in a copy pass. Effect colors are mapped on the CPU (`map_effect_colors`). KMS side: HDR infoframe plus Colorspace are decided at output init or config refresh; GAMMA_LUT and CTM come from the wlr-gamma and hyprland-ctm protocols.

I found no defect in: row/column conventions, Bradford, the primaries matrices, YUV coefficients and range/siting, PQ constants, BT.1886, the std140 layout, infoframe byte layout and units, `color_matrix_fixed_point`, CTA bounds checks, or ICC fd handling.

## Findings

### 1. Non-surface textures are drawn unconverted on any non-sRGB-gamma-2.2 output
- **Severity / confidence:** major (HDR mode) / high
- **Where:**
  - `src/drm.rs:9802-9813`: `if named { ... return Some(build_named_cursor_plane_request(...)) }` has no output-description check, unlike the surface path at 9732-9740.
  - `src/drm.rs:1538`: `cursor_plane_recipe` sets `color: None`.
  - `src/drm.rs:8952`: software named cursor item, `color: None`.
  - `src/drm.rs:10416` and `10498`: closing-snapshot capture elements and the snapshot item, `color: None`.
  - `src/drm.rs:8616-8643`: lock blank `[255,0,0,255]`, `color: None`.
  - `src/render/mod.rs:13`: `OUTPUT_BACKGROUND` is used raw by `gles/pipeline.rs:1644` and `vulkan/resources.rs:428`.
- **Scenario:** output in `mode = "hdr"` (PQ/BT.2020). The theme cursor's sRGB bytes are written as PQ code values on both the cursor plane and the software path, so sRGB white 1.0 becomes PQ 1.0 = 10000 cd/m² instead of 203. A closing window's snapshot is captured in surface encoding and composited as if it were PQ, giving an over-bright flash for the length of the close animation. The red lock blank becomes peak BT.2020 red. The 40/255 background becomes about 0.5 nit instead of about 3.4.
- **Also affects:** SDR outputs with `primaries = "edid"`, `tf = "srgb"`, or a white other than 80, with a smaller error.
- **Linear-blend pass:** `retarget_color(None)` decodes these with the output TF, so the wrong assumption is consistent there too.
- **Fix direction:** give these items `ColorTransform::between(srgb_gamma22, output, Perceptual)`, decline the cursor plane when that is `Some`, and map the clear color like the effect colors.

### 2. A changed HDR infoframe reuses the old blob, so the new metadata never reaches the connector
- **Severity / confidence:** major / high
- **Where:** `src/drm.rs:2752-2763`:
  `let blob_id = if held.is_some() && self.output(drm_crtc_id).unwrap().desired_hdr == Some(bytes) { held.unwrap() } else { create... }`
- **Why:** `bytes` comes from `hdr_property_update(programmed, desired_hdr)`, so `desired_hdr == Some(bytes)` is always true. `set_output_hdr` (2552-2573) does not clear `held_hdr_blob`.
- **Scenario:** HDR is on and a config reload changes `max_luminance`, `min_luminance` or `max_fall`, moving On(old) to On(new). The commit writes the same blob id holding the old bytes. `finish_output_color_commit` (2832-2840) then records `programmed_hdr = On(new)` with `new_hdr_blob = None`. The display keeps the old infoframe while clients and the output description see the new volume.
- **Fix direction:** store the bytes alongside the held blob and reuse only when they equal `bytes`, or drop the held blob in `set_output_hdr`.

### 3. VT restore does not re-program HDR, GAMMA_LUT or CTM
- **Severity / confidence:** major / high on the code, medium on what a given other DRM master leaves behind
- **Where:** `src/drm.rs:3371-3372` resets only `output.programmed_content_type = None` ("Another DRM master may have changed it"). `programmed_hdr`, `gamma_dirty` and `ctm_dirty` are untouched; the only write of `gamma_dirty = true` is 2524. `refresh_retained_output` (3395-3455) and `modeset_request` (3521-3578) carry no color properties.
- **Scenario:** tema in HDR, switch to a VT whose master sets Colorspace=Default and metadata 0 (or its own gamma), then switch back. `hdr_property_update(Some(On(b)), Some(b))` is `None`, so tema scans out PQ pixels on an SDR-signalled link. Night-light gamma is lost the same way. A set CTM survives because it is re-added every frame (2661); a cleared one stays stale.
- **Fix direction:** in `arm_tested_crtc_restore`, set `programmed_hdr = None` and mark gamma and CTM dirty when set. Write explicit Off/0 when desired is SDR.

### 4. HDR signalling is neither reset on exit nor normalised at startup
- **Severity / confidence:** minor-major / medium
- **Where:** `src/drm.rs:526-548` (`Drop` only destroys `held_hdr_blob`) and `src/drm.rs:626` (`(None, None) => None`).
- **Scenario:** after tema exits or hands over the VT, Colorspace=BT2020_RGB and the PQ infoframe stay on the connector for fbcon or the next compositor. Conversely, tema starting in SDR after a compositor that left HDR on never writes Default/0 and renders sRGB into a PQ link.
- **Not verified:** whether the kernel or fbcon resets these properties on master change.
- **Fix direction:** write Colorspace=Default and blob 0 on the first commit when the properties exist and desired is SDR, and on session pause and shutdown.

### 5. EDID HDR luminance code value 0 is decoded as 50 cd/m² instead of "not provided"
- **Severity / confidence:** major on affected monitors / medium-high
- **Where:** `src/drm/edid_cta.rs:122-127` (`data.get(2).copied().map(decode_max_luminance)`) and 143-145. The module comment says "A present `0` is decoded with the formula".
- **Expected:** CTA-861-G §7.5.13 treats 0 as no data for Desired Content Max Luminance, Max Frame-average and Min. libdisplay-info does `if raw == 0 return 0/unset`. I am recalling this from memory and did not check the spec text.
- **Scenario:** a monitor whose block has the bytes present but zero gets `max_luminance = Some(50.0)` and `max_fall = Some(50.0)`. In `hdr::prepare` (`src/color/hdr.rs:73-82`) that gives `mastering_max = 50` instead of `FALLBACK_MAX` 1000. The infoframe then carries max mastering, MaxCLL and MaxFALL of 50, and the output description advertises a 50-nit target to clients.
- **Fix direction:** map cv 0 to `None` for all three bytes.

### 6. Tone mapping never targets the display's real peak on HDR outputs
- **Severity / confidence:** major (design gap) / high on the code, medium on the visual outcome
- **Where:** `src/color/tonemap.rs:54-62`: `let dst_lum = dst.luminances(); ... if !(peak > dst_lum.max * 1.01) { return None; }`. For a PQ destination, `luminances().max` is always `min + 10000` (`manager.rs:177-182`, `state.rs:5582-5586`). The display range lives only in `target_luminances` and `max_cll` (`state.rs:5588-5589`), which `prepare` never reads for `dst`.
- **Scenario:** 4000-nit content on a 600-nit HDR panel. `ToneMap::prepare` is `None` for every source, so the content is passed through. The infoframe meanwhile says mastering max = MaxCLL = 600 (`hdr.rs:105-107`), which tells the sink the content already fits, so the panel hard-clips.
- **Fix direction:** for a PQ destination use `dst.target_luminances().1` (or `max_cll`) as the tone-map ceiling, on both the CPU and shader side.

### 7. The tone-map gate compares source nits against destination nits
- **Severity / confidence:** minor / high
- **Where:** `src/color/tonemap.rs:59-63`: the gate is `peak > dst_lum.max * 1.01`, where `peak` is on the source scale; only afterwards is it converted by `peak_in_destination_nits`.
- **Scenario:** SDR output with `sdr_white = 400` (min 0.2, max 400, white 400) and a PQ source with reference 203 and `max_cll = 400`. Since 400 ≤ 404, there is no tone map. The matrix then maps 400 nits to 400/203 ≈ 1.97 of destination range, which is hard-clipped.
- **Fix direction:** gate on the converted `max_luminance` against `dst_max * 1.01`, as `ToneMap::apply` and the shader already do.

### 8. Runtime HDR enable has no fallback when the kernel rejects the properties
- **Severity / confidence:** major if reachable / medium (I did not read the caller's handling of the returned error)
- **Where:** `src/drm.rs:4432-4459`. `retryable` covers only content type, damage clips and in-fence. `hdr_kms_rejected` is set only at init (5260). `set_output_hdr` (2552-2573) does no TEST_ONLY check.
- **Scenario:** a config reload switches SDR to HDR on an output that started SDR. `state.rs:5474-5487` switches the output description to PQ immediately. If the atomic commit with Colorspace and metadata fails, every later frame retries the same failing property set and the output never presents again. The init-time TEST (5334-5347) also omits MODE_ID and ACTIVE, so it is only a partial acceptance test.
- **Fix direction:** on EINVAL with `hdr_applied.is_some()`, retry without the HDR properties, set `hdr_kms_rejected`, and refresh the output description back to SDR.

### 9. HDR can be enabled on an 8-bit scanout buffer
- **Severity / confidence:** minor / high
- **Where:**
  - `src/drm.rs:244-254`: `scanout_attempts(Xrgb8888, true)` yields `(Xrgb8888, true)` first.
  - `src/drm.rs:5183-5190`: 10-bit is silently dropped if the plane, renderer or `max bpc` lacks it.
  - `src/drm.rs:2559-2570`: runtime enable only logs a warning.
- **Scenario:** PQ in 8 bits per channel bands visibly (about 3-4% luminance steps), and `max bpc` is left untouched because `scanout_max_bpc` returns `None` for 8-bit.
- **Fix direction:** refuse HDR, or reallocate buffers, when the scanout format is not 10-bit.

### 10. PQ decode produces NaN or Inf for encoded values of about 1.99 and above
- **Severity / confidence:** minor / high on the math, medium on reachability
- **Where:** `src/render/shaders_common/color.glsl:194-202`, `src/color/tf.rs:190-203`, `src/color/tonemap.rs:167-175`: `denominator = 18.8515625 - 18.6875 * p` with no guard.
- **Math:** the denominator reaches zero or below when p ≥ 1.008779, i.e. value ≥ 1.008779^78.84375 ≈ 1.99. The ratio goes negative and `pow(negative, 6.277)` is NaN.
- **Reachable via:** FP16 client buffers tagged PQ, or 8-bit premultiplied-electrical pixels with rgb > 1.99·alpha after `rgb /= max(a, eps)` (`color.glsl:358-360`).
- **Effect:** in the PQ-output linear-blend path, a NaN in the FP16 intermediate survives blending (NaN·0 = NaN) and poisons that pixel for everything composited over it in the frame.
- **Fix direction:** clamp the PQ decode input to [0,1], or use `max(denominator, tiny)`.

### 11. The shader-variant identity test compares TF ids, not TF parameters (latent)
- **Severity / confidence:** minor / high on the code; not reachable for scanout today because output TFs are only Gamma22, CompoundPower24 or PQ (`state.rs:5595-5598`)
- **Where:** `src/render/color_pipeline.rs:96-102` (`self.src_tf == self.dst_tf && !self.has_matrix ...`), 168-171, and `vulkan/shaders/texture.frag:56-57`. `shader_tf` (139-153) collapses every `Power(e)` to 15 and every `Bt1886{lb}` to 1.
- **Scenario:** `between()` returns `Some` for Power(1.8) to Power(2.4) with the same linear part and an identity matrix, but the key selects the no-op shader. The same holds for two BT.1886 descriptions whose luminances differ only in min under a BPC intent.
- **Not verified:** capture and screencopy users of this key.
- **Fix direction:** derive the identity decision from `TransferFunction` equality, not from id equality.

### 12. `between() == None` conflates "identity" with "singular matrix"
- **Severity / confidence:** minor / high
- **Where:** `src/color/transform.rs:52-55`, consumed at `src/drm.rs:9335` (`scanout_candidate = color.is_none() && ...`) and `9732-9740` (cursor plane).
- **Scenario A:** a description whose matrix fails (`white_balance` or `bradford` returns `None`) is treated as matching the output: direct scanout and the cursor plane are allowed, and the linear-blend pass decodes it with the output TF.
- **Scenario B (the reverse):** any description whose linear part differs only in `max_cll`, `max_fall`, target volume, or PQ min is `Some(~identity)`, which disables direct scanout. `Luminances::ST2084_PQ.min = 0.0` (`luminance.rs:36`) differs from the output's `ENCODING_MIN = 0.005` (`hdr.rs:10`), so HDR video is never scanned out unless the client uses exactly the output's description.
- **Fix direction:** return a tri-state, and base the scanout test on the TF plus `matrix_is_identity` and no tone map.

### 13. Effect colors are quantised to 8-bit in the output encoding before use
- **Severity / confidence:** minor / high
- **Where:** `src/drm.rs:11023`: `(value.clamp(0.0, 1.0) * 255.0).round() as u8`. `blend::premul_color(.., Some(tf))` later decodes these back for the linear pass.
- **Scenario:** on a PQ output, border and shadow colors are rounded to 1/255 PQ steps (up to about ±2% luminance per channel) and clamped to [0,1] before the linear pass decodes them.
- **Fix direction:** carry mapped effect colors as f32.

### 14. Wide-gamut primaries with imaginary or near-axis blue are rejected
- **Severity / confidence:** minor / high
- **Where:** `src/color/primaries.rs:175-182`: `(0.0..=1.0).contains(&y) && y > 1.0e-4 && x + y <= 1.0`, applied to each primary as well as the white point. Used by `icc.rs:171` and the params creator.
- **Scenario:** ProPhoto/ROMM blue (0.0366, 0.0001) and ACES AP0 blue (0.0001, −0.077) fail. `from_chromaticities` returns `None` both for an ICC profile and for a client's `set_primaries` (wp_image_description_creator_params_v1.rs:148-166), so `fit_icc` fails with "ICC primaries are unusable" and a parametric description is published as failed with "primaries are unusable".
- **Fix direction:** apply the `y > eps` and range checks only to the white point, and rely on the determinant check for primaries.

## Checked and found correct

- **Primaries and adaptation:** the `matrices()` algebra, with tests against the reference sRGB, BT.2020 and P3 matrices; the Bradford constants and composition order.
- **Luminance:** the `white_balance` scale and offset, hand-checked on two cases.
- **Transfer functions:** sRGB piecewise thresholds, ST 240, ST 428, log100/316, and BT.1886 with a raised black, all matching between CPU and GLSL.
- **Tone map:** the XYZ→LMS and ICtCp matrices and their inverses, with the same row packing on CPU and in the shader.
- **YUV:** Kr/Kb for 601, 709 and 2020; 8-bit 16/219 and 128/224; P010 `65535/64` scaling with 64/876 and 512/896; H.273 types 0-5 chroma offsets. Only NV12 and P010 exist.
- **Alpha:** the unpremultiply, decode, encode, premultiply order for electrical, optical and straight modes, including alpha = 0.
- **GLES vs Vulkan:** identical uniform packing; the std140 offsets are asserted.
- **Infoframe:** 32 bytes, EOTF 2 at byte 4, primaries ×50000, max in 1 nit, min ×10000, MaxCLL and MaxFALL offsets. Primaries are written R, G, B, as wlroots and mutter do.
- **CTM and gamma:** S31.32 sign-magnitude; the protocol restricts entries to finite and ≥ 0. Gamma LUT length is checked against `GAMMA_LUT_SIZE` and interleaved correctly. Blobs are destroyed on failed commits and swapped only after success.
- **CTA parser:** bounds on revision, DTD offset and block length, plus the checksum.
- **ICC:** a 4 MiB cap before parsing, an io_uring read with a timeout, a regular-file and size check, no mmap. LUT profiles are rejected. The curve evaluator indexes safely.

## Assumed, not verified

- moxcms does not panic or over-allocate on malformed profiles up to 4 MiB; there is no `catch_unwind` around `fit_icc`.
- Config values (`sdr_white`, `min_luminance`, `max_luminance`) are validated elsewhere so that white > min.
- What the frame scheduler does with the `Err` from a failed composited commit (finding 8).
- The CTA cv = 0 semantics are from memory of the spec and libdisplay-info.

## Not read

- `src/render/vulkan/draw.rs`: read only lines 145-325, 436-675 and 686-845. Not read: the border, shadow and blur draw paths and `record_blend_pass`.
- `src/render/gles/pipeline.rs`: read only lines 160-310 and 425-560. Not read: the effect and blur paths.
- The border, shadow and blur fragment shaders.
- `src/render/vulkan/compare.rs`.
- `src/drm.rs`: read only the ranges named in the brief plus 2405-2860, 3080-3455, 3521-3704, 4225-4660, 4770-4880, 8575-8645, 8925-8960, 9060-9147, 9300-9410, 9715-9815 and 10300-10505. I did not read the 5808+ helpers beyond `connector_hdr_properties`, and I skipped the test modules.
- `wl_surface.rs`: how `color_description`, `render_intent` and `representation` are committed, and the single-pixel-buffer path.
- `wp_color_manager_v1.rs`, the output and feedback objects, and `mod.rs` in `color_management` (advertised features, preferred description).
