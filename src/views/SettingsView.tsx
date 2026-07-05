import { Icon } from "../components/Icon";
import { SegmentedControl } from "../components/SegmentedControl";
import { MODEL_LABELS, type ModelLabel } from "../lib/constants";
import { useAppStore, type ReplyLen, type Theme, type Tone } from "../state/appStore";

const rowLabelStyle: React.CSSProperties = { width: 130, flex: "none", fontSize: 13, color: "var(--mut)" };
const inputStyle: React.CSSProperties = { flex: 1, border: "1.5px solid var(--line)", background: "var(--panel)", borderRadius: 10, padding: "8px 12px", fontSize: 13.5, outlineColor: "var(--acc)" };

const REPLY_LENGTHS: ReplyLen[] = ["Short", "Medium", "Long"];
const TONES: Tone[] = ["Formal", "Casual", "Playful"];
const MODEL_OPTIONS = Object.keys(MODEL_LABELS) as ModelLabel[];

export function SettingsView() {
  const { userName, asstName, theme, replyLen, tone, modelLabel, haUrl, setUserName, setAsstName, setTheme, setReplyLen, setTone, setModelLabel, setHaUrl } =
    useAppStore();

  return (
    <div style={{ flex: 1, minWidth: 0, padding: "26px 30px", display: "flex", flexDirection: "column", gap: 15, overflowY: "auto", maxWidth: 560 }}>
      <h2 style={{ margin: 0, fontFamily: "var(--font-heading)", fontSize: 19, display: "flex", alignItems: "center", gap: 9 }}>
        <Icon name="settings" size={20} style={{ color: "var(--accL)" }} />
        Settings
      </h2>
      <div style={{ display: "flex", alignItems: "center", gap: 14 }}>
        <span style={rowLabelStyle}>Your name</span>
        <input value={userName} onChange={(e) => setUserName(e.target.value)} style={inputStyle} />
      </div>
      <div style={{ display: "flex", alignItems: "center", gap: 14 }}>
        <span style={rowLabelStyle}>Assistant name</span>
        <input value={asstName} onChange={(e) => setAsstName(e.target.value)} style={inputStyle} />
      </div>
      <div style={{ display: "flex", alignItems: "center", gap: 14 }}>
        <span style={rowLabelStyle}>Theme</span>
        <SegmentedControl<Theme> options={["dark", "light"]} value={theme} onChange={setTheme} labelFor={(v) => (v === "dark" ? "Dark" : "Light")} />
      </div>
      <div style={{ display: "flex", alignItems: "center", gap: 14 }}>
        <span style={rowLabelStyle}>Reply length</span>
        <SegmentedControl<ReplyLen> options={REPLY_LENGTHS} value={replyLen} onChange={setReplyLen} />
      </div>
      <div style={{ display: "flex", alignItems: "center", gap: 14 }}>
        <span style={rowLabelStyle}>Tone</span>
        <SegmentedControl<Tone> options={TONES} value={tone} onChange={setTone} />
      </div>
      <div style={{ display: "flex", alignItems: "center", gap: 14 }}>
        <span style={rowLabelStyle}>Model</span>
        <SegmentedControl<ModelLabel> options={MODEL_OPTIONS} value={modelLabel} onChange={(v) => void setModelLabel(v)} />
      </div>
      <div style={{ fontSize: 11, color: "var(--mut)", marginLeft: 144 }}>Gemma 2 2B = lite mode for low-RAM machines.</div>
      <div style={{ borderTop: "1px solid var(--line)", paddingTop: 15, display: "flex", alignItems: "center", gap: 14 }}>
        <span style={rowLabelStyle}>Home Assistant</span>
        <input value={haUrl} onChange={(e) => setHaUrl(e.target.value)} style={{ ...inputStyle, fontFamily: "var(--font-mono)", fontSize: 12.5 }} />
      </div>
    </div>
  );
}
