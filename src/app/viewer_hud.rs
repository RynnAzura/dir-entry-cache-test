use crate::FilmstripItem;
use crate::gpu_viewer::{copy_image_file_to_clipboard, copy_rgba_to_clipboard};
use crate::media_decode::is_gif_path;
use crate::metadata::read_metadata_sync;
use slint::{Image, Model, SharedString, TimerMode};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::helpers::{LiveViewerMeta, build_viewer_meta_struct};
use super::{
    AppController, FILMSTRIP_RADIUS, HUD_HIDE_DELAY_MS, ViewerState, run_on_ui, with_ui_ctrl,
};

const HUD_BUMP_THROTTLE_MS: u64 = 180;

/// Instantánea de contexto para la máquina de estados de auto-ocultado del HUD y del cursor.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct HudAutoHideContext {
    pub(super) viewer_open: bool,
    pub(super) is_video: bool,
    pub(super) is_playing: bool,
    pub(super) panning: bool,
    pub(super) scrubbing_seek: bool,
    pub(super) dragging_volume: bool,
    pub(super) info_open: bool,
    pub(super) ctx_menu_open: bool,
    pub(super) track_menu_open: bool,
    pub(super) pointer_in_hud_zone: bool,
}

impl HudAutoHideContext {
    /// El HUD y el cursor únicamente se auto-ocultan cuando hay un video reproduciéndose
    /// activamente y no hay hover sobre controles, arrastres activos ni paneles/menús abiertos.
    #[inline]
    pub(super) fn can_auto_hide(self) -> bool {
        self.viewer_open
            && self.is_video
            && self.is_playing
            && !self.panning
            && !self.scrubbing_seek
            && !self.dragging_volume
            && !self.info_open
            && !self.ctx_menu_open
            && !self.track_menu_open
            && !self.pointer_in_hud_zone
    }

    fn from_viewer(v: &ViewerState) -> Self {
        let is_video = v.entry.as_ref().is_some_and(|e| e.media_type == "video");
        Self {
            viewer_open: v.open,
            is_video,
            is_playing: is_video && !v.mpv_paused,
            panning: v.panning,
            scrubbing_seek: v.mpv_scrubbing,
            dragging_volume: v.mpv_vol_dragging,
            info_open: v.info_open,
            ctx_menu_open: v.ctx_menu_open,
            track_menu_open: !v.track_menu_kind.is_empty(),
            pointer_in_hud_zone: v.pointer_in_hud_zone,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum HudTimerCmd {
    None,
    Restart,
    Stop,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct HudTransition {
    pub(super) became_visible: bool,
    pub(super) became_hidden: bool,
    pub(super) timer: HudTimerCmd,
}

pub(super) fn is_pointer_in_hud_zone(
    pointer_y: f32,
    stage_h: f32,
    is_video: bool,
    is_gif: bool,
    has_filmstrip: bool,
) -> bool {
    if pointer_y < 0.0 {
        return false;
    }
    let bottom_zone = if is_video {
        if has_filmstrip { 196.0 } else { 118.0 }
    } else if is_gif {
        if has_filmstrip { 178.0 } else { 108.0 }
    } else if has_filmstrip {
        148.0
    } else {
        76.0
    };
    pointer_y <= 64.0 || pointer_y >= (stage_h - bottom_zone)
}

pub(super) fn eval_hud_bump(
    hud_visible: &mut bool,
    ctx: HudAutoHideContext,
    force_show: bool,
    zone_changed: bool,
    elapsed_since_bump: Duration,
) -> HudTransition {
    if !ctx.viewer_open {
        return HudTransition {
            became_visible: false,
            became_hidden: false,
            timer: HudTimerCmd::Stop,
        };
    }

    let was_visible = *hud_visible;
    let can_hide = ctx.can_auto_hide();

    // Si ya está visible, no hubo cambio de zona ni interacción forzada y estamos dentro
    // de la ventana de throttle, evitamos reiniciar el temporizador en cada píxel.
    if was_visible
        && !force_show
        && !zone_changed
        && can_hide
        && elapsed_since_bump < Duration::from_millis(HUD_BUMP_THROTTLE_MS)
    {
        return HudTransition {
            became_visible: false,
            became_hidden: false,
            timer: HudTimerCmd::None,
        };
    }

    *hud_visible = true;
    HudTransition {
        became_visible: !was_visible,
        became_hidden: false,
        timer: if can_hide {
            HudTimerCmd::Restart
        } else {
            HudTimerCmd::Stop
        },
    }
}

pub(super) fn eval_hud_timer_fired(
    hud_visible: &mut bool,
    ctx: HudAutoHideContext,
) -> HudTransition {
    if !ctx.viewer_open || !*hud_visible {
        return HudTransition {
            became_visible: false,
            became_hidden: false,
            timer: HudTimerCmd::None,
        };
    }
    if !ctx.can_auto_hide() {
        return HudTransition {
            became_visible: false,
            became_hidden: false,
            timer: HudTimerCmd::None,
        };
    }
    *hud_visible = false;
    HudTransition {
        became_visible: false,
        became_hidden: true,
        timer: HudTimerCmd::None,
    }
}

impl AppController {
    pub(super) fn show_viewer_toast(&self, msg: String) {
        if let Some(ui) = self.ui.upgrade() {
            ui.set_viewer_toast(SharedString::from(msg));
        }
        let ui_weak = self.ui.clone();
        self.timers.toast.start(
            TimerMode::SingleShot,
            Duration::from_millis(1800),
            move || {
                if let Some(ui) = ui_weak.upgrade() {
                    ui.set_viewer_toast(SharedString::default());
                }
            },
        );
    }

    fn apply_hud_transition(&self, tr: HudTransition) {
        if tr.became_visible {
            if let Some(ui) = self.ui.upgrade() {
                ui.set_viewer_hud_visible(true);
            }
            self.sync_mpv_hud_progress_now();
        } else if tr.became_hidden
            && let Some(ui) = self.ui.upgrade()
        {
            ui.set_viewer_hud_visible(false);
        }

        match tr.timer {
            HudTimerCmd::Restart => {
                self.timers.hud_hide.start(
                    TimerMode::SingleShot,
                    Duration::from_millis(HUD_HIDE_DELAY_MS),
                    || {
                        with_ui_ctrl(|ctrl| ctrl.try_auto_hide_hud());
                    },
                );
            }
            HudTimerCmd::Stop => {
                self.timers.hud_hide.stop();
            }
            HudTimerCmd::None => {}
        }
    }

    pub(super) fn set_viewer_ctx_menu_open(&self, open: bool) {
        {
            let mut v = self.viewer.borrow_mut();
            v.ctx_menu_open = open;
        }
        self.bump_viewer_hud(true, None);
    }

    pub(super) fn set_mpv_vol_dragging(&self, dragging: bool) {
        {
            let mut v = self.viewer.borrow_mut();
            v.mpv_vol_dragging = dragging;
        }
        self.bump_viewer_hud(true, None);
    }

    pub(super) fn on_video_paused_changed(&self, paused: bool) {
        let tr = {
            let mut v = self.viewer.borrow_mut();
            v.mpv_paused = paused;
            let ctx = HudAutoHideContext::from_viewer(&v);
            let elapsed = v.hud_last_bump.elapsed();
            let tr = eval_hud_bump(&mut v.hud_visible, ctx, true, true, elapsed);
            v.hud_last_bump = Instant::now();
            tr
        };
        self.apply_hud_transition(tr);
    }

    pub(super) fn bump_viewer_hud(&self, force_show: bool, pointer_y: Option<f32>) {
        let total_files = self.grid.total_files();
        let tr = {
            let mut v = self.viewer.borrow_mut();
            if !v.open {
                return;
            }
            let is_vid = v.entry.as_ref().is_some_and(|e| e.media_type == "video");
            let has_filmstrip = v.filmstrip_open && total_files > 1;
            let prev_zone = v.pointer_in_hud_zone;
            if let Some(py) = pointer_y {
                v.pointer_in_hud_zone = is_pointer_in_hud_zone(
                    py,
                    v.stage_h,
                    is_vid,
                    v.gif_anim.is_some(),
                    has_filmstrip,
                );
            }
            let zone_changed = v.pointer_in_hud_zone != prev_zone;
            let ctx = HudAutoHideContext::from_viewer(&v);
            let elapsed = v.hud_last_bump.elapsed();
            let tr = eval_hud_bump(&mut v.hud_visible, ctx, force_show, zone_changed, elapsed);
            if tr.became_visible || tr.timer != HudTimerCmd::None {
                v.hud_last_bump = Instant::now();
            }
            tr
        };

        self.apply_hud_transition(tr);
    }

    fn try_auto_hide_hud(&self) {
        let tr = {
            let mut v = self.viewer.borrow_mut();
            let ctx = HudAutoHideContext::from_viewer(&v);
            eval_hud_timer_fired(&mut v.hud_visible, ctx)
        };
        self.apply_hud_transition(tr);
    }

    pub(super) fn refresh_filmstrip(&self) {
        let (open, filmstrip_open, cur_idx) = {
            let v = self.viewer.borrow();
            (v.open, v.filmstrip_open, v.index)
        };

        if !open || !filmstrip_open {
            let model = {
                let mut v = self.viewer.borrow_mut();
                v.filmstrip_keys.clear();
                v.filmstrip_slot_keys.clear();
                v.filmstrip_model.clone()
            };
            model.set_vec(Vec::new());
            return;
        }

        let total = self.grid.total_files();
        if total <= 1 {
            let model = {
                let mut v = self.viewer.borrow_mut();
                v.filmstrip_keys.clear();
                v.filmstrip_slot_keys.clear();
                v.filmstrip_model.clone()
            };
            model.set_vec(Vec::new());
            return;
        }

        let win = total.min(FILMSTRIP_RADIUS * 2 + 1);
        let start = if cur_idx < FILMSTRIP_RADIUS {
            0
        } else if cur_idx + FILMSTRIP_RADIUS >= total {
            total - win
        } else {
            cur_idx - FILMSTRIP_RADIUS
        };
        let end = start + win;

        self.grid.ensure_page_loaded(start);
        self.grid.ensure_page_loaded(end - 1);

        let mut items = Vec::with_capacity(win);
        let mut slot_keys = Vec::with_capacity(win);
        let mut keys = HashSet::with_capacity(win);

        for i in start..end {
            if let Some(entry) = self.grid.get_media_at(i) {
                let (img_opt, key) = self.grid.lookup_or_request_extra_thumb(&entry);
                keys.insert(key);
                slot_keys.push(Some(key));
                let (has_thumb, thumb) = match img_opt {
                    Some(img) => (true, img),
                    None => (false, Image::default()),
                };
                let is_gif = entry.mime_type == "image/gif" || is_gif_path(Path::new(&entry.path));
                items.push(FilmstripItem {
                    media_index: i as i32,
                    title: SharedString::from(entry.name.as_str()),
                    active: i == cur_idx,
                    is_video: entry.media_type == "video",
                    is_gif,
                    has_thumb,
                    thumb,
                });
            } else {
                slot_keys.push(None);
                items.push(FilmstripItem {
                    media_index: i as i32,
                    title: SharedString::default(),
                    active: i == cur_idx,
                    is_video: false,
                    is_gif: false,
                    has_thumb: false,
                    thumb: Image::default(),
                });
            }
        }

        let model = {
            let mut v = self.viewer.borrow_mut();
            v.filmstrip_keys = keys;
            v.filmstrip_slot_keys = slot_keys;
            v.filmstrip_model.clone()
        };
        model.set_vec(items);
    }

    pub(super) fn update_filmstrip_thumb(&self, key: u128, img: &Image) {
        let (model, slots) = {
            let v = self.viewer.borrow();
            if !v.filmstrip_keys.contains(&key) {
                return;
            }
            let slots: Vec<usize> = v
                .filmstrip_slot_keys
                .iter()
                .enumerate()
                .filter_map(|(i, k)| (*k == Some(key)).then_some(i))
                .collect();
            (v.filmstrip_model.clone(), slots)
        };
        for i in slots {
            if let Some(mut item) = model.row_data(i) {
                item.has_thumb = true;
                item.thumb = img.clone();
                model.set_row_data(i, item);
            }
        }
    }

    pub(super) fn toggle_viewer_filmstrip(&self) {
        let next = {
            let mut v = self.viewer.borrow_mut();
            v.filmstrip_open = !v.filmstrip_open;
            v.filmstrip_open
        };
        if let Some(ui) = self.ui.upgrade() {
            ui.set_viewer_filmstrip_open(next);
        }
        self.save_setting_bg("viewer_filmstrip_open", next.to_string());
        self.refresh_filmstrip();
        self.bump_viewer_hud(true, None);
    }

    pub(super) fn copy_current_image_to_clipboard(&self) {
        let (entry_opt, user_rot, flip_x, gif_frame) = {
            let v = self.viewer.borrow();
            if !v.open {
                return;
            }
            let gf = v
                .gif_anim
                .as_ref()
                .filter(|anim| v.gif_frame_idx < anim.frames.len())
                .map(|anim| (anim.clone(), v.gif_frame_idx));
            (v.entry.clone(), v.rotation, v.flip_x, gf)
        };

        let Some(entry) = entry_opt else {
            return;
        };
        if entry.media_type == "video" {
            self.show_viewer_toast("Copiar imagen solo está disponible para fotos".into());
            return;
        }

        let max_dim = self.gpu_viewer.max_texture_dim();
        let path_bg = PathBuf::from(&entry.path);

        self.rt.spawn(async move {
            let res = tokio::task::spawn_blocking(move || match gif_frame {
                Some((anim, frame_idx)) => {
                    let f = &anim.frames[frame_idx];
                    copy_rgba_to_clipboard(
                        anim.width,
                        anim.height,
                        f.rgba.clone(),
                        0,
                        user_rot,
                        flip_x,
                        anim.has_alpha,
                    )
                }
                None => copy_image_file_to_clipboard(&path_bg, max_dim, user_rot, flip_x),
            })
            .await
            .map_err(|e| e.to_string())
            .and_then(|r| r);

            run_on_ui(move |ctrl| match res {
                Ok(()) => ctrl.show_viewer_toast("Imagen copiada al portapapeles".into()),
                Err(err) => ctrl.show_viewer_toast(format!("Error al copiar: {err}")),
            });
        });
    }

    pub(super) fn copy_current_path_to_clipboard(&self) {
        let path_opt = self.viewer.borrow().entry.as_ref().map(|e| e.path.clone());
        let Some(path) = path_opt else {
            return;
        };
        self.rt.spawn(async move {
            let res = tokio::task::spawn_blocking(move || -> Result<(), String> {
                let mut cb = arboard::Clipboard::new()
                    .map_err(|e| format!("Portapapeles no disponible: {e}"))?;
                cb.set_text(path)
                    .map_err(|e| format!("Error copiando ruta: {e}"))
            })
            .await
            .map_err(|e| e.to_string())
            .and_then(|r| r);

            run_on_ui(move |ctrl| match res {
                Ok(()) => ctrl.show_viewer_toast("Ruta copiada al portapapeles".into()),
                Err(err) => ctrl.show_viewer_toast(format!("Error al copiar: {err}")),
            });
        });
    }

    fn collect_live_meta(v: &ViewerState) -> LiveViewerMeta {
        LiveViewerMeta {
            width: (v.img_w > 0).then_some(v.img_w),
            height: (v.img_h > 0).then_some(v.img_h),
            duration_secs: (v.mpv_duration > 0.0).then_some(v.mpv_duration),
            video_codec: v.mpv_video_codec.clone(),
            audio_codec: v.mpv_audio_codec.clone(),
            fps: v.mpv_fps,
            gif_frames: v.gif_anim.as_ref().map(|a| a.frames.len()),
            gif_duration_ms: v.gif_anim.as_ref().map(|a| a.total_duration_ms),
        }
    }

    pub(super) fn refresh_live_meta_if_open(&self) {
        let vm_opt = {
            let mut v = self.viewer.borrow_mut();
            if !v.open || !v.info_open {
                return;
            }
            let Some(entry) = v.entry.clone() else {
                return;
            };
            let key = format!("{}|{}|{}", entry.path, entry.last_modified, entry.size);
            let cached = v.exif_cache.get(&key);
            let live = Self::collect_live_meta(&v);
            Some(build_viewer_meta_struct(
                &entry,
                cached.as_ref(),
                Some(&live),
            ))
        };
        if let Some(vm) = vm_opt
            && let Some(ui) = self.ui.upgrade()
        {
            ui.set_viewer_meta(vm);
        }
    }

    pub(super) fn load_exif_if_open(&self) {
        let (open, entry_opt, gen_id, cached, live) = {
            let mut v = self.viewer.borrow_mut();
            let key = v
                .entry
                .as_ref()
                .map(|e| format!("{}|{}|{}", e.path, e.last_modified, e.size));
            let cached = key.as_deref().and_then(|k| v.exif_cache.get(k));
            let live = Self::collect_live_meta(&v);
            (v.info_open, v.entry.clone(), v.load_gen, cached, live)
        };
        let Some(entry) = entry_opt else {
            return;
        };
        if !open {
            return;
        }

        if let Some(meta) = cached {
            if let Some(ui) = self.ui.upgrade() {
                ui.set_viewer_meta(build_viewer_meta_struct(&entry, Some(&meta), Some(&live)));
            }
            return;
        }

        if let Some(ui) = self.ui.upgrade() {
            ui.set_viewer_meta(build_viewer_meta_struct(&entry, None, Some(&live)));
        }

        let cache_key = format!("{}|{}|{}", entry.path, entry.last_modified, entry.size);
        let path_bg = entry.path.clone();
        let mtype_bg = entry.media_type.clone();
        let mime_bg = entry.mime_type.clone();
        self.rt.spawn(async move {
            let res = tokio::task::spawn_blocking(move || {
                read_metadata_sync(&path_bg, &mtype_bg, &mime_bg)
            })
            .await;
            if let Ok(Ok(meta)) = res {
                run_on_ui(move |ctrl| {
                    let viewer_meta_opt = {
                        let mut v = ctrl.viewer.borrow_mut();
                        v.exif_cache.insert(cache_key, meta.clone());
                        if v.open && v.info_open && v.load_gen == gen_id {
                            let live_now = Self::collect_live_meta(&v);
                            v.entry.as_ref().map(|cur| {
                                build_viewer_meta_struct(cur, Some(&meta), Some(&live_now))
                            })
                        } else {
                            None
                        }
                    };
                    if let Some(vm) = viewer_meta_opt
                        && let Some(ui) = ctrl.ui.upgrade()
                    {
                        ui.set_viewer_meta(vm);
                    }
                });
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn playing_video_ctx() -> HudAutoHideContext {
        HudAutoHideContext {
            viewer_open: true,
            is_video: true,
            is_playing: true,
            panning: false,
            scrubbing_seek: false,
            dragging_volume: false,
            info_open: false,
            ctx_menu_open: false,
            track_menu_open: false,
            pointer_in_hud_zone: false,
        }
    }

    #[test]
    fn paused_video_and_static_image_never_auto_hide_and_resume_rearms_timer() {
        let mut hud_visible = true;

        // 1) Video en pausa: detiene el temporizador y el disparo del timer no oculta el HUD
        let mut ctx = playing_video_ctx();
        ctx.is_playing = false;
        assert!(!ctx.can_auto_hide());
        let tr_pause = eval_hud_bump(&mut hud_visible, ctx, true, true, Duration::from_secs(5));
        assert!(hud_visible);
        assert_eq!(tr_pause.timer, HudTimerCmd::Stop);

        let tr_tick = eval_hud_timer_fired(&mut hud_visible, ctx);
        assert!(hud_visible);
        assert!(!tr_tick.became_hidden);

        // 2) Reanudar reproducción vuelve a armar el temporizador y permite ocultar al vencer
        ctx.is_playing = true;
        assert!(ctx.can_auto_hide());
        let tr_resume = eval_hud_bump(&mut hud_visible, ctx, true, true, Duration::from_secs(1));
        assert!(hud_visible);
        assert_eq!(tr_resume.timer, HudTimerCmd::Restart);

        let tr_hide = eval_hud_timer_fired(&mut hud_visible, ctx);
        assert!(!hud_visible);
        assert!(tr_hide.became_hidden);

        // 3) Imagen estática nunca se auto-oculta
        let mut img_visible = true;
        let img_ctx = HudAutoHideContext {
            viewer_open: true,
            is_video: false,
            is_playing: false,
            ..Default::default()
        };
        assert!(!img_ctx.can_auto_hide());
        let tr_img = eval_hud_timer_fired(&mut img_visible, img_ctx);
        assert!(img_visible);
        assert!(!tr_img.became_hidden);
    }

    #[test]
    fn hover_on_controls_dragging_and_open_menus_prevent_auto_hide() {
        let blockers: [fn(&mut HudAutoHideContext); 6] = [
            |c| c.pointer_in_hud_zone = true,
            |c| c.scrubbing_seek = true,
            |c| c.dragging_volume = true,
            |c| c.info_open = true,
            |c| c.track_menu_open = true,
            |c| c.ctx_menu_open = true,
        ];

        for apply_blocker in blockers {
            let mut ctx = playing_video_ctx();
            apply_blocker(&mut ctx);
            assert!(!ctx.can_auto_hide());

            let mut hud_visible = true;
            let tr_bump = eval_hud_bump(&mut hud_visible, ctx, false, true, Duration::ZERO);
            assert!(hud_visible);
            assert_eq!(tr_bump.timer, HudTimerCmd::Stop);

            let tr_tick = eval_hud_timer_fired(&mut hud_visible, ctx);
            assert!(hud_visible);
            assert!(!tr_tick.became_hidden);
        }

        // Verificar cálculo de zonas HUD (barra superior, controles inferiores con/sin filmstrip)
        assert!(is_pointer_in_hud_zone(24.0, 800.0, true, false, false));
        assert!(!is_pointer_in_hud_zone(400.0, 800.0, true, false, false));
        assert!(is_pointer_in_hud_zone(720.0, 800.0, true, false, false));
        assert!(!is_pointer_in_hud_zone(650.0, 800.0, true, false, false));
        assert!(is_pointer_in_hud_zone(650.0, 800.0, true, false, true));
        assert!(!is_pointer_in_hud_zone(-1.0, 800.0, true, false, true));
    }

    #[test]
    fn free_pointer_movement_wakes_hidden_hud_and_zone_exit_bypasses_throttle() {
        let ctx = playing_video_ctx();
        let mut hud_visible = false;

        // Movimiento libre sobre el video mientras el HUD está oculto: despierta de inmediato y re-arma el timer
        let tr_wake = eval_hud_bump(
            &mut hud_visible,
            ctx,
            false,
            false,
            Duration::from_millis(10),
        );
        assert!(hud_visible);
        assert!(tr_wake.became_visible);
        assert_eq!(tr_wake.timer, HudTimerCmd::Restart);

        // Movimiento repetido dentro de la ventana de throttle sin cambio de zona no reinicia el timer
        let tr_throttled = eval_hud_bump(
            &mut hud_visible,
            ctx,
            false,
            false,
            Duration::from_millis(40),
        );
        assert!(!tr_throttled.became_visible);
        assert_eq!(tr_throttled.timer, HudTimerCmd::None);

        // Salir de la zona HUD (zone_changed = true) arma el timer incluso dentro del throttle
        let tr_exit = eval_hud_bump(
            &mut hud_visible,
            ctx,
            false,
            true,
            Duration::from_millis(40),
        );
        assert!(!tr_exit.became_visible);
        assert_eq!(tr_exit.timer, HudTimerCmd::Restart);

        // Teclado (force_show = true) también reinicia el timer aunque el HUD ya estuviera visible
        let tr_key = eval_hud_bump(
            &mut hud_visible,
            ctx,
            true,
            false,
            Duration::from_millis(20),
        );
        assert!(!tr_key.became_visible);
        assert_eq!(tr_key.timer, HudTimerCmd::Restart);
    }
}
