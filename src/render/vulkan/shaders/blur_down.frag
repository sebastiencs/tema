#version 450
layout(location = 0) in vec2 v_texcoord;
layout(location = 0) out vec4 out_color;
layout(set = 0, binding = 0) uniform sampler2D u_texture;
layout(set = 0, binding = 1, std140) uniform Blur {
    vec4 transform_c0;
    vec4 transform_c1;
    vec4 transform_c2;
    vec4 tex_c0;
    vec4 tex_c1;
    vec4 tex_c2;
    vec2 item_size;
    vec2 halfpixel;
    float offset;
    float _pad0;
    float _pad1;
    float _pad2;
} draw;
void main() {
    vec2 o = draw.halfpixel * draw.offset;
    vec4 sum = texture(u_texture, v_texcoord) * 4.0;
    sum += texture(u_texture, v_texcoord - o);
    sum += texture(u_texture, v_texcoord + o);
    sum += texture(u_texture, v_texcoord + vec2(o.x, -o.y));
    sum += texture(u_texture, v_texcoord - vec2(o.x, -o.y));
    out_color = sum * 0.125;
}
