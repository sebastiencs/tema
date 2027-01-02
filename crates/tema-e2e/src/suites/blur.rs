use std::time::Duration;

use anyhow::bail;

use {
    super::SuiteContext,
    crate::{
        ipc::ConfigOverrideSession,
        oracle::{diff_frames, save_failure_artifacts, CapturedFrame, PixelDiff, RectU},
        runner::{TestCase, TestMetrics, TestOutcome},
        wayland::{
            PresentResult, TestLayerSurface, TestWindow, LAYER_ANCHOR_BOTTOM, LAYER_ANCHOR_LEFT,
            LAYER_ANCHOR_RIGHT, LAYER_ANCHOR_TOP, LAYER_OVERLAY, LAYER_TOP,
        },
    },
};

const PRESENT_TIMEOUT: Duration = Duration::from_secs(3);
const CAPTURE_TIMEOUT: Duration = Duration::from_secs(3);
const DISK_RELOAD_SETTLE: Duration = Duration::from_millis(200);

const BLUR_PARITY_MAX_CHANNEL_DIFF: u8 = 2;
const OPAQUE_BORDER_MAX_DAMAGE_PCT: f32 = 0.5;
const EDGE_CLAMP_MIN_RED: u8 = 140;

const COLOR_STRIPE_LEFT_RED: [u8; 4] = [240, 32, 32, 255];
const COLOR_STRIPE_RIGHT_CYAN: [u8; 4] = [32, 224, 240, 255];
const COLOR_SUBRECT_ACCENT: [u8; 4] = [240, 220, 48, 255];
const COLOR_EDGE_WARM_BASE: [u8; 4] = [200, 120, 60, 255];
const COLOR_EDGE_WARM_OVERLAY: [u8; 4] = [200, 120, 60, 0x60];
const COLOR_OPAQUE_WIN1: [u8; 4] = [40, 80, 120, 255];
const COLOR_OPAQUE_WIN2: [u8; 4] = [80, 120, 40, 255];

pub fn tests<'a>() -> Vec<TestCase<SuiteContext<'a>>> {
    vec![
        TestCase {
            name: "blur_translucent_overlay_partial_damage_parity",
            suite: "blur",
            run: blur_translucent_overlay_partial_damage_parity,
        },
        TestCase {
            name: "blur_stacked_overlays_over_base_window",
            suite: "blur",
            run: blur_stacked_overlays_over_base_window,
        },
        TestCase {
            name: "blur_at_screen_edges_no_black_bleed",
            suite: "blur",
            run: blur_at_screen_edges_no_black_bleed,
        },
        TestCase {
            name: "blur_opaque_border_elision_keeps_minimum_damage",
            suite: "blur",
            run: blur_opaque_border_elision_keeps_minimum_damage,
        },
    ]
}

fn blur_config_kdl(radius: i32, passes: u8) -> String {
    format!(
        "animations {{ global enabled=#false }}\n\
         effects {{ blur {{ enabled #true; radius {radius}; passes {passes} }} }}\n"
    )
}

fn opaque_border_elision_config_kdl() -> String {
    "animations { global enabled=#false }\n\
     decorations { rounding 10; border { size 3; active-start-color \"#336699ff\"; active-end-color \"#336699ff\"; inactive-start-color \"#224466ff\"; inactive-end-color \"#224466ff\" } }\n\
     effects { blur { enabled #true; radius 12; passes 2 } }\n"
        .to_string()
}

fn with_config_override<F>(
    ctx: &mut SuiteContext<'_>,
    kdl: &str,
    f: F,
) -> anyhow::Result<TestOutcome>
where
    F: FnOnce(&mut SuiteContext<'_>) -> anyhow::Result<TestOutcome>,
{
    let disk_mode = ctx.config_path.is_some();
    let mut session = ConfigOverrideSession::new(ctx.config_path.clone())?;
    session.apply(kdl)?;
    if disk_mode {
        std::thread::sleep(DISK_RELOAD_SETTLE);
    } else {
        ctx.wl.roundtrip(PRESENT_TIMEOUT)?;
    }

    let res = f(ctx);

    let restore_res = session.restore();
    if disk_mode {
        std::thread::sleep(DISK_RELOAD_SETTLE);
    } else {
        let _ = ctx.wl.roundtrip(PRESENT_TIMEOUT);
    }
    if let Err(err) = restore_res {
        if res.is_ok() {
            return Err(err);
        }
    }
    res
}

fn with_window<F>(
    ctx: &mut SuiteContext<'_>,
    width: u32,
    height: u32,
    title: &str,
    f: F,
) -> anyhow::Result<TestOutcome>
where
    F: FnOnce(&mut SuiteContext<'_>, &mut TestWindow) -> anyhow::Result<TestOutcome>,
{
    let mut win = ctx.wl.create_window(width, height, title)?;
    let res = f(ctx, &mut win);
    let destroy_res = ctx.wl.destroy_window(win);
    if let Err(err) = destroy_res {
        if res.is_ok() {
            return Err(err);
        }
    } else {
        let _ = ctx.wl.roundtrip(PRESENT_TIMEOUT);
    }
    res
}

#[allow(clippy::too_many_arguments)]
fn with_layer_surface<F>(
    ctx: &mut SuiteContext<'_>,
    layer: u32,
    anchor: u32,
    width: u32,
    height: u32,
    exclusive_zone: i32,
    namespace: &str,
    blurred: bool,
    f: F,
) -> anyhow::Result<TestOutcome>
where
    F: FnOnce(&mut SuiteContext<'_>, &mut TestLayerSurface) -> anyhow::Result<TestOutcome>,
{
    let target_output = ctx.target_output.clone();
    let mut ls = ctx.wl.create_layer_surface(
        Some(&target_output),
        layer,
        anchor,
        width,
        height,
        (0, 0, 0, 0),
        exclusive_zone,
        namespace,
        PRESENT_TIMEOUT,
    )?;

    let effect_id = if blurred {
        match ctx.wl.set_surface_blur_region(
            ls.surface_id,
            RectU { x: 0, y: 0, width: ls.width, height: ls.height },
        ) {
            Ok(id) => Some(id),
            Err(err) => {
                let _ = ctx.wl.destroy_layer_surface(ls);
                return Err(err);
            }
        }
    } else {
        None
    };

    let res = f(ctx, &mut ls);

    let destroy_effect_res = match effect_id {
        Some(id) => ctx.wl.destroy_object(id, 0),
        None => Ok(()),
    };
    let destroy_layer_res = ctx.wl.destroy_layer_surface(ls);

    if let Err(err) = destroy_effect_res {
        if res.is_ok() {
            return Err(err);
        }
    }
    if let Err(err) = destroy_layer_res {
        if res.is_ok() {
            return Err(err);
        }
    } else {
        let _ = ctx.wl.roundtrip(PRESENT_TIMEOUT);
    }

    res
}

fn commit_window_expect_presented(
    ctx: &mut SuiteContext<'_>,
    win: &TestWindow,
    buf_idx: usize,
    damage: &[RectU],
) -> anyhow::Result<()> {
    match ctx
        .wl
        .commit_and_wait_presented(win, buf_idx, damage, PRESENT_TIMEOUT)?
    {
        PresentResult::Presented { .. } => Ok(()),
        PresentResult::Discarded => {
            bail!("window commit on buffer {buf_idx} was discarded by compositor")
        }
    }
}

fn commit_layer_expect_presented(
    ctx: &mut SuiteContext<'_>,
    layer: &TestLayerSurface,
    buf_idx: usize,
    damage: &[RectU],
) -> anyhow::Result<()> {
    match ctx
        .wl
        .commit_layer_and_wait_presented(layer, buf_idx, damage, PRESENT_TIMEOUT)?
    {
        PresentResult::Presented { .. } => Ok(()),
        PresentResult::Discarded => {
            bail!("layer commit on buffer {buf_idx} was discarded by compositor")
        }
    }
}

fn read_last_damage_pct(ctx: &mut SuiteContext<'_>) -> anyhow::Result<f32> {
    let stats = ctx.ipc.presentation_stats()?;
    stats
        .outputs
        .iter()
        .find(|o| o.output == ctx.target_output)
        .map(|o| o.last_damage_pct)
        .ok_or_else(|| {
            anyhow::anyhow!("missing presentation stats for output `{}`", ctx.target_output)
        })
}

fn clamped_rect(
    buf_w: u32,
    buf_h: u32,
    preferred_x: u32,
    preferred_y: u32,
    rect_w: u32,
    rect_h: u32,
) -> anyhow::Result<RectU> {
    if buf_w < rect_w || buf_h < rect_h {
        bail!("buffer {buf_w}x{buf_h} is smaller than required subrect {rect_w}x{rect_h}");
    }
    let x = preferred_x.min(buf_w - rect_w);
    let y = preferred_y.min(buf_h - rect_h);
    Ok(RectU { x, y, width: rect_w, height: rect_h })
}

fn paint_vertical_stripes_and_map(
    ctx: &mut SuiteContext<'_>,
    win: &mut TestWindow,
) -> anyhow::Result<()> {
    let w = win.buffers[0].width;
    let h = win.buffers[0].height;
    let left_w = w / 2;
    let right_w = w - left_w;
    if left_w > 0 {
        win.buffers[0].fill_rect_rgba(
            RectU { x: 0, y: 0, width: left_w, height: h },
            COLOR_STRIPE_LEFT_RED,
        )?;
    }
    if right_w > 0 {
        win.buffers[0].fill_rect_rgba(
            RectU { x: left_w, y: 0, width: right_w, height: h },
            COLOR_STRIPE_RIGHT_CYAN,
        )?;
    }
    let full = RectU { x: 0, y: 0, width: w, height: h };
    commit_window_expect_presented(ctx, win, 0, &[full])
}

fn update_center_subrect_under_blur(
    ctx: &mut SuiteContext<'_>,
    win: &mut TestWindow,
) -> anyhow::Result<()> {
    let w = win.buffers[0].width;
    let h = win.buffers[0].height;
    let subrect =
        clamped_rect(w, h, (w / 2).saturating_sub(16), (h / 2).saturating_sub(16), 32, 32)?;
    win.buffers[0].fill_rect_rgba(subrect, COLOR_SUBRECT_ACCENT)?;
    commit_window_expect_presented(ctx, win, 0, &[subrect])
}

fn capture_two_pass_diff(
    ctx: &mut SuiteContext<'_>,
) -> anyhow::Result<(CapturedFrame, CapturedFrame, PixelDiff)> {
    let frame_a = ctx.wl.capture_output(&ctx.target_output, CAPTURE_TIMEOUT)?;
    ctx.ipc.force_full_redraw(Some(ctx.target_output.clone()))?;
    let frame_b = ctx.wl.capture_output(&ctx.target_output, CAPTURE_TIMEOUT)?;
    let diff = diff_frames(&frame_a, &frame_b, None)?;
    Ok((frame_a, frame_b, diff))
}

fn blur_translucent_overlay_partial_damage_parity(
    ctx: &mut SuiteContext<'_>,
) -> anyhow::Result<TestOutcome> {
    let kdl = blur_config_kdl(8, 2);
    with_config_override(ctx, &kdl, |ctx| {
        with_window(ctx, 400, 300, "tema-e2e-blur-base", |ctx, win| {
            paint_vertical_stripes_and_map(ctx, win)?;

            with_layer_surface(
                ctx,
                LAYER_OVERLAY,
                0,
                300,
                200,
                -1,
                "tema-e2e-blur-overlay",
                true,
                |ctx, overlay| {
                    overlay.buffers[0].fill_rgba([128, 128, 128, 0x80])?;
                    let full = RectU { x: 0, y: 0, width: overlay.width, height: overlay.height };
                    commit_layer_expect_presented(ctx, overlay, 0, &[full])?;

                    update_center_subrect_under_blur(ctx, win)?;
                    let (frame_a, frame_b, diff) = capture_two_pass_diff(ctx)?;
                    let metrics = TestMetrics {
                        max_channel_diff: Some(diff.max_channel_diff),
                        diff_pixels: Some(diff.diff_pixels),
                        ..TestMetrics::default()
                    };

                    if diff.max_channel_diff > BLUR_PARITY_MAX_CHANNEL_DIFF {
                        let artifact_name = "blur_translucent_overlay_partial_damage_parity";
                        let reason = format!(
                            "blur partial damage diff max_channel_diff={} > {BLUR_PARITY_MAX_CHANNEL_DIFF} (diff_pixels={}/{})",
                            diff.max_channel_diff, diff.diff_pixels, diff.total_pixels
                        );
                        let metrics_json = serde_json::json!({
                            "test": artifact_name,
                            "output": ctx.target_output,
                            "max_allowed_diff": BLUR_PARITY_MAX_CHANNEL_DIFF,
                            "diff": diff,
                        });
                        let artifacts = save_failure_artifacts(
                            &ctx.artifacts_dir,
                            artifact_name,
                            &frame_a,
                            &frame_b,
                            &metrics_json,
                        )?;
                        return Ok(TestOutcome::Fail { metrics, reason, artifacts });
                    }

                    Ok(TestOutcome::Pass(metrics))
                },
            )
        })
    })
}

fn blur_stacked_overlays_over_base_window(
    ctx: &mut SuiteContext<'_>,
) -> anyhow::Result<TestOutcome> {
    let kdl = blur_config_kdl(8, 2);
    with_config_override(ctx, &kdl, |ctx| {
        with_window(ctx, 400, 300, "tema-e2e-blur-stacked-base", |ctx, win| {
            paint_vertical_stripes_and_map(ctx, win)?;

            with_layer_surface(
                ctx,
                LAYER_TOP,
                0,
                320,
                220,
                -1,
                "tema-e2e-blur-stacked-top",
                true,
                |ctx, top_layer| {
                    top_layer.buffers[0].fill_rgba([128, 128, 128, 0x70])?;
                    let top_full =
                        RectU { x: 0, y: 0, width: top_layer.width, height: top_layer.height };
                    commit_layer_expect_presented(ctx, top_layer, 0, &[top_full])?;

                    with_layer_surface(
                        ctx,
                        LAYER_OVERLAY,
                        0,
                        180,
                        120,
                        -1,
                        "tema-e2e-blur-stacked-overlay",
                        true,
                        |ctx, overlay| {
                            overlay.buffers[0].fill_rgba([128, 128, 128, 0x70])?;
                            let ov_full =
                                RectU { x: 0, y: 0, width: overlay.width, height: overlay.height };
                            commit_layer_expect_presented(ctx, overlay, 0, &[ov_full])?;

                            update_center_subrect_under_blur(ctx, win)?;
                            let (frame_a, frame_b, diff) = capture_two_pass_diff(ctx)?;
                            let metrics = TestMetrics {
                                max_channel_diff: Some(diff.max_channel_diff),
                                diff_pixels: Some(diff.diff_pixels),
                                ..TestMetrics::default()
                            };

                            if diff.max_channel_diff > BLUR_PARITY_MAX_CHANNEL_DIFF {
                                let artifact_name = "blur_stacked_overlays_over_base_window";
                                let reason = format!(
                                    "stacked blur diff max_channel_diff={} > {BLUR_PARITY_MAX_CHANNEL_DIFF} (diff_pixels={}/{})",
                                    diff.max_channel_diff, diff.diff_pixels, diff.total_pixels
                                );
                                let metrics_json = serde_json::json!({
                                    "test": artifact_name,
                                    "output": ctx.target_output,
                                    "max_allowed_diff": BLUR_PARITY_MAX_CHANNEL_DIFF,
                                    "diff": diff,
                                });
                                let artifacts = save_failure_artifacts(
                                    &ctx.artifacts_dir,
                                    artifact_name,
                                    &frame_a,
                                    &frame_b,
                                    &metrics_json,
                                )?;
                                return Ok(TestOutcome::Fail { metrics, reason, artifacts });
                            }

                            Ok(TestOutcome::Pass(metrics))
                        },
                    )
                },
            )
        })
    })
}

fn blur_at_screen_edges_no_black_bleed(ctx: &mut SuiteContext<'_>) -> anyhow::Result<TestOutcome> {
    let kdl = blur_config_kdl(8, 2);
    with_config_override(ctx, &kdl, |ctx| {
        let full_anchor =
            LAYER_ANCHOR_TOP | LAYER_ANCHOR_BOTTOM | LAYER_ANCHOR_LEFT | LAYER_ANCHOR_RIGHT;
        with_layer_surface(
            ctx,
            LAYER_TOP,
            full_anchor,
            0,
            0,
            -1,
            "tema-e2e-blur-edge-base",
            false,
            |ctx, base_layer| {
                base_layer.buffers[0].fill_rgba(COLOR_EDGE_WARM_BASE)?;
                let base_full = RectU {
                    x: 0,
                    y: 0,
                    width: base_layer.width,
                    height: base_layer.height,
                };
                commit_layer_expect_presented(ctx, base_layer, 0, &[base_full])?;

                let top_left_anchor = LAYER_ANCHOR_TOP | LAYER_ANCHOR_LEFT;
                with_layer_surface(
                    ctx,
                    LAYER_OVERLAY,
                    top_left_anchor,
                    160,
                    160,
                    -1,
                    "tema-e2e-blur-edge-overlay",
                    true,
                    |ctx, overlay| {
                        overlay.buffers[0].fill_rgba(COLOR_EDGE_WARM_OVERLAY)?;
                        let ov_full =
                            RectU { x: 0, y: 0, width: overlay.width, height: overlay.height };
                        commit_layer_expect_presented(ctx, overlay, 0, &[ov_full])?;

                        let (frame_a, frame_b, diff) = capture_two_pass_diff(ctx)?;
                        let corner_r = *frame_a
                            .rgba
                            .first()
                            .ok_or_else(|| anyhow::anyhow!("captured frame is empty"))?;

                        let metrics = TestMetrics {
                            max_channel_diff: Some(diff.max_channel_diff),
                            diff_pixels: Some(diff.diff_pixels),
                            ..TestMetrics::default()
                        };

                        let pixel_fail = diff.max_channel_diff > BLUR_PARITY_MAX_CHANNEL_DIFF;
                        let bleed_fail = corner_r < EDGE_CLAMP_MIN_RED;

                        if pixel_fail || bleed_fail {
                            let artifact_name = "blur_at_screen_edges_no_black_bleed";
                            let reason = match (pixel_fail, bleed_fail) {
                                (true, true) => format!(
                                    "diff max_channel_diff={} > {BLUR_PARITY_MAX_CHANNEL_DIFF} and corner (0,0) red={corner_r} < {EDGE_CLAMP_MIN_RED}",
                                    diff.max_channel_diff
                                ),
                                (true, false) => format!(
                                    "diff max_channel_diff={} > {BLUR_PARITY_MAX_CHANNEL_DIFF} (diff_pixels={}/{})",
                                    diff.max_channel_diff, diff.diff_pixels, diff.total_pixels
                                ),
                                (false, true) => format!(
                                    "screen-edge black bleed detected at (0,0): red={corner_r} < {EDGE_CLAMP_MIN_RED}"
                                ),
                                (false, false) => unreachable!(),
                            };
                            let metrics_json = serde_json::json!({
                                "test": artifact_name,
                                "output": ctx.target_output,
                                "corner_0_0_r": corner_r,
                                "min_expected_r": EDGE_CLAMP_MIN_RED,
                                "max_allowed_diff": BLUR_PARITY_MAX_CHANNEL_DIFF,
                                "diff": diff,
                            });
                            let artifacts = save_failure_artifacts(
                                &ctx.artifacts_dir,
                                artifact_name,
                                &frame_a,
                                &frame_b,
                                &metrics_json,
                            )?;
                            return Ok(TestOutcome::Fail { metrics, reason, artifacts });
                        }

                        Ok(TestOutcome::Pass(metrics))
                    },
                )
            },
        )
    })
}

fn blur_opaque_border_elision_keeps_minimum_damage(
    ctx: &mut SuiteContext<'_>,
) -> anyhow::Result<TestOutcome> {
    let kdl = opaque_border_elision_config_kdl();
    with_config_override(ctx, &kdl, |ctx| {
        with_window(ctx, 400, 300, "tema-e2e-blur-border-win1", |ctx, win1| {
            win1.buffers[0].fill_rgba(COLOR_OPAQUE_WIN1)?;
            let full1 = RectU {
                x: 0,
                y: 0,
                width: win1.buffers[0].width,
                height: win1.buffers[0].height,
            };
            commit_window_expect_presented(ctx, win1, 0, &[full1])?;

            with_window(ctx, 400, 300, "tema-e2e-blur-border-win2", |ctx, win2| {
                win2.buffers[0].fill_rgba(COLOR_OPAQUE_WIN2)?;
                let w2 = win2.buffers[0].width;
                let h2 = win2.buffers[0].height;
                let full2 = RectU { x: 0, y: 0, width: w2, height: h2 };
                commit_window_expect_presented(ctx, win2, 0, &[full2])?;

                // Mapping win2 tiles win1 into the left half and sends win1 a resize configure;
                // resize and commit win1 so it exits pending-resize state before measuring win2.
                ctx.wl.resize_window_buffers(win1, w2, h2)?;
                win1.buffers[0].fill_rgba(COLOR_OPAQUE_WIN1)?;
                let resized1 = RectU { x: 0, y: 0, width: w2, height: h2 };
                commit_window_expect_presented(ctx, win1, 0, &[resized1])?;

                // Flush the multi-buffer KMS swapchain ring with tiny 1x1 baseline commits so the
                // initial full-window map/resize damage does not linger in buffer_age history.
                let warmup = RectU { x: 0, y: 0, width: 1, height: 1 };
                for _ in 0..2 {
                    commit_window_expect_presented(ctx, win2, 0, &[warmup])?;
                }

                let subrect = clamped_rect(w2, h2, 32, 32, 16, 16)?;
                win2.buffers[0].fill_rect_rgba(subrect, COLOR_SUBRECT_ACCENT)?;
                commit_window_expect_presented(ctx, win2, 0, &[subrect])?;

                let last_damage_pct = read_last_damage_pct(ctx)?;
                let (frame_a, frame_b, diff) = capture_two_pass_diff(ctx)?;
                let metrics = TestMetrics {
                    max_channel_diff: Some(diff.max_channel_diff),
                    diff_pixels: Some(diff.diff_pixels),
                    damage_pct: Some(last_damage_pct),
                    ..TestMetrics::default()
                };

                let pixel_fail = diff.max_channel_diff > 0;
                let damage_fail = last_damage_pct > OPAQUE_BORDER_MAX_DAMAGE_PCT;

                if pixel_fail || damage_fail {
                    let artifact_name = "blur_opaque_border_elision_keeps_minimum_damage";
                    let reason = match (pixel_fail, damage_fail) {
                        (true, true) => format!(
                            "pixel diff max_channel_diff={} (diff_pixels={}/{}) and last_damage_pct={last_damage_pct:.3}% > {OPAQUE_BORDER_MAX_DAMAGE_PCT:.3}%",
                            diff.max_channel_diff, diff.diff_pixels, diff.total_pixels
                        ),
                        (true, false) => format!(
                            "pixel diff max_channel_diff={} (diff_pixels={}/{})",
                            diff.max_channel_diff, diff.diff_pixels, diff.total_pixels
                        ),
                        (false, true) => format!(
                            "last_damage_pct={last_damage_pct:.3}% exceeded budget {OPAQUE_BORDER_MAX_DAMAGE_PCT:.3}%"
                        ),
                        (false, false) => unreachable!(),
                    };
                    let metrics_json = serde_json::json!({
                        "test": artifact_name,
                        "output": ctx.target_output,
                        "last_damage_pct": last_damage_pct,
                        "max_damage_pct": OPAQUE_BORDER_MAX_DAMAGE_PCT,
                        "diff": diff,
                    });
                    let artifacts = save_failure_artifacts(
                        &ctx.artifacts_dir,
                        artifact_name,
                        &frame_a,
                        &frame_b,
                        &metrics_json,
                    )?;
                    return Ok(TestOutcome::Fail { metrics, reason, artifacts });
                }

                Ok(TestOutcome::Pass(metrics))
            })
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blur_suite_registers_expected_tests() {
        let registered = tests();
        assert_eq!(registered.len(), 4);
        assert!(registered.iter().all(|t| t.suite == "blur"));
        assert_eq!(
            registered.iter().map(|t| t.name).collect::<Vec<_>>(),
            [
                "blur_translucent_overlay_partial_damage_parity",
                "blur_stacked_overlays_over_base_window",
                "blur_at_screen_edges_no_black_bleed",
                "blur_opaque_border_elision_keeps_minimum_damage",
            ]
        );
    }

    #[test]
    fn blur_config_builders_use_kdl_v2_and_disable_animations() {
        let blur_kdl = blur_config_kdl(8, 2);
        assert_eq!(
            blur_kdl,
            "animations { global enabled=#false }\n\
             effects { blur { enabled #true; radius 8; passes 2 } }\n"
        );

        let border_kdl = opaque_border_elision_config_kdl();
        assert!(border_kdl.contains("animations { global enabled=#false }"));
        assert!(border_kdl.contains("rounding 10;"));
        assert!(border_kdl.contains("size 3;"));
        assert!(border_kdl.contains("active-start-color \"#336699ff\""));
        assert!(border_kdl.contains("enabled #true; radius 12; passes 2"));
    }
}
