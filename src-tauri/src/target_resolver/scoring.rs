use super::candidate::normalize_text;
use super::TargetResolverConfig;
use crate::vision::VisionAnalysis;
use std::collections::HashSet;

/// Whether `needle` appears as a contiguous run of *whole tokens* inside `haystack` — this is
/// what makes phrase matching word-boundary-safe: it compares entire token slices for equality,
/// never substrings, so `["mode"]` can never match inside `["model"]` the way a naive
/// `haystack_str.contains("mode")` would (`"model".contains("mode")` is `false` anyway, but
/// `"the model number".contains("model")` would wrongly "phrase match" a query of `"model"`
/// against unrelated text under naive substring matching in other cases — token-slice
/// comparison avoids the whole class of bug, not just this one instance). See the Phase 5
/// report §16/§36 for the specific "mode" vs. "model" requirement this satisfies.
fn contains_phrase(haystack: &[String], needle: &[String]) -> bool {
    if needle.is_empty() || needle.len() > haystack.len() {
        return false;
    }
    haystack.windows(needle.len()).any(|window| window == needle)
}

/// `0.0..=1.0`. Rewards direct semantic identity between the query and a candidate's own text:
/// - `1.0` if the candidate's normalized text is *exactly* the normalized query.
/// - `0.9` if the candidate's text contains the complete query as a contiguous phrase (e.g.
///   query "developer mode" inside candidate "enable developer mode now").
/// - `0.75` if the *query* contains the complete candidate text as a phrase, **and** the
///   candidate has at least 2 tokens — this floor exists specifically so a near-meaningless
///   single-word candidate (e.g. `"a"`) can never receive a meaningful reverse-containment
///   score just because every query trivially "contains" a one-letter word (see the Phase 5
///   report §16/Test 19).
/// - `0.0` otherwise.
///
/// Deliberately does not use fuzzy/edit-distance matching — this component's whole purpose is
/// to be *interpretable*: it should be obvious from a `TargetEvidence` value why it fired.
pub(super) fn exact_phrase_score(query_normalized: &str, query_tokens: &[String], candidate_normalized: &str, candidate_tokens: &[String]) -> f64 {
    if candidate_normalized == query_normalized {
        return 1.0;
    }
    if !candidate_tokens.is_empty() && contains_phrase(candidate_tokens, query_tokens) {
        return 0.9;
    }
    if candidate_tokens.len() >= 2 && contains_phrase(query_tokens, candidate_tokens) {
        return 0.75;
    }
    0.0
}

/// `0.0..=1.0`. `|intersection(query_meaningful_tokens, candidate_tokens)| / |query_meaningful_tokens|`
/// — both sides use **unique** tokens (see `candidate::unique_tokens`), so a repeated word can
/// never inflate the score, and the denominator is always the *query's* meaningful token count,
/// per the Phase 5 report §17's formula (not the candidate's — asymmetric on purpose, since this
/// answers "how much of what the query is asking for appears in this candidate," not a
/// symmetric similarity). `query_meaningful_tokens` is expected to already be non-empty (see
/// `candidate::meaningful_tokens`'s fallback, which guarantees this) — defensively returns `0.0`
/// rather than dividing by zero if it somehow isn't.
pub(super) fn token_overlap_score(query_meaningful_tokens: &[String], candidate_tokens: &[String]) -> f64 {
    if query_meaningful_tokens.is_empty() {
        return 0.0;
    }
    let candidate_set: HashSet<&String> = candidate_tokens.iter().collect();
    let intersection = query_meaningful_tokens.iter().filter(|t| candidate_set.contains(t)).count();
    intersection as f64 / query_meaningful_tokens.len() as f64
}

/// The query tokens that actually appeared in a given candidate — used only for
/// `TargetEvidence.matched_tokens` (debugging/diagnostics), computed the same way
/// `token_overlap_score`'s intersection is, so the two stay consistent by construction.
pub(super) fn matched_tokens(query_meaningful_tokens: &[String], candidate_tokens: &[String]) -> Vec<String> {
    let candidate_set: HashSet<&String> = candidate_tokens.iter().collect();
    query_meaningful_tokens.iter().filter(|t| candidate_set.contains(t)).cloned().collect()
}

/// `0.0..=1.0`, keyed on `candidate::normalize_role`'s output (the `"AX"` prefix already
/// stripped and lowercased). A small, explicit, local table — not a config file or database —
/// reflecting how directly actionable/identifiable each macOS AX role typically is. **Not
/// empirically tuned against real macOS AX output** (native AX verification remains blocked in
/// this environment per every prior phase's report — see the Phase 5 report §2/§39); the
/// specific numeric values are the brief's own recommended starting table, informed by, not
/// measured against, real Accessibility trees. Role relevance is only one of four weighted
/// components (§20) — it can never single-handedly make an unrelated high-scoring-role button
/// beat a low-scoring-role element whose *text* is what the query actually asked for.
pub(super) fn role_relevance_score(normalized_role: &str) -> f64 {
    match normalized_role {
        "button" | "checkbox" | "radiobutton" | "switch" | "menuitem" => 1.00,
        "popupbutton" | "combobox" => 0.95,
        "textfield" | "searchfield" | "link" => 0.90,
        "row" | "cell" | "tab" => 0.80,
        "statictext" => 0.55,
        "group" => 0.30,
        "scrollarea" => 0.20,
        "window" => 0.10,
        _ => 0.25,
    }
}

/// `0.0..=1.0`. `|intersection(candidate_meaningful_tokens, vision_meaningful_tokens)| / |candidate_meaningful_tokens|`
/// — the denominator is the *candidate's* meaningful token count this time (not the query's; see
/// the Phase 5 report §19's formula and worked examples), because this score answers "how much
/// of *this candidate* is corroborated by what vision reported," independent of how the query
/// was phrased. Returns `0.0` if the candidate has zero meaningful tokens (nothing to
/// corroborate) rather than dividing by zero.
pub(super) fn vision_relevance_score(candidate_meaningful_tokens: &[String], vision_meaningful_tokens: &[String]) -> f64 {
    if candidate_meaningful_tokens.is_empty() {
        return 0.0;
    }
    let vision_set: HashSet<&String> = vision_meaningful_tokens.iter().collect();
    let intersection = candidate_meaningful_tokens.iter().filter(|t| vision_set.contains(t)).count();
    intersection as f64 / candidate_meaningful_tokens.len() as f64
}

/// Aggregates `analysis.summary` and every non-empty `observations[].description` into one
/// normalized-and-deduplicated evidence string — deduplication works the same way
/// `candidate::aggregate_semantic_text` dedupes a `UiNode`'s own fields (by normalized form,
/// preserving first-seen original text), so a provider that repeats itself between the summary
/// and an observation doesn't double-count. Never mutates or otherwise touches the original
/// `VisionAnalysis` — this is a read-only derivation.
pub(super) fn aggregate_vision_text(analysis: &VisionAnalysis) -> String {
    let mut parts: Vec<&str> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    let summary = analysis.summary.trim();
    if !summary.is_empty() {
        let norm = normalize_text(summary);
        if !norm.is_empty() && seen.insert(norm) {
            parts.push(summary);
        }
    }
    for obs in &analysis.observations {
        let d = obs.description.trim();
        if d.is_empty() {
            continue;
        }
        let norm = normalize_text(d);
        if norm.is_empty() {
            continue;
        }
        if seen.insert(norm) {
            parts.push(d);
        }
    }
    parts.join(" ")
}

/// `C = w_e·E + w_t·T + w_v·V + w_r·R` — see the Phase 5 report §20 for why each term exists.
/// Since every component score is validated `0.0..=1.0` and `config`'s weights are validated
/// non-negative and summing to `1.0` (`TargetResolverConfig::new`), this is a convex
/// combination and is mathematically guaranteed to land in `0.0..=1.0` — the `debug_assert`
/// exists to catch a hypothetical future bug in a component score's own bounds, not because the
/// formula itself could otherwise escape that range; the result is never silently clamped.
pub(super) fn weighted_confidence(config: &TargetResolverConfig, exact: f64, overlap: f64, vision: f64, role: f64) -> f64 {
    let confidence = config.exact_phrase_weight * exact + config.token_overlap_weight * overlap + config.vision_relevance_weight * vision + config.role_relevance_weight * role;
    debug_assert!((0.0..=1.0).contains(&confidence), "confidence escaped its guaranteed bounds: {confidence}");
    confidence
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::target_resolver::candidate::{meaningful_tokens, unique_tokens};
    use crate::vision::VisionObservation;

    fn tokens(s: &str) -> Vec<String> {
        unique_tokens(&normalize_text(s))
    }

    // ---- Test 16-19: exact phrase score ----

    #[test]
    fn exact_candidate_text_scores_one() {
        let q = normalize_text("Developer Mode");
        let c = normalize_text("Developer Mode");
        assert_eq!(exact_phrase_score(&q, &tokens("Developer Mode"), &c, &tokens("Developer Mode")), 1.0);
    }

    #[test]
    fn candidate_containing_query_scores_phrase_match() {
        let q = normalize_text("developer mode");
        let c = normalize_text("Enable Developer Mode Now");
        assert_eq!(exact_phrase_score(&q, &tokens("developer mode"), &c, &tokens("Enable Developer Mode Now")), 0.9);
    }

    #[test]
    fn meaningful_reverse_containment_scores_configured_value() {
        let q = normalize_text("turn on developer mode");
        let c = normalize_text("developer mode");
        assert_eq!(exact_phrase_score(&q, &tokens("turn on developer mode"), &c, &tokens("developer mode")), 0.75);
    }

    #[test]
    fn tiny_reverse_containment_is_rejected() {
        let q = normalize_text("privacy and security settings");
        let c = normalize_text("a");
        assert_eq!(exact_phrase_score(&q, &tokens("privacy and security settings"), &c, &tokens("a")), 0.0);
    }

    #[test]
    fn mode_does_not_phrase_match_model() {
        let q = normalize_text("mode");
        let c = normalize_text("model number");
        assert_eq!(exact_phrase_score(&q, &tokens("mode"), &c, &tokens("model number")), 0.0);
    }

    // ---- Phase 8B.4 regression: the real "Display Settings" scenario (test items 20-21) ----

    #[test]
    fn display_settings_query_exact_phrase_matches_the_enriched_ax_label() {
        let q = normalize_text("Display Settings");
        let c = normalize_text("Display Settings…");
        assert_eq!(exact_phrase_score(&q, &tokens("Display Settings"), &c, &tokens("Display Settings…")), 1.0);
    }

    #[test]
    fn display_settings_query_token_overlap_is_nonzero_against_the_enriched_ax_label() {
        let query_meaningful = meaningful_tokens(&tokens("Display Settings"));
        let score = token_overlap_score(&query_meaningful, &tokens("Display Settings…"));
        assert_eq!(score, 1.0, "meaningful query tokens: {query_meaningful:?}");
        assert!(score > 0.0);
    }

    #[test]
    fn security_does_not_phrase_match_cybersecurity() {
        // "cybersecurity" normalizes to a single token distinct from "security" — never a
        // phrase match, since phrase matching compares whole tokens, never substrings.
        let q = normalize_text("security");
        let c = normalize_text("cybersecurity settings");
        assert_eq!(exact_phrase_score(&q, &tokens("security"), &c, &tokens("cybersecurity settings")), 0.0);
    }

    // ---- Test 20-21: token overlap ----

    #[test]
    fn token_overlap_handles_natural_command() {
        let query_meaningful = meaningful_tokens(&tokens("turn on developer mode"));
        let score = token_overlap_score(&query_meaningful, &tokens("developer mode"));
        assert_eq!(score, 1.0, "meaningful query tokens: {query_meaningful:?}");
    }

    #[test]
    fn token_overlap_matches_worked_example() {
        // From the brief §17: query "privacy security settings", candidate "privacy security"
        // -> 2/3.
        let query_meaningful = meaningful_tokens(&tokens("privacy security settings"));
        let score = token_overlap_score(&query_meaningful, &tokens("privacy security"));
        assert!((score - (2.0 / 3.0)).abs() < 1e-9, "got {score}");
    }

    #[test]
    fn token_overlap_is_bounded_and_repeated_tokens_do_not_inflate_it() {
        let query_meaningful = meaningful_tokens(&tokens("developer developer developer"));
        let score = token_overlap_score(&query_meaningful, &tokens("developer"));
        assert!((0.0..=1.0).contains(&score));
        assert_eq!(score, 1.0);
    }

    // ---- Test 22-24: role relevance ----

    #[test]
    fn known_actionable_role_scores_high() {
        assert_eq!(role_relevance_score("button"), 1.0);
    }

    #[test]
    fn static_text_scores_lower_than_button() {
        assert!(role_relevance_score("statictext") < role_relevance_score("button"));
    }

    #[test]
    fn unknown_role_is_handled_deterministically() {
        let a = role_relevance_score("somebrandnewroletype");
        let b = role_relevance_score("somebrandnewroletype");
        assert_eq!(a, b);
        assert!((0.0..=1.0).contains(&a));
    }

    // ---- Test 25-27: vision relevance ----

    #[test]
    fn vision_evidence_supports_matching_candidate() {
        let analysis = VisionAnalysis {
            request_id: 1,
            stable_state_id: 1,
            frame_sequence: 1,
            summary: "Developer Mode is visible near the bottom of the settings page.".into(),
            observations: vec![],
        };
        let vision_text = aggregate_vision_text(&analysis);
        let vision_meaningful = meaningful_tokens(&unique_tokens(&normalize_text(&vision_text)));
        let candidate_meaningful = meaningful_tokens(&tokens("Developer Mode"));
        let score = vision_relevance_score(&candidate_meaningful, &vision_meaningful);
        assert_eq!(score, 1.0);
    }

    #[test]
    fn unrelated_vision_evidence_scores_zero() {
        let analysis = VisionAnalysis { request_id: 1, stable_state_id: 1, frame_sequence: 1, summary: "Bluetooth settings are visible.".into(), observations: vec![] };
        let vision_text = aggregate_vision_text(&analysis);
        let vision_meaningful = meaningful_tokens(&unique_tokens(&normalize_text(&vision_text)));
        let candidate_meaningful = meaningful_tokens(&tokens("Developer Mode"));
        let score = vision_relevance_score(&candidate_meaningful, &vision_meaningful);
        assert_eq!(score, 0.0);
    }

    #[test]
    fn vision_text_aggregates_summary_and_observations_deduplicated() {
        let analysis = VisionAnalysis {
            request_id: 1,
            stable_state_id: 1,
            frame_sequence: 1,
            summary: "Settings visible.".into(),
            observations: vec![VisionObservation { description: "Settings visible.".into() }, VisionObservation { description: "A toggle is present.".into() }],
        };
        let text = aggregate_vision_text(&analysis);
        // "Settings visible." must appear only once despite being both the summary and (an
        // identical) observation.
        assert_eq!(text.matches("Settings visible.").count(), 1);
        assert!(text.contains("A toggle is present."));
    }

    // ---- Test 43-44: weighted fusion ----

    #[test]
    fn weighted_confidence_uses_the_configured_formula() {
        let config = crate::target_resolver::TargetResolverConfig::default();
        let (e, t, v, r) = (0.75, 1.00, 1.00, 0.80);
        let expected = 0.35 * e + 0.30 * t + 0.20 * v + 0.15 * r;
        let actual = weighted_confidence(&config, e, t, v, r);
        assert!((actual - expected).abs() < 1e-9);
        assert!((actual - 0.8825).abs() < 1e-9, "matches the brief's own worked example: {actual}");
    }

    #[test]
    fn confidence_is_always_bounded() {
        let config = crate::target_resolver::TargetResolverConfig::default();
        assert_eq!(weighted_confidence(&config, 0.0, 0.0, 0.0, 0.0), 0.0);
        assert!((weighted_confidence(&config, 1.0, 1.0, 1.0, 1.0) - 1.0).abs() < 1e-9);
    }
}
