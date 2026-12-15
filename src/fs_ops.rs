
use crate::path_utils::{eq_path_ignore_case, paths_same_dir};
use std::fs;
use std::path::{Component, Path, PathBuf};

#[cfg(target_os = "windows")]
fn rename_no_replace(src: &Path, dst: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn MoveFileExW(
            lp_existing_file_name: *const u16,
            lp_new_file_name: *const u16,
            dw_flags: u32,
        ) -> i32;
    }

    let mut src_w: Vec<u16> = src.as_os_str().encode_wide().collect();
    src_w.push(0);
    let mut dst_w: Vec<u16> = dst.as_os_str().encode_wide().collect();
    dst_w.push(0);

    // flags = 0: sin MOVEFILE_REPLACE_EXISTING, evita sobrescribir archivos por carrera TOCTOU.
    let ok = unsafe { MoveFileExW(src_w.as_ptr(), dst_w.as_ptr(), 0) };
    if ok != 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(not(target_os = "windows"))]
fn rename_no_replace(src: &Path, dst: &Path) -> std::io::Result<()> {
    if dst.symlink_metadata().is_ok() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "destination exists",
        ));
    }
    fs::rename(src, dst)
}

fn is_already_exists_error(err: &std::io::Error) -> bool {
    if err.kind() == std::io::ErrorKind::AlreadyExists {
        return true;
    }
    #[cfg(target_os = "windows")]
    {
        matches!(err.raw_os_error(), Some(80) | Some(183))
    }
    #[cfg(not(target_os = "windows"))]
    {
        false
    }
}

#[cfg(target_os = "windows")]
fn reveal_in_explorer_win(path: &str) -> Result<(), String> {
    use crate::path_utils::strip_win_verbatim_prefix;
    use windows::Win32::Foundation::{S_FALSE, S_OK};
    use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
    use windows::Win32::UI::Shell::{ILCreateFromPathW, ILFree, SHOpenFolderAndSelectItems};
    use windows::core::HSTRING;

    struct ComGuard(bool);
    impl Drop for ComGuard {
        fn drop(&mut self) {
            if self.0 {
                unsafe { CoUninitialize() };
            }
        }
    }

    struct PidlGuard(*mut windows::Win32::UI::Shell::Common::ITEMIDLIST);
    impl Drop for PidlGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { ILFree(Some(self.0 as *const _)) };
            }
        }
    }

    let clean = strip_win_verbatim_prefix(path);
    let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    let _com = ComGuard(hr == S_OK || hr == S_FALSE);

    let hpath = HSTRING::from(clean.as_str());
    let pidl = unsafe { ILCreateFromPathW(&hpath) };
    if !pidl.is_null() {
        let _pidl_guard = PidlGuard(pidl);
        if unsafe { SHOpenFolderAndSelectItems(pidl, None, 0) }.is_ok() {
            return Ok(());
        }
    }

    // Fallback seguro usando la ruta absoluta de %SystemRoot%\explorer.exe
    use std::os::windows::process::CommandExt;
    let explorer = std::env::var_os("SystemRoot")
        .map(|sr| PathBuf::from(sr).join("explorer.exe"))
        .unwrap_or_else(|| PathBuf::from("explorer.exe"));
    let escaped = clean.trim_end_matches('\\');
    std::process::Command::new(explorer)
        .raw_arg(format!("/select,\"{}\"", escaped))
        .spawn()
        .map_err(|e| e.to_string())?;
    Ok(())
}

pub fn reveal_in_explorer(path: &str) -> Result<(), String> {
    let target = Path::new(path);
    if !target.exists() {
        return Err("La ruta no existe en el disco.".to_string());
    }

    #[cfg(target_os = "windows")]
    {
        reveal_in_explorer_win(path)?;
    }

    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .args(["-R", path])
            .spawn()
            .map_err(|e| e.to_string())?;
    }

    #[cfg(target_os = "linux")]
    {
        let dir = if target.is_dir() {
            target
        } else {
            target.parent().unwrap_or(target)
        };
        std::process::Command::new("xdg-open")
            .arg(dir)
            .spawn()
            .map_err(|e| e.to_string())?;
    }

    Ok(())
}

fn is_cross_device_error(err: &std::io::Error) -> bool {
    if err.kind() == std::io::ErrorKind::CrossesDevices {
        return true;
    }
    #[cfg(target_os = "windows")]
    {
        err.raw_os_error() == Some(17) // ERROR_NOT_SAME_DEVICE
    }
    #[cfg(not(target_os = "windows"))]
    {
        err.raw_os_error() == Some(18) // EXDEV
    }
}

pub fn validate_single_filename(raw_name: &str) -> Result<&str, String> {
    if raw_name.contains('\0') {
        return Err("Nombre inválido.".to_string());
    }
    let trimmed = raw_name.trim();
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        return Err("Nombre inválido.".to_string());
    }
    if trimmed.chars().any(|c| c.is_control()) {
        return Err("El nombre contiene caracteres de control no permitidos.".to_string());
    }
    if trimmed.contains('/') || trimmed.contains('\\') {
        return Err("Nombre inválido.".to_string());
    }

    // Debe resolver estrictamente a un único componente de nombre normal (sin prefijos de unidad ni rutas relativas).
    let mut comps = Path::new(trimmed).components();
    match (comps.next(), comps.next()) {
        (Some(Component::Normal(_)), None) => {}
        _ => return Err("Nombre inválido.".to_string()),
    }

    #[cfg(target_os = "windows")]
    {
        const FORBIDDEN: &[char] = &['<', '>', ':', '"', '/', '\\', '|', '?', '*'];
        if trimmed.chars().any(|c| FORBIDDEN.contains(&c)) {
            return Err(
                "El nombre contiene caracteres no permitidos en Windows (< > : \" / \\ | ? *)."
                    .to_string(),
            );
        }
        if trimmed.ends_with('.') || trimmed.ends_with(' ') {
            return Err(
                "En Windows, el nombre no puede terminar con punto ni espacio.".to_string(),
            );
        }
        // Windows reserva nombres de dispositivo independientemente de la extensión ("CON.jpg", "nul.png", "COM1 .txt").
        let base = trimmed.split('.').next().unwrap_or(trimmed).trim_end();
        let upper = base.to_ascii_uppercase();
        let is_reserved = matches!(
            upper.as_str(),
            "CON"
                | "PRN"
                | "AUX"
                | "NUL"
                | "COM1"
                | "COM2"
                | "COM3"
                | "COM4"
                | "COM5"
                | "COM6"
                | "COM7"
                | "COM8"
                | "COM9"
                | "LPT1"
                | "LPT2"
                | "LPT3"
                | "LPT4"
                | "LPT5"
                | "LPT6"
                | "LPT7"
                | "LPT8"
                | "LPT9"
        );
        if is_reserved {
            return Err(format!(
                "\"{base}\" es un nombre reservado del sistema en Windows."
            ));
        }
    }

    Ok(trimmed)
}

pub fn rename_item(old_path: &str, new_name: &str) -> Result<String, String> {
    let trimmed = validate_single_filename(new_name)?;

    let source = Path::new(old_path);
    if !source.exists() {
        return Err("El elemento ya no existe.".to_string());
    }

    if source
        .file_name()
        .is_some_and(|n| n.to_string_lossy() == trimmed)
    {
        return Ok(old_path.to_string());
    }

    let Some(parent) = source.parent() else {
        return Err("No se pudo determinar la carpeta contenedora.".to_string());
    };

    let target = parent.join(trimmed);
    if target.parent() != Some(parent) {
        return Err("Nombre inválido.".to_string());
    }

    #[cfg(target_os = "windows")]
    let is_case_only_rename = source
        .file_name()
        .is_some_and(|n| eq_path_ignore_case(&n.to_string_lossy(), trimmed));
    #[cfg(not(target_os = "windows"))]
    let is_case_only_rename = false;

    if target.symlink_metadata().is_ok() && !is_case_only_rename {
        return Err("Ya existe un elemento con ese nombre.".to_string());
    }

    let res = if is_case_only_rename {
        fs::rename(source, &target)
    } else {
        rename_no_replace(source, &target)
    };
    res.map_err(|e| {
        if is_already_exists_error(&e) {
            "Ya existe un elemento con ese nombre.".to_string()
        } else {
            format!("No se pudo renombrar (puede estar en uso): {e}")
        }
    })?;

    Ok(target.to_string_lossy().to_string())
}

pub fn trash_item(path: &str) -> Result<(), String> {
    let target = Path::new(path);
    if !target.exists() {
        return Err("El elemento ya no existe.".to_string());
    }
    trash::delete(target).map_err(|e| format!("No se pudo mover a la papelera: {e}"))
}

fn unique_dest_path(dest_dir: &Path, file_name: &std::ffi::OsStr) -> Result<PathBuf, String> {
    let candidate = dest_dir.join(file_name);
    if candidate.symlink_metadata().is_err() {
        return Ok(candidate);
    }

    let path_name = Path::new(file_name);
    let stem = path_name
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "archivo".to_string());
    let ext = path_name
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default();

    for counter in 1u32..=100_000 {
        let next = dest_dir.join(format!("{stem} ({counter}){ext}"));
        if next.symlink_metadata().is_err() {
            return Ok(next);
        }
    }
    Err("Demasiados archivos duplicados con el mismo nombre en destino.".to_string())
}

fn copy_via_temp_and_move(src: &Path, dest_dir: &Path, file_name: &std::ffi::OsStr) -> Result<PathBuf, String> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = dest_dir.join(format!(".azura_move_{}_{seq}.tmp", std::process::id()));

    if let Err(copy_err) = fs::copy(src, &tmp_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("Error al copiar: {copy_err}"));
    }

    for _ in 0..32 {
        let target = match unique_dest_path(dest_dir, file_name) {
            Ok(t) => t,
            Err(e) => {
                let _ = fs::remove_file(&tmp_path);
                return Err(e);
            }
        };
        match rename_no_replace(&tmp_path, &target) {
            Ok(()) => {
                if let Err(rm_err) = fs::remove_file(src) {
                    let _ = fs::remove_file(&target);
                    return Err(format!("Error al eliminar origen: {rm_err}"));
                }
                return Ok(target);
            }
            Err(e) if is_already_exists_error(&e) => continue,
            Err(e) => {
                let _ = fs::remove_file(&tmp_path);
                return Err(format!("Error al finalizar movimiento: {e}"));
            }
        }
    }
    let _ = fs::remove_file(&tmp_path);
    Err("Demasiadas colisiones concurrentes al mover el archivo.".to_string())
}

pub fn move_item(src_path: &str, dest_dir: &str) -> Result<String, String> {
    let src = Path::new(src_path);
    let dest = Path::new(dest_dir);
    if !src.exists() || !src.is_file() {
        return Err("El archivo ya no existe.".to_string());
    }
    if !dest.exists() || !dest.is_dir() {
        return Err("La carpeta de destino no es válida.".to_string());
    }
    if src.parent().is_some_and(|p| paths_same_dir(p, dest)) {
        return Ok(src_path.to_string());
    }
    let Some(file_name) = src.file_name() else {
        return Err("Nombre de archivo inválido.".to_string());
    };
    for _ in 0..32 {
        let target = unique_dest_path(dest, file_name)?;
        match rename_no_replace(src, &target) {
            Ok(()) => return Ok(target.to_string_lossy().to_string()),
            Err(e) if is_already_exists_error(&e) => continue,
            Err(e) if is_cross_device_error(&e) => {
                let final_target = copy_via_temp_and_move(src, dest, file_name)?;
                return Ok(final_target.to_string_lossy().to_string());
            }
            Err(e) => {
                return Err(format!("No se pudo mover (puede estar en uso): {e}"));
            }
        }
    }
    Err("Demasiadas colisiones concurrentes al mover el archivo.".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn unique_temp_dir(label: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "azuramedia_test_fsops_{label}_{}_{}",
            std::process::id(),
            id
        ));
        let _ = fs::create_dir_all(&dir);
        dir
    }

    #[test]
    fn rename_item_validates_names_and_handles_collisions() {
        let dir = unique_temp_dir("rename");
        let a = dir.join("a.jpg");
        let b = dir.join("b.jpg");
        fs::write(&a, b"1").unwrap();
        fs::write(&b, b"2").unwrap();

        let a_str = a.to_string_lossy().to_string();
        assert!(rename_item(&a_str, "").is_err());
        assert!(rename_item(&a_str, "..").is_err());
        assert!(rename_item(&a_str, "sub/c.jpg").is_err());
        assert!(rename_item(&a_str, "b.jpg").is_err());

        // Same name is a no-op
        assert_eq!(rename_item(&a_str, "a.jpg").unwrap(), a_str);

        // Case-only rename on Windows
        #[cfg(target_os = "windows")]
        {
            // Rechaza prefijos de unidad, NTFS ADS, caracteres inválidos, puntos finales y nombres reservados
            for bad in [
                "D:evil.jpg",
                "C:x.jpg",
                "a.jpg:hidden",
                "a<b.jpg",
                "a>b.jpg",
                "a\"b.jpg",
                "a|b.jpg",
                "a?b.jpg",
                "a*b.jpg",
                "a\nb.jpg",
                "a\0b.jpg",
                "a.jpg.",
                "CON",
                "CON.jpg",
                "nul.png",
                "COM1.jpg",
                "lpt9.webp",
                "AUX .jpg",
            ] {
                assert!(
                    rename_item(&a_str, bad).is_err(),
                    "Debió rechazar nombre inválido Windows: {bad:?}"
                );
            }

            let renamed_case = rename_item(&a_str, "A.jpg").unwrap();
            assert!(renamed_case.ends_with("A.jpg"));
            let unicode_lower = rename_item(&renamed_case, "año.jpg").unwrap();
            let unicode_upper = rename_item(&unicode_lower, "AÑO.jpg").unwrap();
            assert!(unicode_upper.ends_with("AÑO.jpg"));
            let renamed_back = rename_item(&unicode_upper, "Foto verano 2025.edit.jpg").unwrap();
            assert!(Path::new(&renamed_back).exists());
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn move_item_handles_same_dir_and_duplicate_names() {
        let root = unique_temp_dir("move");
        let src_dir = root.join("src");
        let dst_dir = root.join("dst");
        fs::create_dir_all(&src_dir).unwrap();
        fs::create_dir_all(&dst_dir).unwrap();

        let f1 = src_dir.join("pic.jpg");
        fs::write(&f1, b"src1").unwrap();
        // Same directory move is no-op
        let same = move_item(&f1.to_string_lossy(), &src_dir.to_string_lossy()).unwrap();
        assert_eq!(same, f1.to_string_lossy());

        // Destination already has pic.jpg -> should create "pic (1).jpg"
        fs::write(dst_dir.join("pic.jpg"), b"existing").unwrap();
        let moved = move_item(&f1.to_string_lossy(), &dst_dir.to_string_lossy()).unwrap();
        assert!(moved.ends_with("pic (1).jpg"));
        assert!(Path::new(&moved).exists());
        assert!(!f1.exists());

        let _ = fs::remove_dir_all(&root);
    }
}
