use crate::scanner::MediaEntry;
use rusqlite::{Connection, params, params_from_iter, types::Value};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use super::{
    AppMeta, DbState, FolderSummary, LibraryRecord, SortCriteria, SortOrder, TimelineBucket,
    VIRTUAL_ROOT, ViewMeta, ViewMode, ViewQuery, cmp_nocase, encode_aspect_x1000, escape_like,
    row_to_media_entry, row_to_media_entry_offset, row_to_optional_media_entry,
};

fn fts5_escape_phrase(term: &str) -> String {
    format!("\"{}\"", term.replace('"', "\"\""))
}

fn read_libraries(conn: &Connection) -> Result<Vec<LibraryRecord>, String> {
    let mut libraries = Vec::new();
    let mut stmt = conn
        .prepare_cached("SELECT id, name, path FROM libraries ORDER BY created_at ASC")
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], |row| {
            Ok(LibraryRecord {
                id: row.get(0)?,
                name: row.get(1)?,
                path: row.get(2)?,
            })
        })
        .map_err(|e| e.to_string())?;
    for r in rows {
        libraries.push(r.map_err(|e| e.to_string())?);
    }
    Ok(libraries)
}

fn load_folder_covers_map(conn: &Connection) -> Result<HashMap<String, String>, String> {
    let mut folder_covers = HashMap::new();
    let mut stmt = conn
        .prepare_cached("SELECT folder_path, target_unique_path FROM folder_covers")
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(|e| e.to_string())?;
    for r in rows {
        let (k, v) = r.map_err(|e| e.to_string())?;
        folder_covers.insert(k, v);
    }
    Ok(folder_covers)
}

pub(super) fn read_app_meta(conn: &Connection) -> Result<AppMeta, String> {
    let libraries = read_libraries(conn)?;

    let mut favorites = HashSet::new();
    {
        let mut stmt = conn
            .prepare_cached("SELECT unique_path FROM favorites")
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|e| e.to_string())?;
        for r in rows {
            favorites.insert(r.map_err(|e| e.to_string())?);
        }
    }

    let total_files: u64 = conn
        .prepare_cached("SELECT COUNT(*) FROM media_items")
        .map_err(|e| e.to_string())?
        .query_row([], |row| Ok(row.get::<_, i64>(0)?.max(0) as u64))
        .map_err(|e| e.to_string())?;

    Ok(AppMeta {
        libraries,
        favorites,
        total_files,
    })
}

fn build_media_from_where(query: &ViewQuery) -> (String, String, Vec<Value>) {
    let mut joins: Vec<&'static str> = Vec::new();
    let mut conds: Vec<String> = Vec::new();
    let mut values: Vec<Value> = Vec::new();

    let term = query.search_query.trim();
    if !term.is_empty() {
        if term.chars().count() >= 3 {
            joins.push("INNER JOIN media_items_fts ON media_items_fts.rowid = m.rowid");
            values.push(Value::Text(fts5_escape_phrase(term)));
            conds.push(format!("media_items_fts MATCH ?{}", values.len()));
        } else {
            let term_lower = term.to_lowercase();
            values.push(Value::Text(format!("%{}%", escape_like(&term_lower))));
            conds.push(format!("m.name_lower LIKE ?{} ESCAPE '\\'", values.len()));
        }
    }

    match query.view_mode {
        ViewMode::Folders if term.is_empty() => {
            if query.current_path == VIRTUAL_ROOT {
                conds.push("0 = 1".to_string());
            } else {
                values.push(Value::Text(query.current_path.clone()));
                conds.push(format!("m.parent_folder = ?{}", values.len()));
            }
        }
        ViewMode::Favs => {
            joins.push("INNER JOIN favorites f ON f.unique_path = m.path");
        }
        ViewMode::Video => {
            conds.push("m.media_type = 'video'".to_string());
        }
        ViewMode::Gif => {
            conds.push("m.mime_type = 'image/gif'".to_string());
        }
        ViewMode::Image => {
            conds.push("m.media_type = 'image' AND m.mime_type != 'image/gif'".to_string());
        }
        ViewMode::All | ViewMode::Timeline | ViewMode::Recent | ViewMode::Folders => {}
    }

    let join_sql = joins.join(" ");
    let where_sql = if conds.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", conds.join(" AND "))
    };

    (join_sql, where_sql, values)
}

fn build_order_by(query: &ViewQuery) -> String {
    if query.search_query.trim().is_empty() {
        if query.view_mode == ViewMode::Timeline {
            return "ORDER BY m.year_month DESC, CASE WHEN m.date_taken > 0 THEN m.date_taken ELSE m.last_modified END DESC".to_string();
        }
        if query.view_mode == ViewMode::Recent {
            return "ORDER BY m.last_modified DESC".to_string();
        }
    }

    let dir = match query.sort_order {
        SortOrder::Desc => "DESC",
        SortOrder::Asc => "ASC",
    };

    match query.sort_criteria {
        SortCriteria::Date => format!("ORDER BY m.last_modified {dir}"),
        SortCriteria::Size => format!("ORDER BY m.size {dir}"),
        SortCriteria::Type => {
            format!("ORDER BY m.mime_type {dir}, m.name COLLATE NOCASE ASC")
        }
        SortCriteria::Name => format!("ORDER BY m.name COLLATE NOCASE {dir}"),
    }
}

fn find_folder_cover(
    conn: &Connection,
    folder_path: &str,
    custom_covers: &HashMap<String, String>,
) -> Option<MediaEntry> {
    if let Some(target_path) = custom_covers.get(folder_path)
        && let Ok(mut stmt) = conn.prepare_cached(
            "SELECT library_id, name, path, relative_path, parent_folder, mime_type, media_type, size, last_modified, width, height, duration_ms
             FROM media_items
             WHERE path = ?1
             LIMIT 1",
        )
        && let Ok(entry) = stmt.query_row(params![target_path], row_to_media_entry)
    {
        return Some(entry);
    }

    if let Ok(mut stmt) = conn.prepare_cached(
        "SELECT library_id, name, path, relative_path, parent_folder, mime_type, media_type, size, last_modified, width, height, duration_ms
         FROM media_items
         WHERE parent_folder = ?1
         ORDER BY name COLLATE NOCASE ASC, rowid ASC
         LIMIT 1",
    ) && let Ok(entry) = stmt.query_row(params![folder_path], row_to_media_entry)
    {
        return Some(entry);
    }

    let prefix_start = format!("{folder_path}/");
    let prefix_end = format!("{folder_path}0");
    let mut stmt = conn
        .prepare_cached(
            "SELECT library_id, name, path, relative_path, parent_folder, mime_type, media_type, size, last_modified, width, height, duration_ms
             FROM media_items
             WHERE parent_folder >= ?1 AND parent_folder < ?2
             ORDER BY parent_folder ASC, name COLLATE NOCASE ASC, rowid ASC
             LIMIT 1",
        )
        .ok()?;
    stmt.query_row(params![prefix_start, prefix_end], row_to_media_entry)
        .ok()
}

fn list_folders_for_view(
    conn: &Connection,
    query: &ViewQuery,
) -> Result<Vec<FolderSummary>, String> {
    let term = query.search_query.trim();
    let desc = query.sort_order == SortOrder::Desc;

    if !term.is_empty() {
        let term_lower = term.to_lowercase();
        let libs = read_libraries(conn)?;
        let mut custom_covers: Option<HashMap<String, String>> = None;
        let mut matched: Vec<(String, FolderSummary)> = Vec::new();

        for lib in &libs {
            let lower = lib.name.to_lowercase();
            if lower.contains(&term_lower) {
                let covers = match &custom_covers {
                    Some(m) => m,
                    None => custom_covers.insert(load_folder_covers_map(conn)?),
                };
                let path = format!("lib:{}", lib.id);
                let cover = find_folder_cover(conn, &path, covers);
                matched.push((
                    lower,
                    FolderSummary {
                        path,
                        name: lib.name.clone(),
                        cover,
                    },
                ));
            }
        }

        let like_pattern = format!("%{}%", escape_like(&term_lower));
        let sql = if desc {
            "SELECT fn.path, fn.name, fn.name_lower,
                    COALESCE(mc.library_id, ma.library_id),
                    COALESCE(mc.name, ma.name),
                    COALESCE(mc.path, ma.path),
                    COALESCE(mc.relative_path, ma.relative_path),
                    COALESCE(mc.parent_folder, ma.parent_folder),
                    COALESCE(mc.mime_type, ma.mime_type),
                    COALESCE(mc.media_type, ma.media_type),
                    COALESCE(mc.size, ma.size),
                    COALESCE(mc.last_modified, ma.last_modified),
                    COALESCE(mc.width, ma.width),
                    COALESCE(mc.height, ma.height),
                    COALESCE(mc.duration_ms, ma.duration_ms)
             FROM folder_nodes fn
             LEFT JOIN folder_covers fc ON fc.folder_path = fn.path
             LEFT JOIN media_items mc ON mc.path = fc.target_unique_path
             LEFT JOIN media_items ma ON ma.path = fn.auto_cover_path
             WHERE fn.name_lower LIKE ?1 ESCAPE '\\'
             ORDER BY fn.name_lower DESC
             LIMIT 200"
        } else {
            "SELECT fn.path, fn.name, fn.name_lower,
                    COALESCE(mc.library_id, ma.library_id),
                    COALESCE(mc.name, ma.name),
                    COALESCE(mc.path, ma.path),
                    COALESCE(mc.relative_path, ma.relative_path),
                    COALESCE(mc.parent_folder, ma.parent_folder),
                    COALESCE(mc.mime_type, ma.mime_type),
                    COALESCE(mc.media_type, ma.media_type),
                    COALESCE(mc.size, ma.size),
                    COALESCE(mc.last_modified, ma.last_modified),
                    COALESCE(mc.width, ma.width),
                    COALESCE(mc.height, ma.height),
                    COALESCE(mc.duration_ms, ma.duration_ms)
             FROM folder_nodes fn
             LEFT JOIN folder_covers fc ON fc.folder_path = fn.path
             LEFT JOIN media_items mc ON mc.path = fc.target_unique_path
             LEFT JOIN media_items ma ON ma.path = fn.auto_cover_path
             WHERE fn.name_lower LIKE ?1 ESCAPE '\\'
             ORDER BY fn.name_lower ASC
             LIMIT 200"
        };

        let mut stmt = conn.prepare_cached(sql).map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(params![like_pattern], |row| {
                let path: String = row.get(0)?;
                let name: String = row.get(1)?;
                let name_lower: String = row.get(2)?;
                let cover = row_to_optional_media_entry(row, 3)?;
                Ok((name_lower, FolderSummary { path, name, cover }))
            })
            .map_err(|e| e.to_string())?;
        for r in rows.flatten() {
            matched.push(r);
        }

        matched.sort_unstable_by(|a, b| {
            let cmp = a.0.cmp(&b.0);
            if desc { cmp.reverse() } else { cmp }
        });
        matched.truncate(200);

        return Ok(matched.into_iter().map(|(_, summary)| summary).collect());
    }

    if query.view_mode != ViewMode::Folders {
        return Ok(Vec::new());
    }

    if query.current_path == VIRTUAL_ROOT {
        let custom_covers = load_folder_covers_map(conn)?;
        let mut libs = read_libraries(conn)?;
        libs.sort_unstable_by(|a, b| {
            let cmp = cmp_nocase(&a.name, &b.name);
            if desc { cmp.reverse() } else { cmp }
        });

        return Ok(libs
            .into_iter()
            .map(|lib| {
                let path = format!("lib:{}", lib.id);
                let cover = find_folder_cover(conn, &path, &custom_covers);
                FolderSummary {
                    path,
                    name: lib.name,
                    cover,
                }
            })
            .collect());
    }

    let sql = if desc {
        "SELECT fn.path, fn.name,
                COALESCE(mc.library_id, ma.library_id),
                COALESCE(mc.name, ma.name),
                COALESCE(mc.path, ma.path),
                COALESCE(mc.relative_path, ma.relative_path),
                COALESCE(mc.parent_folder, ma.parent_folder),
                COALESCE(mc.mime_type, ma.mime_type),
                COALESCE(mc.media_type, ma.media_type),
                COALESCE(mc.size, ma.size),
                COALESCE(mc.last_modified, ma.last_modified),
                COALESCE(mc.width, ma.width),
                COALESCE(mc.height, ma.height),
                COALESCE(mc.duration_ms, ma.duration_ms)
         FROM folder_nodes fn
         LEFT JOIN folder_covers fc ON fc.folder_path = fn.path
         LEFT JOIN media_items mc ON mc.path = fc.target_unique_path
         LEFT JOIN media_items ma ON ma.path = fn.auto_cover_path
         WHERE fn.parent_path = ?1
         ORDER BY fn.name COLLATE NOCASE DESC"
    } else {
        "SELECT fn.path, fn.name,
                COALESCE(mc.library_id, ma.library_id),
                COALESCE(mc.name, ma.name),
                COALESCE(mc.path, ma.path),
                COALESCE(mc.relative_path, ma.relative_path),
                COALESCE(mc.parent_folder, ma.parent_folder),
                COALESCE(mc.mime_type, ma.mime_type),
                COALESCE(mc.media_type, ma.media_type),
                COALESCE(mc.size, ma.size),
                COALESCE(mc.last_modified, ma.last_modified),
                COALESCE(mc.width, ma.width),
                COALESCE(mc.height, ma.height),
                COALESCE(mc.duration_ms, ma.duration_ms)
         FROM folder_nodes fn
         LEFT JOIN folder_covers fc ON fc.folder_path = fn.path
         LEFT JOIN media_items mc ON mc.path = fc.target_unique_path
         LEFT JOIN media_items ma ON ma.path = fn.auto_cover_path
         WHERE fn.parent_path = ?1
         ORDER BY fn.name COLLATE NOCASE ASC"
    };

    let mut stmt = conn.prepare_cached(sql).map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(params![query.current_path], |row| {
            let path: String = row.get(0)?;
            let name: String = row.get(1)?;
            let cover = row_to_optional_media_entry(row, 2)?;
            Ok(FolderSummary { path, name, cover })
        })
        .map_err(|e| e.to_string())?;

    let mut children = Vec::new();
    for r in rows.flatten() {
        children.push(r);
    }
    Ok(children)
}

fn list_timeline_buckets(conn: &Connection) -> Result<Vec<TimelineBucket>, String> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT year_month, COUNT(*) AS cnt
             FROM media_items
             GROUP BY year_month
             ORDER BY year_month DESC",
        )
        .map_err(|e| e.to_string())?;

    let rows = stmt
        .query_map([], |row| {
            Ok(TimelineBucket {
                key: row.get(0)?,
                count: row.get::<_, i64>(1)?.max(0) as u64,
            })
        })
        .map_err(|e| e.to_string())?;

    let mut buckets = Vec::new();
    for r in rows {
        buckets.push(r.map_err(|e| e.to_string())?);
    }
    Ok(buckets)
}

struct ReadSnapshotGuard<'a>(&'a Connection);

impl<'a> ReadSnapshotGuard<'a> {
    fn begin(conn: &'a Connection) -> Result<Self, String> {
        conn.execute_batch("BEGIN DEFERRED")
            .map_err(|e| e.to_string())?;
        Ok(Self(conn))
    }
}

impl Drop for ReadSnapshotGuard<'_> {
    fn drop(&mut self) {
        let _ = self.0.execute_batch("ROLLBACK");
    }
}

impl DbState {
    pub fn get_app_meta(&self) -> Result<AppMeta, String> {
        let conn = self.read_pool.acquire()?;
        let _snap = ReadSnapshotGuard::begin(&conn)?;
        read_app_meta(&conn)
    }

    pub fn query_view_meta(&self, query: &ViewQuery) -> Result<ViewMeta, String> {
        let conn = self.read_pool.acquire()?;
        // Transacción de solo lectura en modo WAL: garantiza un snapshot único y consistente
        // entre `rowids`, `folders` y `timeline_buckets` aunque ocurra un commit concurrente.
        let _snap = ReadSnapshotGuard::begin(&conn)?;
        let term = query.search_query.trim();

        let (aspect_ratios, rowids) = if term.is_empty()
            && query.view_mode == ViewMode::Folders
            && query.current_path == VIRTUAL_ROOT
        {
            (Vec::new(), Vec::new())
        } else {
            let (join_sql, where_sql, sql_params) = build_media_from_where(query);
            let order_sql = build_order_by(query);

            let ratio_sql = format!(
                "SELECT m.rowid, m.width, m.height FROM media_items m {} {} {}",
                join_sql, where_sql, order_sql
            );
            let mut stmt = conn.prepare_cached(&ratio_sql).map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map(params_from_iter(sql_params.iter()), |row| {
                    let rowid: i64 = row.get(0)?;
                    let w: i32 = row.get(1)?;
                    let h: i32 = row.get(2)?;
                    Ok((rowid, encode_aspect_x1000(w, h)))
                })
                .map_err(|e| e.to_string())?;

            let mut ratios = Vec::with_capacity(1024);
            let mut ids = Vec::with_capacity(1024);
            for r in rows {
                let (id, ratio) = r.map_err(|e| e.to_string())?;
                ids.push(id);
                ratios.push(ratio);
            }
            (ratios, ids)
        };

        let total_files = aspect_ratios.len() as u64;
        let folders = list_folders_for_view(&conn, query)?;
        let timeline_buckets = if term.is_empty() && query.view_mode == ViewMode::Timeline {
            list_timeline_buckets(&conn)?
        } else {
            Vec::new()
        };

        Ok(ViewMeta {
            total_files,
            folders,
            timeline_buckets,
            aspect_ratios,
            rowids,
        })
    }

    /// Paginación O(k log N) por rowid entero usando `rarray` sin contaminar `prepare_cached`.
    pub fn query_media_by_rowids(&self, rowids: &[i64]) -> Result<Vec<MediaEntry>, String> {
        if rowids.is_empty() {
            return Ok(Vec::new());
        }

        let conn = self.read_pool.acquire()?;
        let mut by_id: HashMap<i64, MediaEntry> = HashMap::with_capacity(rowids.len());
        let id_values = Rc::new(
            rowids
                .iter()
                .map(|&id| Value::from(id))
                .collect::<Vec<Value>>(),
        );

        let mut stmt = conn
            .prepare_cached(
                "SELECT m.rowid, m.library_id, m.name, m.path, m.relative_path, m.parent_folder, \
                 m.mime_type, m.media_type, m.size, m.last_modified, m.width, m.height, m.duration_ms \
                 FROM media_items m WHERE m.rowid IN rarray(?1)",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(params![id_values], |row| {
                let id: i64 = row.get(0)?;
                let entry = row_to_media_entry_offset(row, 1)?;
                Ok((id, entry))
            })
            .map_err(|e| e.to_string())?;

        for r in rows {
            let (id, entry) = r.map_err(|e| e.to_string())?;
            by_id.insert(id, entry);
        }

        let mut ordered = Vec::with_capacity(rowids.len());
        for id in rowids {
            if let Some(entry) = by_id.remove(id) {
                ordered.push(entry);
            }
        }
        Ok(ordered)
    }

    /// Resolución O(k log N) de rutas para selección en lote usando `rarray`.
    pub fn query_paths_by_rowids(&self, rowids: &[i64]) -> Result<Vec<String>, String> {
        if rowids.is_empty() {
            return Ok(Vec::new());
        }

        let conn = self.read_pool.acquire()?;
        let mut out = Vec::with_capacity(rowids.len());
        let id_values = Rc::new(
            rowids
                .iter()
                .map(|&id| Value::from(id))
                .collect::<Vec<Value>>(),
        );

        let mut stmt = conn
            .prepare_cached("SELECT path FROM media_items WHERE rowid IN rarray(?1)")
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(params![id_values], |row| row.get::<_, String>(0))
            .map_err(|e| e.to_string())?;

        for r in rows {
            out.push(r.map_err(|e| e.to_string())?);
        }
        Ok(out)
    }

    /// Comprueba con cortocircuito en SQLite si todos los `rowids` están marcados como favoritos.
    pub fn are_all_rowids_favorites(&self, rowids: &[i64]) -> Result<bool, String> {
        if rowids.is_empty() {
            return Ok(false);
        }
        let conn = self.read_pool.acquire()?;
        let id_values = Rc::new(
            rowids
                .iter()
                .map(|&id| Value::from(id))
                .collect::<Vec<Value>>(),
        );
        let mut stmt = conn
            .prepare_cached(
                "SELECT EXISTS (
                    SELECT 1 FROM media_items m WHERE m.rowid IN rarray(?1)
                 ) AND NOT EXISTS (
                    SELECT 1 FROM media_items m
                    WHERE m.rowid IN rarray(?1)
                      AND NOT EXISTS (SELECT 1 FROM favorites f WHERE f.unique_path = m.path)
                )",
            )
            .map_err(|e| e.to_string())?;
        let all_fav: i64 = stmt
            .query_row(params![id_values], |row| row.get(0))
            .map_err(|e| e.to_string())?;
        Ok(all_fav != 0)
    }

    pub fn fetch_unprobed_media(&self, limit: usize) -> Result<Vec<(String, String, String)>, String> {
        let conn = self.read_pool.acquire()?;
        // Excluir bibliotecas en discos externos/NAS desconectados para no envenenar `width = -1`.
        let online_lib_ids: Vec<Value> = {
            let mut lib_stmt = conn
                .prepare_cached("SELECT id, path FROM libraries")
                .map_err(|e| e.to_string())?;
            let lib_rows = lib_stmt
                .query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)))
                .map_err(|e| e.to_string())?;
            let mut ids = Vec::new();
            for r in lib_rows {
                let (id, path) = r.map_err(|e| e.to_string())?;
                if std::path::Path::new(&path).is_dir() {
                    ids.push(Value::from(id));
                }
            }
            ids
        };
        if online_lib_ids.is_empty() {
            return Ok(Vec::new());
        }
        let id_vals = Rc::new(online_lib_ids);
        let mut stmt = conn
            .prepare_cached(
                "SELECT path, mime_type, media_type
                 FROM media_items
                 WHERE width = 0 AND library_id IN rarray(?1)
                 LIMIT ?2",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(params![id_vals, limit.clamp(1, 1000) as i64], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })
            .map_err(|e| e.to_string())?;

        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(|e| e.to_string())?);
        }
        Ok(out)
    }

    pub fn list_folder_cover_candidates(
        &self,
        folder_path: &str,
        limit: usize,
    ) -> Result<Vec<MediaEntry>, String> {
        let conn = self.read_pool.acquire()?;
        let max_items = limit.clamp(1, 120);
        let prefix_start = format!("{folder_path}/");
        let prefix_end = format!("{folder_path}0");

        let mut items = Vec::with_capacity(max_items);
        {
            let mut stmt_img = conn
                .prepare_cached(
                    "SELECT library_id, name, path, relative_path, parent_folder, mime_type, media_type, size, last_modified, width, height, duration_ms
                     FROM media_items
                     WHERE (parent_folder = ?1 OR (parent_folder >= ?2 AND parent_folder < ?3))
                       AND media_type = 'image'
                     ORDER BY last_modified DESC, rowid ASC
                     LIMIT ?4",
                )
                .map_err(|e| e.to_string())?;
            let rows = stmt_img
                .query_map(
                    params![folder_path, prefix_start, prefix_end, max_items as i64],
                    row_to_media_entry,
                )
                .map_err(|e| e.to_string())?;
            for r in rows {
                items.push(r.map_err(|e| e.to_string())?);
            }
        }
        if items.len() < max_items {
            let rem = (max_items - items.len()) as i64;
            let mut stmt_vid = conn
                .prepare_cached(
                    "SELECT library_id, name, path, relative_path, parent_folder, mime_type, media_type, size, last_modified, width, height, duration_ms
                     FROM media_items
                     WHERE (parent_folder = ?1 OR (parent_folder >= ?2 AND parent_folder < ?3))
                       AND media_type != 'image'
                     ORDER BY last_modified DESC, rowid ASC
                     LIMIT ?4",
                )
                .map_err(|e| e.to_string())?;
            let rows = stmt_vid
                .query_map(
                    params![folder_path, prefix_start, prefix_end, rem],
                    row_to_media_entry,
                )
                .map_err(|e| e.to_string())?;
            for r in rows {
                items.push(r.map_err(|e| e.to_string())?);
            }
        }
        Ok(items)
    }

    pub fn get_all_settings(&self) -> Result<HashMap<String, String>, String> {
        let conn = self.read_pool.acquire()?;
        let mut stmt = conn
            .prepare_cached("SELECT key, value FROM app_settings")
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|e| e.to_string())?;

        let mut map = HashMap::new();
        for r in rows {
            let (k, v) = r.map_err(|e| e.to_string())?;
            map.insert(k, v);
        }
        Ok(map)
    }
}
