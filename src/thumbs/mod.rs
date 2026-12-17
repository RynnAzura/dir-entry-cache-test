mod decode;
mod disk_cache;
mod jpeg_codec;
mod scheduler;

use decode::{
    decode_jpeg_bytes_to_rgba, encode_rgba_to_jpg_sync, generate_thumb_rgba_sync,
    is_slow_media_lane,
};
use disk_cache::{DiskThumbCache, cleanup_legacy_shard_files};
use scheduler::{PriorityWorkerPool, ShardedCompressedCache};
pub use scheduler::{ThumbPriority, ViewportWindow};
use slint::{Rgba8Pixel, SharedPixelBuffer};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{oneshot, watch};

const DEFAULT_CACHE_LIMIT_BYTES: u64 = 2 * 1024 * 1024 * 1024; // 2 GB en disco
const L15_COMPRESSED_RAM_LIMIT_BYTES: usize = 64 * 1024 * 1024; // 64 MB de blobs JPEG comprimidos (~2,000-5,000 miniaturas)
const L15_SHARD_COUNT: usize = 16;
const L15_MAX_ITEM_BYTES: usize = 2 * 1024 * 1024;
const L2_FAST_WORKERS: usize = 4;
const L2_FAST_MAX_QUEUE: usize = 512;
const L3_IMAGE_MAX_QUEUE: usize = 128;
const L3_SLOW_MAX_QUEUE: usize = 48;
const JPG_ENCODER_QUEUE_CAPACITY: usize = 128;

/// Baja la prioridad del hilo actual para tareas de fondo (codificación JPEG y escritor SQLite)
/// evitando competir con la decodificación visible del viewport y el hilo de interfaz.
pub(super) fn lower_current_thread_priority() {
    #[cfg(target_os = "windows")]
    unsafe {
        use windows::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
        };
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    }
}

#[derive(Clone)]
pub struct ThumbCancelToken {
    current_gen: Arc<AtomicU64>,
    expected_gen: u64,
    viewport: Option<Arc<ViewportWindow>>,
    row: Option<u32>,
    expected_overscan_gen: Option<u64>,
    promoted_to_visible: Option<Arc<AtomicBool>>,
}

impl ThumbCancelToken {
    pub fn for_viewport_row(
        current_gen: Arc<AtomicU64>,
        expected_gen: u64,
        viewport: Arc<ViewportWindow>,
        row: u32,
    ) -> Self {
        Self {
            current_gen,
            expected_gen,
            viewport: Some(viewport),
            row: Some(row),
            expected_overscan_gen: None,
            promoted_to_visible: None,
        }
    }

    /// Token para precarga (Overscan, Prioridad 1): se cancela si cambia la vista,
    /// si la fila sale de la ventana asimétrica o si `invalidate_overscan()` dispara por salto brusco.
    /// Si el usuario scrollea hacia esta fila y se promueve a `Visible`, deja de ser cancelada por `overscan_gen`.
    pub fn for_overscan_row(
        current_gen: Arc<AtomicU64>,
        expected_gen: u64,
        viewport: Arc<ViewportWindow>,
        row: u32,
    ) -> Self {
        let ov_gen = viewport.overscan_gen();
        Self {
            current_gen,
            expected_gen,
            viewport: Some(viewport),
            row: Some(row),
            expected_overscan_gen: Some(ov_gen),
            promoted_to_visible: Some(Arc::new(AtomicBool::new(false))),
        }
    }

    #[inline]
    pub(super) fn promoted_flag(&self) -> Option<Arc<AtomicBool>> {
        self.promoted_to_visible.clone()
    }

    #[inline]
    pub(super) fn is_promoted_to_visible(&self) -> bool {
        self.promoted_to_visible
            .as_ref()
            .is_some_and(|f| f.load(Ordering::Acquire))
    }

    #[inline]
    pub fn is_cancelled(&self) -> bool {
        if self.current_gen.load(Ordering::Acquire) != self.expected_gen {
            return true;
        }
        if let Some(vp) = self.viewport.as_ref() {
            if let Some(ov_gen) = self.expected_overscan_gen
                && !self.is_promoted_to_visible()
                && vp.is_overscan_stale(ov_gen)
            {
                return true;
            }
            if let Some(row) = self.row
                && vp.is_row_outside(row)
            {
                return true;
            }
        }
        false
    }

    #[inline]
    pub fn distance_from_center(&self) -> u32 {
        if let (Some(vp), Some(row)) = (self.viewport.as_ref(), self.row) {
            vp.distance_from_center(row)
        } else {
            0
        }
    }

    pub(super) fn register_cancel_listener(&self, listener: Box<dyn Fn() -> bool + Send>) -> bool {
        if let Some(vp) = self.viewport.as_ref() {
            vp.register_cancel_listener(listener);
            true
        } else {
            false
        }
    }
}

pub struct ThumbBatchItem {
    pub path: String,
    pub media_type: String,
    pub max_size: u32,
    pub key: u128,
    pub priority: ThumbPriority,
    pub cancel: Option<ThumbCancelToken>,
}

#[derive(Clone)]
enum InFlightState {
    Pending,
    Ok(DecodedThumb),
    CacheMiss,
    Stale,
    Err,
}

#[derive(Clone)]
pub struct DecodedThumb {
    pub width: u32,
    pub height: u32,
    pub pixels: SharedPixelBuffer<Rgba8Pixel>,
}

impl DecodedThumb {
    pub fn from_rgba_slice(width: u32, height: u32, rgba: &[u8]) -> Self {
        let pixels = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(rgba, width, height);
        Self {
            width,
            height,
            pixels,
        }
    }

    pub fn from_rgba_vec(width: u32, height: u32, rgba: Vec<u8>) -> Self {
        Self::from_rgba_slice(width, height, &rgba)
    }

    pub fn from_rgb_slice(width: u32, height: u32, rgb: &[u8]) -> Self {
        let mut pixels = SharedPixelBuffer::<Rgba8Pixel>::new(width, height);
        let dst = pixels.make_mut_bytes();
        let (src_px, _) = rgb.as_chunks::<3>();
        let (dst_px, _) = dst.as_chunks_mut::<4>();
        for (src, out) in src_px.iter().zip(dst_px.iter_mut()) {
            out[0] = src[0];
            out[1] = src[1];
            out[2] = src[2];
            out[3] = 255;
        }
        Self {
            width,
            height,
            pixels,
        }
    }

    #[inline]
    pub fn to_slint_image(&self) -> slint::Image {
        slint::Image::from_rgba8(self.pixels.clone())
    }

    pub fn as_rgba_bytes(&self) -> &[u8] {
        self.pixels.as_bytes()
    }
}

#[inline]
pub fn thumb_hash_u128(path: &str, last_modified: u64, size: u64, max_size: u32) -> u128 {
    let mut hash: u128 = 0x6c62272e07bb014262b821756295c58d;
    const PRIME: u128 = 0x0000000001000000000000000000013b;
    let mut feed = |bytes: &[u8]| {
        for &b in bytes {
            hash ^= b as u128;
            hash = hash.wrapping_mul(PRIME);
        }
    };
    feed(path.as_bytes());
    feed(b"|");
    feed(&last_modified.to_le_bytes());
    feed(&size.to_le_bytes());
    feed(&max_size.to_le_bytes());
    hash
}

#[inline]
pub(super) fn unix_now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

struct InFlightEntry {
    tx: watch::Sender<InFlightState>,
    promoted_flag: Option<Arc<AtomicBool>>,
    batch_promoted: Option<Arc<AtomicBool>>,
}

struct InFlightGuard {
    map: Arc<Mutex<HashMap<u128, InFlightEntry>>>,
    key: u128,
    tx: watch::Sender<InFlightState>,
    state: InFlightState,
}

impl InFlightGuard {
    fn set_state(&mut self, state: InFlightState) {
        self.state = state;
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.map.lock() {
            guard.remove(&self.key);
        }
        let final_state = std::mem::replace(&mut self.state, InFlightState::Err);
        let _ = self.tx.send(final_state);
    }
}

/// Guardia RAII para contabilizar miniaturas Visibles (P0) en vuelo sin fugas ni desincronización.
/// Al bajar el contador a 0 despierta automáticamente a los workers de Overscan (P1) de su carril.
struct VisibleWorkGuard {
    counter: Arc<AtomicUsize>,
    on_zero: Arc<dyn Fn() + Send + Sync>,
}

impl VisibleWorkGuard {
    fn acquire(counter: Arc<AtomicUsize>, on_zero: Arc<dyn Fn() + Send + Sync>) -> Self {
        counter.fetch_add(1, Ordering::AcqRel);
        Self { counter, on_zero }
    }
}

impl Drop for VisibleWorkGuard {
    fn drop(&mut self) {
        if self.counter.fetch_sub(1, Ordering::AcqRel) == 1 {
            (self.on_zero)();
        }
    }
}

type ThumbDoneCb = Arc<dyn Fn(u128, Result<DecodedThumb, String>) + Send + Sync>;

enum ThumbResponder {
    Oneshot(oneshot::Sender<Result<DecodedThumb, String>>),
    Callback(ThumbDoneCb),
}

impl ThumbResponder {
    fn respond(self, key: u128, res: Result<DecodedThumb, String>) {
        match self {
            Self::Oneshot(tx) => {
                let _ = tx.send(res);
            }
            Self::Callback(cb) => cb(key, res),
        }
    }
}

struct ClaimedThumb {
    path: String,
    media_type: String,
    target_size: u32,
    key: u128,
    priority: ThumbPriority,
    cancel: Option<ThumbCancelToken>,
    allow_cold_decode: bool,
    guard: Option<InFlightGuard>,
    _visible_guard: Option<VisibleWorkGuard>,
    responder: Option<ThumbResponder>,
}

impl ClaimedThumb {
    #[inline]
    fn is_cancelled(&self) -> bool {
        self.cancel.as_ref().is_some_and(|c| c.is_cancelled())
    }

    #[inline]
    fn effective_priority(&self) -> ThumbPriority {
        if self.priority == ThumbPriority::Visible
            || self
                .cancel
                .as_ref()
                .is_some_and(|c| c.is_promoted_to_visible())
        {
            ThumbPriority::Visible
        } else {
            ThumbPriority::Overscan
        }
    }

    fn finish_ok(mut self, thumb: DecodedThumb) {
        if let Some(mut guard) = self.guard.take() {
            guard.set_state(InFlightState::Ok(thumb.clone()));
            drop(guard);
        }
        drop(self._visible_guard.take());
        if let Some(responder) = self.responder.take() {
            responder.respond(self.key, Ok(thumb));
        }
    }

    fn finish_stale(mut self) {
        if let Some(mut guard) = self.guard.take() {
            guard.set_state(InFlightState::Stale);
            drop(guard);
        }
        drop(self._visible_guard.take());
        if let Some(responder) = self.responder.take() {
            responder.respond(self.key, Err("stale".to_string()));
        }
    }

    fn finish_cache_miss(mut self) {
        if let Some(mut guard) = self.guard.take() {
            guard.set_state(InFlightState::CacheMiss);
            drop(guard);
        }
        drop(self._visible_guard.take());
        if let Some(responder) = self.responder.take() {
            responder.respond(self.key, Err("cache_miss".to_string()));
        }
    }

    fn finish_err(mut self, err: String) {
        if let Some(mut guard) = self.guard.take() {
            guard.set_state(InFlightState::Err);
            drop(guard);
        }
        drop(self._visible_guard.take());
        if let Some(responder) = self.responder.take() {
            responder.respond(self.key, Err(err));
        }
    }
}

impl Drop for ClaimedThumb {
    fn drop(&mut self) {
        let Some(responder) = self.responder.take() else {
            return;
        };
        let (state, err) = if std::thread::panicking() {
            eprintln!(
                "[thumb-panic] worker unwound while processing {} ({})",
                self.path, self.media_type
            );
            (InFlightState::Err, "Miniatura no disponible".to_string())
        } else {
            (InFlightState::Stale, "stale".to_string())
        };
        if let Some(guard) = self.guard.as_mut() {
            guard.set_state(state);
        }
        responder.respond(self.key, Err(err));
    }
}

enum L2Job {
    BatchProbe {
        items: Vec<ClaimedThumb>,
    },
    DecodeBytes {
        item: ClaimedThumb,
        bytes: Arc<Vec<u8>>,
        needs_touch: bool,
    },
}

enum EncodePayload {
    Raw {
        thumb: DecodedThumb,
        is_opaque: bool,
    },
    Preencoded(Arc<Vec<u8>>),
}

struct EncodeItem {
    epoch: u64,
    key: u128,
    payload: EncodePayload,
    cancel: Option<ThumbCancelToken>,
}

struct EncodeQueueInner {
    items: VecDeque<EncodeItem>,
    queued_keys: HashSet<u128>,
    shutting_down: bool,
}

/// Cola MPMC acotada con backpressure limpio y deduplicación por clave para el encoder JPEG de caché L2.
/// - Cuando no hay tareas Visibles (P0) esperando en L3: aplica backpressure sin descartes.
/// - Si la cola se satura **y** hay tareas P0 esperando: el worker L3 no se bloquea nunca;
///   reemplaza la entrada cancelada/fuera de viewport más antigua (o la más vieja) y vuelve al instante a P0.
struct EncodeQueue {
    cap: usize,
    state: Mutex<EncodeQueueInner>,
    not_empty: Condvar,
    not_full: Condvar,
}

impl EncodeQueue {
    fn new(cap: usize) -> Self {
        Self {
            cap: cap.max(1),
            state: Mutex::new(EncodeQueueInner {
                items: VecDeque::with_capacity(cap.min(128)),
                queued_keys: HashSet::with_capacity(cap.min(128)),
                shutting_down: false,
            }),
            not_empty: Condvar::new(),
            not_full: Condvar::new(),
        }
    }

    fn notify_p0_arrived(&self) {
        self.not_full.notify_all();
    }

    fn push_with_p0_yield(
        &self,
        epoch_ref: &AtomicU64,
        epoch: u64,
        key: u128,
        payload: EncodePayload,
        cancel: Option<ThumbCancelToken>,
        has_p0_waiting: impl Fn() -> bool,
    ) {
        let Ok(mut guard) = self.state.lock() else {
            return;
        };
        if guard.shutting_down
            || epoch_ref.load(Ordering::Acquire) != epoch
            || guard.queued_keys.contains(&key)
        {
            return;
        }
        while !guard.shutting_down && guard.items.len() >= self.cap {
            if epoch_ref.load(Ordering::Acquire) != epoch {
                return;
            }
            if has_p0_waiting() {
                // No bloquear un worker L3 si hay miniaturas visibles (P0) esperando:
                // desplazar primero una entrada ya fuera de pantalla, o la más antigua.
                let evict_idx = guard
                    .items
                    .iter()
                    .position(|it| it.cancel.as_ref().is_some_and(|c| c.is_cancelled()))
                    .unwrap_or(0);
                if let Some(removed) = guard.items.remove(evict_idx) {
                    guard.queued_keys.remove(&removed.key);
                }
                break;
            }
            let Ok((g, _)) = self.not_full.wait_timeout(guard, Duration::from_millis(15)) else {
                return;
            };
            guard = g;
        }
        if guard.shutting_down || epoch_ref.load(Ordering::Acquire) != epoch {
            return;
        }
        if guard.queued_keys.insert(key) {
            guard.items.push_back(EncodeItem {
                epoch,
                key,
                payload,
                cancel,
            });
            self.not_empty.notify_one();
        }
    }

    fn pop_blocking(&self) -> Option<(u64, u128, EncodePayload)> {
        let Ok(mut guard) = self.state.lock() else {
            return None;
        };
        loop {
            if let Some(item) = guard.items.pop_front() {
                guard.queued_keys.remove(&item.key);
                self.not_full.notify_one();
                return Some((item.epoch, item.key, item.payload));
            }
            if guard.shutting_down {
                return None;
            }
            let Ok(g) = self.not_empty.wait(guard) else {
                return None;
            };
            guard = g;
        }
    }

    fn clear_stale(&self) {
        if let Ok(mut guard) = self.state.lock() {
            guard.items.clear();
            guard.queued_keys.clear();
            self.not_full.notify_all();
        }
    }

    fn shutdown(&self) {
        if let Ok(mut guard) = self.state.lock() {
            guard.shutting_down = true;
            guard.items.clear();
            guard.queued_keys.clear();
            self.not_empty.notify_all();
            self.not_full.notify_all();
        }
    }
}

struct EngineShared {
    disk_cache: Arc<DiskThumbCache>,
    compressed_cache: Arc<ShardedCompressedCache>,
    cache_epoch: Arc<AtomicU64>,
    cache_write_lock: Arc<Mutex<()>>,
    encode_queue: Arc<EncodeQueue>,
    has_l3_p0_waiting: OnceLock<Arc<dyn Fn() -> bool + Send + Sync>>,
}

fn with_current_cache_epoch<T>(
    write_lock: &Mutex<()>,
    cache_epoch: &AtomicU64,
    expected_epoch: u64,
    write: impl FnOnce() -> T,
) -> Option<T> {
    let _guard = write_lock
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if cache_epoch.load(Ordering::Acquire) != expected_epoch {
        return None;
    }
    Some(write())
}

impl EngineShared {
    fn enqueue_disk_encode(
        &self,
        epoch: u64,
        key: u128,
        thumb: DecodedThumb,
        is_opaque: bool,
        cancel: Option<ThumbCancelToken>,
    ) {
        self.encode_queue.push_with_p0_yield(
            &self.cache_epoch,
            epoch,
            key,
            EncodePayload::Raw { thumb, is_opaque },
            cancel,
            || self.has_l3_p0_waiting.get().is_some_and(|f| f()),
        );
    }

    fn enqueue_disk_preencoded(
        &self,
        epoch: u64,
        key: u128,
        blob: Arc<Vec<u8>>,
        cancel: Option<ThumbCancelToken>,
    ) {
        self.encode_queue.push_with_p0_yield(
            &self.cache_epoch,
            epoch,
            key,
            EncodePayload::Preencoded(blob),
            cancel,
            || self.has_l3_p0_waiting.get().is_some_and(|f| f()),
        );
    }
}

fn dispatch_to_l3(
    shared: &Arc<EngineShared>,
    l3_image_pool: &Arc<PriorityWorkerPool<ClaimedThumb>>,
    l3_slow_pool: &Arc<PriorityWorkerPool<ClaimedThumb>>,
    item: ClaimedThumb,
) {
    if item.is_cancelled() {
        item.finish_stale();
        return;
    }
    if !item.allow_cold_decode {
        item.finish_cache_miss();
        return;
    }
    let priority = item.effective_priority();
    let cancel = item.cancel.clone();
    if is_slow_media_lane(Path::new(&item.path), &item.media_type) {
        l3_slow_pool.submit(priority, cancel, item);
    } else {
        l3_image_pool.submit(priority, cancel, item);
    }
    if priority == ThumbPriority::Visible {
        shared.encode_queue.notify_p0_arrived();
    }
}

fn process_l2_decode_hit(
    shared: &Arc<EngineShared>,
    l3_image_pool: &Arc<PriorityWorkerPool<ClaimedThumb>>,
    l3_slow_pool: &Arc<PriorityWorkerPool<ClaimedThumb>>,
    item: ClaimedThumb,
    bytes: &[u8],
    needs_touch: bool,
) {
    if item.is_cancelled() {
        item.finish_stale();
        return;
    }
    match decode_jpeg_bytes_to_rgba(bytes) {
        Some(thumb) => {
            if item.is_cancelled() {
                item.finish_stale();
                return;
            }
            if needs_touch {
                shared.disk_cache.touch_async(item.key);
            }
            item.finish_ok(thumb);
        }
        None => {
            shared.compressed_cache.remove(item.key);
            shared.disk_cache.delete_async(item.key);
            dispatch_to_l3(shared, l3_image_pool, l3_slow_pool, item);
        }
    }
}

fn fanout_l2_hits(
    shared: &Arc<EngineShared>,
    l3_image_pool: &Arc<PriorityWorkerPool<ClaimedThumb>>,
    l3_slow_pool: &Arc<PriorityWorkerPool<ClaimedThumb>>,
    pool_ref: Option<&Arc<PriorityWorkerPool<L2Job>>>,
    hits: Vec<(ClaimedThumb, Arc<Vec<u8>>, bool)>,
    decode_first_inline: bool,
) {
    if hits.is_empty() {
        return;
    }
    let mut iter = hits.into_iter();
    let first_hit = if decode_first_inline {
        iter.next()
    } else {
        None
    };

    if let Some(pool) = pool_ref {
        let batch: Vec<_> = iter
            .map(|(item, bytes, needs_touch)| {
                let prio = item.effective_priority();
                let cancel = item.cancel.clone();
                (
                    prio,
                    cancel,
                    L2Job::DecodeBytes {
                        item,
                        bytes,
                        needs_touch,
                    },
                )
            })
            .collect();
        if !batch.is_empty() {
            pool.submit_batch(batch);
        }
    } else {
        for (item, bytes, needs_touch) in iter {
            process_l2_decode_hit(
                shared,
                l3_image_pool,
                l3_slow_pool,
                item,
                &bytes,
                needs_touch,
            );
        }
    }

    if let Some((item, bytes, needs_touch)) = first_hit {
        process_l2_decode_hit(
            shared,
            l3_image_pool,
            l3_slow_pool,
            item,
            &bytes,
            needs_touch,
        );
    }
}

fn process_l3_job(shared: &Arc<EngineShared>, item: ClaimedThumb) {
    if item.is_cancelled() {
        item.finish_stale();
        return;
    }
    let epoch_now = shared.cache_epoch.load(Ordering::Acquire);
    let source_path = PathBuf::from(&item.path);
    match generate_thumb_rgba_sync(
        &source_path,
        &item.media_type,
        item.target_size,
        item.cancel.as_ref(),
    ) {
        Ok(generated) => {
            let key = item.key;
            let cancel_for_enc = item.cancel.clone();
            let same_epoch = shared.cache_epoch.load(Ordering::Acquire) == epoch_now;
            // Entregar primero a la interfaz (latencia 0 ante backpressure de disco) y después encolar persistencia L1.5 + L2.
            if item.is_cancelled() {
                item.finish_stale();
            } else {
                item.finish_ok(generated.thumb.clone());
            }
            if same_epoch {
                if let Some(jpg_bytes) = generated.preencoded_jpeg {
                    let blob = Arc::new(jpg_bytes);
                    let inserted = with_current_cache_epoch(
                        &shared.cache_write_lock,
                        &shared.cache_epoch,
                        epoch_now,
                        || shared.compressed_cache.insert(key, blob.clone()),
                    )
                    .is_some();
                    if inserted {
                        shared.enqueue_disk_preencoded(epoch_now, key, blob, cancel_for_enc);
                    }
                } else {
                    shared.enqueue_disk_encode(
                        epoch_now,
                        key,
                        generated.thumb,
                        generated.is_opaque,
                        cancel_for_enc,
                    );
                }
            }
        }
        Err(e) if e == "stale" => item.finish_stale(),
        Err(e) => {
            eprintln!("[thumb-err] {} ({}) -> {e}", item.path, item.media_type);
            item.finish_err(e);
        }
    }
}

pub struct ThumbEngine {
    thumbs_dir: PathBuf,
    shared: Arc<EngineShared>,
    in_flight: Arc<Mutex<HashMap<u128, InFlightEntry>>>,
    pending_visible_fast: Arc<AtomicUsize>,
    pending_visible_slow: Arc<AtomicUsize>,
    wake_fast_pools: Arc<dyn Fn() + Send + Sync>,
    wake_slow_pool: Arc<dyn Fn() + Send + Sync>,
    wake_all_pools: Arc<dyn Fn() + Send + Sync>,
    l2_fast_pool: Arc<PriorityWorkerPool<L2Job>>,
    l3_image_pool: Arc<PriorityWorkerPool<ClaimedThumb>>,
    l3_slow_pool: Arc<PriorityWorkerPool<ClaimedThumb>>,
    encode_handles: Mutex<Vec<std::thread::JoinHandle<()>>>,
}

impl ThumbEngine {
    pub fn init(thumbs_dir: PathBuf) -> Result<Arc<Self>, String> {
        if !thumbs_dir.exists() {
            fs::create_dir_all(&thumbs_dir).map_err(|e| e.to_string())?;
        }
        let cores = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4);
        let l3_image_workers = (cores * 3 / 4).clamp(2, 12);
        let l3_slow_workers = (cores / 4).clamp(2, 4);
        let jpg_encoder_workers = (cores / 4).clamp(2, 4);

        let disk_cache = Arc::new(DiskThumbCache::open(
            &thumbs_dir,
            DEFAULT_CACHE_LIMIT_BYTES,
        )?);
        let compressed_cache = Arc::new(ShardedCompressedCache::new(
            L15_SHARD_COUNT,
            L15_COMPRESSED_RAM_LIMIT_BYTES,
            L15_MAX_ITEM_BYTES,
        ));
        let cache_epoch = Arc::new(AtomicU64::new(0));
        let cache_write_lock = Arc::new(Mutex::new(()));

        let encode_queue = Arc::new(EncodeQueue::new(JPG_ENCODER_QUEUE_CAPACITY));
        let mut encode_handles = Vec::with_capacity(jpg_encoder_workers);
        for idx in 0..jpg_encoder_workers {
            let q_enc = encode_queue.clone();
            let l15_enc = compressed_cache.clone();
            let disk_enc = disk_cache.clone();
            let epoch_enc = cache_epoch.clone();
            let cache_write_lock_enc = cache_write_lock.clone();
            if let Ok(handle) = std::thread::Builder::new()
                .name(format!("azura-thumb-jpg-enc-{idx}"))
                .spawn(move || {
                    lower_current_thread_priority();
                    while let Some((epoch, key, payload)) = q_enc.pop_blocking() {
                        if epoch_enc.load(Ordering::Acquire) != epoch {
                            continue;
                        }
                        match payload {
                            EncodePayload::Raw { thumb, is_opaque } => {
                                if let Some(jpg_bytes) = encode_rgba_to_jpg_sync(&thumb, is_opaque)
                                {
                                    let blob = Arc::new(jpg_bytes);
                                    let _ = with_current_cache_epoch(
                                        &cache_write_lock_enc,
                                        &epoch_enc,
                                        epoch,
                                        || {
                                            l15_enc.insert(key, blob.clone());
                                            disk_enc.put_blocking(key, blob);
                                        },
                                    );
                                }
                            }
                            EncodePayload::Preencoded(blob) => {
                                let _ = with_current_cache_epoch(
                                    &cache_write_lock_enc,
                                    &epoch_enc,
                                    epoch,
                                    || disk_enc.put_blocking(key, blob),
                                );
                            }
                        }
                    }
                })
            {
                encode_handles.push(handle);
            }
        }

        let shared = Arc::new(EngineShared {
            disk_cache,
            compressed_cache,
            cache_epoch,
            cache_write_lock,
            encode_queue,
            has_l3_p0_waiting: OnceLock::new(),
        });

        let pending_visible_fast = Arc::new(AtomicUsize::new(0));
        let pending_visible_slow = Arc::new(AtomicUsize::new(0));

        // Carril 2: Imágenes nativas en Rust (JPEG/PNG/WebP/GIF/BMP/TIFF/ICO/SVG/RAW)
        let shared_img = shared.clone();
        let l3_image_pool = PriorityWorkerPool::new(
            "azura-thumb-img",
            l3_image_workers,
            L3_IMAGE_MAX_QUEUE,
            pending_visible_fast.clone(),
            move |item: ClaimedThumb| process_l3_job(&shared_img, item),
            |item: ClaimedThumb| item.finish_stale(),
        );

        // Carril 3: Medios lentos aislados (Videos + HEIC/AVIF Shell-only)
        let shared_slow = shared.clone();
        let l3_slow_pool = PriorityWorkerPool::new(
            "azura-thumb-slow",
            l3_slow_workers,
            L3_SLOW_MAX_QUEUE,
            pending_visible_slow.clone(),
            move |item: ClaimedThumb| process_l3_job(&shared_slow, item),
            |item: ClaimedThumb| item.finish_stale(),
        );

        // Enlace débil para que `EncodeQueue` sepa en O(1) si hay tareas P0 esperando un worker L3
        let w_img_q = Arc::downgrade(&l3_image_pool);
        let w_slow_q = Arc::downgrade(&l3_slow_pool);
        let _ = shared.has_l3_p0_waiting.set(Arc::new(move || {
            w_img_q.upgrade().is_some_and(|p| p.has_queued_visible())
                || w_slow_q.upgrade().is_some_and(|p| p.has_queued_visible())
        }));

        // Carril 1: Caché rápida SQLite L2 con lectura por lotes (`rarray`) + fan-out paralelo de decodificación JPEG
        let l2_self_weak: Arc<OnceLock<Weak<PriorityWorkerPool<L2Job>>>> =
            Arc::new(OnceLock::new());
        let shared_l2 = shared.clone();
        let l3_img_for_l2 = l3_image_pool.clone();
        let l3_slow_for_l2 = l3_slow_pool.clone();
        let l2_self_for_worker = l2_self_weak.clone();

        let l2_fast_pool = PriorityWorkerPool::new(
            "azura-thumb-l2",
            L2_FAST_WORKERS,
            L2_FAST_MAX_QUEUE,
            pending_visible_fast.clone(),
            move |job: L2Job| match job {
                L2Job::BatchProbe { items } => {
                    let mut l15_hits: Vec<(ClaimedThumb, Arc<Vec<u8>>, bool)> =
                        Vec::with_capacity(items.len());
                    let mut l15_misses: Vec<ClaimedThumb> = Vec::new();

                    // Paso 1: Sondeo en caché RAM comprimida L1.5 (sharded, sin SQLite)
                    for item in items {
                        if item.is_cancelled() {
                            item.finish_stale();
                            continue;
                        }
                        if let Some(blob) = shared_l2.compressed_cache.get(item.key) {
                            l15_hits.push((item, blob, false));
                        } else {
                            l15_misses.push(item);
                        }
                    }

                    let pool_ref = l2_self_for_worker.get().and_then(Weak::upgrade);

                    // Despachar los hits de L1.5 ANTES de consultar SQLite para que se decodifiquen
                    // en paralelo con el acceso a disco de los misses.
                    if !l15_hits.is_empty() {
                        if l15_misses.is_empty() {
                            fanout_l2_hits(
                                &shared_l2,
                                &l3_img_for_l2,
                                &l3_slow_for_l2,
                                pool_ref.as_ref(),
                                l15_hits,
                                true,
                            );
                            return;
                        }
                        fanout_l2_hits(
                            &shared_l2,
                            &l3_img_for_l2,
                            &l3_slow_for_l2,
                            pool_ref.as_ref(),
                            l15_hits,
                            false,
                        );
                    }

                    if l15_misses.is_empty() {
                        return;
                    }

                    // Paso 2: Solo las claves faltantes en L1.5 consultan SQLite en 1 lote (`rarray`)
                    let miss_keys: Vec<u128> = l15_misses.iter().map(|it| it.key).collect();
                    let epoch_now = shared_l2.cache_epoch.load(Ordering::Acquire);
                    let mut found = shared_l2.disk_cache.get_bytes_batch(&miss_keys);

                    let mut l2_hits: Vec<(ClaimedThumb, Arc<Vec<u8>>, bool)> =
                        Vec::with_capacity(found.len());
                    let mut l3_img_batch: Vec<(
                        ThumbPriority,
                        Option<ThumbCancelToken>,
                        ClaimedThumb,
                    )> = Vec::new();
                    let mut l3_slow_batch: Vec<(
                        ThumbPriority,
                        Option<ThumbCancelToken>,
                        ClaimedThumb,
                    )> = Vec::new();
                    let mut any_l3_visible = false;

                    for item in l15_misses {
                        if item.is_cancelled() {
                            item.finish_stale();
                            continue;
                        }
                        if let Some((bytes, needs_touch)) = found.remove(&item.key) {
                            let blob = Arc::new(bytes);
                            let _ = with_current_cache_epoch(
                                &shared_l2.cache_write_lock,
                                &shared_l2.cache_epoch,
                                epoch_now,
                                || shared_l2.compressed_cache.insert(item.key, blob.clone()),
                            );
                            l2_hits.push((item, blob, needs_touch));
                        } else if !item.allow_cold_decode {
                            item.finish_cache_miss();
                        } else {
                            let prio = item.effective_priority();
                            if prio == ThumbPriority::Visible {
                                any_l3_visible = true;
                            }
                            let cancel = item.cancel.clone();
                            if is_slow_media_lane(Path::new(&item.path), &item.media_type) {
                                l3_slow_batch.push((prio, cancel, item));
                            } else {
                                l3_img_batch.push((prio, cancel, item));
                            }
                        }
                    }

                    if !l3_img_batch.is_empty() {
                        l3_img_for_l2.submit_batch(l3_img_batch);
                    }
                    if !l3_slow_batch.is_empty() {
                        l3_slow_for_l2.submit_batch(l3_slow_batch);
                    }
                    if any_l3_visible {
                        shared_l2.encode_queue.notify_p0_arrived();
                    }

                    // El hilo actual decodifica el primer acierto L2; el resto se reparte en 1 lote al pool L2.
                    fanout_l2_hits(
                        &shared_l2,
                        &l3_img_for_l2,
                        &l3_slow_for_l2,
                        pool_ref.as_ref(),
                        l2_hits,
                        true,
                    );
                }
                L2Job::DecodeBytes {
                    item,
                    bytes,
                    needs_touch,
                } => {
                    process_l2_decode_hit(
                        &shared_l2,
                        &l3_img_for_l2,
                        &l3_slow_for_l2,
                        item,
                        &bytes,
                        needs_touch,
                    );
                }
            },
            |job: L2Job| match job {
                L2Job::BatchProbe { items } => {
                    for item in items {
                        item.finish_stale();
                    }
                }
                L2Job::DecodeBytes { item, .. } => item.finish_stale(),
            },
        );
        let _ = l2_self_weak.set(Arc::downgrade(&l2_fast_pool));

        let w_l2_fast = Arc::downgrade(&l2_fast_pool);
        let w_img_fast = Arc::downgrade(&l3_image_pool);
        let wake_fast_pools: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            if let Some(p) = w_l2_fast.upgrade() {
                p.wake_all();
            }
            if let Some(p) = w_img_fast.upgrade() {
                p.wake_all();
            }
        });

        let w_slow_only = Arc::downgrade(&l3_slow_pool);
        let wake_slow_pool: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            if let Some(p) = w_slow_only.upgrade() {
                p.wake_all();
            }
        });

        let wf = wake_fast_pools.clone();
        let ws = wake_slow_pool.clone();
        let wake_all_pools: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            (wf)();
            (ws)();
        });

        Ok(Arc::new(Self {
            thumbs_dir,
            shared,
            in_flight: Arc::new(Mutex::new(HashMap::with_capacity(64))),
            pending_visible_fast,
            pending_visible_slow,
            wake_fast_pools,
            wake_slow_pool,
            wake_all_pools,
            l2_fast_pool,
            l3_image_pool,
            l3_slow_pool,
            encode_handles: Mutex::new(encode_handles),
        }))
    }

    #[inline]
    fn acquire_visible_guard(&self, path: &str, media_type: &str) -> VisibleWorkGuard {
        if is_slow_media_lane(Path::new(path), media_type) {
            VisibleWorkGuard::acquire(
                self.pending_visible_slow.clone(),
                self.wake_slow_pool.clone(),
            )
        } else {
            VisibleWorkGuard::acquire(
                self.pending_visible_fast.clone(),
                self.wake_fast_pools.clone(),
            )
        }
    }

    /// Invalida coherentemente una clave en L1.5 (RAM comprimida) y L2 (SQLite).
    #[allow(dead_code)]
    pub fn invalidate_key(&self, key: u128) {
        self.shared.compressed_cache.remove(key);
        self.shared.disk_cache.delete_async(key);
    }

    #[cfg(test)]
    pub fn disk_read_query_count(&self) -> usize {
        self.shared.disk_cache.read_query_count()
    }

    /// Número de miniaturas Visibles (Prioridad 0) actualmente en cola o decodificándose en el motor.
    #[inline]
    pub fn pending_visible_count(&self) -> usize {
        self.pending_visible_fast.load(Ordering::Acquire)
            + self.pending_visible_slow.load(Ordering::Acquire)
    }

    /// Número de miniaturas Visibles (Prioridad 0) actualmente en el carril rápido (L2 + imágenes nativas).
    #[inline]
    pub fn pending_visible_fast_count(&self) -> usize {
        self.pending_visible_fast.load(Ordering::Acquire)
    }

    pub fn is_in_flight(&self, key: u128) -> bool {
        self.in_flight
            .lock()
            .map(|in_flight| in_flight.contains_key(&key))
            .unwrap_or(true)
    }

    /// Purga instantáneamente solicitudes fuera de pantalla o de overscan invalidado de los 3 carriles y Windows Shell.
    pub fn purge_stale_waiters(&self) {
        self.l2_fast_pool.purge_cancelled();
        self.l3_image_pool.purge_cancelled();
        self.l3_slow_pool.purge_cancelled();
        crate::win_shell::purge_stale_thumbs();
    }

    fn try_claim_in_flight(
        &self,
        key: u128,
        priority: ThumbPriority,
        promoted_flag: Option<Arc<AtomicBool>>,
        batch_promoted: Option<Arc<AtomicBool>>,
    ) -> Result<Result<InFlightGuard, (watch::Receiver<InFlightState>, bool)>, String> {
        let mut map = self
            .in_flight
            .lock()
            .map_err(|_| "Estado de miniaturas bloqueado".to_string())?;
        if let Some(existing) = map.get(&key) {
            let mut promoted_now = false;
            if priority == ThumbPriority::Visible {
                if let Some(flag) = existing.promoted_flag.as_ref()
                    && !flag.swap(true, Ordering::AcqRel)
                {
                    promoted_now = true;
                }
                if let Some(bflag) = existing.batch_promoted.as_ref()
                    && !bflag.swap(true, Ordering::AcqRel)
                {
                    promoted_now = true;
                }
            }
            Ok(Err((existing.tx.subscribe(), promoted_now)))
        } else {
            let (tx, _rx) = watch::channel(InFlightState::Pending);
            map.insert(
                key,
                InFlightEntry {
                    tx: tx.clone(),
                    promoted_flag,
                    batch_promoted,
                },
            );
            Ok(Ok(InFlightGuard {
                map: self.in_flight.clone(),
                key,
                tx,
                state: InFlightState::Err,
            }))
        }
    }

    /// Envía un lote de miniaturas (una fila o todo el viewport) al carril rápido L2 en 1 sola consulta SQLite,
    /// entregando aciertos de caché en milisegundos y desviando solo los fallos a sus carriles aislados L3.
    pub fn fetch_batch<F>(
        self: &Arc<Self>,
        rt: &tokio::runtime::Handle,
        items: Vec<ThumbBatchItem>,
        allow_cold_decode: bool,
        on_done: Arc<F>,
    ) where
        F: Fn(u128, Result<DecodedThumb, String>) + Send + Sync + 'static,
    {
        if items.is_empty() {
            return;
        }
        let cb: ThumbDoneCb = on_done;
        let mut claimed_batch: Vec<ClaimedThumb> = Vec::with_capacity(items.len());
        let mut batch_priority = ThumbPriority::Overscan;
        let mut single_row_cancel: Option<ThumbCancelToken> = None;
        let mut same_row_all = true;
        let mut first_row: Option<Option<u32>> = None;
        let overscan_batch_promoted = items
            .iter()
            .any(|it| it.priority == ThumbPriority::Overscan)
            .then(|| Arc::new(AtomicBool::new(false)));

        for item in items {
            if item.cancel.as_ref().is_some_and(|c| c.is_cancelled()) {
                cb(item.key, Err("stale".to_string()));
                continue;
            }

            let target_size = item.max_size.clamp(120, 800);
            let promoted_flag = item
                .cancel
                .as_ref()
                .and_then(ThumbCancelToken::promoted_flag);
            let batch_flag = (item.priority == ThumbPriority::Overscan)
                .then(|| overscan_batch_promoted.clone())
                .flatten();
            match self.try_claim_in_flight(item.key, item.priority, promoted_flag, batch_flag) {
                Ok(Ok(guard)) => {
                    if item.priority < batch_priority {
                        batch_priority = item.priority;
                    }
                    let row_opt = item.cancel.as_ref().and_then(|c| c.row);
                    match first_row {
                        None => {
                            first_row = Some(row_opt);
                            single_row_cancel = item.cancel.clone();
                        }
                        Some(prev) if prev != row_opt => {
                            same_row_all = false;
                        }
                        _ => {}
                    }
                    let visible_guard = (item.priority == ThumbPriority::Visible)
                        .then(|| self.acquire_visible_guard(&item.path, &item.media_type));
                    claimed_batch.push(ClaimedThumb {
                        path: item.path,
                        media_type: item.media_type,
                        target_size,
                        key: item.key,
                        priority: item.priority,
                        cancel: item.cancel,
                        allow_cold_decode,
                        guard: Some(guard),
                        _visible_guard: visible_guard,
                        responder: Some(ThumbResponder::Callback(cb.clone())),
                    });
                }
                Ok(Err((rx, promoted_now))) => {
                    if promoted_now {
                        (self.wake_all_pools)();
                        self.shared.encode_queue.notify_p0_arrived();
                    }
                    let waiter_visible_guard = (item.priority == ThumbPriority::Visible)
                        .then(|| self.acquire_visible_guard(&item.path, &item.media_type));
                    let engine = self.clone();
                    let cb_wait = cb.clone();
                    let key = item.key;
                    rt.spawn(async move {
                        let _vis_guard = waiter_visible_guard;
                        let res = engine
                            .await_in_flight_or_retry(item, rx, allow_cold_decode)
                            .await;
                        cb_wait(key, res);
                    });
                }
                Err(err) => {
                    cb(item.key, Err(err));
                }
            }
        }

        if claimed_batch.is_empty() {
            return;
        }

        // Si el lote pertenece a una única fila visible, hereda su token de cancelación para purga instantánea en bloque.
        // Si es un lote de Overscan, comparte `overscan_batch_promoted` para que promover cualquier ítem del lote
        // despierte inmediatamente el probe L2 incluso mientras haya otros ítems visibles en L3.
        let batch_cancel = if same_row_all && batch_priority != ThumbPriority::Overscan {
            single_row_cancel
        } else {
            claimed_batch.first().and_then(|it| {
                it.cancel.as_ref().map(|c| ThumbCancelToken {
                    current_gen: c.current_gen.clone(),
                    expected_gen: c.expected_gen,
                    viewport: if batch_priority == ThumbPriority::Overscan {
                        c.viewport.clone()
                    } else {
                        None
                    },
                    row: if same_row_all { c.row } else { None },
                    expected_overscan_gen: if batch_priority == ThumbPriority::Overscan {
                        c.expected_overscan_gen
                    } else {
                        None
                    },
                    promoted_to_visible: if batch_priority == ThumbPriority::Overscan {
                        overscan_batch_promoted.clone()
                    } else {
                        None
                    },
                })
            })
        };

        self.l2_fast_pool.submit(
            batch_priority,
            batch_cancel,
            L2Job::BatchProbe {
                items: claimed_batch,
            },
        );
    }

    async fn await_in_flight_or_retry(
        self: &Arc<Self>,
        item: ThumbBatchItem,
        mut rx: watch::Receiver<InFlightState>,
        allow_cold_decode: bool,
    ) -> Result<DecodedThumb, String> {
        let mut stale_retries = 0u8;
        loop {
            let state = rx
                .wait_for(|s| !matches!(s, InFlightState::Pending))
                .await
                .map(|s| s.clone())
                .unwrap_or(InFlightState::Err);
            match state {
                InFlightState::Ok(thumb) => return Ok(thumb),
                InFlightState::CacheMiss => {
                    if !allow_cold_decode {
                        return Err("cache_miss".to_string());
                    }
                    if item.cancel.as_ref().is_some_and(|c| c.is_cancelled()) || stale_retries >= 4
                    {
                        return Err("stale".to_string());
                    }
                    stale_retries += 1;
                }
                InFlightState::Stale => {
                    if item.cancel.as_ref().is_some_and(|c| c.is_cancelled()) || stale_retries >= 4
                    {
                        return Err("stale".to_string());
                    }
                    stale_retries += 1;
                }
                InFlightState::Err | InFlightState::Pending => {
                    return Err("Miniatura no disponible".to_string());
                }
            }

            if item.cancel.as_ref().is_some_and(|c| c.is_cancelled()) {
                return Err("stale".to_string());
            }
            let promoted_flag = item
                .cancel
                .as_ref()
                .and_then(ThumbCancelToken::promoted_flag);
            match self.try_claim_in_flight(item.key, item.priority, promoted_flag, None)? {
                Ok(guard) => {
                    return self
                        .run_claimed_single(
                            item.path,
                            item.media_type,
                            item.max_size.clamp(120, 800),
                            item.key,
                            item.priority,
                            item.cancel,
                            allow_cold_decode,
                            guard,
                        )
                        .await;
                }
                Err((next_rx, promoted_now)) => {
                    if promoted_now {
                        (self.wake_all_pools)();
                        self.shared.encode_queue.notify_p0_arrived();
                    }
                    rx = next_rx;
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_claimed_single(
        &self,
        path: String,
        media_type: String,
        target_size: u32,
        key: u128,
        priority: ThumbPriority,
        cancel: Option<ThumbCancelToken>,
        allow_cold_decode: bool,
        guard: InFlightGuard,
    ) -> Result<DecodedThumb, String> {
        let (tx, rx) = oneshot::channel();
        let cancel_clone = cancel.clone();
        let visible_guard = (priority == ThumbPriority::Visible)
            .then(|| self.acquire_visible_guard(&path, &media_type));
        let claimed = ClaimedThumb {
            path,
            media_type,
            target_size,
            key,
            priority,
            cancel,
            allow_cold_decode,
            guard: Some(guard),
            _visible_guard: visible_guard,
            responder: Some(ThumbResponder::Oneshot(tx)),
        };
        self.l2_fast_pool.submit(
            priority,
            cancel_clone,
            L2Job::BatchProbe {
                items: vec![claimed],
            },
        );
        rx.await.unwrap_or_else(|_| Err("stale".to_string()))
    }

    #[cfg(test)]
    pub async fn get_or_generate(
        self: &Arc<Self>,
        path: String,
        media_type: String,
        last_modified: u64,
        size: u64,
        max_size: u32,
        cancel: Option<ThumbCancelToken>,
    ) -> Result<DecodedThumb, String> {
        if cancel.as_ref().is_some_and(|c| c.is_cancelled()) {
            return Err("stale".to_string());
        }

        let target_size = max_size.clamp(120, 800);
        let key = thumb_hash_u128(&path, last_modified, size, target_size);

        let promoted_flag = cancel.as_ref().and_then(ThumbCancelToken::promoted_flag);
        match self.try_claim_in_flight(key, ThumbPriority::Visible, promoted_flag, None)? {
            Ok(guard) => {
                self.run_claimed_single(
                    path,
                    media_type,
                    target_size,
                    key,
                    ThumbPriority::Visible,
                    cancel,
                    true,
                    guard,
                )
                .await
            }
            Err((rx, promoted_now)) => {
                if promoted_now {
                    (self.wake_all_pools)();
                    self.shared.encode_queue.notify_p0_arrived();
                }
                let item = ThumbBatchItem {
                    path,
                    media_type,
                    max_size: target_size,
                    key,
                    priority: ThumbPriority::Visible,
                    cancel,
                };
                self.await_in_flight_or_retry(item, rx, true).await
            }
        }
    }

    pub fn shutdown(&self) {
        // Liberar primero cualquier productor L3 en backpressure y detener carriles en orden limpio.
        self.shared.encode_queue.shutdown();
        self.l2_fast_pool.shutdown();
        self.l3_image_pool.shutdown();
        self.l3_slow_pool.shutdown();
        let handles = self
            .encode_handles
            .lock()
            .ok()
            .map(|mut g| std::mem::take(&mut *g))
            .unwrap_or_default();
        for h in handles {
            let _ = h.join();
        }
        self.shared.disk_cache.shutdown();
    }

    pub fn cache_stats(&self) -> (u64, u64) {
        self.shared.disk_cache.stats()
    }

    pub fn clear_cache(&self) {
        let _guard = self
            .shared
            .cache_write_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.shared.cache_epoch.fetch_add(1, Ordering::AcqRel);
        self.shared.encode_queue.clear_stale();
        self.shared.compressed_cache.clear();
        self.shared.disk_cache.clear_sync();
        drop(_guard);
        cleanup_legacy_shard_files(&self.thumbs_dir);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn panicking_claimed_thumb_completes_its_responder() {
        let key = 42;
        let map = Arc::new(Mutex::new(HashMap::new()));
        let (state_tx, _state_rx) = watch::channel(InFlightState::Pending);
        let (done_tx, done_rx) = mpsc::channel();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _claimed = ClaimedThumb {
                path: "test.jpg".to_string(),
                media_type: "image".to_string(),
                target_size: 400,
                key,
                priority: ThumbPriority::Visible,
                cancel: None,
                allow_cold_decode: true,
                guard: Some(InFlightGuard {
                    map,
                    key,
                    tx: state_tx,
                    state: InFlightState::Pending,
                }),
                _visible_guard: None,
                responder: Some(ThumbResponder::Callback(Arc::new(move |key, result| {
                    let _ = done_tx.send((key, result));
                }))),
            };
            panic!("simulated thumbnail worker panic");
        }));
        assert!(result.is_err());

        let (result_key, result) = done_rx.recv().unwrap();
        assert_eq!(result_key, key);
        assert!(matches!(
            result,
            Err(err) if err == "Miniatura no disponible"
        ));
    }

    #[test]
    fn stale_cache_epoch_cannot_repopulate_compressed_cache_after_clear() {
        let cache = ShardedCompressedCache::new(1, 1024, 1024);
        let cache_epoch = AtomicU64::new(0);
        let write_lock = Mutex::new(());
        let old_epoch = cache_epoch.load(Ordering::Acquire);

        assert!(
            with_current_cache_epoch(&write_lock, &cache_epoch, old_epoch, || {
                cache.insert(7, Arc::new(vec![1, 2, 3]));
            })
            .is_some()
        );
        {
            let _guard = write_lock.lock().unwrap();
            cache_epoch.fetch_add(1, Ordering::AcqRel);
            cache.clear();
        }

        assert!(
            with_current_cache_epoch(&write_lock, &cache_epoch, old_epoch, || {
                cache.insert(7, Arc::new(vec![4, 5, 6]));
            })
            .is_none()
        );
        assert!(cache.get(7).is_none());
    }

    #[test]
    fn in_flight_waiter_retries_when_cancelled_leader_returns_stale() {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = std::env::temp_dir().join(format!(
            "azuramedia_test_thumb_dedup_{}_{}",
            std::process::id(),
            id
        ));
        fs::create_dir_all(&tmp).unwrap();
        let img_path = tmp.join("sample.png");
        let img = image::RgbaImage::new(64, 48);
        img.save(&img_path).unwrap();
        let meta = fs::metadata(&img_path).unwrap();
        let path_str = img_path.to_string_lossy().to_string();
        let last_mod = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let size = meta.len();
        let max_size = 300u32;
        let key = thumb_hash_u128(&path_str, last_mod, size, max_size);

        let engine = ThumbEngine::init(tmp.join("cache")).unwrap();

        // Simular un líder de generación vieja en `in_flight` que se cancela como `Stale`
        let (leader_tx, _leader_rx) = watch::channel(InFlightState::Pending);
        let leader_guard = InFlightGuard {
            map: engine.in_flight.clone(),
            key,
            tx: leader_tx.clone(),
            state: InFlightState::Stale,
        };
        engine.in_flight.lock().unwrap().insert(
            key,
            InFlightEntry {
                tx: leader_tx,
                promoted_flag: None,
                batch_promoted: None,
            },
        );

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        let eng_clone = engine.clone();
        let res = rt.block_on(async move {
            let waiter = tokio::spawn(async move {
                eng_clone
                    .get_or_generate(
                        path_str,
                        "image".to_string(),
                        last_mod,
                        size,
                        max_size,
                        None,
                    )
                    .await
            });
            // Dar tiempo a que el suscriptor se enganche al canal del líder viejo
            tokio::task::yield_now().await;
            // El líder viejo aborta como `Stale` y libera su entrada en `in_flight`
            drop(leader_guard);
            waiter.await.unwrap()
        });

        let thumb =
            res.expect("El suscriptor vivo debe relevar al líder stale y generar la miniatura");
        assert!(thumb.width > 0 && thumb.height > 0);

        engine.shutdown();
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn fetch_batch_serves_l2_hits_in_cache_only_mode_and_skips_cold_misses() {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = std::env::temp_dir().join(format!(
            "azuramedia_test_batch_l2_{}_{}",
            std::process::id(),
            id
        ));
        fs::create_dir_all(&tmp).unwrap();

        let p_cached = tmp.join("cached.png");
        let p_cold = tmp.join("cold.png");
        image::RgbaImage::from_pixel(48, 36, image::Rgba([40, 120, 220, 255]))
            .save(&p_cached)
            .unwrap();
        image::RgbaImage::from_pixel(48, 36, image::Rgba([220, 80, 40, 255]))
            .save(&p_cold)
            .unwrap();

        let meta_of = |p: &Path| {
            let m = fs::metadata(p).unwrap();
            let lm = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
            (p.to_string_lossy().to_string(), lm, m.len())
        };
        let (cached_s, cached_lm, cached_sz) = meta_of(&p_cached);
        let (cold_s, cold_lm, cold_sz) = meta_of(&p_cold);
        let max_size = 300u32;
        let k_cached = thumb_hash_u128(&cached_s, cached_lm, cached_sz, max_size);
        let k_cold = thumb_hash_u128(&cold_s, cold_lm, cold_sz, max_size);

        let engine = ThumbEngine::init(tmp.join("cache")).unwrap();
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();

        // Calentar `cached.png` en SQLite L2 y vaciar la RAM caliente para forzar lectura real desde disco
        let first = rt
            .block_on(engine.get_or_generate(
                cached_s.clone(),
                "image".to_string(),
                cached_lm,
                cached_sz,
                max_size,
                None,
            ))
            .unwrap();
        assert!(first.width > 0 && first.height > 0);
        std::thread::sleep(std::time::Duration::from_millis(240));
        engine.shared.compressed_cache.clear();

        // Lote con `allow_cold_decode = false` (simula scroll rápido):
        // debe entregar el acierto de SQLite L2 y devolver `cache_miss` para el frío.
        let (tx, rx) = mpsc::channel();
        let cb = Arc::new(move |k: u128, r: Result<DecodedThumb, String>| {
            let _ = tx.send((k, r));
        });
        engine.fetch_batch(
            rt.handle(),
            vec![
                ThumbBatchItem {
                    path: cached_s.clone(),
                    media_type: "image".to_string(),
                    max_size,
                    key: k_cached,
                    priority: ThumbPriority::Visible,
                    cancel: None,
                },
                ThumbBatchItem {
                    path: cold_s.clone(),
                    media_type: "image".to_string(),
                    max_size,
                    key: k_cold,
                    priority: ThumbPriority::Visible,
                    cancel: None,
                },
            ],
            false,
            cb,
        );

        let mut results: HashMap<u128, Result<DecodedThumb, String>> = HashMap::new();
        for _ in 0..2 {
            let (k, r) = rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("batch L2 debe responder");
            results.insert(k, r);
        }
        assert!(results.get(&k_cached).unwrap().is_ok());
        assert_eq!(
            results
                .get(&k_cold)
                .unwrap()
                .as_ref()
                .err()
                .map(String::as_str),
            Some("cache_miss")
        );

        // Ahora con `allow_cold_decode = true`, `cold.png` debe decodificarse en el carril nativo L3
        let (tx2, rx2) = mpsc::channel();
        engine.fetch_batch(
            rt.handle(),
            vec![ThumbBatchItem {
                path: cold_s,
                media_type: "image".to_string(),
                max_size,
                key: k_cold,
                priority: ThumbPriority::Visible,
                cancel: None,
            }],
            true,
            Arc::new(move |k, r| {
                let _ = tx2.send((k, r));
            }),
        );
        let (k2, r2) = rx2
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("decodificación fría debe completarse");
        assert_eq!(k2, k_cold);
        assert!(r2.is_ok());

        engine.shutdown();
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn viewport_cancel_token_and_lane_classification_behave_correctly() {
        let gen_counter = Arc::new(AtomicU64::new(7));
        let vp = Arc::new(ViewportWindow::new_unbounded());
        vp.update(50, 60, 55);

        let offscreen = ThumbCancelToken::for_viewport_row(gen_counter.clone(), 7, vp.clone(), 5);
        let visible = ThumbCancelToken::for_viewport_row(gen_counter.clone(), 7, vp.clone(), 55);
        assert!(offscreen.is_cancelled());
        assert!(!visible.is_cancelled());
        assert_eq!(visible.distance_from_center(), 0);

        // Al mover el viewport, `visible` (fila 55) queda cancelado inmediatamente sin tocar `gen_counter`
        vp.update(100, 110, 105);
        assert!(visible.is_cancelled());

        // Clasificación de carriles
        assert!(!is_slow_media_lane(Path::new("foto.jpg"), "image"));
        assert!(!is_slow_media_lane(Path::new("captura.png"), "image"));
        assert!(!is_slow_media_lane(Path::new("anim.gif"), "image"));
        assert!(!is_slow_media_lane(Path::new("raw.cr3"), "image"));
        assert!(is_slow_media_lane(Path::new("iphone.heic"), "image"));
        assert!(is_slow_media_lane(Path::new("modern.avif"), "image"));
        assert!(is_slow_media_lane(Path::new("clip.mp4"), "video"));
        assert!(is_slow_media_lane(Path::new("movie.mkv"), "video"));
    }

    #[test]
    fn encode_queue_applies_backpressure_dedups_yields_for_p0_and_shuts_down_cleanly() {
        let q = Arc::new(EncodeQueue::new(2));
        let epoch = Arc::new(AtomicU64::new(1));
        let dummy = || EncodePayload::Raw {
            thumb: DecodedThumb::from_rgba_slice(4, 4, &vec![255u8; 4 * 4 * 4]),
            is_opaque: true,
        };

        q.push_with_p0_yield(&epoch, 1, 10, dummy(), None, || false);
        // Duplicado debe deduplicarse sin consumir segundo slot
        q.push_with_p0_yield(&epoch, 1, 10, dummy(), None, || false);
        q.push_with_p0_yield(&epoch, 1, 20, dummy(), None, || false);

        // Cola llena (cap=2) y sin P0 esperando -> debe aplicar backpressure limpio hasta que alguien consuma
        let q_prod = q.clone();
        let ep_prod = epoch.clone();
        let (pushed_tx, pushed_rx) = std::sync::mpsc::channel();
        let prod = std::thread::spawn(move || {
            q_prod.push_with_p0_yield(&ep_prod, 1, 30, dummy(), None, || false);
            let _ = pushed_tx.send(());
        });

        assert!(
            pushed_rx
                .recv_timeout(std::time::Duration::from_millis(40))
                .is_err(),
            "debe aplicar backpressure mientras la cola está llena y no hay P0"
        );

        let first = q.pop_blocking().unwrap();
        assert_eq!(first.1, 10);
        pushed_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("productor debe desbloquearse");
        prod.join().unwrap();

        // Ahora cola llena de nuevo (20 y 30) con P0 esperando -> NO debe bloquear al worker L3:
        // debe desplazar la entrada cancelada/fuera de viewport más antigua (o la más vieja) y volver al instante.
        let gen_c = Arc::new(AtomicU64::new(1));
        let vp = Arc::new(ViewportWindow::new_unbounded());
        vp.update(50, 60, 55);
        assert_eq!(q.pop_blocking().unwrap().1, 20);
        let stale_tok = ThumbCancelToken::for_viewport_row(gen_c.clone(), 1, vp.clone(), 2);
        q.push_with_p0_yield(&epoch, 1, 40, dummy(), Some(stale_tok), || false);
        // Ahora hay [30 (sin cancel), 40 (cancelada)] -> con P0 esperando, 40 debe ser desplazada por 50 sin bloquear
        q.push_with_p0_yield(&epoch, 1, 50, dummy(), None, || true);

        assert_eq!(q.pop_blocking().unwrap().1, 30);
        assert_eq!(q.pop_blocking().unwrap().1, 50);

        q.shutdown();
        assert!(q.pop_blocking().is_none());
    }

    #[test]
    fn overscan_token_invalidates_on_jump_unless_promoted_to_visible() {
        let gen_c = Arc::new(AtomicU64::new(3));
        let vp = Arc::new(ViewportWindow::new_unbounded());
        vp.update(20, 40, 30);

        let ov_cancelled = ThumbCancelToken::for_overscan_row(gen_c.clone(), 3, vp.clone(), 35);
        let ov_promoted = ThumbCancelToken::for_overscan_row(gen_c.clone(), 3, vp.clone(), 32);

        assert!(!ov_cancelled.is_cancelled());
        assert!(!ov_promoted.is_cancelled());
        assert!(!ov_promoted.is_promoted_to_visible());

        // Promover a Visible (P0) antes de invalidar el overscan protege la solicitud
        ov_promoted
            .promoted_flag()
            .unwrap()
            .store(true, Ordering::Release);
        assert!(ov_promoted.is_promoted_to_visible());

        vp.invalidate_overscan();
        assert!(ov_cancelled.is_cancelled());
        assert!(
            !ov_promoted.is_cancelled(),
            "una miniatura promovida de P1 a P0 no debe cancelarse por invalidación de overscan"
        );
    }

    #[test]
    fn l15_hit_serves_from_ram_without_touching_sqlite_and_invalidation_evicts_both() {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = std::env::temp_dir().join(format!(
            "azuramedia_test_l15_hit_{}_{}",
            std::process::id(),
            id
        ));
        fs::create_dir_all(&tmp).unwrap();
        let img_path = tmp.join("photo.png");
        let img = image::RgbaImage::from_pixel(120, 90, image::Rgba([40, 120, 220, 255]));
        img.save(&img_path).unwrap();
        let meta = fs::metadata(&img_path).unwrap();
        let path_s = img_path.to_string_lossy().to_string();
        let lm = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let sz = meta.len();
        let max_size = 300u32;
        let key = thumb_hash_u128(&path_s, lm, sz, max_size);

        let engine = ThumbEngine::init(tmp.join("cache")).unwrap();
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();

        // 1) Decodificación inicial -> encoder en segundo plano puebla L1.5 y SQLite L2
        let first = rt
            .block_on(engine.get_or_generate(
                path_s.clone(),
                "image".to_string(),
                lm,
                sz,
                max_size,
                None,
            ))
            .unwrap();
        assert!(first.width > 0 && first.height > 0);
        std::thread::sleep(std::time::Duration::from_millis(240));
        assert!(
            engine.shared.compressed_cache.get(key).is_some(),
            "el encoder debe poblar L1.5 tras codificar la miniatura"
        );

        // 2) Nueva solicitud en modo caché: debe servirse desde L1.5 con 0 consultas nuevas a SQLite
        let reads_before = engine.disk_read_query_count();
        let (tx, rx) = mpsc::channel();
        engine.fetch_batch(
            rt.handle(),
            vec![ThumbBatchItem {
                path: path_s.clone(),
                media_type: "image".to_string(),
                max_size,
                key,
                priority: ThumbPriority::Visible,
                cancel: None,
            }],
            false,
            Arc::new(move |k, r| {
                let _ = tx.send((k, r));
            }),
        );
        let (rk, rres) = rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
        assert_eq!(rk, key);
        assert!(rres.is_ok());
        assert_eq!(
            engine.disk_read_query_count(),
            reads_before,
            "un acierto en L1.5 NO debe consultar SQLite"
        );

        // 3) Invalidar la clave debe expulsarla coherentemente de L1.5 y SQLite
        engine.invalidate_key(key);
        std::thread::sleep(std::time::Duration::from_millis(240));
        assert!(engine.shared.compressed_cache.get(key).is_none());

        let (tx2, rx2) = mpsc::channel();
        engine.fetch_batch(
            rt.handle(),
            vec![ThumbBatchItem {
                path: path_s,
                media_type: "image".to_string(),
                max_size,
                key,
                priority: ThumbPriority::Visible,
                cancel: None,
            }],
            false,
            Arc::new(move |k, r| {
                let _ = tx2.send((k, r));
            }),
        );
        let (_, rres2) = rx2.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
        assert_eq!(rres2.err().as_deref(), Some("cache_miss"));
        assert!(
            engine.disk_read_query_count() > reads_before,
            "tras invalidar L1.5, el miss debe caer a SQLite"
        );

        engine.shutdown();
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn pending_visible_count_stays_balanced_on_p1_to_p0_promotion_and_cancel() {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = std::env::temp_dir().join(format!(
            "azuramedia_test_p0_balance_{}_{}",
            std::process::id(),
            id
        ));
        fs::create_dir_all(&tmp).unwrap();
        let img_path = tmp.join("p1_promoted.png");
        image::RgbaImage::new(48, 48).save(&img_path).unwrap();
        let meta = fs::metadata(&img_path).unwrap();
        let path_s = img_path.to_string_lossy().to_string();
        let lm = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let sz = meta.len();
        let max_size = 240u32;
        let key_ok = thumb_hash_u128(&path_s, lm, sz, max_size);
        let key_cancel = key_ok ^ 0x5555;

        let engine = ThumbEngine::init(tmp.join("cache")).unwrap();
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();

        assert_eq!(engine.pending_visible_count(), 0);

        // Simular líder P1 (Overscan) ya en vuelo para `key_ok`
        let p1_flag = Arc::new(AtomicBool::new(false));
        let p1_batch_flag = Arc::new(AtomicBool::new(false));
        let (leader_tx, _leader_rx) = watch::channel(InFlightState::Pending);
        let leader_guard = InFlightGuard {
            map: engine.in_flight.clone(),
            key: key_ok,
            tx: leader_tx.clone(),
            state: InFlightState::Stale,
        };
        engine.in_flight.lock().unwrap().insert(
            key_ok,
            InFlightEntry {
                tx: leader_tx,
                promoted_flag: Some(p1_flag.clone()),
                batch_promoted: Some(p1_batch_flag.clone()),
            },
        );

        // Simular otro líder P1 en vuelo para `key_cancel` cuyo suscriptor P0 será cancelado por viewport
        let (cancel_tx_w, _cancel_rx_w) = watch::channel(InFlightState::Pending);
        let cancel_leader_guard = InFlightGuard {
            map: engine.in_flight.clone(),
            key: key_cancel,
            tx: cancel_tx_w.clone(),
            state: InFlightState::Stale,
        };
        engine.in_flight.lock().unwrap().insert(
            key_cancel,
            InFlightEntry {
                tx: cancel_tx_w,
                promoted_flag: Some(Arc::new(AtomicBool::new(false))),
                batch_promoted: None,
            },
        );

        let gen_c = Arc::new(AtomicU64::new(1));
        let vp = Arc::new(ViewportWindow::new_unbounded());
        vp.update(10, 20, 15);
        let cancel_tok = ThumbCancelToken::for_viewport_row(gen_c, 1, vp.clone(), 15);

        let (done_tx, done_rx) = mpsc::channel();
        engine.fetch_batch(
            rt.handle(),
            vec![
                ThumbBatchItem {
                    path: path_s,
                    media_type: "image".to_string(),
                    max_size,
                    key: key_ok,
                    priority: ThumbPriority::Visible,
                    cancel: None,
                },
                ThumbBatchItem {
                    path: "missing.png".to_string(),
                    media_type: "image".to_string(),
                    max_size,
                    key: key_cancel,
                    priority: ThumbPriority::Visible,
                    cancel: Some(cancel_tok),
                },
            ],
            true,
            Arc::new(move |k, r| {
                let _ = done_tx.send((k, r));
            }),
        );

        assert!(
            p1_flag.load(Ordering::Acquire),
            "P1 debe haberse promovido a P0"
        );
        assert!(
            p1_batch_flag.load(Ordering::Acquire),
            "lote L2 de P1 debe haberse promovido a P0"
        );
        assert_eq!(
            engine.pending_visible_count(),
            2,
            "ambos suscriptores P0 deben mantener contador exacto mientras esperan"
        );

        // Mover viewport fuera de fila 15 y soltar ambos líderes (uno reintenta con éxito, otro cancela)
        vp.update(100, 120, 110);
        drop(leader_guard);
        drop(cancel_leader_guard);

        let mut outcomes = HashMap::new();
        for _ in 0..2 {
            let (k, r) = done_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap();
            outcomes.insert(k, r);
        }
        assert!(outcomes.get(&key_ok).unwrap().is_ok());
        assert_eq!(
            outcomes
                .get(&key_cancel)
                .unwrap()
                .as_ref()
                .err()
                .map(String::as_str),
            Some("stale")
        );

        // Esperar un instante para que las tareas Tokio ejecuten el Drop del guardia tras `cb_wait`
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while engine.pending_visible_count() != 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(
            engine.pending_visible_count(),
            0,
            "pending_visible_count debe volver exactamente a 0 sin fugas ni underflow"
        );

        engine.shutdown();
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn slow_visible_video_does_not_block_fast_image_overscan() {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = std::env::temp_dir().join(format!(
            "azuramedia_test_slow_fast_decouple_{}_{}",
            std::process::id(),
            id
        ));
        fs::create_dir_all(&tmp).unwrap();
        let img_path = tmp.join("fast_ov.png");
        image::RgbaImage::from_pixel(64, 48, image::Rgba([80, 180, 120, 255]))
            .save(&img_path)
            .unwrap();
        let meta = fs::metadata(&img_path).unwrap();
        let path_s = img_path.to_string_lossy().to_string();
        let lm = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let sz = meta.len();
        let max_size = 240u32;
        let key = thumb_hash_u128(&path_s, lm, sz, max_size);

        let engine = ThumbEngine::init(tmp.join("cache")).unwrap();
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();

        // Simular un video visible (P0) activo en el carril lento
        engine.pending_visible_slow.store(1, Ordering::Release);

        let (tx, rx) = mpsc::channel();
        engine.fetch_batch(
            rt.handle(),
            vec![ThumbBatchItem {
                path: path_s,
                media_type: "image".to_string(),
                max_size,
                key,
                priority: ThumbPriority::Overscan,
                cancel: None,
            }],
            true,
            Arc::new(move |k, r| {
                let _ = tx.send((k, r));
            }),
        );

        let (rk, rres) = rx
            .recv_timeout(std::time::Duration::from_secs(3))
            .expect("el overscan de imagen NO debe quedar bloqueado por un video visible lento");
        assert_eq!(rk, key);
        assert!(rres.is_ok());

        engine.pending_visible_slow.store(0, Ordering::Release);
        engine.shutdown();
        let _ = fs::remove_dir_all(&tmp);
    }
}
