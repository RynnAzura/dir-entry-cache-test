use crate::gpu_viewer::GlStateGuard;
use glow::HasContext;
use slint::{BorrowedOpenGLTextureBuilder, BorrowedOpenGLTextureOrigin, Image as SlintImage};
use std::ffi::{CStr, CString, c_char, c_double, c_int, c_void};
use std::num::NonZeroU32;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

#[derive(Clone, Debug, Default)]
pub struct MpvSnapshot {
    pub playback_gen: u64,
    pub paused: bool,
    pub muted: bool,
    pub looping: bool,
    pub volume: i32,
    pub speed: f64,
    pub time_pos: f64,
    pub duration: f64,
    pub video_codec: Option<String>,
    pub audio_codec: Option<String>,
    pub fps: Option<f64>,
    pub video_w: Option<i32>,
    pub video_h: Option<i32>,
    /// `None` = sin cambios, `Some(None)` = limpiar error, `Some(Some(msg))` = error de reproducción
    pub error_update: Option<Option<String>>,
}

/// Techo máximo del FBO de video en GPU (hasta 4K nativo en monitores 4K; en pantallas 1080p
/// se ajusta automáticamente a <= 1920x1080 sin sobreescalado ni barras negras).
const MAX_RENDER_W: u32 = 3840;
const MAX_RENDER_H: u32 = 2160;

/// Calcula dimensiones pares óptimas para el FBO de video:
/// - Ajusta al viewport manteniendo relación de aspecto (cero barras negras en el FBO).
/// - Nunca escala por encima de la resolución nativa del video (el upscaling lo hace Slint en GPU).
fn compute_render_dims(
    target_w: u32,
    target_h: u32,
    video_w: u32,
    video_h: u32,
    max_tex_dim: u32,
) -> (u32, u32) {
    let tw = target_w.max(2);
    let th = target_h.max(2);
    let lim_w = MAX_RENDER_W.min(max_tex_dim.max(2));
    let lim_h = MAX_RENDER_H.min(max_tex_dim.max(2));

    let (base_w, base_h) = if video_w >= 2 && video_h >= 2 {
        let fit_scale = (tw as f32 / video_w as f32)
            .min(th as f32 / video_h as f32)
            .min(1.0);
        (
            ((video_w as f32 * fit_scale).round() as u32).max(2),
            ((video_h as f32 * fit_scale).round() as u32).max(2),
        )
    } else {
        (tw, th)
    };

    let (mut rw, mut rh) = if base_w > lim_w || base_h > lim_h {
        let scale = (lim_w as f32 / base_w as f32).min(lim_h as f32 / base_h as f32);
        (
            ((base_w as f32 * scale).round() as u32).max(2),
            ((base_h as f32 * scale).round() as u32).max(2),
        )
    } else {
        (base_w, base_h)
    };

    rw = (rw & !1).max(2);
    rh = (rh & !1).max(2);
    (rw, rh)
}

#[cfg(target_os = "windows")]
mod imp {
    use super::*;
    use windows::Win32::Foundation::{FreeLibrary, HMODULE};
    use windows::Win32::System::LibraryLoader::{
        GetProcAddress, LOAD_LIBRARY_SEARCH_APPLICATION_DIR, LOAD_LIBRARY_SEARCH_DEFAULT_DIRS,
        LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
    };
    use windows::core::{HSTRING, PCSTR, s};

    const MPV_FORMAT_STRING: c_int = 1;
    const MPV_FORMAT_FLAG: c_int = 3;
    const MPV_FORMAT_INT64: c_int = 4;
    const MPV_FORMAT_DOUBLE: c_int = 5;
    const MPV_EVENT_SHUTDOWN: c_int = 1;
    const MPV_EVENT_START_FILE: c_int = 6;
    const MPV_EVENT_END_FILE: c_int = 7;
    const MPV_EVENT_FILE_LOADED: c_int = 8;
    const MPV_EVENT_PROPERTY_CHANGE: c_int = 22;
    const MPV_END_FILE_REASON_ERROR: c_int = 4;

    // Constantes ABI oficiales de `mpv/render.h` y `mpv/render_gl.h` (API v2)
    const MPV_RENDER_PARAM_INVALID: c_int = 0;
    const MPV_RENDER_PARAM_API_TYPE: c_int = 1;
    const MPV_RENDER_PARAM_OPENGL_INIT_PARAMS: c_int = 2;
    const MPV_RENDER_PARAM_OPENGL_FBO: c_int = 3;
    const MPV_RENDER_PARAM_FLIP_Y: c_int = 4;
    const MPV_RENDER_PARAM_BLOCK_FOR_TARGET_TIME: c_int = 12;
    const MPV_RENDER_UPDATE_FRAME: u64 = 1;

    const OBS_PAUSE: u64 = 1;
    const OBS_EOF: u64 = 2;
    const OBS_MUTE: u64 = 3;
    const OBS_VOLUME: u64 = 4;
    const OBS_DURATION: u64 = 5;
    const OBS_TIME_POS: u64 = 6;
    const OBS_VIDEO_CODEC: u64 = 9;
    const OBS_AUDIO_CODEC: u64 = 10;
    const OBS_FPS: u64 = 11;
    const OBS_VIDEO_W: u64 = 12;
    const OBS_VIDEO_H: u64 = 13;
    const OBS_VIDEO_OUT_W: u64 = 14;
    const OBS_VIDEO_OUT_H: u64 = 15;

    #[repr(C)]
    struct MpvEvent {
        event_id: c_int,
        error: c_int,
        reply_userdata: u64,
        data: *mut c_void,
    }

    #[repr(C)]
    struct MpvEventEndFile {
        reason: c_int,
        error: c_int,
    }

    #[repr(C)]
    struct MpvEventProperty {
        name: *const c_char,
        format: c_int,
        data: *mut c_void,
    }

    #[repr(C)]
    struct MpvRenderParam {
        param_type: c_int,
        data: *mut c_void,
    }

    #[repr(C)]
    struct MpvOpenglInitParams {
        get_proc_address: unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut c_void,
        get_proc_address_ctx: *mut c_void,
    }

    #[repr(C)]
    struct MpvOpenglFbo {
        fbo: c_int,
        w: c_int,
        h: c_int,
        internal_format: c_int,
    }

    struct ProcAddrWrapper<'a>(&'a dyn Fn(&CStr) -> *const c_void);

    unsafe extern "C" fn mpv_get_proc_address(
        ctx: *mut c_void,
        name: *const c_char,
    ) -> *mut c_void {
        if ctx.is_null() || name.is_null() {
            return std::ptr::null_mut();
        }
        let wrapper = unsafe { &*(ctx as *const ProcAddrWrapper<'_>) };
        let cstr = unsafe { CStr::from_ptr(name) };
        (wrapper.0)(cstr) as *mut c_void
    }

    /// Guarda estados adicionales que `libmpv` puede modificar (buffers, scissor box y color mask)
    /// además de `GlStateGuard`, para aislar 100 % a FemtoVG.
    struct MpvGlGuard<'a> {
        _base: GlStateGuard<'a>,
        gl: &'a glow::Context,
        scissor_box: [i32; 4],
        array_buf: Option<glow::Buffer>,
        elem_buf: Option<glow::Buffer>,
    }

    impl<'a> MpvGlGuard<'a> {
        fn capture(gl: &'a glow::Context) -> Self {
            let base = GlStateGuard::capture(gl);
            let mut scissor_box = [0i32; 4];
            let (array_buf, elem_buf) = unsafe {
                gl.get_parameter_i32_slice(glow::SCISSOR_BOX, &mut scissor_box);
                let ab = NonZeroU32::new(gl.get_parameter_i32(glow::ARRAY_BUFFER_BINDING) as u32)
                    .map(glow::NativeBuffer);
                let eb = NonZeroU32::new(
                    gl.get_parameter_i32(glow::ELEMENT_ARRAY_BUFFER_BINDING) as u32
                )
                .map(glow::NativeBuffer);
                (ab, eb)
            };
            Self {
                _base: base,
                gl,
                scissor_box,
                array_buf,
                elem_buf,
            }
        }
    }

    impl Drop for MpvGlGuard<'_> {
        fn drop(&mut self) {
            unsafe {
                self.gl.color_mask(true, true, true, true);
                self.gl.scissor(
                    self.scissor_box[0],
                    self.scissor_box[1],
                    self.scissor_box[2],
                    self.scissor_box[3],
                );
                self.gl.bind_buffer(glow::ARRAY_BUFFER, self.array_buf);
                self.gl
                    .bind_buffer(glow::ELEMENT_ARRAY_BUFFER, self.elem_buf);
            }
        }
    }

    struct VideoGlTarget {
        fbo: glow::Framebuffer,
        texture: glow::Texture,
    }

    impl VideoGlTarget {
        fn create(gl: &glow::Context, w: u32, h: u32) -> Result<Self, String> {
            let _guard = GlStateGuard::capture(gl);
            unsafe {
                let texture = gl
                    .create_texture()
                    .map_err(|e| format!("glGenTextures(mpv) falló: {e}"))?;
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
                    w as i32,
                    h as i32,
                    0,
                    glow::RGBA,
                    glow::UNSIGNED_BYTE,
                    glow::PixelUnpackData::Slice(None),
                );

                let fbo = match gl.create_framebuffer() {
                    Ok(f) => f,
                    Err(e) => {
                        gl.delete_texture(texture);
                        return Err(format!("glGenFramebuffers(mpv) falló: {e}"));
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
                    return Err(format!("FBO de video incompleto (0x{status:x})."));
                }
                Ok(Self { fbo, texture })
            }
        }

        fn destroy(&self, gl: &glow::Context) {
            unsafe {
                gl.delete_framebuffer(self.fbo);
                gl.delete_texture(self.texture);
            }
        }
    }

    #[derive(Clone, Copy)]
    struct MpvCtx(*mut c_void);
    unsafe impl Send for MpvCtx {}
    unsafe impl Sync for MpvCtx {}

    #[derive(Clone, Copy)]
    struct MpvRenderCtx(*mut c_void);
    unsafe impl Send for MpvRenderCtx {}
    unsafe impl Sync for MpvRenderCtx {}

    #[derive(Clone, Copy)]
    struct MpvApi {
        create: unsafe extern "C" fn() -> *mut c_void,
        initialize: unsafe extern "C" fn(*mut c_void) -> c_int,
        terminate_destroy: unsafe extern "C" fn(*mut c_void),
        set_option_string: unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char) -> c_int,
        set_property: unsafe extern "C" fn(*mut c_void, *const c_char, c_int, *mut c_void) -> c_int,
        set_property_async: Option<
            unsafe extern "C" fn(*mut c_void, u64, *const c_char, c_int, *mut c_void) -> c_int,
        >,
        get_property: unsafe extern "C" fn(*mut c_void, *const c_char, c_int, *mut c_void) -> c_int,
        get_property_string:
            Option<unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut c_char>,
        observe_property:
            Option<unsafe extern "C" fn(*mut c_void, u64, *const c_char, c_int) -> c_int>,
        free: Option<unsafe extern "C" fn(*mut c_void)>,
        command: unsafe extern "C" fn(*mut c_void, *const *const c_char) -> c_int,
        command_async:
            Option<unsafe extern "C" fn(*mut c_void, u64, *const *const c_char) -> c_int>,
        wait_event: unsafe extern "C" fn(*mut c_void, c_double) -> *const MpvEvent,
        wakeup: unsafe extern "C" fn(*mut c_void),
        error_string: Option<unsafe extern "C" fn(c_int) -> *const c_char>,
        render_create:
            unsafe extern "C" fn(*mut *mut c_void, *mut c_void, *mut MpvRenderParam) -> c_int,
        render_set_update_callback: unsafe extern "C" fn(
            *mut c_void,
            Option<unsafe extern "C" fn(*mut c_void)>,
            *mut c_void,
        ),
        render_update: unsafe extern "C" fn(*mut c_void) -> u64,
        render_render: unsafe extern "C" fn(*mut c_void, *mut MpvRenderParam) -> c_int,
        render_report_swap: unsafe extern "C" fn(*mut c_void),
        render_free: unsafe extern "C" fn(*mut c_void),
    }

    unsafe impl Send for MpvApi {}
    unsafe impl Sync for MpvApi {}

    static LOADED_MPV_API: OnceLock<Result<MpvApi, String>> = OnceLock::new();

    unsafe fn load_sym<T>(module: HMODULE, name: PCSTR) -> Result<T, String> {
        const { assert!(std::mem::size_of::<T>() == std::mem::size_of::<*const ()>()) };
        let func = unsafe { GetProcAddress(module, name) }.ok_or_else(|| {
            let sym = unsafe { CStr::from_ptr(name.0 as *const c_char) }
                .to_string_lossy()
                .to_string();
            format!("Símbolo libmpv faltante: {sym}")
        })?;
        let raw = func as *const ();
        Ok(unsafe { std::mem::transmute_copy(&raw) })
    }

    fn candidate_dll_paths() -> Vec<PathBuf> {
        let mut out = Vec::new();
        if let Ok(exe) = std::env::current_exe()
            && let Some(dir) = exe.parent()
        {
            out.push(dir.join("libmpv-2.dll"));
            out.push(dir.join("lib").join("libmpv-2.dll"));
            out.push(dir.join("mpv-2.dll"));
        }
        #[cfg(debug_assertions)]
        if let Ok(cwd) = std::env::current_dir() {
            out.push(cwd.join("lib").join("libmpv-2.dll"));
            out.push(cwd.join("libmpv-2.dll"));
        }
        out
    }

    struct ModuleGuard(Option<HMODULE>);
    impl Drop for ModuleGuard {
        fn drop(&mut self) {
            if let Some(m) = self.0.take() {
                let _ = unsafe { FreeLibrary(m) };
            }
        }
    }

    fn load_libmpv() -> Result<MpvApi, String> {
        let mut module: Option<HMODULE> = None;

        for candidate in candidate_dll_paths() {
            if candidate.exists() {
                let abs = std::path::absolute(&candidate).unwrap_or(candidate);
                let h = HSTRING::from(abs.to_string_lossy().as_ref());
                if let Ok(m) = unsafe {
                    LoadLibraryExW(
                        &h,
                        None,
                        LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS,
                    )
                } {
                    module = Some(m);
                    break;
                }
            }
        }

        if module.is_none() {
            for name in ["libmpv-2.dll", "mpv-2.dll"] {
                let h = HSTRING::from(name);
                if let Ok(m) = unsafe {
                    LoadLibraryExW(
                        &h,
                        None,
                        LOAD_LIBRARY_SEARCH_APPLICATION_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32,
                    )
                } {
                    module = Some(m);
                    break;
                }
            }
        }

        let m = module.ok_or_else(|| {
            "No se encontró libmpv-2.dll. Copia la carpeta lib/ en azuramedia-native/lib/."
                .to_string()
        })?;
        let mut guard = ModuleGuard(Some(m));

        let api = unsafe {
            MpvApi {
                create: load_sym(m, s!("mpv_create"))?,
                initialize: load_sym(m, s!("mpv_initialize"))?,
                terminate_destroy: load_sym(m, s!("mpv_terminate_destroy"))?,
                set_option_string: load_sym(m, s!("mpv_set_option_string"))?,
                set_property: load_sym(m, s!("mpv_set_property"))?,
                set_property_async: load_sym(m, s!("mpv_set_property_async")).ok(),
                get_property: load_sym(m, s!("mpv_get_property"))?,
                get_property_string: load_sym(m, s!("mpv_get_property_string")).ok(),
                observe_property: load_sym(m, s!("mpv_observe_property")).ok(),
                free: load_sym(m, s!("mpv_free")).ok(),
                command: load_sym(m, s!("mpv_command"))?,
                command_async: load_sym(m, s!("mpv_command_async")).ok(),
                wait_event: load_sym(m, s!("mpv_wait_event"))?,
                wakeup: load_sym(m, s!("mpv_wakeup"))?,
                error_string: load_sym(m, s!("mpv_error_string")).ok(),
                render_create: load_sym(m, s!("mpv_render_context_create"))?,
                render_set_update_callback: load_sym(
                    m,
                    s!("mpv_render_context_set_update_callback"),
                )?,
                render_update: load_sym(m, s!("mpv_render_context_update"))?,
                render_render: load_sym(m, s!("mpv_render_context_render"))?,
                render_report_swap: load_sym(m, s!("mpv_render_context_report_swap"))?,
                render_free: load_sym(m, s!("mpv_render_context_free"))?,
            }
        };
        guard.0 = None;
        Ok(api)
    }

    fn get_or_load_libmpv() -> Result<MpvApi, String> {
        LOADED_MPV_API.get_or_init(load_libmpv).clone()
    }

    pub fn preload_libmpv() {
        let _ = get_or_load_libmpv();
    }

    fn format_mpv_error(api: &MpvApi, code: c_int) -> String {
        if let Some(err_fn) = api.error_string {
            let ptr = unsafe { err_fn(code) };
            if !ptr.is_null() {
                let msg = unsafe { CStr::from_ptr(ptr) }.to_string_lossy();
                if !msg.is_empty() {
                    return format!("No se pudo reproducir el video: {msg}");
                }
            }
        }
        format!("No se pudo reproducir el video (código mpv {code}).")
    }

    fn set_opt(api: &MpvApi, ctx: MpvCtx, name: &CStr, val: &CStr) {
        unsafe {
            (api.set_option_string)(ctx.0, name.as_ptr(), val.as_ptr());
        }
    }

    fn get_double(api: &MpvApi, ctx: MpvCtx, name: &CStr) -> Option<f64> {
        let mut val: f64 = 0.0;
        let rc = unsafe {
            (api.get_property)(
                ctx.0,
                name.as_ptr(),
                MPV_FORMAT_DOUBLE,
                &mut val as *mut f64 as *mut c_void,
            )
        };
        if rc >= 0 { Some(val) } else { None }
    }

    fn get_flag(api: &MpvApi, ctx: MpvCtx, name: &CStr) -> Option<bool> {
        let mut val: c_int = 0;
        let rc = unsafe {
            (api.get_property)(
                ctx.0,
                name.as_ptr(),
                MPV_FORMAT_FLAG,
                &mut val as *mut c_int as *mut c_void,
            )
        };
        if rc >= 0 { Some(val != 0) } else { None }
    }

    fn get_string(api: &MpvApi, ctx: MpvCtx, name: &CStr) -> Option<String> {
        let get_str = api.get_property_string?;
        let free_fn = api.free?;
        let ptr = unsafe { get_str(ctx.0, name.as_ptr()) };
        if ptr.is_null() {
            return None;
        }
        let s = unsafe { CStr::from_ptr(ptr) }
            .to_string_lossy()
            .into_owned();
        unsafe { free_fn(ptr as *mut c_void) };
        if s.is_empty() { None } else { Some(s) }
    }

    fn set_double(api: &MpvApi, ctx: MpvCtx, name: &CStr, mut val: f64) {
        unsafe {
            if let Some(set_async) = api.set_property_async {
                set_async(
                    ctx.0,
                    0,
                    name.as_ptr(),
                    MPV_FORMAT_DOUBLE,
                    &mut val as *mut f64 as *mut c_void,
                );
            } else {
                (api.set_property)(
                    ctx.0,
                    name.as_ptr(),
                    MPV_FORMAT_DOUBLE,
                    &mut val as *mut f64 as *mut c_void,
                );
            }
        }
    }

    fn set_flag(api: &MpvApi, ctx: MpvCtx, name: &CStr, val: bool) {
        let mut flag: c_int = if val { 1 } else { 0 };
        unsafe {
            if let Some(set_async) = api.set_property_async {
                set_async(
                    ctx.0,
                    0,
                    name.as_ptr(),
                    MPV_FORMAT_FLAG,
                    &mut flag as *mut c_int as *mut c_void,
                );
            } else {
                (api.set_property)(
                    ctx.0,
                    name.as_ptr(),
                    MPV_FORMAT_FLAG,
                    &mut flag as *mut c_int as *mut c_void,
                );
            }
        }
    }

    fn run_cmd_async_cstr(api: &MpvApi, ctx: MpvCtx, args: &[&CStr]) {
        let mut ptrs: [*const c_char; 6] = [std::ptr::null(); 6];
        assert!(
            args.len() < ptrs.len(),
            "Demasiados argumentos para comando mpv"
        );
        for (i, s) in args.iter().enumerate() {
            ptrs[i] = s.as_ptr();
        }
        unsafe {
            if let Some(cmd_async) = api.command_async {
                cmd_async(ctx.0, 0, ptrs.as_ptr());
            } else {
                (api.command)(ctx.0, ptrs.as_ptr());
            }
        }
    }

    fn run_cmd_sync_cstr(api: &MpvApi, ctx: MpvCtx, args: &[&CStr]) {
        let mut ptrs: [*const c_char; 6] = [std::ptr::null(); 6];
        assert!(
            args.len() < ptrs.len(),
            "Demasiados argumentos para comando mpv"
        );
        for (i, s) in args.iter().enumerate() {
            ptrs[i] = s.as_ptr();
        }
        unsafe {
            (api.command)(ctx.0, ptrs.as_ptr());
        }
    }

    fn run_cmd_async(api: &MpvApi, ctx: MpvCtx, args: &[&str]) {
        let cstrings: Vec<CString> = args.iter().filter_map(|s| CString::new(*s).ok()).collect();
        if cstrings.len() != args.len() {
            return;
        }
        let mut ptrs: Vec<*const c_char> = cstrings.iter().map(|s| s.as_ptr()).collect();
        ptrs.push(std::ptr::null());
        unsafe {
            if let Some(cmd_async) = api.command_async {
                cmd_async(ctx.0, 0, ptrs.as_ptr());
            } else {
                (api.command)(ctx.0, ptrs.as_ptr());
            }
        }
    }

    #[inline]
    fn snap_differs(prev: &MpvSnapshot, next: &MpvSnapshot) -> bool {
        prev.paused != next.paused
            || prev.muted != next.muted
            || prev.looping != next.looping
            || prev.volume != next.volume
            || (prev.speed - next.speed).abs() >= 0.01
            || (prev.time_pos - next.time_pos).abs() >= 0.016
            || (prev.duration - next.duration).abs() >= 0.05
            || prev.video_codec != next.video_codec
            || prev.audio_codec != next.audio_codec
            || prev.video_w != next.video_w
            || prev.video_h != next.video_h
    }

    unsafe fn read_prop_flag(prop: &MpvEventProperty) -> Option<bool> {
        if prop.format == MPV_FORMAT_FLAG && !prop.data.is_null() {
            Some(unsafe { *(prop.data as *const c_int) } != 0)
        } else {
            None
        }
    }

    unsafe fn read_prop_double(prop: &MpvEventProperty) -> Option<f64> {
        if prop.format == MPV_FORMAT_DOUBLE && !prop.data.is_null() {
            let v = unsafe { *(prop.data as *const c_double) };
            v.is_finite().then_some(v)
        } else {
            None
        }
    }

    unsafe fn read_prop_i64(prop: &MpvEventProperty) -> Option<i64> {
        if prop.format == MPV_FORMAT_INT64 && !prop.data.is_null() {
            Some(unsafe { *(prop.data as *const i64) })
        } else {
            None
        }
    }

    unsafe fn read_prop_string(prop: &MpvEventProperty) -> Option<String> {
        if prop.format == MPV_FORMAT_STRING && !prop.data.is_null() {
            let ptr = unsafe { *(prop.data as *const *const c_char) };
            if ptr.is_null() {
                return None;
            }
            let s = unsafe { CStr::from_ptr(ptr) }
                .to_string_lossy()
                .into_owned();
            if s.is_empty() { None } else { Some(s) }
        } else {
            None
        }
    }

    /// Contexto compartido con el callback `mpv_render_context_set_update_callback`.
    struct RenderUpdateSignal {
        stage_visible: Arc<AtomicBool>,
        frame_dirty: Arc<AtomicBool>,
        notify_pending: Arc<AtomicBool>,
        on_frame_ready: Arc<dyn Fn() + Send + Sync>,
    }

    unsafe extern "C" fn on_mpv_render_update(userdata: *mut c_void) {
        if userdata.is_null() {
            return;
        }
        let sig = unsafe { &*(userdata as *const RenderUpdateSignal) };
        sig.frame_dirty.store(true, Ordering::Release);
        if sig.stage_visible.load(Ordering::Acquire)
            && !sig.notify_pending.swap(true, Ordering::SeqCst)
        {
            (sig.on_frame_ready)();
        }
    }

    /// Recursos estrictamente ligados al contexto OpenGL de Slint (hilo gráfico).
    struct GlVideoRuntime {
        gl: glow::Context,
        max_texture_dim: u32,
        api: Option<MpvApi>,
        render_ctx: Option<MpvRenderCtx>,
        cb_userdata: usize,
        targets: Option<([VideoGlTarget; 2], u32, u32)>,
        target_idx: usize,
        swapped_this_frame: bool,
        create_failed: bool,
    }

    impl GlVideoRuntime {
        fn destroy_targets(&mut self) {
            if let Some(([t0, t1], _, _)) = self.targets.take() {
                t0.destroy(&self.gl);
                t1.destroy(&self.gl);
            }
        }

        fn destroy_render_ctx(&mut self) {
            if let (Some(api), Some(rctx)) = (self.api, self.render_ctx.take()) {
                unsafe {
                    (api.render_set_update_callback)(rctx.0, None, std::ptr::null_mut());
                    (api.render_free)(rctx.0);
                }
            }
            if self.cb_userdata != 0 {
                let raw = std::mem::replace(&mut self.cb_userdata, 0);
                unsafe {
                    let _ = Arc::from_raw(raw as *const RenderUpdateSignal);
                }
            }
            self.api = None;
            self.swapped_this_frame = false;
        }
    }

    struct ActiveMpv {
        api: MpvApi,
        ctx: MpvCtx,
        visible: Arc<AtomicBool>,
        paused: Arc<AtomicBool>,
        eof_reached: Arc<AtomicBool>,
        stop: Arc<AtomicBool>,
        on_frame_ready: Arc<dyn Fn() + Send + Sync>,
        poll_thread: Option<JoinHandle<()>>,
    }

    pub struct MpvPlayer {
        init_lock: Mutex<()>,
        shutting_down: AtomicBool,
        playback_gen: Arc<AtomicU64>,
        target_w: Arc<AtomicU32>,
        target_h: Arc<AtomicU32>,
        video_out_w: Arc<AtomicU32>,
        video_out_h: Arc<AtomicU32>,
        stage_visible: Arc<AtomicBool>,
        frame_dirty: Arc<AtomicBool>,
        force_redraw: Arc<AtomicBool>,
        release_gl_targets: Arc<AtomicBool>,
        frame_notify_pending: Arc<AtomicBool>,
        gl_rt: Mutex<Option<GlVideoRuntime>>,
        inner: Mutex<Option<ActiveMpv>>,
    }

    impl Default for MpvPlayer {
        fn default() -> Self {
            Self {
                init_lock: Mutex::new(()),
                shutting_down: AtomicBool::new(false),
                playback_gen: Arc::new(AtomicU64::new(0)),
                target_w: Arc::new(AtomicU32::new(1280)),
                target_h: Arc::new(AtomicU32::new(720)),
                video_out_w: Arc::new(AtomicU32::new(0)),
                video_out_h: Arc::new(AtomicU32::new(0)),
                stage_visible: Arc::new(AtomicBool::new(false)),
                frame_dirty: Arc::new(AtomicBool::new(false)),
                force_redraw: Arc::new(AtomicBool::new(false)),
                release_gl_targets: Arc::new(AtomicBool::new(false)),
                frame_notify_pending: Arc::new(AtomicBool::new(false)),
                gl_rt: Mutex::new(None),
                inner: Mutex::new(None),
            }
        }
    }

    impl MpvPlayer {
        /// Conecta el reproductor al contexto OpenGL de Slint (`RenderingState::RenderingSetup`).
        pub fn attach_opengl(&self, get_proc_address: &dyn Fn(&CStr) -> *const c_void) {
            let gl = unsafe { glow::Context::from_loader_function_cstr(get_proc_address) };
            let raw_max = unsafe { gl.get_parameter_i32(glow::MAX_TEXTURE_SIZE) };
            let max_texture_dim = (raw_max.max(2048) as u32).clamp(2048, 16384);

            if let Ok(mut g) = self.gl_rt.lock() {
                if let Some(mut old) = g.take() {
                    old.destroy_render_ctx();
                    old.destroy_targets();
                }
                let mut rt = GlVideoRuntime {
                    gl,
                    max_texture_dim,
                    api: None,
                    render_ctx: None,
                    cb_userdata: 0,
                    targets: None,
                    target_idx: 0,
                    swapped_this_frame: false,
                    create_failed: false,
                };
                self.try_create_render_ctx_locked(&mut rt, get_proc_address);
                *g = Some(rt);
            }
        }

        /// Libera `mpv_render_context` y FBOs dentro de `RenderingState::RenderingTeardown`
        /// mientras el contexto OpenGL de Slint sigue activo.
        pub fn detach_opengl(&self) {
            self.stage_visible.store(false, Ordering::Release);
            if let Ok(mut g) = self.gl_rt.lock()
                && let Some(mut rt) = g.take()
            {
                rt.destroy_render_ctx();
                rt.destroy_targets();
            }
        }

        fn try_create_render_ctx_locked(
            &self,
            rt: &mut GlVideoRuntime,
            get_proc_address: &dyn Fn(&CStr) -> *const c_void,
        ) {
            if rt.render_ctx.is_some()
                || rt.create_failed
                || self.shutting_down.load(Ordering::Acquire)
            {
                return;
            }
            let (api, ctx, on_frame_ready) = {
                let Ok(guard) = self.inner.try_lock() else {
                    return;
                };
                let Some(m) = guard.as_ref() else {
                    return;
                };
                (m.api, m.ctx, m.on_frame_ready.clone())
            };

            let wrapper = ProcAddrWrapper(get_proc_address);
            let mut gl_init = MpvOpenglInitParams {
                get_proc_address: mpv_get_proc_address,
                get_proc_address_ctx: &wrapper as *const ProcAddrWrapper<'_> as *mut c_void,
            };
            let mut params = [
                MpvRenderParam {
                    param_type: MPV_RENDER_PARAM_API_TYPE,
                    data: c"opengl".as_ptr() as *mut c_void,
                },
                MpvRenderParam {
                    param_type: MPV_RENDER_PARAM_OPENGL_INIT_PARAMS,
                    data: &mut gl_init as *mut MpvOpenglInitParams as *mut c_void,
                },
                MpvRenderParam {
                    param_type: MPV_RENDER_PARAM_INVALID,
                    data: std::ptr::null_mut(),
                },
            ];

            let mut raw_rctx: *mut c_void = std::ptr::null_mut();
            let _guard = MpvGlGuard::capture(&rt.gl);
            let rrc = unsafe { (api.render_create)(&mut raw_rctx, ctx.0, params.as_mut_ptr()) };
            if rrc < 0 || raw_rctx.is_null() {
                eprintln!("[AzuraMedia] mpv_render_context_create(opengl) falló (código {rrc}).");
                rt.create_failed = true;
                return;
            }

            let sig = Arc::new(RenderUpdateSignal {
                stage_visible: self.stage_visible.clone(),
                frame_dirty: self.frame_dirty.clone(),
                notify_pending: self.frame_notify_pending.clone(),
                on_frame_ready,
            });
            let cb_ptr = Arc::into_raw(sig) as *mut c_void;
            unsafe {
                (api.render_set_update_callback)(raw_rctx, Some(on_mpv_render_update), cb_ptr);
            }

            rt.api = Some(api);
            rt.render_ctx = Some(MpvRenderCtx(raw_rctx));
            rt.cb_userdata = cb_ptr as usize;
            self.force_redraw.store(true, Ordering::Release);
        }

        /// Dibuja el fotograma actual de video directo a un FBO OpenGL (cero copias CPU/RAM)
        /// dentro de `RenderingState::BeforeRendering` sin bloquear nunca el hilo UI.
        pub fn on_before_rendering(
            &self,
            get_proc_address: &dyn Fn(&CStr) -> *const c_void,
        ) -> Option<(u64, SlintImage)> {
            self.frame_notify_pending.store(false, Ordering::SeqCst);
            if self.shutting_down.load(Ordering::Acquire) {
                return None;
            }

            let Ok(mut g) = self.gl_rt.try_lock() else {
                return None;
            };
            let rt = g.as_mut()?;

            if self.release_gl_targets.swap(false, Ordering::AcqRel) {
                rt.destroy_targets();
            }

            // Enlazar `mpv_render_context("opengl")` tan pronto `init_render` haya terminado.
            if rt.render_ctx.is_none() {
                self.try_create_render_ctx_locked(rt, get_proc_address);
            }

            if !self.stage_visible.load(Ordering::Acquire) {
                return None;
            }

            let (api, rctx) = (rt.api?, rt.render_ctx?);
            let dirty = self.frame_dirty.swap(false, Ordering::AcqRel);
            let force = self.force_redraw.swap(false, Ordering::AcqRel);
            if !dirty && !force {
                return None;
            }

            let flags = unsafe { (api.render_update)(rctx.0) };
            if (flags & MPV_RENDER_UPDATE_FRAME) == 0 && !force {
                return None;
            }

            let tw = self.target_w.load(Ordering::Acquire).max(2);
            let th = self.target_h.load(Ordering::Acquire).max(2);
            let vw = self.video_out_w.load(Ordering::Acquire);
            let vh = self.video_out_h.load(Ordering::Acquire);
            let (rw, rh) = compute_render_dims(tw, th, vw, vh, rt.max_texture_dim);

            let need_alloc = match &rt.targets {
                Some((_, cur_w, cur_h)) => *cur_w != rw || *cur_h != rh,
                None => true,
            };
            if need_alloc {
                rt.destroy_targets();
                let t0 = VideoGlTarget::create(&rt.gl, rw, rh).ok()?;
                let t1 = match VideoGlTarget::create(&rt.gl, rw, rh) {
                    Ok(t) => t,
                    Err(_) => {
                        t0.destroy(&rt.gl);
                        return None;
                    }
                };
                rt.targets = Some(([t0, t1], rw, rh));
                rt.target_idx = 0;
            } else {
                rt.target_idx ^= 1;
            }

            let idx = rt.target_idx;
            let (fbo, texture) = match &rt.targets {
                Some((targets, _, _)) => (targets[idx].fbo, targets[idx].texture),
                None => return None,
            };

            let render_gen = self.playback_gen.load(Ordering::Acquire);

            let mut fbo_param = MpvOpenglFbo {
                fbo: fbo.0.get() as c_int,
                w: rw as c_int,
                h: rh as c_int,
                internal_format: glow::RGBA8 as c_int,
            };
            let mut flip_y: c_int = 0;
            // Siempre 0 en el hilo gráfico UI: la cadencia la gobierna `on_mpv_render_update`
            // sin bloquear nunca el bucle de eventos de Slint.
            let mut block_target: c_int = 0;
            let mut render_params = [
                MpvRenderParam {
                    param_type: MPV_RENDER_PARAM_OPENGL_FBO,
                    data: &mut fbo_param as *mut MpvOpenglFbo as *mut c_void,
                },
                MpvRenderParam {
                    param_type: MPV_RENDER_PARAM_FLIP_Y,
                    data: &mut flip_y as *mut c_int as *mut c_void,
                },
                MpvRenderParam {
                    param_type: MPV_RENDER_PARAM_BLOCK_FOR_TARGET_TIME,
                    data: &mut block_target as *mut c_int as *mut c_void,
                },
                MpvRenderParam {
                    param_type: MPV_RENDER_PARAM_INVALID,
                    data: std::ptr::null_mut(),
                },
            ];

            let rrc = {
                let _guard = MpvGlGuard::capture(&rt.gl);
                unsafe { (api.render_render)(rctx.0, render_params.as_mut_ptr()) }
            };
            if rrc < 0 {
                return None;
            }

            rt.swapped_this_frame = true;

            if !self.stage_visible.load(Ordering::Acquire)
                || self.playback_gen.load(Ordering::Acquire) != render_gen
            {
                return None;
            }

            let img = unsafe {
                BorrowedOpenGLTextureBuilder::new_gl_2d_rgba_texture(texture.0, (rw, rh).into())
            }
            .origin(BorrowedOpenGLTextureOrigin::TopLeft)
            .build();

            Some((render_gen, img))
        }

        /// Notifica el swap completado a `libmpv` en `RenderingState::AfterRendering`
        /// para mantener sincronización de estadísticas y cadencia exactas.
        pub fn on_after_rendering(&self) {
            if let Ok(mut g) = self.gl_rt.try_lock()
                && let Some(rt) = g.as_mut()
                && rt.swapped_this_frame
            {
                rt.swapped_this_frame = false;
                if let (Some(api), Some(rctx)) = (rt.api, rt.render_ctx) {
                    unsafe {
                        (api.render_report_swap)(rctx.0);
                    }
                }
            }
        }

        pub fn is_started(&self) -> bool {
            self.inner.lock().ok().is_some_and(|g| g.is_some())
        }

        /// Limpia la bandera de notificación pendiente aunque el visor ya no muestre video,
        /// evitando bloqueos permanentes de futuros fotogramas.
        pub fn clear_frame_notify_pending(&self) {
            self.frame_notify_pending.store(false, Ordering::SeqCst);
        }

        /// Inicializa el núcleo `libmpv` (`vo=libmpv` + `hwdec=auto-safe`) y su hilo de eventos.
        /// El contexto gráfico OpenGL (`mpv_render_context`) se adjunta automáticamente en el
        /// hilo gráfico durante `RenderingSetup` o `BeforeRendering`.
        pub fn init_render<F, R>(&self, on_snapshot: F, on_frame_ready: R) -> Result<(), String>
        where
            F: Fn(MpvSnapshot) + Send + Sync + 'static,
            R: Fn() + Send + Sync + 'static,
        {
            if self.shutting_down.load(Ordering::Acquire) {
                return Err("Reproductor de video cerrándose.".to_string());
            }
            if self.is_started() {
                return Ok(());
            }

            let _init_guard = self
                .init_lock
                .lock()
                .map_err(|_| "Inicialización MPV bloqueada.".to_string())?;

            if self.shutting_down.load(Ordering::Acquire) {
                return Err("Reproductor de video cerrándose.".to_string());
            }
            if self.is_started() {
                return Ok(());
            }

            let api = get_or_load_libmpv()?;

            let raw_ctx = unsafe { (api.create)() };
            if raw_ctx.is_null() {
                return Err("mpv_create devolvió nulo.".to_string());
            }
            let ctx = MpvCtx(raw_ctx);

            set_opt(&api, ctx, c"vo", c"libmpv");
            set_opt(&api, ctx, c"hwdec", c"auto-safe");
            set_opt(&api, ctx, c"vd-lavc-dr", c"yes");
            set_opt(&api, ctx, c"framedrop", c"vo");
            set_opt(&api, ctx, c"scale", c"bilinear");
            set_opt(&api, ctx, c"cscale", c"bilinear");
            set_opt(&api, ctx, c"dscale", c"bilinear");
            set_opt(&api, ctx, c"dither-depth", c"no");
            set_opt(&api, ctx, c"deband", c"no");
            set_opt(&api, ctx, c"correct-downscaling", c"no");
            set_opt(&api, ctx, c"sigmoid-upscaling", c"no");
            set_opt(&api, ctx, c"hr-seek", c"yes");
            set_opt(&api, ctx, c"hr-seek-framedrop", c"yes");
            set_opt(&api, ctx, c"cache", c"yes");
            set_opt(&api, ctx, c"demuxer-max-bytes", c"32MiB");
            set_opt(&api, ctx, c"demuxer-max-back-bytes", c"16MiB");
            set_opt(&api, ctx, c"idle", c"yes");
            set_opt(&api, ctx, c"keep-open", c"yes");
            set_opt(&api, ctx, c"osc", c"no");
            set_opt(&api, ctx, c"osd-level", c"0");
            set_opt(&api, ctx, c"input-default-bindings", c"no");
            set_opt(&api, ctx, c"input-vo-keyboard", c"no");

            let rc = unsafe { (api.initialize)(ctx.0) };
            if rc < 0 {
                unsafe {
                    (api.terminate_destroy)(ctx.0);
                }
                return Err(format!("mpv_initialize falló (código {rc})."));
            }

            let has_observe = if let Some(obs_fn) = api.observe_property {
                unsafe {
                    obs_fn(ctx.0, OBS_PAUSE, c"pause".as_ptr(), MPV_FORMAT_FLAG);
                    obs_fn(ctx.0, OBS_EOF, c"eof-reached".as_ptr(), MPV_FORMAT_FLAG);
                    obs_fn(ctx.0, OBS_MUTE, c"mute".as_ptr(), MPV_FORMAT_FLAG);
                    obs_fn(ctx.0, OBS_VOLUME, c"volume".as_ptr(), MPV_FORMAT_DOUBLE);
                    obs_fn(ctx.0, OBS_DURATION, c"duration".as_ptr(), MPV_FORMAT_DOUBLE);
                    obs_fn(ctx.0, OBS_TIME_POS, c"time-pos".as_ptr(), MPV_FORMAT_DOUBLE);
                    obs_fn(
                        ctx.0,
                        OBS_VIDEO_CODEC,
                        c"video-codec".as_ptr(),
                        MPV_FORMAT_STRING,
                    );
                    obs_fn(
                        ctx.0,
                        OBS_AUDIO_CODEC,
                        c"audio-codec-name".as_ptr(),
                        MPV_FORMAT_STRING,
                    );
                    obs_fn(ctx.0, OBS_FPS, c"container-fps".as_ptr(), MPV_FORMAT_DOUBLE);
                    obs_fn(
                        ctx.0,
                        OBS_VIDEO_W,
                        c"video-params/w".as_ptr(),
                        MPV_FORMAT_INT64,
                    );
                    obs_fn(
                        ctx.0,
                        OBS_VIDEO_H,
                        c"video-params/h".as_ptr(),
                        MPV_FORMAT_INT64,
                    );
                    obs_fn(
                        ctx.0,
                        OBS_VIDEO_OUT_W,
                        c"video-out-params/dw".as_ptr(),
                        MPV_FORMAT_INT64,
                    );
                    obs_fn(
                        ctx.0,
                        OBS_VIDEO_OUT_H,
                        c"video-out-params/dh".as_ptr(),
                        MPV_FORMAT_INT64,
                    );
                }
                true
            } else {
                false
            };

            if self.shutting_down.load(Ordering::Acquire) {
                unsafe {
                    (api.terminate_destroy)(ctx.0);
                }
                return Err("Reproductor de video cerrándose.".to_string());
            }

            let mut guard = self
                .inner
                .lock()
                .map_err(|_| "Estado MPV bloqueado.".to_string())?;
            if guard.is_some() || self.shutting_down.load(Ordering::Acquire) {
                unsafe {
                    (api.terminate_destroy)(ctx.0);
                }
                return if self.shutting_down.load(Ordering::Acquire) {
                    Err("Reproductor de video cerrándose.".to_string())
                } else {
                    Ok(())
                };
            }

            let visible = self.stage_visible.clone();
            let paused = Arc::new(AtomicBool::new(false));
            let eof_reached = Arc::new(AtomicBool::new(false));
            let stop = Arc::new(AtomicBool::new(false));
            let on_frame_ready: Arc<dyn Fn() + Send + Sync> = Arc::new(on_frame_ready);

            let vis_bg = visible.clone();
            let paused_bg = paused.clone();
            let eof_bg = eof_reached.clone();
            let stop_bg = stop.clone();
            let gen_bg = self.playback_gen.clone();
            let vout_w_bg = self.video_out_w.clone();
            let vout_h_bg = self.video_out_h.clone();
            let force_redraw_bg = self.force_redraw.clone();
            let ready_bg = on_frame_ready.clone();

            let poll_thread_res = std::thread::Builder::new()
                .name("azura-mpv-events".to_string())
                .spawn(move || {
                    let ctx = ctx;
                    let mut last_gen = gen_bg.load(Ordering::Acquire);
                    let mut state = MpvSnapshot {
                        playback_gen: last_gen,
                        volume: 100,
                        speed: 1.0,
                        ..MpvSnapshot::default()
                    };
                    let mut last_poll: Option<Instant> = None;
                    let mut last_time_emit: Option<Instant> = None;
                    let mut last_emitted_time: f64 = -1.0;
                    let mut last_snap: Option<MpvSnapshot> = None;
                    let mut was_hidden = true;

                    while !stop_bg.load(Ordering::Acquire) {
                        let is_vis = vis_bg.load(Ordering::Acquire);
                        let timeout = if has_observe {
                            -1.0
                        } else if is_vis {
                            0.03
                        } else {
                            -1.0
                        };
                        let ev = unsafe { (api.wait_event)(ctx.0, timeout) };
                        let (ev_id, userdata, data_ptr) = if ev.is_null() {
                            (0, 0, std::ptr::null_mut())
                        } else {
                            unsafe { ((*ev).event_id, (*ev).reply_userdata, (*ev).data) }
                        };
                        if ev_id == MPV_EVENT_SHUTDOWN {
                            break;
                        }
                        if stop_bg.load(Ordering::Acquire) {
                            break;
                        }

                        let cur_gen = gen_bg.load(Ordering::Acquire);
                        if cur_gen != last_gen {
                            last_gen = cur_gen;
                            state.playback_gen = cur_gen;
                            state.time_pos = 0.0;
                            state.duration = 0.0;
                            state.video_codec = None;
                            state.audio_codec = None;
                            state.fps = None;
                            state.video_w = None;
                            state.video_h = None;
                            last_emitted_time = -1.0;
                            last_snap = None;
                        }

                        let mut error_update: Option<Option<String>> = None;
                        let mut urgent_emit = false;
                        let mut time_changed = false;

                        if ev_id == MPV_EVENT_START_FILE {
                            eof_bg.store(false, Ordering::Release);
                            vout_w_bg.store(0, Ordering::Release);
                            vout_h_bg.store(0, Ordering::Release);
                            state.time_pos = 0.0;
                            state.duration = 0.0;
                            state.video_codec = None;
                            state.audio_codec = None;
                            state.fps = None;
                            state.video_w = None;
                            state.video_h = None;
                            last_emitted_time = -1.0;
                            error_update = Some(None);
                            urgent_emit = true;
                        } else if ev_id == MPV_EVENT_FILE_LOADED {
                            eof_bg.store(false, Ordering::Release);
                            state.time_pos = 0.0;
                            error_update = Some(None);
                            urgent_emit = true;
                        } else if ev_id == MPV_EVENT_END_FILE && !data_ptr.is_null() {
                            let end_info = unsafe { &*(data_ptr as *const MpvEventEndFile) };
                            if end_info.reason == MPV_END_FILE_REASON_ERROR && end_info.error < 0 {
                                error_update = Some(Some(format_mpv_error(&api, end_info.error)));
                                urgent_emit = true;
                            }
                        } else if has_observe
                            && ev_id == MPV_EVENT_PROPERTY_CHANGE
                            && !data_ptr.is_null()
                        {
                            let prop = unsafe { &*(data_ptr as *const MpvEventProperty) };
                            match userdata {
                                OBS_PAUSE => {
                                    if let Some(p) = unsafe { read_prop_flag(prop) } {
                                        paused_bg.store(p, Ordering::Release);
                                        if state.paused != p {
                                            state.paused = p;
                                            urgent_emit = true;
                                        }
                                        if p && vis_bg.load(Ordering::Acquire) {
                                            force_redraw_bg.store(true, Ordering::Release);
                                            ready_bg();
                                        }
                                    }
                                }
                                OBS_EOF => {
                                    if let Some(e) = unsafe { read_prop_flag(prop) } {
                                        eof_bg.store(e, Ordering::Release);
                                    }
                                }
                                OBS_MUTE => {
                                    if let Some(m) = unsafe { read_prop_flag(prop) }
                                        && state.muted != m
                                    {
                                        state.muted = m;
                                        urgent_emit = true;
                                    }
                                }
                                OBS_VOLUME => {
                                    if let Some(v) = unsafe { read_prop_double(prop) } {
                                        let vol_i = v.round().clamp(0.0, 100.0) as i32;
                                        if state.volume != vol_i {
                                            state.volume = vol_i;
                                            urgent_emit = true;
                                        }
                                    }
                                }
                                OBS_DURATION => {
                                    let dur =
                                        unsafe { read_prop_double(prop) }.unwrap_or(0.0).max(0.0);
                                    if (state.duration - dur).abs() >= 0.02 {
                                        state.duration = dur;
                                        urgent_emit = true;
                                    }
                                }
                                OBS_TIME_POS => {
                                    let pos =
                                        unsafe { read_prop_double(prop) }.unwrap_or(0.0).max(0.0);
                                    state.time_pos = pos;
                                    time_changed = true;
                                }
                                OBS_VIDEO_CODEC => {
                                    let codec = unsafe { read_prop_string(prop) };
                                    if state.video_codec != codec {
                                        state.video_codec = codec;
                                        urgent_emit = true;
                                    }
                                }
                                OBS_AUDIO_CODEC => {
                                    let codec = unsafe { read_prop_string(prop) };
                                    if state.audio_codec != codec {
                                        state.audio_codec = codec;
                                        urgent_emit = true;
                                    }
                                }
                                OBS_FPS => {
                                    let fps =
                                        unsafe { read_prop_double(prop) }.filter(|&f| f > 0.0);
                                    if state.fps != fps {
                                        state.fps = fps;
                                        urgent_emit = true;
                                    }
                                }
                                OBS_VIDEO_W => {
                                    let w = unsafe { read_prop_i64(prop) }
                                        .filter(|&v| v > 0)
                                        .map(|v| v as i32);
                                    if state.video_w != w {
                                        state.video_w = w;
                                        urgent_emit = true;
                                    }
                                }
                                OBS_VIDEO_H => {
                                    let h = unsafe { read_prop_i64(prop) }
                                        .filter(|&v| v > 0)
                                        .map(|v| v as i32);
                                    if state.video_h != h {
                                        state.video_h = h;
                                        urgent_emit = true;
                                    }
                                }
                                OBS_VIDEO_OUT_W => {
                                    if let Some(dw) = unsafe { read_prop_i64(prop) }
                                        .filter(|&v| v >= 2)
                                        .map(|v| v as u32)
                                        && vout_w_bg.swap(dw, Ordering::AcqRel) != dw
                                        && vis_bg.load(Ordering::Acquire)
                                    {
                                        force_redraw_bg.store(true, Ordering::Release);
                                        ready_bg();
                                    }
                                }
                                OBS_VIDEO_OUT_H => {
                                    if let Some(dh) = unsafe { read_prop_i64(prop) }
                                        .filter(|&v| v >= 2)
                                        .map(|v| v as u32)
                                        && vout_h_bg.swap(dh, Ordering::AcqRel) != dh
                                        && vis_bg.load(Ordering::Acquire)
                                    {
                                        force_redraw_bg.store(true, Ordering::Release);
                                        ready_bg();
                                    }
                                }
                                _ => {}
                            }
                        }

                        if !vis_bg.load(Ordering::Acquire) {
                            was_hidden = true;
                            last_snap = None;
                            continue;
                        }

                        if has_observe {
                            let became_visible = was_hidden;
                            was_hidden = false;
                            let now = Instant::now();
                            let emit_for_time = time_changed
                                && (state.paused
                                    || ((state.time_pos - last_emitted_time).abs() >= 0.016
                                        && last_time_emit.is_none_or(|prev| {
                                            now.duration_since(prev) >= Duration::from_millis(16)
                                        })));
                            if urgent_emit || became_visible || emit_for_time {
                                if time_changed || became_visible || urgent_emit {
                                    last_time_emit = Some(now);
                                    last_emitted_time = state.time_pos;
                                }
                                let mut snap = state.clone();
                                snap.playback_gen = gen_bg.load(Ordering::Acquire);
                                snap.error_update = error_update;
                                on_snapshot(snap);
                            }
                            continue;
                        }

                        let now = Instant::now();
                        if error_update.is_none()
                            && ev_id != 0
                            && last_poll.is_some_and(|prev| {
                                now.duration_since(prev) < Duration::from_millis(32)
                            })
                        {
                            continue;
                        }
                        last_poll = Some(now);

                        let is_paused = get_flag(&api, ctx, c"pause").unwrap_or(false);
                        let is_eof = get_flag(&api, ctx, c"eof-reached").unwrap_or(false);
                        paused_bg.store(is_paused, Ordering::Release);
                        eof_bg.store(is_eof, Ordering::Release);

                        let snap = MpvSnapshot {
                            playback_gen: gen_bg.load(Ordering::Acquire),
                            paused: is_paused,
                            muted: get_flag(&api, ctx, c"mute").unwrap_or(false),
                            looping: get_string(&api, ctx, c"loop-file")
                                .is_some_and(|s| s == "inf" || s == "force" || s == "yes"),
                            volume: get_double(&api, ctx, c"volume").unwrap_or(100.0).round()
                                as i32,
                            speed: get_double(&api, ctx, c"speed").unwrap_or(1.0),
                            time_pos: get_double(&api, ctx, c"time-pos").unwrap_or(0.0).max(0.0),
                            duration: get_double(&api, ctx, c"duration").unwrap_or(0.0).max(0.0),
                            error_update,
                            ..MpvSnapshot::default()
                        };
                        if snap.error_update.is_some()
                            || last_snap
                                .as_ref()
                                .is_none_or(|prev| snap_differs(prev, &snap))
                        {
                            last_snap = Some(MpvSnapshot {
                                error_update: None,
                                ..snap.clone()
                            });
                            on_snapshot(snap);
                        }
                    }
                });

            let poll_thread = match poll_thread_res {
                Ok(h) => Some(h),
                Err(e) => {
                    unsafe {
                        (api.terminate_destroy)(ctx.0);
                    }
                    return Err(format!("No se pudo iniciar el hilo de eventos MPV: {e}"));
                }
            };

            *guard = Some(ActiveMpv {
                api,
                ctx,
                visible,
                paused,
                eof_reached,
                stop,
                on_frame_ready: on_frame_ready.clone(),
                poll_thread,
            });
            drop(guard);

            // Dispara un redraw inicial para enlazar `mpv_render_context("opengl")` proactivamente.
            on_frame_ready();
            Ok(())
        }

        pub fn load_file(&self, path: &str, volume: i32, muted: bool, looping: bool) -> u64 {
            let next_gen = self
                .playback_gen
                .fetch_add(1, Ordering::SeqCst)
                .wrapping_add(1);
            self.video_out_w.store(0, Ordering::Release);
            self.video_out_h.store(0, Ordering::Release);
            self.frame_dirty.store(true, Ordering::Release);
            self.force_redraw.store(true, Ordering::Release);
            self.frame_notify_pending.store(false, Ordering::SeqCst);
            if let Ok(guard) = self.inner.lock()
                && let Some(m) = guard.as_ref()
            {
                m.paused.store(false, Ordering::Release);
                m.eof_reached.store(false, Ordering::Release);
                set_double(&m.api, m.ctx, c"volume", volume.clamp(0, 100) as f64);
                set_flag(&m.api, m.ctx, c"mute", muted);
                set_double(&m.api, m.ctx, c"speed", 1.0);
                run_cmd_async_cstr(
                    &m.api,
                    m.ctx,
                    &[c"set", c"loop-file", if looping { c"inf" } else { c"no" }],
                );
                run_cmd_async(&m.api, m.ctx, &["loadfile", path, "replace"]);
                set_flag(&m.api, m.ctx, c"pause", false);
                unsafe {
                    (m.api.wakeup)(m.ctx.0);
                }
            }
            next_gen
        }

        /// En OpenGL *zero-copy* los pases ocurren sincronizados con `BeforeRendering`,
        /// así que solo marcamos `force_redraw` tras transiciones de ventana/fullscreen.
        pub fn begin_window_transition(&self, _duration: Duration) {
            self.force_redraw.store(true, Ordering::Release);
        }

        /// Actualiza el tamaño físico del lienzo de video de forma 100 % no bloqueante en el
        /// hilo UI y solicita el siguiente redibujo en `BeforeRendering`.
        pub fn set_stage_visible(&self, w: u32, h: u32) {
            let nw = w.max(2);
            let nh = h.max(2);
            let prev_w = self.target_w.swap(nw, Ordering::AcqRel);
            let prev_h = self.target_h.swap(nh, Ordering::AcqRel);
            let was_visible = self.stage_visible.swap(true, Ordering::AcqRel);
            let resized = prev_w != nw || prev_h != nh;
            if !was_visible || resized {
                self.force_redraw.store(true, Ordering::Release);
            }
            self.frame_notify_pending.store(false, Ordering::SeqCst);

            if !was_visible
                && let Ok(guard) = self.inner.try_lock()
                && let Some(m) = guard.as_ref()
            {
                unsafe {
                    (m.api.wakeup)(m.ctx.0);
                }
            }
        }

        pub fn hide_and_stop(&self) {
            self.stage_visible.store(false, Ordering::Release);
            self.video_out_w.store(0, Ordering::Release);
            self.video_out_h.store(0, Ordering::Release);
            self.frame_dirty.store(false, Ordering::Release);
            self.force_redraw.store(false, Ordering::Release);
            self.release_gl_targets.store(true, Ordering::Release);
            self.playback_gen.fetch_add(1, Ordering::SeqCst);
            self.frame_notify_pending.store(false, Ordering::SeqCst);
            if let Ok(guard) = self.inner.lock()
                && let Some(m) = guard.as_ref()
            {
                m.visible.store(false, Ordering::Release);
                m.paused.store(true, Ordering::Release);
                m.eof_reached.store(false, Ordering::Release);
                set_flag(&m.api, m.ctx, c"pause", true);
                run_cmd_async_cstr(&m.api, m.ctx, &[c"stop"]);
                unsafe {
                    (m.api.wakeup)(m.ctx.0);
                }
            }
        }

        /// Pausa la reproducción dejando congelado el último fotograma GPU (sin pantalla negra).
        pub fn pause_only(&self) {
            if let Ok(guard) = self.inner.lock()
                && let Some(m) = guard.as_ref()
            {
                m.paused.store(true, Ordering::Release);
                set_flag(&m.api, m.ctx, c"pause", true);
                unsafe {
                    (m.api.wakeup)(m.ctx.0);
                }
            }
        }

        /// Detiene la reproducción síncronamente y espera (acotado) a que `libmpv` cierre el
        /// descriptor de archivo en Windows (`idle-active == true`), evitando bloqueos al borrar.
        pub fn stop_sync(&self) {
            self.stage_visible.store(false, Ordering::Release);
            self.video_out_w.store(0, Ordering::Release);
            self.video_out_h.store(0, Ordering::Release);
            self.frame_dirty.store(false, Ordering::Release);
            self.force_redraw.store(false, Ordering::Release);
            self.release_gl_targets.store(true, Ordering::Release);
            self.playback_gen.fetch_add(1, Ordering::SeqCst);
            self.frame_notify_pending.store(false, Ordering::SeqCst);
            let issued = {
                let Ok(guard) = self.inner.lock() else {
                    return;
                };
                let Some(m) = guard.as_ref() else {
                    return;
                };
                m.visible.store(false, Ordering::Release);
                m.paused.store(true, Ordering::Release);
                m.eof_reached.store(false, Ordering::Release);
                set_flag(&m.api, m.ctx, c"pause", true);
                run_cmd_sync_cstr(&m.api, m.ctx, &[c"stop"]);
                unsafe {
                    (m.api.wakeup)(m.ctx.0);
                }
                true
            };
            if !issued {
                return;
            }
            let deadline = Instant::now() + Duration::from_millis(600);
            while Instant::now() < deadline {
                if self.shutting_down.load(Ordering::Acquire) {
                    return;
                }
                let is_idle = {
                    let Ok(guard) = self.inner.lock() else {
                        return;
                    };
                    let Some(m) = guard.as_ref() else {
                        return;
                    };
                    get_flag(&m.api, m.ctx, c"idle-active").unwrap_or(false)
                };
                if is_idle {
                    break;
                }
                std::thread::sleep(Duration::from_millis(12));
            }
        }

        pub fn toggle_pause(&self) -> bool {
            if let Ok(guard) = self.inner.lock()
                && let Some(m) = guard.as_ref()
            {
                let cur = m.paused.load(Ordering::Acquire);
                let eof = m.eof_reached.load(Ordering::Acquire);
                if cur && eof {
                    m.eof_reached.store(false, Ordering::Release);
                    m.paused.store(false, Ordering::Release);
                    run_cmd_async_cstr(&m.api, m.ctx, &[c"seek", c"0", c"absolute"]);
                    set_flag(&m.api, m.ctx, c"pause", false);
                    return false;
                }
                let next = !cur;
                m.paused.store(next, Ordering::Release);
                set_flag(&m.api, m.ctx, c"pause", next);
                return next;
            }
            false
        }

        pub fn seek_keyframes(&self, seconds: f64) {
            if let Ok(guard) = self.inner.lock()
                && let Some(m) = guard.as_ref()
            {
                let s = format!("{:.3}", seconds.max(0.0));
                run_cmd_async(&m.api, m.ctx, &["seek", &s, "absolute+keyframes"]);
            }
        }

        pub fn seek_absolute(&self, seconds: f64) {
            if let Ok(guard) = self.inner.lock()
                && let Some(m) = guard.as_ref()
            {
                let s = format!("{:.3}", seconds.max(0.0));
                run_cmd_async(&m.api, m.ctx, &["seek", &s, "absolute"]);
            }
        }

        pub fn seek_relative(&self, delta: f64) {
            if let Ok(guard) = self.inner.lock()
                && let Some(m) = guard.as_ref()
            {
                let s = format!("{:.3}", delta);
                run_cmd_async(&m.api, m.ctx, &["seek", &s, "relative"]);
            }
        }

        pub fn set_volume(&self, vol: i32, muted: bool) {
            if let Ok(guard) = self.inner.lock()
                && let Some(m) = guard.as_ref()
            {
                set_double(&m.api, m.ctx, c"volume", vol.clamp(0, 100) as f64);
                set_flag(&m.api, m.ctx, c"mute", muted);
            }
        }

        pub fn set_mute(&self, muted: bool) {
            if let Ok(guard) = self.inner.lock()
                && let Some(m) = guard.as_ref()
            {
                set_flag(&m.api, m.ctx, c"mute", muted);
            }
        }

        pub fn set_speed(&self, speed: f64) {
            if let Ok(guard) = self.inner.lock()
                && let Some(m) = guard.as_ref()
            {
                set_double(&m.api, m.ctx, c"speed", speed);
            }
        }

        pub fn set_loop(&self, enabled: bool) {
            if let Ok(guard) = self.inner.lock()
                && let Some(m) = guard.as_ref()
            {
                run_cmd_async_cstr(
                    &m.api,
                    m.ctx,
                    &[c"set", c"loop-file", if enabled { c"inf" } else { c"no" }],
                );
            }
        }

        pub fn frame_step(&self) {
            if let Ok(guard) = self.inner.lock()
                && let Some(m) = guard.as_ref()
            {
                m.paused.store(true, Ordering::Release);
                run_cmd_async_cstr(&m.api, m.ctx, &[c"frame-step"]);
            }
        }

        pub fn frame_back_step(&self) {
            if let Ok(guard) = self.inner.lock()
                && let Some(m) = guard.as_ref()
            {
                m.paused.store(true, Ordering::Release);
                run_cmd_async_cstr(&m.api, m.ctx, &[c"frame-back-step"]);
            }
        }

        /// Lista todas las pistas de tipo `"audio"` o `"sub"` del archivo actual.
        pub fn list_tracks(&self, kind: &str) -> Vec<(i32, String, bool)> {
            let Ok(guard) = self.inner.lock() else {
                return Vec::new();
            };
            let Some(m) = guard.as_ref() else {
                return Vec::new();
            };

            let count: usize = get_string(&m.api, m.ctx, c"track-list/count")
                .and_then(|s| s.parse().ok())
                .unwrap_or(0)
                .min(64);

            let mut tracks = Vec::new();
            let mut any_selected = false;

            for i in 0..count {
                let Ok(type_key) = CString::new(format!("track-list/{i}/type")) else {
                    continue;
                };
                if get_string(&m.api, m.ctx, &type_key).as_deref() != Some(kind) {
                    continue;
                }
                let Ok(id_key) = CString::new(format!("track-list/{i}/id")) else {
                    continue;
                };
                let Some(id) =
                    get_string(&m.api, m.ctx, &id_key).and_then(|s| s.parse::<i32>().ok())
                else {
                    continue;
                };
                let lang = CString::new(format!("track-list/{i}/lang"))
                    .ok()
                    .and_then(|k| get_string(&m.api, m.ctx, &k));
                let title = CString::new(format!("track-list/{i}/title"))
                    .ok()
                    .and_then(|k| get_string(&m.api, m.ctx, &k));
                let selected = CString::new(format!("track-list/{i}/selected"))
                    .ok()
                    .and_then(|k| get_string(&m.api, m.ctx, &k))
                    .is_some_and(|v| v == "yes");

                if selected {
                    any_selected = true;
                }

                let label = match (lang, title) {
                    (Some(l), Some(t)) if !t.eq_ignore_ascii_case(&l) => {
                        format!("#{id} · {l} · {t}")
                    }
                    (Some(l), _) => format!("#{id} · {l}"),
                    (None, Some(t)) => format!("#{id} · {t}"),
                    (None, None) => format!("Pista #{id}"),
                };
                tracks.push((id, label, selected));
            }

            if kind == "sub" {
                tracks.insert(0, (0, "Desactivados".to_string(), !any_selected));
            } else if !tracks.is_empty() {
                tracks.insert(0, (0, "Sin audio".to_string(), !any_selected));
            }
            tracks
        }

        /// Selecciona explícitamente una pista de audio (`aid`) o subtítulos (`sid`), o la desactiva si `id <= 0`.
        pub fn set_track(&self, kind: &str, id: i32) {
            if let Ok(guard) = self.inner.lock()
                && let Some(m) = guard.as_ref()
            {
                let prop = if kind == "audio" { "aid" } else { "sid" };
                let val = if id <= 0 {
                    "no".to_string()
                } else {
                    id.to_string()
                };
                run_cmd_async(&m.api, m.ctx, &["set", prop, &val]);
            }
        }

        fn shutdown_locked(&self) {
            self.stage_visible.store(false, Ordering::Release);
            let taken = match self.inner.lock() {
                Ok(mut g) => g.take(),
                Err(p) => p.into_inner().take(),
            };
            if let Some(mut m) = taken {
                m.visible.store(false, Ordering::Release);
                m.stop.store(true, Ordering::Release);
                unsafe {
                    (m.api.wakeup)(m.ctx.0);
                }
                if let Some(h) = m.poll_thread.take() {
                    let _ = h.join();
                }
                unsafe {
                    (m.api.terminate_destroy)(m.ctx.0);
                }
            }
        }

        pub fn shutdown(&self) {
            self.shutting_down.store(true, Ordering::Release);
            let _guard = match self.init_lock.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            self.shutdown_locked();
        }
    }

    impl Drop for MpvPlayer {
        fn drop(&mut self) {
            self.shutdown();
        }
    }
}

#[cfg(not(target_os = "windows"))]
mod imp {
    use super::*;

    #[derive(Default)]
    pub struct MpvPlayer;

    pub fn preload_libmpv() {}

    impl MpvPlayer {
        pub fn attach_opengl(&self, _get_proc_address: &dyn Fn(&CStr) -> *const c_void) {}
        pub fn detach_opengl(&self) {}
        pub fn on_before_rendering(
            &self,
            _get_proc_address: &dyn Fn(&CStr) -> *const c_void,
        ) -> Option<(u64, SlintImage)> {
            None
        }
        pub fn on_after_rendering(&self) {}
        pub fn is_started(&self) -> bool {
            false
        }
        pub fn clear_frame_notify_pending(&self) {}
        pub fn init_render<F, R>(&self, _on_snapshot: F, _on_frame_ready: R) -> Result<(), String>
        where
            F: Fn(MpvSnapshot) + Send + Sync + 'static,
            R: Fn() + Send + Sync + 'static,
        {
            Err("Reproductor embebido libmpv implementado para Windows.".to_string())
        }
        pub fn load_file(&self, _path: &str, _volume: i32, _muted: bool, _looping: bool) -> u64 {
            0
        }
        pub fn begin_window_transition(&self, _duration: Duration) {}
        pub fn set_stage_visible(&self, _w: u32, _h: u32) {}
        pub fn hide_and_stop(&self) {}
        pub fn pause_only(&self) {}
        pub fn stop_sync(&self) {}
        pub fn toggle_pause(&self) -> bool {
            false
        }
        pub fn seek_keyframes(&self, _seconds: f64) {}
        pub fn seek_absolute(&self, _seconds: f64) {}
        pub fn seek_relative(&self, _delta: f64) {}
        pub fn set_volume(&self, _vol: i32, _muted: bool) {}
        pub fn set_mute(&self, _muted: bool) {}
        pub fn set_speed(&self, _speed: f64) {}
        pub fn set_loop(&self, _enabled: bool) {}
        pub fn frame_step(&self) {}
        pub fn frame_back_step(&self) {}
        pub fn list_tracks(&self, _kind: &str) -> Vec<(i32, String, bool)> {
            Vec::new()
        }
        pub fn set_track(&self, _kind: &str, _id: i32) {}
        pub fn shutdown(&self) {}
    }
}

pub use imp::{MpvPlayer, preload_libmpv};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compute_render_dims_avoids_upscaling_and_letterboxing() {
        // Video 720p en pantalla 1080p: nunca escala hacia arriba en el FBO
        assert_eq!(
            compute_render_dims(1920, 1080, 1280, 720, 8192),
            (1280, 720)
        );
        // Video vertical 1080x1920 en pantalla 1080p: sin barras negras laterales
        assert_eq!(
            compute_render_dims(1920, 1080, 1080, 1920, 8192),
            (608, 1080)
        );
        // Video 4K en pantalla 1080p: ajusta al viewport
        assert_eq!(
            compute_render_dims(1920, 1080, 3840, 2160, 8192),
            (1920, 1080)
        );
        // Video 4K en pantalla 4K: conserva 4K nativo en GPU
        assert_eq!(
            compute_render_dims(3840, 2160, 3840, 2160, 8192),
            (3840, 2160)
        );
        // Sin dimensiones nativas aún: usa el viewport alineado a par
        assert_eq!(compute_render_dims(1367, 769, 0, 0, 8192), (1366, 768));
    }

    #[test]
    fn mpv_shutdown_is_idempotent_and_blocks_future_init() {
        let mpv = MpvPlayer::default();
        assert!(!mpv.is_started());
        mpv.clear_frame_notify_pending();
        let g1 = mpv.load_file("a.mp4", 80, false, false);
        let g2 = mpv.load_file("b.mp4", 80, false, false);
        assert_ne!(g1, g2);
        mpv.stop_sync();
        mpv.shutdown();
        mpv.shutdown();
        assert!(mpv.init_render(|_| {}, || {}).is_err());
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn mpv_core_initializes_and_shuts_down_cleanly() {
        let mpv = MpvPlayer::default();
        let res = mpv.init_render(|_| {}, || {});
        assert!(res.is_ok(), "init_render falló: {res:?}");
        assert!(mpv.is_started());
        mpv.set_stage_visible(1280, 720);
        mpv.pause_only();
        mpv.hide_and_stop();
        mpv.shutdown();
        assert!(!mpv.is_started());
    }
}
