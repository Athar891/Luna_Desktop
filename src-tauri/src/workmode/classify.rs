use super::scan::ScannedFile;
use crate::ollama;
use regex::Regex;
use std::collections::HashMap;
use std::sync::OnceLock;

#[derive(Debug, Clone)]
pub struct Classified {
    pub file: ScannedFile,
    /// `None` means every stage — including the LLM fallback — failed to place this
    /// file; `reason` explains why so the UI can show it as skipped rather than silently dropping it.
    pub category: Option<String>,
    pub reason: Option<String>,
}

pub const KNOWN_CATEGORIES: &[&str] =
    &["image", "screenshot", "video", "audio", "document", "receipt", "spreadsheet", "presentation", "code", "archive", "other"];

fn filename_rules() -> &'static [(Regex, &'static str)] {
    static CELL: OnceLock<Vec<(Regex, &'static str)>> = OnceLock::new();
    CELL.get_or_init(|| {
        vec![
            (Regex::new(r"(?i)screen\s?shot|scrnshot|scrn_?cap").unwrap(), "screenshot"),
            (Regex::new(r"(?i)invoice|receipt").unwrap(), "receipt"),
        ]
    })
}

fn filename_category(name: &str) -> Option<&'static str> {
    filename_rules().iter().find(|(re, _)| re.is_match(name)).map(|(_, cat)| *cat)
}

fn ext_category(ext: &str) -> Option<&'static str> {
    Some(match ext {
        "jpg" | "jpeg" | "png" | "gif" | "webp" | "heic" | "bmp" | "tiff" | "svg" => "image",
        "mp4" | "mov" | "avi" | "mkv" | "webm" | "m4v" => "video",
        "mp3" | "wav" | "m4a" | "flac" | "aac" | "ogg" => "audio",
        "pdf" | "doc" | "docx" | "txt" | "md" | "rtf" | "pages" => "document",
        "xlsx" | "xls" | "csv" | "numbers" => "spreadsheet",
        "pptx" | "ppt" | "key" => "presentation",
        "zip" | "tar" | "gz" | "rar" | "7z" => "archive",
        "js" | "ts" | "tsx" | "jsx" | "py" | "rs" | "go" | "java" | "c" | "cpp" | "html" | "css" | "json" | "sh" => "code",
        _ => return None,
    })
}

fn mime_category(mime: &str) -> Option<&'static str> {
    if mime.is_empty() {
        return None;
    }
    if mime.starts_with("image/") {
        return Some("image");
    }
    if mime.starts_with("video/") {
        return Some("video");
    }
    if mime.starts_with("audio/") {
        return Some("audio");
    }
    if mime == "application/pdf" {
        return Some("document");
    }
    if mime.contains("zip") || mime.contains("compressed") || mime.contains("archive") || mime.contains("tar") {
        return Some("archive");
    }
    None
}

fn deterministic_category(f: &ScannedFile) -> Option<&'static str> {
    filename_category(&f.name).or_else(|| ext_category(&f.ext)).or_else(|| mime_category(&f.mime))
}

/// Stages 1–3 (filename cues, extension map, magic-byte MIME) — cheap, synchronous,
/// no model call. Anything left unclassified goes to the LLM fallback stage.
fn classify_deterministic(files: &[ScannedFile]) -> (Vec<Classified>, Vec<ScannedFile>) {
    let mut classified = Vec::new();
    let mut ambiguous = Vec::new();
    for f in files {
        match deterministic_category(f) {
            Some(cat) => classified.push(Classified { file: f.clone(), category: Some(cat.into()), reason: None }),
            None => ambiguous.push(f.clone()),
        }
    }
    (classified, ambiguous)
}

fn skipped(f: &ScannedFile, reason: &str) -> Classified {
    Classified { file: f.clone(), category: None, reason: Some(reason.into()) }
}

fn extract_json_map(text: &str) -> Option<HashMap<String, String>> {
    let start = text.find('{')?;
    let end = text.rfind('}')?;
    serde_json::from_str(&text[start..=end]).ok()
}

/// One batched call classifies every still-ambiguous file at once — never asks the model
/// to enumerate paths, only to map filenames it's given to a category.
async fn classify_via_llm(client: &reqwest::Client, model: &str, files: &[ScannedFile]) -> Vec<Classified> {
    if files.is_empty() {
        return Vec::new();
    }
    let listing = files.iter().map(|f| format!("- {} (ext: {}, mime: {})", f.name, f.ext, f.mime)).collect::<Vec<_>>().join("\n");
    let categories = KNOWN_CATEGORIES.join(", ");
    let prompt = format!(
        "Classify each of these files into exactly one category from this list: {categories}.\n\
         Files:\n{listing}\n\n\
         Reply with ONLY strict JSON mapping each filename to its category, no other text: {{\"file.ext\": \"category\"}}"
    );

    let Ok(resp) = ollama::generate(client, model, &prompt).await else {
        return files.iter().map(|f| skipped(f, "Couldn't reach the local model to classify this file")).collect();
    };
    let Some(map) = extract_json_map(&resp) else {
        return files.iter().map(|f| skipped(f, "Model response wasn't valid JSON")).collect();
    };

    files
        .iter()
        .map(|f| match map.get(&f.name) {
            Some(cat) if KNOWN_CATEGORIES.contains(&cat.as_str()) => Classified { file: f.clone(), category: Some(cat.clone()), reason: None },
            _ => skipped(f, "Model couldn't confidently classify this file"),
        })
        .collect()
}

pub async fn classify(client: &reqwest::Client, model: &str, files: &[ScannedFile]) -> Vec<Classified> {
    let (mut classified, ambiguous) = classify_deterministic(files);
    classified.extend(classify_via_llm(client, model, &ambiguous).await);
    classified
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(name: &str, ext: &str, mime: &str) -> ScannedFile {
        ScannedFile { rel_path: name.into(), name: name.into(), ext: ext.into(), size: 100, modified: "2026-01-01".into(), mime: mime.into() }
    }

    #[test]
    fn extension_stage_classifies_common_types() {
        let files = vec![file("photo.jpg", "jpg", ""), file("clip.mp4", "mp4", ""), file("notes.txt", "txt", "")];
        let (classified, ambiguous) = classify_deterministic(&files);
        assert!(ambiguous.is_empty());
        assert_eq!(classified[0].category.as_deref(), Some("image"));
        assert_eq!(classified[1].category.as_deref(), Some("video"));
        assert_eq!(classified[2].category.as_deref(), Some("document"));
    }

    #[test]
    fn filename_cue_beats_generic_extension() {
        let files = vec![file("Screenshot 2026-01-01 at 9.00.00.png", "png", "")];
        let (classified, _) = classify_deterministic(&files);
        assert_eq!(classified[0].category.as_deref(), Some("screenshot"));
    }

    #[test]
    fn magic_byte_mime_covers_extensionless_files() {
        let files = vec![file("no_extension_photo", "", "image/jpeg")];
        let (classified, ambiguous) = classify_deterministic(&files);
        assert!(ambiguous.is_empty());
        assert_eq!(classified[0].category.as_deref(), Some("image"));
    }

    #[test]
    fn unrecognized_file_is_ambiguous() {
        let files = vec![file("mystery.xyz", "xyz", "")];
        let (classified, ambiguous) = classify_deterministic(&files);
        assert!(classified.is_empty());
        assert_eq!(ambiguous.len(), 1);
    }
}
