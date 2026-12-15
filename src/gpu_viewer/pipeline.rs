use glow::HasContext;
use std::borrow::Cow;
use std::num::NonZeroU32;
use std::sync::{Arc, Mutex, OnceLock};

use super::decode::DecodedGpuImage;
use super::shaders::{viewer_fs_src, viewer_vs_src};

/// Guarda y restaura el estado de OpenGL alrededor de nuestros pases de dibujo/subida
/// para no interferir con la caché de estado de FemtoVG.
pub(crate) struct GlStateGuard<'a> {
    gl: &'a glow::Context,
    draw_fbo: Option<glow::Framebuffer>,
    read_fbo: Option<glow::Framebuffer>,
    viewport: [i32; 4],
    scissor_enabled: bool,
    blend_enabled: bool,
    depth_enabled: bool,
    cull_enabled: bool,
    active_texture: u32,
    bound_tex_2d: Option<glow::Texture>,
    program: Option<glow::Program>,
    vao: Option<glow::VertexArray>,
    unpack_alignment: i32,
    unpack_row_length: i32,
    unpack_skip_rows: i32,
    unpack_skip_pixels: i32,
}

impl<'a> GlStateGuard<'a> {
    pub(crate) fn capture(gl: &'a glow::Context) -> Self {
        unsafe {
            let draw_fbo =
                NonZeroU32::new(gl.get_parameter_i32(glow::DRAW_FRAMEBUFFER_BINDING) as u32)
                    .map(glow::NativeFramebuffer);
            let read_fbo =
                NonZeroU32::new(gl.get_parameter_i32(glow::READ_FRAMEBUFFER_BINDING) as u32)
                    .map(glow::NativeFramebuffer);
            let mut viewport = [0i32; 4];
            gl.get_parameter_i32_slice(glow::VIEWPORT, &mut viewport);
            let scissor_enabled = gl.is_enabled(glow::SCISSOR_TEST);
            let blend_enabled = gl.is_enabled(glow::BLEND);
            let depth_enabled = gl.is_enabled(glow::DEPTH_TEST);
            let cull_enabled = gl.is_enabled(glow::CULL_FACE);
            let active_texture = gl.get_parameter_i32(glow::ACTIVE_TEXTURE) as u32;
            let bound_tex_2d =
                NonZeroU32::new(gl.get_parameter_i32(glow::TEXTURE_BINDING_2D) as u32)
                    .map(glow::NativeTexture);
            let program = NonZeroU32::new(gl.get_parameter_i32(glow::CURRENT_PROGRAM) as u32)
                .map(glow::NativeProgram);
            let vao = NonZeroU32::new(gl.get_parameter_i32(glow::VERTEX_ARRAY_BINDING) as u32)
                .map(glow::NativeVertexArray);
            let unpack_alignment = gl.get_parameter_i32(glow::UNPACK_ALIGNMENT);
            let unpack_row_length = gl.get_parameter_i32(glow::UNPACK_ROW_LENGTH);
            let unpack_skip_rows = gl.get_parameter_i32(glow::UNPACK_SKIP_ROWS);
            let unpack_skip_pixels = gl.get_parameter_i32(glow::UNPACK_SKIP_PIXELS);

            Self {
                gl,
                draw_fbo,
                read_fbo,
                viewport,
                scissor_enabled,
                blend_enabled,
                depth_enabled,
                cull_enabled,
                active_texture,
                bound_tex_2d,
                program,
                vao,
                unpack_alignment,
                unpack_row_length,
                unpack_skip_rows,
                unpack_skip_pixels,
            }
        }
    }
}

impl Drop for GlStateGuard<'_> {
    fn drop(&mut self) {
        unsafe {
            self.gl
                .bind_framebuffer(glow::DRAW_FRAMEBUFFER, self.draw_fbo);
            self.gl
                .bind_framebuffer(glow::READ_FRAMEBUFFER, self.read_fbo);
            self.gl.viewport(
                self.viewport[0],
                self.viewport[1],
                self.viewport[2],
                self.viewport[3],
            );
            if self.scissor_enabled {
                self.gl.enable(glow::SCISSOR_TEST);
            } else {
                self.gl.disable(glow::SCISSOR_TEST);
            }
            if self.blend_enabled {
                self.gl.enable(glow::BLEND);
            } else {
                self.gl.disable(glow::BLEND);
            }
            if self.depth_enabled {
                self.gl.enable(glow::DEPTH_TEST);
            } else {
                self.gl.disable(glow::DEPTH_TEST);
            }
            if self.cull_enabled {
                self.gl.enable(glow::CULL_FACE);
            } else {
                self.gl.disable(glow::CULL_FACE);
            }
            self.gl.active_texture(self.active_texture);
            self.gl.bind_texture(glow::TEXTURE_2D, self.bound_tex_2d);
            self.gl.use_program(self.program);
            self.gl.bind_vertex_array(self.vao);
            self.gl
                .pixel_store_i32(glow::UNPACK_ALIGNMENT, self.unpack_alignment);
            self.gl
                .pixel_store_i32(glow::UNPACK_ROW_LENGTH, self.unpack_row_length);
            self.gl
                .pixel_store_i32(glow::UNPACK_SKIP_ROWS, self.unpack_skip_rows);
            self.gl
                .pixel_store_i32(glow::UNPACK_SKIP_PIXELS, self.unpack_skip_pixels);
        }
    }
}

/// Propietario con borrado diferido: al soltar la última referencia desde cualquier hilo,
/// encola la textura para ser destruida con el contexto OpenGL activo.
pub(super) struct GlTexGuard {
    pub(super) texture: glow::Texture,
    device_gen: u64,
    pending_deletes: Arc<Mutex<Vec<(u64, glow::Texture)>>>,
}

impl Drop for GlTexGuard {
    fn drop(&mut self) {
        if let Ok(mut q) = self.pending_deletes.lock() {
            q.push((self.device_gen, self.texture));
        }
    }
}

#[derive(Clone)]
pub struct GpuTexEntry {
    pub(super) tex: Arc<GlTexGuard>,
    pub(super) device_gen: u64,
    pub tex_width: u32,
    pub tex_height: u32,
    pub exif_rot: i32,
    pub mip_levels: u32,
    pub bytes: usize,
}

impl GpuTexEntry {
    pub fn upright_dims(&self) -> (u32, u32) {
        if (self.exif_rot & 1) == 1 {
            (self.tex_height, self.tex_width)
        } else {
            (self.tex_width, self.tex_height)
        }
    }
}

pub(super) struct RenderTarget {
    pub(super) fbo: glow::Framebuffer,
    pub(super) texture: glow::Texture,
}

impl RenderTarget {
    pub(super) fn destroy(&self, gl: &glow::Context) {
        unsafe {
            gl.delete_framebuffer(self.fbo);
            gl.delete_texture(self.texture);
        }
    }
}

pub(super) struct ViewerUniformLocs {
    pub(super) center_inv: Option<glow::UniformLocation>,
    pub(super) img_scale: Option<glow::UniformLocation>,
    pub(super) xform: Option<glow::UniformLocation>,
    pub(super) bg_srgb: Option<glow::UniformLocation>,
    pub(super) img_tex: Option<glow::UniformLocation>,
}

pub struct GpuCore {
    pub(super) gl: glow::Context,
    pub(super) device_gen: u64,
    pub(super) viewer_program: glow::Program,
    pub(super) viewer_locs: ViewerUniformLocs,
    pub(super) vao: glow::VertexArray,
    pub(super) dummy_tex: glow::Texture,
    pub(super) pending_deletes: Arc<Mutex<Vec<(u64, glow::Texture)>>>,
    pub max_texture_dim: u32,
}

impl GpuCore {
    /// Destruye las texturas encoladas por `GlTexGuard::drop` mientras el contexto GL está activo.
    pub(super) fn flush_deleted_textures(&self) {
        let doomed: Vec<(u64, glow::Texture)> = match self.pending_deletes.lock() {
            Ok(mut q) => std::mem::take(&mut *q),
            Err(_) => return,
        };
        if doomed.is_empty() {
            return;
        }
        unsafe {
            for (gen_id, tex) in doomed {
                if gen_id == self.device_gen {
                    self.gl.delete_texture(tex);
                }
            }
        }
    }

    /// Libera todos los objetos OpenGL del motor durante `RenderingTeardown`.
    pub(super) fn destroy(&self) {
        self.flush_deleted_textures();
        unsafe {
            self.gl.delete_program(self.viewer_program);
            self.gl.delete_vertex_array(self.vao);
            self.gl.delete_texture(self.dummy_tex);
        }
    }
}

#[inline]
pub(super) fn linear_to_srgb_f32(c: f32) -> f32 {
    let x = c.clamp(0.0, 1.0);
    if x <= 0.0031308 {
        x * 12.92
    } else {
        1.055 * x.powf(1.0 / 2.4) - 0.055
    }
}

fn srgb_to_linear_lut() -> &'static [f32; 256] {
    static LUT: OnceLock<[f32; 256]> = OnceLock::new();
    LUT.get_or_init(|| {
        let mut lut = [0.0f32; 256];
        for (i, slot) in lut.iter_mut().enumerate() {
            let s = i as f32 / 255.0;
            *slot = if s <= 0.04045 {
                s / 12.92
            } else {
                ((s + 0.055) / 1.055).powf(2.4)
            };
        }
        lut
    })
}

/// Premultiplica RGB por alfa en espacio lineal para texturas sRGB.
/// Cero asignaciones y cero copias para imágenes opacas (JPEG, BMP, PNG sin alfa).
pub(super) fn premultiply_srgb_rgba<'a>(rgba: &'a [u8]) -> Cow<'a, [u8]> {
    let (pixels, _) = rgba.as_chunks::<4>();
    if !pixels.iter().any(|px| px[3] < 255) {
        return Cow::Borrowed(rgba);
    }
    let lut = srgb_to_linear_lut();
    let mut out = Vec::with_capacity(rgba.len());
    for px in pixels {
        let a = px[3];
        if a == 255 {
            out.extend_from_slice(px);
        } else if a == 0 {
            out.extend_from_slice(&[0, 0, 0, 0]);
        } else {
            let af = a as f32 / 255.0;
            let r = (linear_to_srgb_f32(lut[px[0] as usize] * af) * 255.0).round() as u8;
            let g = (linear_to_srgb_f32(lut[px[1] as usize] * af) * 255.0).round() as u8;
            let b = (linear_to_srgb_f32(lut[px[2] as usize] * af) * 255.0).round() as u8;
            out.extend_from_slice(&[r, g, b, a]);
        }
    }
    Cow::Owned(out)
}

/// Revierte la premultiplicación sRGB a straight alpha (usado solo al copiar un GIF con alfa).
pub(super) fn unpremultiply_srgb_rgba(rgba: &[u8]) -> Vec<u8> {
    let (pixels, _) = rgba.as_chunks::<4>();
    let lut = srgb_to_linear_lut();
    let mut out = Vec::with_capacity(rgba.len());
    for px in pixels {
        let a = px[3];
        if a == 255 {
            out.extend_from_slice(px);
        } else if a == 0 {
            out.extend_from_slice(&[0, 0, 0, 0]);
        } else {
            let af = a as f32 / 255.0;
            let r = (linear_to_srgb_f32((lut[px[0] as usize] / af).min(1.0)) * 255.0).round() as u8;
            let g = (linear_to_srgb_f32((lut[px[1] as usize] / af).min(1.0)) * 255.0).round() as u8;
            let b = (linear_to_srgb_f32((lut[px[2] as usize] / af).min(1.0)) * 255.0).round() as u8;
            out.extend_from_slice(&[r, g, b, a]);
        }
    }
    out
}

fn compile_program(
    gl: &glow::Context,
    vs_source: &str,
    fs_source: &str,
    label: &str,
) -> Result<glow::Program, String> {
    unsafe {
        let program = gl
            .create_program()
            .map_err(|e| format!("glCreateProgram({label}) falló: {e}"))?;

        let compile_stage =
            |stage: u32, src: &str, stage_name: &str| -> Result<glow::Shader, String> {
                let shader = gl
                    .create_shader(stage)
                    .map_err(|e| format!("glCreateShader({label}/{stage_name}) falló: {e}"))?;
                gl.shader_source(shader, src);
                gl.compile_shader(shader);
                if !gl.get_shader_compile_status(shader) {
                    let log = gl.get_shader_info_log(shader);
                    gl.delete_shader(shader);
                    return Err(format!(
                        "Error compilando shader {label}/{stage_name}: {log}"
                    ));
                }
                Ok(shader)
            };

        let vs = match compile_stage(glow::VERTEX_SHADER, vs_source, "vs") {
            Ok(s) => s,
            Err(e) => {
                gl.delete_program(program);
                return Err(e);
            }
        };
        let fs = match compile_stage(glow::FRAGMENT_SHADER, fs_source, "fs") {
            Ok(s) => s,
            Err(e) => {
                gl.delete_shader(vs);
                gl.delete_program(program);
                return Err(e);
            }
        };

        gl.attach_shader(program, vs);
        gl.attach_shader(program, fs);
        gl.link_program(program);
        gl.detach_shader(program, vs);
        gl.detach_shader(program, fs);
        gl.delete_shader(vs);
        gl.delete_shader(fs);

        if !gl.get_program_link_status(program) {
            let log = gl.get_program_info_log(program);
            gl.delete_program(program);
            return Err(format!("Error enlazando programa {label}: {log}"));
        }

        Ok(program)
    }
}

pub(super) fn create_render_target(
    gl: &glow::Context,
    width: u32,
    height: u32,
) -> Result<RenderTarget, String> {
    let _guard = GlStateGuard::capture(gl);
    unsafe {
        let texture = gl
            .create_texture()
            .map_err(|e| format!("glGenTextures(rt) falló: {e}"))?;
        gl.bind_texture(glow::TEXTURE_2D, Some(texture));
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_MIN_FILTER,
            glow::LINEAR as i32,
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_MAG_FILTER,
            glow::LINEAR as i32,
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_WRAP_S,
            glow::CLAMP_TO_EDGE as i32,
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_WRAP_T,
            glow::CLAMP_TO_EDGE as i32,
        );
        gl.tex_image_2d(
            glow::TEXTURE_2D,
            0,
            glow::RGBA8 as i32,
            width as i32,
            height as i32,
            0,
            glow::RGBA,
            glow::UNSIGNED_BYTE,
            glow::PixelUnpackData::Slice(None),
        );

        let fbo = match gl.create_framebuffer() {
            Ok(f) => f,
            Err(e) => {
                gl.delete_texture(texture);
                return Err(format!("glGenFramebuffers(rt) falló: {e}"));
            }
        };
        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(fbo));
        gl.framebuffer_texture_2d(
            glow::FRAMEBUFFER,
            glow::COLOR_ATTACHMENT0,
            glow::TEXTURE_2D,
            Some(texture),
            0,
        );
        let status = gl.check_framebuffer_status(glow::FRAMEBUFFER);
        if status != glow::FRAMEBUFFER_COMPLETE {
            gl.delete_framebuffer(fbo);
            gl.delete_texture(texture);
            return Err(format!("FBO del visor incompleto (0x{status:x})."));
        }

        Ok(RenderTarget { fbo, texture })
    }
}

pub(super) fn build_core(gl: glow::Context, device_gen: u64) -> Result<Arc<GpuCore>, String> {
    let _guard = GlStateGuard::capture(&gl);
    let is_gles = gl.version().is_embedded;
    let raw_max = unsafe { gl.get_parameter_i32(glow::MAX_TEXTURE_SIZE) };
    let max_texture_dim = (raw_max.max(2048) as u32).clamp(2048, 16384);

    let viewer_program = compile_program(
        &gl,
        &viewer_vs_src(is_gles),
        &viewer_fs_src(is_gles),
        "viewer",
    )?;

    let vao = match unsafe { gl.create_vertex_array() } {
        Ok(v) => v,
        Err(e) => {
            unsafe { gl.delete_program(viewer_program) };
            return Err(format!("glGenVertexArrays falló: {e}"));
        }
    };

    let dummy_tex = match unsafe { gl.create_texture() } {
        Ok(t) => t,
        Err(e) => {
            unsafe {
                gl.delete_vertex_array(vao);
                gl.delete_program(viewer_program);
            }
            return Err(format!("glGenTextures(dummy) falló: {e}"));
        }
    };

    let viewer_locs = unsafe {
        gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 4);
        gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH, 0);
        gl.pixel_store_i32(glow::UNPACK_SKIP_ROWS, 0);
        gl.pixel_store_i32(glow::UNPACK_SKIP_PIXELS, 0);
        gl.bind_texture(glow::TEXTURE_2D, Some(dummy_tex));
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_MIN_FILTER,
            glow::NEAREST as i32,
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_MAG_FILTER,
            glow::NEAREST as i32,
        );
        let zero = [0u8; 4];
        gl.tex_image_2d(
            glow::TEXTURE_2D,
            0,
            glow::RGBA8 as i32,
            1,
            1,
            0,
            glow::RGBA,
            glow::UNSIGNED_BYTE,
            glow::PixelUnpackData::Slice(Some(&zero)),
        );

        ViewerUniformLocs {
            center_inv: gl.get_uniform_location(viewer_program, "u_center_inv"),
            img_scale: gl.get_uniform_location(viewer_program, "u_img_scale"),
            xform: gl.get_uniform_location(viewer_program, "u_xform"),
            bg_srgb: gl.get_uniform_location(viewer_program, "u_bg_srgb"),
            img_tex: gl.get_uniform_location(viewer_program, "u_img_tex"),
        }
    };

    drop(_guard);

    Ok(Arc::new(GpuCore {
        gl,
        device_gen,
        viewer_program,
        viewer_locs,
        vao,
        dummy_tex,
        pending_deletes: Arc::new(Mutex::new(Vec::new())),
        max_texture_dim,
    }))
}

pub(super) fn upload_rgba_slice_internal(
    core: &GpuCore,
    width: u32,
    height: u32,
    exif_rot: i32,
    rgba: &[u8],
    enable_mipmaps: bool,
    already_premultiplied: bool,
) -> Result<GpuTexEntry, String> {
    if width == 0 || height == 0 {
        return Err("Textura GPU con dimensiones nulas.".to_string());
    }
    if width > core.max_texture_dim || height > core.max_texture_dim {
        return Err(format!(
            "Imagen excede el límite de textura GPU ({}px).",
            core.max_texture_dim
        ));
    }
    let expected_len = (width as usize)
        .checked_mul(height as usize)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| "Desbordamiento de tamaño en buffer RGBA.".to_string())?;
    if rgba.len() != expected_len {
        return Err("Tamaño de buffer RGBA inconsistente con sus dimensiones.".to_string());
    }

    let max_side = width.max(height).max(1);
    let use_mipmaps = enable_mipmaps && max_side >= 256;
    let mip_levels = if use_mipmaps {
        32 - max_side.leading_zeros()
    } else {
        1
    };

    let upload_data = if already_premultiplied {
        Cow::Borrowed(rgba)
    } else {
        premultiply_srgb_rgba(rgba)
    };

    let gl = &core.gl;
    let _guard = GlStateGuard::capture(gl);
    let texture = unsafe {
        let tex = gl
            .create_texture()
            .map_err(|e| format!("glGenTextures(photo) falló: {e}"))?;
        gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 4);
        gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH, 0);
        gl.pixel_store_i32(glow::UNPACK_SKIP_ROWS, 0);
        gl.pixel_store_i32(glow::UNPACK_SKIP_PIXELS, 0);

        gl.active_texture(glow::TEXTURE0);
        gl.bind_texture(glow::TEXTURE_2D, Some(tex));
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_WRAP_S,
            glow::CLAMP_TO_EDGE as i32,
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_WRAP_T,
            glow::CLAMP_TO_EDGE as i32,
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_MAG_FILTER,
            glow::LINEAR as i32,
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_MIN_FILTER,
            if use_mipmaps {
                glow::LINEAR_MIPMAP_LINEAR as i32
            } else {
                glow::LINEAR as i32
            },
        );
        gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_BASE_LEVEL, 0);
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_MAX_LEVEL,
            if use_mipmaps { 1000 } else { 0 },
        );

        gl.tex_image_2d(
            glow::TEXTURE_2D,
            0,
            glow::RGBA8 as i32,
            width as i32,
            height as i32,
            0,
            glow::RGBA,
            glow::UNSIGNED_BYTE,
            glow::PixelUnpackData::Slice(Some(upload_data.as_ref())),
        );

        if use_mipmaps {
            gl.generate_mipmap(glow::TEXTURE_2D);
        }
        tex
    };

    let vram_bytes = if use_mipmaps {
        rgba.len().saturating_mul(4) / 3
    } else {
        rgba.len()
    };

    Ok(GpuTexEntry {
        tex: Arc::new(GlTexGuard {
            texture,
            device_gen: core.device_gen,
            pending_deletes: core.pending_deletes.clone(),
        }),
        device_gen: core.device_gen,
        tex_width: width,
        tex_height: height,
        exif_rot,
        mip_levels,
        bytes: vram_bytes,
    })
}

pub(super) fn update_texture_in_place(core: &GpuCore, entry: &GpuTexEntry, rgba: &[u8]) {
    let gl = &core.gl;
    let _guard = GlStateGuard::capture(gl);
    unsafe {
        gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 4);
        gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH, 0);
        gl.pixel_store_i32(glow::UNPACK_SKIP_ROWS, 0);
        gl.pixel_store_i32(glow::UNPACK_SKIP_PIXELS, 0);
        gl.active_texture(glow::TEXTURE0);
        gl.bind_texture(glow::TEXTURE_2D, Some(entry.tex.texture));
        gl.tex_sub_image_2d(
            glow::TEXTURE_2D,
            0,
            0,
            0,
            entry.tex_width as i32,
            entry.tex_height as i32,
            glow::RGBA,
            glow::UNSIGNED_BYTE,
            glow::PixelUnpackData::Slice(Some(rgba)),
        );
    }
}

pub(super) fn upload_decoded_to_gpu_gl(
    core: &GpuCore,
    decoded: &DecodedGpuImage,
) -> Result<GpuTexEntry, String> {
    upload_rgba_slice_internal(
        core,
        decoded.width,
        decoded.height,
        decoded.exif_rot,
        &decoded.rgba,
        true,
        decoded.premultiplied,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn premultiply_srgb_rgba_borrows_opaque_and_zeros_transparent_rgb() {
        let opaque = [200u8, 100, 50, 255, 10, 20, 30, 255];
        assert!(matches!(premultiply_srgb_rgba(&opaque), Cow::Borrowed(_)));

        let trans = [255u8, 255, 255, 0, 255, 255, 255, 128];
        let out = premultiply_srgb_rgba(&trans);
        assert!(matches!(out, Cow::Owned(_)));
        assert_eq!(&out[0..4], &[0, 0, 0, 0]);
        assert!(out[4] >= 184 && out[4] <= 192);
        assert_eq!(out[7], 128);

        let restored = unpremultiply_srgb_rgba(&out);
        assert_eq!(&restored[0..4], &[0, 0, 0, 0]);
        assert!(restored[4] >= 253);
        assert!(restored[5] >= 253);
        assert!(restored[6] >= 253);
        assert_eq!(restored[7], 128);
    }
}
