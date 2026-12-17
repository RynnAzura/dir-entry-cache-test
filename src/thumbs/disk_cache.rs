use rusqlite::{Connection, OpenFlags, params, types::Value};
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use super::{lower_current_thread_priority, unix_now_secs};

const SCHEMA_VERSION: i32 = 2;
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
// Mapeo biyectivo `u128 <-> (slot: i64, key_tag: i64)` para `INTEGER PRIMARY KEY`
// sin índice auxiliar `sqlite_autoindex` ni asignaciones en heap en `rarray`.
// ---------------------------------------------------------------------------

#[inline]
fn splitmix64(mut x: u64) -> u64 {
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

#[inline]
fn encode_key(key: u128) -> (i64, i64) {
    let lo = key as u64;
    let hi = (key >> 64) as u64;
    let slot = (lo ^ splitmix64(hi)) as i64;
    let tag = hi as i64;
    (slot, tag)
}

#[inline]
fn decode_key(slot: i64, tag: i64) -> u128 {
    let hi = tag as u64;
    let lo = (slot as u64) ^ splitmix64(hi);
    (lo as u128) | ((hi as u128) << 64)
}

// ---------------------------------------------------------------------------
// Caché de disco embebida en SQLite WAL (esquema v2 dividido: `thumbs_meta` + `thumbs_data`)
// ---------------------------------------------------------------------------

enum DiskWriteCmd {
    Put {
        slot: i64,
        tag: i64,
        data: Arc<Vec<u8>>,
        now: i64,
    },
    Touch {
        slot: i64,
        tag: i64,
        now: i64,
    },
    Delete {
        slot: i64,
        tag: i64,
    },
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

        let current_ver: i32 = writer
            .query_row("PRAGMA user_version;", [], |r| r.get(0))
            .unwrap_or(0);

        if current_ver < SCHEMA_VERSION {
            let has_legacy_table: bool = writer
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'thumbs')",
                    [],
                    |r| r.get::<_, i64>(0),
                )
                .unwrap_or(0)
                != 0;
            if has_legacy_table {
                writer
                    .execute_batch(
                        "DROP TABLE IF EXISTS thumbs;
                         DROP INDEX IF EXISTS idx_thumbs_lru;
                         DROP INDEX IF EXISTS idx_thumbs_lru_v2;
                         PRAGMA journal_mode = DELETE;
                         PRAGMA page_size = 16384;
                         PRAGMA auto_vacuum = INCREMENTAL;
                         VACUUM;",
                    )
                    .map_err(|e| format!("Error migrando thumbs_cache.db a v2: {e}"))?;
            } else {
                writer
                    .execute_batch(
                        "PRAGMA page_size = 16384;
                         PRAGMA auto_vacuum = INCREMENTAL;",
                    )
                    .map_err(|e| format!("Error configurando thumbs_cache.db: {e}"))?;
            }
        }

        writer
            .execute_batch(&format!(
                "PRAGMA journal_mode = WAL;
                 PRAGMA synchronous = NORMAL;
                 PRAGMA temp_store = MEMORY;
                 PRAGMA cache_size = -8000;
                 PRAGMA busy_timeout = 5000;
                 CREATE TABLE IF NOT EXISTS thumbs_meta (
                     slot INTEGER PRIMARY KEY,
                     key_tag INTEGER NOT NULL,
                     size INTEGER NOT NULL,
                     last_access INTEGER NOT NULL
                 );
                 CREATE TABLE IF NOT EXISTS thumbs_data (
                     slot INTEGER PRIMARY KEY,
                     data BLOB NOT NULL
                 );
                 CREATE INDEX IF NOT EXISTS idx_thumbs_meta_lru ON thumbs_meta (last_access, size);
                 PRAGMA user_version = {SCHEMA_VERSION};"
            ))
            .map_err(|e| format!("Error inicializando thumbs_cache.db: {e}"))?;

        let initial_bytes: u64 = writer
            .query_row("SELECT COALESCE(SUM(size), 0) FROM thumbs_meta", [], |r| {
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
        puts: &mut Vec<(i64, i64, Arc<Vec<u8>>, i64)>,
        initial_approx: u64,
        touched_in_puts: &mut Vec<(i64, i64)>,
        #[cfg(test)] overwrite_selects: &AtomicUsize,
    ) -> u64 {
        let mut next_approx = initial_approx;
        let Ok(mut ins_meta) = tx.prepare_cached(
            "INSERT OR IGNORE INTO thumbs_meta (slot, key_tag, size, last_access) VALUES (?1, ?2, ?3, ?4)",
        ) else {
            puts.clear();
            return next_approx;
        };
        let Ok(mut put_data) = tx.prepare_cached(
            "INSERT OR REPLACE INTO thumbs_data (slot, data) VALUES (?1, ?2)",
        ) else {
            puts.clear();
            return next_approx;
        };

        let mut old_stmt: Option<rusqlite::CachedStatement<'_>> = None;
        let mut upd_meta: Option<rusqlite::CachedStatement<'_>> = None;

        for (slot, tag, data, now) in puts.drain(..) {
            let sz = data.len() as i64;
            match ins_meta.execute(params![slot, tag, sz, now]) {
                Ok(1) => {
                    // Caso común (clave nueva): 0 SELECTs previos.
                    if put_data.execute(params![slot, data.as_slice()]).is_ok() {
                        next_approx = next_approx.saturating_add(sz as u64);
                        touched_in_puts.push((slot, now));
                    }
                }
                Ok(_) => {
                    // Caso poco frecuente (sobrescritura): consultar tamaño previo y actualizar en sitio.
                    if old_stmt.is_none() {
                        old_stmt = tx
                            .prepare_cached("SELECT size FROM thumbs_meta WHERE slot = ?1")
                            .ok();
                    }
                    if upd_meta.is_none() {
                        upd_meta = tx
                            .prepare_cached(
                                "UPDATE thumbs_meta SET key_tag = ?2, size = ?3, last_access = ?4 WHERE slot = ?1",
                            )
                            .ok();
                    }
                    #[cfg(test)]
                    overwrite_selects.fetch_add(1, Ordering::Relaxed);
                    let old_sz = old_stmt
                        .as_mut()
                        .and_then(|s| s.query_row(params![slot], |r| r.get::<_, i64>(0)).ok())
                        .unwrap_or(0)
                        .max(0) as u64;
                    if let Some(upd) = upd_meta.as_mut()
                        && upd.execute(params![slot, tag, sz, now]).is_ok()
                        && put_data.execute(params![slot, data.as_slice()]).is_ok()
                    {
                        next_approx = next_approx
                            .saturating_sub(old_sz)
                            .saturating_add(sz as u64);
                        touched_in_puts.push((slot, now));
                    }
                }
                Err(_) => {}
            }
        }
        next_approx
    }

    /// Ejecuta una única tanda acotada de purga LRU (`<= max_rows` filas y `<= max_bytes` bytes)
    /// leyendo solo el índice cubriente `idx_thumbs_meta_lru (last_access, size)` sin tocar BLOBs
    /// hasta el `DELETE` final, seguido de `incremental_vacuum` suave y checkpoint WAL pasivo.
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
            .prepare_cached("SELECT slot, size FROM thumbs_meta ORDER BY last_access ASC LIMIT ?1")
            && let Ok(mut rows) = stmt.query(params![row_limit])
        {
            while let Ok(Some(row)) = rows.next() {
                let slot: i64 = row.get(0).unwrap_or(0);
                let sz = row.get::<_, i64>(1).unwrap_or(0).max(0) as u64;
                victims.push(slot);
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
                .query_row("SELECT COALESCE(SUM(size), 0) FROM thumbs_meta", [], |r| {
                    r.get::<_, i64>(0)
                })
                .unwrap_or(0)
                .max(0) as u64;
            return (exact, 0, true);
        }

        let deleted = victims.len();
        let mut committed = false;
        if let Ok(tx) = conn.transaction() {
            if let (Ok(mut del_meta), Ok(mut del_data)) = (
                tx.prepare_cached("DELETE FROM thumbs_meta WHERE slot = ?1"),
                tx.prepare_cached("DELETE FROM thumbs_data WHERE slot = ?1"),
            ) {
                for slot in victims {
                    let _ = del_meta.execute(params![slot]);
                    let _ = del_data.execute(params![slot]);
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
        let mut puts: Vec<(i64, i64, Arc<Vec<u8>>, i64)> = Vec::with_capacity(128);
        let mut touches: HashMap<i64, (i64, i64)> = HashMap::with_capacity(128);
        let mut deletes: Vec<(i64, i64)> = Vec::new();
        let mut recent_touches: HashMap<i64, i64> = HashMap::with_capacity(1024);
        let mut purge_target: Option<u64> = (approx_bytes > max_bytes)
            .then(|| ((max_bytes as f64) * PURGE_TARGET_RATIO) as u64);

        let record_touch = |slot: i64,
                            tag: i64,
                            now: i64,
                            batch: &mut HashMap<i64, (i64, i64)>,
                            recent: &mut HashMap<i64, i64>| {
            if recent
                .get(&slot)
                .is_some_and(|&prev| now.saturating_sub(prev) < TOUCH_COOLDOWN_SECS)
            {
                return;
            }
            if recent.len() >= MAX_RECENT_TOUCH_CACHE {
                recent.clear();
            }
            recent.insert(slot, now);
            batch.insert(slot, (tag, now));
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
                DiskWriteCmd::Put {
                    slot,
                    tag,
                    data,
                    now,
                } => puts.push((slot, tag, data, now)),
                DiskWriteCmd::Touch { slot, tag, now } => {
                    record_touch(slot, tag, now, &mut touches, &mut recent_touches);
                }
                DiskWriteCmd::Delete { slot, tag } => deletes.push((slot, tag)),
                DiskWriteCmd::Clear(reply) => pending_clear = Some(reply),
                DiskWriteCmd::Shutdown => break,
            }

            if pending_clear.is_none() {
                let deadline = Instant::now() + Duration::from_millis(120);
                while puts.len() < 128 && touches.len() < 256 && deletes.len() < 64 {
                    let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                        break;
                    };
                    match rx.recv_timeout(rem) {
                        Ok(DiskWriteCmd::Put {
                            slot,
                            tag,
                            data,
                            now,
                        }) => puts.push((slot, tag, data, now)),
                        Ok(DiskWriteCmd::Touch { slot, tag, now }) => {
                            record_touch(slot, tag, now, &mut touches, &mut recent_touches);
                        }
                        Ok(DiskWriteCmd::Delete { slot, tag }) => deletes.push((slot, tag)),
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
                        "DELETE FROM thumbs_data;
                         DELETE FROM thumbs_meta;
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
                    let mut touched_in_puts: Vec<(i64, i64)> = Vec::new();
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
                        if let (Ok(mut del_meta), Ok(mut del_data)) = (
                            tx.prepare_cached(
                                "DELETE FROM thumbs_meta WHERE slot = ?1 AND key_tag = ?2 RETURNING size",
                            ),
                            tx.prepare_cached("DELETE FROM thumbs_data WHERE slot = ?1"),
                        ) {
                            for (slot, tag) in deletes.drain(..) {
                                if let Ok(old_sz) =
                                    del_meta.query_row(params![slot, tag], |r| r.get::<_, i64>(0))
                                {
                                    let _ = del_data.execute(params![slot]);
                                    next_approx =
                                        next_approx.saturating_sub(old_sz.max(0) as u64);
                                    recent_touches.remove(&slot);
                                }
                            }
                        } else {
                            deletes.clear();
                        }
                    }

                    if !touches.is_empty() {
                        if let Ok(mut stmt) = tx.prepare_cached(
                            "UPDATE thumbs_meta SET last_access = ?1 WHERE slot = ?2 AND key_tag = ?3",
                        ) {
                            for (slot, (tag, now)) in touches.drain() {
                                let _ = stmt.execute(params![now, slot, tag]);
                            }
                        } else {
                            touches.clear();
                        }
                    }

                    if tx.commit().is_ok() {
                        approx_bytes = next_approx;
                        for (slot, now) in touched_in_puts {
                            if recent_touches.len() >= MAX_RECENT_TOUCH_CACHE {
                                recent_touches.clear();
                            }
                            recent_touches.insert(slot, now);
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
        let (slot, tag) = encode_key(key);
        let now = unix_now_secs();
        self.with_reader(|conn| {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT d.data, m.last_access
                     FROM thumbs_meta m
                     JOIN thumbs_data d ON d.slot = m.slot
                     WHERE m.slot = ?1 AND m.key_tag = ?2",
                )
                .ok()?;
            stmt.query_row(params![slot, tag], |row| {
                let data: Vec<u8> = row.get(0)?;
                let last_access: i64 = row.get(1)?;
                Ok((data, now.saturating_sub(last_access) >= TOUCH_COOLDOWN_SECS))
            })
            .ok()
        })?
    }

    /// Consulta en bloque hasta cientos de miniaturas en una sola lectura SQLite usando `rarray`
    /// con enteros `i64` (cero asignaciones en heap por clave y búsqueda directa por `INTEGER PRIMARY KEY`).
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
            let slot_vals = Rc::new(
                chunk
                    .iter()
                    .map(|&k| Value::Integer(encode_key(k).0))
                    .collect::<Vec<Value>>(),
            );
            let _ = self.with_reader(|conn| {
                let Ok(mut stmt) = conn.prepare_cached(
                    "SELECT m.slot, m.key_tag, d.data, m.last_access
                     FROM thumbs_meta m
                     JOIN thumbs_data d ON d.slot = m.slot
                     WHERE m.slot IN rarray(?1)",
                ) else {
                    return;
                };
                let Ok(rows) = stmt.query_map(params![slot_vals], |row| {
                    let slot: i64 = row.get(0)?;
                    let tag: i64 = row.get(1)?;
                    let data: Vec<u8> = row.get(2)?;
                    let last_access: i64 = row.get(3)?;
                    Ok((slot, tag, data, last_access))
                }) else {
                    return;
                };
                for (slot, tag, data, last_access) in rows.flatten() {
                    let k = decode_key(slot, tag);
                    let needs_touch = now.saturating_sub(last_access) >= TOUCH_COOLDOWN_SECS;
                    out.insert(k, (data, needs_touch));
                }
            });
        }
        out
    }

    /// Envía la miniatura codificada (`Arc<Vec<u8>>`, sin copia extra respecto a L1.5) al escritor SQLite
    /// aplicando backpressure limpio desde los hilos dedicados de baja prioridad del encoder JPEG.
    pub(super) fn put_blocking(&self, key: u128, data: Arc<Vec<u8>>) {
        let (slot, tag) = encode_key(key);
        let _ = self.writer_tx.send(DiskWriteCmd::Put {
            slot,
            tag,
            data,
            now: unix_now_secs(),
        });
    }

    pub(super) fn touch_async(&self, key: u128) {
        let (slot, tag) = encode_key(key);
        let _ = self.writer_tx.try_send(DiskWriteCmd::Touch {
            slot,
            tag,
            now: unix_now_secs(),
        });
    }

    pub(super) fn delete_async(&self, key: u128) {
        let (slot, tag) = encode_key(key);
        let _ = self.writer_tx.try_send(DiskWriteCmd::Delete { slot, tag });
    }

    pub(super) fn stats(&self) -> (u64, u64) {
        self.with_reader(|conn| {
            let mut stmt = conn
                .prepare_cached("SELECT COUNT(*), COALESCE(SUM(size), 0) FROM thumbs_meta")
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
    fn key_encoding_is_bijective_for_full_u128_range() {
        let samples = [
            0u128,
            1,
            u64::MAX as u128,
            (u64::MAX as u128) + 1,
            u128::MAX,
            0x0123_4567_89ab_cdef_fedc_ba98_7654_3210u128,
            0xdead_beef_cafe_babe_1234_5678_9abc_def0u128,
        ];
        for &k in &samples {
            let (slot, tag) = encode_key(k);
            assert_eq!(decode_key(slot, tag), k);
        }
    }

    #[test]
    fn disk_thumb_cache_put_get_purge_and_clear() {
        let dir = TempDir::new("basic");
        let cache = DiskThumbCache::open(&dir.0, 2048).unwrap();

        cache.put_blocking(10, Arc::new(vec![1u8; 800]));
        cache.put_blocking(20, Arc::new(vec![2u8; 800]));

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
        cache.put_blocking(30, Arc::new(vec![3u8; 900]));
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
            cache.put_blocking(k, Arc::new(vec![k as u8; 500]));
        }
        std::thread::sleep(Duration::from_millis(240));
        assert_eq!(cache.stats(), (10, 5000));
        assert_eq!(
            cache.overwrite_select_count(),
            0,
            "claves nuevas deben insertarse con INSERT OR IGNORE sin SELECT previo"
        );

        // Sobrescribir clave 3 (crece 500 -> 1200) y clave 4 (encoge 500 -> 200)
        cache.put_blocking(3, Arc::new(vec![0xAA; 1200]));
        cache.put_blocking(4, Arc::new(vec![0xBB; 200]));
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
            cache.put_blocking(k, Arc::new(vec![k as u8; 500]));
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
        assert!(
            total_b <= 3600,
            "total_b={total_b} debe quedar <= target 3600"
        );
        assert!(
            (6..=8).contains(&cnt),
            "esperado 6..=8 filas restantes, actual {cnt}"
        );
        assert!(
            cache.purge_chunk_count() >= 3,
            "la purga debe repartirse en múltiples tandas acotadas (ejecutadas: {})",
            cache.purge_chunk_count()
        );

        cache.shutdown();
    }

    #[test]
    fn migrates_legacy_v1_table_cleanly_to_v2_split_schema() {
        let dir = TempDir::new("migrate_v1");
        let db_path = dir.0.join("thumbs_cache.db");

        // Crear una base de datos con el esquema v1 antiguo (`thumbs`)
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "PRAGMA journal_mode = WAL;
                 CREATE TABLE thumbs (
                     key BLOB PRIMARY KEY NOT NULL,
                     data BLOB NOT NULL,
                     size INTEGER NOT NULL,
                     last_access INTEGER NOT NULL
                 );
                 CREATE INDEX idx_thumbs_lru_v2 ON thumbs (last_access, size);
                 INSERT INTO thumbs (key, data, size, last_access)
                 VALUES (X'0102030405060708090A0B0C0D0E0F10', X'AABBCC', 3, 1000);",
            )
            .unwrap();
        }

        let cache = DiskThumbCache::open(&dir.0, 64 * 1024).unwrap();
        assert_eq!(cache.stats(), (0, 0));

        let k = 0x1234_5678_9abc_def0_0fed_cba9_8765_4321u128;
        cache.put_blocking(k, Arc::new(vec![0x5A; 300]));
        std::thread::sleep(Duration::from_millis(220));

        assert_eq!(cache.stats(), (1, 300));
        assert_eq!(cache.get_bytes(k).unwrap().0.len(), 300);

        cache.shutdown();

        // Verificar que la tabla vieja desapareció y `user_version == 2`
        let conn = Connection::open(&db_path).unwrap();
        let ver: i32 = conn
            .query_row("PRAGMA user_version;", [], |r| r.get(0))
            .unwrap();
        let legacy_exists: i64 = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'thumbs')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(ver, SCHEMA_VERSION);
        assert_eq!(legacy_exists, 0);
    }
}
