use crate::cache::LruCache;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use super::ThumbCancelToken;

// ---------------------------------------------------------------------------
// Ventana atómica de viewport (cancelación y cercanía lock-free en nanosegundos)
// ---------------------------------------------------------------------------

const UNBOUNDED_VIEWPORT_RANGE: u64 = u32::MAX as u64;

#[inline]
fn pack_row_range(lo: u32, hi: u32) -> u64 {
    (lo as u64) | ((hi as u64) << 32)
}

#[inline]
fn unpack_row_range(packed: u64) -> (u32, u32) {
    (packed as u32, (packed >> 32) as u32)
}

type CancelListener = Box<dyn Fn() -> bool + Send>;

pub struct ViewportWindow {
    alive_range: AtomicU64,
    center_row: AtomicU32,
    overscan_gen: AtomicU64,
    has_cancel_listeners: AtomicBool,
    cancel_listeners: Mutex<Vec<CancelListener>>,
}

impl ViewportWindow {
    pub fn new_unbounded() -> Self {
        Self {
            alive_range: AtomicU64::new(UNBOUNDED_VIEWPORT_RANGE),
            center_row: AtomicU32::new(0),
            overscan_gen: AtomicU64::new(0),
            has_cancel_listeners: AtomicBool::new(false),
            cancel_listeners: Mutex::new(Vec::new()),
        }
    }

    pub fn clear_bounds(&self) {
        self.center_row.store(0, Ordering::Relaxed);
        self.alive_range
            .store(UNBOUNDED_VIEWPORT_RANGE, Ordering::Release);
        self.overscan_gen.fetch_add(1, Ordering::AcqRel);
        self.notify_cancel_listeners();
    }

    /// Actualiza la ventana viva `[lo, hi]` y la fila central `center`.
    /// Devuelve `true` si el rango `[lo, hi]` cambió respecto al valor anterior.
    pub fn update(&self, lo: u32, hi: u32, center: u32) -> bool {
        let clamped_lo = lo.min(hi).min(u32::MAX - 1);
        let clamped_hi = hi.max(clamped_lo);
        let packed = pack_row_range(clamped_lo, clamped_hi);
        self.center_row.store(center, Ordering::Relaxed);
        let changed = self.alive_range.swap(packed, Ordering::Release) != packed;
        if changed {
            self.notify_cancel_listeners();
        }
        changed
    }

    #[inline]
    pub fn overscan_gen(&self) -> u64 {
        self.overscan_gen.load(Ordering::Acquire)
    }

    /// Cancela instantáneamente todas las tareas de overscan (Prioridad 1) en cola y en vuelo
    /// sin afectar las solicitudes visibles (Prioridad 0).
    pub fn invalidate_overscan(&self) -> u64 {
        let next = self.overscan_gen.fetch_add(1, Ordering::AcqRel) + 1;
        self.notify_cancel_listeners();
        next
    }

    #[inline]
    pub fn is_overscan_stale(&self, expected_gen: u64) -> bool {
        self.overscan_gen.load(Ordering::Acquire) != expected_gen
    }

    /// Registra un listener reactivo para despertar esperas bloqueantes (p. ej. FFmpeg) ante scroll o cambio de vista.
    /// El cierre debe devolver `true` mientras el receptor siga activo y `false` para ser podado automáticamente.
    pub(super) fn register_cancel_listener(&self, listener: CancelListener) {
        if let Ok(mut list) = self.cancel_listeners.lock() {
            list.push(listener);
            self.has_cancel_listeners.store(true, Ordering::Release);
        }
    }

    /// Notifica a todos los listeners activos y depura los ya cerrados (coste ~0 ns si no hay listeners).
    pub fn notify_cancel_listeners(&self) {
        if !self.has_cancel_listeners.load(Ordering::Acquire) {
            return;
        }
        if let Ok(mut list) = self.cancel_listeners.lock() {
            list.retain(|cb| cb());
            if list.is_empty() {
                self.has_cancel_listeners.store(false, Ordering::Release);
            }
        }
    }

    #[inline]
    pub fn is_row_outside(&self, row: u32) -> bool {
        let packed = self.alive_range.load(Ordering::Acquire);
        if packed == UNBOUNDED_VIEWPORT_RANGE {
            return false;
        }
        let (lo, hi) = unpack_row_range(packed);
        row < lo || row > hi
    }

    #[inline]
    pub fn distance_from_center(&self, row: u32) -> u32 {
        row.abs_diff(self.center_row.load(Ordering::Relaxed))
    }

    #[cfg(test)]
    pub fn bounds(&self) -> Option<(u32, u32)> {
        let packed = self.alive_range.load(Ordering::Acquire);
        if packed == UNBOUNDED_VIEWPORT_RANGE {
            None
        } else {
            Some(unpack_row_range(packed))
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ThumbPriority {
    /// Visible actualmente en pantalla (o visor / selector de portada).
    Visible = 0,
    /// Precarga anticipada adyacente al viewport (estrictamente subordinada a `Visible`).
    Overscan = 1,
}

// ---------------------------------------------------------------------------
// Pool dedicado de hilos con cola priorizada en vivo por cercanía al viewport
// y subordinación estricta de Prioridad 1 (Overscan) frente a Prioridad 0 (Visible)
// ---------------------------------------------------------------------------

struct QueuedJob<T> {
    priority: ThumbPriority,
    seq: u64,
    cancel: Option<ThumbCancelToken>,
    payload: T,
}

impl<T> QueuedJob<T> {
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
}

struct PoolQueue<T> {
    jobs: Vec<QueuedJob<T>>,
    next_seq: u64,
    shutting_down: bool,
}

pub(super) struct PriorityWorkerPool<T: Send + 'static> {
    max_queue: usize,
    state: Arc<(Mutex<PoolQueue<T>>, Condvar)>,
    pending_visible: Arc<AtomicUsize>,
    queued_visible: Arc<AtomicUsize>,
    on_cancel: Arc<dyn Fn(T) + Send + Sync>,
    handles: Mutex<Vec<std::thread::JoinHandle<()>>>,
}

impl<T: Send + 'static> PriorityWorkerPool<T> {
    pub(super) fn new<F, C>(
        name_prefix: &str,
        workers: usize,
        max_queue: usize,
        pending_visible: Arc<AtomicUsize>,
        worker_fn: F,
        on_cancel: C,
    ) -> Arc<Self>
    where
        F: Fn(T) + Send + Sync + 'static,
        C: Fn(T) + Send + Sync + 'static,
    {
        let worker_count = workers.max(1);
        let state = Arc::new((
            Mutex::new(PoolQueue {
                jobs: Vec::with_capacity(max_queue.min(128)),
                next_seq: 0,
                shutting_down: false,
            }),
            Condvar::new(),
        ));
        let queued_visible = Arc::new(AtomicUsize::new(0));
        let worker_fn = Arc::new(worker_fn);
        let on_cancel: Arc<dyn Fn(T) + Send + Sync> = Arc::new(on_cancel);
        let mut handles = Vec::with_capacity(worker_count);

        for idx in 0..worker_count {
            let st_arc = state.clone();
            let pv_arc = pending_visible.clone();
            let qv_arc = queued_visible.clone();
            let run_fn = worker_fn.clone();
            let cancel_fn = on_cancel.clone();
            if let Ok(handle) = std::thread::Builder::new()
                .name(format!("{name_prefix}-{idx}"))
                .spawn(move || {
                    Self::worker_loop(st_arc, pv_arc, qv_arc, run_fn, cancel_fn);
                })
            {
                handles.push(handle);
            }
        }

        Arc::new(Self {
            max_queue: max_queue.max(1),
            state,
            pending_visible,
            queued_visible,
            on_cancel,
            handles: Mutex::new(handles),
        })
    }

    #[inline]
    fn recount_queued_visible(jobs: &[QueuedJob<T>], counter: &AtomicUsize) {
        let count = jobs
            .iter()
            .filter(|j| j.effective_priority() == ThumbPriority::Visible)
            .count();
        counter.store(count, Ordering::Release);
    }

    #[inline]
    pub(super) fn has_queued_visible(&self) -> bool {
        self.queued_visible.load(Ordering::Acquire) > 0
    }

    pub(super) fn wake_all(&self) {
        if let Ok(guard) = self.state.0.lock() {
            Self::recount_queued_visible(&guard.jobs, &self.queued_visible);
            self.state.1.notify_all();
        }
    }

    fn sweep_cancelled(jobs: &mut Vec<QueuedJob<T>>, out: &mut Vec<T>) {
        let mut i = 0;
        while i < jobs.len() {
            if jobs[i].cancel.as_ref().is_some_and(|c| c.is_cancelled()) {
                out.push(jobs.swap_remove(i).payload);
            } else {
                i += 1;
            }
        }
    }

    #[inline]
    fn best_job_index(jobs: &[QueuedJob<T>]) -> usize {
        let mut best_idx = 0usize;
        let mut best_key = (
            jobs[0].effective_priority(),
            jobs[0]
                .cancel
                .as_ref()
                .map_or(0, ThumbCancelToken::distance_from_center),
            std::cmp::Reverse(jobs[0].seq),
        );
        for (idx, job) in jobs.iter().enumerate().skip(1) {
            let key = (
                job.effective_priority(),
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

    #[inline]
    fn worst_job_index(jobs: &[QueuedJob<T>]) -> usize {
        let mut worst_idx = 0usize;
        let mut worst_key = (
            jobs[0].effective_priority(),
            jobs[0]
                .cancel
                .as_ref()
                .map_or(0, ThumbCancelToken::distance_from_center),
            std::cmp::Reverse(jobs[0].seq),
        );
        for (idx, job) in jobs.iter().enumerate().skip(1) {
            let key = (
                job.effective_priority(),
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

    fn worker_loop(
        state: Arc<(Mutex<PoolQueue<T>>, Condvar)>,
        pending_visible: Arc<AtomicUsize>,
        queued_visible: Arc<AtomicUsize>,
        worker_fn: Arc<dyn Fn(T) + Send + Sync>,
        on_cancel: Arc<dyn Fn(T) + Send + Sync>,
    ) {
        let (lock, cv) = &*state;
        let mut cancelled_batch: Vec<T> = Vec::new();
        loop {
            let next_job = {
                let Ok(mut guard) = lock.lock() else {
                    break;
                };
                loop {
                    Self::sweep_cancelled(&mut guard.jobs, &mut cancelled_batch);
                    if guard.shutting_down {
                        for j in guard.jobs.drain(..) {
                            cancelled_batch.push(j.payload);
                        }
                        queued_visible.store(0, Ordering::Release);
                        break None;
                    }
                    if !guard.jobs.is_empty() {
                        let best_idx = Self::best_job_index(&guard.jobs);
                        let best_prio = guard.jobs[best_idx].effective_priority();
                        // Subordinación estricta: no iniciar trabajos de Overscan (P1) mientras
                        // exista cualquier miniatura Visible (P0) pendiente en el carril correspondiente.
                        if best_prio == ThumbPriority::Visible
                            || pending_visible.load(Ordering::Acquire) == 0
                        {
                            let job = guard.jobs.swap_remove(best_idx);
                            Self::recount_queued_visible(&guard.jobs, &queued_visible);
                            break Some(job);
                        }
                    }
                    Self::recount_queued_visible(&guard.jobs, &queued_visible);
                    if !cancelled_batch.is_empty() {
                        // Liberar mutex antes de invocar `on_cancel` para evitar bloqueos cruzados.
                        drop(guard);
                        for p in cancelled_batch.drain(..) {
                            on_cancel(p);
                        }
                        let Ok(g2) = lock.lock() else {
                            return;
                        };
                        guard = g2;
                        continue;
                    }
                    let Ok(g2) = cv.wait(guard) else {
                        return;
                    };
                    guard = g2;
                }
            };

            for p in cancelled_batch.drain(..) {
                on_cancel(p);
            }

            let Some(job) = next_job else {
                break;
            };
            if job.cancel.as_ref().is_some_and(|c| c.is_cancelled()) {
                on_cancel(job.payload);
            } else {
                if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| worker_fn(job.payload)))
                    .is_err()
                {
                    eprintln!("thumbnail worker panicked; worker thread will continue");
                }
            }
        }
    }

    pub(super) fn submit(
        &self,
        priority: ThumbPriority,
        cancel: Option<ThumbCancelToken>,
        payload: T,
    ) {
        if cancel.as_ref().is_some_and(|c| c.is_cancelled()) {
            (self.on_cancel)(payload);
            return;
        }
        let mut evicted: Vec<T> = Vec::new();
        let rejected = {
            let (lock, cv) = &*self.state;
            let Ok(mut guard) = lock.lock() else {
                (self.on_cancel)(payload);
                return;
            };
            if guard.shutting_down {
                Some(payload)
            } else {
                let seq = guard.next_seq;
                guard.next_seq = guard.next_seq.wrapping_add(1);
                let job = QueuedJob {
                    priority,
                    seq,
                    cancel,
                    payload,
                };
                let eff_prio = job.effective_priority();
                guard.jobs.push(job);
                if guard.jobs.len() > self.max_queue {
                    Self::sweep_cancelled(&mut guard.jobs, &mut evicted);
                    while guard.jobs.len() > self.max_queue {
                        let worst_idx = Self::worst_job_index(&guard.jobs);
                        evicted.push(guard.jobs.swap_remove(worst_idx).payload);
                    }
                }
                Self::recount_queued_visible(&guard.jobs, &self.queued_visible);
                if eff_prio == ThumbPriority::Visible
                    || self.pending_visible.load(Ordering::Acquire) == 0
                {
                    cv.notify_one();
                }
                None
            }
        };

        if let Some(p) = rejected {
            (self.on_cancel)(p);
        }
        for p in evicted {
            (self.on_cancel)(p);
        }
    }

    /// Inserta un lote completo bajo una única adquisición del `Mutex` y recalcula
    /// `queued_visible` una sola vez, evitando contención `O(N * Q)` en fan-out L2/L3.
    pub(super) fn submit_batch(&self, items: Vec<(ThumbPriority, Option<ThumbCancelToken>, T)>) {
        if items.is_empty() {
            return;
        }
        let mut evicted: Vec<T> = Vec::new();
        let mut alive: Vec<(ThumbPriority, Option<ThumbCancelToken>, T)> =
            Vec::with_capacity(items.len());
        for (priority, cancel, payload) in items {
            if cancel.as_ref().is_some_and(|c| c.is_cancelled()) {
                evicted.push(payload);
            } else {
                alive.push((priority, cancel, payload));
            }
        }

        if !alive.is_empty() {
            let (lock, cv) = &*self.state;
            if let Ok(mut guard) = lock.lock() {
                if guard.shutting_down {
                    for (_, _, payload) in alive {
                        evicted.push(payload);
                    }
                } else {
                    let pending_vis_zero = self.pending_visible.load(Ordering::Acquire) == 0;
                    let mut wakeable_count = 0usize;
                    guard.jobs.reserve(alive.len());
                    for (priority, cancel, payload) in alive {
                        let seq = guard.next_seq;
                        guard.next_seq = guard.next_seq.wrapping_add(1);
                        let job = QueuedJob {
                            priority,
                            seq,
                            cancel,
                            payload,
                        };
                        if job.effective_priority() == ThumbPriority::Visible || pending_vis_zero {
                            wakeable_count += 1;
                        }
                        guard.jobs.push(job);
                    }
                    if guard.jobs.len() > self.max_queue {
                        Self::sweep_cancelled(&mut guard.jobs, &mut evicted);
                        while guard.jobs.len() > self.max_queue {
                            let worst_idx = Self::worst_job_index(&guard.jobs);
                            evicted.push(guard.jobs.swap_remove(worst_idx).payload);
                        }
                    }
                    Self::recount_queued_visible(&guard.jobs, &self.queued_visible);
                    if wakeable_count == 1 {
                        cv.notify_one();
                    } else if wakeable_count > 1 {
                        cv.notify_all();
                    }
                }
            } else {
                for (_, _, payload) in alive {
                    evicted.push(payload);
                }
            }
        }

        for p in evicted {
            (self.on_cancel)(p);
        }
    }

    /// Expulsa de inmediato cualquier trabajo encolado cuya fila ya salió del viewport vivo
    /// o cuyo `overscan_gen` fue invalidado.
    pub(super) fn purge_cancelled(&self) {
        let mut evicted: Vec<T> = Vec::new();
        if let Ok(mut guard) = self.state.0.lock() {
            Self::sweep_cancelled(&mut guard.jobs, &mut evicted);
            Self::recount_queued_visible(&guard.jobs, &self.queued_visible);
        }
        for p in evicted {
            (self.on_cancel)(p);
        }
    }

    pub(super) fn shutdown(&self) {
        let mut drained: Vec<T> = Vec::new();
        if let Ok(mut guard) = self.state.0.lock() {
            guard.shutting_down = true;
            for j in guard.jobs.drain(..) {
                drained.push(j.payload);
            }
            self.queued_visible.store(0, Ordering::Release);
            self.state.1.notify_all();
        }
        for p in drained {
            (self.on_cancel)(p);
        }
        let handles = self
            .handles
            .lock()
            .ok()
            .map(|mut g| std::mem::take(&mut *g))
            .unwrap_or_default();
        for h in handles {
            let _ = h.join();
        }
    }
}

impl<T: Send + 'static> Drop for PriorityWorkerPool<T> {
    fn drop(&mut self) {
        self.shutdown();
    }
}

// ---------------------------------------------------------------------------
// Caché L1.5 sharded de bytes JPEG comprimidos en RAM (`Arc<Vec<u8>>`, 0 copias)
// ---------------------------------------------------------------------------

pub(super) struct ShardedCompressedCache {
    shards: Vec<Mutex<LruCache<u128, Arc<Vec<u8>>>>>,
    mask: usize,
}

impl ShardedCompressedCache {
    pub(super) fn new(shard_count: usize, total_max_bytes: usize, max_item_bytes: usize) -> Self {
        let count = shard_count.max(1).next_power_of_two();
        let base_budget = total_max_bytes / count;
        let rem = total_max_bytes % count;
        let mut shards = Vec::with_capacity(count);
        for idx in 0..count {
            let shard_budget = (base_budget + usize::from(idx < rem)).max(1);
            let item_cap = max_item_bytes.min(shard_budget).max(1);
            shards.push(Mutex::new(LruCache::with_weight_limit(
                shard_budget,
                item_cap,
            )));
        }
        Self {
            shards,
            mask: count - 1,
        }
    }

    #[inline]
    fn shard_idx(&self, key: u128) -> usize {
        let mixed = (key as u64) ^ ((key >> 64) as u64);
        (mixed.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 32) as usize & self.mask
    }

    #[inline]
    pub(super) fn get(&self, key: u128) -> Option<Arc<Vec<u8>>> {
        let idx = self.shard_idx(key);
        self.shards[idx].lock().ok()?.get_cloned(&key)
    }

    #[inline]
    pub(super) fn insert(&self, key: u128, bytes: Arc<Vec<u8>>) {
        let len = bytes.len();
        if len == 0 {
            return;
        }
        let idx = self.shard_idx(key);
        if let Ok(mut shard) = self.shards[idx].lock() {
            shard.insert_weighted(key, bytes, len);
        }
    }

    #[inline]
    pub(super) fn remove(&self, key: u128) -> bool {
        let idx = self.shard_idx(key);
        self.shards[idx]
            .lock()
            .ok()
            .is_some_and(|mut shard| shard.remove(&key))
    }

    pub(super) fn clear(&self) {
        for shard in &self.shards {
            if let Ok(mut guard) = shard.lock() {
                guard.clear();
            }
        }
    }

    #[cfg(test)]
    pub(super) fn total_bytes(&self) -> usize {
        self.shards
            .iter()
            .filter_map(|s| s.lock().ok().map(|g| g.total_weight()))
            .sum()
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.shards
            .iter()
            .filter_map(|s| s.lock().ok().map(|g| g.len()))
            .sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn sharded_compressed_cache_respects_budget_lru_invalidation_and_concurrency() {
        // 1 shard determinista para verificar orden LRU exacto, presupuesto y compactación
        let single = ShardedCompressedCache::new(1, 1000, 600);
        single.insert(1, Arc::new(vec![1u8; 400]));
        single.insert(2, Arc::new(vec![2u8; 400]));
        assert_eq!(single.total_bytes(), 800);
        assert_eq!(single.len(), 2);
        // Tocar clave 1 para mantenerla MRU
        assert_eq!(single.get(1).unwrap().len(), 400);
        // Insertar clave 3 (400 B) -> debe evictar clave 2 (LRU) manteniendo total <= 1000
        single.insert(3, Arc::new(vec![3u8; 400]));
        assert!(single.get(1).is_some());
        assert!(single.get(2).is_none());
        assert!(single.get(3).is_some());
        assert_eq!(single.total_bytes(), 800);

        // Invalidación puntual libera peso exacto
        assert!(single.remove(1));
        assert!(single.get(1).is_none());
        assert_eq!(single.total_bytes(), 400);
        assert!(!single.remove(1));

        // 16 shards concurrentes con presupuesto estricto de 16 KB (1 KB por shard)
        let sharded = Arc::new(ShardedCompressedCache::new(16, 16 * 1024, 512));
        let mut handles = Vec::new();
        for t in 0..8u128 {
            let c = sharded.clone();
            handles.push(std::thread::spawn(move || {
                for i in 0..200u128 {
                    let k = (t << 32) | i;
                    c.insert(k, Arc::new(vec![(i & 0xFF) as u8; 256]));
                    if i % 3 == 0 {
                        let _ = c.get(k);
                    }
                    if i % 7 == 0 {
                        let _ = c.remove(k.saturating_sub(1));
                    }
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        assert!(
            sharded.total_bytes() <= 16 * 1024,
            "total_bytes {} debe respetar presupuesto de 16 KB",
            sharded.total_bytes()
        );
        sharded.clear();
        assert_eq!(sharded.total_bytes(), 0);
        assert_eq!(sharded.len(), 0);
    }

    #[test]
    fn viewport_window_tracks_bounds_live_distance_and_overscan_invalidation() {
        let vp = ViewportWindow::new_unbounded();
        assert_eq!(vp.bounds(), None);
        assert!(!vp.is_row_outside(500));

        assert!(vp.update(10, 20, 15));
        assert!(!vp.update(10, 20, 15));
        assert_eq!(vp.bounds(), Some((10, 20)));
        assert!(vp.is_row_outside(9));
        assert!(!vp.is_row_outside(10));
        assert!(!vp.is_row_outside(20));
        assert!(vp.is_row_outside(21));
        assert_eq!(vp.distance_from_center(15), 0);
        assert_eq!(vp.distance_from_center(12), 3);

        let g0 = vp.overscan_gen();
        assert!(!vp.is_overscan_stale(g0));
        let g1 = vp.invalidate_overscan();
        assert!(g1 > g0);
        assert!(vp.is_overscan_stale(g0));
        assert!(!vp.is_overscan_stale(g1));

        vp.clear_bounds();
        assert!(!vp.is_row_outside(999));
    }

    #[test]
    fn priority_pool_picks_closest_to_viewport_purges_stale_and_evicts_worst() {
        let gen_counter = Arc::new(AtomicU64::new(1));
        let vp = Arc::new(ViewportWindow::new_unbounded());
        let pending_vis = Arc::new(AtomicUsize::new(0));
        vp.update(45, 55, 50);

        let (gate_tx, gate_rx) = mpsc::channel::<()>();
        let gate_rx = Mutex::new(gate_rx);
        let (ran_tx, ran_rx) = mpsc::channel::<u32>();
        let (cancel_tx, cancel_rx) = mpsc::channel::<u32>();
        let (started_tx, started_rx) = mpsc::channel::<()>();

        let pool = PriorityWorkerPool::new(
            "test-prio",
            1,
            3,
            pending_vis,
            move |id: u32| {
                if id == 0 {
                    let _ = started_tx.send(());
                    let _ = gate_rx.lock().unwrap().recv();
                } else {
                    let _ = ran_tx.send(id);
                }
            },
            move |id: u32| {
                let _ = cancel_tx.send(id);
            },
        );

        pool.submit(ThumbPriority::Visible, None, 0);
        started_rx.recv().unwrap();

        let tok_for = |row: u32| {
            Some(ThumbCancelToken::for_viewport_row(
                gen_counter.clone(),
                1,
                vp.clone(),
                row,
            ))
        };

        pool.submit(ThumbPriority::Overscan, tok_for(50), 101);
        pool.submit(ThumbPriority::Visible, tok_for(55), 102);
        pool.submit(ThumbPriority::Visible, tok_for(50), 103);
        pool.submit(ThumbPriority::Visible, tok_for(46), 104);

        assert_eq!(cancel_rx.recv().unwrap(), 101);

        vp.update(44, 52, 46);
        pool.purge_cancelled();
        assert_eq!(cancel_rx.recv().unwrap(), 102);

        gate_tx.send(()).unwrap();
        assert_eq!(ran_rx.recv().unwrap(), 104);
        assert_eq!(ran_rx.recv().unwrap(), 103);

        pool.shutdown();
    }

    #[test]
    fn priority_pool_subordinates_overscan_to_visible_and_cancels_p1_on_jump() {
        let gen_counter = Arc::new(AtomicU64::new(1));
        let vp = Arc::new(ViewportWindow::new_unbounded());
        let pending_vis = Arc::new(AtomicUsize::new(1)); // Simula P0 activo en el carril
        vp.update(40, 70, 50);

        let (ran_tx, ran_rx) = mpsc::channel::<u32>();
        let (cancel_tx, cancel_rx) = mpsc::channel::<u32>();

        let pool = PriorityWorkerPool::new(
            "test-p1-sub",
            1,
            8,
            pending_vis.clone(),
            move |id: u32| {
                let _ = ran_tx.send(id);
            },
            move |id: u32| {
                let _ = cancel_tx.send(id);
            },
        );

        let ov_tok = ThumbCancelToken::for_overscan_row(gen_counter.clone(), 1, vp.clone(), 62);
        let vis_tok = ThumbCancelToken::for_viewport_row(gen_counter.clone(), 1, vp.clone(), 50);

        // Con P0 pendiente (`pending_vis == 1`), Overscan (P1) NO debe ejecutarse todavía
        pool.submit(ThumbPriority::Overscan, Some(ov_tok.clone()), 201);
        assert!(
            ran_rx.recv_timeout(Duration::from_millis(45)).is_err(),
            "Overscan no debe arrancar mientras exista P0 pendiente"
        );

        // Pero una tarea P0 sí debe ejecutarse inmediatamente
        pool.submit(ThumbPriority::Visible, Some(vis_tok), 202);
        assert_eq!(ran_rx.recv_timeout(Duration::from_secs(1)).unwrap(), 202);

        // Salto brusco -> invalidar overscan cancela P1 al instante sin tocar P0
        vp.invalidate_overscan();
        pool.purge_cancelled();
        assert_eq!(cancel_rx.recv_timeout(Duration::from_secs(1)).unwrap(), 201);

        // Nuevo overscan (nueva generación) debe arrancar en cuanto P0 llegue a 0
        let ov_tok2 = ThumbCancelToken::for_overscan_row(gen_counter, 1, vp, 64);
        pool.submit(ThumbPriority::Overscan, Some(ov_tok2), 203);
        assert!(ran_rx.recv_timeout(Duration::from_millis(35)).is_err());

        pending_vis.store(0, Ordering::Release);
        pool.wake_all();
        assert_eq!(ran_rx.recv_timeout(Duration::from_secs(1)).unwrap(), 203);

        pool.shutdown();
    }

    #[test]
    fn priority_pool_submit_batch_runs_all_alive_and_evicts_cancelled() {
        let gen_counter = Arc::new(AtomicU64::new(1));
        let vp = Arc::new(ViewportWindow::new_unbounded());
        let pending_vis = Arc::new(AtomicUsize::new(0));
        vp.update(10, 20, 15);

        let (ran_tx, ran_rx) = mpsc::channel::<u32>();
        let (cancel_tx, cancel_rx) = mpsc::channel::<u32>();

        let pool = PriorityWorkerPool::new(
            "test-batch",
            2,
            8,
            pending_vis,
            move |id: u32| {
                let _ = ran_tx.send(id);
            },
            move |id: u32| {
                let _ = cancel_tx.send(id);
            },
        );

        let alive_tok = Some(ThumbCancelToken::for_viewport_row(
            gen_counter.clone(),
            1,
            vp.clone(),
            15,
        ));
        let stale_tok = Some(ThumbCancelToken::for_viewport_row(gen_counter, 1, vp, 99));

        pool.submit_batch(vec![
            (ThumbPriority::Visible, stale_tok, 1),
            (ThumbPriority::Visible, alive_tok.clone(), 2),
            (ThumbPriority::Visible, alive_tok, 3),
        ]);

        assert_eq!(cancel_rx.recv_timeout(Duration::from_secs(1)).unwrap(), 1);
        let mut ran = vec![
            ran_rx.recv_timeout(Duration::from_secs(1)).unwrap(),
            ran_rx.recv_timeout(Duration::from_secs(1)).unwrap(),
        ];
        ran.sort_unstable();
        assert_eq!(ran, vec![2, 3]);

        pool.shutdown();
    }

    #[test]
    fn priority_pool_survives_worker_panic() {
        let pending_vis = Arc::new(AtomicUsize::new(0));
        let (ran_tx, ran_rx) = mpsc::channel();
        let pool = PriorityWorkerPool::new(
            "test-panic",
            1,
            2,
            pending_vis,
            move |id: u32| {
                if id == 1 {
                    panic!("test worker panic");
                }
                let _ = ran_tx.send(id);
            },
            |_| {},
        );

        pool.submit(ThumbPriority::Visible, None, 1);
        pool.submit(ThumbPriority::Visible, None, 2);

        assert_eq!(ran_rx.recv_timeout(Duration::from_secs(1)).unwrap(), 2);
        pool.shutdown();
    }
}
