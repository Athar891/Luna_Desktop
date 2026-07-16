import { useEffect, useState } from "react";
import { Icon } from "../components/Icon";
import { SegmentedControl } from "../components/SegmentedControl";
import {
  cancelVoicePreview,
  clearOpenAIApiKey,
  getLiveShareVoice,
  hasOpenAIApiKey,
  listLiveShareVoices,
  previewLiveShareVoice,
  saveOpenAIApiKey,
  setLiveShareVoice,
  startMockHomeAssistant,
  testHomeAssistantConnection,
} from "../lib/ipc";
import { MODEL_LABELS, type ModelLabel } from "../lib/constants";
import { useAppStore, type ReplyLen, type Theme, type Tone } from "../state/appStore";
import { useToastStore } from "../state/toastStore";

const rowLabelStyle: React.CSSProperties = { width: 130, flex: "none", fontSize: 13, color: "var(--mut)" };
const inputStyle: React.CSSProperties = { flex: 1, border: "1.5px solid var(--line)", background: "var(--panel)", borderRadius: 10, padding: "8px 12px", fontSize: 13.5, outlineColor: "var(--acc)" };

const REPLY_LENGTHS: ReplyLen[] = ["Short", "Medium", "Long"];
const TONES: Tone[] = ["Formal", "Casual", "Playful"];
const MODEL_OPTIONS = Object.keys(MODEL_LABELS) as ModelLabel[];

function voiceLabel(voice: string): string {
  return voice.charAt(0).toUpperCase() + voice.slice(1);
}

export function SettingsView() {
  const {
    userName, asstName, theme, replyLen, tone, modelLabel, haUrl, haToken,
    setUserName, setAsstName, setTheme, setReplyLen, setTone, setModelLabel, setHaUrl, setHaToken,
  } = useAppStore();

  const [openAIKeyInput, setOpenAIKeyInput] = useState("");
  const [hasKey, setHasKey] = useState<boolean | null>(null);
  const [savingKey, setSavingKey] = useState(false);

  const [voices, setVoices] = useState<string[]>([]);
  const [selectedVoice, setSelectedVoice] = useState<string>("");
  const [previewing, setPreviewing] = useState(false);

  useEffect(() => {
    void hasOpenAIApiKey().then(setHasKey).catch(() => setHasKey(null));
  }, []);

  useEffect(() => {
    void listLiveShareVoices().then(setVoices).catch(() => setVoices([]));
    void getLiveShareVoice().then(setSelectedVoice).catch(() => {});
    return () => void cancelVoicePreview();
  }, []);

  const saveKey = async () => {
    if (!openAIKeyInput.trim()) return;
    setSavingKey(true);
    try {
      await saveOpenAIApiKey(openAIKeyInput);
      setOpenAIKeyInput("");
      setHasKey(true);
      useToastStore.getState().show("check", "OpenAI key saved", "Stored in the macOS Keychain — never in plaintext settings.");
    } catch (e) {
      useToastStore.getState().show("x", "Couldn't save key", String(e));
    } finally {
      setSavingKey(false);
    }
  };

  const clearKey = async () => {
    try {
      await clearOpenAIApiKey();
      setHasKey(false);
      useToastStore.getState().show("check", "OpenAI key removed", "Enhanced vision will be unavailable until a new key is added.");
    } catch (e) {
      useToastStore.getState().show("x", "Couldn't remove key", String(e));
    }
  };

  const useMockHa = async () => {
    try {
      const info = await startMockHomeAssistant();
      setHaUrl(info.url);
      setHaToken(info.token);
      useToastStore.getState().show("bulb", "Mock Home Assistant running", `${info.url} — try "turn on the living room lights"`);
    } catch (e) {
      useToastStore.getState().show("x", "Couldn't start mock Home Assistant", String(e));
    }
  };

  const changeVoice = async (voice: string) => {
    setSelectedVoice(voice);
    try {
      await setLiveShareVoice(voice);
    } catch (e) {
      useToastStore.getState().show("x", "Couldn't save voice", String(e));
    }
  };

  const previewVoice = async () => {
    setPreviewing(true);
    try {
      await previewLiveShareVoice(selectedVoice);
    } catch (e) {
      useToastStore.getState().show("x", "Couldn't preview voice", String(e));
    } finally {
      setPreviewing(false);
    }
  };

  const testConnection = async () => {
    try {
      const ok = await testHomeAssistantConnection(haUrl, haToken);
      if (ok) useToastStore.getState().show("check", "Connected", "Home Assistant responded successfully.");
      else useToastStore.getState().show("x", "No response", "Home Assistant didn't respond as expected.");
    } catch (e) {
      useToastStore.getState().show("x", "Couldn't connect", String(e));
    }
  };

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
        <span style={rowLabelStyle}>OpenAI API key</span>
        <input
          type="password"
          value={openAIKeyInput}
          onChange={(e) => setOpenAIKeyInput(e.target.value)}
          placeholder={hasKey ? "Key saved — enter a new key to replace it" : "sk-…"}
          style={{ ...inputStyle, fontFamily: "var(--font-mono)", fontSize: 12.5 }}
        />
      </div>
      <div style={{ fontSize: 11, color: "var(--mut)", marginLeft: 144 }}>
        Powers Live Share — Luna's voice conversation and screen understanding are sent to OpenAI while Live Share is active.
      </div>
      <div style={{ display: "flex", alignItems: "center", gap: 8, marginLeft: 144 }}>
        <button
          onClick={() => void saveKey()}
          disabled={!openAIKeyInput.trim() || savingKey}
          style={{
            border: "1px solid var(--line)",
            background: "var(--panel2)",
            borderRadius: 9,
            padding: "6px 14px",
            fontSize: 12.5,
            cursor: openAIKeyInput.trim() && !savingKey ? "pointer" : "default",
            color: "var(--text)",
            opacity: openAIKeyInput.trim() && !savingKey ? 1 : 0.5,
          }}
        >
          {savingKey ? "Validating…" : "Save key"}
        </button>
        <button
          onClick={() => void clearKey()}
          disabled={!hasKey}
          style={{ border: "1px solid var(--line)", background: "var(--panel2)", borderRadius: 9, padding: "6px 14px", fontSize: 12.5, cursor: hasKey ? "pointer" : "default", color: "var(--text)", opacity: hasKey ? 1 : 0.5 }}
        >
          Clear key
        </button>
        <span style={{ fontSize: 11, color: hasKey ? "var(--acc)" : "var(--mut)" }}>
          {hasKey === null ? "" : hasKey ? "Key saved" : "No key saved"}
        </span>
      </div>

      <div style={{ borderTop: "1px solid var(--line)", paddingTop: 15, display: "flex", alignItems: "center", gap: 14 }}>
        <span style={rowLabelStyle}>Live Share voice</span>
        {hasKey ? (
          <select
            value={selectedVoice}
            onChange={(e) => void changeVoice(e.target.value)}
            style={{ ...inputStyle, flex: "none", width: 160, cursor: "pointer" }}
          >
            {voices.map((v) => (
              <option key={v} value={v}>
                {voiceLabel(v)}
              </option>
            ))}
          </select>
        ) : (
          <span style={{ fontSize: 12.5, color: "var(--mut)" }}>Add your OpenAI key above first.</span>
        )}
        {hasKey && (
          <button
            onClick={() => void previewVoice()}
            disabled={previewing || !selectedVoice}
            style={{
              display: "inline-flex", alignItems: "center", gap: 6, border: "1px solid var(--line)", background: "var(--panel2)",
              borderRadius: 9, padding: "6px 14px", fontSize: 12.5, cursor: previewing ? "default" : "pointer", color: "var(--text)",
              opacity: previewing ? 0.6 : 1,
            }}
          >
            <Icon name="volume" size={13} />
            {previewing ? "Playing…" : "Preview voice"}
          </button>
        )}
      </div>
      <div style={{ fontSize: 11, color: "var(--mut)", marginLeft: 144 }}>
        The voice Luna uses to speak during Live Share. Takes effect on the next Live Share session.
      </div>

      <div style={{ borderTop: "1px solid var(--line)", paddingTop: 15, display: "flex", alignItems: "center", gap: 14 }}>
        <span style={rowLabelStyle}>Home Assistant URL</span>
        <input value={haUrl} onChange={(e) => setHaUrl(e.target.value)} style={{ ...inputStyle, fontFamily: "var(--font-mono)", fontSize: 12.5 }} />
      </div>
      <div style={{ display: "flex", alignItems: "center", gap: 14 }}>
        <span style={rowLabelStyle}>Access token</span>
        <input
          type="password"
          value={haToken}
          onChange={(e) => setHaToken(e.target.value)}
          placeholder="Long-lived access token"
          style={{ ...inputStyle, fontFamily: "var(--font-mono)", fontSize: 12.5 }}
        />
      </div>
      <div style={{ display: "flex", gap: 8, marginLeft: 144 }}>
        <button
          onClick={() => void testConnection()}
          disabled={!haUrl || !haToken}
          style={{ border: "1px solid var(--line)", background: "var(--panel2)", borderRadius: 9, padding: "6px 14px", fontSize: 12.5, cursor: haUrl && haToken ? "pointer" : "default", color: "var(--text)", opacity: haUrl && haToken ? 1 : 0.5 }}
        >
          Test connection
        </button>
        <button onClick={() => void useMockHa()} style={{ border: "1px solid var(--accL)", background: "var(--accSoft)", borderRadius: 9, padding: "6px 14px", fontSize: 12.5, cursor: "pointer", color: "var(--accL)" }}>
          Use mock Home Assistant (for testing)
        </button>
      </div>
    </div>
  );
}
