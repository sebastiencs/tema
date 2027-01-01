precision highp float;
uniform sampler2D u_texture;
uniform vec2 u_halfpixel;
uniform float u_offset;
varying vec2 v_texcoord;

void main() {
    vec2 o = u_halfpixel * u_offset;
    vec4 sum = texture2D(u_texture, v_texcoord + vec2(-o.x * 2.0, 0.0));
    sum += texture2D(u_texture, v_texcoord + vec2(-o.x, o.y)) * 2.0;
    sum += texture2D(u_texture, v_texcoord + vec2(0.0, o.y * 2.0));
    sum += texture2D(u_texture, v_texcoord + vec2(o.x, o.y)) * 2.0;
    sum += texture2D(u_texture, v_texcoord + vec2(o.x * 2.0, 0.0));
    sum += texture2D(u_texture, v_texcoord + vec2(o.x, -o.y)) * 2.0;
    sum += texture2D(u_texture, v_texcoord + vec2(0.0, -o.y * 2.0));
    sum += texture2D(u_texture, v_texcoord + vec2(-o.x, -o.y)) * 2.0;
    gl_FragColor = sum / 12.0;
}
