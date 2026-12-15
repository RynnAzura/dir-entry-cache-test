use crate::db::{AppMeta, MediaProbeUpdate, VIRTUAL_ROOT, ViewMode, ViewQuery};
use crate::scanner::probe_media_fast;
use crate::watcher::FsChangedPayload;
use crate::{CoverCandidate, SidebarLib, TimelineYearJump};
use slint::{Image, Model, SharedString};
use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use super::grid_model::{LayoutUpdate, ScrollRestoreTarget, SelectedFavStatus};
use super::helpers::format_bytes;
use super::{
    AppController, DIM_INDEXER_SCROLL_COOLDOWN_MS, NavState, TILE_GAP, run_on_ui, with_ui_ctrl,
};
impl AppController {
    pub fn on_grid_page_ready(&self) {
        if self.viewer.borrow().open {
            self.refresh_filmstrip();
            self.trigger_viewer_prefetch();
        }
        if self.grid.selected_count() > 0 {
            self.sync_selection_ui();
        }
    }

    pub fn on_grid_thumb_ready(&self, key: u128, img: &Image) {
        self.update_filmstrip_thumb(key, img);
        self.update_cover_thumb(key, img);
    }

    pub fn on_grid_scroll_settled(&self) {
        if self.nav.borrow().pending_dim_reload {
            self.schedule_deferred_dim_reload(DIM_INDEXER_SCROLL_COOLDOWN_MS + 25);
        }
    }

    fn schedule_deferred_dim_reload(&self, delay_ms: u64) {
        self.timers.dim_reload.start(
            slint::TimerMode::SingleShot,
            Duration::from_millis(delay_ms),
            move || {
                with_ui_ctrl(|ctrl| ctrl.try_flush_deferred_dim_reload());
            },
        );
    }

    fn request_dim_view_reload(&self, include_video: bool) {
        let should_reload = {
            let nav = self.nav.borrow();
            nav.grid_layout.is_justified()
                || nav.query.view_mode == ViewMode::Timeline
                || (include_video && nav.query.view_mode == ViewMode::Video)
        };
        if !should_reload || self.grid.selected_count() > 0 {
            return;
        }
        if self.viewer.borrow().open {
            if include_video {
                self.nav.borrow_mut().pending_view_reload = true;
            }
            return;
        }
        if self
            .grid
            .is_scrolling_or_cooling(DIM_INDEXER_SCROLL_COOLDOWN_MS)
            || self.thumbs.pending_visible_count() > 0
        {
            self.nav.borrow_mut().pending_dim_reload = true;
            if !self.grid.activity_tracker().is_scrolling_active() {
                self.schedule_deferred_dim_reload(DIM_INDEXER_SCROLL_COOLDOWN_MS + 25);
            }
            return;
        }
        self.nav.borrow_mut().pending_dim_reload = false;
        self.reload_current_view(true);
    }

    fn try_flush_deferred_dim_reload(&self) {
        if !self.nav.borrow().pending_dim_reload {
            return;
        }
        if self.viewer.borrow().open {
            let mut nav = self.nav.borrow_mut();
            nav.pending_dim_reload = false;
            nav.pending_view_reload = true;
            return;
        }
        if self.grid.selected_count() > 0 {
            self.nav.borrow_mut().pending_dim_reload = false;
            return;
        }
        if self.grid.activity_tracker().is_scrolling_active() {
            return;
        }
        if self
            .grid
            .is_scrolling_or_cooling(DIM_INDEXER_SCROLL_COOLDOWN_MS)
            || self.thumbs.pending_visible_count() > 0
        {
            self.schedule_deferred_dim_reload(200);
            return;
        }
        let should_reload = {
            let mut nav = self.nav.borrow_mut();
            nav.pending_dim_reload = false;
            nav.grid_layout.is_justified()
                || nav.query.view_mode == ViewMode::Timeline
                || nav.query.view_mode == ViewMode::Video
        };
        if should_reload {
            self.reload_current_view(true);
        }
    }
    pub(super) fn save_setting_bg(&self, key: &'static str, value: String) {
        let db = self.db.clone();
        self.rt.spawn_blocking(move || {
            let _ = db.set_setting(key, &value);
        });
    }

    pub(super) fn apply_selection_ui(&self, count: usize, fav_status: SelectedFavStatus) {
        let seq = {
            let mut nav = self.nav.borrow_mut();
            nav.selection_fav_seq = nav.selection_fav_seq.wrapping_add(1);
            nav.selection_fav_seq
        };
        match fav_status {
            SelectedFavStatus::Known(all_fav) => {
                if let Some(ui) = self.ui.upgrade() {
                    ui.set_selected_count(count as i32);
                    ui.set_selected_all_fav(all_fav);
                }
            }
            SelectedFavStatus::NeedsDbCheck(uncached) => {
                if let Some(ui) = self.ui.upgrade() {
                    ui.set_selected_count(count as i32);
                    ui.set_selected_all_fav(false);
                }
                let db = self.db.clone();
                self.rt.spawn(async move {
                    let all_fav = tokio::task::spawn_blocking(move || {
                        db.are_all_rowids_favorites(&uncached).unwrap_or(false)
                    })
                    .await
                    .unwrap_or(false);
                    run_on_ui(move |ctrl| {
                        if ctrl.nav.borrow().selection_fav_seq == seq
                            && ctrl.grid.selected_count() > 0
                            && let Some(ui) = ctrl.ui.upgrade()
                        {
                            ui.set_selected_all_fav(all_fav);
                        }
                    });
                });
            }
        }
    }

    pub(super) fn sync_selection_ui(&self) {
        let count = self.grid.selected_count();
        let fav_status = if count > 0 {
            self.grid.selected_all_fav_status()
        } else {
            SelectedFavStatus::Known(false)
        };
        self.apply_selection_ui(count, fav_status);
    }

    pub(super) fn clear_selection(&self) {
        {
            let mut nav = self.nav.borrow_mut();
            nav.selection_fav_seq = nav.selection_fav_seq.wrapping_add(1);
        }
        self.grid.clear_selection();
        if let Some(ui) = self.ui.upgrade() {
            ui.set_selected_count(0);
            ui.set_selected_all_fav(false);
        }
    }

    pub(super) fn clear_cover_candidates(&self) {
        let model = {
            let mut nav = self.nav.borrow_mut();
            nav.cover_entries.clear();
            nav.cover_keys.clear();
            nav.cover_slot_keys.clear();
            nav.cover_model.clone()
        };
        model.set_vec(Vec::new());
    }

    pub(super) fn refresh_cover_candidates_ui(&self) {
        let entries = self.nav.borrow().cover_entries.clone();
        if entries.is_empty() {
            let model = {
                let mut nav = self.nav.borrow_mut();
                nav.cover_keys.clear();
                nav.cover_slot_keys.clear();
                nav.cover_model.clone()
            };
            model.set_vec(Vec::new());
            return;
        }

        let mut items = Vec::with_capacity(entries.len());
        let mut slot_keys = Vec::with_capacity(entries.len());
        let mut keys = HashSet::with_capacity(entries.len());

        let resolved = self.grid.lookup_or_request_extra_thumbs(&entries);
        for (entry, (img_opt, key)) in entries.iter().zip(resolved) {
            keys.insert(key);
            slot_keys.push(key);
            let (has_thumb, thumb) = match img_opt {
                Some(img) => (true, img),
                None => (false, Image::default()),
            };
            items.push(CoverCandidate {
                path: SharedString::from(entry.path.as_str()),
                has_thumb,
                thumb,
            });
        }

        let model = {
            let mut nav = self.nav.borrow_mut();
            nav.cover_keys = keys;
            nav.cover_slot_keys = slot_keys;
            nav.cover_model.clone()
        };
        model.set_vec(items);
    }

    pub(super) fn update_cover_thumb(&self, key: u128, img: &Image) {
        let (model, slots) = {
            let nav = self.nav.borrow();
            if !nav.cover_keys.contains(&key) {
                return;
            }
            let slots: Vec<usize> = nav
                .cover_slot_keys
                .iter()
                .enumerate()
                .filter_map(|(i, &k)| (k == key).then_some(i))
                .collect();
            (nav.cover_model.clone(), slots)
        };
        for i in slots {
            if let Some(mut item) = model.row_data(i) {
                item.has_thumb = true;
                item.thumb = img.clone();
                model.set_row_data(i, item);
            }
        }
    }

    pub(super) fn update_timeline_years_model(&self, next: Vec<TimelineYearJump>) {
        let model = self.nav.borrow().timeline_years_model.clone();
        if model.row_count() == next.len() {
            for (i, item) in next.into_iter().enumerate() {
                let changed = model.row_data(i).is_none_or(|prev| {
                    prev.active != item.active
                        || prev.row_index != item.row_index
                        || prev.year != item.year
                        || (prev.y_offset - item.y_offset).abs() > 0.5
                });
                if changed {
                    model.set_row_data(i, item);
                }
            }
        } else {
            model.set_vec(next);
        }
    }

    fn apply_scroll_target_now(&self, target: ScrollRestoreTarget) {
        self.grid.begin_programmatic_scroll();
        let actual_y = if let Some(ui) = self.ui.upgrade() {
            if let Some(row_idx) = target.row_idx {
                ui.invoke_scroll_to_row(row_idx as i32);
            } else {
                ui.set_list_scroll_y(target.y);
            }
            ui.get_list_scroll_y()
        } else {
            target.y
        };
        let years = if let Some(row_idx) = target.row_idx {
            self.grid.end_programmatic_scroll_at_row(row_idx, actual_y)
        } else {
            self.grid.end_programmatic_scroll(actual_y)
        };
        self.update_timeline_years_model(years);
    }

    pub(super) fn apply_restored_scroll(&self, target: ScrollRestoreTarget) {
        let seq = self.nav.borrow().view_seq;
        self.apply_scroll_target_now(target);
        run_on_ui(move |ctrl| {
            if ctrl.nav.borrow().view_seq == seq {
                ctrl.apply_scroll_target_now(target);
                ctrl.grid.settle_visible_rows();
            }
        });
    }

    fn maybe_start_dim_indexer(&self, initial_delay_ms: u64) {
        if self
            .dim_worker_running
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }

        let db = self.db.clone();
        let viewer_open = self.viewer_open_flag.clone();
        let running = self.dim_worker_running.clone();
        let activity = self.grid.activity_tracker();
        let thumbs = self.thumbs.clone();

        self.rt.spawn(async move {
            struct RunGuard(Arc<AtomicBool>);
            impl Drop for RunGuard {
                fn drop(&mut self) {
                    self.0.store(false, Ordering::Release);
                }
            }
            let _guard = RunGuard(running);

            if initial_delay_ms > 0 {
                tokio::time::sleep(Duration::from_millis(initial_delay_ms)).await;
            }

            let mut total_probed = 0usize;
            let mut since_refresh = 0usize;
            let mut pending_milestone_refresh = false;
            let mut consecutive_failures = 0u8;

            loop {
                while activity.should_pause_bg_indexer(
                    viewer_open.load(Ordering::Relaxed),
                    thumbs.pending_visible_count(),
                    DIM_INDEXER_SCROLL_COOLDOWN_MS,
                ) {
                    tokio::time::sleep(Duration::from_millis(120)).await;
                }

                if pending_milestone_refresh {
                    pending_milestone_refresh = false;
                    run_on_ui(|ctrl| ctrl.request_dim_view_reload(false));
                }

                let db_q = db.clone();
                let batch = match tokio::task::spawn_blocking(move || {
                    db_q.fetch_unprobed_media(64)
                })
                .await
                {
                    Ok(Ok(b)) if !b.is_empty() => b,
                    _ => break,
                };

                let count_so_far = total_probed;
                run_on_ui(move |ctrl| {
                    if let Some(ui) = ctrl.ui.upgrade() {
                        ui.set_bg_task_text(
                            format!("Indexando metadatos · {count_so_far}...").into(),
                        );
                    }
                });

                let workers = 4usize.min(batch.len().max(1));
                let chunk_size = batch.len().div_ceil(workers);
                let yielded_for_ui = Arc::new(AtomicBool::new(false));
                let mut handles = Vec::with_capacity(workers);
                let mut iter = batch.into_iter();
                while let Some(first) = iter.next() {
                    let mut chunk = Vec::with_capacity(chunk_size);
                    chunk.push(first);
                    for _ in 1..chunk_size {
                        if let Some(item) = iter.next() {
                            chunk.push(item);
                        } else {
                            break;
                        }
                    }
                    let act_w = activity.clone();
                    let vo_w = viewer_open.clone();
                    let th_w = thumbs.clone();
                    let yielded_w = yielded_for_ui.clone();
                    handles.push(tokio::task::spawn_blocking(move || {
                        let mut part = Vec::with_capacity(chunk.len());
                        for (p, mime, mtype) in chunk {
                            if act_w.should_pause_bg_indexer(
                                vo_w.load(Ordering::Relaxed),
                                th_w.pending_visible_count(),
                                DIM_INDEXER_SCROLL_COOLDOWN_MS,
                            ) {
                                yielded_w.store(true, Ordering::Release);
                                break;
                            }
                            let pr = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                probe_media_fast(Path::new(&p), &mime, &mtype)
                            }))
                            .unwrap_or_else(|_| crate::scanner::FastProbeResult {
                                width: -1,
                                height: -1,
                                duration_ms: if mtype == "video" { -1 } else { 0 },
                                date_taken: None,
                                year_month: None,
                                transient_error: false,
                            });
                            if pr.transient_error {
                                continue;
                            }
                            part.push(MediaProbeUpdate {
                                path: p,
                                width: pr.width,
                                height: pr.height,
                                duration_ms: pr.duration_ms,
                                date_taken: pr.date_taken,
                                year_month: pr.year_month,
                            });
                        }
                        part
                    }));
                }

                let mut updates = Vec::new();
                for h in handles {
                    if let Ok(part) = h.await {
                        updates.extend(part);
                    }
                }

                if updates.is_empty() {
                    if yielded_for_ui.load(Ordering::Acquire) {
                        continue;
                    }
                    break;
                }

                let db_w = db.clone();
                let write_res =
                    tokio::task::spawn_blocking(move || db_w.update_media_probe_batch(&updates))
                        .await;

                match write_res {
                    Ok(Ok(updated)) if updated > 0 => {
                        consecutive_failures = 0;
                        total_probed += updated;
                        since_refresh += updated;
                    }
                    _ => {
                        consecutive_failures = consecutive_failures.saturating_add(1);
                        if consecutive_failures >= 3 {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(500)).await;
                        continue;
                    }
                }

                if since_refresh >= 1500 {
                    since_refresh = 0;
                    pending_milestone_refresh = true;
                }
                if pending_milestone_refresh
                    && !activity.should_pause_bg_indexer(
                        viewer_open.load(Ordering::Relaxed),
                        thumbs.pending_visible_count(),
                        DIM_INDEXER_SCROLL_COOLDOWN_MS,
                    )
                {
                    pending_milestone_refresh = false;
                    run_on_ui(|ctrl| ctrl.request_dim_view_reload(false));
                }

                tokio::time::sleep(Duration::from_millis(20)).await;
            }

            let had_updates = total_probed > 0;
            run_on_ui(move |ctrl| {
                if let Some(ui) = ctrl.ui.upgrade() {
                    ui.set_bg_task_text(SharedString::default());
                }
                if had_updates {
                    ctrl.request_dim_view_reload(true);
                }
            });
        });
    }

    fn compute_breadcrumb(nav: &NavState) -> (String, Vec<crate::BreadcrumbSegment>, bool) {
        let q = &nav.query;
        let single = |label: String| {
            vec![crate::BreadcrumbSegment {
                label: SharedString::from(label.as_str()),
                path: SharedString::default(),
                clickable: false,
            }]
        };
        if !q.search_query.trim().is_empty() {
            let label = format!("Resultados para \"{}\"", q.search_query.trim());
            return (label.clone(), single(label), false);
        }
        match q.view_mode {
            ViewMode::Timeline => ("Línea de tiempo".into(), single("Línea de tiempo".into()), false),
            ViewMode::All => ("Todo".into(), single("Todo".into()), false),
            ViewMode::Recent => ("Recientes".into(), single("Recientes".into()), false),
            ViewMode::Favs => ("Favoritos".into(), single("Favoritos".into()), false),
            ViewMode::Image => ("Imágenes".into(), single("Imágenes".into()), false),
            ViewMode::Video => ("Videos".into(), single("Videos".into()), false),
            ViewMode::Gif => ("GIFs".into(), single("GIFs".into()), false),
            ViewMode::Folders => {
                if q.current_path == VIRTUAL_ROOT {
                    return (
                        "Carpetas y Álbumes".into(),
                        single("Carpetas y Álbumes".into()),
                        false,
                    );
                }
                let mut parts = q.current_path.split('/');
                let root_part = parts.next().unwrap_or("");
                let lib_name = root_part
                    .strip_prefix("lib:")
                    .and_then(|s| s.parse::<i64>().ok())
                    .and_then(|id| nav.libraries.iter().find(|l| l.id == id))
                    .map(|l| l.name.clone())
                    .unwrap_or_else(|| root_part.to_string());

                let mut trail = vec![lib_name.clone()];
                let mut segments = vec![crate::BreadcrumbSegment {
                    label: SharedString::from("Carpetas"),
                    path: SharedString::from(VIRTUAL_ROOT),
                    clickable: true,
                }];

                let mut acc_path = root_part.to_string();
                let rest: Vec<&str> = parts.filter(|s| !s.is_empty()).collect();
                segments.push(crate::BreadcrumbSegment {
                    label: SharedString::from(lib_name.as_str()),
                    path: SharedString::from(acc_path.as_str()),
                    clickable: !rest.is_empty(),
                });
                for (i, seg) in rest.iter().enumerate() {
                    trail.push((*seg).to_string());
                    acc_path.push('/');
                    acc_path.push_str(seg);
                    segments.push(crate::BreadcrumbSegment {
                        label: SharedString::from(*seg),
                        path: SharedString::from(acc_path.as_str()),
                        clickable: i + 1 < rest.len(),
                    });
                }
                (trail.join(" / "), segments, true)
            }
        }
    }

    pub(super) fn recalc_grid_layout(&self, viewport_w: f32) {
        let (preset, justified) = {
            let mut nav = self.nav.borrow_mut();
            nav.last_viewport_w = viewport_w;
            nav.layout_initialized = true;
            (nav.grid_preset, nav.grid_layout.is_justified())
        };
        let target_w = preset.target_col_w();
        let target_row_h = preset.target_row_h();
        let usable = (viewport_w - 50.0).max(200.0);
        let cols = ((usable + TILE_GAP) / target_w).floor().max(1.0) as usize;
        let exact_w = ((usable - (cols.saturating_sub(1) as f32 * TILE_GAP)) / cols as f32)
            .clamp(130.0, 320.0);
        let exact_h = (exact_w * 0.74).round();

        let cur_scroll_y = self
            .ui
            .upgrade()
            .map(|ui| ui.get_list_scroll_y())
            .unwrap_or(0.0);

        if let Some((restored, years)) = self.grid.update_layout(LayoutUpdate {
            cols,
            card_w: exact_w,
            card_h: exact_h,
            usable_w: usable,
            justified,
            target_row_h,
            target_col_w: target_w,
            cur_scroll_y,
        }) {
            if let Some(ui) = self.ui.upgrade() {
                ui.set_card_w(exact_w);
                ui.set_card_h(exact_h);
            }
            self.update_timeline_years_model(years);
            if let Some(target) = restored {
                self.apply_restored_scroll(target);
            }
        }
    }

    pub(super) fn apply_meta(&self, meta: AppMeta) {
        let mut normalized_paths: Vec<String> =
            meta.libraries.iter().map(|l| l.path.clone()).collect();
        normalized_paths.sort();
        normalized_paths.dedup();

        let sidebar_libs: Vec<SidebarLib> = meta
            .libraries
            .iter()
            .map(|l| SidebarLib {
                id: l.id as i32,
                name: SharedString::from(l.name.as_str()),
                path: SharedString::from(l.path.as_str()),
            })
            .collect();

        let (should_update_watcher, libs_model) = {
            let mut nav = self.nav.borrow_mut();
            nav.libraries = meta.libraries;
            *nav.favorites.borrow_mut() = meta.favorites;
            let changed = if nav.last_watched_paths != normalized_paths {
                nav.last_watched_paths = normalized_paths.clone();
                true
            } else {
                false
            };
            (changed, nav.libraries_model.clone())
        };

        let has_libs = !sidebar_libs.is_empty();
        let libs_same = libs_model.row_count() == sidebar_libs.len()
            && sidebar_libs.iter().enumerate().all(|(i, item)| {
                libs_model.row_data(i).is_some_and(|prev| {
                    prev.id == item.id && prev.name == item.name && prev.path == item.path
                })
            });
        if !libs_same {
            libs_model.set_vec(sidebar_libs);
        }

        if let Some(ui) = self.ui.upgrade() {
            ui.set_has_libraries(has_libs);
        }

        if should_update_watcher {
            let watcher = self.watcher.clone();
            self.rt.spawn_blocking(move || {
                let _ = watcher.watch_directories(normalized_paths, |payload| {
                    run_on_ui(move |ctrl| {
                        ctrl.sync_from_watcher(payload);
                    });
                });
            });
        }
    }

    fn compute_empty_state(query: &ViewQuery) -> (&'static str, &'static str, String, bool) {
        let term = query.search_query.trim();
        if !term.is_empty() {
            return (
                "search",
                "Sin resultados",
                format!("No se encontraron archivos ni carpetas que coincidan con \"{term}\"."),
                true,
            );
        }
        match query.view_mode {
            ViewMode::Favs => (
                "favs",
                "Sin favoritos todavía",
                "Marca tus fotos o videos con el corazón para verlos aquí.".to_string(),
                false,
            ),
            ViewMode::Video => (
                "video",
                "No hay videos",
                "No se encontraron videos indexados en tus bibliotecas.".to_string(),
                false,
            ),
            ViewMode::Gif => (
                "gif",
                "No hay GIFs",
                "No se encontraron archivos GIF indexados en tus bibliotecas.".to_string(),
                false,
            ),
            ViewMode::Image => (
                "image",
                "No hay imágenes",
                "No se encontraron imágenes indexadas en tus bibliotecas.".to_string(),
                false,
            ),
            ViewMode::Folders => (
                "folder",
                "Carpeta vacía",
                "Esta carpeta no contiene archivos multimedia ni subcarpetas compatibles."
                    .to_string(),
                false,
            ),
            ViewMode::All | ViewMode::Timeline | ViewMode::Recent => (
                "library",
                "Biblioteca vacía",
                "No se encontraron archivos multimedia compatibles en las carpetas añadidas."
                    .to_string(),
                false,
            ),
        }
    }

    pub(super) fn reload_current_view(&self, preserve_scroll: bool) {
        let (query, seq, breadcrumb, bc_segments, bc_model, has_back, has_forward, active_key, explicit_scroll) = {
            let mut nav = self.nav.borrow_mut();
            nav.view_seq = nav.view_seq.wrapping_add(1);
            nav.pending_dim_reload = false;
            let explicit_target = nav.pending_restore_scroll.take();
            let (bc, segs, back) = Self::compute_breadcrumb(&nav);
            let fwd = !nav.forward_stack.is_empty()
                && nav.query.view_mode == ViewMode::Folders
                && nav.query.search_query.trim().is_empty();
            let active = if nav.query.view_mode == ViewMode::Folders
                && nav.query.current_path.starts_with("lib:")
            {
                nav.query
                    .current_path
                    .split('/')
                    .next()
                    .unwrap_or("folders")
                    .to_string()
            } else {
                nav.query.view_mode.as_str().to_string()
            };
            (
                nav.query.clone(),
                nav.view_seq,
                bc,
                segs,
                nav.breadcrumb_model.clone(),
                back,
                fwd,
                active,
                explicit_target,
            )
        };

        self.timers.dim_reload.stop();
        bc_model.set_vec(bc_segments);
        self.grid.clear_selection();

        let cur_scroll_y = self
            .ui
            .upgrade()
            .map(|ui| {
                ui.set_active_view(SharedString::from(active_key));
                ui.set_breadcrumb(SharedString::from(breadcrumb));
                ui.set_has_back(has_back);
                ui.set_has_forward(has_forward);
                ui.set_selected_count(0);
                ui.set_selected_all_fav(false);
                if !preserve_scroll {
                    ui.set_focused_media_index(-1);
                }
                if !preserve_scroll && explicit_scroll.is_none() {
                    self.grid.begin_programmatic_scroll();
                    ui.set_list_scroll_y(0.0);
                    let _ = self.grid.end_programmatic_scroll(0.0);
                    0.0
                } else {
                    ui.get_list_scroll_y()
                }
            })
            .unwrap_or(0.0);

        let db = self.db.clone();
        self.rt.spawn(async move {
            let q_clone = query.clone();
            let res = tokio::task::spawn_blocking(move || db.query_view_meta(&q_clone)).await;
            run_on_ui(move |ctrl| {
                let is_latest = ctrl.nav.borrow().view_seq == seq;
                if !is_latest {
                    return;
                }
                match res {
                    Ok(Ok(view_meta)) => {
                        let total = view_meta.total_files as i32;
                        let is_empty = view_meta.total_files == 0 && view_meta.folders.is_empty();
                        let empty_info = if is_empty {
                            Some(Self::compute_empty_state(&query))
                        } else {
                            None
                        };
                        let (restored, years) = ctrl.grid.apply_view_data(
                            query,
                            view_meta,
                            preserve_scroll,
                            cur_scroll_y,
                            explicit_scroll,
                        );
                        if ctrl.nav.borrow().cover_modal_folder.is_some()
                            && !ctrl.nav.borrow().cover_entries.is_empty()
                        {
                            ctrl.refresh_cover_candidates_ui();
                        }
                        {
                            let mut nav = ctrl.nav.borrow_mut();
                            nav.selection_fav_seq = nav.selection_fav_seq.wrapping_add(1);
                        }
                        if let Some(ui) = ctrl.ui.upgrade() {
                            ui.set_selected_count(0);
                            ui.set_selected_all_fav(false);
                            ui.set_total_files(total);
                            ui.set_is_view_empty(is_empty);
                            if let Some((icon, title, subtitle, can_clear)) = empty_info {
                                ui.set_empty_icon(SharedString::from(icon));
                                ui.set_empty_title(SharedString::from(title));
                                ui.set_empty_subtitle(SharedString::from(subtitle));
                                ui.set_empty_can_clear_search(can_clear);
                            }
                        }
                        ctrl.update_timeline_years_model(years);
                        if let Some(target) = restored {
                            ctrl.apply_restored_scroll(target);
                        }
                        let pending_reopen = ctrl.nav.borrow_mut().pending_viewer_reopen.take();
                        let viewer_open = ctrl.viewer.borrow().open;
                        if let Some((reopen_idx, toast_msg)) = pending_reopen && viewer_open {
                            let new_total = ctrl.grid.total_files();
                            if new_total == 0 {
                                ctrl.close_viewer();
                                if let Some(ui) = ctrl.ui.upgrade() {
                                    ui.set_status_text(SharedString::from(toast_msg));
                                }
                            } else {
                                ctrl.open_viewer_at(reopen_idx.min(new_total - 1));
                                ctrl.show_viewer_toast(toast_msg);
                            }
                        }
                    }
                    Ok(Err(err)) => {
                        if let Some(ui) = ctrl.ui.upgrade() {
                            ui.set_status_text(format!("Error cargando vista: {err}").into());
                        }
                    }
                    Err(_) => {}
                }
            });
        });
    }

    pub(super) fn show_gallery_toast(&self, msg: impl Into<String>) {
        let text = msg.into();
        if let Some(ui) = self.ui.upgrade() {
            ui.set_gallery_toast(SharedString::from(text.as_str()));
        }
        let ui_weak = self.ui.clone();
        self.timers.gallery_toast.start(
            slint::TimerMode::SingleShot,
            Duration::from_millis(2800),
            move || {
                if let Some(ui) = ui_weak.upgrade() {
                    ui.set_gallery_toast(SharedString::default());
                }
            },
        );
    }

    pub(super) fn reload_or_defer_if_viewer_open(&self) {
        if self.viewer.borrow().open {
            self.nav.borrow_mut().pending_view_reload = true;
        } else {
            self.reload_current_view(true);
        }
    }

    pub fn boot(&self) {
        let db = self.db.clone();
        self.rt.spawn(async move {
            let meta_res = tokio::task::spawn_blocking(move || db.get_app_meta()).await;
            run_on_ui(move |ctrl| match meta_res {
                Ok(Ok(meta)) => {
                    let has_libs = !meta.libraries.is_empty();
                    let total = meta.total_files;
                    ctrl.apply_meta(meta);
                    if has_libs {
                        if let Some(ui) = ctrl.ui.upgrade() {
                            ui.set_status_text(
                                format!(
                                    "Biblioteca lista · {total} {}",
                                    if total == 1 {
                                        "archivo indexado"
                                    } else {
                                        "archivos indexados"
                                    }
                                )
                                .into(),
                            );
                        }
                        ctrl.reload_current_view(false);
                        ctrl.sync_all(false);
                        ctrl.maybe_start_dim_indexer(1500);
                    }
                }
                Ok(Err(err)) => {
                    if let Some(ui) = ctrl.ui.upgrade() {
                        ui.set_status_text(format!("Error al cargar la biblioteca: {err}").into());
                    }
                }
                Err(_) => {}
            });
        });
    }

    pub(super) fn add_library_path(&self, path: String) {
        if let Some(ui) = self.ui.upgrade() {
            ui.set_is_syncing(true);
            ui.set_status_text(format!("Escaneando {path}...").into());
        }

        let db = self.db.clone();
        self.rt.spawn(async move {
            let res = tokio::task::spawn_blocking(move || db.add_library(&path)).await;
            run_on_ui(move |ctrl| {
                if let Some(ui) = ctrl.ui.upgrade() {
                    ui.set_is_syncing(false);
                }
                match res {
                    Ok(Ok(meta)) => {
                        let total = meta.total_files;
                        ctrl.apply_meta(meta);
                        if let Some(ui) = ctrl.ui.upgrade() {
                            ui.set_status_text(
                                format!(
                                    "Carpeta añadida · {total} {}",
                                    if total == 1 {
                                        "archivo en biblioteca"
                                    } else {
                                        "archivos en biblioteca"
                                    }
                                )
                                .into(),
                            );
                        }
                        ctrl.reload_current_view(false);
                        ctrl.maybe_start_dim_indexer(600);
                    }
                    Ok(Err(err)) => {
                        if let Some(ui) = ctrl.ui.upgrade() {
                            ui.set_status_text(format!("Error: {err}").into());
                        }
                    }
                    Err(_) => {}
                }
            });
        });
    }

    pub(super) fn remove_library_id(&self, library_id: i64) {
        let db = self.db.clone();
        self.rt.spawn(async move {
            let res = tokio::task::spawn_blocking(move || db.remove_library(library_id)).await;
            run_on_ui(move |ctrl| match res {
                Ok(Ok(meta)) => {
                    let removed_prefix = format!("lib:{library_id}");
                    {
                        let mut nav = ctrl.nav.borrow_mut();
                        let in_removed = nav.query.current_path == removed_prefix
                            || nav
                                .query
                                .current_path
                                .strip_prefix(&removed_prefix)
                                .is_some_and(|rest| rest.starts_with('/'));
                        if in_removed {
                            nav.query.current_path = VIRTUAL_ROOT.to_string();
                            nav.pending_restore_scroll = None;
                        }
                        nav.folder_scroll_history.retain(|k, _| {
                            k != &removed_prefix
                                && !k
                                    .strip_prefix(&removed_prefix)
                                    .is_some_and(|rest| rest.starts_with('/'))
                        });
                    }
                    let viewer_showing_removed_lib = {
                        let v = ctrl.viewer.borrow();
                        v.open && v.entry.as_ref().is_some_and(|e| e.library_id == library_id)
                    };
                    ctrl.apply_meta(meta);
                    if viewer_showing_removed_lib {
                        ctrl.close_viewer();
                        ctrl.reload_current_view(false);
                    } else if ctrl.viewer.borrow().open {
                        ctrl.nav.borrow_mut().pending_view_reload = true;
                    } else {
                        ctrl.reload_current_view(false);
                    }
                    if let Some(ui) = ctrl.ui.upgrade() {
                        ui.set_status_text("Biblioteca quitada del índice".into());
                    }
                }
                Ok(Err(err)) => {
                    if let Some(ui) = ctrl.ui.upgrade() {
                        ui.set_status_text(format!("Error al quitar biblioteca: {err}").into());
                    }
                }
                Err(_) => {}
            });
        });
    }

    pub(super) fn sync_all(&self, show_indicator: bool) {
        if show_indicator
            && let Some(ui) = self.ui.upgrade()
        {
            ui.set_is_syncing(true);
        }
        let db = self.db.clone();
        self.rt.spawn(async move {
            let res = tokio::task::spawn_blocking(move || db.sync_all_libraries()).await;
            run_on_ui(move |ctrl| {
                if show_indicator
                    && let Some(ui) = ctrl.ui.upgrade()
                {
                    ui.set_is_syncing(false);
                }
                match res {
                    Ok(Ok((changed, Some(meta)))) => {
                        let total = meta.total_files;
                        ctrl.apply_meta(meta);
                        if changed {
                            ctrl.reload_or_defer_if_viewer_open();
                            ctrl.maybe_start_dim_indexer(800);
                            if let Some(ui) = ctrl.ui.upgrade() {
                                ui.set_status_text(
                                    format!(
                                        "Biblioteca actualizada · {total} {}",
                                        if total == 1 { "archivo" } else { "archivos" }
                                    )
                                    .into(),
                                );
                            }
                        }
                    }
                    Ok(Err(err)) => {
                        if let Some(ui) = ctrl.ui.upgrade() {
                            ui.set_status_text(format!("Error al sincronizar: {err}").into());
                        }
                    }
                    _ => {}
                }
            });
        });
    }

    pub(super) fn sync_paths_bg(&self, paths: Vec<String>) {
        let db = self.db.clone();
        self.rt.spawn(async move {
            let res = tokio::task::spawn_blocking(move || db.sync_changed_paths(paths)).await;
            match res {
                Ok(Ok((true, Some(meta)))) => {
                    run_on_ui(move |ctrl| {
                        ctrl.apply_meta(meta);
                        ctrl.reload_or_defer_if_viewer_open();
                        ctrl.maybe_start_dim_indexer(800);
                    });
                }
                Ok(Err(err)) => {
                    run_on_ui(move |ctrl| {
                        if let Some(ui) = ctrl.ui.upgrade() {
                            ui.set_status_text(
                                format!("Error sincronizando cambios: {err}").into(),
                            );
                        }
                    });
                }
                _ => {}
            }
        });
    }

    fn sync_from_watcher(&self, payload: FsChangedPayload) {
        if self.viewer.borrow().open {
            let mut nav = self.nav.borrow_mut();
            if payload.full_rescan || payload.paths.is_empty() {
                nav.pending_watcher_full = true;
                nav.pending_watcher_paths.clear();
            } else if !nav.pending_watcher_full {
                nav.pending_watcher_paths.extend(payload.paths);
                if nav.pending_watcher_paths.len() > 128 {
                    nav.pending_watcher_full = true;
                    nav.pending_watcher_paths.clear();
                }
            }
            return;
        }

        if payload.full_rescan || payload.paths.is_empty() {
            self.sync_all(false);
            return;
        }
        self.sync_paths_bg(payload.paths);
    }

    pub(super) fn refresh_cache_stats(&self) {
        if let Some(ui) = self.ui.upgrade() {
            ui.set_cache_stats_text("Calculando...".into());
        }
        let thumbs = self.thumbs.clone();
        self.rt.spawn(async move {
            let res = tokio::task::spawn_blocking(move || thumbs.cache_stats()).await;
            run_on_ui(move |ctrl| {
                if let Some(ui) = ctrl.ui.upgrade() {
                    match res {
                        Ok((count, bytes)) => {
                            ui.set_cache_stats_text(
                                format!(
                                    "{count} {} ({})",
                                    if count == 1 {
                                        "miniatura"
                                    } else {
                                        "miniaturas"
                                    },
                                    format_bytes(bytes)
                                )
                                .into(),
                            );
                        }
                        Err(_) => {
                            ui.set_cache_stats_text("No disponible".into());
                        }
                    }
                }
            });
        });
    }

    pub(super) fn toggle_favorite_path(&self, path_str: String) -> bool {
        let (next_fav, is_favs_view) = {
            let nav = self.nav.borrow();
            let mut favs = nav.favorites.borrow_mut();
            let next = if favs.contains(&path_str) {
                favs.remove(&path_str);
                false
            } else {
                favs.insert(path_str.clone());
                true
            };
            (next, nav.query.view_mode == ViewMode::Favs)
        };

        self.grid.notify_favorite_changed(&path_str);
        if self.grid.selected_count() > 0 {
            self.sync_selection_ui();
        }

        let matches_viewer = self
            .viewer
            .borrow()
            .entry
            .as_ref()
            .is_some_and(|cur| cur.path == path_str);
        if matches_viewer && let Some(ui) = self.ui.upgrade() {
            ui.set_viewer_is_favorite(next_fav);
        }

        let db = self.db.clone();
        self.rt.spawn(async move {
            let res =
                tokio::task::spawn_blocking(move || db.set_favorite(&path_str, next_fav)).await;
            run_on_ui(move |ctrl| {
                if let Ok(Err(err)) = res {
                    if let Some(ui) = ctrl.ui.upgrade() {
                        ui.set_status_text(format!("Error guardando favorito: {err}").into());
                    }
                    return;
                }
                if is_favs_view || ctrl.nav.borrow().query.view_mode == ViewMode::Favs {
                    ctrl.reload_or_defer_if_viewer_open();
                }
            });
        });
        next_fav
    }
}
