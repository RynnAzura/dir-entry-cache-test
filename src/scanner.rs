
use crate::media_decode::MAX_SVG_FILE_BYTES;
pub use crate::path_utils::strip_root_prefix;
use exif::{In, Reader, Tag};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::fs::{self, File, Metadata};
use std::io::{BufReader, Cursor, Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};
use std::sync::mpsc;
use std::sync::{Condvar, Mutex};
use std::time::UNIX_EPOCH;
use walkdir::{DirEntry, WalkDir};

#[derive(Clone, Debug)]
#[allow(dead_code)]
pub struct MediaEntry {
    pub library_id: i64,
    pub name: String,
    pub path: String,
    pub relative_path: String,
    pub parent_folder: String,
    pub mime_type: String,
    pub media_type: String,
    pub size: u64,
    pub last_modified: u64,
    pub width: i32,
    pub height: i32,
    pub duration_ms: i64,
}

#[derive(Clone, Debug)]
pub struct ProbedMediaEntry {
    pub entry: MediaEntry,
    pub date_taken: i64,
    pub year_month: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FastProbeResult {
    pub width: i32,
    pub height: i32,
    pub duration_ms: i64,
    pub date_taken: Option<i64>,
    pub year_month: Option<String>,
    /// `true` cuando el archivo no pudo abrirse por un error transitorio de E/S (disco offline, bloqueo).
    pub transient_error: bool,
}

fn is_transient_open_error(err: &std::io::Error) -> bool {
    use std::io::ErrorKind;
    if matches!(
        err.kind(),
        ErrorKind::NotFound
            | ErrorKind::PermissionDenied
            | ErrorKind::WouldBlock
            | ErrorKind::TimedOut
            | ErrorKind::Interrupted
            | ErrorKind::BrokenPipe
    ) {
        return true;
    }
    #[cfg(target_os = "windows")]
    {
        // ERROR_NOT_READY(21), ERROR_SHARING_VIOLATION(32), ERROR_LOCK_VIOLATION(33),
        // ERROR_DEV_NOT_EXIST(55), ERROR_UNEXP_NET_ERR(59), ERROR_NETNAME_DELETED(64),
        // ERROR_BAD_NET_NAME(67), ERROR_DEVICE_NOT_CONNECTED(1167)
        matches!(
            err.raw_os_error(),
            Some(21 | 32 | 33 | 55 | 59 | 64 | 67 | 1167)
        )
    }
    #[cfg(not(target_os = "windows"))]
    {
        false
    }
}

/// Detecta archivos placeholder de nube en Windows (p. ej. OneDrive Files On-Demand) para evitar
/// disparar descargas masivas en segundo plano durante el indexado de dimensiones.
pub fn is_cloud_placeholder_file(path: &Path) -> bool {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_OFFLINE: u32 = 0x0000_1000;
        const FILE_ATTRIBUTE_RECALL_ON_OPEN: u32 = 0x0004_0000;
        const FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS: u32 = 0x0040_0000;
        const CLOUD_MASK: u32 =
            FILE_ATTRIBUTE_OFFLINE | FILE_ATTRIBUTE_RECALL_ON_OPEN | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS;
        fs::symlink_metadata(path)
            .map(|m| (m.file_attributes() & CLOUD_MASK) != 0)
            .unwrap_or(false)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = path;
        false
    }
}

fn days_in_month(year: u32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            let leap = (year.is_multiple_of(4) && !year.is_multiple_of(100))
                || year.is_multiple_of(400);
            if leap { 29 } else { 28 }
        }
        _ => 0,
    }
}

pub fn detect_media_type(ext: &str) -> Option<(&'static str, &'static str)> {
    let bytes = ext.as_bytes();
    if bytes.is_empty() || bytes.len() > 8 {
        return None;
    }
    let mut buf = [0u8; 8];
    for (dst, &src) in buf.iter_mut().zip(bytes) {
        *dst = src.to_ascii_lowercase();
    }
    match &buf[..bytes.len()] {
        b"jpg" | b"jpeg" | b"jfif" => Some(("image", "image/jpeg")),
        b"png" => Some(("image", "image/png")),
        b"webp" => Some(("image", "image/webp")),
        b"gif" => Some(("image", "image/gif")),
        b"avif" => Some(("image", "image/avif")),
        b"bmp" => Some(("image", "image/bmp")),
        b"tif" | b"tiff" => Some(("image", "image/tiff")),
        b"ico" => Some(("image", "image/x-icon")),
        b"svg" => Some(("image", "image/svg+xml")),
        b"heic" | b"heif" => Some(("image", "image/heic")),
        b"dng" | b"cr2" | b"cr3" | b"nef" | b"arw" | b"orf" | b"raf" | b"rw2" | b"pef" | b"srw" => {
            Some(("image", "image/x-raw"))
        }
        b"mp4" | b"m4v" => Some(("video", "video/mp4")),
        b"webm" => Some(("video", "video/webm")),
        b"mov" => Some(("video", "video/quicktime")),
        b"mkv" => Some(("video", "video/x-matroska")),
        b"avi" => Some(("video", "video/x-msvideo")),
        b"ogv" => Some(("video", "video/ogg")),
        _ => None,
    }
}

pub fn is_ignored_dir_name(name: &str) -> bool {
    name.starts_with('.')
        || name.eq_ignore_ascii_case("$recycle.bin")
        || name.eq_ignore_ascii_case("system volume information")
        || name.eq_ignore_ascii_case("node_modules")
        || name.eq_ignore_ascii_case("@eadir")
        || name.eq_ignore_ascii_case("__pycache__")
}

const PROBE_HEADER_BYTES: usize = 64 * 1024;

thread_local! {
    static PROBE_BUF: RefCell<Vec<u8>> = RefCell::new(vec![0u8; PROBE_HEADER_BYTES]);
}

/// Convierte una fecha civil gregoriana a días desde 1970-01-01 (algoritmo Howard Hinnant).
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400) as u64;
    let m = month as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + (day as u64) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + (doe as i64) - 719_468
}

/// Parsea timestamps EXIF (`"YYYY:MM:DD HH:MM:SS"` o `"YYYY-MM-DD HH:MM:SS"`) a `(year_month, unix_ms)`.
pub fn parse_exif_datetime(raw: &str) -> Option<(String, i64)> {
    let s = raw.trim().trim_matches('"').trim();
    if s.len() < 10 {
        return None;
    }
    let bytes = s.as_bytes();
    let parse_u = |range: std::ops::Range<usize>| -> Option<u32> {
        std::str::from_utf8(bytes.get(range)?).ok()?.parse().ok()
    };
    let year = parse_u(0..4)?;
    let month = parse_u(5..7)?;
    let day = parse_u(8..10)?;
    if !(1970..=2100).contains(&year)
        || !(1..=12).contains(&month)
        || day < 1
        || day > days_in_month(year, month)
    {
        return None;
    }
    let (hour, min, sec) = if s.len() >= 19 {
        (
            parse_u(11..13).unwrap_or(0).min(23),
            parse_u(14..16).unwrap_or(0).min(59),
            parse_u(17..19).unwrap_or(0).min(59),
        )
    } else {
        (0, 0, 0)
    };

    let days = days_from_civil(year as i64, month, day);
    let secs = days * 86_400 + (hour as i64) * 3_600 + (min as i64) * 60 + (sec as i64);
    let unix_ms = secs.saturating_mul(1000);
    if unix_ms <= 0 {
        return None;
    }
    Some((format!("{year:04}-{month:02}"), unix_ms))
}

fn extract_exif_orient_and_date(exif: &exif::Exif) -> (u32, Option<(String, i64)>) {
    let orient = exif
        .get_field(Tag::Orientation, In::PRIMARY)
        .and_then(|f| f.value.get_uint(0))
        .unwrap_or(1);
    let date = [Tag::DateTimeOriginal, Tag::DateTimeDigitized, Tag::DateTime]
        .into_iter()
        .find_map(|tag| {
            let field = exif.get_field(tag, In::PRIMARY)?;
            parse_exif_datetime(&field.display_value().to_string())
        });
    (orient, date)
}

fn read_fast_exif_fields(bytes: &[u8], file: &mut File, truncated: bool) -> (u32, Option<(String, i64)>) {
    let mut cursor = Cursor::new(bytes);
    match Reader::new().read_from_container(&mut cursor) {
        Ok(exif) => extract_exif_orient_and_date(&exif),
        Err(exif::Error::Io(_)) if truncated => {
            if file.seek(SeekFrom::Start(0)).is_err() {
                return (1, None);
            }
            let mut reader = BufReader::with_capacity(PROBE_HEADER_BYTES, file);
            Reader::new()
                .read_from_container(&mut reader)
                .ok()
                .map(|exif| extract_exif_orient_and_date(&exif))
                .unwrap_or((1, None))
        }
        Err(_) => (1, None),
    }
}

/// Lee dimensiones y fecha EXIF (sin I/O extra) desde un único buffer inicial de 64 KB.
/// Devuelve `(-1, -1)` en dimensiones si el formato no tiene cabecera soportada.
pub fn probe_image_fast(path: &Path, mime_type: &str) -> FastProbeResult {
    if is_cloud_placeholder_file(path) {
        return FastProbeResult {
            width: -1,
            height: -1,
            ..Default::default()
        };
    }

    if mime_type == "image/svg+xml" {
        if fs::metadata(path)
            .ok()
            .is_some_and(|m| m.len() <= MAX_SVG_FILE_BYTES)
            && let Ok(data) = fs::read(path)
        {
            // Sin cargar fuentes del sistema: solo necesitamos dimensiones/viewBox del SVG.
            let opt = resvg::usvg::Options::default();
            if let Ok(tree) = resvg::usvg::Tree::from_data(&data, &opt) {
                let sz = tree.size();
                let w = sz.width().round() as i32;
                let h = sz.height().round() as i32;
                if w > 0 && h > 0 {
                    return FastProbeResult {
                        width: w,
                        height: h,
                        ..Default::default()
                    };
                }
            }
        }
        return FastProbeResult {
            width: -1,
            height: -1,
            ..Default::default()
        };
    }

    let mut file = match File::open(path) {
        Ok(f) => f,
        Err(e) => {
            let transient = is_transient_open_error(&e);
            return FastProbeResult {
                width: if transient { 0 } else { -1 },
                height: if transient { 0 } else { -1 },
                transient_error: transient,
                ..Default::default()
            };
        }
    };

    PROBE_BUF.with(|cell| {
        let mut buf = cell.borrow_mut();
        let mut filled = 0;
        while filled < buf.len() {
            match file.read(&mut buf[filled..]) {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => {
                    return FastProbeResult {
                        width: -1,
                        height: -1,
                        ..Default::default()
                    };
                }
            }
        }
        if filled == 0 {
            return FastProbeResult {
                width: -1,
                height: -1,
                ..Default::default()
            };
        }

        let header = &buf[..filled];
        let truncated = filled == buf.len();

        let sz = match imagesize::blob_size(header) {
            Ok(sz) => sz,
            Err(_) if truncated => {
                if file.seek(SeekFrom::Start(0)).is_err() {
                    return FastProbeResult {
                        width: -1,
                        height: -1,
                        ..Default::default()
                    };
                }
                match imagesize::reader_size(BufReader::with_capacity(
                    PROBE_HEADER_BYTES,
                    &mut file,
                )) {
                    Ok(sz) => sz,
                    Err(_) => {
                        return FastProbeResult {
                            width: -1,
                            height: -1,
                            ..Default::default()
                        };
                    }
                }
            }
            Err(_) => {
                return FastProbeResult {
                    width: -1,
                    height: -1,
                    ..Default::default()
                };
            }
        };

        if sz.width == 0 || sz.height == 0 {
            return FastProbeResult {
                width: -1,
                height: -1,
                ..Default::default()
            };
        }

        let mut w = sz.width.min(i32::MAX as usize) as i32;
        let mut h = sz.height.min(i32::MAX as usize) as i32;
        let mut year_month = None;
        let mut date_taken = None;

        if matches!(
            mime_type,
            "image/jpeg" | "image/x-raw" | "image/tiff" | "image/webp" | "image/heic"
        ) {
            let (orient, date_opt) = read_fast_exif_fields(header, &mut file, truncated);
            if matches!(orient, 5..=8) {
                std::mem::swap(&mut w, &mut h);
            }
            if let Some((ym, ms)) = date_opt {
                year_month = Some(ym);
                date_taken = Some(ms);
            }
        }

        FastProbeResult {
            width: w,
            height: h,
            duration_ms: 0,
            date_taken,
            year_month,
            transient_error: false,
        }
    })
}

/// Sondea metadatos rápidos tanto de imágenes (cabecera 64 KB + EXIF) como de videos (MP4/MOV nativo + ffprobe).
pub fn probe_media_fast(path: &Path, mime_type: &str, media_type: &str) -> FastProbeResult {
    if media_type == "video" {
        if is_cloud_placeholder_file(path) {
            return FastProbeResult {
                width: -1,
                height: -1,
                duration_ms: -1,
                ..Default::default()
            };
        }
        if let Err(e) = File::open(path)
            && is_transient_open_error(&e)
        {
            return FastProbeResult {
                transient_error: true,
                ..Default::default()
            };
        }
        let vp = crate::video_probe::probe_video_metadata(path, mime_type, false);
        FastProbeResult {
            width: vp.width,
            height: vp.height,
            duration_ms: vp.duration_ms,
            date_taken: None,
            year_month: None,
            transient_error: false,
        }
    } else {
        probe_image_fast(path, mime_type)
    }
}

#[cfg(test)]
pub fn probe_image_dimensions(path: &Path, mime_type: &str) -> (i32, i32) {
    let r = probe_image_fast(path, mime_type);
    (r.width, r.height)
}

pub fn has_ignored_dir_in_rel(rel: &Path, include_last: bool) -> bool {
    let mut iter = rel.components().filter_map(|c| match c {
        Component::Normal(os) => os.to_str(),
        _ => None,
    });
    if include_last {
        iter.any(is_ignored_dir_name)
    } else {
        let mut prev = iter.next();
        for next in iter {
            if let Some(name) = prev
                && is_ignored_dir_name(name)
            {
                return true;
            }
            prev = Some(next);
        }
        false
    }
}

fn should_skip_dir(entry: &DirEntry, root: &Path) -> bool {
    if !entry.file_type().is_dir() || entry.path() == root {
        return false;
    }
    entry
        .file_name()
        .to_str()
        .map(is_ignored_dir_name)
        .unwrap_or(false)
}

fn build_entry_from_rel(
    library_id: i64,
    root_key: &str,
    path: &Path,
    rel: &Path,
    meta: Option<&Metadata>,
) -> Option<MediaEntry> {
    if rel.as_os_str().is_empty() {
        return None;
    }
    let ext = path.extension().and_then(|e| e.to_str())?;
    let (media_type, mime_type) = detect_media_type(ext)?;

    let rel_str = rel.to_string_lossy().replace('\\', "/");
    let relative_path = format!("{root_key}/{rel_str}");
    let parent_folder = match rel_str.rfind('/') {
        Some(pos) => format!("{root_key}/{}", &rel_str[..pos]),
        None => root_key.to_string(),
    };

    let size = meta.map(|m| m.len()).unwrap_or(0);
    let last_modified = meta
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);

    let name = path.file_name()?.to_string_lossy().to_string();

    Some(MediaEntry {
        library_id,
        name,
        path: path.to_string_lossy().to_string(),
        relative_path,
        parent_folder,
        mime_type: mime_type.to_string(),
        media_type: media_type.to_string(),
        size,
        last_modified,
        width: 0,
        height: 0,
        duration_ms: 0,
    })
}

fn build_entry_from_meta(
    library_id: i64,
    root: &Path,
    root_key: &str,
    path: &Path,
    meta: Option<&Metadata>,
) -> Option<MediaEntry> {
    let rel = strip_root_prefix(path, root)?;
    build_entry_from_rel(library_id, root_key, path, &rel, meta)
}

pub fn build_media_entry(library_id: i64, root: &Path, path: &Path) -> Option<ProbedMediaEntry> {
    let meta = fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return None;
    }
    let rel = strip_root_prefix(path, root)?;
    if has_ignored_dir_in_rel(&rel, false) {
        return None;
    }
    let root_key = format!("lib:{library_id}");
    let mut entry = build_entry_from_rel(library_id, &root_key, path, &rel, Some(&meta))?;
    let pr = probe_media_fast(path, &entry.mime_type, &entry.media_type);
    entry.width = pr.width;
    entry.height = pr.height;
    entry.duration_ms = pr.duration_ms;
    Some(ProbedMediaEntry {
        entry,
        date_taken: pr.date_taken.unwrap_or(0),
        year_month: pr.year_month,
    })
}

pub fn scan_subtree_files(library_id: i64, root: &Path, start_dir: &Path) -> Vec<MediaEntry> {
    if let Some(rel) = strip_root_prefix(start_dir, root) {
        if !rel.as_os_str().is_empty() && has_ignored_dir_in_rel(&rel, true) {
            return Vec::new();
        }
    } else {
        return Vec::new();
    }

    let root_key = format!("lib:{library_id}");
    let mut files = Vec::new();

    let walker = WalkDir::new(start_dir)
        .into_iter()
        .filter_entry(|e| !should_skip_dir(e, root));

    for entry in walker.filter_map(|e| e.ok()) {
        if !entry.file_type().is_file() {
            continue;
        }
        let meta = entry.metadata().ok();
        if let Some(item) =
            build_entry_from_meta(library_id, root, &root_key, entry.path(), meta.as_ref())
        {
            files.push(item);
        }
    }

    files
}

const SCAN_STREAM_BATCH_SIZE: usize = 512;

struct DirWorkQueue {
    dirs: VecDeque<PathBuf>,
    active_workers: usize,
    aborted: bool,
    fatal_err: Option<String>,
}

fn is_fatal_scan_dir_error(err: &std::io::Error, root: &Path) -> bool {
    use std::io::ErrorKind;
    if err.kind() == ErrorKind::PermissionDenied {
        return false;
    }
    if matches!(err.kind(), ErrorKind::TimedOut | ErrorKind::BrokenPipe) {
        return true;
    }
    #[cfg(target_os = "windows")]
    {
        // ERROR_NOT_READY(21), ERROR_DEV_NOT_EXIST(55), ERROR_UNEXP_NET_ERR(59),
        // ERROR_NETNAME_DELETED(64), ERROR_BAD_NET_NAME(67), ERROR_DEVICE_NOT_CONNECTED(1167)
        if matches!(err.raw_os_error(), Some(21 | 55 | 59 | 64 | 67 | 1167)) {
            return true;
        }
    }
    // Si la raíz desapareció a mitad del escaneo (USB/NAS desconectado), abortar para preservar el índice.
    !root.is_dir()
}

struct ActiveWorkerGuard<'a> {
    queue: &'a Mutex<DirWorkQueue>,
    cvar: &'a Condvar,
    active: bool,
}

impl<'a> ActiveWorkerGuard<'a> {
    fn finish(mut self, discovered: &mut Vec<PathBuf>) {
        self.active = false;
        let mut q = match self.queue.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        q.active_workers = q.active_workers.saturating_sub(1);
        if !discovered.is_empty() && !q.aborted {
            let pushed = discovered.len();
            q.dirs.extend(discovered.drain(..));
            if pushed == 1 {
                self.cvar.notify_one();
            } else {
                self.cvar.notify_all();
            }
        } else if q.dirs.is_empty() && q.active_workers == 0 {
            self.cvar.notify_all();
        }
    }
}

impl Drop for ActiveWorkerGuard<'_> {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        let mut q = match self.queue.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        q.active_workers = q.active_workers.saturating_sub(1);
        if std::thread::panicking() {
            q.aborted = true;
        }
        self.cvar.notify_all();
    }
}

struct ConsumerAbortGuard<'a> {
    queue: &'a Mutex<DirWorkQueue>,
    cvar: &'a Condvar,
    rx: Option<mpsc::Receiver<Vec<MediaEntry>>>,
}

impl Drop for ConsumerAbortGuard<'_> {
    fn drop(&mut self) {
        // Cerrar `rx` primero para desbloquear inmediatamente a los workers en `tx.send(...)`,
        // incluso si el consumidor hace `panic!` dentro de `on_batch`.
        self.rx.take();
        let mut q = match self.queue.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        q.aborted = true;
        self.cvar.notify_all();
    }
}

/// Recorre la biblioteca con balanceo dinámico multinivel (work-stealing por carpetas)
/// y entrega lotes acotados de `MediaEntry` al consumidor para evitar picos de RAM.
pub fn scan_library_stream<F>(
    library_id: i64,
    root_path: &str,
    mut on_batch: F,
) -> Result<(), String>
where
    F: FnMut(Vec<MediaEntry>) -> Result<(), String>,
{
    let root = Path::new(root_path);
    // Abrir explícitamente la carpeta raíz antes de iniciar el escaneo: si un disco externo/NAS
    // falla por E/S o permisos, devolver `Err` en lugar de `Ok(())` con 0 archivos (evita borrar el índice).
    let root_read_dir = fs::read_dir(root)
        .map_err(|e| format!("No se pudo leer la carpeta raíz '{root_path}': {e}"))?;

    let root_key = format!("lib:{library_id}");
    let mut initial_dirs: VecDeque<PathBuf> = VecDeque::new();
    let mut root_batch: Vec<MediaEntry> = Vec::with_capacity(SCAN_STREAM_BATCH_SIZE);

    for entry_res in root_read_dir {
        let entry = entry_res
            .map_err(|e| format!("Error leyendo la carpeta raíz '{root_path}': {e}"))?;
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        if ft.is_dir() {
            let skip = entry
                .file_name()
                .to_str()
                .map(is_ignored_dir_name)
                .unwrap_or(false);
            if !skip {
                initial_dirs.push_back(path);
            }
        } else if ft.is_file() {
            let meta = entry.metadata().ok();
            if let Some(item) =
                build_entry_from_meta(library_id, root, &root_key, &path, meta.as_ref())
            {
                root_batch.push(item);
                if root_batch.len() >= SCAN_STREAM_BATCH_SIZE {
                    let to_send = std::mem::replace(
                        &mut root_batch,
                        Vec::with_capacity(SCAN_STREAM_BATCH_SIZE),
                    );
                    on_batch(to_send)?;
                }
            }
        }
    }

    if !root_batch.is_empty() {
        on_batch(root_batch)?;
    }

    if initial_dirs.is_empty() {
        return Ok(());
    }

    let cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    let workers = cores.clamp(2, 8);

    let queue = Mutex::new(DirWorkQueue {
        dirs: initial_dirs,
        active_workers: 0,
        aborted: false,
        fatal_err: None,
    });
    let cvar = Condvar::new();

    std::thread::scope(|scope| {
        let (tx, rx) = mpsc::sync_channel::<Vec<MediaEntry>>(workers * 2);
        let consumer_guard = ConsumerAbortGuard {
            queue: &queue,
            cvar: &cvar,
            rx: Some(rx),
        };

        for _ in 0..workers {
            let queue_ref = &queue;
            let cvar_ref = &cvar;
            let root_key_ref = root_key.as_str();
            let tx_worker = tx.clone();

            scope.spawn(move || {
                let mut local_batch: Vec<MediaEntry> = Vec::with_capacity(SCAN_STREAM_BATCH_SIZE);
                let mut discovered_dirs: Vec<PathBuf> = Vec::new();

                let mut aborted = false;
                loop {
                    let next_dir = {
                        let mut q = match queue_ref.lock() {
                            Ok(g) => g,
                            Err(_) => {
                                aborted = true;
                                break;
                            }
                        };
                        loop {
                            if q.aborted {
                                aborted = true;
                                break None;
                            }
                            if let Some(d) = q.dirs.pop_back() {
                                q.active_workers += 1;
                                break Some(d);
                            }
                            if q.active_workers == 0 {
                                cvar_ref.notify_all();
                                break None;
                            }
                            q = match cvar_ref.wait(q) {
                                Ok(g) => g,
                                Err(_) => {
                                    aborted = true;
                                    break None;
                                }
                            };
                        }
                    };
                    let Some(dir) = next_dir else {
                        break;
                    };

                    let worker_guard = ActiveWorkerGuard {
                        queue: queue_ref,
                        cvar: cvar_ref,
                        active: true,
                    };

                    discovered_dirs.clear();
                    match fs::read_dir(&dir) {
                        Ok(read_dir) => {
                            for entry_res in read_dir {
                                let entry = match entry_res {
                                    Ok(e) => e,
                                    Err(err) => {
                                        if is_fatal_scan_dir_error(&err, root) {
                                            aborted = true;
                                            let mut q = match queue_ref.lock() {
                                                Ok(g) => g,
                                                Err(p) => p.into_inner(),
                                            };
                                            if q.fatal_err.is_none() {
                                                q.fatal_err = Some(format!(
                                                    "Escaneo interrumpido por error de dispositivo/red en '{}': {err}",
                                                    dir.display()
                                                ));
                                            }
                                            q.aborted = true;
                                            cvar_ref.notify_all();
                                            break;
                                        }
                                        continue;
                                    }
                                };
                                let Ok(ft) = entry.file_type() else {
                                    continue;
                                };
                                let path = entry.path();
                                if ft.is_dir() {
                                    let skip = entry
                                        .file_name()
                                        .to_str()
                                        .map(is_ignored_dir_name)
                                        .unwrap_or(false);
                                    if !skip {
                                        discovered_dirs.push(path);
                                    }
                                } else if ft.is_file() {
                                    let meta = entry.metadata().ok();
                                    if let Some(item) = build_entry_from_meta(
                                        library_id,
                                        root,
                                        root_key_ref,
                                        &path,
                                        meta.as_ref(),
                                    ) {
                                        local_batch.push(item);
                                        if local_batch.len() >= SCAN_STREAM_BATCH_SIZE {
                                            let to_send = std::mem::replace(
                                                &mut local_batch,
                                                Vec::with_capacity(SCAN_STREAM_BATCH_SIZE),
                                            );
                                            if tx_worker.send(to_send).is_err() {
                                                aborted = true;
                                                let mut q = match queue_ref.lock() {
                                                    Ok(g) => g,
                                                    Err(p) => p.into_inner(),
                                                };
                                                q.aborted = true;
                                                break;
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        Err(err) => {
                            if is_fatal_scan_dir_error(&err, root) {
                                aborted = true;
                                let mut q = match queue_ref.lock() {
                                    Ok(g) => g,
                                    Err(p) => p.into_inner(),
                                };
                                if q.fatal_err.is_none() {
                                    q.fatal_err = Some(format!(
                                        "Escaneo interrumpido por error de dispositivo/red en '{}': {err}",
                                        dir.display()
                                    ));
                                }
                                q.aborted = true;
                                cvar_ref.notify_all();
                            }
                        }
                    }

                    if aborted {
                        // `worker_guard` decrementa `active_workers` y despierta al resto al salir.
                        break;
                    }

                    worker_guard.finish(&mut discovered_dirs);
                }

                if !aborted && !local_batch.is_empty() {
                    let _ = tx_worker.send(local_batch);
                }
            });
        }
        drop(tx);

        let mut consumer_err: Option<String> = None;
        if let Some(rx_ref) = consumer_guard.rx.as_ref() {
            for batch in rx_ref {
                if let Err(err) = on_batch(batch) {
                    consumer_err = Some(err);
                    break;
                }
            }
        }
        drop(consumer_guard);

        let fatal_err = queue
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .fatal_err
            .take();

        if let Some(err) = consumer_err.or(fatal_err) {
            Err(err)
        } else {
            Ok(())
        }
    })
}

#[cfg(test)]
pub fn scan_library_files(library_id: i64, root_path: &str) -> Result<Vec<MediaEntry>, String> {
    let mut files = Vec::new();
    scan_library_stream(library_id, root_path, |batch| {
        files.extend(batch);
        Ok(())
    })?;
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn unique_temp_dir(label: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "azuramedia_test_scanner_{label}_{}_{}",
            std::process::id(),
            id
        ));
        let _ = fs::create_dir_all(&dir);
        dir
    }

    #[test]
    fn detect_media_type_recognizes_supported_and_rejects_unknown() {
        assert_eq!(detect_media_type("jpg"), Some(("image", "image/jpeg")));
        assert_eq!(detect_media_type("JFIF"), Some(("image", "image/jpeg")));
        assert_eq!(detect_media_type("JPEG"), Some(("image", "image/jpeg")));
        assert_eq!(detect_media_type("tif"), Some(("image", "image/tiff")));
        assert_eq!(detect_media_type("TIFF"), Some(("image", "image/tiff")));
        assert_eq!(detect_media_type("ico"), Some(("image", "image/x-icon")));
        assert_eq!(detect_media_type("Cr3"), Some(("image", "image/x-raw")));
        assert_eq!(detect_media_type("svg"), Some(("image", "image/svg+xml")));
        assert_eq!(detect_media_type("MKV"), Some(("video", "video/x-matroska")));
        assert_eq!(detect_media_type(""), None);
        assert_eq!(detect_media_type("txt"), None);
        assert_eq!(detect_media_type("verylongext"), None);
    }

    #[test]
    fn ignored_dirs_match_correctly() {
        assert!(is_ignored_dir_name(".git"));
        assert!(is_ignored_dir_name("node_modules"));
        assert!(is_ignored_dir_name("$RECYCLE.BIN"));
        assert!(!is_ignored_dir_name("Viaje.2025"));

        assert!(has_ignored_dir_in_rel(Path::new("fotos/.hidden/img.jpg"), false));
        assert!(!has_ignored_dir_in_rel(Path::new("fotos/.hidden"), false));
        assert!(has_ignored_dir_in_rel(Path::new("fotos/.hidden"), true));
        assert!(!has_ignored_dir_in_rel(Path::new("fotos/Viaje.2025/a.jpg"), false));
    }

    #[test]
    fn strip_root_prefix_handles_boundaries_and_utf8() {
        let root = Path::new(r"C:\Fotos");
        assert_eq!(
            strip_root_prefix(Path::new(r"C:\Fotos\2025\img.jpg"), root),
            Some(PathBuf::from(r"2025\img.jpg"))
        );
        // Must not match sibling directory with shared prefix
        assert_eq!(
            strip_root_prefix(Path::new(r"C:\Fotos2\img.jpg"), root),
            None
        );
        // Must not panic when multibyte UTF-8 crosses root byte length
        assert_eq!(
            strip_root_prefix(Path::new("C:\\Fótos\\a.jpg"), Path::new("C:\\Fotos\\sub")),
            None
        );
        #[cfg(target_os = "windows")]
        assert_eq!(
            strip_root_prefix(Path::new("c:/fotos/sub/a.jpg"), root),
            Some(PathBuf::from(r"sub\a.jpg"))
        );
    }

    #[test]
    fn probe_image_dimensions_handles_valid_empty_and_corrupt_files() {
        let dir = unique_temp_dir("probe");

        let valid_png = dir.join("ok.png");
        let img = image::RgbaImage::new(32, 18);
        img.save(&valid_png).expect("save test png");
        assert_eq!(probe_image_dimensions(&valid_png, "image/png"), (32, 18));

        let empty_file = dir.join("empty.jpg");
        fs::write(&empty_file, []).unwrap();
        assert_eq!(probe_image_dimensions(&empty_file, "image/jpeg"), (-1, -1));

        let corrupt_file = dir.join("corrupt.png");
        fs::write(&corrupt_file, b"not a valid png at all").unwrap();
        assert_eq!(probe_image_dimensions(&corrupt_file, "image/png"), (-1, -1));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_exif_datetime_extracts_year_month_and_unix_ms() {
        let (ym, ms) = parse_exif_datetime("2024:02:29 12:30:45").expect("leap day valid");
        assert_eq!(ym, "2024-02");
        assert_eq!(ms, 1_709_209_845_000);

        let (ym2, _) = parse_exif_datetime("\"2021-11-05 08:00:00\"").expect("dash format");
        assert_eq!(ym2, "2021-11");

        assert!(parse_exif_datetime("0000:00:00 00:00:00").is_none());
        assert!(parse_exif_datetime("2024:02:31 12:00:00").is_none());
        assert!(parse_exif_datetime("2023:02:29 12:00:00").is_none());
        assert!(parse_exif_datetime("2024:04:31 12:00:00").is_none());
        assert!(parse_exif_datetime("bad").is_none());
    }

    #[test]
    fn scan_library_stream_traverses_nested_dirs_and_handles_abort() {
        let dir = unique_temp_dir("stream");
        let deep = dir.join("a").join("b").join("c").join("d");
        let ignored = dir.join(".git");
        let nm = dir.join("a").join("node_modules");
        fs::create_dir_all(&deep).unwrap();
        fs::create_dir_all(&ignored).unwrap();
        fs::create_dir_all(&nm).unwrap();

        fs::write(dir.join("root.webp"), b"x").unwrap();
        fs::write(dir.join("a").join("b").join("mid.jpg"), b"x").unwrap();
        fs::write(deep.join("deep.png"), b"x").unwrap();
        fs::write(ignored.join("skip.png"), b"x").unwrap();
        fs::write(nm.join("skip.jpg"), b"x").unwrap();
        fs::write(deep.join("notes.txt"), b"x").unwrap();

        let mut found = scan_library_files(4, &dir.to_string_lossy()).unwrap();
        found.sort_by(|a, b| a.relative_path.cmp(&b.relative_path));
        let rels: Vec<&str> = found.iter().map(|e| e.relative_path.as_str()).collect();
        assert_eq!(
            rels,
            vec!["lib:4/a/b/c/d/deep.png", "lib:4/a/b/mid.jpg", "lib:4/root.webp"]
        );

        // Verificar que un error en el consumidor aborta limpio sin deadlock
        let res = scan_library_stream(4, &dir.to_string_lossy(), |_batch| {
            Err("stop early".to_string())
        });
        assert_eq!(res.unwrap_err(), "stop early");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn scan_library_stream_returns_err_on_missing_or_non_dir_root() {
        let dir = unique_temp_dir("missing_root");
        let missing = dir.join("does_not_exist");
        assert!(scan_library_stream(1, &missing.to_string_lossy(), |_| Ok(())).is_err());

        let file_path = dir.join("not_a_dir.jpg");
        fs::write(&file_path, b"x").unwrap();
        assert!(scan_library_stream(1, &file_path.to_string_lossy(), |_| Ok(())).is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn scan_library_stream_consumer_panic_does_not_deadlock() {
        let dir = unique_temp_dir("consumer_panic");
        // Crear múltiples subcarpetas con >1024 archivos para llenar el sync_channel acotado
        for sub_idx in 0..4 {
            let sub = dir.join(format!("sub_{sub_idx}"));
            fs::create_dir_all(&sub).unwrap();
            for file_idx in 0..300 {
                fs::write(sub.join(format!("img_{file_idx:04}.jpg")), b"x").unwrap();
            }
        }

        let dir_str = dir.to_string_lossy().to_string();
        let panic_res = std::panic::catch_unwind(move || {
            let _ = scan_library_stream(9, &dir_str, |_batch| {
                panic!("simulated consumer panic");
            });
        });
        assert!(panic_res.is_err());

        let _ = fs::remove_dir_all(&dir);
    }
}
