import { create } from "zustand";
import type { IconName } from "../components/Icon";

export interface ToastAction {
  label: string;
  onClick: () => void;
}

export interface ToastData {
  icon: IconName;
  title: string;
  body: string;
  /** Phase 9G: an optional single action button (e.g. "Open System Settings") — extends the
   *  existing toast system rather than introducing a parallel notification mechanism for
   *  permission errors. */
  action?: ToastAction;
}

interface ToastState {
  toast: ToastData | null;
  show: (icon: IconName, title: string, body: string, action?: ToastAction) => void;
  clear: () => void;
}

let timer: ReturnType<typeof setTimeout> | undefined;

/** Actionable toasts (an `action` is present) stay up longer — long enough to actually read and
 *  click "Open System Settings," not just notice and have it vanish. */
const DEFAULT_DURATION_MS = 3800;
const ACTIONABLE_DURATION_MS = 8000;

export const useToastStore = create<ToastState>((set) => ({
  toast: null,
  show: (icon, title, body, action) => {
    clearTimeout(timer);
    set({ toast: { icon, title, body, action } });
    timer = setTimeout(() => set({ toast: null }), action ? ACTIONABLE_DURATION_MS : DEFAULT_DURATION_MS);
  },
  clear: () => {
    clearTimeout(timer);
    set({ toast: null });
  },
}));
