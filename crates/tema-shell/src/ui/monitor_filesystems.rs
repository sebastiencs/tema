use std::collections::HashMap;

use taffy::{
    prelude::TaffyZero, AlignItems, BoxSizing, Dimension, Display, FlexDirection, JustifyContent,
    LengthPercentage, LengthPercentageAuto, Size, Style,
};

use crate::{
    config::{Rgba, ThemeConfig},
    telemetry::{format_bytes_mb_gb, MonitorMountMetrics},
    ui::{
        layout::{fade_rgba, HitId, UiBackground, UiContent, UiNode},
        monitor_app::{
            alloc_hit, bounded_text_node, fixed_cell, mono_text_node, rounded_style, text_node,
            uniform_padding, zero_rgba, MonitorAppAction, COL_HEADER_HEIGHT_LOGICAL, TABLE_COL_GAP,
            TABLE_ROW_PAD_X,
        },
    },
};

const FS_ROW_HEIGHT_LOGICAL: f32 = 40.0;
const FS_BOTTOM_PAD_LOGICAL: f32 = 16.0;

const COL_DEVICE_W: f32 = 150.0;
const COL_TYPE_W: f32 = 76.0;
const COL_CAPACITY_W: f32 = 176.0;
const COL_USAGE_W: f32 = 136.0;
const COL_ACTIONS_W: f32 = 138.0;
const USAGE_BAR_W: f32 = 76.0;
const USAGE_PCT_W: f32 = 40.0;

fn fixed_columns_width(s: f32) -> f32 {
    (COL_DEVICE_W + COL_TYPE_W + COL_CAPACITY_W + COL_USAGE_W + COL_ACTIONS_W) * s
        + 5.0 * (TABLE_COL_GAP * s)
        + 2.0 * (TABLE_ROW_PAD_X * s)
}

fn usage_bar_color(pct: f32, theme: &ThemeConfig) -> Rgba {
    if pct >= 0.90 {
        theme.danger
    } else if pct >= 0.75 {
        Rgba::rgb(0xF5, 0xA6, 0x23)
    } else {
        theme.highlight
    }
}

pub(crate) fn build_filesystems_header(theme: &ThemeConfig, s: f32, border_w: f32) -> UiNode {
    let header_label =
        |label: &str, width: Dimension, flex_grow: f32, justify: JustifyContent| UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                align_items: AlignItems::CENTER,
                justify_content: justify,
                flex_grow,
                flex_basis: if flex_grow > 0.0 {
                    Dimension::length(0.0)
                } else {
                    Dimension::auto()
                },
                flex_shrink: if flex_grow > 0.0 { 1.0 } else { 0.0 },
                min_size: Size {
                    width: if flex_grow > 0.0 {
                        LengthPercentageAuto::length(100.0 * s)
                    } else {
                        LengthPercentageAuto::auto()
                    },
                    height: LengthPercentageAuto::auto(),
                },
                size: Size { width, height: Dimension::percent(1.0) },
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Container(vec![text_node(
                label,
                11.0 * s,
                true,
                theme.secondary_text,
            )]),
        };

    let cols = vec![
        header_label("Mount Point", Dimension::auto(), 1.0, JustifyContent::FLEX_START),
        header_label(
            "Device",
            Dimension::length(COL_DEVICE_W * s),
            0.0,
            JustifyContent::FLEX_START,
        ),
        header_label("Type", Dimension::length(COL_TYPE_W * s), 0.0, JustifyContent::FLEX_START),
        header_label(
            "Used / Total",
            Dimension::length(COL_CAPACITY_W * s),
            0.0,
            JustifyContent::FLEX_END,
        ),
        header_label("Usage", Dimension::length(COL_USAGE_W * s), 0.0, JustifyContent::FLEX_START),
        header_label(
            "Actions",
            Dimension::length(COL_ACTIONS_W * s),
            0.0,
            JustifyContent::FLEX_END,
        ),
    ];

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            flex_shrink: 0.0,
            box_sizing: BoxSizing::BorderBox,
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::length(COL_HEADER_HEIGHT_LOGICAL * s),
            },
            padding: taffy::Rect {
                left: LengthPercentage::length(TABLE_ROW_PAD_X * s),
                right: LengthPercentage::length(TABLE_ROW_PAD_X * s),
                top: LengthPercentage::ZERO,
                bottom: LengthPercentage::ZERO,
            },
            border: uniform_padding(border_w),
            gap: Size {
                width: LengthPercentage::length(TABLE_COL_GAP * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            theme.surface,
            6.0 * s,
            border_w,
            theme.accent,
        )),
        hit_id: None,
        content: UiContent::Container(cols),
    }
}

/// Returns `(rows_container, total_content_height_px)` for Pass 2 `compute_layout` & `max_scroll_y`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_filesystems_rows(
    mounts: &[MonitorMountMetrics],
    table_w: f32,
    hovered_action: Option<&MonitorAppAction>,
    theme: &ThemeConfig,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, MonitorAppAction>,
) -> (UiNode, f32) {
    let row_h = FS_ROW_HEIGHT_LOGICAL * s;
    let bottom_pad = FS_BOTTOM_PAD_LOGICAL * s;
    let total_content_height_px = (mounts.len().max(1) as f32) * row_h + bottom_pad;

    let row_nodes = if mounts.is_empty() {
        vec![UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                align_items: AlignItems::CENTER,
                justify_content: JustifyContent::CENTER,
                flex_shrink: 0.0,
                size: Size {
                    width: Dimension::length(table_w),
                    height: Dimension::length(row_h),
                },
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Container(vec![text_node(
                "No mounted filesystems reported",
                12.5 * s,
                false,
                theme.muted,
            )]),
        }]
    } else {
        let mount_max_w = (table_w - fixed_columns_width(s)).max(80.0 * s);
        mounts
            .iter()
            .enumerate()
            .map(|(row_idx, mount)| {
                build_filesystem_row(
                    mount,
                    row_idx,
                    row_h,
                    table_w,
                    mount_max_w,
                    hovered_action,
                    theme,
                    s,
                    border_w,
                    next_hit_id,
                    hits,
                )
            })
            .collect()
    };

    let container = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            box_sizing: BoxSizing::BorderBox,
            size: Size {
                width: Dimension::length(table_w),
                height: Dimension::length(total_content_height_px),
            },
            padding: taffy::Rect {
                left: LengthPercentage::ZERO,
                right: LengthPercentage::ZERO,
                top: LengthPercentage::ZERO,
                bottom: LengthPercentage::length(bottom_pad),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(row_nodes),
    };

    (container, total_content_height_px)
}

#[allow(clippy::too_many_arguments)]
fn build_filesystem_row(
    mount: &MonitorMountMetrics,
    row_idx: usize,
    row_h: f32,
    table_w: f32,
    mount_max_w: f32,
    hovered_action: Option<&MonitorAppAction>,
    theme: &ThemeConfig,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, MonitorAppAction>,
) -> UiNode {
    let fill = if row_idx % 2 == 1 { fade_rgba(theme.surface, 0.45) } else { zero_rgba() };

    let mount_cell = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            flex_grow: 1.0,
            flex_basis: Dimension::length(0.0),
            min_size: Size {
                width: LengthPercentageAuto::length(100.0 * s),
                height: LengthPercentageAuto::auto(),
            },
            size: Size { width: Dimension::auto(), height: Dimension::percent(1.0) },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![bounded_text_node(
            mount.mount_point.clone(),
            12.0 * s,
            true,
            theme.text,
            mount_max_w,
        )]),
    };

    let device_cell = fixed_cell(
        bounded_text_node(
            mount.device.clone(),
            11.5 * s,
            false,
            theme.secondary_text,
            (COL_DEVICE_W - 4.0) * s,
        ),
        COL_DEVICE_W * s,
        JustifyContent::FLEX_START,
    );

    let type_cell = fixed_cell(
        bounded_text_node(
            mount.fs_type.clone(),
            11.5 * s,
            false,
            theme.secondary_text,
            (COL_TYPE_W - 4.0) * s,
        ),
        COL_TYPE_W * s,
        JustifyContent::FLEX_START,
    );

    let capacity_text = format!(
        "{} / {}",
        format_bytes_mb_gb(mount.used_bytes),
        format_bytes_mb_gb(mount.total_bytes)
    );
    let capacity_cell = fixed_cell(
        mono_text_node(capacity_text, theme, 11.5 * s, false, theme.text),
        COL_CAPACITY_W * s,
        JustifyContent::FLEX_END,
    );

    let pct = if mount.total_bytes > 0 {
        (mount.used_bytes as f32 / mount.total_bytes as f32).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let bar_color = usage_bar_color(pct, theme);
    let bar_w = USAGE_BAR_W * s;
    let bar_h = 8.0 * s;
    let fill_children = if pct > 0.0 {
        vec![UiNode {
            style: Style {
                size: Size {
                    width: Dimension::length((bar_w * pct).clamp(3.0 * s, bar_w)),
                    height: Dimension::percent(1.0),
                },
                ..Default::default()
            },
            background: UiBackground::RoundedRect(rounded_style(
                bar_color,
                bar_h * 0.5,
                0.0,
                zero_rgba(),
            )),
            hit_id: None,
            content: UiContent::Container(Vec::new()),
        }]
    } else {
        Vec::new()
    };
    let usage_track = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            flex_shrink: 0.0,
            size: Size {
                width: Dimension::length(bar_w),
                height: Dimension::length(bar_h),
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            fade_rgba(theme.accent, 0.35),
            bar_h * 0.5,
            0.0,
            zero_rgba(),
        )),
        hit_id: None,
        content: UiContent::Container(fill_children),
    };
    let pct_label = fixed_cell(
        mono_text_node(
            format!("{:.0}%", pct * 100.0),
            theme,
            11.0 * s,
            pct >= 0.75,
            if pct >= 0.75 { bar_color } else { theme.secondary_text },
        ),
        USAGE_PCT_W * s,
        JustifyContent::FLEX_END,
    );
    let usage_cell = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::FLEX_START,
            flex_shrink: 0.0,
            size: Size {
                width: Dimension::length(COL_USAGE_W * s),
                height: Dimension::percent(1.0),
            },
            gap: Size {
                width: LengthPercentage::length(8.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![usage_track, pct_label]),
    };

    let mut action_buttons = vec![fs_action_button(
        "Open",
        MonitorAppAction::OpenMount(mount.mount_point.clone()),
        hovered_action,
        theme,
        s,
        border_w,
        next_hit_id,
        hits,
    )];
    if mount.mount_point != "/" {
        action_buttons.push(fs_action_button(
            "Unmount",
            MonitorAppAction::UnmountMount(mount.mount_point.clone()),
            hovered_action,
            theme,
            s,
            border_w,
            next_hit_id,
            hits,
        ));
    }
    let actions_cell = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::FLEX_END,
            flex_shrink: 0.0,
            size: Size {
                width: Dimension::length(COL_ACTIONS_W * s),
                height: Dimension::percent(1.0),
            },
            gap: Size {
                width: LengthPercentage::length(6.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(action_buttons),
    };

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            flex_shrink: 0.0,
            box_sizing: BoxSizing::BorderBox,
            size: Size {
                width: Dimension::length(table_w),
                height: Dimension::length(row_h),
            },
            padding: taffy::Rect {
                left: LengthPercentage::length(TABLE_ROW_PAD_X * s),
                right: LengthPercentage::length(TABLE_ROW_PAD_X * s),
                top: LengthPercentage::ZERO,
                bottom: LengthPercentage::ZERO,
            },
            gap: Size {
                width: LengthPercentage::length(TABLE_COL_GAP * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(fill, 5.0 * s, 0.0, zero_rgba())),
        hit_id: None,
        content: UiContent::Container(vec![
            mount_cell,
            device_cell,
            type_cell,
            capacity_cell,
            usage_cell,
            actions_cell,
        ]),
    }
}

#[allow(clippy::too_many_arguments)]
fn fs_action_button(
    label: &str,
    action: MonitorAppAction,
    hovered_action: Option<&MonitorAppAction>,
    theme: &ThemeConfig,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, MonitorAppAction>,
) -> UiNode {
    let hovered = hovered_action == Some(&action);
    let hit_id = alloc_hit(next_hit_id, hits, action);

    let (fill, border_color, fg) = if hovered {
        (fade_rgba(theme.accent, 0.5), theme.highlight, theme.text)
    } else {
        (fade_rgba(theme.surface, 0.9), theme.accent, theme.secondary_text)
    };

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::CENTER,
            flex_shrink: 0.0,
            box_sizing: BoxSizing::BorderBox,
            padding: taffy::Rect {
                left: LengthPercentage::length(8.0 * s),
                right: LengthPercentage::length(8.0 * s),
                top: LengthPercentage::length(4.0 * s),
                bottom: LengthPercentage::length(4.0 * s),
            },
            border: uniform_padding(border_w),
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(fill, 7.0 * s, border_w, border_color)),
        hit_id: Some(hit_id),
        content: UiContent::Container(vec![text_node(label, 11.0 * s, false, fg)]),
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::{
            config::ThemePreset,
            render::TextEngine,
            telemetry::MonitorSnapshot,
            ui::{
                layout::{compute_layout, DrawOp},
                monitor_app::{MonitorAppView, MonitorTab},
            },
        },
    };

    fn sample_mount(
        mount_point: &str,
        device: &str,
        used_gb: u64,
        total_gb: u64,
    ) -> MonitorMountMetrics {
        let gib = 1024 * 1024 * 1024;
        MonitorMountMetrics {
            device: device.to_string(),
            mount_point: mount_point.to_string(),
            fs_type: "ext4".to_string(),
            total_bytes: total_gb * gib,
            used_bytes: used_gb * gib,
            avail_bytes: total_gb.saturating_sub(used_gb) * gib,
        }
    }

    #[test]
    fn filesystems_rows_render_usage_bars_and_omit_unmount_for_root() {
        let theme = ThemeConfig::from_preset(ThemePreset::ClearNavy);
        let mut text = TextEngine::new();
        let mounts = vec![
            sample_mount("/", "/dev/nvme0n1p2", 50, 100), // 50% -> theme.highlight
            sample_mount("/home", "/dev/nvme0n1p3", 80, 100), // 80% -> amber
            sample_mount("/media/usb", "/dev/sda1", 95, 100), // 95% -> theme.danger
        ];

        let mut next_hit_id = 100;
        let mut hits = HashMap::new();
        let (root, content_h) = build_filesystems_rows(
            &mounts,
            900.0,
            None,
            &theme,
            1.0,
            1.0,
            &mut next_hit_id,
            &mut hits,
        );
        assert_eq!(content_h, 3.0 * FS_ROW_HEIGHT_LOGICAL + FS_BOTTOM_PAD_LOGICAL);

        let layout = compute_layout(&root, 900.0, content_h, &mut text);
        let fills: Vec<Rgba> = layout
            .draw_ops
            .iter()
            .filter_map(|op| match op {
                DrawOp::RoundedRect { style, .. } => Some(style.fill),
                _ => None,
            })
            .collect();
        assert!(fills.contains(&theme.highlight), "expected highlight bar for 50% mount");
        assert!(fills.contains(&Rgba::rgb(0xF5, 0xA6, 0x23)), "expected amber bar for 80% mount");
        assert!(fills.contains(&theme.danger), "expected danger bar for 95% mount");

        let actions: Vec<MonitorAppAction> = hits.values().cloned().collect();
        assert!(actions.contains(&MonitorAppAction::OpenMount("/".to_string())));
        assert!(
            !actions.contains(&MonitorAppAction::UnmountMount("/".to_string())),
            "root mount '/' must not expose an Unmount button"
        );
        assert!(actions.contains(&MonitorAppAction::OpenMount("/home".to_string())));
        assert!(actions.contains(&MonitorAppAction::UnmountMount("/home".to_string())));
        assert!(actions.contains(&MonitorAppAction::OpenMount("/media/usb".to_string())));
        assert!(actions.contains(&MonitorAppAction::UnmountMount("/media/usb".to_string())));

        // Verify MonitorAppView integration for FileSystems tab (layout + hit_test + scroll).
        let mut view = MonitorAppView::new();
        view.set_tab(MonitorTab::FileSystems);
        let mut snap = MonitorSnapshot::default();
        snap.mounts = (0..25)
            .map(|i| {
                if i == 0 {
                    sample_mount("/", "/dev/nvme0n1p2", 50, 100)
                } else {
                    sample_mount(&format!("/mnt/disk-{i:02}"), &format!("/dev/sd{i}"), 40, 100)
                }
            })
            .collect();
        view.layout(&mut text, &snap, &theme, 980, 680, 1.0);

        let open_root = view
            .table_hits_for_test()
            .iter()
            .find_map(|(id, act)| {
                (*act == MonitorAppAction::OpenMount("/".to_string())).then_some(*id)
            })
            .expect("Open button hit id for '/'");
        let hr = view
            .table_hit_rect_for_test(open_root)
            .expect("Open button hit rect for '/'");
        assert_eq!(
            view.hit_test(hr.x + hr.width * 0.5, hr.y + hr.height * 0.5),
            Some(MonitorAppAction::OpenMount("/".to_string()))
        );
        assert!(view.max_scroll_y_for_test() > 0.0);

        // Scroll to the bottom and verify the last row's Unmount button is reachable & clipped above table_rect.
        view.scroll_by(2000.0);
        view.layout(&mut text, &snap, &theme, 980, 680, 1.0);
        let unmount_last = view
            .table_hits_for_test()
            .iter()
            .find_map(|(id, act)| {
                (*act == MonitorAppAction::UnmountMount("/mnt/disk-24".to_string())).then_some(*id)
            })
            .expect("Unmount button hit id for '/mnt/disk-24'");
        let last_hr = view
            .table_hit_rect_for_test(unmount_last)
            .expect("Unmount button hit rect for '/mnt/disk-24'");
        assert_eq!(
            view.hit_test(last_hr.x + last_hr.width * 0.5, last_hr.y + last_hr.height * 0.5),
            Some(MonitorAppAction::UnmountMount("/mnt/disk-24".to_string()))
        );
        let table_rect = view.table_rect_for_test();
        assert!(
            view.hit_test(hr.x + hr.width * 0.5, table_rect.y - 6.0)
                .is_none()
                || !matches!(
                    view.hit_test(hr.x + hr.width * 0.5, table_rect.y - 6.0),
                    Some(MonitorAppAction::OpenMount(_)) | Some(MonitorAppAction::UnmountMount(_))
                )
        );

        // Empty mounts renders muted empty-state row with exact 1-row height + bottom pad.
        let mut empty_hits = HashMap::new();
        let mut empty_hit_id = 100;
        let (_empty_root, empty_h) = build_filesystems_rows(
            &[],
            900.0,
            None,
            &theme,
            1.0,
            1.0,
            &mut empty_hit_id,
            &mut empty_hits,
        );
        assert_eq!(empty_h, FS_ROW_HEIGHT_LOGICAL + FS_BOTTOM_PAD_LOGICAL);
        assert!(empty_hits.is_empty());
    }
}
