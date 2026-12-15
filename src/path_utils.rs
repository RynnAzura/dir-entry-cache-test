use std::path::{Path, PathBuf};

/// Compara dos cadenas de nombre/segmento respetando insensibilidad a mayúsculas Unicode en Windows.
#[inline]
pub fn eq_path_ignore_case(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    #[cfg(target_os = "windows")]
    {
        if a.is_ascii() && b.is_ascii() {
            a.eq_ignore_ascii_case(b)
        } else {
            a.to_lowercase() == b.to_lowercase()
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        false
    }
}

/// Limpia prefijos verbatim de Windows (`\\?\`, `\\?\UNC\`), normaliza separadores a `\`
/// y colapsa barras internas duplicadas preservando el prefijo UNC `\\`.
#[cfg(target_os = "windows")]
pub fn strip_win_verbatim_prefix(raw: &str) -> String {
    let replaced = raw.replace('/', "\\");
    let stripped = if replaced.len() >= 8
        && replaced.as_bytes()[..8].eq_ignore_ascii_case(br"\\?\UNC\")
    {
        format!(r"\\{}", &replaced[8..])
    } else if let Some(rest) = replaced.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        replaced
    };

    let is_unc = stripped.starts_with(r"\\");
    let body = if is_unc {
        stripped.trim_start_matches('\\')
    } else {
        stripped.as_str()
    };

    let mut collapsed = String::with_capacity(stripped.len());
    if is_unc {
        collapsed.push_str(r"\\");
    }
    let mut prev_sep = false;
    for ch in body.chars() {
        if ch == '\\' {
            if !prev_sep {
                collapsed.push('\\');
                prev_sep = true;
            }
        } else {
            collapsed.push(ch);
            prev_sep = false;
        }
    }

    let bytes = collapsed.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        let drive = (bytes[0] as char).to_ascii_uppercase();
        let mut out = String::with_capacity(collapsed.len());
        out.push(drive);
        out.push_str(&collapsed[1..]);
        return out;
    }
    collapsed
}

#[cfg(target_os = "windows")]
fn normalize_win_dir_str(raw: &str) -> String {
    let s = strip_win_verbatim_prefix(raw);
    let bytes = s.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        let rest = s[2..].trim_end_matches('\\');
        if rest.is_empty() {
            return format!("{}:\\", &s[..1]);
        }
        return format!("{}:{}", &s[..1], rest);
    }
    let trimmed = s.trim_end_matches('\\');
    if trimmed.is_empty() && !s.is_empty() {
        "\\".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Compara si dos rutas de directorio representan la misma carpeta
/// (insensible a mayúsculas Unicode y separadores `/` vs `\` en Windows).
pub fn paths_same_dir(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    #[cfg(target_os = "windows")]
    {
        let na = normalize_win_dir_str(&a.to_string_lossy());
        let nb = normalize_win_dir_str(&b.to_string_lossy());
        eq_path_ignore_case(&na, &nb)
    }
    #[cfg(not(target_os = "windows"))]
    {
        false
    }
}

/// Extrae la ruta relativa de `path` respecto a `root`, manejando separadores mixtos
/// y case-insensitivity Unicode en Windows sin falsos positivos de prefijo ni cortes por byte.
pub fn strip_root_prefix(path: &Path, root: &Path) -> Option<PathBuf> {
    if let Ok(rel) = path.strip_prefix(root) {
        return Some(rel.to_path_buf());
    }

    #[cfg(target_os = "windows")]
    {
        let p_norm = strip_win_verbatim_prefix(&path.to_string_lossy());
        let r_norm = normalize_win_dir_str(&root.to_string_lossy());
        let r_trimmed = r_norm.trim_end_matches('\\');
        if r_trimmed.is_empty() {
            return None;
        }
        let p_trimmed = p_norm.trim_end_matches('\\');

        let r_segs: Vec<&str> = r_trimmed.split('\\').collect();
        let p_segs: Vec<&str> = p_trimmed.split('\\').collect();
        if p_segs.len() < r_segs.len() {
            return None;
        }
        for (ps, rs) in p_segs.iter().zip(r_segs.iter()) {
            if !eq_path_ignore_case(ps, rs) {
                return None;
            }
        }
        if p_segs.len() == r_segs.len() {
            return Some(PathBuf::new());
        }
        return Some(PathBuf::from(p_segs[r_segs.len()..].join("\\")));
    }

    #[cfg(not(target_os = "windows"))]
    None
}

/// Reemplaza un prefijo de directorio en disco asegurando límite de segmento y Unicode en Windows.
pub fn replace_disk_path_prefix(path: &str, old_dir: &str, new_dir: &str) -> Option<String> {
    #[cfg(target_os = "windows")]
    {
        let p_norm = strip_win_verbatim_prefix(path);
        let old_norm = normalize_win_dir_str(old_dir);
        let old_trimmed = old_norm.trim_end_matches('\\');
        if old_trimmed.is_empty() {
            return None;
        }
        let new_norm = normalize_win_dir_str(new_dir);
        let new_trimmed = new_norm.trim_end_matches('\\');

        let old_segs: Vec<&str> = old_trimmed.split('\\').collect();
        let p_segs: Vec<&str> = p_norm.split('\\').collect();
        if p_segs.len() <= old_segs.len() {
            return None;
        }
        for (ps, os) in p_segs.iter().zip(old_segs.iter()) {
            if !eq_path_ignore_case(ps, os) {
                return None;
            }
        }
        let rest = p_segs[old_segs.len()..].join("\\");
        if rest.is_empty() {
            return None;
        }
        Some(format!("{new_trimmed}\\{rest}"))
    }
    #[cfg(not(target_os = "windows"))]
    {
        let old_trimmed = old_dir.trim_end_matches('/');
        let new_trimmed = new_dir.trim_end_matches('/');
        let tail = path.strip_prefix(old_trimmed)?;
        if tail.starts_with('/') {
            Some(format!("{new_trimmed}{tail}"))
        } else {
            None
        }
    }
}

/// Reemplaza un prefijo de carpeta virtual (`lib:1/A`) asegurando límite `/`.
pub fn replace_virtual_folder_prefix(vpath: &str, old_v: &str, new_v: &str) -> Option<String> {
    if vpath == old_v {
        return Some(new_v.to_string());
    }
    let rest = vpath.strip_prefix(old_v)?;
    if rest.starts_with('/') {
        Some(format!("{new_v}{rest}"))
    } else {
        None
    }
}

/// Normaliza una ruta de directorio seleccionada para biblioteca y devuelve `(clean_path, display_name)`.
pub fn normalize_dir_path(input: &str) -> Result<(String, String), String> {
    let mut target = Path::new(input);
    if target.is_file()
        && let Some(parent) = target.parent()
    {
        target = parent;
    }
    if !target.exists() || !target.is_dir() {
        return Err("La carpeta seleccionada no existe o no es válida.".to_string());
    }

    let abs = std::path::absolute(target).unwrap_or_else(|_| target.to_path_buf());
    let raw = abs.to_string_lossy().to_string();

    #[cfg(target_os = "windows")]
    let trimmed = normalize_win_dir_str(&raw);

    #[cfg(not(target_os = "windows"))]
    let trimmed = {
        let t = raw.trim_end_matches('/');
        if t.is_empty() && !raw.is_empty() {
            "/".to_string()
        } else {
            t.to_string()
        }
    };

    let name = Path::new(&trimmed)
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| trimmed.clone());

    Ok((trimmed, name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replace_virtual_folder_prefix_respects_boundaries() {
        assert_eq!(
            replace_virtual_folder_prefix("lib:1/A", "lib:1/A", "lib:1/B"),
            Some("lib:1/B".to_string())
        );
        assert_eq!(
            replace_virtual_folder_prefix("lib:1/A/sub", "lib:1/A", "lib:1/B"),
            Some("lib:1/B/sub".to_string())
        );
        assert_eq!(
            replace_virtual_folder_prefix("lib:1/A2", "lib:1/A", "lib:1/B"),
            None
        );
    }

    #[test]
    fn replace_disk_path_prefix_respects_boundaries() {
        #[cfg(target_os = "windows")]
        {
            assert_eq!(
                replace_disk_path_prefix(r"c:\fotos\sub\a.jpg", r"C:\Fotos\", r"D:\Pics\"),
                Some(r"D:\Pics\sub\a.jpg".to_string())
            );
            assert_eq!(
                replace_disk_path_prefix(r"C:\Fotos2\a.jpg", r"C:\Fotos", r"D:\Pics"),
                None
            );
            assert!(paths_same_dir(Path::new("c:/fotos/"), Path::new(r"C:\Fotos")));
            // Unicode case-insensitivity en español y preservación de raíces C:\
            assert!(paths_same_dir(
                Path::new("C:/Álbumes/Ñandú/"),
                Path::new(r"c:\álbumes\ñandú")
            ));
            assert_eq!(normalize_win_dir_str(r"C:\\"), r"C:\");
            assert_eq!(normalize_win_dir_str("C:///"), r"C:\");
            assert_eq!(
                strip_root_prefix(Path::new(r"C:\ÁLBUM\Ñoño\a.jpg"), Path::new(r"c:\álbum")),
                Some(PathBuf::from(r"Ñoño\a.jpg"))
            );
            assert_eq!(
                replace_disk_path_prefix(
                    r"c:\álbum\foto.jpg",
                    r"C:\ÁLBUM\",
                    r"D:\Dest\",
                ),
                Some(r"D:\Dest\foto.jpg".to_string())
            );
            assert_eq!(
                strip_root_prefix(Path::new(r"C:\sub\a.jpg"), Path::new(r"C:\")),
                Some(PathBuf::from(r"sub\a.jpg"))
            );
            assert_eq!(
                strip_win_verbatim_prefix(r"\\?\c:\Fotos\\Sub\a.jpg"),
                r"C:\Fotos\Sub\a.jpg"
            );
            assert_eq!(
                strip_win_verbatim_prefix(r"\\?\UNC\server\share\\Fotos\a.jpg"),
                r"\\server\share\Fotos\a.jpg"
            );
            assert_eq!(
                strip_root_prefix(
                    Path::new(r"\\?\C:\Fotos\\Sub\a.jpg"),
                    Path::new(r"c:\fotos"),
                ),
                Some(PathBuf::from(r"Sub\a.jpg"))
            );
        }
    }
}
