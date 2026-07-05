use serde::Serialize;
use std::path::Path;
use std::time::SystemTime;

#[derive(Serialize, Clone)]
pub struct FileEntry {
    pub name: String,
    pub is_folder: bool,
    pub category: String,
    pub size: u64,
    pub modified: String,
    pub item_count: Option<usize>,
}

#[derive(Serialize)]
pub struct FolderListing {
    pub entries: Vec<FileEntry>,
    pub total_items: usize,
    pub total_size: u64,
    pub category_counts: Vec<(String, usize)>,
    pub summary_line: String,
}

fn category_for_ext(ext: &str) -> &'static str {
    match ext.to_lowercase().as_str() {
        "pdf" => "PDF",
        "doc" | "docx" => "Document",
        "md" | "txt" => "Text",
        "xlsx" | "xls" | "csv" => "Spreadsheet",
        "pptx" | "ppt" | "key" => "Presentation",
        "jpg" | "jpeg" | "png" | "gif" | "webp" | "heic" => "Image",
        "js" | "ts" | "tsx" | "jsx" | "py" | "rs" | "go" | "java" | "c" | "cpp" | "html" | "css" | "json" => "Code",
        _ => "File",
    }
}

fn format_date(t: SystemTime) -> String {
    let datetime: chrono::DateTime<chrono::Local> = t.into();
    datetime.format("%Y-%m-%d").to_string()
}

pub fn format_size(b: u64) -> String {
    if b < 1024 {
        format!("{b} B")
    } else if b < 1024 * 1024 {
        format!("{:.0} KB", b as f64 / 1024.0)
    } else {
        format!("{:.1} MB", b as f64 / (1024.0 * 1024.0))
    }
}

/// Bounded-depth recursive stats for a folder, so large trees don't hang the scan.
fn folder_stats(path: &Path, max_depth: usize) -> (usize, u64, Option<SystemTime>) {
    fn walk(path: &Path, depth: usize, max_depth: usize, count: &mut usize, size: &mut u64, newest: &mut Option<SystemTime>) {
        let Ok(rd) = std::fs::read_dir(path) else { return };
        for entry in rd.flatten() {
            let Ok(meta) = entry.metadata() else { continue };
            *count += 1;
            if meta.is_dir() {
                if depth < max_depth {
                    walk(&entry.path(), depth + 1, max_depth, count, size, newest);
                }
            } else {
                *size += meta.len();
                if let Ok(modified) = meta.modified() {
                    if newest.is_none_or(|n| modified > n) {
                        *newest = Some(modified);
                    }
                }
            }
        }
    }
    let (mut count, mut size, mut newest) = (0usize, 0u64, None);
    walk(path, 0, max_depth, &mut count, &mut size, &mut newest);
    (count, size, newest)
}

pub fn list_directory(root: &Path, sort_field: &str, sort_dir: &str) -> Result<FolderListing, String> {
    let rd = std::fs::read_dir(root).map_err(|e| e.to_string())?;
    let mut entries = Vec::new();

    for entry in rd.flatten() {
        let Ok(meta) = entry.metadata() else { continue };
        let name = entry.file_name().to_string_lossy().to_string();
        if meta.is_dir() {
            let (item_count, size, newest) = folder_stats(&entry.path(), 3);
            entries.push(FileEntry {
                name,
                is_folder: true,
                category: "Folder".into(),
                size,
                modified: newest.map(format_date).unwrap_or_else(|| "—".into()),
                item_count: Some(item_count),
            });
        } else {
            let ext = entry.path().extension().and_then(|e| e.to_str()).unwrap_or("").to_string();
            let modified = meta.modified().map(format_date).unwrap_or_else(|_| "—".into());
            entries.push(FileEntry { name, is_folder: false, category: category_for_ext(&ext).into(), size: meta.len(), modified, item_count: None });
        }
    }

    entries.sort_by(|a, b| {
        if a.is_folder != b.is_folder {
            return if a.is_folder { std::cmp::Ordering::Less } else { std::cmp::Ordering::Greater };
        }
        let ord = match sort_field {
            "size" => a.size.cmp(&b.size),
            "date" => a.modified.cmp(&b.modified),
            "type" => a.category.cmp(&b.category).then(a.name.to_lowercase().cmp(&b.name.to_lowercase())),
            _ => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
        };
        if sort_dir == "desc" {
            ord.reverse()
        } else {
            ord
        }
    });

    let total_items = entries.len();
    let total_size: u64 = entries.iter().map(|e| e.size).sum();

    let mut category_counts: Vec<(String, usize)> = Vec::new();
    for e in &entries {
        match category_counts.iter_mut().find(|(cat, _)| cat == &e.category) {
            Some(c) => c.1 += 1,
            None => category_counts.push((e.category.clone(), 1)),
        }
    }
    category_counts.sort_by(|a, b| b.1.cmp(&a.1));

    let summary_line = build_summary_line(&entries, total_items, &category_counts);

    Ok(FolderListing { entries, total_items, total_size, category_counts, summary_line })
}

fn build_summary_line(entries: &[FileEntry], total_items: usize, category_counts: &[(String, usize)]) -> String {
    if total_items == 0 {
        return "This folder is empty.".to_string();
    }
    let desc = category_counts
        .iter()
        .take(2)
        .map(|(c, n)| format!("{n} {}{}", c.to_lowercase(), if *n == 1 { "" } else { "s" }))
        .collect::<Vec<_>>()
        .join(", ");
    let mut line = format!("Luna sees {total_items} item{} here — {desc}", if total_items == 1 { "" } else { "s" });
    if let Some(l) = entries.iter().filter(|e| !e.is_folder).max_by_key(|e| e.size) {
        line.push_str(&format!(". Largest is {} ({})", l.name, format_size(l.size)));
    }
    if let Some(n) = entries.iter().max_by_key(|e| e.modified.clone()) {
        line.push_str(&format!(". Most recent: {} on {}.", n.name, n.modified));
    } else {
        line.push('.');
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("luna_test_{name}_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn category_mapping() {
        assert_eq!(category_for_ext("PDF"), "PDF");
        assert_eq!(category_for_ext("md"), "Text");
        assert_eq!(category_for_ext("xyz"), "File");
    }

    #[test]
    fn format_size_thresholds() {
        assert_eq!(format_size(500), "500 B");
        assert_eq!(format_size(2048), "2 KB");
        assert!(format_size(5 * 1024 * 1024).ends_with("MB"));
    }

    #[test]
    fn empty_folder_reports_empty() {
        let dir = temp_dir("empty");
        let listing = list_directory(&dir, "name", "asc").unwrap();
        assert_eq!(listing.total_items, 0);
        assert_eq!(listing.summary_line, "This folder is empty.");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn folders_sort_before_files_and_name_sort_works() {
        let dir = temp_dir("sort");
        fs::write(dir.join("b.txt"), "hello").unwrap();
        fs::write(dir.join("a.txt"), "hi").unwrap();
        fs::create_dir(dir.join("zzz_folder")).unwrap();
        let listing = list_directory(&dir, "name", "asc").unwrap();
        assert_eq!(listing.entries[0].name, "zzz_folder");
        assert!(listing.entries[0].is_folder);
        assert_eq!(listing.entries[1].name, "a.txt");
        assert_eq!(listing.entries[2].name, "b.txt");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn size_sort_desc_orders_largest_first() {
        let dir = temp_dir("size");
        fs::write(dir.join("small.txt"), "a").unwrap();
        fs::write(dir.join("big.txt"), "a".repeat(1000)).unwrap();
        let listing = list_directory(&dir, "size", "desc").unwrap();
        assert_eq!(listing.entries[0].name, "big.txt");
        fs::remove_dir_all(&dir).unwrap();
    }
}
