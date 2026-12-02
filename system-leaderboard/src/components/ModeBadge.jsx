const STYLES = {
  exact: { background: "#e8f5e9", border: "#42b883", color: "#1b5e20" },
  approximate: { background: "#fff3cd", border: "#e5c07b", color: "#856404" },
};

function ModeBadge({ mode }) {
  const style = STYLES[mode] ?? {
    background: "#f0f0f0",
    border: "#ddd",
    color: "#555",
  };
  return (
    <span
      style={{
        display: "inline-block",
        background: style.background,
        border: `1px solid ${style.border}`,
        color: style.color,
        borderRadius: "999px",
        padding: "2px 10px",
        fontSize: "0.85rem",
        fontWeight: 600,
        whiteSpace: "nowrap",
      }}
    >
      {mode === "exact"
        ? "Exact"
        : mode === "approximate"
          ? "Approximate"
          : (mode ?? "—")}
    </span>
  );
}

export default ModeBadge;
