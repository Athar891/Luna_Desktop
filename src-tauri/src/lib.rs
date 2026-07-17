mod actions;
mod audio_io;
mod capture;
mod commands;
mod coordinate_mapping;
mod crypto_provider;
mod db;
mod documents;
mod files;
mod gmail;
mod guidance;
mod homeassistant;
mod input;
mod live_share;
mod memory;
mod net;
mod ollama;
mod openai_realtime;
mod overlay;
mod platform;
mod screen_state;
mod skills;
mod target_resolver;
mod vision;
mod voice;
mod workmode;
mod world;

use commands::actions::{create_note, create_reminder, parse_reminder, search_files, smart_home_toggle};
use commands::activity::{add_activity, clear_activity_log, list_activity};
use commands::capture::{get_screen_capture_permission_status, open_privacy_settings, request_screen_capture_permission};
use commands::chat::{
    create_conversation, delete_conversation, get_messages, list_conversations, ollama_pull_model, ollama_status, send_message, OllamaClientState,
};
use commands::connectors::{connect_notion, disconnect_connector, list_connectors, sync_notes};
use commands::documents::discuss_documents;
use commands::files::list_directory;
use commands::gmail::{cancel_gmail_oauth, create_gmail_draft, propose_gmail_reply, start_gmail_oauth, sync_gmail_now, GmailOAuthState};
use commands::guidance::{
    ax_trusted, close_overlay_window, debug_start_overlay_session, debug_stop_overlay_session, list_guidable_windows, open_overlay_window,
    replay_guidance, request_ax_trust, set_guidance_muted, set_guidance_paused, speak, speak_and_wait, start_guidance, stop_guidance, stop_speaking,
    GuidanceState, SpeechState,
};
use commands::homeassistant::{start_mock_home_assistant, test_home_assistant_connection};
use commands::live_share::{request_visual_guidance, LiveShareState};
#[cfg(debug_assertions)]
use commands::live_share_session::debug_submit_live_share_step;
use commands::live_share_session::{
    complete_live_share_session, get_live_share_session, live_share_vision_ready, start_live_share_session, stop_live_share_session, LiveShareSessionController,
    LiveShareSessionControllerState,
};
use commands::live_share_voice::{
    cancel_voice_preview, get_live_share_v2_snapshot, get_live_share_voice, list_live_share_voices, live_share_v2_ready, preview_live_share_voice, set_live_share_voice,
    start_live_share_v2, stop_live_share_v2, LiveShareVoiceHostState, VoicePreviewState,
};
use commands::memory::{delete_all_memories, delete_memory, list_memories, save_memory};
use commands::permissions::{check_permission, grant_permission, list_permissions, revoke_all_permissions, revoke_permission};
use commands::settings::{clear_openai_api_key, get_all_settings, get_setting, has_openai_api_key, save_openai_api_key, set_setting};
use commands::skills::{
    skill_cancel, skill_describe, skill_get_run, skill_list, skill_metrics, skill_plan, skill_resume, skill_run, skill_run_plan, PlannerMetricsState, SkillEngineState,
};
use commands::voice::{download_whisper_model, start_recording, stop_recording_and_transcribe, whisper_model_ready, VoiceState};
use commands::workmode::{workmode_execute, workmode_plan, workmode_scan};
use db::DbState;
use std::sync::{Arc, Mutex};
use tauri::Manager;

/// Composes the single, real `live_share::AppLiveShareRuntime` this application ever constructs.
///
/// **No concrete `vision::VisionProvider` was hardcoded or pre-selected here** (Phase 7.5 report
/// §8: model selection is evidence-based, decided at first-use, not at construction time). The
/// cheap, always-available observation chain (frontmost-app tracking → capture-source resolution
/// → capture → screen-state) is fully real and wired unconditionally; the expensive visual-
/// guidance path is wired as a *lazy* capability (`live_share::VisualGuidanceCapability::lazy_ollama`)
/// — its very first use queries local Ollama for a genuinely vision-capable installed model (via
/// `ollama::find_vision_capable_model`, real runtime-reported capability metadata, never a
/// model-name guess) and only then builds the one shared production orchestrator, reusing this
/// exact `guidance_registry`/`screen_state` — never a duplicate instance. If no local vision
/// model is installed (or Ollama isn't running), `commands::live_share::request_visual_guidance`
/// truthfully reports `vision_unavailable` — never a fabricated or test-only production provider.
fn build_live_share_runtime(guidance_registry: Arc<guidance::GuidanceRegistry>, ollama_client: reqwest::Client) -> Arc<live_share::AppLiveShareRuntime> {
    let capture = Arc::new(capture::CaptureManager::new(capture::default_backend()));
    let screen_state = Arc::new(screen_state::ScreenStateDetector::new());
    let tracker: Arc<dyn live_share::FrontmostAppTracker> = Arc::new(live_share::NativeFrontmostAppTracker::new());
    let resolver: Arc<dyn live_share::CaptureSourceResolver> = Arc::new(live_share::NativeCaptureSourceResolver::default());
    let coordinator = Arc::new(live_share::CaptureSourceCoordinator::new(
        tracker,
        resolver,
        capture.clone(),
        screen_state.clone(),
        capture::CaptureConfig::default(),
        screen_state::ScreenStateConfig::default(),
        Arc::new(live_share::NativeCaptureWindowLister),
    ));
    let visual_guidance = live_share::VisualGuidanceCapability::lazy_ollama(ollama_client, guidance_registry.clone(), screen_state.clone());
    Arc::new(live_share::AppLiveShareRuntime::new(capture, screen_state, coordinator, guidance_registry, visual_guidance))
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // Must run before anything else: installs the process-wide rustls CryptoProvider the OpenAI
    // Realtime WebSocket client needs. Strictly before `tauri::Builder`'s async runtime starts,
    // so no Tokio worker can ever race a TLS client construction against an uninstalled
    // provider. See `crypto_provider`'s module docs for the full root-cause analysis.
    crypto_provider::ensure_installed();

    // Phase 11G: structured tracing for the Skill Engine runtime (`skills::runtime`), scoped by
    // `RUST_LOG` (default: warnings-and-above app-wide, `info` for the skill runtime specifically,
    // so a normal run isn't silent but also isn't flooded without opting in). Best-effort — a
    // second `init()` call (e.g. in a test harness) would error, so failure is swallowed rather
    // than panicking the app.
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn,luna_lib::skills::runtime=info")))
        .try_init();

    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_dialog::init())
        .setup(|app| {
            let conn = db::init(app.handle())?;
            // Reconcile-only crash recovery (`docs/skill-runtime-reliability.md` §8.2): a skill run
            // left non-terminal when the app last exited is marked `interrupted` here, on every
            // boot, and never auto-resumed — real-world side effects make blind resume unsafe.
            if let Err(e) = skills::runtime::reconcile_orphaned_runs(&conn) {
                eprintln!("skill runtime: failed to reconcile orphaned runs at startup: {e}");
            }
            app.manage(DbState(Mutex::new(conn)));
            let ollama_client = reqwest::Client::new();
            app.manage(OllamaClientState(ollama_client.clone()));
            app.manage(VoiceState(Mutex::new(None)));
            app.manage(SpeechState(Mutex::new(None)));
            app.manage(audio_io::MicCoordinatorState::default());

            let guidance_state = GuidanceState::new();
            let guidance_registry = guidance_state.0.clone();
            app.manage(guidance_state);
            let coordinate_mapper = Arc::new(coordinate_mapping::CoordinateMapper::new(Arc::new(coordinate_mapping::MacosDisplayTopologyProvider::new())));
            let overlay_backend = Arc::new(overlay::MacosOverlayBackend::new(app.handle().clone()));
            let overlay = Arc::new(overlay::OverlayManager::new(overlay_backend, overlay::OverlayConfig::default()));
            // Live Share 2.0: the shared-source edge gradient — a separate presentation system
            // from `overlay` (the target highlight) with its own lifecycle (spec §17).
            let edge_overlay_backend = Arc::new(overlay::MacosEdgeOverlayBackend::new(app.handle().clone()));
            let edge_overlay = Arc::new(overlay::EdgeOverlayManager::new(edge_overlay_backend));
            app.manage(commands::live_share_voice::EdgeOverlayState(edge_overlay));
            let live_share_runtime = build_live_share_runtime(guidance_registry, ollama_client);

            // Phase 8B: event-driven (never polling) background watcher — hides a stale overlay
            // highlight the instant the capture source actually changes underneath it, not only
            // at the next explicit `request_visual_guidance` call. `watch::Receiver::changed()`
            // only resolves on a value published *after* this subscription, so this task does
            // nothing at startup and wakes exactly once per real generation bump for the life of
            // the app.
            {
                let mut generation_rx = live_share_runtime.subscribe_generation();
                let overlay_for_watcher = overlay.clone();
                tauri::async_runtime::spawn(async move {
                    while generation_rx.changed().await.is_ok() {
                        let new_generation = *generation_rx.borrow_and_update();
                        overlay_for_watcher.cancel_stale_source_generation(new_generation).await;
                    }
                });
            }

            // Phase 10B-10E: Skill Engine. Reuses the exact `coordinate_mapper`/`overlay`/
            // `live_share_runtime` instances already constructed above — never a second copy of
            // any of them. `MacosInputSynthesizer` resolves per-target-os (`input/mod.rs`'s
            // conditional re-export) — a real CGEvent backend on macOS, an unsupported stub
            // elsewhere. `skills::capabilities::register_all` bootstraps one identity capability
            // per shipped skill — see that module's docs for why a 1:1 mapping is the honest
            // starting point rather than the Capability Layer's end state.
            // Phase 11.5B/E: the World Model — the skill engine's real-vision-backed perception
            // layer, replacing `ObservationService`. `new_lazy_ollama` mirrors
            // `live_share::runtime::VisualGuidanceCapability::lazy_ollama`'s own pattern: no
            // network call here, only on first actual use (see `docs/world-model.md` §2/§11).
            // Reuses `live_share_runtime`'s own `ScreenStateDetector` — never a second, competing
            // capture chain — exactly like `ObservationService` did before it.
            let skill_ollama = app.state::<OllamaClientState>().0.clone();
            let skill_world = Arc::new(world::WorldModel::new_lazy_ollama(
                world::WorldModelConfig::default(),
                skill_ollama.clone(),
                live_share_runtime.screen_state_detector(),
                Arc::new(world::NativeWorldAxSource::new()),
                target_resolver::TargetResolver::new(Default::default()),
            ));
            let skill_input: Arc<dyn input::InputSynthesizer> = Arc::new(input::MacosInputSynthesizer::new());
            let mut skill_registry_mut = skills::SkillRegistry::new();
            skills::primitive::register_all(&mut skill_registry_mut);
            skills::composite::register_all(&mut skill_registry_mut);
            let mut skill_capabilities_mut = skills::CapabilityRegistry::new();
            skills::capabilities::register_all(&mut skill_capabilities_mut, &skill_registry_mut);
            let skill_registry = Arc::new(skill_registry_mut);
            let skill_capabilities = Arc::new(skill_capabilities_mut);
            // Phase 12.4B: constructed once here and shared (same `Arc`) between the engine (which
            // records the verification-skip decision it makes internally) and `PlannerMetricsState`
            // (which the `skill_metrics` command reads) — one counter set, not two independently
            // drifting copies.
            let skill_metrics = Arc::new(skills::metrics::PlannerMetrics::default());
            let skill_engine = Arc::new(skills::SkillEngine::new(
                app.handle().clone(),
                skill_ollama,
                skill_world,
                coordinate_mapper.clone(),
                overlay.clone(),
                skill_input,
                skill_registry,
                skill_capabilities,
                skill_metrics.clone(),
            ));
            app.manage(SkillEngineState(skill_engine));
            app.manage(PlannerMetricsState(skill_metrics));

            app.manage(LiveShareState { runtime: live_share_runtime, coordinate_mapper, overlay });
            app.manage(LiveShareSessionControllerState(Arc::new(LiveShareSessionController::new())));
            app.manage(LiveShareVoiceHostState::default());
            app.manage(VoicePreviewState::default());

            app.manage(GmailOAuthState(Mutex::new(None)));
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            get_setting,
            set_setting,
            get_all_settings,
            save_openai_api_key,
            has_openai_api_key,
            clear_openai_api_key,
            list_conversations,
            create_conversation,
            delete_conversation,
            get_messages,
            send_message,
            ollama_status,
            ollama_pull_model,
            check_permission,
            grant_permission,
            revoke_permission,
            list_permissions,
            add_activity,
            list_activity,
            save_memory,
            list_memories,
            delete_memory,
            delete_all_memories,
            parse_reminder,
            create_reminder,
            search_files,
            create_note,
            smart_home_toggle,
            discuss_documents,
            list_directory,
            clear_activity_log,
            revoke_all_permissions,
            list_connectors,
            disconnect_connector,
            connect_notion,
            sync_notes,
            whisper_model_ready,
            download_whisper_model,
            start_recording,
            stop_recording_and_transcribe,
            speak,
            speak_and_wait,
            stop_speaking,
            ax_trusted,
            request_ax_trust,
            list_guidable_windows,
            start_guidance,
            stop_guidance,
            debug_start_overlay_session,
            debug_stop_overlay_session,
            set_guidance_paused,
            set_guidance_muted,
            replay_guidance,
            open_overlay_window,
            close_overlay_window,
            request_visual_guidance,
            start_live_share_session,
            live_share_vision_ready,
            get_live_share_session,
            stop_live_share_session,
            complete_live_share_session,
            #[cfg(debug_assertions)]
            debug_submit_live_share_step,
            start_live_share_v2,
            stop_live_share_v2,
            get_live_share_v2_snapshot,
            live_share_v2_ready,
            list_live_share_voices,
            get_live_share_voice,
            set_live_share_voice,
            preview_live_share_voice,
            cancel_voice_preview,
            get_screen_capture_permission_status,
            request_screen_capture_permission,
            open_privacy_settings,
            start_mock_home_assistant,
            test_home_assistant_connection,
            workmode_scan,
            workmode_plan,
            workmode_execute,
            skill_list,
            skill_describe,
            skill_plan,
            skill_run,
            skill_run_plan,
            skill_cancel,
            skill_get_run,
            skill_resume,
            skill_metrics,
            start_gmail_oauth,
            cancel_gmail_oauth,
            sync_gmail_now,
            propose_gmail_reply,
            create_gmail_draft,
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
