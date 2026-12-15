use rusqlite::{Connection, OpenFlags, TransactionBehavior, params};
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};

use super::sync::rebuild_library_folder_nodes;
use super::{DbState, READ_POOL_SIZE, ReadPool};

const CURRENT_SCHEMA_VERSION: i32 = 5;

fn table_exists(conn: &Connection, table_name: &str) -> bool {
    conn.query_row(
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1 LIMIT 1",
        params![table_name],
        |_| Ok(()),
    )
    .is_ok()
}

fn column_exists(conn: &Connection, table_name: &str, col_name: &str) -> bool {
    let sql = format!("PRAGMA table_info({})", table_name);
    let Ok(mut stmt) = conn.prepare(&sql) else {
        return false;
    };
    let Ok(rows) = stmt.query_map([], |row| row.get::<_, String>(1)) else {
        return false;
    };
    rows.flatten()
        .any(|name| name.eq_ignore_ascii_case(col_name))
}

impl DbState {
    pub fn init(data_dir: &Path) -> Result<Arc<Self>, String> {
        if !data_dir.exists() {
            fs::create_dir_all(data_dir).map_err(|e| e.to_string())?;
        }

        let db_path = data_dir.join("azuramedia.db");
        let mut conn = Connection::open_with_flags(
            &db_path,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(|e| e.to_string())?;

        conn.execute_batch(
            "
            PRAGMA journal_mode = WAL;
            PRAGMA synchronous = NORMAL;
            PRAGMA foreign_keys = ON;
            PRAGMA temp_store = MEMORY;
            PRAGMA cache_size = -32000;
            PRAGMA mmap_size = 268435456;
            PRAGMA busy_timeout = 5000;
            ",
        )
        .map_err(|e| e.to_string())?;
        rusqlite::vtab::array::load_module(&conn).map_err(|e| e.to_string())?;

        let schema_version: i32 = conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap_or(0);

        if schema_version < CURRENT_SCHEMA_VERSION {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|e| e.to_string())?;

            let had_fts = table_exists(&tx, "media_items_fts");
            let had_folder_nodes = table_exists(&tx, "folder_nodes");
            let mut needs_folder_rebuild = !had_folder_nodes;

            tx.execute_batch(
                "
                CREATE TABLE IF NOT EXISTS libraries (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    name TEXT NOT NULL,
                    path TEXT NOT NULL UNIQUE,
                    created_at INTEGER NOT NULL
                );

                CREATE TABLE IF NOT EXISTS media_items (
                    path TEXT PRIMARY KEY,
                    library_id INTEGER NOT NULL,
                    name TEXT NOT NULL,
                    name_lower TEXT NOT NULL DEFAULT '',
                    relative_path TEXT NOT NULL,
                    parent_folder TEXT NOT NULL,
                    mime_type TEXT NOT NULL,
                    media_type TEXT NOT NULL,
                    size INTEGER NOT NULL,
                    last_modified INTEGER NOT NULL,
                    year_month TEXT NOT NULL DEFAULT '',
                    width INTEGER NOT NULL DEFAULT 0,
                    height INTEGER NOT NULL DEFAULT 0,
                    duration_ms INTEGER NOT NULL DEFAULT 0,
                    date_taken INTEGER NOT NULL DEFAULT 0,
                    FOREIGN KEY(library_id) REFERENCES libraries(id) ON DELETE CASCADE
                );

                CREATE VIRTUAL TABLE IF NOT EXISTS media_items_fts USING fts5(
                    name,
                    content='media_items',
                    content_rowid='rowid',
                    tokenize='trigram'
                );

                CREATE TRIGGER IF NOT EXISTS media_items_fts_ai AFTER INSERT ON media_items BEGIN
                    INSERT INTO media_items_fts(rowid, name) VALUES (new.rowid, new.name);
                END;

                CREATE TRIGGER IF NOT EXISTS media_items_fts_ad AFTER DELETE ON media_items BEGIN
                    INSERT INTO media_items_fts(media_items_fts, rowid, name) VALUES('delete', old.rowid, old.name);
                END;

                CREATE TRIGGER IF NOT EXISTS media_items_fts_au AFTER UPDATE OF name ON media_items WHEN old.name != new.name BEGIN
                    INSERT INTO media_items_fts(media_items_fts, rowid, name) VALUES('delete', old.rowid, old.name);
                    INSERT INTO media_items_fts(rowid, name) VALUES (new.rowid, new.name);
                END;

                CREATE TABLE IF NOT EXISTS folder_nodes (
                    path TEXT PRIMARY KEY,
                    parent_path TEXT NOT NULL,
                    name TEXT NOT NULL,
                    name_lower TEXT NOT NULL,
                    library_id INTEGER NOT NULL,
                    auto_cover_path TEXT NOT NULL DEFAULT '',
                    FOREIGN KEY(library_id) REFERENCES libraries(id) ON DELETE CASCADE
                );

                CREATE INDEX IF NOT EXISTS idx_folder_nodes_parent ON folder_nodes(parent_path, name COLLATE NOCASE);
                CREATE INDEX IF NOT EXISTS idx_folder_nodes_lib ON folder_nodes(library_id);
                CREATE INDEX IF NOT EXISTS idx_folder_nodes_name_lower ON folder_nodes(name_lower);

                CREATE TABLE IF NOT EXISTS favorites (
                    unique_path TEXT PRIMARY KEY,
                    created_at INTEGER NOT NULL
                );

                CREATE TABLE IF NOT EXISTS folder_covers (
                    folder_path TEXT PRIMARY KEY,
                    target_unique_path TEXT NOT NULL
                );

                CREATE INDEX IF NOT EXISTS idx_folder_covers_target
                    ON folder_covers(target_unique_path);

                CREATE TABLE IF NOT EXISTS app_settings (
                    key TEXT PRIMARY KEY,
                    value TEXT NOT NULL
                );
                ",
            )
            .map_err(|e| e.to_string())?;

            // Migración transparente ANTES de crear índices
            if !column_exists(&tx, "media_items", "width") {
                tx.execute(
                    "ALTER TABLE media_items ADD COLUMN width INTEGER NOT NULL DEFAULT 0",
                    [],
                )
                .map_err(|e| e.to_string())?;
            }
            if !column_exists(&tx, "media_items", "height") {
                tx.execute(
                    "ALTER TABLE media_items ADD COLUMN height INTEGER NOT NULL DEFAULT 0",
                    [],
                )
                .map_err(|e| e.to_string())?;
            }
            if !column_exists(&tx, "media_items", "duration_ms") {
                tx.execute(
                    "ALTER TABLE media_items ADD COLUMN duration_ms INTEGER NOT NULL DEFAULT 0",
                    [],
                )
                .map_err(|e| e.to_string())?;
            }
            if !column_exists(&tx, "media_items", "date_taken") {
                tx.execute(
                    "ALTER TABLE media_items ADD COLUMN date_taken INTEGER NOT NULL DEFAULT 0",
                    [],
                )
                .map_err(|e| e.to_string())?;
            }
            let added_name_lower = if !column_exists(&tx, "media_items", "name_lower") {
                tx.execute(
                    "ALTER TABLE media_items ADD COLUMN name_lower TEXT NOT NULL DEFAULT ''",
                    [],
                )
                .map_err(|e| e.to_string())?;
                true
            } else {
                false
            };
            if !column_exists(&tx, "folder_nodes", "auto_cover_path") {
                needs_folder_rebuild = true;
                tx.execute(
                    "ALTER TABLE folder_nodes ADD COLUMN auto_cover_path TEXT NOT NULL DEFAULT ''",
                    [],
                )
                .map_err(|e| e.to_string())?;
            }

            if added_name_lower || schema_version < 4 {
                let to_backfill: Vec<(i64, String)> = {
                    let mut stmt = tx
                        .prepare("SELECT rowid, name FROM media_items WHERE name_lower = '' AND name != ''")
                        .map_err(|e| e.to_string())?;
                    let rows = stmt
                        .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))
                        .map_err(|e| e.to_string())?;
                    rows.collect::<Result<Vec<_>, _>>()
                        .map_err(|e| e.to_string())?
                };
                if !to_backfill.is_empty() {
                    let mut upd = tx
                        .prepare("UPDATE media_items SET name_lower = ?1 WHERE rowid = ?2")
                        .map_err(|e| e.to_string())?;
                    for (rowid, name) in to_backfill {
                        upd.execute(params![name.to_lowercase(), rowid])
                            .map_err(|e| e.to_string())?;
                    }
                }
            }

            // Limpia índices redundantes/obsoletos y crea índices cubrientes v4
            tx.execute_batch(
                "
                DROP INDEX IF EXISTS idx_media_library;
                DROP INDEX IF EXISTS idx_media_parent;
                DROP INDEX IF EXISTS idx_media_mtime;
                DROP INDEX IF EXISTS idx_media_type;
                DROP INDEX IF EXISTS idx_media_name;
                DROP INDEX IF EXISTS idx_media_size;
                DROP INDEX IF EXISTS idx_media_mtime_path;
                DROP INDEX IF EXISTS idx_media_parent_name;
                DROP INDEX IF EXISTS idx_media_parent_mtime;
                DROP INDEX IF EXISTS idx_media_type_mtime;
                DROP INDEX IF EXISTS idx_media_mime_mtime;
                DROP INDEX IF EXISTS idx_media_dim_pending;
                DROP INDEX IF EXISTS idx_media_mtime_cover;
                DROP INDEX IF EXISTS idx_media_name_cover;
                DROP INDEX IF EXISTS idx_media_size_cover;
                DROP INDEX IF EXISTS idx_media_mime_name_cover;
                DROP INDEX IF EXISTS idx_media_parent_name_cover;
                DROP INDEX IF EXISTS idx_media_parent_mtime_cover;
                DROP INDEX IF EXISTS idx_media_type_mtime_cover;
                DROP INDEX IF EXISTS idx_media_mime_mtime_cover;
                DROP INDEX IF EXISTS idx_media_dim_pending_cover;

                DROP INDEX IF EXISTS idx_media_year_month;
                DROP INDEX IF EXISTS idx_media_name_v2;
                DROP INDEX IF EXISTS idx_media_size_v2;
                DROP INDEX IF EXISTS idx_media_type_mtime_v2;
                DROP INDEX IF EXISTS idx_media_mime_mtime_v2;
                DROP INDEX IF EXISTS idx_media_parent_mtime_v2;

                DROP INDEX IF EXISTS idx_media_lib_parent;
                CREATE INDEX IF NOT EXISTS idx_media_lib_parent_v5
                    ON media_items(library_id, parent_folder, name COLLATE NOCASE, path);
                CREATE INDEX IF NOT EXISTS idx_media_parent_type_mtime_v5
                    ON media_items(parent_folder, media_type, last_modified DESC);
                CREATE INDEX IF NOT EXISTS idx_media_timeline_v4
                    ON media_items(
                        year_month DESC,
                        (CASE WHEN date_taken > 0 THEN date_taken ELSE last_modified END) DESC,
                        width,
                        height,
                        date_taken,
                        last_modified
                    );
                CREATE INDEX IF NOT EXISTS idx_media_mtime_v2
                    ON media_items(last_modified DESC, width, height);
                CREATE INDEX IF NOT EXISTS idx_media_parent_name_v2
                    ON media_items(parent_folder, name COLLATE NOCASE, width, height);
                CREATE INDEX IF NOT EXISTS idx_media_name_v4
                    ON media_items(name COLLATE NOCASE, width, height);
                CREATE INDEX IF NOT EXISTS idx_media_size_v4
                    ON media_items(size, width, height);
                CREATE INDEX IF NOT EXISTS idx_media_type_mtime_v4
                    ON media_items(media_type, last_modified DESC, mime_type, width, height);
                CREATE INDEX IF NOT EXISTS idx_media_mime_mtime_v4
                    ON media_items(mime_type, last_modified DESC, width, height);
                CREATE INDEX IF NOT EXISTS idx_media_parent_mtime_v4
                    ON media_items(parent_folder, last_modified DESC, width, height);
                CREATE INDEX IF NOT EXISTS idx_media_probe_pending_v3
                    ON media_items(path, mime_type, media_type)
                    WHERE width = 0;
                ",
            )
            .map_err(|e| e.to_string())?;

            if !had_fts {
                tx.execute(
                    "INSERT INTO media_items_fts(media_items_fts) VALUES('rebuild')",
                    [],
                )
                .map_err(|e| e.to_string())?;
            }

            if needs_folder_rebuild {
                let lib_ids: Vec<i64> = {
                    let mut stmt = tx
                        .prepare("SELECT id FROM libraries")
                        .map_err(|e| e.to_string())?;
                    let rows = stmt
                        .query_map([], |r| r.get::<_, i64>(0))
                        .map_err(|e| e.to_string())?;
                    rows.collect::<Result<Vec<_>, _>>()
                        .map_err(|e| e.to_string())?
                };
                for lib_id in lib_ids {
                    rebuild_library_folder_nodes(&tx, lib_id)?;
                }
            }

            tx.execute_batch(&format!("PRAGMA user_version = {CURRENT_SCHEMA_VERSION};"))
                .map_err(|e| e.to_string())?;
            tx.commit().map_err(|e| e.to_string())?;

            let _ = conn.execute_batch("PRAGMA analysis_limit = 400; PRAGMA optimize;");
        }

        let read_pool = ReadPool::new(&db_path, READ_POOL_SIZE)?;

        Ok(Arc::new(Self {
            conn: Arc::new(Mutex::new(conn)),
            read_pool,
            sync_lock: Mutex::new(()),
        }))
    }
}
