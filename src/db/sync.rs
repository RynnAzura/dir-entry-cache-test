use crate::path_utils::{eq_path_ignore_case, normalize_dir_path, paths_same_dir, strip_root_prefix};
use crate::scanner::{
    MediaEntry, ProbedMediaEntry, build_media_entry, has_ignored_dir_in_rel, scan_library_stream,
    scan_subtree_files,
};
use rusqlite::{Connection, TransactionBehavior, params};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use super::queries::read_app_meta;
use super::{AppMeta, DbState, now_millis};

const SYNC_STAGE_CHUNK_SIZE: usize = 2048;

struct FolderNodeRecord {
    parent_path: String,
    name: String,
    name_lower: String,
    auto_cover_path: String,
}

pub(super) fn rebuild_library_folder_nodes(
    conn: &Connection,
    library_id: i64,
) -> Result<(), String> {
    let mut nodes: HashMap<String, FolderNodeRecord> = HashMap::new();
    {
        // SQLite garantiza que `path` pertenece a la fila que alcanza MIN(name COLLATE NOCASE).
        let mut stmt = conn
            .prepare_cached(
                "SELECT parent_folder, path, MIN(name COLLATE NOCASE)
                 FROM media_items
                 WHERE library_id = ?1
                 GROUP BY parent_folder
                 ORDER BY parent_folder ASC",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(params![library_id], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|e| e.to_string())?;

        for r in rows {
            let (pf, cover_path) = r.map_err(|e| e.to_string())?;
            let mut parts = pf.split('/');
            let Some(root_part) = parts.next() else {
                continue;
            };
            let mut parent = root_part.to_string();
            for seg in parts {
                if seg.is_empty() {
                    continue;
                }
                let next_path = format!("{parent}/{seg}");
                let is_leaf = next_path == pf;
                match nodes.get_mut(&next_path) {
                    Some(existing) => {
                        if is_leaf || existing.auto_cover_path.is_empty() {
                            existing.auto_cover_path = cover_path.clone();
                        }
                    }
                    None => {
                        nodes.insert(
                            next_path.clone(),
                            FolderNodeRecord {
                                parent_path: parent,
                                name: seg.to_string(),
                                name_lower: seg.to_lowercase(),
                                auto_cover_path: cover_path.clone(),
                            },
                        );
                    }
                }
                parent = next_path;
            }
        }
    }

    conn.execute(
        "DELETE FROM folder_nodes WHERE library_id = ?1",
        params![library_id],
    )
    .map_err(|e| e.to_string())?;

    if !nodes.is_empty() {
        let mut ins = conn
            .prepare_cached(
                "INSERT INTO folder_nodes (path, parent_path, name, name_lower, library_id, auto_cover_path)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )
            .map_err(|e| e.to_string())?;
        for (path, node) in nodes {
            ins.execute(params![
                path,
                node.parent_path,
                node.name,
                node.name_lower,
                library_id,
                node.auto_cover_path
            ])
            .map_err(|e| e.to_string())?;
        }
    }

    Ok(())
}

/// Actualización incremental O(profundidad) de `folder_nodes` cuando se inserta o actualiza
/// un archivo individual desde el watcher, evitando reconstruir todo el árbol de la biblioteca.
fn ensure_folder_nodes_for_file(
    tx: &Connection,
    library_id: i64,
    parent_folder: &str,
    file_path: &str,
) -> Result<(), String> {
    let mut parts = parent_folder.split('/');
    let Some(root_part) = parts.next() else {
        return Ok(());
    };
    let mut ins = tx
        .prepare_cached(
            "INSERT OR IGNORE INTO folder_nodes (path, parent_path, name, name_lower, library_id, auto_cover_path)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        )
        .map_err(|e| e.to_string())?;
    let mut upd_empty = tx
        .prepare_cached(
            "UPDATE folder_nodes SET auto_cover_path = ?2 WHERE path = ?1 AND auto_cover_path = ''",
        )
        .map_err(|e| e.to_string())?;

    let mut parent = root_part.to_string();
    for seg in parts {
        if seg.is_empty() {
            continue;
        }
        let next_path = format!("{parent}/{seg}");
        ins.execute(params![
            next_path,
            parent,
            seg,
            seg.to_lowercase(),
            library_id,
            file_path
        ])
        .map_err(|e| e.to_string())?;
        if next_path == parent_folder {
            upd_empty
                .execute(params![next_path, file_path])
                .map_err(|e| e.to_string())?;
        }
        parent = next_path;
    }
    Ok(())
}

/// Limpia favoritos y portadas de carpeta que apunten a archivos o carpetas eliminados.
fn cleanup_orphaned_refs(tx: &Connection) -> Result<(), String> {
    tx.execute(
        "DELETE FROM favorites
         WHERE NOT EXISTS (SELECT 1 FROM media_items m WHERE m.path = favorites.unique_path)",
        [],
    )
    .map_err(|e| e.to_string())?;
    tx.execute(
        "DELETE FROM folder_covers
         WHERE NOT EXISTS (SELECT 1 FROM media_items m WHERE m.path = folder_covers.target_unique_path)
            OR (
                folder_path NOT IN (SELECT 'lib:' || id FROM libraries)
                AND NOT EXISTS (SELECT 1 FROM folder_nodes fn WHERE fn.path = folder_covers.folder_path)
            )",
        [],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

fn reset_sync_stage(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "
        CREATE TEMP TABLE IF NOT EXISTS _sync_stage (
            path TEXT PRIMARY KEY,
            library_id INTEGER NOT NULL,
            name TEXT NOT NULL,
            name_lower TEXT NOT NULL,
            relative_path TEXT NOT NULL,
            parent_folder TEXT NOT NULL,
            mime_type TEXT NOT NULL,
            media_type TEXT NOT NULL,
            size INTEGER NOT NULL,
            last_modified INTEGER NOT NULL,
            width INTEGER NOT NULL,
            height INTEGER NOT NULL,
            duration_ms INTEGER NOT NULL
        );
        DELETE FROM _sync_stage;
        ",
    )
    .map_err(|e| e.to_string())
}

fn append_sync_stage_entries(tx: &Connection, entries: &[MediaEntry]) -> Result<(), String> {
    if entries.is_empty() {
        return Ok(());
    }
    let mut stage_stmt = tx
        .prepare_cached(
            "INSERT OR REPLACE INTO _sync_stage
             (path, library_id, name, name_lower, relative_path, parent_folder, mime_type, media_type, size, last_modified, width, height, duration_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
        )
        .map_err(|e| e.to_string())?;

    for item in entries {
        let name_lower = item.name.to_lowercase();
        stage_stmt
            .execute(params![
                item.path,
                item.library_id,
                item.name,
                name_lower,
                item.relative_path,
                item.parent_folder,
                item.mime_type,
                item.media_type,
                item.size as i64,
                item.last_modified as i64,
                item.width,
                item.height,
                item.duration_ms
            ])
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn populate_sync_stage(tx: &Connection, entries: &[MediaEntry]) -> Result<(), String> {
    reset_sync_stage(tx)?;
    append_sync_stage_entries(tx, entries)
}

fn upsert_from_sync_stage(tx: &Connection) -> Result<usize, String> {
    let upserted = tx
        .execute(
            "INSERT INTO media_items
                (path, library_id, name, name_lower, relative_path, parent_folder, mime_type, media_type, size, last_modified, year_month, width, height, duration_ms)
             SELECT
                s.path, s.library_id, s.name, s.name_lower, s.relative_path, s.parent_folder, s.mime_type, s.media_type, s.size, s.last_modified,
                COALESCE(strftime('%Y-%m', s.last_modified / 1000, 'unixepoch', 'localtime'), '1970-01'),
                s.width, s.height, s.duration_ms
             FROM _sync_stage s
             LEFT JOIN media_items m ON m.path = s.path
             WHERE m.path IS NULL
                OR m.library_id != s.library_id
                OR m.size != s.size
                OR m.last_modified != s.last_modified
                OR m.parent_folder != s.parent_folder
                OR m.name != s.name
                OR m.name_lower != s.name_lower
                OR m.relative_path != s.relative_path
                OR m.mime_type != s.mime_type
                OR m.media_type != s.media_type
             ON CONFLICT(path) DO UPDATE SET
                library_id = excluded.library_id,
                name = excluded.name,
                name_lower = excluded.name_lower,
                relative_path = excluded.relative_path,
                parent_folder = excluded.parent_folder,
                mime_type = excluded.mime_type,
                media_type = excluded.media_type,
                size = excluded.size,
                last_modified = excluded.last_modified,
                year_month = CASE
                    WHEN media_items.size = excluded.size AND media_items.last_modified = excluded.last_modified AND media_items.date_taken > 0
                    THEN media_items.year_month
                    ELSE excluded.year_month
                END,
                date_taken = CASE
                    WHEN media_items.size = excluded.size AND media_items.last_modified = excluded.last_modified
                    THEN media_items.date_taken
                    ELSE 0
                END,
                width = CASE
                    WHEN media_items.size = excluded.size AND media_items.last_modified = excluded.last_modified AND media_items.width != 0
                    THEN media_items.width
                    ELSE excluded.width
                END,
                height = CASE
                    WHEN media_items.size = excluded.size AND media_items.last_modified = excluded.last_modified AND media_items.height != 0
                    THEN media_items.height
                    ELSE excluded.height
                END,
                duration_ms = CASE
                    WHEN media_items.size = excluded.size AND media_items.last_modified = excluded.last_modified AND media_items.duration_ms != 0
                    THEN media_items.duration_ms
                    ELSE excluded.duration_ms
                END",
            [],
        )
        .map_err(|e| e.to_string())?;

    tx.execute("DELETE FROM _sync_stage", [])
        .map_err(|e| e.to_string())?;

    Ok(upserted)
}

fn finalize_library_sync_from_stage(
    conn: &mut Connection,
    library_id: i64,
) -> Result<bool, String> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| e.to_string())?;

    let deleted = tx
        .execute(
            "DELETE FROM media_items
             WHERE library_id = ?1
               AND NOT EXISTS (SELECT 1 FROM _sync_stage s WHERE s.path = media_items.path)",
            params![library_id],
        )
        .map_err(|e| e.to_string())?;

    let upserted = upsert_from_sync_stage(&tx)?;

    let changed = deleted > 0 || upserted > 0;
    if changed {
        rebuild_library_folder_nodes(&tx, library_id)?;
        if deleted > 0 {
            cleanup_orphaned_refs(&tx)?;
        }
    }

    tx.commit().map_err(|e| e.to_string())?;
    if changed {
        let _ = conn.execute_batch("PRAGMA analysis_limit = 400; PRAGMA optimize;");
    }
    Ok(changed)
}

enum PathSyncOp {
    UpsertFile(ProbedMediaEntry),
    SyncSubtree {
        library_id: i64,
        folder_key: String,
        entries: Vec<MediaEntry>,
    },
    DeletePath {
        library_id: i64,
        exact_path: String,
        folder_key: Option<String>,
    },
}

impl DbState {
    /// Escanea la biblioteca en streaming por lotes acotados (manteniendo la RAM estable
    /// y liberando el mutex de escritura entre chunks para no bloquear favoritos/ajustes).
    /// Requiere que el invocador mantenga `self.sync_lock`.
    fn sync_library_streaming(&self, library_id: i64, root_path: &str) -> Result<bool, String> {
        {
            let conn = self.conn.lock().map_err(|e| e.to_string())?;
            reset_sync_stage(&conn)?;
        }

        let mut chunk: Vec<MediaEntry> = Vec::with_capacity(SYNC_STAGE_CHUNK_SIZE);
        let flush_chunk = |buf: &mut Vec<MediaEntry>| -> Result<(), String> {
            if buf.is_empty() {
                return Ok(());
            }
            let mut conn = self.conn.lock().map_err(|e| e.to_string())?;
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|e| e.to_string())?;
            append_sync_stage_entries(&tx, buf)?;
            tx.commit().map_err(|e| e.to_string())?;
            buf.clear();
            Ok(())
        };

        let scan_res = scan_library_stream(library_id, root_path, |batch| {
            chunk.extend(batch);
            if chunk.len() >= SYNC_STAGE_CHUNK_SIZE {
                flush_chunk(&mut chunk)?;
            }
            Ok(())
        });

        if let Err(err) = scan_res {
            if let Ok(conn) = self.conn.lock() {
                let _ = conn.execute("DELETE FROM _sync_stage", []);
            }
            return Err(err);
        }

        if let Err(err) = flush_chunk(&mut chunk) {
            if let Ok(conn) = self.conn.lock() {
                let _ = conn.execute("DELETE FROM _sync_stage", []);
            }
            return Err(err);
        }

        let mut conn = self.conn.lock().map_err(|e| e.to_string())?;
        finalize_library_sync_from_stage(&mut conn, library_id)
    }

    pub fn add_library(&self, path: &str) -> Result<AppMeta, String> {
        let _sync_guard = self.sync_lock.lock().map_err(|e| e.to_string())?;
        let (clean_path, name) = normalize_dir_path(path)?;

        let library_id = {
            let conn = self.conn.lock().map_err(|e| e.to_string())?;
            let existing_id: Option<i64> = {
                let mut stmt = conn
                    .prepare_cached("SELECT id, path FROM libraries")
                    .map_err(|e| e.to_string())?;
                let rows = stmt
                    .query_map([], |row| {
                        Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
                    })
                    .map_err(|e| e.to_string())?;
                let mut found = None;
                let clean_p = Path::new(&clean_path);
                for r in rows {
                    let (id, existing_path) = r.map_err(|e| e.to_string())?;
                    let existing_p = Path::new(&existing_path);
                    if paths_same_dir(existing_p, clean_p) {
                        found = Some(id);
                        break;
                    }
                    if strip_root_prefix(clean_p, existing_p).is_some() {
                        return Err(format!(
                            "Esta carpeta ya está incluida dentro de la biblioteca \"{existing_path}\"."
                        ));
                    }
                    if strip_root_prefix(existing_p, clean_p).is_some() {
                        return Err(format!(
                            "Esta carpeta contiene la biblioteca existente \"{existing_path}\". Quítala primero para evitar duplicados."
                        ));
                    }
                }
                found
            };

            if let Some(id) = existing_id {
                id
            } else {
                conn.execute(
                    "INSERT INTO libraries (name, path, created_at) VALUES (?1, ?2, ?3)",
                    params![name, clean_path, now_millis()],
                )
                .map_err(|e| e.to_string())?;
                conn.last_insert_rowid()
            }
        };

        self.sync_library_streaming(library_id, &clean_path)?;

        let conn = self.conn.lock().map_err(|e| e.to_string())?;
        read_app_meta(&conn)
    }

    pub fn remove_library(&self, library_id: i64) -> Result<AppMeta, String> {
        let _sync_guard = self.sync_lock.lock().map_err(|e| e.to_string())?;
        let mut conn = self.conn.lock().map_err(|e| e.to_string())?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        let lib_key = format!("lib:{library_id}");
        let prefix_start = format!("{lib_key}/");
        let prefix_end = format!("{lib_key}0");
        tx.execute(
            "DELETE FROM favorites WHERE unique_path IN (SELECT path FROM media_items WHERE library_id = ?1)",
            params![library_id],
        )
        .map_err(|e| e.to_string())?;
        tx.execute(
            "DELETE FROM folder_covers
             WHERE folder_path = ?1
                OR (folder_path >= ?2 AND folder_path < ?3)
                OR target_unique_path IN (SELECT path FROM media_items WHERE library_id = ?4)",
            params![lib_key, prefix_start, prefix_end, library_id],
        )
        .map_err(|e| e.to_string())?;
        tx.execute("DELETE FROM libraries WHERE id = ?1", params![library_id])
            .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;
        read_app_meta(&conn)
    }

    pub fn sync_all_libraries(&self) -> Result<(bool, Option<AppMeta>), String> {
        let _sync_guard = self.sync_lock.lock().map_err(|e| e.to_string())?;
        let libs: Vec<(i64, String)> = {
            let conn = self.read_pool.acquire()?;
            let mut stmt = conn
                .prepare_cached("SELECT id, path FROM libraries")
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map([], |row| {
                    Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
                })
                .map_err(|e| e.to_string())?;
            rows.collect::<Result<Vec<_>, _>>()
                .map_err(|e| e.to_string())?
        };

        let mut any_changed = false;
        for (lib_id, lib_path) in &libs {
            // Protege bibliotecas en discos externos desconectados: si la raíz no existe
            // temporalmente, no borra el índice ni sus favoritos.
            if !Path::new(lib_path).is_dir() {
                continue;
            }
            if self.sync_library_streaming(*lib_id, lib_path)? {
                any_changed = true;
            }
        }

        if any_changed {
            let conn = self.conn.lock().map_err(|e| e.to_string())?;
            Ok((true, Some(read_app_meta(&conn)?)))
        } else {
            Ok((false, None))
        }
    }

    /// Sincroniza un renombrado explícito `old_path -> new_path` evitando duplicados fantasma
    /// en Windows NTFS cuando el cambio es solo de mayúsculas/minúsculas (`a.jpg` → `A.jpg`).
    pub fn apply_renamed_path(
        &self,
        old_path: &str,
        new_path: &str,
    ) -> Result<(bool, Option<AppMeta>), String> {
        if old_path == new_path {
            return Ok((false, None));
        }
        self.sync_changed_paths_inner(vec![new_path.to_string()], vec![old_path.to_string()])
    }

    pub fn sync_changed_paths(
        &self,
        paths: Vec<String>,
    ) -> Result<(bool, Option<AppMeta>), String> {
        self.sync_changed_paths_inner(paths, Vec::new())
    }

    fn sync_changed_paths_inner(
        &self,
        paths: Vec<String>,
        force_delete_paths: Vec<String>,
    ) -> Result<(bool, Option<AppMeta>), String> {
        if paths.is_empty() && force_delete_paths.is_empty() {
            return Ok((false, None));
        }
        let _sync_guard = self.sync_lock.lock().map_err(|e| e.to_string())?;

        let mut libs: Vec<(i64, PathBuf)> = {
            let conn = self.read_pool.acquire()?;
            let mut stmt = conn
                .prepare_cached("SELECT id, path FROM libraries")
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map([], |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        PathBuf::from(row.get::<_, String>(1)?),
                    ))
                })
                .map_err(|e| e.to_string())?;
            rows.collect::<Result<Vec<_>, _>>()
                .map_err(|e| e.to_string())?
        };
        libs.sort_by_key(|a| std::cmp::Reverse(a.1.as_os_str().len()));

        let mut seen_delete = HashSet::new();
        let mut ops: Vec<PathSyncOp> = Vec::new();

        for old_raw in force_delete_paths {
            if !seen_delete.insert(old_raw.clone()) {
                continue;
            }
            let target = Path::new(&old_raw);
            let Some((lib_id, _root, rel)) = libs.iter().find_map(|(id, r)| {
                strip_root_prefix(target, r).map(|rel| (*id, r.as_path(), rel))
            }) else {
                continue;
            };
            let rel_str = rel.to_string_lossy().replace('\\', "/");
            let fk = if rel.as_os_str().is_empty() {
                None
            } else {
                Some(format!("lib:{}/{}", lib_id, rel_str))
            };
            ops.push(PathSyncOp::DeletePath {
                library_id: lib_id,
                exact_path: old_raw,
                folder_key: fk,
            });
        }

        let mut seen = HashSet::new();
        for raw in paths {
            if !seen.insert(raw.clone()) {
                continue;
            }
            let target = Path::new(&raw);
            let Some((lib_id, root, rel)) = libs.iter().find_map(|(id, r)| {
                strip_root_prefix(target, r).map(|rel| (*id, r.as_path(), rel))
            }) else {
                continue;
            };

            let rel_str = rel.to_string_lossy().replace('\\', "/");
            let folder_key = if rel_str.is_empty() {
                format!("lib:{}", lib_id)
            } else {
                format!("lib:{}/{}", lib_id, rel_str)
            };

            // En Windows NTFS (case-insensitive), `fs::symlink_metadata` tiene éxito sobre el nombre viejo
            // tras un renombrado solo de mayúsculas/minúsculas (`a.jpg` -> `A.jpg` o `sub` -> `SUB`).
            // Comparamos los segmentos relativos contra `canonicalize` solo cuando coinciden ignorando
            // mayúsculas (evita falsos borrados en symlinks que apuntan a otro nombre).
            #[cfg(target_os = "windows")]
            let case_mismatch_on_disk = if fs::symlink_metadata(target)
                .ok()
                .is_some_and(|m| !m.file_type().is_symlink())
                && let Ok(canon) = fs::canonicalize(target)
            {
                let canon_clean =
                    crate::path_utils::strip_win_verbatim_prefix(&canon.to_string_lossy());
                if let Some(canon_rel) = strip_root_prefix(Path::new(&canon_clean), root) {
                    let req_s = rel.to_string_lossy().replace('/', "\\");
                    let disk_s = canon_rel.to_string_lossy().replace('/', "\\");
                    eq_path_ignore_case(&req_s, &disk_s) && req_s != disk_s
                } else {
                    false
                }
            } else {
                false
            };
            #[cfg(not(target_os = "windows"))]
            let case_mismatch_on_disk = false;

            if case_mismatch_on_disk {
                let fk = if rel.as_os_str().is_empty() {
                    None
                } else {
                    Some(folder_key)
                };
                ops.push(PathSyncOp::DeletePath {
                    library_id: lib_id,
                    exact_path: raw,
                    folder_key: fk,
                });
                continue;
            }

            match fs::symlink_metadata(target) {
                Ok(meta) if meta.file_type().is_symlink() => {
                    // Consistente con `scan_library_stream` y `WalkDir` (no seguir symlinks/junctions)
                    continue;
                }
                Ok(meta) if meta.is_file() => {
                    if let Some(entry) = build_media_entry(lib_id, root, target) {
                        ops.push(PathSyncOp::UpsertFile(entry));
                    }
                }
                Ok(meta) if meta.is_dir() => {
                    if !rel.as_os_str().is_empty() && has_ignored_dir_in_rel(&rel, true) {
                        continue;
                    }
                    let entries = scan_subtree_files(lib_id, root, target);
                    ops.push(PathSyncOp::SyncSubtree {
                        library_id: lib_id,
                        folder_key,
                        entries,
                    });
                }
                _ => {
                    let fk = if rel.as_os_str().is_empty() {
                        None
                    } else {
                        Some(folder_key)
                    };
                    ops.push(PathSyncOp::DeletePath {
                        library_id: lib_id,
                        exact_path: raw,
                        folder_key: fk,
                    });
                }
            }
        }

        if ops.is_empty() {
            return Ok((false, None));
        }

        let mut conn = self.conn.lock().map_err(|e| e.to_string())?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        let mut any_changed = false;
        let mut any_deleted = false;
        let mut libs_to_rebuild_folders: HashSet<i64> = HashSet::new();

        for op in ops {
            match op {
                PathSyncOp::UpsertFile(probed) => {
                    let item = probed.entry;
                    let lib_id = item.library_id;
                    let name_lower = item.name.to_lowercase();
                    let mut stmt = tx
                        .prepare_cached(
                            "INSERT INTO media_items
                                (path, library_id, name, name_lower, relative_path, parent_folder, mime_type, media_type, size, last_modified, year_month, date_taken, width, height, duration_ms)
                             VALUES
                                (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10,
                                 COALESCE(?11, strftime('%Y-%m', ?10 / 1000, 'unixepoch', 'localtime'), '1970-01'),
                                 ?12, ?13, ?14, ?15)
                             ON CONFLICT(path) DO UPDATE SET
                                library_id = excluded.library_id,
                                name = excluded.name,
                                name_lower = excluded.name_lower,
                                relative_path = excluded.relative_path,
                                parent_folder = excluded.parent_folder,
                                mime_type = excluded.mime_type,
                                media_type = excluded.media_type,
                                size = excluded.size,
                                last_modified = excluded.last_modified,
                                year_month = CASE
                                    WHEN excluded.date_taken > 0 THEN excluded.year_month
                                    WHEN media_items.size = excluded.size AND media_items.last_modified = excluded.last_modified AND media_items.date_taken > 0
                                    THEN media_items.year_month
                                    ELSE excluded.year_month
                                END,
                                date_taken = CASE
                                    WHEN excluded.date_taken > 0 THEN excluded.date_taken
                                    WHEN media_items.size = excluded.size AND media_items.last_modified = excluded.last_modified
                                    THEN media_items.date_taken
                                    ELSE 0
                                END,
                                width = CASE
                                    WHEN excluded.width != 0 THEN excluded.width
                                    WHEN media_items.size = excluded.size AND media_items.last_modified = excluded.last_modified THEN media_items.width
                                    ELSE 0
                                END,
                                height = CASE
                                    WHEN excluded.height != 0 THEN excluded.height
                                    WHEN media_items.size = excluded.size AND media_items.last_modified = excluded.last_modified THEN media_items.height
                                    ELSE 0
                                END,
                                duration_ms = CASE
                                    WHEN excluded.duration_ms != 0 THEN excluded.duration_ms
                                    WHEN media_items.size = excluded.size AND media_items.last_modified = excluded.last_modified THEN media_items.duration_ms
                                    ELSE 0
                                END
                             WHERE media_items.library_id != excluded.library_id
                                OR media_items.size != excluded.size
                                OR media_items.last_modified != excluded.last_modified
                                OR media_items.parent_folder != excluded.parent_folder
                                OR media_items.name != excluded.name
                                OR media_items.name_lower != excluded.name_lower
                                OR media_items.relative_path != excluded.relative_path
                                OR media_items.mime_type != excluded.mime_type
                                OR media_items.media_type != excluded.media_type
                                OR (excluded.width != 0 AND media_items.width <= 0)
                                OR (excluded.duration_ms > 0 AND media_items.duration_ms <= 0)
                                OR (excluded.date_taken > 0 AND (media_items.date_taken != excluded.date_taken OR media_items.year_month != excluded.year_month))",
                        )
                        .map_err(|e| e.to_string())?;
                    let affected = stmt
                        .execute(params![
                            item.path,
                            item.library_id,
                            item.name,
                            name_lower,
                            item.relative_path,
                            item.parent_folder,
                            item.mime_type,
                            item.media_type,
                            item.size as i64,
                            item.last_modified as i64,
                            probed.year_month,
                            probed.date_taken,
                            item.width,
                            item.height,
                            item.duration_ms
                        ])
                        .map_err(|e| e.to_string())?;
                    if affected > 0 {
                        any_changed = true;
                        ensure_folder_nodes_for_file(
                            &tx,
                            lib_id,
                            &item.parent_folder,
                            &item.path,
                        )?;
                    }
                }
                PathSyncOp::DeletePath {
                    library_id,
                    exact_path,
                    folder_key,
                } => {
                    let deleted_parent: Option<String> = {
                        let mut sel = tx
                            .prepare_cached("SELECT parent_folder FROM media_items WHERE path = ?1")
                            .map_err(|e| e.to_string())?;
                        sel.query_row(params![exact_path], |r| r.get::<_, String>(0))
                            .ok()
                    };
                    let mut del_file = tx
                        .prepare_cached("DELETE FROM media_items WHERE path = ?1")
                        .map_err(|e| e.to_string())?;
                    if del_file
                        .execute(params![exact_path])
                        .map_err(|e| e.to_string())?
                        > 0
                    {
                        any_changed = true;
                        any_deleted = true;
                        if let Some(pf) = deleted_parent {
                            // Evitar rebuild completo de `folder_nodes` cuando la carpeta aún tiene archivos
                            let replacement_cover: Option<String> = {
                                let mut stmt = tx
                                    .prepare_cached(
                                        "SELECT path FROM media_items
                                         WHERE library_id = ?1 AND parent_folder = ?2
                                         ORDER BY name COLLATE NOCASE ASC
                                         LIMIT 1",
                                    )
                                    .map_err(|e| e.to_string())?;
                                stmt.query_row(params![library_id, pf], |r| r.get::<_, String>(0))
                                    .ok()
                            };
                            if let Some(new_cover) = replacement_cover {
                                tx.execute(
                                    "UPDATE folder_nodes SET auto_cover_path = ?1
                                     WHERE library_id = ?2 AND auto_cover_path = ?3",
                                    params![new_cover, library_id, exact_path],
                                )
                                .map_err(|e| e.to_string())?;
                            } else {
                                libs_to_rebuild_folders.insert(library_id);
                            }
                        } else {
                            libs_to_rebuild_folders.insert(library_id);
                        }
                    }
                    if let Some(fk) = folder_key {
                        let prefix_start = format!("{}/", fk);
                        let prefix_end = format!("{}0", fk);
                        let mut del_dir = tx
                            .prepare_cached(
                                "DELETE FROM media_items
                                 WHERE library_id = ?1
                                   AND (parent_folder = ?2 OR (parent_folder >= ?3 AND parent_folder < ?4))",
                            )
                            .map_err(|e| e.to_string())?;
                        if del_dir
                            .execute(params![library_id, fk, prefix_start, prefix_end])
                            .map_err(|e| e.to_string())?
                            > 0
                        {
                            any_changed = true;
                            any_deleted = true;
                            libs_to_rebuild_folders.insert(library_id);
                        }
                    }
                }
                PathSyncOp::SyncSubtree {
                    library_id,
                    folder_key,
                    entries,
                } => {
                    populate_sync_stage(&tx, &entries)?;

                    let prefix_start = format!("{folder_key}/");
                    let prefix_end = format!("{folder_key}0");
                    let deleted = tx
                        .execute(
                            "DELETE FROM media_items
                             WHERE library_id = ?1
                               AND (parent_folder = ?2 OR (parent_folder >= ?3 AND parent_folder < ?4))
                               AND NOT EXISTS (SELECT 1 FROM _sync_stage s WHERE s.path = media_items.path)",
                            params![library_id, folder_key, prefix_start, prefix_end],
                        )
                        .map_err(|e| e.to_string())?;

                    let upserted = upsert_from_sync_stage(&tx)?;

                    if deleted > 0 || upserted > 0 {
                        any_changed = true;
                        if deleted > 0 {
                            any_deleted = true;
                        }
                        libs_to_rebuild_folders.insert(library_id);
                    }
                }
            }
        }

        for lib_id in libs_to_rebuild_folders {
            rebuild_library_folder_nodes(&tx, lib_id)?;
        }
        if any_deleted {
            cleanup_orphaned_refs(&tx)?;
        }

        tx.commit().map_err(|e| e.to_string())?;

        if any_changed {
            Ok((true, Some(read_app_meta(&conn)?)))
        } else {
            Ok((false, None))
        }
    }
}
