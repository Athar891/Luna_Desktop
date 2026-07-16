import { useEffect, useRef, useState } from "react";
import { Icon } from "./Icon";
import { Waveform, waveformModeFor } from "./Waveform";
import { useLiveShareStore } from "../state/liveShareStore";
import { liveSharePresentationCopy, isUrgentPresentation } from "../lib/liveShareCopy";
import { useReducedMotion } from "../lib/useReducedMotion";

/** How long a non-urgent status change is held before it's allowed to update the `aria-live`
 *  region (spec §20: "restrained polite semantics ... avoid repeated Listening/Thinking spam").
 *  Urgent transitions (Ending/Failed/RecoveringCapture, see `isUrgentPresentation`) bypass this
 *  and announce immediately. */
const ANNOUNCE_DEBOUNCE_MS = 2500;

interface LiveShareControlSurfaceProps {
  /** `inline`: the in-chat bar (ChatView). `overlay`: the compact always-on-top native pill
   *  (OverlayApp) — same data, same behavior, different chrome/sizing. One component owns both so
   *  status copy, Stop wiring, and the visibility rule can never drift between the two surfaces. */
  variant: "inline" | "overlay";
}

/** Phase 9G: the single Live Share session control surface — Luna identity, voice/activity
 *  visualization, current status text, and Stop. Renders nothing when there is no active session
 *  (owns its own visibility rule, replacing the previous ad hoc `{snapshot && ...}` /
 *  `if (!snapshot ...) return null` duplicated in ChatView and OverlayApp). */
export function LiveShareControlSurface({ variant }: LiveShareControlSurfaceProps) {
  const snapshot = useLiveShareStore((s) => s.snapshot);
  const stop = useLiveShareStore((s) => s.stop);
  const reducedMotion = useReducedMotion();

  const presentation = snapshot?.presentation ?? "idle";
  const copy = liveSharePresentationCopy(presentation);

  const [announced, setAnnounced] = useState(copy);
  const lastAnnouncedAt = useRef(0);
  const debounceTimer = useRef<ReturnType<typeof setTimeout> | undefined>(undefined);

  useEffect(() => {
    if (!snapshot) return;
    const now = Date.now();
    const elapsed = now - lastAnnouncedAt.current;
    if (isUrgentPresentation(presentation) || elapsed >= ANNOUNCE_DEBOUNCE_MS) {
      lastAnnouncedAt.current = now;
      setAnnounced(copy);
      return;
    }
    clearTimeout(debounceTimer.current);
    debounceTimer.current = setTimeout(() => {
      lastAnnouncedAt.current = Date.now();
      setAnnounced(copy);
    }, ANNOUNCE_DEBOUNCE_MS - elapsed);
    return () => clearTimeout(debounceTimer.current);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [presentation, copy, snapshot != null]);

  // Metadata-only UX diagnostic (webview devtools console — see the Phase 9G report's grep
  // instructions for why this is a separate console from Rust's own [LIVE_V2_UX_DIAG] stderr
  // lines): logs only on the mount/unmount edge, never per render.
  useEffect(() => {
    if (snapshot) {
      console.info(`[LIVE_V2_UX_DIAG] event=control_surface_presented variant=${variant}`);
      return () => console.info(`[LIVE_V2_UX_DIAG] event=control_surface_hidden variant=${variant}`);
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [snapshot != null, variant]);

  if (!snapshot) return null;

  const isOverlay = variant === "overlay";
  const showFollowUp = snapshot.task_state === "awaiting_follow_up";

  return (
    <div
      className={reducedMotion ? "live-reduced-motion-static" : undefined}
      style={{
        display: "flex",
        alignItems: "center",
        gap: isOverlay ? 14 : 10,
        background: isOverlay ? "var(--panel)" : "var(--live-glowSoft)",
        border: `1.5px solid var(--live-glow-2)`,
        borderRadius: isOverlay ? 14 : 99,
        padding: isOverlay ? "10px 14px" : "8px 16px",
        boxShadow: isOverlay ? "0 16px 48px rgba(0,0,0,.32)" : undefined,
        width: isOverlay ? "100%" : undefined,
        height: isOverlay ? "100%" : undefined,
        boxSizing: "border-box",
        margin: isOverlay ? undefined : "14px 26px 0",
        flex: isOverlay ? undefined : "none",
        animation: isOverlay ? undefined : "fadeUp .25s ease",
      }}
    >
      <div style={{ display: "flex", alignItems: "center", gap: 8, flex: "none" }}>
        <span aria-hidden="true" style={{ position: "relative", display: "flex", width: isOverlay ? 9 : 8, height: isOverlay ? 9 : 8 }}>
          <span
            style={{ position: "absolute", inset: 0, borderRadius: "50%", background: "var(--live-glow-2)", animation: reducedMotion ? undefined : "pulseRing 1.6s ease-out infinite" }}
          />
          <span style={{ position: "absolute", inset: 0, borderRadius: "50%", background: "var(--live-glow-2)" }} />
        </span>
        {isOverlay && (
          <>
            <b style={{ fontSize: 12, letterSpacing: ".04em" }}>LIVE</b>
            <Icon name="cast" size={15} style={{ color: "var(--live-glow-2)" }} />
          </>
        )}
        <Waveform sessionId={snapshot.session_id} generation={snapshot.generation} mode={waveformModeFor(presentation)} reducedMotion={reducedMotion} />
      </div>

      <div style={{ display: "flex", flexDirection: "column", gap: 1, minWidth: 0, flex: 1 }}>
        <span role="status" aria-live="polite" style={{ fontSize: isOverlay ? 12.5 : 12, fontWeight: 600, color: isOverlay ? "var(--text)" : "var(--live-glow-2)", letterSpacing: isOverlay ? undefined : ".03em" }}>
          {isOverlay ? announced : `LIVE · ${announced}`}
        </span>
        {showFollowUp && <span style={{ fontSize: 10.5, color: "var(--mut)" }}>Anything else?</span>}
      </div>

      <button
        className="live-share-stop"
        onClick={() => void stop()}
        aria-label="Stop screen share"
        title="Stop screen share"
        style={{
          marginLeft: isOverlay ? undefined : "auto",
          display: "inline-flex",
          alignItems: "center",
          gap: isOverlay ? 6 : 5,
          height: isOverlay ? 32 : undefined,
          padding: isOverlay ? "0 13px" : "4px 12px",
          border: "none",
          background: "var(--bad)",
          color: "#fff",
          borderRadius: isOverlay ? 8 : 99,
          cursor: "pointer",
          fontSize: isOverlay ? 12 : 11.5,
          fontWeight: 600,
          flex: "none",
        }}
      >
        <Icon name="stop" size={isOverlay ? 13 : 12} />
        Stop
      </button>
    </div>
  );
}
