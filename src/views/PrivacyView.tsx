import { useEffect, useState } from "react";
import { Icon, type IconName } from "../components/Icon";
import {
  type ActivityRow,
  clearActivityLog,
  grantPermission,
  listActivity,
  listPermissions,
  type PermissionRow,
  revokeAllPermissions,
  revokePermission,
} from "../lib/ipc";
import { useAppStore } from "../state/appStore";
import { useMemoryStore } from "../state/memoryStore";
import { useToastStore } from "../state/toastStore";

const CATEGORY_ICON: Record<string, IconName> = {
  files: "folder",
  reminders: "bell",
  smart_home: "bulb",
  email: "mail",
  workmode: "folderOpen",
  computer_control: "hand",
};

function categoryLabel(p: PermissionRow): string {
  const name = p.category.replace("_", " ");
  return `${name[0].toUpperCase()}${name.slice(1)} — ${p.scope}`;
}

function formatTime(sqliteUtc: string): string {
  const d = new Date(sqliteUtc.replace(" ", "T") + "Z");
  if (Number.isNaN(d.getTime())) return "";
  return d.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" });
}

export function PrivacyView() {
  const { modelLabel, asstName, haUrl, haToken } = useAppStore();
  const haConfigured = !!haUrl && !!haToken;
  const clearMemories = useMemoryStore((s) => s.deleteAll);
  const [permissions, setPermissions] = useState<PermissionRow[]>([]);
  const [activity, setActivity] = useState<ActivityRow[]>([]);
  const [confirmWipe, setConfirmWipe] = useState(false);

  const loadPermissions = () => void listPermissions().then(setPermissions);
  const loadActivity = () => void listActivity(50).then(setActivity);

  useEffect(() => {
    loadPermissions();
    loadActivity();
  }, []);

  const toggle = async (p: PermissionRow) => {
    if (p.granted) {
      await revokePermission(p.category, p.scope);
    } else {
      await grantPermission(p.category, p.scope);
    }
    loadPermissions();
  };

  const wipeAll = async () => {
    if (!confirmWipe) {
      setConfirmWipe(true);
      return;
    }
    await Promise.all([clearMemories(), clearActivityLog(), revokeAllPermissions()]);
    setConfirmWipe(false);
    loadPermissions();
    loadActivity();
    useToastStore.getState().show("trash", "All data deleted", "Memories, activity log and permissions wiped");
  };

  return (
    <div style={{ flex: 1, minWidth: 0, padding: "26px 30px", display: "flex", flexDirection: "column", gap: 16, overflowY: "auto" }}>
      <h2 style={{ margin: 0, fontFamily: "var(--font-heading)", fontSize: 19, display: "flex", alignItems: "center", gap: 9 }}>
        <Icon name="shield" size={20} style={{ color: "var(--accL)" }} />
        Privacy Dashboard
      </h2>
      <div style={{ display: "grid", gridTemplateColumns: "1fr 1fr", gap: 22, alignItems: "start" }}>
        <div style={{ display: "flex", flexDirection: "column", gap: 9 }}>
          <div style={{ fontSize: 12, fontWeight: 600, letterSpacing: ".06em", textTransform: "uppercase", color: "var(--mut)" }}>Permissions</div>
          {permissions.map((p) => (
            <div key={`${p.category}:${p.scope}`} style={{ display: "flex", alignItems: "center", gap: 10, border: "1px solid var(--line)", background: "var(--panel)", borderRadius: 12, padding: "10px 14px" }}>
              <Icon name={CATEGORY_ICON[p.category] ?? "shield"} size={16} style={{ color: "var(--accL)", flex: "none" }} />
              <span style={{ flex: 1, fontSize: 13 }}>{categoryLabel(p)}</span>
              <button
                onClick={() => void toggle(p)}
                style={{ width: 36, height: 20, borderRadius: 99, border: "none", cursor: "pointer", position: "relative", flex: "none", background: p.granted ? "var(--acc)" : "var(--line)" }}
              >
                <i style={{ position: "absolute", top: 3, left: p.granted ? 19 : 3, width: 14, height: 14, borderRadius: "50%", background: "#fff", display: "block", transition: "left .2s" }} />
              </button>
            </div>
          ))}
          {permissions.length === 0 && <div style={{ fontSize: 12.5, color: "var(--mut)" }}>No permissions granted yet.</div>}

          <div style={{ fontSize: 12, fontWeight: 600, letterSpacing: ".06em", textTransform: "uppercase", color: "var(--mut)", marginTop: 8 }}>Integrations</div>
          <div style={{ display: "flex", alignItems: "center", gap: 10, border: "1px solid var(--line)", background: "var(--panel)", borderRadius: 12, padding: "10px 14px" }}>
            <Icon name="home" size={16} style={{ color: "var(--accL)", flex: "none" }} />
            <span style={{ flex: 1, fontSize: 13 }}>Home Assistant</span>
            <span style={{ fontSize: 10.5, color: haConfigured ? "var(--good)" : "var(--mut)", border: `1px solid ${haConfigured ? "var(--good)" : "var(--line)"}`, borderRadius: 99, padding: "2px 9px" }}>
              {haConfigured ? "configured" : "not configured"}
            </span>
          </div>
          <div style={{ display: "flex", alignItems: "center", gap: 10, border: "1px solid var(--line)", background: "var(--panel)", borderRadius: 12, padding: "10px 14px" }}>
            <Icon name="cpu" size={16} style={{ color: "var(--accL)", flex: "none" }} />
            <span style={{ flex: 1, fontSize: 13 }}>Local model: {modelLabel}</span>
            <span style={{ fontSize: 10.5, color: "var(--mut)", border: "1px solid var(--line)", borderRadius: 99, padding: "2px 9px" }}>swap in Settings</span>
          </div>
        </div>

        <div style={{ display: "flex", flexDirection: "column", gap: 9 }}>
          <div style={{ fontSize: 12, fontWeight: 600, letterSpacing: ".06em", textTransform: "uppercase", color: "var(--mut)" }}>Activity log</div>
          <div style={{ border: "1px solid var(--line)", background: "var(--panel)", borderRadius: 12, padding: "12px 14px", display: "flex", flexDirection: "column", gap: 9, minHeight: 200 }}>
            {activity.map((a, i) => (
              <div key={i} style={{ display: "flex", gap: 9, fontSize: 12.5, alignItems: "center" }}>
                <Icon name={a.icon as IconName} size={14} style={{ flex: "none", color: "var(--mut)" }} />
                <span style={{ flex: 1 }}>{a.text}</span>
                <span style={{ flex: "none", fontSize: 11, color: "var(--mut)", fontVariantNumeric: "tabular-nums" }}>{formatTime(a.created_at)}</span>
              </div>
            ))}
            {activity.length === 0 && <div style={{ color: "var(--mut)", fontSize: 12.5 }}>No actions taken yet.</div>}
          </div>
          <button
            onClick={() => void wipeAll()}
            style={{ alignSelf: "flex-start", border: "1.5px solid var(--bad)", color: confirmWipe ? "#fff" : "var(--bad)", background: confirmWipe ? "var(--bad)" : "transparent", borderRadius: 9, padding: "7px 16px", fontSize: 12.5, cursor: "pointer", fontWeight: 500 }}
          >
            {confirmWipe ? "Really wipe everything? Click again" : "Delete all data"}
          </button>
        </div>
      </div>
      <div style={{ fontSize: 11, color: "var(--mut)" }}>{asstName} never sends this data anywhere — it all lives in a local SQLite database you can inspect yourself.</div>
    </div>
  );
}
