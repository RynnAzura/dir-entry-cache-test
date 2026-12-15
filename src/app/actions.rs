use crate::db::AppMeta;
use crate::fs_ops::{
    move_item, rename_item, reveal_in_explorer, trash_item, validate_single_filename,
};
use crate::scanner::MediaEntry;
use slint::SharedString;

use super::grid_model::SelectedResolution;
use super::{AppController, FolderCtxTarget, RenameTarget, TrashTarget, run_on_ui};

pub(super) fn format_remove_library_message(lib_name: &str) -> String {
    format!(
        "¿Quitar \"{lib_name}\" del índice? Tus archivos en disco no se eliminarán, pero se perderán sus favoritos y portadas personalizadas."
    )
}

pub(super) fn validate_rename_input_live(raw: &str) -> Option<String> {
    if raw.is_empty() {
        return None;
    }
    validate_single_filename(raw).err()
}

impl AppController {
    pub(super) fn reveal_path_bg(&self, path: String, show_as_viewer_toast: bool) {
        self.rt.spawn(async move {
            let res = tokio::task::spawn_blocking(move || reveal_in_explorer(&path)).await;
            if let Ok(Err(e)) = res {
                run_on_ui(move |ctrl| {
                    if show_as_viewer_toast {
                        ctrl.show_viewer_toast(format!("Error: {e}"));
                    } else if let Some(ui) = ctrl.ui.upgrade() {
                        ui.set_status_text(format!("Error: {e}").into());
                    }
                });
            }
        });
    }

    pub(super) fn move_single_entry(&self, entry: MediaEntry) {
        let old_path = entry.path;
        let name = entry.name;
        let stop_mpv = self.mpv.is_started() && !self.viewer.borrow().open;
        let mpv = self.mpv.clone();
        let db = self.db.clone();
        self.rt.spawn(async move {
            let Some(dest_handle) = rfd::AsyncFileDialog::new()
                .set_title(format!("Mover {name} a..."))
                .pick_folder()
                .await
            else {
                return;
            };
            let dest_str = dest_handle.path().to_string_lossy().to_string();
            let name_status = name.clone();
            run_on_ui(move |ctrl| {
                if let Some(ui) = ctrl.ui.upgrade() {
                    ui.set_status_text(format!("Moviendo {name_status}...").into());
                }
            });

            let res = tokio::task::spawn_blocking(move || -> Result<Option<AppMeta>, String> {
                if stop_mpv {
                    mpv.stop_sync();
                }
                let new_path = move_item(&old_path, &dest_str)?;
                let _ = db.migrate_path_refs(&old_path, &new_path);
                Ok(db.sync_changed_paths(vec![old_path, new_path])?.1)
            })
            .await
            .map_err(|e| e.to_string())
            .and_then(|r| r);

            run_on_ui(move |ctrl| match res {
                Ok(meta_opt) => {
                    if let Some(meta) = meta_opt {
                        ctrl.apply_meta(meta);
                        ctrl.reload_or_defer_if_viewer_open();
                    }
                    let msg = format!("Movido: {name}");
                    if let Some(ui) = ctrl.ui.upgrade() {
                        ui.set_status_text(SharedString::from(msg.as_str()));
                    }
                    ctrl.show_gallery_toast(msg);
                }
                Err(e) => {
                    let msg = format!("Error: {e}");
                    if let Some(ui) = ctrl.ui.upgrade() {
                        ui.set_status_text(SharedString::from(msg.as_str()));
                    }
                    ctrl.show_gallery_toast(msg);
                }
            });
        });
    }

    pub(super) fn request_remove_library_confirm(&self, library_id: i64) {
        let lib_name = {
            let nav = self.nav.borrow();
            nav.libraries
                .iter()
                .find(|l| l.id == library_id)
                .map(|l| l.name.clone())
        };
        let Some(name) = lib_name else {
            return;
        };
        self.nav.borrow_mut().trash_target = Some(TrashTarget::RemoveLibrary { id: library_id });
        if let Some(ui) = self.ui.upgrade() {
            ui.set_trash_confirm_title("Quitar biblioteca".into());
            ui.set_trash_confirm_label("Quitar biblioteca".into());
            ui.set_trash_confirm_message(format_remove_library_message(&name).into());
            ui.set_trash_confirm_open(true);
            ui.invoke_focus_trash();
        }
    }

    pub(super) fn open_cover_modal_for(&self, folder: FolderCtxTarget) {
        self.nav.borrow_mut().cover_modal_folder = Some(folder.virtual_path.clone());
        self.clear_cover_candidates();
        if let Some(ui) = self.ui.upgrade() {
            ui.set_cover_modal_title(SharedString::from(folder.name.as_str()));
            ui.set_cover_modal_loading(true);
            ui.set_cover_modal_error(SharedString::default());
            ui.set_cover_modal_open(true);
            ui.invoke_focus_root();
        }

        let db = self.db.clone();
        let vpath_bg = folder.virtual_path;
        self.rt.spawn(async move {
            let v_check = vpath_bg.clone();
            let res =
                tokio::task::spawn_blocking(move || db.list_folder_cover_candidates(&vpath_bg, 60))
                    .await
                    .map_err(|e| e.to_string())
                    .and_then(|r| r);
            run_on_ui(move |ctrl| {
                let matches =
                    ctrl.nav.borrow().cover_modal_folder.as_deref() == Some(v_check.as_str());
                if !matches {
                    return;
                }
                match res {
                    Ok(items) => {
                        ctrl.nav.borrow_mut().cover_entries = items;
                        ctrl.refresh_cover_candidates_ui();
                        if let Some(ui) = ctrl.ui.upgrade() {
                            ui.set_cover_modal_loading(false);
                            ui.set_cover_modal_error(SharedString::default());
                        }
                    }
                    Err(err) => {
                        if let Some(ui) = ctrl.ui.upgrade() {
                            ui.set_cover_modal_loading(false);
                            ui.set_cover_modal_error(
                                format!("No se pudieron cargar las miniaturas: {err}").into(),
                            );
                        }
                    }
                }
            });
        });
    }

    pub(super) fn apply_cover_choice(&self, target_path: Option<String>) {
        let folder_opt = self.nav.borrow_mut().cover_modal_folder.take();
        self.clear_cover_candidates();
        if let Some(ui) = self.ui.upgrade() {
            ui.set_cover_modal_loading(false);
            ui.set_cover_modal_error(SharedString::default());
            ui.set_cover_modal_open(false);
            ui.invoke_focus_root();
        }
        let Some(folder_path) = folder_opt else {
            return;
        };

        let db = self.db.clone();
        let is_reset = target_path.is_none();
        self.rt.spawn(async move {
            let res = tokio::task::spawn_blocking(move || match target_path {
                Some(tp) => db.set_folder_cover(&folder_path, &tp),
                None => db.clear_folder_cover(&folder_path),
            })
            .await;
            run_on_ui(move |ctrl| match res {
                Ok(Ok(())) => {
                    ctrl.reload_or_defer_if_viewer_open();
                    if let Some(ui) = ctrl.ui.upgrade() {
                        let msg = if is_reset {
                            "Portada restaurada a automática"
                        } else {
                            "Portada de carpeta actualizada"
                        };
                        ui.set_status_text(msg.into());
                    }
                }
                Ok(Err(err)) => {
                    if let Some(ui) = ctrl.ui.upgrade() {
                        ui.set_status_text(format!("Error guardando portada: {err}").into());
                    }
                }
                Err(_) => {}
            });
        });
    }

    pub(super) fn confirm_rename(&self, new_name_s: String) {
        if let Some(ui) = self.ui.upgrade() {
            if ui.get_rename_busy() {
                return;
            }
            if let Err(err) = validate_single_filename(&new_name_s) {
                ui.set_rename_error(SharedString::from(err));
                ui.invoke_focus_rename();
                return;
            }
        }
        let target_opt = self.nav.borrow().rename_target.clone();
        let Some(target) = target_opt else {
            return;
        };
        if let Some(ui) = self.ui.upgrade() {
            ui.set_rename_busy(true);
            ui.set_rename_error(SharedString::default());
        }
        let db = self.db.clone();
        let stop_mpv = self.mpv.is_started() && !self.viewer.borrow().open;
        let mpv = self.mpv.clone();
        match target {
            RenameTarget::File(entry) => {
                let old_path = entry.path;
                self.rt.spawn(async move {
                    let label = new_name_s.trim().to_string();
                    let res = tokio::task::spawn_blocking(
                        move || -> Result<Option<AppMeta>, (bool, String)> {
                            if stop_mpv {
                                mpv.stop_sync();
                            }
                            let new_path =
                                rename_item(&old_path, &new_name_s).map_err(|e| (false, e))?;
                            let _ = db.migrate_path_refs(&old_path, &new_path);
                            db.apply_renamed_path(&old_path, &new_path)
                                .map(|(_, meta)| meta)
                                .map_err(|e| (true, e))
                        },
                    )
                    .await
                    .map_err(|e| (false, e.to_string()))
                    .and_then(|r| r);

                    run_on_ui(move |ctrl| match res {
                        Ok(meta_opt) => {
                            ctrl.nav.borrow_mut().rename_target = None;
                            if let Some(meta) = meta_opt {
                                ctrl.apply_meta(meta);
                                ctrl.reload_or_defer_if_viewer_open();
                            }
                            if let Some(ui) = ctrl.ui.upgrade() {
                                ui.set_rename_busy(false);
                                ui.set_rename_error(SharedString::default());
                                ui.set_rename_open(false);
                                ui.invoke_focus_root();
                                ui.set_status_text(format!("Renombrado a {label}").into());
                            }
                        }
                        Err((disk_done, e)) => {
                            if disk_done {
                                ctrl.nav.borrow_mut().rename_target = None;
                                if let Some(ui) = ctrl.ui.upgrade() {
                                    ui.set_rename_busy(false);
                                    ui.set_rename_error(SharedString::default());
                                    ui.set_rename_open(false);
                                    ui.invoke_focus_root();
                                    ui.set_status_text(
                                        format!("Renombrado en disco; error al indexar: {e}").into(),
                                    );
                                }
                                ctrl.sync_all(false);
                            } else if let Some(ui) = ctrl.ui.upgrade() {
                                ui.set_rename_busy(false);
                                ui.set_rename_error(SharedString::from(e));
                                ui.invoke_focus_rename();
                            }
                        }
                    });
                });
            }
            RenameTarget::Folder {
                disk_path,
                virtual_path,
            } => {
                let old_str = disk_path.to_string_lossy().to_string();
                let trimmed_name = new_name_s.trim().to_string();
                let new_virtual = virtual_path
                    .rfind('/')
                    .map(|pos| format!("{}/{}", &virtual_path[..pos], trimmed_name));
                self.rt.spawn(async move {
                    let label = trimmed_name;
                    let old_v = virtual_path.clone();
                    let new_v = new_virtual.clone();
                    let res = tokio::task::spawn_blocking(
                        move || -> Result<Option<AppMeta>, (bool, String)> {
                            if stop_mpv {
                                mpv.stop_sync();
                            }
                            let new_path =
                                rename_item(&old_str, &new_name_s).map_err(|e| (false, e))?;
                            if let Some(ref nv) = new_v {
                                db.rename_folder_in_db(&old_str, &new_path, &old_v, nv)
                                    .map(Some)
                                    .map_err(|e| (true, e))
                            } else {
                                let _ = db.migrate_folder_path_refs(
                                    &old_str,
                                    &new_path,
                                    Some(&old_v),
                                    None,
                                );
                                db.apply_renamed_path(&old_str, &new_path)
                                    .map(|(_, meta)| meta)
                                    .map_err(|e| (true, e))
                            }
                        },
                    )
                    .await
                    .map_err(|e| (false, e.to_string()))
                    .and_then(|r| r);

                    run_on_ui(move |ctrl| match res {
                        Ok(meta_opt) => {
                            ctrl.nav.borrow_mut().rename_target = None;
                            if let Some(ref nv) = new_virtual {
                                let mut nav = ctrl.nav.borrow_mut();
                                if let Some(next_cur) = crate::path_utils::replace_virtual_folder_prefix(
                                    &nav.query.current_path,
                                    &virtual_path,
                                    nv,
                                ) {
                                    nav.query.current_path = next_cur;
                                }
                                for item in &mut nav.forward_stack {
                                    if let Some(updated) =
                                        crate::path_utils::replace_virtual_folder_prefix(
                                            item,
                                            &virtual_path,
                                            nv,
                                        )
                                    {
                                        *item = updated;
                                    }
                                }
                                let old_hist = std::mem::take(&mut nav.folder_scroll_history);
                                for (k, v) in old_hist {
                                    let nk = crate::path_utils::replace_virtual_folder_prefix(
                                        &k,
                                        &virtual_path,
                                        nv,
                                    )
                                    .unwrap_or(k);
                                    nav.folder_scroll_history.insert(nk, v);
                                }
                            }
                            if let Some(meta) = meta_opt {
                                ctrl.apply_meta(meta);
                                ctrl.reload_or_defer_if_viewer_open();
                            }
                            if let Some(ui) = ctrl.ui.upgrade() {
                                ui.set_rename_busy(false);
                                ui.set_rename_error(SharedString::default());
                                ui.set_rename_open(false);
                                ui.invoke_focus_root();
                                ui.set_status_text(format!("Carpeta renombrada a {label}").into());
                            }
                        }
                        Err((disk_done, e)) => {
                            if disk_done {
                                ctrl.nav.borrow_mut().rename_target = None;
                                if let Some(ui) = ctrl.ui.upgrade() {
                                    ui.set_rename_busy(false);
                                    ui.set_rename_error(SharedString::default());
                                    ui.set_rename_open(false);
                                    ui.invoke_focus_root();
                                    ui.set_status_text(
                                        format!("Carpeta renombrada en disco; error al indexar: {e}").into(),
                                    );
                                }
                                ctrl.sync_all(false);
                            } else if let Some(ui) = ctrl.ui.upgrade() {
                                ui.set_rename_busy(false);
                                ui.set_rename_error(SharedString::from(e));
                                ui.invoke_focus_rename();
                            }
                        }
                    });
                });
            }
        }
    }

    pub(super) fn confirm_trash(&self) {
        let target_opt = self.nav.borrow_mut().trash_target.take();
        let viewer_open = self.viewer.borrow().open;
        if let Some(ui) = self.ui.upgrade() {
            ui.set_trash_confirm_open(false);
            if !viewer_open {
                ui.invoke_focus_root();
            }
        }
        match target_opt {
            Some(TrashTarget::Single(entry)) => {
                let path = entry.path;
                let name = entry.name;
                let stop_mpv = entry.media_type == "video"
                    && self.mpv.is_started()
                    && !self.viewer.borrow().open;
                let mpv = self.mpv.clone();
                let db = self.db.clone();
                self.rt.spawn(async move {
                    let res =
                        tokio::task::spawn_blocking(move || -> Result<Option<AppMeta>, String> {
                            if stop_mpv {
                                mpv.stop_sync();
                            }
                            trash_item(&path)?;
                            Ok(db.sync_changed_paths(vec![path])?.1)
                        })
                        .await
                        .map_err(|e| e.to_string())
                        .and_then(|r| r);

                    run_on_ui(move |ctrl| match res {
                        Ok(meta_opt) => {
                            if let Some(meta) = meta_opt {
                                ctrl.apply_meta(meta);
                                ctrl.reload_or_defer_if_viewer_open();
                            }
                            let msg = format!("Movido a la papelera: {name}");
                            if let Some(ui) = ctrl.ui.upgrade() {
                                ui.set_status_text(SharedString::from(msg.as_str()));
                            }
                            ctrl.show_gallery_toast(msg);
                        }
                        Err(e) => {
                            let msg = format!("Error: {e}");
                            if let Some(ui) = ctrl.ui.upgrade() {
                                ui.set_status_text(SharedString::from(msg.as_str()));
                            }
                            ctrl.show_gallery_toast(msg);
                        }
                    });
                });
            }
            Some(TrashTarget::FromViewer {
                index,
                entry,
                load_gen: trash_gen,
            }) => {
                let is_video = entry.media_type == "video";
                let load_gen_atomic = self.viewer.borrow().load_gen_atomic.clone();
                if is_video {
                    self.mpv.pause_only();
                }
                let path = entry.path;
                let path_err = path.clone();
                let name = entry.name;
                let mpv = self.mpv.clone();
                let db = self.db.clone();
                self.rt.spawn(async move {
                    let res =
                        tokio::task::spawn_blocking(move || -> Result<Option<AppMeta>, String> {
                            if is_video
                                && load_gen_atomic.load(std::sync::atomic::Ordering::Acquire)
                                    == trash_gen
                            {
                                mpv.stop_sync();
                            }
                            trash_item(&path)?;
                            Ok(db.sync_changed_paths(vec![path])?.1)
                        })
                        .await
                        .map_err(|e| e.to_string())
                        .and_then(|r| r);

                    run_on_ui(move |ctrl| match res {
                        Ok(meta_opt) => {
                            let msg = format!("Movido a la papelera: {name}");
                            let (viewer_open, same_gen) = {
                                let v = ctrl.viewer.borrow();
                                (v.open, v.open && v.load_gen == trash_gen)
                            };
                            if let Some(meta) = meta_opt {
                                ctrl.apply_meta(meta);
                            }
                            if same_gen {
                                ctrl.nav.borrow_mut().pending_viewer_reopen =
                                    Some((index, msg));
                                ctrl.reload_current_view(true);
                            } else if viewer_open {
                                ctrl.nav.borrow_mut().pending_view_reload = true;
                                ctrl.show_viewer_toast(msg);
                            } else {
                                if let Some(ui) = ctrl.ui.upgrade() {
                                    ui.set_status_text(SharedString::from(msg));
                                }
                                ctrl.reload_current_view(true);
                            }
                        }
                        Err(e) => {
                            let (viewer_open, same_video, vol, muted, looping) = {
                                let v = ctrl.viewer.borrow();
                                let same = v.open
                                    && v.load_gen == trash_gen
                                    && is_video
                                    && v.entry.as_ref().is_some_and(|en| en.path == path_err);
                                (v.open, same, v.mpv_volume, v.mpv_muted, v.mpv_loop)
                            };
                            if viewer_open {
                                if same_video {
                                    let pb_gen = ctrl.mpv.load_file(&path_err, vol, muted, looping);
                                    ctrl.viewer.borrow_mut().mpv_playback_gen = pb_gen;
                                    ctrl.sync_mpv_bounds();
                                }
                                ctrl.show_viewer_toast(format!("Error: {e}"));
                                if let Some(ui) = ctrl.ui.upgrade() {
                                    ui.invoke_focus_viewer();
                                }
                            } else if let Some(ui) = ctrl.ui.upgrade() {
                                ui.set_status_text(format!("Error: {e}").into());
                            }
                        }
                    });
                });
            }
            Some(TrashTarget::Batch { count, resolved }) => {
                self.execute_batch_trash(count, resolved);
            }
            Some(TrashTarget::RemoveLibrary { id }) => {
                self.remove_library_id(id);
            }
            None => {}
        }
    }

    // =========================================================================
    // ACCIONES EN LOTE (Selección múltiple con resolución O(k log N) por rowid)
    // =========================================================================

    pub(super) fn batch_toggle_favorites(&self) {
        let (count, resolved) = self.grid.resolve_current_selection();
        if count == 0 {
            return;
        }
        let target_fav = !self
            .ui
            .upgrade()
            .map(|u| u.get_selected_all_fav())
            .unwrap_or(false);
        let is_favs_view = self.nav.borrow().query.view_mode == crate::db::ViewMode::Favs;
        let db = self.db.clone();

        self.rt.spawn(async move {
            let res = tokio::task::spawn_blocking(move || -> Result<Vec<String>, String> {
                let paths = match resolved {
                    SelectedResolution::Paths(p) => p,
                    SelectedResolution::RowIds(ids) => db.query_paths_by_rowids(&ids)?,
                };
                db.set_favorites_batch(&paths, target_fav)?;
                Ok(paths)
            })
            .await;

            run_on_ui(move |ctrl| match res {
                Ok(Ok(paths)) => {
                    let count = paths.len();
                    {
                        let nav = ctrl.nav.borrow();
                        let mut favs = nav.favorites.borrow_mut();
                        for p in &paths {
                            if target_fav {
                                favs.insert(p.clone());
                            } else {
                                favs.remove(p);
                            }
                        }
                    }
                    ctrl.grid.notify_visible_media_rows();
                    ctrl.sync_selection_ui();
                    if let Some(ui) = ctrl.ui.upgrade() {
                        let msg = if target_fav {
                            if count == 1 {
                                "1 elemento añadido a favoritos".to_string()
                            } else {
                                format!("{count} elementos añadidos a favoritos")
                            }
                        } else if count == 1 {
                            "1 elemento quitado de favoritos".to_string()
                        } else {
                            format!("{count} elementos quitados de favoritos")
                        };
                        ui.set_status_text(SharedString::from(msg.as_str()));
                        ctrl.show_gallery_toast(msg);
                    }
                    if is_favs_view {
                        ctrl.reload_or_defer_if_viewer_open();
                    }
                }
                Ok(Err(err)) => {
                    let msg = format!("Error actualizando favoritos: {err}");
                    if let Some(ui) = ctrl.ui.upgrade() {
                        ui.set_status_text(SharedString::from(msg.as_str()));
                    }
                    ctrl.show_gallery_toast(msg);
                }
                Err(_) => {}
            });
        });
    }

    pub(super) fn batch_move_selected(&self) {
        let (count, resolved) = self.grid.resolve_current_selection();
        if count == 0 {
            return;
        }
        let stop_mpv = self.mpv.is_started() && !self.viewer.borrow().open;
        let mpv = self.mpv.clone();
        let db = self.db.clone();

        self.rt.spawn(async move {
            let Some(dest_handle) = rfd::AsyncFileDialog::new()
                .set_title(if count == 1 {
                    "Mover 1 elemento a...".to_string()
                } else {
                    format!("Mover {count} elementos a...")
                })
                .pick_folder()
                .await
            else {
                return;
            };
            let dest_str = dest_handle.path().to_string_lossy().to_string();

            run_on_ui(move |ctrl| {
                if let Some(ui) = ctrl.ui.upgrade() {
                    let msg = if count == 1 {
                        "Moviendo 1 elemento...".to_string()
                    } else {
                        format!("Moviendo {count} elementos...")
                    };
                    ui.set_status_text(msg.into());
                }
            });

            let res = tokio::task::spawn_blocking(
                move || -> Result<(usize, usize, Option<AppMeta>), String> {
                    if stop_mpv {
                        mpv.stop_sync();
                    }
                    let paths = match resolved {
                        SelectedResolution::Paths(p) => p,
                        SelectedResolution::RowIds(ids) => db.query_paths_by_rowids(&ids)?,
                    };
                    let mut moved_ok = 0usize;
                    let mut failed = 0usize;
                    let mut sync_paths = Vec::with_capacity(paths.len() * 2);

                    for old_p in paths {
                        match move_item(&old_p, &dest_str) {
                            Ok(new_p) => {
                                let _ = db.migrate_path_refs(&old_p, &new_p);
                                sync_paths.push(old_p);
                                sync_paths.push(new_p);
                                moved_ok += 1;
                            }
                            Err(_) => failed += 1,
                        }
                    }

                    let meta = if !sync_paths.is_empty() {
                        db.sync_changed_paths(sync_paths)?.1
                    } else {
                        None
                    };
                    Ok((moved_ok, failed, meta))
                },
            )
            .await;

            run_on_ui(move |ctrl| match res {
                Ok(Ok((moved_ok, failed, meta_opt))) => {
                    ctrl.clear_selection();
                    if let Some(meta) = meta_opt {
                        ctrl.apply_meta(meta);
                        ctrl.reload_or_defer_if_viewer_open();
                    }
                    if let Some(ui) = ctrl.ui.upgrade() {
                        let base = if moved_ok == 1 {
                            "Movido 1 elemento".to_string()
                        } else {
                            format!("Movidos {moved_ok} elementos")
                        };
                        let msg = if failed == 0 {
                            base
                        } else {
                            format!("{base} ({failed} con error)")
                        };
                        ui.set_status_text(msg.into());
                    }
                }
                Ok(Err(err)) => {
                    if let Some(ui) = ctrl.ui.upgrade() {
                        ui.set_status_text(format!("Error moviendo elementos: {err}").into());
                    }
                }
                Err(_) => {}
            });
        });
    }

    pub(super) fn execute_batch_trash(&self, count: usize, resolved: SelectedResolution) {
        if count == 0 {
            return;
        }
        let stop_mpv = self.mpv.is_started() && !self.viewer.borrow().open;
        let mpv = self.mpv.clone();
        let db = self.db.clone();

        if let Some(ui) = self.ui.upgrade() {
            let msg = if count == 1 {
                "Enviando 1 elemento a la papelera...".to_string()
            } else {
                format!("Enviando {count} elementos a la papelera...")
            };
            ui.set_status_text(msg.into());
        }

        self.rt.spawn(async move {
            let res = tokio::task::spawn_blocking(
                move || -> Result<(usize, usize, Option<AppMeta>), String> {
                    if stop_mpv {
                        mpv.stop_sync();
                    }
                    let paths = match resolved {
                        SelectedResolution::Paths(p) => p,
                        SelectedResolution::RowIds(ids) => db.query_paths_by_rowids(&ids)?,
                    };
                    let mut trashed_ok = 0usize;
                    let mut failed = 0usize;
                    let mut removed_paths = Vec::with_capacity(paths.len());

                    for p in paths {
                        match trash_item(&p) {
                            Ok(()) => {
                                removed_paths.push(p);
                                trashed_ok += 1;
                            }
                            Err(_) => failed += 1,
                        }
                    }

                    let meta = if !removed_paths.is_empty() {
                        db.sync_changed_paths(removed_paths)?.1
                    } else {
                        None
                    };
                    Ok((trashed_ok, failed, meta))
                },
            )
            .await;

            run_on_ui(move |ctrl| match res {
                Ok(Ok((trashed_ok, failed, meta_opt))) => {
                    ctrl.clear_selection();
                    if let Some(meta) = meta_opt {
                        ctrl.apply_meta(meta);
                        ctrl.reload_or_defer_if_viewer_open();
                    }
                    if let Some(ui) = ctrl.ui.upgrade() {
                        let base = if trashed_ok == 1 {
                            "Movido 1 elemento a la papelera".to_string()
                        } else {
                            format!("Movidos {trashed_ok} elementos a la papelera")
                        };
                        let msg = if failed == 0 {
                            base
                        } else {
                            format!("{base} ({failed} con error)")
                        };
                        ui.set_status_text(SharedString::from(msg.as_str()));
                        ctrl.show_gallery_toast(msg);
                    }
                }
                Ok(Err(err)) => {
                    let msg = format!("Error moviendo a la papelera: {err}");
                    if let Some(ui) = ctrl.ui.upgrade() {
                        ui.set_status_text(SharedString::from(msg.as_str()));
                    }
                    ctrl.show_gallery_toast(msg);
                }
                Err(_) => {}
            });
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_rename_input_live_behaves_correctly_for_ui() {
        // Campo vacío: el botón Guardar se deshabilita sin mostrar error intrusivo.
        assert_eq!(validate_rename_input_live(""), None);
        // Nombres válidos
        assert_eq!(validate_rename_input_live("vacaciones_2025.jpg"), None);
        assert_eq!(validate_rename_input_live("Foto año nuevo.png"), None);

        // Nombres inválidos muestran error en línea inmediato
        assert!(validate_rename_input_live("   ").is_some());
        assert!(validate_rename_input_live("..").is_some());
        assert!(validate_rename_input_live("sub/foto.jpg").is_some());
        assert!(validate_rename_input_live("sub\\foto.jpg").is_some());
        assert!(validate_rename_input_live("foto\0.jpg").is_some());

        #[cfg(target_os = "windows")]
        {
            for bad in ["foto:1.jpg", "foto?.jpg", "foto*.jpg", "foto.jpg.", "CON.jpg", "nul"] {
                assert!(
                    validate_rename_input_live(bad).is_some(),
                    "Debió devolver error inline para {bad:?}"
                );
            }
        }
    }

    #[test]
    fn format_remove_library_message_mentions_name_and_disk_safety() {
        let msg = format_remove_library_message("Mis Fotos");
        assert!(msg.contains("Mis Fotos"));
        assert!(msg.contains("no se eliminarán"));
    }
}
