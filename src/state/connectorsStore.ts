import { create } from "zustand";
import {
  cancelGmailOAuth,
  connectNotion,
  type ConnectorKey,
  type ConnectorRow,
  disconnectConnector,
  type GmailOAuthStatusPayload,
  listConnectors,
  onGmailOAuthStatus,
  openUrl,
  startGmailOAuth,
  syncGmailNow,
  syncNotes,
} from "../lib/ipc";
import { useToastStore } from "./toastStore";

interface ConnectorsState {
  connectors: Partial<Record<ConnectorKey, ConnectorRow>>;
  connecting: ConnectorKey | null;
  notionModalOpen: boolean;
  gmailModalOpen: boolean;
  gmailOAuthStatus: GmailOAuthStatusPayload["status"] | null;

  load: () => Promise<void>;
  disconnect: (key: ConnectorKey) => Promise<void>;
  connectNotionToken: (token: string) => Promise<boolean>;
  syncNotesNow: () => Promise<void>;
  setNotionModalOpen: (open: boolean) => void;
  setGmailModalOpen: (open: boolean) => void;
  connectGmailOAuth: (clientId: string, clientSecret: string) => Promise<void>;
  cancelGmailConnect: () => Promise<void>;
  syncGmailManually: () => Promise<void>;
}

let gmailStatusUnlisten: (() => void) | undefined;

export const useConnectorsStore = create<ConnectorsState>((set, get) => ({
  connectors: {},
  connecting: null,
  notionModalOpen: false,
  gmailModalOpen: false,
  gmailOAuthStatus: null,

  setNotionModalOpen: (notionModalOpen) => set({ notionModalOpen }),
  setGmailModalOpen: (gmailModalOpen) => set({ gmailModalOpen, gmailOAuthStatus: null }),

  load: async () => {
    const rows = await listConnectors();
    const map: Partial<Record<ConnectorKey, ConnectorRow>> = {};
    for (const r of rows) map[r.key] = r;
    set({ connectors: map });
  },

  disconnect: async (key) => {
    await disconnectConnector(key);
    const name = key[0].toUpperCase() + key.slice(1);
    useToastStore.getState().show("trash", `${name} disconnected`, "Its synced data was removed from this device.");
    await get().load();
  },

  connectNotionToken: async (token) => {
    set({ connecting: "notion" });
    try {
      await connectNotion(token);
      await get().load();
      const row = get().connectors.notion;
      useToastStore.getState().show("grid", "Notion connected", `First sync complete — ${row?.summary ?? "indexed locally"}.`);
      return true;
    } catch (e) {
      useToastStore.getState().show("x", "Couldn't connect Notion", String(e));
      return false;
    } finally {
      set({ connecting: null });
    }
  },

  syncNotesNow: async () => {
    set({ connecting: "notes" });
    try {
      await syncNotes(null);
      await get().load();
      const row = get().connectors.notes;
      useToastStore.getState().show("pencil", "Notes connected", `First sync complete — ${row?.summary ?? "indexed locally"}.`);
    } catch (e) {
      useToastStore.getState().show("x", "Couldn't sync Notes", String(e));
    } finally {
      set({ connecting: null });
    }
  },

  connectGmailOAuth: async (clientId, clientSecret) => {
    set({ connecting: "gmail", gmailOAuthStatus: "opening_browser" });
    gmailStatusUnlisten?.();
    gmailStatusUnlisten = await onGmailOAuthStatus(async (p) => {
      set({ gmailOAuthStatus: p.status });
      if (p.status === "opening_browser" && p.authUrl) {
        try {
          await openUrl(p.authUrl);
        } catch (e) {
          useToastStore.getState().show("x", "Couldn't open browser", String(e));
        }
        return;
      }
      if (p.status === "done") {
        gmailStatusUnlisten?.();
        gmailStatusUnlisten = undefined;
        set({ connecting: null, gmailModalOpen: false, gmailOAuthStatus: null });
        await get().load();
        useToastStore.getState().show("mail", "Gmail connected", `First sync complete — ${p.row?.summary ?? "indexed locally"}.`);
        return;
      }
      if (p.status === "error") {
        gmailStatusUnlisten?.();
        gmailStatusUnlisten = undefined;
        set({ connecting: null, gmailOAuthStatus: null });
        useToastStore.getState().show("x", "Couldn't connect Gmail", p.message ?? "Unknown error");
      }
    });

    try {
      await startGmailOAuth(clientId, clientSecret);
    } catch (e) {
      gmailStatusUnlisten?.();
      gmailStatusUnlisten = undefined;
      set({ connecting: null, gmailOAuthStatus: null });
      useToastStore.getState().show("x", "Couldn't connect Gmail", String(e));
    }
  },

  cancelGmailConnect: async () => {
    gmailStatusUnlisten?.();
    gmailStatusUnlisten = undefined;
    await cancelGmailOAuth().catch(() => {});
    set({ connecting: null, gmailModalOpen: false, gmailOAuthStatus: null });
  },

  syncGmailManually: async () => {
    set({ connecting: "gmail" });
    try {
      await syncGmailNow();
      await get().load();
      const row = get().connectors.gmail;
      useToastStore.getState().show("mail", "Gmail synced", row?.summary ?? "Indexed locally.");
    } catch (e) {
      useToastStore.getState().show("x", "Couldn't sync Gmail", String(e));
    } finally {
      set({ connecting: null });
    }
  },
}));
