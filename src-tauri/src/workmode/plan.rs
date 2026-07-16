use super::classify::{self, Classified};
use super::validate::MAX_OPS;
use crate::ollama;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::Path;

#[derive(Debug, Deserialize)]
struct LlmIntent {
    #[serde(default)]
    categories: Vec<String>,
}

/// Every op the executor knows how to run — deliberately has no delete/remove variant.
#[derive(Debug, Clone, Serialize)]
pub struct PlannedOp {
    pub kind: String, // "mkdir" | "move"
    pub src: Option<String>,
    pub dst: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct SkippedPlan {
    pub name: String,
    pub reason: String,
}

#[derive(Debug, Serialize)]
pub struct Plan {
    pub ops: Vec<PlannedOp>,
    pub skipped: Vec<SkippedPlan>,
}

/// Extracts only the first balanced `{...}` object, tracking brace depth (and skipping
/// braces inside string literals) rather than naively spanning first-`{` to last-`}`.
/// Small models sometimes append a second, unrelated JSON blob after answering correctly
/// (observed live: phi3:mini answering right, then hallucinating a whole new scenario with
/// its own JSON) — a naive span would swallow both and fail to parse either.
/// Thin wrapper over the shared `ollama::extract_json_object` — see that function's doc comment
/// for the brace-depth-aware extraction technique itself (moved there in 12A so this module,
/// `skills::planner`, and `skills::intent` share one implementation instead of each duplicating
/// it byte-for-byte).
fn extract_json(text: &str) -> Option<LlmIntent> {
    ollama::extract_json_object(text)
}

/// Canonical destination folder for each known category — fixed and deterministic. Small
/// models are unreliable at inventing *and spelling* folder names consistently (observed
/// live: "Receipts" vs "Receits" vs "Bills and Documents" for the same category in three
/// calls), so the LLM is never asked to name anything — only to pick which categories to act on.
fn default_folder_for(category: &str) -> &'static str {
    match category {
        "image" => "Images",
        "screenshot" => "Screenshots",
        "video" => "Videos",
        "audio" => "Audio",
        "document" => "Documents",
        "receipt" => "Receipts",
        "spreadsheet" => "Spreadsheets",
        "presentation" => "Presentations",
        "code" => "Code",
        "archive" => "Archives",
        _ => "Other",
    }
}

/// Loosely matches a model-produced category word against the known vocabulary — small
/// models are inconsistent about casing and plurals ("Images" vs "image").
fn normalize_category(raw: &str) -> Option<&'static str> {
    let lower = raw.trim().to_lowercase();
    let singular = lower.strip_suffix('s').unwrap_or(&lower);
    classify::KNOWN_CATEGORIES.iter().find(|k| **k == lower || **k == singular).copied()
}

async fn request_intent(client: &reqwest::Client, model: &str, request: &str, categories_present: &[String]) -> Option<LlmIntent> {
    let cats = categories_present.join(", ");
    let prompt = format!(
        "A user wants to organize files inside one folder. Their request: \"{request}\". \
         The files present fall into these categories: {cats}. \
         Decide which of these categories the user wants organized into folders — include all of \
         them unless the request clearly limits it (e.g. \"sort my photos and videos\" means only \
         image and video, not the others). \
         Reply with ONLY strict JSON, no other text, using the exact category words listed above: \
         {{\"categories\": [\"category\", ...]}}"
    );
    ollama::generate(client, model, &prompt).await.ok().and_then(|r| extract_json(&r))
}

fn unique_name(name: &str, taken: &HashSet<String>) -> String {
    if !taken.contains(name) {
        return name.to_string();
    }
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) => (s.to_string(), format!(".{e}")),
        None => (name.to_string(), String::new()),
    };
    let mut n = 2;
    loop {
        let candidate = format!("{stem} ({n}){ext}");
        if !taken.contains(&candidate) {
            return candidate;
        }
        n += 1;
    }
}

/// Expands the LLM's small intent (which categories to organize) against the real
/// classified inventory. The model never sees or produces individual file paths, and never
/// invents a folder name — Rust owns both the file→destination assignment and the folder
/// naming, so a 3.8B model can only get "which categories" wrong, never "where exactly".
pub fn expand_intent(included_categories: &[String], files: &[Classified], existing_dirs: &HashSet<String>) -> Plan {
    let mut included: HashSet<&'static str> = HashSet::new();
    for raw in included_categories {
        if let Some(known) = normalize_category(raw) {
            included.insert(known);
        }
    }

    let mut moves = Vec::new();
    let mut skipped = Vec::new();
    let mut folder_set: HashSet<String> = HashSet::new();
    let mut used_names: HashMap<String, HashSet<String>> = HashMap::new();

    for c in files {
        if moves.len() + skipped.len() >= MAX_OPS {
            skipped.push(SkippedPlan { name: c.file.name.clone(), reason: "Plan size limit reached".into() });
            continue;
        }
        let Some(cat) = &c.category else {
            skipped.push(SkippedPlan { name: c.file.name.clone(), reason: c.reason.clone().unwrap_or_else(|| "Couldn't classify".into()) });
            continue;
        };
        let Some(known) = normalize_category(cat) else {
            skipped.push(SkippedPlan { name: c.file.name.clone(), reason: format!("Unrecognized category \"{cat}\"") });
            continue;
        };
        if !included.contains(known) {
            skipped.push(SkippedPlan { name: c.file.name.clone(), reason: format!("\"{known}\" files weren't included in this request") });
            continue;
        }

        let folder = default_folder_for(known).to_string();
        folder_set.insert(folder.clone());

        let taken = used_names.entry(folder.clone()).or_default();
        let dest_name = unique_name(&c.file.name, taken);
        taken.insert(dest_name.clone());

        moves.push(PlannedOp { kind: "move".into(), src: Some(c.file.rel_path.clone()), dst: format!("{folder}/{dest_name}") });
    }

    let mut ops: Vec<PlannedOp> =
        folder_set.into_iter().filter(|f| !existing_dirs.contains(f)).map(|f| PlannedOp { kind: "mkdir".into(), src: None, dst: f }).collect();
    ops.append(&mut moves);

    Plan { ops, skipped }
}

fn existing_top_level_dirs(root: &Path) -> HashSet<String> {
    let mut out = HashSet::new();
    if let Ok(rd) = std::fs::read_dir(root) {
        for entry in rd.flatten() {
            if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                out.insert(entry.file_name().to_string_lossy().to_string());
            }
        }
    }
    out
}

pub async fn plan(client: &reqwest::Client, model: &str, root: &Path, request: &str, files: &[Classified]) -> Plan {
    let categories_present: Vec<String> = {
        let mut set: HashSet<String> = HashSet::new();
        for f in files {
            if let Some(c) = &f.category {
                set.insert(c.clone());
            }
        }
        let mut v: Vec<String> = set.into_iter().collect();
        v.sort();
        v
    };

    let existing_dirs = existing_top_level_dirs(root);

    // Small models occasionally pick zero usable categories (garbled words that don't
    // normalize to anything known) — retry once before giving up, same "validate, retry
    // once" pattern used elsewhere in this codebase (e.g. guidance steps).
    for attempt in 0..2 {
        if let Some(intent) = request_intent(client, model, request, &categories_present).await {
            let plan = expand_intent(&intent.categories, files, &existing_dirs);
            let has_any_placement = !categories_present.is_empty() && plan.ops.iter().any(|o| o.kind == "move");
            if has_any_placement || attempt == 1 {
                return plan;
            }
        }
    }

    // Model never produced a usable selection after two tries — default to organizing
    // every present category rather than doing nothing at all; a reasonable literal
    // reading of "organize these files", and the user still reviews it in Preview Mode.
    if !categories_present.is_empty() {
        return expand_intent(&categories_present, files, &existing_dirs);
    }

    Plan {
        ops: Vec::new(),
        skipped: files.iter().map(|f| SkippedPlan { name: f.file.name.clone(), reason: "Couldn't generate an organizing plan".into() }).collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workmode::scan::ScannedFile;

    #[test]
    fn extract_json_ignores_a_hallucinated_second_block() {
        // Regression: a live phi3:mini response answered correctly, then appended an
        // entirely separate hallucinated scenario with its own JSON object. A naive
        // first-`{`-to-last-`}` span would corrupt the parse by swallowing both.
        let text = r#"```json
{"categories": ["image", "receipt"]}
```
Here's a trickier example: {"categories": ["something else"], "excluded_category": ["x"]}"#;
        let intent = extract_json(text).unwrap();
        assert_eq!(intent.categories, vec!["image".to_string(), "receipt".to_string()]);
    }

    #[test]
    fn extract_json_ignores_braces_inside_string_values() {
        let text = r#"{"categories": ["look { at this }"]}"#;
        let intent = extract_json(text).unwrap();
        assert_eq!(intent.categories, vec!["look { at this }".to_string()]);
    }

    fn classified(rel_path: &str, category: Option<&str>) -> Classified {
        let name = Path::new(rel_path).file_name().and_then(|n| n.to_str()).unwrap_or(rel_path).to_string();
        Classified {
            file: ScannedFile { rel_path: rel_path.into(), name, ext: "".into(), size: 10, modified: "2026-01-01".into(), mime: "".into() },
            category: category.map(String::from),
            reason: if category.is_none() { Some("Couldn't classify".into()) } else { None },
        }
    }

    #[test]
    fn expands_included_categories_into_mkdir_and_move_ops() {
        let files = vec![classified("a.jpg", Some("image")), classified("b.mp4", Some("video"))];
        let plan = expand_intent(&["image".into(), "video".into()], &files, &HashSet::new());

        assert_eq!(plan.skipped.len(), 0);
        let mkdirs: Vec<_> = plan.ops.iter().filter(|o| o.kind == "mkdir").collect();
        assert_eq!(mkdirs.len(), 2);
        let moves: Vec<_> = plan.ops.iter().filter(|o| o.kind == "move").collect();
        assert_eq!(moves.len(), 2);
        assert!(moves.iter().any(|o| o.dst == "Images/a.jpg"));
        assert!(moves.iter().any(|o| o.dst == "Videos/b.mp4"));
    }

    #[test]
    fn skips_mkdir_for_already_existing_folder() {
        let files = vec![classified("a.jpg", Some("image"))];
        let existing = HashSet::from(["Images".to_string()]);
        let plan = expand_intent(&["image".into()], &files, &existing);
        assert!(plan.ops.iter().all(|o| o.kind != "mkdir"));
    }

    #[test]
    fn unclassified_file_is_skipped_with_reason() {
        let files = vec![classified("mystery.xyz", None)];
        let plan = expand_intent(&["other".into()], &files, &HashSet::new());
        assert_eq!(plan.skipped.len(), 1);
        assert!(plan.ops.iter().all(|o| o.kind != "move"));
    }

    #[test]
    fn category_not_included_in_request_is_skipped() {
        let files = vec![classified("a.jpg", Some("image")), classified("b.txt", Some("document"))];
        let plan = expand_intent(&["image".into()], &files, &HashSet::new());
        assert!(plan.ops.iter().any(|o| o.kind == "move" && o.dst == "Images/a.jpg"));
        assert!(plan.skipped.iter().any(|s| s.name == "b.txt"));
    }

    #[test]
    fn name_collisions_in_same_folder_are_auto_suffixed() {
        let files = vec![classified("a.jpg", Some("image")), classified("dup/a.jpg", Some("image"))];
        let plan = expand_intent(&["image".into()], &files, &HashSet::new());
        let moves: Vec<_> = plan.ops.iter().filter(|o| o.kind == "move").map(|o| o.dst.clone()).collect();
        assert!(moves.contains(&"Images/a.jpg".to_string()));
        assert!(moves.contains(&"Images/a (2).jpg".to_string()));
    }

    #[test]
    fn category_word_casing_and_plurals_from_model_are_normalized() {
        // Small models are inconsistent about casing and plurals ("Images" vs "image") —
        // matching must tolerate both (regression: a live run against phi3:mini returned
        // descriptive phrases instead of the literal category word in the worst cases,
        // but casing/plural drift on the literal word is the common case to guard against).
        let files = vec![classified("a.jpg", Some("image"))];
        let plan = expand_intent(&["Images".into()], &files, &HashSet::new());
        assert_eq!(plan.skipped.len(), 0);
        assert!(plan.ops.iter().any(|o| o.kind == "move" && o.dst == "Images/a.jpg"));
    }

    #[test]
    fn folder_destination_is_deterministic_regardless_of_model_output() {
        // The model no longer names folders at all — only picks categories — so the same
        // category always lands in the same canonical folder.
        assert_eq!(default_folder_for("image"), "Images");
        assert_eq!(default_folder_for("video"), "Videos");
        assert_eq!(default_folder_for("receipt"), "Receipts");
        assert_eq!(default_folder_for("document"), "Documents");
    }

    #[test]
    fn garbled_category_words_from_model_yield_no_placements() {
        // Regression: phi3:mini sometimes invents descriptive phrases ("Bills and
        // Documents") instead of reusing the given category vocabulary at all. Those don't
        // normalize to anything known, so the file is skipped rather than misplaced —
        // `plan()`'s all-categories fallback (not exercised here) is what recovers this case.
        let files = vec![classified("a.jpg", Some("image"))];
        let plan = expand_intent(&["Photos and Graphics".into()], &files, &HashSet::new());
        assert!(plan.ops.iter().all(|o| o.kind != "move"));
        assert_eq!(plan.skipped.len(), 1);
    }
}
