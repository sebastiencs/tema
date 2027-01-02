use std::time::{Duration, Instant};

use anyhow::bail;

use {
    super::SuiteContext,
    crate::{
        ipc::is_interrupted,
        oracle::{diff_frames, save_failure_artifacts, RectU},
        runner::{TestCase, TestMetrics, TestOutcome},
        wayland::{PresentResult, TestWindow},
    },
};

const PRESENT_TIMEOUT: Duration = Duration::from_secs(3);
const CAPTURE_TIMEOUT: Duration = Duration::from_secs(3);
const IDLE_FPS_SETTLE: Duration = Duration::from_millis(1300);
const FULLSCREEN_ANIMATION_SETTLE: Duration = Duration::from_millis(400);
const CLOSE_ANIMATION_SETTLE: Duration = Duration::from_millis(350);
const OCCLUDED_COMMIT_DURATION: Duration = Duration::from_millis(1400);
const OCCLUDED_COMMIT_INTERVAL: Duration = Duration::from_millis(33);

const WINDOW_WIDTH: u32 = 400;
const WINDOW_HEIGHT: u32 = 300;

const COLOR_WINDOW_A_BLUE: [u8; 4] = [32, 96, 224, 255];
const COLOR_WINDOW_A_ALT: [u8; 4] = [224, 92, 48, 255];
const COLOR_WINDOW_B_DARK_GREEN: [u8; 4] = [20, 96, 48, 255];

pub fn tests<'a>() -> Vec<TestCase<SuiteContext<'a>>> {
    vec![
        TestCase {
            name: "idle_desktop_produces_zero_fps",
            suite: "occlusion",
            run: idle_desktop_produces_zero_fps,
        },
        TestCase {
            name: "occlusion_covered_window_commits_produce_zero_fps",
            suite: "occlusion",
            run: occlusion_covered_window_commits_produce_zero_fps,
        },
    ]
}

fn read_output_fps(ctx: &mut SuiteContext<'_>) -> anyhow::Result<f32> {
    let stats = ctx.ipc.presentation_stats()?;
    stats
        .outputs
        .iter()
        .find(|o| o.output == ctx.target_output)
        .map(|o| o.fps)
        .ok_or_else(|| {
            anyhow::anyhow!("missing presentation stats for output `{}`", ctx.target_output)
        })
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

fn full_buffer_rect(win: &TestWindow, buf_idx: usize) -> RectU {
    RectU {
        x: 0,
        y: 0,
        width: win.buffers[buf_idx].width,
        height: win.buffers[buf_idx].height,
    }
}

fn idle_desktop_produces_zero_fps(ctx: &mut SuiteContext<'_>) -> anyhow::Result<TestOutcome> {
    std::thread::sleep(IDLE_FPS_SETTLE);
    let fps = read_output_fps(ctx)?;
    let metrics = TestMetrics { fps: Some(fps), ..TestMetrics::default() };

    if fps == 0.0 {
        Ok(TestOutcome::Pass(metrics))
    } else {
        Ok(TestOutcome::Fail {
            metrics,
            reason: format!("expected idle desktop fps == 0.0, got {fps:.1}"),
            artifacts: Vec::new(),
        })
    }
}

fn occlusion_covered_window_commits_produce_zero_fps(
    ctx: &mut SuiteContext<'_>,
) -> anyhow::Result<TestOutcome> {
    let mut win_a = ctx
        .wl
        .create_window(WINDOW_WIDTH, WINDOW_HEIGHT, "tema-e2e-occlusion-a")?;
    let mut win_b: Option<TestWindow> = None;

    let res = run_occlusion_covered_test(ctx, &mut win_a, &mut win_b);

    if let Some(b) = win_b.take() {
        let destroy_b = ctx.wl.destroy_window(b);
        if let Err(err) = destroy_b {
            if res.is_ok() {
                let _ = ctx.wl.destroy_window(win_a);
                return Err(err);
            }
        }
    }

    let destroy_a = ctx.wl.destroy_window(win_a);
    if let Err(err) = destroy_a {
        if res.is_ok() {
            return Err(err);
        }
    } else {
        let _ = ctx.wl.roundtrip(PRESENT_TIMEOUT);
    }

    res
}

fn run_occlusion_covered_test(
    ctx: &mut SuiteContext<'_>,
    win_a: &mut TestWindow,
    win_b_slot: &mut Option<TestWindow>,
) -> anyhow::Result<TestOutcome> {
    // 1. Map window A (400x300, solid blue) and wait presented.
    win_a.buffers[0].fill_rgba(COLOR_WINDOW_A_BLUE)?;
    win_a.buffers[1].fill_rgba(COLOR_WINDOW_A_ALT)?;
    let full_rect_a = full_buffer_rect(win_a, 0);
    commit_expect_presented(ctx, win_a, 0, &[full_rect_a])?;

    // 2. Create window B (400x300), commit an initial non-null buffer + wait presented
    // so it is mapped into the workspace before requesting fullscreen.
    let mut win_b = ctx
        .wl
        .create_window(WINDOW_WIDTH, WINDOW_HEIGHT, "tema-e2e-occlusion-b")?;
    win_b.buffers[0].fill_rgba(COLOR_WINDOW_B_DARK_GREEN)?;
    let initial_rect_b = full_buffer_rect(&win_b, 0);
    commit_expect_presented(ctx, &win_b, 0, &[initial_rect_b])?;
    *win_b_slot = Some(win_b);

    let win_b = win_b_slot.as_mut().expect("window B just stored");
    let (_fs_w, _fs_h) = ctx
        .wl
        .set_fullscreen_and_reallocate(win_b, true, PRESENT_TIMEOUT)?;
    win_b.buffers[0].fill_rgba(COLOR_WINDOW_B_DARK_GREEN)?;
    let full_rect_b = full_buffer_rect(win_b, 0);
    commit_expect_presented(ctx, win_b, 0, &[full_rect_b])?;
    std::thread::sleep(FULLSCREEN_ANIMATION_SETTLE);

    // 3. Commit window A every ~33ms for 1400ms with alternating colors while occluded.
    let commit_start = Instant::now();
    let mut last_idx = 0usize;
    while commit_start.elapsed() < OCCLUDED_COMMIT_DURATION {
        if is_interrupted() {
            return Ok(TestOutcome::Skip {
                metrics: TestMetrics::default(),
                reason: "interrupted by signal".to_string(),
            });
        }

        let idx = 1 - last_idx;
        ctx.wl.commit_without_wait(win_a, idx, &[full_rect_a])?;
        last_idx = idx;

        let remaining = OCCLUDED_COMMIT_DURATION.saturating_sub(commit_start.elapsed());
        if remaining.is_zero() {
            break;
        }
        std::thread::sleep(OCCLUDED_COMMIT_INTERVAL.min(remaining));
    }

    // 4. Assert 0 compositor redraws occurred while window A was covered.
    let occluded_fps = read_output_fps(ctx)?;
    if occluded_fps != 0.0 {
        return Ok(TestOutcome::Fail {
            metrics: TestMetrics { fps: Some(occluded_fps), ..TestMetrics::default() },
            reason: format!(
                "expected occluded window commits to produce fps == 0.0, got {occluded_fps:.1}"
            ),
            artifacts: Vec::new(),
        });
    }

    // 5. Destroy window B, settle close animation, commit window A + presented,
    // and verify two-pass pixel parity against ForceFullRedraw.
    if let Some(b) = win_b_slot.take() {
        ctx.wl.destroy_window(b)?;
        ctx.wl.roundtrip(PRESENT_TIMEOUT)?;
    }
    std::thread::sleep(CLOSE_ANIMATION_SETTLE);

    let reveal_idx = 1 - last_idx;
    commit_expect_presented(ctx, win_a, reveal_idx, &[full_rect_a])?;

    let frame_a = ctx.wl.capture_output(&ctx.target_output, CAPTURE_TIMEOUT)?;
    ctx.ipc.force_full_redraw(Some(ctx.target_output.clone()))?;
    let frame_b = ctx.wl.capture_output(&ctx.target_output, CAPTURE_TIMEOUT)?;

    let diff = diff_frames(&frame_a, &frame_b, None)?;
    let metrics = TestMetrics {
        max_channel_diff: Some(diff.max_channel_diff),
        diff_pixels: Some(diff.diff_pixels),
        fps: Some(occluded_fps),
        ..TestMetrics::default()
    };

    if diff.max_channel_diff > 0 {
        let test_name = "occlusion_covered_window_commits_produce_zero_fps";
        let reason = format!(
            "post-unocclusion pixel diff max_channel_diff={} (diff_pixels={}/{})",
            diff.max_channel_diff, diff.diff_pixels, diff.total_pixels
        );
        let metrics_json = serde_json::json!({
            "test": test_name,
            "output": ctx.target_output,
            "occluded_fps": occluded_fps,
            "diff": diff,
        });
        let artifacts = save_failure_artifacts(
            &ctx.artifacts_dir,
            test_name,
            &frame_a,
            &frame_b,
            &metrics_json,
        )?;
        return Ok(TestOutcome::Fail { metrics, reason, artifacts });
    }

    Ok(TestOutcome::Pass(metrics))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn occlusion_suite_registers_expected_tests() {
        let registered = tests();
        assert_eq!(registered.len(), 2);
        assert_eq!(registered[0].suite, "occlusion");
        assert_eq!(registered[0].name, "idle_desktop_produces_zero_fps");
        assert_eq!(registered[1].suite, "occlusion");
        assert_eq!(registered[1].name, "occlusion_covered_window_commits_produce_zero_fps");
    }
}
