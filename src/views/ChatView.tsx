import { useEffect, useRef } from "react";
import { Icon, type IconName } from "../components/Icon";
import { pickDocument } from "../lib/ipc";
import { useAppStore } from "../state/appStore";
import { useChatStore } from "../state/chatStore";
import { useToastStore } from "../state/toastStore";
import { TransparencyRail } from "./TransparencyRail";

const bubbleStyle = (isUser: boolean): React.CSSProperties =>
  isUser
    ? { alignSelf: "flex-end", maxWidth: "68%", background: "var(--acc)", color: "#fff", borderRadius: "16px 16px 4px 16px", padding: "10px 15px", fontSize: 14, lineHeight: 1.5, animation: "fadeUp .25s ease" }
    : { alignSelf: "flex-start", maxWidth: "74%", background: "var(--panel)", border: "1px solid var(--line)", borderRadius: "16px 16px 16px 4px", padding: "10px 15px", fontSize: 14, lineHeight: 1.55, animation: "fadeUp .25s ease" };

const CHIPS: { icon: IconName; label: string; send: string }[] = [
  { icon: "bell", label: "Reminder tomorrow 9am", send: "Create a reminder for tomorrow at 9am — call the dentist" },
  { icon: "search", label: "Find my resume", send: "Find my resume" },
  { icon: "memory", label: "Remember a preference", send: "Remember that I prefer short, casual replies" },
  { icon: "bulb", label: "Living room lights", send: "Turn on the living room lights" },
];

export function ChatView() {
  const asstName = useAppStore((s) => s.asstName);
  const railOpen = useAppStore((s) => s.railOpen);
  const { activeConversationId, messages, input, isStreaming, setInput, send, sendFile, confirmAction, cancelAction, loadConversations } = useChatStore();
  const scrollRef = useRef<HTMLDivElement>(null);

  const attach = async () => {
    try {
      const path = await pickDocument();
      if (path) void sendFile(path);
    } catch (e) {
      useToastStore.getState().show("x", "Couldn't open file picker", String(e));
    }
  };

  useEffect(() => {
    void loadConversations();
  }, [loadConversations]);

  useEffect(() => {
    const el = scrollRef.current;
    if (el) el.scrollTop = el.scrollHeight;
  }, [messages]);

  const showGreeting = activeConversationId == null && messages.length === 0;

  const submit = () => void send(asstName);

  return (
    <>
    <div style={{ flex: 1, display: "flex", flexDirection: "column", minWidth: 0 }}>
      <div ref={scrollRef} style={{ flex: 1, overflowY: "auto", padding: "22px 26px", display: "flex", flexDirection: "column", gap: 12 }}>
        {showGreeting && (
          <div
            style={{
              alignSelf: "flex-start", maxWidth: "74%", background: "var(--panel)", border: "1px solid var(--line)",
              borderRadius: "16px 16px 16px 4px", padding: "10px 15px", fontSize: 14, lineHeight: 1.55, animation: "fadeUp .25s ease",
            }}
          >
            Hi {useAppStore.getState().userName}! I'm running right here on your machine — no cloud, works offline. Try one of the actions
            below, or just ask me something.
          </div>
        )}

        {messages.map((m) => {
          if (m.kind === "user") {
            if (m.file) {
              return (
                <div key={m.id} style={{ alignSelf: "flex-end", display: "flex", alignItems: "center", gap: 6, fontSize: 11.5, border: "1px solid var(--line)", background: "var(--panel)", borderRadius: 8, padding: "4px 10px", color: "var(--mut)", animation: "fadeUp .25s ease" }}>
                  <Icon name="file" size={13} />
                  {m.file}
                </div>
              );
            }
            return <div key={m.id} style={bubbleStyle(true)}>{m.content}</div>;
          }

          if (m.kind === "assistant") {
            return (
              <div key={m.id} style={bubbleStyle(false)}>
                {m.content}
                {m.streaming && (
                  <span style={{ display: "inline-block", width: 8, height: 14, background: "var(--accL)", marginLeft: 3, verticalAlign: "text-bottom", animation: "blink .8s infinite", borderRadius: 2 }} />
                )}
              </div>
            );
          }

          if (m.kind === "success") {
            return (
              <div
                key={m.id}
                style={{ alignSelf: "flex-start", display: "inline-flex", alignItems: "center", gap: 7, background: "var(--goodSoft)", color: "var(--good)", borderRadius: 99, padding: "6px 14px", fontSize: 12.5, fontWeight: 500, animation: "fadeUp .3s ease" }}
              >
                <Icon name="check" size={14} />
                {m.content}
              </div>
            );
          }

          if (m.kind === "files") {
            return (
              <div key={m.id} style={{ alignSelf: "flex-start", display: "flex", flexDirection: "column", gap: 6, animation: "fadeUp .3s ease" }}>
                {m.files.length === 0 && <div style={{ fontSize: 13, color: "var(--mut)" }}>No matching files found.</div>}
                {m.files.map((f) => (
                  <div key={f} style={{ display: "flex", alignItems: "center", gap: 8, border: "1px solid var(--line)", background: "var(--panel)", borderRadius: 10, padding: "8px 14px", fontSize: 13 }}>
                    <Icon name="file" size={15} />
                    {f}
                  </div>
                ))}
              </div>
            );
          }

          // action card
          return (
            <div key={m.id} style={{ alignSelf: "flex-start", width: 340, maxWidth: "78%", border: "1px solid var(--line)", borderRadius: 14, background: "var(--panel)", overflow: "hidden", animation: "fadeUp .3s ease" }}>
              <div style={{ padding: "10px 14px", display: "flex", alignItems: "center", gap: 8, fontWeight: 600, fontSize: 13.5 }}>
                <Icon name={m.icon} size={17} style={{ color: "var(--accL)" }} />
                {m.title}
                <span style={{ marginLeft: "auto", fontSize: 10, letterSpacing: ".04em", border: "1px solid var(--line)", borderRadius: 99, padding: "2px 8px", color: "var(--mut)" }}>{m.badge}</span>
              </div>
              <div style={{ borderTop: "1px solid var(--line)", background: "var(--panel2)", padding: "10px 14px", display: "flex", flexDirection: "column", gap: 7 }}>
                {m.lines.map((ln) => (
                  <div key={ln.k} style={{ display: "flex", gap: 10, fontSize: 12.5 }}>
                    <span style={{ width: 72, flex: "none", color: "var(--mut)" }}>{ln.k}</span>
                    <span>{ln.v}</span>
                  </div>
                ))}
                {m.status === "pending" && (
                  <div style={{ display: "flex", gap: 8, marginTop: 3 }}>
                    <button onClick={() => void confirmAction(m.id)} style={{ background: "var(--acc)", color: "#fff", border: "none", borderRadius: 8, padding: "6px 16px", fontSize: 12.5, fontWeight: 600, cursor: "pointer" }}>
                      Confirm
                    </button>
                    <button onClick={() => cancelAction(m.id)} style={{ background: "none", border: "1px solid var(--line)", borderRadius: 8, padding: "6px 16px", fontSize: 12.5, cursor: "pointer", color: "var(--mut)" }}>
                      Cancel
                    </button>
                  </div>
                )}
                {m.status === "done" && (
                  <div style={{ display: "flex", alignItems: "center", gap: 6, color: "var(--good)", fontSize: 12.5, fontWeight: 500 }}>
                    <Icon name="check" size={14} />
                    Done — logged to activity
                  </div>
                )}
                {m.status === "cancelled" && (
                  <div style={{ display: "flex", alignItems: "center", gap: 6, color: "var(--mut)", fontSize: 12.5 }}>
                    <Icon name="x" size={14} />
                    Cancelled — nothing was changed
                  </div>
                )}
              </div>
            </div>
          );
        })}
      </div>

      <div style={{ flex: "none", padding: "12px 26px 16px", display: "flex", flexDirection: "column", gap: 9 }}>
        <div style={{ display: "flex", gap: 7, flexWrap: "wrap" }}>
          {CHIPS.map((c) => (
            <button
              key={c.label}
              onClick={() => void send(asstName, c.send)}
              disabled={isStreaming}
              style={{ display: "inline-flex", alignItems: "center", gap: 6, border: "1px solid var(--line)", background: "var(--panel)", borderRadius: 99, padding: "5px 13px", fontSize: 12, cursor: isStreaming ? "default" : "pointer", color: "var(--mut)", opacity: isStreaming ? 0.5 : 1 }}
            >
              <Icon name={c.icon} size={13} />
              {c.label}
            </button>
          ))}
          <button
            onClick={() => void attach()}
            disabled={isStreaming}
            style={{ display: "inline-flex", alignItems: "center", gap: 6, border: "1px solid var(--line)", background: "var(--panel)", borderRadius: 99, padding: "5px 13px", fontSize: 12, cursor: isStreaming ? "default" : "pointer", color: "var(--mut)", opacity: isStreaming ? 0.5 : 1 }}
          >
            <Icon name="file" size={13} />
            Summarize a document
          </button>
        </div>
        <div style={{ display: "flex", alignItems: "center", gap: 10, border: "1.5px solid var(--line)", background: "var(--panel)", borderRadius: 14, padding: "10px 10px 10px 16px" }}>
          <button
            onClick={() => void attach()}
            disabled={isStreaming}
            title="Attach a document"
            style={{ border: "1px solid var(--line)", background: "var(--panel2)", borderRadius: 10, width: 34, height: 34, display: "flex", alignItems: "center", justifyContent: "center", cursor: isStreaming ? "default" : "pointer", flex: "none", padding: 0, color: "var(--text)" }}
          >
            <Icon name="file" size={15} />
          </button>
          <input
            value={input}
            onChange={(e) => setInput(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === "Enter") submit();
            }}
            placeholder={`Message ${asstName}… (try a suggestion below)`}
            style={{ flex: 1, border: "none", background: "none", outline: "none", fontSize: 14 }}
          />
          <button
            onClick={submit}
            disabled={isStreaming}
            style={{ background: "var(--acc)", color: "#fff", border: "none", borderRadius: 10, width: 34, height: 34, fontSize: 15, cursor: isStreaming ? "default" : "pointer", flex: "none", opacity: isStreaming ? 0.6 : 1 }}
          >
            ↑
          </button>
        </div>
      </div>
    </div>
    {railOpen && <TransparencyRail />}
    </>
  );
}
