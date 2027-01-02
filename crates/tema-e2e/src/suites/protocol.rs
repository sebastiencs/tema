use std::time::{Duration, Instant};

use anyhow::bail;

use {
    super::SuiteContext,
    crate::{
        ipc::ConfigOverrideSession,
        oracle::{save_png, CapturedFrame, RectU},
        runner::{TestCase, TestMetrics, TestOutcome},
        wayland::{FractionalScaleHandle, PopupHandle, SubsurfaceHandle, TestWindow},
    },
};

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(3);
const FULLSCREEN_ANIMATION_SETTLE: Duration = Duration::from_millis(400);
const SCALE_POLL_INTERVAL: Duration = Duration::from_millis(20);
const SCALE_APPLY_TIMEOUT: Duration = Duration::from_millis(400);
const SCALE_RESTORE_TIMEOUT: Duration = Duration::from_secs(1);
const DISK_RELOAD_DEBOUNCE: Duration = Duration::from_millis(200);

const COLOR_DARK_BG: [u8; 4] = [0x20, 0x20, 0x20, 0xFF];
const COLOR_MID_GRAY: [u8; 4] = [0x40, 0x40, 0x40, 0xFF];
const COLOR_RED: [u8; 4] = [0xFF, 0x00, 0x00, 0xFF];
const COLOR_GREEN: [u8; 4] = [0x00, 0xFF, 0x00, 0xFF];
const COLOR_BLUE: [u8; 4] = [0x00, 0x00, 0xFF, 0xFF];
const COLOR_CYAN: [u8; 4] = [0x00, 0xFF, 0xFF, 0xFF];
const COLOR_MAGENTA: [u8; 4] = [0xFF, 0x00, 0xFF, 0xFF];
const COLOR_TILE_GREEN: [u8; 4] = [0x00, 0xC8, 0x50, 0xFF];
const COLOR_POPUP_GREEN: [u8; 4] = [0x00, 0xD0, 0x00, 0xFF];
const COLOR_POPUP_BLUE: [u8; 4] = [0x00, 0x60, 0xFF, 0xFF];

const FRACTIONAL_SCALES: [f64; 4] = [1.25, 1.5, 1.6, 1.75];

pub fn tests<'a>() -> Vec<TestCase<SuiteContext<'a>>> {
    vec![
        TestCase {
            name: "protocol_subsurface_sync_and_desync_commit",
            suite: "protocol",
            run: protocol_subsurface_sync_and_desync_commit,
        },
        TestCase {
            name: "protocol_nested_desync_under_sync_flushes_on_parent_desync",
            suite: "protocol",
            run: protocol_nested_desync_under_sync_flushes_on_parent_desync,
        },
        TestCase {
            name: "protocol_subsurface_place_above_without_buffer_attach",
            suite: "protocol",
            run: protocol_subsurface_place_above_without_buffer_attach,
        },
        TestCase {
            name: "protocol_fractional_scale_adjacent_tiles_zero_seam",
            suite: "protocol",
            run: protocol_fractional_scale_adjacent_tiles_zero_seam,
        },
        TestCase {
            name: "protocol_nested_xdg_popup_open_close_and_parent_unmap",
            suite: "protocol",
            run: protocol_nested_xdg_popup_open_close_and_parent_unmap,
        },
    ]
}

fn output_scale(ctx: &mut SuiteContext<'_>) -> anyhow::Result<f64> {
    let outputs = ctx.ipc.outputs()?;
    outputs
        .into_iter()
        .find(|o| o.name == ctx.target_output)
        .map(|o| o.scale)
        .ok_or_else(|| anyhow::anyhow!("output `{}` not found in IPC outputs", ctx.target_output))
}

fn logical_to_physical(lx: u32, ly: u32, scale: f64, frame: &CapturedFrame) -> (u32, u32) {
    let px = ((lx as f64 * scale).round() as u32).min(frame.width.saturating_sub(1));
    let py = ((ly as f64 * scale).round() as u32).min(frame.height.saturating_sub(1));
    (px, py)
}

fn sample_rgb(frame: &CapturedFrame, px: u32, py: u32) -> [u8; 3] {
    let idx = ((py as usize) * (frame.width as usize) + (px as usize)) * 4;
    [frame.rgba[idx], frame.rgba[idx + 1], frame.rgba[idx + 2]]
}

fn channel_diff(a: [u8; 3], b: [u8; 3]) -> u8 {
    a[0].abs_diff(b[0])
        .max(a[1].abs_diff(b[1]))
        .max(a[2].abs_diff(b[2]))
}

fn fail_with_frame(
    ctx: &SuiteContext<'_>,
    test_name: &str,
    step: &str,
    frame: &CapturedFrame,
    reason: String,
) -> anyhow::Result<TestOutcome> {
    let path = ctx
        .artifacts_dir
        .join(test_name)
        .join(format!("{step}.png"));
    save_png(&path, frame)?;
    Ok(TestOutcome::Fail {
        metrics: TestMetrics::default(),
        reason,
        artifacts: vec![path],
    })
}

fn check_pixel_matches(
    ctx: &SuiteContext<'_>,
    test_name: &str,
    step: &str,
    frame: &CapturedFrame,
    logical_xy: (u32, u32),
    scale: f64,
    expected: ([u8; 4], u8),
) -> anyhow::Result<Option<TestOutcome>> {
    let (lx, ly) = logical_xy;
    let (expected_rgba, tolerance) = expected;
    let (px, py) = logical_to_physical(lx, ly, scale, frame);
    let actual = sample_rgb(frame, px, py);
    let expected_rgb = [expected_rgba[0], expected_rgba[1], expected_rgba[2]];
    let diff = channel_diff(actual, expected_rgb);
    if diff > tolerance {
        let reason = format!(
            "{step}: logical ({lx}, {ly}) -> physical ({px}, {py}) rgb={actual:?}, expected={expected_rgb:?} (diff={diff} > {tolerance})"
        );
        return Ok(Some(fail_with_frame(ctx, test_name, step, frame, reason)?));
    }
    Ok(None)
}

fn create_fullscreen_window(
    ctx: &mut SuiteContext<'_>,
    rgba: [u8; 4],
    settle_animation: bool,
) -> anyhow::Result<TestWindow> {
    let mut win = ctx.wl.create_window(400, 300, "tema-e2e-protocol")?;
    let init_res = (|| -> anyhow::Result<()> {
        win.buffers[0].fill_rgba(rgba)?;
        let init_rect = RectU {
            x: 0,
            y: 0,
            width: win.buffers[0].width,
            height: win.buffers[0].height,
        };
        ctx.wl
            .commit_and_wait_presented(&win, 0, &[init_rect], DEFAULT_TIMEOUT)?;
        ctx.wl
            .set_fullscreen_and_reallocate(&mut win, true, DEFAULT_TIMEOUT)?;
        win.buffers[0].fill_rgba(rgba)?;
        let fs_rect = RectU {
            x: 0,
            y: 0,
            width: win.buffers[0].width,
            height: win.buffers[0].height,
        };
        ctx.wl
            .commit_and_wait_presented(&win, 0, &[fs_rect], DEFAULT_TIMEOUT)?;
        if settle_animation {
            std::thread::sleep(FULLSCREEN_ANIMATION_SETTLE);
        } else {
            ctx.wl.roundtrip(DEFAULT_TIMEOUT)?;
        }
        Ok(())
    })();

    if let Err(err) = init_res {
        let _ = ctx.wl.destroy_window(win);
        let _ = ctx.wl.roundtrip(DEFAULT_TIMEOUT);
        return Err(err);
    }
    Ok(win)
}

fn build_scale_kdl(target_output: &str, req_scale: f64) -> String {
    let escaped_output = target_output.replace('\\', "\\\\").replace('"', "\\\"");
    format!(
        "animations {{ global enabled=#false }}\n\
         output \"{escaped_output}\" {{ scale {req_scale}; supersample-2x \"off\" }}\n"
    )
}

fn wait_for_scale_settle(ctx: &mut SuiteContext<'_>, prev_scale: f64) -> anyhow::Result<f64> {
    if ctx.config_path.is_some() {
        std::thread::sleep(DISK_RELOAD_DEBOUNCE);
    }
    let deadline = Instant::now() + SCALE_APPLY_TIMEOUT;
    loop {
        ctx.wl.roundtrip(DEFAULT_TIMEOUT)?;
        let current = output_scale(ctx)?;
        if (current - prev_scale).abs() > 1e-4 || Instant::now() >= deadline {
            return Ok(current);
        }
        std::thread::sleep(SCALE_POLL_INTERVAL);
    }
}

fn wait_for_scale_restore(ctx: &mut SuiteContext<'_>, initial_scale: f64) -> anyhow::Result<()> {
    if ctx.config_path.is_some() {
        std::thread::sleep(DISK_RELOAD_DEBOUNCE);
    }
    let deadline = Instant::now() + SCALE_RESTORE_TIMEOUT;
    loop {
        ctx.wl.roundtrip(DEFAULT_TIMEOUT)?;
        let current = output_scale(ctx)?;
        if (current - initial_scale).abs() <= 1e-4 {
            return Ok(());
        }
        if Instant::now() >= deadline {
            bail!(
                "timed out waiting for output `{}` scale to restore to {initial_scale} (currently {current})",
                ctx.target_output
            );
        }
        std::thread::sleep(SCALE_POLL_INTERVAL);
    }
}

fn skip_missing_capability(reason: &str) -> TestOutcome {
    TestOutcome::Skip { metrics: TestMetrics::default(), reason: reason.to_string() }
}

fn finish_cleanup(
    ctx: &mut SuiteContext<'_>,
    res: anyhow::Result<TestOutcome>,
    cleanup_errors: Vec<anyhow::Error>,
    do_roundtrip: bool,
) -> anyhow::Result<TestOutcome> {
    let rt_res = if do_roundtrip { ctx.wl.roundtrip(Duration::from_secs(2)) } else { Ok(()) };
    if res.is_ok() {
        if let Some(err) = cleanup_errors.into_iter().next() {
            return Err(err);
        }
        rt_res?;
    }
    res
}

fn protocol_subsurface_sync_and_desync_commit(
    ctx: &mut SuiteContext<'_>,
) -> anyhow::Result<TestOutcome> {
    const TEST_NAME: &str = "protocol_subsurface_sync_and_desync_commit";
    if !ctx.wl.has_subcompositor() {
        return Ok(skip_missing_capability("compositor lacks wl_subcompositor"));
    }

    let mut win_slot: Option<TestWindow> = None;
    let mut sub_slot: Option<SubsurfaceHandle> = None;

    let res = (|| -> anyhow::Result<TestOutcome> {
        let win = create_fullscreen_window(ctx, COLOR_DARK_BG, true)?;
        win_slot = Some(win);
        let win_surface = win_slot.as_ref().unwrap().surface_id;
        let scale = output_scale(ctx)?;

        let sub = ctx
            .wl
            .create_subsurface(win_surface, 100, 100, 200, 200, COLOR_RED)?;
        sub_slot = Some(sub);

        ctx.wl.commit_surface_no_buffer(win_surface, true)?;
        let frame1 = ctx.wl.capture_output(&ctx.target_output, DEFAULT_TIMEOUT)?;
        if let Some(fail) = check_pixel_matches(
            ctx,
            TEST_NAME,
            "frame1_initial_red",
            &frame1,
            (200, 200),
            scale,
            (COLOR_RED, 2),
        )? {
            return Ok(fail);
        }

        // Sync check: subsurface starts synchronized; commit without parent commit must not appear.
        ctx.wl
            .commit_subsurface(sub_slot.as_mut().unwrap(), COLOR_GREEN, false)?;
        ctx.wl.roundtrip(DEFAULT_TIMEOUT)?;
        std::thread::sleep(Duration::from_millis(50));

        let frame2 = ctx.wl.capture_output(&ctx.target_output, DEFAULT_TIMEOUT)?;
        if let Some(fail) = check_pixel_matches(
            ctx,
            TEST_NAME,
            "frame2_sync_still_red",
            &frame2,
            (200, 200),
            scale,
            (COLOR_RED, 2),
        )? {
            return Ok(fail);
        }

        // Parent commit flushes cached synchronized subsurface state.
        ctx.wl.commit_surface_no_buffer(win_surface, true)?;
        let frame3 = ctx.wl.capture_output(&ctx.target_output, DEFAULT_TIMEOUT)?;
        if let Some(fail) = check_pixel_matches(
            ctx,
            TEST_NAME,
            "frame3_parent_commit_green",
            &frame3,
            (200, 200),
            scale,
            (COLOR_GREEN, 2),
        )? {
            return Ok(fail);
        }

        // Desync check: commit directly without committing parent.
        ctx.wl.subsurface_set_desync(sub_slot.as_ref().unwrap())?;
        ctx.wl
            .commit_subsurface(sub_slot.as_mut().unwrap(), COLOR_BLUE, true)?;
        let frame4 = ctx.wl.capture_output(&ctx.target_output, DEFAULT_TIMEOUT)?;
        if let Some(fail) = check_pixel_matches(
            ctx,
            TEST_NAME,
            "frame4_desync_blue",
            &frame4,
            (200, 200),
            scale,
            (COLOR_BLUE, 2),
        )? {
            return Ok(fail);
        }

        Ok(TestOutcome::Pass(TestMetrics::default()))
    })();

    let mut errs = Vec::new();
    if let Some(sub) = sub_slot.take() {
        if let Err(e) = ctx.wl.destroy_subsurface(sub) {
            errs.push(e);
        }
    }
    if let Some(win) = win_slot.take() {
        if let Err(e) = ctx.wl.destroy_window(win) {
            errs.push(e);
        }
    }
    finish_cleanup(ctx, res, errs, true)
}

fn protocol_nested_desync_under_sync_flushes_on_parent_desync(
    ctx: &mut SuiteContext<'_>,
) -> anyhow::Result<TestOutcome> {
    const TEST_NAME: &str = "protocol_nested_desync_under_sync_flushes_on_parent_desync";
    if !ctx.wl.has_subcompositor() {
        return Ok(skip_missing_capability("compositor lacks wl_subcompositor"));
    }

    let mut win_slot: Option<TestWindow> = None;
    let mut mid_slot: Option<SubsurfaceHandle> = None;
    let mut leaf_slot: Option<SubsurfaceHandle> = None;

    let res = (|| -> anyhow::Result<TestOutcome> {
        let win = create_fullscreen_window(ctx, COLOR_DARK_BG, true)?;
        win_slot = Some(win);
        let win_surface = win_slot.as_ref().unwrap().surface_id;
        let scale = output_scale(ctx)?;

        let mid = ctx
            .wl
            .create_subsurface(win_surface, 100, 100, 240, 240, COLOR_MID_GRAY)?;
        mid_slot = Some(mid);
        let mid_surface = mid_slot.as_ref().unwrap().surface_id;

        let leaf = ctx
            .wl
            .create_subsurface(mid_surface, 20, 20, 160, 160, COLOR_RED)?;
        leaf_slot = Some(leaf);

        ctx.wl.subsurface_set_desync(leaf_slot.as_ref().unwrap())?;
        ctx.wl.commit_surface_no_buffer(mid_surface, false)?;
        ctx.wl.commit_surface_no_buffer(win_surface, true)?;

        let frame1 = ctx.wl.capture_output(&ctx.target_output, DEFAULT_TIMEOUT)?;
        if let Some(fail) = check_pixel_matches(
            ctx,
            TEST_NAME,
            "frame1_initial_red",
            &frame1,
            (200, 200),
            scale,
            (COLOR_RED, 2),
        )? {
            return Ok(fail);
        }

        // Because mid is synchronized, desync leaf acts synchronized and caches Cyan.
        ctx.wl
            .commit_subsurface(leaf_slot.as_mut().unwrap(), COLOR_CYAN, false)?;
        ctx.wl.roundtrip(DEFAULT_TIMEOUT)?;
        std::thread::sleep(Duration::from_millis(50));

        let frame2 = ctx.wl.capture_output(&ctx.target_output, DEFAULT_TIMEOUT)?;
        if let Some(fail) = check_pixel_matches(
            ctx,
            TEST_NAME,
            "frame2_cached_still_red",
            &frame2,
            (200, 200),
            scale,
            (COLOR_RED, 2),
        )? {
            return Ok(fail);
        }

        // Switching mid to desync must recursively flush leaf's cached update.
        ctx.wl.subsurface_set_desync(mid_slot.as_ref().unwrap())?;
        ctx.wl.roundtrip(DEFAULT_TIMEOUT)?;
        std::thread::sleep(Duration::from_millis(80));

        let frame3 = ctx.wl.capture_output(&ctx.target_output, DEFAULT_TIMEOUT)?;
        if let Some(fail) = check_pixel_matches(
            ctx,
            TEST_NAME,
            "frame3_flushed_cyan",
            &frame3,
            (200, 200),
            scale,
            (COLOR_CYAN, 2),
        )? {
            return Ok(fail);
        }

        Ok(TestOutcome::Pass(TestMetrics::default()))
    })();

    let mut errs = Vec::new();
    if let Some(leaf) = leaf_slot.take() {
        if let Err(e) = ctx.wl.destroy_subsurface(leaf) {
            errs.push(e);
        }
    }
    if let Some(mid) = mid_slot.take() {
        if let Err(e) = ctx.wl.destroy_subsurface(mid) {
            errs.push(e);
        }
    }
    if let Some(win) = win_slot.take() {
        if let Err(e) = ctx.wl.destroy_window(win) {
            errs.push(e);
        }
    }
    finish_cleanup(ctx, res, errs, true)
}

fn protocol_subsurface_place_above_without_buffer_attach(
    ctx: &mut SuiteContext<'_>,
) -> anyhow::Result<TestOutcome> {
    const TEST_NAME: &str = "protocol_subsurface_place_above_without_buffer_attach";
    if !ctx.wl.has_subcompositor() {
        return Ok(skip_missing_capability("compositor lacks wl_subcompositor"));
    }

    let mut win_slot: Option<TestWindow> = None;
    let mut sub_a_slot: Option<SubsurfaceHandle> = None;
    let mut sub_b_slot: Option<SubsurfaceHandle> = None;

    let res = (|| -> anyhow::Result<TestOutcome> {
        let win = create_fullscreen_window(ctx, COLOR_DARK_BG, true)?;
        win_slot = Some(win);
        let win_surface = win_slot.as_ref().unwrap().surface_id;
        let scale = output_scale(ctx)?;

        let sub_a = ctx
            .wl
            .create_subsurface(win_surface, 100, 100, 200, 200, COLOR_RED)?;
        sub_a_slot = Some(sub_a);

        let sub_b = ctx
            .wl
            .create_subsurface(win_surface, 100, 100, 200, 200, COLOR_BLUE)?;
        sub_b_slot = Some(sub_b);

        ctx.wl.commit_surface_no_buffer(win_surface, true)?;

        let frame1 = ctx.wl.capture_output(&ctx.target_output, DEFAULT_TIMEOUT)?;
        if let Some(fail) = check_pixel_matches(
            ctx,
            TEST_NAME,
            "frame1_initial_blue",
            &frame1,
            (200, 200),
            scale,
            (COLOR_BLUE, 2),
        )? {
            return Ok(fail);
        }

        let sub_b_surface = sub_b_slot.as_ref().unwrap().surface_id;
        ctx.wl
            .subsurface_place_above(sub_a_slot.as_ref().unwrap(), sub_b_surface)?;
        ctx.wl.commit_surface_no_buffer(win_surface, true)?;

        let frame2 = ctx.wl.capture_output(&ctx.target_output, DEFAULT_TIMEOUT)?;
        if let Some(fail) = check_pixel_matches(
            ctx,
            TEST_NAME,
            "frame2_reordered_red",
            &frame2,
            (200, 200),
            scale,
            (COLOR_RED, 2),
        )? {
            return Ok(fail);
        }

        Ok(TestOutcome::Pass(TestMetrics::default()))
    })();

    let mut errs = Vec::new();
    if let Some(sub_b) = sub_b_slot.take() {
        if let Err(e) = ctx.wl.destroy_subsurface(sub_b) {
            errs.push(e);
        }
    }
    if let Some(sub_a) = sub_a_slot.take() {
        if let Err(e) = ctx.wl.destroy_subsurface(sub_a) {
            errs.push(e);
        }
    }
    if let Some(win) = win_slot.take() {
        if let Err(e) = ctx.wl.destroy_window(win) {
            errs.push(e);
        }
    }
    finish_cleanup(ctx, res, errs, true)
}

fn verify_fractional_scale_case(
    ctx: &mut SuiteContext<'_>,
    req_scale: f64,
    scale: f64,
) -> anyhow::Result<TestOutcome> {
    const TEST_NAME: &str = "protocol_fractional_scale_adjacent_tiles_zero_seam";

    let mut win_slot: Option<TestWindow> = None;
    let mut left_slot: Option<SubsurfaceHandle> = None;
    let mut right_slot: Option<SubsurfaceHandle> = None;
    let mut fs_slot: Option<FractionalScaleHandle> = None;

    let res = (|| -> anyhow::Result<TestOutcome> {
        let win = create_fullscreen_window(ctx, COLOR_MAGENTA, false)?;
        win_slot = Some(win);
        let win_surface = win_slot.as_ref().unwrap().surface_id;

        let fs = ctx.wl.create_fractional_scale(win_surface)?;
        fs_slot = Some(fs);
        let v120 = ctx
            .wl
            .wait_fractional_scale(fs_slot.as_ref().unwrap(), Duration::from_secs(2))?;
        let expected_v120 = (scale * 120.0).round() as u32;
        if v120 == 0 || v120.abs_diff(expected_v120) > 1 {
            return Ok(TestOutcome::Fail {
                metrics: TestMetrics::default(),
                reason: format!(
                    "req_scale={req_scale}, applied_scale={scale}: wp_fractional_scale_v1 preferred_scale={v120}, expected={expected_v120} (±1)"
                ),
                artifacts: Vec::new(),
            });
        }

        let left_sub =
            ctx.wl
                .create_subsurface(win_surface, 100, 100, 201, 200, COLOR_TILE_GREEN)?;
        left_slot = Some(left_sub);
        let right_sub =
            ctx.wl
                .create_subsurface(win_surface, 301, 100, 201, 200, COLOR_TILE_GREEN)?;
        right_slot = Some(right_sub);

        ctx.wl.commit_surface_no_buffer(win_surface, true)?;
        let frame = ctx.wl.capture_output(&ctx.target_output, DEFAULT_TIMEOUT)?;

        let expected_rgb = [COLOR_TILE_GREEN[0], COLOR_TILE_GREEN[1], COLOR_TILE_GREEN[2]];
        let x_center = (301.0 * scale).round() as u32;
        let x_start = x_center.saturating_sub(4);
        let x_end = (x_center + 4).min(frame.width.saturating_sub(1));
        let y_start = ((110.0 * scale).round() as u32).min(frame.height.saturating_sub(1));
        let y_end = ((290.0 * scale).round() as u32).min(frame.height.saturating_sub(1));

        for py in y_start..=y_end {
            for px in x_start..=x_end {
                let actual = sample_rgb(&frame, px, py);
                let diff = channel_diff(actual, expected_rgb);
                if diff > 2 {
                    let step = format!("seam_req_{req_scale}");
                    let reason = format!(
                        "req_scale={req_scale}, applied_scale={scale}: seam bleed at physical ({px}, {py}) rgb={actual:?}, expected={expected_rgb:?} (diff={diff} > 2)"
                    );
                    return fail_with_frame(ctx, TEST_NAME, &step, &frame, reason);
                }
            }
        }

        Ok(TestOutcome::Pass(TestMetrics::default()))
    })();

    let mut errs = Vec::new();
    if let Some(fs) = fs_slot.take() {
        if let Err(e) = ctx.wl.destroy_fractional_scale(fs) {
            errs.push(e);
        }
    }
    if let Some(right) = right_slot.take() {
        if let Err(e) = ctx.wl.destroy_subsurface(right) {
            errs.push(e);
        }
    }
    if let Some(left) = left_slot.take() {
        if let Err(e) = ctx.wl.destroy_subsurface(left) {
            errs.push(e);
        }
    }
    if let Some(win) = win_slot.take() {
        if let Err(e) = ctx.wl.destroy_window(win) {
            errs.push(e);
        }
    }
    finish_cleanup(ctx, res, errs, true)
}

fn protocol_fractional_scale_adjacent_tiles_zero_seam(
    ctx: &mut SuiteContext<'_>,
) -> anyhow::Result<TestOutcome> {
    if !ctx.wl.has_subcompositor() {
        return Ok(skip_missing_capability("compositor lacks wl_subcompositor"));
    }
    if !ctx.wl.has_fractional_scale() {
        return Ok(skip_missing_capability("compositor lacks wp_fractional_scale_manager_v1"));
    }

    let initial_scale = output_scale(ctx)?;
    let mut session = ConfigOverrideSession::new(ctx.config_path.clone())?;

    let result = (|| -> anyhow::Result<TestOutcome> {
        let mut prev_scale = initial_scale;
        for req_scale in FRACTIONAL_SCALES {
            let kdl = build_scale_kdl(&ctx.target_output, req_scale);
            session.apply(&kdl)?;
            let scale = wait_for_scale_settle(ctx, prev_scale)?;
            prev_scale = scale;

            match verify_fractional_scale_case(ctx, req_scale, scale)? {
                TestOutcome::Pass(_) => {}
                other => return Ok(other),
            }
        }
        Ok(TestOutcome::Pass(TestMetrics::default()))
    })();

    let restore_res = session.restore();
    let settle_res = wait_for_scale_restore(ctx, initial_scale);

    if result.is_ok() {
        restore_res?;
        settle_res?;
    }
    result
}

fn protocol_nested_xdg_popup_open_close_and_parent_unmap(
    ctx: &mut SuiteContext<'_>,
) -> anyhow::Result<TestOutcome> {
    const TEST_NAME: &str = "protocol_nested_xdg_popup_open_close_and_parent_unmap";

    let mut win_slot: Option<TestWindow> = None;
    let mut child_slot: Option<PopupHandle> = None;
    let mut grandchild_slot: Option<PopupHandle> = None;

    let res = (|| -> anyhow::Result<TestOutcome> {
        let win = create_fullscreen_window(ctx, COLOR_DARK_BG, true)?;
        win_slot = Some(win);
        let win_xdg = win_slot.as_ref().unwrap().xdg_surface_id;
        let scale = output_scale(ctx)?;

        let child_popup = ctx.wl.create_popup(
            win_xdg,
            (100, 100, 10, 10),
            (200, 200),
            (0, 0),
            COLOR_POPUP_GREEN,
        )?;
        child_slot = Some(child_popup);
        let child_xdg = child_slot.as_ref().unwrap().xdg_surface_id;

        let grandchild_popup = ctx.wl.create_popup(
            child_xdg,
            (40, 40, 10, 10),
            (120, 120),
            (0, 0),
            COLOR_POPUP_BLUE,
        )?;
        grandchild_slot = Some(grandchild_popup);

        let frame1 = ctx.wl.capture_output(&ctx.target_output, DEFAULT_TIMEOUT)?;
        if let Some(fail) = check_pixel_matches(
            ctx,
            TEST_NAME,
            "frame1_child_popup_green",
            &frame1,
            (115, 115),
            scale,
            (COLOR_POPUP_GREEN, 4),
        )? {
            return Ok(fail);
        }
        if let Some(fail) = check_pixel_matches(
            ctx,
            TEST_NAME,
            "frame1_grandchild_popup_blue",
            &frame1,
            (180, 180),
            scale,
            (COLOR_POPUP_BLUE, 4),
        )? {
            return Ok(fail);
        }

        ctx.wl.unmap_window(win_slot.as_ref().unwrap())?;
        let grandchild_done = ctx
            .wl
            .wait_popup_done(grandchild_slot.as_ref().unwrap(), Duration::from_secs(2))?;
        let child_done = ctx
            .wl
            .wait_popup_done(child_slot.as_ref().unwrap(), Duration::from_secs(2))?;
        if !grandchild_done || !child_done {
            return Ok(TestOutcome::Fail {
                metrics: TestMetrics::default(),
                reason: format!(
                    "expected popup_done after parent unmap: grandchild_done={grandchild_done}, child_done={child_done}"
                ),
                artifacts: Vec::new(),
            });
        }

        ctx.wl.roundtrip(DEFAULT_TIMEOUT)?;
        std::thread::sleep(Duration::from_millis(50));
        let frame2 = ctx.wl.capture_output(&ctx.target_output, DEFAULT_TIMEOUT)?;

        let green_rgb = [COLOR_POPUP_GREEN[0], COLOR_POPUP_GREEN[1], COLOR_POPUP_GREEN[2]];
        let blue_rgb = [COLOR_POPUP_BLUE[0], COLOR_POPUP_BLUE[1], COLOR_POPUP_BLUE[2]];
        for (step, lx, ly) in [
            ("frame2_child_unmapped", 115u32, 115u32),
            ("frame2_grandchild_unmapped", 180u32, 180u32),
        ] {
            let (px, py) = logical_to_physical(lx, ly, scale, &frame2);
            let actual = sample_rgb(&frame2, px, py);
            let diff_green = channel_diff(actual, green_rgb);
            let diff_blue = channel_diff(actual, blue_rgb);
            if diff_green <= 20 || diff_blue <= 20 {
                let reason = format!(
                    "{step}: popup pixel still visible at logical ({lx}, {ly}) -> physical ({px}, {py}) rgb={actual:?} (diff_green={diff_green}, diff_blue={diff_blue})"
                );
                return fail_with_frame(ctx, TEST_NAME, step, &frame2, reason);
            }
        }

        Ok(TestOutcome::Pass(TestMetrics::default()))
    })();

    let mut errs = Vec::new();
    if let Some(grandchild) = grandchild_slot.take() {
        if let Err(e) = ctx.wl.destroy_popup(grandchild) {
            errs.push(e);
        }
    }
    if let Some(child) = child_slot.take() {
        if let Err(e) = ctx.wl.destroy_popup(child) {
            errs.push(e);
        }
    }
    if let Some(win) = win_slot.take() {
        if let Err(e) = ctx.wl.destroy_window(win) {
            errs.push(e);
        }
    }
    finish_cleanup(ctx, res, errs, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protocol_suite_registers_five_tests() {
        let registered = tests();
        assert_eq!(registered.len(), 5);
        for test in &registered {
            assert_eq!(test.suite, "protocol");
        }
    }

    #[test]
    fn build_scale_kdl_preserves_fractional_precision_and_disables_animations() {
        let kdl = build_scale_kdl("DP-1", 1.25);
        assert_eq!(
            kdl,
            "animations { global enabled=#false }\noutput \"DP-1\" { scale 1.25; supersample-2x \"off\" }\n"
        );
        assert!(build_scale_kdl("DP-1", 1.75).contains("scale 1.75"));
    }
}
