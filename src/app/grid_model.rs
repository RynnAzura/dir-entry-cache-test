use crate::db::{DbState, FolderSummary, TimelineBucket, ViewMeta, ViewMode, ViewQuery};
use crate::scanner::MediaEntry;
use crate::thumbs::{
    DecodedThumb, ThumbBatchItem, ThumbCancelToken, ThumbEngine, ThumbPriority, ViewportWindow,
    thumb_hash_u128,
};
use crate::{GalleryRow, TileItem, TimelineYearJump};
use slint::{
    Image, Model, ModelNotify, ModelRc, ModelTracker, SharedString, Timer, TimerMode, VecModel,
};
use std::any::Any;
use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::rc::{Rc, Weak as RcWeak};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::helpers::{badge_for_entry, decoded_to_slint_image};
use super::layout::{GridLayoutEngine, RowPlan, ScrollAnchor};
use super::lru::{PageLru, UiThumbLru};
use super::selection::SelectionState;
use super::thumb_cache_loader;
use super::{PAGE_SIZE, run_on_ui};

const FAST_ALIVE_ROW_MARGIN: usize = 2;
const FAST_SCROLL_ENTER_PX_S: f32 = 3400.0;
const FAST_SCROLL_EXIT_PX_S: f32 = 1200.0;
const DIR_HYSTERESIS_PX: f32 = 28.0;
const BIG_JUMP_VIEWPORT_RATIO: f32 = 0.85;
const SCROLL_SETTLE_MS: u64 = 35;
const OVERSCAN_SETTLE_DELAY_MS: u64 = 30;
const OVERSCAN_SMOOTH_DELAY_MS: u64 = 60;
const MAX_OVERSCAN_BATCH_ITEMS: usize = 48;
const MAX_OVERSCAN_PAGES_PER_BURST: usize = 2;
const STALE_RETRY_MS: u64 = 55;
const UI_THUMB_BATCH_WINDOW_MS: u64 = 8;
const MAX_UI_THUMBS_PER_FRAME: usize = 40;
const ACTIVE_ROW_MODEL_PRUNE_THRESHOLD: usize = 36;
const ACTIVE_ROW_MODEL_KEEP_MARGIN: usize = 8;

/// Nivel máximo de solicitud ya en vuelo para una clave de miniatura.
/// Permite promover instantáneamente `VisibleCacheOnly -> VisibleCold` al frenar el scroll
/// sin esperar a que vuelva `cache_miss` + timer de reintento.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum ThumbRequestState {
    Overscan = 0,
    VisibleCacheOnly = 1,
    VisibleCold = 2,
}

pub(super) struct CompletedThumbEvent<T = DecodedThumb> {
    pub(super) gen_id: u64,
    pub(super) key: u128,
    pub(super) result: Result<T, String>,
}

struct ThumbUiBatcherInner<T> {
    queue: Vec<CompletedThumbEvent<T>>,
    scheduled: bool,
    last_flush: Option<Instant>,
}

/// Acumulador concurrente de entregas hacia el hilo UI:
/// - Primer resultado tras inactividad: latencia 0 ms (despacho inmediato).
/// - Ráfagas: coalescing a como máximo 1 flush pendiente por ventana de ~8 ms.
pub(super) struct ThumbUiBatcher<T = DecodedThumb> {
    window: Duration,
    inner: Mutex<ThumbUiBatcherInner<T>>,
}

impl<T> ThumbUiBatcher<T> {
    pub(super) fn new(window: Duration) -> Self {
        Self {
            window,
            inner: Mutex::new(ThumbUiBatcherInner {
                queue: Vec::with_capacity(64),
                scheduled: false,
                last_flush: None,
            }),
        }
    }

    pub(super) fn push(&self, event: CompletedThumbEvent<T>) -> Option<Duration> {
        let Ok(mut guard) = self.inner.lock() else {
            return None;
        };
        guard.queue.push(event);
        if guard.scheduled {
            return None;
        }
        guard.scheduled = true;
        let delay = match guard.last_flush {
            Some(prev) => self.window.saturating_sub(prev.elapsed()),
            None => Duration::ZERO,
        };
        Some(delay)
    }

    pub(super) fn drain(&self) -> Vec<CompletedThumbEvent<T>> {
        let Ok(mut guard) = self.inner.lock() else {
            return Vec::new();
        };
        guard.scheduled = false;
        guard.last_flush = Some(Instant::now());
        std::mem::take(&mut guard.queue)
    }

    /// Reencola al frente el remanente diferido por el tope por frame (`MAX_UI_THUMBS_PER_FRAME`)
    /// y devuelve `Some(delay)` si corresponde agendar el próximo tick de UI.
    pub(super) fn requeue_front(
        &self,
        mut deferred: Vec<CompletedThumbEvent<T>>,
    ) -> Option<Duration> {
        if deferred.is_empty() {
            return None;
        }
        let Ok(mut guard) = self.inner.lock() else {
            return None;
        };
        deferred.append(&mut guard.queue);
        guard.queue = deferred;
        if guard.scheduled {
            return None;
        }
        guard.scheduled = true;
        let delay = match guard.last_flush {
            Some(prev) => self.window.saturating_sub(prev.elapsed()),
            None => self.window,
        };
        Some(delay)
    }

    pub(super) fn retain_gen(&self, active_gen: u64) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.queue.retain(|ev| ev.gen_id == active_gen);
        }
    }

    fn has_pending_key(&self, key: u128) -> bool {
        self.inner
            .lock()
            .map(|guard| guard.queue.iter().any(|event| event.key == key))
            .unwrap_or(true)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UiThumbBucket {
    /// Dentro del rango visible (`vis_first..=vis_last`), modelo de fila activo o extra (filmstrip/portada).
    Visible,
    /// Dentro de la ventana viva `[alive_lo, alive_hi]` pero fuera de modelos activos:
    /// solo inserta en `UiThumbLru` sin provocar repintado ni gastar presupuesto de render del frame.
    Overscan,
    /// Fuera de la ventana viva: descartar sin tocar `UiThumbLru`.
    Discard,
}

struct PrioritizedUiBatch<T> {
    ready_visible: Vec<(u128, T)>,
    ready_overscan_cache: Vec<(u128, T)>,
    ready_err: Vec<(u128, String)>,
    ready_outside_cache: Vec<(u128, T)>,
    deferred: Vec<CompletedThumbEvent<T>>,
}

/// Prioriza y acota un lote de miniaturas listas para un único tick de UI:
/// - Conserva en caché acotada los `Ok` fuera de la ventana viva sin repintar las filas.
/// - Aplica el tope `max_uploads` únicamente a `Visible` (actualizaciones de modelos/render)
///   y difiere el exceso visible al siguiente tick de 8 ms.
/// - Enruta `Overscan` puro directo a `ready_overscan_cache` (inserción O(1) en `UiThumbLru`
///   sin repintado de widgets ni robo de presupuesto a las celdas visibles).
fn prioritize_and_cap_ui_batch<T>(
    coalesced: Vec<(u128, Result<T, String>)>,
    active_gen: u64,
    max_uploads: usize,
    classify_ok: impl Fn(u128) -> UiThumbBucket,
) -> PrioritizedUiBatch<T> {
    let cap = max_uploads.max(1);
    let mut ready_visible: Vec<(u128, T)> = Vec::with_capacity(cap.min(coalesced.len()));
    let mut ready_overscan_cache: Vec<(u128, T)> = Vec::new();
    let mut ready_err: Vec<(u128, String)> = Vec::new();
    let mut ready_outside_cache: Vec<(u128, T)> = Vec::new();
    let mut deferred: Vec<CompletedThumbEvent<T>> = Vec::new();

    for (key, res) in coalesced {
        match res {
            Ok(val) => match classify_ok(key) {
                UiThumbBucket::Visible => {
                    if ready_visible.len() < cap {
                        ready_visible.push((key, val));
                    } else {
                        deferred.push(CompletedThumbEvent {
                            gen_id: active_gen,
                            key,
                            result: Ok(val),
                        });
                    }
                }
                UiThumbBucket::Overscan => ready_overscan_cache.push((key, val)),
                UiThumbBucket::Discard => ready_outside_cache.push((key, val)),
            },
            Err(err) => ready_err.push((key, err)),
        }
    }

    PrioritizedUiBatch {
        ready_visible,
        ready_overscan_cache,
        ready_err,
        ready_outside_cache,
        deferred,
    }
}

/// Determina si una miniatura sigue viva en la ventana asimétrica y acumula en un `BTreeSet`
/// (sin duplicados) las filas visibles sin modelo activo que requieren `row_changed`.
#[allow(clippy::too_many_arguments)]
fn collect_alive_and_fallback_rows(
    waiters: &[(usize, usize)],
    is_extra: bool,
    is_row_active: impl Fn(usize) -> bool,
    vis_first: usize,
    vis_last: usize,
    alive_lo: usize,
    alive_hi: usize,
    fallback_rows: &mut BTreeSet<usize>,
) -> bool {
    let is_alive = is_extra
        || waiters
            .iter()
            .any(|&(r, _)| is_row_active(r) || (r >= alive_lo && r <= alive_hi));
    if !is_alive {
        return false;
    }
    for &(r, _) in waiters {
        if !is_row_active(r) && r >= vis_first && r <= vis_last {
            fallback_rows.insert(r);
        }
    }
    true
}

/// Filtra por generación activa y deduplica por clave dentro de un mismo lote de frame
/// (si coexisten un fallo transitorio y un éxito para la misma clave, prevalece el éxito).
fn coalesce_completed_events<T>(
    events: Vec<CompletedThumbEvent<T>>,
    active_gen: u64,
) -> Vec<(u128, Result<T, String>)> {
    let mut order: Vec<u128> = Vec::with_capacity(events.len());
    let mut by_key: HashMap<u128, Result<T, String>> = HashMap::with_capacity(events.len());
    for ev in events {
        if ev.gen_id != active_gen {
            continue;
        }
        match by_key.entry(ev.key) {
            std::collections::hash_map::Entry::Vacant(v) => {
                order.push(ev.key);
                v.insert(ev.result);
            }
            std::collections::hash_map::Entry::Occupied(mut o) => {
                if o.get().is_err() || ev.result.is_ok() {
                    let _ = o.insert(ev.result);
                }
            }
        }
    }
    order
        .into_iter()
        .filter_map(|k| by_key.remove(&k).map(|r| (k, r)))
        .collect()
}

/// Estado atómico de actividad de la galería para coordinar pausas cooperativas
/// del indexador en segundo plano (`dim_indexer`) sin locks ni contención en el hilo UI.
pub struct GalleryActivityTracker {
    epoch: Instant,
    last_scroll_ms: AtomicU64,
    scrolling: AtomicBool,
}

impl GalleryActivityTracker {
    pub fn new() -> Self {
        Self {
            epoch: Instant::now(),
            last_scroll_ms: AtomicU64::new(0),
            scrolling: AtomicBool::new(false),
        }
    }

    #[inline]
    fn elapsed_ms(&self) -> u64 {
        (self.epoch.elapsed().as_millis() as u64).max(1)
    }

    pub fn mark_scroll_activity(&self) {
        self.scrolling.store(true, Ordering::Release);
        self.last_scroll_ms
            .store(self.elapsed_ms(), Ordering::Release);
    }

    pub fn mark_scroll_settled(&self) {
        self.last_scroll_ms
            .store(self.elapsed_ms(), Ordering::Release);
        self.scrolling.store(false, Ordering::Release);
    }

    pub fn is_scrolling_active(&self) -> bool {
        self.scrolling.load(Ordering::Acquire)
    }

    pub fn is_scrolling_or_cooling(&self, cooldown_ms: u64) -> bool {
        if self.scrolling.load(Ordering::Acquire) {
            return true;
        }
        let last = self.last_scroll_ms.load(Ordering::Acquire);
        if last == 0 {
            return false;
        }
        self.elapsed_ms().saturating_sub(last) < cooldown_ms
    }

    /// Devuelve `true` cuando el indexador de metadatos en segundo plano debe ceder CPU/E/S:
    /// - visor abierto,
    /// - miniaturas visibles (Prioridad 0) todavía en vuelo,
    /// - scroll activo o dentro de la ventana de enfriamiento tras asentarse.
    pub fn should_pause_bg_indexer(
        &self,
        viewer_open: bool,
        pending_visible_thumbs: usize,
        cooldown_ms: u64,
    ) -> bool {
        viewer_open || pending_visible_thumbs > 0 || self.is_scrolling_or_cooling(cooldown_ms)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ScrollDirection {
    Idle,
    Down,
    Up,
}

#[derive(Clone, Copy, Debug, Default)]
struct ScrollKinematicsUpdate {
    entered_fast: bool,
    exited_fast: bool,
    big_jump: bool,
    direction_flipped: bool,
}

/// Seguimiento suavizado (EMA) de velocidad y dirección de scroll con histéresis anti-rebote.
struct ScrollKinematics {
    direction: ScrollDirection,
    ema_velocity_px_s: f32,
    ema_rows_per_s: f32,
    opposite_accum_px: f32,
    last_vis_first: usize,
    last_vis_last: usize,
    /// Última dirección no-Idle recordada para sesgar el overscan al detenerse (+1 abajo, -1 arriba).
    last_motion_dir: i8,
}

impl ScrollKinematics {
    fn new() -> Self {
        Self {
            direction: ScrollDirection::Idle,
            ema_velocity_px_s: 0.0,
            ema_rows_per_s: 0.0,
            opposite_accum_px: 0.0,
            last_vis_first: 0,
            last_vis_last: 0,
            last_motion_dir: 1,
        }
    }

    fn reset(&mut self) {
        self.direction = ScrollDirection::Idle;
        self.ema_velocity_px_s = 0.0;
        self.ema_rows_per_s = 0.0;
        self.opposite_accum_px = 0.0;
        self.last_vis_first = 0;
        self.last_vis_last = 0;
        self.last_motion_dir = 1;
    }

    fn on_settled(&mut self, vis_first: usize, vis_last: usize) {
        self.direction = ScrollDirection::Idle;
        self.ema_velocity_px_s = 0.0;
        self.ema_rows_per_s = 0.0;
        self.opposite_accum_px = 0.0;
        self.last_vis_first = vis_first;
        self.last_vis_last = vis_last;
    }

    #[inline]
    fn motion_dir(&self) -> i8 {
        match self.direction {
            ScrollDirection::Down => 1,
            ScrollDirection::Up => -1,
            ScrollDirection::Idle => self.last_motion_dir,
        }
    }

    fn on_scroll(
        &mut self,
        prev_y: f32,
        new_y: f32,
        dt_secs: f32,
        vis_first: usize,
        vis_last: usize,
        viewport_h: f32,
        was_fast: bool,
    ) -> (bool, ScrollKinematicsUpdate) {
        let delta = new_y - prev_y;
        let abs_delta = delta.abs();
        let dt = dt_secs.max(0.004);
        let inst_px_s = abs_delta / dt;
        let row_delta = vis_first
            .abs_diff(self.last_vis_first)
            .max(vis_last.abs_diff(self.last_vis_last)) as f32;
        let inst_rows_s = row_delta / dt;
        self.last_vis_first = vis_first;
        self.last_vis_last = vis_last;

        // EMA adaptativa al intervalo temporal para comportarse igual a 60 Hz y 144+ Hz
        let alpha = (dt / 0.08).clamp(0.18, 0.65);
        self.ema_velocity_px_s = alpha * inst_px_s + (1.0 - alpha) * self.ema_velocity_px_s;
        self.ema_rows_per_s = alpha * inst_rows_s + (1.0 - alpha) * self.ema_rows_per_s;

        let mut direction_flipped = false;
        let raw_dir = if delta < -0.5 {
            Some(ScrollDirection::Down)
        } else if delta > 0.5 {
            Some(ScrollDirection::Up)
        } else {
            None
        };

        if let Some(raw) = raw_dir {
            match self.direction {
                ScrollDirection::Idle => {
                    if abs_delta >= 4.0 {
                        let prev_motion = self.last_motion_dir;
                        self.direction = raw;
                        self.last_motion_dir = if raw == ScrollDirection::Down { 1 } else { -1 };
                        self.opposite_accum_px = 0.0;
                        if self.last_motion_dir != prev_motion && abs_delta >= DIR_HYSTERESIS_PX {
                            direction_flipped = true;
                        }
                    }
                }
                cur if cur == raw => {
                    self.opposite_accum_px = 0.0;
                }
                _ => {
                    self.opposite_accum_px += abs_delta;
                    if self.opposite_accum_px >= DIR_HYSTERESIS_PX {
                        self.direction = raw;
                        self.last_motion_dir = if raw == ScrollDirection::Down { 1 } else { -1 };
                        self.opposite_accum_px = 0.0;
                        direction_flipped = true;
                    }
                }
            }
        }

        let big_jump = abs_delta >= viewport_h.max(200.0) * BIG_JUMP_VIEWPORT_RATIO;
        let next_fast = if big_jump || self.ema_velocity_px_s > FAST_SCROLL_ENTER_PX_S {
            true
        } else if was_fast && self.ema_velocity_px_s < FAST_SCROLL_EXIT_PX_S {
            false
        } else {
            was_fast
        };

        let update = ScrollKinematicsUpdate {
            entered_fast: !was_fast && next_fast,
            exited_fast: was_fast && !next_fast,
            big_jump,
            direction_flipped,
        };
        (next_fast, update)
    }
}

/// Calcula los márgenes asimétricos de filas `(ahead_rows, behind_rows)`:
/// ~1.75 pantallas hacia adelante en la dirección de avance y ~0.75 pantallas hacia atrás.
#[inline]
fn asymmetric_overscan_spans(vis_first: usize, vis_last: usize) -> (usize, usize) {
    let screen_rows = (vis_last.saturating_sub(vis_first) + 1).max(4);
    let ahead = ((screen_rows as f32) * 1.75).round().clamp(6.0, 20.0) as usize;
    let behind = ((screen_rows as f32) * 0.75).round().clamp(3.0, 10.0) as usize;
    (ahead, behind)
}

/// Ventana viva `[lo, hi]` de `ViewportWindow`:
/// - En `fast_scrolling`: ventana estrecha alrededor de lo visible para cancelar agresivamente.
/// - En scroll suave / asentado: incluye el margen asimétrico de overscan para que no se cancelen
///   precargas válidas mientras se descarta al instante todo lo que quedó fuera.
pub(super) fn asymmetric_alive_bounds(
    vis_first: usize,
    vis_last: usize,
    max_row: usize,
    motion_dir: i8,
    fast_scrolling: bool,
) -> (usize, usize) {
    if fast_scrolling {
        return (
            vis_first.saturating_sub(FAST_ALIVE_ROW_MARGIN),
            (vis_last + FAST_ALIVE_ROW_MARGIN).min(max_row),
        );
    }
    let (ahead, behind) = asymmetric_overscan_spans(vis_first, vis_last);
    if motion_dir < 0 {
        (
            vis_first.saturating_sub(ahead),
            (vis_last + behind).min(max_row),
        )
    } else {
        (
            vis_first.saturating_sub(behind),
            (vis_last + ahead).min(max_row),
        )
    }
}

/// Devuelve las filas de overscan fuera de `[vis_first, vis_last]` ordenadas por cercanía
/// al borde visible, priorizando la dirección de movimiento en cada anillo de distancia.
pub(super) fn compute_overscan_rows(
    vis_first: usize,
    vis_last: usize,
    max_row: usize,
    motion_dir: i8,
) -> Vec<usize> {
    let (ahead, behind) = asymmetric_overscan_spans(vis_first, vis_last);
    let max_dist = ahead.max(behind);
    let mut rows = Vec::with_capacity(ahead + behind);

    for d in 1..=max_dist {
        if motion_dir < 0 {
            if d <= ahead
                && let Some(r_up) = vis_first.checked_sub(d)
            {
                rows.push(r_up);
            }
            if d <= behind {
                let r_down = vis_last.saturating_add(d);
                if r_down <= max_row {
                    rows.push(r_down);
                }
            }
        } else {
            if d <= ahead {
                let r_down = vis_last.saturating_add(d);
                if r_down <= max_row {
                    rows.push(r_down);
                }
            }
            if d <= behind
                && let Some(r_up) = vis_first.checked_sub(d)
            {
                rows.push(r_up);
            }
        }
    }
    rows
}

pub(super) enum SelectedResolution {
    Paths(Vec<String>),
    RowIds(Vec<i64>),
}

pub type PageLoadedCb = Rc<dyn Fn()>;
pub type ThumbLoadedCb = Rc<dyn Fn(u128, &Image)>;
pub type ScrollSettledCb = Rc<dyn Fn()>;

pub struct GridUiHooks {
    pub on_page_loaded: PageLoadedCb,
    pub on_thumb_loaded: ThumbLoadedCb,
    pub on_scroll_settled: ScrollSettledCb,
}

pub struct GridInitConfig {
    pub query: ViewQuery,
    pub thumb_size: u32,
    pub justified: bool,
    pub target_row_h: f32,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct ScrollRestoreTarget {
    pub(super) y: f32,
    pub(super) row_idx: Option<usize>,
}

pub(super) struct LayoutUpdate {
    pub(super) cols: usize,
    pub(super) card_w: f32,
    pub(super) card_h: f32,
    pub(super) usable_w: f32,
    pub(super) justified: bool,
    pub(super) target_row_h: f32,
    pub(super) target_col_w: f32,
    pub(super) cur_scroll_y: f32,
}

struct GridState {
    generation: u64,
    thumb_max_size: u32,
    viewport_h: f32,
    scroll_y: f32,
    observed_vis_range: Option<(usize, usize)>,
    kinematics: ScrollKinematics,
    last_scroll_time: Instant,
    fast_scrolling: bool,
    programmatic_scroll: bool,
    stale_rows: HashSet<usize>,
    failed_thumbs: HashSet<u128>,
    query: ViewQuery,
    folders: Vec<FolderSummary>,
    timeline_buckets: Vec<TimelineBucket>,
    aspect_ratios: Vec<u16>,
    rowids: Vec<i64>,
    total_files: usize,
    favorites: Rc<RefCell<HashSet<String>>>,
    selection: SelectionState,
    layout: GridLayoutEngine,
    pages: PageLru,
    ui_thumbs: UiThumbLru,
    requested_thumbs: HashMap<u128, ThumbRequestState>,
    extra_requested_thumbs: HashSet<u128>,
    thumb_waiters: HashMap<u128, Vec<(usize, usize)>>,
    active_row_models: HashMap<usize, Rc<VecModel<TileItem>>>,
    pending_row_thumbs: Vec<ThumbBatchItem>,
    row_dispatch_scheduled: bool,
}

pub(super) enum SelectedFavStatus {
    Known(bool),
    NeedsDbCheck(Vec<i64>),
}

impl GridState {
    #[inline]
    fn claim_visible_key(
        requested: &mut HashMap<u128, ThumbRequestState>,
        key: u128,
        allow_cold: bool,
    ) -> bool {
        let target = if allow_cold {
            ThumbRequestState::VisibleCold
        } else {
            ThumbRequestState::VisibleCacheOnly
        };
        if requested.get(&key).copied() >= Some(target) {
            return false;
        }
        requested.insert(key, target);
        true
    }

    #[inline]
    fn claim_overscan_key(requested: &mut HashMap<u128, ThumbRequestState>, key: u128) -> bool {
        if requested.contains_key(&key) {
            return false;
        }
        requested.insert(key, ThumbRequestState::Overscan);
        true
    }

    #[inline]
    fn is_requested_visible_cold(&self, key: u128) -> bool {
        self.requested_thumbs.get(&key).copied() == Some(ThumbRequestState::VisibleCold)
    }

    /// Registra una fila que Slint acaba de pedir en `Model::row_data()`, manteniendo
    /// una ventana visible anclada a las filas reales en pantalla (sin desfase de `ListView`).
    fn note_materialized_row(&mut self, row: usize) -> bool {
        let len = self.layout.rows.len();
        if len == 0 || row >= len {
            return false;
        }
        let next = match self.observed_vis_range {
            None => {
                let hi = self.layout.row_span_down_from(row, self.viewport_h);
                (row, hi)
            }
            Some((lo, hi)) => {
                let max_gap = (hi.saturating_sub(lo) + 4).max(8);
                if row + max_gap < lo || row > hi + max_gap || row < lo {
                    let new_hi = self.layout.row_span_down_from(row, self.viewport_h);
                    (row, new_hi)
                } else if row > hi {
                    let new_lo = self.layout.row_span_up_from(row, self.viewport_h);
                    (new_lo, row)
                } else {
                    return false;
                }
            }
        };
        let changed = self.observed_vis_range != Some(next);
        self.observed_vis_range = Some(next);
        changed
    }

    /// Rango visible real `[first, last]` (con margen de ±1 fila): prioriza la ventana
    /// observada directamente desde Slint y solo usa `scroll_y` si aún no hay filas observadas.
    fn current_visible_row_range(&self) -> (usize, usize) {
        let len = self.layout.rows.len();
        if len == 0 {
            return (0, 0);
        }
        if let Some((lo, hi)) = self.observed_vis_range {
            let max_row = len - 1;
            let c_lo = lo.min(max_row);
            let c_hi = hi.min(max_row).max(c_lo);
            return (c_lo.saturating_sub(1), (c_hi + 1).min(max_row));
        }
        self.layout
            .visible_row_range(self.scroll_y, self.viewport_h)
    }

    fn prune_active_row_models(&mut self, keep_row: Option<usize>) {
        if self.layout.rows.is_empty() {
            self.active_row_models.clear();
            return;
        }
        let (vis_first, vis_last) = self.current_visible_row_range();
        let lo = vis_first.saturating_sub(ACTIVE_ROW_MODEL_KEEP_MARGIN);
        let hi = vis_last.saturating_add(ACTIVE_ROW_MODEL_KEEP_MARGIN);
        let keep_window = keep_row.map(|kr| {
            (
                kr.saturating_sub(ACTIVE_ROW_MODEL_KEEP_MARGIN),
                kr.saturating_add(ACTIVE_ROW_MODEL_KEEP_MARGIN),
            )
        });
        self.active_row_models.retain(|&r, _| {
            (r >= lo && r <= hi) || keep_window.is_some_and(|(klo, khi)| r >= klo && r <= khi)
        });
    }

    /// Vacía `pending_row_thumbs` en un solo lote deduplicado, filtrando ítems ya cancelados
    /// y ajustando el nivel `VisibleCacheOnly`/`VisibleCold` al estado actual de `fast_scrolling`.
    fn drain_pending_row_thumbs(&mut self) -> (u64, bool, Vec<ThumbBatchItem>) {
        self.row_dispatch_scheduled = false;
        let raw = std::mem::take(&mut self.pending_row_thumbs);
        let gen_id = self.generation;
        let allow_cold = !self.fast_scrolling;
        if raw.is_empty() {
            return (gen_id, allow_cold, Vec::new());
        }

        let target_state = if allow_cold {
            ThumbRequestState::VisibleCold
        } else {
            ThumbRequestState::VisibleCacheOnly
        };
        let mut seen = HashSet::with_capacity(raw.len());
        let mut batch = Vec::with_capacity(raw.len());
        for item in raw {
            if item.cancel.as_ref().is_some_and(|c| c.is_cancelled()) {
                if !self.extra_requested_thumbs.contains(&item.key) {
                    self.requested_thumbs.remove(&item.key);
                }
                if let Some(waiters) = self.thumb_waiters.get(&item.key) {
                    for &(r, _) in waiters {
                        if self.active_row_models.contains_key(&r) {
                            self.stale_rows.insert(r);
                        }
                    }
                }
                continue;
            }
            if seen.insert(item.key) {
                let entry = self
                    .requested_thumbs
                    .entry(item.key)
                    .or_insert(target_state);
                if allow_cold || *entry != ThumbRequestState::VisibleCold {
                    *entry = target_state;
                }
                batch.push(item);
            }
        }
        (gen_id, allow_cold, batch)
    }

    fn new(
        initial_query: ViewQuery,
        initial_thumb_size: u32,
        justified: bool,
        target_row_h: f32,
        favorites: Rc<RefCell<HashSet<String>>>,
    ) -> Self {
        Self {
            generation: 0,
            thumb_max_size: initial_thumb_size,
            viewport_h: 800.0,
            scroll_y: 0.0,
            observed_vis_range: None,
            kinematics: ScrollKinematics::new(),
            last_scroll_time: Instant::now(),
            fast_scrolling: false,
            programmatic_scroll: false,
            stale_rows: HashSet::new(),
            failed_thumbs: HashSet::new(),
            query: initial_query,
            folders: Vec::new(),
            timeline_buckets: Vec::new(),
            aspect_ratios: Vec::new(),
            rowids: Vec::new(),
            total_files: 0,
            favorites,
            selection: SelectionState::new(),
            layout: GridLayoutEngine::new(justified, target_row_h),
            pages: PageLru::new(),
            ui_thumbs: UiThumbLru::for_thumb_size(initial_thumb_size),
            requested_thumbs: HashMap::new(),
            extra_requested_thumbs: HashSet::new(),
            thumb_waiters: HashMap::new(),
            active_row_models: HashMap::new(),
            pending_row_thumbs: Vec::with_capacity(48),
            row_dispatch_scheduled: false,
        }
    }

    fn selected_all_fav_status(&self) -> SelectedFavStatus {
        let selected_total = self.selection.count(self.total_files);
        if selected_total == 0 {
            return SelectedFavStatus::Known(false);
        }
        if self.query.view_mode == ViewMode::Favs {
            return SelectedFavStatus::Known(true);
        }
        let favs = self.favorites.borrow();
        if favs.len() < selected_total {
            return SelectedFavStatus::Known(false);
        }
        let mut checked = 0usize;
        if self.selection.is_all_selected() {
            for (&page, items) in self.pages.iter_pages() {
                let base = page * PAGE_SIZE;
                for (local, entry) in items.iter().enumerate() {
                    let idx = base + local;
                    if self.selection.contains(idx, self.total_files) {
                        checked += 1;
                        if !favs.contains(&entry.path) {
                            return SelectedFavStatus::Known(false);
                        }
                    }
                }
            }
            if checked == selected_total {
                return SelectedFavStatus::Known(true);
            }
            drop(favs);
            let uncached: Vec<i64> = (0..self.total_files)
                .filter(|&idx| {
                    self.selection.contains(idx, self.total_files)
                        && self.pages.get_item(idx).is_none()
                })
                .filter_map(|idx| self.rowids.get(idx).copied())
                .collect();
            if uncached.is_empty() {
                SelectedFavStatus::Known(true)
            } else {
                SelectedFavStatus::NeedsDbCheck(uncached)
            }
        } else {
            let mut uncached = Vec::new();
            for &idx in self.selection.raw_items() {
                if let Some(entry) = self.pages.get_item(idx) {
                    checked += 1;
                    if !favs.contains(&entry.path) {
                        return SelectedFavStatus::Known(false);
                    }
                } else if let Some(&rid) = self.rowids.get(idx) {
                    uncached.push(rid);
                } else {
                    return SelectedFavStatus::Known(false);
                }
            }
            if checked == selected_total {
                return SelectedFavStatus::Known(true);
            }
            drop(favs);
            if uncached.is_empty() {
                SelectedFavStatus::Known(false)
            } else {
                SelectedFavStatus::NeedsDbCheck(uncached)
            }
        }
    }

    fn rebuild_row_plan(&mut self) {
        self.observed_vis_range = None;
        self.requested_thumbs.clear();
        self.thumb_waiters.clear();
        self.active_row_models.clear();
        self.pending_row_thumbs.clear();
        self.row_dispatch_scheduled = false;
        let is_timeline = self.query.view_mode == ViewMode::Timeline
            && self.query.search_query.trim().is_empty()
            && !self.timeline_buckets.is_empty();
        self.layout.rebuild(
            self.folders.len(),
            self.total_files,
            &self.aspect_ratios,
            is_timeline,
            &self.timeline_buckets,
        );
    }
}

pub struct VirtualGridModel {
    self_weak: RcWeak<Self>,
    inner: RefCell<GridState>,
    hooks: RefCell<Option<GridUiHooks>>,
    active_gen: Arc<AtomicU64>,
    viewport: Arc<ViewportWindow>,
    activity: Arc<GalleryActivityTracker>,
    ui_batcher: Arc<ThumbUiBatcher>,
    notify: ModelNotify,
    scroll_settle_timer: Timer,
    stale_retry_timer: Timer,
    overscan_timer: Timer,
    cache_reconcile_timer: Timer,
    thumb_flush_timer: Timer,
    rt: tokio::runtime::Handle,
    db: Arc<DbState>,
    thumbs: Arc<ThumbEngine>,
}

impl VirtualGridModel {
    pub fn new(
        config: GridInitConfig,
        favorites: Rc<RefCell<HashSet<String>>>,
        rt: tokio::runtime::Handle,
        db: Arc<DbState>,
        thumbs: Arc<ThumbEngine>,
    ) -> Rc<Self> {
        Rc::new_cyclic(|weak| Self {
            self_weak: weak.clone(),
            inner: RefCell::new(GridState::new(
                config.query,
                config.thumb_size,
                config.justified,
                config.target_row_h,
                favorites,
            )),
            hooks: RefCell::new(None),
            active_gen: Arc::new(AtomicU64::new(0)),
            viewport: Arc::new(ViewportWindow::new_unbounded()),
            activity: Arc::new(GalleryActivityTracker::new()),
            ui_batcher: Arc::new(ThumbUiBatcher::new(Duration::from_millis(
                UI_THUMB_BATCH_WINDOW_MS,
            ))),
            notify: ModelNotify::default(),
            scroll_settle_timer: Timer::default(),
            stale_retry_timer: Timer::default(),
            overscan_timer: Timer::default(),
            cache_reconcile_timer: Timer::default(),
            thumb_flush_timer: Timer::default(),
            rt,
            db,
            thumbs,
        })
    }

    pub(super) fn activity_tracker(&self) -> Arc<GalleryActivityTracker> {
        self.activity.clone()
    }

    pub(super) fn is_scrolling_or_cooling(&self, cooldown_ms: u64) -> bool {
        self.activity.is_scrolling_or_cooling(cooldown_ms)
    }

    fn sync_viewport(st: &GridState, viewport: &ViewportWindow) -> bool {
        if st.layout.rows.is_empty() {
            viewport.clear_bounds();
            return false;
        }
        let max_row = st.layout.rows.len() - 1;
        let (vis_first, vis_last) = st.current_visible_row_range();
        let (lo_u, hi_u) = asymmetric_alive_bounds(
            vis_first,
            vis_last,
            max_row,
            st.kinematics.motion_dir(),
            st.fast_scrolling,
        );
        let lo = lo_u.min(u32::MAX as usize) as u32;
        let hi = hi_u.min(u32::MAX as usize) as u32;
        let center = ((vis_first + vis_last) / 2).min(u32::MAX as usize) as u32;
        viewport.update(lo, hi, center)
    }

    #[inline]
    fn viewport_cancel_token(&self, gen_id: u64, row: usize) -> ThumbCancelToken {
        ThumbCancelToken::for_viewport_row(
            self.active_gen.clone(),
            gen_id,
            self.viewport.clone(),
            row.min(u32::MAX as usize) as u32,
        )
    }

    #[inline]
    fn overscan_cancel_token(&self, gen_id: u64, row: usize) -> ThumbCancelToken {
        ThumbCancelToken::for_overscan_row(
            self.active_gen.clone(),
            gen_id,
            self.viewport.clone(),
            row.min(u32::MAX as usize) as u32,
        )
    }

    /// Vacía en una sola consulta `rarray` las miniaturas acumuladas durante el pase síncrono
    /// de `Model::row_data()` del frame actual.
    pub(super) fn flush_pending_row_thumbs(&self) {
        let (gen_id, allow_cold, batch) = self.inner.borrow_mut().drain_pending_row_thumbs();
        if !batch.is_empty() {
            self.request_thumb_batch(gen_id, batch, allow_cold);
        }
    }

    fn schedule_overscan_prefetch(&self, delay_ms: u64) {
        if self.thumbs.pending_visible_fast_count() > 0 {
            return;
        }
        {
            let st = self.inner.borrow();
            if st.fast_scrolling || st.programmatic_scroll || st.layout.rows.is_empty() {
                return;
            }
        }
        if self.overscan_timer.running() {
            return;
        }
        let weak = self.self_weak.clone();
        self.overscan_timer.start(
            TimerMode::SingleShot,
            Duration::from_millis(delay_ms),
            move || {
                if let Some(grid) = weak.upgrade() {
                    grid.run_overscan_prefetch();
                }
            },
        );
    }

    fn schedule_cache_reconcile(&self) {
        if self.cache_reconcile_timer.running() {
            return;
        }
        {
            let st = self.inner.borrow();
            if st.fast_scrolling || st.programmatic_scroll || st.layout.rows.is_empty() {
                return;
            }
        }
        let weak = self.self_weak.clone();
        self.cache_reconcile_timer.start(
            TimerMode::SingleShot,
            Duration::from_millis(thumb_cache_loader::RECONCILE_INTERVAL_MS),
            move || {
                if let Some(grid) = weak.upgrade() {
                    grid.reconcile_cache_window();
                }
            },
        );
    }

    fn reconcile_cache_window(&self) {
        self.flush_completed_thumbs();

        {
            let mut st = self.inner.borrow_mut();
            if st.fast_scrolling || st.programmatic_scroll || st.layout.rows.is_empty() {
                return;
            }
            let max_row = st.layout.rows.len() - 1;
            let (vis_first, vis_last) = st.current_visible_row_range();
            let mut window_rows: HashSet<usize> = (vis_first..=vis_last.min(max_row)).collect();
            window_rows.extend(compute_overscan_rows(
                vis_first,
                vis_last,
                max_row,
                st.kinematics.motion_dir(),
            ));

            let orphaned = thumb_cache_loader::orphaned_requests(
                st.requested_thumbs.keys().copied(),
                &st.thumb_waiters,
                &window_rows,
                |key| st.ui_thumbs.contains(key),
                |key| self.thumbs.is_in_flight(key),
                |key| self.ui_batcher.has_pending_key(key),
            );
            for key in &orphaned {
                st.requested_thumbs.remove(key);
            }
        }

        self.settle_visible_rows_inner(false);
        self.run_overscan_prefetch();
        self.schedule_cache_reconcile();
    }

    fn run_overscan_prefetch(&self) {
        if self.thumbs.pending_visible_fast_count() > 0 {
            return;
        }
        let (pages_to_fetch, thumbs_to_fetch, gen_id): (
            Vec<(usize, Vec<i64>)>,
            Vec<ThumbBatchItem>,
            u64,
        ) = {
            let mut st = self.inner.borrow_mut();
            if st.fast_scrolling || st.programmatic_scroll || st.layout.rows.is_empty() {
                return;
            }
            let max_row = st.layout.rows.len() - 1;
            let (vis_first, vis_last) = st.current_visible_row_range();
            let motion_dir = st.kinematics.motion_dir();
            let overscan_rows = compute_overscan_rows(vis_first, vis_last, max_row, motion_dir);
            if overscan_rows.is_empty() {
                return;
            }

            let thumb_size = st.thumb_max_size;
            let gen_id = st.generation;
            let mut missing_pages: Vec<(usize, Vec<i64>)> = Vec::new();
            let mut batch_thumbs: Vec<ThumbBatchItem> =
                Vec::with_capacity(MAX_OVERSCAN_BATCH_ITEMS.min(overscan_rows.len() * 6));

            for r in overscan_rows {
                match &st.layout.rows[r] {
                    RowPlan::TileRow {
                        folder_start,
                        folder_count,
                        media_start,
                        media_count,
                        ..
                    } => {
                        let folder_start = *folder_start;
                        let folder_count = *folder_count;
                        let media_start = *media_start;
                        let media_count = *media_count;

                        if folder_count > 0 && batch_thumbs.len() < MAX_OVERSCAN_BATCH_ITEMS {
                            let end = (folder_start + folder_count).min(st.folders.len());
                            let covers: Vec<(usize, String, String, u64, u64)> = st.folders
                                [folder_start..end]
                                .iter()
                                .enumerate()
                                .filter_map(|(i, f)| {
                                    f.cover.as_ref().map(|c| {
                                        (
                                            i,
                                            c.path.clone(),
                                            c.media_type.clone(),
                                            c.last_modified,
                                            c.size,
                                        )
                                    })
                                })
                                .collect();
                            for (col, path, media_type, last_mod, size) in covers {
                                if batch_thumbs.len() >= MAX_OVERSCAN_BATCH_ITEMS {
                                    break;
                                }
                                let k = thumb_hash_u128(&path, last_mod, size, thumb_size);
                                if st.ui_thumbs.contains(k) || st.failed_thumbs.contains(&k) {
                                    continue;
                                }
                                let waiters = st.thumb_waiters.entry(k).or_default();
                                if !waiters.contains(&(r, col)) {
                                    waiters.push((r, col));
                                }
                                if GridState::claim_overscan_key(&mut st.requested_thumbs, k) {
                                    batch_thumbs.push(ThumbBatchItem {
                                        path,
                                        media_type,
                                        max_size: thumb_size,
                                        key: k,
                                        priority: ThumbPriority::Overscan,
                                        cancel: Some(self.overscan_cancel_token(gen_id, r)),
                                    });
                                }
                            }
                        }

                        if media_count > 0 {
                            let end_i = media_start + media_count;
                            for (m_local, idx) in (media_start..end_i).enumerate() {
                                let col = folder_count + m_local;
                                if let Some(entry) = st.pages.get_item(idx).cloned() {
                                    if batch_thumbs.len() >= MAX_OVERSCAN_BATCH_ITEMS {
                                        continue;
                                    }
                                    let k = thumb_hash_u128(
                                        &entry.path,
                                        entry.last_modified,
                                        entry.size,
                                        thumb_size,
                                    );
                                    if st.ui_thumbs.contains(k) || st.failed_thumbs.contains(&k) {
                                        continue;
                                    }
                                    let waiters = st.thumb_waiters.entry(k).or_default();
                                    if !waiters.contains(&(r, col)) {
                                        waiters.push((r, col));
                                    }
                                    if GridState::claim_overscan_key(&mut st.requested_thumbs, k) {
                                        batch_thumbs.push(ThumbBatchItem {
                                            path: entry.path.clone(),
                                            media_type: entry.media_type.clone(),
                                            max_size: thumb_size,
                                            key: k,
                                            priority: ThumbPriority::Overscan,
                                            cancel: Some(self.overscan_cancel_token(gen_id, r)),
                                        });
                                    }
                                } else if missing_pages.len() < MAX_OVERSCAN_PAGES_PER_BURST {
                                    let page = idx / PAGE_SIZE;
                                    if !st.pages.contains_page(page)
                                        && !st.pages.in_flight.contains(&page)
                                        && let Some(rowids) = Self::page_rowids(&st, page)
                                    {
                                        st.pages.in_flight.insert(page);
                                        missing_pages.push((page, rowids));
                                    }
                                }
                            }
                        }
                    }
                    RowPlan::Header { .. } => {}
                }

                if batch_thumbs.len() >= MAX_OVERSCAN_BATCH_ITEMS
                    && missing_pages.len() >= MAX_OVERSCAN_PAGES_PER_BURST
                {
                    break;
                }
            }

            (missing_pages, batch_thumbs, gen_id)
        };

        for (page, rowids) in pages_to_fetch {
            self.request_page_bg(page, gen_id, rowids);
        }
        if !thumbs_to_fetch.is_empty() {
            self.request_thumb_batch(gen_id, thumbs_to_fetch, true);
        }
        self.schedule_cache_reconcile();
    }

    pub fn set_hooks(&self, hooks: GridUiHooks) {
        *self.hooks.borrow_mut() = Some(hooks);
    }

    pub(super) fn thumb_max_size(&self) -> u32 {
        self.inner.borrow().thumb_max_size
    }

    pub(super) fn get_ui_thumb(&self, key: u128) -> Option<Image> {
        self.inner.borrow_mut().ui_thumbs.get(key)
    }

    pub(super) fn set_thumb_max_size(&self, size: u32) {
        self.stale_retry_timer.stop();
        self.overscan_timer.stop();
        self.cache_reconcile_timer.stop();
        let next_gen = {
            let mut st = self.inner.borrow_mut();
            st.generation = st.generation.wrapping_add(1);
            self.active_gen.store(st.generation, Ordering::Release);
            st.thumb_max_size = size;
            st.observed_vis_range = None;
            st.ui_thumbs.reset_for_thumb_size(size);
            st.requested_thumbs.clear();
            st.extra_requested_thumbs.clear();
            st.thumb_waiters.clear();
            st.active_row_models.clear();
            st.pending_row_thumbs.clear();
            st.row_dispatch_scheduled = false;
            st.stale_rows.clear();
            st.failed_thumbs.clear();
            st.fast_scrolling = false;
            Self::sync_viewport(&st, &self.viewport);
            st.generation
        };
        self.ui_batcher.retain_gen(next_gen);
        self.viewport.invalidate_overscan();
        self.thumbs.purge_stale_waiters();
        self.notify.reset();
        self.schedule_cache_reconcile();
    }

    pub(super) fn clear_ui_thumbs(&self) {
        self.stale_retry_timer.stop();
        self.overscan_timer.stop();
        self.cache_reconcile_timer.stop();
        let next_gen = {
            let mut st = self.inner.borrow_mut();
            st.generation = st.generation.wrapping_add(1);
            self.active_gen.store(st.generation, Ordering::Release);
            st.observed_vis_range = None;
            st.ui_thumbs.clear();
            st.requested_thumbs.clear();
            st.extra_requested_thumbs.clear();
            st.thumb_waiters.clear();
            st.active_row_models.clear();
            st.pending_row_thumbs.clear();
            st.row_dispatch_scheduled = false;
            st.stale_rows.clear();
            st.failed_thumbs.clear();
            st.fast_scrolling = false;
            Self::sync_viewport(&st, &self.viewport);
            st.generation
        };
        self.ui_batcher.retain_gen(next_gen);
        self.viewport.invalidate_overscan();
        self.thumbs.purge_stale_waiters();
        self.notify.reset();
        self.schedule_cache_reconcile();
    }

    pub(super) fn lookup_or_request_extra_thumb(
        &self,
        entry: &MediaEntry,
    ) -> (Option<Image>, u128) {
        let (img_opt, key, bg_req) = {
            let mut st = self.inner.borrow_mut();
            let thumb_size = st.thumb_max_size;
            let key = thumb_hash_u128(&entry.path, entry.last_modified, entry.size, thumb_size);

            if let Some(img) = st.ui_thumbs.get(key) {
                (Some(img), key, None)
            } else if !st.failed_thumbs.contains(&key) {
                st.extra_requested_thumbs.insert(key);
                if GridState::claim_visible_key(&mut st.requested_thumbs, key, true) {
                    let gen_id = st.generation;
                    (
                        None,
                        key,
                        Some((
                            gen_id,
                            ThumbBatchItem {
                                path: entry.path.clone(),
                                media_type: entry.media_type.clone(),
                                max_size: thumb_size,
                                key,
                                priority: ThumbPriority::Visible,
                                cancel: None,
                            },
                        )),
                    )
                } else {
                    (None, key, None)
                }
            } else {
                (None, key, None)
            }
        };

        if let Some((gen_id, req)) = bg_req {
            self.request_thumb_batch(gen_id, vec![req], true);
        }
        (img_opt, key)
    }

    pub(super) fn lookup_or_request_extra_thumbs(
        &self,
        entries: &[MediaEntry],
    ) -> Vec<(Option<Image>, u128)> {
        if entries.is_empty() {
            return Vec::new();
        }
        let (out, gen_id, batch) = {
            let mut st = self.inner.borrow_mut();
            let thumb_size = st.thumb_max_size;
            let gen_id = st.generation;
            let mut results = Vec::with_capacity(entries.len());
            let mut reqs = Vec::new();
            let mut seen_req = HashSet::new();

            for entry in entries {
                let key = thumb_hash_u128(&entry.path, entry.last_modified, entry.size, thumb_size);
                if let Some(img) = st.ui_thumbs.get(key) {
                    results.push((Some(img), key));
                } else if !st.failed_thumbs.contains(&key) {
                    let is_new_extra = st.extra_requested_thumbs.insert(key);
                    let claimed = GridState::claim_visible_key(&mut st.requested_thumbs, key, true);
                    if (claimed || is_new_extra) && seen_req.insert(key) {
                        reqs.push(ThumbBatchItem {
                            path: entry.path.clone(),
                            media_type: entry.media_type.clone(),
                            max_size: thumb_size,
                            key,
                            priority: ThumbPriority::Visible,
                            cancel: None,
                        });
                    }
                    results.push((None, key));
                } else {
                    results.push((None, key));
                }
            }
            (results, gen_id, reqs)
        };

        if !batch.is_empty() {
            self.request_thumb_batch(gen_id, batch, true);
        }
        out
    }

    pub(super) fn toggle_select(&self, idx: usize) -> (usize, SelectedFavStatus) {
        let (in_place, fallback_row, count, fav_status) = {
            let mut st = self.inner.borrow_mut();
            let total = st.total_files;
            if !st.selection.toggle(idx, total) {
                return (st.selection.count(total), st.selected_all_fav_status());
            }
            let is_sel = st.selection.contains(idx, total);
            let row_opt = st.layout.find_media_row(idx);
            let mut in_place_upd = None;
            let mut fallback = None;
            if let Some(r) = row_opt {
                if let (
                    Some(model),
                    Some(RowPlan::TileRow {
                        folder_count,
                        media_start,
                        media_count,
                        ..
                    }),
                ) = (st.active_row_models.get(&r), st.layout.rows.get(r))
                    && *media_count > 0
                {
                    let col = *folder_count + (idx - *media_start);
                    in_place_upd = Some((model.clone(), col, is_sel));
                } else {
                    fallback = Some(r);
                }
            }
            (
                in_place_upd,
                fallback,
                st.selection.count(total),
                st.selected_all_fav_status(),
            )
        };
        if let Some((model, col, is_sel)) = in_place
            && let Some(mut item) = model.row_data(col)
            && item.kind == 3
            && item.is_selected != is_sel
        {
            item.is_selected = is_sel;
            model.set_row_data(col, item);
        } else if let Some(r) = fallback_row {
            self.notify.row_changed(r);
        }
        (count, fav_status)
    }

    fn collect_active_selection_updates(
        st: &GridState,
    ) -> (Vec<(Rc<VecModel<TileItem>>, usize, bool)>, Vec<usize>) {
        let mut cell_updates = Vec::new();
        let mut fallback_rows = Vec::new();
        let total = st.total_files;
        let (vf, vl) = st.current_visible_row_range();
        let visible_rows = st.layout.visible_media_rows_in_range(vf, vl);
        let mut checked_rows =
            HashSet::with_capacity(st.active_row_models.len() + visible_rows.len());

        for (&r, model) in &st.active_row_models {
            if let Some(RowPlan::TileRow {
                folder_count,
                media_start,
                media_count,
                ..
            }) = st.layout.rows.get(r)
                && *media_count > 0
            {
                checked_rows.insert(r);
                for m_local in 0..*media_count {
                    let col = *folder_count + m_local;
                    let is_sel = st.selection.contains(*media_start + m_local, total);
                    cell_updates.push((model.clone(), col, is_sel));
                }
            }
        }
        for r in visible_rows {
            if !checked_rows.contains(&r) {
                fallback_rows.push(r);
            }
        }
        (cell_updates, fallback_rows)
    }

    fn apply_selection_updates(
        &self,
        cell_updates: Vec<(Rc<VecModel<TileItem>>, usize, bool)>,
        fallback_rows: Vec<usize>,
    ) {
        for (model, col, is_sel) in cell_updates {
            if let Some(mut item) = model.row_data(col)
                && item.kind == 3
                && item.is_selected != is_sel
            {
                item.is_selected = is_sel;
                model.set_row_data(col, item);
            }
        }
        for r in fallback_rows {
            self.notify.row_changed(r);
        }
    }

    pub(super) fn select_range(&self, to_idx: usize) -> (usize, SelectedFavStatus) {
        let (cell_updates, fallback_rows, count, fav_status) = {
            let mut st = self.inner.borrow_mut();
            let total = st.total_files;
            if !st.selection.select_range(to_idx, total) {
                return (st.selection.count(total), st.selected_all_fav_status());
            }
            let (cells, fallbacks) = Self::collect_active_selection_updates(&st);
            (
                cells,
                fallbacks,
                st.selection.count(total),
                st.selected_all_fav_status(),
            )
        };
        self.apply_selection_updates(cell_updates, fallback_rows);
        (count, fav_status)
    }

    pub(super) fn select_all(&self) -> (usize, SelectedFavStatus) {
        let (cell_updates, fallback_rows, count, fav_status) = {
            let mut st = self.inner.borrow_mut();
            let total = st.total_files;
            st.selection.select_all(total);
            let (cells, fallbacks) = Self::collect_active_selection_updates(&st);
            (
                cells,
                fallbacks,
                st.selection.count(total),
                st.selected_all_fav_status(),
            )
        };
        self.apply_selection_updates(cell_updates, fallback_rows);
        (count, fav_status)
    }

    pub(super) fn clear_selection(&self) {
        let (cell_updates, fallback_rows) = {
            let mut st = self.inner.borrow_mut();
            if st.selection.is_empty(st.total_files) {
                return;
            }
            st.selection.clear();
            Self::collect_active_selection_updates(&st)
        };
        self.apply_selection_updates(cell_updates, fallback_rows);
    }

    pub(super) fn selected_count(&self) -> usize {
        let st = self.inner.borrow();
        st.selection.count(st.total_files)
    }

    fn move_focus_in_state(
        st: &GridState,
        current: i32,
        dx: i32,
        dy: i32,
    ) -> Option<(usize, usize, bool)> {
        let total = st.total_files;
        if total == 0 {
            return None;
        }
        if current < 0 {
            let start_idx = st
                .layout
                .first_visible_media_row(st.scroll_y, st.viewport_h)
                .and_then(|r| match st.layout.rows.get(r) {
                    Some(RowPlan::TileRow {
                        media_start,
                        media_count,
                        ..
                    }) if *media_count > 0 => Some(*media_start),
                    _ => None,
                })
                .unwrap_or(0)
                .min(total - 1);
            let row = st.layout.find_media_row(start_idx).unwrap_or(0);
            let needs_scroll = !st
                .layout
                .is_row_fully_visible(row, st.scroll_y, st.viewport_h);
            return Some((start_idx, row, needs_scroll));
        }

        let cur = (current as usize).min(total - 1);
        let new_idx = if dx != 0 {
            if dx <= -999_999 {
                0
            } else if dx >= 999_999 {
                total - 1
            } else {
                (cur as isize + dx as isize).clamp(0, (total - 1) as isize) as usize
            }
        } else if dy != 0 {
            let cur_row = st.layout.find_media_row(cur)?;
            // Columna visual dentro de la fila (teniendo en cuenta carpetas previas en filas mixtas)
            let vis_col = match st.layout.rows.get(cur_row) {
                Some(RowPlan::TileRow {
                    folder_count,
                    media_start,
                    ..
                }) => *folder_count + cur.saturating_sub(*media_start),
                _ => 0,
            };
            let mut found = None;
            if dy > 0 {
                for r in (cur_row + 1)..st.layout.rows.len() {
                    if let RowPlan::TileRow {
                        folder_count,
                        media_start,
                        media_count,
                        ..
                    } = st.layout.rows[r]
                        && media_count > 0
                    {
                        let local = vis_col.saturating_sub(folder_count).min(media_count - 1);
                        found = Some(media_start + local);
                        break;
                    }
                }
            } else {
                for r in (0..cur_row).rev() {
                    if let RowPlan::TileRow {
                        folder_count,
                        media_start,
                        media_count,
                        ..
                    } = st.layout.rows[r]
                        && media_count > 0
                    {
                        let local = vis_col.saturating_sub(folder_count).min(media_count - 1);
                        found = Some(media_start + local);
                        break;
                    }
                }
            }
            found.unwrap_or(cur)
        } else {
            cur
        };

        let target_row = st.layout.find_media_row(new_idx).unwrap_or(0);
        let needs_scroll = !st
            .layout
            .is_row_fully_visible(target_row, st.scroll_y, st.viewport_h);
        Some((new_idx, target_row, needs_scroll))
    }

    pub(super) fn move_focus(
        &self,
        current: i32,
        dx: i32,
        dy: i32,
    ) -> Option<(usize, usize, bool)> {
        let st = self.inner.borrow();
        Self::move_focus_in_state(&st, current, dx, dy)
    }

    pub(super) fn selected_all_fav_status(&self) -> SelectedFavStatus {
        self.inner.borrow().selected_all_fav_status()
    }

    pub(super) fn resolve_current_selection(&self) -> (usize, SelectedResolution) {
        let st = self.inner.borrow();
        let total = st.total_files;
        let count = st.selection.count(total);
        if count == 0 {
            return (0, SelectedResolution::Paths(Vec::new()));
        }
        if st.selection.is_all_selected() {
            let mut rowids = Vec::with_capacity(count);
            for (idx, &rid) in st.rowids.iter().enumerate() {
                if st.selection.contains(idx, total) {
                    rowids.push(rid);
                }
            }
            return (count, SelectedResolution::RowIds(rowids));
        }
        let mut paths = Vec::with_capacity(count);
        let mut all_cached = true;
        for &idx in st.selection.raw_items() {
            if let Some(entry) = st.pages.get_item(idx) {
                paths.push(entry.path.clone());
            } else {
                all_cached = false;
                break;
            }
        }
        if all_cached {
            return (count, SelectedResolution::Paths(paths));
        }
        let rowids: Vec<i64> = st
            .selection
            .raw_items()
            .iter()
            .filter_map(|&idx| st.rowids.get(idx).copied())
            .collect();
        (count, SelectedResolution::RowIds(rowids))
    }

    pub(super) fn rowid_at(&self, idx: usize) -> Option<i64> {
        self.inner.borrow().rowids.get(idx).copied()
    }

    pub(super) fn notify_visible_media_rows(&self) {
        let (cell_updates, fallback_rows) = {
            let st = self.inner.borrow();
            let favs = st.favorites.borrow();
            let total = st.total_files;
            let mut cells = Vec::new();
            let mut fallbacks = Vec::new();
            let mut checked = HashSet::with_capacity(st.active_row_models.len());

            for (&r, model) in &st.active_row_models {
                if let Some(RowPlan::TileRow {
                    folder_count,
                    media_start,
                    media_count,
                    ..
                }) = st.layout.rows.get(r)
                    && *media_count > 0
                {
                    checked.insert(r);
                    for m_local in 0..*media_count {
                        let col = *folder_count + m_local;
                        let idx = *media_start + m_local;
                        let is_sel = st.selection.contains(idx, total);
                        let is_fav = st
                            .pages
                            .get_item(idx)
                            .is_some_and(|e| favs.contains(&e.path));
                        cells.push((model.clone(), col, is_sel, is_fav));
                    }
                }
            }
            let (vf, vl) = st.current_visible_row_range();
            for r in st.layout.visible_media_rows_in_range(vf, vl) {
                if !checked.contains(&r) {
                    fallbacks.push(r);
                }
            }
            (cells, fallbacks)
        };

        for (model, col, is_sel, is_fav) in cell_updates {
            if let Some(mut item) = model.row_data(col)
                && item.kind == 3
                && (item.is_selected != is_sel || item.is_favorite != is_fav)
            {
                item.is_selected = is_sel;
                item.is_favorite = is_fav;
                model.set_row_data(col, item);
            }
        }
        for r in fallback_rows {
            self.notify.row_changed(r);
        }
    }

    fn page_rowids(st: &GridState, page: usize) -> Option<Vec<i64>> {
        let start = page * PAGE_SIZE;
        if start >= st.rowids.len() {
            return None;
        }
        let end = (start + PAGE_SIZE).min(st.rowids.len());
        Some(st.rowids[start..end].to_vec())
    }

    fn request_page_bg(&self, page: usize, gen_id: u64, rowids: Vec<i64>) {
        if rowids.is_empty() {
            return;
        }
        let db = self.db.clone();
        self.rt.spawn(async move {
            let res = tokio::task::spawn_blocking(move || db.query_media_by_rowids(&rowids)).await;

            run_on_ui(move |ctrl| match res {
                Ok(Ok(items)) => {
                    ctrl.grid.on_page_loaded(gen_id, page, items);
                }
                _ => {
                    let mut st = ctrl.grid.inner.borrow_mut();
                    if st.generation == gen_id {
                        st.pages.in_flight.remove(&page);
                    }
                }
            });
        });
    }

    fn request_thumb_batch(&self, gen_id: u64, reqs: Vec<ThumbBatchItem>, allow_cold_decode: bool) {
        if reqs.is_empty() {
            return;
        }
        let batcher = self.ui_batcher.clone();
        let active_gen = self.active_gen.clone();
        let rt_handle = self.rt.clone();
        let cb = Arc::new(move |key: u128, res: Result<DecodedThumb, String>| {
            if active_gen.load(Ordering::Acquire) != gen_id {
                return;
            }
            if let Some(delay) = batcher.push(CompletedThumbEvent {
                gen_id,
                key,
                result: res,
            }) {
                if delay.is_zero() {
                    run_on_ui(|ctrl| ctrl.grid.flush_completed_thumbs());
                } else {
                    rt_handle.spawn(async move {
                        tokio::time::sleep(delay).await;
                        run_on_ui(|ctrl| ctrl.grid.flush_completed_thumbs());
                    });
                }
            }
        });
        self.thumbs
            .fetch_batch(&self.rt, reqs, allow_cold_decode, cb);
    }

    #[allow(clippy::too_many_arguments)]
    fn build_media_tile_in_place(
        st: &mut GridState,
        favs: &HashSet<String>,
        row: usize,
        col: usize,
        idx: usize,
        entry: &MediaEntry,
        tile_w: f32,
        gen_id: u64,
        cancel_tok: ThumbCancelToken,
        batch_thumbs: &mut Vec<ThumbBatchItem>,
        seen_batch_keys: Option<&mut HashSet<u128>>,
    ) -> TileItem {
        let thumb_size = st.thumb_max_size;
        let key = thumb_hash_u128(&entry.path, entry.last_modified, entry.size, thumb_size);
        let mut has_thumb = false;
        let mut thumb_failed = false;
        let mut thumb_img = Image::default();

        if let Some(img) = st.ui_thumbs.get(key) {
            has_thumb = true;
            thumb_img = img;
        } else if st.failed_thumbs.contains(&key) {
            thumb_failed = true;
        } else {
            let waiters = st.thumb_waiters.entry(key).or_default();
            if !waiters.contains(&(row, col)) {
                waiters.push((row, col));
            }
            let claimed = GridState::claim_visible_key(&mut st.requested_thumbs, key, true);
            let unique = seen_batch_keys.is_none_or(|s| s.insert(key));
            if claimed && unique {
                batch_thumbs.push(ThumbBatchItem {
                    path: entry.path.clone(),
                    media_type: entry.media_type.clone(),
                    max_size: thumb_size,
                    key,
                    priority: ThumbPriority::Visible,
                    cancel: Some(cancel_tok),
                });
            }
        }

        let _ = gen_id;
        TileItem {
            kind: 3,
            media_index: idx as i32,
            title: SharedString::from(entry.name.as_str()),
            path: SharedString::from(entry.path.as_str()),
            badge: SharedString::from(badge_for_entry(entry)),
            is_video: entry.media_type == "video",
            is_favorite: favs.contains(&entry.path),
            is_selected: st.selection.contains(idx, st.total_files),
            has_thumb,
            thumb_failed,
            thumb: thumb_img,
            tile_w,
        }
    }

    fn on_page_loaded(&self, gen_id: u64, page: usize, items: Vec<MediaEntry>) {
        let (in_place_tiles, fallback_rows, thumbs_to_fetch): (
            Vec<(Rc<VecModel<TileItem>>, usize, TileItem)>,
            Vec<usize>,
            Vec<ThumbBatchItem>,
        ) = {
            let mut st = self.inner.borrow_mut();
            if st.generation != gen_id {
                return;
            }
            st.pages.insert(page, items);
            let p_start = page * PAGE_SIZE;
            let p_end = p_start + PAGE_SIZE;
            let (vis_first, vis_last) = st.current_visible_row_range();
            if st.fast_scrolling {
                for r in st.layout.find_media_rows_in_range(p_start, p_end) {
                    if r >= vis_first && r <= vis_last {
                        st.stale_rows.insert(r);
                    }
                }
                (Vec::new(), Vec::new(), Vec::new())
            } else {
                let lo = vis_first.saturating_sub(2);
                let hi = vis_last + 2;
                let favs_rc = st.favorites.clone();
                let favs = favs_rc.borrow();
                let is_justified = st.layout.justified;
                let default_w = st.layout.card_w;
                let uniform_w = st.layout.effective_card_w;
                let rows_in_range = st.layout.find_media_rows_in_range(p_start, p_end);

                let mut tiles_out = Vec::new();
                let mut fallbacks = Vec::new();
                let mut batch_thumbs = Vec::new();

                for r in rows_in_range {
                    if r < lo || r > hi {
                        continue;
                    }
                    let Some(model) = st.active_row_models.get(&r).cloned() else {
                        fallbacks.push(r);
                        continue;
                    };
                    let Some(RowPlan::TileRow {
                        folder_count,
                        media_start,
                        media_count,
                        ..
                    }) = st.layout.rows.get(r)
                    else {
                        continue;
                    };
                    let (folder_count, media_start, media_count) =
                        (*folder_count, *media_start, *media_count);
                    let mut needs_fallback = false;

                    for m_local in 0..media_count {
                        let idx = media_start + m_local;
                        if idx < p_start || idx >= p_end {
                            continue;
                        }
                        let col = folder_count + m_local;
                        let Some(existing) = model.row_data(col) else {
                            needs_fallback = true;
                            break;
                        };
                        if !existing.path.is_empty() {
                            continue;
                        }
                        let Some(entry) = st.pages.get_item(idx).cloned() else {
                            continue;
                        };
                        let tw = if is_justified {
                            st.layout.tile_widths.get(idx).copied().unwrap_or(default_w)
                        } else {
                            uniform_w
                        };
                        let tile = Self::build_media_tile_in_place(
                            &mut st,
                            &favs,
                            r,
                            col,
                            idx,
                            &entry,
                            tw,
                            gen_id,
                            self.viewport_cancel_token(gen_id, r),
                            &mut batch_thumbs,
                            None,
                        );
                        tiles_out.push((model.clone(), col, tile));
                    }

                    if needs_fallback {
                        fallbacks.push(r);
                    }
                }

                (tiles_out, fallbacks, batch_thumbs)
            }
        };

        for (model, col, tile) in in_place_tiles {
            model.set_row_data(col, tile);
        }
        if !thumbs_to_fetch.is_empty() {
            self.request_thumb_batch(gen_id, thumbs_to_fetch, true);
        }
        for r in fallback_rows {
            self.notify.row_changed(r);
        }

        if self.thumbs.pending_visible_fast_count() == 0 {
            self.schedule_overscan_prefetch(OVERSCAN_SETTLE_DELAY_MS);
        }

        let hook = self
            .hooks
            .borrow()
            .as_ref()
            .map(|h| h.on_page_loaded.clone());
        if let Some(cb) = hook {
            cb();
        }
        self.schedule_cache_reconcile();
    }

    /// Drena en el hilo UI hasta `MAX_UI_THUMBS_PER_FRAME` miniaturas visibles por tick (~8 ms):
    /// - Descarta entradas de generaciones obsoletas o fuera de la ventana viva antes de tocar `UiThumbLru`.
    /// - Inserta `Overscan` puro directo en `UiThumbLru` sin consumir presupuesto de render del frame.
    /// - Reencola cualquier excedente visible mediante un `Timer` nativo de Slint (sin rebotar a Tokio).
    /// - Reintenta al instante (0 ms) cualquier `cache_miss` si el scroll ya se asentó.
    pub(super) fn flush_completed_thumbs(&self) {
        let raw_batch = self.ui_batcher.drain();
        if raw_batch.is_empty() {
            return;
        }

        type RowCellBatch = HashMap<usize, (Rc<VecModel<TileItem>>, Vec<(usize, Option<Image>)>)>;

        let (
            row_cell_updates,
            fallback_rows,
            hook_deliveries,
            immediate_settle,
            retry_delay_ms,
            deferred,
        ): (
            RowCellBatch,
            BTreeSet<usize>,
            Vec<(u128, Image)>,
            bool,
            Option<u64>,
            Vec<CompletedThumbEvent>,
        ) = {
            let mut st = self.inner.borrow_mut();
            let active_gen = st.generation;
            let coalesced = coalesce_completed_events(raw_batch, active_gen);
            if coalesced.is_empty() {
                return;
            }

            let max_row = st.layout.rows.len().saturating_sub(1);
            let (vis_first, vis_last) = st.current_visible_row_range();
            let (alive_lo, alive_hi) = asymmetric_alive_bounds(
                vis_first,
                vis_last,
                max_row,
                st.kinematics.motion_dir(),
                st.fast_scrolling,
            );

            let batch = prioritize_and_cap_ui_batch(
                coalesced,
                active_gen,
                MAX_UI_THUMBS_PER_FRAME,
                |key| {
                    let is_extra = st.extra_requested_thumbs.contains(&key);
                    let waiters = st.thumb_waiters.get(&key).map(Vec::as_slice).unwrap_or(&[]);
                    if is_extra
                        || waiters.iter().any(|&(r, _)| {
                            (r >= vis_first && r <= vis_last)
                                || st.active_row_models.contains_key(&r)
                        })
                    {
                        UiThumbBucket::Visible
                    } else if waiters.iter().any(|&(r, _)| {
                        (r >= alive_lo && r <= alive_hi)
                            || !self
                                .viewport
                                .is_row_outside(r.min(u32::MAX as usize) as u32)
                    }) {
                        UiThumbBucket::Overscan
                    } else {
                        UiThumbBucket::Discard
                    }
                },
            );

            let mut by_row: RowCellBatch = HashMap::new();
            let mut fallbacks: BTreeSet<usize> = BTreeSet::new();
            let mut hooks_out: Vec<(u128, Image)> = Vec::new();
            let mut needs_immediate_settle = false;
            let mut best_retry_delay: Option<u64> = None;

            for (key, decoded) in batch.ready_visible {
                st.requested_thumbs.remove(&key);
                let is_extra = st.extra_requested_thumbs.remove(&key);
                let waiters = st.thumb_waiters.remove(&key).unwrap_or_default();
                st.failed_thumbs.remove(&key);

                if !collect_alive_and_fallback_rows(
                    &waiters,
                    is_extra,
                    |r| st.active_row_models.contains_key(&r),
                    vis_first,
                    vis_last,
                    alive_lo,
                    alive_hi,
                    &mut fallbacks,
                ) {
                    continue;
                }

                let img = decoded_to_slint_image(&decoded);
                st.ui_thumbs.insert(key, img.clone());

                for (r, col) in waiters {
                    if let Some(model) = st.active_row_models.get(&r) {
                        by_row
                            .entry(r)
                            .or_insert_with(|| (model.clone(), Vec::new()))
                            .1
                            .push((col, Some(img.clone())));
                    }
                }

                hooks_out.push((key, img));
            }

            // Overscan puro: inserción directa O(1) en `UiThumbLru` sin repintado de filas activas.
            for (key, decoded) in batch.ready_overscan_cache {
                st.requested_thumbs.remove(&key);
                st.extra_requested_thumbs.remove(&key);
                st.thumb_waiters.remove(&key);
                st.failed_thumbs.remove(&key);

                let img = decoded_to_slint_image(&decoded);
                st.ui_thumbs.insert(key, img.clone());
                hooks_out.push((key, img));
            }

            for (key, decoded) in batch.ready_outside_cache {
                st.requested_thumbs.remove(&key);
                st.extra_requested_thumbs.remove(&key);
                let waiters = st.thumb_waiters.remove(&key).unwrap_or_default();
                st.failed_thumbs.remove(&key);

                let img = decoded_to_slint_image(&decoded);
                st.ui_thumbs.insert(key, img);
                for (row, _) in waiters {
                    if !st.active_row_models.contains_key(&row) {
                        fallbacks.insert(row);
                    }
                }
            }

            for (key, err) in batch.ready_err {
                let is_cache_miss = err == "cache_miss";
                // Si la clave ya fue promovida a `VisibleCold` (p. ej. al asentarse el scroll),
                // ignorar el `cache_miss` rezagado del probe solo-caché anterior.
                if is_cache_miss
                    && st.requested_thumbs.get(&key).copied()
                        == Some(ThumbRequestState::VisibleCold)
                {
                    continue;
                }

                st.requested_thumbs.remove(&key);
                st.extra_requested_thumbs.remove(&key);
                let waiters = st.thumb_waiters.remove(&key).unwrap_or_default();
                let is_retryable = err == "stale" || is_cache_miss;
                if is_retryable {
                    let mut kept_waiters = Vec::new();
                    for (r, col) in waiters {
                        if (r >= vis_first && r <= vis_last)
                            || st.active_row_models.contains_key(&r)
                        {
                            st.stale_rows.insert(r);
                            kept_waiters.push((r, col));
                        }
                    }
                    if !kept_waiters.is_empty() {
                        st.thumb_waiters.insert(key, kept_waiters);
                    }
                    if !st.fast_scrolling && !st.stale_rows.is_empty() {
                        if is_cache_miss {
                            needs_immediate_settle = true;
                        } else if !self.stale_retry_timer.running() {
                            best_retry_delay = Some(
                                best_retry_delay
                                    .map_or(STALE_RETRY_MS, |cur| cur.min(STALE_RETRY_MS)),
                            );
                        }
                    }
                } else {
                    st.failed_thumbs.insert(key);
                    for (r, col) in waiters {
                        if let Some(model) = st.active_row_models.get(&r) {
                            by_row
                                .entry(r)
                                .or_insert_with(|| (model.clone(), Vec::new()))
                                .1
                                .push((col, None));
                        } else if r >= vis_first && r <= vis_last {
                            fallbacks.insert(r);
                        }
                    }
                }
            }

            (
                by_row,
                fallbacks,
                hooks_out,
                needs_immediate_settle,
                best_retry_delay,
                batch.deferred,
            )
        };

        if let Some(delay) = self.ui_batcher.requeue_front(deferred) {
            let wait = delay.max(Duration::from_millis(1));
            let weak = self.self_weak.clone();
            self.thumb_flush_timer
                .start(TimerMode::SingleShot, wait, move || {
                    if let Some(grid) = weak.upgrade() {
                        grid.flush_completed_thumbs();
                    }
                });
        }

        for (_, (model, cells)) in row_cell_updates {
            for (col, img_opt) in cells {
                if let Some(mut item) = model.row_data(col) {
                    match img_opt {
                        Some(img) => {
                            item.has_thumb = true;
                            item.thumb_failed = false;
                            item.thumb = img;
                            model.set_row_data(col, item);
                        }
                        None => {
                            if !item.has_thumb {
                                item.thumb_failed = true;
                                model.set_row_data(col, item);
                            }
                        }
                    }
                }
            }
        }
        for r in fallback_rows {
            self.notify.row_changed(r);
        }

        if immediate_settle {
            self.stale_retry_timer.stop();
            self.settle_visible_rows();
        } else if let Some(delay_ms) = retry_delay_ms {
            let weak = self.self_weak.clone();
            self.stale_retry_timer.start(
                TimerMode::SingleShot,
                Duration::from_millis(delay_ms),
                move || {
                    if let Some(grid) = weak.upgrade() {
                        grid.settle_visible_rows();
                    }
                },
            );
        } else if self.thumbs.pending_visible_fast_count() == 0 {
            self.schedule_overscan_prefetch(OVERSCAN_SETTLE_DELAY_MS);
        }

        if !hook_deliveries.is_empty() {
            let hook = self
                .hooks
                .borrow()
                .as_ref()
                .map(|h| h.on_thumb_loaded.clone());
            if let Some(cb) = hook {
                for (key, img) in hook_deliveries {
                    cb(key, &img);
                }
            }
        }
    }

    pub(super) fn on_gallery_scrolled(&self, y: f32) -> Option<Vec<TimelineYearJump>> {
        self.activity.mark_scroll_activity();
        let (
            should_schedule,
            viewport_changed,
            cancel_overscan,
            exited_fast_scroll,
            smooth_scrolling,
            updated_years,
        ) = {
            let mut st = self.inner.borrow_mut();
            let now = Instant::now();
            if st.programmatic_scroll {
                st.scroll_y = y;
                st.last_scroll_time = now;
                return None;
            }
            let prev_y = st.scroll_y;
            let dt = now
                .duration_since(st.last_scroll_time)
                .as_secs_f32()
                .max(0.004);
            st.scroll_y = y;
            st.last_scroll_time = now;

            if (-y) <= 2.0 && !st.layout.rows.is_empty() {
                let top_hi = st.layout.row_span_down_from(0, st.viewport_h);
                st.observed_vis_range = Some((0, top_hi));
            }

            let (vis_first, vis_last) = st.current_visible_row_range();
            let was_fast = st.fast_scrolling;
            let vp_h = st.viewport_h;
            let (next_fast, kin_upd) = st
                .kinematics
                .on_scroll(prev_y, y, dt, vis_first, vis_last, vp_h, was_fast);
            st.fast_scrolling = next_fast;

            let vp_changed = Self::sync_viewport(&st, &self.viewport);
            // Invalidar overscan solo en transiciones reales (no en cada tick de scroll rápido)
            // para evitar adquirir los mutexes de todos los pools a 60–144 Hz sin necesidad.
            let cancel_ov = kin_upd.entered_fast || kin_upd.big_jump || kin_upd.direction_flipped;

            let next_yr = if let Some((lo, _)) = st.observed_vis_range {
                st.layout.compute_active_year_for_row(lo)
            } else {
                st.layout.compute_active_year_idx(st.scroll_y)
            };
            let years_out = if next_yr != st.layout.active_year_idx {
                if let Some((lo, _)) = st.observed_vis_range {
                    Some(st.layout.build_year_jump_items_for_row(lo))
                } else {
                    let sy = st.scroll_y;
                    Some(st.layout.build_year_jump_items(sy))
                }
            } else {
                None
            };

            (
                !self.scroll_settle_timer.running(),
                vp_changed,
                cancel_ov,
                kin_upd.exited_fast,
                !next_fast,
                years_out,
            )
        };

        if cancel_overscan {
            self.overscan_timer.stop();
            self.viewport.invalidate_overscan();
            self.thumbs.purge_stale_waiters();
        } else if viewport_changed {
            self.thumbs.purge_stale_waiters();
        }

        if exited_fast_scroll {
            self.settle_visible_rows();
        } else if smooth_scrolling && self.thumbs.pending_visible_fast_count() == 0 {
            self.schedule_overscan_prefetch(OVERSCAN_SMOOTH_DELAY_MS);
        }

        if should_schedule {
            let weak = self.self_weak.clone();
            self.scroll_settle_timer.start(
                TimerMode::SingleShot,
                Duration::from_millis(SCROLL_SETTLE_MS),
                move || {
                    if let Some(grid) = weak.upgrade() {
                        grid.check_scroll_settle();
                    }
                },
            );
        }

        updated_years
    }

    fn check_scroll_settle(&self) {
        let remaining = {
            let st = self.inner.borrow();
            let elapsed = st.last_scroll_time.elapsed();
            if elapsed < Duration::from_millis(SCROLL_SETTLE_MS.saturating_sub(5)) {
                Some(Duration::from_millis(SCROLL_SETTLE_MS).saturating_sub(elapsed))
            } else {
                None
            }
        };

        if let Some(wait) = remaining {
            let weak = self.self_weak.clone();
            self.scroll_settle_timer
                .start(TimerMode::SingleShot, wait, move || {
                    if let Some(grid) = weak.upgrade() {
                        grid.check_scroll_settle();
                    }
                });
        } else {
            self.settle_visible_rows();
        }
    }

    pub(super) fn begin_programmatic_scroll(&self) {
        self.scroll_settle_timer.stop();
        self.overscan_timer.stop();
        self.activity.mark_scroll_activity();
        let mut st = self.inner.borrow_mut();
        st.programmatic_scroll = true;
        st.fast_scrolling = true;
        self.viewport.invalidate_overscan();
    }

    pub(super) fn end_programmatic_scroll(&self, actual_y: f32) -> Vec<TimelineYearJump> {
        let (years, vp_changed) = {
            let mut st = self.inner.borrow_mut();
            st.programmatic_scroll = false;
            st.scroll_y = actual_y;
            st.last_scroll_time = Instant::now();
            st.fast_scrolling = false;
            st.observed_vis_range = if (-actual_y) <= 2.0 && !st.layout.rows.is_empty() {
                Some((0, st.layout.row_span_down_from(0, st.viewport_h)))
            } else {
                None
            };
            let (vis_first, vis_last) = st.current_visible_row_range();
            st.kinematics.on_settled(vis_first, vis_last);
            st.prune_active_row_models(None);
            let changed = Self::sync_viewport(&st, &self.viewport);
            (st.layout.build_year_jump_items(actual_y), changed)
        };
        if vp_changed {
            self.thumbs.purge_stale_waiters();
        }
        self.activity.mark_scroll_settled();
        years
    }

    pub(super) fn end_programmatic_scroll_at_row(
        &self,
        row_idx: usize,
        actual_y: f32,
    ) -> Vec<TimelineYearJump> {
        let (years, vp_changed) = {
            let mut st = self.inner.borrow_mut();
            st.programmatic_scroll = false;
            st.scroll_y = actual_y;
            st.last_scroll_time = Instant::now();
            st.fast_scrolling = false;
            if !st.layout.rows.is_empty() {
                let clamped = row_idx.min(st.layout.rows.len() - 1);
                let hi = st.layout.row_span_down_from(clamped, st.viewport_h);
                st.observed_vis_range = Some((clamped, hi));
            }
            let (vis_first, vis_last) = st.current_visible_row_range();
            st.kinematics.on_settled(vis_first, vis_last);
            st.prune_active_row_models(None);
            let changed = Self::sync_viewport(&st, &self.viewport);
            (st.layout.build_year_jump_items_for_row(row_idx), changed)
        };
        if vp_changed {
            self.thumbs.purge_stale_waiters();
        }
        self.activity.mark_scroll_settled();
        years
    }

    pub(super) fn capture_scroll_target(&self, cur_scroll_y: f32) -> ScrollRestoreTarget {
        let st = self.inner.borrow();
        let off = (-cur_scroll_y).max(0.0);
        ScrollRestoreTarget {
            y: cur_scroll_y,
            row_idx: st
                .observed_vis_range
                .map(|(lo, _)| lo)
                .or_else(|| st.layout.row_at_offset(off)),
        }
    }

    fn queue_adjacent_page(
        st: &mut GridState,
        page: usize,
        missing_pages: &mut Vec<(usize, Vec<i64>)>,
    ) {
        let neighbor = if st.kinematics.motion_dir() < 0 {
            page.checked_sub(1)
        } else {
            let next = page + 1;
            (next * PAGE_SIZE < st.total_files).then_some(next)
        };
        if let Some(adj) = neighbor
            && !st.pages.contains_page(adj)
            && !st.pages.in_flight.contains(&adj)
            && let Some(rowids) = Self::page_rowids(st, adj)
        {
            st.pages.in_flight.insert(adj);
            missing_pages.push((adj, rowids));
        }
    }

    pub(super) fn settle_visible_rows(&self) {
        self.settle_visible_rows_inner(true);
    }

    fn settle_visible_rows_inner(&self, emit_scroll_settled: bool) {
        let (
            in_place_tiles,
            in_place_hits,
            thumbs_to_fetch,
            fallback_rows,
            pages_to_fetch,
            gen_id,
            vp_changed,
        ): (
            Vec<(Rc<VecModel<TileItem>>, usize, TileItem)>,
            Vec<(Rc<VecModel<TileItem>>, usize, Image)>,
            Vec<ThumbBatchItem>,
            Vec<usize>,
            Vec<(usize, Vec<i64>)>,
            u64,
            bool,
        ) = {
            let mut st = self.inner.borrow_mut();
            st.fast_scrolling = false;
            if st.layout.rows.is_empty() {
                st.stale_rows.clear();
                st.active_row_models.clear();
                st.pending_row_thumbs.clear();
                st.row_dispatch_scheduled = false;
                self.viewport.clear_bounds();
                self.activity.mark_scroll_settled();
                return;
            }
            let (first, last) = st.current_visible_row_range();
            st.kinematics.on_settled(first, last);
            st.prune_active_row_models(None);
            let vp_changed = Self::sync_viewport(&st, &self.viewport);
            let thumb_size = st.thumb_max_size;
            let gen_id = st.generation;
            let is_justified = st.layout.justified;
            let default_w = st.layout.card_w;
            let uniform_w = st.layout.effective_card_w;
            let favs_rc = st.favorites.clone();
            let favs = favs_rc.borrow();

            let mut tiles_out = Vec::new();
            let mut hits = Vec::new();
            let (_, _, mut batch_thumbs) = st.drain_pending_row_thumbs();
            let mut seen_batch_keys: HashSet<u128> =
                batch_thumbs.iter().map(|item| item.key).collect();
            let mut fallbacks = Vec::new();
            let mut missing_pages: Vec<(usize, Vec<i64>)> = Vec::new();

            for r in first..=last {
                let was_stale = st.stale_rows.remove(&r);
                let active_model = st.active_row_models.get(&r).cloned();

                match &st.layout.rows[r] {
                    RowPlan::TileRow {
                        folder_start,
                        folder_count,
                        media_start,
                        media_count,
                        ..
                    } => {
                        let folder_start = *folder_start;
                        let folder_count = *folder_count;
                        let media_start = *media_start;
                        let media_count = *media_count;
                        let f_end = (folder_start + folder_count).min(st.folders.len());
                        let m_end = media_start + media_count;

                        if let Some(model) = active_model {
                            let mut needs_full_rebuild = false;

                            if folder_count > 0 {
                                let covers: Vec<(usize, String, String, u64, u64)> = st.folders
                                    [folder_start..f_end]
                                    .iter()
                                    .enumerate()
                                    .filter_map(|(i, f)| {
                                        f.cover.as_ref().map(|c| {
                                            (
                                                i,
                                                c.path.clone(),
                                                c.media_type.clone(),
                                                c.last_modified,
                                                c.size,
                                            )
                                        })
                                    })
                                    .collect();

                                for (col, path, media_type, last_mod, size) in covers {
                                    if model.row_data(col).is_some_and(|it| it.has_thumb) {
                                        continue;
                                    }
                                    let k = thumb_hash_u128(&path, last_mod, size, thumb_size);
                                    if let Some(img) = st.ui_thumbs.get(k) {
                                        hits.push((model.clone(), col, img));
                                    } else if !st.failed_thumbs.contains(&k) {
                                        let waiters = st.thumb_waiters.entry(k).or_default();
                                        if !waiters.contains(&(r, col)) {
                                            waiters.push((r, col));
                                        }
                                        if GridState::claim_visible_key(
                                            &mut st.requested_thumbs,
                                            k,
                                            true,
                                        ) && seen_batch_keys.insert(k)
                                        {
                                            batch_thumbs.push(ThumbBatchItem {
                                                path,
                                                media_type,
                                                max_size: thumb_size,
                                                key: k,
                                                priority: ThumbPriority::Visible,
                                                cancel: Some(self.viewport_cancel_token(gen_id, r)),
                                            });
                                        }
                                    }
                                }
                            }

                            if media_count > 0 {
                                for (m_local, idx) in (media_start..m_end).enumerate() {
                                    let col = folder_count + m_local;
                                    if let Some(entry) = st.pages.get_item_touch(idx) {
                                        match model.row_data(col) {
                                            Some(it) if it.path.is_empty() => {
                                                let tw = if is_justified {
                                                    st.layout
                                                        .tile_widths
                                                        .get(idx)
                                                        .copied()
                                                        .unwrap_or(default_w)
                                                } else {
                                                    uniform_w
                                                };
                                                let tile = Self::build_media_tile_in_place(
                                                    &mut st,
                                                    &favs,
                                                    r,
                                                    col,
                                                    idx,
                                                    &entry,
                                                    tw,
                                                    gen_id,
                                                    self.viewport_cancel_token(gen_id, r),
                                                    &mut batch_thumbs,
                                                    Some(&mut seen_batch_keys),
                                                );
                                                tiles_out.push((model.clone(), col, tile));
                                                continue;
                                            }
                                            Some(it) if it.has_thumb => continue,
                                            None => {
                                                needs_full_rebuild = true;
                                                continue;
                                            }
                                            Some(_) => {}
                                        }
                                        let k = thumb_hash_u128(
                                            &entry.path,
                                            entry.last_modified,
                                            entry.size,
                                            thumb_size,
                                        );
                                        if let Some(img) = st.ui_thumbs.get(k) {
                                            hits.push((model.clone(), col, img));
                                        } else if !st.failed_thumbs.contains(&k) {
                                            let waiters = st.thumb_waiters.entry(k).or_default();
                                            if !waiters.contains(&(r, col)) {
                                                waiters.push((r, col));
                                            }
                                            if GridState::claim_visible_key(
                                                &mut st.requested_thumbs,
                                                k,
                                                true,
                                            ) && seen_batch_keys.insert(k)
                                            {
                                                batch_thumbs.push(ThumbBatchItem {
                                                    path: entry.path.clone(),
                                                    media_type: entry.media_type.clone(),
                                                    max_size: thumb_size,
                                                    key: k,
                                                    priority: ThumbPriority::Visible,
                                                    cancel: Some(
                                                        self.viewport_cancel_token(gen_id, r),
                                                    ),
                                                });
                                            }
                                        }
                                    } else {
                                        let page = idx / PAGE_SIZE;
                                        if !st.pages.in_flight.contains(&page)
                                            && let Some(rowids) = Self::page_rowids(&st, page)
                                        {
                                            st.pages.in_flight.insert(page);
                                            missing_pages.push((page, rowids));
                                            Self::queue_adjacent_page(
                                                &mut st,
                                                page,
                                                &mut missing_pages,
                                            );
                                        }
                                    }
                                }
                            }

                            if needs_full_rebuild {
                                fallbacks.push(r);
                            }
                        } else {
                            let mut needs_load = was_stale;
                            if !needs_load && folder_count > 0 {
                                for f in &st.folders[folder_start..f_end] {
                                    if let Some(cover) = &f.cover {
                                        let k = thumb_hash_u128(
                                            &cover.path,
                                            cover.last_modified,
                                            cover.size,
                                            thumb_size,
                                        );
                                        if !st.ui_thumbs.contains(k)
                                            && !st.is_requested_visible_cold(k)
                                            && !st.failed_thumbs.contains(&k)
                                        {
                                            needs_load = true;
                                            break;
                                        }
                                    }
                                }
                            }
                            if media_count > 0 {
                                for idx in media_start..m_end {
                                    if let Some(entry) = st.pages.get_item(idx) {
                                        if !needs_load {
                                            let k = thumb_hash_u128(
                                                &entry.path,
                                                entry.last_modified,
                                                entry.size,
                                                thumb_size,
                                            );
                                            if !st.ui_thumbs.contains(k)
                                                && !st.is_requested_visible_cold(k)
                                                && !st.failed_thumbs.contains(&k)
                                            {
                                                needs_load = true;
                                            }
                                        }
                                    } else {
                                        let page = idx / PAGE_SIZE;
                                        if !st.pages.in_flight.contains(&page)
                                            && let Some(rowids) = Self::page_rowids(&st, page)
                                        {
                                            st.pages.in_flight.insert(page);
                                            missing_pages.push((page, rowids));
                                            Self::queue_adjacent_page(
                                                &mut st,
                                                page,
                                                &mut missing_pages,
                                            );
                                        }
                                    }
                                }
                            }
                            if needs_load {
                                fallbacks.push(r);
                            }
                        }
                    }
                    RowPlan::Header { .. } => {}
                }
            }

            st.stale_rows.retain(|&r| r >= first && r <= last);
            (
                tiles_out,
                hits,
                batch_thumbs,
                fallbacks,
                missing_pages,
                gen_id,
                vp_changed,
            )
        };

        if vp_changed {
            self.thumbs.purge_stale_waiters();
        }
        for (model, col, tile) in in_place_tiles {
            model.set_row_data(col, tile);
        }
        for (model, col, img) in in_place_hits {
            if let Some(mut item) = model.row_data(col)
                && !item.has_thumb
            {
                item.has_thumb = true;
                item.thumb_failed = false;
                item.thumb = img;
                model.set_row_data(col, item);
            }
        }
        for (page, rowids) in pages_to_fetch {
            self.request_page_bg(page, gen_id, rowids);
        }
        if !thumbs_to_fetch.is_empty() {
            self.request_thumb_batch(gen_id, thumbs_to_fetch, true);
        }
        for r in fallback_rows {
            self.notify.row_changed(r);
        }

        if emit_scroll_settled {
            self.activity.mark_scroll_settled();
        }
        if self.thumbs.pending_visible_fast_count() == 0 {
            self.schedule_overscan_prefetch(OVERSCAN_SETTLE_DELAY_MS);
        }

        if emit_scroll_settled {
            let hook = self
                .hooks
                .borrow()
                .as_ref()
                .map(|h| h.on_scroll_settled.clone());
            if let Some(cb) = hook {
                cb();
            }
        }
        self.schedule_cache_reconcile();
    }

    pub(super) fn set_viewport_h(&self, h: f32) {
        let vp_changed = {
            let mut st = self.inner.borrow_mut();
            st.viewport_h = h.max(200.0);
            if let Some((lo, _)) = st.observed_vis_range
                && !st.layout.rows.is_empty()
            {
                let hi = st.layout.row_span_down_from(lo, st.viewport_h);
                st.observed_vis_range = Some((lo, hi));
            }
            Self::sync_viewport(&st, &self.viewport)
        };
        if vp_changed {
            self.thumbs.purge_stale_waiters();
        }
    }

    pub(super) fn apply_view_data(
        &self,
        query: ViewQuery,
        meta: ViewMeta,
        preserve_scroll: bool,
        cur_scroll_y: f32,
        explicit_scroll: Option<ScrollRestoreTarget>,
    ) -> (Option<ScrollRestoreTarget>, Vec<TimelineYearJump>) {
        self.stale_retry_timer.stop();
        self.scroll_settle_timer.stop();
        self.overscan_timer.stop();
        self.cache_reconcile_timer.stop();
        let (restored, years) = {
            let mut st = self.inner.borrow_mut();
            let old_offset = if preserve_scroll {
                (-cur_scroll_y).max(0.0)
            } else {
                0.0
            };
            let (mut anchor, sub) = if preserve_scroll && old_offset > 1.0 {
                st.layout.find_anchor_at_offset(old_offset)
            } else {
                (ScrollAnchor::None, 0.0)
            };
            if let ScrollAnchor::Media { index, rowid } = &mut anchor {
                *rowid = st.rowids.get(*index).copied();
            }

            st.generation = st.generation.wrapping_add(1);
            self.active_gen.store(st.generation, Ordering::Release);
            st.query = query;
            st.folders = meta.folders;
            st.timeline_buckets = meta.timeline_buckets;
            st.aspect_ratios = meta.aspect_ratios;
            st.rowids = meta.rowids;
            st.total_files = meta.total_files as usize;
            st.selection.clear();
            st.pages.clear();
            st.requested_thumbs.clear();
            st.extra_requested_thumbs.clear();
            st.stale_rows.clear();
            st.failed_thumbs.clear();
            st.fast_scrolling = false;
            st.kinematics.reset();
            st.rebuild_row_plan();

            if let ScrollAnchor::Media {
                index,
                rowid: Some(target_rid),
            } = &mut anchor
            {
                if let Some(found) = st.rowids.iter().position(|&r| r == *target_rid) {
                    *index = found;
                }
            }

            let max_off = (st.layout.total_height() - st.viewport_h).max(0.0);
            let max_row = st.layout.rows.len().saturating_sub(1);
            let next_target = if let Some(saved) = explicit_scroll {
                let off = (-saved.y).clamp(0.0, max_off);
                let row_idx = saved
                    .row_idx
                    .map(|r| r.min(max_row))
                    .or_else(|| st.layout.row_at_offset(off));
                st.scroll_y = -off;
                if off > 0.5 || row_idx.is_some_and(|r| r > 0) {
                    Some(ScrollRestoreTarget { y: -off, row_idx })
                } else {
                    None
                }
            } else if preserve_scroll && old_offset > 1.0 {
                let off = st
                    .layout
                    .offset_for_anchor(&anchor, sub, st.total_files)
                    .clamp(0.0, max_off);
                let row_idx = st
                    .layout
                    .row_for_anchor(&anchor, st.total_files)
                    .or_else(|| st.layout.row_at_offset(off));
                st.scroll_y = -off;
                Some(ScrollRestoreTarget { y: -off, row_idx })
            } else {
                st.scroll_y = 0.0;
                None
            };
            let sy = st.scroll_y;
            let years = st.layout.build_year_jump_items(sy);
            Self::sync_viewport(&st, &self.viewport);
            (next_target, years)
        };
        self.ui_batcher
            .retain_gen(self.active_gen.load(Ordering::Acquire));
        self.viewport.invalidate_overscan();
        self.thumbs.purge_stale_waiters();
        self.notify.reset();
        self.schedule_cache_reconcile();
        (restored, years)
    }

    pub(super) fn update_layout(
        &self,
        layout: LayoutUpdate,
    ) -> Option<(Option<ScrollRestoreTarget>, Vec<TimelineYearJump>)> {
        let out = {
            let mut st = self.inner.borrow_mut();
            let clamped_cols = layout.cols.clamp(1, 16);
            let needs_rebuild = st.layout.justified != layout.justified
                || (st.layout.target_row_h - layout.target_row_h).abs() > 0.5
                || (st.layout.target_col_w - layout.target_col_w).abs() > 0.5
                || st.layout.cols != clamped_cols
                || (st.layout.usable_w - layout.usable_w).abs() > 4.0;

            if !needs_rebuild {
                return None;
            }

            st.layout.card_w = layout.card_w;
            st.layout.card_h = layout.card_h;

            let old_offset = (-layout.cur_scroll_y).max(0.0);
            let (anchor, sub) = st.layout.find_anchor_at_offset(old_offset);

            st.layout.cols = clamped_cols;
            st.layout.usable_w = layout.usable_w;
            st.layout.justified = layout.justified;
            st.layout.target_row_h = layout.target_row_h;
            st.layout.target_col_w = layout.target_col_w;
            st.stale_rows.clear();
            st.rebuild_row_plan();

            let max_off = (st.layout.total_height() - st.viewport_h).max(0.0);
            let restored = if old_offset > 1.0 {
                let new_offset = st
                    .layout
                    .offset_for_anchor(&anchor, sub, st.total_files)
                    .clamp(0.0, max_off);
                let row_idx = st
                    .layout
                    .row_for_anchor(&anchor, st.total_files)
                    .or_else(|| st.layout.row_at_offset(new_offset));
                st.scroll_y = -new_offset;
                Some(ScrollRestoreTarget {
                    y: -new_offset,
                    row_idx,
                })
            } else {
                None
            };
            let sy = st.scroll_y;
            let years = st.layout.build_year_jump_items(sy);
            Self::sync_viewport(&st, &self.viewport);
            (restored, years)
        };
        self.thumbs.purge_stale_waiters();
        self.notify.reset();
        Some(out)
    }

    pub(super) fn notify_favorite_changed(&self, path: &str) {
        let (in_place_updates, fallback_rows) = {
            let st = self.inner.borrow();
            let next_fav = st.favorites.borrow().contains(path);
            let mut cells = Vec::new();
            let mut fallbacks = Vec::new();
            let mut checked = HashSet::with_capacity(st.active_row_models.len());

            for (&r, model) in &st.active_row_models {
                if matches!(
                    st.layout.rows.get(r),
                    Some(RowPlan::TileRow { media_count, .. }) if *media_count > 0
                ) {
                    checked.insert(r);
                    let len = model.row_count();
                    for col in 0..len {
                        if let Some(item) = model.row_data(col)
                            && item.kind == 3
                            && item.path.as_str() == path
                        {
                            cells.push((model.clone(), col, next_fav));
                        }
                    }
                }
            }

            let (vf, vl) = st.current_visible_row_range();
            for r in st.layout.visible_media_rows_in_range(vf, vl) {
                if checked.contains(&r) {
                    continue;
                }
                if let Some(RowPlan::TileRow {
                    media_start,
                    media_count,
                    ..
                }) = st.layout.rows.get(r)
                    && *media_count > 0
                {
                    for idx in *media_start..(*media_start + *media_count) {
                        if let Some(item) = st.pages.get_item(idx)
                            && item.path == path
                        {
                            fallbacks.push(r);
                            break;
                        }
                    }
                }
            }

            (cells, fallbacks)
        };

        for (model, col, next_fav) in in_place_updates {
            if let Some(mut item) = model.row_data(col)
                && item.is_favorite != next_fav
            {
                item.is_favorite = next_fav;
                model.set_row_data(col, item);
            }
        }
        for r in fallback_rows {
            self.notify.row_changed(r);
        }
    }

    pub(super) fn get_media_at(&self, idx: usize) -> Option<MediaEntry> {
        self.inner
            .borrow()
            .pages
            .get_item(idx)
            .map(|e| (**e).clone())
    }

    pub(super) fn total_files(&self) -> usize {
        self.inner.borrow().total_files
    }

    pub(super) fn ensure_page_loaded(&self, idx: usize) {
        let req = {
            let mut st = self.inner.borrow_mut();
            if idx >= st.total_files {
                None
            } else {
                let page = idx / PAGE_SIZE;
                if !st.pages.contains_page(page) && st.pages.in_flight.insert(page) {
                    Self::page_rowids(&st, page).map(|ids| (page, st.generation, ids))
                } else {
                    None
                }
            }
        };
        if let Some((page, g, ids)) = req {
            self.request_page_bg(page, g, ids);
        }
    }
}

impl Model for VirtualGridModel {
    type Data = GalleryRow;

    fn row_count(&self) -> usize {
        self.inner.borrow().layout.rows.len()
    }

    fn row_data(&self, row: usize) -> Option<Self::Data> {
        let mut pages_to_fetch: Vec<(usize, u64, Vec<i64>)> = Vec::new();
        let mut schedule_row_dispatch = false;

        let result = {
            let mut st_guard = self.inner.borrow_mut();
            let st = &mut *st_guard;
            let gen_id = st.generation;
            let thumb_size = st.thumb_max_size;
            let default_w = st.layout.card_w;
            let is_justified = st.layout.justified;
            let is_offscreen_row0_probe = row == 0 && (-st.scroll_y) > st.viewport_h;
            let programmatic = st.programmatic_scroll;
            let allow_cold_decode = !st.fast_scrolling;

            // Anclar el rango visible real a las filas que Slint materializa (evita desfases
            // acumulados entre el estimado de `ListView` y `layout.rs` al usar la barra de scroll).
            if !is_offscreen_row0_probe && !programmatic && !st.layout.rows.is_empty() {
                let range_changed = st.note_materialized_row(row);
                if range_changed
                    || self
                        .viewport
                        .is_row_outside(row.min(u32::MAX as usize) as u32)
                {
                    Self::sync_viewport(st, &self.viewport);
                }
            }

            let plan = st.layout.rows.get(row)?;
            let row_out = match plan {
                RowPlan::Header { title, count } => GalleryRow {
                    is_header: true,
                    header_title: SharedString::from(title.as_str()),
                    header_count: SharedString::from(count.as_str()),
                    row_h: 0.0,
                    tiles: ModelRc::default(),
                },
                RowPlan::TileRow {
                    folder_start,
                    folder_count,
                    media_start,
                    media_count,
                    row_h,
                } => {
                    let folder_start = *folder_start;
                    let folder_count = *folder_count;
                    let media_start = *media_start;
                    let media_count = *media_count;
                    let row_h = *row_h;
                    let uniform_w = st.layout.effective_card_w;
                    let mut tiles = Vec::with_capacity(folder_count + media_count);
                    let mut added_thumbs = false;

                    if folder_count > 0 {
                        let f_end = (folder_start + folder_count).min(st.folders.len());
                        for (offset, folder) in st.folders[folder_start..f_end].iter().enumerate() {
                            let f_idx = folder_start + offset;
                            let tw = if is_justified {
                                st.layout
                                    .folder_tile_widths
                                    .get(f_idx)
                                    .copied()
                                    .unwrap_or(default_w)
                            } else {
                                uniform_w
                            };
                            let title = SharedString::from(folder.name.as_str());
                            let path = SharedString::from(folder.path.as_str());

                            let mut has_thumb = false;
                            let mut thumb_img = Image::default();

                            if let Some(cover) = folder.cover.as_ref() {
                                let key = thumb_hash_u128(
                                    &cover.path,
                                    cover.last_modified,
                                    cover.size,
                                    thumb_size,
                                );
                                if let Some(img) = st.ui_thumbs.get(key) {
                                    has_thumb = true;
                                    thumb_img = img;
                                } else if programmatic || is_offscreen_row0_probe {
                                    st.stale_rows.insert(row);
                                } else if !st.failed_thumbs.contains(&key) {
                                    let col_idx = tiles.len();
                                    let waiters = st.thumb_waiters.entry(key).or_default();
                                    if !waiters.contains(&(row, col_idx)) {
                                        waiters.push((row, col_idx));
                                    }
                                    if GridState::claim_visible_key(
                                        &mut st.requested_thumbs,
                                        key,
                                        allow_cold_decode,
                                    ) {
                                        st.pending_row_thumbs.push(ThumbBatchItem {
                                            path: cover.path.clone(),
                                            media_type: cover.media_type.clone(),
                                            max_size: thumb_size,
                                            key,
                                            priority: ThumbPriority::Visible,
                                            cancel: Some(self.viewport_cancel_token(gen_id, row)),
                                        });
                                        added_thumbs = true;
                                    }
                                }
                            }

                            tiles.push(TileItem {
                                kind: 2,
                                media_index: -1,
                                title,
                                path,
                                badge: SharedString::default(),
                                is_video: false,
                                is_favorite: false,
                                is_selected: false,
                                has_thumb,
                                thumb_failed: false,
                                thumb: thumb_img,
                                tile_w: tw,
                            });
                        }
                    }

                    if media_count > 0 {
                        let favs = st.favorites.borrow();
                        for idx in media_start..(media_start + media_count) {
                            let page = idx / PAGE_SIZE;
                            let tw = if is_justified {
                                st.layout.tile_widths.get(idx).copied().unwrap_or(default_w)
                            } else {
                                uniform_w
                            };
                            let is_selected = st.selection.contains(idx, st.total_files);

                            if let Some(entry) = st.pages.get_item_touch(idx) {
                                let key = thumb_hash_u128(
                                    &entry.path,
                                    entry.last_modified,
                                    entry.size,
                                    thumb_size,
                                );
                                let mut has_thumb = false;
                                let mut thumb_failed = false;
                                let mut thumb_img = Image::default();

                                if let Some(img) = st.ui_thumbs.get(key) {
                                    has_thumb = true;
                                    thumb_img = img;
                                } else if st.failed_thumbs.contains(&key) {
                                    thumb_failed = true;
                                } else if programmatic || is_offscreen_row0_probe {
                                    st.stale_rows.insert(row);
                                } else {
                                    let col_idx = tiles.len();
                                    let waiters = st.thumb_waiters.entry(key).or_default();
                                    if !waiters.contains(&(row, col_idx)) {
                                        waiters.push((row, col_idx));
                                    }
                                    if GridState::claim_visible_key(
                                        &mut st.requested_thumbs,
                                        key,
                                        allow_cold_decode,
                                    ) {
                                        st.pending_row_thumbs.push(ThumbBatchItem {
                                            path: entry.path.clone(),
                                            media_type: entry.media_type.clone(),
                                            max_size: thumb_size,
                                            key,
                                            priority: ThumbPriority::Visible,
                                            cancel: Some(self.viewport_cancel_token(gen_id, row)),
                                        });
                                        added_thumbs = true;
                                    }
                                }

                                let is_fav = favs.contains(&entry.path);
                                tiles.push(TileItem {
                                    kind: 3,
                                    media_index: idx as i32,
                                    title: SharedString::from(entry.name.as_str()),
                                    path: SharedString::from(entry.path.as_str()),
                                    badge: SharedString::from(badge_for_entry(&entry)),
                                    is_video: entry.media_type == "video",
                                    is_favorite: is_fav,
                                    is_selected,
                                    has_thumb,
                                    thumb_failed,
                                    thumb: thumb_img,
                                    tile_w: tw,
                                });
                            } else {
                                if st.fast_scrolling || programmatic || is_offscreen_row0_probe {
                                    st.stale_rows.insert(row);
                                } else {
                                    if st.pages.in_flight.insert(page)
                                        && let Some(ids) = Self::page_rowids(st, page)
                                    {
                                        pages_to_fetch.push((page, gen_id, ids));
                                    }
                                    let adj_page = if st.kinematics.motion_dir() < 0 {
                                        page.checked_sub(1)
                                    } else {
                                        let next = page + 1;
                                        (next * PAGE_SIZE < st.total_files).then_some(next)
                                    };
                                    if let Some(adj) = adj_page
                                        && !st.pages.contains_page(adj)
                                        && st.pages.in_flight.insert(adj)
                                        && let Some(ids) = Self::page_rowids(st, adj)
                                    {
                                        pages_to_fetch.push((adj, gen_id, ids));
                                    }
                                }

                                tiles.push(TileItem {
                                    kind: 3,
                                    media_index: idx as i32,
                                    title: SharedString::default(),
                                    path: SharedString::default(),
                                    badge: SharedString::default(),
                                    is_favorite: false,
                                    is_video: false,
                                    is_selected,
                                    has_thumb: false,
                                    thumb_failed: false,
                                    thumb: Image::default(),
                                    tile_w: tw,
                                });
                            }
                        }
                    }

                    if added_thumbs && !st.row_dispatch_scheduled {
                        st.row_dispatch_scheduled = true;
                        schedule_row_dispatch = true;
                    }

                    let vec_model = Rc::new(VecModel::from(tiles));
                    st.active_row_models.insert(row, vec_model.clone());
                    if st.active_row_models.len() > ACTIVE_ROW_MODEL_PRUNE_THRESHOLD {
                        st.prune_active_row_models(Some(row));
                    }

                    GalleryRow {
                        is_header: false,
                        header_title: SharedString::default(),
                        header_count: SharedString::default(),
                        row_h,
                        tiles: ModelRc::from(vec_model),
                    }
                }
            };
            row_out
        };

        for (page, g, ids) in pages_to_fetch {
            self.request_page_bg(page, g, ids);
        }
        if schedule_row_dispatch {
            run_on_ui(|ctrl| ctrl.grid.flush_pending_row_thumbs());
        }

        Some(result)
    }

    fn model_tracker(&self) -> &dyn ModelTracker {
        &self.notify
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scroll_kinematics_smooths_velocity_resists_micro_bounce_and_detects_big_jump() {
        let mut kin = ScrollKinematics::new();
        assert_eq!(kin.direction, ScrollDirection::Idle);
        assert_eq!(kin.motion_dir(), 1);

        // Scroll suave hacia abajo (en Slint `scroll_y` se vuelve más negativo al bajar)
        let (fast1, upd1) = kin.on_scroll(0.0, -14.0, 0.016, 0, 7, 800.0, false);
        assert!(!fast1);
        assert!(!upd1.big_jump);
        assert_eq!(kin.direction, ScrollDirection::Down);
        assert_eq!(kin.motion_dir(), 1);

        // Micro-rebote hacia arriba (< DIR_HYSTERESIS_PX = 28 px): no debe invertir dirección
        let (fast2, upd2) = kin.on_scroll(-14.0, -4.0, 0.016, 0, 7, 800.0, false);
        assert!(!fast2);
        assert!(!upd2.direction_flipped);
        assert_eq!(kin.direction, ScrollDirection::Down);
        assert_eq!(kin.motion_dir(), 1);

        // Movimiento sostenido hacia arriba (>= 28 px acumulados): debe invertir dirección
        let (_, upd3) = kin.on_scroll(-4.0, 18.0, 0.025, 0, 7, 800.0, false);
        assert!(upd3.direction_flipped);
        assert_eq!(kin.direction, ScrollDirection::Up);
        assert_eq!(kin.motion_dir(), -1);

        // Salto brusco (>= 85% de la altura del viewport): entra en `fast_scrolling` y marca `big_jump`
        let (fast4, upd4) = kin.on_scroll(18.0, -900.0, 0.016, 15, 22, 800.0, false);
        assert!(fast4);
        assert!(upd4.big_jump);
        assert!(upd4.entered_fast);

        // Desaceleración suave: la EMA baja por debajo de FAST_SCROLL_EXIT_PX_S y sale de `fast_scrolling`
        let mut is_fast = fast4;
        let mut exited = false;
        let mut y = -900.0;
        for _ in 0..20 {
            let next_y = y - 2.0;
            let (nf, u) = kin.on_scroll(y, next_y, 0.05, 15, 22, 800.0, is_fast);
            if u.exited_fast {
                exited = true;
            }
            is_fast = nf;
            y = next_y;
            if !is_fast {
                break;
            }
        }
        assert!(exited);
        assert!(!is_fast);

        // Al asentarse vuelve a Idle pero preserva `last_motion_dir` para sesgar el overscan
        kin.on_scroll(-500.0, -460.0, 0.08, 10, 17, 800.0, false);
        assert_eq!(kin.motion_dir(), -1);
        kin.on_settled(10, 17);
        assert_eq!(kin.direction, ScrollDirection::Idle);
        assert_eq!(kin.motion_dir(), -1);
    }

    #[test]
    fn asymmetric_overscan_rows_and_bounds_bias_direction_and_shrink_on_fast_scroll() {
        // 8 filas visibles [40..=47] -> ahead = round(8 * 1.75) = 14, behind = round(8 * 0.75) = 6
        assert_eq!(asymmetric_alive_bounds(40, 47, 120, 1, false), (34, 61));
        assert_eq!(asymmetric_alive_bounds(40, 47, 120, -1, false), (26, 53));
        // Durante fast_scrolling se contrae a ±2 filas para cancelación agresiva
        assert_eq!(asymmetric_alive_bounds(40, 47, 120, 1, true), (38, 49));
        assert_eq!(asymmetric_alive_bounds(40, 47, 120, -1, true), (38, 49));

        // Al bajar: ordenadas por cercanía al borde visible, priorizando las filas de avance
        let down = compute_overscan_rows(40, 47, 120, 1);
        assert_eq!(down.len(), 20);
        assert_eq!(&down[..4], &[48, 39, 49, 38]);
        assert!(down.contains(&61));
        assert!(down.contains(&34));
        assert!(!down.contains(&40));
        assert!(!down.contains(&47));
        assert!(!down.contains(&33));
        assert!(!down.contains(&62));

        // Al subir: prioriza filas superiores (hacia atrás en índice) y precarga 14 arriba / 6 abajo
        let up = compute_overscan_rows(40, 47, 120, -1);
        assert_eq!(up.len(), 20);
        assert_eq!(&up[..4], &[39, 48, 38, 49]);
        assert!(up.contains(&26));
        assert!(up.contains(&53));
        assert!(!up.contains(&25));
        assert!(!up.contains(&54));

        // Limite en bordes de la galería (sin underflow ni overflow)
        let near_top = compute_overscan_rows(1, 5, 10, -1);
        assert!(near_top.iter().all(|&r| r <= 10 && (r < 1 || r > 5)));
        assert_eq!(near_top[0], 0);
    }

    #[test]
    fn gallery_activity_tracker_pauses_dim_indexer_during_scroll_p0_and_cooldown() {
        let tracker = GalleryActivityTracker::new();
        assert!(!tracker.is_scrolling_active());
        assert!(!tracker.should_pause_bg_indexer(false, 0, 60));

        // Visor abierto o miniaturas visibles P0 en vuelo deben pausar el indexador
        assert!(tracker.should_pause_bg_indexer(true, 0, 60));
        assert!(tracker.should_pause_bg_indexer(false, 3, 60));

        // Scroll activo pausa inmediatamente
        tracker.mark_scroll_activity();
        assert!(tracker.is_scrolling_active());
        assert!(tracker.should_pause_bg_indexer(false, 0, 60));

        // Tras asentarse, mantiene la pausa durante la ventana de enfriamiento (cooldown)
        tracker.mark_scroll_settled();
        assert!(!tracker.is_scrolling_active());
        assert!(tracker.should_pause_bg_indexer(false, 0, 80));

        // Una vez vencido el cooldown y sin P0 pendientes ni visor abierto, reanuda
        std::thread::sleep(Duration::from_millis(95));
        assert!(!tracker.should_pause_bg_indexer(false, 0, 80));
    }

    #[test]
    fn ui_thumb_batcher_coalesces_burst_discards_stale_gen_and_dedups_rows() {
        let batcher = ThumbUiBatcher::<u32>::new(Duration::from_millis(25));

        // 1) Primer evento tras inactividad -> latencia 0 ms (despacho inmediato)
        let first_delay = batcher.push(CompletedThumbEvent {
            gen_id: 5,
            key: 1,
            result: Ok(100),
        });
        assert_eq!(first_delay, Some(Duration::ZERO));
        assert_eq!(batcher.drain().len(), 1);

        // 2) Ráfaga inmediata dentro de la ventana de 25 ms:
        //    solo el primer ítem programa un flush (`delay > 0`); los demás se agrupan sin despertar de nuevo la UI.
        let mut scheduled_count = 0usize;
        let mut scheduled_delay = Duration::ZERO;
        let burst = vec![
            CompletedThumbEvent {
                gen_id: 4,
                key: 99,
                result: Ok(999),
            }, // generación obsoleta
            CompletedThumbEvent {
                gen_id: 5,
                key: 10,
                result: Err("stale".into()),
            },
            CompletedThumbEvent {
                gen_id: 5,
                key: 10,
                result: Ok(10),
            }, // prevalece Ok sobre Err
            CompletedThumbEvent {
                gen_id: 5,
                key: 11,
                result: Ok(11),
            },
            CompletedThumbEvent {
                gen_id: 5,
                key: 12,
                result: Ok(12),
            },
            CompletedThumbEvent {
                gen_id: 5,
                key: 13,
                result: Ok(13),
            },
            CompletedThumbEvent {
                gen_id: 5,
                key: 14,
                result: Ok(14),
            }, // fuera de ventana viva
            CompletedThumbEvent {
                gen_id: 3,
                key: 88,
                result: Ok(888),
            }, // generación obsoleta
        ];
        for ev in burst {
            if let Some(d) = batcher.push(ev) {
                scheduled_count += 1;
                scheduled_delay = d;
            }
        }
        assert_eq!(
            scheduled_count, 1,
            "múltiples miniaturas en la misma ventana deben coalescer en exactamente 1 flush UI"
        );
        assert!(scheduled_delay <= Duration::from_millis(25));

        let drained = batcher.drain();
        assert_eq!(drained.len(), 8);

        // 3) Filtrado de generación obsoleta + deduplicación de claves (`Ok` vence a `Err`)
        let coalesced = coalesce_completed_events(drained, 5);
        assert_eq!(coalesced.len(), 5);
        assert_eq!(coalesced[0], (10, Ok(10)));
        assert!(coalesced.iter().all(|(k, _)| *k != 99 && *k != 88));

        // 4) Agrupación de notificaciones por fila + descarte fuera de ventana viva `[18..=32]`
        //    Claves 10, 11, 12 caen todas en fila 20; clave 13 en fila 21; clave 14 fuera de ventana (fila 90).
        let active_rows: HashSet<usize> = HashSet::new();
        let mut fallback_rows = BTreeSet::new();
        let waiters_map: HashMap<u128, Vec<(usize, usize)>> = HashMap::from([
            (10, vec![(20, 0)]),
            (11, vec![(20, 1)]),
            (12, vec![(20, 2)]),
            (13, vec![(21, 0)]),
            (14, vec![(90, 0)]),
        ]);
        let mut kept_keys = Vec::new();
        for (k, _) in &coalesced {
            let ws = waiters_map.get(k).map(Vec::as_slice).unwrap_or(&[]);
            if collect_alive_and_fallback_rows(
                ws,
                false,
                |r| active_rows.contains(&r),
                20,
                25,
                18,
                32,
                &mut fallback_rows,
            ) {
                kept_keys.push(*k);
            }
        }
        assert_eq!(
            kept_keys,
            vec![10, 11, 12, 13],
            "la fila 90 fuera de ventana debe descartarse"
        );
        let notified_rows: Vec<usize> = fallback_rows.into_iter().collect();
        assert_eq!(
            notified_rows,
            vec![20, 21],
            "3 celdas en fila 20 + 1 en fila 21 deben producir solo 1 notificación por fila"
        );

        // 5) `retain_gen` descarta entradas de generaciones viejas en cola sin esperar al flush
        let _ = batcher.push(CompletedThumbEvent {
            gen_id: 5,
            key: 1,
            result: Ok(1),
        });
        let _ = batcher.push(CompletedThumbEvent {
            gen_id: 6,
            key: 2,
            result: Ok(2),
        });
        batcher.retain_gen(6);
        let remaining = batcher.drain();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].key, 2);
    }

    #[test]
    fn mixed_folder_media_row_isolates_selection_and_aligns_keyboard_focus() {
        let mut st = GridState::new(
            ViewQuery {
                view_mode: ViewMode::Folders,
                current_path: "lib:1".into(),
                search_query: String::new(),
                sort_criteria: crate::db::SortCriteria::Date,
                sort_order: crate::db::SortOrder::Desc,
            },
            400,
            false,
            196.0,
            Rc::new(RefCell::new(HashSet::new())),
        );
        st.layout.cols = 4;
        st.layout.card_h = 150.0;
        st.folders = vec![
            FolderSummary {
                path: "lib:1/A".into(),
                name: "A".into(),
                cover: None,
            },
            FolderSummary {
                path: "lib:1/B".into(),
                name: "B".into(),
                cover: None,
            },
        ];
        st.total_files = 6;
        st.rebuild_row_plan();

        // Fila 0 (mixta): [F0, F1, M0, M1], Fila 1: [M2, M3, M4, M5]
        assert_eq!(st.layout.rows.len(), 2);

        // Registrar modelos activos simulando las 2 filas y ejecutar select_all:
        // las carpetas en columnas 0 y 1 de la fila 0 NUNCA deben recibir actualización de selección.
        let row0_model = Rc::new(VecModel::from(vec![
            TileItem {
                kind: 2,
                media_index: -1,
                ..TileItem::default()
            },
            TileItem {
                kind: 2,
                media_index: -1,
                ..TileItem::default()
            },
            TileItem {
                kind: 3,
                media_index: 0,
                ..TileItem::default()
            },
            TileItem {
                kind: 3,
                media_index: 1,
                ..TileItem::default()
            },
        ]));
        let row1_model = Rc::new(VecModel::from(vec![
            TileItem {
                kind: 3,
                media_index: 2,
                ..TileItem::default()
            },
            TileItem {
                kind: 3,
                media_index: 3,
                ..TileItem::default()
            },
            TileItem {
                kind: 3,
                media_index: 4,
                ..TileItem::default()
            },
            TileItem {
                kind: 3,
                media_index: 5,
                ..TileItem::default()
            },
        ]));
        st.active_row_models.insert(0, row0_model.clone());
        st.active_row_models.insert(1, row1_model.clone());

        st.selection.select_all(st.total_files);
        assert_eq!(st.selection.count(st.total_files), 6);
        let (cell_updates, fallbacks) = VirtualGridModel::collect_active_selection_updates(&st);
        assert!(fallbacks.is_empty());
        assert_eq!(cell_updates.len(), 6);

        let row0_cols: Vec<usize> = cell_updates
            .iter()
            .filter(|(m, _, _)| Rc::ptr_eq(m, &row0_model))
            .map(|&(_, col, sel)| {
                assert!(sel);
                col
            })
            .collect();
        assert_eq!(
            row0_cols,
            vec![2, 3],
            "solo columnas multimedia deben seleccionarse en fila mixta"
        );

        // Navegación vertical por columna visual:
        assert_eq!(
            VirtualGridModel::move_focus_in_state(&st, -1, 0, 1).map(|t| (t.0, t.1)),
            Some((0, 0))
        );
        assert_eq!(
            VirtualGridModel::move_focus_in_state(&st, 0, 0, 1).map(|t| (t.0, t.1)),
            Some((4, 1))
        );
        assert_eq!(
            VirtualGridModel::move_focus_in_state(&st, 4, 0, -1).map(|t| (t.0, t.1)),
            Some((0, 0))
        );
        assert_eq!(
            VirtualGridModel::move_focus_in_state(&st, 2, 0, -1).map(|t| (t.0, t.1)),
            Some((0, 0))
        );
        assert_eq!(
            VirtualGridModel::move_focus_in_state(&st, 5, 0, -1).map(|t| (t.0, t.1)),
            Some((1, 0))
        );
    }

    #[test]
    fn ui_thumb_batcher_caps_visible_per_frame_routes_overscan_to_cache_and_defers_overflow() {
        let batcher = ThumbUiBatcher::<u32>::new(Duration::from_millis(UI_THUMB_BATCH_WINDOW_MS));

        // 12 overscan (100..112) llegan ANTES que 50 visibles (1..51) + 5 descartables (900..905)
        for k in 100..112u128 {
            let _ = batcher.push(CompletedThumbEvent {
                gen_id: 7,
                key: k,
                result: Ok(k as u32),
            });
        }
        for k in 1..51u128 {
            let _ = batcher.push(CompletedThumbEvent {
                gen_id: 7,
                key: k,
                result: Ok(k as u32),
            });
        }
        for k in 900..905u128 {
            let _ = batcher.push(CompletedThumbEvent {
                gen_id: 7,
                key: k,
                result: Ok(k as u32),
            });
        }

        let classify = |k: u128| {
            if (1..51).contains(&k) {
                UiThumbBucket::Visible
            } else if (100..112).contains(&k) {
                UiThumbBucket::Overscan
            } else {
                UiThumbBucket::Discard
            }
        };

        // Tick 1: drenar y aplicar tope de 40 visibles por frame; overscan puro no roba presupuesto
        let raw1 = batcher.drain();
        let coalesced1 = coalesce_completed_events(raw1, 7);
        let tick1 = prioritize_and_cap_ui_batch(coalesced1, 7, MAX_UI_THUMBS_PER_FRAME, classify);

        assert_eq!(
            tick1.ready_outside_cache.len(),
            5,
            "los 5 ítems fuera de ventana deben conservarse en caché sin gastar presupuesto"
        );
        assert!(
            tick1
                .ready_outside_cache
                .iter()
                .all(|(k, _)| (900..905).contains(k))
        );
        assert_eq!(tick1.ready_visible.len(), MAX_UI_THUMBS_PER_FRAME);
        assert!(tick1.ready_visible.iter().all(|(k, _)| (1..51).contains(k)));
        assert_eq!(
            tick1.ready_overscan_cache.len(),
            12,
            "overscan puro debe ir directo a UiThumbLru sin consumir el cupo de render visible"
        );
        assert_eq!(
            tick1.deferred.len(),
            10,
            "el excedente de 10 ítems visibles debe diferirse al siguiente tick"
        );

        // Reencolar remanente al frente y verificar programación del próximo tick (<= 8 ms)
        let next_delay = batcher
            .requeue_front(tick1.deferred)
            .expect("debe agendar el siguiente tick de UI para el remanente");
        assert!(next_delay <= Duration::from_millis(UI_THUMB_BATCH_WINDOW_MS));

        // Tick 2: drenar los 10 ítems visibles restantes sin pérdidas
        let raw2 = batcher.drain();
        let coalesced2 = coalesce_completed_events(raw2, 7);
        let tick2 = prioritize_and_cap_ui_batch(coalesced2, 7, MAX_UI_THUMBS_PER_FRAME, classify);
        assert_eq!(tick2.ready_visible.len(), 10);
        assert!(tick2.ready_visible.iter().all(|(k, _)| (1..51).contains(k)));
        assert!(tick2.ready_overscan_cache.is_empty());
        assert!(tick2.ready_outside_cache.is_empty());
        assert!(tick2.deferred.is_empty());
    }

    #[test]
    fn visible_cache_only_promotes_immediately_to_cold_without_duplicate_claims() {
        let mut requested: HashMap<u128, ThumbRequestState> = HashMap::new();

        // Overscan -> VisibleCacheOnly -> VisibleCold (promoción estrictamente creciente)
        assert!(GridState::claim_overscan_key(&mut requested, 42));
        assert!(!GridState::claim_overscan_key(&mut requested, 42));
        assert!(GridState::claim_visible_key(&mut requested, 42, false));
        assert!(!GridState::claim_visible_key(&mut requested, 42, false));
        assert_eq!(
            requested.get(&42),
            Some(&ThumbRequestState::VisibleCacheOnly)
        );

        // Al frenar el scroll (`allow_cold = true`), debe promover al instante sin esperar `cache_miss`
        assert!(GridState::claim_visible_key(&mut requested, 42, true));
        assert_eq!(requested.get(&42), Some(&ThumbRequestState::VisibleCold));

        // Ya en `VisibleCold`, ninguna solicitud de menor o igual nivel debe duplicar el envío
        assert!(!GridState::claim_visible_key(&mut requested, 42, true));
        assert!(!GridState::claim_visible_key(&mut requested, 42, false));
        assert!(!GridState::claim_overscan_key(&mut requested, 42));
    }

    #[test]
    fn rebuilding_row_plan_releases_thumbnail_claims_for_new_rows() {
        let mut st = GridState::new(
            ViewQuery {
                view_mode: ViewMode::Folders,
                current_path: "lib:1".into(),
                search_query: String::new(),
                sort_criteria: crate::db::SortCriteria::Date,
                sort_order: crate::db::SortOrder::Desc,
            },
            400,
            false,
            196.0,
            Rc::new(RefCell::new(HashSet::new())),
        );
        st.requested_thumbs
            .insert(42, ThumbRequestState::VisibleCold);
        st.thumb_waiters.insert(42, vec![(3, 0)]);

        st.rebuild_row_plan();

        assert!(st.thumb_waiters.is_empty());
        assert!(
            GridState::claim_visible_key(&mut st.requested_thumbs, 42, true),
            "las filas reconstruidas deben poder volver a solicitar una miniatura en vuelo"
        );
    }

    #[test]
    fn pending_row_dispatch_coalesces_dedups_drops_cancelled_and_upgrades_on_settle() {
        let mut st = GridState::new(
            ViewQuery {
                view_mode: ViewMode::Folders,
                current_path: "lib:1".into(),
                search_query: String::new(),
                sort_criteria: crate::db::SortCriteria::Date,
                sort_order: crate::db::SortOrder::Desc,
            },
            400,
            false,
            196.0,
            Rc::new(RefCell::new(HashSet::new())),
        );
        let gen_counter = Arc::new(AtomicU64::new(0));
        let vp = Arc::new(ViewportWindow::new_unbounded());
        vp.update(10, 20, 15);

        let alive_tok = ThumbCancelToken::for_viewport_row(gen_counter.clone(), 0, vp.clone(), 12);
        let dead_tok = ThumbCancelToken::for_viewport_row(gen_counter, 0, vp, 90);

        // Simular acumulación durante scroll rápido (`VisibleCacheOnly`) de dos filas + 1 cancelada + 1 duplicada
        st.fast_scrolling = true;
        assert!(GridState::claim_visible_key(
            &mut st.requested_thumbs,
            1,
            false
        ));
        assert!(GridState::claim_visible_key(
            &mut st.requested_thumbs,
            2,
            false
        ));
        st.pending_row_thumbs.push(ThumbBatchItem {
            path: "a.jpg".into(),
            media_type: "image".into(),
            max_size: 400,
            key: 1,
            priority: ThumbPriority::Visible,
            cancel: Some(alive_tok.clone()),
        });
        st.pending_row_thumbs.push(ThumbBatchItem {
            path: "a_dup.jpg".into(),
            media_type: "image".into(),
            max_size: 400,
            key: 1,
            priority: ThumbPriority::Visible,
            cancel: Some(alive_tok),
        });
        st.pending_row_thumbs.push(ThumbBatchItem {
            path: "offscreen.jpg".into(),
            media_type: "image".into(),
            max_size: 400,
            key: 2,
            priority: ThumbPriority::Visible,
            cancel: Some(dead_tok),
        });
        st.row_dispatch_scheduled = true;

        // El scroll se asienta antes del flush -> debe drenar en 1 lote deduplicado, descartar la 2 y promover la 1 a VisibleCold
        st.fast_scrolling = false;
        let (gen_id, allow_cold, batch) = st.drain_pending_row_thumbs();
        assert_eq!(gen_id, 0);
        assert!(allow_cold);
        assert!(!st.row_dispatch_scheduled);
        assert_eq!(batch.len(), 1);
        assert_eq!(batch[0].key, 1);
        assert_eq!(
            st.requested_thumbs.get(&1),
            Some(&ThumbRequestState::VisibleCold)
        );
        assert!(
            !st.requested_thumbs.contains_key(&2),
            "ítem cancelado antes de enviarse debe limpiar `requested_thumbs` para permitir reintento futuro"
        );
    }

    #[test]
    fn observed_visible_range_tracks_materialized_rows_despite_scroll_y_drift() {
        let mut st = GridState::new(
            ViewQuery {
                view_mode: ViewMode::All,
                current_path: String::new(),
                search_query: String::new(),
                sort_criteria: crate::db::SortCriteria::Date,
                sort_order: crate::db::SortOrder::Desc,
            },
            400,
            false,
            196.0,
            Rc::new(RefCell::new(HashSet::new())),
        );
        st.layout.cols = 4;
        st.layout.card_h = 150.0;
        st.viewport_h = 650.0;
        st.total_files = 4000; // 1000 filas de 162 px
        st.rebuild_row_plan();

        // Simular que `scroll_y` apunta a ~fila 200 por desfase del estimado de ListView,
        // pero Slint materializa realmente las filas 500..504 tras arrastrar la barra.
        st.scroll_y = -(162.0 * 200.0);
        assert!(st.note_materialized_row(500));
        assert!(!st.note_materialized_row(502));

        let (first, last) = st.current_visible_row_range();
        assert!(
            first <= 500 && last >= 503,
            "el rango visible debe anclarse a las filas reales 500..504, obtenido {first}..={last}"
        );
    }
}
