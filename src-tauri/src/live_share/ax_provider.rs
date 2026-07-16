use crate::platform::{self, UiNode};

/// Distinguishes AX-snapshot failure from every other `LiveShareError` variant — deliberately a
/// single variant: `platform::read_focused_window_tree_of_frontmost_app`/`read_window_tree`
/// already collapse every native AX failure mode (no permission, no frontmost app, window
/// closed, AX call failure) into one `Result<_, String>`, and nothing in this module's actual
/// logic needs to distinguish them further — see the Phase 4/5 reports for the same "only
/// variants with real call sites" policy applied to `VisionError`/`TargetResolverError`.
#[derive(Debug, thiserror::Error)]
pub enum AxSnapshotError {
    #[error("AX snapshot read failed: {0}")]
    ReadFailed(String),
}

/// Reads exactly one fresh accessibility snapshot on demand. Deliberately synchronous — matches
/// `platform::read_window_tree`/`read_focused_window_tree_of_frontmost_app` (both plain blocking
/// functions) and `target_resolver::TargetResolver::resolve` (also synchronous). This trait says
/// nothing about *how* a caller schedules the call; `LiveShareOrchestrator` is the one that
/// decides to run the real implementation via `spawn_blocking` (see `NativeAxSnapshotProvider`'s
/// docs below for why).
///
/// Not `async fn` in the trait, and no boxed-future shape (unlike `vision::VisionProvider`):
/// a synchronous `fn` returning a plain `Result` is already object-safe, so there is no
/// dyn-compatibility problem to work around here.
pub trait AxSnapshotProvider: Send + Sync {
    fn read_snapshot(&self) -> Result<Vec<UiNode>, AxSnapshotError>;
}

/// Production adapter over the real macOS Accessibility tree. Always reads whatever window is
/// currently focused in the frontmost app *at the moment of the call* — never a pid/title
/// captured earlier, and never cached across calls — because a stale target from a previous
/// observation would defeat Phase 6's "always fresh AX snapshot per observation" guarantee.
///
/// **Blocking-call decision, inspected rather than assumed:** `read_focused_window_tree_of_frontmost_app`
/// walks the live AX tree via `accessibility::TreeWalker` (see `platform::macos::walk_into_nodes`),
/// issuing real cross-process AX IPC calls per queried attribute per node (role/title/value/desc/
/// enabled/position/size), bounded by `platform::macos::MAX_TREE_NODES` (400, raised from 150 by
/// the Phase 8B.5 investigation — see that constant's own docs for why) and `MAX_DEPTH` (12) but
/// with no upper bound on per-call latency — the same class of native call Phase 2's
/// `capture::MacosCaptureBackend::capture` already dispatches via `spawn_blocking` (see
/// `capture::capture_once`) specifically because it can take tens of milliseconds. For the same
/// reason, `LiveShareOrchestrator` runs this provider's `read_snapshot` inside
/// `tokio::task::spawn_blocking` rather than calling it directly on the async runtime — an AX
/// traversal must never stall a Tokio worker thread shared with the guidance loop, capture loop,
/// and screen-state detector.
pub struct NativeAxSnapshotProvider;

impl NativeAxSnapshotProvider {
    pub fn new() -> Self {
        Self
    }
}

impl Default for NativeAxSnapshotProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl AxSnapshotProvider for NativeAxSnapshotProvider {
    fn read_snapshot(&self) -> Result<Vec<UiNode>, AxSnapshotError> {
        platform::read_focused_window_tree_of_frontmost_app().map(|(_, nodes)| nodes).map_err(AxSnapshotError::ReadFailed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_provider_is_zero_sized_and_constructible() {
        let a = NativeAxSnapshotProvider::new();
        let b = NativeAxSnapshotProvider::default();
        assert_eq!(std::mem::size_of_val(&a), 0);
        assert_eq!(std::mem::size_of_val(&b), 0);
    }

    /// Native verification, honestly reported: this repository's test process is not AX-trusted
    /// (see the Phase 1 report's identical caveat for `platform::macos`'s own AX tests, and the
    /// Phase 2 report's for `capture::macos`'s Screen Recording tests) — CI/dev-machine `cargo
    /// test` runs are not granted Accessibility permission. This proves the real code path is
    /// reachable and returns the typed error the module promises, without fabricating a
    /// "verified" result the environment cannot actually produce.
    #[cfg(target_os = "macos")]
    #[test]
    fn native_ax_snapshot_provider_reaches_the_real_platform_call() {
        let provider = NativeAxSnapshotProvider::new();
        match provider.read_snapshot() {
            Ok(nodes) => {
                eprintln!("[live_share::ax_provider] NATIVE AX SNAPSHOT VERIFIED — node_count={}", nodes.len());
            }
            Err(AxSnapshotError::ReadFailed(_)) => {
                eprintln!(
                    "[live_share::ax_provider] TEST HARNESS PASSED, NATIVE AX SNAPSHOT NOT VERIFIED — \
                     Accessibility permission not granted to this test process (ax_trusted={}).",
                    platform::ax_trusted()
                );
            }
        }
    }
}
