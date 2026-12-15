mod decode;
mod pipeline;
mod shaders;

pub use decode::{
    AnimatedGif, DecodedGpuImage, GifDecodeOutcome, copy_image_file_to_clipboard,
    copy_rgba_to_clipboard, decode_animated_gif_progressive, decode_image_for_gpu,
};
pub(crate) use pipeline::GlStateGuard;
pub use pipeline::GpuTexEntry;

use crate::cache::LruCache;
use crate::media_decode::is_gif_path;
use glow::HasContext;
use pipeline::{
    GpuCore, RenderTarget, build_core, create_render_target, linear_to_srgb_f32,
    update_texture_in_place, upload_decoded_to_gpu_gl, upload_rgba_slice_internal,
};
use slint::{BorrowedOpenGLTextureBuilder, BorrowedOpenGLTextureOrigin, Image as SlintImage};
use std::collections::HashSet;
use std::ffi::{CStr, c_void};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

const MAX_VRAM_CACHE_ITEMS: usize = 6;
const MAX_VRAM_CACHE_BYTES: usize = 260 * 1024 * 1024;
const MAX_PREFETCH_RAM_ITEMS: usize = 4;
const MAX_PREFETCH_RAM_BYTES: usize = 180 * 1024 * 1024;

#[derive(Clone, Copy)]
pub struct GpuViewParams {
    pub zoom: f32,
    pub pan_x: f32,
    pub pan_y: f32,
    pub rotation: i32,
    pub flip_x: bool,
    pub inset_right: f32,
}

impl Default for GpuViewParams {
    fn default() -> Self {
        Self {
            zoom: 1.0,
            pan_x: 0.0,
            pan_y: 0.0,
            rotation: 0,
            flip_x: false,
            inset_right: 0.0,
        }
    }
}

struct GpuTexCache {
    inner: LruCache<String, GpuTexEntry>,
}

impl GpuTexCache {
    fn new() -> Self {
        Self {
            inner: LruCache::with_limits(
                MAX_VRAM_CACHE_ITEMS,
                MAX_VRAM_CACHE_BYTES,
                MAX_VRAM_CACHE_BYTES,
            ),
        }
    }

    fn get(&mut self, key: &str) -> Option<GpuTexEntry> {
        self.inner.get_cloned(key)
    }

    fn contains(&self, key: &str) -> bool {
        self.inner.contains_key(key)
    }

    fn insert(&mut self, key: String, entry: GpuTexEntry) {
        let len = entry.bytes;
        self.inner.insert_weighted(key, entry, len);
    }

    fn clear(&mut self) {
        self.inner.clear();
    }
}

enum PendingUpload {
    Decoded {
        cache_key: Option<String>,
        decoded: Arc<DecodedGpuImage>,
    },
    PreviewRgba {
        width: u32,
        height: u32,
        rgba: Vec<u8>,
    },
    GifFrame {
        anim: Arc<AnimatedGif>,
        frame_idx: usize,
    },
}

struct ViewerRuntime {
    core: Option<Arc<GpuCore>>,
    active: bool,
    targets: Option<([RenderTarget; 2], u32, u32)>,
    rt_idx: usize,
    current: Option<GpuTexEntry>,
    pending_upload: Option<PendingUpload>,
    pending_release_targets: bool,
    tex_cache: GpuTexCache,
    decoded_cache: LruCache<String, Arc<DecodedGpuImage>>,
    view: GpuViewParams,
    target_w: u32,
    target_h: u32,
    dirty: bool,
}

pub struct GpuViewerEngine {
    runtime: Arc<Mutex<ViewerRuntime>>,
    in_flight_prefetch: Arc<Mutex<HashSet<(u64, String)>>>,
    wanted_prefetch: Arc<Mutex<HashSet<String>>>,
    session_gen: Arc<AtomicU64>,
    device_gen: AtomicU64,
    gl_ready: AtomicBool,
    max_tex_dim: AtomicU32,
}

impl Default for GpuViewerEngine {
    fn default() -> Self {
        Self {
            runtime: Arc::new(Mutex::new(ViewerRuntime {
                core: None,
                active: false,
                targets: None,
                rt_idx: 0,
                current: None,
                pending_upload: None,
                pending_release_targets: false,
                tex_cache: GpuTexCache::new(),
                decoded_cache: LruCache::with_limits(
                    MAX_PREFETCH_RAM_ITEMS,
                    MAX_PREFETCH_RAM_BYTES,
                    MAX_PREFETCH_RAM_BYTES,
                ),
                view: GpuViewParams::default(),
                target_w: 0,
                target_h: 0,
                dirty: false,
            })),
            in_flight_prefetch: Arc::new(Mutex::new(HashSet::new())),
            wanted_prefetch: Arc::new(Mutex::new(HashSet::new())),
            session_gen: Arc::new(AtomicU64::new(0)),
            device_gen: AtomicU64::new(0),
            gl_ready: AtomicBool::new(false),
            max_tex_dim: AtomicU32::new(4096),
        }
    }
}

struct PrefetchGuard {
    set: Arc<Mutex<HashSet<(u64, String)>>>,
    key: (u64, String),
}

impl Drop for PrefetchGuard {
    fn drop(&mut self) {
        if let Ok(mut g) = self.set.lock() {
            g.remove(&self.key);
        }
    }
}

impl GpuViewerEngine {
    /// Inicializa shaders, VAO y FBOs dentro de `RenderingState::RenderingSetup`
    /// con el contexto OpenGL de Slint activo.
    pub fn attach_opengl(&self, get_proc_address: &dyn Fn(&CStr) -> *const c_void) {
        let gl = unsafe { glow::Context::from_loader_function_cstr(get_proc_address) };
        let next_dev_gen = self
            .device_gen
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1);
        match build_core(gl, next_dev_gen) {
            Ok(core) => {
                self.max_tex_dim
                    .store(core.max_texture_dim, Ordering::Release);
                if let Ok(mut rt) = self.runtime.lock() {
                    rt.targets = None;
                    rt.current = None;
                    rt.pending_upload = None;
                    rt.pending_release_targets = false;
                    rt.tex_cache.clear();
                    rt.core = Some(core);
                }
                self.gl_ready.store(true, Ordering::Release);
            }
            Err(err) => {
                eprintln!("[AzuraMedia] Error inicializando visor OpenGL: {err}");
                self.gl_ready.store(false, Ordering::Release);
            }
        }
    }

    /// Libera todos los objetos OpenGL dentro de `RenderingState::RenderingTeardown`
    /// mientras el contexto GL sigue activo.
    pub fn detach_opengl(&self) {
        self.gl_ready.store(false, Ordering::Release);
        self.device_gen.fetch_add(1, Ordering::AcqRel);
        self.session_gen.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut rt) = self.runtime.lock() {
            rt.active = false;
            rt.dirty = false;
            rt.pending_upload = None;
            rt.pending_release_targets = false;
            rt.current = None;
            rt.tex_cache.clear();
            rt.decoded_cache.clear();
            let targets = rt.targets.take();
            let core = rt.core.take();
            if let Some(core) = core {
                if let Some(([t0, t1], _, _)) = targets {
                    t0.destroy(&core.gl);
                    t1.destroy(&core.gl);
                }
                core.destroy();
            }
        }
        if let Ok(mut wanted) = self.wanted_prefetch.lock() {
            wanted.clear();
        }
    }

    pub fn is_ready(&self) -> bool {
        self.gl_ready.load(Ordering::Acquire)
    }

    pub fn max_texture_dim(&self) -> u32 {
        self.max_tex_dim.load(Ordering::Acquire)
    }

    pub fn set_active(&self, active: bool) {
        if let Ok(mut rt) = self.runtime.lock() {
            rt.active = active;
        }
    }

    /// Marca los render targets de imagen para liberación en el próximo `BeforeRendering`
    /// al cambiar a un video, conservando las cachés de vecinos por si el usuario regresa.
    pub fn release_stage_for_video(&self) {
        if let Ok(mut rt) = self.runtime.lock() {
            rt.current = None;
            rt.pending_upload = None;
            rt.pending_release_targets = true;
            rt.dirty = false;
            rt.view = GpuViewParams::default();
        }
    }

    pub fn try_get_cached_tex(&self, path: &str) -> Option<GpuTexEntry> {
        self.runtime.lock().ok()?.tex_cache.get(path)
    }

    pub fn try_take_prefetched_decoded(&self, path: &str) -> Option<Arc<DecodedGpuImage>> {
        self.runtime.lock().ok()?.decoded_cache.get_cloned(path)
    }

    pub fn set_current_tex(&self, entry: GpuTexEntry) {
        if let Ok(mut rt) = self.runtime.lock()
            && rt
                .core
                .as_ref()
                .is_some_and(|c| c.device_gen == entry.device_gen)
        {
            rt.active = true;
            rt.pending_upload = None;
            rt.current = Some(entry);
            rt.dirty = true;
        }
    }

    /// Encola una imagen ya decodificada en RAM para subirse a VRAM en `BeforeRendering`.
    pub fn set_pending_decoded(&self, cache_key: Option<String>, decoded: Arc<DecodedGpuImage>) {
        if let Ok(mut rt) = self.runtime.lock() {
            rt.active = true;
            rt.pending_upload = Some(PendingUpload::Decoded { cache_key, decoded });
            rt.dirty = true;
        }
    }

    /// Encola una miniatura de vista previa rápida sin generar mipmaps.
    pub fn set_pending_preview_rgba(&self, width: u32, height: u32, rgba: Vec<u8>) {
        if let Ok(mut rt) = self.runtime.lock() {
            rt.active = true;
            rt.pending_upload = Some(PendingUpload::PreviewRgba {
                width,
                height,
                rgba,
            });
            rt.dirty = true;
        }
    }

    /// Encola el fotograma `frame_idx` de un GIF animado (cero copias del buffer RGBA)
    /// para actualización in-place (`glTexSubImage2D`) en `BeforeRendering`.
    pub fn set_pending_gif_frame(&self, anim: Arc<AnimatedGif>, frame_idx: usize) {
        if let Ok(mut rt) = self.runtime.lock() {
            rt.active = true;
            rt.pending_upload = Some(PendingUpload::GifFrame { anim, frame_idx });
            rt.dirty = true;
        }
    }

    pub fn clear_current_tex(&self) {
        if let Ok(mut rt) = self.runtime.lock() {
            rt.current = None;
            rt.pending_upload = None;
            rt.dirty = false;
        }
    }

    pub fn set_view(&self, view: GpuViewParams) {
        if let Ok(mut rt) = self.runtime.lock() {
            rt.view = view;
            rt.dirty = true;
        }
    }

    pub fn request_render(&self, width: u32, height: u32) {
        if let Ok(mut rt) = self.runtime.lock() {
            rt.target_w = width;
            rt.target_h = height;
            rt.dirty = true;
        }
    }

    pub fn close_and_release(&self) {
        self.session_gen.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut rt) = self.runtime.lock() {
            rt.active = false;
            rt.dirty = false;
            rt.current = None;
            rt.pending_upload = None;
            rt.pending_release_targets = true;
            rt.tex_cache.clear();
            rt.decoded_cache.clear();
            rt.view = GpuViewParams::default();
        }
        if let Ok(mut wanted) = self.wanted_prefetch.lock() {
            wanted.clear();
        }
    }

    /// Ejecuta subidas pendientes, limpieza diferida y render FBO dentro de
    /// `RenderingState::BeforeRendering` (hilo con contexto OpenGL activo).
    pub fn on_before_rendering(&self) -> Option<SlintImage> {
        let Ok(mut rt) = self.runtime.lock() else {
            return None;
        };
        let core = rt.core.clone()?;

        // 1. Liberar texturas desalojadas de la caché LRU mientras GL está activo.
        core.flush_deleted_textures();

        if rt.pending_release_targets {
            rt.pending_release_targets = false;
            if let Some(([t0, t1], _, _)) = rt.targets.take() {
                t0.destroy(&core.gl);
                t1.destroy(&core.gl);
            }
        }

        // 2. Procesar subida pendiente (imagen HD, preview rápida o frame de GIF in-place).
        if let Some(upload) = rt.pending_upload.take() {
            match upload {
                PendingUpload::Decoded { cache_key, decoded } => {
                    if let Ok(entry) = upload_decoded_to_gpu_gl(&core, &decoded) {
                        if let Some(key) = cache_key {
                            rt.tex_cache.insert(key, entry.clone());
                        }
                        rt.current = Some(entry);
                        rt.dirty = true;
                    }
                }
                PendingUpload::PreviewRgba {
                    width,
                    height,
                    rgba,
                } => {
                    if let Ok(entry) =
                        upload_rgba_slice_internal(&core, width, height, 0, &rgba, false, false)
                    {
                        rt.current = Some(entry);
                        rt.dirty = true;
                    }
                }
                PendingUpload::GifFrame { anim, frame_idx } => {
                    if let Some(frame) = anim.frames.get(frame_idx) {
                        let width = anim.width;
                        let height = anim.height;
                        let reuse = rt.current.as_ref().is_some_and(|e| {
                            e.device_gen == core.device_gen
                                && e.tex_width == width
                                && e.tex_height == height
                                && e.exif_rot == 0
                                && e.mip_levels == 1
                        });
                        if reuse {
                            if let Some(entry) = rt.current.as_ref() {
                                update_texture_in_place(&core, entry, &frame.rgba);
                                rt.dirty = true;
                            }
                        } else if let Ok(entry) = upload_rgba_slice_internal(
                            &core,
                            width,
                            height,
                            0,
                            &frame.rgba,
                            false,
                            true,
                        ) {
                            rt.current = Some(entry);
                            rt.dirty = true;
                        }
                    }
                }
            }
        }

        if !rt.active || !rt.dirty || rt.target_w == 0 || rt.target_h == 0 {
            return None;
        }
        rt.dirty = false;

        let max_dim = core.max_texture_dim.clamp(1, 8192);
        let w = rt.target_w.clamp(1, max_dim);
        let h = rt.target_h.clamp(1, max_dim);

        let needs_alloc = match &rt.targets {
            Some((_, tw, th)) => *tw != w || *th != h,
            None => true,
        };
        if needs_alloc {
            if let Some(([old0, old1], _, _)) = rt.targets.take() {
                old0.destroy(&core.gl);
                old1.destroy(&core.gl);
            }
            let t0 = create_render_target(&core.gl, w, h).ok()?;
            let t1 = match create_render_target(&core.gl, w, h) {
                Ok(t) => t,
                Err(_) => {
                    t0.destroy(&core.gl);
                    return None;
                }
            };
            rt.targets = Some(([t0, t1], w, h));
            rt.rt_idx = 0;
        } else {
            rt.rt_idx ^= 1;
        }

        let (tex_w, tex_h, has_image, exif_rot, img_tex) = match &rt.current {
            Some(entry) if entry.device_gen == core.device_gen => (
                entry.tex_width.max(1) as f32,
                entry.tex_height.max(1) as f32,
                1.0f32,
                entry.exif_rot.rem_euclid(4),
                entry.tex.texture,
            ),
            _ => (1.0, 1.0, 0.0, 0, core.dummy_tex),
        };

        let user_rot = rt.view.rotation.rem_euclid(4);
        let total_rot = (user_rot + exif_rot) & 3;

        let (up_w, up_h) = if (exif_rot & 1) == 1 {
            (tex_h, tex_w)
        } else {
            (tex_w, tex_h)
        };
        let (disp_w, disp_h) = if (user_rot & 1) == 1 {
            (up_h, up_w)
        } else {
            (up_w, up_h)
        };

        let avail_w = (w as f32 - rt.view.inset_right.max(0.0)).max(1.0);
        let avail_h = h as f32;
        let fit_scale = ((avail_w * 0.94) / disp_w).min((avail_h * 0.88) / disp_h);
        let eff_scale = fit_scale * rt.view.zoom.max(0.05);
        let center_x = avail_w * 0.5 + rt.view.pan_x;
        let center_y = avail_h * 0.5 + rt.view.pan_y;
        let inv_scaled_w = 1.0 / (eff_scale * disp_w).max(1e-5);
        let inv_scaled_h = 1.0 / (eff_scale * disp_h).max(1e-5);
        let mip_lod = (-eff_scale.max(0.001).log2()).max(0.0);

        let idx = rt.rt_idx;
        let (fbo, out_tex) = match &rt.targets {
            Some((targets, _, _)) => (targets[idx].fbo, targets[idx].texture),
            None => return None,
        };

        let gl = &core.gl;
        let _guard = GlStateGuard::capture(gl);
        unsafe {
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(fbo));
            gl.viewport(0, 0, w as i32, h as i32);
            gl.disable(glow::SCISSOR_TEST);
            gl.disable(glow::BLEND);
            gl.disable(glow::DEPTH_TEST);
            gl.disable(glow::CULL_FACE);

            gl.use_program(Some(core.viewer_program));
            gl.bind_vertex_array(Some(core.vao));
            gl.active_texture(glow::TEXTURE0);
            gl.bind_texture(glow::TEXTURE_2D, Some(img_tex));

            gl.uniform_4_f32(
                core.viewer_locs.center_inv.as_ref(),
                center_x,
                center_y,
                inv_scaled_w,
                inv_scaled_h,
            );
            gl.uniform_4_f32(
                core.viewer_locs.img_scale.as_ref(),
                tex_w,
                tex_h,
                eff_scale,
                mip_lod,
            );
            gl.uniform_4_f32(
                core.viewer_locs.xform.as_ref(),
                total_rot as f32,
                if rt.view.flip_x { 1.0 } else { 0.0 },
                has_image,
                0.0,
            );
            gl.uniform_4_f32(
                core.viewer_locs.bg_srgb.as_ref(),
                linear_to_srgb_f32(0.004),
                linear_to_srgb_f32(0.004),
                linear_to_srgb_f32(0.005),
                1.0,
            );
            gl.uniform_1_i32(core.viewer_locs.img_tex.as_ref(), 0);
            gl.draw_arrays(glow::TRIANGLES, 0, 3);
        }

        let img = unsafe {
            BorrowedOpenGLTextureBuilder::new_gl_2d_rgba_texture(out_tex.0, (w, h).into())
        }
        .origin(BorrowedOpenGLTextureOrigin::TopLeft)
        .build();

        Some(img)
    }

    /// Pre-decodifica vecinos en segundo plano hacia `decoded_cache` (RAM) sin tocar OpenGL
    /// fuera del hilo gráfico; al abrirlos se suben a VRAM en ~2 ms en `BeforeRendering`.
    pub fn prefetch_neighbors(
        &self,
        rt_handle: &tokio::runtime::Handle,
        current_path: Option<&str>,
        paths: Vec<String>,
    ) {
        if !self.is_ready() {
            return;
        }
        let max_dim = self.max_texture_dim();
        let my_session = self.session_gen.load(Ordering::Relaxed);

        if let Ok(mut wanted) = self.wanted_prefetch.lock() {
            wanted.clear();
            if let Some(cur) = current_path {
                wanted.insert(cur.to_string());
            }
            for p in &paths {
                wanted.insert(p.clone());
            }
        }

        let mut spawned = 0usize;
        for path in paths {
            if spawned >= 2 {
                break;
            }
            if is_gif_path(Path::new(&path)) {
                continue;
            }
            let already = self
                .runtime
                .lock()
                .map(|rt| {
                    !rt.active
                        || rt.tex_cache.contains(&path)
                        || rt.decoded_cache.contains_key(&path)
                })
                .unwrap_or(true);
            if already {
                continue;
            }
            {
                let Ok(mut set) = self.in_flight_prefetch.lock() else {
                    continue;
                };
                if !set.insert((my_session, path.clone())) {
                    continue;
                }
            }
            spawned += 1;

            let runtime_bg = self.runtime.clone();
            let set_bg = self.in_flight_prefetch.clone();
            let wanted_bg = self.wanted_prefetch.clone();
            let session_bg = self.session_gen.clone();
            let path_bg = path;

            rt_handle.spawn_blocking(move || {
                let _guard = PrefetchGuard {
                    set: set_bg,
                    key: (my_session, path_bg.clone()),
                };
                let is_still_wanted = || {
                    session_bg.load(Ordering::Relaxed) == my_session
                        && wanted_bg
                            .lock()
                            .map(|w| w.contains(&path_bg))
                            .unwrap_or(false)
                };
                if !is_still_wanted() {
                    return;
                }
                let Ok(decoded) = decode_image_for_gpu(Path::new(&path_bg), max_dim) else {
                    return;
                };
                if !is_still_wanted() {
                    return;
                }
                let weight = decoded.rgba.len().max(1);
                let decoded_arc = Arc::new(decoded);
                if let Ok(mut rt) = runtime_bg.lock()
                    && session_bg.load(Ordering::Relaxed) == my_session
                    && rt.active
                    && !rt.tex_cache.contains(&path_bg)
                    && !rt.decoded_cache.contains_key(&path_bg)
                {
                    rt.decoded_cache
                        .insert_weighted(path_bg, decoded_arc, weight);
                }
            });
        }
    }
}
