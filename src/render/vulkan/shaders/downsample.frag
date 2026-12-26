#version 450
layout(location = 0) in vec2 v_uv;
layout(location = 0) out vec4 out_color;
layout(set = 0, binding = 0) uniform sampler2D u_tex;

layout(push_constant) uniform DownsamplePush {
    vec2 src_size;
    vec2 dst_size;
    vec2 axis;
    uint filter_id;
    uint encode_tf_id;
    float dst_bt1886_lb_over_lw;
    float dst_power_exponent;
} pc;

#define u_color_matrix_0 vec4(0.0)
#define u_color_matrix_1 vec4(0.0)
#define u_color_matrix_2 vec4(0.0)
#define u_src_bt1886_lb_over_lw 0.0
#define u_dst_bt1886_lb_over_lw pc.dst_bt1886_lb_over_lw
#define u_src_power_exponent 1.0
#define u_dst_power_exponent pc.dst_power_exponent
#define u_tonemap_max 0.0
#define u_tonemap_dst_max 0.0
#define u_tonemap_dst_peak 0.0
#define u_tonemap_dst_min 0.0
#define u_tonemap_dst_ref 0.0
#define u_tonemap_to_lms_0 vec4(0.0)
#define u_tonemap_to_lms_1 vec4(0.0)
#define u_tonemap_to_lms_2 vec4(0.0)
#define u_tonemap_from_lms_0 vec4(0.0)
#define u_tonemap_from_lms_1 vec4(0.0)
#define u_tonemap_from_lms_2 vec4(0.0)
#include "color.glsl"

float downsample_kernel(uint filter_id, float x) {
    if (filter_id == 1u) {
        if (x < 1e-5) {
            return 1.0;
        }
        if (x < 2.0) {
            float px = 3.14159265358979323846 * x;
            float s1 = sin(px) / px;
            float s2 = sin(0.5 * px) / (0.5 * px);
            return s1 * s2;
        }
        return 0.0;
    }
    if (filter_id == 2u) {
        if (x < 1.0) {
            return (7.0 * x * x * x - 12.0 * x * x + 16.0 / 3.0) / 6.0;
        }
        if (x < 2.0) {
            return ((-7.0 / 3.0) * x * x * x + 12.0 * x * x - 20.0 * x + 32.0 / 3.0) / 6.0;
        }
        return 0.0;
    }
    if (x < 1.0) {
        return 1.5 * x * x * x - 2.5 * x * x + 1.0;
    }
    if (x < 2.0) {
        return -0.5 * x * x * x + 2.5 * x * x - 4.0 * x + 2.0;
    }
    return 0.0;
}

void main() {
    float src_axis = dot(pc.src_size, pc.axis);
    float dst_axis = dot(pc.dst_size, pc.axis);
    float scale = max(src_axis / max(dst_axis, 1.0), 1.0);
    float src_pos = dot(v_uv * pc.src_size, pc.axis) - 0.5;
    float base = floor(src_pos);
    vec4 sum = vec4(0.0);
    float w_sum = 0.0;
    for (int i = -3; i <= 4; i++) {
        float sample_pos = clamp(base + float(i) + 0.5, 0.5, src_axis - 0.5);
        float d = abs((base + float(i) - src_pos) / scale);
        float w = downsample_kernel(pc.filter_id, d);
        vec2 uv = mix(v_uv, vec2(sample_pos) / pc.src_size, pc.axis);
        sum += texture(u_tex, uv) * w;
        w_sum += w;
    }
    vec4 col = sum / max(w_sum, 1e-5);
    if (pc.encode_tf_id != 0u) {
        col.rgb = encode_tf(int(pc.encode_tf_id), max(col.rgb, vec3(0.0)));
        col.a = clamp(col.a, 0.0, 1.0);
    }
    out_color = col;
}
