precision highp float;
#ifndef DST_TF
#define DST_TF 14
#endif
varying vec2 v_uv;
uniform highp sampler2D u_tex;
uniform vec2 u_src_size;
uniform vec2 u_dst_size;
uniform vec2 u_axis;
uniform int u_filter;
uniform int u_encode_tf;

float downsample_kernel(int filter_id, float x) {
    if (filter_id == 0) {
        if (x < 1.0) {
            return (1.5 * x - 2.5) * x * x + 1.0;
        }
        if (x < 2.0) {
            return ((-0.5 * x + 2.5) * x - 4.0) * x + 2.0;
        }
        return 0.0;
    }
    if (filter_id == 1) {
        if (x < 1e-5) {
            return 1.0;
        }
        if (x < 2.0) {
            float pi_x = 3.14159265358979323846 * x;
            return (sin(pi_x) / pi_x) * (sin(0.5 * pi_x) / (0.5 * pi_x));
        }
        return 0.0;
    }
    if (x < 1.0) {
        return (7.0 * x * x * x - 12.0 * x * x + 16.0 / 3.0) / 6.0;
    }
    if (x < 2.0) {
        return (-7.0 / 3.0 * x * x * x + 12.0 * x * x - 20.0 * x + 32.0 / 3.0) / 6.0;
    }
    return 0.0;
}

void main() {
    float src_dim = dot(u_src_size, u_axis);
    float dst_dim = dot(u_dst_size, u_axis);
    float scale = max(src_dim / dst_dim, 1.0);
    float src_pos = dot(v_uv * u_src_size, u_axis) - 0.5;
    float base = floor(src_pos);
    vec2 ortho = vec2(1.0) - u_axis;
    vec2 base_uv = v_uv * ortho;

    vec4 sum = vec4(0.0);
    float w_sum = 0.0;
    for (int i = -3; i <= 4; i++) {
        float sample_pos = clamp(base + float(i) + 0.5, 0.5, src_dim - 0.5);
        vec2 uv = base_uv + u_axis * (sample_pos / src_dim);
        float d = abs((base + float(i) - src_pos) / scale);
        float w = downsample_kernel(u_filter, d);
        sum += texture2D(u_tex, uv) * w;
        w_sum += w;
    }

    vec4 col = sum / max(w_sum, 1e-5);
    if (u_encode_tf != 0) {
        col.rgb = encode_tf(DST_TF, max(col.rgb, vec3(0.0)));
        col.a = clamp(col.a, 0.0, 1.0);
    }
    gl_FragColor = col;
}
