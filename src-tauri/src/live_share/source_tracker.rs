//! Live Share 2.0 shared-source geometry tracking.
//!
//! Follows the pinned source's on-screen bounds (a window that moves/resizes, or a display) and
//! detects source loss (window closed, display disconnected) — the inputs the shared-source
//! edge overlay and the session's source-loss flow both consume.
//!
//! Sampling here is the same class of *internal* observation as `CaptureManager`'s frame
//! sampling: a cheap native enumeration on a short interval that never touches AX trees, vision,
//! or OpenAI. Bounds are published on a `watch` channel **only when they actually change**, so
//! downstream consumers are fully event-driven. Loss is terminal and published exactly once.

use crate::live_share::CaptureSourceIdentity;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{watch, Notify};

/// On-screen bounds in CG global coordinates (top-left origin, points).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SourceBounds {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// The tracker's published state. Terminal state is `lost == true` (bounds retain their last
/// known value so a consumer can fade out in place).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SourceGeometry {
    pub bounds: SourceBounds,
    pub lost: bool,
}

/// Native lookup seam, injectable for deterministic tests. `None` = the source no longer
/// exists. Implementations must be cheap — this is called on every sample tick.
pub trait SourceBoundsProvider: Send + Sync {
    fn window_bounds(&self, window_id: u32) -> Option<SourceBounds>;
    fn display_bounds(&self, display_id: u32) -> Option<SourceBounds>;
}

/// Real provider backed by the same `xcap` enumeration the capture backend already uses.
pub struct NativeSourceBoundsProvider;

impl SourceBoundsProvider for NativeSourceBoundsProvider {
    fn window_bounds(&self, window_id: u32) -> Option<SourceBounds> {
        let windows = xcap::Window::all().ok()?;
        let window = windows.into_iter().find(|w| w.id().map(|id| id == window_id).unwrap_or(false))?;
        Some(SourceBounds {
            x: window.x().ok()? as f64,
            y: window.y().ok()? as f64,
            width: window.width().ok()? as f64,
            height: window.height().ok()? as f64,
        })
    }

    fn display_bounds(&self, display_id: u32) -> Option<SourceBounds> {
        let monitors = xcap::Monitor::all().ok()?;
        let monitor = monitors.into_iter().find(|m| m.id().map(|id| id == display_id).unwrap_or(false))?;
        Some(SourceBounds {
            x: monitor.x().ok()? as f64,
            y: monitor.y().ok()? as f64,
            width: monitor.width().ok()? as f64,
            height: monitor.height().ok()? as f64,
        })
    }
}

/// Window geometry can change every frame of a drag; displays only on reconfiguration. The
/// window interval is chosen so the edge overlay follows a drag without visible detachment
/// while the enumeration cost stays negligible.
const WINDOW_SAMPLE_INTERVAL: Duration = Duration::from_millis(120);
const DISPLAY_SAMPLE_INTERVAL: Duration = Duration::from_millis(500);

pub struct SourceGeometryTracker {
    geometry_rx: watch::Receiver<SourceGeometry>,
    stop_notify: Arc<Notify>,
    task: Option<tauri::async_runtime::JoinHandle<()>>,
}

impl SourceGeometryTracker {
    /// Starts tracking `identity`, seeded with `initial` bounds (from the picker — published
    /// immediately so consumers render before the first sample tick).
    pub fn start(provider: Arc<dyn SourceBoundsProvider>, identity: CaptureSourceIdentity, initial: SourceBounds) -> Self {
        Self::start_with_intervals(
            provider,
            identity,
            initial,
            WINDOW_SAMPLE_INTERVAL,
            DISPLAY_SAMPLE_INTERVAL,
        )
    }

    fn start_with_intervals(
        provider: Arc<dyn SourceBoundsProvider>,
        identity: CaptureSourceIdentity,
        initial: SourceBounds,
        window_interval: Duration,
        display_interval: Duration,
    ) -> Self {
        let (geometry_tx, geometry_rx) = watch::channel(SourceGeometry { bounds: initial, lost: false });
        let stop_notify = Arc::new(Notify::new());
        let task_stop = stop_notify.clone();

        let interval = match identity {
            CaptureSourceIdentity::Window { .. } => window_interval,
            CaptureSourceIdentity::Display { .. } => display_interval,
        };

        let task = tauri::async_runtime::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    _ = task_stop.notified() => break,
                    _ = tokio::time::sleep(interval) => {}
                }

                let provider = provider.clone();
                let identity_for_lookup = identity.clone();
                // Native enumeration off the async runtime, mirroring every other native read
                // in this package.
                let sampled = tokio::task::spawn_blocking(move || match identity_for_lookup {
                    CaptureSourceIdentity::Window { window_id, .. } => provider.window_bounds(window_id),
                    CaptureSourceIdentity::Display { display_id } => provider.display_bounds(display_id),
                })
                .await
                .unwrap_or(None);

                match sampled {
                    Some(bounds) => {
                        // Publish only real changes — watch consumers stay event-driven.
                        geometry_tx.send_if_modified(|current| {
                            if current.bounds == bounds || current.lost {
                                false
                            } else {
                                current.bounds = bounds;
                                true
                            }
                        });
                    }
                    None => {
                        // Terminal: publish loss exactly once (bounds keep their last value)
                        // and stop sampling — a lost source can never come back as the same
                        // identity.
                        geometry_tx.send_if_modified(|current| {
                            if current.lost {
                                false
                            } else {
                                current.lost = true;
                                true
                            }
                        });
                        break;
                    }
                }
            }
        });

        Self { geometry_rx, stop_notify, task: Some(task) }
    }

    /// Event-driven subscription: initial value is the seeded geometry; wakes only on real
    /// bounds changes and on the single loss transition.
    pub fn subscribe(&self) -> watch::Receiver<SourceGeometry> {
        self.geometry_rx.clone()
    }

    pub fn current(&self) -> SourceGeometry {
        *self.geometry_rx.borrow()
    }

    /// Stops sampling. Idempotent; also runs on drop. (Bounded: the task's select wakes on the
    /// notify immediately.)
    pub async fn stop(&mut self) {
        self.stop_notify.notify_one();
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}

impl Drop for SourceGeometryTracker {
    fn drop(&mut self) {
        // Best-effort: the task's next wakeup observes the notify and exits.
        self.stop_notify.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Mutex;

    struct FakeBoundsProvider {
        windows: Mutex<HashMap<u32, SourceBounds>>,
        displays: Mutex<HashMap<u32, SourceBounds>>,
    }

    impl FakeBoundsProvider {
        fn new() -> Arc<Self> {
            Arc::new(Self { windows: Mutex::new(HashMap::new()), displays: Mutex::new(HashMap::new()) })
        }
        fn set_window(&self, id: u32, bounds: SourceBounds) {
            self.windows.lock().unwrap().insert(id, bounds);
        }
        fn remove_window(&self, id: u32) {
            self.windows.lock().unwrap().remove(&id);
        }
    }

    impl SourceBoundsProvider for FakeBoundsProvider {
        fn window_bounds(&self, window_id: u32) -> Option<SourceBounds> {
            self.windows.lock().unwrap().get(&window_id).copied()
        }
        fn display_bounds(&self, display_id: u32) -> Option<SourceBounds> {
            self.displays.lock().unwrap().get(&display_id).copied()
        }
    }

    fn bounds(x: f64, y: f64, w: f64, h: f64) -> SourceBounds {
        SourceBounds { x, y, width: w, height: h }
    }

    fn fast_tracker(provider: Arc<FakeBoundsProvider>, identity: CaptureSourceIdentity, initial: SourceBounds) -> SourceGeometryTracker {
        SourceGeometryTracker::start_with_intervals(provider, identity, initial, Duration::from_millis(5), Duration::from_millis(5))
    }

    #[tokio::test]
    async fn seeds_initial_geometry_immediately() {
        let provider = FakeBoundsProvider::new();
        provider.set_window(42, bounds(0.0, 0.0, 800.0, 600.0));
        let tracker = fast_tracker(provider, CaptureSourceIdentity::Window { process_id: 1, window_id: 42 }, bounds(0.0, 0.0, 800.0, 600.0));
        let current = tracker.current();
        assert_eq!(current.bounds, bounds(0.0, 0.0, 800.0, 600.0));
        assert!(!current.lost);
    }

    #[tokio::test]
    async fn window_move_and_resize_are_published_as_changes() {
        let provider = FakeBoundsProvider::new();
        provider.set_window(42, bounds(0.0, 0.0, 800.0, 600.0));
        let mut tracker =
            fast_tracker(provider.clone(), CaptureSourceIdentity::Window { process_id: 1, window_id: 42 }, bounds(0.0, 0.0, 800.0, 600.0));
        let mut rx = tracker.subscribe();

        provider.set_window(42, bounds(100.0, 50.0, 800.0, 600.0)); // move
        rx.changed().await.unwrap();
        assert_eq!(rx.borrow_and_update().bounds, bounds(100.0, 50.0, 800.0, 600.0));

        provider.set_window(42, bounds(100.0, 50.0, 1024.0, 768.0)); // resize
        rx.changed().await.unwrap();
        assert_eq!(rx.borrow_and_update().bounds, bounds(100.0, 50.0, 1024.0, 768.0));

        tracker.stop().await;
    }

    #[tokio::test]
    async fn unchanged_bounds_never_wake_subscribers() {
        let provider = FakeBoundsProvider::new();
        provider.set_window(42, bounds(0.0, 0.0, 800.0, 600.0));
        let mut tracker =
            fast_tracker(provider.clone(), CaptureSourceIdentity::Window { process_id: 1, window_id: 42 }, bounds(0.0, 0.0, 800.0, 600.0));
        let mut rx = tracker.subscribe();

        // Many sample ticks with identical bounds — no change may be published.
        let woke = tokio::time::timeout(Duration::from_millis(60), rx.changed()).await;
        assert!(woke.is_err(), "identical bounds must not produce watch changes");
        tracker.stop().await;
    }

    #[tokio::test]
    async fn window_closure_publishes_loss_exactly_once_and_stops_sampling() {
        let provider = FakeBoundsProvider::new();
        provider.set_window(42, bounds(0.0, 0.0, 800.0, 600.0));
        let mut tracker =
            fast_tracker(provider.clone(), CaptureSourceIdentity::Window { process_id: 1, window_id: 42 }, bounds(0.0, 0.0, 800.0, 600.0));
        let mut rx = tracker.subscribe();

        provider.remove_window(42);
        rx.changed().await.unwrap();
        {
            let geometry = rx.borrow_and_update();
            assert!(geometry.lost);
            assert_eq!(geometry.bounds, bounds(0.0, 0.0, 800.0, 600.0), "loss retains last-known bounds");
        }

        // The sampling task has exited — even if the window "reappears" (a new window could
        // reuse the id), the tracker must stay terminal and never report the new bounds. (Note:
        // the task dropping its sender on exit also unblocks a subsequent `changed()` call — via
        // channel closure, not a real update — so the assertion here checks the settled state
        // rather than racing `changed()` again.)
        provider.set_window(42, bounds(5.0, 5.0, 10.0, 10.0));
        tokio::time::sleep(Duration::from_millis(40)).await;
        let settled = tracker.current();
        assert!(settled.lost, "loss must remain terminal");
        assert_eq!(settled.bounds, bounds(0.0, 0.0, 800.0, 600.0), "a lost tracker must never adopt new bounds, even if the id is reused");

        tracker.stop().await;
    }

    #[tokio::test]
    async fn stop_is_idempotent_and_bounded() {
        let provider = FakeBoundsProvider::new();
        provider.set_window(42, bounds(0.0, 0.0, 800.0, 600.0));
        let mut tracker = fast_tracker(provider, CaptureSourceIdentity::Window { process_id: 1, window_id: 42 }, bounds(0.0, 0.0, 800.0, 600.0));
        tracker.stop().await;
        tracker.stop().await;
    }
}
