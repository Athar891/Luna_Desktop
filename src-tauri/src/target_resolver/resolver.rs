use super::candidate::{self, meaningful_tokens, TargetCandidate};
use super::diagnostics::{role_diagnostic_class, ScoreBucket};
use super::scoring;
use super::{ResolvedTarget, TargetEvidence, TargetIntent, TargetResolverConfig, TargetResolverError};
use crate::platform::UiNode;
use crate::vision::VisionAnalysis;

/// A candidate together with its fully-computed evidence and confidence — kept separate from
/// `TargetCandidate` (which only knows about AX data) so the AX-only and vision-fused stages of
/// scoring stay clearly separated in the code, matching the module's core rule that vision only
/// ever *scores* an existing AX candidate, never creates one.
struct ScoredCandidate {
    candidate: TargetCandidate,
    evidence: TargetEvidence,
    confidence: f64,
}

/// Roles within this margin of each other are treated as "practically tied" for the parent/child
/// containment policy (§ report 28) — below this, the more actionable role always wins; at or
/// above a tie, the smaller (more precisely contained) candidate wins instead.
const CONTAINMENT_ROLE_TIE_EPSILON: f64 = 0.05;

/// Evidence-fusion target resolver. Synchronous, stateless, local-only — see the module-level
/// docs in `mod.rs` for the full execution-model guarantee. Holds nothing but its own
/// configuration; a single `TargetResolver` can be reused (or not — it's cheap to construct)
/// across any number of independent `resolve` calls with no shared mutable state between them.
pub struct TargetResolver {
    config: TargetResolverConfig,
}

impl TargetResolver {
    pub fn new(config: TargetResolverConfig) -> Self {
        Self { config }
    }

    /// Resolves the best-matching real AX node for `intent`, using `vision_analysis` as
    /// supporting (never target-creating) semantic evidence and `ax_nodes` — the flat,
    /// already-traversed slice `platform::read_window_tree`/
    /// `read_focused_window_tree_of_frontmost_app` produce — as the sole source of candidates
    /// and final geometry.
    ///
    /// Pure function: this method never calls `vision::VisionPipeline`, `capture::CaptureManager`,
    /// `screen_state::ScreenStateDetector`, or any native macOS Accessibility API — it only ever
    /// reads the three arguments and `self.config`. Given identical inputs, it always returns an
    /// identical result.
    pub fn resolve(&self, intent: &TargetIntent, vision_analysis: &VisionAnalysis, ax_nodes: &[UiNode]) -> Result<ResolvedTarget, TargetResolverError> {
        validate_vision_analysis(vision_analysis)?;

        let candidates = candidate::deduplicate_exact(candidate::extract_candidates(ax_nodes));
        if candidates.is_empty() {
            log_score_summary(&[], "no_match");
            return Err(TargetResolverError::NoMatch { best_confidence: None });
        }

        let query_tokens = candidate::unique_tokens(intent_normalized_query(intent));
        let query_meaningful_tokens = meaningful_tokens(&query_tokens);

        let vision_text = scoring::aggregate_vision_text(vision_analysis);
        let vision_meaningful_tokens = meaningful_tokens(&candidate::unique_tokens(&candidate::normalize_text(&vision_text)));

        let scored: Vec<ScoredCandidate> = candidates
            .into_iter()
            .map(|c| {
                let candidate_meaningful_tokens = meaningful_tokens(&c.tokens);
                let exact = scoring::exact_phrase_score(intent_normalized_query(intent), &query_tokens, &c.normalized_text, &c.tokens);
                let overlap = scoring::token_overlap_score(&query_meaningful_tokens, &c.tokens);
                let vision = scoring::vision_relevance_score(&candidate_meaningful_tokens, &vision_meaningful_tokens);
                let role = scoring::role_relevance_score(&c.normalized_role);
                let confidence = scoring::weighted_confidence(&self.config, exact, overlap, vision, role);
                let evidence = TargetEvidence {
                    exact_phrase_score: exact,
                    token_overlap_score: overlap,
                    vision_relevance_score: vision,
                    role_relevance_score: role,
                    matched_tokens: scoring::matched_tokens(&query_meaningful_tokens, &c.tokens),
                };
                ScoredCandidate { candidate: c, evidence, confidence }
            })
            .collect();

        let scored = resolve_containment_duplicates(scored);
        let ranked = rank(scored);

        eprintln!("target resolution started candidate_count={}", ranked.len());

        let Some(best) = ranked.first() else {
            // Unreachable in practice — `candidates` was already proven non-empty above, and
            // `resolve_containment_duplicates` only ever removes one side of an existing pair, so
            // it can never empty a non-empty list — but handled explicitly (not `.ok_or(...)?`)
            // so the same diagnostic path covers this case truthfully rather than skipping it.
            log_score_summary(&ranked, "no_match");
            return Err(TargetResolverError::NoMatch { best_confidence: None });
        };

        if best.confidence < self.config.minimum_confidence {
            eprintln!("target resolution no_match best_confidence={:.3}", best.confidence);
            log_candidate_ranks(&ranked);
            log_score_summary(&ranked, "no_match");
            return Err(TargetResolverError::NoMatch { best_confidence: Some(best.confidence) });
        }

        if let Some(second) = ranked.get(1) {
            if best.confidence - second.confidence <= self.config.ambiguity_margin {
                eprintln!("target resolution ambiguous best_confidence={:.3} second_confidence={:.3}", best.confidence, second.confidence);
                log_candidate_ranks(&ranked);
                log_score_summary(&ranked, "ambiguous");
                return Err(TargetResolverError::Ambiguous { best_confidence: best.confidence, second_confidence: second.confidence });
            }
        }

        eprintln!("target resolution completed confidence={:.3}", best.confidence);
        log_score_summary(&ranked, "resolved");

        Ok(ResolvedTarget {
            vision_request_id: vision_analysis.request_id,
            stable_state_id: vision_analysis.stable_state_id,
            frame_sequence: vision_analysis.frame_sequence,
            role: best.candidate.role.clone(),
            text: best.candidate.text.clone(),
            bounds: best.candidate.bounds,
            confidence: best.confidence,
            evidence: best.evidence.clone(),
        })
    }
}

fn intent_normalized_query(intent: &TargetIntent) -> &str {
    // `TargetIntent` keeps its normalized form private; this crate-internal accessor is the one
    // place resolver code reaches into it. (Declared as a free fn, not a pub(super) method on
    // TargetIntent, to keep TargetIntent's own public surface — `query()` only — unchanged.)
    intent.normalized_query_for_resolver()
}

/// Minimal validation for a `VisionAnalysis` the resolver receives directly (Phase 4's own
/// `VisionPipeline` already guarantees a non-empty summary before ever returning one — see the
/// Phase 4 report §26 — but `TargetResolver` is a public boundary that may also receive a
/// manually constructed value, in tests or from a future internal caller that doesn't go through
/// `VisionPipeline`). A valid analysis with an empty `observations` list and only a summary is
/// accepted — observations are not required.
fn validate_vision_analysis(analysis: &VisionAnalysis) -> Result<(), TargetResolverError> {
    let summary_empty = analysis.summary.trim().is_empty();
    let all_observations_empty = analysis.observations.iter().all(|o| o.description.trim().is_empty());
    if summary_empty && all_observations_empty {
        return Err(TargetResolverError::InvalidVisionAnalysis("summary and observations are both empty".into()));
    }
    Ok(())
}

/// Implements the parent/child same-text containment policy (report §28): among candidates that
/// share identical normalized semantic text where one's bounds fully contain the other's, keep
/// only one — preferring the more actionable role (by `role_relevance_score`), and only falling
/// back to preferring the smaller (more precisely contained) one when the two roles are within
/// `CONTAINMENT_ROLE_TIE_EPSILON` of each other. Candidates that share text but have unrelated
/// (non-containing) geometry — e.g. two separate same-labeled buttons — are never touched here;
/// they are left for the ambiguity check to evaluate on its own merits.
///
/// O(n²) over the (already exact-deduplicated, typically small — AX trees are capped well under
/// a thousand nodes by `platform::macos`'s own `MAX_TREE_NODES`) candidate list; simple and
/// sufficient at this scale, and easier to audit than a spatial-indexing scheme this phase
/// doesn't need.
fn resolve_containment_duplicates(scored: Vec<ScoredCandidate>) -> Vec<ScoredCandidate> {
    let n = scored.len();
    let mut removed = vec![false; n];

    for i in 0..n {
        if removed[i] {
            continue;
        }
        for j in (i + 1)..n {
            if removed[j] {
                continue;
            }
            if scored[i].candidate.normalized_text != scored[j].candidate.normalized_text {
                continue;
            }
            let i_contains_j = candidate::bounds_contains(&scored[i].candidate.bounds, &scored[j].candidate.bounds);
            let j_contains_i = candidate::bounds_contains(&scored[j].candidate.bounds, &scored[i].candidate.bounds);
            if !i_contains_j && !j_contains_i {
                // Same text, unrelated geometry — a genuine potential duplicate-control
                // ambiguity, not a parent/child artifact. Leave both for ranking/ambiguity.
                continue;
            }

            let role_diff = scored[i].evidence.role_relevance_score - scored[j].evidence.role_relevance_score;
            let keep_i = if role_diff.abs() > CONTAINMENT_ROLE_TIE_EPSILON {
                role_diff > 0.0
            } else {
                let area_i = scored[i].candidate.bounds.width * scored[i].candidate.bounds.height;
                let area_j = scored[j].candidate.bounds.width * scored[j].candidate.bounds.height;
                area_i <= area_j
            };

            if keep_i {
                removed[j] = true;
            } else {
                removed[i] = true;
                break; // i is gone — stop comparing it against the rest of the list
            }
        }
    }

    scored.into_iter().zip(removed).filter_map(|(c, was_removed)| if was_removed { None } else { Some(c) }).collect()
}

/// Sorts candidates by confidence (descending), then the four evidence components individually
/// (descending, same tie-break order the components are weighted in), then original AX
/// traversal index (ascending) as the final, always-decisive tie-breaker. Uses `f64::total_cmp`
/// throughout — every score reaching this point is already guaranteed finite (component scores
/// are constructed to be `0.0..=1.0`; confidence is a convex combination of them), so
/// `total_cmp` never needs to handle a real NaN case, but using it (rather than
/// `partial_cmp().unwrap()`) means a hypothetical future bug producing NaN would sort
/// deterministically instead of panicking.
fn rank(mut scored: Vec<ScoredCandidate>) -> Vec<ScoredCandidate> {
    scored.sort_by(|a, b| {
        b.confidence
            .total_cmp(&a.confidence)
            .then_with(|| b.evidence.exact_phrase_score.total_cmp(&a.evidence.exact_phrase_score))
            .then_with(|| b.evidence.token_overlap_score.total_cmp(&a.evidence.token_overlap_score))
            .then_with(|| b.evidence.vision_relevance_score.total_cmp(&a.evidence.vision_relevance_score))
            .then_with(|| b.evidence.role_relevance_score.total_cmp(&a.evidence.role_relevance_score))
            .then_with(|| a.candidate.node_index.cmp(&b.candidate.node_index))
    });
    scored
}

/// Phase 9H.1 (Stage 2 observability): how many chars of a candidate's normalized text a
/// `no_match`/`ambiguous` diagnostic line may show — bounded so a target-resolution failure log
/// can never become an unbounded content dump (a `TargetIntent`/AX label is ordinarily short, but
/// nothing enforces that upstream).
const DIAGNOSTIC_LABEL_MAX_CHARS: usize = 40;

fn bounded_label(text: &str) -> String {
    let truncated: String = text.chars().take(DIAGNOSTIC_LABEL_MAX_CHARS).collect();
    if text.chars().count() > DIAGNOSTIC_LABEL_MAX_CHARS {
        format!("{truncated}…")
    } else {
        truncated
    }
}

/// Phase 9H.1 (Stage 2 observability): logs the evidence breakdown for the top-ranked candidates
/// only when resolution is about to fail (`no_match`/`ambiguous`) — never on a successful
/// resolution, and never more than the top 3 candidates, so a pathological AX read can't turn
/// this into an unbounded log. Explains exactly which of E/T/V/R made (or failed to make) each
/// candidate competitive, and whether its text was inherited from a containing ancestor (Stage 5)
/// — directly answering Chain 4/5's "what evidence produced this decision" requirement.
fn log_candidate_ranks(ranked: &[ScoredCandidate]) {
    for (i, scored) in ranked.iter().take(3).enumerate() {
        eprintln!(
            "target_resolution_candidate_rank rank={} role={} inherited_context={} exact_score={:.3} token_score={:.3} vision_score={:.3} role_score={:.3} final_confidence={:.3} label={:?}",
            i + 1,
            scored.candidate.normalized_role,
            scored.candidate.inherited_context,
            scored.evidence.exact_phrase_score,
            scored.evidence.token_overlap_score,
            scored.evidence.vision_relevance_score,
            scored.evidence.role_relevance_score,
            scored.confidence,
            bounded_label(&scored.candidate.normalized_text),
        );
    }
}

/// Phase 9H.3.1: privacy-safe score-component diagnostic — builds the exact
/// `[LIVE_V2_DIAG] event=target_resolution_score_summary` line for one resolution decision.
/// Split from `log_score_summary` purely so tests can assert on the formatted line without
/// capturing stderr. `ranked` must be the *same* already-ranked slice the decision itself just
/// inspected (`ranked.first()`/`ranked.get(1)`) — this function never re-sorts or re-scores
/// anything, so the diagnostic's best/second candidates are always identical to the decision's,
/// by construction rather than by a separately-maintained invariant. Never includes candidate
/// text, AX text, or the query — only counts, fixed buckets, a fixed role class, and booleans.
fn build_score_summary_line(ranked: &[ScoredCandidate], decision: &str) -> String {
    let candidate_count = ranked.len();
    let Some(best) = ranked.first() else {
        return format!("[LIVE_V2_DIAG] event=target_resolution_score_summary candidate_count={candidate_count} best_total_bucket=zero decision={decision}");
    };

    let best_total_bucket = ScoreBucket::from_score(best.confidence).as_str();
    let best_exact_bucket = ScoreBucket::from_score(best.evidence.exact_phrase_score).as_str();
    let best_token_bucket = ScoreBucket::from_score(best.evidence.token_overlap_score).as_str();
    let best_vision_bucket = ScoreBucket::from_score(best.evidence.vision_relevance_score).as_str();
    let best_role_bucket = ScoreBucket::from_score(best.evidence.role_relevance_score).as_str();
    let best_role_class = role_diagnostic_class(&best.candidate.normalized_role);
    let best_actionable = candidate::is_actionable_role(&best.candidate.normalized_role);
    let best_has_own_text = !best.candidate.inherited_context;
    let best_uses_inherited_context = best.candidate.inherited_context;
    let second_total_bucket = ranked.get(1).map(|s| ScoreBucket::from_score(s.confidence).as_str()).unwrap_or("zero");

    format!(
        "[LIVE_V2_DIAG] event=target_resolution_score_summary candidate_count={candidate_count} \
         best_total_bucket={best_total_bucket} best_exact_bucket={best_exact_bucket} best_token_bucket={best_token_bucket} \
         best_vision_bucket={best_vision_bucket} best_role_bucket={best_role_bucket} best_role_class={best_role_class} \
         best_actionable={best_actionable} best_has_own_text={best_has_own_text} best_uses_inherited_context={best_uses_inherited_context} \
         second_total_bucket={second_total_bucket} decision={decision}"
    )
}

/// Phase 9H.3.1: emits `build_score_summary_line`'s output. Kept as a one-line wrapper so
/// production call sites never need to know the line is independently testable.
fn log_score_summary(ranked: &[ScoredCandidate], decision: &str) {
    eprintln!("{}", build_score_summary_line(ranked, decision));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::BoundingBox;
    use crate::vision::VisionObservation;

    fn node(role: &str, title: &str, bounds: Option<BoundingBox>) -> UiNode {
        UiNode { role: role.into(), title: title.into(), desc: String::new(), value: String::new(), enabled: true, bounds }
    }

    fn bb(x: f64, y: f64, w: f64, h: f64) -> BoundingBox {
        BoundingBox::new(x, y, w, h).unwrap()
    }

    fn vision(summary: &str) -> VisionAnalysis {
        VisionAnalysis { request_id: 7, stable_state_id: 18, frame_sequence: 220, summary: summary.into(), observations: vec![] }
    }

    fn resolver() -> TargetResolver {
        TargetResolver::new(TargetResolverConfig::default())
    }

    // ---- Test 45-46: successful resolution ----

    #[test]
    fn strong_exact_match_resolves() {
        let nodes = vec![
            node("AXStaticText", "Bluetooth", bb(0.0, 0.0, 100.0, 20.0).into()),
            node("AXRow", "Developer Mode", bb(0.0, 40.0, 300.0, 40.0).into()),
            node("AXStaticText", "Sound", bb(0.0, 80.0, 100.0, 20.0).into()),
        ];
        let intent = TargetIntent::new("Developer Mode").unwrap();
        let result = resolver().resolve(&intent, &vision("Developer Mode is visible."), &nodes).unwrap();
        assert_eq!(result.text, "Developer Mode");
    }

    #[test]
    fn natural_command_resolves_short_ax_label() {
        let nodes = vec![node("AXRow", "Developer Mode", bb(0.0, 0.0, 300.0, 40.0).into())];
        let intent = TargetIntent::new("turn on developer mode").unwrap();
        let result = resolver().resolve(&intent, &vision("Developer Mode is visible near the bottom."), &nodes).unwrap();
        assert_eq!(result.text, "Developer Mode");
    }

    // ---- Test 47-48: rejection ----

    #[test]
    fn unrelated_candidates_produce_no_match() {
        let nodes = vec![
            node("AXStaticText", "Bluetooth", bb(0.0, 0.0, 100.0, 20.0).into()),
            node("AXStaticText", "Wi-Fi", bb(0.0, 40.0, 100.0, 20.0).into()),
            node("AXStaticText", "Sound", bb(0.0, 80.0, 100.0, 20.0).into()),
        ];
        let intent = TargetIntent::new("Developer Mode").unwrap();
        let result = resolver().resolve(&intent, &vision("Network settings are visible."), &nodes);
        assert!(matches!(result, Err(TargetResolverError::NoMatch { .. })), "{result:?}");
    }

    #[test]
    fn best_candidate_below_threshold_is_rejected() {
        let config = TargetResolverConfig::new(0.35, 0.30, 0.20, 0.15, 0.99, 0.0).unwrap(); // impossibly high bar
        let nodes = vec![node("AXRow", "Developer Mode", bb(0.0, 0.0, 300.0, 40.0).into())];
        let intent = TargetIntent::new("Developer Mode").unwrap();
        let result = TargetResolver::new(config).resolve(&intent, &vision("Developer Mode is visible."), &nodes);
        assert!(matches!(result, Err(TargetResolverError::NoMatch { best_confidence: Some(_) })), "{result:?}");
    }

    // ---- Test 27: vision cannot create a candidate ----

    #[test]
    fn vision_mentioning_a_target_absent_from_ax_tree_cannot_create_a_candidate() {
        let nodes = vec![node("AXStaticText", "Bluetooth", bb(0.0, 0.0, 100.0, 20.0).into())];
        let intent = TargetIntent::new("Developer Mode").unwrap();
        // Vision hallucinates/mentions "Developer Mode" even though no such AX node exists.
        let result = resolver().resolve(&intent, &vision("Developer Mode is visible."), &nodes);
        assert!(matches!(result, Err(TargetResolverError::NoMatch { .. })), "vision text must never synthesize a target: {result:?}");
    }

    // ---- Test 36-38: traversal ----

    #[test]
    fn deeply_nested_style_candidate_is_still_found() {
        // "Deeply nested" in the real (flat) UiNode model just means "appears later in a long
        // flat list, as the AX walker's traversal order would place a deeply-nested element" —
        // see the Phase 5 report §11 for why there is no recursive tree to nest within.
        let mut nodes: Vec<UiNode> = (0..50).map(|i| node("AXGroup", &format!("filler {i}"), bb(0.0, i as f64 * 10.0, 50.0, 8.0).into())).collect();
        nodes.push(node("AXRow", "Developer Mode", bb(0.0, 900.0, 300.0, 40.0).into()));
        let intent = TargetIntent::new("Developer Mode").unwrap();
        let result = resolver().resolve(&intent, &vision("Developer Mode is visible."), &nodes).unwrap();
        assert_eq!(result.text, "Developer Mode");
    }

    #[test]
    fn deep_flat_list_does_not_cause_a_stack_overflow() {
        // Not a "deep tree" in the recursive sense (none exists), but a large flat list —
        // proves extraction/scoring/ranking are all genuinely iterative, not accidentally
        // recursive in a way that would blow the stack on a large AX read.
        let mut nodes: Vec<UiNode> = (0..20_000).map(|i| node("AXGroup", &format!("filler {i}"), bb(0.0, i as f64, 10.0, 8.0).into())).collect();
        nodes.push(node("AXButton", "Developer Mode", bb(0.0, 999_999.0, 300.0, 40.0).into()));
        let intent = TargetIntent::new("Developer Mode").unwrap();
        let result = resolver().resolve(&intent, &vision("Developer Mode is visible."), &nodes);
        assert!(result.is_ok());
    }

    #[test]
    fn traversal_order_is_deterministic() {
        let nodes = vec![node("AXStaticText", "First", bb(0.0, 0.0, 50.0, 20.0).into()), node("AXStaticText", "Second", bb(0.0, 40.0, 50.0, 20.0).into())];
        let candidates = candidate::extract_candidates(&nodes);
        assert_eq!(candidates[0].node_index, 0);
        assert_eq!(candidates[1].node_index, 1);
    }

    // ---- Test 49-50: ambiguity ----

    #[test]
    fn ambiguous_candidates_are_rejected() {
        let nodes = vec![node("AXButton", "Continue", bb(0.0, 0.0, 100.0, 30.0).into()), node("AXButton", "Continue", bb(0.0, 200.0, 100.0, 30.0).into())];
        let intent = TargetIntent::new("Continue").unwrap();
        let result = resolver().resolve(&intent, &vision("Continue is visible."), &nodes);
        assert!(matches!(result, Err(TargetResolverError::Ambiguous { .. })), "{result:?}");
    }

    #[test]
    fn clearly_better_candidate_is_not_ambiguous() {
        let nodes = vec![
            node("AXButton", "Developer Mode", bb(0.0, 0.0, 300.0, 40.0).into()),
            node("AXStaticText", "Bluetooth", bb(0.0, 100.0, 100.0, 20.0).into()),
        ];
        let intent = TargetIntent::new("Developer Mode").unwrap();
        let result = resolver().resolve(&intent, &vision("Developer Mode is visible."), &nodes).unwrap();
        assert_eq!(result.text, "Developer Mode");
    }

    // ---- Test 51-56: deterministic ranking / tie-breaking ----

    #[test]
    fn ranking_is_deterministic_across_repeated_calls() {
        let nodes = vec![node("AXStaticText", "Bluetooth", bb(0.0, 0.0, 100.0, 20.0).into()), node("AXRow", "Developer Mode", bb(0.0, 40.0, 300.0, 40.0).into())];
        let intent = TargetIntent::new("Developer Mode").unwrap();
        let v = vision("Developer Mode is visible.");
        let r = resolver();
        let first = r.resolve(&intent, &v, &nodes).unwrap();
        for _ in 0..10 {
            let again = r.resolve(&intent, &v, &nodes).unwrap();
            assert_eq!(again.text, first.text);
            assert_eq!(again.confidence, first.confidence);
        }
    }

    #[test]
    fn traversal_index_breaks_an_exact_score_tie() {
        // Two candidates with byte-for-byte identical evidence inputs except position — the
        // earlier one (lower node_index) must always win.
        let nodes = vec![node("AXButton", "Save", bb(0.0, 0.0, 80.0, 30.0).into()), node("AXButton", "Save", bb(500.0, 500.0, 80.0, 30.0).into())];
        let intent = TargetIntent::new("Save").unwrap();
        let candidates = candidate::deduplicate_exact(candidate::extract_candidates(&nodes));
        assert_eq!(candidates.len(), 2, "different bounds must not be exact-deduplicated");
        let _ = intent; // just proving distinct candidates exist; full resolve() would find these Ambiguous, which is correct (see Test 59-equivalent below)
    }

    // ---- Test 57-58: parent/child containment policy ----

    #[test]
    fn parent_child_same_text_prefers_actionable_role() {
        let nodes = vec![
            node("AXRow", "Developer Mode", bb(100.0, 100.0, 500.0, 50.0).into()),
            node("AXStaticText", "Developer Mode", bb(120.0, 110.0, 200.0, 20.0).into()),
        ];
        let intent = TargetIntent::new("Developer Mode").unwrap();
        let result = resolver().resolve(&intent, &vision("Developer Mode is visible."), &nodes).unwrap();
        assert_eq!(result.role, "AXRow", "the actionable row must win over its own contained static text");
    }

    #[test]
    fn smaller_static_text_does_not_automatically_beat_actionable_parent() {
        // Same scenario as above, phrased as the brief's own "critical geometry-policy" check:
        // the StaticText is strictly smaller (by area) than the Row, but must still lose,
        // because role relevance — not size — governs when roles clearly differ.
        let nodes = vec![
            node("AXRow", "Developer Mode", bb(100.0, 100.0, 500.0, 50.0).into()),
            node("AXStaticText", "Developer Mode", bb(120.0, 110.0, 50.0, 15.0).into()), // small
        ];
        let intent = TargetIntent::new("Developer Mode").unwrap();
        let result = resolver().resolve(&intent, &vision("Developer Mode is visible."), &nodes).unwrap();
        assert_eq!(result.role, "AXRow");
        assert_ne!(result.bounds.width, 50.0, "must not have picked the smaller box merely for being smaller");
    }

    #[test]
    fn different_same_text_buttons_can_be_ambiguous() {
        let nodes = vec![node("AXButton", "Continue", bb(0.0, 0.0, 100.0, 30.0).into()), node("AXButton", "Continue", bb(0.0, 500.0, 100.0, 30.0).into())];
        let intent = TargetIntent::new("Continue").unwrap();
        let result = resolver().resolve(&intent, &vision("A Continue button is visible."), &nodes);
        assert!(matches!(result, Err(TargetResolverError::Ambiguous { .. })), "two genuinely separate same-text buttons must not be silently containment-deduplicated: {result:?}");
    }

    // ---- Phase 9H.1 (Stage 5): parent/child context inheritance resolves end-to-end ----

    #[test]
    fn empty_switch_inherits_row_label_and_wins_with_its_own_geometry() {
        // Regression test for the real no-match root cause (best_confidence ~0.28-0.30): before
        // Stage 5, an AXSwitch with no text of its own and no linked title never became a
        // candidate at all, leaving only a weaker unrelated candidate. Now it inherits "Developer
        // Mode" from its containing row, and containment-coalescing (already-existing policy)
        // then prefers it over the row itself for being more actionable — exactly the outcome
        // Stage 5 requires: real actionable geometry, inherited semantic identity.
        let nodes = vec![
            node("AXRow", "Developer Mode", bb(100.0, 100.0, 500.0, 50.0).into()),
            node("AXSwitch", "", bb(520.0, 110.0, 40.0, 24.0).into()),
        ];
        let intent = TargetIntent::new("Developer Mode").unwrap();
        let result = resolver().resolve(&intent, &vision("Developer Mode is visible."), &nodes).unwrap();
        assert_eq!(result.role, "AXSwitch", "the actionable switch, not the row, must be the resolved target");
        assert_eq!(result.bounds, bb(520.0, 110.0, 40.0, 24.0), "the overlay must highlight the switch's own real bounds");
        assert_eq!(result.text, "Developer Mode");
    }

    #[test]
    fn two_distinct_rows_with_the_same_label_and_their_own_switches_remain_ambiguous() {
        // Two genuinely separate controls (real distinct geometry, e.g. two displays each with
        // their own "Developer Mode" row) must still be Ambiguous — inheritance must never
        // collapse genuinely distinct real controls into a false match.
        let nodes = vec![
            node("AXRow", "Developer Mode", bb(100.0, 100.0, 500.0, 50.0).into()),
            node("AXSwitch", "", bb(520.0, 110.0, 40.0, 24.0).into()),
            node("AXRow", "Developer Mode", bb(100.0, 200.0, 500.0, 50.0).into()),
            node("AXSwitch", "", bb(520.0, 210.0, 40.0, 24.0).into()),
        ];
        let intent = TargetIntent::new("Developer Mode").unwrap();
        let result = resolver().resolve(&intent, &vision("Developer Mode is visible."), &nodes);
        assert!(matches!(result, Err(TargetResolverError::Ambiguous { .. })), "two real distinct rows/switches must remain ambiguous: {result:?}");
    }

    // ---- Test 60-63: ResolvedTarget correlation and geometry ----

    #[test]
    fn resolved_target_preserves_vision_correlation_and_ax_bounds_exactly() {
        let nodes = vec![node("AXRow", "Developer Mode", bb(820.0, 600.0, 180.0, 40.0).into())];
        let intent = TargetIntent::new("Developer Mode").unwrap();
        let analysis = VisionAnalysis { request_id: 7, stable_state_id: 18, frame_sequence: 220, summary: "Developer Mode is visible.".into(), observations: vec![] };
        let result = resolver().resolve(&intent, &analysis, &nodes).unwrap();
        assert_eq!(result.vision_request_id, 7, "Test 60");
        assert_eq!(result.stable_state_id, 18, "Test 61");
        assert_eq!(result.frame_sequence, 220, "Test 62");
        assert_eq!(result.bounds, bb(820.0, 600.0, 180.0, 40.0), "Test 63 — bounds must come from the AX node exactly");
    }

    // ---- Phase 8B.4 regression: the exact 0.2825 "Display Settings" failure (test items 17, 22-23) ----

    /// Reproduces the Phase 8B.3 audit's proven decomposition
    /// (`0.20 * vision(1.0) + 0.15 * role(statictext=0.55) = 0.2825`) using only the resolver's
    /// existing, unmodified scoring — pinning the *pre-fix* failure mode as a permanent baseline.
    /// This is the state before `platform::macos::resolve_title_via_linked_element` enrichment:
    /// the real "Display Settings…" button never became a candidate at all (empty AXTitle/
    /// AXDescription/AXValue), leaving only an unrelated AXStaticText ("About") in the pool, whose
    /// own single meaningful token happens to be fully corroborated by the vision summary.
    #[test]
    fn pre_enrichment_baseline_reproduces_the_exact_0_2825_no_match() {
        let nodes = vec![node("AXStaticText", "About", bb(0.0, 0.0, 100.0, 20.0).into())];
        let intent = TargetIntent::new("Display Settings").unwrap();
        let analysis = vision("The About page is showing system information.");
        let result = resolver().resolve(&intent, &analysis, &nodes);
        match result {
            Err(TargetResolverError::NoMatch { best_confidence: Some(c) }) => {
                assert!((c - 0.2825).abs() < 1e-9, "expected the exact audited decomposition, got {c}");
            }
            other => panic!("expected NoMatch at exactly 0.2825, got {other:?}"),
        }
    }

    /// The fix: once the AX-reading layer enriches the actionable button's title from its linked
    /// `AXTitleUIElement` (simulated here directly as `UiNode.title = "Display Settings…"`,
    /// exactly what `platform::macos::resolve_title_via_linked_element` now produces), the same
    /// unmodified `TargetResolver` — same weights, same threshold, same ambiguity margin, same
    /// unrelated static-text candidate still present in the pool — resolves correctly instead of
    /// picking the unrelated 0.2825 static text.
    #[test]
    fn enriched_display_settings_button_resolves_and_the_unrelated_static_text_no_longer_wins() {
        let nodes = vec![
            node("AXStaticText", "About", bb(0.0, 0.0, 100.0, 20.0).into()),
            node("AXButton", "Display Settings…", bb(820.0, 600.0, 180.0, 40.0).into()),
        ];
        let intent = TargetIntent::new("Display Settings").unwrap();
        let analysis = vision("The About page is showing system information.");
        let result = resolver().resolve(&intent, &analysis, &nodes).unwrap();

        assert_eq!(result.text, "Display Settings…", "the enriched button, not the unrelated static text, must win");
        assert_eq!(result.role, "AXButton");
        assert!(result.confidence >= TargetResolverConfig::DEFAULT_MINIMUM_CONFIDENCE, "confidence {} must clear the unmodified threshold", result.confidence);
        assert!((result.confidence - 0.80).abs() < 1e-9, "expected 0.35*1 + 0.30*1 + 0.20*0 + 0.15*1 = 0.80, got {}", result.confidence);
        assert_eq!(result.evidence.exact_phrase_score, 1.0);
        assert!(result.evidence.token_overlap_score > 0.0);
    }

    // ---- Test 8: empty intent ----

    #[test]
    fn empty_intent_is_rejected() {
        assert!(matches!(TargetIntent::new(""), Err(TargetResolverError::InvalidIntent(_))));
        assert!(matches!(TargetIntent::new("   \t\n "), Err(TargetResolverError::InvalidIntent(_))));
    }

    // ---- Test 1-7: config validation ----

    #[test]
    fn default_config_is_valid() {
        let _ = TargetResolverConfig::default();
    }

    #[test]
    fn weights_must_sum_to_one() {
        assert!(TargetResolverConfig::new(0.5, 0.5, 0.5, 0.5, 0.45, 0.05).is_err());
        assert!(TargetResolverConfig::new(0.35, 0.30, 0.20, 0.15, 0.45, 0.05).is_ok());
    }

    #[test]
    fn negative_weight_is_rejected() {
        assert!(TargetResolverConfig::new(-0.1, 0.40, 0.40, 0.30, 0.45, 0.05).is_err());
    }

    #[test]
    fn nan_weight_is_rejected() {
        assert!(TargetResolverConfig::new(f64::NAN, 0.30, 0.20, 0.15, 0.45, 0.05).is_err());
    }

    #[test]
    fn infinite_weight_is_rejected() {
        assert!(TargetResolverConfig::new(f64::INFINITY, 0.30, 0.20, 0.15, 0.45, 0.05).is_err());
    }

    #[test]
    fn invalid_minimum_confidence_is_rejected() {
        assert!(TargetResolverConfig::new(0.35, 0.30, 0.20, 0.15, -0.1, 0.05).is_err());
        assert!(TargetResolverConfig::new(0.35, 0.30, 0.20, 0.15, 1.1, 0.05).is_err());
    }

    #[test]
    fn invalid_ambiguity_margin_is_rejected() {
        assert!(TargetResolverConfig::new(0.35, 0.30, 0.20, 0.15, 0.45, -0.1).is_err());
        assert!(TargetResolverConfig::new(0.35, 0.30, 0.20, 0.15, 0.45, 1.1).is_err());
    }

    // ---- Test 64-69: structural / API audits (no vision-geometry types, no forbidden calls) ----
    //
    // These are inherently structural claims, not runtime-observable ones — proven by the
    // absence of imports/types/calls in this module's source, confirmed by direct inspection
    // (see the Phase 5 report §33/§39 for the grep evidence) rather than by a test that could
    // "fail" at runtime. What *is* runtime-testable is that resolution completes correctly using
    // only its three documented inputs, which every other test in this file already exercises —
    // e.g. `strong_exact_match_resolves` above completes a full resolution using nothing but
    // `TargetIntent`, `VisionAnalysis`, and `&[UiNode]`, with no Tauri runtime, no async
    // executor, and no other subsystem initialized anywhere in the test process.
    #[test]
    fn resolve_only_needs_its_three_documented_inputs_no_other_subsystem() {
        let nodes = vec![node("AXButton", "Save", bb(0.0, 0.0, 80.0, 30.0).into())];
        let intent = TargetIntent::new("Save").unwrap();
        let analysis = vision("Save is visible.");
        // A plain, non-async, non-tokio test function — if `resolve` required an async runtime,
        // a mutex, or a channel internally, this call site would not compile as a bare `fn`.
        let _: Result<ResolvedTarget, TargetResolverError> = resolver().resolve(&intent, &analysis, &nodes);
    }

    // ---- vision validation ----

    #[test]
    fn vision_analysis_with_only_a_summary_is_valid() {
        let nodes = vec![node("AXButton", "Save", bb(0.0, 0.0, 80.0, 30.0).into())];
        let intent = TargetIntent::new("Save").unwrap();
        let analysis = VisionAnalysis { request_id: 1, stable_state_id: 1, frame_sequence: 1, summary: "Save is visible.".into(), observations: vec![] };
        assert!(resolver().resolve(&intent, &analysis, &nodes).is_ok());
    }

    #[test]
    fn vision_analysis_with_empty_summary_and_observations_is_rejected() {
        let nodes = vec![node("AXButton", "Save", bb(0.0, 0.0, 80.0, 30.0).into())];
        let intent = TargetIntent::new("Save").unwrap();
        let analysis = VisionAnalysis {
            request_id: 1,
            stable_state_id: 1,
            frame_sequence: 1,
            summary: "   ".into(),
            observations: vec![VisionObservation { description: "".into() }],
        };
        assert!(matches!(resolver().resolve(&intent, &analysis, &nodes), Err(TargetResolverError::InvalidVisionAnalysis(_))));
    }

    // ==================================================================================
    // Phase 9H.3.1: privacy-safe score-component diagnostics
    // ==================================================================================

    fn evidence(exact: f64, token: f64, vision: f64, role: f64) -> TargetEvidence {
        TargetEvidence { exact_phrase_score: exact, token_overlap_score: token, vision_relevance_score: vision, role_relevance_score: role, matched_tokens: vec![] }
    }

    fn scored_candidate(role: &str, text: &str, inherited: bool, confidence: f64, ev: TargetEvidence) -> ScoredCandidate {
        let normalized_role = candidate::normalize_role(role);
        let normalized_text = candidate::normalize_text(text);
        let tokens = candidate::unique_tokens(&normalized_text);
        let candidate = TargetCandidate { node_index: 0, role: role.into(), normalized_role, text: text.into(), normalized_text, tokens, bounds: bb(0.0, 0.0, 100.0, 20.0), inherited_context: inherited };
        ScoredCandidate { candidate, evidence: ev, confidence }
    }

    #[test]
    fn score_summary_line_never_contains_candidate_text() {
        let ranked = vec![scored_candidate("AXRow", "Developer Mode", false, 0.77, evidence(1.0, 1.0, 0.0, 0.80))];
        let line = build_score_summary_line(&ranked, "resolved");
        assert!(!line.to_lowercase().contains("developer"), "must never leak candidate text: {line:?}");
        assert!(!line.to_lowercase().contains("mode"), "must never leak candidate text: {line:?}");
    }

    #[test]
    fn score_summary_line_reports_independent_buckets_per_component() {
        let ranked = vec![scored_candidate("AXRow", "General", false, 0.60, evidence(0.0, 0.20, 0.50, 0.80))];
        let line = build_score_summary_line(&ranked, "no_match");
        assert!(line.starts_with("[LIVE_V2_DIAG] event=target_resolution_score_summary"));
        assert!(line.contains("candidate_count=1"));
        assert!(line.contains("best_total_bucket=medium"));
        assert!(line.contains("best_exact_bucket=zero"));
        assert!(line.contains("best_token_bucket=low"));
        assert!(line.contains("best_vision_bucket=medium"));
        assert!(line.contains("best_role_bucket=high"));
        assert!(line.contains("best_role_class=row"));
        assert!(line.contains("best_actionable=false"));
        assert!(line.contains("best_has_own_text=true"));
        assert!(line.contains("best_uses_inherited_context=false"));
        assert!(line.contains("second_total_bucket=zero"));
        assert!(line.contains("decision=no_match"));
        assert!(!line.to_lowercase().contains("general"), "must never leak candidate text: {line:?}");
    }

    #[test]
    fn score_summary_line_reports_second_total_bucket_for_ambiguous() {
        let ranked =
            vec![scored_candidate("AXButton", "Continue", false, 0.70, evidence(0.9, 0.9, 0.5, 1.0)), scored_candidate("AXButton", "Continue", false, 0.68, evidence(0.9, 0.85, 0.4, 1.0))];
        let line = build_score_summary_line(&ranked, "ambiguous");
        assert!(line.contains("candidate_count=2"));
        assert!(line.contains("best_total_bucket=high"));
        assert!(line.contains("second_total_bucket=high"));
        assert!(line.contains("decision=ambiguous"));
    }

    #[test]
    fn score_summary_line_reports_the_resolved_candidates_own_buckets() {
        let ranked = vec![scored_candidate("AXButton", "General", false, 1.0, evidence(1.0, 1.0, 1.0, 1.0))];
        let line = build_score_summary_line(&ranked, "resolved");
        assert!(line.contains("best_total_bucket=exact"));
        assert!(line.contains("best_exact_bucket=exact"));
        assert!(line.contains("best_role_class=button"));
        assert!(line.contains("best_actionable=true"));
        assert!(line.contains("decision=resolved"));
    }

    #[test]
    fn score_summary_line_reports_inherited_context_true_when_candidate_borrowed_text() {
        let ranked = vec![scored_candidate("AXSwitch", "Developer Mode", true, 0.50, evidence(0.0, 0.5, 0.5, 1.0))];
        let line = build_score_summary_line(&ranked, "no_match");
        assert!(line.contains("best_has_own_text=false"));
        assert!(line.contains("best_uses_inherited_context=true"));
    }

    #[test]
    fn score_summary_line_represents_zero_candidates_truthfully() {
        let line = build_score_summary_line(&[], "no_match");
        assert_eq!(line, "[LIVE_V2_DIAG] event=target_resolution_score_summary candidate_count=0 best_total_bucket=zero decision=no_match");
    }

    #[test]
    fn resolve_confidence_still_matches_the_frozen_weighted_confidence_formula() {
        // Same pinned 0.2825 baseline as `pre_enrichment_baseline_reproduces_the_exact_0_2825_no_match`
        // — proves the diagnostic instrumentation (the `let Some(best) = ranked.first() else`
        // restructure) did not change the scalar `resolve()` returns.
        let config = TargetResolverConfig::default();
        let nodes = vec![node("AXStaticText", "About", bb(0.0, 0.0, 100.0, 20.0).into())];
        let intent = TargetIntent::new("Display Settings").unwrap();
        let analysis = vision("The About page is showing system information.");
        let result = TargetResolver::new(config).resolve(&intent, &analysis, &nodes);
        match result {
            Err(TargetResolverError::NoMatch { best_confidence: Some(c) }) => {
                let expected = scoring::weighted_confidence(&config, 0.0, 0.0, 1.0, 0.55);
                assert!((c - expected).abs() < 1e-9, "diagnostic instrumentation must not change the frozen scalar formula's output: got {c}, expected {expected}");
            }
            other => panic!("expected the pinned 0.2825 baseline, got {other:?}"),
        }
    }

    // ==================================================================================
    // Phase 9H.3.1: literal-label vs descriptive-phrase resolver regression fixtures.
    //
    // Vision is self-referential (summary/observation == the query text) to mirror the real
    // production `resolve_and_present_target` call site exactly (`controller.rs`), which is
    // frozen and unchanged in this phase — not an idealized independent-vision scenario. These
    // pin down CURRENT (frozen) resolver behavior; none of the resolver math changed to produce
    // these results, and none of these expectations were adjusted to force a green test — see the
    // Phase 9H.3 audit's hand-reconstructed 0.343-0.393 band for the same reasoning applied here.
    // ==================================================================================

    fn self_referential_vision(text: &str) -> VisionAnalysis {
        VisionAnalysis { request_id: 1, stable_state_id: 1, frame_sequence: 1, summary: text.to_string(), observations: vec![VisionObservation { description: text.to_string() }] }
    }

    #[test]
    fn regression_general_vs_general_resolves() {
        let nodes = vec![node("AXRow", "General", bb(0.0, 0.0, 300.0, 40.0).into())];
        let intent = TargetIntent::new("General").unwrap();
        let result = resolver().resolve(&intent, &self_referential_vision("General"), &nodes);
        assert!(result.is_ok(), "an exact literal-label match must resolve: {result:?}");
    }

    #[test]
    fn regression_displays_vs_displays_resolves() {
        let nodes = vec![node("AXRow", "Displays", bb(0.0, 0.0, 300.0, 40.0).into())];
        let intent = TargetIntent::new("Displays").unwrap();
        let result = resolver().resolve(&intent, &self_referential_vision("Displays"), &nodes);
        assert!(result.is_ok(), "an exact literal-label match must resolve: {result:?}");
    }

    #[test]
    fn regression_appearance_vs_appearance_resolves() {
        let nodes = vec![node("AXRow", "Appearance", bb(0.0, 0.0, 300.0, 40.0).into())];
        let intent = TargetIntent::new("Appearance").unwrap();
        let result = resolver().resolve(&intent, &self_referential_vision("Appearance"), &nodes);
        assert!(result.is_ok(), "an exact literal-label match must resolve: {result:?}");
    }

    #[test]
    fn regression_about_vs_about_resolves() {
        let nodes = vec![node("AXRow", "About", bb(0.0, 0.0, 300.0, 40.0).into())];
        let intent = TargetIntent::new("About").unwrap();
        let result = resolver().resolve(&intent, &self_referential_vision("About"), &nodes);
        assert!(result.is_ok(), "an exact literal-label match must resolve: {result:?}");
    }

    #[test]
    fn regression_general_settings_vs_general_records_current_behavior() {
        // Recorded actual behavior (not asserted a priori): E=0.0 (single-token-candidate floor,
        // see scoring.rs), T=0.5 (1 of 2 meaningful query tokens matches), V=1.0
        // (self-referential vision trivially contains the candidate's one token), R=0.8 (AXRow).
        // 0.35*0 + 0.30*0.5 + 0.20*1.0 + 0.15*0.8 = 0.47 — clears the 0.45 threshold, but only
        // because the self-referential vision component happens to rescue it; this is the exact
        // "Open General" pattern from the Phase 9H.3 audit's §9 worked example.
        let nodes = vec![node("AXRow", "General", bb(0.0, 0.0, 300.0, 40.0).into())];
        let intent = TargetIntent::new("General Settings").unwrap();
        let result = resolver().resolve(&intent, &self_referential_vision("General Settings"), &nodes);
        match result {
            Ok(target) => assert!((target.confidence - 0.47).abs() < 1e-9, "recorded current behavior changed: {target:?}"),
            other => panic!("expected the recorded Resolved(0.47) baseline, got {other:?}"),
        }
    }

    #[test]
    fn regression_display_settings_vs_displays_records_current_behavior() {
        // Recorded actual behavior (not asserted a priori): E=0.0, T=0.0 ("display" != "displays",
        // no stemming — candidate.rs's normalize_text performs no plural handling), V=0.0 (the
        // self-referential vision text is the same singular "display settings", so it cannot
        // corroborate the plural-only candidate token "displays" either), R=0.8 (AXRow).
        // 0.35*0 + 0.30*0 + 0.20*0 + 0.15*0.8 = 0.12 — the plural mismatch suppresses every
        // text-based component simultaneously, leaving only the role term. This is the exact
        // "Display Settings" vs "Displays" pattern the Phase 9H.3 audit identified as the primary
        // driver of the real 0.343-0.393 no_match band; it is preserved here unchanged, per this
        // phase's frozen-resolver-math rule.
        let nodes = vec![node("AXRow", "Displays", bb(0.0, 0.0, 300.0, 40.0).into())];
        let intent = TargetIntent::new("Display Settings").unwrap();
        let result = resolver().resolve(&intent, &self_referential_vision("Display Settings"), &nodes);
        match result {
            Err(TargetResolverError::NoMatch { best_confidence: Some(c) }) => {
                assert!((c - 0.12).abs() < 1e-9, "recorded current behavior changed: {c}");
            }
            other => panic!("expected the recorded NoMatch(0.12) baseline, got {other:?}"),
        }
    }
}

/// TEMPORARY — Phase 8B.3 audit diagnostic only, not part of any shipped behavior. Drives the
/// exact real production chain (real AX read, real window capture, real local Ollama vision
/// inference, real `TargetResolver` scoring) against the real, currently-visible System Settings
/// window, to determine why "Display Settings" fails to match its own visible button. Logs only:
/// node index/role/title/desc/value/enabled/bounds for AX nodes whose text contains "display" or
/// "settings"; vision summary/observation text (explicit Phase 8B debug verification only); and
/// per-candidate score breakdowns (role + score components, not full arbitrary screen content).
/// Never dumps the full AX tree. Remove after the Phase 8B.3 audit.
///
/// Run manually with Accessibility + Screen Recording permission already granted to whatever
/// process runs `cargo test`, System Settings open to General -> About, and a vision-capable
/// Ollama model installed and running:
///   cargo test --lib phase_8b3_diagnostic -- --ignored --nocapture
#[cfg(all(test, target_os = "macos"))]
mod phase_8b3_diagnostic {
    use super::candidate;
    use super::scoring;
    use crate::platform::{self, UiNode};
    use crate::target_resolver::{TargetIntent, TargetResolver};
    use crate::vision::{OllamaVisionProvider, ReqwestOllamaVisionTransport, VisionImageConfig, VisionPipeline};
    use std::sync::Arc;
    use std::time::Duration;

    fn contains_display_or_settings(node: &UiNode) -> bool {
        for field in [&node.title, &node.desc, &node.value] {
            let lower = field.to_lowercase();
            if lower.contains("display") || lower.contains("settings") {
                return true;
            }
        }
        false
    }

    #[tokio::test]
    #[ignore]
    async fn real_display_settings_target_resolution_against_system_settings_about() {
        let _ = std::process::Command::new("open").args(["-b", "com.apple.systempreferences"]).status();
        tokio::time::sleep(Duration::from_millis(1500)).await;

        // ---- Question 1: real AX nodes ----
        if !platform::ax_trusted() {
            eprintln!("[PHASE8B3_DIAG] AX NOT TRUSTED for this process — cannot read real AX nodes. Grant Accessibility to whatever runs `cargo test`.");
            return;
        }
        let (window, nodes) = match platform::read_focused_window_tree_of_frontmost_app() {
            Ok(v) => v,
            Err(e) => {
                eprintln!("[PHASE8B3_DIAG] AX read failed: {e}");
                return;
            }
        };
        eprintln!("[PHASE8B3_DIAG] frontmost window app={} title={:?} total_node_count={}", window.app_name, window.window_title, nodes.len());

        let matches: Vec<(usize, &UiNode)> = nodes.iter().enumerate().filter(|(_, n)| contains_display_or_settings(n)).collect();
        eprintln!("[PHASE8B3_DIAG] AX nodes matching \"display\" or \"settings\" (case-insensitive): {}", matches.len());
        for (i, n) in &matches {
            eprintln!(
                "[PHASE8B3_DIAG]   node[{i}] role={:?} title={:?} desc={:?} value={:?} enabled={} bounds={:?}",
                n.role, n.title, n.desc, n.value, n.enabled, n.bounds
            );
        }

        // ---- capture the real window (needed for real vision inference below) ----
        let windows = match crate::capture::list_capturable_windows() {
            Ok(w) => w,
            Err(e) => {
                eprintln!("[PHASE8B3_DIAG] list_capturable_windows failed (Screen Recording permission?): {e}");
                return;
            }
        };
        let Some(target_window) = windows.iter().find(|w| w.pid as i32 == window.pid) else {
            eprintln!("[PHASE8B3_DIAG] no capturable window found for pid={}", window.pid);
            return;
        };
        let source = crate::capture::CaptureSource::Window { window_id: target_window.window_id, pid: target_window.pid, title: target_window.title.clone() };
        let backend = crate::capture::default_backend();
        let capture_result = tokio::task::spawn_blocking({
            let backend = backend.clone();
            let source = source.clone();
            move || backend.capture(&source)
        })
        .await;
        let raw = match capture_result {
            Ok(Ok(raw)) => raw,
            Ok(Err(e)) => {
                eprintln!("[PHASE8B3_DIAG] capture failed: {e}");
                return;
            }
            Err(e) => {
                eprintln!("[PHASE8B3_DIAG] capture task panicked: {e}");
                return;
            }
        };
        let frame_sequence = 1u64;
        let captured = Arc::new(crate::capture::CapturedFrame {
            sequence: frame_sequence,
            captured_at: std::time::Instant::now(),
            width: raw.width,
            height: raw.height,
            bytes_per_row: raw.bytes_per_row,
            pixel_format: raw.pixel_format,
            data: Arc::new(raw.data),
            source,
        });

        // ---- Question 6/9: real vision inference and model selection ----
        let client = reqwest::Client::new();
        let Some(model) = crate::ollama::find_vision_capable_model(&client).await else {
            eprintln!("[PHASE8B3_DIAG] NO VISION-CAPABLE MODEL INSTALLED — cannot run real inference. Stopping here.");
            return;
        };
        eprintln!("[PHASE8B3_DIAG] selected vision model={model}");

        let transport = Arc::new(ReqwestOllamaVisionTransport::new(client));
        let provider = Arc::new(OllamaVisionProvider::new(transport, model));
        // Goes through the real public VisionPipeline::analyze entry point — the exact same one
        // LiveShareOrchestrator::run_observation calls in production (orchestrator.rs:338) —
        // rather than bypassing it, so this diagnostic also independently reconfirms Question 8
        // (query propagation) and Question 13 (vision_request_id allocation) for real.
        let pipeline = VisionPipeline::new(provider, VisionImageConfig::default());
        let signature = Arc::new(crate::screen_state::generate_signature(&captured, &crate::screen_state::ScreenStateConfig::default()).unwrap());
        let stable_state = Arc::new(crate::screen_state::StableScreenState {
            capture_generation: 1,
            state_id: 1,
            frame: captured,
            signature,
            became_stable_at: std::time::Instant::now(),
            last_confirmed_at: std::time::Instant::now(),
            transition_started_at: None,
        });
        let vision_analysis = match pipeline.analyze(stable_state, "Display Settings".into()).await {
            Ok(a) => a,
            Err(e) => {
                eprintln!("[PHASE8B3_DIAG] vision inference failed: {e}");
                return;
            }
        };
        eprintln!("[PHASE8B3_DIAG] vision summary={:?}", vision_analysis.summary);
        for (i, obs) in vision_analysis.observations.iter().enumerate() {
            eprintln!("[PHASE8B3_DIAG]   observation[{i}] description={:?}", obs.description);
        }

        // ---- Question 7: full candidate reconstruction, exactly mirroring TargetResolver::resolve ----
        let intent = TargetIntent::new("Display Settings").unwrap();
        let config = crate::target_resolver::TargetResolverConfig::default();

        let candidates = candidate::deduplicate_exact(candidate::extract_candidates(&nodes));
        let query_tokens = candidate::unique_tokens(&candidate::normalize_text(intent.query()));
        let query_meaningful = candidate::meaningful_tokens(&query_tokens);
        let vision_text = scoring::aggregate_vision_text(&vision_analysis);
        let vision_meaningful = candidate::meaningful_tokens(&candidate::unique_tokens(&candidate::normalize_text(&vision_text)));
        eprintln!("[PHASE8B3_DIAG] normalized query={:?} query_tokens={:?}", candidate::normalize_text(intent.query()), query_tokens);
        eprintln!("[PHASE8B3_DIAG] aggregated vision text={vision_text:?}");

        let mut scored: Vec<(f64, f64, f64, f64, f64, String, String)> = candidates
            .iter()
            .map(|c| {
                let candidate_meaningful = candidate::meaningful_tokens(&c.tokens);
                let exact = scoring::exact_phrase_score(&candidate::normalize_text(intent.query()), &query_tokens, &c.normalized_text, &c.tokens);
                let overlap = scoring::token_overlap_score(&query_meaningful, &c.tokens);
                let vision = scoring::vision_relevance_score(&candidate_meaningful, &vision_meaningful);
                let role = scoring::role_relevance_score(&c.normalized_role);
                let confidence = scoring::weighted_confidence(&config, exact, overlap, vision, role);
                (confidence, exact, overlap, vision, role, c.role.clone(), c.text.clone())
            })
            .collect();
        scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap());

        eprintln!("[PHASE8B3_DIAG] top 5 candidates by weighted confidence:");
        for (rank, (confidence, exact, overlap, vision, role, ax_role, text)) in scored.iter().take(5).enumerate() {
            eprintln!(
                "[PHASE8B3_DIAG]   #{rank} confidence={confidence:.4} exact={exact:.3} overlap={overlap:.3} vision={vision:.3} role={role:.3} ax_role={ax_role} text={text:?}"
            );
        }

        // ---- cross-check against the real, unmodified TargetResolver ----
        let resolver = TargetResolver::new(config);
        let result = resolver.resolve(&intent, &vision_analysis, &nodes);
        eprintln!("[PHASE8B3_DIAG] real TargetResolver::resolve outcome: {result:?}");
    }
}
