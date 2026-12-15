use crate::gpu_viewer::{
    AnimatedGif, DecodedGpuImage, GifDecodeOutcome, GpuViewParams, decode_animated_gif_progressive,
    decode_image_for_gpu,
};
use crate::media_decode::is_gif_path;
use crate::scanner::MediaEntry;
use crate::thumbs::thumb_hash_u128;
use slint::{ComponentHandle, Image, SharedString, TimerMode};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use super::helpers::{badge_for_entry, format_bytes, set_borderless_fullscreen};
use super::{AppController, MAX_ZOOM, MIN_ZOOM, MPV_SPEEDS, ViewerState, run_on_ui, with_ui_ctrl};

#[inline]
fn decoded_upright_dims(decoded: &DecodedGpuImage) -> (u32, u32) {
    if (decoded.exif_rot & 1) == 1 {
        (decoded.height, decoded.width)
    } else {
        (decoded.width, decoded.height)
    }
}

impl AppController {
    // =========================================================================
    // VISOR NATIVO (OpenGL + GIFs + SVG + Zoom/Pan + Prefetch)
    // =========================================================================

    pub(super) fn dpr(&self) -> f32 {
        self.ui
            .upgrade()
            .map(|u| u.window().scale_factor())
            .unwrap_or(1.0)
            .max(1.0)
    }

    pub(super) fn viewer_pan_limits(v: &ViewerState, next_scale: f32) -> (f32, f32) {
        if next_scale <= 1.005 {
            return (0.0, 0.0);
        }
        let avail_w = (v.stage_w - if v.info_open { 310.0 } else { 0.0 }).max(100.0);
        let avail_h = v.stage_h.max(100.0);
        if v.img_w > 0 && v.img_h > 0 {
            let swapped = (v.rotation & 1) == 1;
            let disp_w = if swapped { v.img_h } else { v.img_w } as f32;
            let disp_h = if swapped { v.img_w } else { v.img_h } as f32;
            let fit = ((avail_w * 0.94) / disp_w).min((avail_h * 0.88) / disp_h);
            let rendered_w = disp_w * fit * next_scale;
            let rendered_h = disp_h * fit * next_scale;
            (
                ((rendered_w - avail_w) * 0.5).max(0.0),
                ((rendered_h - avail_h) * 0.5).max(0.0),
            )
        } else {
            (
                ((avail_w * next_scale - avail_w) * 0.5).max(0.0),
                ((avail_h * next_scale - avail_h) * 0.5).max(0.0),
            )
        }
    }

    pub(super) fn clamp_viewer_pan(
        v: &ViewerState,
        next_tx: f32,
        next_ty: f32,
        next_scale: f32,
    ) -> (f32, f32) {
        let (max_x, max_y) = Self::viewer_pan_limits(v, next_scale);
        (next_tx.clamp(-max_x, max_x), next_ty.clamp(-max_y, max_y))
    }

    pub(super) fn compute_zoom_metrics(
        v: &ViewerState,
        pw: u32,
        ph: u32,
        inset_right: f32,
        scale: f32,
    ) -> (i32, bool) {
        let (est_w, est_h) = if v.img_w > 0 && v.img_h > 0 {
            (v.img_w, v.img_h)
        } else if let Some(ref e) = v.entry
            && e.width > 0
            && e.height > 0
        {
            (e.width as u32, e.height as u32)
        } else {
            (0, 0)
        };
        if est_w > 0 && est_h > 0 {
            let swapped = (v.rotation & 1) == 1;
            let disp_w = if swapped { est_h } else { est_w } as f32;
            let disp_h = if swapped { est_w } else { est_h } as f32;
            let avail_w_phys = (pw as f32 - inset_right).max(1.0);
            let fit_phys = ((avail_w_phys * 0.94) / disp_w).min((ph as f32 * 0.88) / disp_h);
            let eff_scale = fit_phys * scale;
            (
                (eff_scale * 100.0).round().max(1.0) as i32,
                (eff_scale - 1.0).abs() < 0.025,
            )
        } else {
            ((scale * 100.0).round().max(1.0) as i32, false)
        }
    }

    pub(super) fn cancel_zoom_animation(&self) {
        self.timers.zoom_anim.stop();
        let mut v = self.viewer.borrow_mut();
        v.zoom_anim_active = false;
        v.zoom_target_scale = v.scale;
        v.zoom_target_tx = v.tx;
        v.zoom_target_ty = v.ty;
    }

    fn animate_zoom_to(&self, target_scale: f32, target_tx: f32, target_ty: f32, duration_ms: f32) {
        let changed = {
            let mut v = self.viewer.borrow_mut();
            if !v.open {
                return;
            }
            let diff = (target_scale - v.scale).abs() > 0.0004
                || (target_tx - v.tx).abs() > 0.15
                || (target_ty - v.ty).abs() > 0.15;
            if !diff {
                v.scale = target_scale;
                v.tx = target_tx;
                v.ty = target_ty;
                v.zoom_target_scale = target_scale;
                v.zoom_target_tx = target_tx;
                v.zoom_target_ty = target_ty;
                v.zoom_anim_active = false;
                false
            } else {
                v.zoom_from_scale = v.scale;
                v.zoom_from_tx = v.tx;
                v.zoom_from_ty = v.ty;
                v.zoom_target_scale = target_scale;
                v.zoom_target_tx = target_tx;
                v.zoom_target_ty = target_ty;
                v.zoom_anim_start = Instant::now();
                v.zoom_anim_dur_ms = duration_ms.max(16.0);
                v.zoom_anim_active = true;
                true
            }
        };

        if !changed {
            self.timers.zoom_anim.stop();
            self.request_viewer_render();
            return;
        }

        if !self.timers.zoom_anim.running() {
            self.timers
                .zoom_anim
                .start(TimerMode::Repeated, Duration::from_millis(8), || {
                    with_ui_ctrl(|ctrl| ctrl.step_zoom_animation());
                });
        }
        self.step_zoom_animation();
    }

    fn step_zoom_animation(&self) {
        let (finished, should_render) = {
            let mut v = self.viewer.borrow_mut();
            if !v.open || !v.zoom_anim_active {
                (true, false)
            } else {
                let elapsed_ms = v.zoom_anim_start.elapsed().as_secs_f32() * 1000.0;
                let t = (elapsed_ms / v.zoom_anim_dur_ms).clamp(0.0, 1.0);
                // Ease-out cúbico: mantiene exacto el píxel bajo el cursor en cada frame intermedio.
                let ease = 1.0 - (1.0 - t).powi(3);
                if t >= 1.0 {
                    v.scale = v.zoom_target_scale;
                    v.tx = v.zoom_target_tx;
                    v.ty = v.zoom_target_ty;
                    v.zoom_anim_active = false;
                    (true, true)
                } else {
                    v.scale = v.zoom_from_scale + (v.zoom_target_scale - v.zoom_from_scale) * ease;
                    v.tx = v.zoom_from_tx + (v.zoom_target_tx - v.zoom_from_tx) * ease;
                    v.ty = v.zoom_from_ty + (v.zoom_target_ty - v.zoom_from_ty) * ease;
                    (false, true)
                }
            }
        };

        if finished {
            self.timers.zoom_anim.stop();
        }
        if should_render {
            self.request_viewer_render();
        }
    }

    pub(super) fn request_viewer_render(&self) {
        if self.render_pending.replace(true) {
            return;
        }
        run_on_ui(|ctrl| {
            if ctrl.render_pending.replace(false) {
                ctrl.render_viewer_now();
            }
        });
    }

    pub(super) fn render_viewer_now(&self) {
        self.render_pending.set(false);
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        let dpr = ui.window().scale_factor().max(1.0);
        let (phys_w, phys_h, params, real_zoom_pct, is_one_to_one, is_fit, flip_x, can_pan) = {
            let v = self.viewer.borrow();
            if !v.open || v.entry.as_ref().is_some_and(|e| e.media_type == "video") {
                return;
            }
            let pw = (v.stage_w * dpr).round().max(1.0) as u32;
            let ph = (v.stage_h * dpr).round().max(1.0) as u32;
            let (max_x, max_y) = Self::viewer_pan_limits(&v, v.scale);
            let inset_right = if v.info_open { 310.0 * dpr } else { 0.0 };
            let params = GpuViewParams {
                zoom: v.scale,
                pan_x: v.tx * dpr,
                pan_y: v.ty * dpr,
                rotation: v.rotation,
                flip_x: v.flip_x,
                inset_right,
            };
            let (real_pct, is_1to1) = Self::compute_zoom_metrics(&v, pw, ph, inset_right, v.scale);
            let is_fit = (v.scale - 1.0).abs() < 0.02;
            (
                pw,
                ph,
                params,
                real_pct,
                is_1to1,
                is_fit,
                v.flip_x,
                max_x > 0.5 || max_y > 0.5,
            )
        };

        self.gpu_viewer.set_view(params);
        self.gpu_viewer.request_render(phys_w, phys_h);
        ui.set_viewer_zoom_text(format!("{real_zoom_pct}%").into());
        ui.set_viewer_is_one_to_one(is_one_to_one);
        ui.set_viewer_is_fit(is_fit);
        ui.set_viewer_flip_x(flip_x);
        ui.set_viewer_can_pan(can_pan);
        ui.window().request_redraw();
    }

    fn effective_gif_delay_ms(raw_delay_ms: u64, speed_idx: usize) -> u64 {
        let speed = MPV_SPEEDS.get(speed_idx).copied().unwrap_or(1.0).max(0.25);
        ((raw_delay_ms as f64 / speed).round() as u64).clamp(16, 10_000)
    }

    fn format_speed_label(speed: f64) -> String {
        if (speed - speed.round()).abs() < 0.01 {
            format!("{}x", speed as i32)
        } else {
            format!("{speed}x")
        }
    }

    fn sync_gif_ui(&self) {
        let state = {
            let v = self.viewer.borrow();
            match v.gif_anim.as_ref() {
                Some(anim) if !anim.frames.is_empty() => {
                    let total = anim.frames.len();
                    let idx = v.gif_frame_idx.min(total - 1);
                    let progress = if total > 1 {
                        idx as f32 / (total - 1) as f32
                    } else {
                        0.0
                    };
                    let speed = MPV_SPEEDS.get(v.gif_speed_idx).copied().unwrap_or(1.0);
                    Some((
                        v.gif_paused,
                        progress,
                        format!("{} / {}", idx + 1, total),
                        Self::format_speed_label(speed),
                        v.gif_loop,
                    ))
                }
                _ => None,
            }
        };

        if let Some(ui) = self.ui.upgrade() {
            match state {
                Some((paused, progress, frame_txt, speed_txt, looping)) => {
                    ui.set_viewer_is_animated_gif(true);
                    ui.set_gif_paused(paused);
                    ui.set_gif_progress(progress);
                    ui.set_gif_frame_text(SharedString::from(frame_txt));
                    ui.set_gif_speed_text(SharedString::from(speed_txt));
                    ui.set_gif_loop(looping);
                }
                None => {
                    ui.set_viewer_is_animated_gif(false);
                    ui.set_gif_paused(false);
                    ui.set_gif_progress(0.0);
                    ui.set_gif_frame_text(SharedString::default());
                }
            }
        }
    }

    fn start_gif_animation(&self, anim: Arc<AnimatedGif>) {
        let (seq, w, h, first_delay) = {
            let mut v = self.viewer.borrow_mut();
            v.gif_seq = v.gif_seq.wrapping_add(1);
            v.gif_frame_idx = 0;
            v.gif_paused = false;
            v.gif_speed_idx = 1;
            v.img_w = anim.width;
            v.img_h = anim.height;
            v.gif_anim = Some(anim.clone());
            let delay = Self::effective_gif_delay_ms(anim.frames[0].delay_ms, v.gif_speed_idx);
            v.gif_next_deadline = Some(Instant::now() + Duration::from_millis(delay));
            (v.gif_seq, anim.width, anim.height, delay)
        };

        self.gpu_viewer.set_pending_gif_frame(anim, 0);
        if let Some(ui) = self.ui.upgrade() {
            ui.set_viewer_loading(false);
            ui.set_viewer_resolution(format!("{w} × {h}").into());
        }
        self.sync_gif_ui();
        self.refresh_live_meta_if_open();
        self.render_viewer_now();
        self.schedule_next_gif_frame(seq, first_delay);
    }

    fn schedule_next_gif_frame(&self, seq: u64, delay_ms: u64) {
        self.gif_timer.start(
            TimerMode::SingleShot,
            Duration::from_millis(delay_ms.max(8)),
            move || {
                with_ui_ctrl(|ctrl| {
                    ctrl.advance_gif_frame(seq);
                });
            },
        );
    }

    fn advance_gif_frame(&self, expected_seq: u64) {
        let is_hidden = self
            .ui
            .upgrade()
            .is_none_or(|u| u.window().is_minimized() || !u.window().is_visible());
        if is_hidden {
            let still_active = {
                let mut v = self.viewer.borrow_mut();
                if v.open && v.gif_seq == expected_seq && v.gif_anim.is_some() && !v.gif_paused {
                    v.gif_next_deadline = None;
                    true
                } else {
                    false
                }
            };
            if still_active {
                self.schedule_next_gif_frame(expected_seq, 500);
            }
            return;
        }

        let now = Instant::now();
        let next_step = {
            let mut v = self.viewer.borrow_mut();
            if !v.open || v.gif_seq != expected_seq || v.gif_paused {
                return;
            }
            let Some(anim) = v.gif_anim.clone() else {
                return;
            };
            let len = anim.frames.len();
            if len == 0 {
                return;
            }
            let next_idx = if v.gif_frame_idx + 1 >= len {
                if v.gif_loop {
                    0
                } else {
                    v.gif_paused = true;
                    v.gif_next_deadline = None;
                    drop(v);
                    self.sync_gif_ui();
                    return;
                }
            } else {
                v.gif_frame_idx + 1
            };
            v.gif_frame_idx = next_idx;
            let delay =
                Self::effective_gif_delay_ms(anim.frames[next_idx].delay_ms, v.gif_speed_idx);
            let step_dur = Duration::from_millis(delay);
            let deadline = match v.gif_next_deadline {
                Some(prev) => {
                    let cand = prev + step_dur;
                    if cand <= now { now + step_dur } else { cand }
                }
                None => now + step_dur,
            };
            v.gif_next_deadline = Some(deadline);
            let wait_ms = deadline.saturating_duration_since(now).as_millis() as u64;
            Some((anim, next_idx, wait_ms))
        };

        if let Some((anim, idx, wait_ms)) = next_step {
            let total = anim.frames.len();
            self.gpu_viewer.set_pending_gif_frame(anim, idx);
            if let Some(ui) = self.ui.upgrade() {
                let progress = if total > 1 {
                    idx as f32 / (total - 1) as f32
                } else {
                    0.0
                };
                ui.set_gif_progress(progress);
                ui.set_gif_frame_text(format!("{} / {}", idx + 1, total).into());
            }
            self.render_viewer_now();
            self.schedule_next_gif_frame(expected_seq, wait_ms);
        }
    }

    pub(super) fn toggle_gif_pause(&self) {
        let action = {
            let mut v = self.viewer.borrow_mut();
            if !v.open {
                return;
            }
            let Some(anim) = v.gif_anim.clone() else {
                return;
            };
            let restarted =
                if v.gif_paused && !v.gif_loop && v.gif_frame_idx + 1 >= anim.frames.len() {
                    v.gif_frame_idx = 0;
                    true
                } else {
                    false
                };
            v.gif_paused = !v.gif_paused;
            let delay = anim
                .frames
                .get(v.gif_frame_idx)
                .map(|f| Self::effective_gif_delay_ms(f.delay_ms, v.gif_speed_idx))
                .unwrap_or(100);
            v.gif_next_deadline = if v.gif_paused {
                None
            } else {
                Some(Instant::now() + Duration::from_millis(delay))
            };
            (v.gif_paused, v.gif_seq, delay, restarted.then_some(anim))
        };

        if action.0 {
            self.gif_timer.stop();
            self.sync_gif_ui();
            self.show_viewer_toast("GIF pausado".into());
        } else {
            if let Some(anim) = action.3 {
                self.gpu_viewer.set_pending_gif_frame(anim, 0);
                self.render_viewer_now();
            }
            self.sync_gif_ui();
            self.schedule_next_gif_frame(action.1, action.2);
            self.show_viewer_toast("GIF reanudado".into());
        }
    }

    pub(super) fn step_gif_frame(&self, delta: i32) {
        let stepped = {
            let mut v = self.viewer.borrow_mut();
            if !v.open {
                return;
            }
            let Some(anim) = v.gif_anim.clone() else {
                return;
            };
            let len = anim.frames.len();
            if len == 0 {
                return;
            }
            v.gif_paused = true;
            v.gif_next_deadline = None;
            let next_idx =
                ((v.gif_frame_idx as isize + delta as isize).rem_euclid(len as isize)) as usize;
            v.gif_frame_idx = next_idx;
            Some((anim, next_idx))
        };

        if let Some((anim, idx)) = stepped {
            self.gif_timer.stop();
            self.gpu_viewer.set_pending_gif_frame(anim, idx);
            self.sync_gif_ui();
            self.render_viewer_now();
        }
    }

    pub(super) fn seek_gif_ratio(&self, ratio: f32) {
        let sought = {
            let mut v = self.viewer.borrow_mut();
            if !v.open {
                return;
            }
            let Some(anim) = v.gif_anim.clone() else {
                return;
            };
            let len = anim.frames.len();
            if len == 0 {
                return;
            }
            let r = ratio.clamp(0.0, 1.0);
            let target_idx = ((r * (len.saturating_sub(1)) as f32).round() as usize).min(len - 1);
            v.gif_frame_idx = target_idx;
            let delay =
                Self::effective_gif_delay_ms(anim.frames[target_idx].delay_ms, v.gif_speed_idx);
            if !v.gif_paused {
                v.gif_next_deadline = Some(Instant::now() + Duration::from_millis(delay));
            }
            Some((anim, target_idx, !v.gif_paused, v.gif_seq, delay))
        };

        if let Some((anim, idx, playing, seq, delay)) = sought {
            self.gpu_viewer.set_pending_gif_frame(anim, idx);
            self.sync_gif_ui();
            self.render_viewer_now();
            if playing {
                self.schedule_next_gif_frame(seq, delay);
            }
        }
    }

    pub(super) fn cycle_gif_speed(&self) -> f64 {
        let (speed, reschedule) = {
            let mut v = self.viewer.borrow_mut();
            v.gif_speed_idx = (v.gif_speed_idx + 1) % MPV_SPEEDS.len();
            let spd = MPV_SPEEDS[v.gif_speed_idx];
            let resched = if !v.gif_paused
                && let Some(anim) = v.gif_anim.as_ref()
                && let Some(f) = anim.frames.get(v.gif_frame_idx)
            {
                let delay = Self::effective_gif_delay_ms(f.delay_ms, v.gif_speed_idx);
                v.gif_next_deadline = Some(Instant::now() + Duration::from_millis(delay));
                Some((v.gif_seq, delay))
            } else {
                None
            };
            (spd, resched)
        };
        self.sync_gif_ui();
        if let Some((seq, delay)) = reschedule {
            self.schedule_next_gif_frame(seq, delay);
        }
        speed
    }

    pub(super) fn toggle_gif_loop(&self) -> bool {
        let next = {
            let mut v = self.viewer.borrow_mut();
            v.gif_loop = !v.gif_loop;
            v.gif_loop
        };
        self.sync_gif_ui();
        self.show_viewer_toast(if next {
            "Bucle del GIF activado".into()
        } else {
            "Bucle del GIF desactivado".into()
        });
        next
    }

    pub(super) fn request_trash_from_viewer(&self) {
        let target = {
            let mut v = self.viewer.borrow_mut();
            if !v.open {
                return;
            }
            v.panning = false;
            v.entry.clone().map(|e| (v.index, e, v.load_gen))
        };
        let Some((index, entry, load_gen)) = target else {
            return;
        };
        if entry.media_type == "video" {
            self.mpv.pause_only();
        }
        let name = entry.name.clone();
        self.nav.borrow_mut().trash_target = Some(super::TrashTarget::FromViewer {
            index,
            entry,
            load_gen,
        });
        if let Some(ui) = self.ui.upgrade() {
            ui.set_trash_confirm_title("Mover a la papelera".into());
            ui.set_trash_confirm_label("Mover a la papelera".into());
            ui.set_trash_confirm_message(
                format!("¿Enviar \"{name}\" a la Papelera de reciclaje?").into(),
            );
            ui.set_trash_confirm_open(true);
            ui.invoke_focus_trash();
        }
    }

    pub(super) fn trigger_viewer_prefetch(&self) {
        let total = self.grid.total_files();
        if total <= 1 {
            return;
        }
        let (idx, nav_dir, cur_path) = {
            let v = self.viewer.borrow();
            if !v.open {
                return;
            }
            (
                v.index,
                v.last_nav_dir,
                v.entry.as_ref().map(|e| e.path.clone()),
            )
        };

        let next_idx = (idx + 1) % total;
        let prev_idx = (idx + total - 1) % total;
        let next2_idx = (idx + 2) % total;
        let prev2_idx = (idx + total - 2) % total;

        let ordered_indices: [usize; 3] = if nav_dir < 0 {
            [prev_idx, next_idx, prev2_idx]
        } else {
            [next_idx, prev_idx, next2_idx]
        };

        for &n_idx in &ordered_indices[..2] {
            self.grid.ensure_page_loaded(n_idx);
        }

        let mut paths = Vec::with_capacity(3);
        for n_idx in ordered_indices {
            if n_idx == idx {
                continue;
            }
            if let Some(entry) = self.grid.get_media_at(n_idx)
                && entry.media_type == "image"
                && !paths.contains(&entry.path)
            {
                paths.push(entry.path);
            }
        }
        if !paths.is_empty() {
            self.gpu_viewer
                .prefetch_neighbors(&self.rt, cur_path.as_deref(), paths);
        }
    }

    pub(super) fn open_viewer_at(&self, idx: usize) {
        let total = self.grid.total_files();
        if total == 0 || idx >= total {
            return;
        }

        if let Some(entry) = self.grid.get_media_at(idx) {
            self.open_viewer_with_entry(idx, entry);
            return;
        }

        let Some(rowid) = self.grid.rowid_at(idx) else {
            return;
        };

        self.viewer_open_flag.store(true, Ordering::Release);
        let gen_id = {
            let mut v = self.viewer.borrow_mut();
            v.open = true;
            if v.entry.is_none() {
                v.index = idx;
            }
            v.load_gen = v.load_gen.wrapping_add(1);
            v.load_gen_atomic.store(v.load_gen, Ordering::Release);
            v.load_gen
        };
        let db = self.db.clone();
        self.rt.spawn(async move {
            let entry_opt = tokio::task::spawn_blocking(move || db.query_media_by_rowids(&[rowid]))
                .await
                .ok()
                .and_then(|r| r.ok())
                .and_then(|mut items| items.pop());

            run_on_ui(move |ctrl| match entry_opt {
                Some(entry) => {
                    let still = {
                        let v = ctrl.viewer.borrow();
                        v.open && v.load_gen == gen_id
                    };
                    if still {
                        ctrl.open_viewer_with_entry(idx, entry);
                    }
                }
                None => {
                    let (should_rollback, was_already_showing) = {
                        let mut v = ctrl.viewer.borrow_mut();
                        if v.open && v.load_gen == gen_id {
                            if v.entry.is_none() {
                                v.open = false;
                                (true, false)
                            } else {
                                (false, true)
                            }
                        } else {
                            (false, false)
                        }
                    };
                    if should_rollback {
                        ctrl.viewer_open_flag.store(false, Ordering::Release);
                        ctrl.flush_deferred_after_viewer();
                    } else if was_already_showing {
                        ctrl.show_viewer_toast("El elemento ya no está disponible".into());
                    }
                }
            });
        });
    }

    fn open_viewer_with_entry(&self, idx: usize, entry: MediaEntry) {
        let total = self.grid.total_files();
        let is_video = entry.media_type == "video";
        let is_fav = self.nav.borrow().favorites.borrow().contains(&entry.path);
        let badge = badge_for_entry(&entry);

        self.viewer_open_flag.store(true, Ordering::Relaxed);
        self.gif_timer.stop();
        self.timers.zoom_anim.stop();
        self.gpu_viewer.set_active(true);

        let dpr = self.dpr();
        let (gen_id, load_gen_atomic, vol, muted, looping, gif_loop, init_zoom_pct, init_is_1to1) = {
            let mut v = self.viewer.borrow_mut();
            v.open = true;
            v.hud_visible = true;
            v.ctx_menu_open = false;
            v.index = idx;
            v.entry = Some(entry.clone());
            v.load_gen = v.load_gen.wrapping_add(1);
            v.load_gen_atomic.store(v.load_gen, Ordering::Release);
            v.mpv_playback_gen = 0;
            v.mpv_last_time_pos = 0.0;
            v.mpv_last_elapsed_sec = -1;
            v.mpv_last_duration_sec = -1;
            v.scale = 1.0;
            v.tx = 0.0;
            v.ty = 0.0;
            v.zoom_anim_active = false;
            v.zoom_from_scale = 1.0;
            v.zoom_from_tx = 0.0;
            v.zoom_from_ty = 0.0;
            v.zoom_target_scale = 1.0;
            v.zoom_target_tx = 0.0;
            v.zoom_target_ty = 0.0;
            v.rotation = 0;
            v.flip_x = false;
            v.panning = false;
            v.track_menu_kind.clear();
            v.img_w = if entry.width > 0 {
                entry.width as u32
            } else {
                0
            };
            v.img_h = if entry.height > 0 {
                entry.height as u32
            } else {
                0
            };
            v.mpv_duration = 0.0;
            v.mpv_last_time_pos = 0.0;
            v.mpv_last_elapsed_sec = -1;
            v.mpv_last_duration_sec = -1;
            v.mpv_paused = false;
            v.mpv_speed_idx = 1;
            v.mpv_scrubbing = false;
            v.mpv_vol_dragging = false;
            v.pointer_in_hud_zone = false;
            v.mpv_last_stage_click = None;
            v.mpv_video_codec = None;
            v.mpv_audio_codec = None;
            v.mpv_fps = None;
            v.gif_anim = None;
            v.gif_paused = false;
            v.gif_speed_idx = 1;
            v.gif_next_deadline = None;
            v.gif_seq = v.gif_seq.wrapping_add(1);
            let pw = (v.stage_w * dpr).round().max(1.0) as u32;
            let ph = (v.stage_h * dpr).round().max(1.0) as u32;
            let inset_right = if v.info_open { 310.0 * dpr } else { 0.0 };
            let (pct, is_1to1) = Self::compute_zoom_metrics(&v, pw, ph, inset_right, 1.0);
            (
                v.load_gen,
                v.load_gen_atomic.clone(),
                v.mpv_volume,
                v.mpv_muted,
                v.mpv_loop,
                v.gif_loop,
                pct,
                is_1to1,
            )
        };

        let init_resolution = if entry.width > 0 && entry.height > 0 {
            format!("{} × {}", entry.width, entry.height)
        } else {
            String::new()
        };

        if let Some(ui) = self.ui.upgrade() {
            ui.set_ctx_open(false);
            ui.set_folder_ctx_open(false);
            ui.set_viewer_open(true);
            ui.set_viewer_hud_visible(true);
            ui.set_viewer_is_video(is_video);
            ui.set_viewer_is_animated_gif(false);
            ui.set_viewer_is_favorite(is_fav);
            ui.set_viewer_title(SharedString::from(entry.name.as_str()));
            ui.set_viewer_counter(format!("{} / {}", idx + 1, total).into());
            ui.set_viewer_badge(SharedString::from(badge));
            ui.set_viewer_resolution(SharedString::from(init_resolution));
            ui.set_viewer_file_size(SharedString::from(format_bytes(entry.size)));
            ui.set_viewer_error(SharedString::default());
            ui.set_viewer_zoom_text(format!("{init_zoom_pct}%").into());
            ui.set_viewer_is_one_to_one(init_is_1to1);
            ui.set_viewer_is_fit(true);
            ui.set_viewer_flip_x(false);
            ui.set_viewer_dragging(false);
            ui.set_viewer_can_pan(false);
            ui.set_gif_paused(false);
            ui.set_gif_progress(0.0);
            ui.set_gif_frame_text(SharedString::default());
            ui.set_gif_speed_text("1x".into());
            ui.set_gif_loop(gif_loop);
            ui.set_mpv_error(SharedString::default());
            ui.set_mpv_track_menu_kind(SharedString::default());
            ui.set_viewer_ctx_open(false);
            ui.set_mpv_paused(false);
            ui.set_mpv_loop(looping);
            ui.set_mpv_progress(0.0);
            ui.set_mpv_elapsed_text("0:00".into());
            ui.set_mpv_duration_text("0:00".into());
            ui.set_mpv_duration_secs(0.0);
            ui.set_mpv_speed_text("1x".into());
            ui.set_mpv_volume(vol);
            ui.set_mpv_muted(muted);
            ui.invoke_focus_viewer();
        }

        self.bump_viewer_hud(true, None);
        self.load_exif_if_open();
        self.refresh_filmstrip();

        if is_video {
            self.gpu_viewer.release_stage_for_video();
            if let Some(ui) = self.ui.upgrade() {
                ui.set_viewer_image(Image::default());
            }
            self.open_video_in_mpv(&entry.path, vol, muted, looping, gen_id);
            return;
        }

        self.mpv.hide_and_stop();

        let is_gif = entry.mime_type == "image/gif" || is_gif_path(Path::new(&entry.path));

        if is_gif {
            let cached_gif = self.viewer.borrow_mut().gif_cache.get_cloned(&entry.path);
            if let Some(anim) = cached_gif {
                self.start_gif_animation(anim);
                self.trigger_viewer_prefetch();
                return;
            }
        }

        if !is_gif && let Some(cached_tex) = self.gpu_viewer.try_get_cached_tex(&entry.path) {
            let (w, h) = cached_tex.upright_dims();
            {
                let mut v = self.viewer.borrow_mut();
                v.img_w = w;
                v.img_h = h;
            }
            self.gpu_viewer.set_current_tex(cached_tex);
            if let Some(ui) = self.ui.upgrade() {
                ui.set_viewer_loading(false);
                ui.set_viewer_resolution(format!("{w} × {h}").into());
            }
            self.refresh_live_meta_if_open();
            self.render_viewer_now();
            self.trigger_viewer_prefetch();
            return;
        }

        if !is_gif && let Some(decoded) = self.gpu_viewer.try_take_prefetched_decoded(&entry.path) {
            let (w, h) = decoded_upright_dims(&decoded);
            {
                let mut v = self.viewer.borrow_mut();
                v.img_w = w;
                v.img_h = h;
            }
            self.gpu_viewer
                .set_pending_decoded(Some(entry.path.clone()), decoded);
            if let Some(ui) = self.ui.upgrade() {
                ui.set_viewer_loading(false);
                ui.set_viewer_resolution(format!("{w} × {h}").into());
            }
            self.refresh_live_meta_if_open();
            self.render_viewer_now();
            self.trigger_viewer_prefetch();
            return;
        }

        if !self.gpu_viewer.is_ready() {
            if let Some(ui) = self.ui.upgrade() {
                ui.set_viewer_loading(false);
                ui.set_viewer_error("Motor GPU OpenGL no inicializado.".into());
            }
            return;
        }
        let max_dim = self.gpu_viewer.max_texture_dim();

        let thumb_size = self.grid.thumb_max_size();
        let thumb_key = thumb_hash_u128(&entry.path, entry.last_modified, entry.size, thumb_size);
        if let Some(ui_thumb) = self.grid.get_ui_thumb(thumb_key)
            && let Some(buf) = ui_thumb.to_rgba8()
        {
            self.gpu_viewer.set_pending_preview_rgba(
                buf.width(),
                buf.height(),
                buf.as_bytes().to_vec(),
            );
            self.render_viewer_now();
        } else {
            self.gpu_viewer.clear_current_tex();
            if let Some(ui) = self.ui.upgrade() {
                ui.set_viewer_image(Image::default());
            }
        }

        if let Some(ui) = self.ui.upgrade() {
            ui.set_viewer_loading(true);
        }

        let path_bg = entry.path.clone();
        let gpu_bg = self.gpu_viewer.clone();

        enum LoadedImage {
            Static(Arc<DecodedGpuImage>),
            Gif(Arc<AnimatedGif>),
            Cancelled,
        }

        self.rt.spawn(async move {
            let p_clone = path_bg.clone();
            let res: Result<LoadedImage, String> = tokio::task::spawn_blocking(move || {
                if load_gen_atomic.load(Ordering::Acquire) != gen_id {
                    return Ok(LoadedImage::Cancelled);
                }
                let pb = PathBuf::from(&p_clone);
                if is_gif {
                    let gen_cancel = load_gen_atomic.clone();
                    let anim_res = decode_animated_gif_progressive(
                        &pb,
                        max_dim.min(2048),
                        move || gen_cancel.load(Ordering::Acquire) != gen_id,
                        move |first_frame| {
                            let (fw, fh) = decoded_upright_dims(&first_frame);
                            let decoded_arc = Arc::new(first_frame);
                            run_on_ui(move |ctrl| {
                                let still_active = {
                                    let mut v = ctrl.viewer.borrow_mut();
                                    if v.open && v.load_gen == gen_id && v.gif_anim.is_none() {
                                        v.img_w = fw;
                                        v.img_h = fh;
                                        true
                                    } else {
                                        false
                                    }
                                };
                                if still_active {
                                    ctrl.gpu_viewer.set_pending_decoded(None, decoded_arc);
                                    if let Some(ui) = ctrl.ui.upgrade() {
                                        ui.set_viewer_loading(false);
                                        ui.set_viewer_resolution(format!("{fw} × {fh}").into());
                                    }
                                    ctrl.refresh_live_meta_if_open();
                                    ctrl.render_viewer_now();
                                }
                            });
                        },
                    );
                    match anim_res {
                        Ok(GifDecodeOutcome::Animated(anim)) => {
                            return Ok(LoadedImage::Gif(Arc::new(anim)));
                        }
                        Ok(GifDecodeOutcome::SingleFrame(decoded)) => {
                            return Ok(LoadedImage::Static(Arc::new(decoded)));
                        }
                        Ok(GifDecodeOutcome::Cancelled) => {
                            return Ok(LoadedImage::Cancelled);
                        }
                        Err(_) => {}
                    }
                }
                if load_gen_atomic.load(Ordering::Acquire) != gen_id {
                    return Ok(LoadedImage::Cancelled);
                }
                let decoded = decode_image_for_gpu(&pb, max_dim)?;
                if load_gen_atomic.load(Ordering::Acquire) != gen_id {
                    return Ok(LoadedImage::Cancelled);
                }
                Ok(LoadedImage::Static(Arc::new(decoded)))
            })
            .await
            .map_err(|e| e.to_string())
            .and_then(|r| r);

            run_on_ui(move |ctrl| match res {
                Ok(LoadedImage::Cancelled) => {}
                Ok(LoadedImage::Gif(anim)) => {
                    let still_active = {
                        let mut v = ctrl.viewer.borrow_mut();
                        if v.open && v.load_gen == gen_id {
                            let weight = anim.total_bytes.max(1);
                            v.gif_cache.insert_weighted(path_bg, anim.clone(), weight);
                            true
                        } else {
                            false
                        }
                    };
                    if still_active {
                        ctrl.start_gif_animation(anim);
                        ctrl.trigger_viewer_prefetch();
                    }
                }
                Ok(LoadedImage::Static(decoded)) => {
                    let (w, h) = decoded_upright_dims(&decoded);
                    let still_active = {
                        let mut v = ctrl.viewer.borrow_mut();
                        if v.open && v.load_gen == gen_id {
                            v.img_w = w;
                            v.img_h = h;
                            true
                        } else {
                            false
                        }
                    };
                    if still_active {
                        gpu_bg.set_pending_decoded(Some(path_bg), decoded);
                        if let Some(ui) = ctrl.ui.upgrade() {
                            ui.set_viewer_loading(false);
                            ui.set_viewer_resolution(format!("{w} × {h}").into());
                        }
                        ctrl.refresh_live_meta_if_open();
                        ctrl.render_viewer_now();
                        ctrl.trigger_viewer_prefetch();
                    }
                }
                Err(err) => {
                    let still_active = {
                        let v = ctrl.viewer.borrow();
                        v.open && v.load_gen == gen_id
                    };
                    if still_active {
                        gpu_bg.clear_current_tex();
                        if let Some(ui) = ctrl.ui.upgrade() {
                            ui.set_viewer_loading(false);
                            ui.set_viewer_image(Image::default());
                            ui.set_viewer_error(SharedString::from(err));
                        }
                    }
                }
            });
        });
    }

    pub(super) fn toggle_viewer_fullscreen(&self) {
        let (next, is_video) = {
            let mut v = self.viewer.borrow_mut();
            if !v.open {
                return;
            }
            v.fullscreen = !v.fullscreen;
            (
                v.fullscreen,
                v.entry.as_ref().is_some_and(|e| e.media_type == "video"),
            )
        };
        self.bump_viewer_hud(true, None);
        if is_video {
            self.mpv.begin_window_transition(Duration::from_millis(120));
        }
        if let Some(ui) = self.ui.upgrade() {
            ui.set_viewer_hud_visible(true);
            ui.set_viewer_fullscreen(next);
            let ui_weak = self.ui.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = ui_weak.upgrade() {
                    set_borderless_fullscreen(&ui, next);
                    ui.window().request_redraw();
                }
            });
        }
    }

    pub(super) fn close_viewer(&self) {
        self.viewer_open_flag.store(false, Ordering::Relaxed);
        self.gif_timer.stop();
        self.timers.hud_hide.stop();
        self.timers.toast.stop();
        self.timers.zoom_anim.stop();
        self.render_pending.set(false);
        let (was_fullscreen, filmstrip_model, track_model) = {
            let mut v = self.viewer.borrow_mut();
            let fs = v.fullscreen;
            v.open = false;
            v.fullscreen = false;
            v.hud_visible = true;
            v.pointer_in_hud_zone = false;
            v.ctx_menu_open = false;
            v.track_menu_kind.clear();
            v.filmstrip_keys.clear();
            v.filmstrip_slot_keys.clear();
            v.entry = None;
            v.load_gen = v.load_gen.wrapping_add(1);
            v.load_gen_atomic.store(v.load_gen, Ordering::Release);
            v.mpv_playback_gen = 0;
            v.mpv_last_time_pos = 0.0;
            v.mpv_last_elapsed_sec = -1;
            v.mpv_last_duration_sec = -1;
            v.zoom_anim_active = false;
            v.gif_anim = None;
            v.gif_paused = false;
            v.gif_next_deadline = None;
            v.gif_cache.clear();
            v.gif_seq = v.gif_seq.wrapping_add(1);
            v.panning = false;
            v.mpv_scrubbing = false;
            v.mpv_last_stage_click = None;
            v.mpv_video_codec = None;
            v.mpv_audio_codec = None;
            v.mpv_fps = None;
            (fs, v.filmstrip_model.clone(), v.track_options_model.clone())
        };
        self.nav.borrow_mut().pending_viewer_reopen = None;
        filmstrip_model.set_vec(Vec::new());
        track_model.set_vec(Vec::new());
        self.mpv.hide_and_stop();
        self.gpu_viewer.close_and_release();
        if let Some(ui) = self.ui.upgrade() {
            ui.set_mpv_track_menu_kind(SharedString::default());
            ui.set_viewer_ctx_open(false);
            if was_fullscreen {
                set_borderless_fullscreen(&ui, false);
            }
            ui.set_viewer_fullscreen(false);
            ui.set_viewer_hud_visible(true);
            ui.set_viewer_open(false);
            ui.set_viewer_is_animated_gif(false);
            ui.set_viewer_loading(false);
            ui.set_viewer_dragging(false);
            ui.set_viewer_can_pan(false);
            ui.set_viewer_toast(SharedString::default());
            ui.set_viewer_image(Image::default());
            ui.invoke_focus_root();
            ui.window().request_redraw();
        }

        self.flush_deferred_after_viewer();
    }

    fn flush_deferred_after_viewer(&self) {
        let (do_full, paths, do_reload) = {
            let mut nav = self.nav.borrow_mut();
            let full = std::mem::take(&mut nav.pending_watcher_full);
            let paths = std::mem::take(&mut nav.pending_watcher_paths);
            let reload = std::mem::take(&mut nav.pending_view_reload);
            (full, paths, reload)
        };

        if do_reload {
            self.reload_current_view(true);
        }
        if do_full {
            self.sync_all(false);
        } else if !paths.is_empty() {
            self.sync_paths_bg(paths);
        }
    }

    pub(super) fn navigate_viewer(&self, dir: i32) {
        let total = self.grid.total_files();
        if total <= 1 {
            return;
        }
        let cur = {
            let mut v = self.viewer.borrow_mut();
            if dir != 0 {
                v.last_nav_dir = dir.signum();
            }
            v.index as isize
        };
        let len = total as isize;
        let next = ((cur + dir as isize).rem_euclid(len)) as usize;
        self.open_viewer_at(next);
    }

    pub(super) fn zoom_viewer_by_smooth(
        &self,
        factor: f32,
        mouse_x: f32,
        mouse_y: f32,
        duration_ms: f32,
    ) {
        let target = {
            let mut v = self.viewer.borrow_mut();
            if !v.open {
                return;
            }
            v.panning = false;
            let (base_scale, base_tx, base_ty) = if v.zoom_anim_active {
                (v.zoom_target_scale, v.zoom_target_tx, v.zoom_target_ty)
            } else {
                (v.scale, v.tx, v.ty)
            };
            let clamped = (base_scale * factor).clamp(MIN_ZOOM, MAX_ZOOM);
            if (clamped - base_scale).abs() < 0.0001 {
                return;
            }
            let avail_w = (v.stage_w - if v.info_open { 310.0 } else { 0.0 }).max(1.0);
            let cx = avail_w * 0.5;
            let cy = v.stage_h * 0.5;
            let ratio = clamped / base_scale;
            let raw_tx = mouse_x - cx - (mouse_x - (cx + base_tx)) * ratio;
            let raw_ty = mouse_y - cy - (mouse_y - (cy + base_ty)) * ratio;
            let (ntx, nty) = Self::clamp_viewer_pan(&v, raw_tx, raw_ty, clamped);
            (clamped, ntx, nty)
        };
        self.animate_zoom_to(target.0, target.1, target.2, duration_ms);
    }

    pub(super) fn fit_viewer_zoom(&self) {
        self.animate_zoom_to(1.0, 0.0, 0.0, 145.0);
    }

    pub(super) fn toggle_one_to_one(&self, mouse_x: f32, mouse_y: f32) {
        let dpr = self.dpr();
        let target = {
            let mut v = self.viewer.borrow_mut();
            if !v.open {
                return;
            }
            v.panning = false;
            let (base_scale, base_tx, base_ty) = if v.zoom_anim_active {
                (v.zoom_target_scale, v.zoom_target_tx, v.zoom_target_ty)
            } else {
                (v.scale, v.tx, v.ty)
            };
            let avail_w = (v.stage_w - if v.info_open { 310.0 } else { 0.0 }).max(1.0);
            let px = if mouse_x >= 0.0 {
                mouse_x
            } else {
                avail_w * 0.5
            };
            let py = if mouse_y >= 0.0 {
                mouse_y
            } else {
                v.stage_h * 0.5
            };

            let already_zoomed_from_fit = (base_scale - 1.0).abs() > 0.05;
            let desired_scale = if v.img_w > 0 && v.img_h > 0 {
                let swapped = (v.rotation & 1) == 1;
                let disp_w = if swapped { v.img_h } else { v.img_w } as f32;
                let disp_h = if swapped { v.img_w } else { v.img_h } as f32;
                let fit = ((avail_w * dpr * 0.94) / disp_w).min((v.stage_h * dpr * 0.88) / disp_h);
                let real_1to1 = if fit > 0.0 {
                    (1.0 / fit).clamp(MIN_ZOOM, MAX_ZOOM)
                } else {
                    2.0
                };
                let already_at_1to1 = (base_scale - real_1to1).abs() < 0.03;
                if already_at_1to1 || already_zoomed_from_fit {
                    1.0
                } else {
                    real_1to1
                }
            } else if already_zoomed_from_fit {
                1.0
            } else {
                2.0
            };

            if (desired_scale - 1.0).abs() < 0.001 {
                (1.0, 0.0, 0.0)
            } else {
                let cx = avail_w * 0.5;
                let cy = v.stage_h * 0.5;
                let ratio = desired_scale / base_scale;
                let raw_tx = px - cx - (px - (cx + base_tx)) * ratio;
                let raw_ty = py - cy - (py - (cy + base_ty)) * ratio;
                let (ntx, nty) = Self::clamp_viewer_pan(&v, raw_tx, raw_ty, desired_scale);
                (desired_scale, ntx, nty)
            }
        };

        if let Some(ui) = self.ui.upgrade() {
            ui.set_viewer_dragging(false);
        }
        self.animate_zoom_to(target.0, target.1, target.2, 155.0);
    }
}
