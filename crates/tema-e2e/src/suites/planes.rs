use std::time::{Duration, Instant};

use {
    anyhow::{bail, Context},
    tema_ipc::{OutputPresentationStats, OutputSummary, PresentationMode, UnderlayFlipKind},
};

use {
    super::SuiteContext,
    crate::{
        ipc::{is_interrupted, ConfigOverrideSession},
        oracle::{diff_frames, save_failure_artifacts, CapturedFrame, RectU},
        runner::{TestCase, TestMetrics, TestOutcome},
        wayland::{
            DmabufWlBuffer, GbmDmabuf, GbmDmabufAllocator, PresentResult, TestLayerSurface,
            TestWindow, VirtualPointerHandle, DRM_FORMAT_ARGB8888, LAYER_ANCHOR_RIGHT,
            LAYER_ANCHOR_TOP, LAYER_OVERLAY,
        },
    },
};

const PRESENT_TIMEOUT: Duration = Duration::from_secs(3);
const CAPTURE_TIMEOUT: Duration = Duration::from_secs(3);
const DISK_RELOAD_SETTLE: Duration = Duration::from_millis(200);

const UNDERLAY_ROLLING_DURATION: Duration = Duration::from_millis(1150);
const UNDERLAY_SAMPLE_COMMITS: usize = 10;
const UNDERLAY_MIN_UL_ONLY_SAMPLES: usize = 8;
const UNDERLAY_MIN_ZERO_COPY_PCT: u8 = 90;
const UNDERLAY_MAX_DAMAGE_PCT: f32 = 0.1;

const COMPETING_ITERATIONS: usize = 20;
const COMPETING_TAIL_WINDOW: usize = 16;
const COMPETING_MAX_TRANSITIONS: usize = 4;

const CURSOR_STEP_INTERVAL: Duration = Duration::from_millis(20);
const CURSOR_SETTLE: Duration = Duration::from_millis(30);

const HOLE_PUNCH_GREEN: [u8; 4] = [0x00, 0xE0, 0x20, 0xFF];
const HOLE_PUNCH_BLUE: [u8; 4] = [0x20, 0x60, 0xE0, 0xFF];
const HOLE_PUNCH_MAX_CHANNEL_DIFF: u8 = 4;

const NO_ANIMATIONS_KDL: &str = "animations { global enabled=#false }\n";
const NO_ANIMATIONS_NO_BLUR_KDL: &str =
    "animations { global enabled=#false }\neffects { blur { enabled #false } }\n";

pub fn tests<'a>() -> Vec<TestCase<SuiteContext<'a>>> {
    vec![
        TestCase {
            name: "planes_direct_scanout_fullscreen",
            suite: "planes",
            run: planes_direct_scanout_fullscreen,
        },
        TestCase {
            name: "planes_underlay_ul_only_zero_copy",
            suite: "planes",
            run: planes_underlay_ul_only_zero_copy,
        },
        TestCase {
            name: "planes_underlay_combined_translucent_overlay",
            suite: "planes",
            run: planes_underlay_combined_translucent_overlay,
        },
        TestCase {
            name: "planes_underlay_exit_hole_punch_pixels",
            suite: "planes",
            run: planes_underlay_exit_hole_punch_pixels,
        },
        TestCase {
            name: "planes_competing_two_videos_no_flip_flop",
            suite: "planes",
            run: planes_competing_two_videos_no_flip_flop,
        },
        TestCase {
            name: "planes_hw_cursor_zero_redraw_and_edge_clipping",
            suite: "planes",
            run: planes_hw_cursor_zero_redraw_and_edge_clipping,
        },
    ]
}

struct ManagedDmabufs {
    gbm: [GbmDmabuf; 2],
    wl: [DmabufWlBuffer; 2],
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

fn with_layer_surface<F>(
    ctx: &mut SuiteContext<'_>,
    layer: u32,
    anchor: u32,
    (width, height): (u32, u32),
    exclusive_zone: i32,
    namespace: &str,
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

    let res = f(ctx, &mut ls);
    let destroy_res = ctx.wl.destroy_layer_surface(ls);
    if let Err(err) = destroy_res {
        if res.is_ok() {
            return Err(err);
        }
    } else {
        let _ = ctx.wl.roundtrip(PRESENT_TIMEOUT);
    }
    res
}

fn with_virtual_pointer<F>(
    ctx: &mut SuiteContext<'_>,
    output_name: Option<&str>,
    f: F,
) -> anyhow::Result<TestOutcome>
where
    F: FnOnce(&mut SuiteContext<'_>, &VirtualPointerHandle) -> anyhow::Result<TestOutcome>,
{
    let vp = ctx.wl.create_virtual_pointer_for_output(output_name)?;
    let res = f(ctx, &vp);
    let destroy_res = ctx.wl.destroy_virtual_pointer(vp);
    if let Err(err) = destroy_res {
        if res.is_ok() {
            return Err(err);
        }
    } else {
        let _ = ctx.wl.roundtrip(PRESENT_TIMEOUT);
    }
    res
}

fn open_allocator_or_skip(
    ctx: &mut SuiteContext<'_>,
) -> anyhow::Result<Result<GbmDmabufAllocator, TestOutcome>> {
    if !ctx.wl.has_dmabuf() {
        return Ok(Err(TestOutcome::Skip {
            metrics: TestMetrics::default(),
            reason: "compositor lacks zwp_linux_dmabuf_v1".to_string(),
        }));
    }
    let info = ctx.ipc.system_info()?;
    match GbmDmabufAllocator::open_from_system_info(&info)? {
        Some(alloc) => Ok(Ok(alloc)),
        None => Ok(Err(TestOutcome::Skip {
            metrics: TestMetrics::default(),
            reason: "no usable DRM render node for linear GBM allocation".to_string(),
        })),
    }
}

fn open_underlay_allocator_or_skip(
    ctx: &mut SuiteContext<'_>,
) -> anyhow::Result<Result<GbmDmabufAllocator, TestOutcome>> {
    let alloc = match open_allocator_or_skip(ctx)? {
        Ok(alloc) => alloc,
        Err(skip) => return Ok(Err(skip)),
    };
    let summary = target_output_summary(ctx)?;
    if !summary.has_underlay_overlay_plane {
        return Ok(Err(TestOutcome::Skip {
            metrics: TestMetrics::default(),
            reason: format!("output `{}` lacks underlay overlay plane", ctx.target_output),
        }));
    }
    Ok(Ok(alloc))
}

fn target_output_summary(ctx: &mut SuiteContext<'_>) -> anyhow::Result<OutputSummary> {
    let info = ctx.ipc.system_info()?;
    info.outputs
        .into_iter()
        .find(|o| o.name == ctx.target_output)
        .ok_or_else(|| anyhow::anyhow!("missing output summary for `{}`", ctx.target_output))
}

fn target_presentation_stats(
    ctx: &mut SuiteContext<'_>,
) -> anyhow::Result<OutputPresentationStats> {
    let stats = ctx.ipc.presentation_stats()?;
    stats
        .outputs
        .into_iter()
        .find(|o| o.output == ctx.target_output)
        .ok_or_else(|| anyhow::anyhow!("missing presentation stats for `{}`", ctx.target_output))
}

fn alloc_double_buffered_dmabufs(
    alloc: &GbmDmabufAllocator,
    wl: &mut crate::wayland::WaylandTestClient,
    width: u32,
    height: u32,
) -> anyhow::Result<ManagedDmabufs> {
    let gbm0 = alloc.allocate_linear(width, height, DRM_FORMAT_ARGB8888)?;
    let wl0 = wl.import_dmabuf(&gbm0)?;
    let gbm1 = match alloc.allocate_linear(width, height, DRM_FORMAT_ARGB8888) {
        Ok(buf) => buf,
        Err(err) => {
            let _ = wl.destroy_dmabuf_buffer(wl0);
            return Err(err);
        }
    };
    let wl1 = match wl.import_dmabuf(&gbm1) {
        Ok(buf) => buf,
        Err(err) => {
            let _ = wl.destroy_dmabuf_buffer(wl0);
            return Err(err);
        }
    };
    Ok(ManagedDmabufs { gbm: [gbm0, gbm1], wl: [wl0, wl1] })
}

fn destroy_dmabufs(ctx: &mut SuiteContext<'_>, dmabufs: ManagedDmabufs) -> anyhow::Result<()> {
    let ManagedDmabufs { gbm: _gbm, wl: [wl0, wl1] } = dmabufs;
    let r0 = ctx.wl.destroy_dmabuf_buffer(wl0);
    let r1 = ctx.wl.destroy_dmabuf_buffer(wl1);
    r0?;
    r1?;
    Ok(())
}

fn expect_presented(res: PresentResult) -> anyhow::Result<()> {
    match res {
        PresentResult::Presented { .. } => Ok(()),
        PresentResult::Discarded => bail!("surface commit was discarded by compositor"),
    }
}

fn commit_window_expect_presented(
    ctx: &mut SuiteContext<'_>,
    win: &TestWindow,
    buf_idx: usize,
    damage: &[RectU],
) -> anyhow::Result<()> {
    let res = ctx
        .wl
        .commit_and_wait_presented(win, buf_idx, damage, PRESENT_TIMEOUT)?;
    expect_presented(res)
}

fn commit_layer_expect_presented(
    ctx: &mut SuiteContext<'_>,
    layer: &TestLayerSurface,
    buf_idx: usize,
    damage: &[RectU],
) -> anyhow::Result<()> {
    let res = ctx
        .wl
        .commit_layer_and_wait_presented(layer, buf_idx, damage, PRESENT_TIMEOUT)?;
    expect_presented(res)
}

fn map_window_solid(
    ctx: &mut SuiteContext<'_>,
    win: &mut TestWindow,
    rgba: [u8; 4],
) -> anyhow::Result<()> {
    let w = win.buffers[0].width;
    let h = win.buffers[0].height;
    win.buffers[0].fill_rgba(rgba)?;
    commit_window_expect_presented(ctx, win, 0, &[RectU { x: 0, y: 0, width: w, height: h }])
}

fn sync_resize_and_commit_solid(
    ctx: &mut SuiteContext<'_>,
    win: &mut TestWindow,
    rgba: [u8; 4],
) -> anyhow::Result<(u32, u32)> {
    let (w, h) = ctx.wl.sync_window_configure(win, PRESENT_TIMEOUT)?;
    ctx.wl.resize_window_buffers(win, w, h)?;
    win.buffers[0].fill_rgba(rgba)?;
    commit_window_expect_presented(ctx, win, 0, &[RectU { x: 0, y: 0, width: w, height: h }])?;
    Ok((w, h))
}

fn prepare_tiled_video_dmabufs(
    ctx: &mut SuiteContext<'_>,
    alloc: &GbmDmabufAllocator,
    win_side: &mut TestWindow,
    win_video: &mut TestWindow,
) -> anyhow::Result<(u32, u32, ManagedDmabufs)> {
    map_window_solid(ctx, win_side, [48, 64, 96, 255])?;
    map_window_solid(ctx, win_video, [32, 32, 32, 255])?;

    let _ = sync_resize_and_commit_solid(ctx, win_side, [48, 64, 96, 255])?;
    let (vw, vh) = ctx.wl.sync_window_configure(win_video, PRESENT_TIMEOUT)?;

    let dmabufs = alloc_double_buffered_dmabufs(alloc, ctx.wl, vw, vh)?;
    if let Err(err) = ctx.wl.set_surface_opaque_region(
        win_video.surface_id,
        Some(RectU { x: 0, y: 0, width: vw, height: vh }),
    ) {
        let _ = destroy_dmabufs(ctx, dmabufs);
        return Err(err);
    }

    Ok((vw, vh, dmabufs))
}

fn sample_pixel(frame: &CapturedFrame, x: u32, y: u32) -> anyhow::Result<[u8; 4]> {
    if x >= frame.width || y >= frame.height {
        bail!(
            "sample coordinate ({x}, {y}) out of bounds for {}x{} frame",
            frame.width,
            frame.height
        );
    }
    let idx = ((y as usize) * (frame.width as usize) + (x as usize)) * 4;
    Ok([frame.rgba[idx], frame.rgba[idx + 1], frame.rgba[idx + 2], frame.rgba[idx + 3]])
}

fn planes_direct_scanout_fullscreen(ctx: &mut SuiteContext<'_>) -> anyhow::Result<TestOutcome> {
    let alloc = match open_allocator_or_skip(ctx)? {
        Ok(alloc) => alloc,
        Err(skip) => return Ok(skip),
    };

    with_config_override(ctx, NO_ANIMATIONS_KDL, |ctx| {
        let summary = target_output_summary(ctx)?;
        let phys_w = u32::try_from(summary.width).context("output width must be non-negative")?;
        let phys_h = u32::try_from(summary.height).context("output height must be non-negative")?;
        if phys_w == 0 || phys_h == 0 {
            bail!("invalid zero output physical dimensions {phys_w}x{phys_h}");
        }

        with_window(ctx, 400, 300, "tema-e2e-planes-direct", |ctx, win| {
            map_window_solid(ctx, win, [32, 96, 160, 255])?;
            let (log_w, log_h) =
                ctx.wl
                    .set_fullscreen_and_reallocate(win, true, PRESENT_TIMEOUT)?;
            let log_w_i32 = i32::try_from(log_w).context("logical width exceeds i32")?;
            let log_h_i32 = i32::try_from(log_h).context("logical height exceeds i32")?;

            let mut dmabufs = alloc_double_buffered_dmabufs(&alloc, ctx.wl, phys_w, phys_h)?;
            let mut vp_id: Option<u32> = None;

            let res = (|| -> anyhow::Result<TestOutcome> {
                dmabufs.gbm[0].fill_rgba([40, 120, 200, 255])?;
                dmabufs.gbm[1].fill_rgba([200, 80, 40, 255])?;

                let vp = ctx.wl.create_viewport(win.surface_id)?;
                vp_id = Some(vp);
                ctx.wl.set_viewport_destination(vp, log_w_i32, log_h_i32)?;
                ctx.wl.set_surface_opaque_region(
                    win.surface_id,
                    Some(RectU { x: 0, y: 0, width: log_w, height: log_h }),
                )?;

                let full_phys = RectU { x: 0, y: 0, width: phys_w, height: phys_h };
                for i in 0..5usize {
                    let present = ctx.wl.commit_surface_dmabuf(
                        win.surface_id,
                        &dmabufs.wl[i % 2],
                        &[full_phys],
                        PRESENT_TIMEOUT,
                    )?;
                    expect_presented(present)?;
                }

                let stats = target_presentation_stats(ctx)?;
                let metrics = TestMetrics {
                    fps: Some(stats.fps),
                    zero_copy_pct: Some(stats.zero_copy_pct),
                    damage_pct: Some(stats.last_damage_pct),
                    ..TestMetrics::default()
                };

                if stats.mode == PresentationMode::Direct {
                    return Ok(TestOutcome::Pass(metrics));
                }

                if matches!(stats.fallback_reason.as_deref(), Some("direct_scanout" | "backoff")) {
                    return Ok(TestOutcome::Skip {
                        metrics: TestMetrics::default(),
                        reason: format!(
                            "hardware rejected direct scanout (fallback_reason={})",
                            stats.fallback_reason.as_deref().unwrap_or("none")
                        ),
                    });
                }

                Ok(TestOutcome::Fail {
                    metrics,
                    reason: format!(
                        "expected PresentationMode::Direct, got {:?} (fallback_reason={:?})",
                        stats.mode, stats.fallback_reason
                    ),
                    artifacts: Vec::new(),
                })
            })();

            let destroy_vp = vp_id.map(|id| ctx.wl.destroy_object(id, 0));
            let destroy_bufs = destroy_dmabufs(ctx, dmabufs);
            if let Some(Err(err)) = destroy_vp {
                if res.is_ok() {
                    return Err(err);
                }
            }
            if let Err(err) = destroy_bufs {
                if res.is_ok() {
                    return Err(err);
                }
            }
            res
        })
    })
}

fn planes_underlay_ul_only_zero_copy(ctx: &mut SuiteContext<'_>) -> anyhow::Result<TestOutcome> {
    let alloc = match open_underlay_allocator_or_skip(ctx)? {
        Ok(alloc) => alloc,
        Err(skip) => return Ok(skip),
    };

    with_config_override(ctx, NO_ANIMATIONS_NO_BLUR_KDL, |ctx| {
        with_window(ctx, 400, 300, "tema-e2e-planes-ul-side", |ctx, win_side| {
            with_window(ctx, 400, 300, "tema-e2e-planes-ul-video", |ctx, win_video| {
                let (vw, vh, mut dmabufs) =
                    prepare_tiled_video_dmabufs(ctx, &alloc, win_side, win_video)?;

                let res = (|| -> anyhow::Result<TestOutcome> {
                    dmabufs.gbm[0].fill_rgba([32, 180, 220, 255])?;
                    dmabufs.gbm[1].fill_rgba([220, 120, 32, 255])?;
                    let full = RectU { x: 0, y: 0, width: vw, height: vh };

                    let start = Instant::now();
                    let mut idx = 0usize;
                    while start.elapsed() < UNDERLAY_ROLLING_DURATION && !is_interrupted() {
                        let present = ctx.wl.commit_surface_dmabuf(
                            win_video.surface_id,
                            &dmabufs.wl[idx % 2],
                            &[full],
                            PRESENT_TIMEOUT,
                        )?;
                        expect_presented(present)?;
                        idx += 1;
                    }

                    let mut samples = Vec::with_capacity(UNDERLAY_SAMPLE_COMMITS);
                    for _ in 0..UNDERLAY_SAMPLE_COMMITS {
                        if is_interrupted() {
                            bail!("interrupted while sampling underlay presentation stats");
                        }
                        let present = ctx.wl.commit_surface_dmabuf(
                            win_video.surface_id,
                            &dmabufs.wl[idx % 2],
                            &[full],
                            PRESENT_TIMEOUT,
                        )?;
                        expect_presented(present)?;
                        idx += 1;
                        samples.push(target_presentation_stats(ctx)?);
                    }

                    let ul_only_hits = samples
                        .iter()
                        .filter(|s| {
                            s.mode == PresentationMode::Underlay
                                && s.underlay_flip == Some(UnderlayFlipKind::UnderlayOnly)
                        })
                        .count();
                    let final_stats = samples
                        .last()
                        .ok_or_else(|| anyhow::anyhow!("no presentation samples collected"))?;
                    let metrics = TestMetrics {
                        fps: Some(final_stats.fps),
                        zero_copy_pct: Some(final_stats.zero_copy_pct),
                        damage_pct: Some(final_stats.last_damage_pct),
                        ..TestMetrics::default()
                    };

                    if ul_only_hits < UNDERLAY_MIN_UL_ONLY_SAMPLES
                        || final_stats.zero_copy_pct < UNDERLAY_MIN_ZERO_COPY_PCT
                        || final_stats.last_damage_pct > UNDERLAY_MAX_DAMAGE_PCT
                    {
                        return Ok(TestOutcome::Fail {
                            metrics,
                            reason: format!(
                                "underlay UL-ONLY check failed: ul_only={ul_only_hits}/{UNDERLAY_SAMPLE_COMMITS} (need >={UNDERLAY_MIN_UL_ONLY_SAMPLES}), zero_copy_pct={}% (need >={UNDERLAY_MIN_ZERO_COPY_PCT}%), last_damage_pct={:.2}% (need <={UNDERLAY_MAX_DAMAGE_PCT:.1}%), final_mode={:?}, flip={:?}, fallback={:?}",
                                final_stats.zero_copy_pct,
                                final_stats.last_damage_pct,
                                final_stats.mode,
                                final_stats.underlay_flip,
                                final_stats.fallback_reason,
                            ),
                            artifacts: Vec::new(),
                        });
                    }

                    Ok(TestOutcome::Pass(metrics))
                })();

                let destroy_bufs = destroy_dmabufs(ctx, dmabufs);
                if let Err(err) = destroy_bufs {
                    if res.is_ok() {
                        return Err(err);
                    }
                }
                res
            })
        })
    })
}

fn planes_underlay_combined_translucent_overlay(
    ctx: &mut SuiteContext<'_>,
) -> anyhow::Result<TestOutcome> {
    let alloc = match open_underlay_allocator_or_skip(ctx)? {
        Ok(alloc) => alloc,
        Err(skip) => return Ok(skip),
    };

    with_config_override(ctx, NO_ANIMATIONS_NO_BLUR_KDL, |ctx| {
        with_window(ctx, 400, 300, "tema-e2e-planes-comb-side", |ctx, win_side| {
            with_window(ctx, 400, 300, "tema-e2e-planes-comb-video", |ctx, win_video| {
                let (vw, vh, mut dmabufs) =
                    prepare_tiled_video_dmabufs(ctx, &alloc, win_side, win_video)?;

                let res = (|| -> anyhow::Result<TestOutcome> {
                    dmabufs.gbm[0].fill_rgba([32, 180, 220, 255])?;
                    dmabufs.gbm[1].fill_rgba([220, 120, 32, 255])?;
                    let full_video = RectU { x: 0, y: 0, width: vw, height: vh };

                    for i in 0..5usize {
                        let present = ctx.wl.commit_surface_dmabuf(
                            win_video.surface_id,
                            &dmabufs.wl[i % 2],
                            &[full_video],
                            PRESENT_TIMEOUT,
                        )?;
                        expect_presented(present)?;
                    }

                    with_layer_surface(
                        ctx,
                        LAYER_OVERLAY,
                        LAYER_ANCHOR_TOP | LAYER_ANCHOR_RIGHT,
                        (200, 100),
                        -1,
                        "tema-e2e-planes-combined-overlay",
                        |ctx, overlay| {
                            let full_overlay =
                                RectU { x: 0, y: 0, width: overlay.width, height: overlay.height };
                            let mut combined_hits = 0usize;
                            let mut last_stats = None;

                            for i in 0..4usize {
                                let buf_idx = i % 2;
                                let c = 40 + (i as u8) * 40;
                                dmabufs.gbm[buf_idx].fill_rgba([c, 160, 200, 255])?;
                                ctx.wl.commit_buffer_id_without_wait(
                                    win_video.surface_id,
                                    dmabufs.wl[buf_idx].buffer_id,
                                    &[full_video],
                                )?;

                                overlay.buffers[buf_idx].fill_rgba([
                                    0x40,
                                    (c / 2).min(0x80),
                                    0x64,
                                    0x80,
                                ])?;
                                commit_layer_expect_presented(
                                    ctx,
                                    overlay,
                                    buf_idx,
                                    &[full_overlay],
                                )?;

                                let stats = target_presentation_stats(ctx)?;
                                if stats.mode == PresentationMode::Underlay
                                    && stats.underlay_flip == Some(UnderlayFlipKind::Combined)
                                {
                                    combined_hits += 1;
                                }
                                last_stats = Some(stats);
                            }

                            let final_stats = last_stats
                                .ok_or_else(|| anyhow::anyhow!("missing presentation stats"))?;
                            let metrics = TestMetrics {
                                fps: Some(final_stats.fps),
                                zero_copy_pct: Some(final_stats.zero_copy_pct),
                                damage_pct: Some(final_stats.last_damage_pct),
                                ..TestMetrics::default()
                            };

                            if combined_hits == 0 {
                                return Ok(TestOutcome::Fail {
                                    metrics,
                                    reason: format!(
                                        "expected at least 1 Underlay+Combined flip across 4 simultaneous commits, observed 0 (last mode={:?}, flip={:?}, fallback={:?})",
                                        final_stats.mode,
                                        final_stats.underlay_flip,
                                        final_stats.fallback_reason,
                                    ),
                                    artifacts: Vec::new(),
                                });
                            }

                            Ok(TestOutcome::Pass(metrics))
                        },
                    )
                })();

                let destroy_bufs = destroy_dmabufs(ctx, dmabufs);
                if let Err(err) = destroy_bufs {
                    if res.is_ok() {
                        return Err(err);
                    }
                }
                res
            })
        })
    })
}

fn planes_underlay_exit_hole_punch_pixels(
    ctx: &mut SuiteContext<'_>,
) -> anyhow::Result<TestOutcome> {
    let alloc = match open_underlay_allocator_or_skip(ctx)? {
        Ok(alloc) => alloc,
        Err(skip) => return Ok(skip),
    };

    with_config_override(ctx, NO_ANIMATIONS_NO_BLUR_KDL, |ctx| {
        with_window(ctx, 400, 300, "tema-e2e-planes-exit-side", |ctx, win_side| {
            let mut win_video_opt = Some(ctx.wl.create_window(
                400,
                300,
                "tema-e2e-planes-exit-video",
            )?);
            let mut dmabufs_opt: Option<ManagedDmabufs> = None;

            let res = (|| -> anyhow::Result<TestOutcome> {
                let (vw, vh, dmabufs) = prepare_tiled_video_dmabufs(
                    ctx,
                    &alloc,
                    win_side,
                    win_video_opt
                        .as_mut()
                        .expect("win_video present during setup"),
                )?;
                dmabufs_opt = Some(dmabufs);
                {
                    let bufs = dmabufs_opt.as_mut().expect("dmabufs stored");
                    bufs.gbm[0].fill_rgba(HOLE_PUNCH_GREEN)?;
                    bufs.gbm[1].fill_rgba(HOLE_PUNCH_GREEN)?;
                }
                let full_video = RectU { x: 0, y: 0, width: vw, height: vh };
                let video_surface_id = win_video_opt.as_ref().unwrap().surface_id;

                for i in 0..5usize {
                    let present = {
                        let bufs = dmabufs_opt.as_ref().expect("dmabufs stored");
                        ctx.wl.commit_surface_dmabuf(
                            video_surface_id,
                            &bufs.wl[i % 2],
                            &[full_video],
                            PRESENT_TIMEOUT,
                        )?
                    };
                    expect_presented(present)?;
                }

                let stats = target_presentation_stats(ctx)?;
                if stats.mode != PresentationMode::Underlay {
                    return Ok(TestOutcome::Fail {
                        metrics: TestMetrics {
                            fps: Some(stats.fps),
                            zero_copy_pct: Some(stats.zero_copy_pct),
                            ..TestMetrics::default()
                        },
                        reason: format!(
                            "expected PresentationMode::Underlay before exit, got {:?} (fallback={:?})",
                            stats.mode, stats.fallback_reason
                        ),
                        artifacts: Vec::new(),
                    });
                }

                // Destroy video window + dmabufs to force underlay exit back to composited.
                if let Some(win_video) = win_video_opt.take() {
                    ctx.wl.destroy_window(win_video)?;
                }
                if let Some(bufs) = dmabufs_opt.take() {
                    destroy_dmabufs(ctx, bufs)?;
                }
                ctx.wl.roundtrip(PRESENT_TIMEOUT)?;

                let _ = sync_resize_and_commit_solid(ctx, win_side, HOLE_PUNCH_BLUE)?;

                let frame_a = ctx.wl.capture_output(&ctx.target_output, CAPTURE_TIMEOUT)?;
                ctx.ipc.force_full_redraw(Some(ctx.target_output.clone()))?;
                let frame_b = ctx.wl.capture_output(&ctx.target_output, CAPTURE_TIMEOUT)?;
                let diff = diff_frames(&frame_a, &frame_b, None)?;

                let cx = frame_a.width / 2;
                let cy = frame_a.height / 2;
                let center = sample_pixel(&frame_a, cx, cy)?;
                let center_diff = center[0]
                    .abs_diff(HOLE_PUNCH_BLUE[0])
                    .max(center[1].abs_diff(HOLE_PUNCH_BLUE[1]))
                    .max(center[2].abs_diff(HOLE_PUNCH_BLUE[2]));

                let metrics = TestMetrics {
                    max_channel_diff: Some(diff.max_channel_diff),
                    diff_pixels: Some(diff.diff_pixels),
                    ..TestMetrics::default()
                };

                if diff.max_channel_diff > 0 || center_diff > HOLE_PUNCH_MAX_CHANNEL_DIFF {
                    let artifact_name = "planes_underlay_exit_hole_punch_pixels";
                    let reason = format!(
                        "underlay exit pixel check failed: frame_diff={} center({cx},{cy})={center:?} expected={HOLE_PUNCH_BLUE:?} center_diff={center_diff}",
                        diff.max_channel_diff
                    );
                    let metrics_json = serde_json::json!({
                        "test": artifact_name,
                        "output": ctx.target_output,
                        "diff": diff,
                        "center_coord": [cx, cy],
                        "center_rgba": center,
                        "expected_rgb": [HOLE_PUNCH_BLUE[0], HOLE_PUNCH_BLUE[1], HOLE_PUNCH_BLUE[2]],
                        "center_diff": center_diff,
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
            })();

            if let Some(win_video) = win_video_opt {
                let destroy_win = ctx.wl.destroy_window(win_video);
                if let Err(err) = destroy_win {
                    if res.is_ok() {
                        if let Some(bufs) = dmabufs_opt.take() {
                            let _ = destroy_dmabufs(ctx, bufs);
                        }
                        return Err(err);
                    }
                }
            }
            if let Some(bufs) = dmabufs_opt {
                let destroy_bufs = destroy_dmabufs(ctx, bufs);
                if let Err(err) = destroy_bufs {
                    if res.is_ok() {
                        return Err(err);
                    }
                }
            }
            res
        })
    })
}

fn planes_competing_two_videos_no_flip_flop(
    ctx: &mut SuiteContext<'_>,
) -> anyhow::Result<TestOutcome> {
    let alloc = match open_underlay_allocator_or_skip(ctx)? {
        Ok(alloc) => alloc,
        Err(skip) => return Ok(skip),
    };

    with_config_override(ctx, NO_ANIMATIONS_NO_BLUR_KDL, |ctx| {
        with_window(ctx, 400, 300, "tema-e2e-planes-comp-a", |ctx, vid_a| {
            with_window(ctx, 400, 300, "tema-e2e-planes-comp-b", |ctx, vid_b| {
                map_window_solid(ctx, vid_a, [40, 80, 120, 255])?;
                map_window_solid(ctx, vid_b, [120, 80, 40, 255])?;

                let (wa, ha) = ctx.wl.sync_window_configure(vid_a, PRESENT_TIMEOUT)?;
                let (wb, hb) = ctx.wl.sync_window_configure(vid_b, PRESENT_TIMEOUT)?;

                let mut bufs_a = alloc_double_buffered_dmabufs(&alloc, ctx.wl, wa, ha)?;
                let mut bufs_b = match alloc_double_buffered_dmabufs(&alloc, ctx.wl, wb, hb) {
                    Ok(bufs) => bufs,
                    Err(err) => {
                        let _ = destroy_dmabufs(ctx, bufs_a);
                        return Err(err);
                    }
                };

                let res = (|| -> anyhow::Result<TestOutcome> {
                    ctx.wl.set_surface_opaque_region(
                        vid_a.surface_id,
                        Some(RectU { x: 0, y: 0, width: wa, height: ha }),
                    )?;
                    ctx.wl.set_surface_opaque_region(
                        vid_b.surface_id,
                        Some(RectU { x: 0, y: 0, width: wb, height: hb }),
                    )?;

                    bufs_a.gbm[0].fill_rgba([32, 160, 220, 255])?;
                    bufs_a.gbm[1].fill_rgba([48, 180, 230, 255])?;
                    bufs_b.gbm[0].fill_rgba([220, 120, 32, 255])?;
                    bufs_b.gbm[1].fill_rgba([230, 140, 48, 255])?;

                    let full_a = RectU { x: 0, y: 0, width: wa, height: ha };
                    let full_b = RectU { x: 0, y: 0, width: wb, height: hb };

                    expect_presented(ctx.wl.commit_surface_dmabuf(
                        vid_a.surface_id,
                        &bufs_a.wl[0],
                        &[full_a],
                        PRESENT_TIMEOUT,
                    )?)?;
                    expect_presented(ctx.wl.commit_surface_dmabuf(
                        vid_b.surface_id,
                        &bufs_b.wl[0],
                        &[full_b],
                        PRESENT_TIMEOUT,
                    )?)?;

                    let mut modes = Vec::with_capacity(COMPETING_ITERATIONS);
                    let mut last_stats = None;
                    for iter in 0..COMPETING_ITERATIONS {
                        if is_interrupted() {
                            bail!("interrupted during competing two-video stability test");
                        }
                        let buf_idx = (iter + 1) % 2;
                        expect_presented(ctx.wl.commit_surface_dmabuf(
                            vid_a.surface_id,
                            &bufs_a.wl[buf_idx],
                            &[full_a],
                            PRESENT_TIMEOUT,
                        )?)?;
                        expect_presented(ctx.wl.commit_surface_dmabuf(
                            vid_b.surface_id,
                            &bufs_b.wl[buf_idx],
                            &[full_b],
                            PRESENT_TIMEOUT,
                        )?)?;
                        let stats = target_presentation_stats(ctx)?;
                        modes.push(stats.mode);
                        last_stats = Some(stats);
                    }

                    let tail_start = modes.len().saturating_sub(COMPETING_TAIL_WINDOW);
                    let transitions = modes[tail_start..]
                        .windows(2)
                        .filter(|w| w[0] != w[1])
                        .count();
                    let final_stats =
                        last_stats.ok_or_else(|| anyhow::anyhow!("missing presentation stats"))?;
                    let metrics = TestMetrics {
                        fps: Some(final_stats.fps),
                        zero_copy_pct: Some(final_stats.zero_copy_pct),
                        ..TestMetrics::default()
                    };

                    if transitions > COMPETING_MAX_TRANSITIONS {
                        return Ok(TestOutcome::Fail {
                            metrics,
                            reason: format!(
                                "excessive mode flip-flopping across last {COMPETING_TAIL_WINDOW} iterations: {transitions} transitions > {COMPETING_MAX_TRANSITIONS} (modes={:?})",
                                &modes[tail_start..]
                            ),
                            artifacts: Vec::new(),
                        });
                    }

                    Ok(TestOutcome::Pass(metrics))
                })();

                let r_a = destroy_dmabufs(ctx, bufs_a);
                let r_b = destroy_dmabufs(ctx, bufs_b);
                if let Err(err) = r_a {
                    if res.is_ok() {
                        return Err(err);
                    }
                }
                if let Err(err) = r_b {
                    if res.is_ok() {
                        return Err(err);
                    }
                }
                res
            })
        })
    })
}

fn planes_hw_cursor_zero_redraw_and_edge_clipping(
    ctx: &mut SuiteContext<'_>,
) -> anyhow::Result<TestOutcome> {
    if !ctx.wl.has_virtual_pointer() {
        return Ok(TestOutcome::Skip {
            metrics: TestMetrics::default(),
            reason: "compositor lacks zwlr_virtual_pointer_manager_v1".to_string(),
        });
    }
    let summary = target_output_summary(ctx)?;
    if !summary.hw_cursor {
        let detail = summary
            .hw_cursor_disabled_reason
            .as_deref()
            .unwrap_or("unavailable");
        return Ok(TestOutcome::Skip {
            metrics: TestMetrics::default(),
            reason: format!("output `{}` hardware cursor disabled ({detail})", ctx.target_output),
        });
    }

    let w = u32::try_from(summary.width).context("output width must be non-negative")?;
    let h = u32::try_from(summary.height).context("output height must be non-negative")?;
    if w == 0 || h == 0 {
        bail!("invalid zero output dimensions {w}x{h}");
    }

    with_config_override(ctx, NO_ANIMATIONS_KDL, |ctx| {
        with_window(ctx, 400, 300, "tema-e2e-planes-cursor", |ctx, win| {
            let full = RectU {
                x: 0,
                y: 0,
                width: win.buffers[0].width,
                height: win.buffers[0].height,
            };
            win.buffers[0].fill_rgba([36, 72, 108, 255])?;
            commit_window_expect_presented(ctx, win, 0, &[full])?;
            commit_window_expect_presented(ctx, win, 0, &[full])?;

            let target_output = ctx.target_output.clone();
            with_virtual_pointer(ctx, Some(&target_output), |ctx, vp| {
                let mut t_ms = 100u32;
                for step in 0..5u32 {
                    let x = ((w / 4) + (w / 2) * step / 4).min(w - 1);
                    let y = h / 2;
                    ctx.wl
                        .virtual_pointer_motion_absolute(vp, t_ms, x, y, w, h)?;
                    t_ms += 20;
                    std::thread::sleep(CURSOR_STEP_INTERVAL);
                }
                std::thread::sleep(CURSOR_SETTLE);
                ctx.wl.roundtrip(PRESENT_TIMEOUT)?;

                let stats = target_presentation_stats(ctx)?;
                let has_cursor_plane = stats.active_planes.iter().any(|p| p.role == "cursor");
                if stats.last_damage_pct != 0.0
                    || (stats.mode != PresentationMode::CursorOnly && !has_cursor_plane)
                {
                    return Ok(TestOutcome::Fail {
                        metrics: TestMetrics {
                            damage_pct: Some(stats.last_damage_pct),
                            ..TestMetrics::default()
                        },
                        reason: format!(
                            "HW cursor center motion check failed: last_damage_pct={:.3}% mode={:?} active_planes={:?}",
                            stats.last_damage_pct, stats.mode, stats.active_planes
                        ),
                        artifacts: Vec::new(),
                    });
                }

                // 4-edge & negative clipping stress.
                let edge_moves = [
                    (0, 0, Some((-20.0, -20.0))),
                    (w - 1, 0, None),
                    (0, h - 1, None),
                    (w - 1, h - 1, Some((20.0, 20.0))),
                ];
                for (x, y, rel) in edge_moves {
                    ctx.wl
                        .virtual_pointer_motion_absolute(vp, t_ms, x, y, w, h)?;
                    t_ms += 20;
                    std::thread::sleep(CURSOR_STEP_INTERVAL);
                    if let Some((dx, dy)) = rel {
                        ctx.wl.virtual_pointer_motion(vp, t_ms, dx, dy)?;
                        t_ms += 20;
                        std::thread::sleep(CURSOR_STEP_INTERVAL);
                    }
                }
                std::thread::sleep(CURSOR_SETTLE);
                ctx.wl.roundtrip(PRESENT_TIMEOUT)?;

                let stats_edge = target_presentation_stats(ctx)?;
                if stats_edge.last_damage_pct > 0.5 {
                    return Ok(TestOutcome::Fail {
                        metrics: TestMetrics {
                            damage_pct: Some(stats_edge.last_damage_pct),
                            ..TestMetrics::default()
                        },
                        reason: format!(
                            "HW cursor edge-clipping caused excessive GPU redraw: last_damage_pct={:.3}% (mode={:?})",
                            stats_edge.last_damage_pct, stats_edge.mode
                        ),
                        artifacts: Vec::new(),
                    });
                }

                // Recover cursor back to center and verify clean return to HW cursor zero-redraw.
                for step in 0..2u32 {
                    let x = if step == 0 { (w / 2).saturating_sub(16) } else { w / 2 };
                    ctx.wl
                        .virtual_pointer_motion_absolute(vp, t_ms, x, h / 2, w, h)?;
                    t_ms += 20;
                    std::thread::sleep(CURSOR_STEP_INTERVAL);
                }
                std::thread::sleep(CURSOR_SETTLE);
                ctx.wl.roundtrip(PRESENT_TIMEOUT)?;

                let stats_recovered = target_presentation_stats(ctx)?;
                let metrics = TestMetrics {
                    damage_pct: Some(stats_recovered.last_damage_pct),
                    ..TestMetrics::default()
                };
                if stats_recovered.last_damage_pct != 0.0 {
                    return Ok(TestOutcome::Fail {
                        metrics,
                        reason: format!(
                            "HW cursor failed to recover to zero-redraw after edge-clipping: last_damage_pct={:.3}% (mode={:?})",
                            stats_recovered.last_damage_pct, stats_recovered.mode
                        ),
                        artifacts: Vec::new(),
                    });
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
    fn planes_suite_registers_six_tests() {
        let registered = tests();
        assert_eq!(registered.len(), 6);
        assert!(registered.iter().all(|t| t.suite == "planes"));
        assert_eq!(
            registered.iter().map(|t| t.name).collect::<Vec<_>>(),
            [
                "planes_direct_scanout_fullscreen",
                "planes_underlay_ul_only_zero_copy",
                "planes_underlay_combined_translucent_overlay",
                "planes_underlay_exit_hole_punch_pixels",
                "planes_competing_two_videos_no_flip_flop",
                "planes_hw_cursor_zero_redraw_and_edge_clipping",
            ]
        );
    }
}
