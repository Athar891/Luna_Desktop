import { useEffect, useRef, useState } from "react";
import { Icon, type IconName } from "../components/Icon";
import { useAppStore, type View } from "../state/appStore";
import { useChatStore } from "../state/chatStore";
import { useConnectorsStore } from "../state/connectorsStore";
import { useWorkmodeStore } from "../state/workmodeStore";
import { ChatView } from "./ChatView";
import { ConnectorsView } from "./ConnectorsView";
import { FilesView } from "./FilesView";
import { MemoryView } from "./MemoryView";
import { PrivacyView } from "./PrivacyView";
import { SettingsView } from "./SettingsView";
import { SkillsView } from "./SkillsView";
import { WorkmodeView } from "./WorkmodeView";

const NAV_ITEMS: { view: View; icon: IconName; label: string; guide?: string }[] = [
  { view: "files", icon: "folder", label: "Files" },
  { view: "workmode", icon: "folderOpen", label: "Workmode" },
  { view: "skills", icon: "cpu", label: "Computer tasks" },
  { view: "connectors", icon: "globe", label: "Connectors", guide: "connectors-nav" },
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

function NetBadge() {
  const { internetOn, setView } = useAppStore();
  const connectors = useConnectorsStore((s) => s.connectors);
  const connectedCount = Object.values(connectors).filter((c) => c?.connected).length;

  const label = internetOn
    ? connectedCount > 0
      ? `online · ${connectedCount} connector${connectedCount > 1 ? "s" : ""} syncing`
      : "online · no connectors yet"
    : "local · works offline";

  return (
    <button
      onClick={() => setView("connectors")}
      style={{
        display: "inline-flex", alignItems: "center", gap: 6, fontSize: 11.5, cursor: "pointer", border: "none",
        color: internetOn ? "var(--accL)" : "var(--good)", background: internetOn ? "var(--accSoft)" : "var(--goodSoft)",
        padding: "4px 11px", borderRadius: 99,
      }}
    >
      <Icon name={internetOn ? "globe" : "lock"} size={12} />
      {label}
    </button>
  );
}

function WorkmodeBadge() {
  const granted = useWorkmodeStore((s) => s.granted);
  const folderLabel = useWorkmodeStore((s) => s.folderLabel);
  if (!granted) return null;
  return (
    <span style={{ display: "inline-flex", alignItems: "center", gap: 6, fontSize: 11.5, color: "var(--accL)", background: "var(--accSoft)", padding: "4px 11px", borderRadius: 99 }}>
      <Icon name="folderOpen" size={12} />
      Workmode · {folderLabel()}
    </span>
  );
}

function TitleBar() {
  const { theme, view, railOpen, sidebarOpen, toggleTheme, toggleRail, toggleSidebar, setPhase } = useAppStore();
  return (
    <div data-tauri-drag-region style={{ display: "flex", alignItems: "center", height: 38, paddingLeft: 80, paddingRight: 14, flex: "none", background: "var(--panel)" }}>
      {/* Sidebar toggle — sits right after the macOS traffic lights */}
      <button
        onClick={toggleSidebar}
        title={sidebarOpen ? "Collapse sidebar" : "Expand sidebar"}
        style={{
          display: "inline-flex", alignItems: "center", justifyContent: "center",
          border: "none", background: "none", borderRadius: 7,
          width: 28, height: 28, cursor: "pointer",
          color: sidebarOpen ? "var(--text)" : "var(--accL)",
          opacity: sidebarOpen ? 0.45 : 1,
          transition: "opacity .15s, color .15s",
          marginRight: 4,
          flexShrink: 0,
        }}
      >
        <Icon name="sidebarToggle" size={16} stroke={1.7} />
      </button>
      <div style={{ marginLeft: "auto", display: "flex", alignItems: "center", gap: 8 }}>
        {view === "workmode" && <WorkmodeBadge />}
        <NetBadge />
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
        <button
          onClick={() => setPhase("onboarding", false)}
          title="Log out"
          style={{
            display: "inline-flex", alignItems: "center", justifyContent: "center", border: "1px solid var(--line)",
            background: "var(--panel2)", borderRadius: 8, width: 28, height: 28, cursor: "pointer", color: "var(--mut)",
          }}
        >
          <Icon name="logout" size={14} />
        </button>
      </div>
    </div>
  );
}

function ChatRow({ title, active, onSelect, onDelete }: { title: string; active: boolean; onSelect: () => void; onDelete: () => void }) {
  const [menuOpen, setMenuOpen] = useState(false);
  const rootRef = useRef<HTMLDivElement>(null);

  useEffect(() => {
    if (!menuOpen) return;
    const onDocClick = (e: MouseEvent) => {
      if (rootRef.current && !rootRef.current.contains(e.target as Node)) setMenuOpen(false);
    };
    document.addEventListener("mousedown", onDocClick);
    return () => document.removeEventListener("mousedown", onDocClick);
  }, [menuOpen]);

  return (
    <div ref={rootRef} style={{ position: "relative", display: "flex", alignItems: "center" }}>
      <button
        onClick={onSelect}
        style={{
          flex: 1, minWidth: 0, textAlign: "left", border: "none", borderRadius: 9, padding: "7px 10px", fontSize: 13, cursor: "pointer",
          whiteSpace: "nowrap", overflow: "hidden", textOverflow: "ellipsis",
          background: active ? "var(--panel2)" : "transparent", color: "var(--text)",
        }}
      >
        {title}
      </button>
      <button
        onClick={() => setMenuOpen((v) => !v)}
        title="Chat options"
        style={{
          flex: "none", border: "none", background: "none", borderRadius: 7, width: 22, height: 22, display: "flex",
          alignItems: "center", justifyContent: "center", cursor: "pointer", color: "var(--mut)",
        }}
      >
        <Icon name="moreVertical" size={14} />
      </button>
      {menuOpen && (
        <div
          style={{
            position: "absolute", top: "100%", right: 0, zIndex: 20, marginTop: 2, background: "var(--panel)",
            border: "1px solid var(--line)", borderRadius: 9, boxShadow: "0 8px 24px rgba(0,0,0,.18)", overflow: "hidden", minWidth: 120,
          }}
        >
          <button
            onClick={() => {
              setMenuOpen(false);
              onDelete();
            }}
            style={{
              display: "flex", alignItems: "center", gap: 7, width: "100%", border: "none", background: "none",
              padding: "8px 12px", fontSize: 12.5, cursor: "pointer", color: "var(--bad)", whiteSpace: "nowrap",
            }}
          >
            <Icon name="trash" size={13} />
            Delete chat
          </button>
        </div>
      )}
    </div>
  );
}

function Sidebar() {
  const { view, setView } = useAppStore();
  const { conversations, activeConversationId, newConversation, selectConversation, deleteConversation } = useChatStore();
  return (
    <div style={{ width: "100%", flex: 1, borderRight: "1px solid var(--line)", background: "var(--panel)", display: "flex", flexDirection: "column", padding: 12, gap: 3 }}>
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
          <ChatRow
            key={c.id}
            title={c.title}
            active={view === "chat" && activeConversationId === c.id}
            onSelect={() => {
              void selectConversation(c.id);
              setView("chat");
            }}
            onDelete={() => void deleteConversation(c.id)}
          />
        ))}
      </div>
      <div style={{ marginTop: "auto", borderTop: "1px solid var(--line)", paddingTop: 8, display: "flex", flexDirection: "column", gap: 3 }}>
        {NAV_ITEMS.map((n) => (
          <button key={n.view} onClick={() => setView(n.view)} data-guide={n.guide} style={navBtnStyle(view === n.view)}>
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
    case "workmode":
      return <WorkmodeView />;
    case "skills":
      return <SkillsView />;
    case "connectors":
      return <ConnectorsView />;
    case "memory":
      return <MemoryView />;
    case "privacy":
      return <PrivacyView />;
    case "settings":
      return <SettingsView />;
  }
}

export function AppShell() {
  const sidebarOpen = useAppStore((s) => s.sidebarOpen);
  return (
    <div style={{ height: "100vh", display: "flex", flexDirection: "column", background: "var(--bg)", overflow: "hidden" }}>
      <TitleBar />
      <div style={{ flex: 1, display: "flex", minHeight: 0 }}>
        {/* Sidebar: width-animated wrapper preserves state while collapsed */}
        <div style={{
          width: sidebarOpen ? 208 : 0,
          flexShrink: 0,
          overflow: "hidden",
          transition: "width 220ms ease",
          display: "flex",
        }}>
          <Sidebar />
        </div>
        <MainContent />
      </div>
    </div>
  );
}
