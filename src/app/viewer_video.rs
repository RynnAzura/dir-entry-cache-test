use crate::mpv_player::MpvSnapshot;
use slint::{ComponentHandle, SharedString};
use std::time::Instant;

use super::helpers::format_time;
use super::{AppController, run_on_ui};

impl AppController {
    /// Sincroniza el tamaño físico del lienzo de video (siempre 100 % borde a borde,
    /// sin recortar por barras HUD ni provocar saltos al mostrar/ocultar controles).
    pub(super) fn sync_mpv_bounds(&self) {
        let dpr = self.dpr();
        let (active_video, stage_w, stage_h, info_open, track_open) = {
            let v = self.viewer.borrow();
            let is_vid = v.open && v.entry.as_ref().is_some_and(|e| e.media_type == "video");
            (
                is_vid,
                v.stage_w,
                v.stage_h,
                v.info_open,
                !v.track_menu_kind.is_empty(),
            )
        };
        if !active_video {
            return;
        }
        let right_inset = if info_open {
            310.0
        } else if track_open {
            280.0
        } else {
            0.0
        };
        let avail_w = (stage_w - right_inset).max(2.0);
        let avail_h = stage_h.max(2.0);
        self.mpv.set_stage_visible(
            (avail_w * dpr).round().max(2.0) as u32,
            (avail_h * dpr).round().max(2.0) as u32,
        );
        if let Some(ui) = self.ui.upgrade() {
            ui.window().request_redraw();
        }
    }

    /// Solicita a Slint un nuevo frame para que `BeforeRendering` dibuje el cuadro OpenGL
    /// más reciente de `libmpv` directo en GPU (cero copias a CPU/RAM).
    pub(super) fn request_video_redraw(&self) {
        let Some(ui) = self.ui.upgrade() else {
            self.mpv.clear_frame_notify_pending();
            return;
        };
        if ui.window().is_minimized() || !ui.window().is_visible() {
            self.mpv.clear_frame_notify_pending();
            return;
        }
        ui.window().request_redraw();
    }

    /// Pre-inicializa el contexto `libmpv` en segundo plano para que la apertura
    /// del primer video sea instantánea sin congelar la UI.
    pub fn warmup_mpv_in_background(&self) {
        if self.mpv.is_started() {
            return;
        }
        let mpv_bg = self.mpv.clone();
        self.rt.spawn_blocking(move || {
            let _ = mpv_bg.init_render(
                |snap| {
                    run_on_ui(move |ctrl| {
                        ctrl.apply_mpv_snapshot(snap);
                    });
                },
                || {
                    run_on_ui(|ctrl| {
                        ctrl.request_video_redraw();
                    });
                },
            );
        });
    }

    pub(super) fn open_video_in_mpv(
        &self,
        path: &str,
        vol: i32,
        muted: bool,
        looping: bool,
        gen_id: u64,
    ) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };

        if self.mpv.is_started() {
            ui.set_viewer_loading(false);
            let pb_gen = self.mpv.load_file(path, vol, muted, looping);
            self.viewer.borrow_mut().mpv_playback_gen = pb_gen;
            self.sync_mpv_bounds();
            return;
        }

        ui.set_viewer_loading(true);
        let mpv_bg = self.mpv.clone();
        let path_bg = path.to_string();
        self.rt.spawn(async move {
            let init_res = tokio::task::spawn_blocking(move || {
                mpv_bg.init_render(
                    |snap| {
                        run_on_ui(move |ctrl| {
                            ctrl.apply_mpv_snapshot(snap);
                        });
                    },
                    || {
                        run_on_ui(|ctrl| {
                            ctrl.request_video_redraw();
                        });
                    },
                )
            })
            .await
            .map_err(|e| e.to_string())
            .and_then(|r| r);

            run_on_ui(move |ctrl| {
                let still_active = {
                    let v = ctrl.viewer.borrow();
                    v.open
                        && v.load_gen == gen_id
                        && v.entry.as_ref().is_some_and(|e| e.media_type == "video")
                };
                if !still_active {
                    return;
                }
                if let Some(ui) = ctrl.ui.upgrade() {
                    ui.set_viewer_loading(false);
                    match init_res {
                        Ok(()) => {
                            let pb_gen = ctrl.mpv.load_file(&path_bg, vol, muted, looping);
                            ctrl.viewer.borrow_mut().mpv_playback_gen = pb_gen;
                            ctrl.sync_mpv_bounds();
                        }
                        Err(err) => {
                            ui.set_mpv_error(SharedString::from(err));
                        }
                    }
                }
            });
        });
    }

    pub(super) fn toggle_mpv_loop(&self) -> bool {
        let next = {
            let mut v = self.viewer.borrow_mut();
            v.mpv_loop = !v.mpv_loop;
            v.mpv_loop
        };
        self.mpv.set_loop(next);
        if let Some(ui) = self.ui.upgrade() {
            ui.set_mpv_loop(next);
        }
        self.save_setting_bg("mpv_loop", next.to_string());
        self.show_viewer_toast(if next {
            "Bucle activado".into()
        } else {
            "Bucle desactivado".into()
        });
        self.bump_viewer_hud(true, None);
        next
    }

    pub(super) fn step_video_frame(&self, forward: bool) {
        {
            let mut v = self.viewer.borrow_mut();
            if !v.open || !v.entry.as_ref().is_some_and(|e| e.media_type == "video") {
                return;
            }
            v.mpv_paused = true;
        }
        if forward {
            self.mpv.frame_step();
        } else {
            self.mpv.frame_back_step();
        }
        if let Some(ui) = self.ui.upgrade() {
            ui.set_mpv_paused(true);
        }
        self.bump_viewer_hud(true, None);
    }

    pub(super) fn apply_mpv_snapshot(&self, snap: MpvSnapshot) {
        let now = Instant::now();
        let (
            is_active_video,
            hud_visible,
            paused_changed,
            allow_seek_ui,
            allow_vol_ui,
            live_res_update,
            meta_changed,
            elapsed_changed,
            dur_changed,
        ) = {
            let mut v = self.viewer.borrow_mut();
            let active = v.open
                && v.entry.as_ref().is_some_and(|e| e.media_type == "video")
                && (v.mpv_playback_gen == 0 || snap.playback_gen == v.mpv_playback_gen);
            let allow_seek = !v.mpv_scrubbing && now >= v.mpv_seek_grace_until;
            let allow_vol = !v.mpv_vol_dragging && now >= v.mpv_vol_grace_until;
            let mut res_update = None;
            let mut m_changed = false;
            let mut el_changed = false;
            let mut du_changed = false;
            let mut p_changed = None;
            if active {
                if v.mpv_paused != snap.paused {
                    v.mpv_paused = snap.paused;
                    p_changed = Some(snap.paused);
                }
                v.mpv_last_time_pos = snap.time_pos;
                if snap.duration > 0.0 && (v.mpv_duration - snap.duration).abs() >= 0.25 {
                    v.mpv_duration = snap.duration;
                    m_changed = true;
                }
                if allow_vol {
                    v.mpv_volume = snap.volume;
                    v.mpv_muted = snap.muted;
                }
                if v.mpv_video_codec != snap.video_codec {
                    v.mpv_video_codec = snap.video_codec.clone();
                    m_changed = true;
                }
                if v.mpv_audio_codec != snap.audio_codec {
                    v.mpv_audio_codec = snap.audio_codec.clone();
                    m_changed = true;
                }
                if v.mpv_fps != snap.fps {
                    v.mpv_fps = snap.fps;
                    m_changed = true;
                }
                if let (Some(vw), Some(vh)) = (snap.video_w, snap.video_h)
                    && vw > 0
                    && vh > 0
                    && (v.img_w != vw as u32 || v.img_h != vh as u32)
                {
                    v.img_w = vw as u32;
                    v.img_h = vh as u32;
                    res_update = Some(format!("{vw} × {vh}"));
                    m_changed = true;
                }
                if v.hud_visible && allow_seek {
                    let el_sec = snap.time_pos.max(0.0).floor() as i64;
                    let du_sec = snap.duration.max(0.0).floor() as i64;
                    if v.mpv_last_elapsed_sec != el_sec {
                        v.mpv_last_elapsed_sec = el_sec;
                        el_changed = true;
                    }
                    if v.mpv_last_duration_sec != du_sec {
                        v.mpv_last_duration_sec = du_sec;
                        du_changed = true;
                    }
                }
            }
            (
                active,
                v.hud_visible,
                p_changed,
                allow_seek,
                allow_vol,
                res_update,
                m_changed && v.info_open,
                el_changed,
                du_changed,
            )
        };
        if !is_active_video {
            return;
        }
        if let Some(paused) = paused_changed {
            self.on_video_paused_changed(paused);
        }
        if meta_changed {
            self.refresh_live_meta_if_open();
        }
        if let Some(ui) = self.ui.upgrade() {
            if let Some(res_str) = live_res_update {
                ui.set_viewer_resolution(SharedString::from(res_str));
            }
            if let Some(err_opt) = snap.error_update {
                match err_opt {
                    Some(msg) => {
                        self.mpv.pause_only();
                        ui.set_mpv_error(SharedString::from(msg));
                    }
                    None => {
                        ui.set_mpv_error(SharedString::default());
                    }
                }
            }
            ui.set_mpv_paused(snap.paused);
            if allow_vol_ui {
                ui.set_mpv_muted(snap.muted);
                ui.set_mpv_volume(snap.volume);
            }
            // Evitar asignaciones de cadenas y dirty-flags de Slint en cada tick mientras el HUD está oculto
            if hud_visible && allow_seek_ui {
                let pct = if snap.duration > 0.0 {
                    (snap.time_pos / snap.duration).clamp(0.0, 1.0) as f32
                } else {
                    0.0
                };
                ui.set_mpv_progress(pct);
                if elapsed_changed {
                    ui.set_mpv_elapsed_text(format_time(snap.time_pos).into());
                }
                if dur_changed {
                    ui.set_mpv_duration_text(format_time(snap.duration).into());
                    ui.set_mpv_duration_secs(snap.duration as f32);
                }
            }
        }
    }

    pub(super) fn sync_mpv_hud_progress_now(&self) {
        let state = {
            let mut v = self.viewer.borrow_mut();
            if !v.open || !v.entry.as_ref().is_some_and(|e| e.media_type == "video") {
                return;
            }
            let pos = v.mpv_last_time_pos.max(0.0);
            let dur = v.mpv_duration.max(0.0);
            v.mpv_last_elapsed_sec = pos.floor() as i64;
            v.mpv_last_duration_sec = dur.floor() as i64;
            (pos, dur)
        };
        if let Some(ui) = self.ui.upgrade() {
            let (pos, dur) = state;
            let pct = if dur > 0.0 {
                (pos / dur).clamp(0.0, 1.0) as f32
            } else {
                0.0
            };
            ui.set_mpv_progress(pct);
            ui.set_mpv_elapsed_text(format_time(pos).into());
            ui.set_mpv_duration_text(format_time(dur).into());
            ui.set_mpv_duration_secs(dur as f32);
        }
    }
}
