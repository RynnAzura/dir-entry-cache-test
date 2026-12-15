mod mutations;
mod queries;
mod schema;
mod sync;

use crate::scanner::MediaEntry;
use rusqlite::{Connection, OpenFlags};
use std::collections::HashSet;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

pub const VIRTUAL_ROOT: &str = "__libraries__";
pub(super) const READ_POOL_SIZE: usize = 4;

pub fn resolve_folder_disk_path_from_libs(
    libs: &[LibraryRecord],
    virtual_folder: &str,
) -> Option<(i64, bool, PathBuf)> {
    let rest = virtual_folder.strip_prefix("lib:")?;
    let (id_str, sub_opt) = match rest.split_once('/') {
        Some((id_s, sub)) => (id_s, Some(sub)),
        None => (rest, None),
    };
    let lib_id = id_str.parse::<i64>().ok()?;
    let root_path = &libs.iter().find(|l| l.id == lib_id)?.path;

    let mut disk = PathBuf::from(root_path);
    let is_root = match sub_opt {
        Some(sub) if !sub.is_empty() => {
            for seg in sub.split('/') {
                if seg.is_empty() {
                    continue;
                }
                if seg == "." || seg == ".." || seg.contains('\\') || seg.contains(':') {
                    return None;
                }
                disk.push(seg);
            }
            false
        }
        _ => true,
    };
    Some((lib_id, is_root, disk))
}

pub struct ReadPool {
    conns: Mutex<Vec<Connection>>,
    cvar: Condvar,
}

pub struct ReadConnGuard {
    pool: Arc<ReadPool>,
    conn: Option<Connection>,
}

impl Deref for ReadConnGuard {
    type Target = Connection;

    fn deref(&self) -> &Self::Target {
        self.conn
            .as_ref()
            .expect("ReadConnGuard sin conexión activa")
    }
}

impl Drop for ReadConnGuard {
    fn drop(&mut self) {
        if let Some(conn) = self.conn.take() {
            let mut guard = self
                .pool
                .conns
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            guard.push(conn);
            self.pool.cvar.notify_one();
        }
    }
}

impl ReadPool {
    pub(super) fn new(db_path: &Path, size: usize) -> Result<Arc<Self>, String> {
        let mut conns = Vec::with_capacity(size);
        for _ in 0..size {
            let conn = Connection::open_with_flags(
                db_path,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )
            .map_err(|e| e.to_string())?;

            conn.execute_batch(
                "
                PRAGMA query_only = ON;
                PRAGMA temp_store = MEMORY;
                PRAGMA cache_size = -16000;
                PRAGMA mmap_size = 268435456;
                PRAGMA busy_timeout = 5000;
                ",
            )
            .map_err(|e| e.to_string())?;
            rusqlite::vtab::array::load_module(&conn).map_err(|e| e.to_string())?;

            conns.push(conn);
        }

        Ok(Arc::new(Self {
            conns: Mutex::new(conns),
            cvar: Condvar::new(),
        }))
    }

    pub fn acquire(self: &Arc<Self>) -> Result<ReadConnGuard, String> {
        let mut guard = self.conns.lock().unwrap_or_else(|p| p.into_inner());
        while guard.is_empty() {
            guard = self
                .cvar
                .wait(guard)
                .unwrap_or_else(|p| p.into_inner());
        }
        let conn = guard.pop();
        Ok(ReadConnGuard {
            pool: self.clone(),
            conn,
        })
    }

    pub fn drain(&self) {
        let mut guard = self.conns.lock().unwrap_or_else(|p| p.into_inner());
        guard.clear();
    }
}

pub struct DbState {
    pub conn: Arc<Mutex<Connection>>,
    pub read_pool: Arc<ReadPool>,
    pub(super) sync_lock: Mutex<()>,
}

impl DbState {
    /// Cierra las conexiones lectoras del pool y ejecuta un checkpoint WAL limpio al salir.
    pub fn shutdown(&self) {
        self.read_pool.drain();
        let conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let _ = conn.execute_batch("PRAGMA optimize; PRAGMA wal_checkpoint(TRUNCATE);");
    }
}

#[derive(Clone, Debug)]
pub struct LibraryRecord {
    pub id: i64,
    pub name: String,
    pub path: String,
}

#[derive(Clone, Debug)]
pub struct MediaProbeUpdate {
    pub path: String,
    pub width: i32,
    pub height: i32,
    pub duration_ms: i64,
    pub date_taken: Option<i64>,
    pub year_month: Option<String>,
}

#[derive(Clone, Debug)]
pub struct AppMeta {
    pub libraries: Vec<LibraryRecord>,
    pub favorites: HashSet<String>,
    pub total_files: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ViewMode {
    All,
    Timeline,
    Recent,
    Favs,
    Image,
    Video,
    Gif,
    Folders,
}

impl ViewMode {
    pub fn parse(s: &str) -> Self {
        match s {
            "timeline" => Self::Timeline,
            "recent" => Self::Recent,
            "favs" => Self::Favs,
            "image" => Self::Image,
            "video" => Self::Video,
            "gif" => Self::Gif,
            "folders" => Self::Folders,
            _ => Self::All,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Timeline => "timeline",
            Self::Recent => "recent",
            Self::Favs => "favs",
            Self::Image => "image",
            Self::Video => "video",
            Self::Gif => "gif",
            Self::Folders => "folders",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SortCriteria {
    Date,
    Name,
    Size,
    #[allow(dead_code)]
    Type,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SortOrder {
    Asc,
    Desc,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ViewQuery {
    pub view_mode: ViewMode,
    pub current_path: String,
    pub search_query: String,
    pub sort_criteria: SortCriteria,
    pub sort_order: SortOrder,
}

#[derive(Clone, Debug)]
pub struct FolderSummary {
    pub path: String,
    pub name: String,
    pub cover: Option<MediaEntry>,
}

#[derive(Clone, Debug)]
pub struct TimelineBucket {
    pub key: String,
    pub count: u64,
}

#[derive(Clone, Debug)]
pub struct ViewMeta {
    pub total_files: u64,
    pub folders: Vec<FolderSummary>,
    pub timeline_buckets: Vec<TimelineBucket>,
    /// Relación de aspecto empaquetada (w / h * 1000) por cada ítem en el orden exacto de la vista
    pub aspect_ratios: Vec<u16>,
    /// SQLite rowid de cada ítem en el orden exacto de la vista (paginación O(1) sin OFFSET)
    pub rowids: Vec<i64>,
}

#[inline]
pub fn encode_aspect_x1000(w: i32, h: i32) -> u16 {
    if w > 0 && h > 0 {
        let ratio = (w as f32 / h as f32).clamp(0.48, 2.85);
        (ratio * 1000.0).round() as u16
    } else {
        1333 // 4:3 por defecto mientras se indexan dimensiones o en videos
    }
}

#[inline]
pub(super) fn cmp_nocase(a: &str, b: &str) -> std::cmp::Ordering {
    if a.is_ascii() && b.is_ascii() {
        for (ba, bb) in a.bytes().zip(b.bytes()) {
            let ord = ba.to_ascii_lowercase().cmp(&bb.to_ascii_lowercase());
            if ord != std::cmp::Ordering::Equal {
                return ord;
            }
        }
        a.len().cmp(&b.len())
    } else {
        a.to_lowercase().cmp(&b.to_lowercase())
    }
}

pub(super) fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub(super) fn row_to_media_entry_offset(
    row: &rusqlite::Row<'_>,
    col0: usize,
) -> rusqlite::Result<MediaEntry> {
    Ok(MediaEntry {
        library_id: row.get(col0)?,
        name: row.get(col0 + 1)?,
        path: row.get(col0 + 2)?,
        relative_path: row.get(col0 + 3)?,
        parent_folder: row.get(col0 + 4)?,
        mime_type: row.get(col0 + 5)?,
        media_type: row.get(col0 + 6)?,
        size: row.get::<_, i64>(col0 + 7)?.max(0) as u64,
        last_modified: row.get::<_, i64>(col0 + 8)?.max(0) as u64,
        width: row.get(col0 + 9)?,
        height: row.get(col0 + 10)?,
        duration_ms: row.get(col0 + 11)?,
    })
}

#[inline]
pub(super) fn row_to_media_entry(row: &rusqlite::Row<'_>) -> rusqlite::Result<MediaEntry> {
    row_to_media_entry_offset(row, 0)
}

pub(super) fn row_to_optional_media_entry(
    row: &rusqlite::Row<'_>,
    col0: usize,
) -> rusqlite::Result<Option<MediaEntry>> {
    if row.get::<_, Option<i64>>(col0)?.is_none() {
        return Ok(None);
    }
    Ok(Some(row_to_media_entry_offset(row, col0)?))
}

pub(super) fn escape_like(input: &str) -> String {
    input
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(label: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let id = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "azuramedia_test_db_{label}_{}_{}",
                std::process::id(),
                id
            ));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn write_tiny_png(path: &Path) {
        if let Some(p) = path.parent() {
            fs::create_dir_all(p).unwrap();
        }
        let img = image::RgbaImage::new(16, 12);
        img.save(path).unwrap();
    }

    #[test]
    fn schema_init_and_reopen_sets_user_version() {
        let data = TempDir::new("schema");
        let db = DbState::init(&data.0).unwrap();
        {
            let conn = db.conn.lock().unwrap();
            let ver: i32 = conn
                .query_row("PRAGMA user_version", [], |r| r.get(0))
                .unwrap();
            assert_eq!(ver, 5);
        }
        drop(db);
        // Reopening must succeed cleanly via fast-path
        let db2 = DbState::init(&data.0).unwrap();
        assert_eq!(db2.get_app_meta().unwrap().total_files, 0);
    }

    #[test]
    fn add_library_sync_rarray_search_and_folder_nodes() {
        let data = TempDir::new("sync_data");
        let lib_dir = TempDir::new("sync_lib");

        write_tiny_png(&lib_dir.0.join("alpha_100%.png"));
        write_tiny_png(&lib_dir.0.join("sub").join("beta_quote.png"));
        write_tiny_png(&lib_dir.0.join(".git").join("ignored.png"));

        let db = DbState::init(&data.0).unwrap();
        let meta = db.add_library(&lib_dir.0.to_string_lossy()).unwrap();
        assert_eq!(meta.libraries.len(), 1);
        assert_eq!(meta.total_files, 2);

        let lib_id = meta.libraries[0].id;
        let alpha_path = lib_dir.0.join("alpha_100%.png").to_string_lossy().to_string();
        let beta_path = lib_dir
            .0
            .join("sub")
            .join("beta_quote.png")
            .to_string_lossy()
            .to_string();

        // Update dimensions + EXIF date_taken and verify incremental re-sync preserves them
        db.update_media_probe_batch(&[MediaProbeUpdate {
            path: alpha_path.clone(),
            width: 1600,
            height: 900,
            duration_ms: 0,
            date_taken: Some(1_700_000_000_000),
            year_month: Some("2023-11".to_string()),
        }])
        .unwrap();
        let (changed, _) = db.sync_all_libraries().unwrap();
        assert!(!changed);

        // Query view meta ordered by name ASC
        let q = ViewQuery {
            view_mode: ViewMode::All,
            current_path: VIRTUAL_ROOT.to_string(),
            search_query: String::new(),
            sort_criteria: SortCriteria::Name,
            sort_order: SortOrder::Asc,
        };
        let vm = db.query_view_meta(&q).unwrap();
        assert_eq!(vm.total_files, 2);
        assert_eq!(vm.rowids.len(), 2);
        assert_eq!(vm.aspect_ratios[0], encode_aspect_x1000(1600, 900));

        // Verify rarray preserves exact requested order (reversed)
        let rev_ids = vec![vm.rowids[1], vm.rowids[0]];
        let rev_entries = db.query_media_by_rowids(&rev_ids).unwrap();
        assert_eq!(rev_entries.len(), 2);
        assert_eq!(rev_entries[0].path, beta_path);
        assert_eq!(rev_entries[1].path, alpha_path);
        assert_eq!(rev_entries[1].width, 1600);

        let paths_out = db.query_paths_by_rowids(&rev_ids).unwrap();
        assert_eq!(paths_out.len(), 2);

        // FTS5 trigram search (>= 3 chars) including quotes
        let mut q_fts = q.clone();
        q_fts.search_query = "beta".to_string();
        assert_eq!(db.query_view_meta(&q_fts).unwrap().total_files, 1);

        q_fts.search_query = "be\"ta".to_string();
        assert_eq!(db.query_view_meta(&q_fts).unwrap().total_files, 0);

        // Short LIKE search (< 3 chars) must escape '%' literally
        let mut q_like = q.clone();
        q_like.search_query = "%".to_string();
        assert_eq!(db.query_view_meta(&q_like).unwrap().total_files, 1);

        // Folder navigation returns subfolder "sub" with auto_cover
        let q_folders = ViewQuery {
            view_mode: ViewMode::Folders,
            current_path: format!("lib:{lib_id}"),
            search_query: String::new(),
            sort_criteria: SortCriteria::Name,
            sort_order: SortOrder::Asc,
        };
        let vm_f = db.query_view_meta(&q_folders).unwrap();
        assert_eq!(vm_f.folders.len(), 1);
        assert_eq!(vm_f.folders[0].name, "sub");
        assert!(vm_f.folders[0].cover.is_some());

        // Incremental delete
        fs::remove_file(&beta_path).unwrap();
        let (del_changed, del_meta) = db.sync_changed_paths(vec![beta_path]).unwrap();
        assert!(del_changed);
        assert_eq!(del_meta.unwrap().total_files, 1);
    }

    #[test]
    fn migrate_folder_path_refs_respects_prefix_boundaries() {
        let data = TempDir::new("migrate_refs");
        let db = DbState::init(&data.0).unwrap();

        #[cfg(target_os = "windows")]
        let (old_dir, new_dir, inside, sibling) = (
            r"C:\Fotos",
            r"C:\Imagenes",
            r"C:\Fotos\a.jpg",
            r"C:\Fotos2\b.jpg",
        );
        #[cfg(not(target_os = "windows"))]
        let (old_dir, new_dir, inside, sibling) = (
            "/fotos",
            "/imagenes",
            "/fotos/a.jpg",
            "/fotos2/b.jpg",
        );

        db.set_favorites_batch(&[inside.to_string(), sibling.to_string()], true)
            .unwrap();
        db.set_folder_cover("lib:1/A", inside).unwrap();
        db.set_folder_cover("lib:1/A/sub", inside).unwrap();
        db.set_folder_cover("lib:1/A2", sibling).unwrap();

        db.migrate_folder_path_refs(old_dir, new_dir, Some("lib:1/A"), Some("lib:1/B"))
            .unwrap();

        let favs = db.get_app_meta().unwrap().favorites;
        assert!(!favs.contains(inside));
        assert!(favs.contains(sibling));
        #[cfg(target_os = "windows")]
        assert!(favs.contains(r"C:\Imagenes\a.jpg"));
        #[cfg(not(target_os = "windows"))]
        assert!(favs.contains("/imagenes/a.jpg"));

        let conn = db.read_pool.acquire().unwrap();
        let b_cov: String = conn
            .query_row(
                "SELECT target_unique_path FROM folder_covers WHERE folder_path = 'lib:1/B'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let a2_cov: String = conn
            .query_row(
                "SELECT target_unique_path FROM folder_covers WHERE folder_path = 'lib:1/A2'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_ne!(b_cov, inside);
        assert_eq!(a2_cov, sibling);
    }

    #[test]
    fn resolve_folder_disk_path_and_aspect_encoding() {
        let libs = vec![LibraryRecord {
            id: 7,
            name: "Pics".to_string(),
            path: r"D:\Pics".to_string(),
        }];
        let (id, is_root, p) = resolve_folder_disk_path_from_libs(&libs, "lib:7").unwrap();
        assert_eq!(id, 7);
        assert!(is_root);
        assert_eq!(p, PathBuf::from(r"D:\Pics"));

        let (id2, is_root2, p2) =
            resolve_folder_disk_path_from_libs(&libs, "lib:7/2025/Verano").unwrap();
        assert_eq!(id2, 7);
        assert!(!is_root2);
        assert_eq!(p2, PathBuf::from(r"D:\Pics").join("2025").join("Verano"));
        assert!(resolve_folder_disk_path_from_libs(&libs, "lib:99").is_none());
        assert!(resolve_folder_disk_path_from_libs(&libs, "lib:7/../Secret").is_none());
        assert!(resolve_folder_disk_path_from_libs(&libs, r"lib:7/foo\bar").is_none());

        assert_eq!(encode_aspect_x1000(0, 0), 1333);
        assert_eq!(encode_aspect_x1000(1000, 1000), 1000);
        assert_eq!(encode_aspect_x1000(100, 10_000), 480);
        assert_eq!(encode_aspect_x1000(10_000, 100), 2850);
    }

    #[test]
    fn sync_cleans_orphans_preserves_offline_roots_and_updates_folders_incrementally() {
        let data = TempDir::new("orphan_data");
        let lib_dir = TempDir::new("orphan_lib");
        let offline_dir = TempDir::new("offline_lib");

        let root_img = lib_dir.0.join("root.png");
        let sub_img = lib_dir.0.join("sub").join("nested.png");
        let offline_img = offline_dir.0.join("keep.png");
        write_tiny_png(&root_img);
        write_tiny_png(&sub_img);
        write_tiny_png(&offline_img);

        let db = DbState::init(&data.0).unwrap();
        let meta1 = db.add_library(&lib_dir.0.to_string_lossy()).unwrap();
        let lib_id = meta1.libraries[0].id;
        let _ = db.add_library(&offline_dir.0.to_string_lossy()).unwrap();

        let sub_img_str = sub_img.to_string_lossy().to_string();
        let offline_img_str = offline_img.to_string_lossy().to_string();
        let sub_vpath = format!("lib:{lib_id}/sub");

        db.set_favorites_batch(&[sub_img_str.clone(), offline_img_str.clone()], true)
            .unwrap();
        db.set_folder_cover(&sub_vpath, &sub_img_str).unwrap();

        // Incremental single-file add creates nested folder_nodes without full rebuild
        let added_img = lib_dir.0.join("new_dir").join("deep").join("added.png");
        write_tiny_png(&added_img);
        let (add_changed, _) = db
            .sync_changed_paths(vec![added_img.to_string_lossy().to_string()])
            .unwrap();
        assert!(add_changed);
        {
            let conn = db.read_pool.acquire().unwrap();
            let deep_cover: String = conn
                .query_row(
                    "SELECT auto_cover_path FROM folder_nodes WHERE path = ?1",
                    [format!("lib:{lib_id}/new_dir/deep")],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(deep_cover, added_img.to_string_lossy());
        }

        // Delete sub/nested.png and simulate offline second library root
        fs::remove_file(&sub_img).unwrap();
        fs::remove_dir_all(&offline_dir.0).unwrap();

        let (changed, meta_after) = db.sync_all_libraries().unwrap();
        assert!(changed);
        let meta_after = meta_after.unwrap();
        // Deleted item's favorite is cleaned up; offline library's favorite & file are preserved
        assert!(!meta_after.favorites.contains(&sub_img_str));
        assert!(meta_after.favorites.contains(&offline_img_str));
        assert_eq!(meta_after.total_files, 3); // root.png + added.png + offline keep.png

        // Orphaned folder_covers entry for deleted folder/file is cleaned up
        let conn = db.read_pool.acquire().unwrap();
        let cover_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM folder_covers WHERE folder_path = ?1",
                [sub_vpath],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(cover_count, 0);
    }

    #[test]
    fn sync_changed_paths_preserves_exif_date_taken_and_year_month() {
        let data = TempDir::new("exif_watcher_data");
        let lib_dir = TempDir::new("exif_watcher_lib");

        let db = DbState::init(&data.0).unwrap();
        let _ = db.add_library(&lib_dir.0.to_string_lossy()).unwrap();

        // Construir un JPEG válido con bloque APP1 EXIF DateTimeOriginal = "2022:07:15 10:20:30"
        let mut raw_jpg = Vec::new();
        let img = image::RgbImage::new(24, 16);
        img.write_to(&mut std::io::Cursor::new(&mut raw_jpg), image::ImageFormat::Jpeg)
            .unwrap();
        assert!(raw_jpg.starts_with(&[0xFF, 0xD8]));

        let mut exif_payload: Vec<u8> = Vec::new();
        exif_payload.extend_from_slice(b"Exif\0\0");
        // Cabecera TIFF little-endian
        exif_payload.extend_from_slice(b"II");
        exif_payload.extend_from_slice(&42u16.to_le_bytes());
        exif_payload.extend_from_slice(&8u32.to_le_bytes());
        // IFD0 (offset 8): 1 entrada -> ExifIFDPointer (0x8769) en offset 26
        exif_payload.extend_from_slice(&1u16.to_le_bytes());
        exif_payload.extend_from_slice(&0x8769u16.to_le_bytes());
        exif_payload.extend_from_slice(&4u16.to_le_bytes());
        exif_payload.extend_from_slice(&1u32.to_le_bytes());
        exif_payload.extend_from_slice(&26u32.to_le_bytes());
        exif_payload.extend_from_slice(&0u32.to_le_bytes());
        // ExifIFD (offset 26): 1 entrada -> DateTimeOriginal (0x9003) en offset 44 (20 bytes ASCII)
        exif_payload.extend_from_slice(&1u16.to_le_bytes());
        exif_payload.extend_from_slice(&0x9003u16.to_le_bytes());
        exif_payload.extend_from_slice(&2u16.to_le_bytes());
        exif_payload.extend_from_slice(&20u32.to_le_bytes());
        exif_payload.extend_from_slice(&44u32.to_le_bytes());
        exif_payload.extend_from_slice(&0u32.to_le_bytes());
        // Valor ASCII (offset 44)
        exif_payload.extend_from_slice(b"2022:07:15 10:20:30\0");

        let app1_len = (exif_payload.len() + 2) as u16;
        let mut jpeg_with_exif = Vec::with_capacity(raw_jpg.len() + exif_payload.len() + 4);
        jpeg_with_exif.extend_from_slice(&[0xFF, 0xD8, 0xFF, 0xE1]);
        jpeg_with_exif.extend_from_slice(&app1_len.to_be_bytes());
        jpeg_with_exif.extend_from_slice(&exif_payload);
        jpeg_with_exif.extend_from_slice(&raw_jpg[2..]);

        let jpg_path = lib_dir.0.join("vacaciones_2022.jpg");
        fs::write(&jpg_path, &jpeg_with_exif).unwrap();
        let jpg_str = jpg_path.to_string_lossy().to_string();

        let (changed, _) = db.sync_changed_paths(vec![jpg_str.clone()]).unwrap();
        assert!(changed);

        let conn = db.read_pool.acquire().unwrap();
        let (ym, dt, w, h): (String, i64, i32, i32) = conn
            .query_row(
                "SELECT year_month, date_taken, width, height FROM media_items WHERE path = ?1",
                [&jpg_str],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(ym, "2022-07");
        assert_eq!(
            dt,
            crate::scanner::parse_exif_datetime("2022:07:15 10:20:30")
                .unwrap()
                .1
        );
        assert_eq!((w, h), (24, 16));
    }

    #[test]
    fn short_unicode_search_and_covering_indexes_work() {
        let data = TempDir::new("unicode_idx_data");
        let lib_dir = TempDir::new("unicode_idx_lib");

        write_tiny_png(&lib_dir.0.join("Ñandú.png"));
        write_tiny_png(&lib_dir.0.join("ÁLBUM_Ñ").join("Árbol.png"));

        let db = DbState::init(&data.0).unwrap();
        let _ = db.add_library(&lib_dir.0.to_string_lossy()).unwrap();

        // Búsqueda corta (< 3 chars) debe coincidir sin distinguir mayúsculas Unicode
        let query_for = |term: &str| ViewQuery {
            view_mode: ViewMode::All,
            current_path: VIRTUAL_ROOT.to_string(),
            search_query: term.to_string(),
            sort_criteria: SortCriteria::Name,
            sort_order: SortOrder::Asc,
        };
        assert_eq!(db.query_view_meta(&query_for("ñ")).unwrap().total_files, 1);
        assert_eq!(db.query_view_meta(&query_for("ÑA")).unwrap().total_files, 1);
        let vm_a = db.query_view_meta(&query_for("á")).unwrap();
        assert_eq!(vm_a.total_files, 1);
        assert_eq!(vm_a.folders.len(), 1);
        assert_eq!(vm_a.folders[0].name, "ÁLBUM_Ñ");

        // Verificar que SQLite usa los índices cubrientes v4 sin temp B-tree
        let conn = db.read_pool.acquire().unwrap();
        let plan_of = |sql: &str| -> String {
            let mut stmt = conn.prepare(sql).unwrap();
            let rows = stmt
                .query_map([], |r| r.get::<_, String>(3))
                .unwrap();
            rows.flatten().collect::<Vec<_>>().join(" | ")
        };

        let tl_plan = plan_of(
            "EXPLAIN QUERY PLAN SELECT m.rowid, m.width, m.height FROM media_items m
             ORDER BY m.year_month DESC, CASE WHEN m.date_taken > 0 THEN m.date_taken ELSE m.last_modified END DESC",
        );
        assert!(
            tl_plan.contains("COVERING INDEX idx_media_timeline_v4")
                && !tl_plan.contains("TEMP B-TREE"),
            "Timeline plan inesperado: {tl_plan}"
        );

        let name_plan = plan_of(
            "EXPLAIN QUERY PLAN SELECT m.rowid, m.width, m.height FROM media_items m
             ORDER BY m.name COLLATE NOCASE ASC",
        );
        assert!(
            name_plan.contains("COVERING INDEX idx_media_name_v4")
                && !name_plan.contains("TEMP B-TREE"),
            "Name plan inesperado: {name_plan}"
        );

        let size_plan = plan_of(
            "EXPLAIN QUERY PLAN SELECT m.rowid, m.width, m.height FROM media_items m
             ORDER BY m.size DESC",
        );
        assert!(
            size_plan.contains("COVERING INDEX idx_media_size_v4")
                && !size_plan.contains("TEMP B-TREE"),
            "Size plan inesperado: {size_plan}"
        );

        let cover_plan = plan_of(
            "EXPLAIN QUERY PLAN SELECT folder_path FROM folder_covers WHERE target_unique_path = 'x'",
        );
        assert!(
            cover_plan.contains("idx_folder_covers_target"),
            "folder_covers plan inesperado: {cover_plan}"
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn case_only_rename_does_not_duplicate_rows_in_sqlite() {
        let data = TempDir::new("case_rename_data");
        let lib_dir = TempDir::new("case_rename_lib");

        let old_file = lib_dir.0.join("foto.png");
        write_tiny_png(&old_file);

        let db = DbState::init(&data.0).unwrap();
        let meta = db.add_library(&lib_dir.0.to_string_lossy()).unwrap();
        assert_eq!(meta.total_files, 1);

        let old_str = old_file.to_string_lossy().to_string();
        db.set_favorite(&old_str, true).unwrap();

        let new_str = crate::fs_ops::rename_item(&old_str, "FOTO.png").unwrap();
        db.migrate_path_refs(&old_str, &new_str).unwrap();
        let (changed, meta_after) = db.apply_renamed_path(&old_str, &new_str).unwrap();
        assert!(changed);
        let meta_after = meta_after.unwrap();
        assert_eq!(meta_after.total_files, 1);
        assert!(meta_after.favorites.contains(&new_str));
        assert!(!meta_after.favorites.contains(&old_str));

        // Incluso si el watcher envía ambos paths (viejo y nuevo) a sync_changed_paths,
        // no debe crear ninguna fila duplicada en SQLite.
        let (_, _) = db
            .sync_changed_paths(vec![old_str.clone(), new_str.clone()])
            .unwrap();
        assert_eq!(db.get_app_meta().unwrap().total_files, 1);
    }

    #[test]
    fn add_library_rejects_nested_and_ancestor_roots() {
        let data = TempDir::new("nested_lib_data");
        let root_dir = TempDir::new("nested_lib_root");
        let child_dir = root_dir.0.join("child");
        let grand_child = child_dir.join("grand");
        fs::create_dir_all(&grand_child).unwrap();

        let db = DbState::init(&data.0).unwrap();
        db.add_library(&child_dir.to_string_lossy()).unwrap();

        // Subcarpeta de una biblioteca existente -> error
        assert!(db.add_library(&grand_child.to_string_lossy()).is_err());
        // Carpeta padre de una biblioteca existente -> error
        assert!(db.add_library(&root_dir.0.to_string_lossy()).is_err());
    }

    #[test]
    fn rename_folder_in_db_preserves_metadata_favorites_and_covers() {
        let data = TempDir::new("rename_folder_data");
        let lib_dir = TempDir::new("rename_folder_lib");

        let old_dir = lib_dir.0.join("Viaje");
        let old_img = old_dir.join("foto.png");
        write_tiny_png(&old_img);

        let db = DbState::init(&data.0).unwrap();
        let meta = db.add_library(&lib_dir.0.to_string_lossy()).unwrap();
        let lib_id = meta.libraries[0].id;
        let old_img_str = old_img.to_string_lossy().to_string();
        let old_vpath = format!("lib:{lib_id}/Viaje");
        let new_vpath = format!("lib:{lib_id}/Vacaciones");

        db.update_media_probe_batch(&[MediaProbeUpdate {
            path: old_img_str.clone(),
            width: 3840,
            height: 2160,
            duration_ms: 4200,
            date_taken: Some(1_710_000_000_000),
            year_month: Some("2024-03".to_string()),
        }])
        .unwrap();
        db.set_favorite(&old_img_str, true).unwrap();
        db.set_folder_cover(&old_vpath, &old_img_str).unwrap();

        let new_dir = lib_dir.0.join("Vacaciones");
        fs::rename(&old_dir, &new_dir).unwrap();
        let new_img_str = new_dir.join("foto.png").to_string_lossy().to_string();

        let meta_after = db
            .rename_folder_in_db(
                &old_dir.to_string_lossy(),
                &new_dir.to_string_lossy(),
                &old_vpath,
                &new_vpath,
            )
            .unwrap();
        assert_eq!(meta_after.total_files, 1);
        assert!(meta_after.favorites.contains(&new_img_str));
        assert!(!meta_after.favorites.contains(&old_img_str));

        let conn = db.read_pool.acquire().unwrap();
        let (w, h, dur, dt, ym, parent): (i32, i32, i64, i64, String, String) = conn
            .query_row(
                "SELECT width, height, duration_ms, date_taken, year_month, parent_folder
                 FROM media_items WHERE path = ?1",
                [&new_img_str],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!((w, h, dur, dt), (3840, 2160, 4200, 1_710_000_000_000));
        assert_eq!(ym, "2024-03");
        assert_eq!(parent, new_vpath);

        let cover_target: String = conn
            .query_row(
                "SELECT target_unique_path FROM folder_covers WHERE folder_path = ?1",
                [&new_vpath],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(cover_target, new_img_str);
    }

    #[test]
    fn are_all_rowids_favorites_rejects_missing_rowids() {
        let data = TempDir::new("fav_rowids_data");
        let lib_dir = TempDir::new("fav_rowids_lib");
        let img = lib_dir.0.join("a.png");
        write_tiny_png(&img);

        let db = DbState::init(&data.0).unwrap();
        let _ = db.add_library(&lib_dir.0.to_string_lossy()).unwrap();
        let q = ViewQuery {
            view_mode: ViewMode::All,
            current_path: VIRTUAL_ROOT.to_string(),
            search_query: String::new(),
            sort_criteria: SortCriteria::Name,
            sort_order: SortOrder::Asc,
        };
        let rowid = db.query_view_meta(&q).unwrap().rowids[0];
        assert!(!db.are_all_rowids_favorites(&[rowid]).unwrap());

        db.set_favorite(&img.to_string_lossy(), true).unwrap();
        assert!(db.are_all_rowids_favorites(&[rowid]).unwrap());
        // Rowids inexistentes no deben devolver true
        assert!(!db.are_all_rowids_favorites(&[999_999]).unwrap());
    }
}
