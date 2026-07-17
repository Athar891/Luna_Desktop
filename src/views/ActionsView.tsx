import { Icon } from "../components/Icon";
import { useWorkmodeStore } from "../state/workmodeStore";
import { SkillsPanel } from "./SkillsView";
import { WorkmodeOrganizePanel } from "./WorkmodeView";

/** "Actions" — the merged tab combining the free-text "Computer tasks" flow (`SkillsPanel`) with
 *  the dedicated "Organize a folder" file-organization flow (`WorkmodeOrganizePanel`), collapsed
 *  behind a disclosure by default. Both panels keep their own Zustand store (`useSkillStore`,
 *  `useWorkmodeStore`) and their own backend/IPC/permission model entirely unchanged — this view
 *  only unifies the page shell the two used to each own separately. This is the single scroll
 *  owner and the only element carrying `flex:1`/`minWidth:0`, a role `SkillsView`/`Workspace` each
 *  used to hold individually before the merge. */
export function ActionsView() {
  const granted = useWorkmodeStore((s) => s.granted);
  const folderLabel = useWorkmodeStore((s) => s.folderLabel);

  return (
    <div style={{ flex: 1, minWidth: 0, padding: "24px 30px", display: "flex", flexDirection: "column", gap: 16, overflowY: "auto" }}>
      <div style={{ display: "flex", alignItems: "center", gap: 8, flexWrap: "wrap" }}>
        <Icon name="cpu" size={20} style={{ color: "var(--accL)" }} />
        <div style={{ fontFamily: "var(--font-heading)", fontSize: 18, fontWeight: 600 }}>Actions</div>
        <span style={{ display: "inline-flex", alignItems: "center", gap: 6, fontSize: 11.5, color: "var(--accL)", background: "var(--accSoft)", padding: "4px 11px", borderRadius: 99 }}>
          <Icon name="hand" size={12} />
          screen control
        </span>
      </div>

      <SkillsPanel />

      <div style={{ height: 1, background: "var(--line)" }} />

      <details style={{ border: "1px solid var(--line)", background: "var(--panel)", borderRadius: 16, padding: "14px 18px" }}>
        <summary style={{ cursor: "pointer", listStyle: "none", display: "flex", alignItems: "center", gap: 8, fontSize: 13, fontWeight: 600 }}>
          <Icon name="folderOpen" size={16} style={{ color: "var(--accL)" }} />
          Organize a folder
          {granted && (
            <span style={{ marginLeft: "auto", fontSize: 11.5, color: "var(--mut)", fontWeight: 400 }}>{folderLabel()}</span>
          )}
        </summary>
        <div style={{ marginTop: 14 }}>
          <WorkmodeOrganizePanel />
        </div>
      </details>
    </div>
  );
}
