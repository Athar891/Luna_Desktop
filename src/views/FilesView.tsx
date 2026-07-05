import { useEffect } from "react";
import { Icon, type IconName } from "../components/Icon";
import { openPath, type FileEntry, type SortField } from "../lib/ipc";
import { useFilesStore } from "../state/filesStore";
import { useToastStore } from "../state/toastStore";

const CATEGORY_ICON: Record<string, IconName> = {
  Folder: "folder",
  PDF: "file",
  Document: "doc",
  Text: "doc",
  Spreadsheet: "grid",
  Presentation: "slides",
  Image: "image",
  Code: "code",
  File: "file",
};

const SORT_FIELDS: { field: SortField; label: string }[] = [
  { field: "name", label: "Name" },
  { field: "date", label: "Date" },
  { field: "size", label: "Size" },
  { field: "type", label: "Type" },
];

function formatSize(b: number): string {
  if (b < 1024) return `${b} B`;
  if (b < 1024 * 1024) return `${(b / 1024).toFixed(0)} KB`;
  return `${(b / (1024 * 1024)).toFixed(1)} MB`;
}

function basename(p: string): string {
  return p.split(/[/\\]/).filter(Boolean).pop() ?? p;
}

export function FilesView() {
  const { scope, granted, path, sortField, sortDir, listing, error, init, grantAccess, navigateInto, navigateToCrumb, setSort } = useFilesStore();

  useEffect(() => {
    void init();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  const openEntry = async (e: FileEntry) => {
    if (e.is_folder) {
      navigateInto(e.name);
      return;
    }
    try {
      const full = [scope, ...path, e.name].join("/");
      await openPath(full);
    } catch (err) {
      useToastStore.getState().show("x", "Couldn't open file", String(err));
    }
  };

  if (!granted) {
    return (
      <div style={{ flex: 1, minWidth: 0, padding: "24px 30px", display: "flex", flexDirection: "column", gap: 16, overflowY: "auto" }}>
        <div style={{ flex: 1, display: "flex", flexDirection: "column", alignItems: "center", justifyContent: "center", gap: 16, textAlign: "center", padding: "40px 20px" }}>
          <div style={{ width: 78, height: 78, borderRadius: 20, background: "var(--accSoft)", display: "flex", alignItems: "center", justifyContent: "center", color: "var(--accL)" }}>
            <Icon name="folderOpen" size={38} />
          </div>
          <h2 style={{ margin: 0, fontFamily: "var(--font-heading)", fontSize: 20 }}>Browse a folder with Luna</h2>
          <div style={{ maxWidth: 380, fontSize: 13.5, lineHeight: 1.6, color: "var(--mut)" }}>
            Grant read access to a folder and Luna will scan it locally — telling you what's inside, sorting by name, date, size or type. Nothing is uploaded or synced.
          </div>
          <button
            onClick={() => void grantAccess()}
            style={{ display: "inline-flex", alignItems: "center", gap: 8, background: "var(--acc)", color: "#fff", border: "none", borderRadius: 11, padding: "11px 22px", fontSize: 14, fontWeight: 600, cursor: "pointer" }}
          >
            <Icon name="folder" size={16} />
            Grant folder access
          </button>
        </div>
      </div>
    );
  }

  const crumbs = [basename(scope ?? ""), ...path];

  return (
    <div style={{ flex: 1, minWidth: 0, padding: "24px 30px", display: "flex", flexDirection: "column", gap: 16, overflowY: "auto" }}>
      <div style={{ display: "flex", alignItems: "center", gap: 8, flexWrap: "wrap" }}>
        <Icon name="folderOpen" size={20} style={{ color: "var(--accL)" }} />
        <div style={{ display: "flex", alignItems: "center", gap: 2, fontFamily: "var(--font-heading)", fontSize: 18, fontWeight: 600 }}>
          {crumbs.map((c, i) => (
            <span key={i} style={{ display: "flex", alignItems: "center", gap: 2 }}>
              {i > 0 && <Icon name="chevronRight" size={14} style={{ color: "var(--mut)", opacity: 0.6 }} />}
              <button
                onClick={() => navigateToCrumb(i)}
                style={{ border: "none", background: "none", cursor: i === crumbs.length - 1 ? "default" : "pointer", padding: "2px 4px", fontFamily: "var(--font-heading)", fontSize: 18, fontWeight: 600, color: i === crumbs.length - 1 ? "var(--text)" : "var(--mut)" }}
              >
                {c}
              </button>
            </span>
          ))}
        </div>
        <span style={{ marginLeft: "auto", display: "inline-flex", alignItems: "center", gap: 6, fontSize: 11.5, color: "var(--good)", background: "var(--goodSoft)", padding: "4px 11px", borderRadius: 99 }}>
          <Icon name="lock" size={12} />
          read-only · on this device
        </span>
      </div>

      {error && <div style={{ color: "var(--bad)", fontSize: 13 }}>{error}</div>}

      {listing && (
        <>
          <div style={{ border: "1px solid var(--line)", background: "var(--panel)", borderRadius: 16, padding: "16px 18px", display: "flex", flexDirection: "column", gap: 12 }}>
            <div style={{ display: "flex", alignItems: "center", gap: 8, fontSize: 12.5, fontWeight: 600, color: "var(--accL)" }}>
              <Icon name="memory" size={15} />
              Luna's read of this folder
            </div>
            <div style={{ fontSize: 13.5, lineHeight: 1.55, color: "var(--text)" }}>{listing.summary_line}</div>
            <div style={{ display: "flex", gap: 7, flexWrap: "wrap" }}>
              {listing.category_counts.map(([cat, n]) => (
                <span key={cat} style={{ display: "inline-flex", alignItems: "center", gap: 6, fontSize: 11.5, border: "1px solid var(--line)", background: "var(--panel2)", borderRadius: 99, padding: "4px 11px", color: "var(--mut)" }}>
                  <Icon name={CATEGORY_ICON[cat] ?? "file"} size={12} />
                  {cat} · {n}
                </span>
              ))}
            </div>
            <div style={{ display: "flex", gap: 20, fontSize: 11.5, color: "var(--mut)", borderTop: "1px solid var(--line)", paddingTop: 11 }}>
              <span><b style={{ color: "var(--text)", fontSize: 13 }}>{listing.total_items}</b> items</span>
              <span><b style={{ color: "var(--text)", fontSize: 13 }}>{formatSize(listing.total_size)}</b> total</span>
            </div>
          </div>

          <div style={{ display: "flex", alignItems: "center", gap: 9, flexWrap: "wrap" }}>
            <span style={{ display: "inline-flex", alignItems: "center", gap: 6, fontSize: 12, color: "var(--mut)" }}>
              <Icon name="sort" size={14} />
              Sort by
            </span>
            {SORT_FIELDS.map(({ field, label }) => {
              const active = sortField === field;
              return (
                <button
                  key={field}
                  onClick={() => setSort(field)}
                  style={{ display: "inline-flex", alignItems: "center", gap: 5, padding: "5px 13px", borderRadius: 99, cursor: "pointer", fontSize: 12.5, border: "1.5px solid " + (active ? "var(--accL)" : "var(--line)"), background: active ? "var(--accSoft)" : "transparent", color: active ? "var(--accL)" : "var(--mut)", fontWeight: active ? 600 : 400 }}
                >
                  {label}
                  {active && <Icon name="chevronDown" size={13} style={{ transform: sortDir === "desc" ? "rotate(180deg)" : "none", transition: "transform .18s" }} />}
                </button>
              );
            })}
          </div>

          <div style={{ display: "grid", gridTemplateColumns: "1fr 130px 100px 96px", gap: 10, padding: "0 14px", fontSize: 10.5, letterSpacing: ".07em", textTransform: "uppercase", color: "var(--mut)" }}>
            <span>Name</span><span>Type</span><span>Size</span><span>Modified</span>
          </div>

          <div style={{ display: "flex", flexDirection: "column", gap: 2 }}>
            {listing.entries.map((e) => (
              <div
                key={e.name}
                onClick={() => void openEntry(e)}
                style={{ display: "grid", gridTemplateColumns: "1fr 130px 100px 96px", alignItems: "center", gap: 10, padding: "9px 14px", borderRadius: 10, cursor: "pointer", border: "1px solid transparent" }}
              >
                <span style={{ display: "flex", alignItems: "center", gap: 10, minWidth: 0 }}>
                  <Icon name={CATEGORY_ICON[e.category] ?? "file"} size={17} style={{ color: e.is_folder ? "var(--accL)" : "var(--mut)", flex: "none" }} />
                  <span style={{ fontSize: 13.5, whiteSpace: "nowrap", overflow: "hidden", textOverflow: "ellipsis" }}>{e.name}</span>
                </span>
                <span style={{ fontSize: 12, color: "var(--mut)" }}>{e.is_folder ? `${e.item_count} item${e.item_count === 1 ? "" : "s"}` : e.category}</span>
                <span style={{ fontSize: 12, color: "var(--mut)", fontVariantNumeric: "tabular-nums" }}>{formatSize(e.size)}</span>
                <span style={{ fontSize: 12, color: "var(--mut)", fontVariantNumeric: "tabular-nums" }}>{e.modified}</span>
              </div>
            ))}
            {listing.entries.length === 0 && (
              <div style={{ border: "1.5px dashed var(--line)", borderRadius: 12, padding: 30, textAlign: "center", color: "var(--mut)", fontSize: 13 }}>This folder is empty.</div>
            )}
          </div>
        </>
      )}
    </div>
  );
}
