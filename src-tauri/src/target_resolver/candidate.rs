use crate::platform::{BoundingBox, UiNode};
use std::collections::HashSet;

/// A tiny, explicit, hand-maintained set of command/action words that carry little
/// distinguishing meaning for *overlap* scoring specifically (see `meaningful_tokens`).
/// Deliberately small and deterministic — not a general-purpose NLP stop-word list, and not
/// used for exact-phrase matching at all (a literal AX label of "Turn Off" must still be able to
/// exact-match a query of "Turn Off"; only the *overlap* denominator benefits from ignoring
/// filler words like "turn"/"on" so that "turn on developer mode" can score strongly against an
/// AX label that is just "Developer Mode"). See the Phase 5 report §15 for the full reasoning,
/// including why a general stop-word removal pass was deliberately rejected.
const OVERLAP_STOP_WORDS: &[&str] = &["the", "a", "an", "to", "on", "off", "turn", "enable", "disable", "click", "open", "select", "find", "show", "go"];

/// Deterministic text normalization: lowercase, and collapse every run of whitespace or
/// punctuation (`-`, `_`, `&`, `/`, `\`, `,`, `;`, `:`, `.`, `!`, `?`, brackets, quotes, `…`,
/// and anything else that isn't alphanumeric) into a single word-boundary space. Leading and
/// trailing separators are dropped entirely (never produce a leading/trailing space).
///
/// Unicode: lowercasing uses `char::to_lowercase()` (not the ASCII-only variant), so non-ASCII
/// letters lowercase correctly; "alphanumeric" is `char::is_alphanumeric()`, so non-Latin
/// scripts' letters/digits are preserved as word characters rather than being treated as
/// punctuation and stripped.
///
/// ```text
/// "Developer Mode"          -> "developer mode"
/// "  Developer   Mode  "    -> "developer mode"
/// "Privacy & Security"      -> "privacy security"
/// "developer-mode"          -> "developer mode"
/// "Screen Recording…"       -> "screen recording"
/// ```
pub(super) fn normalize_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut pending_space = false;
    let mut started = false;

    for ch in input.chars() {
        if ch.is_alphanumeric() {
            if pending_space && started {
                out.push(' ');
            }
            pending_space = false;
            started = true;
            for lower in ch.to_lowercase() {
                out.push(lower);
            }
        } else if started {
            pending_space = true;
        }
    }
    out
}

/// Splits already-normalized text (single-space-separated, per `normalize_text`) into tokens,
/// preserving order and duplicates.
fn tokenize(normalized: &str) -> Vec<String> {
    normalized.split(' ').filter(|s| !s.is_empty()).map(str::to_string).collect()
}

/// Tokenizes and removes duplicates, preserving first-occurrence order — repeated words (e.g.
/// "developer developer developer") must never inflate overlap/phrase scores relative to the
/// word appearing once.
pub(super) fn unique_tokens(normalized: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for tok in tokenize(normalized) {
        if seen.insert(tok.clone()) {
            out.push(tok);
        }
    }
    out
}

/// Filters `tokens` down to the ones that carry distinguishing meaning for overlap scoring (see
/// `OVERLAP_STOP_WORDS`). If filtering would remove *every* token (e.g. the input was entirely
/// stop words), falls back to the original, unfiltered token list — an overlap-scoring
/// denominator must never become zero because of this filter (see the Phase 5 report §17 for
/// why a bare 0/0 was rejected in favor of this deterministic fallback).
pub(super) fn meaningful_tokens(tokens: &[String]) -> Vec<String> {
    let filtered: Vec<String> = tokens.iter().filter(|t| !OVERLAP_STOP_WORDS.contains(&t.as_str())).cloned().collect();
    if filtered.is_empty() {
        tokens.to_vec()
    } else {
        filtered
    }
}

/// Normalizes an AX role string for comparison/scoring: strips the `"AX"` prefix (reusing the
/// exact convention `platform::macos::serialize_nodes` already uses for its own text output —
/// see `role_word = n.role.strip_prefix("AX").unwrap_or(&n.role)`) and lowercases the result.
/// `"AXButton"` -> `"button"`, `"AXStaticText"` -> `"statictext"`.
pub(super) fn normalize_role(role: &str) -> String {
    role.strip_prefix("AX").unwrap_or(role).to_lowercase()
}

/// One AX node that qualifies as a possible resolution target: it has valid, usable geometry
/// (`UiNode.bounds` is `Some`, and — since `platform::BoundingBox::new` already guarantees
/// finite coordinates and strictly-positive width/height for any `Some` value — nothing further
/// needs validating here) and non-empty aggregated semantic text.
///
/// `node_index` is the candidate's position in the original `&[UiNode]` slice passed to
/// `TargetResolver::resolve` — this is both a stable identity for deduplication bookkeeping and
/// the final deterministic tie-breaker in ranking (see `resolver.rs`).
#[derive(Debug, Clone)]
pub(super) struct TargetCandidate {
    pub node_index: usize,
    pub role: String,
    pub normalized_role: String,
    /// Aggregated, deduplicated, original-case semantic text (see `aggregate_semantic_text`) —
    /// this is what ends up in `ResolvedTarget.text` if this candidate wins. May be borrowed from
    /// a structurally-grounded containing ancestor (see `inherited_context`) rather than the
    /// node's own fields.
    pub text: String,
    pub normalized_text: String,
    /// Unique normalized tokens of `text` (raw — not stop-word filtered; see
    /// `meaningful_tokens` for the filtered view used specifically in overlap scoring).
    pub tokens: Vec<String>,
    pub bounds: BoundingBox,
    /// Phase 9H.1 (Stage 5, parent/child semantic context): `true` when `text` was borrowed from
    /// a containing ancestor via `inherit_context_text` rather than the node's own title/desc/
    /// value — bounded diagnostics-only bookkeeping, never consulted by scoring itself (an
    /// inherited-text candidate is scored identically to a native one; see `resolver.rs`'s
    /// candidate-rank diagnostics for where this is surfaced).
    pub inherited_context: bool,
}

/// Aggregates a node's own semantic text fields — `title`, then `desc`, then `value`, in that
/// priority order — deduplicating by *normalized* form while preserving the first-seen original
/// text (so `title="Developer Mode"` + `desc="Developer Mode"` produces `"Developer Mode"`, not
/// `"Developer Mode Developer Mode"`). Only `UiNode`'s three actual textual fields are used —
/// there is no separate `label`/`help`/`role_description` field on the real struct (see the
/// Phase 5 report §2/§13 for the field-by-field confirmation).
fn aggregate_semantic_text(node: &UiNode) -> String {
    let mut parts: Vec<&str> = Vec::new();
    let mut seen_normalized: HashSet<String> = HashSet::new();

    for field in [node.title.as_str(), node.desc.as_str(), node.value.as_str()] {
        let trimmed = field.trim();
        if trimmed.is_empty() {
            continue;
        }
        let norm = normalize_text(trimmed);
        if norm.is_empty() {
            continue;
        }
        if seen_normalized.insert(norm) {
            parts.push(trimmed);
        }
    }
    parts.join(" ")
}

/// Phase 9H.1 (Stage 5): actionable roles eligible for `inherit_context_text`'s bounded
/// parent-label inheritance — deliberately the same "genuinely user-operable" tier
/// `scoring::role_relevance_score` treats at `>= 0.90` (button/checkbox/radiobutton/switch/
/// menuitem/popupbutton/combobox/textfield/searchfield/link), kept as its own small explicit list
/// here rather than importing `scoring` — this is a candidate-*extraction* policy decision (which
/// nodes are even worth a context lookup), not a scoring one, and the two modules stay
/// independently auditable this way.
const CONTEXT_INHERITANCE_ROLES: &[&str] =
    &["button", "checkbox", "radiobutton", "switch", "menuitem", "popupbutton", "combobox", "textfield", "searchfield", "link"];

/// Phase 9H.3.1 (privacy-safe score diagnostics): whether `normalized_role` is in the same
/// "genuinely actionable" tier `CONTEXT_INHERITANCE_ROLES` already encodes for candidate
/// extraction — reused here, not duplicated, purely to answer a diagnostic's `best_actionable`
/// field. Never consulted by scoring, extraction, or ranking itself.
pub(super) fn is_actionable_role(normalized_role: &str) -> bool {
    CONTEXT_INHERITANCE_ROLES.contains(&normalized_role)
}

/// Phase 9H.1 (Stage 5, "parent/child semantic context"): the real-world gap this closes is a
/// macOS AX pattern the Phase 8B.4 `AXTitleUIElement` linked-title enrichment (`platform::macos`)
/// does not cover — a row/list-item element whose own `title`/`desc`/`value` *is* the visible
/// label (e.g. an `AXRow` titled "Developer Mode"), directly containing an actionable child (a
/// `AXSwitch`/`AXButton`) whose own three fields are all empty and which has no
/// `AXTitleUIElement` link at all. Without this, `extract_candidates` drops that child entirely
/// (empty aggregated text), leaving only the broad, less-actionable row as a candidate — which
/// either loses to an unrelated candidate on role relevance, or wins with the *wrong* (whole-row)
/// geometry for the overlay highlight.
///
/// For a node with empty own text, valid bounds, and an actionable role, finds the *tightest*
/// structurally-grounded containing ancestor: among all **preceding** nodes in `nodes` (AX tree
/// walks are depth-first pre-order — `platform::macos::Collector` — so any real ancestor of
/// `node_index` necessarily appears earlier in the flat list) whose own bounds fully contain
/// `node_bounds` and whose own aggregated text is non-empty, picks the one with the smallest
/// bounding-box area (the most specific/immediate container — a directly associated parent row,
/// not the whole window or an intermediate group). Returns `None` if no such node exists.
///
/// Deliberately shallow and bounded: borrows exactly *one* ancestor's own already-aggregated
/// text (never concatenates multiple ancestors, never walks siblings, never recurses into the
/// found ancestor's own ancestors) — "do not recursively concatenate the entire AX subtree." Pure
/// text lookup only; the caller always keeps the actionable node's own real bounds regardless of
/// what this returns, so it can never fabricate geometry.
fn inherit_context_text(nodes: &[UiNode], node_index: usize, node_bounds: &BoundingBox) -> Option<String> {
    let mut best: Option<(f64, String)> = None;
    for ancestor in &nodes[..node_index] {
        let Some(ancestor_bounds) = ancestor.bounds else { continue };
        if !bounds_contains(&ancestor_bounds, node_bounds) {
            continue;
        }
        let ancestor_text = aggregate_semantic_text(ancestor);
        if ancestor_text.trim().is_empty() {
            continue;
        }
        let area = ancestor_bounds.width * ancestor_bounds.height;
        if best.as_ref().is_none_or(|(best_area, _)| area < *best_area) {
            best = Some((area, ancestor_text));
        }
    }
    best.map(|(_, text)| text)
}

/// Extracts candidates directly from the flat `&[UiNode]` slice `platform::read_window_tree`/
/// `read_focused_window_tree_of_frontmost_app` produce (see the Phase 5 report §2/§11 for why
/// this is a flat list, not a nested tree, and what that means for traversal — there is none:
/// this is a single pass over the slice, no recursion, no explicit stack, so a pathologically
/// deep or wide AX tree cannot cause a stack overflow here regardless of size). A node becomes a
/// candidate if it has valid bounds and either non-empty aggregated semantic text of its own, or
/// (Phase 9H.1, Stage 5) an actionable role with a structurally-grounded containing ancestor's
/// text available via `inherit_context_text` — a node with a name but no geometry, or geometry
/// but no meaningful text anywhere (own or inherited), or a non-actionable role with no text of
/// its own (a bare `AXGroup`), is never a candidate. Descendant text is never aggregated *upward*
/// into an ancestor — only the reverse (a specific actionable descendant borrowing its own
/// specific ancestor's text) is ever performed, and only for the bounded role set above.
pub(super) fn extract_candidates(nodes: &[UiNode]) -> Vec<TargetCandidate> {
    nodes
        .iter()
        .enumerate()
        .filter_map(|(node_index, node)| {
            let bounds = node.bounds?;
            let own_text = aggregate_semantic_text(node);
            let normalized_role = normalize_role(&node.role);

            let (text, inherited_context) = if !own_text.trim().is_empty() {
                (own_text, false)
            } else if CONTEXT_INHERITANCE_ROLES.contains(&normalized_role.as_str()) {
                match inherit_context_text(nodes, node_index, &bounds) {
                    Some(inherited) => (inherited, true),
                    None => return None,
                }
            } else {
                return None;
            };

            let normalized_text = normalize_text(&text);
            let tokens = unique_tokens(&normalized_text);
            Some(TargetCandidate { node_index, role: node.role.clone(), normalized_role, text, normalized_text, tokens, bounds, inherited_context })
        })
        .collect()
}

/// Deduplicates *exact* duplicate candidates: same normalized role, same normalized text, and
/// bit-identical bounds. Bounds are compared via `f64::to_bits()` rather than approximate
/// equality — safe here specifically because every candidate's bounds already passed
/// `BoundingBox::new`'s finite-value validation (no NaN, no infinity), so bit-identity is a
/// sound, deterministic key rather than a fragile float-equality trap. This intentionally does
/// **not** deduplicate candidates that merely have similar-but-not-identical geometry (e.g. an
/// `AXRow` containing an `AXStaticText` with the same text) — that is a *containment* policy
/// decision, handled separately in `resolver.rs` (see the Phase 5 report §28), not exact
/// deduplication. Iteration order is preserved (candidates already arrive in ascending
/// `node_index` order from `extract_candidates`), so the first (lowest-index) occurrence of any
/// duplicate group is always the one kept.
pub(super) fn deduplicate_exact(candidates: Vec<TargetCandidate>) -> Vec<TargetCandidate> {
    let mut seen: HashSet<(String, String, u64, u64, u64, u64)> = HashSet::new();
    let mut out = Vec::with_capacity(candidates.len());
    for c in candidates {
        let key = (c.normalized_role.clone(), c.normalized_text.clone(), c.bounds.x.to_bits(), c.bounds.y.to_bits(), c.bounds.width.to_bits(), c.bounds.height.to_bits());
        if seen.insert(key) {
            out.push(c);
        }
    }
    out
}

/// Whether `inner`'s bounds are fully contained within `outer`'s bounds — used only for the
/// parent/child same-text containment policy (`resolver.rs`), never for click-point
/// calculation (this module computes no click point anywhere). Guards against a finite `x`/`y`
/// plus a finite `width`/`height` summing to a non-finite `right`/`bottom` (possible in
/// principle with `f64` even when each input individually validated finite).
pub(super) fn bounds_contains(outer: &BoundingBox, inner: &BoundingBox) -> bool {
    let outer_right = outer.x + outer.width;
    let outer_bottom = outer.y + outer.height;
    let inner_right = inner.x + inner.width;
    let inner_bottom = inner.y + inner.height;
    if !outer_right.is_finite() || !outer_bottom.is_finite() || !inner_right.is_finite() || !inner_bottom.is_finite() {
        return false;
    }
    inner.x >= outer.x && inner.y >= outer.y && inner_right <= outer_right && inner_bottom <= outer_bottom
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(role: &str, title: &str, desc: &str, value: &str, bounds: Option<BoundingBox>) -> UiNode {
        UiNode { role: role.into(), title: title.into(), desc: desc.into(), value: value.into(), enabled: true, bounds }
    }

    fn bounds(x: f64, y: f64, w: f64, h: f64) -> BoundingBox {
        BoundingBox::new(x, y, w, h).unwrap()
    }

    // ---- Tests 9-13: normalization ----

    #[test]
    fn normalization_lowercases_text() {
        assert_eq!(normalize_text("Developer Mode"), "developer mode");
    }

    #[test]
    fn normalization_collapses_whitespace() {
        assert_eq!(normalize_text("  Developer   Mode  "), "developer mode");
    }

    #[test]
    fn normalization_handles_ampersand() {
        assert_eq!(normalize_text("Privacy & Security"), "privacy security");
    }

    #[test]
    fn normalization_handles_hyphen() {
        assert_eq!(normalize_text("developer-mode"), "developer mode");
    }

    #[test]
    fn normalization_handles_ellipsis_and_punctuation() {
        assert_eq!(normalize_text("Screen Recording…"), "screen recording");
        assert_eq!(normalize_text("Allow screen recording?"), "allow screen recording");
    }

    // ---- Phase 8B.4 regression: query/candidate normalization equivalence (test item 19) ----

    #[test]
    fn display_settings_query_normalizes_identically_to_the_real_ax_labels_ellipsis_form() {
        // The Phase 8B.3 audit proved ellipsis was never the bug (§8 of the audit report) — this
        // pins that finding down as a permanent regression test: the query "Display Settings" and
        // the real AX-visible label "Display Settings…" (native Unicode ellipsis, exactly as
        // System Settings renders it) must normalize identically.
        assert_eq!(normalize_text("Display Settings"), normalize_text("Display Settings…"));
        assert_eq!(normalize_text("Display Settings"), "display settings");
        assert_eq!(normalize_text("Display Settings…"), "display settings");
    }

    // ---- Phase 8B.4: an AX-layer-enriched actionable control becomes a valid candidate (item 18) ----

    #[test]
    fn enriched_actionable_control_with_bounds_is_accepted_as_a_candidate() {
        // Simulates the platform::macos output *after* Phase 8B.4's linked-title enrichment: the
        // button's own AXTitle was empty, but platform::macos::resolve_title_via_linked_element
        // populated UiNode.title from the linked AXTitleUIElement's text before this UiNode ever
        // reached target_resolver. Role/enabled/bounds are exactly what the real actionable
        // control's own attributes would be — never the linked title element's.
        let enriched_button = node("AXButton", "Display Settings…", "", "", bounds(820.0, 600.0, 180.0, 40.0).into());
        let candidates = extract_candidates(&[enriched_button]);
        assert_eq!(candidates.len(), 1, "an enriched control with real bounds and non-empty text must be admitted as a candidate");
        assert_eq!(candidates[0].text, "Display Settings…");
        assert_eq!(candidates[0].normalized_text, "display settings");
        assert_eq!(candidates[0].role, "AXButton");
    }

    // ---- Test 14-15: tokenization ----

    #[test]
    fn tokenization_is_deterministic() {
        let normalized = normalize_text("turn on developer mode");
        assert_eq!(unique_tokens(&normalized), vec!["turn", "on", "developer", "mode"]);
        // running it again must produce the exact same result
        assert_eq!(unique_tokens(&normalized), vec!["turn", "on", "developer", "mode"]);
    }

    #[test]
    fn duplicate_tokens_do_not_inflate_the_token_list() {
        let normalized = normalize_text("developer developer developer");
        assert_eq!(unique_tokens(&normalized), vec!["developer"]);
    }

    // ---- role normalization ----

    #[test]
    fn role_normalization_strips_ax_prefix_and_lowercases() {
        assert_eq!(normalize_role("AXButton"), "button");
        assert_eq!(normalize_role("AXStaticText"), "statictext");
        assert_eq!(normalize_role("Button"), "button");
    }

    // ---- Tests 28-34: candidate geometry validation (via extract_candidates) ----

    #[test]
    fn node_without_bounds_is_excluded() {
        let nodes = vec![node("AXButton", "Continue", "", "", None)];
        assert!(extract_candidates(&nodes).is_empty());
    }

    // ---- Phase 9H.1 (Stage 5): parent/child semantic context inheritance ----

    #[test]
    fn empty_actionable_child_inherits_the_containing_row_label() {
        // The exact macOS Settings pattern the brief describes: an AXRow whose own title IS the
        // visible label, directly containing an AXSwitch with no text of its own and no linked
        // title element either.
        let nodes = vec![
            node("AXRow", "Developer Mode", "", "", bounds(100.0, 100.0, 500.0, 50.0).into()),
            node("AXSwitch", "", "", "", bounds(520.0, 110.0, 40.0, 24.0).into()),
        ];
        let candidates = extract_candidates(&nodes);
        assert_eq!(candidates.len(), 2);
        let switch = candidates.iter().find(|c| c.role == "AXSwitch").expect("switch must become a candidate via inheritance");
        assert_eq!(switch.text, "Developer Mode");
        assert!(switch.inherited_context);
        assert_eq!(switch.bounds, bounds(520.0, 110.0, 40.0, 24.0), "geometry must remain the switch's own real bounds, never the row's");
    }

    #[test]
    fn empty_non_actionable_node_does_not_inherit_context() {
        // A bare AXGroup with no text of its own must still be excluded even inside a labeled
        // row — inheritance is bounded to genuinely actionable roles only, never a blanket rule.
        let nodes = vec![
            node("AXRow", "Developer Mode", "", "", bounds(100.0, 100.0, 500.0, 50.0).into()),
            node("AXGroup", "", "", "", bounds(520.0, 110.0, 40.0, 24.0).into()),
        ];
        let candidates = extract_candidates(&nodes);
        assert_eq!(candidates.len(), 1, "the empty AXGroup must not become a candidate");
        assert_eq!(candidates[0].role, "AXRow");
    }

    #[test]
    fn empty_actionable_node_with_no_containing_ancestor_is_still_excluded() {
        // No structurally-grounded ancestor exists at all (e.g. a standalone icon button with no
        // AX text anywhere) — inheritance must not invent one.
        let nodes = vec![node("AXButton", "", "", "", bounds(0.0, 0.0, 24.0, 24.0).into())];
        assert!(extract_candidates(&nodes).is_empty());
    }

    #[test]
    fn inheritance_picks_the_tightest_immediate_ancestor_not_the_outer_group() {
        let nodes = vec![
            node("AXGroup", "Settings Panel", "", "", bounds(0.0, 0.0, 900.0, 900.0).into()), // broad outer container
            node("AXRow", "Developer Mode", "", "", bounds(100.0, 100.0, 500.0, 50.0).into()), // immediate row
            node("AXSwitch", "", "", "", bounds(520.0, 110.0, 40.0, 24.0).into()),
        ];
        let candidates = extract_candidates(&nodes);
        let switch = candidates.iter().find(|c| c.role == "AXSwitch").unwrap();
        assert_eq!(switch.text, "Developer Mode", "must borrow from the tightest containing row, not the broad outer group");
    }

    #[test]
    fn unrelated_sibling_with_non_containing_bounds_is_never_borrowed_from() {
        // Two unrelated rows side by side — the second row's actionable child must not borrow
        // the first row's label just because it happens to precede it in traversal order.
        let nodes = vec![
            node("AXRow", "Developer Mode", "", "", bounds(100.0, 100.0, 500.0, 50.0).into()),
            node("AXRow", "", "", "", bounds(100.0, 200.0, 500.0, 50.0).into()),
            node("AXSwitch", "", "", "", bounds(520.0, 210.0, 40.0, 24.0).into()),
        ];
        let candidates = extract_candidates(&nodes);
        assert!(candidates.iter().all(|c| c.role != "AXSwitch"), "a non-containing sibling must never be borrowed from");
    }

    #[test]
    fn negative_x_coordinate_is_accepted() {
        let nodes = vec![node("AXButton", "Continue", "", "", BoundingBox::new(-1200.0, 100.0, 80.0, 30.0))];
        assert_eq!(extract_candidates(&nodes).len(), 1);
    }

    #[test]
    fn negative_y_coordinate_is_accepted() {
        let nodes = vec![node("AXButton", "Continue", "", "", BoundingBox::new(100.0, -800.0, 80.0, 30.0))];
        assert_eq!(extract_candidates(&nodes).len(), 1);
    }

    // (zero/negative width, NaN, infinity are all already rejected at BoundingBox::new — see
    // platform::tests — so a UiNode can never even be constructed with such bounds as `Some`;
    // Tests 29-32 are therefore proven at the BoundingBox level already and are not re-proven
    // redundantly here — see the Phase 5 report §12 for this reasoning.)

    // ---- Tests 39-40: semantic text aggregation ----

    #[test]
    fn duplicate_text_fields_are_included_only_once() {
        let n = node("AXButton", "Developer Mode", "Developer Mode", "", bounds(0.0, 0.0, 10.0, 10.0).into());
        let text = aggregate_semantic_text(&n);
        assert_eq!(text, "Developer Mode");
    }

    #[test]
    fn title_desc_value_are_aggregated_in_priority_order() {
        let n = node("AXCheckBox", "Wi-Fi", "wireless networking", "on", bounds(0.0, 0.0, 10.0, 10.0).into());
        assert_eq!(aggregate_semantic_text(&n), "Wi-Fi wireless networking on");
    }

    // ---- Test 41-42: exact deduplication ----

    #[test]
    fn exact_duplicate_candidates_are_deduplicated() {
        let nodes = vec![
            node("AXButton", "Continue", "", "", bounds(10.0, 10.0, 80.0, 30.0).into()),
            node("AXButton", "Continue", "", "", bounds(10.0, 10.0, 80.0, 30.0).into()),
        ];
        let candidates = deduplicate_exact(extract_candidates(&nodes));
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].node_index, 0, "the first (lowest-index) occurrence must be kept");
    }

    #[test]
    fn different_roles_with_same_text_and_bounds_remain_distinct() {
        let nodes = vec![
            node("AXButton", "Continue", "", "", bounds(10.0, 10.0, 80.0, 30.0).into()),
            node("AXStaticText", "Continue", "", "", bounds(10.0, 10.0, 80.0, 30.0).into()),
        ];
        let candidates = deduplicate_exact(extract_candidates(&nodes));
        assert_eq!(candidates.len(), 2);
    }

    // ---- bounds_contains ----

    #[test]
    fn bounds_contains_detects_real_containment() {
        let outer = bounds(100.0, 100.0, 500.0, 50.0);
        let inner = bounds(120.0, 110.0, 200.0, 20.0);
        assert!(bounds_contains(&outer, &inner));
        assert!(!bounds_contains(&inner, &outer));
    }

    #[test]
    fn bounds_contains_is_false_for_unrelated_regions() {
        let a = bounds(0.0, 0.0, 50.0, 50.0);
        let b = bounds(1000.0, 1000.0, 50.0, 50.0);
        assert!(!bounds_contains(&a, &b));
        assert!(!bounds_contains(&b, &a));
    }
}
