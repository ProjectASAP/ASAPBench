import { useState } from "react";
import {
  CartesianGrid,
  ReferenceLine,
  ResponsiveContainer,
  Scatter,
  ScatterChart,
  Tooltip,
  XAxis,
  YAxis,
} from "recharts";
import { useBenchmarkData } from "../hooks/useBenchmarkData";
import { recordName } from "../utils/catalog";
import { isPending } from "../utils/querySets";
import { compareRecords, queryTimeBasis } from "../utils/compare";
import { fmtError, fmtRatio, fmtSpeed, finiteNumber } from "../utils/metrics";

const COLORS = [
  "#1f77b4",
  "#ff7f0e",
  "#2ca02c",
  "#d62728",
  "#9467bd",
  "#8c564b",
  "#e377c2",
  "#17becf",
];

const ERRORS = { median: "Median error", max: "Max error" };

function pointsOf(set, catalog, which) {
  const points = [];
  const skipped = [];
  for (const p of set.approximate) {
    const name = recordName(catalog, { ...p, workload: set.workload });
    const reference = set.participants.find((o) => o.key === p.reference);
    if (!p.record || !reference?.record) {
      skipped.push([name, "no results of it or of what it is compared with"]);
      continue;
    }
    if (isPending(p, "time") || isPending(reference, "time")) {
      skipped.push([name, "time awaiting rerun"]);
      continue;
    }
    if (isPending(p, "accuracy")) {
      skipped.push([name, "accuracy awaiting rerun"]);
      continue;
    }
    const c = compareRecords(reference.record, p.record, set.queries.length);
    const ratio = c.timeRatio ?? c.latencyRatio;
    const error = c.toError[which];
    if (ratio == null) {
      skipped.push([name, "no time on the queries both answered"]);
      continue;
    }
    if (error === "inf") {
      skipped.push([name, `infinite ${which} error`]);
      continue;
    }
    if (finiteNumber(error) == null) {
      skipped.push([name, "no error recorded"]);
      continue;
    }
    points.push({
      name,
      reference: recordName(catalog, { ...reference, workload: set.workload }),
      x: ratio,
      y: error * 100,
      common: c.common,
      total: c.total,
      perQuery: c.timeRatio != null,
    });
  }
  return { points, skipped };
}

function logTicks(points) {
  const xs = points.map((p) => p.x);
  const low = Math.floor(Math.log10(Math.min(...xs, 1) / 1.5));
  const high = Math.ceil(Math.log10(Math.max(...xs, 1) * 1.5));
  const ticks = [];
  for (let e = low; e <= high; e++) ticks.push(10 ** e);
  return ticks;
}

function ErrorVsTime({ set }) {
  const { catalog } = useBenchmarkData();
  const [which, setWhich] = useState("median");
  const { points, skipped } = pointsOf(set, catalog, which);

  return (
    <>
      <p className="section-note">
        One point per approximate participant: across, its query time over the
        time of what it is compared with (below 1 is faster;{" "}
        {queryTimeBasis(set.benchmark) ?? "query time"}, geometric mean of the
        per-query ratios); up, its error against the truth on the same queries.
      </p>
      <div className="table-controls">
        {Object.entries(ERRORS).map(([key, label]) => (
          <label key={key}>
            <input
              type="radio"
              name={`error-${set.key}`}
              checked={which === key}
              onChange={() => setWhich(key)}
            />{" "}
            {label}
          </label>
        ))}
      </div>
      {points.length > 0 ? (
        <div className="chart-box">
          <ResponsiveContainer width="100%" height="100%">
            <ScatterChart margin={{ top: 20, right: 30, bottom: 30, left: 20 }}>
              <CartesianGrid />
              <XAxis
                type="number"
                dataKey="x"
                scale="log"
                domain={[
                  (min) => Math.min(min, 1) / 1.5,
                  (max) => Math.max(max, 1) * 1.5,
                ]}
                ticks={logTicks(points)}
                allowDataOverflow
                tickFormatter={(v) => `${v}×`}
                label={{
                  value: "Query time over what it is compared with",
                  position: "insideBottom",
                  offset: -15,
                }}
              />
              <YAxis
                type="number"
                dataKey="y"
                domain={[0, "auto"]}
                tickFormatter={(v) => `${v}%`}
                label={{
                  value: `${ERRORS[which]} (%)`,
                  angle: -90,
                  position: "insideLeft",
                }}
              />
              <ReferenceLine x={1} stroke="#999" strokeDasharray="4 4" />
              <Tooltip
                isAnimationActive={false}
                content={({ active, payload }) => {
                  if (!active || !payload?.length) return null;
                  const point = payload[0].payload;
                  return (
                    <div className="chart-tip">
                      <strong>{point.name}</strong>
                      <div>compared with {point.reference}</div>
                      <div>
                        {fmtSpeed(point.x)} ({fmtRatio(point.x)})
                        {!point.perQuery && ", whole-run median latencies"}
                      </div>
                      <div>
                        {ERRORS[which]}: {fmtError(point.y / 100)}
                      </div>
                      <div>
                        {point.common} of {point.total} queries both answered
                      </div>
                    </div>
                  );
                }}
              />
              {points.map((point, i) => (
                <Scatter
                  key={point.name}
                  name={point.name}
                  data={[point]}
                  fill={COLORS[i % COLORS.length]}
                />
              ))}
            </ScatterChart>
          </ResponsiveContainer>
        </div>
      ) : (
        <p className="section-note">Nothing to plot yet.</p>
      )}
      {points.length > 0 && (
        <ul className="chart-legend">
          {points.map((point, i) => (
            <li key={point.name}>
              <span
                className="chart-swatch"
                style={{ background: COLORS[i % COLORS.length] }}
              />
              {point.name}: {fmtSpeed(point.x)}, {ERRORS[which].toLowerCase()}{" "}
              {fmtError(point.y / 100)}
            </li>
          ))}
        </ul>
      )}
      {skipped.length > 0 && (
        <p className="cell-sub">
          Not plotted:{" "}
          {skipped.map(([name, why]) => `${name} (${why})`).join("; ")}.
        </p>
      )}
    </>
  );
}

export default ErrorVsTime;
