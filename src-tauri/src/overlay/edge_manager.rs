//! Logical lifecycle for the shared-source edge overlay — session ownership and current
//! geometry/activity, backed by one native panel via `NativeEdgeOverlayBackend`. Deliberately
//! simpler than the target `OverlayManager`: there is at most one edge overlay for the one
//! active Live Share session (no generation-based supersession of *many* highlights), and no
//! bounded auto-hide lifetime — an edge overlay lives exactly as long as its owning session does
//! and disappears the moment that session says so (spec §17: not timeout-driven).
use super::edge_backend::{EdgeMode, NativeEdgeOverlayBackend, NativeEdgeRequest};
use crate::coordinate_mapping::DisplayGlobalRect;
use std::sync::Arc;
use tokio::sync::Mutex as AsyncMutex;

#[derive(Debug, Clone, thiserror::Error, PartialEq)]
pub enum EdgeOverlayError {
    #[error(transparent)]
    Native(#[from] super::edge_backend::NativeEdgeOverlayError),
}

struct ActiveEdge {
    session_id: String,
    bounds: DisplayGlobalRect,
    activity: EdgeMode,
    glow_depth_points: f64,
}

pub struct EdgeOverlayManager {
    backend: Arc<dyn NativeEdgeOverlayBackend>,
    active: AsyncMutex<Option<ActiveEdge>>,
}

impl EdgeOverlayManager {
    pub fn new(backend: Arc<dyn NativeEdgeOverlayBackend>) -> Self {
        Self { backend, active: AsyncMutex::new(None) }
    }

    /// Starts (or restarts, if a different session was previously showing) the edge overlay for
    /// `session_id`. A second `start` for the *same* session_id is treated as a geometry/state
    /// refresh, not a new presentation — callers on a move/resize tick should just call this
    /// again with the latest bounds.
    pub async fn start(
        &self,
        session_id: String,
        bounds: DisplayGlobalRect,
        activity: EdgeMode,
        glow_depth_points: f64,
    ) -> Result<(), EdgeOverlayError> {
        self.backend.show(NativeEdgeRequest { bounds, activity, glow_depth_points }).await?;
        *self.active.lock().await = Some(ActiveEdge { session_id, bounds, activity, glow_depth_points });
        Ok(())
    }

    /// Updates geometry only (window move/resize) — a no-op if `session_id` doesn't own the
    /// current overlay (a late update from a superseded session must never move a newer
    /// session's overlay).
    pub async fn update_geometry(&self, session_id: &str, bounds: DisplayGlobalRect) -> Result<(), EdgeOverlayError> {
        let mut guard = self.active.lock().await;
        let Some(active) = guard.as_mut() else { return Ok(()) };
        if active.session_id != session_id {
            return Ok(());
        }
        active.bounds = bounds;
        let (activity, glow_depth_points) = (active.activity, active.glow_depth_points);
        drop(guard);
        self.backend.show(NativeEdgeRequest { bounds, activity, glow_depth_points }).await?;
        Ok(())
    }

    /// Updates the presentation mode only (Connecting/Ready/Listening/Thinking/Speaking/Guiding/
    /// Recovering/Ending/Failed — see `EdgeMode`) — same ownership guard as `update_geometry`.
    pub async fn set_activity(&self, session_id: &str, activity: EdgeMode) -> Result<(), EdgeOverlayError> {
        let mut guard = self.active.lock().await;
        let Some(active) = guard.as_mut() else { return Ok(()) };
        if active.session_id != session_id {
            return Ok(());
        }
        active.activity = activity;
        let (bounds, glow_depth_points) = (active.bounds, active.glow_depth_points);
        drop(guard);
        self.backend.show(NativeEdgeRequest { bounds, activity, glow_depth_points }).await?;
        Ok(())
    }

    /// Hides if `session_id` owns the current overlay. Idempotent; a late hide from a
    /// superseded session is a safe no-op.
    pub async fn hide(&self, session_id: &str) {
        let owned = self.active.lock().await.as_ref().is_some_and(|a| a.session_id == session_id);
        if owned {
            self.hide_all().await;
        }
    }

    /// Unconditional hide — used for full teardown (app shutdown, or a session replacing
    /// whatever the previous one left behind before it even had a chance to clean up).
    pub async fn hide_all(&self) {
        let had_one = self.active.lock().await.take().is_some();
        if had_one {
            let _ = self.backend.hide().await;
        }
    }

    #[cfg(test)]
    async fn is_showing(&self) -> bool {
        self.active.lock().await.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct FakeBackend {
        show_count: AtomicU64,
        hide_count: AtomicU64,
        last_request: AsyncMutex<Option<NativeEdgeRequest>>,
    }
    impl FakeBackend {
        fn new() -> Arc<Self> {
            Arc::new(Self { show_count: AtomicU64::new(0), hide_count: AtomicU64::new(0), last_request: AsyncMutex::new(None) })
        }
    }
    impl NativeEdgeOverlayBackend for FakeBackend {
        fn show(
            &self,
            request: NativeEdgeRequest,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), super::super::edge_backend::NativeEdgeOverlayError>> + Send + '_>> {
            self.show_count.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                *self.last_request.lock().await = Some(request);
                Ok(())
            })
        }
        fn hide(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), super::super::edge_backend::NativeEdgeOverlayError>> + Send + '_>> {
            self.hide_count.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok(()) })
        }
    }

    fn bounds() -> DisplayGlobalRect {
        DisplayGlobalRect::new(0.0, 0.0, 1920.0, 1080.0).unwrap()
    }

    #[tokio::test]
    async fn start_shows_and_marks_owning_session() {
        let backend = FakeBackend::new();
        let manager = EdgeOverlayManager::new(backend.clone());
        manager.start("s1".into(), bounds(), EdgeMode::Listening, 6.0).await.unwrap();
        assert_eq!(backend.show_count.load(Ordering::SeqCst), 1);
        assert!(manager.is_showing().await);
    }

    #[tokio::test]
    async fn update_geometry_from_owning_session_re_shows_with_new_bounds() {
        let backend = FakeBackend::new();
        let manager = EdgeOverlayManager::new(backend.clone());
        manager.start("s1".into(), bounds(), EdgeMode::Listening, 6.0).await.unwrap();

        let moved = DisplayGlobalRect::new(100.0, 50.0, 1920.0, 1080.0).unwrap();
        manager.update_geometry("s1", moved).await.unwrap();

        assert_eq!(backend.show_count.load(Ordering::SeqCst), 2);
        assert_eq!(backend.last_request.lock().await.as_ref().unwrap().bounds, moved);
    }

    #[tokio::test]
    async fn update_geometry_from_a_superseded_session_is_ignored() {
        let backend = FakeBackend::new();
        let manager = EdgeOverlayManager::new(backend.clone());
        manager.start("s1".into(), bounds(), EdgeMode::Listening, 6.0).await.unwrap();
        manager.start("s2".into(), bounds(), EdgeMode::Listening, 6.0).await.unwrap(); // s2 supersedes s1

        let stale_update = DisplayGlobalRect::new(999.0, 999.0, 100.0, 100.0).unwrap();
        manager.update_geometry("s1", stale_update).await.unwrap();

        assert_eq!(backend.show_count.load(Ordering::SeqCst), 2, "a late update from a superseded session must never re-show");
        assert_ne!(backend.last_request.lock().await.as_ref().unwrap().bounds, stale_update);
    }

    #[tokio::test]
    async fn set_activity_preserves_current_geometry() {
        let backend = FakeBackend::new();
        let manager = EdgeOverlayManager::new(backend.clone());
        let b = bounds();
        manager.start("s1".into(), b, EdgeMode::Listening, 6.0).await.unwrap();
        manager.set_activity("s1", EdgeMode::Speaking).await.unwrap();

        let last = backend.last_request.lock().await.clone().unwrap();
        assert_eq!(last.activity, EdgeMode::Speaking);
        assert_eq!(last.bounds, b);
    }

    #[tokio::test]
    async fn hide_from_owning_session_hides_natively_and_clears_state() {
        let backend = FakeBackend::new();
        let manager = EdgeOverlayManager::new(backend.clone());
        manager.start("s1".into(), bounds(), EdgeMode::Listening, 6.0).await.unwrap();
        manager.hide("s1").await;
        assert_eq!(backend.hide_count.load(Ordering::SeqCst), 1);
        assert!(!manager.is_showing().await);
    }

    #[tokio::test]
    async fn hide_from_a_non_owning_session_is_a_safe_no_op() {
        let backend = FakeBackend::new();
        let manager = EdgeOverlayManager::new(backend.clone());
        manager.start("s1".into(), bounds(), EdgeMode::Listening, 6.0).await.unwrap();
        manager.hide("s0-old").await;
        assert_eq!(backend.hide_count.load(Ordering::SeqCst), 0, "a late hide from an old/other session must never hide the current one");
        assert!(manager.is_showing().await);
    }

    #[tokio::test]
    async fn starting_a_new_session_replaces_the_old_ones_ownership() {
        let backend = FakeBackend::new();
        let manager = EdgeOverlayManager::new(backend.clone());
        manager.start("s1".into(), bounds(), EdgeMode::Listening, 6.0).await.unwrap();
        manager.start("s2".into(), bounds(), EdgeMode::Thinking, 6.0).await.unwrap();

        manager.hide("s1").await;
        assert_eq!(backend.hide_count.load(Ordering::SeqCst), 0, "s1 no longer owns the overlay once s2 has started");
        assert!(manager.is_showing().await, "s2's overlay must still be showing");
    }

    #[tokio::test]
    async fn hide_all_is_a_safe_no_op_when_nothing_is_showing() {
        let backend = FakeBackend::new();
        let manager = EdgeOverlayManager::new(backend.clone());
        manager.hide_all().await;
        assert_eq!(backend.hide_count.load(Ordering::SeqCst), 0);
    }
}
