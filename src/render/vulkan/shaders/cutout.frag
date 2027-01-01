#version 450
#include "rounded_rect.glsl"
layout(std140, set = 0, binding = 0) uniform Cutout {
    vec4 transform_c0;
    vec4 transform_c1;
    vec4 transform_c2;
    vec2 item_size;
    float outer_radius;
    float outer_power;
    vec4 outer_rect;
    float grow_under_border;
    float pad0;
    float pad1;
    float pad2;
} draw;
layout(location = 0) in vec2 v_local_position;
layout(location = 0) out vec4 out_color;

bool pointInRect(vec2 point, vec4 rect) {
    return point.x >= rect.x
        && point.y >= rect.y
        && point.x < rect.x + rect.z
        && point.y < rect.y + rect.w;
}

void main() {
    float coverage;
    if (draw.grow_under_border > 0.5) {
        coverage = pointInRect(v_local_position, draw.outer_rect)
            ? roundedRectCoverageGrown(
                v_local_position,
                draw.outer_rect,
                draw.outer_radius,
                draw.outer_power,
                1.0
            )
            : 0.0;
    } else {
        coverage = roundedRectCoverage(
            v_local_position,
            draw.outer_rect,
            draw.outer_radius,
            draw.outer_power
        );
    }
    if (coverage <= 0.0) {
        discard;
    }
    out_color = vec4(0.0, 0.0, 0.0, coverage);
}
