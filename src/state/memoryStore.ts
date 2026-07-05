import { create } from "zustand";
import { deleteAllMemories, deleteMemory, listMemories, onMemorySaved, type MemoryRow } from "../lib/ipc";

interface RailNote {
  id: number;
  content: string;
  time: string;
}

interface MemoryState {
  memories: MemoryRow[];
  railNote: RailNote | null;
  listenerStarted: boolean;

  loadMemories: () => Promise<void>;
  deleteOne: (id: number) => Promise<void>;
  deleteAll: () => Promise<void>;
  undoRailNote: () => Promise<void>;
  startListening: () => void;
}

export const useMemoryStore = create<MemoryState>((set, get) => ({
  memories: [],
  railNote: null,
  listenerStarted: false,

  loadMemories: async () => {
    const memories = await listMemories();
    set({ memories });
  },

  deleteOne: async (id) => {
    await deleteMemory(id);
    set((s) => ({ memories: s.memories.filter((m) => m.id !== id), railNote: s.railNote?.id === id ? null : s.railNote }));
  },

  deleteAll: async () => {
    await deleteAllMemories();
    set({ memories: [], railNote: null });
  },

  undoRailNote: async () => {
    const note = get().railNote;
    if (!note) return;
    await deleteMemory(note.id);
    set((s) => ({ memories: s.memories.filter((m) => m.id !== note.id), railNote: null }));
  },

  startListening: () => {
    if (get().listenerStarted) return;
    set({ listenerStarted: true });
    void onMemorySaved((p) => {
      set((s) => ({
        railNote: { id: p.id, content: p.content, time: "just now" },
        memories: [{ id: p.id, category: "preference", content: p.content, source_conversation_id: null, created_at: p.created_at }, ...s.memories],
      }));
    });
  },
}));
