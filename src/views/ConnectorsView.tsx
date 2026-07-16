import { useEffect, useState } from "react";
import { Icon, type IconName } from "../components/Icon";
import { Toggle } from "../components/Toggle";
import type { ConnectorKey } from "../lib/ipc";
import { useAppStore } from "../state/appStore";
import { useConnectorsStore } from "../state/connectorsStore";
import { useToastStore } from "../state/toastStore";

interface ConnectorDef {
  key: ConnectorKey;
  name: string;
  icon: IconName;
  desc: string;
  scope: string;
  real: boolean;
}

const CONNECTOR_DEFS: ConnectorDef[] = [
  { key: "gmail", name: "Gmail", icon: "mail", desc: "Read your inbox so Luna can summarize, search and draft replies to email.", scope: "Read-only + draft-only · Primary inbox", real: true },
  { key: "calendar", name: "Calendar", icon: "calendar", desc: 'Let Luna see your events to answer "what does my day look like?"', scope: "Read-only · events & invites", real: false },
  { key: "notion", name: "Notion", icon: "grid", desc: "Search your pages and databases straight from chat.", scope: "Read-only · pages you select", real: true },
  { key: "notes", name: "Notes", icon: "pencil", desc: "Bring your notes into Luna's local search and memory.", scope: "Read-only · notes & folders", real: true },
];

/* ── Shared button styles ─────────────────────────────────────────── */
const btnBase: React.CSSProperties = {
  display: "inline-flex",
  alignItems: "center",
  justifyContent: "center",
  gap: 6,
  borderRadius: 9,
  padding: "6px 14px",
  fontSize: 13,
  fontWeight: 500,
  cursor: "pointer",
  transition: "opacity .15s",
  whiteSpace: "nowrap",
};

const btnPrimary: React.CSSProperties = {
  ...btnBase,
  background: "var(--acc)",
  color: "#fff",
  border: "none",
  fontWeight: 600,
};

const btnSecondary: React.CSSProperties = {
  ...btnBase,
  background: "none",
  border: "1px solid var(--line)",
  color: "var(--mut)",
};

const btnDestructive: React.CSSProperties = {
  ...btnBase,
  background: "none",
  border: "1px solid var(--line)",
  color: "var(--bad)",
};

const btnDisabled: React.CSSProperties = {
  ...btnBase,
  background: "var(--panel2)",
  color: "var(--mut)",
  border: "1px solid var(--line)",
  cursor: "not-allowed",
};

/* ── Notion connect modal ─────────────────────────────────────────── */
function NotionConnectModal({ onClose }: { onClose: () => void }) {
  const [token, setToken] = useState("");
  const connectNotionToken = useConnectorsStore((s) => s.connectNotionToken);
  const connecting = useConnectorsStore((s) => s.connecting === "notion");

  const submit = async () => {
    if (!token.trim()) return;
    const ok = await connectNotionToken(token.trim());
    if (ok) onClose();
  };

  return (
    <div style={{ position: "fixed", inset: 0, background: "rgba(12,10,24,.45)", backdropFilter: "blur(2px)", display: "flex", alignItems: "center", justifyContent: "center", zIndex: 50 }}>
      <div style={{ width: 380, background: "var(--panel)", border: "1px solid var(--line)", borderRadius: 18, padding: 22, display: "flex", flexDirection: "column", gap: 12, boxShadow: "0 24px 70px rgba(0,0,0,.35)", animation: "popIn .25s ease" }}>
        <div style={{ display: "flex", alignItems: "center", gap: 10 }}>
          <div style={{ width: 40, height: 40, borderRadius: 12, background: "var(--accSoft)", display: "flex", alignItems: "center", justifyContent: "center", color: "var(--accL)" }}>
            <Icon name="grid" size={19} />
          </div>
          <b style={{ fontSize: 14, fontFamily: "var(--font-heading)" }}>Connect Notion</b>
        </div>
        <div style={{ fontSize: 13, color: "var(--mut)", lineHeight: 1.55 }}>
          Create an internal integration at <b style={{ color: "var(--text)" }}>notion.so/my-integrations</b>, share the pages you want Luna to see with
          it, then paste its secret below.
        </div>
        <input
          value={token}
          onChange={(e) => setToken(e.target.value)}
          placeholder="secret_..."
          style={{ border: "1.5px solid var(--line)", background: "var(--panel2)", borderRadius: 10, padding: "9px 12px", fontSize: 13, fontFamily: "var(--font-mono)" }}
        />
        <div style={{ display: "flex", gap: 8, marginTop: 4 }}>
          <button
            onClick={() => void submit()}
            disabled={connecting || !token.trim()}
            data-guide="authorize-btn"
            style={{ ...btnPrimary, flex: 1, opacity: connecting || !token.trim() ? 0.6 : 1, cursor: connecting ? "default" : "pointer" }}
          >
            {connecting ? "Connecting…" : "Connect"}
          </button>
          <button onClick={onClose} style={{ ...btnSecondary, flex: 1 }}>
            Cancel
          </button>
        </div>
      </div>
    </div>
  );
}

/* ── Main view ────────────────────────────────────────────────────── */
export function ConnectorsView() {
  const internetOn = useAppStore((s) => s.internetOn);
  const setInternetOn = useAppStore((s) => s.setInternetOn);
  const { connectors, connecting, notionModalOpen, load, disconnect, syncNotesNow, setNotionModalOpen, setGmailModalOpen, syncGmailManually } = useConnectorsStore();

  useEffect(() => {
    void load();
  }, [load]);

  const toggleInternet = () => {
    const next = !internetOn;
    setInternetOn(next);
    if (next) {
      useToastStore.getState().show("globe", "Back online", "Connected services can sync again.");
    } else {
      useToastStore.getState().show("pause", "Connectors paused", "Nothing will sync until you re-enable internet access.");
    }
  };

  const anyConnected = Object.values(connectors).some((c) => c?.connected);

  return (
    /* ── Centering shell: fills the available panel, scrollable ── */
    <div style={{ flex: 1, minWidth: 0, overflowY: "auto", display: "flex", justifyContent: "center", padding: "28px 24px" }}>
      {/* ── Content block: max-width capped, centered ── */}
      <div style={{ width: "100%", maxWidth: 740, display: "flex", flexDirection: "column", gap: 18 }}>

        {/* Page heading */}
        <h2 style={{ margin: 0, fontFamily: "var(--font-heading)", fontSize: 18, fontWeight: 700, display: "flex", alignItems: "center", gap: 8 }}>
          <Icon name="globe" size={19} style={{ color: "var(--accL)" }} />
          Connectors
        </h2>

        {/* Internet Access banner */}
        <div style={{ border: "1.5px solid var(--line)", background: "var(--panel)", borderRadius: 16, padding: "16px 18px", display: "flex", gap: 14, alignItems: "flex-start" }}>
          <div style={{ width: 42, height: 42, flexShrink: 0, borderRadius: 12, background: "var(--accSoft)", display: "flex", alignItems: "center", justifyContent: "center", color: "var(--accL)" }}>
            <Icon name="globe" size={21} />
          </div>
          <div style={{ flex: 1, display: "flex", flexDirection: "column", gap: 5, minWidth: 0 }}>
            <div style={{ display: "flex", alignItems: "center", gap: 8, flexWrap: "wrap" }}>
              <b style={{ fontSize: 14, fontFamily: "var(--font-heading)" }}>Internet Access</b>
              <span style={{ fontSize: 11, fontWeight: 600, color: internetOn ? "var(--accL)" : "var(--good)" }}>
                {internetOn ? "ON — online features allowed" : "OFF — fully offline"}
              </span>
            </div>
            <div style={{ fontSize: 13, color: "var(--mut)", lineHeight: 1.55 }}>
              Master switch for everything online. While off, Luna is a fully offline app — no requests leave this machine. Turning it on lets you connect
              external services below; only the ones you connect are ever contacted.
            </div>
          </div>
          <Toggle on={internetOn} onToggle={toggleInternet} size="lg" dataGuide="internet-toggle" />
        </div>

        {/* Section label + warning pills */}
        <div style={{ display: "flex", alignItems: "center", gap: 10, flexWrap: "wrap" }}>
          <div style={{ fontSize: 11, fontWeight: 600, letterSpacing: ".07em", textTransform: "uppercase", color: "var(--mut)" }}>External services</div>
          {!internetOn && (
            <span style={{ display: "inline-flex", alignItems: "center", gap: 5, fontSize: 11, color: "#c07a2b", background: "color-mix(in oklab,#c07a2b,transparent 90%)", padding: "3px 10px", borderRadius: 99 }}>
              <Icon name="lock" size={11} />
              Enable Internet Access to connect external services
            </span>
          )}
          {!internetOn && anyConnected && (
            <span style={{ display: "inline-flex", alignItems: "center", gap: 5, fontSize: 11, color: "#c07a2b", background: "color-mix(in oklab,#c07a2b,transparent 90%)", padding: "3px 10px", borderRadius: 99 }}>
              <Icon name="pause" size={11} />
              Connected services are paused while offline
            </span>
          )}
        </div>

        {/* ── Connector cards grid ── */}
        <div style={{ display: "grid", gridTemplateColumns: "repeat(auto-fit, minmax(280px, 1fr))", gap: 12 }}>
          {CONNECTOR_DEFS.map((def) => {
            const row = connectors[def.key];
            const isConnected = !!row?.connected && internetOn;
            const isPaused = !!row?.connected && !internetOn;
            const isConnecting = connecting === def.key;
            const canConnect = internetOn && !row?.connected && !isConnecting;

            let status = "Disabled";
            let badgeColor = "var(--mut)";
            if (isConnecting) {
              status = "Connecting…";
              badgeColor = "var(--accL)";
            } else if (isConnected) {
              status = "Connected";
              badgeColor = "var(--good)";
            } else if (isPaused) {
              status = "Paused";
              badgeColor = "#c07a2b";
            } else if (internetOn && !def.real) {
              status = "Needs setup";
              badgeColor = "var(--mut)";
            } else if (internetOn) {
              status = "Available";
              badgeColor = "var(--accL)";
            }

            const onConnect = () => {
              if (!def.real) {
                useToastStore.getState().show("x", "Not available yet", `${def.name} needs a Google OAuth client — coming in a later update.`);
                return;
              }
              if (def.key === "notion") setNotionModalOpen(true);
              else if (def.key === "notes") void syncNotesNow();
              else if (def.key === "gmail") setGmailModalOpen(true);
            };

            return (
              <div
                key={def.key}
                style={{
                  border: "1px solid var(--line)",
                  background: "var(--panel)",
                  borderRadius: 14,
                  padding: "15px 16px",
                  display: "flex",
                  flexDirection: "column",
                  gap: 10,
                  opacity: !internetOn && !row?.connected ? 0.55 : 1,
                  transition: "opacity .2s",
                }}
              >
                {/* Card header: icon + name + status badge */}
                <div style={{ display: "flex", alignItems: "center", gap: 10 }}>
                  <div style={{ width: 36, height: 36, flexShrink: 0, borderRadius: 10, background: "var(--accSoft)", display: "flex", alignItems: "center", justifyContent: "center", color: "var(--accL)" }}>
                    <Icon name={def.icon} size={18} />
                  </div>
                  <b style={{ fontSize: 14, flex: 1, minWidth: 0 }}>{def.name}</b>
                  <span style={{
                    flexShrink: 0,
                    marginLeft: "auto",
                    fontSize: 11,
                    letterSpacing: ".03em",
                    borderRadius: 99,
                    padding: "3px 10px",
                    border: `1px solid ${badgeColor}`,
                    color: badgeColor,
                    fontWeight: 600,
                  }}>
                    {status}
                  </span>
                </div>

                {/* Description */}
                <div style={{ fontSize: 13, color: "var(--mut)", lineHeight: 1.5 }}>{def.desc}</div>

                {/* Connected state */}
                {isConnected && (
                  <div style={{ borderTop: "1px solid var(--line)", paddingTop: 10, display: "flex", flexDirection: "column", gap: 6 }}>
                    <div style={{ display: "flex", alignItems: "center", gap: 6, fontSize: 11, color: "var(--mut)" }}>
                      <Icon name="shieldCheck" size={12} style={{ color: "var(--good)", flexShrink: 0 }} />
                      {row?.scope}
                    </div>
                    <div style={{ fontSize: 13, color: "var(--text)", fontWeight: 500 }}>{row?.summary}</div>
                    <div style={{ display: "flex", alignItems: "center", gap: 8, marginTop: 2, flexWrap: "wrap" }}>
                      <span style={{ fontSize: 11, color: "var(--mut)" }}>Last synced {row?.last_sync}</span>
                      <div style={{ display: "flex", gap: 8, marginLeft: "auto" }}>
                        {def.key === "gmail" && (
                          <button onClick={() => void syncGmailManually()} style={btnSecondary}>
                            Sync now
                          </button>
                        )}
                        <button onClick={() => void disconnect(def.key)} style={btnDestructive}>
                          Disconnect
                        </button>
                      </div>
                    </div>
                  </div>
                )}

                {/* Paused state */}
                {isPaused && (
                  <div style={{ borderTop: "1px solid var(--line)", paddingTop: 10, display: "flex", flexDirection: "column", gap: 8 }}>
                    <div style={{ display: "flex", alignItems: "flex-start", gap: 6, fontSize: 13, color: "#c07a2b", lineHeight: 1.5 }}>
                      <Icon name="pause" size={13} style={{ flexShrink: 0, marginTop: 1 }} />
                      Connected, but inactive — Internet Access is off. No data is being fetched.
                    </div>
                    <button onClick={() => void disconnect(def.key)} style={{ ...btnDestructive, alignSelf: "flex-start" }}>
                      Disconnect
                    </button>
                  </div>
                )}

                {/* Connecting spinner */}
                {isConnecting && (
                  <div style={{ display: "flex", alignItems: "center", gap: 8, fontSize: 13, color: "var(--accL)" }}>
                    <span style={{ width: 12, height: 12, border: "2px solid var(--accL)", borderTopColor: "transparent", borderRadius: "50%", display: "inline-block", animation: "spin 1s linear infinite", flexShrink: 0 }} />
                    Syncing…
                  </div>
                )}

                {/* Connect button */}
                {!isConnected && !isPaused && !isConnecting && (
                  <button
                    onClick={onConnect}
                    disabled={!internetOn}
                    data-guide={def.key === "notion" ? "notion-connect" : undefined}
                    style={canConnect ? { ...btnPrimary, alignSelf: "flex-start" } : { ...btnDisabled, alignSelf: "flex-start" }}
                  >
                    <Icon name="link" size={13} />
                    Connect
                  </button>
                )}
              </div>
            );
          })}
        </div>

        {/* Footer disclaimer */}
        <div style={{ fontSize: 11, color: "var(--mut)", lineHeight: 1.6 }}>
          Connected services are read over the internet, but everything Luna indexes from them is stored locally — disconnect any service and its synced
          data is deleted from this device.
        </div>

      </div>

      {notionModalOpen && <NotionConnectModal onClose={() => setNotionModalOpen(false)} />}
    </div>
  );
}
