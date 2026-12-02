import { useState } from "react";
import { useBenchmarkData } from "../hooks/useBenchmarkData";
import {
  workloadsOf,
  finiteNumber,
  isInfinite,
  queryLatencySeconds,
  fmtSeconds,
} from "../utils/metrics";

import {
  ScatterChart,
  Scatter,
  CartesianGrid,
  XAxis,
  YAxis,
  Tooltip,
  ResponsiveContainer,
  Legend,
} from "recharts";

import "./AccuracyVsCost.css";

const SYSTEM_COLORS = [
  "#1f77b4",
  "#ff7f0e",
  "#2ca02c",
  "#d62728",
  "#9467bd",
  "#8c564b",
  "#e377c2",
  "#7f7f7f",
  "#bcbd22",
  "#17becf",
];

function AccuracyVsCost() {
  const { records: results } = useBenchmarkData();
  const [selectedMetric, setSelectedMetric] = useState("time");
  const [errorMetric, setErrorMetric] = useState("median");
  const [chosenWorkloads, setSelectedWorkloads] = useState(null);
  const [xAxisScale, setXAxisScale] = useState("log");
  const [message, setMessage] = useState("");

  const workloads = workloadsOf(results);
  const selectedWorkloads =
    chosenWorkloads ?? (workloads.length > 0 ? [workloads[0]] : []);

  const benchmarkOf = (workload) =>
    results.find((r) => r.workload === workload)?.benchmark;

  const selectedBenchmark =
    selectedWorkloads.length > 0 ? benchmarkOf(selectedWorkloads[0]) : null;

  function getCostValue(item, metric) {
    switch (metric) {
      case "memory":
        return finiteNumber(item.peak_memory_bytes);

      case "time":
        return queryLatencySeconds(item);

      case "cpu":
        return finiteNumber(item.cpu_seconds);

      default:
        return null;
    }
  }

  function generateLogTicks(min, max) {
    if (min <= 0 || max <= 0) return [];

    const ticks = [];

    let tick = 2 ** Math.floor(Math.log2(min));

    while (tick <= max) {
      if (tick >= min) {
        ticks.push(tick);
      }

      tick *= 2;
    }

    return ticks;
  }

  function getXAxisLabel(metric) {
    switch (metric) {
      case "memory":
        return "Peak Memory";

      case "time":
        return selectedBenchmark === "periodic"
          ? "Median Query Latency"
          : "Geomean Query Time";

      case "cpu":
        return "CPU Time";

      default:
        return "";
    }
  }

  const yLabel =
    errorMetric === "max"
      ? "Max Relative Error (%)"
      : "Median Relative Error (%)";

  function getErrorValue(item) {
    return errorMetric === "max"
      ? item.max_relative_error
      : item.median_relative_error;
  }

  const allPoints = results
    .filter((item) => selectedWorkloads.includes(item.workload))
    .map((item) => ({
      x: getCostValue(item, selectedMetric),
      error: getErrorValue(item),
      system: item.system,
      configuration: item.configuration,
      mode: item.mode,
      baseline: item.baseline,
      workload: item.workload,
    }));

  const skippedPoints = allPoints
    .map((point) => {
      if (isInfinite(point.error) || point.error === "nan")
        return { ...point, reason: "infinite error" };
      if (point.error == null) return { ...point, reason: "no error value" };
      if (point.x == null)
        return {
          ...point,
          reason: `no ${getXAxisLabel(selectedMetric).toLowerCase()} measured`,
        };
      if (xAxisScale === "log" && point.x <= 0)
        return { ...point, reason: "zero cost on a log scale" };
      return null;
    })
    .filter(Boolean);

  const plottedData = allPoints
    .filter(
      (point) =>
        typeof point.error === "number" &&
        point.x != null &&
        (xAxisScale !== "log" || point.x > 0),
    )
    .map((point) => ({ ...point, y: point.error * 100 }));

  const positiveXValues = plottedData
    .map((item) => item.x)
    .filter((value) => value > 0);

  const logTicks =
    selectedMetric === "memory" &&
    xAxisScale === "log" &&
    positiveXValues.length > 0
      ? generateLogTicks(
          Math.min(...positiveXValues),
          Math.max(...positiveXValues),
        )
      : undefined;

  const systems = [...new Set(results.map((item) => item.system))];
  const systemColor = (system) =>
    SYSTEM_COLORS[systems.indexOf(system) % SYSTEM_COLORS.length];

  const groupedData = {};
  plottedData.forEach((item) => {
    const series = `${item.system} (${item.mode})`;
    if (!groupedData[series]) {
      groupedData[series] = { system: item.system, mode: item.mode, data: [] };
    }

    groupedData[series].data.push(item);
  });

  function toggleWorkload(workload) {
    if (selectedWorkloads.includes(workload)) {
      setSelectedWorkloads(selectedWorkloads.filter((w) => w !== workload));
      return;
    }

    if (selectedWorkloads.length === 0) {
      setSelectedWorkloads([workload]);
      return;
    }

    if (benchmarkOf(workload) === selectedBenchmark) {
      setSelectedWorkloads([...selectedWorkloads, workload]);
    } else {
      setMessage(
        "These workloads come from different benchmarks (one-shot and periodic) and their costs cannot be compared together.",
      );

      setTimeout(() => {
        setMessage("");
      }, 3000);
    }
  }

  function formatMemory(value) {
    if (value >= 1024 ** 3) {
      return `${(value / 1024 ** 3).toFixed(2)} GB`;
    }

    if (value >= 1024 ** 2) {
      return `${(value / 1024 ** 2).toFixed(2)} MB`;
    }

    if (value >= 1024) {
      return `${(value / 1024).toFixed(2)} KB`;
    }

    return `${value} B`;
  }

  const formatX = (value) =>
    selectedMetric === "memory" ? formatMemory(value) : fmtSeconds(value);

  return (
    <div className="accuracy-container">
      <h1>Accuracy vs Cost Tradeoff</h1>

      <p className="page-description">
        Compare the tradeoff between system accuracy and different cost metrics.
        Diamonds are exact systems, the reference; circles are approximate
        systems, each compared with the exact system named in its tooltip.
      </p>

      <hr />

      <div className="control-panel">
        <label>
          <strong>Cost Metric:</strong>
        </label>

        <select
          className="metric-select"
          value={selectedMetric}
          onChange={(e) => setSelectedMetric(e.target.value)}
        >
          <option value="time">Query Time</option>
          <option value="memory">Memory</option>
          <option value="cpu">CPU Time</option>
        </select>

        <label>
          <strong>X-Axis Scale:</strong>
        </label>

        <select
          className="metric-select"
          value={xAxisScale}
          onChange={(e) => setXAxisScale(e.target.value)}
        >
          <option value="linear">Linear</option>
          <option value="log">Logarithmic</option>
        </select>

        <label>
          <strong>Error:</strong>
        </label>

        <select
          className="metric-select"
          value={errorMetric}
          onChange={(e) => setErrorMetric(e.target.value)}
        >
          <option value="median">Median</option>
          <option value="max">Max</option>
        </select>
      </div>

      <div className="workload-filter">
        <strong>Workloads:</strong>

        {workloads.map((workload) => (
          <label key={workload} className="checkbox-label">
            <input
              type="checkbox"
              checked={selectedWorkloads.includes(workload)}
              onChange={() => toggleWorkload(workload)}
            />
            {workload}
          </label>
        ))}
      </div>

      {message && <div className="warning-message">{message}</div>}
      <hr style={{ marginTop: "20px" }} />

      <div className="chart-container">
        <ResponsiveContainer width="100%" height="100%">
          <ScatterChart
            margin={{
              top: 20,
              right: 20,
              bottom: 20,
              left: 20,
            }}
          >
            <CartesianGrid />

            <XAxis
              type="number"
              dataKey="x"
              scale={xAxisScale}
              name={getXAxisLabel(selectedMetric)}
              domain={
                xAxisScale === "log"
                  ? [(min) => min / 1.5, (max) => max * 1.5]
                  : ["auto", "auto"]
              }
              ticks={xAxisScale === "log" ? logTicks : undefined}
              allowDataOverflow={xAxisScale === "log"}
              label={{
                value: getXAxisLabel(selectedMetric),
                position: "insideBottom",
                offset: -10,
              }}
              tickFormatter={formatX}
            />

            <YAxis
              type="number"
              dataKey="y"
              name={yLabel}
              domain={["auto", "auto"]}
              label={{
                value: yLabel,
                angle: -90,
                position: "insideLeft",
              }}
            />

            <Tooltip
              isAnimationActive={false}
              content={({ active, payload }) => {
                if (!active || !payload || payload.length === 0) return null;

                const point = payload[0].payload;

                return (
                  <div
                    style={{
                      background: "white",
                      border: "1px solid #ccc",
                      padding: "10px",
                      borderRadius: "6px",
                    }}
                  >
                    <strong>{point.system}</strong>

                    <br />

                    {point.configuration}

                    <br />

                    {point.workload}

                    <br />

                    {point.mode === "exact"
                      ? "Exact (reference)"
                      : `Approximate, compared with ${point.baseline ?? "—"}`}

                    <hr />

                    <div>
                      <strong>{getXAxisLabel(selectedMetric)}:</strong>{" "}
                      {formatX(point.x)}
                    </div>

                    <div>
                      <strong>{yLabel}:</strong> {point.y.toFixed(4)}
                    </div>
                  </div>
                );
              }}
            />

            <Legend verticalAlign="top" align="center" height={36} />

            {Object.entries(groupedData).map(([series, group]) => (
              <Scatter
                key={series}
                name={series}
                data={group.data}
                fill={systemColor(group.system)}
                shape={group.mode === "exact" ? "diamond" : "circle"}
                legendType={group.mode === "exact" ? "diamond" : "circle"}
              />
            ))}
          </ScatterChart>
        </ResponsiveContainer>
      </div>

      {skippedPoints.length > 0 && (
        <details className="skipped-points">
          <summary>
            Skipped data points ({skippedPoints.length}) — infinite errors and
            missing costs are not plotted
          </summary>

          <div className="skipped-points-content">
            {skippedPoints.map((point, index) => (
              <div
                key={`${point.workload}-${point.system}-${point.configuration}-${index}`}
              >
                <strong>{point.system}</strong>
                {" — "}
                {point.configuration}
                {" — "}
                {point.workload}
                {" — "}
                {point.reason}
              </div>
            ))}
          </div>
        </details>
      )}

      <hr />

      <div className="summary-section">
        <h3>Dataset Summary</h3>

        <p>Total Records Loaded: {results.length}</p>

        <p>Points Plotted: {plottedData.length}</p>

        <p>Skipped Points: {skippedPoints.length}</p>

        <p>Current Cost Metric: {getXAxisLabel(selectedMetric)}</p>

        <p>
          Selected Workloads:{" "}
          {selectedWorkloads.length === 0
            ? "None"
            : selectedWorkloads.join(", ")}
        </p>
      </div>
    </div>
  );
}

export default AccuracyVsCost;
