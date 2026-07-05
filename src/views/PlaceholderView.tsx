import { Icon, type IconName } from "../components/Icon";

interface PlaceholderViewProps {
  icon: IconName;
  title: string;
  note: string;
}

/** Stand-in for views not yet built in the current phase — replaced view-by-view as later phases land. */
export function PlaceholderView({ icon, title, note }: PlaceholderViewProps) {
  return (
    <div style={{ flex: 1, minWidth: 0, display: "flex", flexDirection: "column", alignItems: "center", justifyContent: "center", gap: 14, padding: 40, textAlign: "center" }}>
      <div style={{ width: 64, height: 64, borderRadius: 18, background: "var(--accSoft)", display: "flex", alignItems: "center", justifyContent: "center", color: "var(--accL)" }}>
        <Icon name={icon} size={30} />
      </div>
      <h2 style={{ margin: 0, fontFamily: "var(--font-heading)", fontSize: 19 }}>{title}</h2>
      <div style={{ maxWidth: 360, fontSize: 13, color: "var(--mut)", lineHeight: 1.6 }}>{note}</div>
    </div>
  );
}
