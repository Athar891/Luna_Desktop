import { create } from "zustand";
import { checkPermission, grantPermission } from "../lib/ipc";

interface PendingRequest {
  category: string;
  scope: string;
  description: string;
  resolve: (allowed: boolean) => void;
}

interface PermissionState {
  pending: PendingRequest | null;
  /** Keys granted for this run only ("Just once") — never persisted, cleared on restart. */
  onceGrants: Set<string>;

  request: (category: string, scope: string, description: string) => Promise<boolean>;
  allow: () => void;
  allowOnce: () => void;
  deny: () => void;
}

const key = (category: string, scope: string) => `${category}:${scope}`;

export const usePermissionStore = create<PermissionState>((set, get) => ({
  pending: null,
  onceGrants: new Set(),

  request: async (category, scope, description) => {
    if (get().onceGrants.has(key(category, scope))) return true;
    if (await checkPermission(category, scope)) return true;

    return new Promise<boolean>((resolve) => {
      set({ pending: { category, scope, description, resolve } });
    });
  },

  allow: () => {
    const p = get().pending;
    if (!p) return;
    set({ pending: null });
    void grantPermission(p.category, p.scope).then(() => p.resolve(true));
  },

  allowOnce: () => {
    const p = get().pending;
    if (!p) return;
    set((s) => {
      const onceGrants = new Set(s.onceGrants);
      onceGrants.add(key(p.category, p.scope));
      return { pending: null, onceGrants };
    });
    p.resolve(true);
  },

  deny: () => {
    const p = get().pending;
    if (!p) return;
    set({ pending: null });
    p.resolve(false);
  },
}));
