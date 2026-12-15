use rusqlite::{Connection, OpenFlags, params, types::Value};
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use super::{lower_current_thread_priority, unix_now_secs};

const TOUCH_COOLDOWN_SECS: i64 = 3600;
const MAX_RECENT_TOUCH_CACHE: usize = 16_384;

#[cfg(target_pointer_width = "64")]
const READER_MMAP_SIZE_BYTES: i64 = 1024 * 1024 * 1024; // 1 GB en 64 bits
#[cfg(not(target_pointer_width = "64"))]
const READER_MMAP_SIZE_BYTES: i64 = 128 * 1024 * 1024; // 128 MB en 32 bits

const PURGE_TARGET_RATIO: f64 = 0.90;
const PURGE_STEP_MAX_ROWS: usize = 256;
const PURGE_STEP_MAX_BYTES: u64 = 8 * 1024 * 1024;
const PURGE_YIELD_MS: u64 = 25;
const PURGE_VACUUM_PAGES: u32 = 32;

// ---------------------------------------------------------------------------
// Caché de disco embebida en SQLite WAL (1 archivo, 4 lectores mmap + escritor por lotes)
// ---------------------------------------------------------------------------

enum DiskWriteCmd {
    Put {
        key: [u8; 16],
        data: Arc<[u8]>,
        now: i64,
    },
    Touch {
        key: [u8; 16],
        now: i64,
    },
    Delete([u8; 16]),
    Clear(mpsc::SyncSender<()>),
    Shutdown,
}

#[derive(Clone, Copy)]
struct PurgeLimits {
    max_rows: usize,
    max_bytes: u64,
    yield_ms: u64,
}

impl Default for PurgeLimits {
    fn default() -> Self {
        Self {
            max_rows: PURGE_STEP_MAX_ROWS,
            max_bytes: PURGE_STEP_MAX_BYTES,
            yield_ms: PURGE_YIELD_MS,
        }
    }
}

#[cfg(test)]
#[derive(Default)]
struct DiskMetrics {
    read_queries: AtomicUsize,
    overwrite_selects: AtomicUsize,
    purge_chunks: AtomicUsize,
}

pub(super) struct DiskThumbCache {
    readers: Vec<Mutex<Connection>>,
    rr: AtomicUsize,
    writer_tx: mpsc::SyncSender<DiskWriteCmd>,
    writer_handle: Mutex<Option<std::thread::JoinHandle<()>>>,
    #[cfg(test)]
    metrics: Arc<DiskMetrics>,
}

impl DiskThumbCache {
    pub(super) fn open(thumbs_dir: &Path, max_bytes: u64) -> Result<Self, String> {
        Self::open_with_purge_limits(thumbs_dir, max_bytes, PurgeLimits::default())
    }

    fn open_with_purge_limits(
        thumbs_dir: &Path,
        max_bytes: u64,
        purge_limits: PurgeLimits,
    ) -> Result<Self, String> {
        let db_path = thumbs_dir.join("thumbs_cache.db");
        let mut writer = Connection::open_with_flags(
            &db_path,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(|e| format!("Error abriendo thumbs_cache.db: {e}"))?;

        writer
            .execute_batch(
                "PRAGMA page_size = 16384;
                 PRAGMA auto_vacuum = INCREMENTAL;
                 PRAGMA journal_mode = WAL;
                 PRAGMA synchronous = NORMAL;
                 PRAGMA temp_store = MEMORY;
                 PRAGMA cache_size = -8000;
                 PRAGMA busy_timeout = 5000;
                 CREATE TABLE IF NOT EXISTS thumbs (
                     key BLOB PRIMARY KEY NOT NULL,
                     data BLOB NOT NULL,
                     size INTEGER NOT NULL,
                     last_access INTEGER NOT NULL
                 );
                 DROP INDEX IF EXISTS idx_thumbs_lru;
                 CREATE INDEX IF NOT EXISTS idx_thumbs_lru_v2 ON thumbs (last_access, size);",
            )
            .map_err(|e| format!("Error inicializando thumbs_cache.db: {e}"))?;

        let initial_bytes: u64 = writer
            .query_row("SELECT COALESCE(SUM(size), 0) FROM thumbs", [], |r| {
                r.get::<_, i64>(0)
            })
            .unwrap_or(0)
            .max(0) as u64;

        let reader_pragma = format!(
            "PRAGMA query_only = ON;
             PRAGMA temp_store = MEMORY;
             PRAGMA mmap_size = {READER_MMAP_SIZE_BYTES};
             PRAGMA cache_size = -8000;
             PRAGMA busy_timeout = 3000;"
        );

        let mut readers = Vec::with_capacity(4);
        for _ in 0..4 {
            let conn = Connection::open_with_flags(
                &db_path,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )
            .map_err(|e| format!("Error abriendo lector de thumbs_cache.db: {e}"))?;
            let _ = conn.execute_batch(&reader_pragma);
            rusqlite::vtab::array::load_module(&conn)
                .map_err(|e| format!("Error cargando rarray en lector de thumbs_cache.db: {e}"))?;
            readers.push(Mutex::new(conn));
        }

        let (writer_tx, writer_rx) = mpsc::sync_channel::<DiskWriteCmd>(1024);
        #[cfg(test)]
        let metrics = Arc::new(DiskMetrics::default());
        #[cfg(test)]
        let writer_metrics = metrics.clone();

        let writer_handle = std::thread::Builder::new()
            .name("azura-thumb-db-writer".to_string())
            .spawn(move || {
                lower_current_thread_priority();
                Self::writer_loop(
                    &mut writer,
                    writer_rx,
                    initial_bytes,
                    max_bytes,
                    purge_limits,
                    #[cfg(test)]
                    writer_metrics,
                );
            })
            .map_err(|e| format!("No se pudo iniciar escritor de thumbs_cache.db: {e}"))?;

        Ok(Self {
            readers,
            rr: AtomicUsize::new(0),
            writer_tx,
            writer_handle: Mutex::new(Some(writer_handle)),
            #[cfg(test)]
            metrics,
        })
    }

    fn apply_put_batch(
        tx: &rusqlite::Transaction<'_>,
        puts: &mut Vec<([u8; 16], Arc<[u8]>, i64)>,
        initial_approx: u64,
        touched_in_puts: &mut Vec<([u8; 16], i64)>,
        #[cfg(test)] overwrite_selects: &AtomicUsize,
    ) -> u64 {
        let mut next_approx = initial_approx;
        let Ok(mut ins_stmt) = tx.prepare_cached(
            "INSERT OR IGNORE INTO thumbs (key, data, size, last_access) VALUES (?1, ?2, ?3, ?4)",
        ) else {
            puts.clear();
            return next_approx;
        };

        let mut old_stmt: Option<rusqlite::CachedStatement<'_>> = None;
        let mut upd_stmt: Option<rusqlite::CachedStatement<'_>> = None;

        for (key, data, now) in puts.drain(..) {
            let sz = data.len() as i64;
            match ins_stmt.execute(params![key.as_slice(), data.as_ref(), sz, now]) {
                Ok(1) => {
                    // Caso común (clave nueva): suma directa sin SELECT previo.
                    next_approx = next_approx.saturating_add(sz as u64);
                    touched_in_puts.push((key, now));
                }
                Ok(_) => {
                    // Caso poco frecuente (sobrescritura): consultar tamaño previo y actualizar en sitio.
                    if old_stmt.is_none() {
                        old_stmt = tx
                            .prepare_cached("SELECT size FROM thumbs WHERE key = ?1")
                            .ok();
                    }
                    if upd_stmt.is_none() {
                        upd_stmt = tx
                            .prepare_cached(
                                "UPDATE thumbs SET data = ?2, size = ?3, last_access = ?4 WHERE key = ?1",
                            )
                            .ok();
                    }
                    #[cfg(test)]
                    overwrite_selects.fetch_add(1, Ordering::Relaxed);
                    let old_sz = old_stmt
                        .as_mut()
                        .and_then(|s| {
                            s.query_row(params![key.as_slice()], |r| r.get::<_, i64>(0))
                                .ok()
                        })
                        .unwrap_or(0)
                        .max(0) as u64;
                    if let Some(upd) = upd_stmt.as_mut()
                        && upd
                            .execute(params![key.as_slice(), data.as_ref(), sz, now])
                            .is_ok()
                    {
                        next_approx = next_approx
                            .saturating_sub(old_sz)
                            .saturating_add(sz as u64);
                        touched_in_puts.push((key, now));
                    }
                }
                Err(_) => {}
            }
        }
        next_approx
    }

    /// Ejecuta una única tanda acotada de purga LRU (`<= max_rows` filas y `<= max_bytes` bytes)
    /// usando el índice cubriente `idx_thumbs_lru_v2 (last_access, size)` + `incremental_vacuum` suave
    /// y checkpoint WAL pasivo para no bloquear lectores concurrentes.
    fn purge_one_chunk(
        conn: &mut Connection,
        approx_bytes: u64,
        target_bytes: u64,
        max_rows: usize,
        max_bytes: u64,
    ) -> (u64, usize, bool) {
        if approx_bytes <= target_bytes {
            return (approx_bytes, 0, true);
        }

        let row_limit = max_rows.max(1) as i64;
        let byte_budget = max_bytes.max(1);
        let mut victims: Vec<i64> = Vec::with_capacity(max_rows.min(256));
        let mut freed_bytes = 0u64;

        if let Ok(mut stmt) = conn
            .prepare_cached("SELECT rowid, size FROM thumbs ORDER BY last_access ASC LIMIT ?1")
            && let Ok(mut rows) = stmt.query(params![row_limit])
        {
            while let Ok(Some(row)) = rows.next() {
                let rowid: i64 = row.get(0).unwrap_or(0);
                let sz = row.get::<_, i64>(1).unwrap_or(0).max(0) as u64;
                victims.push(rowid);
                freed_bytes = freed_bytes.saturating_add(sz);
                if approx_bytes.saturating_sub(freed_bytes) <= target_bytes
                    || freed_bytes >= byte_budget
                {
                    break;
                }
            }
        }

        if victims.is_empty() {
            let exact: u64 = conn
                .query_row("SELECT COALESCE(SUM(size), 0) FROM thumbs", [], |r| {
                    r.get::<_, i64>(0)
                })
                .unwrap_or(0)
                .max(0) as u64;
            return (exact, 0, true);
        }

        let deleted = victims.len();
        let mut committed = false;
        if let Ok(tx) = conn.transaction() {
            if let Ok(mut del) = tx.prepare_cached("DELETE FROM thumbs WHERE rowid = ?1") {
                for rowid in victims {
                    let _ = del.execute(params![rowid]);
                }
            }
            committed = tx.commit().is_ok();
        }

        if !committed {
            return (approx_bytes, 0, true);
        }

        let _ = conn.execute_batch(&format!(
            "PRAGMA incremental_vacuum({PURGE_VACUUM_PAGES});
             PRAGMA wal_checkpoint(PASSIVE);"
        ));

        let next_approx = approx_bytes.saturating_sub(freed_bytes);
        let reached_target = next_approx <= target_bytes;
        (next_approx, deleted, reached_target)
    }

    fn writer_loop(
        conn: &mut Connection,
        rx: mpsc::Receiver<DiskWriteCmd>,
        mut approx_bytes: u64,
        max_bytes: u64,
        purge_limits: PurgeLimits,
        #[cfg(test)] metrics: Arc<DiskMetrics>,
    ) {
        let mut puts: Vec<([u8; 16], Arc<[u8]>, i64)> = Vec::with_capacity(64);
        let mut touches: HashMap<[u8; 16], i64> = HashMap::with_capacity(128);
        let mut deletes: Vec<[u8; 16]> = Vec::new();
        let mut recent_touches: HashMap<[u8; 16], i64> = HashMap::with_capacity(1024);
        let mut purge_target: Option<u64> = (approx_bytes > max_bytes)
            .then(|| ((max_bytes as f64) * PURGE_TARGET_RATIO) as u64);

        let record_touch = |key: [u8; 16],
                            now: i64,
                            batch: &mut HashMap<[u8; 16], i64>,
                            recent: &mut HashMap<[u8; 16], i64>| {
            if recent
                .get(&key)
                .is_some_and(|&prev| now.saturating_sub(prev) < TOUCH_COOLDOWN_SECS)
            {
                return;
            }
            if recent.len() >= MAX_RECENT_TOUCH_CACHE {
                recent.clear();
            }
            recent.insert(key, now);
            batch.insert(key, now);
        };

        loop {
            let first = if let Some(target) = purge_target {
                match rx.recv_timeout(Duration::from_millis(purge_limits.yield_ms)) {
                    Ok(cmd) => cmd,
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        let (next_approx, deleted, reached) = Self::purge_one_chunk(
                            conn,
                            approx_bytes,
                            target,
                            purge_limits.max_rows,
                            purge_limits.max_bytes,
                        );
                        approx_bytes = next_approx;
                        #[cfg(test)]
                        if deleted > 0 {
                            metrics.purge_chunks.fetch_add(1, Ordering::Relaxed);
                        }
                        if reached || deleted == 0 {
                            purge_target = None;
                        }
                        continue;
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            } else {
                match rx.recv() {
                    Ok(cmd) => cmd,
                    Err(_) => break,
                }
            };

            let mut pending_clear: Option<mpsc::SyncSender<()>> = None;
            let mut shutdown_requested = false;
            match first {
                DiskWriteCmd::Put { key, data, now } => puts.push((key, data, now)),
                DiskWriteCmd::Touch { key, now } => {
                    record_touch(key, now, &mut touches, &mut recent_touches);
                }
                DiskWriteCmd::Delete(key) => deletes.push(key),
                DiskWriteCmd::Clear(reply) => pending_clear = Some(reply),
                DiskWriteCmd::Shutdown => break,
            }

            if pending_clear.is_none() {
                let deadline = Instant::now() + Duration::from_millis(120);
                while puts.len() < 64 && touches.len() < 128 && deletes.len() < 64 {
                    let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                        break;
                    };
                    match rx.recv_timeout(rem) {
                        Ok(DiskWriteCmd::Put { key, data, now }) => puts.push((key, data, now)),
                        Ok(DiskWriteCmd::Touch { key, now }) => {
                            record_touch(key, now, &mut touches, &mut recent_touches);
                        }
                        Ok(DiskWriteCmd::Delete(key)) => deletes.push(key),
                        Ok(DiskWriteCmd::Clear(reply)) => {
                            pending_clear = Some(reply);
                            break;
                        }
                        Ok(DiskWriteCmd::Shutdown) => {
                            shutdown_requested = true;
                            break;
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => break,
                        Err(mpsc::RecvTimeoutError::Disconnected) => {
                            shutdown_requested = true;
                            break;
                        }
                    }
                }
            }

            if let Some(reply) = pending_clear {
                puts.clear();
                touches.clear();
                deletes.clear();
                recent_touches.clear();
                purge_target = None;
                if conn
                    .execute_batch(
                        "DELETE FROM thumbs;
                         PRAGMA incremental_vacuum;
                         PRAGMA wal_checkpoint(TRUNCATE);",
                    )
                    .is_ok()
                {
                    approx_bytes = 0;
                }
                let _ = reply.send(());
                if shutdown_requested {
                    break;
                }
                continue;
            }

            if !puts.is_empty() || !touches.is_empty() || !deletes.is_empty() {
                if let Ok(tx) = conn.transaction() {
                    let mut next_approx = approx_bytes;
                    let mut touched_in_puts: Vec<([u8; 16], i64)> = Vec::new();
                    if !puts.is_empty() {
                        next_approx = Self::apply_put_batch(
                            &tx,
                            &mut puts,
                            next_approx,
                            &mut touched_in_puts,
                            #[cfg(test)]
                            &metrics.overwrite_selects,
                        );
                    }

                    if !deletes.is_empty() {
                        if let Ok(mut del) = tx
                            .prepare_cached("DELETE FROM thumbs WHERE key = ?1 RETURNING size")
                        {
                            for key in deletes.drain(..) {
                                if let Ok(old_sz) =
                                    del.query_row(params![key.as_slice()], |r| r.get::<_, i64>(0))
                                {
                                    next_approx =
                                        next_approx.saturating_sub(old_sz.max(0) as u64);
                                }
                                recent_touches.remove(&key);
                            }
                        } else {
                            deletes.clear();
                        }
                    }

                    if !touches.is_empty() {
                        if let Ok(mut stmt) =
                            tx.prepare_cached("UPDATE thumbs SET last_access = ?1 WHERE key = ?2")
                        {
                            for (key, now) in touches.drain() {
                                let _ = stmt.execute(params![now, key.as_slice()]);
                            }
                        } else {
                            touches.clear();
                        }
                    }

                    if tx.commit().is_ok() {
                        approx_bytes = next_approx;
                        for (key, now) in touched_in_puts {
                            if recent_touches.len() >= MAX_RECENT_TOUCH_CACHE {
                                recent_touches.clear();
                            }
                            recent_touches.insert(key, now);
                        }
                    }
                } else {
                    puts.clear();
                    touches.clear();
                    deletes.clear();
                }
            }

            if shutdown_requested {
                break;
            }

            if approx_bytes > max_bytes {
                let target = purge_target
                    .unwrap_or_else(|| ((max_bytes as f64) * PURGE_TARGET_RATIO) as u64);
                let (next_approx, deleted, reached) = Self::purge_one_chunk(
                    conn,
                    approx_bytes,
                    target,
                    purge_limits.max_rows,
                    purge_limits.max_bytes,
                );
                approx_bytes = next_approx;
                #[cfg(test)]
                if deleted > 0 {
                    metrics.purge_chunks.fetch_add(1, Ordering::Relaxed);
                }
                purge_target = if reached || deleted == 0 {
                    None
                } else {
                    Some(target)
                };
            } else if let Some(target) = purge_target
                && approx_bytes <= target
            {
                purge_target = None;
            }
        }

        let _ = conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE);");
    }

    fn with_reader<T>(&self, f: impl FnOnce(&Connection) -> T) -> Option<T> {
        let start = self.rr.fetch_add(1, Ordering::Relaxed) % self.readers.len();
        for offset in 0..self.readers.len() {
            let idx = (start + offset) % self.readers.len();
            if let Ok(guard) = self.readers[idx].try_lock() {
                return Some(f(&guard));
            }
        }
        let guard = self.readers[start].lock().ok()?;
        Some(f(&guard))
    }

    pub(super) fn get_bytes(&self, key: u128) -> Option<(Vec<u8>, bool)> {
        #[cfg(test)]
        self.metrics.read_queries.fetch_add(1, Ordering::Relaxed);
        let key_bytes = key.to_le_bytes();
        let now = unix_now_secs();
        self.with_reader(|conn| {
            let mut stmt = conn
                .prepare_cached("SELECT data, last_access FROM thumbs WHERE key = ?1")
                .ok()?;
            stmt.query_row(params![key_bytes.as_slice()], |row| {
                let data: Vec<u8> = row.get(0)?;
                let last_access: i64 = row.get(1)?;
                Ok((data, now.saturating_sub(last_access) >= TOUCH_COOLDOWN_SECS))
            })
            .ok()
        })?
    }

    /// Consulta en bloque hasta cientos de miniaturas en una sola lectura SQLite usando `rarray`.
    pub(super) fn get_bytes_batch(&self, keys: &[u128]) -> HashMap<u128, (Vec<u8>, bool)> {
        let mut out = HashMap::new();
        if keys.is_empty() {
            return out;
        }
        if keys.len() == 1 {
            let k = keys[0];
            if let Some(hit) = self.get_bytes(k) {
                out.insert(k, hit);
            }
            return out;
        }

        out.reserve(keys.len());
        let now = unix_now_secs();
        for chunk in keys.chunks(256) {
            #[cfg(test)]
            self.metrics.read_queries.fetch_add(1, Ordering::Relaxed);
            let key_vals = Rc::new(
                chunk
                    .iter()
                    .map(|k| Value::Blob(k.to_le_bytes().to_vec()))
                    .collect::<Vec<Value>>(),
            );
            let _ = self.with_reader(|conn| {
                let Ok(mut stmt) = conn.prepare_cached(
                    "SELECT key, data, last_access FROM thumbs WHERE key IN rarray(?1)",
                ) else {
                    return;
                };
                let Ok(rows) = stmt.query_map(params![key_vals], |row| {
                    let key_blob: Vec<u8> = row.get(0)?;
                    let data: Vec<u8> = row.get(1)?;
                    let last_access: i64 = row.get(2)?;
                    Ok((key_blob, data, last_access))
                }) else {
                    return;
                };
                for row in rows.flatten() {
                    if let Ok(arr) = <[u8; 16]>::try_from(row.0.as_slice()) {
                        let k = u128::from_le_bytes(arr);
                        let needs_touch = now.saturating_sub(row.2) >= TOUCH_COOLDOWN_SECS;
                        out.insert(k, (row.1, needs_touch));
                    }
                }
            });
        }
        out
    }

    /// Envía la miniatura codificada (`Arc<[u8]>`, sin copia extra respecto a L1.5) al escritor SQLite
    /// aplicando backpressure limpio desde los hilos dedicados de baja prioridad del encoder JPEG.
    pub(super) fn put_blocking(&self, key: u128, data: Arc<[u8]>) {
        let _ = self.writer_tx.send(DiskWriteCmd::Put {
            key: key.to_le_bytes(),
            data,
            now: unix_now_secs(),
        });
    }

    pub(super) fn touch_async(&self, key: u128) {
        let _ = self.writer_tx.try_send(DiskWriteCmd::Touch {
            key: key.to_le_bytes(),
            now: unix_now_secs(),
        });
    }

    pub(super) fn delete_async(&self, key: u128) {
        let _ = self.writer_tx.try_send(DiskWriteCmd::Delete(key.to_le_bytes()));
    }

    pub(super) fn stats(&self) -> (u64, u64) {
        self.with_reader(|conn| {
            let mut stmt = conn
                .prepare_cached("SELECT COUNT(*), COALESCE(SUM(size), 0) FROM thumbs")
                .ok()?;
            stmt.query_row([], |row| {
                let c: i64 = row.get(0)?;
                let b: i64 = row.get(1)?;
                Ok((c.max(0) as u64, b.max(0) as u64))
            })
            .ok()
        })
        .flatten()
        .unwrap_or((0, 0))
    }

    #[cfg(test)]
    pub(super) fn read_query_count(&self) -> usize {
        self.metrics.read_queries.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    fn overwrite_select_count(&self) -> usize {
        self.metrics.overwrite_selects.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    fn purge_chunk_count(&self) -> usize {
        self.metrics.purge_chunks.load(Ordering::Relaxed)
    }

    pub(super) fn clear_sync(&self) {
        let (tx, rx) = mpsc::sync_channel(1);
        if self.writer_tx.send(DiskWriteCmd::Clear(tx)).is_ok() {
            let _ = rx.recv();
        }
    }

    pub(super) fn shutdown(&self) {
        let handle = self.writer_handle.lock().ok().and_then(|mut g| g.take());
        if let Some(h) = handle {
            let _ = self.writer_tx.send(DiskWriteCmd::Shutdown);
            let _ = h.join();
        }
    }
}

impl Drop for DiskThumbCache {
    fn drop(&mut self) {
        self.shutdown();
    }
}

pub(super) fn cleanup_legacy_shard_files(thumbs_dir: &Path) {
    let Ok(entries) = fs::read_dir(thumbs_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if let Some(name) = path.file_name().and_then(|n| n.to_str())
            && name.starts_with("thumbs_cache.db")
        {
            continue;
        }
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_dir() {
            let _ = fs::remove_dir_all(&path);
        } else if ft.is_file() {
            let _ = fs::remove_file(&path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::AtomicU64;

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(label: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let id = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "azuramedia_test_diskcache_{label}_{}_{}",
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

    #[test]
    fn disk_thumb_cache_put_get_purge_and_clear() {
        let dir = TempDir::new("basic");
        let cache = DiskThumbCache::open(&dir.0, 2048).unwrap();

        cache.put_blocking(10, Arc::from(vec![1u8; 800]));
        cache.put_blocking(20, Arc::from(vec![2u8; 800]));

        // Esperar a la ventana de escritura por lotes (120 ms)
        std::thread::sleep(Duration::from_millis(220));

        let (bytes10, needs_touch) = cache.get_bytes(10).expect("key 10 cached");
        assert_eq!(bytes10.len(), 800);
        assert!(!needs_touch, "freshly written key should not need touch");
        assert_eq!(cache.stats(), (2, 1600));

        // Batch lookup con aciertos y clave inexistente
        let batch = cache.get_bytes_batch(&[10, 20, 999]);
        assert_eq!(batch.len(), 2);
        assert_eq!(batch.get(&10).unwrap().0.len(), 800);
        assert_eq!(batch.get(&20).unwrap().0.len(), 800);
        assert!(!batch.contains_key(&999));

        // Superar 2048 bytes -> la purga incremental debe desalojar la entrada más vieja
        cache.put_blocking(30, Arc::from(vec![3u8; 900]));
        std::thread::sleep(Duration::from_millis(240));
        let (cnt, total_b) = cache.stats();
        assert!(total_b <= 2048, "total bytes {total_b} should be <= 2048");
        assert!(cnt >= 1);

        cache.clear_sync();
        assert_eq!(cache.stats(), (0, 0));
        cache.shutdown();
    }

    #[test]
    fn insert_avoids_select_on_new_keys_and_updates_exact_size_on_overwrite() {
        let dir = TempDir::new("no_select_insert");
        let cache = DiskThumbCache::open(&dir.0, 64 * 1024).unwrap();

        // 10 claves nuevas -> 0 SELECTs previos
        for k in 1..=10u128 {
            cache.put_blocking(k, Arc::from(vec![k as u8; 500]));
        }
        std::thread::sleep(Duration::from_millis(240));
        assert_eq!(cache.stats(), (10, 5000));
        assert_eq!(
            cache.overwrite_select_count(),
            0,
            "claves nuevas deben insertarse con INSERT OR IGNORE sin SELECT previo"
        );

        // Sobrescribir clave 3 (crece 500 -> 1200) y clave 4 (encoge 500 -> 200)
        cache.put_blocking(3, Arc::from(vec![0xAA; 1200]));
        cache.put_blocking(4, Arc::from(vec![0xBB; 200]));
        std::thread::sleep(Duration::from_millis(240));

        assert_eq!(cache.overwrite_select_count(), 2);
        assert_eq!(cache.stats(), (10, 5000 - 500 + 1200 - 500 + 200));
        assert_eq!(cache.get_bytes(3).unwrap().0.len(), 1200);
        assert_eq!(cache.get_bytes(4).unwrap().0.len(), 200);

        cache.shutdown();
    }

    #[test]
    fn incremental_purge_evicts_in_bounded_chunks_until_target() {
        let dir = TempDir::new("incremental_purge");
        // Presupuesto 4000 B (target 90% = 3600 B), tandas acotadas de máx 4 filas / 2000 B con 15 ms de pausa
        let cache = DiskThumbCache::open_with_purge_limits(
            &dir.0,
            4000,
            PurgeLimits {
                max_rows: 4,
                max_bytes: 2000,
                yield_ms: 15,
            },
        )
        .unwrap();

        // Insertar 24 claves × 500 B = 12,000 B (necesita eliminar ~17 filas -> al menos 4–5 tandas acotadas)
        for k in 1..=24u128 {
            cache.put_blocking(k, Arc::from(vec![k as u8; 500]));
        }

        // Esperar a que las tandas incrementales completen suavemente
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let (_, total_b) = cache.stats();
            if total_b > 0 && total_b <= 3600 {
                break;
            }
            if Instant::now() >= deadline {
                panic!("la purga incremental no convergió a <= 3600 B (actual: {total_b})");
            }
            std::thread::sleep(Duration::from_millis(30));
        }

        let (cnt, total_b) = cache.stats();
        assert!(total_b <= 3600, "total_b={total_b} debe quedar <= target 3600");
        assert!(cnt >= 6 && cnt <= 8, "esperado 6..=8 filas restantes, actual {cnt}");
        assert!(
            cache.purge_chunk_count() >= 3,
            "la purga debe repartirse en múltiples tandas acotadas (ejecutadas: {})",
            cache.purge_chunk_count()
        );

        cache.shutdown();
    }
}
