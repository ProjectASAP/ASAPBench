import { useMemo, useState } from "react";
import {
  BarChart,
  Bar,
  XAxis,
  YAxis,
  CartesianGrid,
  Tooltip,
  Legend,
  ResponsiveContainer,
} from "recharts";
import { useBenchmarkData } from "../hooks/useBenchmarkData";
import {
  workloadsOf,
  benchmarkLabel,
  runLabel,
  finiteNumber,
  insertThroughput,
  queryThroughput,
} from "../utils/metrics";
import "./ResultTable.css";

function memoryUnit(maxBytes) {
  if (maxBytes >= 1024 ** 3) return "GB";
  if (maxBytes >= 1024 ** 2) return "MB";
  return "KB";
}

function memoryDivisor(unit) {
  if (unit === "GB") return 1024 ** 3;
  if (unit === "MB") return 1024 ** 2;
  return 1024;
}

function round(v, digits) {
  return v != null ? +v.toFixed(digits) : null;
}

function errorPct(v) {
  const n = finiteNumber(v);
  return n != null ? +(n * 100).toFixed(4) : null;
}

const IMPL_COLORS = [
  "#4f86c6",
  "#42b883",
  "#e06c75",
  "#e5c07b",
  "#c678dd",
  "#56b6c2",
  "#98c379",
  "#d19a66",
  "#be5046",
  "#61afef",
];

function StackedChart({
  title,
  data,
  dataKeys,
  yLabel,
  lowerIsBetter,
  logScale,
}) {
  const scale = logScale ? "log" : "auto";
  const domain = logScale ? ["auto", "auto"] : [0, "auto"];

  return (
    <div style={{ width: "100%" }}>
      <h3 style={{ marginBottom: "8px", fontSize: "1.1em" }}>
        {title}
        {lowerIsBetter && (
          <span
            style={{ fontWeight: "normal", color: "#888", fontSize: "0.85em" }}
          >
            {" "}
            (lower is better)
          </span>
        )}
      </h3>
      <ResponsiveContainer width="100%" height={360}>
        <BarChart
          data={data}
          margin={{ top: 10, right: 30, left: 70, bottom: 90 }}
        >
          <CartesianGrid strokeDasharray="3 3" vertical={false} />
          <XAxis
            dataKey="run"
            tick={{ fontSize: 14, fontWeight: 500 }}
            angle={-35}
            textAnchor="end"
            interval={0}
            label={{
              value: "System / configuration",
              position: "insideBottom",
              offset: -70,
              style: { fontSize: 14, fill: "#333", fontWeight: 600 },
            }}
          />
          <YAxis
            scale={scale}
            domain={domain}
            allowDataOverflow
            tick={{ fontSize: 14, fontWeight: 500 }}
            width={60}
            label={{
              value: yLabel,
              angle: -90,
              position: "insideLeft",
              offset: -50,
              style: { fontSize: 14, fill: "#333", fontWeight: 600 },
            }}
          />
          <Tooltip
            formatter={(v, name) => [v != null ? v : "—", name]}
            contentStyle={{ fontSize: "13px" }}
          />
          {dataKeys.length > 1 && (
            <Legend
              verticalAlign="top"
              iconSize={12}
              wrapperStyle={{ fontSize: "13px" }}
            />
          )}
          {dataKeys.map(({ key, color, name }, i) => (
            <Bar
              key={key}
              dataKey={key}
              name={name}
              fill={color ?? IMPL_COLORS[i]}
              radius={[4, 4, 0, 0]}
            />
          ))}
        </BarChart>
      </ResponsiveContainer>
    </div>
  );
}

function Visualization() {
  const { records } = useBenchmarkData();
  const [selectedWorkload, setSelectedWorkload] = useState("");
  const [selectedMode, setSelectedMode] = useState("all");
  const [selectedMetric, setSelectedMetric] = useState("all");
  const [logScale, setLogScale] = useState(false);

  const workloads = useMemo(() => workloadsOf(records), [records]);
  const workload = selectedWorkload || workloads[0] || "";
  const benchmark = records.find((r) => r.workload === workload)?.benchmark;
  const periodic = benchmark === "periodic";

  const filtered = useMemo(
    () =>
      records.filter(
        (r) =>
          r.workload === workload &&
          (selectedMode === "all" || r.mode === selectedMode),
      ),
    [records, workload, selectedMode],
  );

  const byRun = useMemo(
    () =>
      filtered.map((r) => ({
        run: `${runLabel(r)}${r.mode === "exact" ? " (exact)" : ""}`,
        insert:
          insertThroughput(r) != null
            ? round(insertThroughput(r) / 1e6, 3)
            : null,
        query: round(queryThroughput(r), 3),
        geomean: round(finiteNumber(r.geomean_hot_seconds), 4),
        total: round(finiteNumber(r.total_hot_seconds), 3),
        median: round(finiteNumber(r.median_query_ms), 3),
        p99: round(finiteNumber(r.p99_query_ms), 3),
        cpu: round(finiteNumber(r.cpu_seconds), 3),
        memoryBytes: finiteNumber(r.peak_memory_bytes),
        maxError: errorPct(r.max_relative_error),
        medianError: errorPct(r.median_relative_error),
        infinite: r.max_relative_error === "inf",
      })),
    [filtered],
  );

  const unit = useMemo(() => {
    const maxBytes = Math.max(0, ...byRun.map((r) => r.memoryBytes ?? 0));
    return memoryUnit(maxBytes);
  }, [byRun]);

  const memoryData = useMemo(() => {
    const div = memoryDivisor(unit);
    return byRun.map((r) => ({
      ...r,
      memory: r.memoryBytes != null ? +(r.memoryBytes / div).toFixed(3) : null,
    }));
  }, [byRun, unit]);

  const hasMemory = byRun.some((r) => r.memoryBytes != null);
  const hasAccuracy = byRun.some(
    (r) => r.maxError != null || r.medianError != null,
  );
  const infiniteRuns = byRun.filter((r) => r.infinite).map((r) => r.run);
  const show = (metric) =>
    selectedMetric === "all" || selectedMetric === metric;

  return (
    <div style={{ padding: "20px" }}>
      <h1>Visualization</h1>
      <p>Multi-metric comparison across systems and configurations.</p>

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
              setSelectedMode("all");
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

      <div
        style={{
          display: "flex",
          gap: "20px",
          flexWrap: "wrap",
          alignItems: "center",
          marginBottom: "16px",
        }}
      >
        <label>
          Mode:{" "}
          <select
            value={selectedMode}
            onChange={(e) => setSelectedMode(e.target.value)}
          >
            <option value="all">All</option>
            <option value="exact">Exact</option>
            <option value="approximate">Approximate</option>
          </select>
        </label>
        <label>
          Metric:{" "}
          <select
            value={selectedMetric}
            onChange={(e) => setSelectedMetric(e.target.value)}
          >
            <option value="all">All</option>
            <option value="throughput">Throughput</option>
            <option value="time">Query time</option>
            {periodic && <option value="cpu">CPU time</option>}
            <option value="memory">Memory</option>
            <option value="error">Error</option>
          </select>
        </label>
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

      <p style={{ color: "#555", fontSize: "0.9em", marginBottom: "28px" }}>
        {workload.toUpperCase()}
        {benchmark ? ` · ${benchmarkLabel(benchmark)}` : ""}
        {selectedMode !== "all" ? ` · ${selectedMode}` : ""} — {byRun.length}{" "}
        system configuration{byRun.length === 1 ? "" : "s"}
      </p>

      {byRun.length === 0 ? (
        <p style={{ color: "#888" }}>No data for this selection.</p>
      ) : (
        <div style={{ display: "flex", flexDirection: "column", gap: "48px" }}>
          {show("throughput") && (
            <StackedChart
              title="Query throughput"
              data={byRun}
              dataKeys={[{ key: "query", name: "Query", color: "#42b883" }]}
              yLabel="queries/s"
              logScale={logScale}
            />
          )}
          {show("throughput") && periodic && (
            <StackedChart
              title="Insert throughput"
              data={byRun}
              dataKeys={[{ key: "insert", name: "Insert", color: "#4f86c6" }]}
              yLabel="M samples/s"
              logScale={logScale}
            />
          )}
          {show("time") && periodic && (
            <StackedChart
              title="Query latency"
              data={byRun}
              dataKeys={[
                { key: "median", name: "Median", color: "#4f86c6" },
                { key: "p99", name: "p99", color: "#c678dd" },
              ]}
              yLabel="ms"
              lowerIsBetter
              logScale={logScale}
            />
          )}
          {show("time") && !periodic && (
            <StackedChart
              title="Query time"
              data={byRun}
              dataKeys={[
                { key: "geomean", name: "Geomean hot", color: "#4f86c6" },
              ]}
              yLabel="s"
              lowerIsBetter
              logScale={logScale}
            />
          )}
          {show("cpu") && periodic && (
            <StackedChart
              title="CPU time"
              data={byRun}
              dataKeys={[{ key: "cpu", name: "CPU", color: "#56b6c2" }]}
              yLabel="s"
              lowerIsBetter
              logScale={logScale}
            />
          )}
          {show("memory") && hasMemory && (
            <StackedChart
              title="Memory (peak)"
              data={memoryData}
              dataKeys={[{ key: "memory", name: "Peak", color: "#e06c75" }]}
              yLabel={unit}
              lowerIsBetter
              logScale={logScale}
            />
          )}
          {show("error") && hasAccuracy && (
            <StackedChart
              title="Relative error"
              data={byRun}
              dataKeys={[
                { key: "medianError", name: "Median", color: "#e5c07b" },
                { key: "maxError", name: "Max", color: "#d19a66" },
              ]}
              yLabel="% relative error"
              lowerIsBetter
              logScale={logScale}
            />
          )}
          {show("error") && infiniteRuns.length > 0 && (
            <div
              style={{
                padding: "16px 20px",
                background: "#f5f5f5",
                borderRadius: "8px",
                border: "1px solid #e0e0e0",
              }}
            >
              <strong>Infinite error</strong>
              <p
                style={{ margin: "6px 0 0", color: "#666", fontSize: "0.9em" }}
              >
                Max error not drawn for {infiniteRuns.join(", ")}: at least one
                query&apos;s relative error is infinite.
              </p>
            </div>
          )}
        </div>
      )}
    </div>
  );
}

export default Visualization;
