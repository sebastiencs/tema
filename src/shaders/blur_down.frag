precision highp float;
uniform sampler2D u_texture;
uniform vec2 u_halfpixel;
uniform float u_offset;
varying vec2 v_texcoord;

void main() {
    vec2 o = u_halfpixel * u_offset;
    vec4 sum = texture2D(u_texture, v_texcoord) * 4.0;
    sum += texture2D(u_texture, v_texcoord - o);
    sum += texture2D(u_texture, v_texcoord + o);
    sum += texture2D(u_texture, v_texcoord + vec2(o.x, -o.y));
    sum += texture2D(u_texture, v_texcoord - vec2(o.x, -o.y));
    gl_FragColor = sum * 0.125;
}
