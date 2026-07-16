//! Native macOS screen/window picker for Live Share 2.0 — `SCContentSharingPicker`
//! (ScreenCaptureKit, macOS 14+), the same system UI screen-sharing apps present.
//!
//! Selection-only by design: the picker's `SCContentFilter` is used purely to extract the
//! selected source's strongest native identity (`CGDirectDisplayID`, or `CGWindowID` + owning
//! PID) which then drives the existing `capture::` backend via
//! `CaptureSourceCoordinator::pin_source`. No `SCStream` is created.
//!
//! # Threading
//!
//! The picker object itself is configured/presented on the main thread via
//! `AppHandle::run_on_main_thread` (the `overlay::macos` bridge pattern). Observer callbacks,
//! however, arrive on an arbitrary ScreenCaptureKit queue — so the observer extracts only plain
//! data (ids, title, frame) and resolves a oneshot; it never touches AppKit. The retained
//! observer lives in a main-thread `thread_local!` for the duration of one pick and is
//! deregistered on completion, enforcing single-flight.

/// One selected share source, in plain data (CG global coordinates, top-left origin, points).
#[derive(Debug, Clone, PartialEq)]
pub enum PickedShareSource {
    Display { display_id: u32, frame: PickedFrame },
    Window { window_id: u32, pid: u32, title: String, frame: PickedFrame },
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PickedFrame {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl PickedShareSource {
    /// The identity/source pair `CaptureSourceCoordinator::pin_source` consumes.
    pub fn to_resolved_capture_source(&self) -> crate::live_share::ResolvedCaptureSource {
        use crate::capture::CaptureSource;
        use crate::live_share::CaptureSourceIdentity;
        match self {
            PickedShareSource::Display { display_id, .. } => crate::live_share::ResolvedCaptureSource {
                identity: CaptureSourceIdentity::Display { display_id: *display_id },
                source: CaptureSource::Display { display_id: *display_id },
            },
            PickedShareSource::Window { window_id, pid, title, .. } => crate::live_share::ResolvedCaptureSource {
                identity: CaptureSourceIdentity::Window { process_id: *pid, window_id: *window_id },
                source: CaptureSource::Window { window_id: *window_id, pid: *pid, title: title.clone() },
            },
        }
    }
}

/// Outcome of one picker presentation. `Cancelled` is a normal user action — callers must not
/// surface it as an error.
#[derive(Debug)]
pub enum PickOutcome {
    Picked(PickedShareSource),
    Cancelled,
    Failed(String),
}

#[cfg(target_os = "macos")]
pub use macos::present_share_picker;

#[cfg(not(target_os = "macos"))]
pub async fn present_share_picker(_app: &tauri::AppHandle) -> Result<PickOutcome, String> {
    Err("Live Share requires macOS.".into())
}

#[cfg(target_os = "macos")]
mod macos {
    use super::{PickOutcome, PickedFrame, PickedShareSource};
    use objc2::rc::Retained;
    use objc2::runtime::ProtocolObject;
    use objc2::{define_class, msg_send, AllocAnyThread, DefinedClass};
    use objc2_core_foundation::CGRect;
    use objc2_foundation::{NSArray, NSError, NSObject, NSObjectProtocol, NSString};
    use objc2_screen_capture_kit::{
        SCContentFilter, SCContentSharingPicker, SCContentSharingPickerConfiguration, SCContentSharingPickerMode, SCContentSharingPickerObserver,
        SCShareableContentStyle, SCStream,
    };
    use std::sync::Mutex;
    use tokio::sync::oneshot;

    fn picked_frame(rect: CGRect) -> PickedFrame {
        PickedFrame { x: rect.origin.x, y: rect.origin.y, width: rect.size.width, height: rect.size.height }
    }

    /// Reads the selected source identity out of the picker's filter. Runs on the SCK callback
    /// queue — plain data extraction only.
    fn extract_source(filter: &SCContentFilter) -> PickOutcome {
        // SAFETY: all accessors are simple property reads on an object SCK just handed us.
        unsafe {
            match filter.style() {
                SCShareableContentStyle::Display => match filter.includedDisplays().firstObject() {
                    Some(display) => PickOutcome::Picked(PickedShareSource::Display {
                        display_id: display.displayID(),
                        frame: picked_frame(display.frame()),
                    }),
                    None => PickOutcome::Failed("Picker returned a display selection without a display.".into()),
                },
                SCShareableContentStyle::Window => match filter.includedWindows().firstObject() {
                    Some(window) => {
                        let Some(owner) = window.owningApplication() else {
                            return PickOutcome::Failed("Picker returned a window without an owning application.".into());
                        };
                        PickOutcome::Picked(PickedShareSource::Window {
                            window_id: window.windowID(),
                            pid: owner.processID() as u32,
                            title: window.title().map(|t| t.to_string()).unwrap_or_default(),
                            frame: picked_frame(window.frame()),
                        })
                    }
                    None => PickOutcome::Failed("Picker returned a window selection without a window.".into()),
                },
                // Application mode is not offered in Luna's configuration; anything else is
                // unexpected but must not be misreported as a display/window.
                _ => PickOutcome::Failed("Unsupported picker selection type.".into()),
            }
        }
    }

    struct PickerObserverIvars {
        /// Consumed exactly once by whichever callback fires first.
        sender: Mutex<Option<oneshot::Sender<PickOutcome>>>,
    }

    define_class!(
        #[unsafe(super(NSObject))]
        #[name = "LunaSharePickerObserver"]
        #[ivars = PickerObserverIvars]
        struct PickerObserver;

        unsafe impl NSObjectProtocol for PickerObserver {}

        unsafe impl SCContentSharingPickerObserver for PickerObserver {
            // NOTE the lowercase "f" in "didCancelforStream" — that is the real ObjC selector
            // ScreenCaptureKit registers (verified against the bindings' own declaration).
            #[unsafe(method(contentSharingPicker:didCancelforStream:))]
            fn did_cancel(&self, _picker: &SCContentSharingPicker, _stream: Option<&SCStream>) {
                self.finish(PickOutcome::Cancelled);
            }

            #[unsafe(method(contentSharingPicker:didUpdateWithFilter:forStream:))]
            fn did_update(&self, _picker: &SCContentSharingPicker, filter: &SCContentFilter, _stream: Option<&SCStream>) {
                self.finish(extract_source(filter));
            }

            #[unsafe(method(contentSharingPickerStartDidFailWithError:))]
            fn start_failed(&self, error: &NSError) {
                self.finish(PickOutcome::Failed(error.localizedDescription().to_string()));
            }
        }
    );

    impl PickerObserver {
        fn with_sender(sender: oneshot::Sender<PickOutcome>) -> Retained<Self> {
            let this = Self::alloc().set_ivars(PickerObserverIvars { sender: Mutex::new(Some(sender)) });
            unsafe { msg_send![super(this), init] }
        }

        fn finish(&self, outcome: PickOutcome) {
            if let Some(tx) = self.ivars().sender.lock().ok().and_then(|mut s| s.take()) {
                let _ = tx.send(outcome);
            }
        }
    }

    thread_local! {
        /// Main-thread-only: the observer registered with the shared picker for the pick in
        /// flight. `Some` = a picker is open (single-flight guard).
        static ACTIVE_OBSERVER: std::cell::RefCell<Option<Retained<PickerObserver>>> = const { std::cell::RefCell::new(None) };
    }

    /// Presents the native picker and resolves with the user's choice, cancellation, or a
    /// failure. Exactly one pick can be in flight at a time.
    pub async fn present_share_picker(app: &tauri::AppHandle) -> Result<PickOutcome, String> {
        let (tx, rx) = oneshot::channel::<PickOutcome>();
        let (setup_tx, setup_rx) = oneshot::channel::<Result<(), String>>();

        let dispatch = app.run_on_main_thread(move || {
            let result = ACTIVE_OBSERVER.with(|cell| {
                let mut active = cell.borrow_mut();
                if active.is_some() {
                    return Err("The share picker is already open.".to_string());
                }

                let observer = PickerObserver::with_sender(tx);
                // SAFETY: main thread; the shared picker is a process-wide singleton, and the
                // observer is retained by `ACTIVE_OBSERVER` for the whole pick.
                unsafe {
                    let picker = SCContentSharingPicker::sharedPicker();
                    let config = SCContentSharingPickerConfiguration::new();
                    config.setAllowedPickerModes(SCContentSharingPickerMode::SingleDisplay | SCContentSharingPickerMode::SingleWindow);
                    // The user changing the selection mid-session isn't part of Live Share 2.0's
                    // model (sources are pinned); one pick = one selection.
                    config.setAllowsChangingSelectedContent(false);
                    // Sharing Luna to Luna would be a hall of mirrors — exclude ourselves.
                    let luna_bundle = NSString::from_str("com.athar.luna");
                    config.setExcludedBundleIDs(&NSArray::from_retained_slice(&[luna_bundle]));
                    picker.setDefaultConfiguration(&config);
                    picker.addObserver(ProtocolObject::from_ref(&*observer));
                    picker.setActive(true);
                    picker.present();
                }
                *active = Some(observer);
                Ok(())
            });
            let _ = setup_tx.send(result);
        });
        if dispatch.is_err() {
            return Err("Couldn't reach the main thread to present the picker.".into());
        }
        setup_rx.await.map_err(|_| "Picker setup did not complete.".to_string())??;

        // No timeout here by design: the system picker is modal-ish UI the user may sit in as
        // long as they like; every exit path (pick / cancel / failure) fires an observer
        // callback.
        let outcome = rx.await.map_err(|_| "The picker closed without reporting a result.".to_string())?;

        // Deregister on the main thread; failure to clean up is loud but non-fatal (the next
        // pick would report "already open" — better than UB).
        let (cleanup_tx, cleanup_rx) = oneshot::channel::<()>();
        let cleanup = app.run_on_main_thread(move || {
            ACTIVE_OBSERVER.with(|cell| {
                if let Some(observer) = cell.borrow_mut().take() {
                    unsafe {
                        let picker = SCContentSharingPicker::sharedPicker();
                        picker.removeObserver(ProtocolObject::from_ref(&*observer));
                        picker.setActive(false);
                    }
                }
            });
            let _ = cleanup_tx.send(());
        });
        if cleanup.is_ok() {
            let _ = cleanup_rx.await;
        } else {
            eprintln!("share picker cleanup could not be dispatched to the main thread");
        }

        Ok(outcome)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_pick_maps_to_display_capture_source() {
        let picked = PickedShareSource::Display { display_id: 7, frame: PickedFrame { x: 0.0, y: 0.0, width: 1920.0, height: 1080.0 } };
        let resolved = picked.to_resolved_capture_source();
        assert_eq!(resolved.identity, crate::live_share::CaptureSourceIdentity::Display { display_id: 7 });
        assert!(matches!(resolved.source, crate::capture::CaptureSource::Display { display_id: 7 }));
    }

    #[test]
    fn window_pick_maps_to_window_capture_source_with_strong_identity() {
        let picked =
            PickedShareSource::Window { window_id: 42, pid: 1234, title: "Settings".into(), frame: PickedFrame { x: 10.0, y: 20.0, width: 800.0, height: 600.0 } };
        let resolved = picked.to_resolved_capture_source();
        assert_eq!(resolved.identity, crate::live_share::CaptureSourceIdentity::Window { process_id: 1234, window_id: 42 });
        match resolved.source {
            crate::capture::CaptureSource::Window { window_id, pid, title } => {
                assert_eq!((window_id, pid), (42, 1234));
                assert_eq!(title, "Settings");
            }
            other => panic!("expected a window source, got {other:?}"),
        }
    }
}
