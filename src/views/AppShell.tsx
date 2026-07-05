import { Icon, type IconName } from "../components/Icon";
import { useAppStore, type View } from "../state/appStore";
import { useChatStore } from "../state/chatStore";
import { ChatView } from "./ChatView";
import { FilesView } from "./FilesView";
import { MemoryView } from "./MemoryView";
import { PlaceholderView } from "./PlaceholderView";
import { PrivacyView } from "./PrivacyView";
import { SettingsView } from "./SettingsView";

const NAV_ITEMS: { view: View; icon: IconName; label: string }[] = [
  { view: "files", icon: "folder", label: "Files" },
  { view: "connectors", icon: "globe", label: "Connectors" },
  { view: "memory", icon: "memory", label: "Memory" },
  { view: "privacy", icon: "shield", label: "Privacy" },
  { view: "settings", icon: "settings", label: "Settings" },
];

const navBtnStyle = (active: boolean): React.CSSProperties => ({
  display: "flex", alignItems: "center", gap: 8, textAlign: "left", width: "100%",
  border: "none", borderRadius: 9, padding: "7px 10px", fontSize: 13, cursor: "pointer",
  background: active ? "var(--accSoft)" : "transparent",
  color: active ? "var(--accL)" : "var(--text)",
  fontWeight: active ? 600 : 400,
});

function TitleBar() {
  const { asstName, theme, view, railOpen, toggleTheme, toggleRail } = useAppStore();
  return (
    <div style={{ display: "flex", alignItems: "center", gap: 8, padding: "9px 14px", borderBottom: "1px solid var(--line)", background: "var(--panel)", flex: "none" }}>
      <div style={{ display: "flex", gap: 6 }}>
        <i style={{ width: 11, height: 11, borderRadius: "50%", background: "#f26d5f" }} />
        <i style={{ width: 11, height: 11, borderRadius: "50%", background: "#f2bd4f" }} />
        <i style={{ width: 11, height: 11, borderRadius: "50%", background: "#5fc46e" }} />
      </div>
      <div style={{ marginLeft: 10, fontFamily: "var(--font-heading)", fontWeight: 600, fontSize: 13.5, display: "flex", alignItems: "center", gap: 6 }}>
        <Icon name="moon" size={15} style={{ color: "var(--accL)" }} />
        {asstName}
      </div>
      <div style={{ marginLeft: "auto", display: "flex", alignItems: "center", gap: 8 }}>
        <span
          style={{
            display: "inline-flex", alignItems: "center", gap: 6, fontSize: 11.5, border: "none",
            color: "var(--good)", background: "var(--goodSoft)", padding: "4px 11px", borderRadius: 99,
          }}
        >
          <Icon name="lock" size={12} />
          local · works offline
        </span>
        {view === "chat" && (
          <button
            onClick={toggleRail}
            title="Transparency rail"
            style={{ border: "1px solid var(--line)", background: "var(--panel2)", borderRadius: 8, padding: "4px 10px", fontSize: 12, cursor: "pointer", color: "var(--mut)" }}
          >
            {railOpen ? "Hide rail ▸" : "◂ Rail"}
          </button>
        )}
        <button
          onClick={toggleTheme}
          title="Toggle theme"
          style={{
            display: "inline-flex", alignItems: "center", justifyContent: "center", border: "1px solid var(--line)",
            background: "var(--panel2)", borderRadius: 8, width: 28, height: 28, cursor: "pointer", color: "var(--mut)",
          }}
        >
          <Icon name={theme === "dark" ? "sun" : "moon"} size={14} />
        </button>
      </div>
    </div>
  );
}

function Sidebar() {
  const { view, setView } = useAppStore();
  const { conversations, activeConversationId, newConversation, selectConversation } = useChatStore();
  return (
    <div style={{ width: 208, flex: "none", borderRight: "1px solid var(--line)", background: "var(--panel)", display: "flex", flexDirection: "column", padding: 12, gap: 3 }}>
      <button
        onClick={() => {
          newConversation();
          setView("chat");
        }}
        style={{ display: "flex", alignItems: "center", gap: 8, border: "1px solid var(--line)", background: "var(--panel2)", borderRadius: 10, padding: "8px 12px", fontSize: 13, fontWeight: 500, cursor: "pointer", marginBottom: 10 }}
      >
        <Icon name="plus" size={15} />
        New chat
      </button>
      <div style={{ fontSize: 10.5, letterSpacing: ".08em", textTransform: "uppercase", color: "var(--mut)", padding: "2px 10px 6px" }}>Chats</div>
      <div style={{ display: "flex", flexDirection: "column", gap: 3, overflowY: "auto" }}>
        {conversations.length === 0 && (
          <div
            onClick={() => setView("chat")}
            style={{
              textAlign: "left", borderRadius: 9, padding: "7px 10px", fontSize: 13, cursor: "pointer",
              background: view === "chat" && activeConversationId == null ? "var(--panel2)" : "transparent", color: "var(--text)",
            }}
          >
            New conversation
          </div>
        )}
        {conversations.map((c) => (
          <button
            key={c.id}
            onClick={() => {
              void selectConversation(c.id);
              setView("chat");
            }}
            style={{
              textAlign: "left", border: "none", borderRadius: 9, padding: "7px 10px", fontSize: 13, cursor: "pointer",
              whiteSpace: "nowrap", overflow: "hidden", textOverflow: "ellipsis", width: "100%",
              background: view === "chat" && activeConversationId === c.id ? "var(--panel2)" : "transparent", color: "var(--text)",
            }}
          >
            {c.title}
          </button>
        ))}
      </div>
      <div style={{ marginTop: "auto", borderTop: "1px solid var(--line)", paddingTop: 8, display: "flex", flexDirection: "column", gap: 3 }}>
        {NAV_ITEMS.map((n) => (
          <button key={n.view} onClick={() => setView(n.view)} style={navBtnStyle(view === n.view)}>
            <Icon name={n.icon} size={17} />
            {n.label}
          </button>
        ))}
      </div>
    </div>
  );
}

function MainContent() {
  const view = useAppStore((s) => s.view);
  switch (view) {
    case "chat":
      return <ChatView />;
    case "files":
      return <FilesView />;
    case "connectors":
      return <PlaceholderView icon="globe" title="Connectors arrive in Phase 9" note="Gmail, Calendar, Notion and Notes sync, gated behind the Internet Access switch." />;
    case "memory":
      return <MemoryView />;
    case "privacy":
      return <PrivacyView />;
    case "settings":
      return <SettingsView />;
  }
}

export function AppShell() {
  return (
    <div style={{ height: "100vh", display: "flex", flexDirection: "column", background: "var(--bg)", overflow: "hidden" }}>
      <TitleBar />
      <div style={{ flex: 1, display: "flex", minHeight: 0 }}>
        <Sidebar />
        <MainContent />
      </div>
    </div>
  );
}
