#[cfg(target_os = "windows")]
mod imp {
    use crate::thumbs::{DecodedThumb, ThumbCancelToken};
    use fast_image_resize::images::Image;
    use fast_image_resize::{PixelType, ResizeAlg, ResizeOptions, Resizer};
    use slint::{Rgba8Pixel, SharedPixelBuffer};
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::ffi::c_void;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Condvar, Mutex, OnceLock, mpsc};
    use std::thread::JoinHandle;
    use std::time::{Duration, Instant};
    use windows::Win32::Foundation::{HWND, S_FALSE, S_OK, SIZE};
    use windows::Win32::Graphics::Gdi::{
        BITMAP, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, DIB_RGB_COLORS, DeleteDC,
        DeleteObject, GetDIBits, GetObjectW, HBITMAP, HDC, HGDIOBJ,
    };
    use windows::Win32::System::Com::{
        COINIT_APARTMENTTHREADED, CoFreeUnusedLibraries, CoInitializeEx, CoUninitialize, IBindCtx,
    };
    use windows::Win32::UI::Shell::{
        IShellItemImageFactory, SHCreateItemFromParsingName, SIIGBF, SIIGBF_INCACHEONLY,
        SIIGBF_RESIZETOFIT, SIIGBF_THUMBNAILONLY,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, TranslateMessage,
    };
    use windows::core::HSTRING;

    const SHELL_WORKERS: usize = 4;
    const MAX_SHELL_QUEUE: usize = 64;
    const MAX_VIEWER_SHELL_QUEUE: usize = 16;
    const MAX_SHELL_IMAGE_DIM: u32 = 16_384;
    const MAX_SHELL_IMAGE_BYTES: usize = 256 * 1024 * 1024;
    const FREE_LIBS_IDLE_SECS: u64 = 20;
    const FREE_LIBS_MAX_JOBS: u32 = 512;
    const STA_WAIT_SLICE_MS: u64 = 250;
    const DISPATCH_TIMEOUT_SECS: u64 = 15;
    const CACHE_ONLY_DISPATCH_TIMEOUT_MS: u64 = 1200;

    #[inline]
    pub(super) fn build_shell_image_flags(cache_only: bool) -> SIIGBF {
        if cache_only {
            SIIGBF_INCACHEONLY | SIIGBF_THUMBNAILONLY | SIIGBF_RESIZETOFIT
        } else {
            SIIGBF_THUMBNAILONLY | SIIGBF_RESIZETOFIT
        }
    }

    thread_local! {
        static SHELL_RESIZER: RefCell<Resizer> = RefCell::new(Resizer::new());
    }

    struct HBitmapGuard(HBITMAP);
    impl Drop for HBitmapGuard {
        fn drop(&mut self) {
            if !self.0.0.is_null() {
                let _ = unsafe { DeleteObject(HGDIOBJ(self.0.0)) };
            }
        }
    }

    enum ShellOutput {
        Thumb(DecodedThumb),
        RgbaVec(u32, u32, Vec<u8>),
    }

    struct ShellJob {
        source: PathBuf,
        max_size: u32,
        want_thumb: bool,
        cache_only: bool,
        seq: u64,
        cancel: Option<ThumbCancelToken>,
        reply: mpsc::SyncSender<Result<ShellOutput, String>>,
    }

    struct ShellQueueState {
        viewer_jobs: VecDeque<ShellJob>,
        thumb_jobs: Vec<ShellJob>,
        next_seq: u64,
        alive_workers: usize,
        shutting_down: bool,
    }

    struct ShellQueue {
        state: Mutex<ShellQueueState>,
        cv: Condvar,
    }

    struct ShellPool {
        queue: Arc<ShellQueue>,
        handles: Mutex<Vec<JoinHandle<()>>>,
    }

    static POOL: OnceLock<ShellPool> = OnceLock::new();

    unsafe fn pump_sta_messages() {
        let mut msg = MSG::default();
        while unsafe { PeekMessageW(&mut msg, HWND::default(), 0, 0, PM_REMOVE) }.as_bool() {
            unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }

    struct WorkerAliveGuard {
        queue: Arc<ShellQueue>,
    }

    fn sweep_cancelled_thumb_jobs(jobs: &mut Vec<ShellJob>, out: &mut Vec<ShellJob>) {
        let mut i = 0;
        while i < jobs.len() {
            if jobs[i].cancel.as_ref().is_some_and(|c| c.is_cancelled()) {
                out.push(jobs.swap_remove(i));
            } else {
                i += 1;
            }
        }
    }

    fn best_thumb_job_index(jobs: &[ShellJob]) -> usize {
        let mut best_idx = 0usize;
        let mut best_key = (
            jobs[0]
                .cancel
                .as_ref()
                .map_or(0, ThumbCancelToken::distance_from_center),
            std::cmp::Reverse(jobs[0].seq),
        );
        for (idx, job) in jobs.iter().enumerate().skip(1) {
            let key = (
                job.cancel
                    .as_ref()
                    .map_or(0, ThumbCancelToken::distance_from_center),
                std::cmp::Reverse(job.seq),
            );
            if key < best_key {
                best_key = key;
                best_idx = idx;
            }
        }
        best_idx
    }

    fn worst_thumb_job_index(jobs: &[ShellJob]) -> usize {
        let mut worst_idx = 0usize;
        let mut worst_key = (
            jobs[0]
                .cancel
                .as_ref()
                .map_or(0, ThumbCancelToken::distance_from_center),
            std::cmp::Reverse(jobs[0].seq),
        );
        for (idx, job) in jobs.iter().enumerate().skip(1) {
            let key = (
                job.cancel
                    .as_ref()
                    .map_or(0, ThumbCancelToken::distance_from_center),
                std::cmp::Reverse(job.seq),
            );
            if key > worst_key {
                worst_key = key;
                worst_idx = idx;
            }
        }
        worst_idx
    }

    impl Drop for WorkerAliveGuard {
        fn drop(&mut self) {
            let mut drained = Vec::new();
            if let Ok(mut st) = self.queue.state.lock() {
                st.alive_workers = st.alive_workers.saturating_sub(1);
                if st.alive_workers == 0 {
                    while let Some(j) = st.viewer_jobs.pop_front() {
                        drained.push(j);
                    }
                    drained.append(&mut st.thumb_jobs);
                }
                self.queue.cv.notify_all();
            }
            for j in drained {
                let _ = j
                    .reply
                    .send(Err("Worker de Windows Shell cerrado.".to_string()));
            }
        }
    }

    fn pool() -> &'static ShellPool {
        POOL.get_or_init(|| {
            let queue = Arc::new(ShellQueue {
                state: Mutex::new(ShellQueueState {
                    viewer_jobs: VecDeque::new(),
                    thumb_jobs: Vec::new(),
                    next_seq: 0,
                    alive_workers: 0,
                    shutting_down: false,
                }),
                cv: Condvar::new(),
            });

            let mut handles = Vec::with_capacity(SHELL_WORKERS);
            for idx in 0..SHELL_WORKERS {
                let q = queue.clone();
                if let Ok(mut st) = q.state.lock() {
                    st.alive_workers += 1;
                }
                let spawned = std::thread::Builder::new()
                    .name(format!("azura-shell-{idx}"))
                    .spawn(move || {
                        let _alive = WorkerAliveGuard { queue: q.clone() };
                        struct ComStaGuard(bool);
                        impl Drop for ComStaGuard {
                            fn drop(&mut self) {
                                if self.0 {
                                    unsafe {
                                        CoFreeUnusedLibraries();
                                        CoUninitialize();
                                    }
                                }
                            }
                        }
                        struct HdcGuard(HDC);
                        impl Drop for HdcGuard {
                            fn drop(&mut self) {
                                if !self.0.0.is_null() {
                                    unsafe {
                                        let _ = DeleteDC(self.0);
                                    }
                                }
                            }
                        }

                        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
                        if hr.is_err() {
                            return;
                        }
                        let _com = ComStaGuard(hr == S_OK || hr == S_FALSE);
                        let mem_dc = HdcGuard(unsafe { CreateCompatibleDC(HDC::default()) });
                        let mut processed_since_free: u32 = 0;
                        let mut last_activity = Instant::now();

                        'worker: loop {
                            unsafe { pump_sta_messages() };
                            let mut stale_batch: Vec<ShellJob> = Vec::new();
                            let job = {
                                let Ok(mut st) = q.state.lock() else {
                                    break 'worker;
                                };
                                loop {
                                    if st.shutting_down {
                                        break 'worker;
                                    }
                                    if let Some(j) = st.viewer_jobs.pop_front() {
                                        break j;
                                    }
                                    sweep_cancelled_thumb_jobs(&mut st.thumb_jobs, &mut stale_batch);
                                    if !st.thumb_jobs.is_empty() {
                                        let best = best_thumb_job_index(&st.thumb_jobs);
                                        break st.thumb_jobs.swap_remove(best);
                                    }
                                    if !stale_batch.is_empty() {
                                        drop(st);
                                        for s in stale_batch.drain(..) {
                                            let _ = s.reply.send(Err("stale".to_string()));
                                        }
                                        let Ok(g2) = q.state.lock() else {
                                            break 'worker;
                                        };
                                        st = g2;
                                        continue;
                                    }
                                    let Ok((g, _)) = q.cv.wait_timeout(
                                        st,
                                        Duration::from_millis(STA_WAIT_SLICE_MS),
                                    ) else {
                                        break 'worker;
                                    };
                                    st = g;
                                    if st.shutting_down {
                                        break 'worker;
                                    }
                                    if st.viewer_jobs.is_empty() && st.thumb_jobs.is_empty() {
                                        drop(st);
                                        unsafe { pump_sta_messages() };
                                        if processed_since_free > 0
                                            && last_activity.elapsed()
                                                >= Duration::from_secs(FREE_LIBS_IDLE_SECS)
                                        {
                                            unsafe { CoFreeUnusedLibraries() };
                                            processed_since_free = 0;
                                        }
                                        let Ok(g2) = q.state.lock() else {
                                            break 'worker;
                                        };
                                        st = g2;
                                    }
                                }
                            };
                            for s in stale_batch.drain(..) {
                                let _ = s.reply.send(Err("stale".to_string()));
                            }

                            if job.cancel.as_ref().is_some_and(|c| c.is_cancelled()) {
                                let _ = job.reply.send(Err("stale".to_string()));
                                continue 'worker;
                            }

                            let res = extract_on_sta(
                                mem_dc.0,
                                &job.source,
                                job.max_size,
                                job.want_thumb,
                                job.cache_only,
                                job.cancel.as_ref(),
                            );
                            let _ = job.reply.send(res);
                            unsafe { pump_sta_messages() };

                            last_activity = Instant::now();
                            processed_since_free = processed_since_free.saturating_add(1);
                            if processed_since_free >= FREE_LIBS_MAX_JOBS {
                                unsafe { CoFreeUnusedLibraries() };
                                processed_since_free = 0;
                            }
                        }
                    });
                match spawned {
                    Ok(h) => handles.push(h),
                    Err(_) => {
                        if let Ok(mut st) = queue.state.lock() {
                            st.alive_workers = st.alive_workers.saturating_sub(1);
                        }
                    }
                }
            }

            ShellPool {
                queue,
                handles: Mutex::new(handles),
            }
        })
    }

    pub fn shutdown() {
        let Some(p) = POOL.get() else {
            return;
        };
        let deadline = Instant::now() + Duration::from_millis(1500);
        let all_exited = if let Ok(mut st) = p.queue.state.lock() {
            st.shutting_down = true;
            while let Some(j) = st.viewer_jobs.pop_front() {
                let _ = j
                    .reply
                    .send(Err("Pool de Windows Shell cerrándose.".to_string()));
            }
            for j in st.thumb_jobs.drain(..) {
                let _ = j
                    .reply
                    .send(Err("Pool de Windows Shell cerrándose.".to_string()));
            }
            p.queue.cv.notify_all();
            while st.alive_workers > 0 {
                let rem = deadline.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    break;
                }
                let Ok((g, _)) = p.queue.cv.wait_timeout(st, rem) else {
                    return;
                };
                st = g;
            }
            st.alive_workers == 0
        } else {
            false
        };
        let handles = p
            .handles
            .lock()
            .ok()
            .map(|mut g| std::mem::take(&mut *g))
            .unwrap_or_default();
        // Si alguna extensión de Shell de terceros quedó colgada en COM, no bloquear la salida del proceso.
        if all_exited {
            for h in handles {
                let _ = h.join();
            }
        }
    }

    pub fn purge_stale_thumbs() {
        let Some(p) = POOL.get() else {
            return;
        };
        let mut stale = Vec::new();
        if let Ok(mut st) = p.queue.state.lock() {
            sweep_cancelled_thumb_jobs(&mut st.thumb_jobs, &mut stale);
        }
        for j in stale {
            let _ = j.reply.send(Err("stale".to_string()));
        }
    }

    fn dispatch(
        source: &Path,
        max_size: u32,
        is_viewer_priority: bool,
        want_thumb: bool,
        cache_only: bool,
        cancel: Option<ThumbCancelToken>,
    ) -> Result<ShellOutput, String> {
        if cancel.as_ref().is_some_and(|c| c.is_cancelled()) {
            return Err("stale".to_string());
        }
        let clamped_size = max_size.clamp(1, 4096);
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        let p = pool();
        let mut evicted: Vec<ShellJob> = Vec::new();
        {
            let Ok(mut st) = p.queue.state.lock() else {
                return Err("Pool de Windows Shell no disponible.".to_string());
            };
            if st.shutting_down || st.alive_workers == 0 {
                return Err("Pool de Windows Shell no disponible.".to_string());
            }
            let seq = st.next_seq;
            st.next_seq = st.next_seq.wrapping_add(1);
            let job = ShellJob {
                source: source.to_path_buf(),
                max_size: clamped_size,
                want_thumb,
                cache_only,
                seq,
                cancel,
                reply: reply_tx,
            };
            if is_viewer_priority {
                // Cola prioritaria exclusiva del visor HD: nunca expulsada por ráfagas de scroll
                st.viewer_jobs.push_front(job);
                while st.viewer_jobs.len() > MAX_VIEWER_SHELL_QUEUE {
                    if let Some(stale) = st.viewer_jobs.pop_back() {
                        evicted.push(stale);
                    }
                }
            } else {
                // Prioridad al viewport con purga instantánea de cancelados y descarte del más lejano
                st.thumb_jobs.push(job);
                if st.thumb_jobs.len() > MAX_SHELL_QUEUE {
                    sweep_cancelled_thumb_jobs(&mut st.thumb_jobs, &mut evicted);
                    while st.thumb_jobs.len() > MAX_SHELL_QUEUE {
                        let worst = worst_thumb_job_index(&st.thumb_jobs);
                        evicted.push(st.thumb_jobs.swap_remove(worst));
                    }
                }
            }
            p.queue.cv.notify_one();
        }
        for stale in evicted {
            let _ = stale.reply.send(Err("stale".to_string()));
        }
        let timeout = if cache_only {
            Duration::from_millis(CACHE_ONLY_DISPATCH_TIMEOUT_MS)
        } else {
            Duration::from_secs(DISPATCH_TIMEOUT_SECS)
        };
        reply_rx
            .recv_timeout(timeout)
            .map_err(|_| "Tiempo de espera agotado en Windows Shell.".to_string())?
    }

    pub fn generate_thumb(
        source: &Path,
        max_size: u32,
        cancel: Option<ThumbCancelToken>,
    ) -> Result<DecodedThumb, String> {
        match dispatch(source, max_size, false, true, false, cancel)? {
            ShellOutput::Thumb(t) => Ok(t),
            ShellOutput::RgbaVec(w, h, rgba) => Ok(DecodedThumb::from_rgba_slice(w, h, &rgba)),
        }
    }

    /// Consulta rápida únicamente en la caché de miniaturas del Explorador de Windows (`SIIGBF_INCACHEONLY`):
    /// nunca bloquea ejecutando extractores de video/codec lentos; si no está cacheada devuelve error inmediato.
    pub fn generate_thumb_cache_only(
        source: &Path,
        max_size: u32,
        cancel: Option<ThumbCancelToken>,
    ) -> Result<DecodedThumb, String> {
        match dispatch(source, max_size, false, true, true, cancel)? {
            ShellOutput::Thumb(t) => Ok(t),
            ShellOutput::RgbaVec(w, h, rgba) => Ok(DecodedThumb::from_rgba_slice(w, h, &rgba)),
        }
    }

    pub fn extract_rgba_image(source: &Path, max_size: u32) -> Result<(u32, u32, Vec<u8>), String> {
        match dispatch(source, max_size, true, false, false, None)? {
            ShellOutput::RgbaVec(w, h, rgba) => Ok((w, h, rgba)),
            ShellOutput::Thumb(t) => Ok((t.width, t.height, t.as_rgba_bytes().to_vec())),
        }
    }

    /// Convierte BGRA 32bpp de Windows Shell a RGBA straight:
    /// - Si todos los píxeles tienen `alpha == 0` (formato BGRX opaco legacy), fija `alpha = 255`.
    /// - Si existe algún `alpha != 0` (formato PARGB premultiplicado de PNG/WebP/ICO), preserva
    ///   el canal alfa y des-premultiplica RGB en píxeles semitransparentes (`0 < a < 255`).
    pub(super) fn swizzle_bgra_preserve_alpha(buf: &mut [u8]) {
        let (chunks, _) = buf.as_chunks_mut::<4>();
        let has_nonzero_alpha = chunks.iter().any(|px| px[3] != 0);
        if !has_nonzero_alpha {
            for px in chunks {
                px.swap(0, 2);
                px[3] = 255;
            }
            return;
        }
        // Si algún píxel semitransparente tiene R/G/B > A, el handler entregó straight alpha (no PARGB).
        let is_straight_alpha = chunks
            .iter()
            .any(|px| px[3] > 0 && px[3] < 255 && (px[0] > px[3] || px[1] > px[3] || px[2] > px[3]));
        if is_straight_alpha {
            for px in chunks {
                px.swap(0, 2);
                if px[3] == 0 {
                    px[0] = 0;
                    px[1] = 0;
                    px[2] = 0;
                }
            }
            return;
        }
        for px in chunks {
            px.swap(0, 2);
            let a = px[3];
            if a == 0 {
                px[0] = 0;
                px[1] = 0;
                px[2] = 0;
            } else if a < 255 {
                let a32 = a as u32;
                let half = a32 / 2;
                px[0] = (((px[0] as u32 * 255) + half) / a32).min(255) as u8;
                px[1] = (((px[1] as u32 * 255) + half) / a32).min(255) as u8;
                px[2] = (((px[2] as u32 * 255) + half) / a32).min(255) as u8;
            }
        }
    }

    fn extract_on_sta(
        mem_dc: HDC,
        source: &Path,
        max_size: u32,
        want_thumb: bool,
        cache_only: bool,
        cancel: Option<&ThumbCancelToken>,
    ) -> Result<ShellOutput, String> {
        let win_path = crate::path_utils::strip_win_verbatim_prefix(&source.to_string_lossy());
        let hpath = HSTRING::from(win_path);
        let dim = max_size as i32;

        struct OwnedHdcGuard(Option<HDC>);
        impl Drop for OwnedHdcGuard {
            fn drop(&mut self) {
                if let Some(dc) = self.0.take()
                    && !dc.0.is_null()
                {
                    unsafe {
                        let _ = DeleteDC(dc);
                    }
                }
            }
        }

        unsafe {
            let (dc, _owned_guard) = if !mem_dc.0.is_null() {
                (mem_dc, OwnedHdcGuard(None))
            } else {
                let tmp = CreateCompatibleDC(HDC::default());
                if tmp.0.is_null() {
                    return Err("No se pudo crear contexto GDI compatible.".to_string());
                }
                (tmp, OwnedHdcGuard(Some(tmp)))
            };

            let res = (|| -> Result<ShellOutput, String> {
                let factory: IShellItemImageFactory =
                    SHCreateItemFromParsingName(&hpath, None::<&IBindCtx>)
                        .map_err(|e| e.to_string())?;

                // Siempre `SIIGBF_THUMBNAILONLY`: evita devolver iconos genéricos del SO y permite
                // activar los fallbacks nativos (FFmpeg / crate `image` / mensaje de error en visor).
                // Con `cache_only = true`, añade `SIIGBF_INCACHEONLY` para consultar sin bloquear extractores lentos.
                let flags = build_shell_image_flags(cache_only);
                let hbitmap_raw = factory
                    .GetImage(SIZE { cx: dim, cy: dim }, flags)
                    .map_err(|e| e.to_string())?;
                let hbitmap_guard = HBitmapGuard(hbitmap_raw);

                if cancel.is_some_and(|c| c.is_cancelled()) {
                    return Err("stale".to_string());
                }

                let mut bm = BITMAP::default();
                let obj_res = GetObjectW(
                    HGDIOBJ(hbitmap_guard.0.0),
                    std::mem::size_of::<BITMAP>() as i32,
                    Some(&mut bm as *mut _ as *mut c_void),
                );

                if obj_res == 0 || bm.bmWidth <= 0 || bm.bmHeight <= 0 {
                    return Err("Windows Shell devolvió una imagen vacía.".to_string());
                }

                let width = bm.bmWidth as u32;
                let height = bm.bmHeight as u32;
                if width > MAX_SHELL_IMAGE_DIM || height > MAX_SHELL_IMAGE_DIM {
                    return Err("Imagen de Windows Shell excede el límite de dimensiones.".to_string());
                }
                let byte_len = (width as usize)
                    .checked_mul(height as usize)
                    .and_then(|px| px.checked_mul(4))
                    .filter(|&n| n <= MAX_SHELL_IMAGE_BYTES)
                    .ok_or_else(|| {
                        "Dimensiones de imagen Windows Shell inválidas o excesivas.".to_string()
                    })?;

                let mut bmi = BITMAPINFO {
                    bmiHeader: BITMAPINFOHEADER {
                        biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                        biWidth: bm.bmWidth,
                        biHeight: -bm.bmHeight,
                        biPlanes: 1,
                        biBitCount: 32,
                        biCompression: 0,
                        ..Default::default()
                    },
                    ..Default::default()
                };

                if want_thumb && width <= max_size && height <= max_size {
                    // Cero copias intermedias: GetDIBits escribe directo en SharedPixelBuffer
                    let mut pixels = SharedPixelBuffer::<Rgba8Pixel>::new(width, height);
                    let dst = pixels.make_mut_bytes();
                    let scanlines = GetDIBits(
                        dc,
                        hbitmap_guard.0,
                        0,
                        height,
                        Some(dst.as_mut_ptr() as *mut c_void),
                        &mut bmi,
                        DIB_RGB_COLORS,
                    );
                    drop(hbitmap_guard);

                    if scanlines as u32 != height {
                        return Err("No se pudieron leer todos los pixeles de la miniatura.".to_string());
                    }

                    swizzle_bgra_preserve_alpha(dst);

                    return Ok(ShellOutput::Thumb(DecodedThumb {
                        width,
                        height,
                        pixels,
                    }));
                }

                let mut buf = vec![0u8; byte_len];
                let scanlines = GetDIBits(
                    dc,
                    hbitmap_guard.0,
                    0,
                    height,
                    Some(buf.as_mut_ptr() as *mut c_void),
                    &mut bmi,
                    DIB_RGB_COLORS,
                );
                drop(hbitmap_guard);

                if scanlines as u32 != height {
                    return Err("No se pudieron leer todos los pixeles de la imagen.".to_string());
                }

                if cancel.is_some_and(|c| c.is_cancelled()) {
                    return Err("stale".to_string());
                }

                swizzle_bgra_preserve_alpha(&mut buf);

                if width <= max_size && height <= max_size {
                    return Ok(ShellOutput::RgbaVec(width, height, buf));
                }

                let scale = (max_size as f32 / width.max(height) as f32).min(1.0);
                let dst_w = ((width as f32 * scale).round() as u32).max(1);
                let dst_h = ((height as f32 * scale).round() as u32).max(1);

                let src_image = Image::from_vec_u8(width, height, buf, PixelType::U8x4)
                    .map_err(|e| e.to_string())?;

                if want_thumb {
                    let mut pixels = SharedPixelBuffer::<Rgba8Pixel>::new(dst_w, dst_h);
                    {
                        let mut dst_image = Image::from_slice_u8(
                            dst_w,
                            dst_h,
                            pixels.make_mut_bytes(),
                            PixelType::U8x4,
                        )
                        .map_err(|e| e.to_string())?;
                        SHELL_RESIZER.with(|cell| {
                            let mut resizer = cell.borrow_mut();
                            let options = ResizeOptions::new().resize_alg(ResizeAlg::Convolution(
                                fast_image_resize::FilterType::Bilinear,
                            ));
                            resizer
                                .resize(&src_image, &mut dst_image, &options)
                                .map_err(|e| e.to_string())
                        })?;
                    }
                    Ok(ShellOutput::Thumb(DecodedThumb {
                        width: dst_w,
                        height: dst_h,
                        pixels,
                    }))
                } else {
                    let mut dst_image = Image::new(dst_w, dst_h, PixelType::U8x4);
                    SHELL_RESIZER.with(|cell| {
                        let mut resizer = cell.borrow_mut();
                        let options = ResizeOptions::new().resize_alg(ResizeAlg::Convolution(
                            fast_image_resize::FilterType::Bilinear,
                        ));
                        resizer
                            .resize(&src_image, &mut dst_image, &options)
                            .map_err(|e| e.to_string())
                    })?;
                    Ok(ShellOutput::RgbaVec(dst_w, dst_h, dst_image.into_vec()))
                }
            })();

            res
        }
    }
}

#[cfg(target_os = "windows")]
pub use imp::{
    extract_rgba_image, generate_thumb, generate_thumb_cache_only, purge_stale_thumbs, shutdown,
};

#[cfg(not(target_os = "windows"))]
pub fn purge_stale_thumbs() {}

#[cfg(not(target_os = "windows"))]
pub fn shutdown() {}

#[cfg(all(test, target_os = "windows"))]
mod tests {
    use super::imp::swizzle_bgra_preserve_alpha;

    #[test]
    fn swizzle_bgra_preserves_alpha_and_unpremultiplies_pargb() {
        // Caso 1: BGRX legacy (todos los alfas en 0) -> convierte a opaco (a = 255)
        let mut bgrx = [10u8, 20, 30, 0, 40, 50, 60, 0];
        swizzle_bgra_preserve_alpha(&mut bgrx);
        assert_eq!(bgrx, [30, 20, 10, 255, 60, 50, 40, 255]);

        // Caso 2: PARGB con transparencia real (transparente + semitransparente + opaco)
        // Píxel 0: (B=0, G=0, R=0, A=0) -> RGBA (0, 0, 0, 0)
        // Píxel 1: premult (B=64, G=0, R=128, A=128) -> straight R=255, G=0, B=128, A=128
        // Píxel 2: opaco (B=10, G=20, R=30, A=255) -> RGBA (30, 20, 10, 255)
        let mut pargb = [0u8, 0, 0, 0, 64, 0, 128, 128, 10, 20, 30, 255];
        swizzle_bgra_preserve_alpha(&mut pargb);
        assert_eq!(&pargb[0..4], &[0, 0, 0, 0]);
        assert_eq!(&pargb[4..8], &[255, 0, 128, 128]);
        assert_eq!(&pargb[8..12], &[30, 20, 10, 255]);

        // Caso 3: Straight-alpha (R/G/B > A) -> solo swizzle BGRA->RGBA sin sobre-dividir por alpha
        let mut straight = [200u8, 150, 100, 64, 10, 20, 30, 255];
        swizzle_bgra_preserve_alpha(&mut straight);
        assert_eq!(&straight[0..4], &[100, 150, 200, 64]);
        assert_eq!(&straight[4..8], &[30, 20, 10, 255]);
    }

    #[test]
    fn shell_image_flags_include_incacheonly_only_in_cache_only_mode() {
        use super::imp::{build_shell_image_flags, generate_thumb_cache_only};
        use std::path::Path;
        use windows::Win32::UI::Shell::{
            SIIGBF_INCACHEONLY, SIIGBF_RESIZETOFIT, SIIGBF_THUMBNAILONLY,
        };

        let cached_flags = build_shell_image_flags(true);
        assert_eq!(
            cached_flags,
            SIIGBF_INCACHEONLY | SIIGBF_THUMBNAILONLY | SIIGBF_RESIZETOFIT
        );
        assert_ne!((cached_flags & SIIGBF_INCACHEONLY).0, 0);

        let full_flags = build_shell_image_flags(false);
        assert_eq!(full_flags, SIIGBF_THUMBNAILONLY | SIIGBF_RESIZETOFIT);
        assert_eq!((full_flags & SIIGBF_INCACHEONLY).0, 0);

        // Ruta inexistente en modo cache_only debe fallar de inmediato sin bloquear
        let missing = Path::new(r"C:\__azuramedia_nonexistent_video_for_test__.mp4");
        assert!(generate_thumb_cache_only(missing, 400, None).is_err());
    }
}
