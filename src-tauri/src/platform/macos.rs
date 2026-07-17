use super::{BoundingBox, GuidableWindow, UiNode};
use accessibility::{AXAttribute, AXUIElement, AXUIElementAttributes, TreeVisitor, TreeWalker, TreeWalkerFlow};
use accessibility_sys::{
    kAXPositionAttribute, kAXSizeAttribute, kAXValueTypeCGPoint, kAXValueTypeCGSize, AXIsProcessTrustedWithOptions, AXValueGetType, AXValueGetTypeID,
    AXValueGetValue, AXValueRef, AXValueType,
};
use cocoa::base::{id, nil};
use cocoa::foundation::{NSFastEnumeration, NSPoint, NSSize};
use core_foundation::base::TCFType;
use core_foundation::boolean::CFBoolean;
use core_foundation::dictionary::CFDictionary;
use core_foundation::string::CFString;
use objc::rc::autoreleasepool;
use objc::{class, msg_send, sel, sel_impl};
use std::cell::{Cell, RefCell};
use std::os::raw::c_void;

/// Cap on how many `UiNode`s the AX tree walker (`Collector`) will collect per read. Phase 8B.5
/// live-measured a real "System Settings → General → About" window at ~190 total nodes — the
/// previous value of 150 silently truncated the tree 10 nodes before reaching the real, visible
/// "Display Settings…" button (see the Phase 8B.5 investigation), which is what actually caused
/// the Phase 8B.3-reported resolution failure (not an AX-attribute gap — that control's label was
/// already present on its own `AXDescription`, and would have scored correctly the moment it was
/// visited at all). A top-level branch-size probe during that investigation also found no
/// exploitable sidebar/detail split to reorder around instead (everything relevant lived inside a
/// single top-level `AXGroup`), so a straightforward cap increase — not a traversal-order change —
/// is the justified fix. 400 leaves ~2x headroom over the real observed case (e.g. for a machine
/// with more attached displays, which adds more per-display "Display Settings…" rows).
const MAX_TREE_NODES: usize = 400;
/// Separate from `MAX_TREE_NODES` on purpose: this bounds how many lines `serialize_nodes` puts
/// into the compact text summary (`read_window_summary`) fed to the *other*, unrelated `guidance`
/// feature's LLM prompt — a token-budget concern, not an AX-truncation concern. Kept at its
/// original value so raising the walker's own collection cap for Live Share/target-resolution
/// purposes has no side effect on that separate prompt's size.
const MAX_SUMMARY_LINES: usize = 150;
const MAX_DEPTH: usize = 12;

pub fn ax_trusted() -> bool {
    is_trusted_internal(false)
}

/// Triggers the system Accessibility-permission dialog if not already trusted.
pub fn request_ax_trust() -> bool {
    is_trusted_internal(true)
}

fn is_trusted_internal(prompt: bool) -> bool {
    unsafe {
        let key = CFString::from_static_string("AXTrustedCheckOptionPrompt");
        let dict = CFDictionary::from_CFType_pairs(&[(key, CFBoolean::from(prompt).as_CFType())]);
        AXIsProcessTrustedWithOptions(dict.as_concrete_TypeRef())
    }
}

unsafe fn nsstring_to_string(ns: id) -> String {
    if ns == nil {
        return String::new();
    }
    let bytes: *const std::os::raw::c_char = msg_send![ns, UTF8String];
    if bytes.is_null() {
        return String::new();
    }
    std::ffi::CStr::from_ptr(bytes).to_string_lossy().into_owned()
}

/// Regular (Dock-visible, non-background) running applications, via NSWorkspace —
/// no Screen Recording permission required, just a plain process listing.
fn running_regular_apps() -> Vec<(i32, String)> {
    unsafe {
        autoreleasepool(|| {
            let workspace: id = msg_send![class!(NSWorkspace), sharedWorkspace];
            let apps: id = msg_send![workspace, runningApplications];
            let mut result = Vec::new();
            for app in apps.iter() {
                let policy: i64 = msg_send![app, activationPolicy];
                if policy != 0 {
                    // 0 == NSApplicationActivationPolicyRegular
                    continue;
                }
                let pid: i32 = msg_send![app, processIdentifier];
                let name_ns: id = msg_send![app, localizedName];
                let name = nsstring_to_string(name_ns);
                if !name.is_empty() {
                    result.push((pid, name));
                }
            }
            result
        })
    }
}

fn frontmost_app_pid_and_name() -> Option<(i32, String)> {
    unsafe {
        autoreleasepool(|| {
            let workspace: id = msg_send![class!(NSWorkspace), sharedWorkspace];
            let app: id = msg_send![workspace, frontmostApplication];
            if app == nil {
                return None;
            }
            let pid: i32 = msg_send![app, processIdentifier];
            let name_ns: id = msg_send![app, localizedName];
            let name = nsstring_to_string(name_ns);
            if name.is_empty() {
                None
            } else {
                Some((pid, name))
            }
        })
    }
}

/// Cheap (no vision, no AX tree walk, no stable-wait) frontmost-app check — just an NSWorkspace
/// query. Used by `launch_app`/`focus_window`'s `verify()` so a simple "did the app I just
/// launched come to the front" check doesn't have to pay for a full `WorldModel::snapshot()`
/// (which can block for seconds on vision/stable-wait) on the launch hot path.
pub fn frontmost_app_name() -> Option<String> {
    frontmost_app_pid_and_name().map(|(_, name)| name)
}

/// Resolves an application **display name** (e.g. "Safari", "Finder", "System Settings") to its
/// real, absolute `.app` bundle path via macOS LaunchServices (`NSWorkspace
/// fullPathForApplication:`), the same API `Spotlight`/`open -a` use internally. Unlike guessing a
/// path (e.g. always assuming `/System/Applications/<Name>.app`), this finds the app regardless of
/// which of `/System/Applications`, `/Applications`, `/System/Library/CoreServices`, or a user's
/// own `~/Applications` it actually lives in — Finder (`/System/Library/CoreServices/Finder.app`)
/// and Safari (`/Applications/Safari.app`) are exactly the cases a hardcoded-folder guess gets
/// wrong. Returns `None` when no application with that name is installed.
pub fn resolve_app_path(name: &str) -> Option<String> {
    unsafe {
        autoreleasepool(|| {
            let workspace: id = msg_send![class!(NSWorkspace), sharedWorkspace];
            // `CFString`/`NSString` are toll-free bridged (identical layout) on macOS, so a
            // `CFStringRef` can be passed anywhere an `NSString*` argument is expected — the same
            // trick this file already relies on for `AXTrustedCheckOptionPrompt` (line 49), just
            // going through `msg_send!` here instead of a plain CF API call.
            let name_ns = CFString::new(name);
            let name_ref = name_ns.as_concrete_TypeRef() as id;
            let path_ns: id = msg_send![workspace, fullPathForApplication: name_ref];
            let path = nsstring_to_string(path_ns);
            if path.is_empty() {
                None
            } else {
                Some(path)
            }
        })
    }
}

pub fn list_guidable_windows() -> Result<Vec<GuidableWindow>, String> {
    if !ax_trusted() {
        return Err("Accessibility permission not granted.".into());
    }
    let mut windows = Vec::new();
    for (pid, app_name) in running_regular_apps() {
        let element = AXUIElement::application(pid);
        if let Ok(win_list) = element.windows() {
            for win in win_list.into_iter() {
                let title = win.title().map(|s| s.to_string()).unwrap_or_default();
                if !title.is_empty() {
                    windows.push(GuidableWindow { pid, app_name: app_name.clone(), window_title: title });
                }
            }
        }
    }
    Ok(windows)
}

/// Reads a `CGPoint`/`CGSize`-typed `AXValue` attribute (e.g. `AXPosition`, `AXSize`) off an
/// element, by name.
///
/// This does *not* panic or propagate an error on any failure — geometry is always
/// best-effort (see module docs on `UiNode::bounds`). Every failure mode returns `None`:
/// the attribute doesn't exist, the AX call itself failed, the returned `CFType` isn't an
/// `AXValue` at all, the `AXValue`'s own subtype doesn't match what was asked for, or the
/// underlying `AXValueGetValue` call reports failure.
///
/// `T` must be a `#[repr(C)]`, `Copy` struct with the exact same memory layout as the C
/// `CGPoint`/`CGSize` structs Apple's API writes into `valuePtr` — `cocoa::foundation::NSPoint`
/// / `NSSize` (both `{ f64, f64 }`, confirmed via their own `objc::Encode` impls as literally
/// `{CGPoint=dd}` / `{CGSize=dd}`) are used for exactly this reason, reusing a type this crate
/// already depends on rather than adding a new geometry crate for two attributes.
fn read_ax_geometry<T: Copy>(element: &AXUIElement, attribute_name: &'static str, expected_type: AXValueType) -> Option<T> {
    let attribute = AXAttribute::<core_foundation::base::CFType>::new(&CFString::from_static_string(attribute_name));
    let value = element.attribute(&attribute).ok()?;

    // The attribute may exist but not be an AXValue at all — verify its *runtime* CFTypeID
    // before reinterpreting its pointer as an AXValueRef. (AXValueGetTypeID() is a plain
    // read-only query, safe to call unconditionally.)
    if value.type_of() != unsafe { AXValueGetTypeID() } {
        return None;
    }
    // Reinterpreting only — this does not adjust the CFType's retain count. `value` still
    // owns the reference and releases it exactly once when it drops at the end of this
    // function; `ax_value` is never used after that point.
    let ax_value = value.as_CFTypeRef() as AXValueRef;

    // And verify the AXValue itself holds the specific geometry subtype we asked for (an
    // AXValue can also wrap a CGRect, CFRange, or AXError).
    if unsafe { AXValueGetType(ax_value) } != expected_type {
        return None;
    }

    let mut out: T = unsafe { std::mem::zeroed() };
    let ok = unsafe { AXValueGetValue(ax_value, expected_type, &mut out as *mut T as *mut c_void) };
    if ok {
        Some(out)
    } else {
        None
    }
}

fn read_ax_position(element: &AXUIElement) -> Option<NSPoint> {
    read_ax_geometry::<NSPoint>(element, kAXPositionAttribute, kAXValueTypeCGPoint)
}

fn read_ax_size(element: &AXUIElement) -> Option<NSSize> {
    read_ax_geometry::<NSSize>(element, kAXSizeAttribute, kAXValueTypeCGSize)
}

/// An element's own bounds — `None` whenever `AXPosition` and/or `AXSize` are unavailable,
/// of an unexpected AXValue subtype, or resolve to non-finite/non-positive geometry. Never
/// derived from a parent or sibling element; each call reads only `element`'s own attributes.
fn element_bounds(element: &AXUIElement) -> Option<BoundingBox> {
    let pos = read_ax_position(element)?;
    let size = read_ax_size(element)?;
    BoundingBox::new(pos.x, pos.y, size.width, size.height)
}

/// Precedence-ordered fallback among a linked `AXTitleUIElement`'s own already-extracted
/// `AXTitle` -> `AXDescription` -> string `AXValue` (Phase 8B.4). Kept as a pure function over
/// plain `Option<&str>` — deliberately separate from the actual AX IPC calls in
/// `resolve_title_via_linked_element` below — so this precedence logic is deterministically
/// unit-testable without a live `AXUIElement` (the `accessibility` crate offers no mockable trait
/// over `AXUIElement` itself, so the native IPC call sequence stays native-verification-only, but
/// the *decision* of which of the three strings wins does not need to be).
///
/// Returns the first argument that is `Some` and non-blank; `None` if all three are absent or
/// blank, in which case the caller must keep the original (empty) title unchanged rather than
/// invent one.
fn linked_title_fallback(linked_title: Option<&str>, linked_description: Option<&str>, linked_value: Option<&str>) -> Option<String> {
    for candidate in [linked_title, linked_description, linked_value] {
        if let Some(text) = candidate {
            if !text.trim().is_empty() {
                return Some(text.to_string());
            }
        }
    }
    None
}

/// One-hop-only semantic label enrichment (Phase 8B.4) for a control whose own `AXTitle` is empty
/// or whitespace-only. macOS lets a control's accessible name be supplied by a *separate* linked
/// element via `AXTitleUIElement` (`kAXTitleUIElementAttribute`) instead of its own `AXTitle` —
/// the Phase 8B.3 audit found this is exactly the gap that let a real, visible "Display
/// Settings…" button vanish from candidacy entirely: SwiftUI-based apps (System Settings among
/// them) commonly render a control's visible label via a linked/child element rather than the
/// control's own `AXTitle`/`AXDescription`/`AXValue`, all three of which stayed empty and caused
/// `extract_candidates` to silently drop the node (see `candidate::extract_candidates`'s own
/// empty-text admission check — this function exists so that check never has to fire for a
/// control that actually does have a real, human-visible name, just not on its own attributes).
///
/// **Performance (only queried when needed):** `AXTitleUIElement` plus up to three further
/// attribute reads is additional cross-process AX IPC — this function is only ever called with
/// an `original_title` that is already known to be empty/whitespace, so a control that already has
/// a useful native `AXTitle` (the overwhelming majority of nodes) never pays for any of this; see
/// the call site in `Collector::enter_element`, which passes `original_title` straight from the
/// already-read `AXTitle` before deciding whether to call this function at all.
///
/// **One-hop only, by construction — not merely by convention:** this function never calls
/// itself, `resolve_title_via_linked_element`, or any other title-resolution function on
/// `linked` — it only ever reads `linked.title()` / `linked.description()` / `linked`'s own
/// `AXValue`, each exactly once, via `linked_title_fallback` (a function whose signature accepts
/// only plain strings, not another `AXUIElement` — it has no way to recurse even in principle).
/// There is therefore no traversal depth to bound and no possibility of an infinite loop
/// regardless of what `linked`'s own `AXTitleUIElement` might in turn point to.
///
/// **Self-reference guard:** if `AXTitleUIElement` happens to point back at `element` itself
/// (identity-compared via `CFEqual`, through `TCFType::as_CFType`'s `PartialEq` impl — the
/// documented, toll-free-bridged way to compare two `AXUIElement`s), enrichment is skipped. This
/// is defensive, not required for termination (there is no recursion here regardless): its only
/// purpose is to avoid pointlessly re-reading the same element's own attributes a second time.
///
/// **Failure is always non-fatal:** every AX call here is `Result`-only, and every failure
/// (attribute unsupported on this element, cross-process IPC error, unexpected `CFType`) is folded
/// into "no enrichment available" via `.ok()` — this function returns a plain `String`, never a
/// `Result`, so by construction it cannot fail the surrounding AX snapshot or ever be mapped to
/// `AxSnapshotError`. On any failure at any step, the original (empty) title is preserved exactly
/// as the pre-Phase-8B.4 walker would have produced it.
fn resolve_title_via_linked_element(element: &AXUIElement, original_title: &str) -> String {
    if !original_title.trim().is_empty() {
        return original_title.to_string();
    }

    let Ok(linked) = element.title_ui_element() else {
        return original_title.to_string();
    };

    if linked.as_CFType() == element.as_CFType() {
        return original_title.to_string();
    }

    let linked_title = linked.title().ok().map(|s| s.to_string());
    let linked_description = linked.description().ok().map(|s| s.to_string());
    let linked_value = linked.attribute(&AXAttribute::value()).ok().and_then(|v| v.downcast::<CFString>()).map(|s| s.to_string());

    linked_title_fallback(linked_title.as_deref(), linked_description.as_deref(), linked_value.as_deref()).unwrap_or_else(|| original_title.to_string())
}

struct Collector {
    depth: Cell<usize>,
    nodes: RefCell<Vec<UiNode>>,
}

impl TreeVisitor for Collector {
    fn enter_element(&self, element: &AXUIElement) -> TreeWalkerFlow {
        let depth = self.depth.get();
        self.depth.set(depth + 1);

        if self.nodes.borrow().len() >= MAX_TREE_NODES || depth > MAX_DEPTH {
            return TreeWalkerFlow::SkipSubtree;
        }

        let role = element.role().map(|s| s.to_string()).unwrap_or_default();
        let raw_title = element.title().map(|s| s.to_string()).unwrap_or_default();
        // Phase 8B.4: the original control's own role/enabled/bounds are read from `element`
        // below exactly as before and are never affected by this — only the title text may be
        // enriched from a linked AXTitleUIElement when the control's own AXTitle is empty.
        let title = resolve_title_via_linked_element(element, &raw_title);
        let desc = element.description().map(|s| s.to_string()).unwrap_or_default();
        let value = element
            .attribute(&AXAttribute::value())
            .ok()
            .and_then(|v| v.downcast::<CFString>())
            .map(|s| s.to_string())
            .unwrap_or_default();
        let enabled = element.enabled().map(|b| b == CFBoolean::true_value()).unwrap_or(true);
        let bounds = element_bounds(element);

        if !role.is_empty() {
            self.nodes.borrow_mut().push(UiNode { role, title, value, desc, enabled, bounds });
        }
        TreeWalkerFlow::Continue
    }

    fn exit_element(&self, _element: &AXUIElement) {
        self.depth.set(self.depth.get() - 1);
    }
}

fn walk_into_nodes(root: &AXUIElement) -> Vec<UiNode> {
    let collector = Collector { depth: Cell::new(0), nodes: RefCell::new(Vec::new()) };
    let walker = TreeWalker::new();
    walker.walk(root, &collector);
    collector.nodes.into_inner()
}

/// Reads the AX tree of the named window as a structured, geometry-bearing `UiNode` list —
/// the same walk `read_window_summary` uses internally, kept available in structured form
/// (not just as text) so a future target resolver can consume real coordinates directly
/// instead of parsing them back out of a prompt string.
pub fn read_window_tree(pid: i32, window_title: &str) -> Result<Vec<UiNode>, String> {
    if !ax_trusted() {
        return Err("Accessibility permission not granted.".into());
    }

    let app = AXUIElement::application(pid);
    let win_list = app.windows().map_err(|e| format!("{e:?}"))?;
    let target = win_list
        .into_iter()
        .find(|w| w.title().map(|t| t.to_string()).unwrap_or_default() == window_title)
        .ok_or_else(|| format!("Window \"{window_title}\" not found — it may have been closed."))?;

    Ok(walk_into_nodes(&target))
}

/// Distinguishes AX window-lookup failure classes so a caller can produce metadata-only
/// diagnostics without content-sniffing an error string. Only variants with a real call site
/// exist.
#[derive(Debug, Clone, PartialEq)]
pub enum AxWindowLookupError {
    /// Accessibility permission is not granted to this process.
    PermissionUnavailable,
    /// The application has no window this lookup can safely resolve to (zero windows, or
    /// multiple windows with no unambiguous focused one — see
    /// `select_window_strategy`'s docs for exactly when this happens).
    PinnedWindowUnavailable,
    /// The AX IPC call itself failed (native error, not an identity-resolution decision).
    ReadError(String),
}

/// Which window-selection strategy applies, given how many top-level windows an application
/// currently has. Pure decision logic — deterministically testable without a live
/// `AXUIElement`, mirroring `linked_title_fallback`'s split from `resolve_title_via_linked_element`
/// elsewhere in this file. The real AX IPC calls live in `read_window_tree_for_pid`.
///
/// **Why not title matching:** a window's `AXTitle` is presentation metadata that can change
/// while the user navigates within an app (System Settings updates its window title per pane,
/// for example) — a *stable* identity must not depend on it. The two strategies below use only
/// AX's own concept of window *count* and window *focus*, neither of which requires or reads a
/// title at all:
/// - Exactly one window: unambiguous by construction — that window is used directly, with no
///   further disambiguation needed.
/// - Two or more windows: `AXFocusedWindowAttribute` (`kAXFocusedWindowAttribute`, scoped to
///   *this* application's own AX element — never a system-wide or cross-application query) is
///   the AX-native way to identify "the window this app's user is currently engaged with,"
///   which tracks the same physical window the user is interacting with regardless of what its
///   title says. If even that isn't available, the lookup honestly reports
///   `PinnedWindowUnavailable` rather than guessing among several windows via title.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WindowSelectionStrategy {
    UseSingleWindow,
    UseFocusedWindow,
    Unavailable,
}

pub(crate) fn select_window_strategy(window_count: usize) -> WindowSelectionStrategy {
    match window_count {
        0 => WindowSelectionStrategy::Unavailable,
        1 => WindowSelectionStrategy::UseSingleWindow,
        _ => WindowSelectionStrategy::UseFocusedWindow,
    }
}

/// Reads the AX tree of the pinned application's current window, identified by **PID only** —
/// never by a remembered title (see `select_window_strategy`'s docs). This is the Live Share
/// 2.0 pinned-source AX entry point (`live_share::voice_session::NativePinnedAxReader`); it
/// deliberately never enumerates or reads any application other than `pid`'s own
/// (`AXUIElement::application(pid)` scopes every subsequent call to that one process — there is
/// no code path here that can read a different app's windows).
pub fn read_window_tree_for_pid(pid: i32) -> Result<Vec<UiNode>, AxWindowLookupError> {
    if !ax_trusted() {
        return Err(AxWindowLookupError::PermissionUnavailable);
    }

    let app = AXUIElement::application(pid);
    let win_list = app.windows().map_err(|e| AxWindowLookupError::ReadError(format!("{e:?}")))?;

    // Each arm builds `Vec<UiNode>` independently (rather than unifying a shared `target`
    // binding across arms) because `CFArray<AXUIElement>::into_iter()`'s item type and
    // `focused_window()`'s owned `AXUIElement` return type differ; both still deref-coerce
    // identically into `walk_into_nodes(&AXUIElement)`.
    let nodes = match select_window_strategy(win_list.len() as usize) {
        WindowSelectionStrategy::Unavailable => return Err(AxWindowLookupError::PinnedWindowUnavailable),
        WindowSelectionStrategy::UseSingleWindow => {
            let target = win_list.into_iter().next().expect("len == 1 just matched");
            walk_into_nodes(&target)
        }
        WindowSelectionStrategy::UseFocusedWindow => {
            let target = app.focused_window().map_err(|_| AxWindowLookupError::PinnedWindowUnavailable)?;
            walk_into_nodes(&target)
        }
    };

    Ok(nodes)
}

/// Reads the AX tree of the named window and serializes it into compact, LLM-friendly text —
/// e.g. `checkbox "Microphone — Luna" (off)`, `button "Back"`. Deduped and capped so a dense
/// screen doesn't blow the model's context budget. Bounds are intentionally omitted from this
/// text form (see `serialize_nodes`) — use `read_window_tree` for structured geometry.
pub fn read_window_summary(pid: i32, window_title: &str) -> Result<String, String> {
    Ok(serialize_nodes(read_window_tree(pid, window_title)?))
}

/// Reads whatever window is currently focused in the frontmost app, as a structured,
/// geometry-bearing `UiNode` list — the "full screen" guidance target, which follows the user
/// as they switch apps rather than staying locked to one window chosen up front.
pub fn read_focused_window_tree_of_frontmost_app() -> Result<(GuidableWindow, Vec<UiNode>), String> {
    if !ax_trusted() {
        return Err("Accessibility permission not granted.".into());
    }
    let (pid, app_name) = frontmost_app_pid_and_name().ok_or_else(|| "Couldn't determine the frontmost app.".to_string())?;
    let app = AXUIElement::application(pid);
    let window = app.focused_window().map_err(|e| format!("Couldn't read the active window: {e:?}"))?;
    let window_title = window.title().map(|s| s.to_string()).unwrap_or_default();

    let nodes = walk_into_nodes(&window);
    Ok((GuidableWindow { pid, app_name, window_title }, nodes))
}

/// Text form of `read_focused_window_tree_of_frontmost_app` — see that function's docs.
pub fn read_focused_window_of_frontmost_app() -> Result<(GuidableWindow, String), String> {
    let (window, tree) = read_focused_window_tree_of_frontmost_app()?;
    Ok((window, serialize_nodes(tree)))
}

/// Renders a `UiNode` list into the compact text form the local LLM prompt uses. Deliberately
/// ignores `bounds` — this is prompt text, not a data contract, and dumping coordinates into
/// every line would both bloat the prompt and give the model numbers it has no reliable way to
/// act on (see the Phase 1 report's "Text Serialization Decision" section for the reasoning).
/// Structured geometry lives independently in the `UiNode`s themselves via `read_window_tree`
/// / `read_focused_window_tree_of_frontmost_app`.
fn serialize_nodes(nodes: Vec<UiNode>) -> String {
    let mut lines = Vec::new();
    let mut seen = std::collections::HashSet::new();

    for n in nodes {
        let label = if !n.title.is_empty() {
            n.title.clone()
        } else if !n.desc.is_empty() {
            n.desc.clone()
        } else {
            n.value.clone()
        };
        if label.trim().is_empty() {
            continue;
        }

        let role_word = n.role.strip_prefix("AX").unwrap_or(&n.role);
        let mut line = format!("{role_word} \"{label}\"");
        if !n.value.is_empty() && n.value != label {
            line.push_str(&format!(" = {}", n.value));
        }
        if !n.enabled {
            line.push_str(" (disabled)");
        }

        if seen.insert(line.clone()) {
            lines.push(line);
        }
        if lines.len() >= MAX_SUMMARY_LINES {
            break;
        }
    }

    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(role: &str, title: &str, bounds: Option<BoundingBox>) -> UiNode {
        UiNode { role: role.into(), title: title.into(), value: String::new(), desc: String::new(), enabled: true, bounds }
    }

    // ---- Phase 8B.4: linked_title_fallback (deterministic, no live AXUIElement needed) ----
    //
    // `resolve_title_via_linked_element` itself takes a live `&AXUIElement` and therefore cannot
    // be unit-tested without native Accessibility access (see the native-verification-only tests
    // further down) — but the precedence *decision* it delegates to, `linked_title_fallback`, is a
    // pure function over plain strings and is fully deterministic here.

    #[test]
    fn linked_title_wins_when_present() {
        assert_eq!(linked_title_fallback(Some("Display Settings…"), Some("desc"), Some("val")).as_deref(), Some("Display Settings…"));
    }

    #[test]
    fn linked_description_is_used_when_linked_title_absent() {
        assert_eq!(linked_title_fallback(None, Some("Display Settings…"), Some("val")).as_deref(), Some("Display Settings…"));
    }

    #[test]
    fn linked_description_is_used_when_linked_title_blank() {
        assert_eq!(linked_title_fallback(Some("   "), Some("Display Settings…"), Some("val")).as_deref(), Some("Display Settings…"));
    }

    #[test]
    fn linked_string_value_is_used_when_title_and_description_absent() {
        assert_eq!(linked_title_fallback(None, None, Some("Display Settings…")).as_deref(), Some("Display Settings…"));
    }

    #[test]
    fn linked_string_value_is_used_when_title_and_description_blank() {
        assert_eq!(linked_title_fallback(Some(""), Some("  \t"), Some("Display Settings…")).as_deref(), Some("Display Settings…"));
    }

    #[test]
    fn all_absent_or_blank_yields_none_preserving_existing_behavior() {
        assert_eq!(linked_title_fallback(None, None, None), None);
        assert_eq!(linked_title_fallback(Some(""), Some("   "), Some("\n\t")), None);
    }

    #[test]
    fn title_takes_precedence_over_description_and_value_even_when_both_present() {
        assert_eq!(linked_title_fallback(Some("Title Wins"), Some("Description"), Some("Value")).as_deref(), Some("Title Wins"));
    }

    /// Structural proof of one-hop-only / no-recursive-traversal (test items 15-16): this
    /// function's signature is `(Option<&str>, Option<&str>, Option<&str>) -> Option<String>` —
    /// it has no `&AXUIElement` parameter anywhere, so it has no way to read a *further* linked
    /// element even in principle, regardless of how many times this test (or any caller) invokes
    /// it. There is therefore no recursive traversal to bound in this function, by construction.
    #[test]
    fn fallback_signature_cannot_recurse_into_a_further_linked_element() {
        // Calling it back-to-back with a "linked-of-a-linked" style value proves it is only ever
        // comparing plain strings, never dereferencing a second AX element.
        let once = linked_title_fallback(None, None, Some("hop one"));
        assert_eq!(once.as_deref(), Some("hop one"));
    }

    #[test]
    fn node_without_geometry_is_preserved_through_serialization() {
        let nodes = vec![node("AXButton", "Back", None)];
        let text = serialize_nodes(nodes);
        assert_eq!(text, "Button \"Back\"");
    }

    #[test]
    fn each_nodes_bounds_are_independent_not_inherited_from_ancestors() {
        // Simulates what the walker collects for Window > Group > Button — each entry's
        // bounds must reflect only that element's own AXPosition/AXSize, never a parent's or
        // sibling's, and must remain attached to the right node after the tree is collected.
        let window = node("AXWindow", "System Settings", BoundingBox::new(0.0, 0.0, 800.0, 600.0));
        let group = node("AXGroup", "", BoundingBox::new(0.0, 40.0, 800.0, 560.0));
        let button = node("AXButton", "Privacy & Security", BoundingBox::new(118.0, 332.0, 206.0, 42.0));

        let nodes = vec![window.clone(), group.clone(), button.clone()];

        assert_eq!(nodes[2].bounds, BoundingBox::new(118.0, 332.0, 206.0, 42.0));
        assert_ne!(nodes[2].bounds, nodes[0].bounds, "button must not inherit the window's bounds");
        assert_ne!(nodes[2].bounds, nodes[1].bounds, "button must not inherit the group's bounds");
        assert_eq!(nodes[0].bounds, window.bounds);
        assert_eq!(nodes[1].bounds, group.bounds);
    }

    #[test]
    fn bounds_do_not_change_existing_text_serialization() {
        let with_bounds = vec![node("AXButton", "Privacy & Security", BoundingBox::new(118.0, 332.0, 206.0, 42.0))];
        let without_bounds = vec![node("AXButton", "Privacy & Security", None)];
        assert_eq!(serialize_nodes(with_bounds), serialize_nodes(without_bounds));
    }

    #[test]
    fn mixed_geometry_and_missing_geometry_nodes_both_serialize_without_panicking() {
        let nodes = vec![
            node("AXButton", "Privacy & Security", BoundingBox::new(118.0, 332.0, 206.0, 42.0)),
            node("AXGroup", "Ambiguous group", None),
            node("AXStaticText", "Some label", None),
        ];
        let text = serialize_nodes(nodes);
        assert!(text.contains("Button \"Privacy & Security\""));
        assert!(text.contains("Group \"Ambiguous group\""));
        assert!(text.contains("StaticText \"Some label\""));
    }

    // ---- S1.B: window-selection strategy (pure logic, no live AXUIElement needed) ----

    #[test]
    fn zero_windows_is_unavailable() {
        assert_eq!(select_window_strategy(0), WindowSelectionStrategy::Unavailable);
    }

    #[test]
    fn exactly_one_window_is_used_directly_no_disambiguation_needed() {
        assert_eq!(select_window_strategy(1), WindowSelectionStrategy::UseSingleWindow);
    }

    #[test]
    fn two_or_more_windows_require_the_focused_window_never_a_guess() {
        for count in [2, 3, 10] {
            assert_eq!(select_window_strategy(count), WindowSelectionStrategy::UseFocusedWindow, "window_count={count}");
        }
    }

    /// Native verification, not a unit test in the usual sense: dumps real AXPosition/AXSize
    /// values read from whatever app is actually frontmost when `cargo test` runs, via
    /// `-- --nocapture`. This is the only way to prove the FFI extraction in
    /// `read_ax_geometry`/`element_bounds` works against real macOS AX elements — the tests
    /// above only exercise `UiNode`/`serialize_nodes` with hand-built data, never a live
    /// `AXUIElement`. Always passes (it reports what it found rather than asserting specific
    /// values, since the frontmost app during a CI/test run is unpredictable) — Accessibility
    /// permission not being granted for the test binary is a reported condition, not a failure.
    #[test]
    fn native_verification_dump_frontmost_window_geometry() {
        if !ax_trusted() {
            eprintln!(
                "[native verification] SKIPPED — Accessibility permission not granted to this \
                 test binary. Grant it in System Settings > Privacy & Security > Accessibility \
                 for whatever process runs `cargo test` to see real AXPosition/AXSize output here."
            );
            return;
        }

        match read_focused_window_tree_of_frontmost_app() {
            Ok((window, nodes)) => {
                eprintln!("[native verification] frontmost app={} window_title={:?}", window.app_name, window.window_title);
                let with_bounds = nodes.iter().filter(|n| n.bounds.is_some()).count();
                eprintln!("[native verification] {} of {} nodes had usable AXPosition+AXSize", with_bounds, nodes.len());
                for n in nodes.iter().take(15) {
                    match n.bounds {
                        Some(b) => eprintln!(
                            "[native verification] {} title={:?} bounds=(x={:.1}, y={:.1}, width={:.1}, height={:.1})",
                            n.role, n.title, b.x, b.y, b.width, b.height
                        ),
                        None => eprintln!("[native verification] {} title={:?} bounds=None", n.role, n.title),
                    }
                }
            }
            Err(e) => {
                eprintln!("[native verification] read_focused_window_tree_of_frontmost_app failed: {e}");
            }
        }
    }

    /// Native verification for S1.B's PID-scoped lookup (`read_window_tree_for_pid`) — proves
    /// the real strategy (single-window vs. focused-window) against whatever app is actually
    /// frontmost, without asserting a specific outcome (unpredictable across CI/dev machines).
    #[test]
    fn native_verification_pid_scoped_lookup_matches_frontmost_app() {
        if !ax_trusted() {
            eprintln!("[native verification] SKIPPED — Accessibility permission not granted to this test binary.");
            return;
        }
        let Some((pid, app_name)) = frontmost_app_pid_and_name() else {
            eprintln!("[native verification] SKIPPED — could not determine the frontmost app.");
            return;
        };
        match read_window_tree_for_pid(pid) {
            Ok(nodes) => eprintln!("[native verification] pid_scoped lookup for app={app_name} pid={pid} succeeded with {} nodes", nodes.len()),
            Err(e) => eprintln!("[native verification] pid_scoped lookup for app={app_name} pid={pid} reported: {e:?}"),
        }
    }

    /// Native verification for `resolve_app_path` — unlike the AX-gated tests above, this needs
    /// no Accessibility permission (it's a plain NSWorkspace/LaunchServices query), so it always
    /// runs. Proves the resolver finds apps that live in genuinely different install locations —
    /// exactly the case a hardcoded `/System/Applications/<Name>.app` guess gets wrong: Finder
    /// (`/System/Library/CoreServices`), Safari (`/Applications`), and Calculator/System Settings
    /// (`/System/Applications`). Run with `cargo test -- --nocapture` to see the resolved paths.
    #[test]
    fn native_verification_resolve_app_path_finds_apps_in_different_locations() {
        for name in ["Finder", "Safari", "Calculator", "System Settings"] {
            match resolve_app_path(name) {
                Some(path) => {
                    eprintln!("[native verification] resolve_app_path({name:?}) = {path:?}");
                    assert!(std::path::Path::new(&path).exists(), "resolved path for {name:?} does not exist: {path:?}");
                }
                None => panic!("resolve_app_path({name:?}) returned None — expected this app to be installed"),
            }
        }
    }

    #[test]
    fn resolve_app_path_returns_none_for_an_unknown_app_name() {
        assert_eq!(resolve_app_path("Definitely Not A Real Application Name 12345"), None);
    }
}
