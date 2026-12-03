import { useBenchmarkData } from "../hooks/useBenchmarkData";

const chip = {
  display: "inline-flex",
  alignItems: "center",
  gap: "6px",
  border: "1px solid #ddd",
  borderRadius: "999px",
  padding: "2px 10px",
  fontSize: "0.85em",
  background: "#fafafa",
};

function SourcesBar() {
  const { sources, localSources, rejected, removeLocal } = useBenchmarkData();
  if (sources.length === 0 && rejected.length === 0) return null;

  return (
    <div
      style={{
        padding: "8px 20px",
        borderBottom: "1px solid #eee",
        display: "flex",
        flexWrap: "wrap",
        gap: "8px",
        alignItems: "center",
      }}
    >
      <span style={{ color: "#666", fontSize: "0.85em" }}>Results from:</span>
      {sources.map((s) => {
        const local = localSources.has(s.name);
        return (
          <span
            key={s.name}
            style={{
              ...chip,
              background: local ? "#fff3cd" : chip.background,
              borderColor: local ? "#e5c07b" : "#ddd",
            }}
            title={
              local
                ? "Opened in this browser only; not published, gone after a reload"
                : "Published with this page"
            }
          >
            {local && <strong>local</strong>}
            {s.name}
            <span style={{ color: "#888" }}>
              {s.records.length > 0
                ? `${s.records.length} records`
                : "names and descriptions"}
            </span>
            {local && (
              <button
                type="button"
                onClick={() => removeLocal(s.name)}
                aria-label={`Close ${s.name}`}
                style={{
                  border: "none",
                  background: "transparent",
                  cursor: "pointer",
                  color: "#856404",
                }}
              >
                ×
              </button>
            )}
          </span>
        );
      })}
      {rejected.map((s) => (
        <span
          key={`rejected-${s.name}`}
          style={{ ...chip, background: "#fdecea", borderColor: "#e06c75" }}
          title={s.problems
            .filter((p) => p.severity === "error")
            .slice(0, 5)
            .map((p) => `line ${p.line ?? "—"}: ${p.field} — ${p.message}`)
            .join("\n")}
        >
          not opened: {s.name} (
          {s.problems.filter((p) => p.severity === "error").length} errors)
        </span>
      ))}
    </div>
  );
}

export default SourcesBar;
