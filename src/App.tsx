import { useEffect } from "react";
import { GmailConnectModal } from "./components/GmailConnectModal";
import { PermissionModal } from "./components/PermissionModal";
import { Toast } from "./components/Toast";
import { useAppStore } from "./state/appStore";
import { useConnectorsStore } from "./state/connectorsStore";
import { rehydrateLiveShareV2 } from "./state/liveShareStore";
import { useMemoryStore } from "./state/memoryStore";
import { Onboarding } from "./views/Onboarding";
import { AppShell } from "./views/AppShell";

function App() {
  const { hydrated, phase, theme, hydrate } = useAppStore();
  const startListening = useMemoryStore((s) => s.startListening);
  const loadConnectors = useConnectorsStore((s) => s.load);
  const gmailModalOpen = useConnectorsStore((s) => s.gmailModalOpen);
  const setGmailModalOpen = useConnectorsStore((s) => s.setGmailModalOpen);
  const cancelGmailConnect = useConnectorsStore((s) => s.cancelGmailConnect);
  const gmailConnecting = useConnectorsStore((s) => s.connecting === "gmail");

  useEffect(() => {
    void hydrate();
    startListening();
    void loadConnectors();
    void rehydrateLiveShareV2();
  }, [hydrate, startListening, loadConnectors]);

  useEffect(() => {
    document.body.classList.toggle("dark", theme === "dark");
  }, [theme]);

  if (!hydrated) return null;

  return (
    <>
      {phase === "onboarding" ? <Onboarding /> : <AppShell />}
      <Toast />
      <PermissionModal />
      {gmailModalOpen && (
        <GmailConnectModal onClose={() => (gmailConnecting ? void cancelGmailConnect() : setGmailModalOpen(false))} />
      )}
    </>
  );
}

export default App;
