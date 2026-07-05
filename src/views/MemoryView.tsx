import { useEffect, useState } from "react";
import { Icon } from "../components/Icon";
import { useAppStore } from "../state/appStore";
import { useMemoryStore } from "../state/memoryStore";
import type { MemoryRow } from "../lib/ipc";

const CATEGORIES = ["all", "preference", "fact", "summary"] as const;
type Category = (typeof CATEGORIES)[number];

const CAT_COLORS: Record<string, string> = {
  preference: "var(--accL)",
  fact: "var(--good)",
  summary: "var(--mut)",
  style: "var(--accL)",
};

function sourceLabel(m: MemoryRow): string {
  const date = new Date(m.created_at.replace(" ", "T") + "Z").toLocaleDateString([], { month: "short", day: "numeric" });
  return m.source_conversation_id != null ? `from chat · ${date}` : `manual · ${date}`;
}

export function MemoryView() {
  const asstName = useAppStore((s) => s.asstName);
  const { memories, loadMemories, deleteOne, deleteAll } = useMemoryStore();
  const [filter, setFilter] = useState<Category>("all");
  const [confirmDelAll, setConfirmDelAll] = useState(false);

  useEffect(() => {
    void loadMemories();
  }, [loadMemories]);

  const count = (c: Category) => (c === "all" ? memories.length : memories.filter((m) => m.category === c).length);
  const filtered = filter === "all" ? memories : memories.filter((m) => m.category === filter);

  const onDeleteAll = () => {
    if (!confirmDelAll) {
      setConfirmDelAll(true);
      return;
    }
    void deleteAll();
    setConfirmDelAll(false);
  };

  return (
    <div style={{ flex: 1, minWidth: 0, padding: "26px 30px", display: "flex", flexDirection: "column", gap: 14, overflowY: "auto" }}>
      <div style={{ display: "flex", alignItems: "center", gap: 12 }}>
        <h2 style={{ margin: 0, fontFamily: "var(--font-heading)", fontSize: 19, display: "flex", alignItems: "center", gap: 9 }}>
          <Icon name="memory" size={20} style={{ color: "var(--accL)" }} />
          What {asstName} remembers
        </h2>
        <button
          onClick={onDeleteAll}
          style={{
            marginLeft: "auto", border: "1.5px solid var(--bad)", color: confirmDelAll ? "#fff" : "var(--bad)",
            background: confirmDelAll ? "var(--bad)" : "transparent", borderRadius: 9, padding: "6px 14px", fontSize: 12.5, cursor: "pointer", fontWeight: 500,
          }}
        >
          {confirmDelAll ? "Really delete all? Click again" : "Delete all memories"}
        </button>
      </div>

      <div style={{ display: "flex", gap: 8 }}>
        {CATEGORIES.map((c) => {
          const active = c === filter;
          return (
            <button
              key={c}
              onClick={() => {
                setFilter(c);
                setConfirmDelAll(false);
              }}
              style={{
                padding: "5px 14px", borderRadius: 99, cursor: "pointer", fontSize: 12.5,
                border: "1.5px solid " + (active ? "var(--accL)" : "var(--line)"),
                background: active ? "var(--accSoft)" : "transparent",
                color: active ? "var(--accL)" : "var(--mut)",
                fontWeight: active ? 600 : 400,
              }}
            >
              {c[0].toUpperCase() + c.slice(1)} · {count(c)}
            </button>
          );
        })}
      </div>

      <div style={{ display: "flex", flexDirection: "column", gap: 8 }}>
        {filtered.map((m) => (
          <div key={m.id} style={{ display: "flex", alignItems: "center", gap: 12, border: "1px solid var(--line)", background: "var(--panel)", borderRadius: 12, padding: "11px 15px", animation: "fadeUp .25s ease" }}>
            <span style={{ fontSize: 10, letterSpacing: ".05em", border: `1px solid ${CAT_COLORS[m.category] ?? "var(--mut)"}`, color: CAT_COLORS[m.category] ?? "var(--mut)", borderRadius: 99, padding: "2px 9px", flex: "none" }}>
              {m.category}
            </span>
            <div style={{ flex: 1, fontSize: 13.5 }}>{m.content}</div>
            <span style={{ fontSize: 11, color: "var(--mut)", flex: "none" }}>{sourceLabel(m)}</span>
            <button
              onClick={() => void deleteOne(m.id)}
              style={{ border: "1px solid var(--line)", color: "var(--bad)", background: "none", borderRadius: 7, width: 24, height: 24, fontSize: 12, cursor: "pointer", flex: "none" }}
            >
              <Icon name="x" size={13} />
            </button>
          </div>
        ))}
        {filtered.length === 0 && (
          <div style={{ border: "1.5px dashed var(--line)", borderRadius: 12, padding: 30, textAlign: "center", color: "var(--mut)", fontSize: 13 }}>
            No memories stored. Tell {asstName} something to remember in chat.
          </div>
        )}
      </div>

      <div style={{ marginTop: "auto", display: "inline-flex", alignItems: "center", gap: 6, fontSize: 12, color: "var(--good)" }}>
        <Icon name="lock" size={14} />
        Stored locally in SQLite — nothing is synced anywhere.
      </div>
    </div>
  );
}
