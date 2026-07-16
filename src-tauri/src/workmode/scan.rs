use serde::Serialize;
use std::path::Path;
use std::time::SystemTime;

#[derive(Debug, Clone, Serialize)]
pub struct ScannedFile {
    pub rel_path: String,
    pub name: String,
    pub ext: String,
    pub size: u64,
    pub modified: String,
    pub mime: String,
}

fn format_date(t: SystemTime) -> String {
    let datetime: chrono::DateTime<chrono::Local> = t.into();
    datetime.format("%Y-%m-%d").to_string()
}

/// Magic-byte sniff (falls back to "" when the format isn't recognized — extensionless
/// or exotic files still get classified downstream via extension/filename cues).
fn sniff_mime(path: &Path) -> String {
    infer::get_from_path(path).ok().flatten().map(|t| t.mime_type().to_string()).unwrap_or_default()
}

/// Bounded-depth scan of a granted root, producing the inventory the classifier and
/// planner work from. Skips unreadable entries rather than failing the whole scan.
pub fn scan(root: &Path) -> Result<Vec<ScannedFile>, String> {
    if !root.is_dir() {
        return Err("That folder doesn't exist anymore".into());
    }
    let mut out = Vec::new();
    for entry in walkdir::WalkDir::new(root).max_depth(6).into_iter().filter_map(|e| e.ok()) {
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        let Ok(rel) = path.strip_prefix(root) else { continue };
        let Ok(meta) = entry.metadata() else { continue };

        let name = entry.file_name().to_string_lossy().to_string();
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_lowercase();
        let modified = meta.modified().map(format_date).unwrap_or_else(|_| "—".into());

        out.push(ScannedFile {
            rel_path: rel.to_string_lossy().replace('\\', "/"),
            name,
            ext,
            size: meta.len(),
            modified,
            mime: sniff_mime(path),
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("luna_workmode_scan_{name}_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn scans_nested_files_with_rel_paths() {
        let dir = temp_dir("nested");
        fs::write(dir.join("a.txt"), "hi").unwrap();
        fs::create_dir(dir.join("sub")).unwrap();
        fs::write(dir.join("sub").join("b.txt"), "hi").unwrap();

        let files = scan(&dir).unwrap();
        let mut rels: Vec<_> = files.iter().map(|f| f.rel_path.clone()).collect();
        rels.sort();
        assert_eq!(rels, vec!["a.txt", "sub/b.txt"]);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn sniffs_magic_bytes_for_extensionless_jpeg() {
        let dir = temp_dir("magic");
        // Minimal real JPEG header (SOI + APP0), enough for `infer` to recognize.
        let jpeg_bytes: [u8; 4] = [0xFF, 0xD8, 0xFF, 0xE0];
        fs::write(dir.join("no_extension_photo"), jpeg_bytes).unwrap();

        let files = scan(&dir).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].ext, "");
        assert_eq!(files[0].mime, "image/jpeg");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn missing_root_is_an_error() {
        let dir = std::env::temp_dir().join(format!("luna_workmode_missing_{}", uuid::Uuid::new_v4()));
        assert!(scan(&dir).is_err());
    }
}
