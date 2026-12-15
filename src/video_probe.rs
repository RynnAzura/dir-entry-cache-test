use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VideoProbe {
    pub width: i32,
    pub height: i32,
    pub duration_ms: i64,
    pub codec: Option<String>,
}

fn read_u32_be(f: &mut File) -> Option<u32> {
    let mut b = [0u8; 4];
    f.read_exact(&mut b).ok()?;
    Some(u32::from_be_bytes(b))
}

fn read_u64_be(f: &mut File) -> Option<u64> {
    let mut b = [0u8; 8];
    f.read_exact(&mut b).ok()?;
    Some(u64::from_be_bytes(b))
}

fn read_i32_be(f: &mut File) -> Option<i32> {
    let mut b = [0u8; 4];
    f.read_exact(&mut b).ok()?;
    Some(i32::from_be_bytes(b))
}

/// Lee el encabezado de una caja ISOBMFF (`size`, `fourcc`, `header_len`).
fn read_box_header(f: &mut File, limit: u64) -> Option<(u64, [u8; 4], u64)> {
    let pos = f.stream_position().ok()?;
    if pos + 8 > limit {
        return None;
    }
    let size32 = read_u32_be(f)? as u64;
    let mut fourcc = [0u8; 4];
    f.read_exact(&mut fourcc).ok()?;
    match size32 {
        0 => Some((limit.saturating_sub(pos), fourcc, 8)),
        1 => {
            if pos + 16 > limit {
                return None;
            }
            let size64 = read_u64_be(f)?;
            if size64 < 16 {
                return None;
            }
            Some((size64.min(limit.saturating_sub(pos)), fourcc, 16))
        }
        s if s >= 8 => Some((s.min(limit.saturating_sub(pos)), fourcc, 8)),
        _ => None,
    }
}

fn parse_mvhd_duration_ms(f: &mut File, payload_end: u64) -> Option<i64> {
    let start = f.stream_position().ok()?;
    if start.checked_add(4)? > payload_end {
        return None;
    }
    let mut ver_flags = [0u8; 4];
    f.read_exact(&mut ver_flags).ok()?;
    let version = ver_flags[0];
    let (timescale, duration) = if version == 1 {
        // ver_flags(4) + creation(8) + mod(8) + timescale(4) + duration(8) = 32 bytes
        if start.checked_add(32)? > payload_end {
            return None;
        }
        f.seek(SeekFrom::Current(16)).ok()?;
        let ts = read_u32_be(f)? as u64;
        let dur = read_u64_be(f)?;
        if dur == u64::MAX {
            return None;
        }
        (ts, dur)
    } else if version == 0 {
        // ver_flags(4) + creation(4) + mod(4) + timescale(4) + duration(4) = 20 bytes
        if start.checked_add(20)? > payload_end {
            return None;
        }
        f.seek(SeekFrom::Current(8)).ok()?;
        let ts = read_u32_be(f)? as u64;
        let dur = read_u32_be(f)? as u64;
        if dur == u32::MAX as u64 {
            return None;
        }
        (ts, dur)
    } else {
        return None;
    };
    let _ = f.seek(SeekFrom::Start(payload_end));
    if timescale == 0 || duration == 0 {
        return None;
    }
    let ms = ((duration as u128) * 1000 / (timescale as u128)).min(i64::MAX as u128) as i64;
    Some(ms)
}

fn parse_tkhd_dims(f: &mut File, payload_end: u64) -> Option<(i32, i32)> {
    let start = f.stream_position().ok()?;
    if start.checked_add(4)? > payload_end {
        return None;
    }
    let mut ver_flags = [0u8; 4];
    f.read_exact(&mut ver_flags).ok()?;
    let version = ver_flags[0];
    // Skip creation, mod, track_id, reserved, duration, reserved(8), layer(2), alt_group(2), volume(2), reserved(2)
    let (skip_to_matrix, needed_total): (i64, u64) = if version == 1 {
        (8 + 8 + 4 + 4 + 8 + 8 + 2 + 2 + 2 + 2, 4 + 48 + 36 + 8)
    } else if version == 0 {
        (4 + 4 + 4 + 4 + 4 + 8 + 2 + 2 + 2 + 2, 4 + 36 + 36 + 8)
    } else {
        return None;
    };
    if start.checked_add(needed_total)? > payload_end {
        return None;
    }
    f.seek(SeekFrom::Current(skip_to_matrix)).ok()?;
    // 3x3 transformation matrix (9 * i32, fixed-point 16.16 for a,b,c,d)
    let a = read_i32_be(f)?;
    let b = read_i32_be(f)?;
    let _u = read_i32_be(f)?;
    let c = read_i32_be(f)?;
    let d = read_i32_be(f)?;
    f.seek(SeekFrom::Current(16)).ok()?; // skip remaining 4 matrix entries

    let w_fixed = read_u32_be(f)?;
    let h_fixed = read_u32_be(f)?;
    let _ = f.seek(SeekFrom::Start(payload_end));

    let mut w = (w_fixed >> 16) as i32;
    let mut h = (h_fixed >> 16) as i32;
    if w <= 0 || h <= 0 {
        return None;
    }
    // Rotación ~90° / 270° (videos verticales grabados en móvil, tolerando redondeos en matriz 16.16)
    if b.unsigned_abs() > a.unsigned_abs() && c.unsigned_abs() > d.unsigned_abs() {
        std::mem::swap(&mut w, &mut h);
    }
    Some((w, h))
}

fn parse_mdia_handler(f: &mut File, mdia_start: u64, mdia_end: u64) -> Option<[u8; 4]> {
    let mut pos = mdia_start;
    while pos + 8 <= mdia_end {
        if f.seek(SeekFrom::Start(pos)).is_err() {
            break;
        }
        let Some((bsize, bfourcc, bhdr)) = read_box_header(f, mdia_end) else {
            break;
        };
        let bnext = pos.saturating_add(bsize);
        if bnext <= pos {
            break;
        }
        if &bfourcc == b"hdlr" {
            let pstart = pos + bhdr;
            // ver_flags(4) + pre_defined(4) + handler_type(4)
            if pstart.checked_add(12)? <= bnext && f.seek(SeekFrom::Start(pstart + 8)).is_ok() {
                let mut hdlr = [0u8; 4];
                if f.read_exact(&mut hdlr).is_ok() {
                    return Some(hdlr);
                }
            }
            return None;
        }
        pos = bnext;
    }
    None
}

fn parse_moov(f: &mut File, moov_end: u64) -> VideoProbe {
    let mut out = VideoProbe::default();
    let mut has_verified_vide_track = false;
    let mut pos = f.stream_position().unwrap_or(moov_end);

    while pos + 8 <= moov_end {
        if f.seek(SeekFrom::Start(pos)).is_err() {
            break;
        }
        let Some((box_size, fourcc, hdr_len)) = read_box_header(f, moov_end) else {
            break;
        };
        let next_pos = pos.saturating_add(box_size);
        if next_pos <= pos {
            break;
        }
        let payload_start = pos + hdr_len;

        match &fourcc {
            b"mvhd" => {
                if let Some(ms) = parse_mvhd_duration_ms(f, next_pos) {
                    out.duration_ms = ms;
                }
            }
            b"trak" => {
                let mut tpos = payload_start;
                let mut track_dims: Option<(i32, i32)> = None;
                let mut track_hdlr: Option<[u8; 4]> = None;
                while tpos + 8 <= next_pos {
                    if f.seek(SeekFrom::Start(tpos)).is_err() {
                        break;
                    }
                    let Some((tsize, tfourcc, thdr)) = read_box_header(f, next_pos) else {
                        break;
                    };
                    let tnext = tpos.saturating_add(tsize);
                    if tnext <= tpos {
                        break;
                    }
                    match &tfourcc {
                        b"tkhd" => {
                            if let Some(dims) = parse_tkhd_dims(f, tnext) {
                                track_dims = Some(dims);
                            }
                        }
                        b"mdia" => {
                            track_hdlr = parse_mdia_handler(f, tpos + thdr, tnext);
                        }
                        _ => {}
                    }
                    tpos = tnext;
                }

                if let Some((w, h)) = track_dims {
                    let is_vide = track_hdlr.as_ref() == Some(b"vide");
                    let is_other_handler = track_hdlr.is_some() && !is_vide;
                    if !is_other_handler {
                        let area = w as i64 * h as i64;
                        let cur_area = out.width as i64 * out.height as i64;
                        if (is_vide && !has_verified_vide_track)
                            || (is_vide == has_verified_vide_track
                                && (out.width == 0 || area > cur_area))
                        {
                            out.width = w;
                            out.height = h;
                            if is_vide {
                                has_verified_vide_track = true;
                            }
                        }
                    }
                }
            }
            _ => {}
        }

        pos = next_pos;
    }

    out
}

/// Parser nativo sin procesos externos para contenedores ISOBMFF (`.mp4`, `.m4v`, `.mov`).
pub fn probe_mp4_native(path: &Path) -> Option<VideoProbe> {
    let mut f = File::open(path).ok()?;
    let file_len = f.metadata().ok()?.len();
    if file_len < 16 {
        return None;
    }

    let mut pos = 0u64;
    let mut boxes_checked = 0usize;
    while pos + 8 <= file_len && boxes_checked < 64 {
        boxes_checked += 1;
        f.seek(SeekFrom::Start(pos)).ok()?;
        let (box_size, fourcc, _hdr_len) = read_box_header(&mut f, file_len)?;
        let next_pos = pos.saturating_add(box_size);
        if next_pos <= pos {
            break;
        }
        if &fourcc == b"moov" {
            let probe = parse_moov(&mut f, next_pos);
            if probe.width > 0 && probe.height > 0 {
                return Some(probe);
            }
            return None;
        }
        pos = next_pos;
    }

    None
}

fn parse_ffprobe_output(text: &str) -> Option<VideoProbe> {
    let mut width = 0i32;
    let mut height = 0i32;
    let mut duration_ms = 0i64;
    let mut codec: Option<String> = None;
    let mut rotate = 0i32;

    for line in text.lines() {
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let v = v.trim();
        match k.trim() {
            "width" => width = v.parse().unwrap_or(0),
            "height" => height = v.parse().unwrap_or(0),
            "duration" => {
                if let Ok(sec) = v.parse::<f64>()
                    && sec.is_finite()
                    && sec > 0.0
                {
                    duration_ms = (sec * 1000.0).round() as i64;
                }
            }
            "codec_name" if !v.is_empty() && v != "N/A" => {
                codec = Some(v.to_ascii_uppercase());
            }
            "TAG:rotate" | "rotation" => {
                if let Ok(deg) = v.parse::<f64>()
                    && deg.is_finite()
                {
                    rotate = deg.round() as i32;
                }
            }
            _ => {}
        }
    }

    if rotate.rem_euclid(180) == 90 {
        std::mem::swap(&mut width, &mut height);
    }

    if width > 0 && height > 0 {
        Some(VideoProbe {
            width,
            height,
            duration_ms,
            codec,
        })
    } else {
        None
    }
}

fn probe_via_ffprobe(path: &Path) -> Option<VideoProbe> {
    use std::process::Stdio;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    static FFPROBE_MISSING: AtomicBool = AtomicBool::new(false);
    if FFPROBE_MISSING.load(Ordering::Relaxed) {
        return None;
    }

    let mut cmd = std::process::Command::new("ffprobe");
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }
    cmd.args([
        "-v",
        "error",
        "-select_streams",
        "V:0",
        "-show_entries",
        "stream=width,height,codec_name:stream_tags=rotate:stream_side_data=rotation:format=duration",
        "-of",
        "default=noprint_wrappers=1",
        "-i",
    ])
    .arg(path)
    .stdout(Stdio::piped())
    .stderr(Stdio::null());

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            if e.kind() == std::io::ErrorKind::NotFound {
                FFPROBE_MISSING.store(true, Ordering::Relaxed);
            }
            return None;
        }
    };

    let stdout = child.stdout.take()?;
    let reader_handle = std::thread::spawn(move || {
        let mut buf = Vec::with_capacity(4096);
        let mut limited = stdout.take(256 * 1024);
        let _ = limited.read_to_end(&mut buf);
        buf
    });

    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let bytes = reader_handle.join().unwrap_or_default();
                if !status.success() {
                    return None;
                }
                let text = String::from_utf8_lossy(&bytes);
                return parse_ffprobe_output(&text);
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = reader_handle.join();
                    return None;
                }
                std::thread::sleep(Duration::from_millis(15));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = reader_handle.join();
                return None;
            }
        }
    }
}

/// Sondea dimensiones y duración de un video: usa parser nativo ultrarrápido para MP4/MOV
/// y cae a `ffprobe` para MKV/WebM/AVI, MP4 fragmentados (`duration_ms == 0`) o cuando se pide códec.
pub fn probe_video_metadata(path: &Path, mime_type: &str, want_codec: bool) -> VideoProbe {
    let is_mp4_like = matches!(mime_type, "video/mp4" | "video/quicktime");
    let mut native_fallback: Option<VideoProbe> = None;

    if !want_codec && is_mp4_like {
        if let Some(p) = probe_mp4_native(path) {
            if p.duration_ms > 0 {
                return p;
            }
            // MP4 fragmentado (DASH/fMP4): intentar ffprobe para obtener la duración real
            native_fallback = Some(p);
        }
    }

    if let Some(p) = probe_via_ffprobe(path) {
        return p;
    }

    if let Some(p) = native_fallback {
        return p;
    }

    if is_mp4_like && let Some(p) = probe_mp4_native(path) {
        return p;
    }

    VideoProbe {
        width: -1,
        height: -1,
        duration_ms: -1,
        codec: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn make_box(fourcc: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let len = (8 + payload.len()) as u32;
        let mut out = Vec::with_capacity(len as usize);
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(fourcc);
        out.extend_from_slice(payload);
        out
    }

    fn unique_mp4(label: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "azuramedia_test_mp4_{label}_{}_{}.mp4",
            std::process::id(),
            id
        ))
    }

    #[test]
    fn probe_mp4_native_reads_duration_and_rotated_portrait_dimensions() {
        // Build minimal ftyp + moov(mvhd + trak(tkhd)) with 90-deg rotation matrix
        let ftyp = make_box(b"ftyp", b"isom\0\0\x02\0isom");

        // mvhd v0: ver+flags(4) + ctime(4) + mtime(4) + timescale(1000) + duration(125_500 -> 125.5s)
        let mut mvhd_payload = vec![0u8; 4 + 4 + 4];
        mvhd_payload.extend_from_slice(&1000u32.to_be_bytes());
        mvhd_payload.extend_from_slice(&125_500u32.to_be_bytes());
        let mvhd = make_box(b"mvhd", &mvhd_payload);

        // tkhd v0: ver+flags(4) + skip(36) + matrix(36, 90-deg rot: a=0, b=65536, u=0, c=-65536, d=0) + w(1920<<16) + h(1080<<16)
        let mut tkhd_payload = vec![0u8; 4 + 36];
        tkhd_payload.extend_from_slice(&0i32.to_be_bytes()); // a
        tkhd_payload.extend_from_slice(&(1i32 << 16).to_be_bytes()); // b
        tkhd_payload.extend_from_slice(&0i32.to_be_bytes()); // u
        tkhd_payload.extend_from_slice(&(-(1i32 << 16)).to_be_bytes()); // c
        tkhd_payload.extend_from_slice(&0i32.to_be_bytes()); // d
        tkhd_payload.extend_from_slice(&[0u8; 16]); // remaining 4 matrix entries
        tkhd_payload.extend_from_slice(&(1920u32 << 16).to_be_bytes());
        tkhd_payload.extend_from_slice(&(1080u32 << 16).to_be_bytes());
        let tkhd = make_box(b"tkhd", &tkhd_payload);
        let trak = make_box(b"trak", &tkhd);

        let mut moov_payload = Vec::new();
        moov_payload.extend_from_slice(&mvhd);
        moov_payload.extend_from_slice(&trak);
        let moov = make_box(b"moov", &moov_payload);

        let mut file_bytes = Vec::new();
        file_bytes.extend_from_slice(&ftyp);
        file_bytes.extend_from_slice(&moov);

        let path = unique_mp4("portrait");
        fs::write(&path, &file_bytes).unwrap();
        let probe = probe_mp4_native(&path).expect("should parse synthetic mp4");
        // 1920x1080 rotated 90 deg -> upright 1080x1920
        assert_eq!(probe.width, 1080);
        assert_eq!(probe.height, 1920);
        assert_eq!(probe.duration_ms, 125_500);
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn parse_ffprobe_output_reads_ffmpeg5_side_data_rotation() {
        let out = "codec_name=hevc\nwidth=3840\nheight=2160\nrotation=-90\nduration=14.250\n";
        let probe = parse_ffprobe_output(out).expect("valid ffprobe output");
        assert_eq!(probe.width, 2160);
        assert_eq!(probe.height, 3840);
        assert_eq!(probe.duration_ms, 14_250);
        assert_eq!(probe.codec.as_deref(), Some("HEVC"));
    }

    #[test]
    fn probe_mp4_native_ignores_non_video_tracks_and_unknown_duration_sentinel() {
        let ftyp = make_box(b"ftyp", b"isom\0\0\x02\0isom");

        // mvhd v0 con duración centinela u32::MAX (desconocida) -> duration_ms debe ser 0
        let mut mvhd_payload = vec![0u8; 4 + 4 + 4];
        mvhd_payload.extend_from_slice(&1000u32.to_be_bytes());
        mvhd_payload.extend_from_slice(&u32::MAX.to_be_bytes());
        let mvhd = make_box(b"mvhd", &mvhd_payload);

        let build_tkhd = |w: u32, h: u32| {
            let mut p = vec![0u8; 4 + 36];
            p.extend_from_slice(&(1i32 << 16).to_be_bytes()); // a=1
            p.extend_from_slice(&0i32.to_be_bytes()); // b=0
            p.extend_from_slice(&0i32.to_be_bytes()); // u=0
            p.extend_from_slice(&0i32.to_be_bytes()); // c=0
            p.extend_from_slice(&(1i32 << 16).to_be_bytes()); // d=1
            p.extend_from_slice(&[0u8; 16]);
            p.extend_from_slice(&(w << 16).to_be_bytes());
            p.extend_from_slice(&(h << 16).to_be_bytes());
            make_box(b"tkhd", &p)
        };
        let build_mdia = |hdlr_type: &[u8; 4]| {
            let mut h = vec![0u8; 8]; // ver_flags(4) + pre_defined(4)
            h.extend_from_slice(hdlr_type);
            let hdlr = make_box(b"hdlr", &h);
            make_box(b"mdia", &hdlr)
        };

        // Pista subtítulos con dimensiones gigantes (debe ignorarse)
        let mut sub_trak = build_tkhd(4000, 3000);
        sub_trak.extend_from_slice(&build_mdia(b"subt"));
        let trak_sub = make_box(b"trak", &sub_trak);

        // Pista video real 1280x720
        let mut vid_trak = build_tkhd(1280, 720);
        vid_trak.extend_from_slice(&build_mdia(b"vide"));
        let trak_vid = make_box(b"trak", &vid_trak);

        let mut moov_payload = Vec::new();
        moov_payload.extend_from_slice(&mvhd);
        moov_payload.extend_from_slice(&trak_sub);
        moov_payload.extend_from_slice(&trak_vid);
        let moov = make_box(b"moov", &moov_payload);

        let mut file_bytes = Vec::new();
        file_bytes.extend_from_slice(&ftyp);
        file_bytes.extend_from_slice(&moov);

        let path = unique_mp4("subt_and_sentinel");
        fs::write(&path, &file_bytes).unwrap();
        let probe = probe_mp4_native(&path).expect("should parse video track only");
        assert_eq!(probe.width, 1280);
        assert_eq!(probe.height, 720);
        assert_eq!(probe.duration_ms, 0);
        let _ = fs::remove_file(&path);
    }
}
