import { Icon } from "./Icon";
import { useToastStore } from "../state/toastStore";

export function Toast() {
  const toast = useToastStore((s) => s.toast);
  if (!toast) return null;

  return (
    <div
      style={{
        position: "fixed",
        top: 18,
        right: 18,
        zIndex: 60,
        width: 290,
        background: "var(--panel)",
        border: "1px solid var(--line)",
        borderRadius: 14,
        padding: "13px 16px",
        boxShadow: "0 14px 40px rgba(0,0,0,.25)",
        display: "flex",
        gap: 11,
        alignItems: "flex-start",
        animation: "slideIn .3s ease",
      }}
    >
      <Icon name={toast.icon} size={19} style={{ color: "var(--accL)", flex: "none", marginTop: 1 }} />
      <div>
        <div style={{ fontSize: 13, fontWeight: 600 }}>{toast.title}</div>
        <div style={{ fontSize: 12, color: "var(--mut)", marginTop: 2 }}>{toast.body}</div>
      </div>
    </div>
  );
}
