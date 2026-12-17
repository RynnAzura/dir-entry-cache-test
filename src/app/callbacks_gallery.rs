use crate::AppWindow;
use crate::db::{VIRTUAL_ROOT, ViewMode, resolve_folder_disk_path_from_libs};
use slint::{SharedString, TimerMode};
use std::rc::Weak;
use std::time::Duration;

use super::{
    AppController, FolderCtxTarget, GridLayout, GridPreset, RenameTarget, SORT_PRESETS,
    TrashTarget, run_on_ui,
};

pub(super) fn register_gallery_callbacks(app: &AppWindow, ctrl: Weak<AppController>) {
    // --- Callbacks de galeria ---
    {
        let w = ctrl.clone();
        app.on_toggle_sidebar(move || {
            if let Some(ctrl) = w.upgrade()
                && let Some(ui) = ctrl.ui.upgrade()
            {
                let next = !ui.get_sidebar_collapsed();
                ui.set_sidebar_collapsed(next);
                ctrl.save_setting_bg("sidebar_collapsed", next.to_string());
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_select_view(move |view, _label| {
            if let Some(ctrl) = w.upgrade() {
                ctrl.timers.search.stop();
                {
                    let mut nav = ctrl.nav.borrow_mut();
                    nav.pending_restore_scroll = None;
                    nav.folder_scroll_history.clear();
                    nav.forward_stack.clear();
                    nav.query.search_query.clear();
                    if view.starts_with("lib:") {
                        nav.query.view_mode = ViewMode::Folders;
                        nav.query.current_path = view.to_string();
                    } else if view == "folders" {
                        nav.query.view_mode = ViewMode::Folders;
                        nav.query.current_path = VIRTUAL_ROOT.to_string();
                    } else {
                        nav.query.view_mode = ViewMode::parse(view.as_str());
                    }
                }
                if let Some(ui) = ctrl.ui.upgrade() {
                    ui.set_search_query(SharedString::default());
                    ui.set_ctx_open(false);
                    ui.set_folder_ctx_open(false);
                    ui.invoke_focus_root();
                }
                ctrl.reload_current_view(false);
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_open_folder(move |folder_path, _name| {
            if let Some(ctrl) = w.upgrade() {
                ctrl.timers.search.stop();
                let cur_scroll = ctrl
                    .ui
                    .upgrade()
                    .map(|u| u.get_list_scroll_y())
                    .unwrap_or(0.0);
                let saved_scroll = ctrl.grid.capture_scroll_target(cur_scroll);
                {
                    let mut nav = ctrl.nav.borrow_mut();
                    if nav.query.view_mode == ViewMode::Folders
                        && nav.query.search_query.trim().is_empty()
                    {
                        let prev_path = nav.query.current_path.clone();
                        nav.folder_scroll_history.insert(prev_path, saved_scroll);
                    }
                    nav.pending_restore_scroll = None;
                    nav.forward_stack.clear();
                    nav.query.search_query.clear();
                    nav.query.view_mode = ViewMode::Folders;
                    nav.query.current_path = folder_path.to_string();
                }
                if let Some(ui) = ctrl.ui.upgrade() {
                    ui.set_search_query(SharedString::default());
                    ui.set_ctx_open(false);
                    ui.set_folder_ctx_open(false);
                    ui.invoke_focus_root();
                }
                ctrl.reload_current_view(false);
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_navigate_back(move || {
            if let Some(ctrl) = w.upgrade() {
                let moved = {
                    let mut nav = ctrl.nav.borrow_mut();
                    if nav.query.view_mode != ViewMode::Folders
                        || nav.query.current_path == VIRTUAL_ROOT
                    {
                        false
                    } else {
                        let cur = nav.query.current_path.clone();
                        nav.forward_stack.push(cur.clone());
                        let parent = if let Some(pos) = cur.rfind('/') {
                            cur[..pos].to_string()
                        } else {
                            VIRTUAL_ROOT.to_string()
                        };
                        nav.pending_restore_scroll = nav.folder_scroll_history.remove(&parent);
                        nav.query.current_path = parent;
                        true
                    }
                };
                if moved {
                    ctrl.timers.search.stop();
                    if let Some(ui) = ctrl.ui.upgrade() {
                        ui.set_ctx_open(false);
                        ui.set_folder_ctx_open(false);
                        ui.invoke_focus_root();
                    }
                    ctrl.reload_current_view(false);
                }
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_navigate_forward(move || {
            if let Some(ctrl) = w.upgrade() {
                let cur_scroll = ctrl
                    .ui
                    .upgrade()
                    .map(|u| u.get_list_scroll_y())
                    .unwrap_or(0.0);
                let saved_scroll = ctrl.grid.capture_scroll_target(cur_scroll);
                let moved = {
                    let mut nav = ctrl.nav.borrow_mut();
                    if let Some(next_path) = nav.forward_stack.pop() {
                        let prev = nav.query.current_path.clone();
                        nav.folder_scroll_history.insert(prev, saved_scroll);
                        nav.pending_restore_scroll = None;
                        nav.query.view_mode = ViewMode::Folders;
                        nav.query.current_path = next_path;
                        true
                    } else {
                        false
                    }
                };
                if moved {
                    ctrl.timers.search.stop();
                    if let Some(ui) = ctrl.ui.upgrade() {
                        ui.set_ctx_open(false);
                        ui.set_folder_ctx_open(false);
                        ui.invoke_focus_root();
                    }
                    ctrl.reload_current_view(false);
                }
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_open_breadcrumb(move |target_path| {
            if let Some(ctrl) = w.upgrade() {
                let target = target_path.to_string();
                let changed = {
                    let mut nav = ctrl.nav.borrow_mut();
                    if nav.query.view_mode == ViewMode::Folders && nav.query.current_path == target
                    {
                        false
                    } else {
                        nav.forward_stack.clear();
                        nav.pending_restore_scroll = nav.folder_scroll_history.remove(&target);
                        nav.query.search_query.clear();
                        nav.query.view_mode = ViewMode::Folders;
                        nav.query.current_path = target;
                        true
                    }
                };
                if changed {
                    ctrl.timers.search.stop();
                    if let Some(ui) = ctrl.ui.upgrade() {
                        ui.set_search_query(SharedString::default());
                        ui.set_ctx_open(false);
                        ui.set_folder_ctx_open(false);
                        ui.invoke_focus_root();
                    }
                    ctrl.reload_current_view(false);
                }
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_add_folder(move || {
            if let Some(ctrl) = w.upgrade() {
                ctrl.rt.spawn(async move {
                    if let Some(folder) = rfd::AsyncFileDialog::new()
                        .set_title("Añadir carpeta a tu biblioteca")
                        .pick_folder()
                        .await
                    {
                        let path = folder.path().to_string_lossy().to_string();
                        run_on_ui(move |ctrl| {
                            ctrl.add_library_path(path);
                        });
                    }
                });
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_add_specific_folder(move |path| {
            if let Some(ctrl) = w.upgrade() {
                ctrl.add_library_path(path.to_string());
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_cycle_sort(move || {
            if let Some(ctrl) = w.upgrade() {
                let (preset_idx, label) = {
                    let mut nav = ctrl.nav.borrow_mut();
                    nav.sort_preset = (nav.sort_preset + 1) % SORT_PRESETS.len();
                    let (crit, ord, lbl) = SORT_PRESETS[nav.sort_preset];
                    nav.query.sort_criteria = crit;
                    nav.query.sort_order = ord;
                    (nav.sort_preset, lbl)
                };
                if let Some(ui) = ctrl.ui.upgrade() {
                    ui.set_sort_label(SharedString::from(label));
                    ui.invoke_focus_root();
                }
                ctrl.save_setting_bg("sort_preset", preset_idx.to_string());
                ctrl.reload_current_view(false);
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_sync_now(move || {
            if let Some(ctrl) = w.upgrade() {
                if let Some(ui) = ctrl.ui.upgrade() {
                    ui.invoke_focus_root();
                }
                ctrl.sync_all(true);
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_search_changed(move |text| {
            if let Some(ctrl) = w.upgrade() {
                let text_str = text.to_string();
                if text_str.trim().is_empty() {
                    ctrl.timers.search.stop();
                    ctrl.nav.borrow_mut().query.search_query.clear();
                    ctrl.reload_current_view(false);
                    return;
                }

                let w_timer = w.clone();
                ctrl.timers.search.start(
                    TimerMode::SingleShot,
                    Duration::from_millis(160),
                    move || {
                        if let Some(ctrl) = w_timer.upgrade() {
                            ctrl.nav.borrow_mut().query.search_query = text_str.clone();
                            ctrl.reload_current_view(false);
                        }
                    },
                );
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_viewport_resized(move |width, height| {
            if let Some(ctrl) = w.upgrade() {
                ctrl.grid.set_viewport_h(height);
                let (initialized, width_changed) = {
                    let nav = ctrl.nav.borrow();
                    (
                        nav.layout_initialized,
                        (width - nav.last_viewport_w).abs() > 1.0,
                    )
                };
                if !initialized {
                    ctrl.timers.resize.stop();
                    ctrl.recalc_grid_layout(width);
                    return;
                }
                if !width_changed {
                    return;
                }
                ctrl.nav.borrow_mut().last_viewport_w = width;
                let delay_ms = if ctrl.grid.total_files() < 2000 { 60 } else { 85 };
                let w_timer = w.clone();
                ctrl.timers.resize.start(
                    TimerMode::SingleShot,
                    Duration::from_millis(delay_ms),
                    move || {
                        if let Some(ctrl) = w_timer.upgrade() {
                            let target_w = ctrl.nav.borrow().last_viewport_w;
                            ctrl.recalc_grid_layout(target_w);
                        }
                    },
                );
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_gallery_scrolled(move |y| {
            if let Some(ctrl) = w.upgrade()
                && let Some(years) = ctrl.grid.on_gallery_scrolled(y)
            {
                ctrl.update_timeline_years_model(years);
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_jump_timeline_row(move |row_idx, y_offset| {
            if let Some(ctrl) = w.upgrade() {
                let target_row = row_idx.max(0) as usize;
                ctrl.grid.begin_programmatic_scroll();
                let actual_y = if let Some(ui) = ctrl.ui.upgrade() {
                    ui.invoke_scroll_to_row(row_idx);
                    ui.get_list_scroll_y()
                } else {
                    -y_offset.max(0.0)
                };
                let years = ctrl
                    .grid
                    .end_programmatic_scroll_at_row(target_row, actual_y);
                ctrl.update_timeline_years_model(years);
                ctrl.grid.settle_visible_rows();
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_toggle_favorite(move |path| {
            if let Some(ctrl) = w.upgrade() {
                ctrl.toggle_favorite_path(path.to_string());
            }
        });
    }

    // --- Seleccion multiple y apertura ---
    {
        let w = ctrl.clone();
        app.on_click_media(move |idx, ctrl_down, shift_down| {
            if let Some(ctrl) = w.upgrade() {
                if idx < 0 {
                    return;
                }
                let idx_u = idx as usize;
                if let Some(ui) = ctrl.ui.upgrade() {
                    ui.set_focused_media_index(idx);
                }
                if shift_down {
                    let (count, fav_status) = ctrl.grid.select_range(idx_u);
                    ctrl.apply_selection_ui(count, fav_status);
                    if let Some(ui) = ctrl.ui.upgrade() {
                        ui.invoke_focus_root();
                    }
                } else if ctrl_down || ctrl.grid.selected_count() > 0 {
                    let (count, fav_status) = ctrl.grid.toggle_select(idx_u);
                    ctrl.apply_selection_ui(count, fav_status);
                    if let Some(ui) = ctrl.ui.upgrade() {
                        ui.invoke_focus_root();
                    }
                } else {
                    ctrl.open_viewer_at(idx_u);
                }
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_gallery_move_focus(move |dx, dy| {
            if let Some(ctrl) = w.upgrade()
                && let Some(ui) = ctrl.ui.upgrade()
            {
                let cur = ui.get_focused_media_index();
                if let Some((new_idx, row_idx, needs_scroll)) = ctrl.grid.move_focus(cur, dx, dy) {
                    ui.set_focused_media_index(new_idx as i32);
                    if needs_scroll {
                        ctrl.grid.begin_programmatic_scroll();
                        ui.invoke_ensure_row_visible(row_idx as i32);
                        let actual_y = ui.get_list_scroll_y();
                        let years = ctrl
                            .grid
                            .end_programmatic_scroll_at_row(row_idx, actual_y);
                        ctrl.update_timeline_years_model(years);
                        ctrl.grid.settle_visible_rows();
                    }
                }
            }
        });
    }


    {
        let w = ctrl.clone();
        app.on_rename_focused_media(move || {
            if let Some(ctrl) = w.upgrade()
                && let Some(ui) = ctrl.ui.upgrade()
            {
                let idx = ui.get_focused_media_index();
                if idx >= 0
                    && let Some(entry) = ctrl.grid.get_media_at(idx as usize)
                {
                    let name = entry.name.clone();
                    ctrl.nav.borrow_mut().rename_target = Some(RenameTarget::File(entry));
                    ui.set_ctx_open(false);
                    ui.set_rename_title("Renombrar archivo".into());
                    ui.set_rename_value(SharedString::from(name));
                    ui.set_rename_error(SharedString::default());
                    ui.set_rename_busy(false);
                    ui.set_rename_open(true);
                    ui.invoke_focus_rename();
                }
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_toggle_select_media(move |idx| {
            if let Some(ctrl) = w.upgrade() {
                if idx < 0 {
                    return;
                }
                let (count, fav_status) = ctrl.grid.toggle_select(idx as usize);
                ctrl.apply_selection_ui(count, fav_status);
                if let Some(ui) = ctrl.ui.upgrade() {
                    ui.invoke_focus_root();
                }
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_select_all_media(move || {
            if let Some(ctrl) = w.upgrade() {
                let (count, fav_status) = ctrl.grid.select_all();
                ctrl.apply_selection_ui(count, fav_status);
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_clear_selection(move || {
            if let Some(ctrl) = w.upgrade() {
                ctrl.clear_selection();
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_batch_toggle_favorite(move || {
            if let Some(ctrl) = w.upgrade() {
                ctrl.batch_toggle_favorites();
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_batch_move(move || {
            if let Some(ctrl) = w.upgrade() {
                ctrl.batch_move_selected();
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_batch_trash(move || {
            if let Some(ctrl) = w.upgrade() {
                let (count, resolved) = ctrl.grid.resolve_current_selection();
                if count == 0 {
                    return;
                }
                ctrl.nav.borrow_mut().trash_target = Some(TrashTarget::Batch { count, resolved });
                if let Some(ui) = ctrl.ui.upgrade() {
                    let msg = if count == 1 {
                        "¿Enviar el elemento seleccionado a la Papelera de reciclaje?".to_string()
                    } else {
                        format!(
                            "¿Enviar {count} elementos seleccionados a la Papelera de reciclaje?"
                        )
                    };
                    ui.set_trash_confirm_title("Mover a la papelera".into());
                    ui.set_trash_confirm_label("Mover a la papelera".into());
                    ui.set_trash_confirm_message(msg.into());
                    ui.set_trash_confirm_open(true);
                    ui.invoke_focus_trash();
                }
            }
        });
    }

    // --- Menu contextual (archivo multimedia) ---
    {
        let w = ctrl.clone();
        app.on_context_menu_media(move |idx, mx, my| {
            if let Some(ctrl) = w.upgrade() {
                if idx < 0 {
                    return;
                }
                let Some(entry) = ctrl.grid.get_media_at(idx as usize) else {
                    return;
                };
                let is_fav = ctrl.nav.borrow().favorites.borrow().contains(&entry.path);
                ctrl.nav.borrow_mut().ctx_target = Some((idx as usize, entry));
                if let Some(ui) = ctrl.ui.upgrade() {
                    ui.set_folder_ctx_open(false);
                    ui.set_ctx_x(mx);
                    ui.set_ctx_y(my);
                    ui.set_ctx_is_favorite(is_fav);
                    ui.set_ctx_open(true);
                    ui.invoke_focus_root();
                }
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_ctx_close(move || {
            if let Some(ctrl) = w.upgrade()
                && let Some(ui) = ctrl.ui.upgrade()
            {
                ui.set_ctx_open(false);
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_ctx_open_media(move || {
            if let Some(ctrl) = w.upgrade() {
                let target = ctrl.nav.borrow().ctx_target.clone();
                if let Some(ui) = ctrl.ui.upgrade() {
                    ui.set_ctx_open(false);
                }
                if let Some((idx, _)) = target {
                    ctrl.open_viewer_at(idx);
                }
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_ctx_toggle_favorite(move || {
            if let Some(ctrl) = w.upgrade() {
                let target = ctrl.nav.borrow().ctx_target.clone();
                if let Some(ui) = ctrl.ui.upgrade() {
                    ui.set_ctx_open(false);
                }
                if let Some((_, entry)) = target {
                    ctrl.toggle_favorite_path(entry.path);
                }
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_ctx_reveal(move || {
            if let Some(ctrl) = w.upgrade() {
                let target = ctrl.nav.borrow().ctx_target.clone();
                if let Some(ui) = ctrl.ui.upgrade() {
                    ui.set_ctx_open(false);
                }
                if let Some((_, entry)) = target {
                    ctrl.reveal_path_bg(entry.path, false);
                }
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_ctx_rename(move || {
            if let Some(ctrl) = w.upgrade() {
                let target = ctrl.nav.borrow().ctx_target.clone();
                if let Some((_, entry)) = target {
                    let name = entry.name.clone();
                    ctrl.nav.borrow_mut().rename_target = Some(RenameTarget::File(entry));
                    if let Some(ui) = ctrl.ui.upgrade() {
                        ui.set_ctx_open(false);
                        ui.set_rename_title("Renombrar archivo".into());
                        ui.set_rename_value(SharedString::from(name));
                        ui.set_rename_error(SharedString::default());
                        ui.set_rename_busy(false);
                        ui.set_rename_open(true);
                        ui.invoke_focus_rename();
                    }
                }
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_ctx_move(move || {
            if let Some(ctrl) = w.upgrade() {
                let target = ctrl.nav.borrow().ctx_target.clone();
                if let Some(ui) = ctrl.ui.upgrade() {
                    ui.set_ctx_open(false);
                }
                if let Some((_, entry)) = target {
                    ctrl.move_single_entry(entry);
                }
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_ctx_trash(move || {
            if let Some(ctrl) = w.upgrade() {
                let target = ctrl.nav.borrow().ctx_target.clone();
                if let Some((_, entry)) = target {
                    let name = entry.name.clone();
                    ctrl.nav.borrow_mut().trash_target = Some(TrashTarget::Single(entry));
                    if let Some(ui) = ctrl.ui.upgrade() {
                        ui.set_ctx_open(false);
                        ui.set_trash_confirm_title("Mover a la papelera".into());
                        ui.set_trash_confirm_label("Mover a la papelera".into());
                        ui.set_trash_confirm_message(
                            format!("¿Enviar \"{name}\" a la Papelera de reciclaje?").into(),
                        );
                        ui.set_trash_confirm_open(true);
                        ui.invoke_focus_trash();
                    }
                }
            }
        });
    }

    // --- Menu contextual (carpeta / biblioteca) y modal de portada ---
    {
        let w = ctrl.clone();
        app.on_context_menu_folder(move |vpath, name, mx, my| {
            if let Some(ctrl) = w.upgrade() {
                let vpath_s = vpath.to_string();
                let resolved = {
                    let nav = ctrl.nav.borrow();
                    resolve_folder_disk_path_from_libs(&nav.libraries, &vpath_s)
                };
                let Some((lib_id, is_root, disk_path)) = resolved else {
                    return;
                };
                ctrl.nav.borrow_mut().folder_ctx_target = Some(FolderCtxTarget {
                    virtual_path: vpath_s,
                    name: name.to_string(),
                    lib_id,
                    is_root,
                    disk_path,
                });
                if let Some(ui) = ctrl.ui.upgrade() {
                    ui.set_ctx_open(false);
                    ui.set_folder_ctx_x(mx);
                    ui.set_folder_ctx_y(my);
                    ui.set_folder_ctx_is_root(is_root);
                    ui.set_folder_ctx_open(true);
                    ui.invoke_focus_root();
                }
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_folder_ctx_close(move || {
            if let Some(ctrl) = w.upgrade()
                && let Some(ui) = ctrl.ui.upgrade()
            {
                ui.set_folder_ctx_open(false);
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_folder_ctx_open_dir(move || {
            if let Some(ctrl) = w.upgrade() {
                let target = ctrl.nav.borrow().folder_ctx_target.clone();
                if let Some(ui) = ctrl.ui.upgrade() {
                    ui.set_folder_ctx_open(false);
                }
                if let Some(f) = target {
                    ctrl.timers.search.stop();
                    let cur_scroll = ctrl
                        .ui
                        .upgrade()
                        .map(|u| u.get_list_scroll_y())
                        .unwrap_or(0.0);
                    let saved_scroll = ctrl.grid.capture_scroll_target(cur_scroll);
                    {
                        let mut nav = ctrl.nav.borrow_mut();
                        if nav.query.view_mode == ViewMode::Folders
                            && nav.query.search_query.trim().is_empty()
                        {
                            let prev_path = nav.query.current_path.clone();
                            nav.folder_scroll_history.insert(prev_path, saved_scroll);
                        }
                        nav.pending_restore_scroll = None;
                        nav.forward_stack.clear();
                        nav.query.search_query.clear();
                        nav.query.view_mode = ViewMode::Folders;
                        nav.query.current_path = f.virtual_path;
                    }
                    if let Some(ui) = ctrl.ui.upgrade() {
                        ui.set_search_query(SharedString::default());
                        ui.invoke_focus_root();
                    }
                    ctrl.reload_current_view(false);
                }
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_folder_ctx_reveal(move || {
            if let Some(ctrl) = w.upgrade() {
                let target = ctrl.nav.borrow().folder_ctx_target.clone();
                if let Some(ui) = ctrl.ui.upgrade() {
                    ui.set_folder_ctx_open(false);
                }
                if let Some(f) = target {
                    ctrl.reveal_path_bg(f.disk_path.to_string_lossy().to_string(), false);
                }
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_folder_ctx_cover(move || {
            if let Some(ctrl) = w.upgrade() {
                let target = ctrl.nav.borrow().folder_ctx_target.clone();
                if let Some(ui) = ctrl.ui.upgrade() {
                    ui.set_folder_ctx_open(false);
                }
                if let Some(f) = target {
                    ctrl.open_cover_modal_for(f);
                }
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_folder_ctx_rename(move || {
            if let Some(ctrl) = w.upgrade() {
                let target = ctrl.nav.borrow().folder_ctx_target.clone();
                if let Some(f) = target {
                    if f.is_root {
                        return;
                    }
                    ctrl.nav.borrow_mut().rename_target = Some(RenameTarget::Folder {
                        disk_path: f.disk_path,
                        virtual_path: f.virtual_path,
                    });
                    if let Some(ui) = ctrl.ui.upgrade() {
                        ui.set_folder_ctx_open(false);
                        ui.set_rename_title("Renombrar carpeta".into());
                        ui.set_rename_value(SharedString::from(f.name.as_str()));
                        ui.set_rename_error(SharedString::default());
                        ui.set_rename_busy(false);
                        ui.set_rename_open(true);
                        ui.invoke_focus_rename();
                    }
                }
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_folder_ctx_remove_lib(move || {
            if let Some(ctrl) = w.upgrade() {
                let target = ctrl.nav.borrow().folder_ctx_target.clone();
                if let Some(ui) = ctrl.ui.upgrade() {
                    ui.set_folder_ctx_open(false);
                }
                if let Some(f) = target
                    && f.is_root
                {
                    ctrl.request_remove_library_confirm(f.lib_id);
                }
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_cover_modal_close(move || {
            if let Some(ctrl) = w.upgrade() {
                ctrl.nav.borrow_mut().cover_modal_folder = None;
                ctrl.clear_cover_candidates();
                if let Some(ui) = ctrl.ui.upgrade() {
                    ui.set_cover_modal_loading(false);
                    ui.set_cover_modal_error(SharedString::default());
                    ui.set_cover_modal_open(false);
                    ui.invoke_focus_root();
                }
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_cover_select(move |target_path| {
            if let Some(ctrl) = w.upgrade() {
                ctrl.apply_cover_choice(Some(target_path.to_string()));
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_cover_reset(move || {
            if let Some(ctrl) = w.upgrade() {
                ctrl.apply_cover_choice(None);
            }
        });
    }

    // --- Renombrar y confirmacion de papelera (I/O en spawn_blocking) ---
    {
        let w = ctrl.clone();
        app.on_rename_edited(move |val| {
            if let Some(ctrl) = w.upgrade()
                && let Some(ui) = ctrl.ui.upgrade()
            {
                let err = super::actions::validate_rename_input_live(val.as_str())
                    .map(SharedString::from)
                    .unwrap_or_default();
                ui.set_rename_error(err);
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_rename_cancel(move || {
            if let Some(ctrl) = w.upgrade() {
                if ctrl.ui.upgrade().is_some_and(|u| u.get_rename_busy()) {
                    return;
                }
                ctrl.nav.borrow_mut().rename_target = None;
                if let Some(ui) = ctrl.ui.upgrade() {
                    ui.set_rename_error(SharedString::default());
                    ui.set_rename_busy(false);
                    ui.set_rename_open(false);
                    ui.invoke_focus_root();
                }
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_rename_confirm(move |new_name| {
            if let Some(ctrl) = w.upgrade() {
                ctrl.confirm_rename(new_name.to_string());
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_trash_cancel(move || {
            if let Some(ctrl) = w.upgrade() {
                ctrl.nav.borrow_mut().trash_target = None;
                let viewer_open = ctrl.viewer.borrow().open;
                if let Some(ui) = ctrl.ui.upgrade() {
                    ui.set_trash_confirm_open(false);
                    if viewer_open {
                        ui.invoke_focus_viewer();
                    } else {
                        ui.invoke_focus_root();
                    }
                }
                if viewer_open {
                    ctrl.sync_mpv_bounds();
                }
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_trash_confirm(move || {
            if let Some(ctrl) = w.upgrade() {
                ctrl.confirm_trash();
            }
        });
    }

    // --- Ajustes ---
    {
        let w = ctrl.clone();
        app.on_open_settings(move || {
            if let Some(ctrl) = w.upgrade() {
                ctrl.mpv.pause_only();
                if let Some(ui) = ctrl.ui.upgrade() {
                    ui.set_ctx_open(false);
                    ui.set_folder_ctx_open(false);
                    ui.set_settings_open(true);
                    ui.invoke_focus_root();
                }
                ctrl.refresh_cache_stats();
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_settings_close(move || {
            if let Some(ctrl) = w.upgrade() {
                let viewer_open = ctrl.viewer.borrow().open;
                if let Some(ui) = ctrl.ui.upgrade() {
                    ui.set_settings_open(false);
                    if viewer_open {
                        ui.invoke_focus_viewer();
                    } else {
                        ui.invoke_focus_root();
                    }
                }
                ctrl.sync_mpv_bounds();
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_settings_remove_library(move |lib_id| {
            if let Some(ctrl) = w.upgrade() {
                ctrl.request_remove_library_confirm(lib_id as i64);
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_settings_clear_cache(move || {
            if let Some(ctrl) = w.upgrade() {
                if let Some(ui) = ctrl.ui.upgrade() {
                    if ui.get_is_clearing_cache() {
                        return;
                    }
                    ui.set_is_clearing_cache(true);
                }
                let thumbs = ctrl.thumbs.clone();
                ctrl.rt.spawn(async move {
                    let _ = tokio::task::spawn_blocking(move || thumbs.clear_cache()).await;
                    run_on_ui(|ctrl| {
                        let cur_y = ctrl
                            .ui
                            .upgrade()
                            .map(|u| u.get_list_scroll_y())
                            .unwrap_or(0.0);
                        let target = ctrl.grid.capture_scroll_target(cur_y);
                        ctrl.grid.clear_ui_thumbs();
                        if cur_y < -1.0 {
                            ctrl.apply_restored_scroll(target);
                        } else {
                            ctrl.grid.settle_visible_rows();
                        }
                        ctrl.refresh_cache_stats();
                        if let Some(ui) = ctrl.ui.upgrade() {
                            ui.set_is_clearing_cache(false);
                            ui.set_status_text("Caché de miniaturas limpiada".into());
                        }
                    });
                });
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_settings_set_thumb_quality(move |q| {
            if let Some(ctrl) = w.upgrade() {
                let clamped = q.clamp(300, 600) as u32;
                let cur_y = ctrl
                    .ui
                    .upgrade()
                    .map(|u| {
                        u.set_thumb_quality(clamped as i32);
                        u.get_list_scroll_y()
                    })
                    .unwrap_or(0.0);
                let target = ctrl.grid.capture_scroll_target(cur_y);
                ctrl.save_setting_bg("thumb_quality", clamped.to_string());
                ctrl.grid.set_thumb_max_size(clamped);
                if cur_y < -1.0 {
                    ctrl.apply_restored_scroll(target);
                }
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_settings_set_grid_preset(move |preset| {
            if let Some(ctrl) = w.upgrade() {
                let parsed = GridPreset::parse(preset.as_str());
                let w_vp = {
                    let mut nav = ctrl.nav.borrow_mut();
                    nav.grid_preset = parsed;
                    nav.last_viewport_w
                };
                if let Some(ui) = ctrl.ui.upgrade() {
                    ui.set_grid_preset(SharedString::from(parsed.as_str()));
                }
                ctrl.save_setting_bg("grid_preset", parsed.as_str().to_string());
                ctrl.recalc_grid_layout(w_vp);
            }
        });
    }

    {
        let w = ctrl;
        app.on_settings_set_grid_layout(move |layout| {
            if let Some(ctrl) = w.upgrade() {
                let parsed = GridLayout::parse(layout.as_str());
                let w_vp = {
                    let mut nav = ctrl.nav.borrow_mut();
                    nav.grid_layout = parsed;
                    nav.last_viewport_w
                };
                if let Some(ui) = ctrl.ui.upgrade() {
                    ui.set_grid_layout(SharedString::from(parsed.as_str()));
                }
                ctrl.save_setting_bg("grid_layout", parsed.as_str().to_string());
                ctrl.recalc_grid_layout(w_vp);
            }
        });
    }
}
