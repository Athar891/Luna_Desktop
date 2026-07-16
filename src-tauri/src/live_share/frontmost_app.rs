//! Event-driven tracking of the macOS frontmost application, independent of what (if anything)
//! reacts to it — this module only ever answers "which app is frontmost, right now, and when did
//! that last change." Nothing here resolves windows, capture sources, or touches
//! `capture`/`screen_state` — see `capture_source.rs` for that.
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use tokio::sync::watch;

/// The minimal, privacy-safe identity of the frontmost application at one point in time.
///
/// `process_id` is the durable identity used for comparison/self-exclusion (see
/// `capture_source::CaptureSourceCoordinator`) — `localized_name` is presentation text only
/// (not guaranteed unique, e.g. two windows both titled "Preview") and must never be used as a
/// stable identity, only as optional debugging metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrontmostApplication {
    pub process_id: i32,
    pub bundle_identifier: Option<String>,
    pub localized_name: Option<String>,
}

/// Publishes the latest frontmost-application identity using `watch`'s latest-value semantics —
/// there is deliberately no queue of past activations; only "what is frontmost right now" is
/// ever observable, matching `capture::CaptureManager`/`screen_state::ScreenStateDetector`'s own
/// latest-value-only design.
///
/// Async `start`/`stop` use the same hand-written boxed-future shape `vision::VisionProvider`
/// uses (see that trait's docs for why: `Arc<dyn FrontmostAppTracker>` needs to be usable as a
/// trait object, and native `async fn` in a trait is not object-safe in stable Rust).
pub trait FrontmostAppTracker: Send + Sync {
    fn subscribe(&self) -> watch::Receiver<Option<FrontmostApplication>>;
    /// Idempotent: starting an already-started tracker is a safe no-op (re-registering a second
    /// native observer is exactly the "duplicate observer" bug this guards against).
    fn start(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;
    /// Idempotent: stopping an already-stopped (or never-started) tracker is a safe no-op.
    fn stop(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;
}

#[cfg(target_os = "macos")]
pub use macos::NativeFrontmostAppTracker;
#[cfg(not(target_os = "macos"))]
pub use unsupported::NativeFrontmostAppTracker;

#[cfg(target_os = "macos")]
mod macos {
    use super::{FrontmostAppTracker, FrontmostApplication};
    use block2::RcBlock;
    use objc2::rc::Retained;
    use objc2::runtime::{AnyObject, ProtocolObject};
    use objc2::AnyThread;
    use objc2_app_kit::{NSRunningApplication, NSWorkspace, NSWorkspaceDidActivateApplicationNotification};
    use objc2_foundation::{NSNotification, NSObjectProtocol};
    use std::future::Future;
    use std::pin::Pin;
    use std::ptr::NonNull;
    use tokio::sync::watch;
    use tokio::sync::Mutex as AsyncMutex;

    /// The native observer registration owns an `NSObjectProtocol`-conforming token that must be
    /// handed back to `removeObserver:` on stop, and it must never be dropped/leaked without that
    /// call (Phase 7 spec §24). `Retained<...>` pointers to Objective-C objects are ordinarily
    /// `!Send` (AppKit objects are conventionally main-thread-confined) — this wrapper asserts
    /// `Send` deliberately, not by omission: `NSNotificationCenter`'s `addObserver...`/
    /// `removeObserver:` pair is documented by Apple as safe to call from any thread (unlike
    /// most AppKit UI mutation), and the token itself is opaque data we only ever pass back into
    /// that same thread-safe API — never dereferenced, never sent a UI-mutating message. This
    /// assumption is explicitly called out as **unverified in this environment** (no GUI/main
    /// run loop available here) in the Phase 7 report, matching the "honest native verification"
    /// pattern established in Phases 1 and 2.
    struct ObserverToken(Retained<ProtocolObject<dyn NSObjectProtocol>>);
    unsafe impl Send for ObserverToken {}

    struct ActiveObserver {
        token: ObserverToken,
    }

    /// Production `FrontmostAppTracker`, backed by `NSWorkspace`'s activation notifications.
    ///
    /// **Startup model** (Phase 7 spec §7): on `start`, queries `NSWorkspace.frontmostApplication`
    /// exactly once to seed the initial value, then registers exactly one block-based
    /// `NSWorkspaceDidActivateApplicationNotification` observer for all subsequent changes — no
    /// polling loop of any kind exists here or anywhere else in this type.
    ///
    /// **Callback weight** (Phase 7 spec §9): the notification block does nothing but re-read
    /// `NSWorkspace.frontmostApplication` (an already-maintained, KVO-observable property — not a
    /// fresh expensive query) and publish it via `watch::Sender::send`, which is a synchronous,
    /// lock-based, non-blocking operation safe to call from any thread. No AX read, no capture
    /// work, no vision call, no Tokio mutex wait ever happens inside the callback.
    pub struct NativeFrontmostAppTracker {
        tx: watch::Sender<Option<FrontmostApplication>>,
        rx: watch::Receiver<Option<FrontmostApplication>>,
        active: AsyncMutex<Option<ActiveObserver>>,
    }

    impl NativeFrontmostAppTracker {
        pub fn new() -> Self {
            let (tx, rx) = watch::channel(None);
            Self { tx, rx, active: AsyncMutex::new(None) }
        }
    }

    impl Default for NativeFrontmostAppTracker {
        fn default() -> Self {
            Self::new()
        }
    }

    fn snapshot(app: &NSRunningApplication) -> FrontmostApplication {
        FrontmostApplication {
            process_id: app.processIdentifier(),
            bundle_identifier: app.bundleIdentifier().map(|s| s.to_string()),
            localized_name: app.localizedName().map(|s| s.to_string()),
        }
    }

    fn query_frontmost() -> Option<FrontmostApplication> {
        let workspace = NSWorkspace::sharedWorkspace();
        workspace.frontmostApplication().as_deref().map(snapshot)
    }

    impl FrontmostAppTracker for NativeFrontmostAppTracker {
        fn subscribe(&self) -> watch::Receiver<Option<FrontmostApplication>> {
            self.rx.clone()
        }

        fn start(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
            Box::pin(async move {
                let mut guard = self.active.lock().await;
                if guard.is_some() {
                    return; // already started — idempotent, never register a second observer
                }

                // One-time initial query (Phase 7 spec §8) — everything after this is
                // notification-driven only.
                let _ = self.tx.send(query_frontmost());

                let tx = self.tx.clone();
                let block = RcBlock::new(move |_notification: NonNull<NSNotification>| {
                    let _ = tx.send(query_frontmost());
                });

                let workspace = NSWorkspace::sharedWorkspace();
                let center = workspace.notificationCenter();
                // SAFETY: `self` (the observer object registered by this call) is the block
                // itself, not a manually-declared class instance — `object: None` observes
                // activation notifications from any application. The returned token's type is
                // correct (an opaque `NSObjectProtocol`-conforming observer), matching what
                // `removeObserver:` expects.
                let token = unsafe {
                    center.addObserverForName_object_queue_usingBlock(
                        Some(NSWorkspaceDidActivateApplicationNotification),
                        None,
                        None,
                        &block,
                    )
                };

                *guard = Some(ActiveObserver { token: ObserverToken(token) });
                eprintln!("frontmost app tracker started");
            })
        }

        fn stop(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
            Box::pin(async move {
                let mut guard = self.active.lock().await;
                if let Some(active) = guard.take() {
                    let workspace = NSWorkspace::sharedWorkspace();
                    let center = workspace.notificationCenter();
                    // SAFETY: `token` was obtained from this exact `NSNotificationCenter` via
                    // `addObserverForName_object_queue_usingBlock` above, and is passed back
                    // exactly once (guarded by `guard.take()`, so a concurrent `stop()` call
                    // cannot double-remove it).
                    let observer: &AnyObject = active.token.0.as_ref();
                    unsafe { center.removeObserver(observer) };
                    eprintln!("frontmost app tracker stopped");
                }
            })
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod unsupported {
    use super::{FrontmostAppTracker, FrontmostApplication};
    use std::future::Future;
    use std::pin::Pin;
    use tokio::sync::watch;

    /// Non-macOS placeholder: publishes nothing, ever. `capture_source::CaptureSourceCoordinator`
    /// built on top of this therefore stays permanently in its "waiting for source" state — a
    /// truthful representation of "frontmost-app tracking is not implemented on this platform"
    /// rather than a fabricated always-active tracker.
    pub struct NativeFrontmostAppTracker {
        rx: watch::Receiver<Option<FrontmostApplication>>,
    }

    impl NativeFrontmostAppTracker {
        pub fn new() -> Self {
            let (_tx, rx) = watch::channel(None);
            Self { rx }
        }
    }

    impl Default for NativeFrontmostAppTracker {
        fn default() -> Self {
            Self::new()
        }
    }

    impl FrontmostAppTracker for NativeFrontmostAppTracker {
        fn subscribe(&self) -> watch::Receiver<Option<FrontmostApplication>> {
            self.rx.clone()
        }
        fn start(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
            Box::pin(async move {})
        }
        fn stop(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
            Box::pin(async move {})
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn native_tracker_constructs_and_subscribes_without_starting() {
        let tracker: Arc<dyn FrontmostAppTracker> = Arc::new(NativeFrontmostAppTracker::new());
        let rx = tracker.subscribe();
        assert_eq!(*rx.borrow(), None, "must publish nothing before start()");
    }

    /// Native verification, honestly reported (see the Phase 7 report): this environment has no
    /// GUI/main run loop, so `NSWorkspace` activation notifications cannot actually be delivered
    /// here — only that registration/deregistration themselves complete without panicking or
    /// hanging can be verified.
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn native_tracker_start_stop_completes_without_panicking() {
        let tracker = macos::NativeFrontmostAppTracker::new();
        tracker.start().await;
        tracker.start().await; // idempotent — must not register a second observer or panic
        let rx = tracker.subscribe();
        let initial = rx.borrow().clone();
        match &initial {
            Some(app) => eprintln!(
                "[live_share::frontmost_app] NATIVE FRONTMOST QUERY VERIFIED — process_id={}",
                app.process_id
            ),
            None => eprintln!(
                "[live_share::frontmost_app] TEST HARNESS PASSED, NATIVE FRONTMOST QUERY NOT VERIFIED — \
                 NSWorkspace.frontmostApplication returned nil (no GUI session/main run loop in this test process)."
            ),
        }
        tracker.stop().await;
        tracker.stop().await; // idempotent
    }
}
