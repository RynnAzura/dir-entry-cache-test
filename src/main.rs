#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

mod app;
mod cache;
mod db;
mod fs_ops;
mod gpu_viewer;
mod media_decode;
mod metadata;
mod mpv_player;
mod path_utils;
mod scanner;
mod thumbs;
mod video_probe;
mod watcher;
mod win_shell;

slint::include_modules!();

use app::helpers::{
    app_data_dir, apply_dark_titlebar, clamp_window_rect_to_work_area, detect_default_user_dir,
    extract_parent_hwnd,
};
use app::{
    AppController, GridInitConfig, GridLayout, GridPreset, GridUiHooks, NavState, SORT_PRESETS,
    UiTimers, ViewerState, VirtualGridModel, register_callbacks, set_app_ctrl,
};
use db::{DbState, VIRTUAL_ROOT, ViewMode, ViewQuery};
use gpu_viewer::GpuViewerEngine;
use mpv_player::MpvPlayer;
use slint::{
    ComponentHandle, GraphicsAPI, Image, ModelRc, RenderingState, SharedString, Timer, VecModel,
};
use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use thumbs::ThumbEngine;
use watcher::WatcherState;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;

    let data_dir = app_data_dir();
    let db = DbState::init(&data_dir)?;
    let thumbs = ThumbEngine::init(data_dir.join("cache").join("thumbs"))?;
    let watcher = Arc::new(WatcherState::default());
    let gpu_viewer = Arc::new(GpuViewerEngine::default());
    let mpv = Arc::new(MpvPlayer::default());

    let saved_settings = db.get_all_settings().unwrap_or_default();
    let saved_sort_preset = saved_settings
        .get("sort_preset")
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&i| i < SORT_PRESETS.len())
        .unwrap_or(0);
    let saved_thumb_quality = saved_settings
        .get("thumb_quality")
        .and_then(|v| v.parse::<u32>().ok())
        .map(|q| q.clamp(300, 600))
        .unwrap_or(400);
    let saved_grid_preset = saved_settings
        .get("grid_preset")
        .map(|v| GridPreset::parse(v))
        .unwrap_or(GridPreset::Normal);
    let saved_grid_layout = saved_settings
        .get("grid_layout")
        .map(|v| GridLayout::parse(v))
        .unwrap_or(GridLayout::Justified);
    let saved_sidebar_collapsed = saved_settings
        .get("sidebar_collapsed")
        .map(|v| v == "true")
        .unwrap_or(false);
    let saved_mpv_volume = saved_settings
        .get("mpv_volume")
        .and_then(|v| v.parse::<i32>().ok())
        .map(|v| v.clamp(0, 100))
        .unwrap_or(100);
    let saved_mpv_muted = saved_settings
        .get("mpv_muted")
        .map(|v| v == "true")
        .unwrap_or(false);
    let saved_mpv_loop = saved_settings
        .get("mpv_loop")
        .map(|v| v == "true")
        .unwrap_or(false);
    let saved_filmstrip_open = saved_settings
        .get("viewer_filmstrip_open")
        .map(|v| v != "false")
        .unwrap_or(true);
    let saved_win_w = saved_settings
        .get("window_width")
        .and_then(|v| v.parse::<u32>().ok())
        .filter(|&w| (820..=7680).contains(&w));
    let saved_win_h = saved_settings
        .get("window_height")
        .and_then(|v| v.parse::<u32>().ok())
        .filter(|&h| (580..=4320).contains(&h));
    let saved_win_x = saved_settings
        .get("window_x")
        .and_then(|v| v.parse::<i32>().ok())
        .filter(|&x| (-10_000..=10_000).contains(&x));
    let saved_win_y = saved_settings
        .get("window_y")
        .and_then(|v| v.parse::<i32>().ok())
        .filter(|&y| (-10_000..=10_000).contains(&y));
    let saved_win_maximized = saved_settings
        .get("window_maximized")
        .map(|v| v == "true")
        .unwrap_or(false);

    let (init_sort_crit, init_sort_ord, init_sort_label) = SORT_PRESETS[saved_sort_preset];
    let initial_query = ViewQuery {
        view_mode: ViewMode::All,
        current_path: VIRTUAL_ROOT.to_string(),
        search_query: String::new(),
        sort_criteria: init_sort_crit,
        sort_order: init_sort_ord,
    };

    let app = AppWindow::new()?;
    app.set_app_version(env!("CARGO_PKG_VERSION").into());
    app.set_default_pictures_path(detect_default_user_dir("Pictures").into());
    app.set_default_videos_path(detect_default_user_dir("Videos").into());
    app.set_sort_label(SharedString::from(init_sort_label));
    app.set_thumb_quality(saved_thumb_quality as i32);
    app.set_grid_preset(SharedString::from(saved_grid_preset.as_str()));
    app.set_grid_layout(SharedString::from(saved_grid_layout.as_str()));
    app.set_sidebar_collapsed(saved_sidebar_collapsed);
    app.set_mpv_volume(saved_mpv_volume);
    app.set_mpv_muted(saved_mpv_muted);
    app.set_mpv_loop(saved_mpv_loop);
    app.set_viewer_filmstrip_open(saved_filmstrip_open);

    let ui_notifier = app.as_weak();
    let gpu_notifier = gpu_viewer.clone();
    let mpv_notifier = mpv.clone();
    app.window()
        .set_rendering_notifier(move |state, graphics_api| match state {
            RenderingState::RenderingSetup => {
                if let GraphicsAPI::NativeOpenGL { get_proc_address } = graphics_api {
                    gpu_notifier.attach_opengl(get_proc_address);
                    mpv_notifier.attach_opengl(get_proc_address);
                }
            }
            RenderingState::BeforeRendering => {
                if let GraphicsAPI::NativeOpenGL { get_proc_address } = graphics_api {
                    let img_frame = gpu_notifier.on_before_rendering();
                    let vid_frame = mpv_notifier.on_before_rendering(get_proc_address);
                    if let Some(ui) = ui_notifier.upgrade()
                        && ui.get_viewer_open()
                    {
                        if ui.get_viewer_is_video() {
                            if let Some((_, img)) = vid_frame {
                                ui.set_viewer_image(img);
                            }
                        } else if let Some(img) = img_frame {
                            ui.set_viewer_image(img);
                        }
                    }
                }
            }
            RenderingState::AfterRendering => {
                mpv_notifier.on_after_rendering();
            }
            RenderingState::RenderingTeardown => {
                if let Some(ui) = ui_notifier.upgrade() {
                    ui.set_viewer_image(Image::default());
                }
                gpu_notifier.detach_opengl();
                mpv_notifier.detach_opengl();
            }
            _ => {}
        })?;

    let favorites = Rc::new(RefCell::new(HashSet::new()));
    let grid = VirtualGridModel::new(
        GridInitConfig {
            query: initial_query.clone(),
            thumb_size: saved_thumb_quality,
            justified: saved_grid_layout.is_justified(),
            target_row_h: saved_grid_preset.target_row_h(),
        },
        favorites.clone(),
        rt.handle().clone(),
        db.clone(),
        thumbs.clone(),
    );
    app.set_gallery_rows(ModelRc::from(grid.clone()));

    let initial_viewer = ViewerState::new(
        saved_mpv_volume,
        saved_mpv_muted,
        saved_mpv_loop,
        saved_filmstrip_open,
    );
    app.set_viewer_filmstrip(ModelRc::from(initial_viewer.filmstrip_model.clone()));
    app.set_mpv_track_options(ModelRc::from(initial_viewer.track_options_model.clone()));

    let cover_model = Rc::new(VecModel::default());
    app.set_cover_candidates(ModelRc::from(cover_model.clone()));

    let libraries_model = Rc::new(VecModel::default());
    app.set_libraries(ModelRc::from(libraries_model.clone()));

    let timeline_years_model = Rc::new(VecModel::default());
    app.set_timeline_years(ModelRc::from(timeline_years_model.clone()));

    let breadcrumb_model = Rc::new(VecModel::default());
    app.set_breadcrumb_segments(ModelRc::from(breadcrumb_model.clone()));

    let thumbs_shutdown = thumbs.clone();
    let db_close = db.clone();
    let db_exit = db.clone();
    let ctrl = Rc::new(AppController {
        ui: app.as_weak(),
        rt: rt.handle().clone(),
        db,
        thumbs,
        watcher,
        gpu_viewer,
        mpv: mpv.clone(),
        grid,
        nav: RefCell::new(NavState::new(
            initial_query,
            saved_sort_preset,
            saved_grid_preset,
            saved_grid_layout,
            favorites,
            cover_model,
            libraries_model,
            timeline_years_model,
            breadcrumb_model,
        )),
        viewer: RefCell::new(initial_viewer),
        viewer_open_flag: Arc::new(AtomicBool::new(false)),
        dim_worker_running: Arc::new(AtomicBool::new(false)),
        gif_timer: Timer::default(),
        timers: UiTimers::default(),
        render_pending: Cell::new(false),
    });

    set_app_ctrl(&ctrl);
    {
        let weak_page = Rc::downgrade(&ctrl);
        let weak_thumb = Rc::downgrade(&ctrl);
        let weak_settled = Rc::downgrade(&ctrl);
        ctrl.grid.set_hooks(GridUiHooks {
            on_page_loaded: Rc::new(move || {
                if let Some(c) = weak_page.upgrade() {
                    c.on_grid_page_ready();
                }
            }),
            on_thumb_loaded: Rc::new(move |key, img| {
                if let Some(c) = weak_thumb.upgrade() {
                    c.on_grid_thumb_ready(key, img);
                }
            }),
            on_scroll_settled: Rc::new(move || {
                if let Some(c) = weak_settled.upgrade() {
                    c.on_grid_scroll_settled();
                }
            }),
        });
    }
    register_callbacks(&app, &ctrl);

    ctrl.boot();
    rt.spawn_blocking(mpv_player::preload_libmpv);
    app.show()?;
    if let Some(hwnd) = extract_parent_hwnd(&app) {
        apply_dark_titlebar(hwnd);
    }
    app.invoke_focus_root();

    let weak_startup = app.as_weak();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = weak_startup.upgrade() {
            let win = ui.window();
            if saved_win_maximized {
                win.set_maximized(true);
            } else if saved_win_w.is_some()
                || saved_win_h.is_some()
                || saved_win_x.is_some()
                || saved_win_y.is_some()
            {
                let sf = win.scale_factor().max(1.0);
                let target_w = saved_win_w.unwrap_or_else(|| (1280.0 * sf).round() as u32);
                let target_h = saved_win_h.unwrap_or_else(|| (800.0 * sf).round() as u32);
                let (clamped_pos, cw, ch) = clamp_window_rect_to_work_area(
                    saved_win_x,
                    saved_win_y,
                    target_w,
                    target_h,
                    sf,
                );
                win.set_size(slint::PhysicalSize::new(cw, ch));
                if let Some((cx, cy)) = clamped_pos {
                    win.set_position(slint::PhysicalPosition::new(cx, cy));
                }
            }
            if let Some(hwnd) = extract_parent_hwnd(&ui) {
                apply_dark_titlebar(hwnd);
            }
        }
    });
    app::run_on_ui(|c| c.warmup_mpv_in_background());

    let mpv_close = mpv.clone();
    let close_ui_weak = app.as_weak();
    app.window().on_close_requested(move || {
        if let Some(ui) = close_ui_weak.upgrade() {
            if !ui.get_viewer_fullscreen() {
                let win = ui.window();
                let maximized_or_fs = win.is_maximized() || win.is_fullscreen();
                let mut batch: Vec<(&'static str, String)> = Vec::with_capacity(5);
                batch.push((
                    "window_maximized",
                    if maximized_or_fs { "true" } else { "false" }.to_string(),
                ));
                if !maximized_or_fs && !win.is_minimized() {
                    let sz = win.size();
                    if sz.width >= 820 && sz.height >= 580 {
                        batch.push(("window_width", sz.width.to_string()));
                        batch.push(("window_height", sz.height.to_string()));
                    }
                    let pos = win.position();
                    if (-10_000..=10_000).contains(&pos.x) && (-10_000..=10_000).contains(&pos.y) {
                        batch.push(("window_x", pos.x.to_string()));
                        batch.push(("window_y", pos.y.to_string()));
                    }
                }
                let _ = db_close.set_settings_batch(&batch);
            }
            // Soltar la textura prestada antes de que RenderingTeardown libere los FBOs OpenGL.
            ui.set_viewer_image(Image::default());
        }
        // Detener reproducción sin destruir todavía `ctx`: `RenderingTeardown` liberará primero
        // `mpv_render_context` con OpenGL activo y `mpv.shutdown()` destruirá `ctx` tras `app.run()`.
        mpv_close.hide_and_stop();
        slint::CloseRequestResponse::HideWindow
    });

    let run_res = app.run();

    mpv.shutdown();
    thumbs_shutdown.shutdown();
    win_shell::shutdown();
    db_exit.shutdown();

    run_res?;
    Ok(())
}
