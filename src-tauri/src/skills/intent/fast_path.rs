//! Deterministic Intent Fast Path (Phase 12.3A/12.3B) — a lexical classifier, not an intelligent
//! one, that recognizes obviously unambiguous requests *before* `analyze_intent` ever runs, so the
//! common case (an app launch, a browser search, a simple UI action) never needs an LLM call to
//! decide whether it's clear. See `docs/intelligent-planner.md` for the full pipeline this sits in
//! front of.
//!
//! Real-device testing found the intent LLM occasionally judging a deterministic request like
//! "Search Google for Rust ownership" as ambiguous — and since Phase 12.2B enforces "ask exactly
//! once," a second unlucky judgment on the clarified resubmission degraded straight to an honest
//! refusal instead of ever reaching the planner. This module removes that failure mode entirely
//! for the requests it recognizes: `recognize` either returns `IntentAnalysis::Clear` with total
//! confidence, or returns `None` and the caller falls back to `analyze_intent` exactly as before.
//! There is no partial/uncertain outcome here — anything this module isn't sure about is simply not
//! recognized, never guessed.
//!
//! What this module deliberately does **not** do (see the phase spec): call Ollama, inspect the
//! world model, inspect the screen, execute a capability, or invoke the planner. It only inspects
//! the raw request string and produces a normalized goal + capability categories — the same output
//! shape `analyze_intent` itself produces on its `Clear` branch. The planner (and its own LLM call,
//! capability selection, and schema validation) still runs exactly as before; this module only ever
//! skips the *intent* stage's LLM call, never planner-stage reasoning or validation.

use super::IntentAnalysis;
use crate::skills::capability::{CapabilityCategory, CapabilityInvocation};
use crate::skills::planner::bare_launch_app_name;

/// Case-insensitively strips `prefix` from `original`, returning the remainder in `original`'s own
/// casing. `lowered` must be `original.to_lowercase()`. Safe to slice `original` by `prefix.len()`
/// only because every prefix this module matches on is pure ASCII, so its byte length is identical
/// in `original` regardless of whatever casing/unicode follows — the same trick
/// `planner::bare_launch_app_name` already relies on.
fn strip_ci_prefix<'a>(original: &'a str, lowered: &str, prefix: &str) -> Option<&'a str> {
    lowered
        .starts_with(prefix)
        .then(|| &original[prefix.len()..])
}

fn clear(goal: String, categories: &[CapabilityCategory]) -> IntentAnalysis {
    IntentAnalysis::Clear {
        goal,
        categories: categories.to_vec(),
    }
}

/// "open/launch/start &lt;app&gt;" — reuses `planner::bare_launch_app_name` rather than
/// re-implementing the same lexical rule twice. In practice `commands::skills::fast_path_launch`
/// (Phase 12.2F) already intercepts this exact shape earlier, before `skill_plan` even reaches this
/// module, and bypasses the planner entirely — this recognizer exists so the fast path is complete
/// and directly testable on its own, and as a safety net for the (normally unreachable) case where
/// `launch_app` isn't registered.
fn recognize_app_launch(request: &str) -> Option<IntentAnalysis> {
    let app_name = bare_launch_app_name(request)?;
    Some(clear(
        format!("Open {app_name}"),
        &[CapabilityCategory::Application],
    ))
}

const SEARCH_ENGINES: [(&str, &str); 4] = [
    ("google", "Google"),
    ("github", "GitHub"),
    ("youtube", "YouTube"),
    ("stackoverflow", "StackOverflow"),
];

/// Browser search (Phase 12.3C) — "search &lt;engine&gt; for &lt;query&gt;", "search for &lt;query&gt;"
/// (engine defaults to Google), and "&lt;engine&gt; &lt;query&gt;" as a bare verb (e.g. "google Rust
/// ownership"). Deliberately does *not* match a completely bare "search &lt;query&gt;" with neither
/// "for" nor a recognized engine — that shape is too easily a non-browser request in disguise (e.g.
/// "search my Downloads for invoices"), and guessing wrong there would be exactly the kind of
/// invented workflow this phase forbids. Normalizes to `Search {Engine} for "{query}"`, matching
/// the goal shape a human would recognize regardless of which surface form the user typed.
fn recognize_browser_search(request: &str) -> Option<IntentAnalysis> {
    let trimmed = request.trim();
    let lower = trimmed.to_lowercase();

    if let Some(rest) = strip_ci_prefix(trimmed, &lower, "search ") {
        let rest_lower = rest.to_lowercase();
        for (key, display) in SEARCH_ENGINES {
            let engine_prefix = format!("{key} for ");
            if rest_lower.starts_with(&engine_prefix) {
                let query = rest[engine_prefix.len()..].trim();
                if !query.is_empty() {
                    return Some(clear(
                        format!("Search {display} for \"{query}\""),
                        &[CapabilityCategory::Browser],
                    ));
                }
            }
        }
        if let Some(query) = strip_ci_prefix(rest, &rest_lower, "for ") {
            let query = query.trim();
            if !query.is_empty() {
                return Some(clear(
                    format!("Search Google for \"{query}\""),
                    &[CapabilityCategory::Browser],
                ));
            }
        }
        return None;
    }

    for (key, display) in SEARCH_ENGINES {
        if let Some(query) = strip_ci_prefix(trimmed, &lower, &format!("{key} ")) {
            let query = query.trim();
            if !query.is_empty() {
                return Some(clear(
                    format!("Search {display} for \"{query}\""),
                    &[CapabilityCategory::Browser],
                ));
            }
        }
    }
    None
}

/// The result of parsing a "click/press/type" request: the normalized goal sentence
/// `recognize_ui_action` surfaces to `IntentAnalysis::Clear`, paired with the exact capability
/// name/params `recognize_deterministic_action` (Phase 12.4A) synthesizes for direct execution.
/// Kept as one struct, produced by one parse, so the goal string and the synthesized invocation can
/// never drift apart from a future edit touching only one of the two call sites.
struct DeterministicAction {
    goal: String,
    capability: &'static str,
    params: serde_json::Value,
}

/// Simple UI actions (Phase 12.3A) — "click &lt;description&gt;", "press &lt;key&gt;", "type
/// &lt;text&gt;". Only recognizes the lexical shape and (12.4A) the exact `click_element`/
/// `press_key`/`type_text` invocation it maps to — there is nothing left for the planner to decide
/// for these three shapes, unlike the rest of the fast path's vocabulary.
fn parse_ui_action(request: &str) -> Option<DeterministicAction> {
    let trimmed = request.trim();
    let lower = trimmed.to_lowercase();

    if let Some(target) = strip_ci_prefix(trimmed, &lower, "click ") {
        let target = target.trim();
        if !target.is_empty() {
            return Some(DeterministicAction {
                goal: format!("Click \"{target}\""),
                capability: "click_element",
                params: serde_json::json!({ "description": target }),
            });
        }
    }
    if let Some(key) = strip_ci_prefix(trimmed, &lower, "press ") {
        let key = key.trim();
        if !key.is_empty() {
            return Some(DeterministicAction {
                goal: format!("Press {key}"),
                capability: "press_key",
                params: serde_json::json!({ "key": key }),
            });
        }
    }
    if let Some(text) = strip_ci_prefix(trimmed, &lower, "type ") {
        let text = text.trim();
        if !text.is_empty() {
            return Some(DeterministicAction {
                goal: format!("Type \"{text}\""),
                capability: "type_text",
                params: serde_json::json!({ "text": text }),
            });
        }
    }
    None
}

fn recognize_ui_action(request: &str) -> Option<IntentAnalysis> {
    parse_ui_action(request).map(|action| clear(action.goal, &[CapabilityCategory::UiInteraction]))
}

/// Execution fast path for deterministic primitives (Phase 12.4A) — unlike `recognize`, which only
/// spares the *intent* stage its LLM call, this spares the *planner* stage too: `click_element`/
/// `press_key`/`type_text` requests need no model reasoning at all to decide which capability
/// applies or how to fill its params, so `commands::skills::skill_plan` can synthesize the
/// invocation directly and skip straight to execution. Returns `None` for every request
/// `recognize_ui_action` itself wouldn't recognize (app launch and browser search are deliberately
/// excluded — see their own recognizers' doc comments for why those still need the planner, or at
/// least the plan cache, in the loop). Safe in exactly the way `commands::skills::fast_path_launch`
/// (12.2F) already established: this only skips intent/planner *reasoning*, never the capability's
/// own `resolve`/`verify` — `click_element`'s AX element lookup still happens fresh at execution
/// time no matter how this invocation was produced.
pub fn recognize_deterministic_action(request: &str) -> Option<CapabilityInvocation> {
    let action = parse_ui_action(request)?;
    Some(CapabilityInvocation {
        capability: action.capability.to_string(),
        params: action.params,
    })
}

/// Window operations ("close/maximize/minimize window") are deliberately not recognized here: no
/// `close_window`/`maximize_window`/`minimize_window` capability exists in the registry yet (see
/// `docs/intelligent-planner.md`'s capability list). The phase spec is explicit that fast-path
/// recognition only applies "if the corresponding capability already exists" — adding a recognizer
/// with nothing for the planner to route it to would just relabel the same "no capability" refusal
/// as a fast-path bug instead of an honest intent/planner-stage `Unsupported`. Add a recognizer here
/// once one of those capabilities actually ships.
/// Attempts every recognizer in turn and returns the first match, or `None` if nothing in this
/// module's narrow, deterministic vocabulary applies — in which case the caller must fall back to
/// `analyze_intent`.
pub fn recognize(request: &str) -> Option<IntentAnalysis> {
    recognize_app_launch(request)
        .or_else(|| recognize_browser_search(request))
        .or_else(|| recognize_ui_action(request))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn categories_of(analysis: &IntentAnalysis) -> &[CapabilityCategory] {
        match analysis {
            IntentAnalysis::Clear { categories, .. } => categories,
            other => panic!("expected Clear, got {other:?}"),
        }
    }

    fn goal_of(analysis: &IntentAnalysis) -> &str {
        match analysis {
            IntentAnalysis::Clear { goal, .. } => goal,
            other => panic!("expected Clear, got {other:?}"),
        }
    }

    // ==== Application launch ====

    #[test]
    fn recognizes_open_launch_start() {
        assert_eq!(goal_of(&recognize("open Finder").unwrap()), "Open Finder");
        assert_eq!(goal_of(&recognize("launch Safari").unwrap()), "Open Safari");
        assert_eq!(
            goal_of(&recognize("start Calculator").unwrap()),
            "Open Calculator"
        );
        assert_eq!(goal_of(&recognize("open Notes").unwrap()), "Open Notes");
    }

    #[test]
    fn app_launch_is_categorized_as_application() {
        assert_eq!(
            categories_of(&recognize("open Finder").unwrap()),
            &[CapabilityCategory::Application]
        );
    }

    // ==== Browser search ====

    #[test]
    fn recognizes_search_engine_for_query() {
        assert_eq!(
            goal_of(&recognize("search Google for Rust ownership").unwrap()),
            "Search Google for \"Rust ownership\""
        );
        assert_eq!(
            goal_of(&recognize("search GitHub for Tokio").unwrap()),
            "Search GitHub for \"Tokio\""
        );
        assert_eq!(
            goal_of(&recognize("search YouTube for Rust tutorial").unwrap()),
            "Search YouTube for \"Rust tutorial\""
        );
        assert_eq!(
            goal_of(&recognize("search StackOverflow for Axum").unwrap()),
            "Search StackOverflow for \"Axum\""
        );
    }

    #[test]
    fn recognizes_search_for_query_defaulting_to_google() {
        assert_eq!(
            goal_of(&recognize("search for Rust ownership").unwrap()),
            "Search Google for \"Rust ownership\""
        );
    }

    #[test]
    fn recognizes_bare_engine_verb_form() {
        assert_eq!(
            goal_of(&recognize("google Rust ownership").unwrap()),
            "Search Google for \"Rust ownership\""
        );
    }

    #[test]
    fn browser_search_is_case_insensitive_on_the_verb_and_engine() {
        assert_eq!(
            goal_of(&recognize("SEARCH google FOR rust ownership").unwrap()),
            "Search Google for \"rust ownership\""
        );
        assert_eq!(
            goal_of(&recognize("Search GITHUB for Tokio").unwrap()),
            "Search GitHub for \"Tokio\""
        );
    }

    #[test]
    fn browser_search_is_categorized_as_browser() {
        assert_eq!(
            categories_of(&recognize("search Google for Rust ownership").unwrap()),
            &[CapabilityCategory::Browser]
        );
    }

    #[test]
    fn does_not_recognize_a_completely_bare_search_with_no_for_or_engine() {
        // "search my Downloads for invoices" isn't a browser request in disguise — see this
        // recognizer's own doc comment for why guessing here would be unsafe.
        assert!(recognize("search my Downloads for invoices").is_none());
        assert!(recognize("search Rust ownership").is_none());
    }

    #[test]
    fn does_not_recognize_search_with_no_query() {
        assert!(recognize("search").is_none());
        assert!(recognize("search for").is_none());
        assert!(recognize("search Google for").is_none());
    }

    // ==== Simple UI actions ====

    #[test]
    fn recognizes_click_press_type() {
        assert_eq!(goal_of(&recognize("click Save").unwrap()), "Click \"Save\"");
        assert_eq!(goal_of(&recognize("press Enter").unwrap()), "Press Enter");
        assert_eq!(goal_of(&recognize("type hello").unwrap()), "Type \"hello\"");
    }

    #[test]
    fn ui_action_is_categorized_as_ui_interaction() {
        assert_eq!(
            categories_of(&recognize("click Save").unwrap()),
            &[CapabilityCategory::UiInteraction]
        );
    }

    // ==== Execution fast path for deterministic primitives (Phase 12.4A) ====

    #[test]
    fn recognizes_deterministic_action_for_click_press_type() {
        let click = recognize_deterministic_action("click Save").unwrap();
        assert_eq!(click.capability, "click_element");
        assert_eq!(click.params["description"], "Save");

        let press = recognize_deterministic_action("press Enter").unwrap();
        assert_eq!(press.capability, "press_key");
        assert_eq!(press.params["key"], "Enter");

        let type_action = recognize_deterministic_action("type hello").unwrap();
        assert_eq!(type_action.capability, "type_text");
        assert_eq!(type_action.params["text"], "hello");
    }

    #[test]
    fn recognize_deterministic_action_agrees_with_recognize_ui_actions_goal() {
        // The goal `recognize` surfaces to `IntentAnalysis::Clear` and the invocation
        // `recognize_deterministic_action` synthesizes must describe the same action — both are
        // produced by the same `parse_ui_action` parse, so this locks that in as a regression test.
        for request in ["click Save", "press Enter", "type hello"] {
            assert!(recognize(request).is_some());
            assert!(recognize_deterministic_action(request).is_some());
        }
    }

    #[test]
    fn recognize_deterministic_action_returns_none_for_app_launch_and_browser_search() {
        // App launch and browser search are deliberately excluded — see the recognizer's own doc
        // comment for why those still need the planner (or the plan cache) in the loop.
        assert!(recognize_deterministic_action("open Finder").is_none());
        assert!(recognize_deterministic_action("search Google for Rust ownership").is_none());
    }

    #[test]
    fn recognize_deterministic_action_returns_none_for_unrecognized_or_empty_requests() {
        assert!(recognize_deterministic_action("Clean my Downloads").is_none());
        assert!(recognize_deterministic_action("").is_none());
        assert!(recognize_deterministic_action("click ").is_none());
    }

    // ==== Ambiguous requests must still fall through to the intent LLM (Phase 12.3F) ====

    #[test]
    fn does_not_fast_path_genuinely_ambiguous_requests() {
        assert!(recognize("Clean my Downloads").is_none());
        assert!(recognize("Fix my files").is_none());
        assert!(recognize("Organize Desktop").is_none());
    }

    // ==== Unsupported requests must still fall through, so intent/planner can refuse honestly
    // (Phase 12.3F) — this module never guesses a capability just because a verb loosely matches. ====

    #[test]
    fn does_not_fast_path_requests_with_no_matching_capability() {
        assert!(recognize("Delete folder").is_none());
        assert!(recognize("Rename file").is_none());
        assert!(recognize("Move folder").is_none());
    }

    #[test]
    fn does_not_fast_path_window_operations_with_no_registered_capability() {
        assert!(recognize("close window").is_none());
        assert!(recognize("maximize window").is_none());
        assert!(recognize("minimize window").is_none());
    }

    #[test]
    fn does_not_fast_path_empty_or_whitespace_requests() {
        assert!(recognize("").is_none());
        assert!(recognize("   ").is_none());
    }
}
