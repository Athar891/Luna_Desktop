import { useEffect, useState } from "react";
import { Icon } from "../components/Icon";
import { SegmentedControl } from "../components/SegmentedControl";
import { useAppStore, type Theme } from "../state/appStore";
import { DEFAULT_MODEL } from "../lib/constants";
import { ollamaPullModel, ollamaStatus, onPullProgress } from "../lib/ipc";

const EYEBROW = ["Intro", "Privacy", "Setup", "Local AI"];
const TITLE = (asstName: string) => ["Meet " + asstName, "Nothing leaves your device", "Make it yours", "Setting up your local AI"];

/** Step 0 — orange window card + accent calendar card + moon */
function Illustration0() {
  return (
    <>
      <div
        style={{
          position: "absolute", top: "11%", left: "15%", width: 205, height: 130,
          background: "#EC9A5C", borderRadius: 14, transform: "rotate(-7deg)",
          boxShadow: "0 14px 34px color-mix(in oklab,#EC9A5C,transparent 72%)",
          padding: "13px 15px", boxSizing: "border-box",
        }}
      >
        <div style={{ display: "flex", gap: 5 }}>
          <i style={{ width: 7, height: 7, borderRadius: "50%", background: "rgba(255,255,255,.9)" }} />
          <i style={{ width: 7, height: 7, borderRadius: "50%", background: "rgba(255,255,255,.9)" }} />
          <i style={{ width: 7, height: 7, borderRadius: "50%", background: "rgba(255,255,255,.9)" }} />
        </div>
        <div style={{ marginTop: 16, height: 9, width: "76%", background: "rgba(255,255,255,.92)", borderRadius: 5 }} />
        <div style={{ marginTop: 10, height: 9, width: "56%", background: "rgba(255,255,255,.75)", borderRadius: 5 }} />
        <div
          style={{
            position: "absolute", right: -11, bottom: -13, width: 36, height: 36, background: "#fff",
            border: "1.5px solid var(--line)", borderRadius: 7, transform: "rotate(10deg)",
            display: "flex", alignItems: "center", justifyContent: "center", color: "#EC9A5C", fontSize: 16,
          }}
        >
          ✓
        </div>
      </div>
      <div
        style={{
          position: "absolute", bottom: "13%", left: "9%", width: 185, height: 124,
          background: "var(--acc)", borderRadius: 14, transform: "rotate(5deg)",
          boxShadow: "0 14px 34px color-mix(in oklab,var(--acc),transparent 70%)",
          padding: "13px 15px", boxSizing: "border-box",
        }}
      >
        <div style={{ height: 8, width: "44%", background: "rgba(255,255,255,.9)", borderRadius: 4 }} />
        <div style={{ marginTop: 13, display: "grid", gridTemplateColumns: "1fr 1fr 1fr", gap: 7 }}>
          {[0.28, 0.28, 0.55, 0.28, 0.55, 0.28].map((op, i) => (
            <div key={i} style={{ height: 16, background: `rgba(255,255,255,${op})`, borderRadius: 4 }} />
          ))}
        </div>
        <div
          style={{
            position: "absolute", right: -10, top: -12, width: 32, height: 32, background: "#fff",
            border: "1.5px solid var(--line)", borderRadius: 7, transform: "rotate(-8deg)",
          }}
        />
      </div>
      <div
        style={{
          position: "absolute", top: "37%", right: "11%", width: 140, height: 140, borderRadius: "50%",
          background: "var(--accSoft)", display: "flex", alignItems: "center", justifyContent: "center",
          fontSize: 60, color: "var(--accL)",
        }}
      >
        ☾
      </div>
      <i style={{ position: "absolute", top: "35%", right: "9%", width: 15, height: 15, border: "2.5px solid #EC9A5C", borderRadius: "50%" }} />
    </>
  );
}

/** Step 1 — privacy boundary ring around a device card, blocked cloud */
function Illustration1() {
  return (
    <>
      <div
        style={{
          position: "absolute", top: "50%", left: "50%", transform: "translate(-50%,-50%)",
          width: 290, height: 290, border: "2px dashed var(--accL)", borderRadius: "50%", opacity: 0.55,
        }}
      />
      <div
        style={{
          position: "absolute", top: "50%", left: "50%", transform: "translate(-50%,-52%) rotate(-3deg)",
          width: 180, height: 122, background: "var(--panel2)", border: "1.5px solid var(--line)", borderRadius: 14,
          boxShadow: "0 14px 34px rgba(10,8,30,.12)", padding: "13px 15px", boxSizing: "border-box",
        }}
      >
        <div style={{ display: "flex", gap: 5 }}>
          <i style={{ width: 7, height: 7, borderRadius: "50%", background: "var(--mut)" }} />
          <i style={{ width: 7, height: 7, borderRadius: "50%", background: "var(--mut)" }} />
          <i style={{ width: 7, height: 7, borderRadius: "50%", background: "var(--mut)" }} />
        </div>
        <div style={{ marginTop: 15, height: 9, width: "72%", background: "var(--line)", borderRadius: 5 }} />
        <div style={{ marginTop: 9, height: 9, width: "50%", background: "var(--line)", borderRadius: 5 }} />
        <div
          style={{
            position: "absolute", right: -16, bottom: -16, width: 52, height: 52, borderRadius: "50%",
            background: "var(--acc)", display: "flex", alignItems: "center", justifyContent: "center",
            fontSize: 22, boxShadow: "0 10px 24px color-mix(in oklab,var(--acc),transparent 65%)", color: "#fff",
          }}
        >
          <Icon name="lock" size={22} />
        </div>
      </div>
      <div style={{ position: "absolute", top: "13%", right: "14%", fontSize: 34, opacity: 0.45 }}>☁</div>
      <div
        style={{
          position: "absolute", top: "15.5%", right: "12.5%", width: 52, height: 3,
          background: "var(--bad)", borderRadius: 2, transform: "rotate(-35deg)",
        }}
      />
    </>
  );
}

/** Step 2 — light & dark theme cards + personalization sliders */
function Illustration2() {
  return (
    <>
      <div
        style={{
          position: "absolute", top: "15%", left: "14%", width: 165, height: 112, background: "#fdfdfb",
          border: "1.5px solid #e0ded5", borderRadius: 14, transform: "rotate(-6deg)",
          boxShadow: "0 14px 34px rgba(10,8,30,.12)", padding: "13px 15px", boxSizing: "border-box",
        }}
      >
        <div style={{ height: 9, width: "42%", background: "#211f1c", borderRadius: 5, opacity: 0.8 }} />
        <div style={{ marginTop: 10, height: 8, width: "76%", background: "#e0ded5", borderRadius: 4 }} />
        <div style={{ marginTop: 8, height: 8, width: "58%", background: "#e0ded5", borderRadius: 4 }} />
        <div
          style={{
            position: "absolute", right: 12, bottom: 12, width: 22, height: 22, borderRadius: "50%",
            background: "#f2bd4f", display: "flex", alignItems: "center", justifyContent: "center", fontSize: 12,
          }}
        >
          ☀
        </div>
      </div>
      <div
        style={{
          position: "absolute", top: "34%", left: "34%", width: 165, height: 112, background: "#1b1a22",
          border: "1.5px solid #2d2b38", borderRadius: 14, transform: "rotate(4deg)",
          boxShadow: "0 14px 34px rgba(10,8,30,.3)", padding: "13px 15px", boxSizing: "border-box",
        }}
      >
        <div style={{ height: 9, width: "42%", background: "#eceaf4", borderRadius: 5, opacity: 0.9 }} />
        <div style={{ marginTop: 10, height: 8, width: "76%", background: "#2d2b38", borderRadius: 4 }} />
        <div style={{ marginTop: 8, height: 8, width: "58%", background: "#2d2b38", borderRadius: 4 }} />
        <div style={{ position: "absolute", right: 12, bottom: 10, color: "var(--accL)", fontSize: 17 }}>☾</div>
      </div>
      <div
        style={{
          position: "absolute", bottom: "20%", left: "18%", width: 200, height: 8, background: "var(--line)",
          borderRadius: 99, transform: "rotate(-3deg)",
        }}
      >
        <div style={{ width: "62%", height: "100%", background: "var(--acc)", borderRadius: 99 }} />
        <i
          style={{
            position: "absolute", left: "62%", top: "50%", transform: "translate(-50%,-50%)", width: 20, height: 20,
            background: "#fff", border: "2.5px solid var(--acc)", borderRadius: "50%", display: "block",
          }}
        />
      </div>
      <div
        style={{
          position: "absolute", bottom: "11%", left: "24%", width: 160, height: 8, background: "var(--line)",
          borderRadius: 99, transform: "rotate(-3deg)",
        }}
      >
        <div style={{ width: "35%", height: "100%", background: "#EC9A5C", borderRadius: 99 }} />
        <i
          style={{
            position: "absolute", left: "35%", top: "50%", transform: "translate(-50%,-50%)", width: 20, height: 20,
            background: "#fff", border: "2.5px solid #EC9A5C", borderRadius: "50%", display: "block",
          }}
        />
      </div>
    </>
  );
}

/** Step 3 — orbit chip with download badge */
function Illustration3() {
  return (
    <>
      <div
        style={{
          position: "absolute", top: "50%", left: "50%", transform: "translate(-50%,-54%)",
          width: 300, height: 300, border: "1.5px solid var(--line)", borderRadius: "50%",
        }}
      />
      <i style={{ position: "absolute", top: "19%", left: "47%", width: 16, height: 16, background: "var(--acc)", borderRadius: "50%" }} />
      <i style={{ position: "absolute", top: "64%", left: "15.5%", width: 13, height: 13, background: "#EC9A5C", borderRadius: "50%" }} />
      <i style={{ position: "absolute", top: "71%", right: "17%", width: 11, height: 11, border: "2.5px solid var(--accL)", borderRadius: "50%" }} />
      <div
        style={{
          position: "absolute", top: "50%", left: "50%", transform: "translate(-50%,-54%) rotate(-4deg)",
          width: 150, height: 150, background: "var(--panel2)", border: "1.5px solid var(--line)", borderRadius: 22,
          boxShadow: "0 16px 40px rgba(10,8,30,.14)", display: "flex", alignItems: "center", justifyContent: "center",
        }}
      >
        <div
          style={{
            width: 96, height: 96, background: "var(--acc)", borderRadius: 16, display: "flex",
            alignItems: "center", justifyContent: "center", fontSize: 44, color: "#fff",
            boxShadow: "0 10px 26px color-mix(in oklab,var(--acc),transparent 60%)",
          }}
        >
          ☾
        </div>
        <div
          style={{
            position: "absolute", right: -15, top: -15, width: 44, height: 44, borderRadius: "50%",
            background: "#EC9A5C", color: "#fff", display: "flex", alignItems: "center", justifyContent: "center",
            fontSize: 20, fontWeight: 700, boxShadow: "0 10px 24px color-mix(in oklab,#EC9A5C,transparent 60%)",
          }}
        >
          ↓
        </div>
      </div>
      <div
        style={{
          position: "absolute", bottom: "13%", left: "50%", transform: "translateX(-50%)",
          fontFamily: "var(--font-mono)", fontSize: 11.5, color: "var(--mut)", letterSpacing: ".06em",
        }}
      >
        phi-3-mini · Q4 · CPU
      </div>
    </>
  );
}

function Confetti() {
  return (
    <>
      <i style={{ position: "absolute", top: "8%", left: "7%", width: 16, height: 16, background: "var(--acc)", borderRadius: 5, transform: "rotate(14deg)", opacity: 0.85 }} />
      <i style={{ position: "absolute", top: "24%", right: "22%", width: 12, height: 12, background: "var(--acc)", borderRadius: 4, transform: "rotate(-12deg)", opacity: 0.7 }} />
      <i style={{ position: "absolute", bottom: "7%", left: "38%", width: 16, height: 16, background: "#EC9A5C", borderRadius: 5, transform: "rotate(20deg)", opacity: 0.85 }} />
      <span style={{ position: "absolute", top: "9%", right: "12%", fontSize: 24, fontWeight: 700, color: "#EC9A5C", transform: "rotate(12deg)" }}>＋</span>
      <span style={{ position: "absolute", bottom: "26%", right: "34%", fontSize: 17, fontWeight: 700, color: "#EC9A5C", transform: "rotate(-8deg)" }}>＋</span>
      <span style={{ position: "absolute", top: "56%", left: "6%", fontSize: 16, fontWeight: 700, color: "var(--accL)", transform: "rotate(18deg)" }}>＋</span>
      <i style={{ position: "absolute", top: "63%", left: "44%", width: 13, height: 13, border: "2.5px solid var(--accL)", borderRadius: "50%", opacity: 0.8 }} />
    </>
  );
}

const nextBtnStyle: React.CSSProperties = {
  marginTop: 14, width: "100%", background: "var(--acc)", color: "#fff", border: "none",
  borderRadius: 11, padding: "13px 0", fontSize: 15, fontWeight: 600, cursor: "pointer",
};

export function Onboarding() {
  const { userName, asstName, theme, setUserName, setAsstName, setTheme, setPhase } = useAppStore();
  const [step, setStep] = useState(0);
  const [dlPct, setDlPct] = useState(0);
  const [dlDone, setDlDone] = useState(false);
  const [dlStatus, setDlStatus] = useState("Checking for Ollama…");
  const [dlError, setDlError] = useState<string | null>(null);
  const [retryKey, setRetryKey] = useState(0);

  useEffect(() => {
    if (step !== 3) return;
    let cancelled = false;
    let unlisten: (() => void) | undefined;
    setDlError(null);

    (async () => {
      const status = await ollamaStatus(DEFAULT_MODEL).catch(() => ({ running: false, has_model: false }));
      if (cancelled) return;

      if (!status.running) {
        setDlError("Ollama isn't running. Install it from ollama.com, launch it, then retry.");
        return;
      }
      if (status.has_model) {
        setDlPct(100);
        setDlStatus("Ready — model loaded, running on CPU");
        setDlDone(true);
        return;
      }

      unlisten = await onPullProgress((p) => {
        if (cancelled) return;
        if (p.pct != null) setDlPct(p.pct);
        setDlStatus(p.status);
        if (p.done) setDlDone(true);
      });

      try {
        await ollamaPullModel(DEFAULT_MODEL);
      } catch (e) {
        if (!cancelled) setDlError(String(e));
      }
    })();

    return () => {
      cancelled = true;
      unlisten?.();
    };
  }, [step, retryKey]);

  const finish = () => setPhase("app");
  const next = () => setStep((s) => s + 1);

  const dlLabel = dlDone ? "Ready — model loaded, running on CPU" : `${Math.round(dlPct)}% · ${dlStatus}`;

  return (
    <div
      style={{
        minHeight: "100vh", display: "flex", alignItems: "center", justifyContent: "center", padding: 24,
        boxSizing: "border-box", background: "radial-gradient(circle at 30% 20%,var(--accSoft),transparent 55%),var(--bg)",
      }}
    >
      <div
        style={{
          width: 920, maxWidth: "96vw", minHeight: 560, background: "var(--panel)", border: "1px solid var(--line)",
          borderRadius: 24, boxShadow: "0 24px 70px rgba(10,8,30,.2)", overflow: "hidden", display: "flex",
          animation: "popIn .35s ease",
        }}
      >
        <div style={{ flex: 1.15, position: "relative", background: "var(--panel)", borderRight: "1px solid var(--line)", overflow: "hidden", minHeight: 560 }}>
          <div style={{ position: "absolute", top: "36%", left: "-8%", width: "46%", height: 2, background: "var(--line)", transform: "rotate(-20deg)" }} />
          <div style={{ position: "absolute", bottom: "11%", right: "-6%", width: "40%", height: 2, background: "var(--line)", transform: "rotate(-20deg)" }} />
          {step === 0 && <Illustration0 />}
          {step === 1 && <Illustration1 />}
          {step === 2 && <Illustration2 />}
          {step === 3 && <Illustration3 />}
          <Confetti />
        </div>

        <div style={{ flex: 1, background: "var(--bg)", padding: "48px 46px 30px", display: "flex", flexDirection: "column", justifyContent: "center", gap: 14, position: "relative" }}>
          <div style={{ fontSize: 15, color: "var(--mut)" }}>{EYEBROW[step]}</div>
          <h1 style={{ margin: 0, fontFamily: "var(--font-heading)", fontSize: 31, fontWeight: 700, letterSpacing: "-.5px", lineHeight: 1.15 }}>
            {TITLE(asstName)[step]}
          </h1>

          {step === 0 && (
            <>
              <div style={{ color: "var(--mut)", fontSize: 15, lineHeight: 1.6 }}>
                Your assistant, your machine, your data. {asstName} answers, remembers and automates — entirely on this computer.
              </div>
              <div style={{ alignSelf: "flex-start", display: "inline-flex", alignItems: "center", gap: 6, fontSize: 12.5, color: "var(--good)", background: "var(--goodSoft)", padding: "5px 12px", borderRadius: 99 }}>
                <Icon name="lock" size={13} />
                Runs 100% on this computer
              </div>
              <button onClick={next} style={nextBtnStyle}>Get started</button>
            </>
          )}

          {step === 1 && (
            <>
              <div style={{ display: "flex", flexDirection: "column", gap: 14, marginTop: 4 }}>
                {[
                  { icon: "chat" as const, title: "Local AI.", body: "Chats run on a small model on your CPU — works fully offline." },
                  { icon: "memory" as const, title: "Transparent memory.", body: "Everything " + asstName + " remembers is visible and deletable." },
                  { icon: "hand" as const, title: "Permission first.", body: "Every desktop action asks before it touches anything." },
                ].map((r) => (
                  <div key={r.icon} style={{ display: "flex", gap: 12, alignItems: "flex-start" }}>
                    <div style={{ width: 36, height: 36, flex: "none", borderRadius: 10, background: "var(--accSoft)", display: "flex", alignItems: "center", justifyContent: "center", color: "var(--accL)" }}>
                      <Icon name={r.icon} size={18} />
                    </div>
                    <div style={{ fontSize: 13.5, lineHeight: 1.5, color: "var(--mut)" }}>
                      <b style={{ color: "var(--text)" }}>{r.title}</b> {r.body}
                    </div>
                  </div>
                ))}
              </div>
              <button onClick={next} style={nextBtnStyle}>Next</button>
            </>
          )}

          {step === 2 && (
            <>
              <div style={{ display: "flex", flexDirection: "column", gap: 6 }}>
                <label style={{ fontSize: 12, color: "var(--mut)" }}>Your name</label>
                <input
                  value={userName}
                  onChange={(e) => setUserName(e.target.value)}
                  style={{ border: "1.5px solid var(--line)", background: "var(--panel)", borderRadius: 10, padding: "10px 12px", fontSize: 14, outlineColor: "var(--acc)" }}
                />
              </div>
              <div style={{ display: "flex", flexDirection: "column", gap: 6 }}>
                <label style={{ fontSize: 12, color: "var(--mut)" }}>Assistant name</label>
                <input
                  value={asstName}
                  onChange={(e) => setAsstName(e.target.value)}
                  style={{ border: "1.5px solid var(--line)", background: "var(--panel)", borderRadius: 10, padding: "10px 12px", fontSize: 14, outlineColor: "var(--acc)" }}
                />
              </div>
              <div style={{ display: "flex", flexDirection: "column", gap: 6 }}>
                <label style={{ fontSize: 12, color: "var(--mut)" }}>Theme</label>
                <SegmentedControl<Theme>
                  options={["dark", "light"]}
                  value={theme}
                  onChange={setTheme}
                  labelFor={(v) => (v === "dark" ? "Dark" : "Light")}
                />
              </div>
              <button onClick={next} style={nextBtnStyle}>Next</button>
            </>
          )}

          {step === 3 && (
            <>
              {dlError ? (
                <>
                  <div style={{ fontSize: 13.5, color: "var(--bad)", lineHeight: 1.55 }}>{dlError}</div>
                  <button onClick={() => setRetryKey((k) => k + 1)} style={nextBtnStyle}>
                    Retry
                  </button>
                </>
              ) : (
                <>
                  <div style={{ fontSize: 13.5, color: "var(--mut)", lineHeight: 1.55 }}>
                    Downloading Phi-3-mini (2.3 GB) — one time, then fully offline.
                  </div>
                  <div style={{ width: "100%", height: 10, borderRadius: 99, background: "var(--panel2)", overflow: "hidden", border: "1px solid var(--line)", marginTop: 6 }}>
                    <div style={{ height: "100%", background: "var(--acc)", borderRadius: 99, transition: "width .3s", width: `${Math.round(dlPct)}%` }} />
                  </div>
                  <div style={{ fontSize: 12.5, color: "var(--mut)", fontVariantNumeric: "tabular-nums", whiteSpace: "nowrap", overflow: "hidden", textOverflow: "ellipsis" }}>{dlLabel}</div>
                  {dlDone && (
                    <button onClick={finish} style={{ ...nextBtnStyle, animation: "fadeUp .3s ease" }}>
                      Start chatting →
                    </button>
                  )}
                </>
              )}
            </>
          )}

          <div style={{ display: "flex", flexDirection: "column", alignItems: "center", gap: 12, marginTop: 18 }}>
            <div style={{ display: "flex", alignItems: "center", gap: 8, justifyContent: "center" }}>
              {[0, 1, 2, 3].map((i) => (
                <div key={i} style={{ width: 7, height: 7, borderRadius: "50%", background: i === step ? "var(--acc)" : "var(--line)", transition: "background .2s" }} />
              ))}
            </div>
            <button onClick={finish} style={{ background: "none", border: "none", color: "var(--mut)", fontSize: 12.5, cursor: "pointer" }}>
              Skip intro
            </button>
          </div>
        </div>
      </div>
    </div>
  );
}
