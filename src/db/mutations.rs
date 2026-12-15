use crate::path_utils::{replace_disk_path_prefix, replace_virtual_folder_prefix};
use rusqlite::{TransactionBehavior, params};

use super::queries::read_app_meta;
use super::sync::rebuild_library_folder_nodes;
use super::{AppMeta, DbState, MediaProbeUpdate, now_millis};

impl DbState {
    pub fn update_media_probe_batch(&self, updates: &[MediaProbeUpdate]) -> Result<usize, String> {
        if updates.is_empty() {
            return Ok(0);
        }
        let mut conn = self.conn.lock().map_err(|e| e.to_string())?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        let mut updated = 0usize;
        {
            let mut stmt_basic = tx
                .prepare_cached(
                    "UPDATE media_items
                     SET width = ?2, height = ?3, duration_ms = ?4
                     WHERE path = ?1",
                )
                .map_err(|e| e.to_string())?;
            let mut stmt_with_date = tx
                .prepare_cached(
                    "UPDATE media_items
                     SET width = ?2, height = ?3, duration_ms = ?4, date_taken = ?5, year_month = ?6
                     WHERE path = ?1",
                )
                .map_err(|e| e.to_string())?;

            for u in updates {
                let n = if let (Some(dt), Some(ym)) = (u.date_taken, u.year_month.as_deref()) {
                    stmt_with_date
                        .execute(params![u.path, u.width, u.height, u.duration_ms, dt, ym])
                        .map_err(|e| e.to_string())?
                } else {
                    stmt_basic
                        .execute(params![u.path, u.width, u.height, u.duration_ms])
                        .map_err(|e| e.to_string())?
                };
                updated += n;
            }
        }
        tx.commit().map_err(|e| e.to_string())?;
        Ok(updated)
    }

    pub fn set_favorite(&self, unique_path: &str, is_fav: bool) -> Result<(), String> {
        let conn = self.conn.lock().map_err(|e| e.to_string())?;
        if is_fav {
            let mut stmt = conn
                .prepare_cached(
                    "INSERT OR REPLACE INTO favorites (unique_path, created_at) VALUES (?1, ?2)",
                )
                .map_err(|e| e.to_string())?;
            stmt.execute(params![unique_path, now_millis()])
                .map_err(|e| e.to_string())?;
        } else {
            let mut stmt = conn
                .prepare_cached("DELETE FROM favorites WHERE unique_path = ?1")
                .map_err(|e| e.to_string())?;
            stmt.execute(params![unique_path])
                .map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    pub fn set_favorites_batch(&self, paths: &[String], is_fav: bool) -> Result<(), String> {
        if paths.is_empty() {
            return Ok(());
        }
        let mut conn = self.conn.lock().map_err(|e| e.to_string())?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        if is_fav {
            let ts = now_millis();
            let mut stmt = tx
                .prepare_cached(
                    "INSERT OR REPLACE INTO favorites (unique_path, created_at) VALUES (?1, ?2)",
                )
                .map_err(|e| e.to_string())?;
            for p in paths {
                stmt.execute(params![p, ts]).map_err(|e| e.to_string())?;
            }
        } else {
            let mut stmt = tx
                .prepare_cached("DELETE FROM favorites WHERE unique_path = ?1")
                .map_err(|e| e.to_string())?;
            for p in paths {
                stmt.execute(params![p]).map_err(|e| e.to_string())?;
            }
        }
        tx.commit().map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn set_folder_cover(&self, folder_path: &str, target_path: &str) -> Result<(), String> {
        let conn = self.conn.lock().map_err(|e| e.to_string())?;
        let mut stmt = conn
            .prepare_cached(
                "INSERT OR REPLACE INTO folder_covers (folder_path, target_unique_path) VALUES (?1, ?2)",
            )
            .map_err(|e| e.to_string())?;
        stmt.execute(params![folder_path, target_path])
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn clear_folder_cover(&self, folder_path: &str) -> Result<(), String> {
        let conn = self.conn.lock().map_err(|e| e.to_string())?;
        let mut stmt = conn
            .prepare_cached("DELETE FROM folder_covers WHERE folder_path = ?1")
            .map_err(|e| e.to_string())?;
        stmt.execute(params![folder_path])
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn set_setting(&self, key: &str, value: &str) -> Result<(), String> {
        let conn = self.conn.lock().map_err(|e| e.to_string())?;
        let mut stmt = conn
            .prepare_cached("INSERT OR REPLACE INTO app_settings (key, value) VALUES (?1, ?2)")
            .map_err(|e| e.to_string())?;
        stmt.execute(params![key, value])
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn set_settings_batch(&self, pairs: &[(&str, String)]) -> Result<(), String> {
        if pairs.is_empty() {
            return Ok(());
        }
        let mut conn = self.conn.lock().map_err(|e| e.to_string())?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        {
            let mut stmt = tx
                .prepare_cached("INSERT OR REPLACE INTO app_settings (key, value) VALUES (?1, ?2)")
                .map_err(|e| e.to_string())?;
            for (k, v) in pairs {
                stmt.execute(params![k, v]).map_err(|e| e.to_string())?;
            }
        }
        tx.commit().map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn migrate_path_refs(&self, old_path: &str, new_path: &str) -> Result<(), String> {
        let mut conn = self.conn.lock().map_err(|e| e.to_string())?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        tx.execute(
            "UPDATE OR REPLACE favorites SET unique_path = ?2 WHERE unique_path = ?1",
            params![old_path, new_path],
        )
        .map_err(|e| e.to_string())?;
        tx.execute(
            "UPDATE folder_covers SET target_unique_path = ?2 WHERE target_unique_path = ?1",
            params![old_path, new_path],
        )
        .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn migrate_folder_path_refs(
        &self,
        old_disk_dir: &str,
        new_disk_dir: &str,
        old_virtual: Option<&str>,
        new_virtual: Option<&str>,
    ) -> Result<(), String> {
        let mut conn = self.conn.lock().map_err(|e| e.to_string())?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;

        let fav_updates: Vec<(String, String)> = {
            let mut stmt = tx
                .prepare_cached("SELECT unique_path FROM favorites")
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map([], |row| row.get::<_, String>(0))
                .map_err(|e| e.to_string())?;
            let mut out = Vec::new();
            for r in rows {
                let p = r.map_err(|e| e.to_string())?;
                if let Some(np) = replace_disk_path_prefix(&p, old_disk_dir, new_disk_dir) {
                    out.push((p, np));
                }
            }
            out
        };
        if !fav_updates.is_empty() {
            let mut upd = tx
                .prepare_cached(
                    "UPDATE OR REPLACE favorites SET unique_path = ?2 WHERE unique_path = ?1",
                )
                .map_err(|e| e.to_string())?;
            for (old_p, new_p) in fav_updates {
                upd.execute(params![old_p, new_p])
                    .map_err(|e| e.to_string())?;
            }
        }

        let cover_updates: Vec<(String, String, String)> = {
            let mut stmt = tx
                .prepare_cached("SELECT folder_path, target_unique_path FROM folder_covers")
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .map_err(|e| e.to_string())?;
            let mut out = Vec::new();
            for r in rows {
                let (fp, tp) = r.map_err(|e| e.to_string())?;
                let new_fp = match (old_virtual, new_virtual) {
                    (Some(ov), Some(nv)) => replace_virtual_folder_prefix(&fp, ov, nv),
                    _ => None,
                };
                let new_tp = replace_disk_path_prefix(&tp, old_disk_dir, new_disk_dir);
                if new_fp.is_some() || new_tp.is_some() {
                    out.push((fp.clone(), new_fp.unwrap_or(fp), new_tp.unwrap_or(tp)));
                }
            }
            out
        };
        if !cover_updates.is_empty() {
            let mut del = tx
                .prepare_cached("DELETE FROM folder_covers WHERE folder_path = ?1")
                .map_err(|e| e.to_string())?;
            for (old_fp, _, _) in &cover_updates {
                del.execute(params![old_fp]).map_err(|e| e.to_string())?;
            }
            let mut ins = tx
                .prepare_cached(
                    "INSERT OR REPLACE INTO folder_covers (folder_path, target_unique_path) VALUES (?1, ?2)",
                )
                .map_err(|e| e.to_string())?;
            for (_, new_fp, new_tp) in cover_updates {
                ins.execute(params![new_fp, new_tp])
                    .map_err(|e| e.to_string())?;
            }
        }

        tx.commit().map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Renombra una carpeta en SQLite in-place preservando dimensiones, duración, EXIF,
    /// favoritos y portadas personalizadas sin re-sondear miles de archivos desde cero.
    pub fn rename_folder_in_db(
        &self,
        old_disk_dir: &str,
        new_disk_dir: &str,
        old_virtual: &str,
        new_virtual: &str,
    ) -> Result<AppMeta, String> {
        let _sync_guard = self.sync_lock.lock().map_err(|e| e.to_string())?;
        let lib_id = old_virtual
            .strip_prefix("lib:")
            .and_then(|s| s.split('/').next())
            .and_then(|s| s.parse::<i64>().ok())
            .ok_or_else(|| "Identificador de carpeta virtual inválido.".to_string())?;

        let mut conn = self.conn.lock().map_err(|e| e.to_string())?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;

        let prefix_start = format!("{old_virtual}/");
        let prefix_end = format!("{old_virtual}0");
        let lib_prefix = format!("lib:{lib_id}/");

        let rows_to_update: Vec<(String, String, String, String)> = {
            let mut stmt = tx
                .prepare_cached(
                    "SELECT path, parent_folder, name
                     FROM media_items
                     WHERE library_id = ?1
                       AND (parent_folder = ?2 OR (parent_folder >= ?3 AND parent_folder < ?4))",
                )
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map(params![lib_id, old_virtual, prefix_start, prefix_end], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                })
                .map_err(|e| e.to_string())?;
            let mut out = Vec::new();
            for r in rows {
                let (old_path, old_pf, name) = r.map_err(|e| e.to_string())?;
                if let (Some(new_path), Some(new_pf)) = (
                    replace_disk_path_prefix(&old_path, old_disk_dir, new_disk_dir),
                    replace_virtual_folder_prefix(&old_pf, old_virtual, new_virtual),
                ) {
                    let rel_dir = new_pf.strip_prefix(&lib_prefix).unwrap_or("");
                    let new_rel = if rel_dir.is_empty() {
                        name
                    } else {
                        format!("{rel_dir}/{name}")
                    };
                    out.push((old_path, new_path, new_pf, new_rel));
                }
            }
            out
        };

        if !rows_to_update.is_empty() {
            let mut upd = tx
                .prepare_cached(
                    "UPDATE media_items
                     SET path = ?2, parent_folder = ?3, relative_path = ?4
                     WHERE path = ?1",
                )
                .map_err(|e| e.to_string())?;
            for (old_path, new_path, new_pf, new_rel) in rows_to_update {
                upd.execute(params![old_path, new_path, new_pf, new_rel])
                    .map_err(|e| e.to_string())?;
            }
        }

        // Migrar favoritos y portadas en la misma transacción atómica
        let fav_updates: Vec<(String, String)> = {
            let mut stmt = tx
                .prepare_cached("SELECT unique_path FROM favorites")
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map([], |row| row.get::<_, String>(0))
                .map_err(|e| e.to_string())?;
            let mut out = Vec::new();
            for r in rows {
                let p = r.map_err(|e| e.to_string())?;
                if let Some(np) = replace_disk_path_prefix(&p, old_disk_dir, new_disk_dir) {
                    out.push((p, np));
                }
            }
            out
        };
        if !fav_updates.is_empty() {
            let mut upd = tx
                .prepare_cached(
                    "UPDATE OR REPLACE favorites SET unique_path = ?2 WHERE unique_path = ?1",
                )
                .map_err(|e| e.to_string())?;
            for (old_p, new_p) in fav_updates {
                upd.execute(params![old_p, new_p])
                    .map_err(|e| e.to_string())?;
            }
        }

        let cover_updates: Vec<(String, String, String)> = {
            let mut stmt = tx
                .prepare_cached("SELECT folder_path, target_unique_path FROM folder_covers")
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .map_err(|e| e.to_string())?;
            let mut out = Vec::new();
            for r in rows {
                let (fp, tp) = r.map_err(|e| e.to_string())?;
                let new_fp = replace_virtual_folder_prefix(&fp, old_virtual, new_virtual);
                let new_tp = replace_disk_path_prefix(&tp, old_disk_dir, new_disk_dir);
                if new_fp.is_some() || new_tp.is_some() {
                    out.push((fp.clone(), new_fp.unwrap_or(fp), new_tp.unwrap_or(tp)));
                }
            }
            out
        };
        if !cover_updates.is_empty() {
            let mut del = tx
                .prepare_cached("DELETE FROM folder_covers WHERE folder_path = ?1")
                .map_err(|e| e.to_string())?;
            for (old_fp, _, _) in &cover_updates {
                del.execute(params![old_fp]).map_err(|e| e.to_string())?;
            }
            let mut ins = tx
                .prepare_cached(
                    "INSERT OR REPLACE INTO folder_covers (folder_path, target_unique_path) VALUES (?1, ?2)",
                )
                .map_err(|e| e.to_string())?;
            for (_, new_fp, new_tp) in cover_updates {
                ins.execute(params![new_fp, new_tp])
                    .map_err(|e| e.to_string())?;
            }
        }

        rebuild_library_folder_nodes(&tx, lib_id)?;
        tx.commit().map_err(|e| e.to_string())?;
        read_app_meta(&conn)
    }
}
