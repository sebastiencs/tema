use std::{collections::HashMap, ffi::CStr, rc::Rc};

use khronos_types::{egl, gl};

use {
    super::{
        egl::{EglContext, EglContextHandle, EglError, EglRenderTarget},
        gbm::GbmBo,
        text::{foreground_srgb_luma, AtlasDirtyRect, ShapedText, TextEngine},
    },
    crate::config::{Rgba, TextRenderingMode},
};

const QUAD_ATTR_POS: gl::GLuint = 0;
const UNIT_QUAD_VERTICES: [f32; 8] = [0.0, 0.0, 1.0, 0.0, 0.0, 1.0, 1.0, 1.0];
const MAX_SVG_ICON_CACHE_ENTRIES: usize = 128;

const QUAD_VERT_SHADER: &str = r#"#version 300 es
layout(location = 0) in vec2 a_pos;
uniform vec2 u_viewport;
uniform vec4 u_quad_rect;
out vec2 v_pixel_pos;
void main() {
    vec2 pixel_pos = u_quad_rect.xy + a_pos * u_quad_rect.zw;
    vec2 ndc = (pixel_pos / u_viewport) * 2.0 - 1.0;
    gl_Position = vec4(ndc, 0.0, 1.0);
    v_pixel_pos = pixel_pos;
}
"#;

const ROUNDED_RECT_FRAG_SHADER: &str = r#"#version 300 es
precision highp float;
in vec2 v_pixel_pos;
uniform vec4 u_rect;
uniform float u_radius;
uniform vec4 u_fill_color;
uniform float u_border_width;
uniform vec4 u_border_color;
uniform float u_shadow_radius;
uniform float u_shadow_offset_y;
uniform vec4 u_shadow_color;
out vec4 frag_color;

float sdRoundedBox(vec2 p, vec2 half_size, float radius) {
    vec2 q = abs(p) - half_size + radius;
    return length(max(q, 0.0)) + min(max(q.x, q.y), 0.0) - radius;
}

void main() {
    vec2 half_size = u_rect.zw * 0.5;
    vec2 center = u_rect.xy + half_size;
    float r = clamp(u_radius, 0.0, min(half_size.x, half_size.y));

    float d = sdRoundedBox(v_pixel_pos - center, half_size, r);
    float outer_cov = smoothstep(0.5, -0.5, d);

    vec4 fill_layer = u_fill_color * outer_cov;
    vec4 rect_color = fill_layer;

    if (u_border_width > 0.0 && u_border_color.a > 0.0) {
        float inner_cov = smoothstep(0.5, -0.5, d + u_border_width);
        float border_cov = clamp(outer_cov - inner_cov, 0.0, 1.0);
        vec4 border_layer = u_border_color * border_cov;
        rect_color = border_layer + fill_layer * (1.0 - border_layer.a);
    }

    vec4 shadow_layer = vec4(0.0);
    if (u_shadow_radius > 0.0 && u_shadow_color.a > 0.0) {
        float d_shadow = sdRoundedBox(
            v_pixel_pos - (center + vec2(0.0, u_shadow_offset_y)),
            half_size,
            r
        );
        float t = clamp(1.0 - max(d_shadow, 0.0) / u_shadow_radius, 0.0, 1.0);
        float shadow_cov = t * t * (3.0 - 2.0 * t);
        shadow_layer = u_shadow_color * shadow_cov;
    }

    frag_color = rect_color + shadow_layer * (1.0 - rect_color.a);
    if (frag_color.a <= 0.0) {
        discard;
    }
}
"#;

const GRADIENT_FRAG_SHADER: &str = r#"#version 300 es
precision highp float;
in vec2 v_pixel_pos;
uniform vec4 u_rect;
uniform float u_radius;
uniform int u_kind;
uniform vec4 u_color0;
uniform vec4 u_color1;
uniform vec4 u_params;
out vec4 frag_color;

float sdRoundedBox(vec2 p, vec2 half_size, float radius) {
    vec2 q = abs(p) - half_size + radius;
    return length(max(q, 0.0)) + min(max(q.x, q.y), 0.0) - radius;
}

void main() {
    vec2 size = max(u_rect.zw, vec2(1.0));
    vec2 half_size = u_rect.zw * 0.5;
    vec2 center = u_rect.xy + half_size;
    float r = clamp(u_radius, 0.0, min(half_size.x, half_size.y));

    float d = sdRoundedBox(v_pixel_pos - center, half_size, r);
    float cov = smoothstep(0.5, -0.5, d);
    if (cov <= 0.0) {
        discard;
    }

    vec2 uv = clamp((v_pixel_pos - u_rect.xy) / size, 0.0, 1.0);
    float t;
    if (u_kind == 0) {
        t = clamp(dot(uv - vec2(0.5), u_params.xy) + 0.5, 0.0, 1.0);
    } else {
        t = clamp(length((uv - u_params.xy) * 2.0), 0.0, 1.0);
    }

    frag_color = mix(u_color0, u_color1, t) * cov;
}
"#;

const TEXTURED_VERT_SHADER: &str = r#"#version 300 es
layout(location = 0) in vec2 a_pos;
uniform vec2 u_viewport;
uniform vec4 u_quad_rect;
uniform vec4 u_uv_rect;
out vec2 v_pixel_pos;
out vec2 v_uv;
void main() {
    vec2 pixel_pos = u_quad_rect.xy + a_pos * u_quad_rect.zw;
    vec2 ndc = (pixel_pos / u_viewport) * 2.0 - 1.0;
    gl_Position = vec4(ndc, 0.0, 1.0);
    v_pixel_pos = pixel_pos;
    v_uv = u_uv_rect.xy + a_pos * u_uv_rect.zw;
}
"#;

const TEXTURED_FRAG_SHADER: &str = r#"#version 300 es
precision highp float;
in vec2 v_pixel_pos;
in vec2 v_uv;
uniform sampler2D u_tex;
uniform vec4 u_color;
uniform vec4 u_clip_rect;
uniform float u_clip_radius;
out vec4 frag_color;

float sdRoundedBox(vec2 p, vec2 half_size, float radius) {
    vec2 q = abs(p) - half_size + radius;
    return length(max(q, 0.0)) + min(max(q.x, q.y), 0.0) - radius;
}

vec4 srgb_premul_to_linear(vec4 c) {
    if (c.a <= 0.001) {
        return vec4(0.0);
    }
    vec3 rgb = max(c.rgb / c.a, vec3(0.0));
    return vec4(pow(rgb, vec3(2.2)) * c.a, c.a);
}

vec4 linear_premul_to_srgb(vec4 c) {
    float a = clamp(c.a, 0.0, 1.0);
    if (a <= 0.001) {
        return vec4(0.0);
    }
    vec3 rgb = clamp(c.rgb / a, vec3(0.0), vec3(1.0));
    return vec4(pow(rgb, vec3(1.0 / 2.2)) * a, a);
}

vec4 sample_filtered(sampler2D tex, vec2 uv) {
    vec2 dx = dFdx(uv);
    vec2 dy = dFdy(uv);
    vec2 tex_size = vec2(textureSize(tex, 0));
    vec2 footprint = (abs(dx) + abs(dy)) * tex_size;
    float max_scale = max(footprint.x, footprint.y);
    if (max_scale <= 1.5) {
        return texture(tex, uv);
    }
    // 4x4 stratified bilinear taps in linear light with zero-extra-tap
    // inner-vs-outer unsharp contrast boost for crisp light-on-dark text.
    const float offsets[4] = float[4](-0.375, -0.125, 0.125, 0.375);
    const float weights[4] = float[4](0.15, 0.35, 0.35, 0.15);
    vec4 full_acc = vec4(0.0);
    vec4 inner_acc = vec4(0.0);
    vec4 outer_acc = vec4(0.0);
    for (int y = 0; y < 4; y++) {
        float wy = weights[y];
        vec2 oy = dy * offsets[y];
        bool iy = (y == 1 || y == 2);
        for (int x = 0; x < 4; x++) {
            float w = wy * weights[x];
            vec4 lin = srgb_premul_to_linear(texture(tex, uv + dx * offsets[x] + oy));
            full_acc += lin * w;
            if (iy && (x == 1 || x == 2)) {
                inner_acc += lin;
            } else {
                outer_acc += lin;
            }
        }
    }
    vec4 inner_avg = inner_acc * 0.25;
    vec4 outer_avg = outer_acc * (1.0 / 12.0);
    vec4 sharpened = vec4(
        max(full_acc.rgb + 0.35 * (inner_avg.rgb - outer_avg.rgb), vec3(0.0)),
        full_acc.a
    );
    return linear_premul_to_srgb(sharpened);
}

void main() {
    vec4 color = sample_filtered(u_tex, v_uv) * u_color;
    if (u_clip_radius > 0.0) {
        vec2 half_size = u_clip_rect.zw * 0.5;
        vec2 center = u_clip_rect.xy + half_size;
        float r = clamp(u_clip_radius, 0.0, min(half_size.x, half_size.y));
        float d = sdRoundedBox(v_pixel_pos - center, half_size, r);
        color *= smoothstep(0.5, -0.5, d);
    }
    if (color.a <= 0.0) {
        discard;
    }
    frag_color = color;
}
"#;

const TEXT_FRAG_SHADER: &str = r#"#version 300 es
precision highp float;

in vec2 v_uv;

uniform sampler2D u_tex;
uniform vec4 u_color;
uniform int u_text_mode;
uniform float u_fg_luma;

out vec4 frag_color;

float srgb_to_lin(float c) {
    float x = clamp(c, 0.0, 1.0);
    return (x <= 0.04045) ? (x / 12.92) : pow((x + 0.055) / 1.055, 2.4);
}

float lin_to_srgb(float y) {
    float x = clamp(y, 0.0, 1.0);
    return (x <= 0.0031308) ? (x * 12.92) : (1.055 * pow(x, 1.0 / 2.4) - 0.055);
}

float shape_coverage(float alpha, float luma, int mode) {
    if (alpha <= 0.0) return 0.0;
    if (alpha >= 1.0) return 1.0;
    float src = clamp(luma, 0.0, 1.0);
    if (mode == 0) {
        return alpha;
    }
    if (mode == 2) {
        float gamma = 1.45 * (1.0 - src) + 0.90 * src;
        return clamp(pow(alpha, 1.0 / gamma), 0.0, 1.0);
    }
    float dst = 1.0 - src;
    if (mode == 1) {
        float lin_src = pow(max(src, 0.0), 1.8);
        float lin_dst = pow(max(dst, 0.0), 1.8);
        float srca = alpha + (1.0 - alpha) * (0.25 * lin_dst) * alpha;
        if (abs(src - dst) < (1.0 / 256.0)) {
            return clamp(srca, 0.0, 1.0);
        }
        float lin_out = lin_src * srca + (1.0 - srca) * lin_dst;
        float out_v = pow(max(lin_out, 0.0), 1.0 / 1.8);
        return clamp((out_v - dst) / (src - dst), 0.0, 1.0);
    }
    // mode == 3 (accurate): IEC 61966-2-1 sRGB linear-light
    float lin_src = srgb_to_lin(src);
    float lin_dst = srgb_to_lin(dst);
    if (abs(src - dst) < (1.0 / 256.0)) {
        return alpha;
    }
    float lin_out = lin_src * alpha + (1.0 - alpha) * lin_dst;
    float out_v = lin_to_srgb(lin_out);
    return clamp((out_v - dst) / (src - dst), 0.0, 1.0);
}

void main() {
    float cov = clamp(texture(u_tex, v_uv).a, 0.0, 1.0);
    if (cov <= 0.0) {
        frag_color = vec4(0.0);
        return;
    }
    float shaped = shape_coverage(cov, u_fg_luma, u_text_mode);
    frag_color = u_color * shaped;
}
"#;

const SPARKLINE_VERT_SHADER: &str = r#"#version 300 es
layout(location = 0) in vec2 a_pos;
layout(location = 1) in vec4 a_color;
uniform vec2 u_viewport;
out vec4 v_color;
void main() {
    vec2 ndc = (a_pos / u_viewport) * 2.0 - 1.0;
    gl_Position = vec4(ndc, 0.0, 1.0);
    v_color = a_color;
}
"#;

const SPARKLINE_FRAG_SHADER: &str = r#"#version 300 es
precision highp float;
in vec4 v_color;
out vec4 frag_color;
void main() {
    frag_color = v_color;
}
"#;

const REDACT_FRAG_SHADER: &str = r#"#version 300 es
precision highp float;
in vec2 v_uv;
uniform sampler2D u_tex;
uniform int u_mode;
uniform float u_strength;
out vec4 frag_color;

void main() {
    vec2 tex_size = max(vec2(textureSize(u_tex, 0)), vec2(1.0));
    float strength = max(u_strength, 1.0);
    if (u_mode == 1) {
        vec2 texel = v_uv * tex_size;
        vec2 quantized = (floor(texel / strength) + 0.5) * strength;
        vec2 q_uv = clamp(quantized / tex_size, vec2(0.0), vec2(1.0));
        frag_color = texture(u_tex, q_uv);
        return;
    }

    const float weights[5] = float[5](0.0625, 0.25, 0.375, 0.25, 0.0625);
    vec2 step_uv = vec2(strength) / tex_size;
    vec4 acc = vec4(0.0);
    for (int y = -2; y <= 2; y++) {
        float wy = weights[y + 2];
        for (int x = -2; x <= 2; x++) {
            float wx = weights[x + 2];
            vec2 sample_uv = clamp(
                v_uv + vec2(float(x), float(y)) * step_uv,
                vec2(0.0),
                vec2(1.0)
            );
            acc += texture(u_tex, sample_uv) * (wx * wy);
        }
    }
    frag_color = acc;
}
"#;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RedactMode {
    Blur,
    Pixelate,
}

#[derive(Debug, thiserror::Error)]
pub enum RenderError {
    #[error("EGL error: {0}")]
    Egl(#[from] EglError),
    #[error("failed to compile {name} shader: {log}")]
    ShaderCompile { name: &'static str, log: String },
    #[error("failed to link {name} program: {log}")]
    ProgramLink { name: &'static str, log: String },
    #[error("invalid RGBA texture {width}x{height}: expected {expected} bytes, got {actual}")]
    InvalidTexture { width: u32, height: u32, expected: usize, actual: usize },
}

#[derive(Clone, Copy, Debug)]
pub struct RectF {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

#[derive(Clone, Copy, Debug)]
pub struct RoundedRectStyle {
    pub fill: Rgba,
    pub radius: f32,
    pub border_width: f32,
    pub border_color: Rgba,
    pub shadow_radius: f32,
    pub shadow_offset_y: f32,
    pub shadow_color: Rgba,
}

#[derive(Clone, Copy, Debug)]
pub enum GradientKind {
    Linear {
        angle_deg: f32,
        start: Rgba,
        end: Rgba,
    },
    /// Radial gradient centered at normalized `[0.0, 1.0]` coordinates `(center_x, center_y)`.
    Radial {
        center_x: f32,
        center_y: f32,
        inner: Rgba,
        outer: Rgba,
    },
}

/// Texture-backed offscreen FBO for single-pass GPU export readback (`gl::ReadPixels`).
#[derive(Debug)]
pub struct GlesOffscreenTarget {
    context: Rc<EglContextHandle>,
    fbo: gl::GLuint,
    texture: gl::GLuint,
    width: u32,
    height: u32,
}

impl GlesOffscreenTarget {
    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }
}

impl Drop for GlesOffscreenTarget {
    fn drop(&mut self) {
        if self.fbo != 0 || self.texture != 0 {
            let fbo = self.fbo;
            let texture = self.texture;
            self.context.with_current(|| unsafe {
                if fbo != 0 {
                    gl::DeleteFramebuffers(1, &fbo);
                }
                if texture != 0 {
                    gl::DeleteTextures(1, &texture);
                }
            });
            self.fbo = 0;
            self.texture = 0;
        }
    }
}

/// GPU-resident premultiplied RGBA8 texture tied to the lifetime of its `EglContextHandle`.
#[derive(Debug)]
pub struct GlesTexture {
    context: Rc<EglContextHandle>,
    texture: gl::GLuint,
    image: Option<egl::EGLImageKHR>,
    width: u32,
    height: u32,
}

impl GlesTexture {
    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }
}

impl Drop for GlesTexture {
    fn drop(&mut self) {
        let texture = self.texture;
        if texture != 0 {
            self.context.with_current(|| unsafe {
                gl::DeleteTextures(1, &texture);
            });
            self.texture = 0;
        }
        if let Some(image) = self.image.take() {
            self.context.destroy_image(image);
        }
    }
}

#[derive(Debug)]
struct RoundedRectProgram {
    program: gl::GLuint,
    u_viewport: gl::GLint,
    u_quad_rect: gl::GLint,
    u_rect: gl::GLint,
    u_radius: gl::GLint,
    u_fill_color: gl::GLint,
    u_border_width: gl::GLint,
    u_border_color: gl::GLint,
    u_shadow_radius: gl::GLint,
    u_shadow_offset_y: gl::GLint,
    u_shadow_color: gl::GLint,
}

#[derive(Debug)]
struct GradientProgram {
    program: gl::GLuint,
    u_viewport: gl::GLint,
    u_quad_rect: gl::GLint,
    u_rect: gl::GLint,
    u_radius: gl::GLint,
    u_kind: gl::GLint,
    u_color0: gl::GLint,
    u_color1: gl::GLint,
    u_params: gl::GLint,
}

#[derive(Debug)]
struct TexturedProgram {
    program: gl::GLuint,
    u_viewport: gl::GLint,
    u_quad_rect: gl::GLint,
    u_uv_rect: gl::GLint,
    u_tex: gl::GLint,
    u_color: gl::GLint,
    u_clip_rect: gl::GLint,
    u_clip_radius: gl::GLint,
}

#[derive(Debug)]
struct TextProgram {
    program: gl::GLuint,
    u_viewport: gl::GLint,
    u_quad_rect: gl::GLint,
    u_uv_rect: gl::GLint,
    u_tex: gl::GLint,
    u_color: gl::GLint,
    u_text_mode: gl::GLint,
    u_fg_luma: gl::GLint,
}

#[derive(Debug)]
struct RedactProgram {
    program: gl::GLuint,
    u_viewport: gl::GLint,
    u_quad_rect: gl::GLint,
    u_uv_rect: gl::GLint,
    u_tex: gl::GLint,
    u_mode: gl::GLint,
    u_strength: gl::GLint,
}

/// Compute `[u0, v0, uw, vh]` (origin + extent, matching `TEXTURED_VERT_SHADER`'s
/// `v_uv = u_uv_rect.xy + a_pos * u_uv_rect.zw`) UV coordinates to cover-fill `target`
/// with a `tex_w × tex_h` texture without distortion or letterboxing.
///
/// - When the texture is taller than `target` (vertical crop), anchors to the top (`v0 = 0.0`)
///   so window headers and terminal prompts stay visible.
/// - When the texture is wider than `target` (horizontal crop), centers horizontally.
/// - Returns `[0.0, 0.0, 1.0, 1.0]` when dimensions are invalid or aspect ratios match.
pub fn cover_uv_rect(target: RectF, tex_w: u32, tex_h: u32) -> [f32; 4] {
    if target.width <= 0.0 || target.height <= 0.0 || tex_w == 0 || tex_h == 0 {
        return [0.0, 0.0, 1.0, 1.0];
    }
    let target_ar = target.width / target.height;
    let tex_ar = tex_w as f32 / tex_h as f32;
    if !target_ar.is_finite() || !tex_ar.is_finite() || (target_ar - tex_ar).abs() < 1e-3 {
        return [0.0, 0.0, 1.0, 1.0];
    }
    if tex_ar > target_ar {
        // Texture is wider than target: crop left & right symmetrically.
        let vis_u = (target_ar / tex_ar).clamp(0.0, 1.0);
        let u0 = (1.0 - vis_u) * 0.5;
        [u0, 0.0, vis_u, 1.0]
    } else {
        // Texture is taller than target: anchor top so titlebar/prompt stays visible.
        let vis_v = (tex_ar / target_ar).clamp(0.0, 1.0);
        [0.0, 0.0, 1.0, vis_v]
    }
}

/// Convert an `Rgba` color to premultiplied `[f32; 4]` in `[0.0, 1.0]`.
pub fn rgba_to_premul_f32(color: Rgba) -> [f32; 4] {
    let a = f32::from(color.a) / 255.0;
    [
        (f32::from(color.r) / 255.0) * a,
        (f32::from(color.g) / 255.0) * a,
        (f32::from(color.b) / 255.0) * a,
        a,
    ]
}

fn premultiply_rgba_bytes(rgba: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(rgba.len());
    for px in rgba.chunks_exact(4) {
        let a = u16::from(px[3]);
        out.push(((u16::from(px[0]) * a + 127) / 255) as u8);
        out.push(((u16::from(px[1]) * a + 127) / 255) as u8);
        out.push(((u16::from(px[2]) * a + 127) / 255) as u8);
        out.push(px[3]);
    }
    out
}

/// Convert premultiplied RGBA8 bytes back to straight-alpha RGBA8 in place for PNG export.
pub fn unpremultiply_rgba_bytes(premul: &mut [u8]) {
    for px in premul.chunks_exact_mut(4) {
        let a = px[3];
        if a == 0 {
            px[0] = 0;
            px[1] = 0;
            px[2] = 0;
        } else if a != 255 {
            let a16 = u16::from(a);
            let half = a16 / 2;
            px[0] = ((u16::from(px[0]) * 255 + half) / a16).min(255) as u8;
            px[1] = ((u16::from(px[1]) * 255 + half) / a16).min(255) as u8;
            px[2] = ((u16::from(px[2]) * 255 + half) / a16).min(255) as u8;
        }
    }
}

/// Pack a dirty sub-rectangle from a row-major RGBA8 atlas into a tight contiguous scratch buffer.
pub fn pack_rgba_subrect(
    pixels: &[u8],
    atlas_width: u32,
    dirty: AtlasDirtyRect,
    scratch: &mut Vec<u8>,
) {
    scratch.clear();
    if dirty.width == 0 || dirty.height == 0 || atlas_width == 0 {
        return;
    }

    let atlas_w = atlas_width as usize;
    let row_bytes = (dirty.width as usize).saturating_mul(4);
    let total_bytes = row_bytes.saturating_mul(dirty.height as usize);
    scratch.reserve(total_bytes);

    for row in 0..dirty.height as usize {
        let src_y = (dirty.y as usize).saturating_add(row);
        let src_start = src_y
            .saturating_mul(atlas_w)
            .saturating_add(dirty.x as usize)
            .saturating_mul(4);
        let Some(slice) = pixels.get(src_start..src_start + row_bytes) else {
            scratch.clear();
            return;
        };
        scratch.extend_from_slice(slice);
    }
}

/// Returns `true` when `a` and `b` have non-empty area intersection.
pub(crate) fn rect_intersects(a: RectF, b: RectF) -> bool {
    a.width > 0.0
        && a.height > 0.0
        && b.width > 0.0
        && b.height > 0.0
        && a.x < b.x + b.width
        && a.x + a.width > b.x
        && a.y < b.y + b.height
        && a.y + a.height > b.y
}

/// Packs sparkline area-fill triangle-strip vertices (optional) and line-strip
/// vertices into `scratch` without reallocating after warmup.
/// Returns `(fill_vertex_count, line_vertex_start, line_vertex_count)`.
pub(crate) fn pack_sparkline_vertices(
    scratch: &mut Vec<f32>,
    rect: RectF,
    samples: &[f32],
    max_value: f32,
    line_color: Rgba,
    fill_top: Option<Rgba>,
    fill_bottom: Option<Rgba>,
) -> (i32, i32, i32) {
    scratch.clear();
    if samples.len() < 2
        || rect.width <= 0.0
        || rect.height <= 0.0
        || !max_value.is_finite()
        || max_value <= 0.0
    {
        return (0, 0, 0);
    }

    let n = samples.len();
    let step_x = rect.width / (n - 1) as f32;
    let bottom = rect.y + rect.height;
    let line_c = rgba_to_premul_f32(line_color);
    let has_fill = fill_top.is_some() || fill_bottom.is_some();
    let needed_verts = if has_fill { n * 3 } else { n };
    scratch.reserve(needed_verts * 6);

    if has_fill {
        let top_c = rgba_to_premul_f32(fill_top.unwrap_or(Rgba::new(0, 0, 0, 0)));
        let bot_c = rgba_to_premul_f32(fill_bottom.unwrap_or(Rgba::new(0, 0, 0, 0)));
        for (i, &s) in samples.iter().enumerate() {
            let norm = if s.is_finite() { (s / max_value).clamp(0.0, 1.0) } else { 0.0 };
            let x_i = rect.x + step_x * i as f32;
            let y_i = rect.y + rect.height * (1.0 - norm);
            scratch.extend_from_slice(&[x_i, y_i, top_c[0], top_c[1], top_c[2], top_c[3]]);
            scratch.extend_from_slice(&[x_i, bottom, bot_c[0], bot_c[1], bot_c[2], bot_c[3]]);
        }
    }

    for (i, &s) in samples.iter().enumerate() {
        let norm = if s.is_finite() { (s / max_value).clamp(0.0, 1.0) } else { 0.0 };
        let x_i = rect.x + step_x * i as f32;
        let y_i = rect.y + rect.height * (1.0 - norm);
        scratch.extend_from_slice(&[x_i, y_i, line_c[0], line_c[1], line_c[2], line_c[3]]);
    }

    let fill_count = if has_fill { (n * 2) as i32 } else { 0 };
    let line_start = fill_count;
    let line_count = n as i32;
    (fill_count, line_start, line_count)
}

fn shader_info_log(object: gl::GLuint, is_shader: bool) -> String {
    let mut length: gl::GLint = 0;
    unsafe {
        if is_shader {
            gl::GetShaderiv(object, gl::INFO_LOG_LENGTH as _, &mut length);
        } else {
            gl::GetProgramiv(object, gl::INFO_LOG_LENGTH as _, &mut length);
        }
    }
    if length <= 1 {
        return String::new();
    }
    let mut bytes = vec![0_u8; length as usize];
    unsafe {
        if is_shader {
            gl::GetShaderInfoLog(object, length, std::ptr::null_mut(), bytes.as_mut_ptr().cast());
        } else {
            gl::GetProgramInfoLog(object, length, std::ptr::null_mut(), bytes.as_mut_ptr().cast());
        }
    }
    String::from_utf8_lossy(&bytes)
        .trim_end_matches('\0')
        .trim()
        .to_string()
}

fn compile_shader(
    name: &'static str,
    kind: gl::GLenum,
    source: &str,
) -> Result<gl::GLuint, RenderError> {
    let shader = unsafe { gl::CreateShader(kind) };
    let strings: [*const gl::GLchar; 1] = [source.as_ptr().cast::<gl::GLchar>()];
    let lengths: [gl::GLint; 1] = [source.len() as gl::GLint];
    unsafe {
        gl::ShaderSource(shader, 1, strings.as_ptr(), lengths.as_ptr());
        gl::CompileShader(shader);
    }
    let mut status: gl::GLint = 0;
    unsafe { gl::GetShaderiv(shader, gl::COMPILE_STATUS as _, &mut status) };
    if status == 0 {
        let log = shader_info_log(shader, true);
        unsafe { gl::DeleteShader(shader) };
        return Err(RenderError::ShaderCompile { name, log });
    }
    Ok(shader)
}

fn link_program(
    name: &'static str,
    vert_src: &str,
    frag_src: &str,
) -> Result<gl::GLuint, RenderError> {
    let vert = compile_shader(name, gl::VERTEX_SHADER as _, vert_src)?;
    let frag = match compile_shader(name, gl::FRAGMENT_SHADER as _, frag_src) {
        Ok(shader) => shader,
        Err(err) => {
            unsafe { gl::DeleteShader(vert) };
            return Err(err);
        }
    };

    let program = unsafe { gl::CreateProgram() };
    unsafe {
        gl::AttachShader(program, vert);
        gl::AttachShader(program, frag);
        gl::BindAttribLocation(program, QUAD_ATTR_POS, c"a_pos".as_ptr());
        gl::LinkProgram(program);
        gl::DeleteShader(vert);
        gl::DeleteShader(frag);
    }

    let mut status: gl::GLint = 0;
    unsafe { gl::GetProgramiv(program, gl::LINK_STATUS as _, &mut status) };
    if status == 0 {
        let log = shader_info_log(program, false);
        unsafe { gl::DeleteProgram(program) };
        return Err(RenderError::ProgramLink { name, log });
    }
    Ok(program)
}

fn uniform_loc(program: gl::GLuint, name: &CStr) -> gl::GLint {
    unsafe { gl::GetUniformLocation(program, name.as_ptr()) }
}

fn build_rounded_rect_program() -> Result<RoundedRectProgram, RenderError> {
    let program = link_program("rounded_rect", QUAD_VERT_SHADER, ROUNDED_RECT_FRAG_SHADER)?;
    Ok(RoundedRectProgram {
        program,
        u_viewport: uniform_loc(program, c"u_viewport"),
        u_quad_rect: uniform_loc(program, c"u_quad_rect"),
        u_rect: uniform_loc(program, c"u_rect"),
        u_radius: uniform_loc(program, c"u_radius"),
        u_fill_color: uniform_loc(program, c"u_fill_color"),
        u_border_width: uniform_loc(program, c"u_border_width"),
        u_border_color: uniform_loc(program, c"u_border_color"),
        u_shadow_radius: uniform_loc(program, c"u_shadow_radius"),
        u_shadow_offset_y: uniform_loc(program, c"u_shadow_offset_y"),
        u_shadow_color: uniform_loc(program, c"u_shadow_color"),
    })
}

fn build_gradient_program() -> Result<GradientProgram, RenderError> {
    let program = link_program("gradient", QUAD_VERT_SHADER, GRADIENT_FRAG_SHADER)?;
    Ok(GradientProgram {
        program,
        u_viewport: uniform_loc(program, c"u_viewport"),
        u_quad_rect: uniform_loc(program, c"u_quad_rect"),
        u_rect: uniform_loc(program, c"u_rect"),
        u_radius: uniform_loc(program, c"u_radius"),
        u_kind: uniform_loc(program, c"u_kind"),
        u_color0: uniform_loc(program, c"u_color0"),
        u_color1: uniform_loc(program, c"u_color1"),
        u_params: uniform_loc(program, c"u_params"),
    })
}

fn build_textured_program() -> Result<TexturedProgram, RenderError> {
    let program = link_program("textured", TEXTURED_VERT_SHADER, TEXTURED_FRAG_SHADER)?;
    Ok(TexturedProgram {
        program,
        u_viewport: uniform_loc(program, c"u_viewport"),
        u_quad_rect: uniform_loc(program, c"u_quad_rect"),
        u_uv_rect: uniform_loc(program, c"u_uv_rect"),
        u_tex: uniform_loc(program, c"u_tex"),
        u_color: uniform_loc(program, c"u_color"),
        u_clip_rect: uniform_loc(program, c"u_clip_rect"),
        u_clip_radius: uniform_loc(program, c"u_clip_radius"),
    })
}

fn build_text_program() -> Result<TextProgram, RenderError> {
    let program = link_program("text", TEXTURED_VERT_SHADER, TEXT_FRAG_SHADER)?;
    Ok(TextProgram {
        program,
        u_viewport: uniform_loc(program, c"u_viewport"),
        u_quad_rect: uniform_loc(program, c"u_quad_rect"),
        u_uv_rect: uniform_loc(program, c"u_uv_rect"),
        u_tex: uniform_loc(program, c"u_tex"),
        u_color: uniform_loc(program, c"u_color"),
        u_text_mode: uniform_loc(program, c"u_text_mode"),
        u_fg_luma: uniform_loc(program, c"u_fg_luma"),
    })
}

fn build_redact_program() -> Result<RedactProgram, RenderError> {
    let program = link_program("redact", TEXTURED_VERT_SHADER, REDACT_FRAG_SHADER)?;
    Ok(RedactProgram {
        program,
        u_viewport: uniform_loc(program, c"u_viewport"),
        u_quad_rect: uniform_loc(program, c"u_quad_rect"),
        u_uv_rect: uniform_loc(program, c"u_uv_rect"),
        u_tex: uniform_loc(program, c"u_tex"),
        u_mode: uniform_loc(program, c"u_mode"),
        u_strength: uniform_loc(program, c"u_strength"),
    })
}

/// GLES 3.0 2D GPU renderer for SDF rounded rects, gradients, textures, and `GlyphAtlas` text.
#[derive(Debug)]
pub struct GlesRenderer {
    egl: EglContext,
    rounded_rect_prog: RoundedRectProgram,
    gradient_prog: GradientProgram,
    textured_prog: TexturedProgram,
    text_prog: TextProgram,
    redact_prog: RedactProgram,
    sparkline_prog: u32,
    sparkline_vao: u32,
    sparkline_vbo: u32,
    u_sparkline_viewport: i32,
    vao: gl::GLuint,
    vbo: gl::GLuint,
    atlas_texture: gl::GLuint,
    atlas_generation: u64,
    atlas_size: (u32, u32),
    upload_scratch: Vec<u8>,
    sparkline_scratch: Vec<f32>,
    viewport_w: u32,
    viewport_h: u32,
    clip_rect: Option<RectF>,
    text_rendering: TextRenderingMode,
    svg_icon_cache: HashMap<(usize, u32), Rc<GlesTexture>>,
}

impl GlesRenderer {
    /// Compile all 6 GLSL ES 3.00 shader programs, allocate the unit-quad and sparkline VAOs/VBOs,
    /// and create the glyph atlas texture on the provided `EglContext`.
    pub fn new(egl: EglContext) -> Result<Self, RenderError> {
        egl.make_current()?;

        let rounded_rect_prog = build_rounded_rect_program()?;
        let gradient_prog = match build_gradient_program() {
            Ok(prog) => prog,
            Err(err) => {
                unsafe { gl::DeleteProgram(rounded_rect_prog.program) };
                return Err(err);
            }
        };
        let textured_prog = match build_textured_program() {
            Ok(prog) => prog,
            Err(err) => {
                unsafe {
                    gl::DeleteProgram(gradient_prog.program);
                    gl::DeleteProgram(rounded_rect_prog.program);
                }
                return Err(err);
            }
        };
        let text_prog = match build_text_program() {
            Ok(prog) => prog,
            Err(err) => {
                unsafe {
                    gl::DeleteProgram(textured_prog.program);
                    gl::DeleteProgram(gradient_prog.program);
                    gl::DeleteProgram(rounded_rect_prog.program);
                }
                return Err(err);
            }
        };
        let redact_prog = match build_redact_program() {
            Ok(prog) => prog,
            Err(err) => {
                unsafe {
                    gl::DeleteProgram(text_prog.program);
                    gl::DeleteProgram(textured_prog.program);
                    gl::DeleteProgram(gradient_prog.program);
                    gl::DeleteProgram(rounded_rect_prog.program);
                }
                return Err(err);
            }
        };
        let sparkline_prog =
            match link_program("sparkline", SPARKLINE_VERT_SHADER, SPARKLINE_FRAG_SHADER) {
                Ok(prog) => prog,
                Err(err) => {
                    unsafe {
                        gl::DeleteProgram(redact_prog.program);
                        gl::DeleteProgram(text_prog.program);
                        gl::DeleteProgram(textured_prog.program);
                        gl::DeleteProgram(gradient_prog.program);
                        gl::DeleteProgram(rounded_rect_prog.program);
                    }
                    return Err(err);
                }
            };
        let u_sparkline_viewport = uniform_loc(sparkline_prog, c"u_viewport");

        let mut vao: gl::GLuint = 0;
        let mut vbo: gl::GLuint = 0;
        let mut sparkline_vao: gl::GLuint = 0;
        let mut sparkline_vbo: gl::GLuint = 0;
        let mut atlas_texture: gl::GLuint = 0;
        unsafe {
            gl::GenVertexArrays(1, &mut vao);
            gl::BindVertexArray(vao);

            gl::GenBuffers(1, &mut vbo);
            gl::BindBuffer(gl::ARRAY_BUFFER as _, vbo);
            gl::BufferData(
                gl::ARRAY_BUFFER as _,
                std::mem::size_of_val(&UNIT_QUAD_VERTICES) as gl::GLsizeiptr,
                UNIT_QUAD_VERTICES.as_ptr().cast(),
                gl::STATIC_DRAW as _,
            );
            gl::EnableVertexAttribArray(QUAD_ATTR_POS);
            gl::VertexAttribPointer(
                QUAD_ATTR_POS,
                2,
                gl::FLOAT as _,
                gl::FALSE as _,
                0,
                std::ptr::null(),
            );

            gl::GenVertexArrays(1, &mut sparkline_vao);
            gl::BindVertexArray(sparkline_vao);

            gl::GenBuffers(1, &mut sparkline_vbo);
            gl::BindBuffer(gl::ARRAY_BUFFER as _, sparkline_vbo);
            let sparkline_stride = (6 * std::mem::size_of::<f32>()) as gl::GLsizei;
            gl::EnableVertexAttribArray(0);
            gl::VertexAttribPointer(
                0,
                2,
                gl::FLOAT as _,
                gl::FALSE as _,
                sparkline_stride,
                std::ptr::null(),
            );
            gl::EnableVertexAttribArray(1);
            gl::VertexAttribPointer(
                1,
                4,
                gl::FLOAT as _,
                gl::FALSE as _,
                sparkline_stride,
                (2 * std::mem::size_of::<f32>()) as *const std::ffi::c_void,
            );

            gl::BindVertexArray(0);
            gl::BindBuffer(gl::ARRAY_BUFFER as _, 0);

            gl::GenTextures(1, &mut atlas_texture);
            gl::BindTexture(gl::TEXTURE_2D as _, atlas_texture);
            gl::TexParameteri(gl::TEXTURE_2D as _, gl::TEXTURE_WRAP_S as _, gl::CLAMP_TO_EDGE);
            gl::TexParameteri(gl::TEXTURE_2D as _, gl::TEXTURE_WRAP_T as _, gl::CLAMP_TO_EDGE);
            gl::TexParameteri(gl::TEXTURE_2D as _, gl::TEXTURE_MIN_FILTER as _, gl::NEAREST as _);
            gl::TexParameteri(gl::TEXTURE_2D as _, gl::TEXTURE_MAG_FILTER as _, gl::NEAREST as _);
            gl::BindTexture(gl::TEXTURE_2D as _, 0);
        }

        Ok(Self {
            egl,
            rounded_rect_prog,
            gradient_prog,
            textured_prog,
            text_prog,
            redact_prog,
            sparkline_prog,
            sparkline_vao,
            sparkline_vbo,
            u_sparkline_viewport,
            vao,
            vbo,
            atlas_texture,
            atlas_generation: 0,
            atlas_size: (0, 0),
            upload_scratch: Vec::new(),
            sparkline_scratch: Vec::with_capacity(64 * 3 * 6),
            viewport_w: 0,
            viewport_h: 0,
            clip_rect: None,
            text_rendering: TextRenderingMode::default(),
            svg_icon_cache: HashMap::new(),
        })
    }

    pub fn egl(&self) -> &EglContext {
        &self.egl
    }

    pub fn set_text_rendering(&mut self, mode: TextRenderingMode) {
        self.text_rendering = mode;
    }

    pub fn text_rendering(&self) -> TextRenderingMode {
        self.text_rendering
    }

    /// Release cached rasterized SVG icon textures and shrink oversized scratch buffers.
    pub fn trim_caches(&mut self) {
        self.svg_icon_cache.clear();
        self.svg_icon_cache.shrink_to_fit();
        if self.upload_scratch.capacity() > 64 * 1024 {
            self.upload_scratch.clear();
            self.upload_scratch.shrink_to_fit();
        }
        if self.sparkline_scratch.capacity() > 4096 {
            self.sparkline_scratch.clear();
            self.sparkline_scratch.shrink_to_fit();
        }
    }

    pub fn begin_frame(&mut self, target: &EglRenderTarget, clear_color: Rgba) {
        if self.egl.make_current().is_err() {
            return;
        }
        self.viewport_w = target.width().max(1);
        self.viewport_h = target.height().max(1);
        self.clip_rect = None;

        let clear = rgba_to_premul_f32(clear_color);
        unsafe {
            gl::BindFramebuffer(gl::FRAMEBUFFER as _, target.fbo());
            gl::Viewport(0, 0, self.viewport_w as gl::GLsizei, self.viewport_h as gl::GLsizei);
            gl::Disable(gl::SCISSOR_TEST as _);
            gl::ClearColor(clear[0], clear[1], clear[2], clear[3]);
            gl::Clear(gl::COLOR_BUFFER_BIT as _);
            gl::Enable(gl::BLEND as _);
            gl::BlendEquation(gl::FUNC_ADD as _);
            gl::BlendFunc(gl::ONE as _, gl::ONE_MINUS_SRC_ALPHA as _);
        }
    }

    /// Create a texture-backed RGBA8 offscreen framebuffer target for GPU readback.
    pub fn create_offscreen_target(
        &self,
        width: u32,
        height: u32,
    ) -> Result<GlesOffscreenTarget, RenderError> {
        if width == 0 || height == 0 {
            return Err(EglError::InvalidDimensions { width, height }.into());
        }
        let width_i32 =
            i32::try_from(width).map_err(|_| EglError::InvalidDimensions { width, height })?;
        let height_i32 =
            i32::try_from(height).map_err(|_| EglError::InvalidDimensions { width, height })?;

        self.egl.make_current()?;

        let mut texture: gl::GLuint = 0;
        let mut fbo: gl::GLuint = 0;
        let status = unsafe {
            gl::GenTextures(1, &mut texture);
            gl::BindTexture(gl::TEXTURE_2D as _, texture);
            gl::TexParameteri(gl::TEXTURE_2D as _, gl::TEXTURE_WRAP_S as _, gl::CLAMP_TO_EDGE);
            gl::TexParameteri(gl::TEXTURE_2D as _, gl::TEXTURE_WRAP_T as _, gl::CLAMP_TO_EDGE);
            gl::TexParameteri(gl::TEXTURE_2D as _, gl::TEXTURE_MIN_FILTER as _, gl::LINEAR as _);
            gl::TexParameteri(gl::TEXTURE_2D as _, gl::TEXTURE_MAG_FILTER as _, gl::LINEAR as _);
            gl::TexImage2D(
                gl::TEXTURE_2D as _,
                0,
                gl::RGBA8 as _,
                width_i32,
                height_i32,
                0,
                gl::RGBA as _,
                gl::UNSIGNED_BYTE as _,
                std::ptr::null(),
            );
            gl::BindTexture(gl::TEXTURE_2D as _, 0);

            gl::GenFramebuffers(1, &mut fbo);
            gl::BindFramebuffer(gl::FRAMEBUFFER as _, fbo);
            gl::FramebufferTexture2D(
                gl::FRAMEBUFFER as _,
                gl::COLOR_ATTACHMENT0 as _,
                gl::TEXTURE_2D as _,
                texture,
                0,
            );
            let status = gl::CheckFramebufferStatus(gl::FRAMEBUFFER as _);
            gl::BindFramebuffer(gl::FRAMEBUFFER as _, 0);
            status
        };

        if status != gl::FRAMEBUFFER_COMPLETE as gl::GLenum {
            unsafe {
                if fbo != 0 {
                    gl::DeleteFramebuffers(1, &fbo);
                }
                if texture != 0 {
                    gl::DeleteTextures(1, &texture);
                }
            }
            return Err(EglError::FramebufferIncomplete(status).into());
        }

        Ok(GlesOffscreenTarget { context: self.egl.handle(), fbo, texture, width, height })
    }

    /// Bind `target` as the active render target, reset clip/blend state, and clear with `clear_color`.
    pub fn begin_offscreen_frame(&mut self, target: &GlesOffscreenTarget, clear_color: Rgba) {
        if self.egl.make_current().is_err() {
            return;
        }
        self.viewport_w = target.width.max(1);
        self.viewport_h = target.height.max(1);
        self.clip_rect = None;

        let clear = rgba_to_premul_f32(clear_color);
        unsafe {
            gl::BindFramebuffer(gl::FRAMEBUFFER as _, target.fbo);
            gl::Viewport(0, 0, self.viewport_w as gl::GLsizei, self.viewport_h as gl::GLsizei);
            gl::Disable(gl::SCISSOR_TEST as _);
            gl::ClearColor(clear[0], clear[1], clear[2], clear[3]);
            gl::Clear(gl::COLOR_BUFFER_BIT as _);
            gl::Enable(gl::BLEND as _);
            gl::BlendEquation(gl::FUNC_ADD as _);
            gl::BlendFunc(gl::ONE as _, gl::ONE_MINUS_SRC_ALPHA as _);
        }
    }

    /// Read back `target` pixels via `gl::ReadPixels` and unpremultiply to straight RGBA8 bytes.
    ///
    /// `QUAD_VERT_SHADER` and `SPARKLINE_VERT_SHADER` map screen `y = 0` to NDC `-1.0` (bottom of
    /// the GL FBO) and `y = h` to NDC `+1.0` (top of the GL FBO). Consequently, `gl::ReadPixels`
    /// row 0 is already the top-most screen row `y = 0` in top-down PNG order, so no vertical flip
    /// is needed.
    pub fn read_offscreen_rgba(
        &self,
        target: &GlesOffscreenTarget,
    ) -> Result<Vec<u8>, RenderError> {
        if target.fbo == 0 || target.width == 0 || target.height == 0 {
            return Err(
                EglError::InvalidDimensions { width: target.width, height: target.height }.into()
            );
        }
        let width_i32 = i32::try_from(target.width).map_err(|_| EglError::InvalidDimensions {
            width: target.width,
            height: target.height,
        })?;
        let height_i32 = i32::try_from(target.height).map_err(|_| EglError::InvalidDimensions {
            width: target.width,
            height: target.height,
        })?;
        let byte_len = (target.width as usize)
            .checked_mul(target.height as usize)
            .and_then(|px| px.checked_mul(4))
            .ok_or(EglError::InvalidDimensions { width: target.width, height: target.height })?;

        self.egl.make_current()?;

        let mut pixels = vec![0_u8; byte_len];
        let gl_err = unsafe {
            for _ in 0..16 {
                if gl::GetError() == gl::NO_ERROR as gl::GLenum {
                    break;
                }
            }
            gl::BindFramebuffer(gl::FRAMEBUFFER as _, target.fbo);
            gl::PixelStorei(gl::PACK_ALIGNMENT as _, 1);
            gl::ReadPixels(
                0,
                0,
                width_i32,
                height_i32,
                gl::RGBA as _,
                gl::UNSIGNED_BYTE as _,
                pixels.as_mut_ptr().cast(),
            );
            let err = gl::GetError();
            gl::BindFramebuffer(gl::FRAMEBUFFER as _, 0);
            err
        };

        if gl_err != gl::NO_ERROR as gl::GLenum {
            return Err(EglError::GlCall { op: "glReadPixels", code: gl_err }.into());
        }

        unpremultiply_rgba_bytes(&mut pixels);
        Ok(pixels)
    }

    pub fn set_clip(&mut self, rect: Option<RectF>) {
        self.clip_rect = rect;
        if self.egl.make_current().is_err() {
            return;
        }
        unsafe {
            match rect {
                Some(r) if self.viewport_w > 0 && self.viewport_h > 0 => {
                    let vw = self.viewport_w as f32;
                    let vh = self.viewport_h as f32;
                    let x0 = r.x.floor().clamp(0.0, vw) as i32;
                    let y0 = r.y.floor().clamp(0.0, vh) as i32;
                    let x1 = (r.x + r.width).ceil().clamp(0.0, vw) as i32;
                    let y1 = (r.y + r.height).ceil().clamp(0.0, vh) as i32;
                    gl::Enable(gl::SCISSOR_TEST as _);
                    gl::Scissor(x0, y0, (x1 - x0).max(0), (y1 - y0).max(0));
                }
                _ => {
                    gl::Disable(gl::SCISSOR_TEST as _);
                }
            }
        }
    }

    pub fn draw_rounded_rect(&mut self, rect: RectF, style: RoundedRectStyle) {
        if rect.width <= 0.0 || rect.height <= 0.0 || self.viewport_w == 0 || self.viewport_h == 0 {
            return;
        }
        let has_fill = style.fill.a > 0;
        let has_border = style.border_width > 0.0 && style.border_color.a > 0;
        let has_shadow = style.shadow_radius > 0.0 && style.shadow_color.a > 0;
        if !has_fill && !has_border && !has_shadow {
            return;
        }

        let shadow_r = style.shadow_radius.max(0.0);
        let pad = shadow_r + 1.5;
        let quad_x = rect.x - pad;
        let quad_y = rect.y + style.shadow_offset_y.min(0.0) - pad;
        let quad_w = rect.width + 2.0 * pad;
        let quad_h = rect.height + style.shadow_offset_y.abs() + 2.0 * pad;

        let fill = rgba_to_premul_f32(style.fill);
        let border = rgba_to_premul_f32(style.border_color);
        let shadow = rgba_to_premul_f32(style.shadow_color);

        let prog = &self.rounded_rect_prog;
        unsafe {
            gl::BindVertexArray(self.vao);
            gl::UseProgram(prog.program);
            gl::Uniform2f(prog.u_viewport, self.viewport_w as f32, self.viewport_h as f32);
            gl::Uniform4f(prog.u_quad_rect, quad_x, quad_y, quad_w, quad_h);
            gl::Uniform4f(prog.u_rect, rect.x, rect.y, rect.width, rect.height);
            gl::Uniform1f(prog.u_radius, style.radius.max(0.0));
            gl::Uniform4f(prog.u_fill_color, fill[0], fill[1], fill[2], fill[3]);
            gl::Uniform1f(prog.u_border_width, style.border_width.max(0.0));
            gl::Uniform4f(prog.u_border_color, border[0], border[1], border[2], border[3]);
            gl::Uniform1f(prog.u_shadow_radius, shadow_r);
            gl::Uniform1f(prog.u_shadow_offset_y, style.shadow_offset_y);
            gl::Uniform4f(prog.u_shadow_color, shadow[0], shadow[1], shadow[2], shadow[3]);
            gl::DrawArrays(gl::TRIANGLE_STRIP as _, 0, 4);
            gl::UseProgram(0);
            gl::BindVertexArray(0);
        }
    }

    pub fn draw_gradient(&mut self, rect: RectF, radius: f32, gradient: GradientKind) {
        if rect.width <= 0.0 || rect.height <= 0.0 || self.viewport_w == 0 || self.viewport_h == 0 {
            return;
        }

        let (kind, color0, color1, params) = match gradient {
            GradientKind::Linear { angle_deg, start, end } => {
                let rad = angle_deg.to_radians();
                (
                    0,
                    rgba_to_premul_f32(start),
                    rgba_to_premul_f32(end),
                    [rad.cos(), rad.sin(), 0.0, 0.0],
                )
            }
            GradientKind::Radial { center_x, center_y, inner, outer } => (
                1,
                rgba_to_premul_f32(inner),
                rgba_to_premul_f32(outer),
                [center_x, center_y, 0.0, 0.0],
            ),
        };

        let pad = 1.5;
        let prog = &self.gradient_prog;
        unsafe {
            gl::BindVertexArray(self.vao);
            gl::UseProgram(prog.program);
            gl::Uniform2f(prog.u_viewport, self.viewport_w as f32, self.viewport_h as f32);
            gl::Uniform4f(
                prog.u_quad_rect,
                rect.x - pad,
                rect.y - pad,
                rect.width + 2.0 * pad,
                rect.height + 2.0 * pad,
            );
            gl::Uniform4f(prog.u_rect, rect.x, rect.y, rect.width, rect.height);
            gl::Uniform1f(prog.u_radius, radius.max(0.0));
            gl::Uniform1i(prog.u_kind, kind);
            gl::Uniform4f(prog.u_color0, color0[0], color0[1], color0[2], color0[3]);
            gl::Uniform4f(prog.u_color1, color1[0], color1[1], color1[2], color1[3]);
            gl::Uniform4f(prog.u_params, params[0], params[1], params[2], params[3]);
            gl::DrawArrays(gl::TRIANGLE_STRIP as _, 0, 4);
            gl::UseProgram(0);
            gl::BindVertexArray(0);
        }
    }

    pub fn upload_rgba_texture(
        &mut self,
        width: u32,
        height: u32,
        rgba: &[u8],
    ) -> Result<GlesTexture, RenderError> {
        let expected = (width as usize)
            .checked_mul(height as usize)
            .and_then(|px| px.checked_mul(4))
            .unwrap_or(usize::MAX);
        if width == 0 || height == 0 || rgba.len() != expected {
            return Err(RenderError::InvalidTexture {
                width,
                height,
                expected,
                actual: rgba.len(),
            });
        }

        self.egl.make_current()?;
        let premul = premultiply_rgba_bytes(rgba);

        let mut texture: gl::GLuint = 0;
        unsafe {
            gl::GenTextures(1, &mut texture);
            gl::BindTexture(gl::TEXTURE_2D as _, texture);
            gl::TexParameteri(gl::TEXTURE_2D as _, gl::TEXTURE_WRAP_S as _, gl::CLAMP_TO_EDGE);
            gl::TexParameteri(gl::TEXTURE_2D as _, gl::TEXTURE_WRAP_T as _, gl::CLAMP_TO_EDGE);
            gl::TexParameteri(gl::TEXTURE_2D as _, gl::TEXTURE_MIN_FILTER as _, gl::LINEAR as _);
            gl::TexParameteri(gl::TEXTURE_2D as _, gl::TEXTURE_MAG_FILTER as _, gl::LINEAR as _);
            gl::PixelStorei(gl::UNPACK_ALIGNMENT as _, 1);
            gl::TexImage2D(
                gl::TEXTURE_2D as _,
                0,
                gl::RGBA8 as _,
                width as gl::GLsizei,
                height as gl::GLsizei,
                0,
                gl::RGBA as _,
                gl::UNSIGNED_BYTE as _,
                premul.as_ptr().cast(),
            );
            gl::BindTexture(gl::TEXTURE_2D as _, 0);
        }

        Ok(GlesTexture {
            context: self.egl.handle(),
            texture,
            image: None,
            width,
            height,
        })
    }

    pub fn import_dmabuf_texture(&self, bo: &GbmBo) -> Result<GlesTexture, RenderError> {
        let (texture, image) = self.egl.import_dmabuf_texture(bo)?;
        Ok(GlesTexture {
            context: self.egl.handle(),
            texture,
            image: Some(image),
            width: bo.width(),
            height: bo.height(),
        })
    }

    pub fn draw_texture(&mut self, rect: RectF, radius: f32, tex: &GlesTexture, tint: Rgba) {
        self.draw_texture_uv(rect, radius, tex, [0.0, 0.0, 1.0, 1.0], tint);
    }

    /// Rasterize and cache a static inline SVG at the physical pixel size of `rect`,
    /// then draw it tinted by `tint`.
    pub fn draw_svg_icon(&mut self, rect: RectF, svg: &'static [u8], tint: Rgba) {
        if rect.width <= 0.0 || rect.height <= 0.0 {
            return;
        }
        let target_px = rect.width.max(rect.height).round().clamp(1.0, 256.0) as u32;
        let key = (svg.as_ptr() as usize, target_px);
        let tex = if let Some(cached) = self.svg_icon_cache.get(&key) {
            Rc::clone(cached)
        } else {
            let Ok(decoded) = crate::icons::decode_svg_bytes(svg, target_px) else {
                return;
            };
            let Ok(uploaded) =
                self.upload_rgba_texture(decoded.width, decoded.height, &decoded.rgba)
            else {
                return;
            };
            let tex = Rc::new(uploaded);
            if self.svg_icon_cache.len() >= MAX_SVG_ICON_CACHE_ENTRIES {
                self.svg_icon_cache.clear();
            }
            self.svg_icon_cache.insert(key, Rc::clone(&tex));
            tex
        };
        self.draw_texture(rect, 0.0, &tex, tint);
    }

    /// Draw `tex` inside `rect` sampling UV origin+extent `uv_rect = [u0, v0, uw, vh]`.
    pub fn draw_texture_uv(
        &mut self,
        rect: RectF,
        radius: f32,
        tex: &GlesTexture,
        uv_rect: [f32; 4],
        tint: Rgba,
    ) {
        if rect.width <= 0.0
            || rect.height <= 0.0
            || tex.texture == 0
            || self.viewport_w == 0
            || self.viewport_h == 0
        {
            return;
        }

        let color = rgba_to_premul_f32(tint);
        let prog = &self.textured_prog;
        unsafe {
            gl::BindVertexArray(self.vao);
            gl::UseProgram(prog.program);
            gl::ActiveTexture(gl::TEXTURE0 as _);
            gl::BindTexture(gl::TEXTURE_2D as _, tex.texture);
            gl::Uniform1i(prog.u_tex, 0);
            gl::Uniform2f(prog.u_viewport, self.viewport_w as f32, self.viewport_h as f32);
            gl::Uniform4f(prog.u_quad_rect, rect.x, rect.y, rect.width, rect.height);
            gl::Uniform4f(prog.u_uv_rect, uv_rect[0], uv_rect[1], uv_rect[2], uv_rect[3]);
            gl::Uniform4f(prog.u_color, color[0], color[1], color[2], color[3]);
            gl::Uniform4f(prog.u_clip_rect, rect.x, rect.y, rect.width, rect.height);
            gl::Uniform1f(prog.u_clip_radius, radius.max(0.0));
            gl::DrawArrays(gl::TRIANGLE_STRIP as _, 0, 4);
            gl::BindTexture(gl::TEXTURE_2D as _, 0);
            gl::UseProgram(0);
            gl::BindVertexArray(0);
        }
    }

    /// Draw `tex` inside `dst_rect` with a single-pass GPU blur or pixelate redaction shader.
    pub fn draw_redacted_texture_region(
        &mut self,
        dst_rect: RectF,
        tex: &GlesTexture,
        uv_rect: [f32; 4],
        mode: RedactMode,
        strength: f32,
    ) {
        if dst_rect.width <= 0.0
            || dst_rect.height <= 0.0
            || tex.texture == 0
            || self.viewport_w == 0
            || self.viewport_h == 0
        {
            return;
        }

        let mode_i = match mode {
            RedactMode::Blur => 0,
            RedactMode::Pixelate => 1,
        };
        let clamped_strength = if strength.is_finite() { strength.max(1.0) } else { 1.0 };
        let prog = &self.redact_prog;
        unsafe {
            gl::BindVertexArray(self.vao);
            gl::UseProgram(prog.program);
            gl::ActiveTexture(gl::TEXTURE0 as _);
            gl::BindTexture(gl::TEXTURE_2D as _, tex.texture);
            gl::Uniform1i(prog.u_tex, 0);
            gl::Uniform2f(prog.u_viewport, self.viewport_w as f32, self.viewport_h as f32);
            gl::Uniform4f(
                prog.u_quad_rect,
                dst_rect.x,
                dst_rect.y,
                dst_rect.width,
                dst_rect.height,
            );
            gl::Uniform4f(prog.u_uv_rect, uv_rect[0], uv_rect[1], uv_rect[2], uv_rect[3]);
            gl::Uniform1i(prog.u_mode, mode_i);
            gl::Uniform1f(prog.u_strength, clamped_strength);
            gl::DrawArrays(gl::TRIANGLE_STRIP as _, 0, 4);
            gl::BindTexture(gl::TEXTURE_2D as _, 0);
            gl::UseProgram(0);
            gl::BindVertexArray(0);
        }
    }

    pub fn sync_text_atlas(&mut self, text: &mut TextEngine) {
        if self.egl.make_current().is_err() {
            return;
        }

        let (atlas_w, atlas_h) = text.atlas().dimensions();
        let atlas_gen = text.atlas().generation();
        if atlas_w == 0 || atlas_h == 0 {
            return;
        }

        if atlas_gen != self.atlas_generation || (atlas_w, atlas_h) != self.atlas_size {
            unsafe {
                gl::BindTexture(gl::TEXTURE_2D as _, self.atlas_texture);
                gl::PixelStorei(gl::UNPACK_ALIGNMENT as _, 1);
                gl::TexImage2D(
                    gl::TEXTURE_2D as _,
                    0,
                    gl::RGBA8 as _,
                    atlas_w as gl::GLsizei,
                    atlas_h as gl::GLsizei,
                    0,
                    gl::RGBA as _,
                    gl::UNSIGNED_BYTE as _,
                    text.atlas().pixels().as_ptr().cast(),
                );
                gl::BindTexture(gl::TEXTURE_2D as _, 0);
            }
            let _ = text.atlas_mut().take_dirty();
            self.atlas_generation = atlas_gen;
            self.atlas_size = (atlas_w, atlas_h);
        } else if let Some(dirty) = text.atlas_mut().take_dirty() {
            if dirty.width > 0 && dirty.height > 0 {
                pack_rgba_subrect(text.atlas().pixels(), atlas_w, dirty, &mut self.upload_scratch);
                if !self.upload_scratch.is_empty() {
                    unsafe {
                        gl::BindTexture(gl::TEXTURE_2D as _, self.atlas_texture);
                        gl::PixelStorei(gl::UNPACK_ALIGNMENT as _, 1);
                        gl::TexSubImage2D(
                            gl::TEXTURE_2D as _,
                            0,
                            dirty.x as gl::GLint,
                            dirty.y as gl::GLint,
                            dirty.width as gl::GLsizei,
                            dirty.height as gl::GLsizei,
                            gl::RGBA as _,
                            gl::UNSIGNED_BYTE as _,
                            self.upload_scratch.as_ptr().cast(),
                        );
                        gl::BindTexture(gl::TEXTURE_2D as _, 0);
                    }
                }
            }
        }
    }

    pub fn draw_text(&mut self, origin_x: f32, origin_y: f32, shaped: &ShapedText, color: Rgba) {
        if shaped.quads.is_empty()
            || self.atlas_generation == 0
            || self.viewport_w == 0
            || self.viewport_h == 0
        {
            return;
        }

        let mask_color = rgba_to_premul_f32(color);
        let fg_luma = foreground_srgb_luma(color);
        let text_mode = self.text_rendering.as_shader_mode();
        let vw = self.viewport_w as f32;
        let vh = self.viewport_h as f32;

        unsafe {
            gl::BindVertexArray(self.vao);
            gl::ActiveTexture(gl::TEXTURE0 as _);
            gl::BindTexture(gl::TEXTURE_2D as _, self.atlas_texture);

            let mut bound_is_color: Option<bool> = None;
            for quad in &shaped.quads {
                if quad.width <= 0.0 || quad.height <= 0.0 {
                    continue;
                }
                let (u_quad_rect, u_uv_rect) = if quad.is_color {
                    if bound_is_color != Some(true) {
                        let prog = &self.textured_prog;
                        gl::UseProgram(prog.program);
                        gl::Uniform1i(prog.u_tex, 0);
                        gl::Uniform2f(prog.u_viewport, vw, vh);
                        gl::Uniform4f(prog.u_clip_rect, 0.0, 0.0, 0.0, 0.0);
                        gl::Uniform1f(prog.u_clip_radius, 0.0);
                        gl::Uniform4f(prog.u_color, 1.0, 1.0, 1.0, 1.0);
                        bound_is_color = Some(true);
                    }
                    (self.textured_prog.u_quad_rect, self.textured_prog.u_uv_rect)
                } else {
                    if bound_is_color != Some(false) {
                        let prog = &self.text_prog;
                        gl::UseProgram(prog.program);
                        gl::Uniform1i(prog.u_tex, 0);
                        gl::Uniform2f(prog.u_viewport, vw, vh);
                        gl::Uniform1i(prog.u_text_mode, text_mode);
                        gl::Uniform1f(prog.u_fg_luma, fg_luma);
                        gl::Uniform4f(
                            prog.u_color,
                            mask_color[0],
                            mask_color[1],
                            mask_color[2],
                            mask_color[3],
                        );
                        bound_is_color = Some(false);
                    }
                    (self.text_prog.u_quad_rect, self.text_prog.u_uv_rect)
                };

                gl::Uniform4f(
                    u_quad_rect,
                    origin_x + quad.x,
                    origin_y + quad.y,
                    quad.width,
                    quad.height,
                );
                gl::Uniform4f(u_uv_rect, quad.u0, quad.v0, quad.u1 - quad.u0, quad.v1 - quad.v0);
                gl::DrawArrays(gl::TRIANGLE_STRIP as _, 0, 4);
            }

            gl::BindTexture(gl::TEXTURE_2D as _, 0);
            gl::UseProgram(0);
            gl::BindVertexArray(0);
        }
    }

    fn is_rect_visible(&self, rect: RectF) -> bool {
        if self.viewport_w == 0 || self.viewport_h == 0 {
            return false;
        }
        let viewport_rect = RectF {
            x: 0.0,
            y: 0.0,
            width: self.viewport_w as f32,
            height: self.viewport_h as f32,
        };
        if !rect_intersects(rect, viewport_rect) {
            return false;
        }
        if let Some(clip) = self.clip_rect {
            if !rect_intersects(rect, clip) {
                return false;
            }
        }
        true
    }

    fn upload_and_draw_sparkline(&mut self, fill_count: i32, line_start: i32, line_count: i32) {
        let byte_len = std::mem::size_of_val(self.sparkline_scratch.as_slice()) as gl::GLsizeiptr;
        unsafe {
            gl::BindVertexArray(self.sparkline_vao);
            gl::BindBuffer(gl::ARRAY_BUFFER as _, self.sparkline_vbo);
            gl::BufferData(
                gl::ARRAY_BUFFER as _,
                byte_len,
                self.sparkline_scratch.as_ptr().cast(),
                gl::STREAM_DRAW as _,
            );
            gl::UseProgram(self.sparkline_prog);
            gl::Uniform2f(
                self.u_sparkline_viewport,
                self.viewport_w as f32,
                self.viewport_h as f32,
            );
            if fill_count > 0 {
                gl::DrawArrays(gl::TRIANGLE_STRIP as _, 0, fill_count as gl::GLsizei);
            }
            gl::LineWidth(1.0);
            gl::DrawArrays(gl::LINE_STRIP as _, line_start as gl::GLint, line_count as gl::GLsizei);
            gl::BindBuffer(gl::ARRAY_BUFFER as _, 0);
            gl::UseProgram(0);
            gl::BindVertexArray(0);
        }
    }

    /// Render a smooth filled area (`GL_TRIANGLE_STRIP`) and 1 px top stroke (`GL_LINE_STRIP`)
    /// sparkline in top-left pixel coordinates inside `rect`.
    pub fn draw_sparkline(
        &mut self,
        rect: RectF,
        samples: &[f32],
        max_value: f32,
        line_color: Rgba,
        fill_top: Rgba,
        fill_bottom: Rgba,
    ) {
        if !self.is_rect_visible(rect)
            || samples.len() < 2
            || !max_value.is_finite()
            || max_value <= 0.0
        {
            return;
        }

        let (fill_top_opt, fill_bottom_opt) = if fill_top.a == 0 && fill_bottom.a == 0 {
            (None, None)
        } else {
            (Some(fill_top), Some(fill_bottom))
        };

        let (fill_count, line_start, line_count) = pack_sparkline_vertices(
            &mut self.sparkline_scratch,
            rect,
            samples,
            max_value,
            line_color,
            fill_top_opt,
            fill_bottom_opt,
        );
        if line_count == 0 {
            return;
        }

        self.upload_and_draw_sparkline(fill_count, line_start, line_count);
    }

    /// Render a 1 px unfilled polyline (`GL_LINE_STRIP`) in top-left pixel coordinates inside `rect`.
    pub fn draw_polyline(
        &mut self,
        rect: RectF,
        samples: &[f32],
        max_value: f32,
        line_color: Rgba,
    ) {
        if !self.is_rect_visible(rect)
            || samples.len() < 2
            || !max_value.is_finite()
            || max_value <= 0.0
        {
            return;
        }

        let (fill_count, line_start, line_count) = pack_sparkline_vertices(
            &mut self.sparkline_scratch,
            rect,
            samples,
            max_value,
            line_color,
            None,
            None,
        );
        if line_count == 0 {
            return;
        }

        self.upload_and_draw_sparkline(fill_count, line_start, line_count);
    }

    /// Draw arbitrary screen-space premultiplied-RGBA triangles (`[x, y, r, g, b, a]`).
    pub fn draw_triangles(&mut self, vertices: &[[f32; 6]]) {
        if vertices.is_empty() || self.viewport_w == 0 || self.viewport_h == 0 {
            return;
        }
        let Ok(vertex_count) = gl::GLsizei::try_from(vertices.len()) else {
            return;
        };
        let byte_len = std::mem::size_of_val(vertices) as gl::GLsizeiptr;

        unsafe {
            gl::BindVertexArray(self.sparkline_vao);
            gl::BindBuffer(gl::ARRAY_BUFFER as _, self.sparkline_vbo);
            gl::BufferData(
                gl::ARRAY_BUFFER as _,
                byte_len,
                vertices.as_ptr().cast(),
                gl::STREAM_DRAW as _,
            );
            gl::UseProgram(self.sparkline_prog);
            gl::Uniform2f(
                self.u_sparkline_viewport,
                self.viewport_w as f32,
                self.viewport_h as f32,
            );
            gl::DrawArrays(gl::TRIANGLES as _, 0, vertex_count);
            gl::BindBuffer(gl::ARRAY_BUFFER as _, 0);
            gl::UseProgram(0);
            gl::BindVertexArray(0);
        }
    }

    pub fn end_frame(&mut self) {
        self.clip_rect = None;
        if self.egl.make_current().is_ok() {
            unsafe {
                gl::Disable(gl::SCISSOR_TEST as _);
                gl::Disable(gl::BLEND as _);
                gl::UseProgram(0);
                gl::BindVertexArray(0);
                gl::BindFramebuffer(gl::FRAMEBUFFER as _, 0);
            }
            self.egl.finish();
        }
    }
}

impl Drop for GlesRenderer {
    fn drop(&mut self) {
        self.svg_icon_cache.clear();
        let rounded_prog = self.rounded_rect_prog.program;
        let gradient_prog = self.gradient_prog.program;
        let textured_prog = self.textured_prog.program;
        let text_prog = self.text_prog.program;
        let redact_prog = self.redact_prog.program;
        let sparkline_prog = self.sparkline_prog;
        let sparkline_vbo = self.sparkline_vbo;
        let sparkline_vao = self.sparkline_vao;
        let atlas_tex = self.atlas_texture;
        let vbo = self.vbo;
        let vao = self.vao;

        self.egl.handle().with_current(|| unsafe {
            if rounded_prog != 0 {
                gl::DeleteProgram(rounded_prog);
            }
            if gradient_prog != 0 {
                gl::DeleteProgram(gradient_prog);
            }
            if textured_prog != 0 {
                gl::DeleteProgram(textured_prog);
            }
            if text_prog != 0 {
                gl::DeleteProgram(text_prog);
            }
            if redact_prog != 0 {
                gl::DeleteProgram(redact_prog);
            }
            if sparkline_prog != 0 {
                gl::DeleteProgram(sparkline_prog);
            }
            if sparkline_vbo != 0 {
                gl::DeleteBuffers(1, &sparkline_vbo);
            }
            if sparkline_vao != 0 {
                gl::DeleteVertexArrays(1, &sparkline_vao);
            }
            if atlas_tex != 0 {
                gl::DeleteTextures(1, &atlas_tex);
            }
            if vbo != 0 {
                gl::DeleteBuffers(1, &vbo);
            }
            if vao != 0 {
                gl::DeleteVertexArrays(1, &vao);
            }
        });

        self.rounded_rect_prog.program = 0;
        self.gradient_prog.program = 0;
        self.textured_prog.program = 0;
        self.text_prog.program = 0;
        self.redact_prog.program = 0;
        self.sparkline_prog = 0;
        self.sparkline_vbo = 0;
        self.sparkline_vao = 0;
        self.atlas_texture = 0;
        self.vbo = 0;
        self.vao = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rgba_to_premul_f32_premultiplies_alpha_correctly() {
        assert_eq!(rgba_to_premul_f32(Rgba::new(255, 255, 255, 255)), [1.0, 1.0, 1.0, 1.0]);
        assert_eq!(rgba_to_premul_f32(Rgba::new(200, 100, 50, 0)), [0.0, 0.0, 0.0, 0.0]);

        let half = rgba_to_premul_f32(Rgba::new(255, 0, 128, 128));
        let expected_a = 128.0 / 255.0;
        assert!((half[0] - expected_a).abs() < 1e-6);
        assert_eq!(half[1], 0.0);
        assert!((half[2] - (128.0 / 255.0) * expected_a).abs() < 1e-6);
        assert!((half[3] - expected_a).abs() < 1e-6);

        let premul = premultiply_rgba_bytes(&[200, 100, 50, 128, 255, 0, 42, 255]);
        assert_eq!(premul, vec![100, 50, 25, 128, 255, 0, 42, 255]);
    }

    #[test]
    fn unpremultiply_rgba_roundtrips_straight_alpha() {
        let mut empty = [];
        unpremultiply_rgba_bytes(&mut empty);

        let straight = vec![
            200, 100, 50, 0, // a == 0 -> RGB cleared to 0
            200, 100, 50, 255, // a == 255 -> exact identity
            255, 0, 128, 128, // exact roundtrip case
            200, 100, 50, 128, // 8-bit premul roundtrip within +/- 1
            120, 60, 30, 64, // lower alpha roundtrip within +/- 2
        ];
        let mut buf = premultiply_rgba_bytes(&straight);
        unpremultiply_rgba_bytes(&mut buf);

        assert_eq!(&buf[0..4], &[0, 0, 0, 0]);
        assert_eq!(&buf[4..8], &[200, 100, 50, 255]);
        assert_eq!(&buf[8..12], &[255, 0, 128, 128]);
        assert_eq!(buf[15], 128);
        assert!(buf[12].abs_diff(200) <= 1);
        assert!(buf[13].abs_diff(100) <= 1);
        assert!(buf[14].abs_diff(50) <= 1);
        assert_eq!(buf[19], 64);
        assert!(buf[16].abs_diff(120) <= 2);
        assert!(buf[17].abs_diff(60) <= 2);
        assert!(buf[18].abs_diff(30) <= 2);

        // Super-luminous premultiplied channels clamp cleanly to 255.
        let mut clamped = vec![255, 200, 10, 100];
        unpremultiply_rgba_bytes(&mut clamped);
        assert_eq!(clamped, vec![255, 255, 26, 100]);
    }

    #[test]
    fn pack_rgba_subrect_packs_tight_contiguous_rows() {
        // 4x4 RGBA atlas where each pixel is [x, y, 0xAA, 0xFF].
        let mut atlas = vec![0_u8; 4 * 4 * 4];
        for y in 0..4_u32 {
            for x in 0..4_u32 {
                let idx = ((y * 4 + x) * 4) as usize;
                atlas[idx] = x as u8;
                atlas[idx + 1] = y as u8;
                atlas[idx + 2] = 0xAA;
                atlas[idx + 3] = 0xFF;
            }
        }

        let mut scratch = vec![0xDE, 0xAD];
        pack_rgba_subrect(
            &atlas,
            4,
            AtlasDirtyRect { x: 1, y: 2, width: 2, height: 2 },
            &mut scratch,
        );

        assert_eq!(
            scratch,
            vec![
                1, 2, 0xAA, 0xFF, 2, 2, 0xAA, 0xFF, // row y=2, x=1..3
                1, 3, 0xAA, 0xFF, 2, 3, 0xAA, 0xFF, // row y=3, x=1..3
            ]
        );
    }

    #[test]
    fn glsl_es3_shaders_have_valid_headers_and_outputs() {
        for shader in [
            QUAD_VERT_SHADER,
            ROUNDED_RECT_FRAG_SHADER,
            GRADIENT_FRAG_SHADER,
            TEXTURED_VERT_SHADER,
            TEXTURED_FRAG_SHADER,
            TEXT_FRAG_SHADER,
            REDACT_FRAG_SHADER,
        ] {
            assert!(shader.starts_with("#version 300 es\n"));
            assert!(!shader.contains("attribute "));
            assert!(!shader.contains("varying "));
            assert!(!shader.contains("gl_FragColor"));
        }

        for frag in [
            ROUNDED_RECT_FRAG_SHADER,
            GRADIENT_FRAG_SHADER,
            TEXTURED_FRAG_SHADER,
            TEXT_FRAG_SHADER,
            REDACT_FRAG_SHADER,
        ] {
            assert!(frag.contains("precision highp float;"));
            assert!(frag.contains("out vec4 frag_color;"));
        }
    }

    #[test]
    fn text_frag_shader_handles_all_four_clearstem_modes() {
        assert!(TEXT_FRAG_SHADER.contains("u_text_mode"));
        assert!(TEXT_FRAG_SHADER.contains("u_fg_luma"));
        assert!(TEXT_FRAG_SHADER.contains("srgb_to_lin"));
        assert!(TEXT_FRAG_SHADER.contains("lin_to_srgb"));
        assert!(TEXT_FRAG_SHADER.contains("mode == 0"));
        assert!(TEXT_FRAG_SHADER.contains("mode == 1"));
        assert!(TEXT_FRAG_SHADER.contains("mode == 2"));
        assert!(TEXT_FRAG_SHADER.contains("mode == 3"));
    }

    #[test]
    fn sparkline_shader_headers_are_valid_gles3() {
        for shader in [SPARKLINE_VERT_SHADER, SPARKLINE_FRAG_SHADER] {
            assert!(shader.starts_with("#version 300 es\n"));
            assert!(!shader.contains("attribute "));
            assert!(!shader.contains("varying "));
            assert!(!shader.contains("gl_FragColor"));
        }
        assert!(SPARKLINE_FRAG_SHADER.contains("precision highp float;"));
        assert!(SPARKLINE_FRAG_SHADER.contains("out vec4 frag_color;"));
    }

    #[test]
    fn textured_frag_shader_includes_footprint_downscale_filter() {
        assert!(TEXTURED_FRAG_SHADER.contains("sample_filtered"));
        assert!(TEXTURED_FRAG_SHADER.contains("dFdx("));
        assert!(TEXTURED_FRAG_SHADER.contains("dFdy("));
        assert!(TEXTURED_FRAG_SHADER.contains("textureSize("));
    }

    #[test]
    fn cover_uv_rect_preserves_matching_aspect_centers_wide_and_top_anchors_tall() {
        let box_1x1 = RectF { x: 0.0, y: 0.0, width: 100.0, height: 100.0 };
        // Exact aspect match -> full UV.
        assert_eq!(cover_uv_rect(box_1x1, 200, 200), [0.0, 0.0, 1.0, 1.0]);

        // 2:1 texture in 1:1 box -> horizontally centered 50% slice.
        assert_eq!(cover_uv_rect(box_1x1, 200, 100), [0.25, 0.0, 0.5, 1.0]);

        // 1:2 texture in 1:1 box -> top-anchored 50% vertical slice.
        assert_eq!(cover_uv_rect(box_1x1, 100, 200), [0.0, 0.0, 1.0, 0.5]);

        // Zero or invalid dimensions -> safe full UV fallback.
        assert_eq!(cover_uv_rect(box_1x1, 0, 100), [0.0, 0.0, 1.0, 1.0]);
        assert_eq!(cover_uv_rect(box_1x1, 100, 0), [0.0, 0.0, 1.0, 1.0]);
        assert_eq!(
            cover_uv_rect(RectF { x: 0.0, y: 0.0, width: 0.0, height: 100.0 }, 100, 100),
            [0.0, 0.0, 1.0, 1.0]
        );
        assert_eq!(
            cover_uv_rect(RectF { x: 0.0, y: 0.0, width: 100.0, height: -5.0 }, 100, 100),
            [0.0, 0.0, 1.0, 1.0]
        );
        assert_eq!(
            cover_uv_rect(RectF { x: 0.0, y: 0.0, width: f32::NAN, height: 100.0 }, 100, 100),
            [0.0, 0.0, 1.0, 1.0]
        );
    }

    #[test]
    fn rect_intersects_handles_overlap_touching_and_empty() {
        let a = RectF { x: 10.0, y: 20.0, width: 100.0, height: 50.0 };
        let overlap = RectF { x: 50.0, y: 40.0, width: 80.0, height: 40.0 };
        let contained = RectF { x: 20.0, y: 25.0, width: 10.0, height: 10.0 };
        assert!(rect_intersects(a, overlap));
        assert!(rect_intersects(overlap, a));
        assert!(rect_intersects(a, contained));

        // Edge-touching rects have zero-area intersection -> false.
        let touch_right = RectF { x: 110.0, y: 20.0, width: 20.0, height: 50.0 };
        let touch_bottom = RectF { x: 10.0, y: 70.0, width: 100.0, height: 20.0 };
        assert!(!rect_intersects(a, touch_right));
        assert!(!rect_intersects(a, touch_bottom));

        // Disjoint and empty/NaN rects -> false.
        let disjoint = RectF { x: 200.0, y: 200.0, width: 10.0, height: 10.0 };
        let zero_w = RectF { x: 20.0, y: 25.0, width: 0.0, height: 10.0 };
        let zero_h = RectF { x: 20.0, y: 25.0, width: 10.0, height: 0.0 };
        let nan_rect = RectF { x: f32::NAN, y: 25.0, width: 10.0, height: 10.0 };
        assert!(!rect_intersects(a, disjoint));
        assert!(!rect_intersects(a, zero_w));
        assert!(!rect_intersects(a, zero_h));
        assert!(!rect_intersects(a, nan_rect));
    }

    #[test]
    fn pack_sparkline_vertices_with_and_without_fill_reuses_scratch_capacity() {
        let rect = RectF { x: 10.0, y: 20.0, width: 100.0, height: 50.0 };
        let line = Rgba::new(255, 0, 0, 255);
        let fill_top = Rgba::new(0, 255, 0, 255);
        let fill_bot = Rgba::new(0, 0, 255, 0);

        let mut scratch = vec![1.0, 2.0, 3.0];
        assert_eq!(
            pack_sparkline_vertices(&mut scratch, rect, &[10.0], 100.0, line, None, None),
            (0, 0, 0)
        );
        assert!(scratch.is_empty());
        assert_eq!(
            pack_sparkline_vertices(&mut scratch, rect, &[10.0, 20.0], 0.0, line, None, None),
            (0, 0, 0)
        );
        assert_eq!(
            pack_sparkline_vertices(&mut scratch, rect, &[10.0, 20.0], f32::NAN, line, None, None),
            (0, 0, 0)
        );

        let samples_5 = [0.0, 50.0, 100.0, f32::NAN, 150.0];
        let (fill_cnt, line_start, line_cnt) = pack_sparkline_vertices(
            &mut scratch,
            rect,
            &samples_5,
            100.0,
            line,
            Some(fill_top),
            Some(fill_bot),
        );
        assert_eq!((fill_cnt, line_start, line_cnt), (10, 10, 5));
        assert_eq!(scratch.len(), 15 * 6);
        // First fill vertex: sample 0.0 -> bottom y = 70.0, top_c = green.
        assert_eq!(&scratch[0..6], &[10.0, 70.0, 0.0, 1.0, 0.0, 1.0]);
        // Second fill vertex: bottom y = 70.0, bot_c = transparent.
        assert_eq!(&scratch[6..12], &[10.0, 70.0, 0.0, 0.0, 0.0, 0.0]);
        // Line start vertex 2 (sample 100.0): x = 60.0, y = 20.0, line_c = red.
        let line_v2 = (line_start as usize + 2) * 6;
        assert_eq!(&scratch[line_v2..line_v2 + 6], &[60.0, 20.0, 1.0, 0.0, 0.0, 1.0]);
        // Line vertex 3 (NaN -> clamped 0.0): x = 85.0, y = 70.0.
        let line_v3 = (line_start as usize + 3) * 6;
        assert_eq!(&scratch[line_v3..line_v3 + 6], &[85.0, 70.0, 1.0, 0.0, 0.0, 1.0]);
        // Line vertex 4 (150.0 -> clamped 1.0): x = 110.0, y = 20.0.
        let line_v4 = (line_start as usize + 4) * 6;
        assert_eq!(&scratch[line_v4..line_v4 + 6], &[110.0, 20.0, 1.0, 0.0, 0.0, 1.0]);

        // Partial fill defaults omitted half to transparent black.
        let (fc_half, ls_half, lc_half) = pack_sparkline_vertices(
            &mut scratch,
            rect,
            &[0.0, 100.0],
            100.0,
            line,
            None,
            Some(Rgba::new(255, 255, 255, 255)),
        );
        assert_eq!((fc_half, ls_half, lc_half), (4, 4, 2));
        assert_eq!(&scratch[0..6], &[10.0, 70.0, 0.0, 0.0, 0.0, 0.0]);
        assert_eq!(&scratch[6..12], &[10.0, 70.0, 1.0, 1.0, 1.0, 1.0]);

        // Warm up capacity via 5-sample fill, then pack 4-sample polyline without reallocating.
        pack_sparkline_vertices(
            &mut scratch,
            rect,
            &samples_5,
            100.0,
            line,
            Some(fill_top),
            Some(fill_bot),
        );
        let warmed_cap = scratch.capacity();
        let (fc_line, ls_line, lc_line) = pack_sparkline_vertices(
            &mut scratch,
            rect,
            &[0.0, 25.0, 75.0, 100.0],
            100.0,
            line,
            None,
            None,
        );
        assert_eq!((fc_line, ls_line, lc_line), (0, 0, 4));
        assert_eq!(scratch.len(), 4 * 6);
        assert_eq!(scratch.capacity(), warmed_cap);
    }
}
