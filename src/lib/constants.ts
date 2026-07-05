/** Must match DEFAULT_MODEL in src-tauri/src/commands/chat.rs. */
export const DEFAULT_MODEL = "phi3:mini";

export const MODEL_LABELS = {
  "Phi-3-mini": "phi3:mini",
  "Gemma 2 2B": "gemma2:2b",
} as const;

export type ModelLabel = keyof typeof MODEL_LABELS;
