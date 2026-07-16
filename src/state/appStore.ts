import { create } from "zustand";
import { getAllSettings, ollamaPullModel, ollamaStatus, setSetting } from "../lib/ipc";
import { DEFAULT_MODEL, MODEL_LABELS, type ModelLabel } from "../lib/constants";
import { useToastStore } from "./toastStore";

export type Phase = "onboarding" | "app";
export type View = "chat" | "files" | "connectors" | "memory" | "privacy" | "settings" | "workmode" | "skills";
export type Theme = "light" | "dark";
export type ReplyLen = "Short" | "Medium" | "Long";
export type Tone = "Formal" | "Casual" | "Playful";
/** Phase 8C.2: explicit Live Share vision routing — "local" (on-device Ollama, private, free) or
 *  "enhanced" (cloud OpenAI, requires a stored API key). Persisted like any other preference
 *  (`vision_mode` in the plaintext settings table) — the key itself never lives here. */
export type VisionMode = "local" | "enhanced";

interface AppState {
  hydrated: boolean;
  phase: Phase;
  view: View;
  theme: Theme;
  userName: string;
  asstName: string;
  railOpen: boolean;
  sidebarOpen: boolean;
  replyLen: ReplyLen;
  tone: Tone;
  modelLabel: ModelLabel;
  haUrl: string;
  haToken: string;
  internetOn: boolean;
  visionMode: VisionMode;

  hydrate: () => Promise<void>;
  setInternetOn: (on: boolean) => void;
  setPhase: (p: Phase, persist?: boolean) => void;
  setView: (v: View) => void;
  toggleTheme: () => void;
  setTheme: (t: Theme) => void;
  setUserName: (n: string) => void;
  setAsstName: (n: string) => void;
  toggleRail: () => void;
  toggleSidebar: () => void;
  setReplyLen: (v: ReplyLen) => void;
  setTone: (v: Tone) => void;
  setModelLabel: (v: ModelLabel) => Promise<void>;
  setHaUrl: (v: string) => void;
  setHaToken: (v: string) => void;
  setVisionMode: (v: VisionMode) => void;
}

export const useAppStore = create<AppState>((set, get) => ({
  hydrated: false,
  phase: "onboarding",
  view: "chat",
  theme: "dark",
  userName: "Alex",
  asstName: "Luna",
  railOpen: true,
  sidebarOpen: true,
  replyLen: "Short",
  tone: "Casual",
  modelLabel: "Phi-3-mini",
  haUrl: "http://homeassistant.local:8123",
  haToken: "",
  internetOn: false,
  visionMode: "local",

  hydrate: async () => {
    const s = await getAllSettings();
    const modelLabel = (Object.keys(MODEL_LABELS) as ModelLabel[]).find((l) => MODEL_LABELS[l] === s.model) ?? "Phi-3-mini";
    set({
      phase: s.onboarding_complete === "true" ? "app" : "onboarding",
      theme: s.theme === "light" ? "light" : "dark",
      userName: s.user_name ?? "Alex",
      asstName: s.asst_name ?? "Luna",
      replyLen: (s.reply_len as ReplyLen) ?? "Short",
      tone: (s.tone as Tone) ?? "Casual",
      modelLabel,
      haUrl: s.ha_url ?? "http://homeassistant.local:8123",
      haToken: s.ha_token ?? "",
      internetOn: s.internet_access === "true",
      visionMode: s.vision_mode === "enhanced" ? "enhanced" : "local",
      hydrated: true,
    });
  },

  setInternetOn: (internetOn) => {
    set({ internetOn });
    void setSetting("internet_access", internetOn ? "true" : "false");
  },

  setPhase: (phase, persist = true) => {
    set({ phase });
    if (persist && phase === "app") void setSetting("onboarding_complete", "true");
  },
  setView: (view) => set({ view }),
  toggleTheme: () => {
    const theme = get().theme === "dark" ? "light" : "dark";
    set({ theme });
    void setSetting("theme", theme);
  },
  setTheme: (theme) => {
    set({ theme });
    void setSetting("theme", theme);
  },
  setUserName: (userName) => {
    set({ userName });
    void setSetting("user_name", userName);
  },
  setAsstName: (asstName) => {
    set({ asstName });
    void setSetting("asst_name", asstName);
  },
  toggleRail: () => set((s) => ({ railOpen: !s.railOpen })),
  toggleSidebar: () => set((s) => ({ sidebarOpen: !s.sidebarOpen })),

  setReplyLen: (replyLen) => {
    set({ replyLen });
    void setSetting("reply_len", replyLen);
  },
  setTone: (tone) => {
    set({ tone });
    void setSetting("tone", tone);
  },
  setModelLabel: async (modelLabel) => {
    set({ modelLabel });
    const modelId = MODEL_LABELS[modelLabel];
    void setSetting("model", modelId);

    const status = await ollamaStatus(modelId).catch(() => ({ running: false, has_model: false }));
    if (!status.running) {
      useToastStore.getState().show("x", "Ollama not running", "Start Ollama, then switch models again.");
      return;
    }
    if (!status.has_model) {
      useToastStore.getState().show("cpu", `Downloading ${modelLabel}…`, "This runs once, then the model is cached locally.");
      try {
        await ollamaPullModel(modelId);
        useToastStore.getState().show("check", `${modelLabel} ready`, "You can start chatting with it now.");
      } catch (e) {
        useToastStore.getState().show("x", "Download failed", String(e));
      }
    }
  },
  setHaUrl: (haUrl) => {
    set({ haUrl });
    void setSetting("ha_url", haUrl);
  },
  setHaToken: (haToken) => {
    set({ haToken });
    void setSetting("ha_token", haToken);
  },
  setVisionMode: (visionMode) => {
    set({ visionMode });
    void setSetting("vision_mode", visionMode);
  },
}));

export function currentModelId(): string {
  const label = useAppStore.getState().modelLabel;
  return MODEL_LABELS[label] ?? DEFAULT_MODEL;
}
