import { useEffect } from "react";
import { LiveShareControlSurface } from "./components/LiveShareControlSurface";
import { rehydrateLiveShareV2 } from "./state/liveShareStore";

/** The compact always-on-top Live Share 2.0 status pill — voice is the primary interface, so
 *  this shows only the current presentation status and a Stop control, never a transcript or
 *  step-by-step guidance card (spec §10/§17). Runs in its own webview window (see `main.tsx`),
 *  so it mirrors backend state purely via the same Tauri events `ChatView`'s in-chat indicator
 *  listens to — the two are independent subscribers of the shared `LiveShareControlSurface`
 *  presentational component, not shared React state. */
export function OverlayApp() {
  useEffect(() => {
    void rehydrateLiveShareV2();
  }, []);

  return <LiveShareControlSurface variant="overlay" />;
}
