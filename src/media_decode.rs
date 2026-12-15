use exif::{In, Reader, Tag};
use image::RgbaImage;
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::{Arc, OnceLock};

pub const MAX_SVG_FILE_BYTES: u64 = 32 * 1024 * 1024;

static SVG_FONTDB: OnceLock<Arc<resvg::usvg::fontdb::Database>> = OnceLock::new();

pub fn svg_usvg_options() -> resvg::usvg::Options<'static> {
    let fontdb = SVG_FONTDB.get_or_init(|| {
        let mut db = resvg::usvg::fontdb::Database::new();
        db.load_system_fonts();
        Arc::new(db)
    });
    resvg::usvg::Options {
        fontdb: Arc::clone(fontdb),
        ..resvg::usvg::Options::default()
    }
}

#[derive(Default)]
struct IfdPreviewFields {
    jpeg_off: Option<u64>,
    jpeg_len: Option<u64>,
    strip_off: Option<u64>,
    strip_len: Option<u64>,
}

#[inline]
pub fn is_svg_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("svg"))
}

#[inline]
pub fn is_gif_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("gif"))
}

#[inline]
pub fn is_shell_only_path(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
        e.eq_ignore_ascii_case("heic")
            || e.eq_ignore_ascii_case("heif")
            || e.eq_ignore_ascii_case("avif")
    })
}

#[inline]
pub fn is_raw_path(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
        e.eq_ignore_ascii_case("dng")
            || e.eq_ignore_ascii_case("cr2")
            || e.eq_ignore_ascii_case("cr3")
            || e.eq_ignore_ascii_case("nef")
            || e.eq_ignore_ascii_case("arw")
            || e.eq_ignore_ascii_case("orf")
            || e.eq_ignore_ascii_case("raf")
            || e.eq_ignore_ascii_case("rw2")
            || e.eq_ignore_ascii_case("pef")
            || e.eq_ignore_ascii_case("srw")
    })
}

pub fn apply_orientation_rgba(img: RgbaImage, orientation: u32) -> RgbaImage {
    use image::imageops;
    match orientation {
        2 => imageops::flip_horizontal(&img),
        3 => imageops::rotate180(&img),
        4 => imageops::flip_vertical(&img),
        5 => imageops::flip_horizontal(&imageops::rotate90(&img)),
        6 => imageops::rotate90(&img),
        7 => imageops::flip_horizontal(&imageops::rotate270(&img)),
        8 => imageops::rotate270(&img),
        _ => img,
    }
}

fn verify_jpeg_range(
    file: &mut File,
    start: u64,
    len: u64,
    file_len: u64,
    min_bytes: u64,
) -> bool {
    if len <= min_bytes || len >= 25 * 1024 * 1024 || start.saturating_add(len) > file_len {
        return false;
    }
    let mut head = [0u8; 3];
    let mut tail = [0u8; 2];
    if file.seek(SeekFrom::Start(start)).is_err() || file.read_exact(&mut head).is_err() {
        return false;
    }
    if head != [0xFF, 0xD8, 0xFF] {
        return false;
    }
    if file.seek(SeekFrom::Start(start + len - 2)).is_err() || file.read_exact(&mut tail).is_err() {
        return false;
    }
    tail == [0xFF, 0xD9]
}

fn find_raw_previews_via_exif(
    file: &mut File,
    file_len: u64,
    min_bytes: u64,
) -> (u32, Vec<(u64, u64)>) {
    let mut reader = BufReader::with_capacity(64 * 1024, &*file);
    let Ok(exif) = Reader::new().read_from_container(&mut reader) else {
        return (1, Vec::new());
    };

    let orientation = exif
        .get_field(Tag::Orientation, In::PRIMARY)
        .and_then(|f| f.value.get_uint(0))
        .unwrap_or(1);

    let mut per_ifd: HashMap<In, IfdPreviewFields> = HashMap::new();
    for field in exif.fields() {
        let entry = per_ifd.entry(field.ifd_num).or_default();
        match field.tag {
            Tag::JPEGInterchangeFormat => {
                entry.jpeg_off = field.value.get_uint(0).map(u64::from);
            }
            Tag::JPEGInterchangeFormatLength => {
                entry.jpeg_len = field.value.get_uint(0).map(u64::from);
            }
            Tag::StripOffsets => {
                entry.strip_off = field.value.get_uint(0).map(u64::from);
            }
            Tag::StripByteCounts => {
                entry.strip_len = field.value.get_uint(0).map(u64::from);
            }
            _ => {}
        }
    }

    let mut candidates: Vec<(u64, u64)> = Vec::new();
    for f in per_ifd.into_values() {
        if let (Some(o), Some(l)) = (f.jpeg_off, f.jpeg_len)
            && l > min_bytes
            && l < 25 * 1024 * 1024
        {
            candidates.push((o, l));
        }
        if let (Some(o), Some(l)) = (f.strip_off, f.strip_len)
            && l > min_bytes
            && l < 25 * 1024 * 1024
        {
            candidates.push((o, l));
        }
    }

    candidates.sort_unstable_by_key(|a| std::cmp::Reverse(a.1));
    candidates.dedup();

    let mut verified = Vec::with_capacity(candidates.len());
    for (start, len) in candidates {
        if verify_jpeg_range(file, start, len, file_len, min_bytes) {
            verified.push((start, len));
        }
    }

    (orientation, verified)
}

fn is_valid_jpeg_marker_after_soi(b: u8) -> bool {
    matches!(b, 0xC0..=0xC4 | 0xDB | 0xE0..=0xEF | 0xFE)
}

fn scan_raw_embedded_jpeg_candidates(
    file: &mut File,
    min_bytes: u64,
) -> Result<Vec<(u64, u64)>, String> {
    file.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
    let mut buf = vec![0u8; 128 * 1024];
    let mut file_offset: u64 = 0;

    let mut open_starts: Vec<u64> = Vec::with_capacity(8);
    let mut candidates: Vec<(u64, u64)> = Vec::with_capacity(8);
    let mut tail_prev3: u8 = 0;
    let mut tail_prev2: u8 = 0;
    let mut tail_prev1: u8 = 0;

    let mut record_candidate = |start: u64, len: u64| {
        if len > min_bytes && len < 25 * 1024 * 1024 {
            candidates.push((start, len));
        }
    };

    loop {
        let n = file.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        let slice = &buf[..n];

        // Comprobar secuencias de 4 bytes FF D8 FF <marker> que crucen el límite de 128 KB
        if n >= 1 {
            if tail_prev3 == 0xFF
                && tail_prev2 == 0xD8
                && tail_prev1 == 0xFF
                && is_valid_jpeg_marker_after_soi(slice[0])
                && file_offset >= 3
                && open_starts.len() < 8
            {
                open_starts.push(file_offset - 3);
            }
            if tail_prev1 == 0xFF
                && slice[0] == 0xD9
                && let Some(start) = open_starts.pop()
            {
                let len = (file_offset + 1).saturating_sub(start);
                record_candidate(start, len);
            }
        }
        if n >= 2
            && tail_prev2 == 0xFF
            && tail_prev1 == 0xD8
            && slice[0] == 0xFF
            && is_valid_jpeg_marker_after_soi(slice[1])
            && file_offset >= 2
            && open_starts.len() < 8
        {
            open_starts.push(file_offset - 2);
        }
        if n >= 3
            && tail_prev1 == 0xFF
            && slice[0] == 0xD8
            && slice[1] == 0xFF
            && is_valid_jpeg_marker_after_soi(slice[2])
            && file_offset >= 1
            && open_starts.len() < 8
        {
            open_starts.push(file_offset - 1);
        }

        let mut i = 0;
        while i < n {
            let Some(rel) = slice[i..].iter().position(|&b| b == 0xFF) else {
                break;
            };
            let idx = i + rel;
            if idx + 3 < n
                && slice[idx + 1] == 0xD8
                && slice[idx + 2] == 0xFF
                && is_valid_jpeg_marker_after_soi(slice[idx + 3])
            {
                if open_starts.len() < 8 {
                    open_starts.push(file_offset + idx as u64);
                }
                i = idx + 3;
            } else if idx + 1 < n && slice[idx + 1] == 0xD9 {
                if let Some(start) = open_starts.pop() {
                    let end_pos = file_offset + idx as u64 + 2;
                    let len = end_pos.saturating_sub(start);
                    record_candidate(start, len);
                }
                i = idx + 2;
            } else {
                i = idx + 1;
            }
        }

        if n >= 3 {
            tail_prev3 = slice[n - 3];
            tail_prev2 = slice[n - 2];
            tail_prev1 = slice[n - 1];
        } else if n == 2 {
            tail_prev3 = tail_prev1;
            tail_prev2 = slice[0];
            tail_prev1 = slice[1];
        } else {
            tail_prev3 = tail_prev2;
            tail_prev2 = tail_prev1;
            tail_prev1 = slice[0];
        }
        file_offset += n as u64;
    }

    if candidates.is_empty() {
        return Err("RAW sin vista previa JPEG embebida.".to_string());
    }
    candidates.sort_by_key(|&(_, len)| std::cmp::Reverse(len));
    Ok(candidates)
}

fn pick_largest_valid_candidate(file: &mut File, candidates: &[(u64, u64)]) -> (u64, u64) {
    let mut hdr = vec![0u8; 64 * 1024];
    for &(start, len) in candidates.iter().take(8) {
        let to_read = (len as usize).min(hdr.len());
        if file.seek(SeekFrom::Start(start)).is_ok()
            && file.read_exact(&mut hdr[..to_read]).is_ok()
            && imagesize::blob_size(&hdr[..to_read]).is_ok()
        {
            return (start, len);
        }
    }
    candidates[0]
}

fn pick_smallest_sufficient_candidate(
    file: &mut File,
    candidates: &[(u64, u64)],
    min_side: u32,
) -> (u64, u64) {
    let mut hdr = vec![0u8; 64 * 1024];
    let mut best_sufficient: Option<(u32, u64, u64)> = None; // (long_side, len, start)
    let mut best_fallback: Option<(u32, u64, u64)> = None;

    for &(start, len) in candidates.iter().take(12) {
        let to_read = (len as usize).min(hdr.len());
        if file.seek(SeekFrom::Start(start)).is_ok()
            && file.read_exact(&mut hdr[..to_read]).is_ok()
            && let Ok(sz) = imagesize::blob_size(&hdr[..to_read])
        {
            let long_side = sz.width.max(sz.height) as u32;
            if long_side >= min_side {
                let replace = best_sufficient.is_none_or(|(b_side, b_len, _)| {
                    (long_side, len) < (b_side, b_len)
                });
                if replace {
                    best_sufficient = Some((long_side, len, start));
                }
            } else {
                let replace = best_fallback.is_none_or(|(b_side, b_len, _)| {
                    (long_side, len) > (b_side, b_len)
                });
                if replace {
                    best_fallback = Some((long_side, len, start));
                }
            }
        }
    }

    if let Some((_, len, start)) = best_sufficient {
        (start, len)
    } else if let Some((_, len, start)) = best_fallback {
        (start, len)
    } else {
        candidates[0]
    }
}

/// Extrae la vista previa JPEG embebida **más grande** (ideal para el visor HD en pantalla completa).
pub fn extract_raw_embedded_jpeg(source: &Path) -> Result<(Vec<u8>, u32), String> {
    let mut file = File::open(source).map_err(|e| e.to_string())?;
    let file_len = file.metadata().map(|m| m.len()).unwrap_or(0);

    let (orientation, exif_candidates) = find_raw_previews_via_exif(&mut file, file_len, 20_000);
    let (start, len) = if let Some(&first) = exif_candidates.first() {
        first
    } else {
        let scanned = scan_raw_embedded_jpeg_candidates(&mut file, 20_000)?;
        pick_largest_valid_candidate(&mut file, &scanned)
    };

    let mut jpeg_data = vec![0u8; len as usize];
    file.seek(SeekFrom::Start(start))
        .map_err(|e| e.to_string())?;
    file.read_exact(&mut jpeg_data)
        .map_err(|e| e.to_string())?;

    Ok((jpeg_data, orientation))
}

/// Extrae la vista previa JPEG embebida **más pequeña que cumpla `>= min_side`** para miniaturas rápidas
/// (evita decodificar previews de 24–45 MP cuando el RAW ya incluye una preview mediana).
pub fn extract_raw_thumb_jpeg(source: &Path, min_side: u32) -> Result<(Vec<u8>, u32), String> {
    let mut file = File::open(source).map_err(|e| e.to_string())?;
    let file_len = file.metadata().map(|m| m.len()).unwrap_or(0);

    let (orientation, exif_candidates) = find_raw_previews_via_exif(&mut file, file_len, 4_096);
    let (start, len) = if !exif_candidates.is_empty() {
        pick_smallest_sufficient_candidate(&mut file, &exif_candidates, min_side)
    } else {
        let scanned = scan_raw_embedded_jpeg_candidates(&mut file, 4_096)?;
        pick_smallest_sufficient_candidate(&mut file, &scanned, min_side)
    };

    let mut jpeg_data = vec![0u8; len as usize];
    file.seek(SeekFrom::Start(start))
        .map_err(|e| e.to_string())?;
    file.read_exact(&mut jpeg_data)
        .map_err(|e| e.to_string())?;

    Ok((jpeg_data, orientation))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn unique_temp_file(label: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "azuramedia_test_mdecode_{label}_{}_{}.raw",
            std::process::id(),
            id
        ))
    }

    #[test]
    fn extract_raw_embedded_jpeg_crosses_128k_chunk_boundary_and_picks_largest() {
        let path = unique_temp_file("chunk_boundary");
        // Put a small valid-looking JPEG first (25 KB), then a larger JPEG (40 KB)
        // whose SOI (FF D8 FF) straddles the 128 KB read buffer boundary!
        let mut blob = vec![0x11u8; 1024];
        // Small JPEG (25_000 bytes)
        blob.extend_from_slice(&[0xFF, 0xD8, 0xFF, 0xE0]);
        blob.extend(std::iter::repeat_n(0x22u8, 25_000 - 6));
        blob.extend_from_slice(&[0xFF, 0xD9]);

        // Pad so next SOI starts at 128*1024 - 1 (FF at end of chunk 0, D8 FF at start of chunk 1)
        let boundary = 128 * 1024;
        assert!(blob.len() < boundary - 1);
        blob.resize(boundary - 1, 0x33u8);
        let big_start = blob.len();
        let big_len = 40_000usize;
        blob.extend_from_slice(&[0xFF, 0xD8, 0xFF, 0xE1]);
        blob.extend(std::iter::repeat_n(0x44u8, big_len - 6));
        blob.extend_from_slice(&[0xFF, 0xD9]);
        blob.extend_from_slice(&[0x55u8; 512]);

        std::fs::write(&path, &blob).unwrap();
        let (jpeg, orient) = extract_raw_embedded_jpeg(&path).expect("should find embedded jpeg");
        assert_eq!(orient, 1);
        assert_eq!(jpeg.len(), big_len);
        assert_eq!(&jpeg[..4], &[0xFF, 0xD8, 0xFF, 0xE1]);
        assert_eq!(&jpeg[big_len - 2..], &[0xFF, 0xD9]);
        assert_eq!(big_start, boundary - 1);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn extract_raw_embedded_jpeg_errors_without_jpeg() {
        let path = unique_temp_file("empty");
        std::fs::write(&path, vec![0xAAu8; 4096]).unwrap();
        assert!(extract_raw_embedded_jpeg(&path).is_err());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn extract_raw_thumb_jpeg_picks_smallest_preview_meeting_min_side() {
        let path = unique_temp_file("thumb_pick");
        let make_jpg = |w: u16, h: u16| {
            let mut out = Vec::new();
            let rgb = vec![100u8; (w as usize) * (h as usize) * 3];
            jpeg_encoder::Encoder::new(&mut out, 80)
                .encode(&rgb, w, h, jpeg_encoder::ColorType::Rgb)
                .unwrap();
            // Asegurar > 4096 bytes para pasar el umbral mínimo de candidato válido
            if out.len() <= 4096 {
                let mut padded = Vec::with_capacity(out.len() + 4200);
                padded.extend_from_slice(&out[..2]);
                // Segmento COM (0xFF 0xFE) válido de relleno
                let com_len: u16 = 4200;
                padded.extend_from_slice(&[0xFF, 0xFE]);
                padded.extend_from_slice(&com_len.to_be_bytes());
                padded.resize(padded.len() + (com_len as usize - 2), 0x20);
                padded.extend_from_slice(&out[2..]);
                out = padded;
            }
            out
        };

        let tiny = make_jpg(160, 120);
        let medium = make_jpg(640, 480);
        let huge = make_jpg(2400, 1800);

        let mut blob = vec![0x11u8; 512];
        blob.extend_from_slice(&tiny);
        blob.extend_from_slice(&[0x22u8; 256]);
        blob.extend_from_slice(&medium);
        blob.extend_from_slice(&[0x33u8; 256]);
        blob.extend_from_slice(&huge);
        blob.extend_from_slice(&[0x44u8; 256]);
        std::fs::write(&path, &blob).unwrap();

        // Con min_side=400 debe elegir `medium` (640x480), descartando `tiny` (160x120) y sin cargar `huge` (2400x1800)
        let (picked, _) = extract_raw_thumb_jpeg(&path, 400).expect("pick medium preview");
        let sz = imagesize::blob_size(&picked).unwrap();
        assert_eq!((sz.width, sz.height), (640, 480));

        // Con min_side=1600 debe elegir `huge` (2400x1800)
        let (picked_big, _) = extract_raw_thumb_jpeg(&path, 1600).expect("pick huge preview");
        let sz_big = imagesize::blob_size(&picked_big).unwrap();
        assert_eq!((sz_big.width, sz_big.height), (2400, 1800));

        let _ = std::fs::remove_file(&path);
    }
}
