import { useEffect, useState } from "react";
import { onLiveShareV2InputLevel, type LiveSharePresentation } from "../lib/ipc";

const BAR_COUNT = 5;

export type WaveformMode = "listening" | "speaking" | "idle";

/** Pure mapping — kept separate from rendering so it's directly unit-testable (spec §26 test 5/6:
 *  "Listening uses input activity metadata" / "Speaking uses authoritative playback state"). */
export function waveformModeFor(presentation: LiveSharePresentation): WaveformMode {
  if (presentation === "listening" || presentation === "ready") return "listening";
  if (presentation === "speaking") return "speaking";
  return "idle";
}

/** Defense-in-depth clamp for a level that should already be 0..=1 by the time it reaches the
 *  frontend (the Rust side clamps in `InputEnergyProbe::recent_level`) — a malformed/out-of-range
 *  payload must still never distort the waveform beyond its intended bounds (spec §26 test 2). */
export function clampLevel(level: number): number {
  if (!Number.isFinite(level)) return 0;
  return Math.max(0, Math.min(1, level));
}

interface WaveformProps {
  sessionId: string;
  generation: number;
  mode: WaveformMode;
  reducedMotion: boolean;
}

/** Voice/activity visualization (spec §10). Listening/Ready is genuinely energy-reactive, fed by
 *  the throttled (~15 Hz), already-clamped `live-share:v2-input-level` event. Speaking is
 *  deliberately NOT energy-reactive — no assistant playback energy exists without an invasive
 *  `AudioSink` redesign (frozen boundary) — so it plays a deterministic, state-driven animation
 *  instead, and is documented as such rather than passed off as audio-reactive. */
export function Waveform({ sessionId, generation, mode, reducedMotion }: WaveformProps) {
  const [levels, setLevels] = useState<number[]>(() => Array(BAR_COUNT).fill(0));

  useEffect(() => {
    console.info(`[LIVE_V2_UX_DIAG] event=voice_visualization_mode_changed mode=${mode}`);
  }, [mode]);

  useEffect(() => {
    if (mode !== "listening") {
      setLevels(Array(BAR_COUNT).fill(0));
      return;
    }
    let unlisten: (() => void) | undefined;
    let cancelled = false;
    void (async () => {
      const un = await onLiveShareV2InputLevel((payload) => {
        // Session currency: a level published for an older/other session must never move this
        // waveform (mirrors the generation guard `liveShareStore` applies to snapshots).
        if (payload.session_id !== sessionId || payload.generation !== generation) return;
        setLevels((prev) => [...prev.slice(1), payload.level]);
      });
      if (cancelled) un();
      else unlisten = un;
    })();
    return () => {
      cancelled = true;
      unlisten?.();
    };
  }, [mode, sessionId, generation]);

  if (mode === "idle") {
    return <span aria-hidden="true" style={{ width: 6, height: 6, borderRadius: "50%", background: "var(--mut)", display: "inline-block", opacity: 0.5, flex: "none" }} />;
  }

  if (reducedMotion) {
    // Simplified level meter (spec §21): one static-ish bar for Listening's coarse recent peak, a
    // single steady indicator for Speaking — never per-frame animation under reduced motion.
    const level = mode === "listening" ? Math.max(0, ...levels) : 1;
    return (
      <span aria-hidden="true" style={{ display: "inline-flex", alignItems: "flex-end", width: 16, height: 14, flex: "none" }}>
        <span style={{ width: 4, height: `${4 + level * 10}px`, background: "var(--live-glow-2)", borderRadius: 2 }} />
      </span>
    );
  }

  if (mode === "speaking") {
    return (
      <span aria-hidden="true" style={{ display: "inline-flex", alignItems: "flex-end", gap: 2, height: 14, flex: "none" }}>
        {Array.from({ length: BAR_COUNT }).map((_, i) => (
          <span key={i} style={{ width: 3, borderRadius: 2, background: "var(--live-glow-2)", animation: `waveformSpeak 1s ease-in-out ${i * 0.1}s infinite` }} />
        ))}
      </span>
    );
  }

  return (
    <span aria-hidden="true" style={{ display: "inline-flex", alignItems: "flex-end", gap: 2, height: 14, flex: "none" }}>
      {levels.map((level, i) => (
        <span key={i} style={{ width: 3, borderRadius: 2, background: "var(--live-glow-2)", height: `${3 + clampLevel(level) * 11}px`, transition: "height 90ms linear" }} />
      ))}
    </span>
  );
}
