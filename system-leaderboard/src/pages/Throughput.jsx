import { useMemo, useState } from "react";
import { useBenchmarkData } from "../hooks/useBenchmarkData";
import ModeBadge from "../components/ModeBadge";
import BaselineLink from "../components/BaselineLink";
import {
  workloadsOf,
  benchmarkLabel,
  insertThroughput,
  queryThroughput,
  fmtRate,
} from "../utils/metrics";
import "./ResultTable.css";

function ThroughputBar({ value, max, color, logScale }) {
  let pct = 0;
  if (max > 0 && value != null) {
    if (logScale && value > 0 && max > 1) {
      pct = Math.max(2, (Math.log(value) / Math.log(max)) * 100);
    } else {
      pct = Math.max(2, (value / max) * 100);
    }
  }
  return (
    <div style={{ display: "flex", alignItems: "center", gap: "8px" }}>
      <div
        style={{
          flex: 1,
          minWidth: "60px",
          height: "10px",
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
      <span style={{ minWidth: "78px", textAlign: "right" }}>
        {value != null ? fmtRate(value) : "-"}
      </span>
    </div>
  );
}

function Throughput() {
  const { records } = useBenchmarkData();
  const [selectedWorkload, setSelectedWorkload] = useState("");
  const [selectedConfig, setSelectedConfig] = useState("all");
  const [logScale, setLogScale] = useState(false);

  const workloads = useMemo(() => workloadsOf(records), [records]);
  const workload = selectedWorkload || workloads[0] || "";
  const benchmark = records.find((r) => r.workload === workload)?.benchmark;
  const periodic = benchmark === "periodic";

  const configs = useMemo(
    () => [
      ...new Set(
        records
          .filter((r) => r.workload === workload)
          .map((r) => r.configuration),
      ),
    ],
    [records, workload],
  );
  const config =
    selectedConfig !== "all" && configs.includes(selectedConfig)
      ? selectedConfig
      : "all";

  const rows = useMemo(
    () =>
      records
        .filter(
          (r) =>
            r.workload === workload &&
            (config === "all" || r.configuration === config),
        )
        .map((r) => ({
          record: r,
          insert: insertThroughput(r),
          query: queryThroughput(r),
        })),
    [records, workload, config],
  );

  const maxInsert = Math.max(1, ...rows.map((r) => r.insert ?? 0));
  const maxQuery = Math.max(1, ...rows.map((r) => r.query ?? 0));

  return (
    <div style={{ padding: "20px" }}>
      <h1>Throughput</h1>
      <p>
        Insertion and query throughput for a given workload and configuration.
        Insert throughput is samples per second while data arrives (periodic
        workloads only); query throughput is 1000 / median query latency for
        periodic workloads and answered queries / total hot time for one-shot
        workloads.
      </p>

      <div
        style={{
          display: "flex",
          gap: "10px",
          flexWrap: "wrap",
          margin: "16px 0",
        }}
      >
        {workloads.map((w) => (
          <button
            key={w}
            onClick={() => {
              setSelectedWorkload(w);
              setSelectedConfig("all");
            }}
            style={{
              padding: "8px 16px",
              borderRadius: "6px",
              border: "1px solid #ccc",
              cursor: "pointer",
              fontWeight: w === workload ? "bold" : "normal",
              background: w === workload ? "#222" : "#fff",
              color: w === workload ? "#fff" : "#222",
              textTransform: "uppercase",
            }}
          >
            {w}
          </button>
        ))}
      </div>

      {configs.length > 0 && (
        <label style={{ display: "inline-block", marginBottom: "16px" }}>
          Configuration:{" "}
          <select
            value={config}
            onChange={(e) => setSelectedConfig(e.target.value)}
          >
            <option value="all">All</option>
            {configs.map((c) => (
              <option key={c} value={c}>
                {c}
              </option>
            ))}
          </select>
        </label>
      )}

      <div
        style={{
          display: "flex",
          alignItems: "center",
          justifyContent: "space-between",
          flexWrap: "wrap",
          gap: "8px",
          marginBottom: "8px",
        }}
      >
        <p style={{ margin: 0 }}>
          {workload ? workload.toUpperCase() : ""}
          {benchmark ? ` · ${benchmarkLabel(benchmark)}` : ""}
          {config !== "all" ? ` · ${config}` : ""} — {rows.length} run
          {rows.length === 1 ? "" : "s"}
        </p>
        <button
          onClick={() => setLogScale((v) => !v)}
          style={{
            padding: "4px 12px",
            borderRadius: "6px",
            border: "1px solid #ccc",
            cursor: "pointer",
            background: logScale ? "#222" : "#fff",
            color: logScale ? "#fff" : "#222",
            fontSize: "0.85em",
          }}
        >
          {logScale ? "Log scale" : "Linear scale"}
        </button>
      </div>

      <table className="results-table">
        <thead>
          <tr>
            <th>System</th>
            <th>Configuration</th>
            <th>Mode</th>
            <th>Compared with</th>
            {periodic && <th>Insert Throughput (samples/s)</th>}
            <th>Query Throughput (queries/s)</th>
          </tr>
        </thead>

        <tbody>
          {rows.map((r, index) => (
            <tr key={index}>
              <td>{r.record.system}</td>
              <td>{r.record.configuration}</td>
              <td>
                <ModeBadge mode={r.record.mode} />
              </td>
              <td>
                <BaselineLink records={records} item={r.record} />
              </td>
              {periodic && (
                <td>
                  <ThroughputBar
                    value={r.insert}
                    max={maxInsert}
                    color="#4f86c6"
                    logScale={logScale}
                  />
                </td>
              )}
              <td>
                <ThroughputBar
                  value={r.query}
                  max={maxQuery}
                  color="#42b883"
                  logScale={logScale}
                />
              </td>
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  );
}

export default Throughput;
