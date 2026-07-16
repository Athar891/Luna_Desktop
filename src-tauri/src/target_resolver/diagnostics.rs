//! Phase 9H.3.1: privacy-safe, diagnostics-only helpers for the
//! `[LIVE_V2_DIAG] event=target_resolution_score_summary` line `resolver.rs` emits after every
//! resolution decision. Nothing in this module participates in scoring, ranking, or resolution —
//! it only observes, after the fact, values `resolver.rs`/`scoring.rs` already computed for their
//! own (frozen, unchanged) purposes.

/// Fixed score bucket used for every logged component *and* the total confidence — deliberately
/// one shared enum rather than two separate ones, since the total confidence (a convex
/// combination of four `0.0..=1.0` components, `scoring::weighted_confidence`) can reach exactly
/// `1.0` just as any individual component can — see `weighted_confidence`'s own
/// `confidence_is_always_bounded` test — so a truthful total bucket needs the same five-way range
/// a component bucket does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ScoreBucket {
    Zero,
    Low,
    Medium,
    High,
    Exact,
}

impl ScoreBucket {
    /// `<= 0.0` -> Zero, `0.0..0.35` -> Low, `0.35..0.65` -> Medium, `0.65..1.0` -> High,
    /// `>= 1.0` -> Exact. Pure and deterministic; bucketing a score never feeds back into scoring
    /// or ranking — it is read after `resolver.rs` has already finished deciding.
    pub(super) fn from_score(score: f64) -> Self {
        if score <= 0.0 {
            ScoreBucket::Zero
        } else if score < 0.35 {
            ScoreBucket::Low
        } else if score < 0.65 {
            ScoreBucket::Medium
        } else if score < 1.0 {
            ScoreBucket::High
        } else {
            ScoreBucket::Exact
        }
    }

    pub(super) fn as_str(self) -> &'static str {
        match self {
            ScoreBucket::Zero => "zero",
            ScoreBucket::Low => "low",
            ScoreBucket::Medium => "medium",
            ScoreBucket::High => "high",
            ScoreBucket::Exact => "exact",
        }
    }
}

/// Fixed, privacy-safe role classification for diagnostics only — the seven-category label is
/// never fed back into `scoring::role_relevance_score` or any extraction/ranking decision, and it
/// never carries the candidate's own AX role string into a log line (only one of these seven
/// fixed strings is ever emitted). Any normalized role this codebase's scoring table doesn't have
/// a closer category for honestly falls through to `"other"` rather than guessing.
pub(super) fn role_diagnostic_class(normalized_role: &str) -> &'static str {
    match normalized_role {
        "button" | "popupbutton" | "menuitem" => "button",
        "row" | "cell" | "tab" => "row",
        "statictext" => "text",
        "group" | "scrollarea" | "window" => "group",
        "checkbox" | "radiobutton" | "switch" => "checkbox",
        "link" => "link",
        _ => "other",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---- score bucket boundaries ----

    #[test]
    fn zero_score_buckets_as_zero() {
        assert_eq!(ScoreBucket::from_score(0.0).as_str(), "zero");
    }

    #[test]
    fn low_score_buckets_as_low() {
        assert_eq!(ScoreBucket::from_score(0.10).as_str(), "low");
    }

    #[test]
    fn just_below_medium_boundary_is_low() {
        assert_eq!(ScoreBucket::from_score(0.349_999).as_str(), "low");
    }

    #[test]
    fn medium_boundary_is_medium() {
        assert_eq!(ScoreBucket::from_score(0.35).as_str(), "medium");
    }

    #[test]
    fn mid_medium_score_buckets_as_medium() {
        assert_eq!(ScoreBucket::from_score(0.50).as_str(), "medium");
    }

    #[test]
    fn just_below_high_boundary_is_medium() {
        assert_eq!(ScoreBucket::from_score(0.649_999).as_str(), "medium");
    }

    #[test]
    fn high_boundary_is_high() {
        assert_eq!(ScoreBucket::from_score(0.65).as_str(), "high");
    }

    #[test]
    fn high_score_buckets_as_high() {
        assert_eq!(ScoreBucket::from_score(0.90).as_str(), "high");
    }

    #[test]
    fn component_score_of_one_buckets_as_exact() {
        assert_eq!(ScoreBucket::from_score(1.0).as_str(), "exact");
    }

    #[test]
    fn bucketing_never_mutates_the_input_score() {
        let score = 0.6789_f64;
        let _ = ScoreBucket::from_score(score);
        assert_eq!(score, 0.6789, "bucketing must be read-only with respect to the original score");
    }

    // ---- role classification ----

    #[test]
    fn role_diagnostic_mapping_uses_fixed_enum_strings() {
        assert_eq!(role_diagnostic_class("button"), "button");
        assert_eq!(role_diagnostic_class("popupbutton"), "button");
        assert_eq!(role_diagnostic_class("menuitem"), "button");
        assert_eq!(role_diagnostic_class("row"), "row");
        assert_eq!(role_diagnostic_class("cell"), "row");
        assert_eq!(role_diagnostic_class("tab"), "row");
        assert_eq!(role_diagnostic_class("statictext"), "text");
        assert_eq!(role_diagnostic_class("group"), "group");
        assert_eq!(role_diagnostic_class("scrollarea"), "group");
        assert_eq!(role_diagnostic_class("window"), "group");
        assert_eq!(role_diagnostic_class("checkbox"), "checkbox");
        assert_eq!(role_diagnostic_class("radiobutton"), "checkbox");
        assert_eq!(role_diagnostic_class("switch"), "checkbox");
        assert_eq!(role_diagnostic_class("link"), "link");
        assert_eq!(role_diagnostic_class("combobox"), "other");
        assert_eq!(role_diagnostic_class("textfield"), "other");
        assert_eq!(role_diagnostic_class("searchfield"), "other");
        assert_eq!(role_diagnostic_class("somebrandnewroletype"), "other");
    }
}
