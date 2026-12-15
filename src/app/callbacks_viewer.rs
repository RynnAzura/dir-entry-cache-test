use crate::AppWindow;
use slint::{SharedString, TimerMode};
use std::rc::Weak;
use std::time::{Duration, Instant};

use super::helpers::format_time;
use super::{AppController, MPV_SPEEDS};

pub(super) fn register_viewer_callbacks(app: &AppWindow, ctrl: Weak<AppController>) {
    // --- Callbacks del visor GPU ---
    {
        let w = ctrl.clone();
        app.on_viewer_close(move || {
            if let Some(ctrl) = w.upgrade() {
                ctrl.close_viewer();
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_viewer_toggle_fullscreen(move || {
            if let Some(ctrl) = w.upgrade() {
                ctrl.toggle_viewer_fullscreen();
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_viewer_toggle_filmstrip(move || {
            if let Some(ctrl) = w.upgrade() {
                ctrl.toggle_viewer_filmstrip();
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_viewer_copy_image(move || {
            if let Some(ctrl) = w.upgrade() {
                ctrl.copy_current_image_to_clipboard();
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_viewer_copy_path(move || {
            if let Some(ctrl) = w.upgrade() {
                ctrl.copy_current_path_to_clipboard();
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_viewer_jump_to(move |idx| {
            if let Some(ctrl) = w.upgrade()
                && idx >= 0
            {
                ctrl.open_viewer_at(idx as usize);
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_viewer_pointer_activity(move |py| {
            if let Some(ctrl) = w.upgrade() {
                ctrl.bump_viewer_hud(false, Some(py));
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_viewer_ctx_state_changed(move |open| {
            if let Some(ctrl) = w.upgrade() {
                ctrl.set_viewer_ctx_menu_open(open);
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_viewer_navigate(move |dir| {
            if let Some(ctrl) = w.upgrade() {
                ctrl.navigate_viewer(dir);
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_viewer_stage_resized(move |sw, sh| {
            if let Some(ctrl) = w.upgrade() {
                let next_w = sw.max(1.0);
                let next_h = sh.max(1.0);
                let (open, is_video, changed) = {
                    let mut v = ctrl.viewer.borrow_mut();
                    let diff = (v.stage_w - next_w).abs() >= 0.5 || (v.stage_h - next_h).abs() >= 0.5;
                    if diff {
                        v.stage_w = next_w;
                        v.stage_h = next_h;
                        let (ntx, nty) = AppController::clamp_viewer_pan(&v, v.tx, v.ty, v.scale);
                        v.tx = ntx;
                        v.ty = nty;
                    }
                    (
                        v.open,
                        v.entry.as_ref().is_some_and(|e| e.media_type == "video"),
                        diff,
                    )
                };
                if open && changed {
                    ctrl.cancel_zoom_animation();
                    if is_video {
                        ctrl.sync_mpv_bounds();
                    } else {
                        ctrl.request_viewer_render();
                    }
                }
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_viewer_wheel(move |delta_y, mouse_x, mouse_y| {
            if let Some(ctrl) = w.upgrade() {
                let step = delta_y.clamp(-160.0, 160.0);
                let factor = (step * 0.0022_f32).exp();
                ctrl.zoom_viewer_by_smooth(factor, mouse_x, mouse_y, 105.0);
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_viewer_pan_start(move |mx, my| {
            if let Some(ctrl) = w.upgrade() {
                ctrl.cancel_zoom_animation();
                let started = {
                    let mut v = ctrl.viewer.borrow_mut();
                    let (lim_x, lim_y) = AppController::viewer_pan_limits(&v, v.scale);
                    if lim_x <= 0.5 && lim_y <= 0.5 {
                        v.panning = false;
                        false
                    } else {
                        v.panning = true;
                        v.pan_origin_x = mx - v.tx;
                        v.pan_origin_y = my - v.ty;
                        true
                    }
                };
                if started && let Some(ui) = ctrl.ui.upgrade() {
                    ui.set_viewer_dragging(true);
                }
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_viewer_pan_move(move |mx, my| {
            if let Some(ctrl) = w.upgrade() {
                let moved = {
                    let mut v = ctrl.viewer.borrow_mut();
                    if !v.panning {
                        false
                    } else {
                        let (ntx, nty) = AppController::clamp_viewer_pan(
                            &v,
                            mx - v.pan_origin_x,
                            my - v.pan_origin_y,
                            v.scale,
                        );
                        if (ntx - v.tx).abs() > 0.05 || (nty - v.ty).abs() > 0.05 {
                            v.tx = ntx;
                            v.ty = nty;
                            true
                        } else {
                            false
                        }
                    }
                };
                if moved {
                    ctrl.request_viewer_render();
                }
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_viewer_pan_end(move || {
            if let Some(ctrl) = w.upgrade() {
                ctrl.viewer.borrow_mut().panning = false;
                if let Some(ui) = ctrl.ui.upgrade() {
                    ui.set_viewer_dragging(false);
                }
                ctrl.bump_viewer_hud(true, None);
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_viewer_zoom_step(move |factor| {
            if let Some(ctrl) = w.upgrade() {
                let (cx, cy) = {
                    let v = ctrl.viewer.borrow();
                    let avail_w = (v.stage_w - if v.info_open { 310.0 } else { 0.0 }).max(1.0);
                    (avail_w * 0.5, v.stage_h * 0.5)
                };
                ctrl.zoom_viewer_by_smooth(factor, cx, cy, 145.0);
                ctrl.bump_viewer_hud(true, None);
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_viewer_fit_zoom(move || {
            if let Some(ctrl) = w.upgrade() {
                ctrl.fit_viewer_zoom();
                ctrl.bump_viewer_hud(true, None);
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_viewer_toggle_one_to_one(move |mx, my| {
            if let Some(ctrl) = w.upgrade() {
                ctrl.toggle_one_to_one(mx, my);
                ctrl.bump_viewer_hud(true, None);
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_viewer_rotate(move |delta| {
            if let Some(ctrl) = w.upgrade() {
                ctrl.cancel_zoom_animation();
                {
                    let mut v = ctrl.viewer.borrow_mut();
                    v.rotation = (v.rotation + delta).rem_euclid(4);
                    v.tx = 0.0;
                    v.ty = 0.0;
                }
                ctrl.render_viewer_now();
                ctrl.bump_viewer_hud(true, None);
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_viewer_flip_x_toggle(move || {
            if let Some(ctrl) = w.upgrade() {
                {
                    let mut v = ctrl.viewer.borrow_mut();
                    v.flip_x = !v.flip_x;
                }
                ctrl.render_viewer_now();
                ctrl.bump_viewer_hud(true, None);
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_viewer_toggle_info(move || {
            if let Some(ctrl) = w.upgrade() {
                ctrl.cancel_zoom_animation();
                let (next_open, is_video) = {
                    let mut v = ctrl.viewer.borrow_mut();
                    v.info_open = !v.info_open;
                    if v.info_open {
                        v.track_menu_kind.clear();
                    }
                    let (ntx, nty) = AppController::clamp_viewer_pan(&v, v.tx, v.ty, v.scale);
                    v.tx = ntx;
                    v.ty = nty;
                    (
                        v.info_open,
                        v.entry.as_ref().is_some_and(|e| e.media_type == "video"),
                    )
                };
                if let Some(ui) = ctrl.ui.upgrade() {
                    ui.set_viewer_info_open(next_open);
                    if next_open {
                        ui.set_mpv_track_menu_kind(SharedString::default());
                    }
                }
                if next_open {
                    ctrl.load_exif_if_open();
                }
                if is_video {
                    ctrl.sync_mpv_bounds();
                } else {
                    ctrl.render_viewer_now();
                }
                ctrl.bump_viewer_hud(true, None);
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_viewer_toggle_favorite(move || {
            if let Some(ctrl) = w.upgrade() {
                let path_opt = ctrl.viewer.borrow().entry.as_ref().map(|e| e.path.clone());
                if let Some(path) = path_opt {
                    let next_fav = ctrl.toggle_favorite_path(path);
                    ctrl.show_viewer_toast(if next_fav {
                        "Añadido a favoritos".into()
                    } else {
                        "Quitado de favoritos".into()
                    });
                }
                ctrl.bump_viewer_hud(true, None);
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_viewer_toggle_gif_pause(move || {
            if let Some(ctrl) = w.upgrade() {
                ctrl.toggle_gif_pause();
                ctrl.bump_viewer_hud(true, None);
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_gif_step(move |delta| {
            if let Some(ctrl) = w.upgrade() {
                ctrl.step_gif_frame(delta);
                ctrl.bump_viewer_hud(true, None);
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_gif_seek(move |ratio| {
            if let Some(ctrl) = w.upgrade() {
                ctrl.seek_gif_ratio(ratio);
                ctrl.bump_viewer_hud(true, None);
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_gif_cycle_speed(move || {
            if let Some(ctrl) = w.upgrade() {
                ctrl.cycle_gif_speed();
                ctrl.bump_viewer_hud(true, None);
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_gif_toggle_loop(move || {
            if let Some(ctrl) = w.upgrade() {
                ctrl.toggle_gif_loop();
                ctrl.bump_viewer_hud(true, None);
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_viewer_trash_current(move || {
            if let Some(ctrl) = w.upgrade() {
                ctrl.request_trash_from_viewer();
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_viewer_reveal_in_explorer(move || {
            if let Some(ctrl) = w.upgrade() {
                let path_opt = ctrl.viewer.borrow().entry.as_ref().map(|e| e.path.clone());
                if let Some(path) = path_opt {
                    ctrl.reveal_path_bg(path, true);
                }
            }
        });
    }

    // --- Callbacks del reproductor libmpv ---
    {
        let w = ctrl.clone();
        app.on_mpv_toggle_play(move || {
            if let Some(ctrl) = w.upgrade() {
                ctrl.viewer.borrow_mut().mpv_last_stage_click = None;
                let paused = ctrl.mpv.toggle_pause();
                if let Some(ui) = ctrl.ui.upgrade() {
                    ui.set_mpv_paused(paused);
                }
                ctrl.on_video_paused_changed(paused);
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_mpv_stage_clicked(move || {
            if let Some(ctrl) = w.upgrade() {
                let now = Instant::now();
                let (is_active_vid, is_double_click) = {
                    let mut v = ctrl.viewer.borrow_mut();
                    let active =
                        v.open && v.entry.as_ref().is_some_and(|e| e.media_type == "video");
                    let dbl = active
                        && v.mpv_last_stage_click
                            .is_some_and(|prev| now.duration_since(prev) <= Duration::from_millis(320));
                    if dbl {
                        v.mpv_last_stage_click = None;
                    } else if active {
                        v.mpv_last_stage_click = Some(now);
                    }
                    (active, dbl)
                };
                if !is_active_vid {
                    return;
                }
                // Respuesta instantánea (0 ms): el primer clic alterna pausa al instante y el
                // segundo clic (doble clic) revierte ese cambio y alterna pantalla completa.
                let paused = ctrl.mpv.toggle_pause();
                if let Some(ui) = ctrl.ui.upgrade() {
                    ui.set_mpv_paused(paused);
                }
                ctrl.on_video_paused_changed(paused);
                if is_double_click {
                    ctrl.toggle_viewer_fullscreen();
                }
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_mpv_seek_start(move |ratio| {
            if let Some(ctrl) = w.upgrade() {
                let r = ratio.clamp(0.0, 1.0);
                let dur = {
                    let mut v = ctrl.viewer.borrow_mut();
                    v.mpv_scrubbing = true;
                    v.mpv_last_seek_sent = Instant::now();
                    v.mpv_duration
                };
                ctrl.bump_viewer_hud(true, None);
                if dur > 0.0 {
                    let target = dur * r as f64;
                    ctrl.mpv.seek_keyframes(target);
                    if let Some(ui) = ctrl.ui.upgrade() {
                        ui.set_mpv_progress(r);
                        ui.set_mpv_elapsed_text(format_time(target).into());
                        ui.set_mpv_duration_text(format_time(dur).into());
                    }
                }
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_mpv_seek_move(move |ratio| {
            if let Some(ctrl) = w.upgrade() {
                let r = ratio.clamp(0.0, 1.0);
                let (dur, should_send) = {
                    let mut v = ctrl.viewer.borrow_mut();
                    if !v.mpv_scrubbing {
                        return;
                    }
                    let send = v.mpv_last_seek_sent.elapsed() >= Duration::from_millis(25);
                    if send {
                        v.mpv_last_seek_sent = Instant::now();
                    }
                    (v.mpv_duration, send)
                };
                if dur > 0.0 {
                    let target = dur * r as f64;
                    if should_send {
                        ctrl.mpv.seek_keyframes(target);
                    }
                    if let Some(ui) = ctrl.ui.upgrade() {
                        ui.set_mpv_progress(r);
                        ui.set_mpv_elapsed_text(format_time(target).into());
                        ui.set_mpv_duration_text(format_time(dur).into());
                    }
                }
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_mpv_seek_end(move |ratio| {
            if let Some(ctrl) = w.upgrade() {
                let r = ratio.clamp(0.0, 1.0);
                let dur = {
                    let mut v = ctrl.viewer.borrow_mut();
                    if !v.mpv_scrubbing {
                        return;
                    }
                    v.mpv_scrubbing = false;
                    v.mpv_seek_grace_until = Instant::now() + Duration::from_millis(260);
                    v.mpv_duration
                };
                if dur > 0.0 {
                    let target = dur * r as f64;
                    ctrl.mpv.seek_absolute(target);
                    if let Some(ui) = ctrl.ui.upgrade() {
                        ui.set_mpv_progress(r);
                        ui.set_mpv_elapsed_text(format_time(target).into());
                        ui.set_mpv_duration_text(format_time(dur).into());
                    }
                }
                ctrl.bump_viewer_hud(true, None);
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_mpv_seek_relative(move |delta| {
            if let Some(ctrl) = w.upgrade() {
                ctrl.mpv.seek_relative(delta as f64);
                let txt = if delta < 0.0 {
                    format!("{} s", delta.round() as i32)
                } else {
                    format!("+{} s", delta.round() as i32)
                };
                ctrl.show_viewer_toast(txt);
                ctrl.bump_viewer_hud(true, None);
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_mpv_frame_step(move |delta| {
            if let Some(ctrl) = w.upgrade() {
                ctrl.step_video_frame(delta >= 0);
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_mpv_toggle_loop(move || {
            if let Some(ctrl) = w.upgrade() {
                ctrl.toggle_mpv_loop();
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_mpv_set_volume(move |vol| {
            if let Some(ctrl) = w.upgrade() {
                let clamped = vol.clamp(0, 100);
                let muted = clamped == 0;
                {
                    let mut v = ctrl.viewer.borrow_mut();
                    v.mpv_volume = clamped;
                    if clamped > 0 {
                        v.mpv_last_nonzero_volume = clamped;
                    }
                    v.mpv_muted = muted;
                    v.mpv_vol_grace_until = Instant::now() + Duration::from_millis(320);
                }
                ctrl.mpv.set_volume(clamped, muted);
                if let Some(ui) = ctrl.ui.upgrade() {
                    ui.set_mpv_volume(clamped);
                    ui.set_mpv_muted(muted);
                }

                let w_timer = w.clone();
                ctrl.timers.vol_save.start(
                    TimerMode::SingleShot,
                    Duration::from_millis(250),
                    move || {
                        if let Some(ctrl) = w_timer.upgrade() {
                            let (cur_vol, cur_muted) = {
                                let v = ctrl.viewer.borrow();
                                (v.mpv_volume, v.mpv_muted)
                            };
                            let db_vol = ctrl.db.clone();
                            ctrl.rt.spawn_blocking(move || {
                                let _ = db_vol.set_setting("mpv_volume", &cur_vol.to_string());
                                let _ = db_vol.set_setting("mpv_muted", &cur_muted.to_string());
                            });
                        }
                    },
                );
                ctrl.bump_viewer_hud(true, None);
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_mpv_vol_drag_changed(move |dragging| {
            if let Some(ctrl) = w.upgrade() {
                ctrl.set_mpv_vol_dragging(dragging);
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_mpv_toggle_mute(move || {
            if let Some(ctrl) = w.upgrade() {
                ctrl.timers.vol_save.stop();
                let (next_muted, restored_vol) = {
                    let mut v = ctrl.viewer.borrow_mut();
                    v.mpv_vol_grace_until = Instant::now() + Duration::from_millis(320);
                    let currently_silent = v.mpv_muted || v.mpv_volume == 0;
                    if currently_silent {
                        v.mpv_muted = false;
                        if v.mpv_volume == 0 {
                            let next_v = v.mpv_last_nonzero_volume.clamp(10, 100);
                            v.mpv_volume = next_v;
                            (false, Some(next_v))
                        } else {
                            (false, None)
                        }
                    } else {
                        if v.mpv_volume > 0 {
                            v.mpv_last_nonzero_volume = v.mpv_volume;
                        }
                        v.mpv_muted = true;
                        (true, None)
                    }
                };
                if let Some(vol) = restored_vol {
                    ctrl.mpv.set_volume(vol, false);
                    if let Some(ui) = ctrl.ui.upgrade() {
                        ui.set_mpv_volume(vol);
                        ui.set_mpv_muted(false);
                    }
                    ctrl.save_setting_bg("mpv_volume", vol.to_string());
                    ctrl.save_setting_bg("mpv_muted", "false".to_string());
                } else {
                    ctrl.mpv.set_mute(next_muted);
                    if let Some(ui) = ctrl.ui.upgrade() {
                        ui.set_mpv_muted(next_muted);
                    }
                    ctrl.save_setting_bg("mpv_muted", next_muted.to_string());
                }
                ctrl.bump_viewer_hud(true, None);
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_mpv_cycle_speed(move || {
            if let Some(ctrl) = w.upgrade() {
                let speed = {
                    let mut v = ctrl.viewer.borrow_mut();
                    v.mpv_speed_idx = (v.mpv_speed_idx + 1) % MPV_SPEEDS.len();
                    MPV_SPEEDS[v.mpv_speed_idx]
                };
                ctrl.mpv.set_speed(speed);
                if let Some(ui) = ctrl.ui.upgrade() {
                    let label = if (speed - speed.round()).abs() < 0.01 {
                        format!("{}x", speed as i32)
                    } else {
                        format!("{speed}x")
                    };
                    ui.set_mpv_speed_text(SharedString::from(label));
                }
                ctrl.bump_viewer_hud(true, None);
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_mpv_cycle_audio(move || {
            if let Some(ctrl) = w.upgrade() {
                let (is_vid, gen_id) = {
                    let v = ctrl.viewer.borrow();
                    (
                        v.open && v.entry.as_ref().is_some_and(|e| e.media_type == "video"),
                        v.load_gen,
                    )
                };
                if !is_vid {
                    return;
                }
                ctrl.bump_viewer_hud(true, None);
                let mpv_bg = ctrl.mpv.clone();
                ctrl.rt.spawn(async move {
                    let next = tokio::task::spawn_blocking(move || {
                        let tracks = mpv_bg.list_tracks("audio");
                        if tracks.len() <= 1 {
                            return None;
                        }
                        let cur_pos = tracks.iter().position(|t| t.2).unwrap_or(0);
                        let (next_id, next_label, _) = &tracks[(cur_pos + 1) % tracks.len()];
                        Some((*next_id, format!("Audio: {next_label}")))
                    })
                    .await
                    .ok()
                    .flatten();
                    if let Some((next_id, label)) = next {
                        super::run_on_ui(move |ctrl| {
                            let still = {
                                let v = ctrl.viewer.borrow();
                                v.open
                                    && v.load_gen == gen_id
                                    && v.entry.as_ref().is_some_and(|e| e.media_type == "video")
                            };
                            if still {
                                ctrl.mpv.set_track("audio", next_id);
                                ctrl.show_viewer_toast(label);
                            }
                        });
                    }
                });
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_mpv_cycle_subs(move || {
            if let Some(ctrl) = w.upgrade() {
                let (is_vid, gen_id) = {
                    let v = ctrl.viewer.borrow();
                    (
                        v.open && v.entry.as_ref().is_some_and(|e| e.media_type == "video"),
                        v.load_gen,
                    )
                };
                if !is_vid {
                    return;
                }
                ctrl.bump_viewer_hud(true, None);
                let mpv_bg = ctrl.mpv.clone();
                ctrl.rt.spawn(async move {
                    let next = tokio::task::spawn_blocking(move || {
                        let tracks = mpv_bg.list_tracks("sub");
                        if tracks.len() <= 1 {
                            return Some((None, "Subtítulos: Sin pistas".to_string()));
                        }
                        let cur_pos = tracks.iter().position(|t| t.2).unwrap_or(0);
                        let (next_id, next_label, _) = &tracks[(cur_pos + 1) % tracks.len()];
                        Some((Some(*next_id), format!("Subtítulos: {next_label}")))
                    })
                    .await
                    .ok()
                    .flatten();
                    if let Some((next_id_opt, label)) = next {
                        super::run_on_ui(move |ctrl| {
                            let still = {
                                let v = ctrl.viewer.borrow();
                                v.open
                                    && v.load_gen == gen_id
                                    && v.entry.as_ref().is_some_and(|e| e.media_type == "video")
                            };
                            if still {
                                if let Some(next_id) = next_id_opt {
                                    ctrl.mpv.set_track("sub", next_id);
                                }
                                ctrl.show_viewer_toast(label);
                            }
                        });
                    }
                });
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_mpv_open_track_menu(move |kind| {
            if let Some(ctrl) = w.upgrade() {
                let kind_str = kind.to_string();
                let (closing, gen_id, track_model) = {
                    let mut v = ctrl.viewer.borrow_mut();
                    if v.track_menu_kind == kind_str {
                        v.track_menu_kind.clear();
                        (true, v.load_gen, v.track_options_model.clone())
                    } else {
                        v.info_open = false;
                        v.track_menu_kind = kind_str.clone();
                        (false, v.load_gen, v.track_options_model.clone())
                    }
                };
                track_model.set_vec(Vec::new());
                if closing {
                    if let Some(ui) = ctrl.ui.upgrade() {
                        ui.set_mpv_track_menu_kind(SharedString::default());
                    }
                    ctrl.sync_mpv_bounds();
                    ctrl.bump_viewer_hud(true, None);
                    return;
                }
                if let Some(ui) = ctrl.ui.upgrade() {
                    ui.set_viewer_info_open(false);
                    ui.set_mpv_track_menu_kind(SharedString::from(kind_str.as_str()));
                }
                ctrl.sync_mpv_bounds();
                ctrl.bump_viewer_hud(true, None);

                let mpv_bg = ctrl.mpv.clone();
                let kind_bg = kind_str.clone();
                ctrl.rt.spawn(async move {
                    let tracks = tokio::task::spawn_blocking(move || mpv_bg.list_tracks(&kind_bg))
                        .await
                        .unwrap_or_default();
                    super::run_on_ui(move |ctrl| {
                        let model = {
                            let v = ctrl.viewer.borrow();
                            if !v.open || v.load_gen != gen_id || v.track_menu_kind != kind_str {
                                return;
                            }
                            v.track_options_model.clone()
                        };
                        let items: Vec<crate::TrackOption> = tracks
                            .into_iter()
                            .map(|(id, label, active)| crate::TrackOption {
                                id,
                                label: SharedString::from(label),
                                active,
                            })
                            .collect();
                        model.set_vec(items);
                    });
                });
            }
        });
    }

    {
        let w = ctrl.clone();
        app.on_mpv_select_track(move |id| {
            if let Some(ctrl) = w.upgrade() {
                let (kind, chosen_label) = {
                    let mut v = ctrl.viewer.borrow_mut();
                    let k = std::mem::take(&mut v.track_menu_kind);
                    let mut lbl = String::new();
                    for i in 0..slint::Model::row_count(v.track_options_model.as_ref()) {
                        if let Some(opt) = slint::Model::row_data(v.track_options_model.as_ref(), i)
                            && opt.id == id
                        {
                            lbl = opt.label.to_string();
                            break;
                        }
                    }
                    (k, lbl)
                };
                if !kind.is_empty() {
                    ctrl.mpv.set_track(&kind, id);
                    let prefix = if kind == "audio" { "Audio" } else { "Subtítulos" };
                    if !chosen_label.is_empty() {
                        ctrl.show_viewer_toast(format!("{prefix}: {chosen_label}"));
                    }
                }
                if let Some(ui) = ctrl.ui.upgrade() {
                    ui.set_mpv_track_menu_kind(SharedString::default());
                }
                ctrl.sync_mpv_bounds();
                ctrl.bump_viewer_hud(true, None);
            }
        });
    }

    {
        let w = ctrl;
        app.on_mpv_close_track_menu(move || {
            if let Some(ctrl) = w.upgrade() {
                let model = {
                    let mut v = ctrl.viewer.borrow_mut();
                    v.track_menu_kind.clear();
                    v.track_options_model.clone()
                };
                model.set_vec(Vec::new());
                if let Some(ui) = ctrl.ui.upgrade() {
                    ui.set_mpv_track_menu_kind(SharedString::default());
                }
                ctrl.sync_mpv_bounds();
                ctrl.bump_viewer_hud(true, None);
            }
        });
    }
}
