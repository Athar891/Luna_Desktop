import type { IconName } from "./Icon";
import { Icon } from "./Icon";
import { useAppStore } from "../state/appStore";
import { usePermissionStore } from "../state/permissionStore";

const CATEGORY_META: Record<string, { icon: IconName; title: string }> = {
  files: { icon: "folder", title: "Allow file access?" },
  reminders: { icon: "bell", title: "Allow reminders & notifications?" },
  smart_home: { icon: "bulb", title: "Allow smart home control?" },
  email: { icon: "mail", title: "Allow email access?" },
  workmode: { icon: "folderOpen", title: "Let Luna organize this folder?" },
  // Phase 10G: the Skill Engine's computer-control category — every actuating skill
  // (clicking, typing, launching apps) gates on this at the (category, scope) granularity
  // `permissions::is_granted` already enforces backend-side.
  computer_control: { icon: "hand", title: "Let Luna control your screen?" },
};

export function PermissionModal() {
  const pending = usePermissionStore((s) => s.pending);
  const { allow, allowOnce, deny } = usePermissionStore();
  const asstName = useAppStore((s) => s.asstName);

  if (!pending) return null;
  const meta = CATEGORY_META[pending.category] ?? { icon: "shield" as IconName, title: "Allow this action?" };

  return (
    <div style={{ position: "fixed", inset: 0, background: "rgba(12,10,24,.45)", backdropFilter: "blur(2px)", display: "flex", alignItems: "center", justifyContent: "center", zIndex: 50 }}>
      <div style={{ width: 340, background: "var(--panel)", border: "1px solid var(--line)", borderRadius: 18, padding: 22, display: "flex", flexDirection: "column", gap: 12, boxShadow: "0 24px 70px rgba(0,0,0,.35)", animation: "popIn .25s ease" }}>
        <div style={{ display: "flex", alignItems: "center", gap: 10 }}>
          <div style={{ width: 40, height: 40, borderRadius: 12, background: "var(--accSoft)", display: "flex", alignItems: "center", justifyContent: "center", color: "var(--accL)" }}>
            <Icon name={meta.icon} size={20} />
          </div>
          <b style={{ fontSize: 16, fontFamily: "var(--font-heading)" }}>{meta.title}</b>
        </div>
        <div style={{ fontSize: 13, color: "var(--mut)", lineHeight: 1.5 }}>
          {asstName} wants to <b style={{ color: "var(--text)" }}>{pending.description}</b> in:
        </div>
        <span style={{ alignSelf: "flex-start", fontFamily: "var(--font-mono)", fontSize: 12, border: "1px solid var(--line)", background: "var(--panel2)", borderRadius: 8, padding: "5px 11px" }}>
          {pending.scope}
        </span>
        <div style={{ fontSize: 11.5, color: "var(--mut)", lineHeight: 1.5 }}>
          Scoped to what's shown above only. You can revoke this anytime in the Privacy dashboard.
        </div>
        <div style={{ display: "flex", gap: 8, marginTop: 4 }}>
          <button onClick={allow} style={{ flex: 1, background: "var(--acc)", color: "#fff", border: "none", borderRadius: 9, padding: "9px 0", fontSize: 13, fontWeight: 600, cursor: "pointer" }}>
            Allow
          </button>
          <button onClick={allowOnce} style={{ flex: 1, background: "none", border: "1px solid var(--line)", borderRadius: 9, padding: "9px 0", fontSize: 13, cursor: "pointer" }}>
            Just once
          </button>
          <button onClick={deny} style={{ flex: 1, background: "none", border: "1px solid var(--line)", borderRadius: 9, padding: "9px 0", fontSize: 13, cursor: "pointer", color: "var(--mut)" }}>
            Deny
          </button>
        </div>
      </div>
    </div>
  );
}
