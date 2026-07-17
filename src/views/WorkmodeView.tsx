import { useEffect, useState } from "react";
import { Icon, type IconName } from "../components/Icon";
import type { WorkmodeMode } from "../lib/ipc";
import { useWorkmodeStore } from "../state/workmodeStore";

const CATEGORY_ICON: Record<string, IconName> = {
  image: "image",
  screenshot: "image",
  video: "grid",
  audio: "grid",
  document: "doc",
  receipt: "doc",
  spreadsheet: "grid",
  presentation: "slides",
  code: "code",
  archive: "folder",
  other: "file",
};

function ModeToggle() {
  const mode = useWorkmodeStore((s) => s.mode);
  const setMode = useWorkmodeStore((s) => s.setMode);
  const [confirmingAuto, setConfirmingAuto] = useState(false);

  if (confirmingAuto) {
    return (
      <div style={{ display: "flex", alignItems: "center", gap: 8, fontSize: 12, border: "1px solid var(--acc)", background: "var(--accSoft)", borderRadius: 10, padding: "7px 12px" }}>
        <Icon name="bulb" size={14} style={{ color: "var(--accL)" }} />
        <span>Auto Mode runs actions immediately, without a preview each time. Still logged and reversible-by-history.</span>
        <button
          onClick={() => {
            setMode("auto");
            setConfirmingAuto(false);
          }}
          style={{ flex: "none", background: "var(--acc)", color: "#fff", border: "none", borderRadius: 7, padding: "4px 11px", fontSize: 11.5, fontWeight: 600, cursor: "pointer" }}
        >
          Confirm
        </button>
        <button onClick={() => setConfirmingAuto(false)} style={{ flex: "none", background: "none", border: "1px solid var(--line)", borderRadius: 7, padding: "4px 11px", fontSize: 11.5, cursor: "pointer", color: "var(--mut)" }}>
          Cancel
        </button>
      </div>
    );
  }

  const seg = (m: WorkmodeMode, label: string, icon: IconName) => {
    const active = mode === m;
    return (
      <button
        key={m}
        onClick={() => (m === "auto" ? setConfirmingAuto(true) : setMode(m))}
        style={{
          display: "inline-flex", alignItems: "center", gap: 6, padding: "6px 14px", borderRadius: 99, cursor: "pointer", fontSize: 12.5,
          border: "1.5px solid " + (active ? "var(--accL)" : "var(--line)"), background: active ? "var(--accSoft)" : "transparent",
          color: active ? "var(--accL)" : "var(--mut)", fontWeight: active ? 600 : 400,
        }}
      >
        <Icon name={icon} size={13} />
        {label}
      </button>
    );
  };

  return (
    <div style={{ display: "flex", gap: 8 }}>
      {seg("preview", "Preview Mode", "shieldCheck")}
      {seg("auto", "Auto Mode", "play")}
    </div>
  );
}

function ScanSummaryCard() {
  const scanSummary = useWorkmodeStore((s) => s.scanSummary);
  const scanning = useWorkmodeStore((s) => s.scanning);

  if (scanning && !scanSummary) return <div style={{ fontSize: 13, color: "var(--mut)" }}>Scanning folder…</div>;
  if (!scanSummary) return null;

  return (
    <div style={{ border: "1px solid var(--line)", background: "var(--panel)", borderRadius: 16, padding: "16px 18px", display: "flex", flexDirection: "column", gap: 12 }}>
      <div style={{ display: "flex", alignItems: "center", gap: 8, fontSize: 12.5, fontWeight: 600, color: "var(--accL)" }}>
        <Icon name="memory" size={15} />
        Luna's read of this folder
      </div>
      <div style={{ fontSize: 13.5, color: "var(--text)" }}>
        <b>{scanSummary.total_files}</b> file{scanSummary.total_files === 1 ? "" : "s"} found.
      </div>
      <div style={{ display: "flex", gap: 7, flexWrap: "wrap" }}>
        {scanSummary.category_counts.map((cc) => (
          <span key={cc.category} style={{ display: "inline-flex", alignItems: "center", gap: 6, fontSize: 11.5, border: "1px solid var(--line)", background: "var(--panel2)", borderRadius: 99, padding: "4px 11px", color: "var(--mut)" }}>
            <Icon name={CATEGORY_ICON[cc.category] ?? "file"} size={12} />
            {cc.category} · {cc.count}
          </span>
        ))}
      </div>
      {scanSummary.skipped.length > 0 && (
        <div style={{ fontSize: 11.5, color: "var(--mut)" }}>{scanSummary.skipped.length} file{scanSummary.skipped.length === 1 ? "" : "s"} couldn't be classified yet.</div>
      )}
    </div>
  );
}

function PlanPreviewCard() {
  const plan = useWorkmodeStore((s) => s.plan);
  const mode = useWorkmodeStore((s) => s.mode);
  const executing = useWorkmodeStore((s) => s.executing);
  const { cancelPlan, approvePlan } = useWorkmodeStore();

  if (!plan) return null;

  const mkdirs = plan.ops.filter((o) => o.kind === "mkdir");
  const moves = plan.ops.filter((o) => o.kind === "move");
  const byFolder = new Map<string, typeof moves>();
  for (const m of moves) {
    const folder = m.dst.split("/").slice(0, -1).join("/") || "(root)";
    byFolder.set(folder, [...(byFolder.get(folder) ?? []), m]);
  }

  return (
    <div style={{ border: "1px solid var(--accL)", background: "var(--panel)", borderRadius: 16, padding: "16px 18px", display: "flex", flexDirection: "column", gap: 14, animation: "fadeUp .25s ease" }}>
      <div style={{ display: "flex", alignItems: "center", gap: 8, fontSize: 13, fontWeight: 600 }}>
        <Icon name="folderOpen" size={16} style={{ color: "var(--accL)" }} />
        Proposed plan
      </div>

      {mkdirs.length > 0 && (
        <div style={{ fontSize: 12.5, color: "var(--mut)" }}>
          Creates {mkdirs.length} folder{mkdirs.length === 1 ? "" : "s"}: {mkdirs.map((o) => o.dst).join(", ")}
        </div>
      )}

      <div style={{ display: "flex", flexDirection: "column", gap: 8 }}>
        {Array.from(byFolder.entries()).map(([folder, ops]) => (
          <details key={folder} style={{ border: "1px solid var(--line)", borderRadius: 10, padding: "8px 12px" }}>
            <summary style={{ cursor: "pointer", fontSize: 12.5, fontWeight: 500 }}>
              {folder} · {ops.length} file{ops.length === 1 ? "" : "s"}
            </summary>
            <div style={{ display: "flex", flexDirection: "column", gap: 4, marginTop: 8 }}>
              {ops.map((o) => (
                <div key={o.dst} style={{ fontSize: 11.5, color: "var(--mut)", display: "flex", gap: 6, alignItems: "center" }}>
                  <Icon name="file" size={11} />
                  {o.src} → {o.dst}
                </div>
              ))}
            </div>
          </details>
        ))}
      </div>

      {plan.skipped.length > 0 && (
        <div style={{ display: "flex", flexDirection: "column", gap: 4 }}>
          <div style={{ fontSize: 11.5, fontWeight: 600, color: "var(--mut)" }}>Skipped ({plan.skipped.length})</div>
          {plan.skipped.map((s) => (
            <div key={s.name} style={{ fontSize: 11.5, color: "var(--mut)" }}>
              {s.name} — {s.reason}
            </div>
          ))}
        </div>
      )}

      {plan.ops.length === 0 && plan.skipped.length === 0 && <div style={{ fontSize: 12.5, color: "var(--mut)" }}>Nothing to do — Luna didn't find any files to organize.</div>}

      {mode === "preview" && (
        <div style={{ display: "flex", gap: 8 }}>
          <button
            onClick={() => void approvePlan()}
            disabled={executing || plan.ops.length === 0}
            style={{ flex: 1, background: "var(--acc)", color: "#fff", border: "none", borderRadius: 9, padding: "9px 0", fontSize: 13, fontWeight: 600, cursor: plan.ops.length === 0 ? "default" : "pointer", opacity: plan.ops.length === 0 ? 0.6 : 1 }}
          >
            {executing ? "Working…" : "Approve & run"}
          </button>
          <button onClick={cancelPlan} disabled={executing} style={{ flex: "none", background: "none", border: "1px solid var(--line)", borderRadius: 9, padding: "9px 18px", fontSize: 13, cursor: "pointer", color: "var(--mut)" }}>
            Cancel
          </button>
        </div>
      )}
    </div>
  );
}

function ExecutionSummaryCard() {
  const lastSummary = useWorkmodeStore((s) => s.lastSummary);
  if (!lastSummary) return null;

  return (
    <div style={{ display: "flex", flexDirection: "column", gap: 8, border: "1px solid var(--good)", background: "var(--goodSoft)", borderRadius: 14, padding: "12px 16px", animation: "fadeUp .3s ease" }}>
      <div style={{ display: "flex", alignItems: "center", gap: 8, fontSize: 13, fontWeight: 600, color: "var(--good)" }}>
        <Icon name="check" size={15} />
        Done — {lastSummary.folders_created} folder{lastSummary.folders_created === 1 ? "" : "s"} created, {lastSummary.files_moved} file{lastSummary.files_moved === 1 ? "" : "s"} moved
      </div>
      {lastSummary.skipped.length > 0 && (
        <div style={{ display: "flex", flexDirection: "column", gap: 3 }}>
          <div style={{ fontSize: 11.5, color: "var(--mut)" }}>{lastSummary.skipped.length} action{lastSummary.skipped.length === 1 ? "" : "s"} skipped:</div>
          {lastSummary.skipped.map((s, i) => (
            <div key={i} style={{ fontSize: 11.5, color: "var(--mut)" }}>
              {s.dst} — {s.reason}
            </div>
          ))}
        </div>
      )}
    </div>
  );
}

function Workspace() {
  const scope = useWorkmodeStore((s) => s.scope);
  const folderLabel = useWorkmodeStore((s) => s.folderLabel);
  const request = useWorkmodeStore((s) => s.request);
  const planning = useWorkmodeStore((s) => s.planning);
  const plan = useWorkmodeStore((s) => s.plan);
  const error = useWorkmodeStore((s) => s.error);
  const { setRequest, generatePlan, changeFolder } = useWorkmodeStore();

  useEffect(() => {
    void useWorkmodeStore.getState().rescan();
  }, [scope]);

  const submit = () => void generatePlan();

  return (
    <div style={{ display: "flex", flexDirection: "column", gap: 16 }}>
      <div style={{ display: "flex", alignItems: "center", gap: 8, flexWrap: "wrap" }}>
        <Icon name="folderOpen" size={20} style={{ color: "var(--accL)" }} />
        <div style={{ fontFamily: "var(--font-heading)", fontSize: 18, fontWeight: 600 }}>{folderLabel()}</div>
        <span style={{ display: "inline-flex", alignItems: "center", gap: 6, fontSize: 11.5, color: "var(--accL)", background: "var(--accSoft)", padding: "4px 11px", borderRadius: 99 }}>
          <Icon name="pencil" size={12} />
          write-capable · this folder only
        </span>
        <button onClick={() => void changeFolder()} style={{ marginLeft: "auto", border: "1px solid var(--line)", background: "none", borderRadius: 8, padding: "5px 12px", fontSize: 12, cursor: "pointer", color: "var(--mut)" }}>
          Change folder
        </button>
      </div>

      <ScanSummaryCard />

      <div style={{ display: "flex", flexDirection: "column", gap: 8 }}>
        <ModeToggle />
        <div style={{ display: "flex", gap: 8 }}>
          <input
            value={request}
            onChange={(e) => setRequest(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === "Enter") submit();
            }}
            placeholder="e.g. sort my photos and videos into folders"
            style={{ flex: 1, border: "1.5px solid var(--line)", background: "var(--panel2)", borderRadius: 10, padding: "9px 12px", fontSize: 13.5 }}
          />
          <button
            onClick={submit}
            disabled={planning || !request.trim()}
            style={{ background: "var(--acc)", color: "#fff", border: "none", borderRadius: 9, padding: "9px 18px", fontSize: 13, fontWeight: 600, cursor: request.trim() ? "pointer" : "default", opacity: request.trim() ? 1 : 0.6 }}
          >
            {planning ? "Planning…" : "Organize"}
          </button>
        </div>
      </div>

      {error && <div style={{ color: "var(--bad)", fontSize: 13 }}>{error}</div>}

      {plan && <PlanPreviewCard />}
      <ExecutionSummaryCard />
    </div>
  );
}

function ActivationFlow() {
  const grantAccess = useWorkmodeStore((s) => s.grantAccess);

  // Downgraded from a full-page vertically-centered layout (the prior standalone `WorkmodeView`'s
  // own page) to a natural-height block — this now renders nested inside `ActionsView`'s
  // collapsible "Organize a folder" disclosure, where a `flex:1`/centered layout would be
  // meaningless (nothing to center within) rather than merely smaller.
  return (
    <div style={{ display: "flex", flexDirection: "column", alignItems: "center", gap: 16, textAlign: "center", padding: "24px 20px" }}>
      <div style={{ width: 56, height: 56, borderRadius: 16, background: "var(--accSoft)", display: "flex", alignItems: "center", justifyContent: "center", color: "var(--accL)" }}>
        <Icon name="folderOpen" size={28} />
      </div>
      <h2 style={{ margin: 0, fontFamily: "var(--font-heading)", fontSize: 20 }}>Let Luna organize a folder</h2>
      <div style={{ maxWidth: 420, fontSize: 13.5, lineHeight: 1.6, color: "var(--mut)" }}>
        Workmode can create folders, sort, and rename files — but only inside one folder you approve. Luna never touches anything
        outside it, and never deletes files. Every action is logged.
      </div>
      <button
        onClick={() => void grantAccess()}
        style={{ display: "inline-flex", alignItems: "center", gap: 8, background: "var(--acc)", color: "#fff", border: "none", borderRadius: 11, padding: "11px 22px", fontSize: 14, fontWeight: 600, cursor: "pointer" }}
      >
        <Icon name="folder" size={16} />
        Choose a folder
      </button>
    </div>
  );
}

/** The "Organize a folder" flow — pick a folder → scan → classify → plan → approve → move files.
 *  Extracted as a plain (non-page) panel so `ActionsView` can nest it inside a collapsible
 *  disclosure alongside `SkillsPanel`, rather than each feature owning its own full page. No logic
 *  changed from the prior standalone `WorkmodeView` — only `Workspace`'s and `ActivationFlow`'s
 *  outer page wrappers were downgraded to plain nested blocks. */
export function WorkmodeOrganizePanel() {
  const granted = useWorkmodeStore((s) => s.granted);
  const init = useWorkmodeStore((s) => s.init);

  useEffect(() => {
    void init();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  return granted ? <Workspace /> : <ActivationFlow />;
}
