import { useEffect, useState } from "react";

/** Phase 9G: mirrors `prefers-reduced-motion` for the few places JS (not just CSS) needs to
 *  branch — e.g. choosing a simplified waveform mode rather than only suppressing a CSS
 *  animation. Native macOS reduced-motion (`NSWorkspace.accessibilityDisplayShouldReduceMotion`)
 *  already gates the native overlay/gradient animations independently (see `overlay/macos_shared
 *  .rs`); this hook is the frontend's own read of the same OS preference via the browser media
 *  query, which WebKit/Tauri's webview keeps in sync with System Settings > Accessibility. */
export function useReducedMotion(): boolean {
  const [reduced, setReduced] = useState(() => window.matchMedia?.("(prefers-reduced-motion: reduce)").matches ?? false);

  useEffect(() => {
    const mql = window.matchMedia?.("(prefers-reduced-motion: reduce)");
    if (!mql) return;
    const onChange = () => setReduced(mql.matches);
    mql.addEventListener("change", onChange);
    return () => mql.removeEventListener("change", onChange);
  }, []);

  return reduced;
}
