import { create } from "zustand";
import { addActivity, listActivity, type ActivityRow } from "../lib/ipc";

interface ActivityState {
  activity: ActivityRow[];
  loadActivity: () => Promise<void>;
  log: (icon: string, text: string) => Promise<void>;
}

export const useActivityStore = create<ActivityState>((set, get) => ({
  activity: [],
  loadActivity: async () => {
    const activity = await listActivity(20);
    set({ activity });
  },
  log: async (icon, text) => {
    await addActivity(icon, text);
    await get().loadActivity();
  },
}));
