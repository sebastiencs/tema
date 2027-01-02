use std::time::Duration;

use anyhow::{bail, Context};

use {
    super::SuiteContext,
    crate::{
        oracle::{diff_frames, save_failure_artifacts, CapturedFrame, PixelDiff, RectU},
        runner::{TestCase, TestMetrics, TestOutcome},
        wayland::{
            pack_xrgb2101010, PresentResult, ShmPoolBuffer, TestLayerSurface, ALPHA_MODE_STRAIGHT,
            INTENT_PERCEPTUAL, LAYER_ANCHOR_LEFT, LAYER_ANCHOR_TOP, LAYER_OVERLAY, LAYER_TOP,
            PRIMARIES_BT2020, PRIMARIES_DISPLAY_P3, SHM_FORMAT_XRGB2101010, SHM_FORMAT_XRGB8888,
            TF_GAMMA22, TF_ST2084_PQ,
        },
    },
};

const PRESENT_TIMEOUT: Duration = Duration::from_secs(3);
const CAPTURE_TIMEOUT: Duration = Duration::from_secs(3);

const ODD_STRIDE_WIDTH: u32 = 643;
const ODD_STRIDE_HEIGHT: u32 = 240;
const ODD_STRIDE_BYTES: u32 = ODD_STRIDE_WIDTH * 4 + 12;
const ODD_STRIDE_SPLIT_X: u32 = 321;

pub fn tests<'a>() -> Vec<TestCase<SuiteContext<'a>>> {
    vec![
        TestCase {
            name: "color_xrgb2101010_ten_bit_gradient",
            suite: "color",
            run: color_xrgb2101010_ten_bit_gradient,
        },
        TestCase {
            name: "color_odd_shm_stride_renders_without_skew",
            suite: "color",
            run: color_odd_shm_stride_renders_without_skew,
        },
        TestCase {
            name: "color_single_pixel_buffer_fills_destination",
            suite: "color",
            run: color_single_pixel_buffer_fills_destination,
        },
        TestCase {
            name: "color_alpha_modifier_and_straight_zero_alpha_no_red_bleed",
            suite: "color",
            run: color_alpha_modifier_and_straight_zero_alpha_no_red_bleed,
        },
        TestCase {
            name: "color_management_display_p3_and_bt2020_pq_hdr",
            suite: "color",
            run: color_management_display_p3_and_bt2020_pq_hdr,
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

fn logical_to_physical(lx: u32, ly: u32, scale: f64) -> (u32, u32) {
    ((lx as f64 * scale).round() as u32, (ly as f64 * scale).round() as u32)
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

fn expect_presented(res: PresentResult) -> anyhow::Result<()> {
    match res {
        PresentResult::Presented { .. } => Ok(()),
        PresentResult::Discarded => bail!("surface commit was discarded by compositor"),
    }
}

fn capture_two_pass(
    ctx: &mut SuiteContext<'_>,
) -> anyhow::Result<(CapturedFrame, CapturedFrame, PixelDiff)> {
    let frame_a = ctx.wl.capture_output(&ctx.target_output, CAPTURE_TIMEOUT)?;
    ctx.ipc.force_full_redraw(Some(ctx.target_output.clone()))?;
    let frame_b = ctx.wl.capture_output(&ctx.target_output, CAPTURE_TIMEOUT)?;
    let diff = diff_frames(&frame_a, &frame_b, None)?;
    Ok((frame_a, frame_b, diff))
}

fn fail_with_artifacts(
    ctx: &SuiteContext<'_>,
    artifact_name: &str,
    frame_a: &CapturedFrame,
    frame_b: &CapturedFrame,
    diff: &PixelDiff,
    reason: String,
    extra: serde_json::Value,
) -> anyhow::Result<TestOutcome> {
    let metrics = TestMetrics {
        max_channel_diff: Some(diff.max_channel_diff),
        diff_pixels: Some(diff.diff_pixels),
        ..TestMetrics::default()
    };
    let metrics_json = serde_json::json!({
        "test": artifact_name,
        "output": ctx.target_output,
        "diff": diff,
        "details": extra,
    });
    let artifacts =
        save_failure_artifacts(&ctx.artifacts_dir, artifact_name, frame_a, frame_b, &metrics_json)?;
    Ok(TestOutcome::Fail { metrics, reason, artifacts })
}

fn pass_from_diff(diff: &PixelDiff) -> TestOutcome {
    TestOutcome::Pass(TestMetrics {
        max_channel_diff: Some(diff.max_channel_diff),
        diff_pixels: Some(diff.diff_pixels),
        ..TestMetrics::default()
    })
}

fn destroy_layer_and_buffer(
    ctx: &mut SuiteContext<'_>,
    layer: TestLayerSurface,
    custom_buf: Option<ShmPoolBuffer>,
    res: &anyhow::Result<TestOutcome>,
) -> anyhow::Result<()> {
    let destroy_layer = ctx.wl.destroy_layer_surface(layer);
    let destroy_buf = custom_buf.map(|buf| ctx.wl.destroy_shm_buffer(buf));
    match (destroy_layer, destroy_buf) {
        (Err(err), _) | (Ok(()), Some(Err(err))) => {
            if res.is_ok() {
                return Err(err);
            }
        }
        (Ok(()), _) => {
            let _ = ctx.wl.roundtrip(PRESENT_TIMEOUT);
        }
    }
    Ok(())
}

fn destroy_layer_with_roundtrip(
    ctx: &mut SuiteContext<'_>,
    layer: TestLayerSurface,
    res: &anyhow::Result<TestOutcome>,
) -> anyhow::Result<()> {
    destroy_layer_and_buffer(ctx, layer, None, res)
}

fn color_xrgb2101010_ten_bit_gradient(ctx: &mut SuiteContext<'_>) -> anyhow::Result<TestOutcome> {
    let scale = output_scale(ctx)?;
    let layer = ctx.wl.create_layer_surface(
        Some(&ctx.target_output),
        LAYER_OVERLAY,
        LAYER_ANCHOR_TOP | LAYER_ANCHOR_LEFT,
        256,
        128,
        (0, 0, 0, 0),
        -1,
        "tema-e2e-color-10bit",
        PRESENT_TIMEOUT,
    )?;

    let mut custom_buf = None;
    let res = (|| -> anyhow::Result<TestOutcome> {
        let mut buf = ctx
            .wl
            .alloc_shm_buffer(256, 128, 256 * 4, SHM_FORMAT_XRGB2101010)
            .context("failed to allocate XRGB2101010 SHM buffer")?;
        buf.fill_raw_bytes(|x, _y| pack_xrgb2101010(x * 1023 / 255, 0, 0));
        let buf_id = buf.buffer_id;
        custom_buf = Some(buf);

        let present = ctx.wl.commit_buffer_id_and_wait_presented(
            layer.surface_id,
            buf_id,
            &[RectU { x: 0, y: 0, width: 256, height: 128 }],
            PRESENT_TIMEOUT,
        )?;
        expect_presented(present)?;

        let (frame_a, frame_b, diff) = capture_two_pass(ctx)?;
        let (dark_x, dark_y) = logical_to_physical(10, 64, scale);
        let (bright_x, bright_y) = logical_to_physical(240, 64, scale);
        let dark_px = sample_pixel(&frame_a, dark_x, dark_y)?;
        let bright_px = sample_pixel(&frame_a, bright_x, bright_y)?;

        let mut failures = Vec::new();
        if diff.max_channel_diff > 0 {
            failures.push(format!(
                "pixel diff max_channel_diff={} (diff_pixels={}/{})",
                diff.max_channel_diff, diff.diff_pixels, diff.total_pixels
            ));
        }
        if dark_px[0] >= 40 {
            failures.push(format!(
                "dark sample at ({dark_x}, {dark_y}) expected r < 40, got {dark_px:?}"
            ));
        }
        if bright_px[0] <= 180 {
            failures.push(format!(
                "bright sample at ({bright_x}, {bright_y}) expected r > 180, got {bright_px:?}"
            ));
        }

        if !failures.is_empty() {
            return fail_with_artifacts(
                ctx,
                "color_xrgb2101010_ten_bit_gradient",
                &frame_a,
                &frame_b,
                &diff,
                failures.join("; "),
                serde_json::json!({
                    "scale": scale,
                    "dark_coord": [dark_x, dark_y],
                    "dark_rgba": dark_px,
                    "bright_coord": [bright_x, bright_y],
                    "bright_rgba": bright_px,
                }),
            );
        }

        Ok(pass_from_diff(&diff))
    })();

    destroy_layer_and_buffer(ctx, layer, custom_buf, &res)?;
    res
}

fn color_odd_shm_stride_renders_without_skew(
    ctx: &mut SuiteContext<'_>,
) -> anyhow::Result<TestOutcome> {
    let scale = output_scale(ctx)?;
    let layer = ctx.wl.create_layer_surface(
        Some(&ctx.target_output),
        LAYER_OVERLAY,
        LAYER_ANCHOR_TOP | LAYER_ANCHOR_LEFT,
        ODD_STRIDE_WIDTH,
        ODD_STRIDE_HEIGHT,
        (0, 0, 0, 0),
        -1,
        "tema-e2e-color-odd-stride",
        PRESENT_TIMEOUT,
    )?;

    let mut custom_buf = None;
    let res = (|| -> anyhow::Result<TestOutcome> {
        let mut buf = ctx
            .wl
            .alloc_shm_buffer(
                ODD_STRIDE_WIDTH,
                ODD_STRIDE_HEIGHT,
                ODD_STRIDE_BYTES,
                SHM_FORMAT_XRGB8888,
            )
            .context("failed to allocate odd-stride XRGB8888 SHM buffer")?;
        buf.fill_raw_bytes(|x, _y| {
            if x < ODD_STRIDE_SPLIT_X {
                [0, 0, 220, 255]
            } else {
                [0, 220, 0, 255]
            }
        });
        let buf_id = buf.buffer_id;
        custom_buf = Some(buf);

        let present = ctx.wl.commit_buffer_id_and_wait_presented(
            layer.surface_id,
            buf_id,
            &[RectU {
                x: 0,
                y: 0,
                width: ODD_STRIDE_WIDTH,
                height: ODD_STRIDE_HEIGHT,
            }],
            PRESENT_TIMEOUT,
        )?;
        expect_presented(present)?;

        let (frame_a, frame_b, diff) = capture_two_pass(ctx)?;
        let y1 = (20.0 * scale).round() as u32;
        let y2 = (180.0 * scale).round() as u32;
        let x_start = (10.0 * scale).round() as u32;
        let x_end = (630.0 * scale).round() as u32;

        let mut row_mismatch: Option<(u32, [u8; 4], [u8; 4])> = None;
        for x in x_start..x_end {
            let px1 = sample_pixel(&frame_a, x, y1)?;
            let px2 = sample_pixel(&frame_a, x, y2)?;
            if px1[0..3] != px2[0..3] {
                row_mismatch = Some((x, px1, px2));
                break;
            }
        }

        let (red_x, red_y) = logical_to_physical(160, 120, scale);
        let (green_x, green_y) = logical_to_physical(480, 120, scale);
        let red_px = sample_pixel(&frame_a, red_x, red_y)?;
        let green_px = sample_pixel(&frame_a, green_x, green_y)?;

        let mut failures = Vec::new();
        if diff.max_channel_diff > 0 {
            failures.push(format!(
                "pixel diff max_channel_diff={} (diff_pixels={}/{})",
                diff.max_channel_diff, diff.diff_pixels, diff.total_pixels
            ));
        }
        if let Some((x, px1, px2)) = row_mismatch {
            failures.push(format!(
                "stride skew between row y={y1} and y={y2} at x={x}: {px1:?} != {px2:?}"
            ));
        }
        if red_px[0] <= 180 || red_px[1] >= 40 {
            failures.push(format!(
                "left half sample at ({red_x}, {red_y}) expected red (r>180, g<40), got {red_px:?}"
            ));
        }
        if green_px[1] <= 180 || green_px[0] >= 40 {
            failures.push(format!(
                "right half sample at ({green_x}, {green_y}) expected green (g>180, r<40), got {green_px:?}"
            ));
        }

        if !failures.is_empty() {
            return fail_with_artifacts(
                ctx,
                "color_odd_shm_stride_renders_without_skew",
                &frame_a,
                &frame_b,
                &diff,
                failures.join("; "),
                serde_json::json!({
                    "scale": scale,
                    "stride": ODD_STRIDE_BYTES,
                    "rows": [y1, y2],
                    "x_range": [x_start, x_end],
                    "row_mismatch": row_mismatch,
                    "red_rgba": red_px,
                    "green_rgba": green_px,
                }),
            );
        }

        Ok(pass_from_diff(&diff))
    })();

    destroy_layer_and_buffer(ctx, layer, custom_buf, &res)?;
    res
}

fn color_single_pixel_buffer_fills_destination(
    ctx: &mut SuiteContext<'_>,
) -> anyhow::Result<TestOutcome> {
    let scale = output_scale(ctx)?;
    let layer = ctx.wl.create_layer_surface(
        Some(&ctx.target_output),
        LAYER_OVERLAY,
        LAYER_ANCHOR_TOP | LAYER_ANCHOR_LEFT,
        200,
        200,
        (0, 0, 0, 0),
        -1,
        "tema-e2e-color-single-pixel",
        PRESENT_TIMEOUT,
    )?;

    let mut viewport_id = None;
    let mut sp_buf_id = None;
    let res = (|| -> anyhow::Result<TestOutcome> {
        let sp_buf = ctx
            .wl
            .create_single_pixel_buffer(u32::MAX, 0, u32::MAX / 2, u32::MAX)?;
        sp_buf_id = Some(sp_buf);

        let vp = ctx.wl.create_viewport(layer.surface_id)?;
        viewport_id = Some(vp);
        ctx.wl.set_viewport_destination(vp, 200, 200)?;

        let present = ctx.wl.commit_buffer_id_and_wait_presented(
            layer.surface_id,
            sp_buf,
            &[RectU { x: 0, y: 0, width: 1, height: 1 }],
            PRESENT_TIMEOUT,
        )?;
        expect_presented(present)?;

        let (frame_a, frame_b, diff) = capture_two_pass(ctx)?;
        let (px_x, px_y) = logical_to_physical(50, 50, scale);
        let px = sample_pixel(&frame_a, px_x, px_y)?;

        let mut failures = Vec::new();
        if diff.max_channel_diff > 0 {
            failures.push(format!(
                "pixel diff max_channel_diff={} (diff_pixels={}/{})",
                diff.max_channel_diff, diff.diff_pixels, diff.total_pixels
            ));
        }
        if px[0] <= 200 || px[1] >= 30 || px[2] <= 100 {
            failures.push(format!(
                "single-pixel sample at ({px_x}, {px_y}) expected magenta (r>200, g<30, b>100), got {px:?}"
            ));
        }

        if !failures.is_empty() {
            return fail_with_artifacts(
                ctx,
                "color_single_pixel_buffer_fills_destination",
                &frame_a,
                &frame_b,
                &diff,
                failures.join("; "),
                serde_json::json!({
                    "scale": scale,
                    "sample_coord": [px_x, px_y],
                    "sample_rgba": px,
                }),
            );
        }

        Ok(pass_from_diff(&diff))
    })();

    if let Some(vp) = viewport_id {
        let _ = ctx.wl.destroy_object(vp, 0);
    }
    if let Some(buf_id) = sp_buf_id {
        let _ = ctx.wl.destroy_buffer(buf_id);
    }
    destroy_layer_with_roundtrip(ctx, layer, &res)?;

    res
}

fn color_alpha_modifier_and_straight_zero_alpha_no_red_bleed(
    ctx: &mut SuiteContext<'_>,
) -> anyhow::Result<TestOutcome> {
    let mut bg_layer = ctx.wl.create_layer_surface(
        Some(&ctx.target_output),
        LAYER_TOP,
        0,
        300,
        300,
        (0, 0, 0, 0),
        -1,
        "tema-e2e-color-alpha-bg",
        PRESENT_TIMEOUT,
    )?;

    let mut fg_layer: Option<TestLayerSurface> = None;
    let mut cr_surf_id = None;
    let mut alpha_surf_id = None;

    let res = (|| -> anyhow::Result<TestOutcome> {
        bg_layer.buffers[0].fill_rgba([20, 20, 20, 255])?;
        let bg_present = ctx.wl.commit_layer_and_wait_presented(
            &bg_layer,
            0,
            &[RectU { x: 0, y: 0, width: bg_layer.width, height: bg_layer.height }],
            PRESENT_TIMEOUT,
        )?;
        expect_presented(bg_present)?;

        fg_layer = Some(ctx.wl.create_layer_surface(
            Some(&ctx.target_output),
            LAYER_OVERLAY,
            0,
            200,
            200,
            (0, 0, 0, 0),
            -1,
            "tema-e2e-color-alpha-fg",
            PRESENT_TIMEOUT,
        )?);
        let fg = fg_layer.as_mut().unwrap();
        fg.buffers[0].fill_raw_bytes(|_, _| [0, 0, 255, 0]);

        let cr_id = ctx.wl.create_color_representation_surface(fg.surface_id)?;
        cr_surf_id = Some(cr_id);
        ctx.wl.set_alpha_mode(cr_id, ALPHA_MODE_STRAIGHT)?;

        let alpha_id = ctx.wl.create_alpha_modifier_surface(fg.surface_id)?;
        alpha_surf_id = Some(alpha_id);
        ctx.wl.set_alpha_multiplier(alpha_id, u32::MAX / 2)?;

        let fg_rect = RectU { x: 0, y: 0, width: fg.width, height: fg.height };
        let fg_present =
            ctx.wl
                .commit_layer_and_wait_presented(fg, 0, &[fg_rect], PRESENT_TIMEOUT)?;
        expect_presented(fg_present)?;

        let (frame_a, frame_b, diff) = capture_two_pass(ctx)?;
        let center_x = frame_a.width / 2;
        let center_y = frame_a.height / 2;
        let center_px = sample_pixel(&frame_a, center_x, center_y)?;

        let mut failures = Vec::new();
        if diff.max_channel_diff > 0 {
            failures.push(format!(
                "pixel diff max_channel_diff={} (diff_pixels={}/{})",
                diff.max_channel_diff, diff.diff_pixels, diff.total_pixels
            ));
        }
        if center_px[0] > 30 {
            failures.push(format!(
                "screen center ({center_x}, {center_y}) showed red bleed from alpha=0 straight pixels: expected r <= 30, got {center_px:?}"
            ));
        }

        if !failures.is_empty() {
            return fail_with_artifacts(
                ctx,
                "color_alpha_modifier_and_straight_zero_alpha_no_red_bleed",
                &frame_a,
                &frame_b,
                &diff,
                failures.join("; "),
                serde_json::json!({
                    "center_coord": [center_x, center_y],
                    "center_rgba": center_px,
                }),
            );
        }

        Ok(pass_from_diff(&diff))
    })();

    if let Some(id) = alpha_surf_id {
        let _ = ctx.wl.destroy_object(id, 0);
    }
    if let Some(id) = cr_surf_id {
        let _ = ctx.wl.destroy_object(id, 0);
    }
    if let Some(fg) = fg_layer {
        let destroy_fg = ctx.wl.destroy_layer_surface(fg);
        if let Err(err) = destroy_fg {
            if res.is_ok() {
                let _ = ctx.wl.destroy_layer_surface(bg_layer);
                return Err(err);
            }
        }
    }
    destroy_layer_with_roundtrip(ctx, bg_layer, &res)?;

    res
}

fn color_management_display_p3_and_bt2020_pq_hdr(
    ctx: &mut SuiteContext<'_>,
) -> anyhow::Result<TestOutcome> {
    if !ctx.wl.has_color_manager() {
        return Ok(TestOutcome::Skip {
            metrics: TestMetrics::default(),
            reason: "wp_color_manager_v1 not advertised".to_string(),
        });
    }

    let mut layer = ctx.wl.create_layer_surface(
        Some(&ctx.target_output),
        LAYER_OVERLAY,
        0,
        200,
        200,
        (0, 0, 0, 0),
        -1,
        "tema-e2e-color-management",
        PRESENT_TIMEOUT,
    )?;

    let mut cm_surf_id = None;
    let mut img_desc_ids = Vec::new();

    let res = (|| -> anyhow::Result<TestOutcome> {
        layer.buffers[0].fill_rgba([220, 80, 40, 255])?;
        layer.buffers[1].fill_rgba([220, 80, 40, 255])?;
        let full_rect = RectU { x: 0, y: 0, width: layer.width, height: layer.height };

        let cm_id = ctx.wl.create_color_management_surface(layer.surface_id)?;
        cm_surf_id = Some(cm_id);

        let cases = [
            ("DisplayP3", "color_management_display_p3", PRIMARIES_DISPLAY_P3, TF_GAMMA22, 0usize),
            ("BT2020_PQ", "color_management_bt2020_pq", PRIMARIES_BT2020, TF_ST2084_PQ, 1usize),
        ];

        for (label, artifact_name, primaries, tf, buf_idx) in cases {
            let desc_id =
                ctx.wl
                    .create_parametric_image_description(primaries, tf, PRESENT_TIMEOUT)?;
            img_desc_ids.push(desc_id);
            ctx.wl
                .set_surface_image_description(cm_id, desc_id, INTENT_PERCEPTUAL)?;

            let present = ctx.wl.commit_layer_and_wait_presented(
                &layer,
                buf_idx,
                &[full_rect],
                PRESENT_TIMEOUT,
            )?;
            expect_presented(present)?;

            let (frame_a, frame_b, diff) = capture_two_pass(ctx)?;
            if diff.max_channel_diff > 0 {
                return fail_with_artifacts(
                    ctx,
                    artifact_name,
                    &frame_a,
                    &frame_b,
                    &diff,
                    format!(
                        "{label}: pixel diff max_channel_diff={} (diff_pixels={}/{})",
                        diff.max_channel_diff, diff.diff_pixels, diff.total_pixels
                    ),
                    serde_json::json!({
                        "case": label,
                        "primaries": primaries,
                        "transfer_function": tf,
                    }),
                );
            }
        }

        Ok(TestOutcome::Pass(TestMetrics {
            max_channel_diff: Some(0),
            diff_pixels: Some(0),
            ..TestMetrics::default()
        }))
    })();

    for desc_id in img_desc_ids {
        let _ = ctx.wl.destroy_object(desc_id, 0);
    }
    if let Some(cm_id) = cm_surf_id {
        let _ = ctx.wl.destroy_object(cm_id, 0);
    }
    destroy_layer_with_roundtrip(ctx, layer, &res)?;

    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn color_suite_registers_expected_five_tests() {
        let registered = tests();
        let names: Vec<&str> = registered.iter().map(|t| t.name).collect();
        assert_eq!(
            names,
            vec![
                "color_xrgb2101010_ten_bit_gradient",
                "color_odd_shm_stride_renders_without_skew",
                "color_single_pixel_buffer_fills_destination",
                "color_alpha_modifier_and_straight_zero_alpha_no_red_bleed",
                "color_management_display_p3_and_bt2020_pq_hdr",
            ]
        );
        assert!(registered.iter().all(|t| t.suite == "color"));
    }

    #[test]
    fn logical_to_physical_scales_and_rounds_for_1x_1_6x_2x() {
        assert_eq!(logical_to_physical(10, 64, 1.0), (10, 64));
        assert_eq!(logical_to_physical(10, 64, 1.6), (16, 102));
        assert_eq!(logical_to_physical(240, 64, 1.6), (384, 102));
        assert_eq!(logical_to_physical(50, 50, 2.0), (100, 100));
    }

    #[test]
    fn sample_pixel_reads_rgba_and_rejects_out_of_bounds() {
        let frame = CapturedFrame {
            width: 2,
            height: 2,
            rgba: vec![
                1, 2, 3, 255, 4, 5, 6, 255, // row 0
                7, 8, 9, 255, 10, 11, 12, 255, // row 1
            ],
        };
        assert_eq!(sample_pixel(&frame, 0, 0).unwrap(), [1, 2, 3, 255]);
        assert_eq!(sample_pixel(&frame, 1, 1).unwrap(), [10, 11, 12, 255]);
        assert!(sample_pixel(&frame, 2, 0).is_err());
        assert!(sample_pixel(&frame, 0, 2).is_err());
    }
}
