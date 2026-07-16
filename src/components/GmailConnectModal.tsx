import { useState } from "react";
import { Icon } from "./Icon";
import { useConnectorsStore } from "../state/connectorsStore";

const STATUS_COPY: Record<string, string> = {
  opening_browser: "Opening your browser to approve access…",
  exchanging_code: "Finishing sign-in…",
  syncing: "Syncing your last 200 primary-inbox messages…",
};

export function GmailConnectModal({ onClose }: { onClose: () => void }) {
  const [clientId, setClientId] = useState("");
  const [clientSecret, setClientSecret] = useState("");
  const connecting = useConnectorsStore((s) => s.connecting === "gmail");
  const status = useConnectorsStore((s) => s.gmailOAuthStatus);
  const { connectGmailOAuth, cancelGmailConnect } = useConnectorsStore();

  const submit = () => {
    if (!clientId.trim() || !clientSecret.trim()) return;
    void connectGmailOAuth(clientId.trim(), clientSecret.trim());
  };

  const cancel = () => {
    if (connecting) void cancelGmailConnect();
    else onClose();
  };

  return (
    <div style={{ position: "fixed", inset: 0, background: "rgba(12,10,24,.45)", backdropFilter: "blur(2px)", display: "flex", alignItems: "center", justifyContent: "center", zIndex: 50 }}>
      <div style={{ width: 420, background: "var(--panel)", border: "1px solid var(--line)", borderRadius: 18, padding: 22, display: "flex", flexDirection: "column", gap: 12, boxShadow: "0 24px 70px rgba(0,0,0,.35)", animation: "popIn .25s ease" }}>
        <div style={{ display: "flex", alignItems: "center", gap: 10 }}>
          <div style={{ width: 40, height: 40, borderRadius: 12, background: "var(--accSoft)", display: "flex", alignItems: "center", justifyContent: "center", color: "var(--accL)" }}>
            <Icon name="mail" size={19} />
          </div>
          <b style={{ fontSize: 16, fontFamily: "var(--font-heading)" }}>Connect Gmail</b>
        </div>
        <div style={{ fontSize: 12.5, color: "var(--mut)", lineHeight: 1.55 }}>
          Create a free <b style={{ color: "var(--text)" }}>Desktop app</b> OAuth client at{" "}
          <b style={{ color: "var(--text)" }}>console.cloud.google.com</b> (enable the Gmail API, add yourself as a test user on the consent
          screen), then paste its Client ID and Secret below. Luna can read your primary inbox and create drafts for you to review — it never
          sends anything on its own.
        </div>
        <input
          value={clientId}
          onChange={(e) => setClientId(e.target.value)}
          placeholder="Client ID (…apps.googleusercontent.com)"
          disabled={connecting}
          style={{ border: "1.5px solid var(--line)", background: "var(--panel2)", borderRadius: 10, padding: "9px 12px", fontSize: 13, fontFamily: "var(--font-mono)" }}
        />
        <input
          value={clientSecret}
          onChange={(e) => setClientSecret(e.target.value)}
          placeholder="Client secret (GOCSPX-…)"
          disabled={connecting}
          type="password"
          style={{ border: "1.5px solid var(--line)", background: "var(--panel2)", borderRadius: 10, padding: "9px 12px", fontSize: 13, fontFamily: "var(--font-mono)" }}
        />
        {connecting && (
          <div style={{ display: "flex", alignItems: "center", gap: 8, fontSize: 12, color: "var(--accL)" }}>
            <span style={{ width: 12, height: 12, border: "2px solid var(--accL)", borderTopColor: "transparent", borderRadius: "50%", display: "inline-block", animation: "spin 1s linear infinite" }} />
            {STATUS_COPY[status ?? ""] ?? "Connecting…"}
          </div>
        )}
        <div style={{ display: "flex", gap: 8, marginTop: 4 }}>
          <button
            onClick={submit}
            disabled={connecting || !clientId.trim() || !clientSecret.trim()}
            style={{ flex: 1, background: "var(--acc)", color: "#fff", border: "none", borderRadius: 9, padding: "9px 0", fontSize: 13, fontWeight: 600, cursor: connecting ? "default" : "pointer", opacity: connecting || !clientId.trim() || !clientSecret.trim() ? 0.6 : 1 }}
          >
            {connecting ? "Connecting…" : "Connect"}
          </button>
          <button onClick={cancel} style={{ flex: 1, background: "none", border: "1px solid var(--line)", borderRadius: 9, padding: "9px 0", fontSize: 13, cursor: "pointer", color: "var(--mut)" }}>
            Cancel
          </button>
        </div>
      </div>
    </div>
  );
}
