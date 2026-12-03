import { useState } from "react";
import { isPending } from "../utils/querySets";
import {
  answered,
  compareRecords,
  queryTime,
  queryTimeBasis,
} from "../utils/compare";
import {
  fmtCount,
  fmtCpu,
  fmtError,
  fmtMemory,
  fmtRatio,
  fmtSeconds,
  fmtSpeed,
} from "../utils/metrics";
import { useBenchmarkData } from "../hooks/useBenchmarkData";
import { nameOf } from "../utils/catalog";
import { Measured, ParticipantName, Pending, Sub } from "./QuerySetCells";

function defaults(choices) {
  const to = choices.find((p) => p.mode !== "exact") ?? choices[1];
  const from =
    choices.find((p) => p.key === to?.reference) ??
    choices.find((p) => p !== to);
  return [from?.key ?? "", to?.key ?? ""];
}

function Picker({ label, value, onChange, choices, workload }) {
  const { catalog } = useBenchmarkData();
  return (
    <label>
      {label}{" "}
      <select value={value} onChange={(e) => onChange(e.target.value)}>
        {choices.map((p) => {
          const item = { ...p, workload };
          return (
            <option key={p.key} value={p.key}>
              {nameOf(catalog, "system", item)} ·{" "}
              {nameOf(catalog, "configuration", item)} (
              {p.mode === "exact" ? "exact" : "approximate"})
            </option>
          );
        })}
      </select>
    </label>
  );
}

function RatioCell({ pending, ratio, from, to, format }) {
  if (pending) return <Pending />;
  return (
    <>
      {fmtRatio(ratio)}
      {(from != null || to != null) && (
        <Sub>
          {format(to)} vs {format(from)}
        </Sub>
      )}
    </>
  );
}

function PairComparison({ set }) {
  const choices = set.participants.filter((p) => p.record);
  const [initialFrom, initialTo] = defaults(choices);
  const [fromKey, setFromKey] = useState(initialFrom);
  const [toKey, setToKey] = useState(initialTo);
  const from = choices.find((p) => p.key === fromKey);
  const to = choices.find((p) => p.key === toKey);

  if (choices.length < 2) {
    return <p className="section-note">Fewer than two participants loaded.</p>;
  }

  const controls = (
    <div className="table-controls">
      <Picker
        label="From"
        value={fromKey}
        onChange={setFromKey}
        choices={choices}
        workload={set.workload}
      />
      <Picker
        label="To"
        value={toKey}
        onChange={setToKey}
        choices={choices}
        workload={set.workload}
      />
      <button
        type="button"
        onClick={() => {
          setFromKey(toKey);
          setToKey(fromKey);
        }}
      >
        Swap
      </button>
    </div>
  );

  if (!from || !to || from === to) {
    return (
      <>
        {controls}
        <p className="section-note">Pick two different participants.</p>
      </>
    );
  }

  const c = compareRecords(from.record, to.record, set.queries.length);
  const either = (m) => isPending(from, m) || isPending(to, m);
  const periodic = set.benchmark === "periodic";
  const perQuery = c.timeRatio != null;
  const timeRatio = perQuery ? c.timeRatio : c.latencyRatio;
  const fromAnswered = answered(from.record);
  const toAnswered = answered(to.record);
  const common = set.queries.filter(
    (q) => fromAnswered.has(q) && toAnswered.has(q),
  );
  const ownReference = to.reference === from.key;

  return (
    <>
      {controls}
      <p className="section-note">
        What changes when the queries move from the first to the second, over
        the queries both answered. Time is the geometric mean of the per-query
        ratios ({queryTimeBasis(set.benchmark) ?? "query time"}); memory and CPU
        are ratios of the whole runs. A ratio is the second over the first.
      </p>
      <table className="results-table">
        <thead>
          <tr>
            <th>Both answered</th>
            <th>Query time</th>
            <th>Peak memory</th>
            {!periodic && <th>CPU</th>}
            {periodic && (
              <>
                <th>Query CPU</th>
                <th>Ingest CPU</th>
              </>
            )}
            <th>Error against truth, first</th>
            <th>Error against truth, second</th>
            {periodic && ownReference && <th>Decision agreement</th>}
          </tr>
        </thead>
        <tbody>
          <tr>
            <td>
              {fmtCount(c.common, c.total)}
              <Sub>
                first answered {c.fromAnswered}, second {c.toAnswered}
              </Sub>
            </td>
            <td>
              <Measured pending={either("time")}>
                {fmtSpeed(timeRatio)}
                <Sub>
                  {perQuery
                    ? `over ${c.timed} queries`
                    : timeRatio != null
                      ? "whole-run median latencies; no per-query times recorded"
                      : "no time recorded"}
                </Sub>
              </Measured>
            </td>
            <td>
              <RatioCell
                pending={either("memory")}
                ratio={c.memoryRatio}
                from={from.record.peak_memory_bytes}
                to={to.record.peak_memory_bytes}
                format={fmtMemory}
              />
            </td>
            {!periodic && (
              <td>
                <Measured pending={either("cpu")}>
                  {fmtRatio(c.perQueryCpuRatio)}
                  {c.cpuTimed > 0 && <Sub>over {c.cpuTimed} queries</Sub>}
                </Measured>
              </td>
            )}
            {periodic && (
              <>
                <td>
                  <RatioCell
                    pending={either("cpu")}
                    ratio={c.queryCpuRatio}
                    from={from.record.query_cpu_seconds}
                    to={to.record.query_cpu_seconds}
                    format={fmtCpu}
                  />
                </td>
                <td>
                  <RatioCell
                    pending={either("cpu")}
                    ratio={c.ingestCpuRatio}
                    from={from.record.ingest_cpu_seconds}
                    to={to.record.ingest_cpu_seconds}
                    format={fmtCpu}
                  />
                </td>
              </>
            )}
            <td>
              <Measured pending={isPending(from, "accuracy")}>
                {fmtError(c.fromError.median)}
                <Sub>max {fmtError(c.fromError.max)}</Sub>
              </Measured>
            </td>
            <td>
              <Measured pending={isPending(to, "accuracy")}>
                {fmtError(c.toError.median)}
                <Sub>max {fmtError(c.toError.max)}</Sub>
              </Measured>
            </td>
            {periodic && ownReference && (
              <td className="rules-cell">
                <Measured pending={isPending(to, "decision")}>
                  {c.agreement
                    ? Object.entries(c.agreement).map(([rule, value]) => (
                        <div key={rule}>
                          {rule}:{" "}
                          {value != null ? `${(value * 100).toFixed(1)}%` : "—"}
                        </div>
                      ))
                    : "—"}
                </Measured>
              </td>
            )}
          </tr>
        </tbody>
      </table>

      <details className="pair-queries">
        <summary>The {common.length} queries both answered</summary>
        <table className="results-table compact">
          <thead>
            <tr>
              <th>Query</th>
              <th>
                Time,{" "}
                <ParticipantName
                  participant={from}
                  workload={set.workload}
                  showId={false}
                />
              </th>
              <th>
                Time,{" "}
                <ParticipantName
                  participant={to}
                  workload={set.workload}
                  showId={false}
                />
              </th>
              <th>Second / first</th>
              <th>Error, first</th>
              <th>Error, second</th>
            </tr>
          </thead>
          <tbody>
            {common.map((query) => {
              const a = fromAnswered.get(query);
              const b = toAnswered.get(query);
              const ta = queryTime(set.benchmark, a);
              const tb = queryTime(set.benchmark, b);
              return (
                <tr key={query}>
                  <td
                    className="query-cell"
                    title={set.texts[query] ?? undefined}
                  >
                    <strong>{query}</strong>
                  </td>
                  <td>
                    <Measured pending={isPending(from, "time")}>
                      {fmtSeconds(ta)}
                    </Measured>
                  </td>
                  <td>
                    <Measured pending={isPending(to, "time")}>
                      {fmtSeconds(tb)}
                    </Measured>
                  </td>
                  <td>
                    <Measured pending={either("time")}>
                      {ta && tb ? fmtRatio(tb / ta) : "—"}
                    </Measured>
                  </td>
                  <td>
                    <Measured pending={isPending(from, "accuracy")}>
                      {fmtError(a.max_relative_error)}
                    </Measured>
                  </td>
                  <td>
                    <Measured pending={isPending(to, "accuracy")}>
                      {fmtError(b.max_relative_error)}
                    </Measured>
                  </td>
                </tr>
              );
            })}
          </tbody>
        </table>
      </details>
    </>
  );
}

export default PairComparison;
