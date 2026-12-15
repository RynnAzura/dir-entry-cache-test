use crate::metadata::MediaMetadata;
use crate::scanner::MediaEntry;
use crate::thumbs::DecodedThumb;
use crate::{AppWindow, ViewerMeta};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use slint::{ComponentHandle, Image, SharedString};
use std::path::PathBuf;

pub fn app_data_dir() -> PathBuf {
    #[cfg(target_os = "windows")]
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        return PathBuf::from(local).join("AzuraMediaNative");
    }
    #[cfg(not(target_os = "windows"))]
    if let Ok(home) = std::env::var("HOME") {
        return PathBuf::from(home).join(".local/share/azuramedia-native");
    }
    std::env::current_dir()
        .unwrap_or_else(|_| PathBuf::from("."))
        .join("azuramedia_native_data")
}

pub fn detect_default_user_dir(sub: &str) -> String {
    #[cfg(target_os = "windows")]
    if let Ok(profile) = std::env::var("USERPROFILE") {
        let p = PathBuf::from(profile).join(sub);
        if p.exists() && p.is_dir() {
            return p.to_string_lossy().to_string();
        }
    }
    String::new()
}

pub(super) fn format_bytes(bytes: u64) -> String {
    if bytes == 0 {
        return "0 B".to_string();
    }
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut val = bytes as f64;
    let mut i = 0usize;
    while val >= 1024.0 && i < UNITS.len() - 1 {
        val /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{:.0} {}", val, UNITS[i])
    } else {
        format!("{:.1} {}", val, UNITS[i])
    }
}

pub(super) fn format_time(sec: f64) -> String {
    if !sec.is_finite() || sec < 0.0 {
        return "0:00".to_string();
    }
    let total = sec.floor() as u64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

pub(super) fn format_month_label(ym: &str) -> String {
    let mut parts = ym.split('-');
    let year = parts.next().unwrap_or("");
    let month = match parts.next().unwrap_or("") {
        "01" => "Enero",
        "02" => "Febrero",
        "03" => "Marzo",
        "04" => "Abril",
        "05" => "Mayo",
        "06" => "Junio",
        "07" => "Julio",
        "08" => "Agosto",
        "09" => "Septiembre",
        "10" => "Octubre",
        "11" => "Noviembre",
        "12" => "Diciembre",
        _ => return ym.to_string(),
    };
    format!("{month} {year}")
}

pub(super) fn badge_for_entry(e: &MediaEntry) -> String {
    if e.media_type == "video" {
        if e.duration_ms > 0 {
            format_time(e.duration_ms as f64 / 1000.0)
        } else {
            "VIDEO".to_string()
        }
    } else if e.mime_type == "image/gif" {
        "GIF".to_string()
    } else if e.mime_type == "image/x-raw" {
        "RAW".to_string()
    } else if e.mime_type == "image/svg+xml" {
        "SVG".to_string()
    } else {
        String::new()
    }
}

#[inline]
pub(super) fn decoded_to_slint_image(t: &DecodedThumb) -> Image {
    t.to_slint_image()
}

fn format_unix_secs_utc(total_secs: i64) -> String {
    let days = total_secs.div_euclid(86_400);
    let secs_of_day = total_secs.rem_euclid(86_400);
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;

    // Algoritmo civil_from_days (Howard Hinnant), exacto para todo el calendario gregoriano.
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };

    format!("{year:04}-{m:02}-{d:02} {hour:02}:{minute:02}")
}

#[cfg(target_os = "windows")]
fn unix_secs_to_local_parts(secs: i64) -> Option<(i32, u32, u32, u32, u32)> {
    #[repr(C)]
    #[derive(Default)]
    struct CrtTm {
        tm_sec: i32,
        tm_min: i32,
        tm_hour: i32,
        tm_mday: i32,
        tm_mon: i32,
        tm_year: i32,
        tm_wday: i32,
        tm_yday: i32,
        tm_isdst: i32,
    }
    unsafe extern "C" {
        fn _localtime64_s(tm_dest: *mut CrtTm, source_time: *const i64) -> i32;
    }
    let mut tm = CrtTm::default();
    let rc = unsafe { _localtime64_s(&mut tm, &secs) };
    if rc != 0 {
        return None;
    }
    Some((
        tm.tm_year + 1900,
        (tm.tm_mon + 1).max(1) as u32,
        tm.tm_mday.max(1) as u32,
        tm.tm_hour.clamp(0, 23) as u32,
        tm.tm_min.clamp(0, 59) as u32,
    ))
}

#[cfg(not(target_os = "windows"))]
fn unix_secs_to_local_parts(_secs: i64) -> Option<(i32, u32, u32, u32, u32)> {
    None
}

pub(super) fn format_unix_ms_local(unix_ms: u64) -> String {
    if unix_ms == 0 {
        return String::new();
    }
    let total_secs = (unix_ms / 1000) as i64;
    if let Some((year, month, day, hour, minute)) = unix_secs_to_local_parts(total_secs) {
        return format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}");
    }
    format_unix_secs_utc(total_secs)
}

pub(super) fn friendly_format_label(entry: &MediaEntry, is_animated_gif: bool) -> String {
    if is_animated_gif {
        return "GIF animado".to_string();
    }
    let ext = std::path::Path::new(&entry.name)
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_uppercase())
        .unwrap_or_default();
    match entry.mime_type.as_str() {
        "image/jpeg" => "JPEG".to_string(),
        "image/png" => "PNG".to_string(),
        "image/gif" => "GIF".to_string(),
        "image/webp" => "WebP".to_string(),
        "image/bmp" => "BMP".to_string(),
        "image/tiff" => "TIFF".to_string(),
        "image/svg+xml" => "SVG vectorial".to_string(),
        "image/heic" | "image/heif" => "HEIF / HEIC".to_string(),
        "image/avif" => "AVIF".to_string(),
        "image/x-raw" if !ext.is_empty() => format!("RAW ({ext})"),
        "image/x-raw" => "RAW".to_string(),
        "video/mp4" => "Video MP4".to_string(),
        "video/quicktime" => "Video MOV".to_string(),
        "video/x-matroska" => "Video MKV".to_string(),
        "video/webm" => "Video WebM".to_string(),
        "video/x-msvideo" => "Video AVI".to_string(),
        _ if !ext.is_empty() => ext,
        other => other.to_string(),
    }
}

pub(super) fn clean_codec_label(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let first = trimmed
        .split_whitespace()
        .next()
        .unwrap_or(trimmed)
        .to_ascii_lowercase();
    match first.as_str() {
        "h264" | "avc1" => "H.264 / AVC".to_string(),
        "hevc" | "h265" | "hvc1" | "hev1" => "H.265 / HEVC".to_string(),
        "av1" | "av01" => "AV1".to_string(),
        "vp9" => "VP9".to_string(),
        "vp8" => "VP8".to_string(),
        "mpeg4" => "MPEG-4".to_string(),
        "aac" => "AAC".to_string(),
        "opus" => "Opus".to_string(),
        "mp3" => "MP3".to_string(),
        "flac" => "FLAC".to_string(),
        "ac3" => "Dolby Digital (AC-3)".to_string(),
        "eac3" => "Dolby Digital Plus (E-AC-3)".to_string(),
        "vorbis" => "Vorbis".to_string(),
        _ => first.to_ascii_uppercase(),
    }
}

#[derive(Clone, Debug, Default)]
pub(super) struct LiveViewerMeta {
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub duration_secs: Option<f64>,
    pub video_codec: Option<String>,
    pub audio_codec: Option<String>,
    pub fps: Option<f64>,
    pub gif_frames: Option<usize>,
    pub gif_duration_ms: Option<u64>,
}

pub(super) fn build_viewer_meta_struct(
    entry: &MediaEntry,
    meta: Option<&MediaMetadata>,
    live: Option<&LiveViewerMeta>,
) -> ViewerMeta {
    let live_size = meta.map(|m| m.size).unwrap_or(entry.size);
    let is_anim_gif = live.and_then(|l| l.gif_frames).is_some_and(|n| n > 1);

    let resolution = live
        .and_then(|l| match (l.width, l.height) {
            (Some(w), Some(h)) if w > 0 && h > 0 => Some(format!("{w} × {h}")),
            _ => None,
        })
        .or_else(|| {
            meta.and_then(|m| match (m.width, m.height) {
                (Some(w), Some(h)) => Some(format!("{w} × {h}")),
                _ => None,
            })
        })
        .or_else(|| {
            if entry.width > 0 && entry.height > 0 {
                Some(format!("{} × {}", entry.width, entry.height))
            } else {
                None
            }
        })
        .unwrap_or_default();

    let duration = if let Some(frames) = live.and_then(|l| l.gif_frames) {
        let dur_ms = live.and_then(|l| l.gif_duration_ms).unwrap_or(0);
        if dur_ms > 0 {
            format!("{:.1} s · {frames} fotogramas", dur_ms as f64 / 1000.0)
        } else {
            format!("{frames} fotogramas")
        }
    } else {
        live.and_then(|l| l.duration_secs)
            .filter(|&s| s > 0.0)
            .map(format_time)
            .or_else(|| {
                meta.and_then(|m| m.duration_ms)
                    .or_else(|| (entry.duration_ms > 0).then_some(entry.duration_ms))
                    .map(|ms| format_time(ms as f64 / 1000.0))
            })
            .unwrap_or_default()
    };

    let codec = live
        .and_then(|l| l.video_codec.as_deref())
        .map(clean_codec_label)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            meta.and_then(|m| m.video_codec.as_deref())
                .map(clean_codec_label)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_default();

    let audio_codec = live
        .and_then(|l| l.audio_codec.as_deref())
        .map(clean_codec_label)
        .filter(|s| !s.is_empty())
        .unwrap_or_default();

    let fps_text = live
        .and_then(|l| l.fps)
        .filter(|&f| f.is_finite() && f > 0.0)
        .map(|f| {
            if (f - f.round()).abs() < 0.05 {
                format!("{} fps", f.round() as i32)
            } else {
                format!("{f:.2} fps")
            }
        })
        .unwrap_or_default();

    let (date_label, date_value) = if let Some(taken) = meta.and_then(|m| m.date_taken.clone()) {
        ("CAPTURA", taken)
    } else {
        let fallback = format_unix_ms_local(entry.last_modified);
        if fallback.is_empty() {
            ("", String::new())
        } else {
            ("FECHA", fallback)
        }
    };

    let camera = meta
        .map(|m| {
            [m.camera_make.as_deref(), m.camera_model.as_deref()]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" ")
        })
        .unwrap_or_default();
    let lens = meta.and_then(|m| m.lens.clone()).unwrap_or_default();
    let exposure = meta
        .map(|m| {
            let iso_txt = m.iso.as_ref().map(|v| format!("ISO {v}"));
            [
                m.focal_length.as_deref(),
                m.aperture.as_deref(),
                m.shutter_speed.as_deref(),
                iso_txt.as_deref(),
            ]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" · ")
        })
        .unwrap_or_default();

    ViewerMeta {
        name: SharedString::from(entry.name.as_str()),
        path: SharedString::from(entry.path.as_str()),
        size_text: SharedString::from(format_bytes(live_size)),
        format_label: SharedString::from(friendly_format_label(entry, is_anim_gif)),
        mime_type: SharedString::from(entry.mime_type.as_str()),
        resolution: SharedString::from(resolution),
        duration: SharedString::from(duration),
        codec: SharedString::from(codec),
        audio_codec: SharedString::from(audio_codec),
        fps_text: SharedString::from(fps_text),
        date_label: SharedString::from(date_label),
        date_value: SharedString::from(date_value),
        camera: SharedString::from(camera),
        lens: SharedString::from(lens),
        exposure: SharedString::from(exposure),
    }
}

pub fn extract_parent_hwnd(ui: &AppWindow) -> Option<isize> {
    let wh = ui.window().window_handle();
    let raw = wh.window_handle().ok()?;
    match raw.as_raw() {
        RawWindowHandle::Win32(h) => Some(h.hwnd.get()),
        _ => None,
    }
}

#[cfg(target_os = "windows")]
pub fn apply_dark_titlebar(hwnd_raw: isize) {
    use std::ffi::c_void;
    use windows::Win32::Foundation::{BOOL, HWND};
    use windows::Win32::Graphics::Dwm::{
        DWMWA_CAPTION_COLOR, DWMWA_TEXT_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWINDOWATTRIBUTE,
        DwmSetWindowAttribute,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SetWindowPos,
    };

    let hwnd = HWND(hwnd_raw as *mut c_void);
    let enabled = BOOL(1);
    unsafe {
        let res = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            &enabled as *const _ as *const c_void,
            std::mem::size_of::<BOOL>() as u32,
        );
        if res.is_err() {
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWINDOWATTRIBUTE(19),
                &enabled as *const _ as *const c_void,
                std::mem::size_of::<BOOL>() as u32,
            );
        }
        let caption_color: u32 = 0x0010_0e0e;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_CAPTION_COLOR,
            &caption_color as *const _ as *const c_void,
            std::mem::size_of::<u32>() as u32,
        );
        let text_color: u32 = 0x00f5_f4f4;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_TEXT_COLOR,
            &text_color as *const _ as *const c_void,
            std::mem::size_of::<u32>() as u32,
        );
        let _ = SetWindowPos(
            hwnd,
            HWND::default(),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
        );
    }
}

#[cfg(not(target_os = "windows"))]
pub fn apply_dark_titlebar(_hwnd_raw: isize) {}

/// Verifica que la posición restaurada de la ventana intersecte algún monitor conectado
/// para evitar que la ventana quede invisible tras desconectar una pantalla secundaria.
#[cfg(target_os = "windows")]
pub fn is_window_pos_visible_on_monitors(x: i32, y: i32, w: u32, h: u32) -> bool {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTONULL, MonitorFromPoint};

    let probes = [
        POINT {
            x: x.saturating_add(40),
            y: y.saturating_add(20),
        },
        POINT {
            x: x.saturating_add((w / 2) as i32),
            y: y.saturating_add(20),
        },
        POINT {
            x: x.saturating_add((w / 2) as i32),
            y: y.saturating_add((h / 2) as i32),
        },
    ];
    probes.iter().any(|&pt| {
        let hmon = unsafe { MonitorFromPoint(pt, MONITOR_DEFAULTTONULL) };
        !hmon.0.is_null()
    })
}

#[cfg(not(target_os = "windows"))]
pub fn is_window_pos_visible_on_monitors(_x: i32, _y: i32, _w: u32, _h: u32) -> bool {
    true
}

/// Ajusta un rectángulo de ventana (posición exterior + tamaño cliente en píxeles físicos)
/// para que permanezca completamente dentro del área de trabajo del monitor (sin quedar
/// cortada detrás de la barra de tareas ni fuera de pantalla).
pub fn clamp_rect_to_bounds(
    x: i32,
    y: i32,
    w: u32,
    h: u32,
    work_left: i32,
    work_top: i32,
    work_right: i32,
    work_bottom: i32,
    chrome_w: u32,
    chrome_h: u32,
) -> (i32, i32, u32, u32) {
    let work_w = (work_right - work_left).max(1) as u32;
    let work_h = (work_bottom - work_top).max(1) as u32;
    let max_client_w = work_w.saturating_sub(chrome_w).max(320).min(work_w);
    let max_client_h = work_h.saturating_sub(chrome_h).max(240).min(work_h);
    let cw = w.min(max_client_w);
    let ch = h.min(max_client_h);
    let outer_w = cw.saturating_add(chrome_w).min(work_w) as i32;
    let outer_h = ch.saturating_add(chrome_h).min(work_h) as i32;
    let max_x = work_right.saturating_sub(outer_w).max(work_left);
    let max_y = work_bottom.saturating_sub(outer_h).max(work_top);
    let cx = x.clamp(work_left, max_x);
    let cy = y.clamp(work_top, max_y);
    (cx, cy, cw, ch)
}

/// Clampea tamaño y posición físicos de una ventana normal al área de trabajo (`rcWork`)
/// del monitor correspondiente, respetando el `scale_factor` real del monitor.
#[cfg(target_os = "windows")]
pub fn clamp_window_rect_to_work_area(
    x: Option<i32>,
    y: Option<i32>,
    w: u32,
    h: u32,
    scale_factor: f32,
) -> (Option<(i32, i32)>, u32, u32) {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTOPRIMARY, MONITORINFO,
        MonitorFromPoint,
    };

    let sf = scale_factor.max(1.0);
    let chrome_w = (16.0 * sf).round() as u32;
    let chrome_h = (40.0 * sf).round() as u32;

    let visible_pos = x
        .zip(y)
        .filter(|&(px, py)| is_window_pos_visible_on_monitors(px, py, w, h));

    let hmon = unsafe {
        match visible_pos {
            Some((px, py)) => {
                let center = POINT {
                    x: px.saturating_add((w / 2) as i32),
                    y: py.saturating_add((h / 2) as i32),
                };
                MonitorFromPoint(center, MONITOR_DEFAULTTONEAREST)
            }
            None => MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY),
        }
    };

    if hmon.0.is_null() {
        return (visible_pos, w, h);
    }

    let mut mi = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if unsafe { !GetMonitorInfoW(hmon, &mut mi).as_bool() } {
        return (visible_pos, w, h);
    }

    let rc = mi.rcWork;
    match visible_pos {
        Some((px, py)) => {
            let (cx, cy, cw, ch) = clamp_rect_to_bounds(
                px, py, w, h, rc.left, rc.top, rc.right, rc.bottom, chrome_w, chrome_h,
            );
            (Some((cx, cy)), cw, ch)
        }
        None => {
            let (_, _, cw, ch) = clamp_rect_to_bounds(
                rc.left, rc.top, w, h, rc.left, rc.top, rc.right, rc.bottom, chrome_w, chrome_h,
            );
            (None, cw, ch)
        }
    }
}

#[cfg(not(target_os = "windows"))]
pub fn clamp_window_rect_to_work_area(
    x: Option<i32>,
    y: Option<i32>,
    w: u32,
    h: u32,
    _scale_factor: f32,
) -> (Option<(i32, i32)>, u32, u32) {
    (x.zip(y), w, h)
}

/// Calcula el rectángulo de pantalla completa sin bordes agregando 1 px en un borde libre
/// para evitar la promoción exacta DXGI/MPO que dispara el congelamiento del cursor en AMD.
pub fn compute_borderless_fullscreen_rect(
    mon_left: i32,
    mon_top: i32,
    mon_right: i32,
    mon_bottom: i32,
    has_monitor_below: bool,
    has_monitor_above: bool,
    has_monitor_right: bool,
) -> (i32, i32, i32, i32) {
    let w = (mon_right - mon_left).max(1);
    let h = (mon_bottom - mon_top).max(1);
    if !has_monitor_below {
        (mon_left, mon_top, w, h + 1)
    } else if !has_monitor_above {
        (mon_left, mon_top - 1, w, h + 1)
    } else if !has_monitor_right {
        (mon_left, mon_top, w + 1, h)
    } else {
        (mon_left, mon_top, w, h + 1)
    }
}

#[cfg(target_os = "windows")]
struct SavedBorderlessWindow {
    hwnd: isize,
    style: i32,
    ex_style: i32,
    placement: windows::Win32::UI::WindowsAndMessaging::WINDOWPLACEMENT,
}

#[cfg(target_os = "windows")]
static BORDERLESS_STATE: std::sync::OnceLock<std::sync::Mutex<Option<SavedBorderlessWindow>>> =
    std::sync::OnceLock::new();

/// Alterna pantalla completa sin bordes vía Win32 (+1 px fuera de `rcMonitor`) para ocultar
/// la barra de tareas sin disparar el gancho fullscreen de drivers gráficos híbridos.
#[cfg(target_os = "windows")]
pub fn set_borderless_fullscreen(ui: &AppWindow, enable: bool) {
    use std::ffi::c_void;
    use windows::Win32::Foundation::{HWND, POINT};
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTONULL, MONITORINFO,
        MonitorFromPoint, MonitorFromWindow,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        GWL_EXSTYLE, GWL_STYLE, GetWindowLongW, GetWindowPlacement, HWND_TOP, SWP_FRAMECHANGED,
        SWP_NOMOVE, SWP_NOOWNERZORDER, SWP_NOSIZE, SWP_NOZORDER, SetWindowLongW,
        SetWindowPlacement, SetWindowPos, WINDOWPLACEMENT, WS_CAPTION, WS_EX_CLIENTEDGE,
        WS_EX_DLGMODALFRAME, WS_EX_STATICEDGE, WS_EX_WINDOWEDGE, WS_MAXIMIZE, WS_MAXIMIZEBOX,
        WS_MINIMIZEBOX, WS_SYSMENU, WS_THICKFRAME,
    };

    let Some(hwnd_raw) = extract_parent_hwnd(ui) else {
        ui.window().set_fullscreen(enable);
        return;
    };
    let hwnd = HWND(hwnd_raw as *mut c_void);
    let slot = BORDERLESS_STATE.get_or_init(|| std::sync::Mutex::new(None));

    if enable {
        let Ok(mut guard) = slot.lock() else {
            return;
        };
        if guard.as_ref().is_some_and(|s| s.hwnd == hwnd_raw) {
            return;
        }
        unsafe {
            let style = GetWindowLongW(hwnd, GWL_STYLE);
            let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE);
            let mut placement = WINDOWPLACEMENT {
                length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
                ..Default::default()
            };
            let _ = GetWindowPlacement(hwnd, &mut placement);

            let hmon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
            let mut mi = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            if hmon.0.is_null() || !GetMonitorInfoW(hmon, &mut mi).as_bool() {
                drop(guard);
                ui.window().set_fullscreen(true);
                return;
            }

            let rc = mi.rcMonitor;
            let mid_x = rc.left + (rc.right - rc.left) / 2;
            let mid_y = rc.top + (rc.bottom - rc.top) / 2;
            let has_below = !MonitorFromPoint(
                POINT {
                    x: mid_x,
                    y: rc.bottom,
                },
                MONITOR_DEFAULTTONULL,
            )
            .0
            .is_null();
            let has_above = !MonitorFromPoint(
                POINT {
                    x: mid_x,
                    y: rc.top - 1,
                },
                MONITOR_DEFAULTTONULL,
            )
            .0
            .is_null();
            let has_right = !MonitorFromPoint(
                POINT {
                    x: rc.right,
                    y: mid_y,
                },
                MONITOR_DEFAULTTONULL,
            )
            .0
            .is_null();

            let (bx, by, bw, bh) = compute_borderless_fullscreen_rect(
                rc.left, rc.top, rc.right, rc.bottom, has_below, has_above, has_right,
            );

            *guard = Some(SavedBorderlessWindow {
                hwnd: hwnd_raw,
                style,
                ex_style,
                placement,
            });
            drop(guard);

            let chrome_mask = (WS_CAPTION.0
                | WS_THICKFRAME.0
                | WS_MINIMIZEBOX.0
                | WS_MAXIMIZEBOX.0
                | WS_SYSMENU.0
                | WS_MAXIMIZE.0) as i32;
            let ex_mask = (WS_EX_DLGMODALFRAME.0
                | WS_EX_WINDOWEDGE.0
                | WS_EX_CLIENTEDGE.0
                | WS_EX_STATICEDGE.0) as i32;

            SetWindowLongW(hwnd, GWL_STYLE, style & !chrome_mask);
            SetWindowLongW(hwnd, GWL_EXSTYLE, ex_style & !ex_mask);
            let _ = SetWindowPos(
                hwnd,
                HWND_TOP,
                bx,
                by,
                bw,
                bh,
                SWP_NOOWNERZORDER | SWP_FRAMECHANGED,
            );
        }
    } else {
        let saved = slot.lock().ok().and_then(|mut g| g.take());
        let Some(saved) = saved.filter(|s| s.hwnd == hwnd_raw) else {
            ui.window().set_fullscreen(false);
            return;
        };
        unsafe {
            // Restaurar estilo base sin WS_MAXIMIZE para que SetWindowPlacement aplique el estado exacto.
            let base_style = saved.style & !(WS_MAXIMIZE.0 as i32);
            SetWindowLongW(hwnd, GWL_STYLE, base_style);
            SetWindowLongW(hwnd, GWL_EXSTYLE, saved.ex_style);
            let _ = SetWindowPlacement(hwnd, &saved.placement);
            let _ = SetWindowPos(
                hwnd,
                HWND::default(),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOOWNERZORDER | SWP_FRAMECHANGED,
            );
        }
        apply_dark_titlebar(hwnd_raw);
    }
}

#[cfg(not(target_os = "windows"))]
pub fn set_borderless_fullscreen(ui: &AppWindow, enable: bool) {
    ui.window().set_fullscreen(enable);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formatting_helpers_handle_edge_cases() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1536), "1.5 KB");
        assert_eq!(format_bytes(2 * 1024 * 1024), "2.0 MB");

        assert_eq!(format_time(-5.0), "0:00");
        assert_eq!(format_time(f64::NAN), "0:00");
        assert_eq!(format_time(65.9), "1:05");
        assert_eq!(format_time(3661.0), "1:01:01");

        assert_eq!(format_month_label("2025-07"), "Julio 2025");
        assert_eq!(format_month_label("invalid"), "invalid");

        let mut vid = MediaEntry {
            library_id: 1,
            name: "clip.mp4".to_string(),
            path: "clip.mp4".to_string(),
            relative_path: "lib:1/clip.mp4".to_string(),
            parent_folder: "lib:1".to_string(),
            mime_type: "video/mp4".to_string(),
            media_type: "video".to_string(),
            size: 10,
            last_modified: 10,
            width: 1920,
            height: 1080,
            duration_ms: 134_000,
        };
        assert_eq!(badge_for_entry(&vid), "2:14");
        vid.duration_ms = 0;
        assert_eq!(badge_for_entry(&vid), "VIDEO");

        assert_eq!(format_unix_ms_local(0), "");
        assert_eq!(format_unix_secs_utc(1_735_689_600), "2025-01-01 00:00");
        let local_sample = format_unix_ms_local(1_735_689_600_000);
        assert_eq!(local_sample.len(), 16);
        assert_eq!(&local_sample[4..5], "-");
        assert_eq!(&local_sample[7..8], "-");
        assert_eq!(&local_sample[10..11], " ");
        assert_eq!(&local_sample[13..14], ":");
        assert_eq!(clean_codec_label("h264 (H.264 / AVC)"), "H.264 / AVC");
        assert_eq!(clean_codec_label("hevc"), "H.265 / HEVC");
        assert_eq!(friendly_format_label(&vid, false), "Video MP4");
    }

    #[test]
    fn clamp_rect_keeps_window_inside_work_area() {
        // Monitor 1920x1080 con barra de tareas de 50 px abajo (rcWork = 0..1920, 0..1030) y DPI 125%
        let (x, y, w, h) = clamp_rect_to_bounds(100, 900, 1400, 900, 0, 0, 1920, 1030, 20, 50);
        assert_eq!((w, h), (1400, 900));
        assert_eq!(x, 100);
        assert_eq!(y, 80); // 1030 - (900 + 50) = 80, nunca cae detrás de la barra de tareas

        // Ventana más grande que el área de trabajo se recorta al espacio disponible
        let (x2, y2, w2, h2) = clamp_rect_to_bounds(-50, -30, 2500, 1500, 0, 0, 1920, 1030, 20, 50);
        assert_eq!((x2, y2), (0, 0));
        assert_eq!((w2, h2), (1900, 980));
    }

    #[test]
    fn borderless_fullscreen_rect_avoids_exact_monitor_match_and_adjacent_screens() {
        assert_eq!(
            compute_borderless_fullscreen_rect(0, 0, 1920, 1080, false, false, false),
            (0, 0, 1920, 1081)
        );
        assert_eq!(
            compute_borderless_fullscreen_rect(0, 0, 1920, 1080, true, false, false),
            (0, -1, 1920, 1081)
        );
        assert_eq!(
            compute_borderless_fullscreen_rect(0, 0, 1920, 1080, true, true, false),
            (0, 0, 1921, 1080)
        );
    }
}
