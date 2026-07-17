//! Phase 12.3E — local-only planner/intent metrics. An in-process, best-effort observability aid
//! for the intent fast path (Phase 12.3A) and the planner pipeline it sits in front of —
//! deliberately not a telemetry pipeline: nothing here is ever sent anywhere, it only accumulates
//! for the lifetime of the running process and is readable via `skill_metrics`.
//!
//! Scope note: `fast_path_hits`/`fast_path_misses`/`llm_intent_calls` count only the Phase 12.3A
//! intent fast path (`intent::fast_path::recognize`), not the older, narrower bare-launch shortcut
//! (`commands::skills::fast_path_launch`, Phase 12.2F) — that shortcut bypasses intent *and*
//! planner entirely and already has its own dedicated log line, so folding it into these counters
//! would blur exactly the comparison these metrics exist to make (how often the new lexical
//! classifier itself avoids an LLM call).
//!
//! All counters are plain relaxed atomics: this is a coarse, approximate local aid, not a
//! correctness-critical or externally-consumed metric — `Ordering::Relaxed` is deliberately the
//! weakest ordering that still gives each individual counter monotonic, non-torn increments across
//! threads, exactly what a best-effort count needs and nothing more.

use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Default)]
pub struct PlannerMetrics {
    fast_path_hits: AtomicU64,
    fast_path_misses: AtomicU64,
    llm_intent_calls: AtomicU64,
    clarification_count: AtomicU64,
    unsupported_count: AtomicU64,
    planner_success: AtomicU64,
    planner_failure: AtomicU64,
    intent_latency_total_ms: AtomicU64,
    intent_latency_samples: AtomicU64,
    planner_latency_total_ms: AtomicU64,
    planner_latency_samples: AtomicU64,
    /// Phase 12.4A — a `click_element`/`press_key`/`type_text` request recognized by
    /// `intent::fast_path::recognize_deterministic_action` and executed directly, skipping *both*
    /// the intent and planner LLM calls. Distinct from `fast_path_hits` (12.3A, intent-stage-only)
    /// and the older bare-launch shortcut (12.2F, which has no counter of its own at all) — kept
    /// separate for the same reason `fast_path_hits`/`llm_intent_calls` are scoped narrowly: so
    /// each counter answers one clean question.
    exec_fast_path_hits: AtomicU64,
    /// Phase 12.4B — a successful run that received the full holistic `goal_verification` check.
    verification_run: AtomicU64,
    /// Phase 12.4B — a successful run whose plan was "lightweight verifiable"
    /// (`engine::plan_is_lightweight_verifiable`) and so skipped the holistic check entirely.
    verification_skipped: AtomicU64,
}

/// A point-in-time read of every counter, plus derived averages — what `skill_metrics` actually
/// returns. Averages are `0.0` (never NaN/division-by-zero) when no samples have been recorded yet.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize)]
pub struct PlannerMetricsSnapshot {
    pub fast_path_hits: u64,
    pub fast_path_misses: u64,
    pub llm_intent_calls: u64,
    pub clarification_count: u64,
    pub unsupported_count: u64,
    pub planner_success: u64,
    pub planner_failure: u64,
    pub avg_intent_latency_ms: f64,
    pub avg_planner_latency_ms: f64,
    pub exec_fast_path_hits: u64,
    pub verification_run: u64,
    pub verification_skipped: u64,
}

impl PlannerMetrics {
    pub fn record_fast_path_hit(&self) {
        self.fast_path_hits.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_fast_path_miss(&self) {
        self.fast_path_misses.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_llm_intent_call(&self) {
        self.llm_intent_calls.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_clarification(&self) {
        self.clarification_count.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_unsupported(&self) {
        self.unsupported_count.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_planner_success(&self) {
        self.planner_success.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_planner_failure(&self) {
        self.planner_failure.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_exec_fast_path_hit(&self) {
        self.exec_fast_path_hits.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_verification_run(&self) {
        self.verification_run.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_verification_skipped(&self) {
        self.verification_skipped.fetch_add(1, Ordering::Relaxed);
    }

    /// Only meaningful for a latency that actually reflects an LLM round trip — callers should not
    /// record this for a fast-path/cache-hit outcome, which would silently pull the average down.
    pub fn record_intent_latency_ms(&self, ms: u64) {
        self.intent_latency_total_ms
            .fetch_add(ms, Ordering::Relaxed);
        self.intent_latency_samples.fetch_add(1, Ordering::Relaxed);
    }

    /// Only meaningful when `planner::plan` was actually invoked — callers should not record this
    /// for a plan-cache hit, which never calls the planner LLM.
    pub fn record_planner_latency_ms(&self, ms: u64) {
        self.planner_latency_total_ms
            .fetch_add(ms, Ordering::Relaxed);
        self.planner_latency_samples.fetch_add(1, Ordering::Relaxed);
    }

    pub fn snapshot(&self) -> PlannerMetricsSnapshot {
        let intent_samples = self.intent_latency_samples.load(Ordering::Relaxed);
        let planner_samples = self.planner_latency_samples.load(Ordering::Relaxed);
        PlannerMetricsSnapshot {
            fast_path_hits: self.fast_path_hits.load(Ordering::Relaxed),
            fast_path_misses: self.fast_path_misses.load(Ordering::Relaxed),
            llm_intent_calls: self.llm_intent_calls.load(Ordering::Relaxed),
            clarification_count: self.clarification_count.load(Ordering::Relaxed),
            unsupported_count: self.unsupported_count.load(Ordering::Relaxed),
            planner_success: self.planner_success.load(Ordering::Relaxed),
            planner_failure: self.planner_failure.load(Ordering::Relaxed),
            avg_intent_latency_ms: if intent_samples == 0 {
                0.0
            } else {
                self.intent_latency_total_ms.load(Ordering::Relaxed) as f64 / intent_samples as f64
            },
            avg_planner_latency_ms: if planner_samples == 0 {
                0.0
            } else {
                self.planner_latency_total_ms.load(Ordering::Relaxed) as f64
                    / planner_samples as f64
            },
            exec_fast_path_hits: self.exec_fast_path_hits.load(Ordering::Relaxed),
            verification_run: self.verification_run.load(Ordering::Relaxed),
            verification_skipped: self.verification_skipped.load(Ordering::Relaxed),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_of_a_fresh_metrics_struct_is_all_zero() {
        let metrics = PlannerMetrics::default();
        let snapshot = metrics.snapshot();
        assert_eq!(snapshot.fast_path_hits, 0);
        assert_eq!(snapshot.fast_path_misses, 0);
        assert_eq!(snapshot.llm_intent_calls, 0);
        assert_eq!(snapshot.clarification_count, 0);
        assert_eq!(snapshot.unsupported_count, 0);
        assert_eq!(snapshot.planner_success, 0);
        assert_eq!(snapshot.planner_failure, 0);
        assert_eq!(snapshot.avg_intent_latency_ms, 0.0);
        assert_eq!(snapshot.avg_planner_latency_ms, 0.0);
        assert_eq!(snapshot.exec_fast_path_hits, 0);
        assert_eq!(snapshot.verification_run, 0);
        assert_eq!(snapshot.verification_skipped, 0);
    }

    #[test]
    fn counters_increment_independently() {
        let metrics = PlannerMetrics::default();
        metrics.record_fast_path_hit();
        metrics.record_fast_path_hit();
        metrics.record_fast_path_miss();
        metrics.record_llm_intent_call();
        metrics.record_clarification();
        metrics.record_unsupported();
        metrics.record_unsupported();
        metrics.record_planner_success();
        metrics.record_planner_failure();

        let snapshot = metrics.snapshot();
        assert_eq!(snapshot.fast_path_hits, 2);
        assert_eq!(snapshot.fast_path_misses, 1);
        assert_eq!(snapshot.llm_intent_calls, 1);
        assert_eq!(snapshot.clarification_count, 1);
        assert_eq!(snapshot.unsupported_count, 2);
        assert_eq!(snapshot.planner_success, 1);
        assert_eq!(snapshot.planner_failure, 1);
    }

    #[test]
    fn exec_fast_path_and_verification_counters_increment_independently() {
        let metrics = PlannerMetrics::default();
        metrics.record_exec_fast_path_hit();
        metrics.record_exec_fast_path_hit();
        metrics.record_exec_fast_path_hit();
        metrics.record_verification_run();
        metrics.record_verification_skipped();
        metrics.record_verification_skipped();

        let snapshot = metrics.snapshot();
        assert_eq!(snapshot.exec_fast_path_hits, 3);
        assert_eq!(snapshot.verification_run, 1);
        assert_eq!(snapshot.verification_skipped, 2);
    }

    #[test]
    fn average_intent_latency_is_the_mean_of_recorded_samples() {
        let metrics = PlannerMetrics::default();
        metrics.record_intent_latency_ms(100);
        metrics.record_intent_latency_ms(200);
        metrics.record_intent_latency_ms(300);
        assert_eq!(metrics.snapshot().avg_intent_latency_ms, 200.0);
    }

    #[test]
    fn average_planner_latency_is_the_mean_of_recorded_samples() {
        let metrics = PlannerMetrics::default();
        metrics.record_planner_latency_ms(50);
        metrics.record_planner_latency_ms(150);
        assert_eq!(metrics.snapshot().avg_planner_latency_ms, 100.0);
    }
}
