use std::fmt::Write as _;

use resvg::{
    tiny_skia::{Pixmap, Transform},
    usvg::{Options, Resolvers, Tree},
};

use crate::cursor::CursorImage;

pub const BUILTIN_CURSOR_THEME_NAME: &str = "tema";

const ANIMATED_FRAME_COUNT: usize = 12;
const ANIMATED_FRAME_DELAY_MSEC: u32 = 60;
const VIEWBOX_SIZE: f32 = 32.0;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub enum CursorPalette {
    #[default]
    ClearNavy,
    GraphiteIce,
    TokyoNight,
}

#[derive(Clone, Copy, Debug)]
struct PaletteColors {
    fill: &'static str,
    stroke: &'static str,
    accent: &'static str,
    danger: &'static str,
    success: &'static str,
}

impl CursorPalette {
    const fn colors(self) -> PaletteColors {
        match self {
            Self::ClearNavy => PaletteColors {
                fill: "#141923",
                stroke: "#e6edf7",
                accent: "#6ba4ff",
                danger: "#f06a6a",
                success: "#5ed3a1",
            },
            Self::GraphiteIce => PaletteColors {
                fill: "#181a1f",
                stroke: "#e8ecf2",
                accent: "#5b9bf8",
                danger: "#e06c75",
                success: "#73c991",
            },
            Self::TokyoNight => PaletteColors {
                fill: "#1a1b26",
                stroke: "#c0caf5",
                accent: "#7aa2f7",
                danger: "#f7768e",
                success: "#73daca",
            },
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum BuiltinCursorShape {
    Default,
    ContextMenu,
    Help,
    Pointer,
    Progress,
    Wait,
    Cell,
    Crosshair,
    Text,
    VerticalText,
    Alias,
    Copy,
    Move,
    NoDrop,
    NotAllowed,
    Grab,
    Grabbing,
    EResize,
    NResize,
    NeResize,
    NwResize,
    SResize,
    SeResize,
    SwResize,
    WResize,
    EwResize,
    NsResize,
    NeswResize,
    NwseResize,
    ColResize,
    RowResize,
    AllScroll,
    ZoomIn,
    ZoomOut,
    DndAsk,
    AllResize,
}

pub fn is_builtin_theme_name(name: &str) -> bool {
    name.eq_ignore_ascii_case(BUILTIN_CURSOR_THEME_NAME)
}

impl BuiltinCursorShape {
    pub fn from_icon_name(name: &str) -> Option<Self> {
        Some(match name {
            "default" | "left_ptr" => Self::Default,
            "context-menu" | "context_menu" => Self::ContextMenu,
            "help" | "question_arrow" | "left_ptr_help" => Self::Help,
            "pointer" | "hand2" | "hand1" => Self::Pointer,
            "progress" | "left_ptr_watch" => Self::Progress,
            "wait" | "watch" => Self::Wait,
            "cell" | "plus" => Self::Cell,
            "crosshair" | "cross" => Self::Crosshair,
            "text" | "xterm" => Self::Text,
            "vertical-text" => Self::VerticalText,
            "alias" | "link" | "dnd-link" => Self::Alias,
            "copy" | "dnd-copy" => Self::Copy,
            "move" | "dnd-move" => Self::Move,
            "no-drop" | "dnd-none" => Self::NoDrop,
            "not-allowed" | "forbidden" | "crossed_circle" => Self::NotAllowed,
            "grab" | "openhand" => Self::Grab,
            "grabbing" | "closedhand" => Self::Grabbing,
            "e-resize" | "right_side" => Self::EResize,
            "n-resize" | "top_side" => Self::NResize,
            "ne-resize" | "top_right_corner" => Self::NeResize,
            "nw-resize" | "top_left_corner" => Self::NwResize,
            "s-resize" | "bottom_side" => Self::SResize,
            "se-resize" | "bottom_right_corner" => Self::SeResize,
            "sw-resize" | "bottom_left_corner" => Self::SwResize,
            "w-resize" | "left_side" => Self::WResize,
            "ew-resize" | "sb_h_double_arrow" | "h_double_arrow" => Self::EwResize,
            "ns-resize" | "sb_v_double_arrow" | "v_double_arrow" => Self::NsResize,
            "nesw-resize" | "fd_double_arrow" => Self::NeswResize,
            "nwse-resize" | "bd_double_arrow" => Self::NwseResize,
            "col-resize" => Self::ColResize,
            "row-resize" => Self::RowResize,
            "all-scroll" | "fleur" | "size_all" => Self::AllScroll,
            "zoom-in" => Self::ZoomIn,
            "zoom-out" => Self::ZoomOut,
            "dnd-ask" => Self::DndAsk,
            "all-resize" => Self::AllResize,
            _ => return None,
        })
    }

    pub fn hotspot_32(self) -> (f32, f32) {
        match self {
            Self::Default
            | Self::ContextMenu
            | Self::Help
            | Self::Progress
            | Self::Alias
            | Self::Copy
            | Self::NoDrop
            | Self::DndAsk => (5.5, 3.5),
            Self::Pointer => (13.6, 4.5),
            Self::ZoomIn | Self::ZoomOut => (14.0, 14.0),
            Self::Wait
            | Self::Cell
            | Self::Crosshair
            | Self::Text
            | Self::VerticalText
            | Self::Move
            | Self::NotAllowed
            | Self::Grab
            | Self::Grabbing
            | Self::EResize
            | Self::NResize
            | Self::NeResize
            | Self::NwResize
            | Self::SResize
            | Self::SeResize
            | Self::SwResize
            | Self::WResize
            | Self::EwResize
            | Self::NsResize
            | Self::NeswResize
            | Self::NwseResize
            | Self::ColResize
            | Self::RowResize
            | Self::AllScroll
            | Self::AllResize => (16.0, 16.0),
        }
    }

    const fn frame_count(self) -> usize {
        match self {
            Self::Wait | Self::Progress => ANIMATED_FRAME_COUNT,
            _ => 1,
        }
    }

    const fn frame_delay_msec(self) -> u32 {
        match self {
            Self::Wait | Self::Progress => ANIMATED_FRAME_DELAY_MSEC,
            _ => 0,
        }
    }
}

/// Render `icon_name` as a built-in Style B SVG cursor at exact `size × size` physical pixels.
/// Returns `Some(frames)` (1 frame for static shapes, 12 frames × 60ms for `Wait` and `Progress`),
/// or `None` if `icon_name` is unrecognized.
pub fn render_builtin_cursor(
    icon_name: &str,
    size: u32,
    palette: CursorPalette,
) -> Option<Vec<CursorImage>> {
    let shape = BuiltinCursorShape::from_icon_name(icon_name)?;
    let size = size.max(1);
    let size_i32 = i32::try_from(size).ok()?;
    let (hx, hy) = shape.hotspot_32();
    let scale = size as f32 / VIEWBOX_SIZE;
    let max_hot = (size - 1) as f32;
    let hot_x = (hx * scale).round().clamp(0.0, max_hot) as i32;
    let hot_y = (hy * scale).round().clamp(0.0, max_hot) as i32;
    let colors = palette.colors();
    let frame_count = shape.frame_count();
    let delay_msec = shape.frame_delay_msec();

    let mut frames = Vec::with_capacity(frame_count);
    for frame_idx in 0..frame_count {
        let svg = build_svg(shape, colors, frame_idx);
        let pixels = rasterize_svg(&svg, size, scale)?;
        frames.push(CursorImage::new(
            icon_name.to_string(),
            size_i32,
            size_i32,
            hot_x,
            hot_y,
            delay_msec,
            pixels,
        ));
    }

    Some(frames)
}

fn rasterize_svg(svg: &str, size: u32, scale: f32) -> Option<Vec<u8>> {
    let tree = Tree::from_str(svg, &Options::default(), &Resolvers::default()).ok()?;
    let mut pixmap = Pixmap::new(size, size)?;
    let transform = Transform::from_scale(scale, scale);
    resvg::render(&tree, transform, &mut pixmap.as_mut());
    Some(pixmap.take())
}

fn build_svg(shape: BuiltinCursorShape, c: PaletteColors, frame_idx: usize) -> String {
    let mut body = String::with_capacity(768);
    let angle = frame_idx as f32 * 30.0;

    match shape {
        BuiltinCursorShape::Default => {
            let _ = write!(
                body,
                r#"<path d="M5.5 3.5 L5.5 24.5 L10.3 19.7 L13.8 27.3 L16.7 25.9 L13.2 18.4 L20.2 18.3 Z" fill="{fill}" stroke="{stroke}" stroke-width="1.8" stroke-linejoin="round"/>
                   <path d="M7.3 7.6 L7.3 19.9 L10.3 17.0" fill="none" stroke="{accent}" stroke-width="1.1" stroke-linecap="round" stroke-linejoin="round" stroke-opacity="0.75"/>"#,
                fill = c.fill,
                stroke = c.stroke,
                accent = c.accent,
            );
        }
        BuiltinCursorShape::ContextMenu => {
            push_compact_arrow(&mut body, c);
            push_badge_circle(&mut body, c, c.stroke);
            let _ = write!(
                body,
                r#"<line x1="18.8" y1="20.1" x2="26.2" y2="20.1" stroke="{accent}" stroke-width="1.6" stroke-linecap="round"/>
                   <line x1="18.8" y1="22.8" x2="26.2" y2="22.8" stroke="{stroke}" stroke-width="1.6" stroke-linecap="round"/>
                   <line x1="18.8" y1="25.5" x2="24.2" y2="25.5" stroke="{stroke}" stroke-width="1.6" stroke-linecap="round"/>"#,
                accent = c.accent,
                stroke = c.stroke,
            );
        }
        BuiltinCursorShape::Help => {
            push_compact_arrow(&mut body, c);
            push_badge_circle(&mut body, c, c.stroke);
            let _ = write!(
                body,
                r#"<path d="M20.3 20.5 C20.3 18.9 21.3 18.1 22.6 18.1 C23.9 18.1 24.8 18.9 24.8 20.1 C24.8 21.3 23.6 21.8 22.8 22.4 C22.5 22.7 22.5 23.2 22.5 23.6" fill="none" stroke="{accent}" stroke-width="1.8" stroke-linecap="round"/>
                   <circle cx="22.5" cy="25.9" r="1.05" fill="{accent}"/>"#,
                accent = c.accent,
            );
        }
        BuiltinCursorShape::DndAsk => {
            push_compact_arrow(&mut body, c);
            let _ = write!(
                body,
                r#"<rect x="16.4" y="16.4" width="12.2" height="12.2" rx="3.2" fill="{fill}" stroke="{stroke}" stroke-width="1.6"/>
                   <path d="M20.3 20.5 C20.3 18.9 21.3 18.1 22.6 18.1 C23.9 18.1 24.8 18.9 24.8 20.1 C24.8 21.3 23.6 21.8 22.8 22.4 C22.5 22.7 22.5 23.2 22.5 23.6" fill="none" stroke="{accent}" stroke-width="1.8" stroke-linecap="round"/>
                   <circle cx="22.5" cy="25.9" r="1.05" fill="{accent}"/>"#,
                fill = c.fill,
                stroke = c.stroke,
                accent = c.accent,
            );
        }
        BuiltinCursorShape::Progress => {
            push_compact_arrow(&mut body, c);
            push_badge_circle(&mut body, c, c.stroke);
            let _ = write!(
                body,
                r#"<circle cx="22.5" cy="22.5" r="3.9" fill="none" stroke="{stroke}" stroke-opacity="0.22" stroke-width="1.8"/>
                   <g transform="rotate({angle} 22.5 22.5)">
                     <path d="M22.5 18.6 A3.9 3.9 0 0 1 26.2 21.3" fill="none" stroke="{accent}" stroke-width="2.0" stroke-linecap="round"/>
                   </g>"#,
                stroke = c.stroke,
                accent = c.accent,
            );
        }
        BuiltinCursorShape::Wait => {
            let _ = write!(
                body,
                r#"<circle cx="16" cy="16" r="11.2" fill="{fill}" stroke="{stroke}" stroke-width="1.8"/>
                   <circle cx="16" cy="16" r="7.2" fill="none" stroke="{stroke}" stroke-opacity="0.22" stroke-width="2.6"/>
                   <g transform="rotate({angle} 16 16)">
                     <path d="M16 8.8 A7.2 7.2 0 0 1 22.6 18.9" fill="none" stroke="{accent}" stroke-width="2.8" stroke-linecap="round"/>
                   </g>
                   <circle cx="16" cy="16" r="1.7" fill="{accent}"/>"#,
                fill = c.fill,
                stroke = c.stroke,
                accent = c.accent,
            );
        }
        BuiltinCursorShape::Alias => {
            push_compact_arrow(&mut body, c);
            push_badge_circle(&mut body, c, c.stroke);
            let _ = write!(
                body,
                r#"<path d="M19.3 25.0 C19.3 22.3 21.0 21.1 23.6 21.1 L24.6 21.1" fill="none" stroke="{success}" stroke-width="1.8" stroke-linecap="round"/>
                   <path d="M23.1 19.2 L25.6 21.1 L23.1 23.0" fill="none" stroke="{success}" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"/>"#,
                success = c.success,
            );
        }
        BuiltinCursorShape::Copy => {
            push_compact_arrow(&mut body, c);
            push_badge_circle(&mut body, c, c.stroke);
            let _ = write!(
                body,
                r#"<line x1="19.1" y1="22.5" x2="25.9" y2="22.5" stroke="{success}" stroke-width="2.0" stroke-linecap="round"/>
                   <line x1="22.5" y1="19.1" x2="22.5" y2="25.9" stroke="{success}" stroke-width="2.0" stroke-linecap="round"/>"#,
                success = c.success,
            );
        }
        BuiltinCursorShape::NoDrop => {
            push_compact_arrow(&mut body, c);
            push_badge_circle(&mut body, c, c.stroke);
            let _ = write!(
                body,
                r#"<circle cx="22.5" cy="22.5" r="3.9" fill="none" stroke="{danger}" stroke-width="1.8"/>
                   <line x1="19.8" y1="19.8" x2="25.2" y2="25.2" stroke="{danger}" stroke-width="1.8" stroke-linecap="round"/>"#,
                danger = c.danger,
            );
        }
        BuiltinCursorShape::NotAllowed => {
            let _ = write!(
                body,
                r#"<circle cx="16" cy="16" r="10.6" fill="{fill}" stroke="{stroke}" stroke-width="1.8"/>
                   <circle cx="16" cy="16" r="8.0" fill="none" stroke="{danger}" stroke-width="2.4"/>
                   <line x1="10.4" y1="10.4" x2="21.6" y2="21.6" stroke="{danger}" stroke-width="2.4" stroke-linecap="round"/>"#,
                fill = c.fill,
                stroke = c.stroke,
                danger = c.danger,
            );
        }
        BuiltinCursorShape::Pointer => {
            let _ = write!(
                body,
                r#"<path d="M11.6 15.2 L11.6 6.5 C11.6 5.2 12.5 4.4 13.6 4.4 C14.7 4.4 15.6 5.2 15.6 6.5 L15.6 13.0 C16.3 12.4 17.5 12.4 18.2 13.2 C19.0 12.7 20.2 12.9 20.8 13.8 C21.7 13.4 22.8 14.0 22.8 15.2 L22.8 20.6 C22.8 24.4 20.2 27.2 16.5 27.2 L13.4 27.2 C11.2 27.2 9.4 25.4 8.2 22.5 L6.7 18.6 C6.3 17.5 6.9 16.4 7.9 16.1 C8.9 15.8 9.9 16.3 10.4 17.3 L11.6 19.6 Z" fill="{fill}" stroke="{stroke}" stroke-width="1.7" stroke-linejoin="round"/>
                   <circle cx="13.6" cy="6.6" r="1.0" fill="{accent}"/>"#,
                fill = c.fill,
                stroke = c.stroke,
                accent = c.accent,
            );
        }
        BuiltinCursorShape::Cell => {
            let _ = write!(
                body,
                r#"<path d="M13.2 5.5 L18.8 5.5 L18.8 13.2 L26.5 13.2 L26.5 18.8 L18.8 18.8 L18.8 26.5 L13.2 26.5 L13.2 18.8 L5.5 18.8 L5.5 13.2 L13.2 13.2 Z" fill="{fill}" stroke="{stroke}" stroke-width="1.7" stroke-linejoin="round"/>
                   <rect x="14.6" y="14.6" width="2.8" height="2.8" rx="0.6" fill="{accent}"/>"#,
                fill = c.fill,
                stroke = c.stroke,
                accent = c.accent,
            );
        }
        BuiltinCursorShape::Crosshair => {
            let _ = write!(
                body,
                r#"<g fill="{fill}" stroke="{stroke}" stroke-width="1.4" stroke-linejoin="round">
                     <rect x="14.7" y="4.5" width="2.6" height="8.5" rx="0.9"/>
                     <rect x="14.7" y="19.0" width="2.6" height="8.5" rx="0.9"/>
                     <rect x="4.5" y="14.7" width="8.5" height="2.6" rx="0.9"/>
                     <rect x="19.0" y="14.7" width="8.5" height="2.6" rx="0.9"/>
                   </g>
                   <circle cx="16" cy="16" r="1.5" fill="{accent}"/>"#,
                fill = c.fill,
                stroke = c.stroke,
                accent = c.accent,
            );
        }
        BuiltinCursorShape::Text => {
            push_ibeam(&mut body, c, 0.0);
        }
        BuiltinCursorShape::VerticalText => {
            push_ibeam(&mut body, c, 90.0);
        }
        BuiltinCursorShape::Grab => {
            let _ = write!(
                body,
                r#"<path d="M10.4 16.5 L10.4 9.5 C10.4 8.5 11.8 8.5 11.8 9.5 L11.8 14.5 L12.8 14.5 L12.8 7.5 C12.8 6.4 14.4 6.4 14.4 7.5 L14.4 14.2 L15.5 14.2 L15.5 7.0 C15.5 5.9 17.2 5.9 17.2 7.0 L17.2 14.2 L18.3 14.2 L18.3 8.8 C18.3 7.7 20.0 7.7 20.0 8.8 L20.0 16.2 L21.1 14.4 C21.7 13.4 23.1 14.0 22.8 15.2 L21.4 21.2 C20.8 23.8 18.8 25.5 16.0 25.5 L13.8 25.5 C11.4 25.5 9.6 23.8 8.8 21.2 L7.6 17.6 C7.2 16.5 8.5 15.6 9.4 16.4 Z" fill="{fill}" stroke="{stroke}" stroke-width="1.6" stroke-linejoin="round"/>
                   <line x1="12.6" y1="22.5" x2="18.2" y2="22.5" stroke="{accent}" stroke-width="1.4" stroke-linecap="round"/>"#,
                fill = c.fill,
                stroke = c.stroke,
                accent = c.accent,
            );
        }
        BuiltinCursorShape::Grabbing => {
            let _ = write!(
                body,
                r#"<path d="M9.6 15.2 C9.6 13.3 11.4 12.6 12.5 13.6 C12.8 12.1 14.8 11.9 15.5 13.2 C16.0 11.8 18.1 11.9 18.6 13.3 C19.5 12.6 21.4 13.2 21.4 15.0 L21.4 19.8 C21.4 23.0 19.1 25.2 16.0 25.2 L13.8 25.2 C11.2 25.2 9.4 23.3 9.0 20.6 L8.5 17.6 C8.3 16.4 9.0 15.4 9.6 15.2 Z" fill="{fill}" stroke="{stroke}" stroke-width="1.7" stroke-linejoin="round"/>
                   <line x1="12.5" y1="14.0" x2="12.5" y2="17.5" stroke="{accent}" stroke-width="1.3" stroke-linecap="round"/>
                   <line x1="15.5" y1="13.6" x2="15.5" y2="17.5" stroke="{accent}" stroke-width="1.3" stroke-linecap="round"/>
                   <line x1="18.6" y1="13.7" x2="18.6" y2="17.5" stroke="{accent}" stroke-width="1.3" stroke-linecap="round"/>"#,
                fill = c.fill,
                stroke = c.stroke,
                accent = c.accent,
            );
        }
        BuiltinCursorShape::EResize => push_single_resize(&mut body, c, 0.0),
        BuiltinCursorShape::SeResize => push_single_resize(&mut body, c, 45.0),
        BuiltinCursorShape::SResize => push_single_resize(&mut body, c, 90.0),
        BuiltinCursorShape::SwResize => push_single_resize(&mut body, c, 135.0),
        BuiltinCursorShape::WResize => push_single_resize(&mut body, c, 180.0),
        BuiltinCursorShape::NwResize => push_single_resize(&mut body, c, 225.0),
        BuiltinCursorShape::NResize => push_single_resize(&mut body, c, 270.0),
        BuiltinCursorShape::NeResize => push_single_resize(&mut body, c, 315.0),
        BuiltinCursorShape::EwResize => push_double_resize(&mut body, c, 0.0),
        BuiltinCursorShape::NsResize => push_double_resize(&mut body, c, 90.0),
        BuiltinCursorShape::NeswResize => push_double_resize(&mut body, c, 315.0),
        BuiltinCursorShape::NwseResize => push_double_resize(&mut body, c, 45.0),
        BuiltinCursorShape::ColResize => push_split_resize(&mut body, c, 0.0),
        BuiltinCursorShape::RowResize => push_split_resize(&mut body, c, 90.0),
        BuiltinCursorShape::Move
        | BuiltinCursorShape::AllScroll
        | BuiltinCursorShape::AllResize => {
            let _ = write!(
                body,
                r#"<path d="M16 4.2 L20.2 8.8 L17.6 8.8 L17.6 14.4 L23.2 14.4 L23.2 11.8 L27.8 16 L23.2 20.2 L23.2 17.6 L17.6 17.6 L17.6 23.2 L20.2 23.2 L16 27.8 L11.8 23.2 L14.4 23.2 L14.4 17.6 L8.8 17.6 L8.8 20.2 L4.2 16 L8.8 11.8 L8.8 14.4 L14.4 14.4 L14.4 8.8 L11.8 8.8 Z" fill="{fill}" stroke="{stroke}" stroke-width="1.6" stroke-linejoin="round"/>"#,
                fill = c.fill,
                stroke = c.stroke,
            );
            match shape {
                BuiltinCursorShape::AllResize => {
                    let _ = write!(
                        body,
                        r#"<rect x="14.3" y="14.3" width="3.4" height="3.4" rx="0.6" fill="{accent}"/>"#,
                        accent = c.accent,
                    );
                }
                _ => {
                    let _ = write!(
                        body,
                        r#"<circle cx="16" cy="16" r="1.9" fill="{accent}"/>"#,
                        accent = c.accent,
                    );
                }
            }
        }
        BuiltinCursorShape::ZoomIn | BuiltinCursorShape::ZoomOut => {
            let _ = write!(
                body,
                r#"<line x1="19.6" y1="19.6" x2="26.5" y2="26.5" stroke="{stroke}" stroke-width="4.4" stroke-linecap="round"/>
                   <line x1="20.1" y1="20.1" x2="26.2" y2="26.2" stroke="{fill}" stroke-width="2.0" stroke-linecap="round"/>
                   <circle cx="14" cy="14" r="8.2" fill="{fill}" stroke="{stroke}" stroke-width="1.8"/>
                   <line x1="10.4" y1="14" x2="17.6" y2="14" stroke="{accent}" stroke-width="2.0" stroke-linecap="round"/>"#,
                fill = c.fill,
                stroke = c.stroke,
                accent = c.accent,
            );
            if shape == BuiltinCursorShape::ZoomIn {
                let _ = write!(
                    body,
                    r#"<line x1="14" y1="10.4" x2="14" y2="17.6" stroke="{accent}" stroke-width="2.0" stroke-linecap="round"/>"#,
                    accent = c.accent,
                );
            }
        }
    }

    format!(r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 32 32">{body}</svg>"#)
}

fn push_compact_arrow(body: &mut String, c: PaletteColors) {
    let _ = write!(
        body,
        r#"<path d="M5.5 3.5 L5.5 20.5 L9.5 16.7 L12.4 22.8 L14.8 21.7 L11.9 15.6 L17.5 15.5 Z" fill="{fill}" stroke="{stroke}" stroke-width="1.7" stroke-linejoin="round"/>"#,
        fill = c.fill,
        stroke = c.stroke,
    );
}

fn push_badge_circle(body: &mut String, c: PaletteColors, border: &str) {
    let _ = write!(
        body,
        r#"<circle cx="22.5" cy="22.5" r="6.3" fill="{fill}" stroke="{border}" stroke-width="1.6"/>"#,
        fill = c.fill,
        border = border,
    );
}

fn push_ibeam(body: &mut String, c: PaletteColors, angle_deg: f32) {
    let _ = write!(
        body,
        r#"<g transform="rotate({angle_deg} 16 16)">
             <path d="M10.5 5.5 L21.5 5.5 L21.5 8.2 L17.5 8.2 L17.5 23.8 L21.5 23.8 L21.5 26.5 L10.5 26.5 L10.5 23.8 L14.5 23.8 L14.5 8.2 L10.5 8.2 Z" fill="{fill}" stroke="{stroke}" stroke-width="1.5" stroke-linejoin="round"/>
             <line x1="13.2" y1="16" x2="18.8" y2="16" stroke="{accent}" stroke-width="1.5" stroke-linecap="round"/>
           </g>"#,
        fill = c.fill,
        stroke = c.stroke,
        accent = c.accent,
    );
}

fn push_single_resize(body: &mut String, c: PaletteColors, angle_deg: f32) {
    let _ = write!(
        body,
        r#"<g transform="rotate({angle_deg} 16 16)">
             <rect x="23.6" y="7.5" width="2.8" height="17.0" rx="1.1" fill="{fill}" stroke="{stroke}" stroke-width="1.5"/>
             <path d="M7.5 14.3 L15.8 14.3 L15.8 11.1 L22.2 16 L15.8 20.9 L15.8 17.7 L7.5 17.7 Z" fill="{fill}" stroke="{stroke}" stroke-width="1.6" stroke-linejoin="round"/>
             <line x1="9.6" y1="16" x2="16.0" y2="16" stroke="{accent}" stroke-width="1.4" stroke-linecap="round"/>
           </g>"#,
        fill = c.fill,
        stroke = c.stroke,
        accent = c.accent,
    );
}

fn push_double_resize(body: &mut String, c: PaletteColors, angle_deg: f32) {
    let _ = write!(
        body,
        r#"<g transform="rotate({angle_deg} 16 16)">
             <path d="M4.5 16 L10.2 11.1 L10.2 14.2 L21.8 14.2 L21.8 11.1 L27.5 16 L21.8 20.9 L21.8 17.8 L10.2 17.8 L10.2 20.9 Z" fill="{fill}" stroke="{stroke}" stroke-width="1.6" stroke-linejoin="round"/>
             <circle cx="16" cy="16" r="1.6" fill="{accent}"/>
           </g>"#,
        fill = c.fill,
        stroke = c.stroke,
        accent = c.accent,
    );
}

fn push_split_resize(body: &mut String, c: PaletteColors, angle_deg: f32) {
    let _ = write!(
        body,
        r#"<g transform="rotate({angle_deg} 16 16)">
             <path d="M4.0 16 L9.8 11.3 L9.8 14.4 L13.4 14.4 L13.4 17.6 L9.8 17.6 L9.8 20.7 Z" fill="{fill}" stroke="{stroke}" stroke-width="1.5" stroke-linejoin="round"/>
             <path d="M28.0 16 L22.2 11.3 L22.2 14.4 L18.6 14.4 L18.6 17.6 L22.2 17.6 L22.2 20.7 Z" fill="{fill}" stroke="{stroke}" stroke-width="1.5" stroke-linejoin="round"/>
             <rect x="14.6" y="6.2" width="2.8" height="19.6" rx="1.1" fill="{accent}" stroke="{stroke}" stroke-width="1.3"/>
           </g>"#,
        fill = c.fill,
        stroke = c.stroke,
        accent = c.accent,
    );
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::{is_builtin_theme_name, render_builtin_cursor, BuiltinCursorShape, CursorPalette};

    const ALL_SHAPE_NAMES_AND_ALIASES: &[&str] = &[
        // 36 primary wp_cursor_shape_v1 names
        "default",
        "context-menu",
        "help",
        "pointer",
        "progress",
        "wait",
        "cell",
        "crosshair",
        "text",
        "vertical-text",
        "alias",
        "copy",
        "move",
        "no-drop",
        "not-allowed",
        "grab",
        "grabbing",
        "e-resize",
        "n-resize",
        "ne-resize",
        "nw-resize",
        "s-resize",
        "se-resize",
        "sw-resize",
        "w-resize",
        "ew-resize",
        "ns-resize",
        "nesw-resize",
        "nwse-resize",
        "col-resize",
        "row-resize",
        "all-scroll",
        "zoom-in",
        "zoom-out",
        "dnd-ask",
        "all-resize",
        // Legacy XCursor aliases from wp_cursor_shape_device_v1.rs:116-173
        "left_ptr",
        "context_menu",
        "question_arrow",
        "left_ptr_help",
        "hand2",
        "hand1",
        "left_ptr_watch",
        "watch",
        "plus",
        "cross",
        "xterm",
        "link",
        "dnd-link",
        "dnd-copy",
        "dnd-move",
        "fleur",
        "dnd-none",
        "crossed_circle",
        "forbidden",
        "openhand",
        "closedhand",
        "right_side",
        "top_side",
        "top_right_corner",
        "top_left_corner",
        "bottom_side",
        "bottom_right_corner",
        "bottom_left_corner",
        "left_side",
        "sb_h_double_arrow",
        "h_double_arrow",
        "sb_v_double_arrow",
        "v_double_arrow",
        "fd_double_arrow",
        "bd_double_arrow",
        "size_all",
    ];

    #[test]
    fn all_36_cursor_shape_names_render_at_integer_and_fractional_sizes() {
        assert!(is_builtin_theme_name("tema"));
        assert!(is_builtin_theme_name("TEMA"));
        assert!(!is_builtin_theme_name("Adwaita"));

        let mut distinct_shapes = BTreeSet::new();
        for name in ALL_SHAPE_NAMES_AND_ALIASES {
            let shape = BuiltinCursorShape::from_icon_name(name)
                .unwrap_or_else(|| panic!("unrecognized shape name: {name}"));
            distinct_shapes.insert(shape as u8);

            for size in [16u32, 24, 36] {
                let frames = render_builtin_cursor(name, size, CursorPalette::ClearNavy)
                    .unwrap_or_else(|| panic!("failed to render {name} at {size}"));
                assert!(!frames.is_empty(), "{name} produced no frames");
                for frame in frames {
                    assert_eq!(frame.width, size as i32);
                    assert_eq!(frame.height, size as i32);
                    assert!((0..size as i32).contains(&frame.hotspot_x));
                    assert!((0..size as i32).contains(&frame.hotspot_y));
                    assert_eq!(frame.pixels_rgba.len(), (size * size * 4) as usize);
                    assert!(
                        frame.pixels_rgba.chunks_exact(4).any(|px| px[3] > 0),
                        "{name} at {size} rendered empty transparent buffer"
                    );
                }
            }
        }
        assert_eq!(distinct_shapes.len(), 36);

        // Size 0 is clamped to 1x1 cleanly without panicking, and unknown names return None.
        let clamped = render_builtin_cursor("default", 0, CursorPalette::ClearNavy).unwrap();
        assert_eq!(clamped.len(), 1);
        assert_eq!((clamped[0].width, clamped[0].height), (1, 1));
        assert_eq!((clamped[0].hotspot_x, clamped[0].hotspot_y), (0, 0));
        assert!(
            render_builtin_cursor("unknown-cursor-shape", 24, CursorPalette::ClearNavy).is_none()
        );
    }

    #[test]
    fn wait_and_progress_produce_12_distinct_animated_frames() {
        for name in ["wait", "progress"] {
            let frames = render_builtin_cursor(name, 24, CursorPalette::ClearNavy)
                .unwrap_or_else(|| panic!("missing animated cursor {name}"));
            assert_eq!(frames.len(), 12, "{name} should have 12 frames");

            let mut fingerprints = BTreeSet::new();
            for frame in &frames {
                assert_eq!(frame.delay_msec, 60);
                fingerprints.insert(frame.content_key().fingerprint);
            }
            assert_eq!(
                fingerprints.len(),
                12,
                "{name} frames should all have distinct pixel content"
            );
        }
    }

    #[test]
    fn palettes_produce_distinct_pixels() {
        let palettes =
            [CursorPalette::ClearNavy, CursorPalette::GraphiteIce, CursorPalette::TokyoNight];
        for name in ["pointer", "wait"] {
            let mut fingerprints = BTreeSet::new();
            for palette in palettes {
                let frames = render_builtin_cursor(name, 24, palette).unwrap();
                fingerprints.insert(frames[0].content_key().fingerprint);
            }
            assert_eq!(
                fingerprints.len(),
                3,
                "expected 3 distinct palette fingerprints for {name}"
            );
        }
    }
}
