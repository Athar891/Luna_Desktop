interface ToggleProps {
  on: boolean;
  onToggle: () => void;
  size?: "sm" | "lg";
  title?: string;
  dataGuide?: string;
}

const DIMS = {
  sm: { trackW: 36, trackH: 20, knob: 14, pad: 3 },
  lg: { trackW: 46, trackH: 26, knob: 18, pad: 4 },
};

export function Toggle({ on, onToggle, size = "sm", title, dataGuide }: ToggleProps) {
  const d = DIMS[size];
  return (
    <button
      onClick={onToggle}
      title={title}
      data-guide={dataGuide}
      style={{
        width: d.trackW,
        height: d.trackH,
        borderRadius: 99,
        border: "none",
        cursor: "pointer",
        position: "relative",
        flex: "none",
        background: on ? "var(--acc)" : "var(--line)",
        transition: "background .2s",
        padding: 0,
      }}
    >
      <i
        style={{
          position: "absolute",
          top: d.pad,
          left: on ? d.trackW - d.knob - d.pad : d.pad,
          width: d.knob,
          height: d.knob,
          borderRadius: "50%",
          background: "#fff",
          transition: "left .2s",
          display: "block",
        }}
      />
    </button>
  );
}
