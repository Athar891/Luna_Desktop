import { useEffect } from "react";
import { PermissionModal } from "./components/PermissionModal";
import { Toast } from "./components/Toast";
import { useAppStore } from "./state/appStore";
import { useMemoryStore } from "./state/memoryStore";
import { Onboarding } from "./views/Onboarding";
import { AppShell } from "./views/AppShell";

function App() {
  const { hydrated, phase, theme, hydrate } = useAppStore();
  const startListening = useMemoryStore((s) => s.startListening);

  useEffect(() => {
    void hydrate();
    startListening();
  }, [hydrate, startListening]);

  useEffect(() => {
    document.body.classList.toggle("dark", theme === "dark");
  }, [theme]);

  if (!hydrated) return null;

  return (
    <>
      {phase === "onboarding" ? <Onboarding /> : <AppShell />}
      <Toast />
      <PermissionModal />
    </>
  );
}

export default App;
