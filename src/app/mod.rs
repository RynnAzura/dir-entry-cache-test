mod actions;
mod callbacks_gallery;
mod callbacks_viewer;
mod gallery;
mod grid_model;
pub mod helpers;
mod layout;
mod lru;
mod selection;
mod thumb_cache_loader;
mod viewer;
mod viewer_hud;
mod viewer_video;

pub use grid_model::{GridInitConfig, GridUiHooks, VirtualGridModel};

use crate::cache::LruCache;
use crate::db::{DbState, LibraryRecord, SortCriteria, SortOrder, ViewQuery};
use crate::gpu_viewer::{AnimatedGif, GpuViewerEngine};
use crate::mpv_player::MpvPlayer;
use crate::scanner::MediaEntry;
use crate::thumbs::ThumbEngine;
use crate::watcher::WatcherState;
use crate::{
    AppWindow, BreadcrumbSegment, CoverCandidate, FilmstripItem, SidebarLib, TimelineYearJump,
    TrackOption,
};
use lru::ExifLru;
use slint::{Timer, VecModel, Weak};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::rc::{Rc, Weak as RcWeak};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64};
use std::time::Instant;

pub(super) const PAGE_SIZE: usize = 200;
pub(super) const MAX_CACHED_PAGES: usize = 20;
pub(super) const MAX_UI_THUMBS: usize = 600;
pub(super) const MAX_SINGLE_UI_THUMB_BYTES: usize = 16 * 1024 * 1024;
pub(super) const MAX_EXIF_CACHE: usize = 100;

/// Escala el presupuesto VRAM de la caché LRU de miniaturas según la calidad configurada
/// para evitar expulsiones mutuas (*thrashing*) a 600 px en monitores 1440p/4K.
#[inline]
pub(super) fn ui_thumb_budget_bytes(thumb_max_size: u32) -> usize {
    match thumb_max_size {
        0..=400 => 96 * 1024 * 1024,
        401..=500 => 160 * 1024 * 1024,
        _ => 224 * 1024 * 1024,
    }
}
pub(super) const TILE_GAP: f32 = 10.0;
pub(super) const MIN_ZOOM: f32 = 0.10;
pub(super) const MAX_ZOOM: f32 = 12.0;
pub(super) const HUD_HIDE_DELAY_MS: u64 = 2500;
pub(super) const FILMSTRIP_RADIUS: usize = 5;
pub(super) const MPV_SPEEDS: [f64; 5] = [0.5, 1.0, 1.25, 1.5, 2.0];
pub(super) const MAX_GIF_CACHE_ITEMS: usize = 2;
pub(super) const MAX_GIF_CACHE_BYTES: usize = 160 * 1024 * 1024;
pub(super) const DIM_INDEXER_SCROLL_COOLDOWN_MS: u64 = 400;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GridPreset {
    Compact,
    Normal,
    Large,
}

impl GridPreset {
    pub fn parse(s: &str) -> Self {
        match s {
            "compact" => Self::Compact,
            "large" => Self::Large,
            _ => Self::Normal,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Compact => "compact",
            Self::Normal => "normal",
            Self::Large => "large",
        }
    }

    pub fn target_row_h(self) -> f32 {
        match self {
            Self::Compact => 152.0,
            Self::Normal => 196.0,
            Self::Large => 246.0,
        }
    }

    pub fn target_col_w(self) -> f32 {
        match self {
            Self::Compact => 162.0,
            Self::Normal => 214.0,
            Self::Large => 272.0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GridLayout {
    Justified,
    Uniform,
}

impl GridLayout {
    pub fn parse(s: &str) -> Self {
        match s {
            "uniform" => Self::Uniform,
            _ => Self::Justified,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Justified => "justified",
            Self::Uniform => "uniform",
        }
    }

    pub fn is_justified(self) -> bool {
        matches!(self, Self::Justified)
    }
}

pub const SORT_PRESETS: [(SortCriteria, SortOrder, &str); 5] = [
    (SortCriteria::Date, SortOrder::Desc, "Fecha ↓"),
    (SortCriteria::Date, SortOrder::Asc, "Fecha ↑"),
    (SortCriteria::Name, SortOrder::Asc, "Nombre ↑"),
    (SortCriteria::Name, SortOrder::Desc, "Nombre ↓"),
    (SortCriteria::Size, SortOrder::Desc, "Tamaño ↓"),
];

thread_local! {
    static APP_CTRL: RefCell<Option<RcWeak<AppController>>> = const { RefCell::new(None) };
}

pub fn set_app_ctrl(ctrl: &Rc<AppController>) {
    APP_CTRL.with(|cell| {
        *cell.borrow_mut() = Some(Rc::downgrade(ctrl));
    });
}

pub(super) fn with_ui_ctrl(f: impl FnOnce(&AppController)) {
    let ctrl_opt = APP_CTRL.with(|cell| cell.borrow().as_ref().and_then(RcWeak::upgrade));
    if let Some(ctrl) = ctrl_opt {
        f(&ctrl);
    }
}

pub fn run_on_ui(f: impl FnOnce(&AppController) + Send + 'static) {
    let _ = slint::invoke_from_event_loop(move || {
        with_ui_ctrl(f);
    });
}

pub fn register_callbacks(app: &AppWindow, ctrl: &Rc<AppController>) {
    let weak = Rc::downgrade(ctrl);
    callbacks_gallery::register_gallery_callbacks(app, weak.clone());
    callbacks_viewer::register_viewer_callbacks(app, weak);
}

pub struct ViewerState {
    open: bool,
    fullscreen: bool,
    hud_visible: bool,
    hud_last_bump: Instant,
    pointer_in_hud_zone: bool,
    ctx_menu_open: bool,
    pub filmstrip_open: bool,
    pub filmstrip_model: Rc<VecModel<FilmstripItem>>,
    filmstrip_slot_keys: Vec<Option<u128>>,
    filmstrip_keys: HashSet<u128>,
    index: usize,
    last_nav_dir: i32,
    entry: Option<MediaEntry>,
    load_gen: u64,
    load_gen_atomic: Arc<AtomicU64>,
    mpv_playback_gen: u64,
    stage_w: f32,
    stage_h: f32,
    scale: f32,
    tx: f32,
    ty: f32,
    zoom_anim_active: bool,
    zoom_anim_start: Instant,
    zoom_anim_dur_ms: f32,
    zoom_from_scale: f32,
    zoom_from_tx: f32,
    zoom_from_ty: f32,
    zoom_target_scale: f32,
    zoom_target_tx: f32,
    zoom_target_ty: f32,
    rotation: i32,
    flip_x: bool,
    info_open: bool,
    track_menu_kind: String,
    pub track_options_model: Rc<VecModel<TrackOption>>,
    img_w: u32,
    img_h: u32,
    panning: bool,
    pan_origin_x: f32,
    pan_origin_y: f32,
    mpv_duration: f64,
    mpv_last_time_pos: f64,
    mpv_last_elapsed_sec: i64,
    mpv_last_duration_sec: i64,
    pub mpv_volume: i32,
    pub mpv_last_nonzero_volume: i32,
    pub mpv_muted: bool,
    pub mpv_loop: bool,
    mpv_paused: bool,
    mpv_speed_idx: usize,
    mpv_scrubbing: bool,
    mpv_vol_dragging: bool,
    mpv_last_stage_click: Option<Instant>,
    mpv_last_seek_sent: Instant,
    mpv_seek_grace_until: Instant,
    mpv_vol_grace_until: Instant,
    mpv_video_codec: Option<String>,
    mpv_audio_codec: Option<String>,
    mpv_fps: Option<f64>,
    gif_anim: Option<Arc<AnimatedGif>>,
    gif_frame_idx: usize,
    gif_seq: u64,
    gif_paused: bool,
    gif_loop: bool,
    gif_speed_idx: usize,
    gif_next_deadline: Option<Instant>,
    gif_cache: LruCache<String, Arc<AnimatedGif>>,
    exif_cache: ExifLru,
}

impl ViewerState {
    pub fn new(mpv_volume: i32, mpv_muted: bool, mpv_loop: bool, filmstrip_open: bool) -> Self {
        Self {
            mpv_volume,
            mpv_last_nonzero_volume: if mpv_volume > 0 { mpv_volume } else { 50 },
            mpv_muted,
            mpv_loop,
            filmstrip_open,
            ..Self::default()
        }
    }
}

impl Default for ViewerState {
    fn default() -> Self {
        let now = Instant::now();
        Self {
            open: false,
            fullscreen: false,
            hud_visible: true,
            hud_last_bump: now,
            pointer_in_hud_zone: false,
            ctx_menu_open: false,
            filmstrip_open: true,
            filmstrip_model: Rc::new(VecModel::default()),
            filmstrip_slot_keys: Vec::new(),
            filmstrip_keys: HashSet::new(),
            index: 0,
            last_nav_dir: 1,
            entry: None,
            load_gen: 0,
            load_gen_atomic: Arc::new(AtomicU64::new(0)),
            mpv_playback_gen: 0,
            stage_w: 1280.0,
            stage_h: 800.0,
            scale: 1.0,
            tx: 0.0,
            ty: 0.0,
            zoom_anim_active: false,
            zoom_anim_start: now,
            zoom_anim_dur_ms: 120.0,
            zoom_from_scale: 1.0,
            zoom_from_tx: 0.0,
            zoom_from_ty: 0.0,
            zoom_target_scale: 1.0,
            zoom_target_tx: 0.0,
            zoom_target_ty: 0.0,
            rotation: 0,
            flip_x: false,
            info_open: false,
            track_menu_kind: String::new(),
            track_options_model: Rc::new(VecModel::default()),
            img_w: 0,
            img_h: 0,
            panning: false,
            pan_origin_x: 0.0,
            pan_origin_y: 0.0,
            mpv_duration: 0.0,
            mpv_last_time_pos: 0.0,
            mpv_last_elapsed_sec: -1,
            mpv_last_duration_sec: -1,
            mpv_volume: 100,
            mpv_last_nonzero_volume: 100,
            mpv_muted: false,
            mpv_loop: false,
            mpv_paused: false,
            mpv_speed_idx: 1,
            mpv_scrubbing: false,
            mpv_vol_dragging: false,
            mpv_last_stage_click: None,
            mpv_last_seek_sent: now,
            mpv_seek_grace_until: now,
            mpv_vol_grace_until: now,
            mpv_video_codec: None,
            mpv_audio_codec: None,
            mpv_fps: None,
            gif_anim: None,
            gif_frame_idx: 0,
            gif_seq: 0,
            gif_paused: false,
            gif_loop: true,
            gif_speed_idx: 1,
            gif_next_deadline: None,
            gif_cache: LruCache::with_limits(
                MAX_GIF_CACHE_ITEMS,
                MAX_GIF_CACHE_BYTES,
                MAX_GIF_CACHE_BYTES,
            ),
            exif_cache: ExifLru::new(),
        }
    }
}

#[derive(Clone)]
struct FolderCtxTarget {
    virtual_path: String,
    name: String,
    lib_id: i64,
    is_root: bool,
    disk_path: PathBuf,
}

#[derive(Clone)]
enum RenameTarget {
    File(MediaEntry),
    Folder {
        disk_path: PathBuf,
        virtual_path: String,
    },
}

enum TrashTarget {
    Single(MediaEntry),
    FromViewer {
        index: usize,
        entry: MediaEntry,
        load_gen: u64,
    },
    Batch {
        count: usize,
        resolved: grid_model::SelectedResolution,
    },
    RemoveLibrary {
        id: i64,
    },
}

pub struct NavState {
    query: ViewQuery,
    sort_preset: usize,
    grid_preset: GridPreset,
    grid_layout: GridLayout,
    last_viewport_w: f32,
    layout_initialized: bool,
    libraries: Vec<LibraryRecord>,
    libraries_model: Rc<VecModel<SidebarLib>>,
    timeline_years_model: Rc<VecModel<TimelineYearJump>>,
    breadcrumb_model: Rc<VecModel<BreadcrumbSegment>>,
    forward_stack: Vec<String>,
    last_watched_paths: Vec<String>,
    favorites: Rc<RefCell<HashSet<String>>>,
    view_seq: u64,
    selection_fav_seq: u64,
    folder_scroll_history: HashMap<String, grid_model::ScrollRestoreTarget>,
    pending_restore_scroll: Option<grid_model::ScrollRestoreTarget>,
    pending_viewer_reopen: Option<(usize, String)>,
    ctx_target: Option<(usize, MediaEntry)>,
    folder_ctx_target: Option<FolderCtxTarget>,
    cover_modal_folder: Option<String>,
    cover_entries: Vec<MediaEntry>,
    cover_model: Rc<VecModel<CoverCandidate>>,
    cover_slot_keys: Vec<u128>,
    cover_keys: HashSet<u128>,
    rename_target: Option<RenameTarget>,
    trash_target: Option<TrashTarget>,
    pending_watcher_full: bool,
    pending_watcher_paths: Vec<String>,
    pending_view_reload: bool,
    pending_dim_reload: bool,
}

impl NavState {
    pub fn new(
        query: ViewQuery,
        sort_preset: usize,
        grid_preset: GridPreset,
        grid_layout: GridLayout,
        favorites: Rc<RefCell<HashSet<String>>>,
        cover_model: Rc<VecModel<CoverCandidate>>,
        libraries_model: Rc<VecModel<SidebarLib>>,
        timeline_years_model: Rc<VecModel<TimelineYearJump>>,
        breadcrumb_model: Rc<VecModel<BreadcrumbSegment>>,
    ) -> Self {
        Self {
            query,
            sort_preset,
            grid_preset,
            grid_layout,
            last_viewport_w: 1040.0,
            layout_initialized: false,
            libraries: Vec::new(),
            libraries_model,
            timeline_years_model,
            breadcrumb_model,
            forward_stack: Vec::new(),
            last_watched_paths: Vec::new(),
            favorites,
            view_seq: 0,
            selection_fav_seq: 0,
            folder_scroll_history: HashMap::new(),
            pending_restore_scroll: None,
            pending_viewer_reopen: None,
            ctx_target: None,
            folder_ctx_target: None,
            cover_modal_folder: None,
            cover_entries: Vec::new(),
            cover_model,
            cover_slot_keys: Vec::new(),
            cover_keys: HashSet::new(),
            rename_target: None,
            trash_target: None,
            pending_watcher_full: false,
            pending_watcher_paths: Vec::new(),
            pending_view_reload: false,
            pending_dim_reload: false,
        }
    }
}

#[derive(Default)]
pub struct UiTimers {
    pub search: Timer,
    pub resize: Timer,
    pub vol_save: Timer,
    pub toast: Timer,
    pub gallery_toast: Timer,
    pub hud_hide: Timer,
    pub zoom_anim: Timer,
    pub dim_reload: Timer,
}

pub struct AppController {
    pub ui: Weak<AppWindow>,
    pub rt: tokio::runtime::Handle,
    pub db: Arc<DbState>,
    pub thumbs: Arc<ThumbEngine>,
    pub watcher: Arc<WatcherState>,
    pub gpu_viewer: Arc<GpuViewerEngine>,
    pub mpv: Arc<MpvPlayer>,
    pub grid: Rc<VirtualGridModel>,
    pub nav: RefCell<NavState>,
    pub viewer: RefCell<ViewerState>,
    pub viewer_open_flag: Arc<AtomicBool>,
    pub dim_worker_running: Arc<AtomicBool>,
    pub gif_timer: Timer,
    pub timers: UiTimers,
    pub render_pending: Cell<bool>,
}
