use std::time::{Duration, Instant};

use anyhow::{bail, Context};

use {
    super::SuiteContext,
    crate::{
        ipc::{is_interrupted, ConfigOverrideSession},
        oracle::{diff_frames, save_failure_artifacts, RectU},
        runner::{TestCase, TestMetrics, TestOutcome},
        wayland::{PresentResult, TestWindow},
    },
};

const PRESENT_TIMEOUT: Duration = Duration::from_secs(3);
const CAPTURE_TIMEOUT: Duration = Duration::from_secs(3);
const ANIMATION_SETTLE: Duration = Duration::from_millis(350);
const DISK_RELOAD_POLL_TIMEOUT: Duration = Duration::from_millis(1500);
const DISK_RELOAD_POLL_INTERVAL: Duration = Duration::from_millis(25);
const DISK_RELOAD_UNCHANGED_SETTLE: Duration = Duration::from_millis(200);

const DEFAULT_MAX_DAMAGE_PCT: f32 = 0.5;
const VIEWPORTER_MAX_DAMAGE_PCT: f32 = 1.5;

const WL_OUTPUT_TRANSFORM_90: i32 = 1;

const COLOR_BASELINE: [u8; 4] = [24, 48, 88, 255];
const COLOR_ACCENT_A: [u8; 4] = [235, 92, 52, 255];
const COLOR_ACCENT_B: [u8; 4] = [64, 212, 128, 255];
const COLOR_ACCENT_C: [u8; 4] = [240, 208, 64, 255];

const CONFIG_MATRIX_CASES: [(f64, bool, i32); 6] = [
    (1.0, false, 0),
    (1.6, false, 10),
    (1.6, true, 10),
    (1.6, true, 24),
    (2.0, false, 0),
    (2.0, true, 24),
];

pub fn tests<'a>() -> Vec<TestCase<SuiteContext<'a>>> {
    vec![
        TestCase {
            name: "damage_single_buffered_16x16",
            suite: "damage",
            run: damage_single_buffered_16x16,
        },
        TestCase {
            name: "damage_double_buffered_ab_16x16",
            suite: "damage",
            run: damage_double_buffered_ab_16x16,
        },
        TestCase {
            name: "damage_ping_pong_alternating_corners",
            suite: "damage",
            run: damage_ping_pong_alternating_corners,
        },
        TestCase {
            name: "damage_odd_rect_13x11",
            suite: "damage",
            run: damage_odd_rect_13x11,
        },
        TestCase {
            name: "damage_transform_and_viewporter_crop_subrect",
            suite: "damage",
            run: damage_transform_and_viewporter_crop_subrect,
        },
        TestCase {
            name: "damage_config_matrix",
            suite: "damage",
            run: damage_config_matrix,
        },
    ]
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

fn commit_expect_presented(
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
        PresentResult::Discarded => bail!("commit on buffer {buf_idx} was discarded by compositor"),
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

fn map_and_settle_baseline(
    ctx: &mut SuiteContext<'_>,
    win: &mut TestWindow,
    baseline_idx: usize,
    sync_both_buffers: bool,
) -> anyhow::Result<()> {
    win.buffers[baseline_idx].fill_rgba(COLOR_BASELINE)?;
    if sync_both_buffers {
        win.buffers[1 - baseline_idx].fill_rgba(COLOR_BASELINE)?;
    }

    let full = RectU {
        x: 0,
        y: 0,
        width: win.buffers[baseline_idx].width,
        height: win.buffers[baseline_idx].height,
    };
    commit_expect_presented(ctx, win, baseline_idx, &[full])?;
    std::thread::sleep(ANIMATION_SETTLE);
    commit_expect_presented(ctx, win, baseline_idx, &[full])?;
    Ok(())
}

/// Runs the two-pass partial-damage oracle after the caller has painted the
/// updated region into `win.buffers[buf_idx]`:
/// 1. Commit the partial-damage update and wait for `wp_presentation.presented`.
/// 2. Read `OutputPresentationStats.last_damage_pct` BEFORE capture.
/// 3. Capture screenshot A via non-invasive screencopy readback.
/// 4. Issue `ForceFullRedraw` and directly capture screenshot B.
/// 5. Assert `max_channel_diff == 0` and `last_damage_pct <= max_damage_pct`,
///    saving `actual.png` / `reference.png` / `diff.png` / `metrics.json` on failure.
fn verify_partial_damage(
    ctx: &mut SuiteContext<'_>,
    artifact_name: &str,
    win: &TestWindow,
    buf_idx: usize,
    damage: &[RectU],
    max_damage_pct: f32,
) -> anyhow::Result<TestOutcome> {
    commit_expect_presented(ctx, win, buf_idx, damage)?;

    let last_damage_pct = read_last_damage_pct(ctx)?;
    let frame_a = ctx.wl.capture_output(&ctx.target_output, CAPTURE_TIMEOUT)?;

    ctx.ipc.force_full_redraw(Some(ctx.target_output.clone()))?;
    let frame_b = ctx.wl.capture_output(&ctx.target_output, CAPTURE_TIMEOUT)?;

    let diff = diff_frames(&frame_a, &frame_b, None)?;
    let metrics = TestMetrics {
        max_channel_diff: Some(diff.max_channel_diff),
        diff_pixels: Some(diff.diff_pixels),
        damage_pct: Some(last_damage_pct),
        ..TestMetrics::default()
    };

    let pixel_fail = diff.max_channel_diff > 0;
    let damage_fail = last_damage_pct > max_damage_pct;

    if pixel_fail || damage_fail {
        let reason = match (pixel_fail, damage_fail) {
            (true, true) => format!(
                "pixel diff max_channel_diff={} (diff_pixels={}/{}) and last_damage_pct={last_damage_pct:.3}% > {max_damage_pct:.3}%",
                diff.max_channel_diff, diff.diff_pixels, diff.total_pixels
            ),
            (true, false) => format!(
                "pixel diff max_channel_diff={} (diff_pixels={}/{})",
                diff.max_channel_diff, diff.diff_pixels, diff.total_pixels
            ),
            (false, true) => format!(
                "last_damage_pct={last_damage_pct:.3}% exceeded budget {max_damage_pct:.3}%"
            ),
            (false, false) => unreachable!(),
        };

        let metrics_json = serde_json::json!({
            "test": artifact_name,
            "output": ctx.target_output,
            "last_damage_pct": last_damage_pct,
            "max_damage_pct": max_damage_pct,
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

fn damage_single_buffered_16x16(ctx: &mut SuiteContext<'_>) -> anyhow::Result<TestOutcome> {
    with_window(ctx, 400, 300, "tema-e2e-damage-single", |ctx, win| {
        map_and_settle_baseline(ctx, win, 0, false)?;
        let rect = clamped_rect(win.buffers[0].width, win.buffers[0].height, 32, 32, 16, 16)?;
        win.buffers[0].fill_rect_rgba(rect, COLOR_ACCENT_A)?;
        verify_partial_damage(
            ctx,
            "damage_single_buffered_16x16",
            win,
            0,
            &[rect],
            DEFAULT_MAX_DAMAGE_PCT,
        )
    })
}

fn damage_double_buffered_ab_16x16(ctx: &mut SuiteContext<'_>) -> anyhow::Result<TestOutcome> {
    with_window(ctx, 400, 300, "tema-e2e-damage-double", |ctx, win| {
        map_and_settle_baseline(ctx, win, 0, true)?;
        let rect = clamped_rect(win.buffers[1].width, win.buffers[1].height, 48, 48, 16, 16)?;
        win.buffers[1].fill_rect_rgba(rect, COLOR_ACCENT_A)?;
        verify_partial_damage(
            ctx,
            "damage_double_buffered_ab_16x16",
            win,
            1,
            &[rect],
            DEFAULT_MAX_DAMAGE_PCT,
        )
    })
}

fn damage_ping_pong_alternating_corners(ctx: &mut SuiteContext<'_>) -> anyhow::Result<TestOutcome> {
    with_window(ctx, 400, 300, "tema-e2e-damage-ping-pong", |ctx, win| {
        map_and_settle_baseline(ctx, win, 0, true)?;

        let w = win.buffers[0].width;
        let h = win.buffers[0].height;
        let top_left = clamped_rect(w, h, 16, 16, 16, 16)?;
        let bottom_right = clamped_rect(w, h, w.saturating_sub(32), h.saturating_sub(32), 16, 16)?;

        let steps = [
            (1usize, top_left, COLOR_ACCENT_A, "damage_ping_pong_round1"),
            (0usize, bottom_right, COLOR_ACCENT_B, "damage_ping_pong_round2"),
            (1usize, top_left, COLOR_ACCENT_C, "damage_ping_pong_round3"),
        ];

        let mut worst_damage_pct: f32 = 0.0;
        for (idx, (buf_idx, rect, color, artifact_name)) in steps.into_iter().enumerate() {
            win.buffers[buf_idx].fill_rect_rgba(rect, color)?;
            match verify_partial_damage(
                ctx,
                artifact_name,
                win,
                buf_idx,
                &[rect],
                DEFAULT_MAX_DAMAGE_PCT,
            )? {
                TestOutcome::Pass(m) => {
                    if let Some(pct) = m.damage_pct {
                        worst_damage_pct = worst_damage_pct.max(pct);
                    }
                    // Keep the unattached back-buffer synchronized outside the next step's damage rect.
                    if idx + 1 < 3 {
                        win.buffers[1 - buf_idx].fill_rect_rgba(rect, color)?;
                    }
                }
                fail @ TestOutcome::Fail { .. } | fail @ TestOutcome::Skip { .. } => {
                    return Ok(fail);
                }
            }
        }

        Ok(TestOutcome::Pass(TestMetrics {
            max_channel_diff: Some(0),
            diff_pixels: Some(0),
            damage_pct: Some(worst_damage_pct),
            ..TestMetrics::default()
        }))
    })
}

fn damage_odd_rect_13x11(ctx: &mut SuiteContext<'_>) -> anyhow::Result<TestOutcome> {
    with_window(ctx, 400, 300, "tema-e2e-damage-odd-rect", |ctx, win| {
        map_and_settle_baseline(ctx, win, 0, false)?;
        let rect = clamped_rect(win.buffers[0].width, win.buffers[0].height, 37, 41, 13, 11)?;
        win.buffers[0].fill_rect_rgba(rect, COLOR_ACCENT_A)?;
        verify_partial_damage(ctx, "damage_odd_rect_13x11", win, 0, &[rect], DEFAULT_MAX_DAMAGE_PCT)
    })
}

fn damage_transform_and_viewporter_crop_subrect(
    ctx: &mut SuiteContext<'_>,
) -> anyhow::Result<TestOutcome> {
    with_window(ctx, 200, 100, "tema-e2e-damage-transform-viewporter", |ctx, win| {
        if win.buffers[0].width != 200 || win.buffers[0].height != 100 {
            ctx.wl.resize_window_buffers(win, 200, 100)?;
        }
        ctx.wl.set_buffer_transform(win, WL_OUTPUT_TRANSFORM_90)?;
        ctx.wl
            .set_viewport(win, Some((10.0, 10.0, 40.0, 40.0)), Some((80, 80)))?;

        map_and_settle_baseline(ctx, win, 0, false)?;

        let subrect = RectU { x: 20, y: 76, width: 6, height: 4 };
        win.buffers[0].fill_rect_rgba(subrect, COLOR_ACCENT_A)?;
        verify_partial_damage(
            ctx,
            "damage_transform_and_viewporter_crop_subrect",
            win,
            0,
            &[subrect],
            VIEWPORTER_MAX_DAMAGE_PCT,
        )
    })
}

fn build_matrix_kdl(target_output: &str, scale: f64, blur: bool, rounding: i32) -> String {
    let blur_kdl = if blur { "#true" } else { "#false" };
    let escaped_output = target_output.replace('\\', "\\\\").replace('"', "\\\"");
    format!(
        "animations {{ global enabled=#false }}\n\
         decorations {{ rounding {rounding} }}\n\
         effects {{ blur {{ enabled {blur_kdl} }} }}\n\
         output \"{escaped_output}\" {{ scale {scale:.1} }}\n"
    )
}

fn output_scale(ctx: &mut SuiteContext<'_>) -> anyhow::Result<f64> {
    let outputs = ctx.ipc.outputs()?;
    outputs
        .into_iter()
        .find(|o| o.name == ctx.target_output)
        .map(|o| o.scale)
        .ok_or_else(|| anyhow::anyhow!("output `{}` not found in IPC outputs", ctx.target_output))
}

fn wait_for_config_reload(
    ctx: &mut SuiteContext<'_>,
    prev_scale: f64,
    target_scale: f64,
    disk_mode: bool,
) -> anyhow::Result<()> {
    if (prev_scale - target_scale).abs() > 0.01 {
        let deadline = Instant::now() + DISK_RELOAD_POLL_TIMEOUT;
        loop {
            let current = output_scale(ctx)?;
            if (current - target_scale).abs() < 0.01 {
                return Ok(());
            }
            if Instant::now() >= deadline {
                bail!(
                    "timed out waiting for output `{}` scale to change from {prev_scale:.2} to {target_scale:.2} (currently {current:.2})",
                    ctx.target_output
                );
            }
            std::thread::sleep(DISK_RELOAD_POLL_INTERVAL);
        }
    } else if disk_mode {
        std::thread::sleep(DISK_RELOAD_UNCHANGED_SETTLE);
    } else {
        ctx.wl.roundtrip(PRESENT_TIMEOUT)?;
    }
    Ok(())
}

fn damage_config_matrix(ctx: &mut SuiteContext<'_>) -> anyhow::Result<TestOutcome> {
    let disk_mode = ctx.config_path.is_some();
    let initial_scale = output_scale(ctx)?;
    let mut session = ConfigOverrideSession::new(ctx.config_path.clone())?;
    let mut worst_damage_pct: f32 = 0.0;

    for (scale, blur, rounding) in CONFIG_MATRIX_CASES {
        if is_interrupted() {
            session.restore()?;
            return Ok(TestOutcome::Skip {
                metrics: TestMetrics::default(),
                reason: "interrupted by signal".to_string(),
            });
        }

        let prev_scale = output_scale(ctx)?;
        let kdl = build_matrix_kdl(&ctx.target_output, scale, blur, rounding);
        session.apply(&kdl).with_context(|| {
            format!("failed to apply config matrix ({scale}, {blur}, {rounding})")
        })?;
        wait_for_config_reload(ctx, prev_scale, scale, disk_mode)?;

        let artifact_name = format!("damage_config_matrix_s{scale:.1}_blur_{blur}_r{rounding}");
        let outcome = with_window(ctx, 400, 300, "tema-e2e-damage-config-matrix", |ctx, win| {
            map_and_settle_baseline(ctx, win, 0, false)?;
            let rect = clamped_rect(win.buffers[0].width, win.buffers[0].height, 32, 32, 16, 16)?;
            win.buffers[0].fill_rect_rgba(rect, COLOR_ACCENT_A)?;
            verify_partial_damage(ctx, &artifact_name, win, 0, &[rect], DEFAULT_MAX_DAMAGE_PCT)
        })?;

        match outcome {
            TestOutcome::Pass(m) => {
                if let Some(pct) = m.damage_pct {
                    worst_damage_pct = worst_damage_pct.max(pct);
                }
            }
            TestOutcome::Fail { metrics, reason, artifacts } => {
                session.restore()?;
                if disk_mode {
                    let cur = output_scale(ctx)?;
                    let _ = wait_for_config_reload(ctx, cur, initial_scale, true);
                }
                return Ok(TestOutcome::Fail {
                    metrics,
                    reason: format!(
                        "matrix ({scale:.1}, blur={blur}, rounding={rounding}): {reason}"
                    ),
                    artifacts,
                });
            }
            TestOutcome::Skip { metrics, reason } => {
                session.restore()?;
                return Ok(TestOutcome::Skip { metrics, reason });
            }
        }
    }

    session.restore()?;
    if disk_mode {
        let cur = output_scale(ctx)?;
        let _ = wait_for_config_reload(ctx, cur, initial_scale, true);
    }

    Ok(TestOutcome::Pass(TestMetrics {
        max_channel_diff: Some(0),
        diff_pixels: Some(0),
        damage_pct: Some(worst_damage_pct),
        ..TestMetrics::default()
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_matrix_kdl_uses_kdl_v2_booleans_and_disables_animations() {
        let kdl = build_matrix_kdl("DP-1", 1.6, true, 24);
        assert_eq!(
            kdl,
            "animations { global enabled=#false }\n\
             decorations { rounding 24 }\n\
             effects { blur { enabled #true } }\n\
             output \"DP-1\" { scale 1.6 }\n"
        );

        let kdl_off = build_matrix_kdl("eDP-1", 2.0, false, 0);
        assert!(kdl_off.contains("enabled #false"));
        assert!(kdl_off.contains("scale 2.0"));
        assert!(kdl_off.contains("rounding 0"));
    }

    #[test]
    fn config_matrix_has_exact_six_cases() {
        assert_eq!(
            CONFIG_MATRIX_CASES,
            [
                (1.0, false, 0),
                (1.6, false, 10),
                (1.6, true, 10),
                (1.6, true, 24),
                (2.0, false, 0),
                (2.0, true, 24),
            ]
        );
    }
}
