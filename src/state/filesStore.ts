import { create } from "zustand";
import {
  checkPermission,
  type FolderListing,
  getSetting,
  grantPermission,
  listDirectory,
  pickFolder,
  setSetting,
  type SortDir,
  type SortField,
} from "../lib/ipc";

const SCOPE_SETTING_KEY = "files_scope";

interface FilesState {
  scope: string | null;
  granted: boolean;
  path: string[];
  sortField: SortField;
  sortDir: SortDir;
  listing: FolderListing | null;
  loading: boolean;
  error: string | null;

  init: () => Promise<void>;
  grantAccess: () => Promise<void>;
  navigateInto: (name: string) => void;
  navigateToCrumb: (index: number) => void;
  setSort: (field: SortField) => void;
  reload: () => Promise<void>;
}

export const useFilesStore = create<FilesState>((set, get) => ({
  scope: null,
  granted: false,
  path: [],
  sortField: "name",
  sortDir: "asc",
  listing: null,
  loading: false,
  error: null,

  init: async () => {
    const scope = await getSetting(SCOPE_SETTING_KEY);
    if (!scope) {
      set({ granted: false });
      return;
    }
    const granted = await checkPermission("files", scope);
    set({ scope, granted });
    if (granted) void get().reload();
  },

  grantAccess: async () => {
    const folder = await pickFolder();
    if (!folder) return;
    await grantPermission("files", folder);
    await setSetting(SCOPE_SETTING_KEY, folder);
    set({ scope: folder, granted: true, path: [] });
    void get().reload();
  },

  navigateInto: (name) => {
    set((s) => ({ path: [...s.path, name] }));
    void get().reload();
  },

  navigateToCrumb: (index) => {
    set((s) => ({ path: s.path.slice(0, index) }));
    void get().reload();
  },

  setSort: (field) => {
    set((s) => ({ sortField: field, sortDir: s.sortField === field && s.sortDir === "asc" ? "desc" : "asc" }));
    void get().reload();
  },

  reload: async () => {
    const { scope, path, sortField, sortDir } = get();
    if (!scope) return;
    set({ loading: true, error: null });
    try {
      const listing = await listDirectory(scope, path, sortField, sortDir);
      set({ listing, loading: false });
    } catch (e) {
      set({ error: String(e), loading: false });
    }
  },
}));
