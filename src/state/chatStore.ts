import { create } from "zustand";
import type { IconName } from "../components/Icon";
import {
  type ChatMessageRow,
  type Conversation,
  createConversation,
  createGmailDraft,
  createNote,
  createReminder,
  deleteConversation as deleteConversationIpc,
  discussDocuments,
  FILE_MARKER,
  FILES_MARKER,
  type GmailDraftProposal,
  getMessages,
  listConversations,
  onChatToken,
  parseReminder,
  proposeGmailReply,
  searchFiles,
  sendMessage,
  smartHomeToggle,
} from "../lib/ipc";
import { currentModelId, useAppStore } from "./appStore";
import { usePermissionStore } from "./permissionStore";
import { useToastStore } from "./toastStore";

interface ActionLine {
  k: string;
  v: string;
}

type ReminderParams = { kind: "reminder"; text: string; whenLabel: string; remindAt: string | null };
type SmartHomeParams = { kind: "smart_home"; device: string; action: string };
type GmailDraftParams = { kind: "gmail_draft"; proposal: GmailDraftProposal };
type ActionParams = ReminderParams | SmartHomeParams | GmailDraftParams;

export type DisplayMessage =
  | { id: number | string; kind: "user"; content: string; files?: string[] }
  | { id: number | string; kind: "assistant"; content: string; streaming?: boolean }
  | { id: number | string; kind: "success"; content: string }
  | { id: number | string; kind: "files"; files: string[] }
  | {
      id: number | string;
      kind: "action";
      icon: IconName;
      title: string;
      badge: string;
      lines: ActionLine[];
      status: "pending" | "done" | "cancelled";
      params: ActionParams;
    };

function toDisplayMessages(rows: ChatMessageRow[]): DisplayMessage[] {
  return rows
    .filter((m): m is ChatMessageRow & { role: "user" | "assistant" } => m.role === "user" || m.role === "assistant")
    .map((m) => {
      if (m.role === "user" && m.content.startsWith(FILES_MARKER)) {
        const rest = m.content.slice(FILES_MARKER.length);
        const nl = rest.indexOf("\n");
        const labels = (nl === -1 ? rest : rest.slice(0, nl)).split("||");
        const prompt = nl === -1 ? "" : rest.slice(nl + 1);
        return { id: m.id, kind: "user" as const, content: prompt, files: labels };
      }
      if (m.role === "user" && m.content.startsWith(FILE_MARKER)) {
        return { id: m.id, kind: "user" as const, content: "", files: [m.content.slice(FILE_MARKER.length)] };
      }
      return { id: m.id, kind: m.role, content: m.content };
    });
}

interface ChatState {
  conversations: Conversation[];
  activeConversationId: number | null;
  messages: DisplayMessage[];
  input: string;
  isStreaming: boolean;
  pendingAttachments: string[];

  loadConversations: () => Promise<void>;
  selectConversation: (id: number) => Promise<void>;
  newConversation: () => void;
  deleteConversation: (id: number) => Promise<void>;
  setInput: (v: string) => void;
  send: (asstName: string, forcedText?: string) => Promise<void>;
  attachDocuments: (paths: string[]) => void;
  removeAttachment: (path: string) => void;
  sendWithDocuments: (promptText: string) => Promise<void>;
  confirmAction: (id: number | string) => Promise<void>;
  cancelAction: (id: number | string) => void;
}

let tokenUnlisten: (() => void) | undefined;
const uid = () => `local-${Date.now()}-${Math.random()}`;

const STOPWORDS = new Set(["find", "my", "search", "for", "the", "a", "an", "please", "can", "you", "me"]);
function extractKeyword(text: string): string {
  const words = text
    .toLowerCase()
    .replace(/[^a-z0-9\s]/g, "")
    .split(/\s+/)
    .filter((w) => w && !STOPWORDS.has(w));
  return words.join(" ").trim();
}

export const useChatStore = create<ChatState>((set, get) => ({
  conversations: [],
  activeConversationId: null,
  messages: [],
  input: "",
  isStreaming: false,
  pendingAttachments: [],

  loadConversations: async () => {
    const conversations = await listConversations();
    set({ conversations });
  },

  selectConversation: async (id) => {
    const rows = await getMessages(id);
    const messages = toDisplayMessages(rows);
    set({ activeConversationId: id, messages });
  },

  newConversation: () => {
    set({ activeConversationId: null, messages: [] });
  },

  deleteConversation: async (id) => {
    try {
      await deleteConversationIpc(id);
    } catch (e) {
      useToastStore.getState().show("x", "Couldn't delete chat", String(e));
      return;
    }
    set((s) => ({
      conversations: s.conversations.filter((c) => c.id !== id),
      ...(s.activeConversationId === id ? { activeConversationId: null, messages: [] } : {}),
    }));
  },

  setInput: (input) => set({ input }),

  send: async (asstName, forcedText) => {
    if (get().pendingAttachments.length > 0) {
      return get().sendWithDocuments((forcedText ?? get().input).trim());
    }
    const text = (forcedText ?? get().input).trim();
    if (!text || get().isStreaming) return;
    set({ input: "" });
    set((s) => ({ messages: [...s.messages, { id: uid(), kind: "user", content: text }] }));

    const lc = text.toLowerCase();

    if (lc.includes("remind")) {
      const slots = await parseReminder(text);
      set((s) => ({
        messages: [
          ...s.messages,
          { id: uid(), kind: "assistant", content: "Sure — here's what I'll do. Confirm and I'll set it up:" },
          {
            id: uid(),
            kind: "action",
            icon: "bell",
            title: "Create reminder",
            badge: "needs confirm",
            status: "pending",
            lines: [
              { k: "reminder", v: `"${slots.text}"` },
              { k: "when", v: slots.when_label },
              { k: "via", v: "OS notification" },
            ],
            params: { kind: "reminder", text: slots.text, whenLabel: slots.when_label, remindAt: slots.remind_at },
          },
        ],
      }));
      return;
    }

    if (lc.includes("draft") || /reply to/i.test(text)) {
      try {
        const proposal = await proposeGmailReply(text, currentModelId());
        set((s) => ({
          messages: [
            ...s.messages,
            { id: uid(), kind: "assistant", content: "Here's a draft reply — review it and confirm to save it to your Gmail Drafts. I never send email automatically." },
            {
              id: uid(),
              kind: "action",
              icon: "mail",
              title: "Draft Gmail reply",
              badge: "needs confirm",
              status: "pending",
              lines: [
                { k: "to", v: proposal.to },
                { k: "subject", v: proposal.subject },
                { k: "body", v: proposal.body },
              ],
              params: { kind: "gmail_draft", proposal },
            },
          ],
        }));
      } catch (e) {
        set((s) => ({ messages: [...s.messages, { id: uid(), kind: "assistant", content: `I couldn't draft that reply: ${String(e)}` }] }));
      }
      return;
    }

    if (lc.includes("find") || lc.includes("search") || lc.includes("resume")) {
      const scope = "~/Documents";
      const allowed = await usePermissionStore.getState().request("files", scope, "search files");
      if (!allowed) {
        set((s) => ({
          messages: [...s.messages, { id: uid(), kind: "assistant", content: "No problem — I won't touch your files. You can grant access later from the Privacy dashboard." }],
        }));
        return;
      }
      const keyword = extractKeyword(text) || "resume";
      try {
        const files = await searchFiles(scope, keyword);
        set((s) => ({
          messages: [
            ...s.messages,
            { id: uid(), kind: "assistant", content: `Found ${files.length} file${files.length === 1 ? "" : "s"} matching "${keyword}" in ${scope}:` },
            { id: uid(), kind: "files", files },
          ],
        }));
      } catch (e) {
        useToastStore.getState().show("x", "Search failed", String(e));
      }
      return;
    }

    // Only an explicit save/write imperative should create a note — a bare "note" substring
    // match also fired on questions like "when did I last write a note?", silently saving the
    // question itself as a new note instead of answering it.
    const isQuestion = /\?\s*$/.test(text) || /^(what|when|where|who|why|how|is|are|do|does|did|can|could|show|list|tell)\b/i.test(lc);
    const noteCreateMatch = !isQuestion && (/^note\b/i.test(text) || /\b(save|write|create|add|jot down|make)\b.*\bnote\b/i.test(lc));
    if (noteCreateMatch) {
      try {
        const filename = await createNote(text);
        set((s) => ({ messages: [...s.messages, { id: uid(), kind: "success", content: `Saved note: ${filename}` }] }));
      } catch (e) {
        useToastStore.getState().show("x", "Couldn't save note", String(e));
      }
      return;
    }

    if (lc.includes("light") || lc.includes("lamp")) {
      set((s) => ({
        messages: [
          ...s.messages,
          { id: uid(), kind: "assistant", content: "That one touches the real world, so I need a confirm first:" },
          {
            id: uid(),
            kind: "action",
            icon: "bulb",
            title: "Smart home action",
            badge: "Home Assistant",
            status: "pending",
            lines: [
              { k: "device", v: "light.living_room" },
              { k: "action", v: "turn_on" },
            ],
            params: { kind: "smart_home", device: "light.living_room", action: "turn_on" },
          },
        ],
      }));
      return;
    }

    let conversationId = get().activeConversationId;
    if (conversationId == null) {
      const convo = await createConversation();
      conversationId = convo.id;
      set((s) => ({ conversations: [convo, ...s.conversations], activeConversationId: conversationId }));
    }

    const assistantMsgId = uid();
    set((s) => ({ messages: [...s.messages, { id: assistantMsgId, kind: "assistant", content: "", streaming: true }], isStreaming: true }));

    tokenUnlisten?.();
    tokenUnlisten = await onChatToken((p) => {
      set((s) => ({
        messages: s.messages.map((m) => (m.id === assistantMsgId && m.kind === "assistant" ? { ...m, content: m.content + p.token } : m)),
      }));
    });

    try {
      const { replyLen, tone } = useAppStore.getState();
      await sendMessage(conversationId, text, asstName, currentModelId(), replyLen, tone);
      const rows = await getMessages(conversationId);
      set((s) => ({
        messages: [...s.messages.filter((m) => m.kind !== "user" && m.kind !== "assistant"), ...toDisplayMessages(rows)],
        isStreaming: false,
      }));
      void get().loadConversations();
    } catch (e) {
      useToastStore.getState().show("x", "Message failed", String(e));
      set((s) => ({ messages: s.messages.filter((m) => m.id !== assistantMsgId), isStreaming: false }));
    } finally {
      tokenUnlisten?.();
      tokenUnlisten = undefined;
    }
  },

  attachDocuments: (paths) => {
    set((s) => {
      const existing = new Set(s.pendingAttachments);
      const added = paths.filter((p) => !existing.has(p));
      return { pendingAttachments: [...s.pendingAttachments, ...added] };
    });
  },

  removeAttachment: (path) => {
    set((s) => ({ pendingAttachments: s.pendingAttachments.filter((p) => p !== path) }));
  },

  sendWithDocuments: async (promptText) => {
    if (get().isStreaming) return;
    const attachments = get().pendingAttachments;
    if (attachments.length === 0) return;
    set({ input: "", pendingAttachments: [] });

    const labels = attachments.map((p) => p.split(/[/\\]/).pop() ?? p);
    set((s) => ({ messages: [...s.messages, { id: uid(), kind: "user", content: promptText, files: labels }] }));

    let conversationId = get().activeConversationId;
    if (conversationId == null) {
      const convo = await createConversation();
      conversationId = convo.id;
      set((s) => ({ conversations: [convo, ...s.conversations], activeConversationId: conversationId }));
    }

    const assistantMsgId = uid();
    set((s) => ({ messages: [...s.messages, { id: assistantMsgId, kind: "assistant", content: "", streaming: true }], isStreaming: true }));

    tokenUnlisten?.();
    tokenUnlisten = await onChatToken((p) => {
      set((s) => ({
        messages: s.messages.map((m) => (m.id === assistantMsgId && m.kind === "assistant" ? { ...m, content: m.content + p.token } : m)),
      }));
    });

    try {
      const { replyLen, tone } = useAppStore.getState();
      await discussDocuments(conversationId, attachments, promptText, currentModelId(), replyLen, tone);
      const rows = await getMessages(conversationId);
      set((s) => ({
        messages: [...s.messages.filter((m) => m.kind !== "user" && m.kind !== "assistant"), ...toDisplayMessages(rows)],
        isStreaming: false,
      }));
      void get().loadConversations();
    } catch (e) {
      useToastStore.getState().show("x", "Couldn't process document(s)", String(e));
      set((s) => ({ messages: s.messages.filter((m) => m.id !== assistantMsgId), isStreaming: false }));
    } finally {
      tokenUnlisten?.();
      tokenUnlisten = undefined;
    }
  },

  confirmAction: async (id) => {
    const msg = get().messages.find((m) => m.id === id);
    if (!msg || msg.kind !== "action") return;

    if (msg.params.kind === "reminder") {
      try {
        await createReminder(msg.params.text, msg.params.whenLabel, msg.params.remindAt);
        set((s) => ({
          messages: [
            ...s.messages.map((m) => (m.id === id ? { ...m, status: "done" as const } : m)),
            { id: uid(), kind: "success", content: `Reminder created for ${msg.params.kind === "reminder" ? msg.params.whenLabel : ""}` },
          ],
        }));
        useToastStore.getState().show("bell", "Reminder set", `"${msg.params.text}" — ${msg.params.whenLabel}`);
      } catch (e) {
        useToastStore.getState().show("x", "Couldn't create reminder", String(e));
      }
    } else if (msg.params.kind === "smart_home") {
      try {
        const { haUrl, haToken } = useAppStore.getState();
        await smartHomeToggle(msg.params.device, msg.params.action, haUrl, haToken);
        set((s) => ({
          messages: [
            ...s.messages.map((m) => (m.id === id ? { ...m, status: "done" as const } : m)),
            { id: uid(), kind: "success", content: "Living room lights are on" },
          ],
        }));
        useToastStore.getState().show("bulb", "Lights on", `${msg.params.device} via Home Assistant`);
      } catch (e) {
        set((s) => ({ messages: s.messages.map((m) => (m.id === id ? { ...m, status: "cancelled" as const } : m)) }));
        useToastStore.getState().show("bulb", "Smart home not connected", String(e));
      }
    } else {
      try {
        await createGmailDraft(msg.params.proposal);
        set((s) => ({
          messages: [
            ...s.messages.map((m) => (m.id === id ? { ...m, status: "done" as const } : m)),
            { id: uid(), kind: "success", content: "Draft saved to Gmail — nothing was sent." },
          ],
        }));
        useToastStore.getState().show("mail", "Draft saved", "Check your Gmail Drafts folder to review and send it yourself.");
      } catch (e) {
        set((s) => ({ messages: s.messages.map((m) => (m.id === id ? { ...m, status: "cancelled" as const } : m)) }));
        useToastStore.getState().show("x", "Couldn't save draft", String(e));
      }
    }
  },

  cancelAction: (id) => {
    set((s) => ({ messages: s.messages.map((m) => (m.id === id ? { ...m, status: "cancelled" as const } : m)) }));
  },
}));
