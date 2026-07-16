import { create } from "zustand";
import {
  checkPermission,
  getSetting,
  grantPermission,
  pickFolder,
  setSetting,
  workmodeExecute,
  workmodePlan,
  workmodeScan,
  type WorkmodeExecutionSummary,
  type WorkmodeMode,
  type WorkmodePlanResponse,
  type WorkmodeScanSummary,
} from "../lib/ipc";
import { useActivityStore } from "./activityStore";
import { useToastStore } from "./toastStore";

const SCOPE_SETTING_KEY = "workmode_scope";

function basename(p: string): string {
  return p.split(/[/\\]/).filter(Boolean).pop() ?? p;
}

interface WorkmodeState {
  scope: string | null;
  granted: boolean;
  mode: WorkmodeMode;

  scanSummary: WorkmodeScanSummary | null;
  scanning: boolean;

  request: string;
  planning: boolean;
  plan: WorkmodePlanResponse | null;

  executing: boolean;
  lastSummary: WorkmodeExecutionSummary | null;
  error: string | null;

  folderLabel: () => string;

  init: () => Promise<void>;
  grantAccess: () => Promise<void>;
  changeFolder: () => Promise<void>;
  rescan: () => Promise<void>;
  setMode: (m: WorkmodeMode) => void;
  setRequest: (v: string) => void;
  generatePlan: () => Promise<void>;
  cancelPlan: () => void;
  approvePlan: () => Promise<void>;
}

export const useWorkmodeStore = create<WorkmodeState>((set, get) => ({
  scope: null,
  granted: false,
  mode: "preview",

  scanSummary: null,
  scanning: false,

  request: "",
  planning: false,
  plan: null,

  executing: false,
  lastSummary: null,
  error: null,

  folderLabel: () => basename(get().scope ?? ""),

  init: async () => {
    const scope = await getSetting(SCOPE_SETTING_KEY);
    if (!scope) {
      set({ granted: false });
      return;
    }
    const granted = await checkPermission("workmode", scope);
    set({ scope, granted });
    if (granted) void get().rescan();
  },

  grantAccess: async () => {
    const folder = await pickFolder();
    if (!folder) return;
    await grantPermission("workmode", folder);
    await setSetting(SCOPE_SETTING_KEY, folder);
    set({ scope: folder, granted: true, plan: null, lastSummary: null, request: "" });
    void useActivityStore.getState().log("folderOpen", `Workmode approved for "${basename(folder)}"`);
    void get().rescan();
  },

  changeFolder: async () => {
    set({ granted: false, scope: null, scanSummary: null, plan: null, lastSummary: null });
    await get().grantAccess();
  },

  rescan: async () => {
    const { scope } = get();
    if (!scope) return;
    set({ scanning: true, error: null });
    try {
      const scanSummary = await workmodeScan(scope);
      set({ scanSummary, scanning: false });
    } catch (e) {
      set({ scanning: false, error: String(e) });
    }
  },

  setMode: (mode) => set({ mode }),
  setRequest: (request) => set({ request }),

  generatePlan: async () => {
    const { scope, request, mode } = get();
    if (!scope || !request.trim()) return;
    set({ planning: true, error: null, plan: null, lastSummary: null });
    try {
      const plan = await workmodePlan(scope, request.trim(), mode);
      set({ plan, planning: false });
      if (mode === "auto") {
        await get().approvePlan();
      }
    } catch (e) {
      set({ planning: false, error: String(e) });
    }
  },

  cancelPlan: () => set({ plan: null }),

  approvePlan: async () => {
    const { plan } = get();
    if (!plan) return;
    set({ executing: true, error: null });
    try {
      const summary = await workmodeExecute(plan.session_id);
      set({ executing: false, plan: null, lastSummary: summary, request: "" });
      useToastStore
        .getState()
        .show("check", "Workmode finished", `${summary.folders_created} folder${summary.folders_created === 1 ? "" : "s"} created, ${summary.files_moved} file${summary.files_moved === 1 ? "" : "s"} moved.`);
      void get().rescan();
    } catch (e) {
      set({ executing: false, error: String(e) });
    }
  },
}));
