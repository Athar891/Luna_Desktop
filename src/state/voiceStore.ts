import { create } from "zustand";
import {
  downloadWhisperModel,
  onPartialTranscript,
  onWhisperDownloadProgress,
  startRecording,
  stopRecordingAndTranscribe,
  whisperModelReady,
} from "../lib/ipc";
import { useChatStore } from "./chatStore";
import { useToastStore } from "./toastStore";

interface VoiceState {
  recording: boolean;
  downloading: boolean;
  partialTranscript: string;
  toggleMic: () => Promise<void>;
}

let partialUnlisten: (() => void) | undefined;

export const useVoiceStore = create<VoiceState>((set, get) => ({
  recording: false,
  downloading: false,
  partialTranscript: "",

  toggleMic: async () => {
    if (get().recording) {
      set({ recording: false });
      partialUnlisten?.();
      partialUnlisten = undefined;
      try {
        const text = await stopRecordingAndTranscribe();
        if (text) {
          const chat = useChatStore.getState();
          chat.setInput(chat.input ? `${chat.input} ${text}` : text);
        }
      } catch (e) {
        useToastStore.getState().show("mic", "Dictation stopped", String(e));
      } finally {
        set({ partialTranscript: "" });
      }
      return;
    }

    const ready = await whisperModelReady().catch(() => false);
    if (!ready) {
      set({ downloading: true });
      useToastStore.getState().show("mic", "Downloading speech model…", "One-time download (~75MB) — dictation then works fully offline.");
      try {
        const unlisten = await onWhisperDownloadProgress(() => {});
        await downloadWhisperModel();
        unlisten();
        useToastStore.getState().show("check", "Speech model ready", "You can dictate now.");
      } catch (e) {
        useToastStore.getState().show("x", "Couldn't download speech model", String(e));
        set({ downloading: false });
        return;
      }
      set({ downloading: false });
    }

    try {
      set({ partialTranscript: "" });
      partialUnlisten?.();
      partialUnlisten = await onPartialTranscript((p) => set({ partialTranscript: p.text }));
      await startRecording();
      set({ recording: true });
    } catch (e) {
      partialUnlisten?.();
      partialUnlisten = undefined;
      useToastStore.getState().show("mic", "Mic blocked", String(e));
    }
  },
}));
