use std::time::{Duration, Instant};

use {
    anyhow::Context,
    tema_ipc::{OutputPresentationStats, OutputSummary, SyncMode},
};

use {
    super::SuiteContext,
    crate::{
        ipc::ConfigOverrideSession,
        oracle::RectU,
        runner::{TestCase, TestMetrics, TestOutcome},
        wayland::{SyncobjTimeline, TestWindow, TEARING_HINT_ASYNC},
    },
};

const PRESENT_TIMEOUT: Duration = Duration::from_secs(3);
const DISK_RELOAD_SETTLE: Duration = Duration::from_millis(200);
const VRR_SETTLE: Duration = Duration::from_millis(100);

const WARMUP_COMMITS: usize = 5;
const PACING_MEASURED_COMMITS: usize = 60;
const BUFFER_RELEASE_ITERATIONS: usize = 10;
const TEARING_TEST_FRAMES: usize = 10;
const VRR_TEST_FRAMES: usize = 5;
const EXPLICIT_SYNC_FREE_FRAMES: usize = 6;

const MAX_SAFETY_MARGIN_US: u32 = 4_000;
const FALLBACK_REFRESH_NS: u64 = 16_666_667;
const RELEASE_SLACK_NS: u64 = 10_000_000;
const COMMIT_TIMER_DELAY_MS: u64 = 80;
const COMMIT_TIMER_MIN_ELAPSED: Duration = Duration::from_millis(60);
const SYNCOBJ_UNBLOCK_TIMEOUT: Duration = Duration::from_secs(2);

const TEARING_CONTROL_DESTROY_OPCODE: u16 = 1;
const FIFO_DESTROY_OPCODE: u16 = 2;
const COMMIT_TIMER_DESTROY_OPCODE: u16 = 1;
const SYNCOBJ_TIMELINE_DESTROY_OPCODE: u16 = 0;
const SYNCOBJ_SURFACE_DESTROY_OPCODE: u16 = 0;

const COLOR_BASELINE: [u8; 4] = [24, 48, 88, 255];
const COLOR_TOGGLE_A: [u8; 4] = [235, 92, 52, 255];
const COLOR_TOGGLE_B: [u8; 4] = [64, 212, 128, 255];

pub fn tests<'a>() -> Vec<TestCase<SuiteContext<'a>>> {
    vec![
        TestCase {
            name: "timing_steady_state_pacing_zero_missed_vblanks",
            suite: "timing",
            run: timing_steady_state_pacing_zero_missed_vblanks,
        },
        TestCase {
            name: "timing_buffer_release_within_two_refreshes",
            suite: "timing",
            run: timing_buffer_release_within_two_refreshes,
        },
        TestCase {
            name: "timing_tearing_and_vrr_capability_gated",
            suite: "timing",
            run: timing_tearing_and_vrr_capability_gated,
        },
        TestCase {
            name: "timing_fifo_commit_timer_and_explicit_sync_non_stalling",
            suite: "timing",
            run: timing_fifo_commit_timer_and_explicit_sync_non_stalling,
        },
    ]
}

fn target_output_summary(ctx: &mut SuiteContext<'_>) -> anyhow::Result<OutputSummary> {
    let info = ctx.ipc.system_info()?;
    info.outputs
        .into_iter()
        .find(|o| o.name == ctx.target_output)
        .ok_or_else(|| anyhow::anyhow!("missing OutputSummary for output `{}`", ctx.target_output))
}

fn target_presentation_stats(
    ctx: &mut SuiteContext<'_>,
) -> anyhow::Result<OutputPresentationStats> {
    let stats = ctx.ipc.presentation_stats()?;
    stats
        .outputs
        .into_iter()
        .find(|o| o.output == ctx.target_output)
        .ok_or_else(|| {
            anyhow::anyhow!("missing presentation stats for output `{}`", ctx.target_output)
        })
}

fn clock_monotonic_now() -> anyhow::Result<(u64, u32)> {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: `ts` is a valid mutable `libc::timespec` pointer for `clock_gettime`.
    let rc = unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error())
            .context("clock_gettime(CLOCK_MONOTONIC) failed");
    }
    let sec = u64::try_from(ts.tv_sec).context("CLOCK_MONOTONIC returned negative tv_sec")?;
    let nsec = u32::try_from(ts.tv_nsec).context("CLOCK_MONOTONIC returned negative tv_nsec")?;
    Ok((sec, nsec))
}

fn add_millis_monotonic(sec: u64, nsec: u32, ms: u64) -> (u64, u32) {
    let extra_sec = ms / 1_000;
    let extra_nsec = (ms % 1_000) * 1_000_000;
    let total_nsec = u64::from(nsec) + extra_nsec;
    let carry = total_nsec / 1_000_000_000;
    let final_nsec = (total_nsec % 1_000_000_000) as u32;
    (sec + extra_sec + carry, final_nsec)
}

fn escape_kdl_string(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

fn full_rect(win: &TestWindow, buf_idx: usize) -> RectU {
    RectU {
        x: 0,
        y: 0,
        width: win.buffers[buf_idx].width,
        height: win.buffers[buf_idx].height,
    }
}

fn toggle_rect_for_buffer(win: &TestWindow, buf_idx: usize) -> RectU {
    let w = win.buffers[buf_idx].width;
    let h = win.buffers[buf_idx].height;
    let rw = 16.min(w);
    let rh = 16.min(h);
    let x = 16.min(w.saturating_sub(rw));
    let y = 16.min(h.saturating_sub(rh));
    RectU { x, y, width: rw, height: rh }
}

fn toggle_color(buf_idx: usize) -> [u8; 4] {
    if buf_idx == 0 {
        COLOR_TOGGLE_A
    } else {
        COLOR_TOGGLE_B
    }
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

fn map_window_with_baseline(
    ctx: &mut SuiteContext<'_>,
    win: &mut TestWindow,
) -> anyhow::Result<crate::wayland::PresentResult> {
    win.buffers[0].fill_rgba(COLOR_BASELINE)?;
    win.buffers[1].fill_rgba(COLOR_BASELINE)?;
    let full = full_rect(win, 0);
    ctx.wl
        .commit_and_wait_presented(win, 0, &[full], PRESENT_TIMEOUT)
}

fn map_fullscreen_dual_color(
    ctx: &mut SuiteContext<'_>,
    win: &mut TestWindow,
) -> anyhow::Result<()> {
    win.buffers[0].fill_rgba(COLOR_TOGGLE_A)?;
    let init_full = full_rect(win, 0);
    let init_res = ctx
        .wl
        .commit_and_wait_presented(win, 0, &[init_full], PRESENT_TIMEOUT)?;
    if matches!(init_res, crate::wayland::PresentResult::Discarded) {
        anyhow::bail!("initial commit before fullscreen was discarded");
    }

    ctx.wl
        .set_fullscreen_and_reallocate(win, true, PRESENT_TIMEOUT)?;
    win.buffers[0].fill_rgba(COLOR_TOGGLE_A)?;
    win.buffers[1].fill_rgba(COLOR_TOGGLE_B)?;
    let fs_full = full_rect(win, 0);
    let fs_res = ctx
        .wl
        .commit_and_wait_presented(win, 0, &[fs_full], PRESENT_TIMEOUT)?;
    if matches!(fs_res, crate::wayland::PresentResult::Discarded) {
        anyhow::bail!("initial fullscreen commit was discarded");
    }
    Ok(())
}

fn timing_steady_state_pacing_zero_missed_vblanks(
    ctx: &mut SuiteContext<'_>,
) -> anyhow::Result<TestOutcome> {
    with_window(ctx, 400, 300, "tema-e2e-timing-pacing", |ctx, win| {
        if matches!(map_window_with_baseline(ctx, win)?, crate::wayland::PresentResult::Discarded) {
            return Ok(TestOutcome::Fail {
                metrics: TestMetrics::default(),
                reason: "initial map commit was discarded by compositor".to_string(),
                artifacts: Vec::new(),
            });
        }

        for i in 0..WARMUP_COMMITS {
            let buf_idx = (i + 1) % 2;
            let rect = toggle_rect_for_buffer(win, buf_idx);
            win.buffers[buf_idx].fill_rect_rgba(rect, toggle_color(buf_idx))?;
            let _ = ctx
                .wl
                .commit_and_wait_presented(win, buf_idx, &[rect], PRESENT_TIMEOUT)?;
        }

        let initial_margin_us = target_presentation_stats(ctx)?.safety_margin_us;

        let mut discarded = 0u32;
        let mut missed_vblanks = 0u32;
        let mut prev_seq: Option<u64> = None;

        for i in 0..PACING_MEASURED_COMMITS {
            let buf_idx = i % 2;
            let rect = toggle_rect_for_buffer(win, buf_idx);
            win.buffers[buf_idx].fill_rect_rgba(rect, toggle_color(buf_idx))?;
            match ctx
                .wl
                .commit_and_wait_presented(win, buf_idx, &[rect], PRESENT_TIMEOUT)?
            {
                crate::wayland::PresentResult::Presented { seq, .. } => {
                    if let Some(prev) = prev_seq {
                        if seq > prev + 1 {
                            let gap = u32::try_from(seq - prev - 1).unwrap_or(u32::MAX);
                            missed_vblanks = missed_vblanks.saturating_add(gap);
                        }
                    }
                    prev_seq = Some(seq);
                }
                crate::wayland::PresentResult::Discarded => {
                    discarded = discarded.saturating_add(1);
                }
            }
        }

        let stats = target_presentation_stats(ctx)?;
        let metrics = TestMetrics {
            fps: Some(stats.fps),
            missed_vblanks: Some(missed_vblanks),
            safety_margin_us: Some(stats.safety_margin_us),
            ..TestMetrics::default()
        };

        let max_allowed_margin_us = initial_margin_us.max(MAX_SAFETY_MARGIN_US);
        if discarded > 0 || missed_vblanks > 0 || stats.safety_margin_us > max_allowed_margin_us {
            return Ok(TestOutcome::Fail {
                metrics,
                reason: format!(
                    "pacing check failed: discarded={discarded}, missed_vblanks={missed_vblanks}, safety_margin_us={} (max {max_allowed_margin_us}, initial {initial_margin_us})",
                    stats.safety_margin_us
                ),
                artifacts: Vec::new(),
            });
        }

        Ok(TestOutcome::Pass(metrics))
    })
}

fn timing_buffer_release_within_two_refreshes(
    ctx: &mut SuiteContext<'_>,
) -> anyhow::Result<TestOutcome> {
    with_window(ctx, 400, 300, "tema-e2e-timing-release", |ctx, win| {
        let refresh_ns = match map_window_with_baseline(ctx, win)? {
            crate::wayland::PresentResult::Presented { refresh_ns, .. } => {
                if refresh_ns == 0 {
                    FALLBACK_REFRESH_NS
                } else {
                    u64::from(refresh_ns)
                }
            }
            crate::wayland::PresentResult::Discarded => {
                return Ok(TestOutcome::Fail {
                    metrics: TestMetrics::default(),
                    reason: "initial map commit on buffer 0 was discarded".to_string(),
                    artifacts: Vec::new(),
                });
            }
        };

        let max_wait = Duration::from_nanos(refresh_ns * 2 + RELEASE_SLACK_NS);

        for i in 0..BUFFER_RELEASE_ITERATIONS {
            let cur = (i + 1) % 2;
            let prev = 1 - cur;
            let prev_id = win.buffers[prev].buffer_id;

            ctx.wl.clear_buffer_released(prev_id);
            let rect = toggle_rect_for_buffer(win, cur);
            win.buffers[cur].fill_rect_rgba(rect, toggle_color(cur))?;
            if matches!(
                ctx.wl
                    .commit_and_wait_presented(win, cur, &[rect], PRESENT_TIMEOUT)?,
                crate::wayland::PresentResult::Discarded
            ) {
                return Ok(TestOutcome::Fail {
                    metrics: TestMetrics::default(),
                    reason: format!("commit on buffer {cur} was discarded on iteration {i}"),
                    artifacts: Vec::new(),
                });
            }

            let released = ctx.wl.wait_buffer_released(prev_id, max_wait)?;
            if !released {
                return Ok(TestOutcome::Fail {
                    metrics: TestMetrics::default(),
                    reason: format!(
                        "wl_buffer.release for buffer {prev} (id={prev_id}) did not arrive within {max_wait:?} on iteration {i}"
                    ),
                    artifacts: Vec::new(),
                });
            }
        }

        Ok(TestOutcome::Pass(TestMetrics::default()))
    })
}

fn timing_tearing_and_vrr_capability_gated(
    ctx: &mut SuiteContext<'_>,
) -> anyhow::Result<TestOutcome> {
    let info = ctx.ipc.system_info()?;
    let summary = target_output_summary(ctx)?;

    if !ctx.wl.has_tearing_control() && !summary.vrr_capable {
        return Ok(TestOutcome::Skip {
            metrics: TestMetrics::default(),
            reason: "neither tearing control nor VRR is supported".to_string(),
        });
    }

    let escaped_output = escape_kdl_string(&ctx.target_output);

    if ctx.wl.has_tearing_control() {
        let tearing_kdl = format!(
            "animations {{ global enabled=#false }}\n\
             output \"{escaped_output}\" {{ tearing #true }}\n"
        );
        let tearing_outcome = with_config_override(ctx, &tearing_kdl, |ctx| {
            with_window(ctx, 400, 300, "tema-e2e-timing-tearing", |ctx, win| {
                map_fullscreen_dual_color(ctx, win)?;

                let ctrl_id = ctx.wl.create_tearing_control(win.surface_id)?;
                let inner_res = (|| -> anyhow::Result<TestOutcome> {
                    ctx.wl.set_tearing_hint(ctrl_id, TEARING_HINT_ASYNC)?;
                    for i in 0..TEARING_TEST_FRAMES {
                        let buf_idx = (i + 1) % 2;
                        let full = full_rect(win, buf_idx);
                        let res = ctx.wl.commit_and_wait_presented(
                            win,
                            buf_idx,
                            &[full],
                            PRESENT_TIMEOUT,
                        )?;
                        if matches!(res, crate::wayland::PresentResult::Discarded) {
                            return Ok(TestOutcome::Fail {
                                metrics: TestMetrics::default(),
                                reason: format!(
                                    "tearing frame {i} (buffer {buf_idx}) was discarded"
                                ),
                                artifacts: Vec::new(),
                            });
                        }
                    }
                    ctx.wl.roundtrip(PRESENT_TIMEOUT)?;

                    let stats = target_presentation_stats(ctx)?;
                    if info.drm_devices.iter().any(|d| d.async_flip)
                        && stats.sync_mode != SyncMode::Async
                    {
                        eprintln!(
                            "[timing] async_flip is supported on DRM device, but output `{}` reported sync_mode={:?} (fallback_reason={:?})",
                            ctx.target_output, stats.sync_mode, stats.fallback_reason
                        );
                    }
                    Ok(TestOutcome::Pass(TestMetrics::default()))
                })();

                let destroy_ctrl = ctx
                    .wl
                    .destroy_object(ctrl_id, TEARING_CONTROL_DESTROY_OPCODE);
                if let Err(err) = destroy_ctrl {
                    if inner_res.is_ok() {
                        return Err(err);
                    }
                }
                inner_res
            })
        })?;

        if !matches!(tearing_outcome, TestOutcome::Pass(_)) {
            return Ok(tearing_outcome);
        }
    }

    if summary.vrr_capable {
        let vrr_kdl = format!(
            "animations {{ global enabled=#false }}\n\
             output \"{escaped_output}\" {{ vrr \"on\" }}\n"
        );
        let vrr_outcome = with_config_override(ctx, &vrr_kdl, |ctx| {
            ctx.wl.roundtrip(PRESENT_TIMEOUT)?;
            std::thread::sleep(VRR_SETTLE);

            with_window(ctx, 400, 300, "tema-e2e-timing-vrr", |ctx, win| {
                map_fullscreen_dual_color(ctx, win)?;
                for i in 0..VRR_TEST_FRAMES {
                    let buf_idx = (i + 1) % 2;
                    let full = full_rect(win, buf_idx);
                    let res =
                        ctx.wl
                            .commit_and_wait_presented(win, buf_idx, &[full], PRESENT_TIMEOUT)?;
                    if matches!(res, crate::wayland::PresentResult::Discarded) {
                        return Ok(TestOutcome::Fail {
                            metrics: TestMetrics::default(),
                            reason: format!("VRR frame {i} (buffer {buf_idx}) was discarded"),
                            artifacts: Vec::new(),
                        });
                    }
                }

                let summary_after = target_output_summary(ctx)?;
                let stats = target_presentation_stats(ctx)?;
                if !summary_after.vrr_enabled && stats.sync_mode != SyncMode::Vrr {
                    return Ok(TestOutcome::Fail {
                        metrics: TestMetrics::default(),
                        reason: format!(
                            "expected VRR active on `{}` after enabling `vrr \"on\"`, got vrr_enabled={} and sync_mode={:?}",
                            ctx.target_output, summary_after.vrr_enabled, stats.sync_mode
                        ),
                        artifacts: Vec::new(),
                    });
                }

                Ok(TestOutcome::Pass(TestMetrics::default()))
            })
        })?;

        if !matches!(vrr_outcome, TestOutcome::Pass(_)) {
            return Ok(vrr_outcome);
        }
    }

    Ok(TestOutcome::Pass(TestMetrics::default()))
}

fn run_fifo_commit_timer_part(ctx: &mut SuiteContext<'_>) -> anyhow::Result<TestOutcome> {
    with_window(ctx, 400, 300, "tema-e2e-timing-fifo-timer", |ctx, win| {
        win.buffers[0].fill_rgba(COLOR_TOGGLE_A)?;
        win.buffers[1].fill_rgba(COLOR_TOGGLE_B)?;
        let init_full = full_rect(win, 1);
        if matches!(
            ctx.wl
                .commit_and_wait_presented(win, 1, &[init_full], PRESENT_TIMEOUT)?,
            crate::wayland::PresentResult::Discarded
        ) {
            return Ok(TestOutcome::Fail {
                metrics: TestMetrics::default(),
                reason: "initial map commit for FIFO/commit-timer test was discarded".to_string(),
                artifacts: Vec::new(),
            });
        }

        let mut timer_id: Option<u32> = None;
        let mut fifo_id: Option<u32> = None;

        let inner_res = (|| -> anyhow::Result<TestOutcome> {
            let timer = ctx.wl.create_commit_timer(win.surface_id)?;
            timer_id = Some(timer);
            let fifo = ctx.wl.create_fifo(win.surface_id)?;
            fifo_id = Some(fifo);

            let (now_sec, now_nsec) = clock_monotonic_now()?;
            let (target_sec, target_nsec) =
                add_millis_monotonic(now_sec, now_nsec, COMMIT_TIMER_DELAY_MS);
            let started = Instant::now();

            ctx.wl
                .commit_timer_set_timestamp(timer, target_sec, target_nsec)?;
            ctx.wl.fifo_set_barrier(fifo)?;

            let full = full_rect(win, 0);
            let present = ctx
                .wl
                .commit_and_wait_presented(win, 0, &[full], PRESENT_TIMEOUT)?;
            let elapsed = started.elapsed();

            if matches!(present, crate::wayland::PresentResult::Discarded) {
                return Ok(TestOutcome::Fail {
                    metrics: TestMetrics::default(),
                    reason: "timed FIFO commit on buffer 0 was discarded".to_string(),
                    artifacts: Vec::new(),
                });
            }
            if elapsed < COMMIT_TIMER_MIN_ELAPSED {
                return Ok(TestOutcome::Fail {
                    metrics: TestMetrics::default(),
                    reason: format!(
                        "wp_commit_timer_v1 commit presented too early: elapsed={elapsed:?} < {COMMIT_TIMER_MIN_ELAPSED:?}"
                    ),
                    artifacts: Vec::new(),
                });
            }

            Ok(TestOutcome::Pass(TestMetrics::default()))
        })();

        let destroy_fifo = fifo_id
            .map(|id| ctx.wl.destroy_object(id, FIFO_DESTROY_OPCODE))
            .transpose();
        let destroy_timer = timer_id
            .map(|id| ctx.wl.destroy_object(id, COMMIT_TIMER_DESTROY_OPCODE))
            .transpose();

        if let Err(err) = destroy_fifo {
            if inner_res.is_ok() {
                return Err(err);
            }
        }
        if let Err(err) = destroy_timer {
            if inner_res.is_ok() {
                return Err(err);
            }
        }

        inner_res
    })
}

fn run_explicit_sync_non_stalling_part(
    ctx: &mut SuiteContext<'_>,
    timeline: &SyncobjTimeline,
) -> anyhow::Result<TestOutcome> {
    with_window(ctx, 400, 300, "tema-e2e-timing-syncobj-blocked", |ctx, win_blocked| {
        if matches!(
            map_window_with_baseline(ctx, win_blocked)?,
            crate::wayland::PresentResult::Discarded
        ) {
            return Ok(TestOutcome::Fail {
                metrics: TestMetrics::default(),
                reason: "initial map commit on win_blocked was discarded".to_string(),
                artifacts: Vec::new(),
            });
        }

        with_window(ctx, 400, 300, "tema-e2e-timing-syncobj-free", |ctx, win_free| {
            if matches!(
                map_window_with_baseline(ctx, win_free)?,
                crate::wayland::PresentResult::Discarded
            ) {
                return Ok(TestOutcome::Fail {
                    metrics: TestMetrics::default(),
                    reason: "initial map commit on win_free was discarded".to_string(),
                    artifacts: Vec::new(),
                });
            }

            let mut sp_buf_id: Option<u32> = None;
            let mut acquire_tl_id: Option<u32> = None;
            let mut sync_surf_id: Option<u32> = None;

            let inner_res = (|| -> anyhow::Result<TestOutcome> {
                let sp_buf = ctx
                    .wl
                    .create_single_pixel_buffer(0, u32::MAX, 0, u32::MAX)?;
                sp_buf_id = Some(sp_buf);

                let tl_fd = timeline.export_fd()?;
                let acquire_tl = ctx.wl.import_syncobj_timeline(&tl_fd)?;
                acquire_tl_id = Some(acquire_tl);

                let sync_surf = ctx.wl.create_syncobj_surface(win_blocked.surface_id)?;
                sync_surf_id = Some(sync_surf);

                ctx.wl.syncobj_set_acquire_point(sync_surf, acquire_tl, 1)?;
                ctx.wl.syncobj_set_release_point(sync_surf, acquire_tl, 2)?;

                let blocked_fb = ctx.wl.commit_surface_buffer_no_wait(
                    win_blocked.surface_id,
                    sp_buf,
                    &[RectU { x: 0, y: 0, width: 1, height: 1 }],
                )?;

                for i in 0..EXPLICIT_SYNC_FREE_FRAMES {
                    let buf_idx = (i + 1) % 2;
                    let rect = toggle_rect_for_buffer(win_free, buf_idx);
                    win_free.buffers[buf_idx].fill_rect_rgba(rect, toggle_color(buf_idx))?;
                    match ctx.wl.commit_and_wait_presented(
                        win_free,
                        buf_idx,
                        &[rect],
                        PRESENT_TIMEOUT,
                    )? {
                        crate::wayland::PresentResult::Presented { .. } => {}
                        crate::wayland::PresentResult::Discarded => {
                            return Ok(TestOutcome::Fail {
                                metrics: TestMetrics::default(),
                                reason: format!(
                                    "win_free commit {i} (buffer {buf_idx}) was discarded while win_blocked waited on syncobj"
                                ),
                                artifacts: Vec::new(),
                            });
                        }
                    }

                    if let Some(early_res) = ctx.wl.poll_feedback(blocked_fb)? {
                        return Ok(TestOutcome::Fail {
                            metrics: TestMetrics::default(),
                            reason: format!(
                                "win_blocked resolved early ({early_res:?}) before syncobj acquire point 1 was signaled (during win_free frame {i})"
                            ),
                            artifacts: Vec::new(),
                        });
                    }
                }

                timeline.signal(1)?;
                match ctx.wl.wait_feedback(blocked_fb, SYNCOBJ_UNBLOCK_TIMEOUT)? {
                    crate::wayland::PresentResult::Presented { .. } => {}
                    crate::wayland::PresentResult::Discarded => {
                        return Ok(TestOutcome::Fail {
                            metrics: TestMetrics::default(),
                            reason:
                                "win_blocked was discarded after signaling syncobj acquire point 1"
                                    .to_string(),
                            artifacts: Vec::new(),
                        });
                    }
                }

                Ok(TestOutcome::Pass(TestMetrics::default()))
            })();

            let destroy_sync_surf = sync_surf_id
                .map(|id| ctx.wl.destroy_object(id, SYNCOBJ_SURFACE_DESTROY_OPCODE))
                .transpose();
            let destroy_tl = acquire_tl_id
                .map(|id| ctx.wl.destroy_object(id, SYNCOBJ_TIMELINE_DESTROY_OPCODE))
                .transpose();
            let destroy_buf = sp_buf_id.map(|id| ctx.wl.destroy_buffer(id)).transpose();

            if let Err(err) = destroy_sync_surf {
                if inner_res.is_ok() {
                    return Err(err);
                }
            }
            if let Err(err) = destroy_tl {
                if inner_res.is_ok() {
                    return Err(err);
                }
            }
            if let Err(err) = destroy_buf {
                if inner_res.is_ok() {
                    return Err(err);
                }
            }

            inner_res
        })
    })
}

fn timing_fifo_commit_timer_and_explicit_sync_non_stalling(
    ctx: &mut SuiteContext<'_>,
) -> anyhow::Result<TestOutcome> {
    if !ctx.wl.has_fifo() || !ctx.wl.has_commit_timing() {
        return Ok(TestOutcome::Skip {
            metrics: TestMetrics::default(),
            reason: "compositor lacks wp_fifo_manager_v1 or wp_commit_timing_manager_v1"
                .to_string(),
        });
    }

    let part_a = run_fifo_commit_timer_part(ctx)?;
    if !matches!(part_a, TestOutcome::Pass(_)) {
        return Ok(part_a);
    }

    let info = ctx.ipc.system_info()?;
    if ctx.wl.has_syncobj() {
        if let Some(timeline) = SyncobjTimeline::open_from_system_info(&info)? {
            let part_b = run_explicit_sync_non_stalling_part(ctx, &timeline)?;
            if !matches!(part_b, TestOutcome::Pass(_)) {
                return Ok(part_b);
            }
        }
    }

    Ok(TestOutcome::Pass(TestMetrics::default()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timing_suite_registers_four_tests() {
        let registered = tests();
        assert_eq!(registered.len(), 4);
        assert!(registered.iter().all(|t| t.suite == "timing"));
        assert_eq!(
            registered.iter().map(|t| t.name).collect::<Vec<_>>(),
            [
                "timing_steady_state_pacing_zero_missed_vblanks",
                "timing_buffer_release_within_two_refreshes",
                "timing_tearing_and_vrr_capability_gated",
                "timing_fifo_commit_timer_and_explicit_sync_non_stalling",
            ]
        );
    }

    #[test]
    fn add_millis_monotonic_carries_nsec_overflow_into_sec() {
        assert_eq!(add_millis_monotonic(10, 950_000_000, 80), (11, 30_000_000));
        assert_eq!(add_millis_monotonic(5, 200_000_000, 1_250), (6, 450_000_000));
        assert_eq!(add_millis_monotonic(0, 999_999_999, 1), (1, 999_999));
    }
}
