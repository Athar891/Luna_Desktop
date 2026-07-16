//! Thin Tauri adapter over `live_share::AppLiveShareRuntime` — the only place in the Live Share
//! feature allowed to know about `AppHandle`/`Emitter`/Tauri `State`. See
//! `live_share::orchestrator::LiveShareOrchestrator`'s own docs for why the orchestration core
//! itself must never depend on any of those. As of Phase 8A, also the only place that knows about
//! `coordinate_mapping::CoordinateMapper` — geometry mapping is presentation adaptation over an
//! already-resolved semantic target, not part of visual observation correctness, so it lives here
//! rather than inside `LiveShareOrchestrator` (see the Phase 8A report §46/§47 for the full
//! reasoning).
use crate::coordinate_mapping::{AxGlobalRect, CoordinateMapper, CoordinateMappingError, OverlayGeometry};
use crate::live_share::{AppLiveShareRuntime, LiveShareError, SourceTrackingStatus, VisualGuidanceOutcome, VisualGuidanceRequest};
use crate::overlay::{HighlightRequest, OverlayManager};
use crate::target_resolver::{ResolvedTarget, TargetIntent};
use serde::Serialize;
use std::sync::Arc;
use tauri::{AppHandle, Emitter, State};

/// The single, real Tauri-managed pairing of the Live Share runtime with the (equally stateless,
/// equally cheap-to-share) coordinate mapper and (Phase 8B) the overlay manager — all constructed
/// once in `lib.rs`.
pub struct LiveShareState {
    pub runtime: Arc<AppLiveShareRuntime>,
    pub coordinate_mapper: Arc<CoordinateMapper>,
    pub overlay: Arc<OverlayManager>,
}

pub const VISUAL_GUIDANCE_EVENT: &str = "live-share:visual-guidance-outcome";

#[derive(Serialize, Clone, PartialEq, Debug)]
pub struct BoundingBoxDto {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// The minimum `ResolvedTarget` subset a future overlay phase needs to draw a highlight and
/// nothing more — deliberately omits `role`/`text`/`evidence` (semantic AX/vision-derived
/// content; see the Phase 7 report §34/§59).
#[derive(Serialize, Clone, PartialEq, Debug)]
pub struct ResolvedTargetDto {
    pub vision_request_id: u64,
    pub stable_state_id: u64,
    pub frame_sequence: u64,
    pub bounds: BoundingBoxDto,
    pub confidence: f64,
}

impl From<&ResolvedTarget> for ResolvedTargetDto {
    fn from(t: &ResolvedTarget) -> Self {
        Self {
            vision_request_id: t.vision_request_id,
            stable_state_id: t.stable_state_id,
            frame_sequence: t.frame_sequence,
            bounds: BoundingBoxDto { x: t.bounds.x, y: t.bounds.y, width: t.bounds.width, height: t.bounds.height },
            confidence: t.confidence,
        }
    }
}

/// Phase 8A: the display that owns the resolved target, plus the target's rectangle in that
/// display's own local coordinate space — geometry metadata only, no rendering configuration
/// (Phase 8A report §19/§51).
#[derive(Serialize, Clone, PartialEq, Debug)]
pub struct OverlayGeometryDto {
    pub display_id: u32,
    pub display_global_bounds: BoundingBoxDto,
    pub target_local_bounds: BoundingBoxDto,
    pub scale_factor: f64,
}

impl From<&OverlayGeometry> for OverlayGeometryDto {
    fn from(g: &OverlayGeometry) -> Self {
        Self {
            display_id: g.display_id,
            display_global_bounds: BoundingBoxDto {
                x: g.display_global_bounds.x,
                y: g.display_global_bounds.y,
                width: g.display_global_bounds.width,
                height: g.display_global_bounds.height,
            },
            target_local_bounds: BoundingBoxDto {
                x: g.target_local_bounds.x,
                y: g.target_local_bounds.y,
                width: g.target_local_bounds.width,
                height: g.target_local_bounds.height,
            },
            scale_factor: g.scale_factor,
        }
    }
}

/// Coarse, stable, serialization-safe error classification — never a native/internal error
/// string, never semantic screen content (Phase 7 report §35/§46).
#[derive(Serialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum VisualGuidanceErrorKind {
    InvalidConfig,
    SessionNotActive,
    NoCaptureSource,
    CaptureSourceChanged,
    ObservationSuperseded,
    StableScreenTimeout,
    StableScreenClosed,
    ScreenStateChanged,
    VisionUnavailable,
    VisionFailed,
    AxSnapshotFailed,
    TargetResolutionFailed,
    ObservationIdExhausted,
    /// Covers every `coordinate_mapping::CoordinateMappingError` variant — the frontend has no
    /// real need to distinguish "target outside all displays" from "invalid target bounds" from
    /// "native topology read failed" (Phase 8A report §50); all three mean the same thing to a
    /// caller: this observation cannot be geometrically placed right now.
    GeometryFailed,
    /// Phase 8C.2: the user explicitly selected Enhanced vision routing but no OpenAI API key is
    /// currently stored (Phase 8C.3, macOS Keychain) — reported distinctly from `VisionUnavailable`
    /// (which means "no local vision-capable model installed") so the frontend can point the user
    /// at Settings specifically, rather than a generic "vision unavailable" message. Deliberately
    /// never falls back to Local: the user's explicit choice of Enhanced must not be silently
    /// overridden (Phase 8C.2 audit decision).
    EnhancedVisionKeyMissing,
    /// Phase 9F.S1: the capture-source generation changed while this observation was in flight
    /// (e.g. the user switched applications) — deliberately distinct from `ScreenStateChanged`
    /// ("the same screen, same detector, visibly changed"). See
    /// `live_share::LiveShareError::CaptureGenerationChanged`'s own docs.
    CaptureGenerationChanged,
}

/// Phase 8C.2: which vision backend a request should use — read from the persisted `vision_mode`
/// setting (`"local"` / `"enhanced"`, default `"local"`) by `request_visual_guidance` and passed
/// explicitly into `perform_visual_guidance_request`, rather than that function reaching into
/// Tauri `State`/the settings table itself (keeping it Tauri-free and directly test-drivable, per
/// its own existing doc comment). `Enhanced { api_key: None }` is a real, representable state —
/// "user selected Enhanced, but has not stored a key yet" — resolved to `EnhancedVisionKeyMissing`
/// immediately, never silently substituting Local.
#[derive(Debug, Clone, PartialEq)]
pub enum VisionRouting {
    Local,
    Enhanced { api_key: Option<String> },
}

/// The full `ResolvedTarget` outcome, now including its mapped geometry — a `Resolved` outcome
/// is not complete until geometry mapping has also succeeded (Phase 8A report §46: geometry
/// mapping is a required step for a *publishable* Resolved outcome, not an optional add-on; a
/// target that cannot be placed on any display is not actionable for a future overlay).
#[derive(Serialize, Clone, PartialEq, Debug)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum VisualGuidanceEventOutcome {
    /// `overlay_presented`: whether the native highlight actually succeeded
    /// (`OverlayManager::show` returned `Ok`) — target resolution and overlay presentation are
    /// two separate concerns (Phase 8C audit finding: a resolved target with valid geometry does
    /// not guarantee the highlight became visible, e.g. a native `DisplayUnavailable`/
    /// `WindowCreationFailed`/main-thread-dispatch failure). Previously this field did not exist
    /// and a native show failure was silently logged (`eprintln!`) with no signal reaching the
    /// frontend at all — every `Resolved` event looked identical whether or not anything was
    /// actually drawn on screen.
    Resolved { target: ResolvedTargetDto, overlay_geometry: OverlayGeometryDto, overlay_presented: bool },
    NoMatch { best_confidence: Option<f64> },
    Ambiguous { best_confidence: f64, second_confidence: f64 },
    Error { kind: VisualGuidanceErrorKind },
}

#[derive(Serialize, Clone, PartialEq, Debug)]
pub struct VisualGuidanceEvent {
    pub session_id: String,
    pub observation_request_id: Option<u64>,
    pub outcome: VisualGuidanceEventOutcome,
}

fn map_live_share_error(e: &LiveShareError) -> VisualGuidanceErrorKind {
    match e {
        LiveShareError::InvalidConfig(_) => VisualGuidanceErrorKind::InvalidConfig,
        LiveShareError::SessionNotActive(_) => VisualGuidanceErrorKind::SessionNotActive,
        LiveShareError::ObservationSuperseded { .. } => VisualGuidanceErrorKind::ObservationSuperseded,
        LiveShareError::StableScreenTimeout => VisualGuidanceErrorKind::StableScreenTimeout,
        LiveShareError::StableScreenClosed => VisualGuidanceErrorKind::StableScreenClosed,
        LiveShareError::Vision(_) => VisualGuidanceErrorKind::VisionFailed,
        LiveShareError::AxSnapshot(_) => VisualGuidanceErrorKind::AxSnapshotFailed,
        LiveShareError::TargetResolution(_) => VisualGuidanceErrorKind::TargetResolutionFailed,
        LiveShareError::ScreenStateChanged { .. } => VisualGuidanceErrorKind::ScreenStateChanged,
        LiveShareError::ObservationIdExhausted => VisualGuidanceErrorKind::ObservationIdExhausted,
        LiveShareError::CaptureGenerationChanged { .. } => VisualGuidanceErrorKind::CaptureGenerationChanged,
    }
}

/// Everything a completed (or rejected-before-starting) visual guidance request can resolve to,
/// from the adapter's point of view — a strict superset of `LiveShareError`, since some rejection
/// reasons (no capture source, a mid-flight capture-source change, no configured vision provider,
/// a Phase 8A geometry-mapping failure) are adapter-level concerns that `LiveShareOrchestrator`
/// itself has no way to know about (see the Phase 7 report §17-23 for the capture-source
/// generation reasoning, extended in Phase 8A to also cover geometry mapping).
pub enum VisualGuidanceRequestOutcome {
    /// A `Resolved` outcome only ever reaches `build_event` already carrying its mapped
    /// geometry — see `perform_visual_guidance_request`, which maps a `Resolved`
    /// `VisualGuidanceOutcome` into this variant only after `CoordinateMapper::map_target`
    /// (and the post-mapping currency re-check) has already succeeded. `overlay_presented`
    /// carries whether the native highlight call itself succeeded — independent of, and never
    /// gating, whether this is reported as a resolved target (target resolution correctness and
    /// overlay presentation are separate concerns; see `VisualGuidanceEventOutcome::Resolved`'s
    /// docs).
    Resolved { target: ResolvedTarget, overlay_geometry: OverlayGeometryDto, overlay_presented: bool },
    NoMatch { best_confidence: Option<f64> },
    Ambiguous { best_confidence: f64, second_confidence: f64 },
    LiveShareError(LiveShareError),
    NoCaptureSource,
    CaptureSourceChanged,
    VisionUnavailable,
    GeometryFailed,
    /// Phase 8C.2 — see `VisualGuidanceErrorKind::EnhancedVisionKeyMissing`.
    EnhancedVisionKeyMissing,
}

/// Pure `outcome -> event payload` mapping (Phase 7 spec §49) — independently unit-testable
/// without any Tauri runtime, `AppHandle`, or async executor.
pub fn build_event(session_id: String, observation_request_id: Option<u64>, result: VisualGuidanceRequestOutcome) -> VisualGuidanceEvent {
    let outcome = match result {
        VisualGuidanceRequestOutcome::Resolved { target, overlay_geometry, overlay_presented } => {
            VisualGuidanceEventOutcome::Resolved { target: ResolvedTargetDto::from(&target), overlay_geometry, overlay_presented }
        }
        VisualGuidanceRequestOutcome::NoMatch { best_confidence } => VisualGuidanceEventOutcome::NoMatch { best_confidence },
        VisualGuidanceRequestOutcome::Ambiguous { best_confidence, second_confidence } => {
            VisualGuidanceEventOutcome::Ambiguous { best_confidence, second_confidence }
        }
        VisualGuidanceRequestOutcome::LiveShareError(e) => VisualGuidanceEventOutcome::Error { kind: map_live_share_error(&e) },
        VisualGuidanceRequestOutcome::NoCaptureSource => VisualGuidanceEventOutcome::Error { kind: VisualGuidanceErrorKind::NoCaptureSource },
        VisualGuidanceRequestOutcome::CaptureSourceChanged => VisualGuidanceEventOutcome::Error { kind: VisualGuidanceErrorKind::CaptureSourceChanged },
        VisualGuidanceRequestOutcome::VisionUnavailable => VisualGuidanceEventOutcome::Error { kind: VisualGuidanceErrorKind::VisionUnavailable },
        VisualGuidanceRequestOutcome::GeometryFailed => VisualGuidanceEventOutcome::Error { kind: VisualGuidanceErrorKind::GeometryFailed },
        VisualGuidanceRequestOutcome::EnhancedVisionKeyMissing => VisualGuidanceEventOutcome::Error { kind: VisualGuidanceErrorKind::EnhancedVisionKeyMissing },
    };
    VisualGuidanceEvent { session_id, observation_request_id, outcome }
}

async fn session_is_current(runtime: &AppLiveShareRuntime, session_id: &str) -> bool {
    runtime.guidance_registry().current().await.is_some_and(|s| s.session_id == session_id)
}

/// Explicit, on-demand visual guidance request — the only Tauri-reachable entry point that can
/// ever cause vision analysis, an AX read, target resolution, or (Phase 8A) display-topology
/// reading/geometry mapping to happen (Phase 7 spec §31, extended). `target_intent` is
/// already-targeted semantic text (e.g. `"Developer Mode"`) supplied by the caller — this command
/// never extracts intent from freeform user speech/text itself (no LLM parsing, no keyword
/// heuristics; see the Phase 7 report §41).
///
/// Always emits exactly one `VISUAL_GUIDANCE_EVENT` (Phase 7 spec §48) and also returns the
/// resulting `observation_request_id` (if an observation was actually started) as an immediate
/// acknowledgement — callers may use either, matching how `guidance:step` already works
/// event-first while `start_guidance` still returns promptly.
/// Phase 8C.2: the Local/Enhanced choice is a persisted, explicit global setting (`vision_mode`,
/// plaintext — it is a preference, not a secret) — read here, at the one Tauri-State-aware
/// boundary, and passed into `perform_visual_guidance_request` as a plain value so that function
/// stays independent of `AppHandle`/`State` (Phase 7 spec §67). The OpenAI API key itself is never
/// read from the plaintext settings table — only from the macOS Keychain (Phase 8C.3), and never
/// logged or returned to the frontend.
///
/// Phase 9A: factored out of `request_visual_guidance` so `commands::live_share_session`'s debug
/// step-submission seam can resolve the exact same current routing without duplicating this
/// SQLite + Keychain read.
pub(crate) fn current_vision_routing(db: &crate::db::DbState) -> Result<VisionRouting, String> {
    let vision_mode = {
        let conn = db.0.lock().map_err(|e| e.to_string())?;
        conn.query_row("SELECT value FROM settings WHERE key = 'vision_mode'", [], |r| r.get::<_, String>(0)).ok()
    };
    Ok(match vision_mode.as_deref() {
        Some("enhanced") => VisionRouting::Enhanced { api_key: crate::commands::settings::load_openai_api_key() },
        _ => VisionRouting::Local,
    })
}

#[tauri::command]
pub async fn request_visual_guidance(
    app: AppHandle,
    live_share_state: State<'_, LiveShareState>,
    db: State<'_, crate::db::DbState>,
    session_id: String,
    target_intent: String,
) -> Result<Option<u64>, String> {
    let routing = current_vision_routing(&db)?;

    let event = perform_visual_guidance_request(
        live_share_state.runtime.clone(),
        live_share_state.coordinate_mapper.clone(),
        live_share_state.overlay.clone(),
        session_id,
        target_intent,
        routing,
    )
    .await;
    let observation_request_id = event.observation_request_id;
    let _ = app.emit(VISUAL_GUIDANCE_EVENT, event);
    Ok(observation_request_id)
}

/// The full request flow, independent of `AppHandle`/Tauri `State` — everything
/// `request_visual_guidance` does except extracting managed state and emitting. Kept as a
/// standalone function specifically so it can be driven directly in tests against a real
/// `AppLiveShareRuntime` built from fakes, without needing a Tauri test harness (Phase 7 spec
/// §67). `routing` (Phase 8C.2) is a plain value, not read from any state here — see
/// `VisionRouting`'s own docs for why.
///
/// Phase 9A: `pub(crate)` (was private) so `live_share::session::LiveShareSessionController`'s
/// `submit_step` can call the exact same production visual-guidance path — no second
/// implementation, per Phase 9A's own "no duplicate visual implementation" requirement.
pub(crate) async fn perform_visual_guidance_request(
    runtime: Arc<AppLiveShareRuntime>,
    coordinate_mapper: Arc<CoordinateMapper>,
    overlay: Arc<OverlayManager>,
    session_id: String,
    target_intent: String,
    routing: VisionRouting,
) -> VisualGuidanceEvent {
    if !session_is_current(&runtime, &session_id).await {
        return build_event(session_id.clone(), None, VisualGuidanceRequestOutcome::LiveShareError(LiveShareError::SessionNotActive(session_id)));
    }

    // Phase 8C.2: Enhanced-but-no-key fails explicitly, immediately, and never falls back to
    // Local — the user's explicit routing choice must never be silently overridden.
    let orchestrator = match &routing {
        VisionRouting::Local => runtime.resolve_visual_guidance().await,
        VisionRouting::Enhanced { api_key: Some(key) } => runtime.resolve_visual_guidance_enhanced(key).await,
        VisionRouting::Enhanced { api_key: None } => {
            return build_event(session_id, None, VisualGuidanceRequestOutcome::EnhancedVisionKeyMissing);
        }
    };
    let Some(orchestrator) = orchestrator else {
        return build_event(session_id, None, VisualGuidanceRequestOutcome::VisionUnavailable);
    };

    let intent = match TargetIntent::new(target_intent) {
        Ok(intent) => intent,
        Err(e) => return build_event(session_id, None, VisualGuidanceRequestOutcome::LiveShareError(LiveShareError::TargetResolution(e))),
    };

    // One request-time source revalidation (Phase 7 spec §55) — catches a same-app window
    // change that no NSWorkspace activation notification could report, without any continuous
    // polling. The generation read immediately afterward is this request's currency baseline.
    let generation_before = runtime.revalidate_source().await;
    if runtime.status() != SourceTrackingStatus::Observing {
        return build_event(session_id, None, VisualGuidanceRequestOutcome::NoCaptureSource);
    }

    // Phase 8C.6: allocate the cross-provider request-currency generation now — after routing/
    // orchestrator resolution (so a request rejected before this point, e.g. EnhancedVisionKeyMissing/
    // VisionUnavailable/NoCaptureSource, never consumes a generation), but before the (possibly
    // slow) `observe()` call. See `AppLiveShareRuntime::begin_visual_request`'s own docs for why
    // this exists: Local and Enhanced are independently cached `LiveShareOrchestrator` instances,
    // each with its own private supersession state, so nothing else guarantees the newest request
    // wins across a provider switch without this.
    let request_generation = runtime.begin_visual_request().await;

    // Phase 8B self-capture-contamination guard: the overlay is a real on-screen element. If one
    // was still visible from a previous observation, hide it now and require a genuinely NEWER
    // stable state (never a cached one that may still depict the highlight) before this
    // observation is allowed to proceed — via the narrow, event-driven `observe_excluding_stable_state`
    // seam (`live_share::LiveShareOrchestrator`), never polling.
    let excluded_stable_state_id = overlay.prepare_for_observation().await;
    let request = VisualGuidanceRequest { session_id: session_id.clone(), target_intent: intent };
    let result = match excluded_stable_state_id {
        Some(excluded) => orchestrator.observe_excluding_stable_state(request, excluded).await,
        None => orchestrator.observe(request).await,
    };
    let observation_request_id = match &result {
        Ok(VisualGuidanceOutcome::Resolved { observation_request_id, .. })
        | Ok(VisualGuidanceOutcome::NoMatch { observation_request_id, .. })
        | Ok(VisualGuidanceOutcome::Ambiguous { observation_request_id, .. }) => Some(*observation_request_id),
        Err(_) => None,
    };

    // Pre-emission currency checks (Phase 7 spec §47): even though Phase 6 already prevents a
    // *stale* accepted outcome from its own point of view, only this adapter knows about
    // capture-source generation and can re-check session liveness against the real registry
    // right before publishing. Phase 8C.6 adds a third check, `end_visual_request`, specifically
    // for cross-provider staleness: a newer request may have begun on a *different* cached
    // orchestrator (e.g. Enhanced was blocked in flight when the user switched to Local and fired
    // a newer request) — `LiveShareOrchestrator`'s own per-instance supersession has no way to see
    // that, so this adapter-level, provider-agnostic generation guard is what actually enforces
    // "the newest visual-guidance request for a session wins regardless of provider." Reuses the
    // existing `ObservationSuperseded` error kind/semantics rather than inventing a new one.
    let generation_after = runtime.current_generation();
    let mut final_outcome = if generation_before != generation_after {
        VisualGuidanceRequestOutcome::CaptureSourceChanged
    } else if !session_is_current(&runtime, &session_id).await {
        VisualGuidanceRequestOutcome::LiveShareError(LiveShareError::SessionNotActive(session_id.clone()))
    } else if !runtime.end_visual_request(request_generation).await {
        VisualGuidanceRequestOutcome::LiveShareError(LiveShareError::ObservationSuperseded { request_id: request_generation })
    } else {
        match result {
            Ok(VisualGuidanceOutcome::Resolved { observation_request_id: obs_id, target, .. }) => {
                // Phase 8A: geometry mapping happens ONLY for a still-current Resolved outcome —
                // never for NoMatch/Ambiguous/errors (Phase 8A spec §55-58), and never runs
                // vision/AX/resolution again regardless of what happens next.
                match AxGlobalRect::new(target.bounds.x, target.bounds.y, target.bounds.width, target.bounds.height)
                    .map_err(CoordinateMappingError::InvalidTargetBounds)
                    .and_then(|rect| coordinate_mapper.map_target(rect))
                {
                    Ok(geometry) => {
                        // Phase 8B: show the native highlight for this Resolved outcome — at most
                        // one show call per accepted observation (this arm runs at most once, and
                        // nothing above ever retries). `OverlayManager::show` itself supersedes
                        // whatever highlight, if any, was still visible.
                        let highlight_request = HighlightRequest {
                            session_id: session_id.clone(),
                            observation_request_id: obs_id,
                            source_generation: generation_before,
                            stable_state_id: target.stable_state_id,
                            geometry: geometry.clone(),
                        };
                        // Phase 8C fix: capture whether the native highlight actually succeeded —
                        // previously this was only logged (`eprintln!`) and the outcome was always
                        // reported as `Resolved` regardless, so a native show failure (e.g.
                        // `DisplayUnavailable`, `WindowCreationFailed`, a main-thread dispatch
                        // failure) was invisible to the frontend even though target resolution
                        // itself had genuinely succeeded. See the Phase 8C audit report §17/§20/§21.
                        let show_result = overlay.show(highlight_request).await;
                        let overlay_presented = show_result.is_ok();
                        if let Err(e) = show_result {
                            eprintln!("overlay show failed observation_request_id={obs_id} error_kind={e:?}");
                        }
                        VisualGuidanceRequestOutcome::Resolved { target, overlay_geometry: OverlayGeometryDto::from(&geometry), overlay_presented }
                    }
                    Err(_) => VisualGuidanceRequestOutcome::GeometryFailed,
                }
            }
            Ok(VisualGuidanceOutcome::NoMatch { best_confidence, .. }) => VisualGuidanceRequestOutcome::NoMatch { best_confidence },
            Ok(VisualGuidanceOutcome::Ambiguous { best_confidence, second_confidence, .. }) => {
                VisualGuidanceRequestOutcome::Ambiguous { best_confidence, second_confidence }
            }
            Err(e) => VisualGuidanceRequestOutcome::LiveShareError(e),
        }
    };

    // Geometry mapping (a fresh display-topology read plus pure math) is a new boundary after
    // Phase 6's own observation completed — re-validate currency once more before publishing
    // (Phase 8A spec §47/§48), exactly mirroring the check already performed immediately after
    // `observe()` above. Only applies when a geometry mapping actually just happened. If this
    // revalidation now fails, the highlight just shown above must not survive either — it is
    // about to be reported as suppressed to the frontend, so it must not remain visible on
    // screen (Phase 8B).
    if matches!(final_outcome, VisualGuidanceRequestOutcome::Resolved { .. }) {
        if runtime.current_generation() != generation_before {
            overlay.cancel_stale_source_generation(runtime.current_generation()).await;
            final_outcome = VisualGuidanceRequestOutcome::CaptureSourceChanged;
        } else if !session_is_current(&runtime, &session_id).await {
            overlay.cancel_session(&session_id).await;
            final_outcome = VisualGuidanceRequestOutcome::LiveShareError(LiveShareError::SessionNotActive(session_id.clone()));
        }
    }

    build_event(session_id, observation_request_id, final_outcome)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::BoundingBox;
    use crate::target_resolver::{TargetEvidence, TargetResolverError};

    fn evidence() -> TargetEvidence {
        TargetEvidence { exact_phrase_score: 1.0, token_overlap_score: 1.0, vision_relevance_score: 1.0, role_relevance_score: 1.0, matched_tokens: vec![] }
    }

    fn resolved_target() -> ResolvedTarget {
        ResolvedTarget {
            vision_request_id: 5,
            stable_state_id: 6,
            frame_sequence: 7,
            role: "AXButton".into(),
            text: "Developer Mode".into(),
            bounds: BoundingBox::new(1.0, 2.0, 3.0, 4.0).unwrap(),
            confidence: 0.9,
            evidence: evidence(),
        }
    }

    fn overlay_geometry_dto() -> OverlayGeometryDto {
        OverlayGeometryDto {
            display_id: 1,
            display_global_bounds: BoundingBoxDto { x: 0.0, y: 0.0, width: 1512.0, height: 982.0 },
            target_local_bounds: BoundingBoxDto { x: 1.0, y: 2.0, width: 3.0, height: 4.0 },
            scale_factor: 2.0,
        }
    }

    #[test]
    fn resolved_maps_to_resolved_event_with_minimal_fields() {
        let target = resolved_target();
        let event = build_event(
            "s1".into(),
            Some(10),
            VisualGuidanceRequestOutcome::Resolved { target: target.clone(), overlay_geometry: overlay_geometry_dto(), overlay_presented: true },
        );

        assert_eq!(event.session_id, "s1");
        assert_eq!(event.observation_request_id, Some(10));
        match &event.outcome {
            VisualGuidanceEventOutcome::Resolved { target: dto, overlay_geometry, overlay_presented } => {
                assert_eq!(dto.vision_request_id, 5);
                assert_eq!(dto.stable_state_id, 6);
                assert_eq!(dto.frame_sequence, 7);
                assert_eq!(dto.confidence, 0.9);
                assert_eq!(dto.bounds, BoundingBoxDto { x: 1.0, y: 2.0, width: 3.0, height: 4.0 });
                assert_eq!(overlay_geometry.display_id, 1);
                assert_eq!(overlay_geometry.scale_factor, 2.0);
                assert!(*overlay_presented);
            }
            other => panic!("expected Resolved, got {other:?}"),
        }

        // Privacy: serialize and confirm no semantic text (role/label) appears anywhere.
        let json = serde_json::to_string(&event).unwrap();
        assert!(!json.contains("Developer Mode"), "resolved event must not leak AX/target text: {json}");
        assert!(!json.contains("AXButton"), "resolved event must not leak the AX role: {json}");
    }

    #[test]
    fn resolved_event_surfaces_overlay_presentation_failure() {
        // Phase 8C fix regression: a resolved target with valid geometry must not silently claim
        // the overlay was shown when the native highlight call actually failed.
        let target = resolved_target();
        let event = build_event(
            "s1".into(),
            Some(10),
            VisualGuidanceRequestOutcome::Resolved { target, overlay_geometry: overlay_geometry_dto(), overlay_presented: false },
        );
        match &event.outcome {
            VisualGuidanceEventOutcome::Resolved { overlay_presented, .. } => assert!(!*overlay_presented, "overlay_presented must reflect a native show failure"),
            other => panic!("expected Resolved, got {other:?}"),
        }
    }

    #[test]
    fn no_match_maps_to_no_match_event() {
        let event = build_event("s1".into(), Some(11), VisualGuidanceRequestOutcome::NoMatch { best_confidence: Some(0.2) });
        assert_eq!(event.outcome, VisualGuidanceEventOutcome::NoMatch { best_confidence: Some(0.2) });
    }

    #[test]
    fn ambiguous_maps_to_ambiguous_event() {
        let event =
            build_event("s1".into(), Some(12), VisualGuidanceRequestOutcome::Ambiguous { best_confidence: 0.5, second_confidence: 0.48 });
        assert_eq!(event.outcome, VisualGuidanceEventOutcome::Ambiguous { best_confidence: 0.5, second_confidence: 0.48 });
    }

    #[test]
    fn every_live_share_error_variant_maps_to_a_coarse_kind() {
        let cases: Vec<(LiveShareError, VisualGuidanceErrorKind)> = vec![
            (LiveShareError::InvalidConfig("x".into()), VisualGuidanceErrorKind::InvalidConfig),
            (LiveShareError::SessionNotActive("x".into()), VisualGuidanceErrorKind::SessionNotActive),
            (LiveShareError::ObservationSuperseded { request_id: 1 }, VisualGuidanceErrorKind::ObservationSuperseded),
            (LiveShareError::StableScreenTimeout, VisualGuidanceErrorKind::StableScreenTimeout),
            (LiveShareError::StableScreenClosed, VisualGuidanceErrorKind::StableScreenClosed),
            (LiveShareError::AxSnapshot("native detail".into()), VisualGuidanceErrorKind::AxSnapshotFailed),
            (
                LiveShareError::TargetResolution(TargetResolverError::NoMatch { best_confidence: None }),
                VisualGuidanceErrorKind::TargetResolutionFailed,
            ),
            (
                LiveShareError::ScreenStateChanged { expected_stable_state_id: 1, actual_stable_state_id: 2 },
                VisualGuidanceErrorKind::ScreenStateChanged,
            ),
            (LiveShareError::ObservationIdExhausted, VisualGuidanceErrorKind::ObservationIdExhausted),
        ];
        for (err, expected_kind) in cases {
            let event = build_event("s1".into(), None, VisualGuidanceRequestOutcome::LiveShareError(err));
            assert_eq!(event.outcome, VisualGuidanceEventOutcome::Error { kind: expected_kind });
        }
    }

    #[test]
    fn error_event_never_contains_native_error_text() {
        let err = LiveShareError::AxSnapshot("Window \"Secret Document.docx\" not found".into());
        let event = build_event("s1".into(), None, VisualGuidanceRequestOutcome::LiveShareError(err));
        let json = serde_json::to_string(&event).unwrap();
        assert!(!json.contains("Secret Document"), "error events must never leak native error text: {json}");
    }

    #[test]
    fn adapter_level_outcomes_map_to_their_own_kinds() {
        assert_eq!(
            build_event("s".into(), None, VisualGuidanceRequestOutcome::NoCaptureSource).outcome,
            VisualGuidanceEventOutcome::Error { kind: VisualGuidanceErrorKind::NoCaptureSource }
        );
        assert_eq!(
            build_event("s".into(), None, VisualGuidanceRequestOutcome::CaptureSourceChanged).outcome,
            VisualGuidanceEventOutcome::Error { kind: VisualGuidanceErrorKind::CaptureSourceChanged }
        );
        assert_eq!(
            build_event("s".into(), None, VisualGuidanceRequestOutcome::VisionUnavailable).outcome,
            VisualGuidanceEventOutcome::Error { kind: VisualGuidanceErrorKind::VisionUnavailable }
        );
    }

    #[test]
    fn event_serializes_with_snake_case_discriminated_tag() {
        let event = build_event("s1".into(), Some(3), VisualGuidanceRequestOutcome::NoMatch { best_confidence: None });
        let json = serde_json::to_value(&event).unwrap();
        assert_eq!(json["outcome"]["type"], "no_match");
        assert_eq!(json["session_id"], "s1");
        assert_eq!(json["observation_request_id"], 3);
    }

    #[test]
    fn geometry_failed_maps_to_geometry_failed_kind() {
        let event = build_event("s".into(), None, VisualGuidanceRequestOutcome::GeometryFailed);
        assert_eq!(event.outcome, VisualGuidanceEventOutcome::Error { kind: VisualGuidanceErrorKind::GeometryFailed });
    }
}

/// Full-chain / race tests, driven through `perform_visual_guidance_request` (the AppHandle-free
/// core of `request_visual_guidance`) against a real `AppLiveShareRuntime` built from real
/// `guidance::GuidanceRegistry`, `capture::CaptureManager`, `screen_state::ScreenStateDetector`,
/// `live_share::CaptureSourceCoordinator`, `vision::VisionPipeline`, and
/// `target_resolver::TargetResolver` — with only the capture backend, frontmost-app tracker,
/// capture-source resolver, vision provider, and AX snapshot provider faked (Phase 7 spec §67/§83).
#[cfg(test)]
pub(crate) mod full_chain_tests {
    use super::*;
    use crate::capture::{CaptureBackend, CaptureConfig, CaptureError, CaptureManager, CaptureSource, PixelFormat, RawFrame};
    use crate::guidance::GuidanceRegistry;
    use crate::live_share::{
        AxSnapshotError, AxSnapshotProvider, CaptureSourceCoordinator, CaptureSourceIdentity, CaptureSourceResolutionError, CaptureSourceResolver,
        FrontmostAppTracker, FrontmostApplication, LiveShareOrchestrator, LiveShareOrchestratorConfig, NativeCaptureWindowLister, ResolvedCaptureSource,
        VisualGuidanceCapability,
    };
    use crate::overlay::{NativeHighlightRequest, NativeOverlayBackend, NativeOverlayError, OverlayConfig};
    use crate::platform::{BoundingBox, UiNode};
    use crate::screen_state::{ScreenStateConfig, ScreenStateDetector};
    use crate::target_resolver::TargetResolver;
    use crate::vision::{VisionAnalysis, VisionError, VisionImageConfig, VisionObservation, VisionPipeline, VisionProvider, VisionProviderRequest};

    use std::future::Future;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;
    use tokio::sync::watch;
    use tokio::sync::Barrier;
    use tokio::sync::Mutex as AsyncMutex;

    // ---- recording overlay backend: these tests exercise orchestration/adapter correctness,
    // not overlay rendering itself (that is `overlay::manager`'s own, separately exhaustive test
    // suite) — a real Resolved outcome must still call through `OverlayManager::show`/`hide`
    // without erroring, and these tests need to observe exactly when/how many times that
    // happens, so an always-succeeding fake that also records its calls stands in for the native
    // backend. ----

    #[derive(Debug, Clone, PartialEq)]
    enum OverlayOp {
        Show(u64),
        Hide(u64),
    }

    struct RecordingOverlayBackend {
        show_count: AtomicU64,
        hide_count: AtomicU64,
        ops: AsyncMutex<Vec<OverlayOp>>,
        /// Phase 8C fix regression: when set, `show_highlight` still records the attempt (the
        /// native call genuinely happens, exactly as it would for a real `DisplayUnavailable`/
        /// `WindowCreationFailed`/main-thread-dispatch failure) but returns `Err` instead of `Ok`
        /// — simulating a native highlight failure so tests can assert on how the adapter layer
        /// (`perform_visual_guidance_request`) reports it, without needing a live AppKit failure.
        fail_show: std::sync::atomic::AtomicBool,
    }
    impl RecordingOverlayBackend {
        fn new() -> Arc<Self> {
            Arc::new(Self { show_count: AtomicU64::new(0), hide_count: AtomicU64::new(0), ops: AsyncMutex::new(Vec::new()), fail_show: std::sync::atomic::AtomicBool::new(false) })
        }
        pub(crate) fn new_failing() -> Arc<Self> {
            Arc::new(Self {
                show_count: AtomicU64::new(0),
                hide_count: AtomicU64::new(0),
                ops: AsyncMutex::new(Vec::new()),
                fail_show: std::sync::atomic::AtomicBool::new(true),
            })
        }
        fn show_count(&self) -> u64 {
            self.show_count.load(Ordering::SeqCst)
        }
        fn hide_count(&self) -> u64 {
            self.hide_count.load(Ordering::SeqCst)
        }
        async fn ops(&self) -> Vec<OverlayOp> {
            self.ops.lock().await.clone()
        }
    }
    impl NativeOverlayBackend for RecordingOverlayBackend {
        fn show_highlight(&self, request: NativeHighlightRequest) -> Pin<Box<dyn Future<Output = Result<(), NativeOverlayError>> + Send + '_>> {
            Box::pin(async move {
                self.show_count.fetch_add(1, Ordering::SeqCst);
                self.ops.lock().await.push(OverlayOp::Show(request.highlight_generation));
                if self.fail_show.load(Ordering::SeqCst) {
                    return Err(NativeOverlayError::WindowCreationFailed);
                }
                Ok(())
            })
        }
        fn hide(&self, generation: u64) -> Pin<Box<dyn Future<Output = Result<(), NativeOverlayError>> + Send + '_>> {
            Box::pin(async move {
                self.hide_count.fetch_add(1, Ordering::SeqCst);
                self.ops.lock().await.push(OverlayOp::Hide(generation));
                Ok(())
            })
        }
    }

    fn test_overlay() -> Arc<OverlayManager> {
        test_overlay_recording().0
    }

    /// Same as `test_overlay`, but also returns the backend so a test can assert on exactly what
    /// was shown/hidden. Uses a long `visible_duration`/no pulse so a test's own assertions run
    /// well before any bounded auto-hide could fire and confuse the recorded op sequence.
    fn test_overlay_recording() -> (Arc<OverlayManager>, Arc<RecordingOverlayBackend>) {
        let backend = RecordingOverlayBackend::new();
        let config = OverlayConfig::new(6.0, 10.0, 3.0, Duration::from_secs(30), Duration::from_millis(1), 0, Duration::from_millis(1)).unwrap();
        (Arc::new(OverlayManager::new(backend.clone(), config)), backend)
    }

    /// Same as `test_overlay_recording`, but the backend's native `show_highlight` always fails —
    /// simulating the Phase 8C audit's proven failure mode (a native `DisplayUnavailable`/
    /// `WindowCreationFailed`/main-thread-dispatch error) without needing a live AppKit failure.
    fn test_overlay_recording_failing() -> (Arc<OverlayManager>, Arc<RecordingOverlayBackend>) {
        let backend = RecordingOverlayBackend::new_failing();
        let config = OverlayConfig::new(6.0, 10.0, 3.0, Duration::from_secs(30), Duration::from_millis(1), 0, Duration::from_millis(1)).unwrap();
        (Arc::new(OverlayManager::new(backend.clone(), config)), backend)
    }

    pub(crate) struct FakeTracker {
        tx: watch::Sender<Option<FrontmostApplication>>,
        rx: watch::Receiver<Option<FrontmostApplication>>,
    }
    impl FakeTracker {
        pub(crate) fn new() -> Arc<Self> {
            let (tx, rx) = watch::channel(None);
            Arc::new(Self { tx, rx })
        }
        pub(crate) fn publish(&self, pid: i32) {
            self.tx.send(Some(FrontmostApplication { process_id: pid, bundle_identifier: None, localized_name: None })).unwrap();
        }
    }
    impl FrontmostAppTracker for FakeTracker {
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

    struct FakeResolver;
    impl CaptureSourceResolver for FakeResolver {
        fn resolve(&self, app: &FrontmostApplication) -> Result<Option<ResolvedCaptureSource>, CaptureSourceResolutionError> {
            let pid = app.process_id as u32;
            Ok(Some(ResolvedCaptureSource {
                identity: CaptureSourceIdentity::Window { process_id: pid, window_id: pid },
                source: CaptureSource::Window { window_id: pid, pid, title: "t".into() },
            }))
        }
    }

    struct FakeCaptureBackend;
    impl CaptureBackend for FakeCaptureBackend {
        fn capture(&self, _source: &CaptureSource) -> Result<RawFrame, CaptureError> {
            Ok(RawFrame { width: 4, height: 4, bytes_per_row: 16, pixel_format: PixelFormat::Rgba8, data: vec![9u8; 64] })
        }
    }


    pub(crate) struct FakeAxProvider {
        nodes: Vec<UiNode>,
        call_count: AtomicU64,
        barrier: Option<Arc<Barrier>>,
        started: Option<Arc<tokio::sync::Notify>>,
    }
    impl FakeAxProvider {
        pub(crate) fn new(nodes: Vec<UiNode>) -> Arc<Self> {
            Arc::new(Self { nodes, call_count: AtomicU64::new(0), barrier: None, started: None })
        }
        pub(crate) fn call_count(&self) -> u64 {
            self.call_count.load(Ordering::SeqCst)
        }
    }
    impl AxSnapshotProvider for FakeAxProvider {
        fn read_snapshot(&self) -> Result<Vec<UiNode>, AxSnapshotError> {
            self.call_count.fetch_add(1, Ordering::SeqCst);
            if let Some(started) = &self.started {
                started.notify_waiters();
            }
            if let Some(barrier) = &self.barrier {
                // read_snapshot is sync and runs inside spawn_blocking, so a blocking wait here
                // is safe and matches how the real native AX call would block.
                tauri::async_runtime::block_on(barrier.wait());
            }
            Ok(self.nodes.clone())
        }
    }

    pub(crate) struct FakeVisionProvider {
        call_count: AtomicU64,
        delay: Duration,
        barrier: Option<Arc<Barrier>>,
        fail: bool,
    }
    impl FakeVisionProvider {
        pub(crate) fn new() -> Arc<Self> {
            Arc::new(Self { call_count: AtomicU64::new(0), delay: Duration::ZERO, barrier: None, fail: false })
        }
        pub(crate) fn new_failing() -> Arc<Self> {
            Arc::new(Self { call_count: AtomicU64::new(0), delay: Duration::ZERO, barrier: None, fail: true })
        }
        pub(crate) fn with_delay(delay: Duration) -> Arc<Self> {
            Arc::new(Self { call_count: AtomicU64::new(0), delay, barrier: None, fail: false })
        }
        pub(crate) fn with_barrier(barrier: Arc<Barrier>) -> Arc<Self> {
            Arc::new(Self { call_count: AtomicU64::new(0), delay: Duration::ZERO, barrier: Some(barrier), fail: false })
        }
        pub(crate) fn call_count(&self) -> u64 {
            self.call_count.load(Ordering::SeqCst)
        }
    }
    impl VisionProvider for FakeVisionProvider {
        fn analyze(&self, request: VisionProviderRequest) -> Pin<Box<dyn Future<Output = Result<VisionAnalysis, VisionError>> + Send + '_>> {
            Box::pin(async move {
                self.call_count.fetch_add(1, Ordering::SeqCst);
                if let Some(barrier) = &self.barrier {
                    barrier.wait().await;
                }
                if !self.delay.is_zero() {
                    tokio::time::sleep(self.delay).await;
                }
                if self.fail {
                    return Err(VisionError::Provider("simulated vision failure".into()));
                }
                Ok(VisionAnalysis {
                    request_id: request.request_id,
                    stable_state_id: request.stable_state_id,
                    frame_sequence: request.frame_sequence,
                    summary: "a fake summary".into(),
                    observations: vec![VisionObservation { description: "a fake observation".into() }],
                })
            })
        }
    }

    struct FakeDisplayTopologyProvider {
        call_count: AtomicU64,
    }
    impl FakeDisplayTopologyProvider {
        fn new() -> Arc<Self> {
            Arc::new(Self { call_count: AtomicU64::new(0) })
        }
        fn call_count(&self) -> u64 {
            self.call_count.load(Ordering::SeqCst)
        }
    }
    impl crate::coordinate_mapping::DisplayTopologyProvider for FakeDisplayTopologyProvider {
        fn snapshot(&self) -> Result<crate::coordinate_mapping::DisplayTopology, crate::coordinate_mapping::DisplayTopologyError> {
            self.call_count.fetch_add(1, Ordering::SeqCst);
            Ok(crate::coordinate_mapping::DisplayTopology {
                displays: vec![crate::coordinate_mapping::DisplaySnapshot::new(
                    1,
                    crate::coordinate_mapping::DisplayGlobalRect::new(0.0, 0.0, 1920.0, 1080.0).unwrap(),
                    2.0,
                    true,
                )
                .unwrap()],
            })
        }
    }

    fn fake_coordinate_mapper() -> Arc<CoordinateMapper> {
        Arc::new(CoordinateMapper::new(FakeDisplayTopologyProvider::new()))
    }

    pub(crate) fn developer_mode_nodes() -> Vec<UiNode> {
        vec![UiNode {
            role: "AXRow".into(),
            title: "Developer Mode".into(),
            value: String::new(),
            desc: String::new(),
            enabled: true,
            bounds: BoundingBox::new(10.0, 20.0, 300.0, 40.0),
        }]
    }

    fn fast_screen_state_config() -> ScreenStateConfig {
        ScreenStateConfig::new(4, 4, 0.05, 0.02, Duration::from_millis(10)).unwrap()
    }

    pub(crate) struct Harness {
        pub(crate) runtime: Arc<AppLiveShareRuntime>,
        pub(crate) coordinate_mapper: Arc<CoordinateMapper>,
        pub(crate) overlay: Arc<OverlayManager>,
        pub(crate) registry: Arc<GuidanceRegistry>,
        pub(crate) tracker: Arc<FakeTracker>,
    }

    pub(crate) fn build_harness(vision_provider: Arc<FakeVisionProvider>, ax: Arc<FakeAxProvider>) -> Harness {
        build_harness_with_config(vision_provider, ax, LiveShareOrchestratorConfig::new(Duration::from_secs(5), Duration::from_secs(5)).unwrap())
    }

    fn build_harness_with_config(vision_provider: Arc<FakeVisionProvider>, ax: Arc<FakeAxProvider>, orchestrator_config: LiveShareOrchestratorConfig) -> Harness {
        let tracker = FakeTracker::new();
        let resolver = Arc::new(FakeResolver);
        let capture = Arc::new(CaptureManager::new(Arc::new(FakeCaptureBackend)));
        let screen_state = Arc::new(ScreenStateDetector::new());
        let coordinator = Arc::new(CaptureSourceCoordinator::new(
            tracker.clone(),
            resolver,
            capture.clone(),
            screen_state.clone(),
            CaptureConfig::new(Duration::from_millis(100)).unwrap(),
            fast_screen_state_config(),
                    Arc::new(NativeCaptureWindowLister),
        ));
        let registry = Arc::new(GuidanceRegistry::new());

        let vision_pipeline = Arc::new(VisionPipeline::new(vision_provider.clone(), VisionImageConfig::default()));
        let orchestrator = Arc::new(LiveShareOrchestrator::new(
            orchestrator_config,
            registry.clone(),
            screen_state.clone(),
            vision_pipeline,
            ax.clone() as Arc<dyn AxSnapshotProvider>,
            TargetResolver::new(Default::default()),
        ));

        let runtime =
            Arc::new(AppLiveShareRuntime::new(capture, screen_state, coordinator, registry.clone(), VisualGuidanceCapability::pre_resolved(Some(orchestrator))));
        let _ = (ax, vision_provider); // already captured by clone() into the pipeline/orchestrator above
        Harness { runtime, coordinate_mapper: fake_coordinate_mapper(), overlay: test_overlay(), registry, tracker }
    }

    /// Phase 8C.6: builds a runtime wired with `VisualGuidanceCapability::dual_pre_resolved`, so
    /// Local and Enhanced resolve to two genuinely *distinct* `LiveShareOrchestrator` instances,
    /// each backed by its own distinct `FakeVisionProvider` — the only way to prove a mid-session
    /// routing switch actually reaches a different provider. `build_harness`'s single-orchestrator
    /// `pre_resolved` construction can't distinguish this, since it returns the identical instance
    /// for both `resolve()` and `resolve_enhanced()`. Both orchestrators share the exact same
    /// `GuidanceRegistry`/`ScreenStateDetector`/capture chain — exactly as the real
    /// `VisualGuidanceCapability::lazy_ollama` + `resolve_enhanced` do.
    pub(crate) fn build_dual_harness(local_vision: Arc<FakeVisionProvider>, enhanced_vision: Arc<FakeVisionProvider>, ax: Arc<FakeAxProvider>) -> Harness {
        let tracker = FakeTracker::new();
        let resolver = Arc::new(FakeResolver);
        let capture = Arc::new(CaptureManager::new(Arc::new(FakeCaptureBackend)));
        let screen_state = Arc::new(ScreenStateDetector::new());
        let coordinator = Arc::new(CaptureSourceCoordinator::new(
            tracker.clone(),
            resolver,
            capture.clone(),
            screen_state.clone(),
            CaptureConfig::new(Duration::from_millis(100)).unwrap(),
            fast_screen_state_config(),
                    Arc::new(NativeCaptureWindowLister),
        ));
        let registry = Arc::new(GuidanceRegistry::new());
        let config = LiveShareOrchestratorConfig::new(Duration::from_secs(5), Duration::from_secs(5)).unwrap();

        let local_pipeline = Arc::new(VisionPipeline::new(local_vision, VisionImageConfig::default()));
        let local_orchestrator = Arc::new(LiveShareOrchestrator::new(
            config,
            registry.clone(),
            screen_state.clone(),
            local_pipeline,
            ax.clone() as Arc<dyn AxSnapshotProvider>,
            TargetResolver::new(Default::default()),
        ));

        let enhanced_pipeline = Arc::new(VisionPipeline::new(enhanced_vision, VisionImageConfig::default()));
        let enhanced_orchestrator = Arc::new(LiveShareOrchestrator::new(
            config,
            registry.clone(),
            screen_state.clone(),
            enhanced_pipeline,
            ax as Arc<dyn AxSnapshotProvider>,
            TargetResolver::new(Default::default()),
        ));

        let runtime = Arc::new(AppLiveShareRuntime::new(
            capture,
            screen_state,
            coordinator,
            registry.clone(),
            VisualGuidanceCapability::dual_pre_resolved(Some(local_orchestrator), Some(enhanced_orchestrator)),
        ));
        Harness { runtime, coordinate_mapper: fake_coordinate_mapper(), overlay: test_overlay(), registry, tracker }
    }

    pub(crate) async fn active_session(registry: &GuidanceRegistry, session_id: &str) {
        registry
            .replace(session_id.to_string(), |session| {
                tauri::async_runtime::spawn(async move {
                    while !session.stop_flag.load(Ordering::SeqCst) {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                })
            })
            .await;
    }

    pub(crate) async fn wait_until<F: Fn() -> bool>(cond: F) {
        for _ in 0..300 {
            if cond() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("condition did not become true within the test timeout");
    }

    // ==== Mandatory: low system pressure ====

    #[tokio::test]
    async fn five_activations_and_five_stable_states_cause_zero_vision_ax_or_resolver_calls_then_exactly_one_each() {
        let ax = FakeAxProvider::new(developer_mode_nodes());
        let vision = FakeVisionProvider::new();
        let h = build_harness(vision.clone(), ax.clone());
        active_session(&h.registry, "s1").await;
        h.runtime.start().await;

        for pid in [10, 11, 12, 13, 14] {
            h.tracker.publish(pid);
            wait_until(|| h.runtime.current_generation() >= 1).await;
            // Let each source settle to at least one stable state before moving on.
            tokio::time::sleep(Duration::from_millis(40)).await;
        }

        assert_eq!(vision.call_count(), 0, "five app activations + stable states must cause zero vision calls");
        assert_eq!(ax.call_count(), 0, "five app activations + stable states must cause zero AX reads");

        let event = perform_visual_guidance_request(h.runtime.clone(), h.coordinate_mapper.clone(), h.overlay.clone(), "s1".into(), "Developer Mode".into(), VisionRouting::Local).await;
        assert!(matches!(event.outcome, VisualGuidanceEventOutcome::Resolved { .. }), "{event:?}");
        assert_eq!(vision.call_count(), 1, "exactly one vision call after one explicit request");
        assert_eq!(ax.call_count(), 1, "exactly one AX read after one explicit request");
    }

    // ==== Mandatory: stable-state ID collision across source restart cannot be silently accepted ====

    #[tokio::test]
    async fn colliding_stable_state_ids_across_a_source_switch_cannot_combine_vision_a_with_ax_b() {
        let barrier = Arc::new(Barrier::new(2));
        let vision = FakeVisionProvider::with_barrier(barrier.clone());
        let ax = FakeAxProvider::new(developer_mode_nodes());
        let h = build_harness(vision.clone(), ax.clone());
        active_session(&h.registry, "s1").await;
        h.runtime.start().await;

        h.tracker.publish(10);
        wait_until(|| h.runtime.current_generation() == 1).await;
        wait_until(|| h.runtime.status() == SourceTrackingStatus::Observing).await;

        let runtime = h.runtime.clone();
        let coordinate_mapper = h.coordinate_mapper.clone();
        let overlay = h.overlay.clone();
        let handle = tokio::spawn(async move { perform_visual_guidance_request(runtime, coordinate_mapper, overlay, "s1".into(), "Developer Mode".into(), VisionRouting::Local).await });

        // Wait until vision is actually blocked in the barrier, proving analysis against Source
        // A's stable state has genuinely started.
        wait_until(|| vision.call_count() >= 1).await;

        // Switch to a brand-new source — its fresh ScreenStateDetector's state_id sequence
        // restarts at 1 (see capture_source::tests for the direct proof), which is guaranteed to
        // collide with Source A's own state_id=1. If the generation guard were absent, this
        // numeric collision alone could let Source B's AX snapshot be combined with Source A's
        // vision result.
        h.tracker.publish(20);
        wait_until(|| h.runtime.current_generation() == 2).await;

        // Release vision — it returns successfully (correlated to Source A's stable state), but
        // the generation has already changed underneath the in-flight request.
        barrier.wait().await;

        let event = handle.await.unwrap();
        assert_eq!(
            event.outcome,
            VisualGuidanceEventOutcome::Error { kind: VisualGuidanceErrorKind::CaptureSourceChanged },
            "a colliding stable_state_id across sources must never be accepted merely because the numbers match: {event:?}"
        );
    }

    // ==== Mandatory: source change during vision ====

    #[tokio::test]
    async fn source_change_during_vision_suppresses_the_stale_outcome() {
        // A barrier (not a timed delay) makes this deterministic — the source switch below
        // involves real `CaptureManager`/`ScreenStateDetector` stop/start round trips, whose
        // worst-case latency is bounded by `CaptureConfig`'s interval, so a fixed sleep here
        // would either race or need an arbitrarily generous margin. The barrier instead keeps
        // vision blocked until the test has *proven* the switch completed (generation == 2).
        let barrier = Arc::new(Barrier::new(2));
        let vision = FakeVisionProvider::with_barrier(barrier.clone());
        let ax = FakeAxProvider::new(developer_mode_nodes());
        let h = build_harness(vision.clone(), ax.clone());
        active_session(&h.registry, "s1").await;
        h.runtime.start().await;
        h.tracker.publish(10);
        wait_until(|| h.runtime.status() == SourceTrackingStatus::Observing).await;

        let runtime = h.runtime.clone();
        let coordinate_mapper = h.coordinate_mapper.clone();
        let overlay = h.overlay.clone();
        let handle = tokio::spawn(async move { perform_visual_guidance_request(runtime, coordinate_mapper, overlay, "s1".into(), "Developer Mode".into(), VisionRouting::Local).await });

        wait_until(|| vision.call_count() >= 1).await; // vision is now blocked in the barrier
        h.tracker.publish(20); // source change while vision is still in flight
        wait_until(|| h.runtime.current_generation() == 2).await;
        barrier.wait().await; // release vision only once the switch has genuinely completed

        let event = handle.await.unwrap();
        // The adapter's generation guard is a *correctness* backstop, not a work-avoidance
        // optimization: it guarantees the wrong outcome can never be *published* (this is what
        // matters — see the Phase 7 report §22/§59 for why), but it cannot retroactively stop
        // Phase 6's own internal pipeline from finishing AX/resolution once vision has already
        // returned, because Phase 6's own `check_no_drift` only flags drift when
        // `screen_state.latest_stable_state()` is `Some` *and* its `state_id` actually differs —
        // a freshly-restarted (not yet re-settled) detector legitimately still returns `None` or
        // even a coincidentally-identical `state_id` right after a switch (this is exactly the
        // collision `colliding_stable_state_ids_across_a_source_switch_cannot_combine_vision_a_with_ax_b`
        // test above proves at the *outcome* level). Whether AX gets read in that narrow window
        // is therefore not asserted here — the one guarantee this test exists to prove is that
        // the outcome is never wrongly reported as Resolved/NoMatch/Ambiguous.
        assert_eq!(event.outcome, VisualGuidanceEventOutcome::Error { kind: VisualGuidanceErrorKind::CaptureSourceChanged }, "{event:?}");
    }

    // ==== Mandatory: source change during AX ====

    #[tokio::test]
    async fn source_change_during_ax_read_suppresses_the_stale_outcome() {
        let vision = FakeVisionProvider::new();
        let started = Arc::new(tokio::sync::Notify::new());
        let barrier = Arc::new(Barrier::new(2));
        let ax = Arc::new(FakeAxProvider {
            nodes: developer_mode_nodes(),
            call_count: AtomicU64::new(0),
            barrier: Some(barrier.clone()),
            started: Some(started.clone()),
        });
        let h = build_harness(vision.clone(), ax.clone());
        active_session(&h.registry, "s1").await;
        h.runtime.start().await;
        h.tracker.publish(10);
        wait_until(|| h.runtime.status() == SourceTrackingStatus::Observing).await;

        let runtime = h.runtime.clone();
        let coordinate_mapper = h.coordinate_mapper.clone();
        let overlay = h.overlay.clone();
        let handle = tokio::spawn(async move { perform_visual_guidance_request(runtime, coordinate_mapper, overlay, "s1".into(), "Developer Mode".into(), VisionRouting::Local).await });

        started.notified().await; // AX read has started and is now blocked in the barrier
        h.tracker.publish(20);
        wait_until(|| h.runtime.current_generation() == 2).await;
        barrier.wait().await; // release the AX read

        let event = handle.await.unwrap();
        assert_eq!(event.outcome, VisualGuidanceEventOutcome::Error { kind: VisualGuidanceErrorKind::CaptureSourceChanged }, "{event:?}");
    }

    // ==== Mandatory: guidance-stop race ====

    #[tokio::test]
    async fn stopping_the_guidance_session_during_vision_suppresses_the_outcome_and_never_affects_a_new_session() {
        let vision = FakeVisionProvider::with_delay(Duration::from_millis(80));
        let ax = FakeAxProvider::new(developer_mode_nodes());
        let h = build_harness(vision.clone(), ax.clone());
        active_session(&h.registry, "session-A").await;
        h.runtime.start().await;
        h.tracker.publish(10);
        wait_until(|| h.runtime.status() == SourceTrackingStatus::Observing).await;

        let orchestrator = h.runtime.peek_visual_guidance().into_iter().next().unwrap();
        let runtime = h.runtime.clone();
        let coordinate_mapper = h.coordinate_mapper.clone();
        let overlay = h.overlay.clone();
        let handle =
            tokio::spawn(async move { perform_visual_guidance_request(runtime, coordinate_mapper, overlay, "session-A".into(), "Developer Mode".into(), VisionRouting::Local).await });

        wait_until(|| vision.call_count() >= 1).await;

        // Mirrors commands::guidance::stop_guidance's exact ordering: capture the session id,
        // cancel the live-share observation, then stop the registry.
        let session_id = h.registry.current().await.map(|s| s.session_id.clone());
        assert_eq!(session_id.as_deref(), Some("session-A"));
        orchestrator.cancel_session(session_id.as_deref().unwrap()).await;
        h.registry.stop().await;

        let event = handle.await.unwrap();
        assert!(matches!(event.outcome, VisualGuidanceEventOutcome::Error { .. }), "session-A's observation must never resolve: {event:?}");

        // A brand-new session must be entirely unaffected by session-A's cancellation.
        active_session(&h.registry, "session-B").await;
        let event_b = perform_visual_guidance_request(h.runtime.clone(), h.coordinate_mapper.clone(), h.overlay.clone(), "session-B".into(), "Developer Mode".into(), VisionRouting::Local).await;
        assert!(matches!(event_b.outcome, VisualGuidanceEventOutcome::Resolved { .. }), "{event_b:?}");
    }

    // ==== Full event correlation ====

    #[tokio::test]
    async fn full_chain_event_preserves_every_correlation_id_and_no_semantic_content() {
        let vision = FakeVisionProvider::new();
        let ax = FakeAxProvider::new(developer_mode_nodes());
        let h = build_harness(vision.clone(), ax.clone());
        active_session(&h.registry, "session-abc").await;
        h.runtime.start().await;
        h.tracker.publish(10);
        wait_until(|| h.runtime.status() == SourceTrackingStatus::Observing).await;

        let event = perform_visual_guidance_request(h.runtime.clone(), h.coordinate_mapper.clone(), h.overlay.clone(), "session-abc".into(), "Developer Mode".into(), VisionRouting::Local).await;
        assert_eq!(event.session_id, "session-abc");
        assert!(event.observation_request_id.is_some());

        match &event.outcome {
            VisualGuidanceEventOutcome::Resolved { target, overlay_geometry, overlay_presented } => {
                assert!(target.vision_request_id > 0);
                assert!(target.stable_state_id > 0);
                assert!(target.frame_sequence > 0);
                assert_eq!(target.bounds, BoundingBoxDto { x: 10.0, y: 20.0, width: 300.0, height: 40.0 });
                assert!(target.confidence > 0.0);
                // Fake topology places display 1 at (0,0,1920,1080) scale 2.0 — the target is
                // fully inside it with no clipping, so local bounds equal global bounds exactly.
                assert_eq!(overlay_geometry.display_id, 1);
                assert_eq!(overlay_geometry.scale_factor, 2.0);
                assert_eq!(overlay_geometry.target_local_bounds, BoundingBoxDto { x: 10.0, y: 20.0, width: 300.0, height: 40.0 });
                assert!(*overlay_presented, "the always-succeeding RecordingOverlayBackend must report overlay_presented=true");
            }
            other => panic!("expected Resolved, got {other:?}"),
        }

        let json = serde_json::to_string(&event).unwrap();
        assert!(!json.contains("Developer Mode"), "no semantic AX/target text may appear in the event: {json}");
        assert!(!json.contains("fake summary") && !json.contains("fake observation"), "no vision summary/observations may appear: {json}");
    }

    // ==== Phase 8C fix: overlay presentation failure must be surfaced, not swallowed ====

    /// Regression test for the Phase 8C audit: a target can resolve correctly (valid geometry,
    /// confidence, bounds) while the native highlight still fails to appear on screen (a real
    /// `DisplayUnavailable`/`WindowCreationFailed`/main-thread-dispatch failure). Before the fix,
    /// `perform_visual_guidance_request` always reported `Resolved` regardless of whether
    /// `OverlayManager::show` succeeded — the failure was only visible via `eprintln!` to stderr,
    /// never in the emitted event. This proves the outcome now still correctly reports
    /// `Resolved` (target resolution genuinely did succeed) but with `overlay_presented: false`,
    /// using a `RecordingOverlayBackend` configured to always fail its native `show_highlight`
    /// call — the *same* full production chain (real orchestrator, real `TargetResolver`, real
    /// `CoordinateMapper`) as every other full-chain test in this module, with only the native
    /// overlay backend faked to fail.
    #[tokio::test]
    async fn resolved_outcome_surfaces_a_native_overlay_presentation_failure() {
        let vision = FakeVisionProvider::new();
        let ax = FakeAxProvider::new(developer_mode_nodes());
        let h = build_harness(vision.clone(), ax.clone());
        active_session(&h.registry, "session-overlay-fail").await;
        h.runtime.start().await;
        h.tracker.publish(10);
        wait_until(|| h.runtime.status() == SourceTrackingStatus::Observing).await;

        let (failing_overlay, backend) = test_overlay_recording_failing();
        let event =
            perform_visual_guidance_request(h.runtime.clone(), h.coordinate_mapper.clone(), failing_overlay, "session-overlay-fail".into(), "Developer Mode".into(), VisionRouting::Local)
                .await;

        assert_eq!(backend.show_count(), 1, "the native show call must still have been attempted exactly once");
        match &event.outcome {
            VisualGuidanceEventOutcome::Resolved { target, overlay_presented, .. } => {
                assert!(target.confidence > 0.0, "target resolution itself genuinely succeeded and must still be reported");
                assert!(!*overlay_presented, "a native show failure must be surfaced as overlay_presented=false, never silently reported as if shown");
            }
            other => panic!("expected Resolved (target resolution succeeded even though the overlay failed to show), got {other:?}"),
        }
    }

    // ==== Phase 8C.2: explicit Local/Enhanced vision routing ====

    /// `VisionRouting::Enhanced { api_key: Some(_) }` must actually reach the orchestrator
    /// resolution path (`AppLiveShareRuntime::resolve_visual_guidance_enhanced`), not be silently
    /// dropped or treated as unavailable. `build_harness` wires a `pre_resolved` capability (the
    /// same fixed test orchestrator regardless of which resolution method is called — mode is a
    /// routing concern the orchestrator itself is oblivious to), so this proves the *routing
    /// plumbing* — that Enhanced-with-a-key takes the Enhanced code path and it works — without
    /// requiring a real OpenAI network call.
    #[tokio::test]
    async fn enhanced_routing_with_a_stored_key_resolves_successfully() {
        let vision = FakeVisionProvider::new();
        let ax = FakeAxProvider::new(developer_mode_nodes());
        let h = build_harness(vision.clone(), ax.clone());
        active_session(&h.registry, "session-enhanced").await;
        h.runtime.start().await;
        h.tracker.publish(10);
        wait_until(|| h.runtime.status() == SourceTrackingStatus::Observing).await;

        let event = perform_visual_guidance_request(
            h.runtime.clone(),
            h.coordinate_mapper.clone(),
            h.overlay.clone(),
            "session-enhanced".into(),
            "Developer Mode".into(),
            VisionRouting::Enhanced { api_key: Some("sk-test-key".into()) },
        )
        .await;

        assert!(matches!(event.outcome, VisualGuidanceEventOutcome::Resolved { .. }), "{event:?}");
        assert_eq!(vision.call_count(), 1, "Enhanced routing must still call vision exactly once, same as Local");
    }

    /// The Phase 8C.2 audit decision: Enhanced selected but no key stored must fail explicitly
    /// and immediately — never silently fall back to Local, and never even attempt vision/AX/
    /// resolution (there is nothing to observe if capability is known upfront to be unusable).
    #[tokio::test]
    async fn enhanced_routing_without_a_stored_key_fails_explicitly_before_touching_the_orchestrator() {
        let vision = FakeVisionProvider::new();
        let ax = FakeAxProvider::new(developer_mode_nodes());
        let h = build_harness(vision.clone(), ax.clone());
        active_session(&h.registry, "session-no-key").await;
        h.runtime.start().await;
        h.tracker.publish(10);
        wait_until(|| h.runtime.status() == SourceTrackingStatus::Observing).await;

        let event = perform_visual_guidance_request(
            h.runtime.clone(),
            h.coordinate_mapper.clone(),
            h.overlay.clone(),
            "session-no-key".into(),
            "Developer Mode".into(),
            VisionRouting::Enhanced { api_key: None },
        )
        .await;

        assert_eq!(
            event.outcome,
            VisualGuidanceEventOutcome::Error { kind: VisualGuidanceErrorKind::EnhancedVisionKeyMissing },
            "Enhanced with no key must fail with a distinct, actionable error kind, not a generic VisionUnavailable"
        );
        assert_eq!(vision.call_count(), 0, "no vision call may ever happen when Enhanced routing is known upfront to be unusable");
        assert_eq!(ax.call_count(), 0, "no AX read may ever happen either — this must fail before any observation starts");
    }

    // ==== Phase 8C.6: request-scoped routing, in-session switching, cross-provider currency ====

    /// Local → Enhanced → Local, all in one session, with no `GuidanceRegistry::replace`/`stop`,
    /// no `runtime.stop()`/`start()`, and no capture-source/screen-state restart between requests —
    /// proves switching `VisionRouting` genuinely reaches a different, independently-cached
    /// orchestrator/provider each time, that neither cache ever calls the other provider, and that
    /// nothing about session/runtime lifecycle is touched purely because the mode changed. Uses
    /// `build_dual_harness` (two genuinely distinct fake vision providers) because the
    /// single-orchestrator `build_harness` can't distinguish which provider was actually called.
    ///
    /// Between requests, `h.overlay.hide_all()` clears the shown highlight directly (a test
    /// utility action — not something production code does) so `prepare_for_observation()` returns
    /// `None` (nothing to exclude) for the next request, letting it reuse the same still-fresh
    /// stable state immediately. This sidesteps Phase 8B's self-capture-contamination timing
    /// entirely, which is already covered by its own dedicated tests — this test's own concern is
    /// purely whether *routing* survives repeated requests in one session, not stable-state
    /// freshness. The production invariant "the same `OverlayManager` is never recreated because
    /// routing changed" is separately guaranteed by construction: `request_visual_guidance` always
    /// passes the identical `live_share_state.overlay.clone()` regardless of `routing`.
    #[tokio::test]
    async fn local_enhanced_local_switching_works_in_one_session_with_no_restart_of_anything() {
        let local_vision = FakeVisionProvider::new();
        let enhanced_vision = FakeVisionProvider::new();
        let ax = FakeAxProvider::new(developer_mode_nodes());
        let h = build_dual_harness(local_vision.clone(), enhanced_vision.clone(), ax.clone());
        active_session(&h.registry, "session-switch").await;
        h.runtime.start().await;
        h.tracker.publish(10);
        wait_until(|| h.runtime.status() == SourceTrackingStatus::Observing).await;

        // Request 1: Local.
        let event1 =
            perform_visual_guidance_request(h.runtime.clone(), h.coordinate_mapper.clone(), h.overlay.clone(), "session-switch".into(), "Developer Mode".into(), VisionRouting::Local)
                .await;
        assert!(matches!(event1.outcome, VisualGuidanceEventOutcome::Resolved { .. }), "{event1:?}");
        assert_eq!(local_vision.call_count(), 1);
        assert_eq!(enhanced_vision.call_count(), 0, "Local must never call the Enhanced/OpenAI provider");

        // Change mode: Enhanced. Same session, same capture source, no restart of anything.
        h.overlay.hide_all().await;
        let event2 = perform_visual_guidance_request(
            h.runtime.clone(),
            h.coordinate_mapper.clone(),
            h.overlay.clone(),
            "session-switch".into(),
            "Developer Mode".into(),
            VisionRouting::Enhanced { api_key: Some("sk-test".into()) },
        )
        .await;
        assert!(matches!(event2.outcome, VisualGuidanceEventOutcome::Resolved { .. }), "{event2:?}");
        assert_eq!(local_vision.call_count(), 1, "Local's total must not change when Enhanced is used");
        assert_eq!(enhanced_vision.call_count(), 1);

        // Change mode: back to Local. Same session, still no restart of anything.
        h.overlay.hide_all().await;
        let event3 =
            perform_visual_guidance_request(h.runtime.clone(), h.coordinate_mapper.clone(), h.overlay.clone(), "session-switch".into(), "Developer Mode".into(), VisionRouting::Local)
                .await;
        assert!(matches!(event3.outcome, VisualGuidanceEventOutcome::Resolved { .. }), "{event3:?}");
        assert_eq!(local_vision.call_count(), 2, "Enhanced must never call the Local/Ollama provider");
        assert_eq!(enhanced_vision.call_count(), 1, "Enhanced's total must not change when Local is used");

        // session_id identity is unchanged across every switch — no GuidanceRegistry::replace/stop
        // occurred (that would clear or change the current session), the capture-source generation
        // never changed (no source switch occurred), and the runtime/capture/screen-state chain was
        // never stopped (status remains Observing throughout).
        assert_eq!(event1.session_id, "session-switch");
        assert_eq!(event2.session_id, "session-switch");
        assert_eq!(event3.session_id, "session-switch");
        assert_eq!(h.registry.current().await.map(|s| s.session_id.clone()), Some("session-switch".to_string()));
        assert_eq!(h.runtime.status(), SourceTrackingStatus::Observing);
        assert_eq!(h.runtime.current_generation(), 1, "no capture-source restart occurred");
    }

    /// Enhanced key removed mid-session: the previously-successful, cached Enhanced orchestrator/
    /// provider must never be reused once the key is gone, and there must be no silent fallback to
    /// Local. In production, `commands::live_share::request_visual_guidance` constructs exactly
    /// this `Enhanced { api_key: None }` once `commands::settings::load_openai_api_key()` returns
    /// `None` after the Keychain entry is cleared.
    #[tokio::test]
    async fn clearing_the_key_mid_session_fails_explicitly_and_never_reuses_the_cached_enhanced_orchestrator() {
        let local_vision = FakeVisionProvider::new();
        let enhanced_vision = FakeVisionProvider::new();
        let ax = FakeAxProvider::new(developer_mode_nodes());
        let h = build_dual_harness(local_vision.clone(), enhanced_vision.clone(), ax.clone());
        active_session(&h.registry, "session-key-removed").await;
        h.runtime.start().await;
        h.tracker.publish(10);
        wait_until(|| h.runtime.status() == SourceTrackingStatus::Observing).await;

        let event1 = perform_visual_guidance_request(
            h.runtime.clone(),
            h.coordinate_mapper.clone(),
            h.overlay.clone(),
            "session-key-removed".into(),
            "Developer Mode".into(),
            VisionRouting::Enhanced { api_key: Some("sk-test".into()) },
        )
        .await;
        assert!(matches!(event1.outcome, VisualGuidanceEventOutcome::Resolved { .. }), "{event1:?}");
        assert_eq!(enhanced_vision.call_count(), 1);

        // Key cleared: same session remains active, no stop/restart of anything.
        let event2 = perform_visual_guidance_request(
            h.runtime.clone(),
            h.coordinate_mapper.clone(),
            h.overlay.clone(),
            "session-key-removed".into(),
            "Developer Mode".into(),
            VisionRouting::Enhanced { api_key: None },
        )
        .await;
        assert_eq!(event2.outcome, VisualGuidanceEventOutcome::Error { kind: VisualGuidanceErrorKind::EnhancedVisionKeyMissing });
        assert_eq!(enhanced_vision.call_count(), 1, "the previously-cached Enhanced provider must never be reused once the key is gone");
        assert_eq!(local_vision.call_count(), 0, "must never silently fall back to Local");
    }

    /// The core cross-provider concurrency requirement: a stale Enhanced observation that is still
    /// in flight when the user switches to Local and fires a newer request must never be published
    /// as authoritative, and must never replace a newer Local result's overlay — even though Local
    /// and Enhanced are independently cached orchestrator instances with entirely separate
    /// per-instance supersession state (`LiveShareOrchestrator::active`/`next_observation_id`).
    /// Uses a real `Barrier` (not a sleep) to deterministically prove Request A is still genuinely
    /// blocked inside its own vision call when Request B starts and completes.
    ///
    /// Also proves in-flight immutability structurally: A only ever calls the Enhanced fake, B only
    /// ever calls the Local fake — A's routing never "switches" mid-flight just because a newer
    /// request began using a different mode.
    #[tokio::test]
    async fn stale_enhanced_completion_cannot_overwrite_a_newer_local_result() {
        let barrier = Arc::new(Barrier::new(2));
        let enhanced_vision = FakeVisionProvider::with_barrier(barrier.clone());
        let local_vision = FakeVisionProvider::new();
        let ax = FakeAxProvider::new(developer_mode_nodes());
        let h = build_dual_harness(local_vision.clone(), enhanced_vision.clone(), ax.clone());
        active_session(&h.registry, "session-race").await;
        h.runtime.start().await;
        h.tracker.publish(10);
        wait_until(|| h.runtime.status() == SourceTrackingStatus::Observing).await;

        // Request A: Enhanced — will block inside its own (Enhanced-only) vision call.
        let runtime_a = h.runtime.clone();
        let coordinate_mapper_a = h.coordinate_mapper.clone();
        let overlay_a = h.overlay.clone();
        let handle_a = tokio::spawn(async move {
            perform_visual_guidance_request(
                runtime_a,
                coordinate_mapper_a,
                overlay_a,
                "session-race".into(),
                "Developer Mode".into(),
                VisionRouting::Enhanced { api_key: Some("sk-test".into()) },
            )
            .await
        });

        // Wait until A is genuinely blocked inside Enhanced's vision call (not a sleep-based guess).
        wait_until(|| enhanced_vision.call_count() >= 1).await;

        // Request B: Local — starts and completes fully while A is still blocked.
        let event_b =
            perform_visual_guidance_request(h.runtime.clone(), h.coordinate_mapper.clone(), h.overlay.clone(), "session-race".into(), "Developer Mode".into(), VisionRouting::Local)
                .await;
        assert!(matches!(event_b.outcome, VisualGuidanceEventOutcome::Resolved { .. }), "{event_b:?}");
        if let VisualGuidanceEventOutcome::Resolved { overlay_presented, .. } = &event_b.outcome {
            assert!(*overlay_presented);
        }
        assert!(h.overlay.is_showing().await, "B's overlay must be visible");
        let generation_after_b = h.overlay.current_generation().await;

        // Release A only now that B has already completed and published.
        barrier.wait().await;
        let event_a = handle_a.await.unwrap();

        // A must never be published as a (stale) authoritative Resolved outcome — it must be
        // reported as superseded, reusing the existing ObservationSuperseded semantics.
        assert_eq!(
            event_a.outcome,
            VisualGuidanceEventOutcome::Error { kind: VisualGuidanceErrorKind::ObservationSuperseded },
            "a stale cross-provider completion must be superseded, not published: {event_a:?}"
        );

        // The overlay must still reflect B's result — A's late completion must never have shown/
        // replaced it.
        assert!(h.overlay.is_showing().await, "B's overlay must still be showing");
        assert_eq!(h.overlay.current_generation().await, generation_after_b, "A's stale completion must never call overlay.show() and replace B's highlight");

        // In-flight immutability: A only ever called Enhanced; B only ever called Local.
        assert_eq!(enhanced_vision.call_count(), 1);
        assert_eq!(local_vision.call_count(), 1);
    }

    // ==== Session/no-source/no-provider gating ====

    #[tokio::test]
    async fn request_without_a_provider_returns_vision_unavailable() {
        let h_no_provider = {
            let tracker = FakeTracker::new();
            let resolver = Arc::new(FakeResolver);
            let capture = Arc::new(CaptureManager::new(Arc::new(FakeCaptureBackend)));
            let screen_state = Arc::new(ScreenStateDetector::new());
            let coordinator = Arc::new(CaptureSourceCoordinator::new(
                tracker,
                resolver,
                capture.clone(),
                screen_state.clone(),
                CaptureConfig::new(Duration::from_millis(100)).unwrap(),
                fast_screen_state_config(),
                            Arc::new(NativeCaptureWindowLister),
            ));
            let registry = Arc::new(GuidanceRegistry::new());
            active_session(&registry, "s1").await;
            Arc::new(AppLiveShareRuntime::new(capture, screen_state, coordinator, registry, VisualGuidanceCapability::pre_resolved(None)))
        };

        let event = perform_visual_guidance_request(h_no_provider, fake_coordinate_mapper(), test_overlay(), "s1".into(), "Developer Mode".into(), VisionRouting::Local).await;
        assert_eq!(event.outcome, VisualGuidanceEventOutcome::Error { kind: VisualGuidanceErrorKind::VisionUnavailable });
    }

    #[tokio::test]
    async fn request_without_a_capture_source_returns_no_capture_source() {
        let vision = FakeVisionProvider::new();
        let ax = FakeAxProvider::new(developer_mode_nodes());
        let h = build_harness(vision, ax);
        active_session(&h.registry, "s1").await;
        h.runtime.start().await;
        // Deliberately never publish a frontmost app — no capture source is ever established.

        let event = perform_visual_guidance_request(h.runtime.clone(), h.coordinate_mapper.clone(), h.overlay.clone(), "s1".into(), "Developer Mode".into(), VisionRouting::Local).await;
        assert_eq!(event.outcome, VisualGuidanceEventOutcome::Error { kind: VisualGuidanceErrorKind::NoCaptureSource });
    }

    #[tokio::test]
    async fn request_for_an_inactive_session_returns_session_not_active_without_starting_an_observation() {
        let vision = FakeVisionProvider::new();
        let ax = FakeAxProvider::new(developer_mode_nodes());
        let h = build_harness(vision.clone(), ax.clone());
        // No session started at all.

        let event = perform_visual_guidance_request(h.runtime.clone(), h.coordinate_mapper.clone(), h.overlay.clone(), "never-started".into(), "Developer Mode".into(), VisionRouting::Local).await;
        assert_eq!(event.outcome, VisualGuidanceEventOutcome::Error { kind: VisualGuidanceErrorKind::SessionNotActive });
        assert_eq!(vision.call_count(), 0);
        assert_eq!(ax.call_count(), 0);
    }

    // ==== Phase 7.5: full production chain through the REAL OllamaVisionProvider ====
    //
    // Every earlier test in this module used an abstract `FakeVisionProvider` implementing
    // `vision::VisionProvider` directly — sufficient for proving orchestrator/adapter-level
    // races (they happen at the generation/session layer, provider-agnostic). This test instead
    // proves the *actual production provider type* — `vision::OllamaVisionProvider`, with only
    // its HTTP transport faked — round-trips correctly through the whole chain: prompt building,
    // JSON parsing, correlation validation, and mapping into `VisionAnalysis`/`ResolvedTarget`/
    // the correlated Tauri event.
    #[tokio::test]
    async fn full_production_chain_through_real_ollama_vision_provider() {
        use crate::vision::{OllamaVisionProvider, OllamaVisionTransport, OllamaVisionTransportError, OllamaVisionTransportRequest};

        struct FakeOllamaTransport {
            call_count: AtomicU64,
        }
        impl OllamaVisionTransport for FakeOllamaTransport {
            fn infer(
                &self,
                _request: OllamaVisionTransportRequest,
            ) -> Pin<Box<dyn Future<Output = Result<String, OllamaVisionTransportError>> + Send + '_>> {
                Box::pin(async move {
                    let n = self.call_count.fetch_add(1, Ordering::SeqCst) + 1;
                    // Correlation IDs are read back out of the actual VisionPipeline-issued
                    // request in a real call; here the harness always drives exactly one
                    // observation against stable_state_id=1/frame_sequence=2, vision_request_id=1
                    // (the pipeline's own first-request numbering), so this fake can respond with
                    // the exact expected echo without needing to parse the outgoing prompt.
                    assert_eq!(n, 1, "must be called at most once per accepted observation");
                    Ok(r#"{"vision_request_id":1,"stable_state_id":1,"frame_sequence":2,"summary":"Developer Mode is visible in the settings list.","observations":[{"label":"Developer Mode","role_hint":"row","confidence":0.92}]}"#.to_string())
                })
            }
        }

        let ax = FakeAxProvider::new(developer_mode_nodes());
        let transport = Arc::new(FakeOllamaTransport { call_count: AtomicU64::new(0) });
        let provider = Arc::new(OllamaVisionProvider::new(transport.clone(), "moondream:latest".into()));
        let vision_pipeline = Arc::new(VisionPipeline::new(provider, VisionImageConfig::default()));

        let tracker = FakeTracker::new();
        let resolver = Arc::new(FakeResolver);
        let capture = Arc::new(CaptureManager::new(Arc::new(FakeCaptureBackend)));
        let screen_state = Arc::new(ScreenStateDetector::new());
        let coordinator = Arc::new(CaptureSourceCoordinator::new(
            tracker.clone(),
            resolver,
            capture.clone(),
            screen_state.clone(),
            CaptureConfig::new(Duration::from_millis(100)).unwrap(),
            fast_screen_state_config(),
                    Arc::new(NativeCaptureWindowLister),
        ));
        let registry = Arc::new(GuidanceRegistry::new());
        let orchestrator_config = LiveShareOrchestratorConfig::new(Duration::from_secs(5), Duration::from_secs(5)).unwrap();
        let orchestrator = Arc::new(LiveShareOrchestrator::new(
            orchestrator_config,
            registry.clone(),
            screen_state.clone(),
            vision_pipeline,
            ax.clone() as Arc<dyn AxSnapshotProvider>,
            TargetResolver::new(Default::default()),
        ));
        let runtime = Arc::new(AppLiveShareRuntime::new(
            capture,
            screen_state,
            coordinator,
            registry.clone(),
            VisualGuidanceCapability::pre_resolved(Some(orchestrator)),
        ));

        active_session(&registry, "session-real-provider").await;
        runtime.start().await;
        tracker.publish(10);
        wait_until(|| runtime.status() == SourceTrackingStatus::Observing).await;

        let event = perform_visual_guidance_request(runtime, fake_coordinate_mapper(), test_overlay(), "session-real-provider".into(), "Developer Mode".into(), VisionRouting::Local).await;

        assert_eq!(transport.call_count.load(Ordering::SeqCst), 1, "exactly one local vision transport call per explicit request");
        match &event.outcome {
            VisualGuidanceEventOutcome::Resolved { target, overlay_geometry, overlay_presented } => {
                assert_eq!(target.vision_request_id, 1);
                assert!(target.confidence > 0.0);
                assert_eq!(overlay_geometry.display_id, 1);
                assert!(*overlay_presented);
            }
            other => panic!("expected Resolved through the real OllamaVisionProvider, got {other:?}"),
        }

        let json = serde_json::to_string(&event).unwrap();
        assert!(!json.contains("Developer Mode") && !json.contains("moondream"), "no semantic label or model identifier in the emitted event: {json}");
    }

    // ==== Phase 8A: topology reads / geometry mapping only happen for a Resolved outcome ====

    struct CountedHarness {
        runtime: Arc<AppLiveShareRuntime>,
        coordinate_mapper: Arc<CoordinateMapper>,
        overlay: Arc<OverlayManager>,
        topology: Arc<FakeDisplayTopologyProvider>,
        registry: Arc<GuidanceRegistry>,
        tracker: Arc<FakeTracker>,
    }

    fn build_counted_harness(vision_provider: Arc<FakeVisionProvider>, ax_nodes: Vec<UiNode>) -> CountedHarness {
        let tracker = FakeTracker::new();
        let resolver = Arc::new(FakeResolver);
        let capture = Arc::new(CaptureManager::new(Arc::new(FakeCaptureBackend)));
        let screen_state = Arc::new(ScreenStateDetector::new());
        let coordinator = Arc::new(CaptureSourceCoordinator::new(
            tracker.clone(),
            resolver,
            capture.clone(),
            screen_state.clone(),
            CaptureConfig::new(Duration::from_millis(100)).unwrap(),
            fast_screen_state_config(),
                    Arc::new(NativeCaptureWindowLister),
        ));
        let registry = Arc::new(GuidanceRegistry::new());
        let ax = FakeAxProvider::new(ax_nodes);
        let vision_pipeline = Arc::new(VisionPipeline::new(vision_provider, VisionImageConfig::default()));
        let orchestrator_config = LiveShareOrchestratorConfig::new(Duration::from_secs(5), Duration::from_secs(5)).unwrap();
        let orchestrator = Arc::new(LiveShareOrchestrator::new(
            orchestrator_config,
            registry.clone(),
            screen_state.clone(),
            vision_pipeline,
            ax as Arc<dyn AxSnapshotProvider>,
            TargetResolver::new(Default::default()),
        ));
        let runtime =
            Arc::new(AppLiveShareRuntime::new(capture, screen_state, coordinator, registry.clone(), VisualGuidanceCapability::pre_resolved(Some(orchestrator))));
        let topology = FakeDisplayTopologyProvider::new();
        let coordinate_mapper = Arc::new(CoordinateMapper::new(topology.clone()));
        CountedHarness { runtime, coordinate_mapper, overlay: test_overlay(), topology, registry, tracker }
    }

    #[tokio::test]
    async fn no_match_causes_zero_topology_reads() {
        let unrelated_nodes = vec![UiNode {
            role: "AXStaticText".into(),
            title: "Bluetooth".into(),
            value: String::new(),
            desc: String::new(),
            enabled: true,
            bounds: BoundingBox::new(0.0, 0.0, 100.0, 20.0),
        }];
        let h = build_counted_harness(FakeVisionProvider::new(), unrelated_nodes);
        active_session(&h.registry, "s1").await;
        h.runtime.start().await;
        h.tracker.publish(10);
        wait_until(|| h.runtime.status() == SourceTrackingStatus::Observing).await;

        let event = perform_visual_guidance_request(h.runtime.clone(), h.coordinate_mapper.clone(), h.overlay.clone(), "s1".into(), "Developer Mode".into(), VisionRouting::Local).await;
        assert!(matches!(event.outcome, VisualGuidanceEventOutcome::NoMatch { .. }), "{event:?}");
        assert_eq!(h.topology.call_count(), 0, "no display topology read for a NoMatch outcome");
    }

    #[tokio::test]
    async fn ambiguous_causes_zero_topology_reads() {
        let ambiguous_nodes = vec![
            UiNode { role: "AXButton".into(), title: "Continue".into(), value: String::new(), desc: String::new(), enabled: true, bounds: BoundingBox::new(0.0, 0.0, 100.0, 30.0) },
            UiNode { role: "AXButton".into(), title: "Continue".into(), value: String::new(), desc: String::new(), enabled: true, bounds: BoundingBox::new(0.0, 200.0, 100.0, 30.0) },
        ];
        let h = build_counted_harness(FakeVisionProvider::new(), ambiguous_nodes);
        active_session(&h.registry, "s1").await;
        h.runtime.start().await;
        h.tracker.publish(10);
        wait_until(|| h.runtime.status() == SourceTrackingStatus::Observing).await;

        let event = perform_visual_guidance_request(h.runtime.clone(), h.coordinate_mapper.clone(), h.overlay.clone(), "s1".into(), "Continue".into(), VisionRouting::Local).await;
        assert!(matches!(event.outcome, VisualGuidanceEventOutcome::Ambiguous { .. }), "{event:?}");
        assert_eq!(h.topology.call_count(), 0, "no display topology read for an Ambiguous outcome");
    }

    #[tokio::test]
    async fn vision_failure_causes_zero_topology_reads() {
        let h = build_counted_harness(FakeVisionProvider::new_failing(), developer_mode_nodes());
        active_session(&h.registry, "s1").await;
        h.runtime.start().await;
        h.tracker.publish(10);
        wait_until(|| h.runtime.status() == SourceTrackingStatus::Observing).await;

        let event = perform_visual_guidance_request(h.runtime.clone(), h.coordinate_mapper.clone(), h.overlay.clone(), "s1".into(), "Developer Mode".into(), VisionRouting::Local).await;
        assert!(matches!(event.outcome, VisualGuidanceEventOutcome::Error { kind: VisualGuidanceErrorKind::VisionFailed }), "{event:?}");
        assert_eq!(h.topology.call_count(), 0, "no display topology read when vision itself fails");
    }

    #[tokio::test]
    async fn resolved_causes_exactly_one_topology_read() {
        let h = build_counted_harness(FakeVisionProvider::new(), developer_mode_nodes());
        active_session(&h.registry, "s1").await;
        h.runtime.start().await;
        h.tracker.publish(10);
        wait_until(|| h.runtime.status() == SourceTrackingStatus::Observing).await;

        let event = perform_visual_guidance_request(h.runtime.clone(), h.coordinate_mapper.clone(), h.overlay.clone(), "s1".into(), "Developer Mode".into(), VisionRouting::Local).await;
        assert!(matches!(event.outcome, VisualGuidanceEventOutcome::Resolved { .. }), "{event:?}");
        assert_eq!(h.topology.call_count(), 1, "exactly one topology read for one Resolved outcome");
    }

    #[tokio::test]
    async fn target_outside_all_displays_maps_to_geometry_failed_with_no_retry() {
        // developer_mode_nodes() bounds are (10, 20, 300, 40) — inside a small custom topology
        // whose only display doesn't cover that region, so mapping must fail closed.
        struct OffscreenTopology;
        impl crate::coordinate_mapping::DisplayTopologyProvider for OffscreenTopology {
            fn snapshot(&self) -> Result<crate::coordinate_mapping::DisplayTopology, crate::coordinate_mapping::DisplayTopologyError> {
                Ok(crate::coordinate_mapping::DisplayTopology {
                    displays: vec![crate::coordinate_mapping::DisplaySnapshot::new(
                        1,
                        crate::coordinate_mapping::DisplayGlobalRect::new(5000.0, 5000.0, 1920.0, 1080.0).unwrap(),
                        1.0,
                        true,
                    )
                    .unwrap()],
                })
            }
        }

        let vision = FakeVisionProvider::new();
        let ax = FakeAxProvider::new(developer_mode_nodes());
        let h = build_harness(vision.clone(), ax.clone());
        active_session(&h.registry, "s1").await;
        h.runtime.start().await;
        h.tracker.publish(10);
        wait_until(|| h.runtime.status() == SourceTrackingStatus::Observing).await;

        let offscreen_mapper = Arc::new(CoordinateMapper::new(Arc::new(OffscreenTopology)));
        let event = perform_visual_guidance_request(h.runtime.clone(), offscreen_mapper, h.overlay.clone(), "s1".into(), "Developer Mode".into(), VisionRouting::Local).await;
        assert_eq!(event.outcome, VisualGuidanceEventOutcome::Error { kind: VisualGuidanceErrorKind::GeometryFailed }, "{event:?}");
        assert_eq!(vision.call_count(), 1, "geometry failure must not trigger a second vision call");
        assert_eq!(ax.call_count(), 1, "geometry failure must not trigger a second AX read");
    }

    // ==== Phase 8B: native overlay integration ====

    #[tokio::test]
    async fn resolved_outcome_shows_exactly_one_native_overlay_highlight() {
        let vision = FakeVisionProvider::new();
        let ax = FakeAxProvider::new(developer_mode_nodes());
        let mut h = build_harness(vision, ax);
        let (overlay, backend) = test_overlay_recording();
        h.overlay = overlay;
        active_session(&h.registry, "s1").await;
        h.runtime.start().await;
        h.tracker.publish(10);
        wait_until(|| h.runtime.status() == SourceTrackingStatus::Observing).await;

        let event = perform_visual_guidance_request(h.runtime.clone(), h.coordinate_mapper.clone(), h.overlay.clone(), "s1".into(), "Developer Mode".into(), VisionRouting::Local).await;
        assert!(matches!(event.outcome, VisualGuidanceEventOutcome::Resolved { .. }), "{event:?}");
        assert_eq!(backend.show_count(), 1, "exactly one native show call for one Resolved outcome");
        assert_eq!(backend.hide_count(), 0, "nothing was showing beforehand, so no hide is expected");
        assert!(h.overlay.is_showing().await);
    }

    #[tokio::test]
    async fn no_match_causes_zero_overlay_show_calls() {
        let unrelated_nodes = vec![UiNode {
            role: "AXStaticText".into(),
            title: "Bluetooth".into(),
            value: String::new(),
            desc: String::new(),
            enabled: true,
            bounds: BoundingBox::new(0.0, 0.0, 100.0, 20.0),
        }];
        let mut h = build_harness(FakeVisionProvider::new(), FakeAxProvider::new(unrelated_nodes));
        let (overlay, backend) = test_overlay_recording();
        h.overlay = overlay;
        active_session(&h.registry, "s1").await;
        h.runtime.start().await;
        h.tracker.publish(10);
        wait_until(|| h.runtime.status() == SourceTrackingStatus::Observing).await;

        let event = perform_visual_guidance_request(h.runtime.clone(), h.coordinate_mapper.clone(), h.overlay.clone(), "s1".into(), "Developer Mode".into(), VisionRouting::Local).await;
        assert!(matches!(event.outcome, VisualGuidanceEventOutcome::NoMatch { .. }), "{event:?}");
        assert_eq!(backend.show_count(), 0, "a NoMatch outcome must never show a highlight");
    }

    #[tokio::test]
    async fn a_previously_visible_highlight_is_hidden_before_a_new_observation_and_its_stable_state_is_excluded() {
        // A short stable_wait_timeout, and FakeCaptureBackend always returns identical pixel
        // content, so `screen_state` never naturally publishes a genuinely NEW stable state after
        // the first one settles. This is exactly what lets this test prove the self-capture guard
        // is really wired end-to-end: the second request's `prepare_for_observation` must hide the
        // highlight from the first request, and must exclude its stable_state_id — since no fresh
        // state ever arrives, the second observation can only time out, never silently reuse the
        // (potentially highlight-contaminated) cached state.
        let vision = FakeVisionProvider::new();
        let ax = FakeAxProvider::new(developer_mode_nodes());
        let config = LiveShareOrchestratorConfig::new(Duration::from_millis(150), Duration::from_millis(150)).unwrap();
        let mut h = build_harness_with_config(vision.clone(), ax, config);
        let (overlay, backend) = test_overlay_recording();
        h.overlay = overlay;
        active_session(&h.registry, "s1").await;
        h.runtime.start().await;
        h.tracker.publish(10);
        wait_until(|| h.runtime.status() == SourceTrackingStatus::Observing).await;

        let first = perform_visual_guidance_request(h.runtime.clone(), h.coordinate_mapper.clone(), h.overlay.clone(), "s1".into(), "Developer Mode".into(), VisionRouting::Local).await;
        assert!(matches!(first.outcome, VisualGuidanceEventOutcome::Resolved { .. }), "{first:?}");
        assert_eq!(backend.show_count(), 1);
        assert!(h.overlay.is_showing().await, "the first highlight must still be visible going into the second request");

        let second = perform_visual_guidance_request(h.runtime.clone(), h.coordinate_mapper.clone(), h.overlay.clone(), "s1".into(), "Developer Mode".into(), VisionRouting::Local).await;
        assert_eq!(
            second.outcome,
            VisualGuidanceEventOutcome::Error { kind: VisualGuidanceErrorKind::StableScreenTimeout },
            "with no fresh frame ever arriving, the second observation must time out rather than reuse the first highlight's (possibly contaminated) cached stable state: {second:?}"
        );
        assert_eq!(backend.hide_count(), 1, "the first highlight must have been hidden before the second observation began");
        assert!(!h.overlay.is_showing().await, "no highlight may remain visible after prepare_for_observation hid it");
        assert_eq!(backend.show_count(), 1, "the second (timed-out) observation must never have shown a new highlight");

        let ops = backend.ops().await;
        assert_eq!(ops, vec![OverlayOp::Show(1), OverlayOp::Hide(1)], "hide must happen strictly before any (non-existent) second show: {ops:?}");
    }

    #[tokio::test]
    async fn stopping_guidance_hides_the_sessions_visible_highlight() {
        let vision = FakeVisionProvider::new();
        let ax = FakeAxProvider::new(developer_mode_nodes());
        let mut h = build_harness(vision, ax);
        let (overlay, backend) = test_overlay_recording();
        h.overlay = overlay;
        active_session(&h.registry, "s1").await;
        h.runtime.start().await;
        h.tracker.publish(10);
        wait_until(|| h.runtime.status() == SourceTrackingStatus::Observing).await;

        let event = perform_visual_guidance_request(h.runtime.clone(), h.coordinate_mapper.clone(), h.overlay.clone(), "s1".into(), "Developer Mode".into(), VisionRouting::Local).await;
        assert!(matches!(event.outcome, VisualGuidanceEventOutcome::Resolved { .. }), "{event:?}");
        assert!(h.overlay.is_showing().await);

        // Mirrors commands::guidance::stop_guidance's own ordering: cancel the live-share
        // observation and the overlay highlight for the stopping session, then stop the registry.
        for orchestrator in h.runtime.peek_visual_guidance() {
            orchestrator.cancel_session("s1").await;
        }
        h.overlay.cancel_session("s1").await;
        h.registry.stop().await;

        assert!(!h.overlay.is_showing().await, "the session's highlight must be hidden once guidance stops");
        assert_eq!(backend.hide_count(), 1);
    }

    #[tokio::test]
    async fn background_source_generation_watcher_hides_a_stale_highlight_with_no_new_request_in_flight() {
        // Reproduces exactly the watcher `lib.rs`'s real `.setup()` spawns — subscribing to
        // `AppLiveShareRuntime::subscribe_generation()` and calling
        // `OverlayManager::cancel_stale_source_generation` on every change — against the real
        // production types, proving the wiring itself (not just the two primitives in isolation).
        let vision = FakeVisionProvider::new();
        let ax = FakeAxProvider::new(developer_mode_nodes());
        let mut h = build_harness(vision, ax);
        let (overlay, backend) = test_overlay_recording();
        h.overlay = overlay;
        active_session(&h.registry, "s1").await;
        h.runtime.start().await;
        h.tracker.publish(10);
        wait_until(|| h.runtime.status() == SourceTrackingStatus::Observing).await;

        let event = perform_visual_guidance_request(h.runtime.clone(), h.coordinate_mapper.clone(), h.overlay.clone(), "s1".into(), "Developer Mode".into(), VisionRouting::Local).await;
        assert!(matches!(event.outcome, VisualGuidanceEventOutcome::Resolved { .. }), "{event:?}");
        assert!(h.overlay.is_showing().await, "the highlight from the first observation must be visible before the source changes");

        let mut generation_rx = h.runtime.subscribe_generation();
        let overlay_for_watcher = h.overlay.clone();
        tokio::spawn(async move {
            while generation_rx.changed().await.is_ok() {
                let new_generation = *generation_rx.borrow_and_update();
                overlay_for_watcher.cancel_stale_source_generation(new_generation).await;
            }
        });

        // The user switches to a different application — no `perform_visual_guidance_request`
        // call happens at all. The highlight from the now-stale source must still be hidden,
        // promptly and without polling.
        h.tracker.publish(20);
        let mut hidden = false;
        for _ in 0..300 {
            if !h.overlay.is_showing().await {
                hidden = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(hidden, "the background watcher must hide the stale highlight without any new explicit request");
        assert_eq!(backend.hide_count(), 1, "the background watcher, not a new request, must be what hid the stale highlight");
    }
}
