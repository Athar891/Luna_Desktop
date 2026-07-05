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

export function smartHomeToggle(device: string, action: string): Promise<void> {
  return invoke("smart_home_toggle", { device, action });
}

export function summarizeDocument(conversationId: number, path: string, model: string): Promise<string> {
  return invoke("summarize_document", { conversationId, path, model });
}

/** Must match FILE_MARKER in src-tauri/src/commands/documents.rs. */
export const FILE_MARKER = "[[file]] ";

export async function pickDocument(): Promise<string | null> {
  const { open } = await import("@tauri-apps/plugin-dialog");
  const path = await open({ multiple: false, filters: [{ name: "Documents", extensions: ["pdf", "txt", "md"] }] });
  return typeof path === "string" ? path : null;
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
