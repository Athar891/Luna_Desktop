import { create } from "zustand";
import type { IconName } from "../components/Icon";

export interface ToastData {
  icon: IconName;
  title: string;
  body: string;
}

interface ToastState {
  toast: ToastData | null;
  show: (icon: IconName, title: string, body: string) => void;
  clear: () => void;
}

let timer: ReturnType<typeof setTimeout> | undefined;

export const useToastStore = create<ToastState>((set) => ({
  toast: null,
  show: (icon, title, body) => {
    clearTimeout(timer);
    set({ toast: { icon, title, body } });
    timer = setTimeout(() => set({ toast: null }), 3800);
  },
  clear: () => {
    clearTimeout(timer);
    set({ toast: null });
  },
}));
