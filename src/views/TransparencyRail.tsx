import { useEffect } from "react";
import { Icon, type IconName } from "../components/Icon";
import { useAppStore } from "../state/appStore";
import { useActivityStore } from "../state/activityStore";
import { useMemoryStore } from "../state/memoryStore";

export function TransparencyRail() {
  const asstName = useAppStore((s) => s.asstName);
  const { activity, loadActivity } = useActivityStore();
  const { railNote, undoRailNote } = useMemoryStore();

  useEffect(() => {
    void loadActivity();
  }, [loadActivity, railNote]);

  return (
    <div style={{ width: 230, flex: "none", borderLeft: "1px solid var(--line)", background: "var(--panel)", padding: "16px 14px", display: "flex", flexDirection: "column", gap: 12, overflowY: "auto" }}>
      <div style={{ fontFamily: "var(--font-heading)", fontWeight: 600, fontSize: 12.5 }}>What {asstName} knows &amp; does</div>
      {railNote && (
        <div style={{ border: "1px solid var(--accL)", borderRadius: 12, padding: "10px 12px", background: "var(--accSoft)", animation: "fadeUp .3s ease" }}>
          <div style={{ display: "flex", alignItems: "center", gap: 6, fontSize: 11.5, fontWeight: 600, color: "var(--accL)" }}>
            <Icon name="memory" size={14} />
            Memory saved
          </div>
          <div style={{ fontSize: 12, margin: "6px 0", lineHeight: 1.45 }}>&quot;{railNote.content}&quot;</div>
          <div style={{ display: "flex", alignItems: "center", gap: 8 }}>
            <button onClick={() => void undoRailNote()} style={{ border: "1px solid var(--accL)", color: "var(--accL)", background: "none", borderRadius: 6, padding: "2px 10px", fontSize: 11, cursor: "pointer" }}>
              undo
            </button>
            <span style={{ fontSize: 10.5, color: "var(--mut)" }}>{railNote.time}</span>
          </div>
        </div>
      )}
      <div style={{ border: "1px solid var(--line)", borderRadius: 12, padding: "10px 12px" }}>
        <div style={{ display: "flex", alignItems: "center", gap: 6, fontSize: 11.5, fontWeight: 600 }}>
          <Icon name="file" size={14} />
          Activity
        </div>
        <div style={{ display: "flex", flexDirection: "column", gap: 6, marginTop: 8 }}>
          {activity.slice(0, 6).map((a, i) => (
            <div key={i} style={{ display: "flex", gap: 7, fontSize: 11, color: "var(--mut)", lineHeight: 1.4 }}>
              <Icon name={a.icon as IconName} size={13} style={{ flex: "none", marginTop: 1 }} />
              <span style={{ flex: 1, minWidth: 0, whiteSpace: "normal", overflowWrap: "anywhere", wordBreak: "break-word" }}>{a.text}</span>
              <span style={{ flex: "none", fontVariantNumeric: "tabular-nums" }}>{formatTime(a.created_at)}</span>
            </div>
          ))}
          {activity.length === 0 && <div style={{ fontSize: 11, color: "var(--mut)" }}>No actions taken yet.</div>}
        </div>
      </div>
      <div style={{ marginTop: "auto", fontSize: 10.5, color: "var(--mut)", lineHeight: 1.5 }}>
        Everything here is stored locally, in a database you can inspect and wipe from the Privacy dashboard.
      </div>
    </div>
  );
}

function formatTime(sqliteUtc: string): string {
  const d = new Date(sqliteUtc.replace(" ", "T") + "Z");
  if (Number.isNaN(d.getTime())) return "";
  return d.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" });
}
