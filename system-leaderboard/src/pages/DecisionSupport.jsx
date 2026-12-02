import { useMemo, useState } from "react";
import { useBenchmarkData } from "../hooks/useBenchmarkData";
import ModeBadge from "../components/ModeBadge";
import BaselineLink from "../components/BaselineLink";
import {
  workloadsOf,
  finiteNumber,
  isInfinite,
  queryThroughput,
  fmtMemory,
} from "../utils/metrics";
import "./ResultTable.css";

function errorPct(item) {
  const v = item.median_relative_error;
  if (isInfinite(v) || v === "nan") return Infinity;
  const n = finiteNumber(v);
  return n != null ? +(n * 100).toFixed(3) : null;
}

function toBytes(value, unit) {
  if (unit === "GB") return value * 1024 ** 3;
  if (unit === "MB") return value * 1024 ** 2;
  return value * 1024;
}

function PrioritySlider({ label, value, onChange }) {
  return (
    <div
      style={{
        display: "flex",
        alignItems: "center",
        gap: "12px",
        marginBottom: "14px",
      }}
    >
      <span style={{ width: "130px", fontWeight: 500 }}>{label}</span>
      <span style={{ color: "#aaa", fontSize: "0.85em" }}>Low</span>
      <input
        type="range"
        min={1}
        max={5}
        value={value}
        onChange={(e) => onChange(+e.target.value)}
        style={{ width: "160px", cursor: "pointer" }}
      />
      <span style={{ color: "#aaa", fontSize: "0.85em" }}>High</span>
      <span
        style={{
          width: "20px",
          textAlign: "center",
          fontWeight: "bold",
          color: value >= 4 ? "#4f86c6" : value <= 2 ? "#aaa" : "#555",
        }}
      >
        {value}
      </span>
    </div>
  );
}

function ScoreBar({ score }) {
  const pct = +(score * 100).toFixed(0);
  const color = score > 0.66 ? "#42b883" : score > 0.33 ? "#e5c07b" : "#e06c75";
  return (
    <div style={{ display: "flex", alignItems: "center", gap: "8px" }}>
      <div
        style={{
          width: "90px",
          height: "8px",
          background: "#eee",
          borderRadius: "4px",
        }}
      >
        <div
          style={{
            width: `${pct}%`,
            height: "100%",
            background: color,
            borderRadius: "4px",
          }}
        />
      </div>
      <span style={{ fontSize: "0.85em", color: "#555", minWidth: "28px" }}>
        {pct}
      </span>
    </div>
  );
}

function DecisionSupport() {
  const { records } = useBenchmarkData();
  const [workloadFilter, setWorkloadFilter] = useState("any");

  const [maxMemory, setMaxMemory] = useState("");
  const [maxMemoryUnit, setMaxMemoryUnit] = useState("MB");
  const [maxError, setMaxError] = useState("");
  const [minThroughput, setMinThroughput] = useState("");

  const [speedPri, setSpeedPri] = useState(3);
  const [memoryPri, setMemoryPri] = useState(3);
  const [accuracyPri, setAccuracyPri] = useState(3);

  function reset() {
    setWorkloadFilter("any");
    setMaxMemory("");
    setMaxMemoryUnit("MB");
    setMaxError("");
    setMinThroughput("");
    setSpeedPri(3);
    setMemoryPri(3);
    setAccuracyPri(3);
  }

  const workloads = useMemo(() => workloadsOf(records), [records]);

  const candidates = useMemo(() => {
    const src =
      workloadFilter === "any"
        ? records
        : records.filter((r) => r.workload === workloadFilter);

    return src.map((r) => {
      const q = queryThroughput(r);
      return {
        record: r,
        workload: r.workload,
        system: r.system,
        config: r.configuration,
        query: q != null ? +q.toFixed(3) : null,
        memoryBytes: finiteNumber(r.peak_memory_bytes),
        error: errorPct(r),
      };
    });
  }, [records, workloadFilter]);

  const maxMemoryBytes =
    maxMemory !== "" ? toBytes(parseFloat(maxMemory), maxMemoryUnit) : null;

  const passing = useMemo(() => {
    return candidates.filter((c) => {
      if (
        maxMemoryBytes !== null &&
        c.memoryBytes != null &&
        c.memoryBytes > maxMemoryBytes
      )
        return false;
      if (maxError !== "" && c.error != null && c.error > parseFloat(maxError))
        return false;
      if (
        minThroughput !== "" &&
        c.query != null &&
        c.query < parseFloat(minThroughput)
      )
        return false;
      return true;
    });
  }, [candidates, maxMemoryBytes, maxError, minThroughput]);

  const ranked = useMemo(() => {
    if (passing.length === 0) return [];

    const range = (workload, pick) => {
      const values = passing
        .filter((c) => c.workload === workload)
        .map(pick)
        .filter((v) => v != null && Number.isFinite(v));
      return values.length
        ? [Math.min(...values), Math.max(...values)]
        : [0, 1];
    };

    const norm = (v, lo, hi) => (hi === lo ? 1 : (v - lo) / (hi - lo));
    const total = speedPri + memoryPri + accuracyPri || 1;

    return [...passing]
      .map((c) => {
        const [minQ, maxQ] = range(c.workload, (x) => x.query);
        const [minM, maxM] = range(c.workload, (x) => x.memoryBytes);
        const [minE, maxE] = range(c.workload, (x) => x.error);
        const missing = [];
        const sSpeed =
          c.query != null
            ? norm(c.query, minQ, maxQ)
            : (missing.push("throughput"), 0);
        const sMem =
          c.memoryBytes != null
            ? 1 - norm(c.memoryBytes, minM, maxM)
            : (missing.push("memory"), 0);
        const sAcc =
          c.error == null
            ? (missing.push("error"), 0)
            : Number.isFinite(c.error)
              ? 1 - norm(c.error, minE, maxE)
              : 0;
        if (missing.length > 0)
          console.warn(
            `[DecisionSupport] ${c.workload}/${c.system}/${c.config}: missing ${missing.join(", ")} — scored as 0`,
          );
        const score =
          (speedPri * sSpeed + memoryPri * sMem + accuracyPri * sAcc) / total;
        return { ...c, score };
      })
      .sort((a, b) => b.score - a.score);
  }, [passing, speedPri, memoryPri, accuracyPri]);

  const filteredOut = candidates.length - passing.length;

  return (
    <div style={{ padding: "20px", maxWidth: "1100px" }}>
      <div
        style={{
          display: "flex",
          alignItems: "center",
          gap: "16px",
          marginBottom: "8px",
        }}
      >
        <h1 style={{ margin: 0 }}>Decision Support</h1>
        <button
          onClick={reset}
          style={{
            padding: "6px 14px",
            borderRadius: "6px",
            border: "1px solid #ccc",
            cursor: "pointer",
            background: "#fff",
            color: "#555",
            fontSize: "0.85em",
          }}
        >
          Reset
        </button>
      </div>
      <p style={{ color: "#555", marginBottom: "20px" }}>
        Set constraints and priorities to find the best system configuration for
        your use case. Scores are relative within each workload.
      </p>

      <div
        style={{
          display: "flex",
          gap: "10px",
          flexWrap: "wrap",
          marginBottom: "24px",
        }}
      >
        {["any", ...workloads].map((w) => (
          <button
            key={w}
            onClick={() => setWorkloadFilter(w)}
            style={{
              padding: "8px 16px",
              borderRadius: "6px",
              border: "1px solid #ccc",
              cursor: "pointer",
              fontWeight: w === workloadFilter ? "bold" : "normal",
              background: w === workloadFilter ? "#222" : "#fff",
              color: w === workloadFilter ? "#fff" : "#222",
              textTransform: "uppercase",
            }}
          >
            {w === "any" ? "Any Workload" : w}
          </button>
        ))}
      </div>

      <div
        style={{
          display: "flex",
          gap: "40px",
          flexWrap: "wrap",
          marginBottom: "28px",
        }}
      >
        <div style={{ flex: 1, minWidth: "280px" }}>
          <h3 style={{ marginBottom: "16px" }}>Constraints</h3>
          <p
            style={{ color: "#888", fontSize: "0.85em", marginBottom: "14px" }}
          >
            Leave blank to skip a constraint.
          </p>

          <div
            style={{ display: "flex", flexDirection: "column", gap: "14px" }}
          >
            <div style={{ display: "flex", alignItems: "center", gap: "10px" }}>
              <span style={{ width: "150px", fontWeight: 500 }}>
                Max memory
              </span>
              <input
                type="number"
                min="0"
                placeholder="any"
                value={maxMemory}
                onChange={(e) => setMaxMemory(e.target.value)}
                style={{
                  width: "80px",
                  padding: "6px 8px",
                  border: "1px solid #ccc",
                  borderRadius: "4px",
                }}
              />
              <select
                value={maxMemoryUnit}
                onChange={(e) => setMaxMemoryUnit(e.target.value)}
                style={{
                  padding: "6px 8px",
                  border: "1px solid #ccc",
                  borderRadius: "4px",
                }}
              >
                <option>KB</option>
                <option>MB</option>
                <option>GB</option>
              </select>
            </div>

            <div style={{ display: "flex", alignItems: "center", gap: "10px" }}>
              <span style={{ width: "150px", fontWeight: 500 }}>
                Max median error
              </span>
              <input
                type="number"
                min="0"
                placeholder="any"
                value={maxError}
                onChange={(e) => setMaxError(e.target.value)}
                style={{
                  width: "80px",
                  padding: "6px 8px",
                  border: "1px solid #ccc",
                  borderRadius: "4px",
                }}
              />
              <span style={{ color: "#555" }}>%</span>
            </div>

            <div style={{ display: "flex", alignItems: "center", gap: "10px" }}>
              <span style={{ width: "150px", fontWeight: 500 }}>
                Min throughput
              </span>
              <input
                type="number"
                min="0"
                placeholder="any"
                value={minThroughput}
                onChange={(e) => setMinThroughput(e.target.value)}
                style={{
                  width: "80px",
                  padding: "6px 8px",
                  border: "1px solid #ccc",
                  borderRadius: "4px",
                }}
              />
              <span style={{ color: "#555" }}>queries/s</span>
            </div>
          </div>
        </div>

        <div style={{ flex: 1, minWidth: "280px" }}>
          <h3 style={{ marginBottom: "16px" }}>Priorities</h3>
          <p
            style={{ color: "#888", fontSize: "0.85em", marginBottom: "14px" }}
          >
            Weight each metric in the final ranking.
          </p>
          <PrioritySlider
            label="Throughput"
            value={speedPri}
            onChange={setSpeedPri}
          />
          <PrioritySlider
            label="Memory efficiency"
            value={memoryPri}
            onChange={setMemoryPri}
          />
          <PrioritySlider
            label="Accuracy"
            value={accuracyPri}
            onChange={setAccuracyPri}
          />
        </div>
      </div>

      <div>
        <p style={{ fontWeight: 500, marginBottom: "12px" }}>
          {ranked.length === 0 && candidates.length > 0
            ? "No system configurations match your constraints."
            : `${ranked.length} result${ranked.length === 1 ? "" : "s"} ranked by priority`}
          {filteredOut > 0 && (
            <span
              style={{ color: "#888", fontWeight: "normal", marginLeft: "8px" }}
            >
              ({filteredOut} filtered out by constraints)
            </span>
          )}
        </p>

        {ranked.length > 0 && (
          <table className="results-table">
            <thead>
              <tr>
                <th>#</th>
                <th>Workload</th>
                <th>System</th>
                <th>Config</th>
                <th>Mode</th>
                <th>Compared with</th>
                <th>Memory</th>
                <th>Throughput</th>
                <th>Median Error</th>
                <th>Score</th>
              </tr>
            </thead>
            <tbody>
              {ranked.map((r, i) => (
                <tr key={`${r.workload}-${r.system}-${r.config}`}>
                  <td
                    style={{
                      fontWeight: "bold",
                      color:
                        i === 0
                          ? "#42b883"
                          : i === 1
                            ? "#e5c07b"
                            : i === 2
                              ? "#e06c75"
                              : "#555",
                    }}
                  >
                    {i + 1}
                  </td>
                  <td style={{ color: "#666", fontSize: "0.9em" }}>
                    {r.workload}
                  </td>
                  <td style={{ fontWeight: 500 }}>{r.system}</td>
                  <td style={{ color: "#666", fontSize: "0.9em" }}>
                    {r.config}
                  </td>
                  <td>
                    <ModeBadge mode={r.record.mode} />
                  </td>
                  <td>
                    <BaselineLink records={records} item={r.record} />
                  </td>
                  <td>
                    {r.memoryBytes != null ? fmtMemory(r.memoryBytes) : "NA"}
                  </td>
                  <td>{r.query != null ? `${r.query} q/s` : "NA"}</td>
                  <td>
                    {r.error == null
                      ? "NA"
                      : Number.isFinite(r.error)
                        ? `${r.error}%`
                        : "∞"}
                  </td>
                  <td>
                    <ScoreBar score={r.score} />
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        )}
      </div>
    </div>
  );
}

export default DecisionSupport;
