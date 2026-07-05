interface SegmentedControlProps<T extends string> {
  options: readonly T[];
  value: T;
  onChange: (v: T) => void;
  labelFor?: (v: T) => string;
}

export function SegmentedControl<T extends string>({ options, value, onChange, labelFor }: SegmentedControlProps<T>) {
  return (
    <div style={{ display: "flex", gap: 8 }}>
      {options.map((o) => {
        const active = o === value;
        return (
          <button
            key={o}
            onClick={() => onChange(o)}
            style={{
              padding: "5px 14px",
              borderRadius: 99,
              cursor: "pointer",
              fontSize: 12.5,
              border: "1.5px solid " + (active ? "var(--accL)" : "var(--line)"),
              background: active ? "var(--accSoft)" : "transparent",
              color: active ? "var(--accL)" : "var(--mut)",
              fontWeight: active ? 600 : 400,
            }}
          >
            {labelFor ? labelFor(o) : o}
          </button>
        );
      })}
    </div>
  );
}
