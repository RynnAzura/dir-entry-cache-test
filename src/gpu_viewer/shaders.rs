fn with_glsl_header(is_gles: bool, body: &str) -> String {
    if is_gles {
        format!("#version 300 es\nprecision highp float;\nprecision highp int;\n{body}")
    } else {
        format!("#version 330 core\n{body}")
    }
}

pub(super) fn viewer_vs_src(is_gles: bool) -> String {
    with_glsl_header(is_gles, VIEWER_VS_BODY)
}

pub(super) fn viewer_fs_src(is_gles: bool) -> String {
    with_glsl_header(is_gles, VIEWER_FS_BODY)
}

const VIEWER_VS_BODY: &str = r#"
void main() {
    const vec2 POS[3] = vec2[3](
        vec2(-1.0, -1.0),
        vec2( 3.0, -1.0),
        vec2(-1.0,  3.0)
    );
    gl_Position = vec4(POS[gl_VertexID], 0.0, 1.0);
}
"#;

const VIEWER_FS_BODY: &str = r#"
out vec4 frag_color;

uniform vec4 u_center_inv;   // (center_x, center_y, inv_scaled_w, inv_scaled_h)
uniform vec4 u_img_scale;    // (tex_w, tex_h, eff_scale, mip_lod)
uniform vec4 u_xform;        // (total_rot, flip_x, has_image, 0.0)
uniform vec4 u_bg_srgb;      // (r_srgb, g_srgb, b_srgb, 1.0)
uniform sampler2D u_img_tex;

vec3 srgb_to_linear(vec3 srgb) {
    vec3 x = clamp(srgb, vec3(0.0), vec3(1.0));
    vec3 lo = x / 12.92;
    vec3 hi = pow((x + vec3(0.055)) / 1.055, vec3(2.4));
    return mix(hi, lo, vec3(lessThanEqual(x, vec3(0.04045))));
}

vec3 linear_to_srgb(vec3 rgb) {
    vec3 x = clamp(rgb, vec3(0.0), vec3(1.0));
    vec3 lo = x * 12.92;
    vec3 hi = 1.055 * pow(max(x, vec3(0.0031308)), vec3(1.0 / 2.4)) - vec3(0.055);
    return mix(hi, lo, vec3(lessThanEqual(x, vec3(0.0031308))));
}

vec2 rotate_uv(vec2 uv, int r) {
    if (r == 1) {
        return vec2(uv.y, 1.0 - uv.x);
    } else if (r == 2) {
        return vec2(1.0 - uv.x, 1.0 - uv.y);
    } else if (r == 3) {
        return vec2(1.0 - uv.y, uv.x);
    }
    return uv;
}

// Catmull-Rom optimizado de 5 muestras bilineales
vec4 sample_bicubic(vec2 uv, vec2 tex_size) {
    vec2 inv_size = vec2(1.0) / tex_size;
    vec2 pos = uv * tex_size;
    vec2 center = floor(pos - vec2(0.5)) + vec2(0.5);
    vec2 f = pos - center;
    vec2 f2 = f * f;
    vec2 f3 = f2 * f;

    vec2 w0 = f * (-0.5) + f2 - f3 * 0.5;
    vec2 w1 = vec2(1.0) - f2 * 2.5 + f3 * 1.5;
    vec2 w2 = f * 0.5 + f2 * 2.0 - f3 * 1.5;
    vec2 w3 = -f2 * 0.5 + f3 * 0.5;

    vec2 w12 = w1 + w2;
    vec2 offset12 = w2 / max(w12, vec2(1e-5));

    vec2 tc0 = (center - vec2(1.0)) * inv_size;
    vec2 tc12 = (center + offset12) * inv_size;
    vec2 tc3 = (center + vec2(2.0)) * inv_size;

    vec4 s0 = textureLod(u_img_tex, vec2(tc12.x, tc0.y), 0.0);
    vec4 s1 = textureLod(u_img_tex, vec2(tc0.x, tc12.y), 0.0);
    vec4 s2 = textureLod(u_img_tex, vec2(tc12.x, tc12.y), 0.0);
    vec4 s3 = textureLod(u_img_tex, vec2(tc3.x, tc12.y), 0.0);
    vec4 s4 = textureLod(u_img_tex, vec2(tc12.x, tc3.y), 0.0);

    float wt0 = w12.x * w0.y;
    float wt1 = w0.x * w12.y;
    float wt2 = w12.x * w12.y;
    float wt3 = w3.x * w12.y;
    float wt4 = w12.x * w3.y;
    float sum_w = wt0 + wt1 + wt2 + wt3 + wt4;

    return clamp(
        (s0 * wt0 + s1 * wt1 + s2 * wt2 + s3 * wt3 + s4 * wt4) / max(sum_w, 1e-5),
        vec4(0.0),
        vec4(1.0)
    );
}

void main() {
    if (u_xform.z < 0.5) {
        frag_color = u_bg_srgb;
        return;
    }

    vec2 uv_oriented = (gl_FragCoord.xy - u_center_inv.xy) * u_center_inv.zw + vec2(0.5, 0.5);
    if (uv_oriented.x < 0.0 || uv_oriented.x > 1.0 || uv_oriented.y < 0.0 || uv_oriented.y > 1.0) {
        frag_color = u_bg_srgb;
        return;
    }

    vec2 uv = uv_oriented;
    if (u_xform.y > 0.5) {
        uv.x = 1.0 - uv.x;
    }
    int total_rot = int(round(u_xform.x)) & 3;
    if (total_rot != 0) {
        uv = rotate_uv(uv, total_rot);
    }

    vec2 tex_size = u_img_scale.xy;
    float eff_scale = u_img_scale.z;
    vec4 color;

    if (eff_scale >= 4.0 || abs(eff_scale - 1.0) < 0.001) {
        ivec2 px = clamp(
            ivec2(floor(uv * tex_size)),
            ivec2(0, 0),
            ivec2(int(tex_size.x) - 1, int(tex_size.y) - 1)
        );
        color = texelFetch(u_img_tex, px, 0);
    } else if (eff_scale < 0.999) {
        color = textureLod(u_img_tex, uv, u_img_scale.w);
    } else {
        color = sample_bicubic(uv, tex_size);
    }

    // Textura premultiplicada en espacio sRGB -> lineal para componer sin halos oscuros
    vec3 out_rgb = srgb_to_linear(color.rgb);
    if (color.a < 0.999) {
        ivec2 tile = ivec2(floor(gl_FragCoord.xy / 12.0));
        int parity = (tile.x + tile.y) & 1;
        vec3 checker = (parity == 0) ? vec3(0.048, 0.048, 0.056) : vec3(0.025, 0.025, 0.030);
        out_rgb = clamp(out_rgb + checker * (1.0 - color.a), vec3(0.0), vec3(1.0));
    }

    frag_color = vec4(linear_to_srgb(out_rgb), 1.0);
}
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glsl_headers_switch_between_desktop_and_gles() {
        assert!(viewer_vs_src(false).starts_with("#version 330 core\n"));
        assert!(viewer_fs_src(false).starts_with("#version 330 core\n"));
        assert!(viewer_vs_src(true).starts_with("#version 300 es\nprecision highp float;"));
        assert!(viewer_fs_src(true).starts_with("#version 300 es\nprecision highp float;"));
    }
}
