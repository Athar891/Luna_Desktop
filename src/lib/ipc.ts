import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";

export function getSetting(key: string): Promise<string | null> {
  return invoke("get_setting", { key });
}

export function setSetting(key: string, value: string): Promise<void> {
  return invoke("set_setting", { key, value });
}

export function getAllSettings(): Promise<Record<string, string>> {
  return invoke("get_all_settings");
}

export interface Conversation {
  id: number;
  title: string;
  created_at: string;
}

export interface ChatMessageRow {
  id: number;
  conversation_id: number;
  role: "user" | "assistant" | "system";
  content: string;
  created_at: string;
}

export interface OllamaStatus {
  running: boolean;
  has_model: boolean;
}

export function listConversations(): Promise<Conversation[]> {
  return invoke("list_conversations");
}

export function createConversation(): Promise<Conversation> {
  return invoke("create_conversation");
}

export function getMessages(conversationId: number): Promise<ChatMessageRow[]> {
  return invoke("get_messages", { conversationId });
}

export function deleteConversation(conversationId: number): Promise<void> {
  return invoke("delete_conversation", { conversationId });
}

export function sendMessage(
  conversationId: number,
  content: string,
  asstName: string,
  model: string,
  replyLen: string,
  tone: string,
): Promise<string> {
  return invoke("send_message", { conversationId, content, asstName, model, replyLen, tone });
}

export function ollamaStatus(model: string): Promise<OllamaStatus> {
  return invoke("ollama_status", { model });
}

export function ollamaPullModel(model: string): Promise<void> {
  return invoke("ollama_pull_model", { model });
}

export interface PullProgressPayload {
  status: string;
  pct: number | null;
  done: boolean;
}

export interface ChatTokenPayload {
  sid: string;
  token: string;
}

export interface ChatDonePayload {
  sid: string;
}

export function onPullProgress(cb: (p: PullProgressPayload) => void): Promise<UnlistenFn> {
  return listen<PullProgressPayload>("ollama:pull-progress", (e) => cb(e.payload));
}

export function onChatToken(cb: (p: ChatTokenPayload) => void): Promise<UnlistenFn> {
  return listen<ChatTokenPayload>("chat:token", (e) => cb(e.payload));
}

export function onChatDone(cb: (p: ChatDonePayload) => void): Promise<UnlistenFn> {
  return listen<ChatDonePayload>("chat:done", (e) => cb(e.payload));
}

export interface PermissionRow {
  category: string;
  scope: string;
  granted: boolean;
  granted_at: string | null;
}

export function checkPermission(category: string, scope: string): Promise<boolean> {
  return invoke("check_permission", { category, scope });
}

export function grantPermission(category: string, scope: string): Promise<void> {
  return invoke("grant_permission", { category, scope });
}

export function revokePermission(category: string, scope: string): Promise<void> {
  return invoke("revoke_permission", { category, scope });
}

export function listPermissions(): Promise<PermissionRow[]> {
  return invoke("list_permissions");
}

export function revokeAllPermissions(): Promise<void> {
  return invoke("revoke_all_permissions");
}

// ---- macOS Screen Recording (TCC) permission — Phase 8B.1 ----
//
// Deliberately separate from `checkPermission`/`grantPermission`/`revokePermission` above, which
// read/write Luna's own SQLite consent ledger and never touch the real macOS permission system.
// These two wrap the actual native CoreGraphics calls (`CGPreflightScreenCaptureAccess`/
// `CGRequestScreenCaptureAccess`) via `commands::capture` — see the Phase 8B.1 audit report for
// why conflating the two was the root cause of the native prompt never being reachable.

export type ScreenCapturePermissionStatus = "granted" | "denied";

/** Read-only status read — safe to call as often as needed, never prompts the user. */
export function getScreenCapturePermissionStatus(): Promise<ScreenCapturePermissionStatus> {
  return invoke("get_screen_capture_permission_status");
}

/** Triggers the real macOS Screen Recording consent dialog (a no-op returning the current status
 *  if already granted). Must only ever be called from an explicit user action — never on
 *  mount/startup/polling. Resolves to the real post-prompt status; callers should not assume
 *  `"granted"` optimistically before this resolves. */
export function requestScreenCapturePermission(): Promise<ScreenCapturePermissionStatus> {
  return invoke("request_screen_capture_permission");
}

export interface ActivityRow {
  icon: string;
  text: string;
  created_at: string;
}

export function addActivity(icon: string, text: string): Promise<void> {
  return invoke("add_activity", { icon, text });
}

export function listActivity(limit: number): Promise<ActivityRow[]> {
  return invoke("list_activity", { limit });
}

export function clearActivityLog(): Promise<void> {
  return invoke("clear_activity_log");
}

export interface MemoryRow {
  id: number;
  category: string;
  content: string;
  source_conversation_id: number | null;
  created_at: string;
}

export function saveMemory(category: string, content: string, sourceConversationId: number | null): Promise<MemoryRow> {
  return invoke("save_memory", { category, content, sourceConversationId });
}

export function listMemories(): Promise<MemoryRow[]> {
  return invoke("list_memories");
}

export function deleteMemory(id: number): Promise<void> {
  return invoke("delete_memory", { id });
}

export function deleteAllMemories(): Promise<void> {
  return invoke("delete_all_memories");
}

export interface MemorySavedPayload {
  id: number;
  content: string;
  created_at: string;
}

export function onMemorySaved(cb: (p: MemorySavedPayload) => void): Promise<UnlistenFn> {
  return listen<MemorySavedPayload>("memory:saved", (e) => cb(e.payload));
}

export interface ReminderSlots {
  text: string;
  when_label: string;
  remind_at: string | null;
}

export function parseReminder(text: string): Promise<ReminderSlots> {
  return invoke("parse_reminder", { text });
}

export function createReminder(text: string, whenLabel: string, remindAt: string | null): Promise<void> {
  return invoke("create_reminder", { text, whenLabel, remindAt });
}

export function searchFiles(scope: string, keyword: string): Promise<string[]> {
  return invoke("search_files", { scope, keyword });
}

export function createNote(content: string): Promise<string> {
  return invoke("create_note", { content });
}

export function smartHomeToggle(device: string, action: string, haUrl: string, haToken: string): Promise<void> {
  return invoke("smart_home_toggle", { device, action, haUrl, haToken });
}

export interface MockHaInfo {
  url: string;
  token: string;
}

export function startMockHomeAssistant(): Promise<MockHaInfo> {
  return invoke("start_mock_home_assistant");
}

export function testHomeAssistantConnection(haUrl: string, haToken: string): Promise<boolean> {
  return invoke("test_home_assistant_connection", { haUrl, haToken });
}

/** Phase 8C.3: the key is validated against the real OpenAI API and stored in the macOS Keychain
 *  by the backend — it is never held in frontend state and never round-trips back through IPC. */
export function saveOpenAIApiKey(apiKey: string): Promise<void> {
  return invoke("save_openai_api_key", { apiKey });
}

export function hasOpenAIApiKey(): Promise<boolean> {
  return invoke("has_openai_api_key");
}

export function clearOpenAIApiKey(): Promise<void> {
  return invoke("clear_openai_api_key");
}

/** `prompt` may be empty — the backend falls back to "Summarize this document(s)." */
export function discussDocuments(
  conversationId: number,
  paths: string[],
  prompt: string,
  model: string,
  replyLen: string,
  tone: string,
): Promise<string> {
  return invoke("discuss_documents", { conversationId, paths, prompt, model, replyLen, tone });
}

/** Must match FILE_MARKER in src-tauri/src/commands/documents.rs — legacy single-file rows. */
export const FILE_MARKER = "[[file]] ";
/** Must match FILES_MARKER in src-tauri/src/commands/documents.rs. */
export const FILES_MARKER = "[[files]] ";

export async function pickDocuments(): Promise<string[]> {
  const { open } = await import("@tauri-apps/plugin-dialog");
  const result = await open({ multiple: true, filters: [{ name: "Documents", extensions: ["pdf", "txt", "md"] }] });
  if (!result) return [];
  return Array.isArray(result) ? result : [result];
}

export async function pickFolder(): Promise<string | null> {
  const { open } = await import("@tauri-apps/plugin-dialog");
  const path = await open({ directory: true, multiple: false });
  return typeof path === "string" ? path : null;
}

export async function openPath(path: string): Promise<void> {
  const { openPath: open } = await import("@tauri-apps/plugin-opener");
  await open(path);
}

export async function openUrl(url: string): Promise<void> {
  const { openUrl: open } = await import("@tauri-apps/plugin-opener");
  await open(url);
}

export interface FileEntry {
  name: string;
  is_folder: boolean;
  category: string;
  size: number;
  modified: string;
  item_count: number | null;
}

export interface FolderListing {
  entries: FileEntry[];
  total_items: number;
  total_size: number;
  category_counts: [string, number][];
  summary_line: string;
}

export type SortField = "name" | "date" | "size" | "type";
export type SortDir = "asc" | "desc";

export function listDirectory(scope: string, relPath: string[], sortField: SortField, sortDir: SortDir): Promise<FolderListing> {
  return invoke("list_directory", { scope, relPath, sortField, sortDir });
}

export type ConnectorKey = "gmail" | "calendar" | "notion" | "notes";

export interface ConnectorRow {
  key: ConnectorKey;
  connected: boolean;
  scope: string | null;
  last_sync: string | null;
  summary: string | null;
  item_count: number;
}

export function listConnectors(): Promise<ConnectorRow[]> {
  return invoke("list_connectors");
}

export function disconnectConnector(key: ConnectorKey): Promise<void> {
  return invoke("disconnect_connector", { key });
}

export function connectNotion(token: string): Promise<ConnectorRow> {
  return invoke("connect_notion", { token });
}

export function syncNotes(folder: string | null): Promise<ConnectorRow> {
  return invoke("sync_notes", { folder });
}

/** Kicks off the loopback OAuth flow — resolves immediately; watch `onGmailOAuthStatus` for
 *  progress (opening_browser -> exchanging_code -> syncing -> done/error). */
export function startGmailOAuth(clientId: string, clientSecret: string): Promise<void> {
  return invoke("start_gmail_oauth", { clientId, clientSecret });
}

export function cancelGmailOAuth(): Promise<void> {
  return invoke("cancel_gmail_oauth");
}

export function syncGmailNow(): Promise<ConnectorRow> {
  return invoke("sync_gmail_now");
}

export interface GmailOAuthStatusPayload {
  status: "opening_browser" | "exchanging_code" | "syncing" | "done" | "error";
  authUrl?: string;
  row?: ConnectorRow;
  message?: string;
}

export function onGmailOAuthStatus(cb: (p: GmailOAuthStatusPayload) => void): Promise<UnlistenFn> {
  return listen<GmailOAuthStatusPayload>("gmail:oauth-status", (e) => cb(e.payload));
}

export interface GmailDraftProposal {
  thread_id: string;
  message_id_header: string;
  references_header: string | null;
  to: string;
  subject: string;
  body: string;
}

/** Resolves which synced email a "reply to ..." message refers to and drafts a reply body —
 *  nothing is sent to Gmail yet, this just returns a proposal for a confirm/cancel card. */
export function proposeGmailReply(message: string, model: string): Promise<GmailDraftProposal> {
  return invoke("propose_gmail_reply", { message, model });
}

/** Creates the draft in the user's real Gmail Drafts folder — only called after the user
 *  confirms the action card. Luna never sends email on its own. */
export function createGmailDraft(proposal: GmailDraftProposal): Promise<void> {
  return invoke("create_gmail_draft", { proposal });
}

export function whisperModelReady(): Promise<boolean> {
  return invoke("whisper_model_ready");
}

export function downloadWhisperModel(): Promise<void> {
  return invoke("download_whisper_model");
}

export function startRecording(): Promise<void> {
  return invoke("start_recording");
}

export function stopRecordingAndTranscribe(): Promise<string> {
  return invoke("stop_recording_and_transcribe");
}

export interface WhisperDownloadProgress {
  pct: number | null;
  done: boolean;
}

export function onWhisperDownloadProgress(cb: (p: WhisperDownloadProgress) => void): Promise<UnlistenFn> {
  return listen<WhisperDownloadProgress>("whisper:download-progress", (e) => cb(e.payload));
}

export interface PartialTranscriptPayload {
  text: string;
}

export function onPartialTranscript(cb: (p: PartialTranscriptPayload) => void): Promise<UnlistenFn> {
  return listen<PartialTranscriptPayload>("voice:partial-transcript", (e) => cb(e.payload));
}

export function speak(text: string): Promise<void> {
  return invoke("speak", { text });
}

/** Resolves only once the OS has actually finished saying `text` — use before starting the
 *  mic so recording doesn't miss the start of the user's reply. */
export function speakAndWait(text: string): Promise<void> {
  return invoke("speak_and_wait", { text });
}

export function stopSpeaking(): Promise<void> {
  return invoke("stop_speaking");
}

export function openOverlayWindow(): Promise<void> {
  return invoke("open_overlay_window");
}

export function closeOverlayWindow(): Promise<void> {
  return invoke("close_overlay_window");
}

export function axTrusted(): Promise<boolean> {
  return invoke("ax_trusted");
}

export function requestAxTrust(): Promise<boolean> {
  return invoke("request_ax_trust");
}

export interface GuidableWindow {
  pid: number;
  app_name: string;
  window_title: string;
}

export function listGuidableWindows(): Promise<GuidableWindow[]> {
  return invoke("list_guidable_windows");
}

/** Pass pid/windowTitle both null for "full screen" mode — Luna follows whatever window is
 *  currently focused instead of staying locked to one picked up front. `sessionId` is
 *  generated by the caller (see guidanceStore.ts) and echoed back on every `guidance:step`
 *  event so a caller that has moved on to a different session can recognize and ignore
 *  stale events from this one. */
export function startGuidance(sessionId: string, pid: number | null, windowTitle: string | null, goal: string): Promise<void> {
  return invoke("start_guidance", { sessionId, pid, windowTitle, goal });
}

export function stopGuidance(): Promise<void> {
  return invoke("stop_guidance");
}

export function setGuidancePaused(paused: boolean): Promise<void> {
  return invoke("set_guidance_paused", { paused });
}

export function setGuidanceMuted(muted: boolean): Promise<void> {
  return invoke("set_guidance_muted", { muted });
}

export function replayGuidance(): Promise<void> {
  return invoke("replay_guidance");
}

export interface GuidanceStepPayload {
  /** Identifies which session produced this step — compare against the caller's own active
   *  session id and discard the event if they don't match (the session has moved on). */
  session_id: string;
  say: string;
  hint: string;
  status: string;
  target_label: string;
}

export function onGuidanceStep(cb: (p: GuidanceStepPayload) => void): Promise<UnlistenFn> {
  return listen<GuidanceStepPayload>("guidance:step", (e) => cb(e.payload));
}

// ---- Live Share: explicit, on-demand visual guidance (Phase 7) ----
//
// `startGuidance`/`stopGuidance` above already start/stop the cheap, always-on Live Share
// observation chain (frontmost-app tracking → capture-source resolution → capture →
// screen-state) as a side effect — there is no separate "start Live Share" call. Everything
// below is the strictly-on-demand, expensive path: it never runs on its own, only in response
// to an explicit `requestVisualGuidance` call.

export interface BoundingBoxDto {
  x: number;
  y: number;
  width: number;
  height: number;
}

/** The minimum subset of a resolved AX target a future overlay needs — deliberately omits the
 *  AX role/label text (semantic screen content never crosses into the frontend). */
export interface ResolvedTargetDto {
  vision_request_id: number;
  stable_state_id: number;
  frame_sequence: number;
  bounds: BoundingBoxDto;
  confidence: number;
}

export type VisualGuidanceErrorKind =
  | "invalid_config"
  | "session_not_active"
  | "no_capture_source"
  | "capture_source_changed"
  | "observation_superseded"
  | "stable_screen_timeout"
  | "stable_screen_closed"
  | "screen_state_changed"
  | "vision_unavailable"
  | "vision_failed"
  | "ax_snapshot_failed"
  | "target_resolution_failed"
  | "observation_id_exhausted"
  | "geometry_failed";

/** Phase 8A: the display that owns the resolved target, plus the target's rectangle in that
 *  display's own local coordinate space — geometry metadata only, no rendering configuration.
 *  Nothing in Phase 8A consumes this on the frontend yet; it exists so a future overlay phase has
 *  somewhere correlated to read it from. */
export interface OverlayGeometryDto {
  display_id: number;
  display_global_bounds: BoundingBoxDto;
  target_local_bounds: BoundingBoxDto;
  scale_factor: number;
}

export type VisualGuidanceEventOutcome =
  /** `overlay_presented`: whether the native highlight actually succeeded — target resolution
   *  and overlay presentation are separate concerns (Phase 8C audit/fix). A `resolved` outcome
   *  with `overlay_presented: false` means the target was correctly identified but the native
   *  highlight failed to show; a future overlay phase should treat this distinctly from a
   *  successful presentation, not assume the highlight is visible just because the target
   *  resolved. */
  | { type: "resolved"; target: ResolvedTargetDto; overlay_geometry: OverlayGeometryDto; overlay_presented: boolean }
  | { type: "no_match"; best_confidence: number | null }
  | { type: "ambiguous"; best_confidence: number; second_confidence: number }
  | { type: "error"; kind: VisualGuidanceErrorKind };

export interface VisualGuidanceEvent {
  session_id: string;
  observation_request_id: number | null;
  outcome: VisualGuidanceEventOutcome;
}

/** `targetIntent` is already-targeted semantic text (e.g. `"Developer Mode"`) — this never
 *  extracts intent from freeform speech/text itself. Resolves to the observation's request id
 *  (or `null` if the request was rejected before an observation could start — e.g. no capture
 *  source yet); the full outcome always arrives separately via `onVisualGuidanceOutcome`. */
export function requestVisualGuidance(sessionId: string, targetIntent: string): Promise<number | null> {
  return invoke("request_visual_guidance", { sessionId, targetIntent });
}

export function onVisualGuidanceOutcome(cb: (p: VisualGuidanceEvent) => void): Promise<UnlistenFn> {
  return listen<VisualGuidanceEvent>("live-share:visual-guidance-outcome", (e) => cb(e.payload));
}

// ---- Live Share production session controller (Phase 9A/9A.5) ----
//
// `LiveShareSessionController` (Rust: `commands/live_share_session.rs`) is the authoritative
// owner of session lifecycle/goal/current-step state — these types mirror its `#[derive(Serialize)]`
// output exactly (`#[serde(rename_all = "snake_case")]` on every enum; struct fields are already
// snake_case in Rust, so no renaming applies to them). Do not hand-guess casing if the Rust side
// ever changes — re-derive from `live_share_session.rs` directly.

export type LiveShareSessionStatus = "starting" | "active" | "stopping" | "completed" | "failed" | "cancelled";

export type LiveShareStepStatus = "pending" | "requesting_visual_guidance" | "resolved" | "no_match" | "ambiguous" | "failed" | "cancelled";

/** Mirrors `LiveShareStepErrorKind` — safe, machine-readable failure reasons only, never a raw
 *  provider error string (which could carry semantic screen content). */
export type LiveShareStepErrorKind =
  | "vision_unavailable"
  | "enhanced_vision_key_missing"
  | "vision_failed"
  | "ax_snapshot_failed"
  | "target_resolution_failed"
  | "geometry_failed"
  | "no_capture_source"
  | "capture_source_changed"
  | "invalid_config"
  | "stable_screen_timeout"
  | "stable_screen_closed"
  | "screen_state_changed"
  | "observation_id_exhausted"
  | "overlay_presentation_failed";

export interface LiveShareStepSnapshot {
  step_id: number;
  instruction: string;
  target_intent: string;
  status: LiveShareStepStatus;
}

/** The authoritative session snapshot — never carries an API key, screenshot bytes, or raw AX
 *  tree (see `LiveShareSessionSnapshot` in `live_share_session.rs`). `goal`/`instruction`/
 *  `target_intent` are safe to hold in frontend state (the frontend supplied them itself) but
 *  must never be written to a log line — see `ERROR MAPPING`/`ACTIVITY LOGGING` in the Phase
 *  9A.5 report. */
export interface LiveShareSessionSnapshot {
  session_id: string;
  goal: string;
  status: LiveShareSessionStatus;
  current_step: LiveShareStepSnapshot | null;
  last_error_kind: LiveShareStepErrorKind | null;
}

/** Starts (or, for a repeated call with the same `sessionId`, restarts) the one production Live
 *  Share session — establishes the real `GuidanceRegistry` voice session and starts the cheap
 *  Live Share observation chain, exactly as `startGuidance` always has (this now calls the same
 *  shared Rust helper `startGuidance` does), then returns the committed snapshot once the
 *  controller has marked it Active (or superseded — see `LiveShareSessionController::start_session`).
 *  `pid`/`windowTitle` both `null` means "full screen" mode, matching `startGuidance`. */
export function startLiveShareSession(sessionId: string, goal: string, pid: number | null, windowTitle: string | null): Promise<LiveShareSessionSnapshot> {
  return invoke("start_live_share_session", { sessionId, goal, pid, windowTitle });
}

/** Cheap pre-flight: is a vision-capable Ollama model installed? Live Share's automatic pipeline
 *  cannot make progress without one — call this before starting a backend session so a missing
 *  model produces a clear one-time message instead of a silently-stuck session. */
export function liveShareVisionReady(): Promise<boolean> {
  return invoke("live_share_vision_ready");
}

/** Rehydrates the current backend-authoritative snapshot, e.g. after a frontend reload — never
 *  polled; call once when the store initializes. Resolves `null` if no session is active. */
export function getLiveShareSession(): Promise<LiveShareSessionSnapshot | null> {
  return invoke("get_live_share_session");
}

/** User-initiated stop — always resolves to a `cancelled` terminal snapshot (or `null` if
 *  `sessionId` was already not the controller's active session, e.g. a stale/duplicate call). */
export function stopLiveShareSession(sessionId: string): Promise<LiveShareSessionSnapshot | null> {
  return invoke("stop_live_share_session", { sessionId });
}

/** Explicit, caller-decided completion seam — Phase 9A.5 does not call this automatically from
 *  any production UI; it exists so a future (Phase 9C) caller has a correct integration point. */
export function completeLiveShareSession(sessionId: string): Promise<LiveShareSessionSnapshot | null> {
  return invoke("complete_live_share_session", { sessionId });
}

/** Fires on every committed session-lifecycle transition (Starting/Active/new step/step outcome/
 *  Stopping/Completed/Failed/Cancelled) — never on a capture frame or stable-state reconfirmation.
 *  Always compare `payload.session_id` against the caller's own expected session id before
 *  applying it; a session the caller has already moved on from can still emit a late event. */
export function onLiveShareSession(cb: (snapshot: LiveShareSessionSnapshot) => void): Promise<UnlistenFn> {
  return listen<LiveShareSessionSnapshot>("live-share:session", (e) => cb(e.payload));
}

// ---------------------------------------------------------------------------------------------
// Live Share 2.0 — voice-first, native-picker, OpenAI Realtime flow.
//
// Deliberately separate from the section above (the old goal-first `LiveShareSessionController`)
// — mirrors `commands::live_share_voice` (Rust) being a standalone file from
// `commands::live_share_session`. Nothing here talks to the old pipeline and nothing there talks
// to this one. Types are hand-mirrored from `live_share::voice_session::state` /
// `commands::live_share_voice` — if the Rust shape changes, re-derive from there directly.

export type LiveSharePhase = "selecting_source" | "connecting" | "active" | "stopping" | "stopped" | "failed";
export type LiveShareActivity = "listening" | "thinking" | "speaking";
export type LiveShareTaskState = "idle" | "guiding" | "awaiting_follow_up";

/** Phase 9G: the one authoritative UX status, computed in Rust by
 *  `live_share::voice_session::presentation::presentation_state` from `phase`/`activity`/
 *  `task_state` plus capture-recovery/overlay facts the frontend never sees directly. Render
 *  this; never re-derive status from `phase`/`activity`/`task_state` combinations client-side. */
export type LiveSharePresentation =
  | "idle"
  | "selecting_source"
  | "connecting"
  | "ready"
  | "listening"
  | "thinking"
  | "speaking"
  | "guiding"
  | "recovering_capture"
  | "ending"
  | "failed";

export interface VoiceSessionSnapshot {
  session_id: string;
  generation: number;
  phase: LiveSharePhase;
  activity: LiveShareActivity;
  task_state: LiveShareTaskState;
  presentation: LiveSharePresentation;
}

export type StartVoiceLiveShareOutcome =
  | { kind: "Started"; session_id: string }
  | { kind: "Cancelled" }
  | { kind: "MissingApiKey" }
  | { kind: "PermissionDenied"; permission: string }
  | { kind: "Failed"; message: string };

/** Presents the native macOS screen/window picker and, on a real selection, starts sharing and
 *  the OpenAI Realtime voice session immediately — no second confirmation step. `Cancelled` is a
 *  normal user action, never an error; callers must not show a toast or flash any LIVE state for
 *  it. */
export function startLiveShareV2(): Promise<StartVoiceLiveShareOutcome> {
  return invoke("start_live_share_v2");
}

/** Phase 9G: deep-links into System Settings' Privacy & Security pane. `pane` must be exactly
 *  `"screen_recording"` or `"microphone"` — the Rust command rejects anything else outright. */
export function openPrivacySettings(pane: "screen_recording" | "microphone"): Promise<void> {
  return invoke("open_privacy_settings", { pane });
}

/** Immediate manual stop, safe from any state (including mid-goodbye). Idempotent. */
export function stopLiveShareV2(): Promise<void> {
  return invoke("stop_live_share_v2");
}

export function getLiveShareV2Snapshot(): Promise<VoiceSessionSnapshot | null> {
  return invoke("get_live_share_v2_snapshot");
}

/** Whether Live Share 2.0 can be started right now (an OpenAI key is configured). */
export function liveShareV2Ready(): Promise<boolean> {
  return invoke("live_share_v2_ready");
}

/** Fires on every session phase/activity/task-state transition — metadata only, never audio,
 *  screenshots, or conversation content. */
export function onLiveShareV2State(cb: (snapshot: VoiceSessionSnapshot) => void): Promise<UnlistenFn> {
  return listen<VoiceSessionSnapshot>("live-share:v2-state", (e) => cb(e.payload));
}

/** Phase 9F.S3: fires at most once per Live Share 2.0 session, only if bounded capture-source
 *  recovery was exhausted (the picked window/display could not be found again) — carries no
 *  payload beyond the event itself, never a window title or other identity. */
export function onLiveShareV2CaptureLost(cb: () => void): Promise<UnlistenFn> {
  return listen("live-share:v2-capture-lost", () => cb());
}

export interface LiveShareInputLevelPayload {
  session_id: string;
  generation: number;
  /** Already clamped to 0.0..=1.0 by `InputEnergyProbe::recent_level` — never raw PCM, never
   *  unbounded. Throttled to ~15 Hz on the Rust side. */
  level: number;
}

/** Phase 9G: throttled (~15 Hz) mic-input level for the Listening/Ready waveform only. Consumers
 *  must ignore any payload whose `generation` is older than the current session's — the backend
 *  does not filter this itself beyond "only while this session is Active." */
export function onLiveShareV2InputLevel(cb: (payload: LiveShareInputLevelPayload) => void): Promise<UnlistenFn> {
  return listen<LiveShareInputLevelPayload>("live-share:v2-input-level", (e) => cb(e.payload));
}

/** The Realtime voices Luna genuinely supports — single source of truth is the Rust
 *  `openai_realtime::SUPPORTED_VOICES` constant this simply reflects. */
export function listLiveShareVoices(): Promise<string[]> {
  return invoke("list_live_share_voices");
}

export function getLiveShareVoice(): Promise<string> {
  return invoke("get_live_share_voice");
}

export function setLiveShareVoice(voice: string): Promise<void> {
  return invoke("set_live_share_voice", { voice });
}

/** Synthesizes and plays a short sample sentence in `voice` — same `/v1/audio/speech`
 *  mechanism the Realtime API's voice roster is drawn from. Rejects while a Live Share session
 *  is active (device contention) with a clear message. */
export function previewLiveShareVoice(voice: string): Promise<void> {
  return invoke("preview_live_share_voice", { voice });
}

export function cancelVoicePreview(): Promise<void> {
  return invoke("cancel_voice_preview");
}

export interface CategoryCount {
  category: string;
  count: number;
}

export interface WorkmodeSkippedFile {
  name: string;
  reason: string;
}

export interface WorkmodeScanSummary {
  root: string;
  total_files: number;
  category_counts: CategoryCount[];
  skipped: WorkmodeSkippedFile[];
}

export function workmodeScan(root: string): Promise<WorkmodeScanSummary> {
  return invoke("workmode_scan", { root });
}

export type WorkmodeMode = "preview" | "auto";

export interface PlannedOp {
  kind: "mkdir" | "move";
  src: string | null;
  dst: string;
}

export interface SkippedPlan {
  name: string;
  reason: string;
}

export interface WorkmodePlanResponse {
  session_id: number;
  root: string;
  ops: PlannedOp[];
  skipped: SkippedPlan[];
}

export function workmodePlan(root: string, request: string, mode: WorkmodeMode): Promise<WorkmodePlanResponse> {
  return invoke("workmode_plan", { root, request, mode });
}

export interface SkippedOp {
  kind: string;
  src: string | null;
  dst: string;
  reason: string;
}

export interface WorkmodeExecutionSummary {
  folders_created: number;
  files_moved: number;
  skipped: SkippedOp[];
}

export function workmodeExecute(sessionId: number): Promise<WorkmodeExecutionSummary> {
  return invoke("workmode_execute", { sessionId });
}

// ---- Skill Engine (Phase 10) ----

export type SkillRiskLevel = "read_only" | "reversible" | "destructive";

export interface SkillMetadata {
  name: string;
  description: string;
  category: string;
  risk: SkillRiskLevel;
  permission: { category: string };
  input_schema: unknown;
  reversible: boolean;
  platforms: { macos: boolean; windows: boolean };
}

export type SkillRunMode = "auto" | "preview";

export interface SkillOutcome {
  status: "success" | "partial";
  human_summary: string;
  data: unknown;
  effects: { kind: string; description: string }[];
}

/** `skills::result::SkillError`'s wire shape — adjacently tagged (`{kind, data}`) since the
 *  verification-fixes pass (that Rust type's own doc comment has the full story: the previous
 *  internally-tagged representation couldn't serialize a newtype-of-scalar variant like
 *  `PermissionDenied(String)` at all, so this shape never actually reached the frontend before —
 *  any code that received a step error was seeing a raw serde panic message, not real data).
 *  `data` is a bare string for most variants, an object for struct-like ones (e.g.
 *  `permission_revoked`), or absent for unit variants (`cancelled`, `platform_unsupported`) — see
 *  `skillErrorPresentation` (`src/lib/skillErrors.ts`) for the full kind-by-kind mapping to
 *  friendly copy. Never render this shape directly to the user. */
export interface SkillErrorPayload {
  kind: string;
  data?: unknown;
}

export interface SkillStepResult {
  seq: number;
  skill_name: string;
  /** planned | running | done | verified | failed | skipped | cancelled | awaiting_user | interrupted */
  status: string;
  outcome: SkillOutcome | null;
  error: SkillErrorPayload | null;
  /** How many recovery attempts this step went through before reaching `status`. */
  attempts: number;
  /** Whether this `awaiting_user` step passed the `Replan` guard (11H) — only ever `true` when
   *  `status === "awaiting_user"`; gates whether a "Replan" affordance should be shown. */
  replan_eligible: boolean;
  /** "ReadOnly" | "Reversible" | "Destructive" (12F) — populated when this `StepResult` came from
   *  `skillGetRun` (so a Preview-mode plan can show risk before approval); `null` on the live
   *  per-step event path. */
  risk: string | null;
}

/** 12H — holistic "does the overall goal look accomplished" check, distinct from each step's own
 *  verification. Only ever populated on the `SkillRunSummary` returned right after a successful
 *  run finishes (`skillRunPlan`/`skillResume`'s response, or `plan()`'s own auto-mode fetch) —
 *  `null` everywhere else (including a later `skillGetRun` re-fetch), since it's advisory and not
 *  worth recomputing on every reload. */
export interface SkillGoalVerification {
  achieved: boolean;
  reason: string;
}

export interface SkillRunSummary {
  run_id: number;
  status: string;
  steps: SkillStepResult[];
  goal_verification: SkillGoalVerification | null;
}

/** Discovery — every registered skill's metadata. */
export function skillList(): Promise<SkillMetadata[]> {
  return invoke("skill_list");
}

export function skillDescribe(name: string): Promise<SkillMetadata> {
  return invoke("skill_describe", { name });
}

/** Machine-readable reason a planner-stage refusal happened (Phase 12.2J) — mirrors
 *  `skills::result::UnsupportedReasonCode` exactly, following this codebase's established
 *  Rust-enum-to-TS-string-literal convention (see `SkillRiskLevel`/`SkillRunMode` below). Lets the
 *  UI branch on *why* without parsing `reason`'s free-text prose. */
export type UnsupportedReasonCode = "no_capability" | "ambiguous_intent" | "low_confidence";

/** What `skillPlan` resolves to: either a journaled run, (12A) a clarifying question, or (Phase
 *  12.1) an honest declaration that none of Luna's capabilities cover the request — the UI should
 *  surface either of the latter two instead of guessing or silently failing. */
export type SkillPlanOutcome =
  | { kind: "planned"; run_id: number }
  | { kind: "needs_clarification"; question: string }
  | { kind: "unsupported"; reason: string; code: UnsupportedReasonCode };

/** Local-Ollama planning over the closed capability vocabulary. Intent Analysis (12A) runs first
 *  on the backend — an ambiguous request resolves to `needs_clarification` with no run journaled
 *  at all. Otherwise: Preview mode journals the plan only (call `skillRunPlan` after the user
 *  approves); Auto mode journals and executes immediately. `alreadyClarified` (Phase 12.2B) should
 *  be `true` only when re-submitting a request that already went through one clarification round —
 *  see `skillStore.ts`'s `answerClarification` for the only caller that ever sets it. */
export function skillPlan(request: string, mode: SkillRunMode, alreadyClarified: boolean = false): Promise<SkillPlanOutcome> {
  return invoke("skill_plan", { request, mode, alreadyClarified });
}

/** Runs (or, in Preview mode, only journals) a single named skill directly — bypasses the
 *  planner/Capability Layer, for direct invocation. */
export function skillRun(name: string, inputJson: unknown, mode: SkillRunMode): Promise<number> {
  return invoke("skill_run", { name, inputJson, mode });
}

/** Executes an already-journaled run — a Preview-mode plan the user has approved, or a
 *  single-skill plan journaled but not yet run. */
export function skillRunPlan(runId: number): Promise<SkillRunSummary> {
  return invoke("skill_run_plan", { runId });
}

export function skillCancel(runId: number): Promise<boolean> {
  return invoke("skill_cancel", { runId });
}

export function skillGetRun(runId: number): Promise<SkillRunSummary> {
  return invoke("skill_get_run", { runId });
}

export type SkillResumeDecision = "continue" | "cancel" | "fail" | "replan";

/** Resumes a run paused `awaiting_user` — the only way out of that state. `"replan"` is only
 *  valid when the paused step's `replan_eligible` is true (11H); the backend re-checks this
 *  regardless of what the caller believes. */
export function skillResume(runId: number, decision: SkillResumeDecision): Promise<SkillRunSummary> {
  return invoke("skill_resume", { runId, decision });
}

export interface SkillStepPayload {
  /** Identifies which run produced this step — compare against the caller's own tracked run id
   *  and discard the event if they don't match (the run has moved on). */
  run_id: number;
  seq: number;
  skill_name: string;
  status: string;
  human_summary: string | null;
  error: string | null;
}

export function onSkillStep(cb: (p: SkillStepPayload) => void): Promise<UnlistenFn> {
  return listen<SkillStepPayload>("skill:step", (e) => cb(e.payload));
}

/** A run-level progress aggregate — emitted on every state-machine transition (not just step
 *  transitions: before a step starts, on each retry attempt mid-step, after it finishes, and once
 *  more with the run's final state). See `docs/skill-runtime-reliability.md` §9. */
export interface SkillProgressPayload {
  execution_id: string;
  run_id: number;
  /** running | done | verified | failed | awaiting_user | cancelled | interrupted */
  state: string;
  current_seq: number | null;
  current_skill: string | null;
  total_steps: number;
  completed_steps: number;
  remaining_steps: number;
  elapsed_ms: number;
  retry_count: number;
  waiting_reason: string | null;
  /** `completed_steps / total_steps`, refined by the current step's own progress if known. */
  estimated_fraction: number;
}

export function onSkillProgress(cb: (p: SkillProgressPayload) => void): Promise<UnlistenFn> {
  return listen<SkillProgressPayload>("skill:progress", (e) => cb(e.payload));
}
