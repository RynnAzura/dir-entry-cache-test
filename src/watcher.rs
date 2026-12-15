use crate::scanner::{detect_media_type, has_ignored_dir_in_rel, strip_root_prefix};
use notify::event::ModifyKind;
use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

const DEBOUNCE_QUIET_MS: u64 = 350;
const DEBOUNCE_MAX_WAIT_MS: u64 = 2000;
const MAX_INCREMENTAL_PATHS: usize = 128;

#[derive(Clone, Debug)]
pub struct FsChangedPayload {
    pub paths: Vec<String>,
    pub full_rescan: bool,
}

enum WatchMsg {
    Paths(Vec<PathBuf>),
    FullRescan,
}

type ActiveWatcher = (Vec<String>, RecommendedWatcher, Arc<AtomicBool>);

pub struct WatcherState {
    active: Mutex<Option<ActiveWatcher>>,
}

impl Default for WatcherState {
    fn default() -> Self {
        Self {
            active: Mutex::new(None),
        }
    }
}

/// Extensiones de archivos temporales o no multimedia que nunca deben disparar rescans al borrarse.
fn is_known_non_media_file_ext(ext: &str) -> bool {
    let bytes = ext.as_bytes();
    if bytes.is_empty() || bytes.len() > 12 {
        return false;
    }
    let mut buf = [0u8; 12];
    for (dst, &src) in buf.iter_mut().zip(bytes) {
        *dst = src.to_ascii_lowercase();
    }
    matches!(
        &buf[..bytes.len()],
        b"tmp"
            | b"temp"
            | b"part"
            | b"crdownload"
            | b"download"
            | b"log"
            | b"txt"
            | b"md"
            | b"json"
            | b"xml"
            | b"yaml"
            | b"yml"
            | b"toml"
            | b"ini"
            | b"cfg"
            | b"bak"
            | b"swp"
            | b"swo"
            | b"lock"
            | b"lck"
            | b"db"
            | b"db-wal"
            | b"db-shm"
            | b"sqlite"
            | b"exe"
            | b"dll"
            | b"pdb"
            | b"zip"
            | b"rar"
            | b"7z"
            | b"tar"
            | b"gz"
            | b"pdf"
            | b"doc"
            | b"docx"
            | b"xls"
            | b"xlsx"
            | b"mp3"
            | b"wav"
            | b"flac"
            | b"aac"
            | b"ogg"
            | b"m4a"
            | b"srt"
            | b"ass"
            | b"vtt"
            | b"nfo"
            | b"lnk"
            | b"url"
            | b"ds_store"
    )
}

fn classify_event(event: &notify::Event, roots: &[PathBuf]) -> Option<WatchMsg> {
    if event.need_rescan() || matches!(event.kind, EventKind::Any) {
        return Some(WatchMsg::FullRescan);
    }

    let is_remove_or_rename = matches!(
        event.kind,
        EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(_))
    );
    let is_structural = matches!(event.kind, EventKind::Create(_)) || is_remove_or_rename;
    let is_data_write = matches!(
        event.kind,
        EventKind::Modify(ModifyKind::Data(_)) | EventKind::Modify(ModifyKind::Any)
    );

    if !is_structural && !is_data_write {
        return None;
    }
    if event.paths.is_empty() {
        return Some(WatchMsg::FullRescan);
    }

    let mut relevant = Vec::new();
    for path in &event.paths {
        let Some(rel) = roots.iter().find_map(|r| strip_root_prefix(path, r)) else {
            continue;
        };

        // En borrados o renombrados una carpeta eliminada puede contener '.' (ej. "Viaje.2025")
        // y un archivo multimedia puede empezar por '.' (ej. ".cover.jpg").
        let is_folder_remove = matches!(
            event.kind,
            EventKind::Remove(notify::event::RemoveKind::Folder)
        );
        if is_remove_or_rename {
            if is_folder_remove {
                if !has_ignored_dir_in_rel(&rel, true) {
                    relevant.push(path.clone());
                }
                continue;
            }
            if has_ignored_dir_in_rel(&rel, false) {
                continue;
            }
            if let Some(ext_str) = path.extension().and_then(|e| e.to_str()) {
                if detect_media_type(ext_str).is_some() {
                    relevant.push(path.clone());
                } else if !is_known_non_media_file_ext(ext_str)
                    && !has_ignored_dir_in_rel(&rel, true)
                {
                    relevant.push(path.clone());
                }
            } else if !has_ignored_dir_in_rel(&rel, true) {
                relevant.push(path.clone());
            }
            continue;
        }

        // Sin llamadas síncronas `path.is_dir()` dentro del callback OS de `notify` (evita
        // bloquear `ReadDirectoryChangesW` en recursos de red/NAS).
        let is_folder_create = matches!(
            event.kind,
            EventKind::Create(notify::event::CreateKind::Folder)
        );
        let ext = path.extension().and_then(|e| e.to_str());

        if is_folder_create || ext.is_none() {
            if has_ignored_dir_in_rel(&rel, true) {
                continue;
            }
            if is_structural {
                relevant.push(path.clone());
            }
        } else if let Some(ext_str) = ext {
            if has_ignored_dir_in_rel(&rel, false) {
                continue;
            }
            if detect_media_type(ext_str).is_some() {
                relevant.push(path.clone());
            } else if is_structural
                && !is_known_non_media_file_ext(ext_str)
                && !has_ignored_dir_in_rel(&rel, true)
            {
                relevant.push(path.clone());
            }
        }
    }

    if relevant.is_empty() {
        None
    } else {
        Some(WatchMsg::Paths(relevant))
    }
}

impl WatcherState {
    pub fn watch_directories<F>(&self, paths: Vec<String>, on_change: F) -> Result<(), String>
    where
        F: Fn(FsChangedPayload) + Send + Sync + 'static,
    {
        let mut normalized: Vec<String> = paths
            .into_iter()
            .filter(|p| {
                let target = Path::new(p);
                target.exists() && target.is_dir()
            })
            .collect();
        normalized.sort();
        normalized.dedup();

        let mut guard = self.active.lock().map_err(|e| e.to_string())?;
        if let Some((current_paths, _, _)) = guard.as_ref()
            && current_paths == &normalized
        {
            return Ok(());
        }

        if normalized.is_empty() {
            if let Some((_, _, old_stop)) = guard.take() {
                old_stop.store(true, Ordering::Release);
            }
            return Ok(());
        }

        let mut roots_sorted: Vec<PathBuf> = normalized.iter().map(PathBuf::from).collect();
        roots_sorted.sort_by_key(|a| std::cmp::Reverse(a.as_os_str().len()));
        let watched_roots = Arc::new(roots_sorted);

        let (tx, rx) = mpsc::sync_channel::<WatchMsg>(4096);
        let overflow_rescan = Arc::new(AtomicBool::new(false));
        let overflow_cb = overflow_rescan.clone();
        let cb_roots = watched_roots.clone();
        let mut watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
            let msg = match res {
                Ok(event) => match classify_event(&event, &cb_roots) {
                    Some(m) => m,
                    None => return,
                },
                Err(_) => WatchMsg::FullRescan,
            };
            if tx.try_send(msg).is_err() {
                overflow_cb.store(true, Ordering::Release);
            }
        })
        .map_err(|e| e.to_string())?;

        let mut watched_count = 0usize;
        let mut last_watch_err: Option<String> = None;
        for dir_path in &normalized {
            match watcher.watch(Path::new(dir_path), RecursiveMode::Recursive) {
                Ok(()) => watched_count += 1,
                Err(e) => {
                    eprintln!("Error observando carpeta '{dir_path}': {e}");
                    last_watch_err = Some(e.to_string());
                }
            }
        }
        if watched_count == 0
            && let Some(err) = last_watch_err
        {
            return Err(err);
        }

        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_bg = stop_flag.clone();
        let overflow_bg = overflow_rescan;
        let callback = Arc::new(on_change);
        std::thread::Builder::new()
            .name("azura-fs-watcher".to_string())
            .spawn(move || {
                let quiet = Duration::from_millis(DEBOUNCE_QUIET_MS);
                let max_wait = Duration::from_millis(DEBOUNCE_MAX_WAIT_MS);

                while let Ok(first_msg) = rx.recv() {
                    if stop_bg.load(Ordering::Acquire) {
                        return;
                    }
                    let started = Instant::now();
                    let mut full_rescan = overflow_bg.swap(false, Ordering::AcqRel);
                    let mut dirty_paths: HashSet<PathBuf> = HashSet::new();

                    let ingest =
                        |msg: WatchMsg, full: &mut bool, set: &mut HashSet<PathBuf>| match msg {
                            WatchMsg::FullRescan => {
                                *full = true;
                                set.clear();
                            }
                            WatchMsg::Paths(list) => {
                                if !*full {
                                    for p in list {
                                        set.insert(p);
                                    }
                                    if set.len() > MAX_INCREMENTAL_PATHS {
                                        *full = true;
                                        set.clear();
                                    }
                                }
                            }
                        };

                    ingest(first_msg, &mut full_rescan, &mut dirty_paths);

                    loop {
                        if stop_bg.load(Ordering::Acquire) {
                            return;
                        }
                        if overflow_bg.swap(false, Ordering::AcqRel) {
                            full_rescan = true;
                            dirty_paths.clear();
                        }
                        let remaining = max_wait.saturating_sub(started.elapsed());
                        if remaining.is_zero() {
                            break;
                        }
                        match rx.recv_timeout(quiet.min(remaining)) {
                            Ok(next_msg) => ingest(next_msg, &mut full_rescan, &mut dirty_paths),
                            Err(mpsc::RecvTimeoutError::Timeout) => break,
                            Err(mpsc::RecvTimeoutError::Disconnected) => return,
                        }
                    }

                    if stop_bg.load(Ordering::Acquire) {
                        return;
                    }
                    if overflow_bg.swap(false, Ordering::AcqRel) {
                        full_rescan = true;
                        dirty_paths.clear();
                    }

                    let payload = FsChangedPayload {
                        paths: if full_rescan {
                            Vec::new()
                        } else {
                            dirty_paths
                                .into_iter()
                                .map(|p| p.to_string_lossy().to_string())
                                .collect()
                        },
                        full_rescan,
                    };
                    callback(payload);
                }
            })
            .map_err(|e| format!("No se pudo iniciar hilo watcher: {e}"))?;

        if let Some((_, _, old_stop)) = guard.replace((normalized, watcher, stop_flag)) {
            old_stop.store(true, Ordering::Release);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use notify::event::{CreateKind, DataChange, ModifyKind, RemoveKind, RenameMode};

    fn make_event(kind: EventKind, paths: Vec<PathBuf>) -> notify::Event {
        notify::Event {
            kind,
            paths,
            attrs: Default::default(),
        }
    }

    #[test]
    fn classify_event_filters_media_ignored_dirs_and_deleted_dotted_folders() {
        let roots = vec![PathBuf::from(r"C:\Media")];

        // Any -> FullRescan
        let ev_any = make_event(EventKind::Any, vec![]);
        assert!(matches!(classify_event(&ev_any, &roots), Some(WatchMsg::FullRescan)));

        // Valid media file created -> Paths
        let ev_img = make_event(
            EventKind::Create(CreateKind::File),
            vec![PathBuf::from(r"C:\Media\album\photo.jpg")],
        );
        assert!(matches!(classify_event(&ev_img, &roots), Some(WatchMsg::Paths(p)) if p.len() == 1));

        // Non-media file -> None
        let ev_txt = make_event(
            EventKind::Modify(ModifyKind::Data(DataChange::Content)),
            vec![PathBuf::from(r"C:\Media\album\readme.txt")],
        );
        assert!(classify_event(&ev_txt, &roots).is_none());

        // Inside ignored folder -> None
        let ev_git = make_event(
            EventKind::Create(CreateKind::File),
            vec![PathBuf::from(r"C:\Media\.git\cover.png")],
        );
        assert!(classify_event(&ev_git, &roots).is_none());

        // Deleted folder with '.' in name (non-existent on disk) -> still tracked
        let ev_del_dir = make_event(
            EventKind::Remove(RemoveKind::Any),
            vec![PathBuf::from(r"C:\Media\Viaje.2025")],
        );
        assert!(matches!(classify_event(&ev_del_dir, &roots), Some(WatchMsg::Paths(p)) if p.len() == 1));

        // Deleted folder whose name ends in a known non-media ext (e.g. "Backup.bak") -> still tracked
        let ev_del_bak_dir = make_event(
            EventKind::Remove(RemoveKind::Folder),
            vec![PathBuf::from(r"C:\Media\Backup.bak")],
        );
        assert!(matches!(
            classify_event(&ev_del_bak_dir, &roots),
            Some(WatchMsg::Paths(p)) if p.len() == 1
        ));

        // Rename inside ignored folder -> None
        let ev_ren_ign = make_event(
            EventKind::Modify(ModifyKind::Name(RenameMode::Any)),
            vec![PathBuf::from(r"C:\Media\node_modules\a.png")],
        );
        assert!(classify_event(&ev_ren_ign, &roots).is_none());

        // Event with Flag::Rescan (overflow de ReadDirectoryChangesW) -> FullRescan
        let mut ev_rescan = make_event(
            EventKind::Modify(ModifyKind::Data(DataChange::Content)),
            vec![PathBuf::from(r"C:\Media\album\photo.jpg")],
        );
        ev_rescan.attrs.set_flag(notify::event::Flag::Rescan);
        assert!(matches!(
            classify_event(&ev_rescan, &roots),
            Some(WatchMsg::FullRescan)
        ));

        // Archivo multimedia cuyo nombre empieza por '.' (ej. ".cover.jpg") borrado -> rastreado
        let ev_dot_media = make_event(
            EventKind::Remove(RemoveKind::File),
            vec![PathBuf::from(r"C:\Media\album\.cover.jpg")],
        );
        assert!(matches!(
            classify_event(&ev_dot_media, &roots),
            Some(WatchMsg::Paths(p)) if p.len() == 1
        ));

        // Archivos temporales/no-media borrados -> ignorados (evita falsos FullRescan)
        for non_media in [
            r"C:\Media\album\file.tmp",
            r"C:\Media\album\download.crdownload",
            r"C:\Media\album\debug.log",
            r"C:\Media\.git",
        ] {
            let ev = make_event(
                EventKind::Remove(RemoveKind::Any),
                vec![PathBuf::from(non_media)],
            );
            assert!(
                classify_event(&ev, &roots).is_none(),
                "No debió disparar evento para {non_media}"
            );
        }
    }
}

