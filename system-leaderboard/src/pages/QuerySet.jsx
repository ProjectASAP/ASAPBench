import { useMemo, useState } from "react";
import { Link, useParams } from "react-router-dom";
import { useBenchmarkData } from "../hooks/useBenchmarkData";
import ModeBadge from "../components/ModeBadge";
import { SourceTag } from "../components/RecordName";
import { descriptionOf, nameOf } from "../utils/catalog";
import { findQuerySet, isPending, querySetsOf } from "../utils/querySets";
import {
  compareRecords,
  exactComparison,
  queryCpu,
  queryTime,
  queryTimeBasis,
} from "../utils/compare";
import {
  fmtCount,
  fmtCpu,
  fmtError,
  fmtMemory,
  fmtMs,
  fmtRate,
  fmtRatio,
  fmtSeconds,
  fmtSpeed,
  finiteNumber,
} from "../utils/metrics";
import {
  Measured,
  ParticipantName,
  Pending,
  Sub,
} from "../components/QuerySetCells";
import PairComparison from "../components/PairComparison";
import ErrorVsTime from "../components/ErrorVsTime";
import "./ResultTable.css";
import "./QuerySet.css";

function notAnswered(record, total) {
  const counts = {};
  const notRun = total - (record?.queries ?? []).length;
  if (record && notRun > 0) counts["not run"] = notRun;
  for (const q of record?.queries ?? []) {
    if (q.status === "ok") continue;
    const kind = q.status.startsWith("failed") ? "failed" : q.status;
    counts[kind] = (counts[kind] ?? 0) + 1;
  }
  return Object.entries(counts)
    .map(([kind, n]) => `${n} ${kind}`)
    .join(", ");
}

function Participants({ set }) {
  return (
    <table className="results-table">
      <thead>
        <tr>
          <th>Participant</th>
          <th>Mode</th>
          <th>Compared with</th>
          <th>Answered</th>
          <th>Not answered</th>
          <th>Pending</th>
          <th>Details</th>
        </tr>
      </thead>
      <tbody>
        {set.participants.map((p) => {
          const reference = set.participants.find((o) => o.key === p.reference);
          return (
            <tr key={p.key}>
              <td className="name-cell">
                <ParticipantName participant={p} workload={set.workload} />
                {p.record && <SourceTag item={p.record} />}
              </td>
              <td>
                <ModeBadge mode={p.mode} />
              </td>
              <td className="name-cell">
                {p.mode === "exact" ? (
                  "—"
                ) : reference ? (
                  <ParticipantName
                    participant={reference}
                    workload={set.workload}
                  />
                ) : (
                  (p.reference ?? "—")
                )}
              </td>
              <td>
                {p.record
                  ? fmtCount(p.record.answered_count, set.queries.length)
                  : "no results loaded"}
              </td>
              <td>{notAnswered(p.record, set.queries.length) || "—"}</td>
              <td>{p.pending.length ? p.pending.join(", ") : "—"}</td>
              <td>
                {p.record ? (
                  <Link to={`/results/${p.index}`}>Details</Link>
                ) : (
                  "—"
                )}
              </td>
            </tr>
          );
        })}
      </tbody>
    </table>
  );
}

function ExactTable({ set }) {
  const { common, rows } = exactComparison(set.benchmark, set.exact);
  const oneShot = set.benchmark === "one-shot";
  return (
    <>
      <p className="section-note">
        {common.length} of {set.queries.length} queries are answered by every
        exact participant; time, CPU and error below are over those queries only
        ({queryTimeBasis(set.benchmark) ?? "query time"}, geometric mean).
      </p>
      <table className="results-table">
        <thead>
          <tr>
            <th>Exact participant</th>
            <th>Answered</th>
            <th>Query time</th>
            <th>Relative to fastest</th>
            {oneShot && <th>First run</th>}
            <th>Error against truth</th>
            <th>Peak memory</th>
            {oneShot ? (
              <>
                <th>CPU per query</th>
                <th>Load time</th>
                <th>Data size</th>
              </>
            ) : (
              <>
                <th>Median / p99 latency</th>
                <th>Query CPU</th>
                <th>Ingest CPU</th>
                <th>Disk</th>
                <th>Insert rate</th>
              </>
            )}
          </tr>
        </thead>
        <tbody>
          {rows.map(
            ({
              participant: p,
              answered,
              time,
              relative,
              firstRun,
              cpu,
              error,
            }) => {
              const r = p.record;
              const timePending = isPending(p, "time");
              return (
                <tr key={p.key}>
                  <td className="name-cell">
                    <ParticipantName participant={p} workload={set.workload} />
                    <SourceTag item={r} />
                  </td>
                  <td>{fmtCount(answered, set.queries.length)}</td>
                  <td>
                    <Measured pending={timePending}>
                      {fmtSeconds(time)}
                    </Measured>
                  </td>
                  <td>
                    <Measured pending={timePending}>
                      {fmtRatio(relative)}
                    </Measured>
                  </td>
                  {oneShot && (
                    <td>
                      <Measured pending={timePending}>
                        {fmtSeconds(firstRun)}
                      </Measured>
                    </td>
                  )}
                  <td>
                    <Measured pending={isPending(p, "accuracy")}>
                      {fmtError(error.median)}
                      <Sub>max {fmtError(error.max)}</Sub>
                    </Measured>
                  </td>
                  <td>
                    <Measured pending={isPending(p, "memory")}>
                      {fmtMemory(r.peak_memory_bytes)}
                      {r.instances > 1 && (
                        <Sub>
                          {r.instances} instances; largest{" "}
                          {fmtMemory(r.largest_instance_peak_memory_bytes)}
                        </Sub>
                      )}
                    </Measured>
                  </td>
                  {oneShot ? (
                    <>
                      <td>
                        <Measured pending={isPending(p, "cpu")}>
                          {fmtSeconds(cpu)}
                        </Measured>
                      </td>
                      <td>{fmtSeconds(finiteNumber(r.load_seconds))}</td>
                      <td>{fmtMemory(r.data_size_bytes)}</td>
                    </>
                  ) : (
                    <>
                      <td>
                        <Measured pending={timePending}>
                          {fmtMs(r.median_query_ms)}
                          <Sub>p99 {fmtMs(r.p99_query_ms)}</Sub>
                        </Measured>
                      </td>
                      <td>
                        <Measured pending={isPending(p, "cpu")}>
                          {fmtCpu(r.query_cpu_seconds)}
                        </Measured>
                      </td>
                      <td>
                        <Measured pending={isPending(p, "cpu")}>
                          {fmtCpu(r.ingest_cpu_seconds)}
                        </Measured>
                      </td>
                      <td>{fmtMemory(r.disk_bytes)}</td>
                      <td>
                        {fmtRate(finiteNumber(r.ingest_samples_per_second))}
                      </td>
                    </>
                  )}
                </tr>
              );
            },
          )}
        </tbody>
      </table>
    </>
  );
}

function Ratio({ pending, value, from, to, format }) {
  if (pending) return <Pending />;
  return (
    <>
      {fmtRatio(value)}
      {(from != null || to != null) && (
        <Sub>
          {format(to)} vs {format(from)}
        </Sub>
      )}
    </>
  );
}

function ApproximateTable({ set }) {
  const periodic = set.benchmark === "periodic";
  return (
    <>
      <p className="section-note">
        Each approximate participant against the participant it is compared
        with, over the queries both answered. Time is the geometric mean of the
        per-query ratios ({queryTimeBasis(set.benchmark) ?? "query time"});
        {set.benchmark === "one-shot"
          ? " CPU is the same per query, where both recorded it; memory is the ratio of the largest query's peak."
          : " memory and CPU are ratios of the whole runs."}
      </p>
      <table className="results-table">
        <thead>
          <tr>
            <th>Approximate participant</th>
            <th>Compared with</th>
            <th>Both answered</th>
            <th>Query time</th>
            <th>Error against truth</th>
            <th>Peak memory</th>
            {!periodic && <th>CPU</th>}
            {periodic && (
              <>
                <th>Query CPU</th>
                <th>Ingest CPU</th>
                <th>Decision agreement</th>
              </>
            )}
          </tr>
        </thead>
        <tbody>
          {set.approximate.map((p) => {
            const reference = set.participants.find(
              (o) => o.key === p.reference,
            );
            if (!p.record || !reference?.record) {
              return (
                <tr key={p.key}>
                  <td className="name-cell">
                    <ParticipantName participant={p} workload={set.workload} />
                  </td>
                  <td colSpan={periodic ? 8 : 6}>
                    {!p.record
                      ? "no results loaded"
                      : `no results of ${p.reference ?? "a reference"} loaded`}
                  </td>
                </tr>
              );
            }
            const c = compareRecords(
              reference.record,
              p.record,
              set.queries.length,
            );
            const either = (m) => isPending(p, m) || isPending(reference, m);
            const perQuery = c.timeRatio != null;
            const timeRatio = perQuery ? c.timeRatio : c.latencyRatio;
            return (
              <tr key={p.key}>
                <td className="name-cell">
                  <ParticipantName participant={p} workload={set.workload} />
                  <SourceTag item={p.record} />
                </td>
                <td className="name-cell">
                  <ParticipantName
                    participant={reference}
                    workload={set.workload}
                  />
                </td>
                <td>
                  {fmtCount(c.common, c.total)}
                  <Sub>
                    answered here {c.toAnswered}, there {c.fromAnswered}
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
                  <Measured pending={isPending(p, "accuracy")}>
                    {fmtError(c.toError.median)}
                    <Sub>max {fmtError(c.toError.max)}</Sub>
                  </Measured>
                </td>
                <td>
                  <Ratio
                    pending={either("memory")}
                    value={c.memoryRatio}
                    from={reference.record.peak_memory_bytes}
                    to={p.record.peak_memory_bytes}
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
                      <Ratio
                        pending={either("cpu")}
                        value={c.queryCpuRatio}
                        from={reference.record.query_cpu_seconds}
                        to={p.record.query_cpu_seconds}
                        format={fmtCpu}
                      />
                    </td>
                    <td>
                      <Ratio
                        pending={either("cpu")}
                        value={c.ingestCpuRatio}
                        from={reference.record.ingest_cpu_seconds}
                        to={p.record.ingest_cpu_seconds}
                        format={fmtCpu}
                      />
                    </td>
                    <td className="rules-cell">
                      <Measured pending={isPending(p, "decision")}>
                        {c.agreement
                          ? Object.entries(c.agreement).map(([rule, value]) => (
                              <div key={rule}>
                                {rule}:{" "}
                                {value != null
                                  ? `${(value * 100).toFixed(1)}%`
                                  : "—"}
                              </div>
                            ))
                          : "—"}
                      </Measured>
                    </td>
                  </>
                )}
              </tr>
            );
          })}
        </tbody>
      </table>
    </>
  );
}

const VIEWS = {
  status: "Status",
  time: "Query time",
  cpu: "CPU",
  error: "Error against truth",
};

function cellFor(view, set, participant, q) {
  if (!q) return { text: "not run", className: "cell-none" };
  if (q.status !== "ok") {
    const short = q.status.startsWith("failed") ? "failed" : q.status;
    return { text: short, title: q.reason ?? q.status, className: "cell-bad" };
  }
  if (view === "status") return { text: "ok", title: q.plan ?? undefined };
  if (view === "time") {
    if (isPending(participant, "time")) return { pending: true };
    return { text: fmtSeconds(queryTime(set.benchmark, q)) };
  }
  if (view === "cpu") {
    if (isPending(participant, "cpu")) return { pending: true };
    return { text: fmtSeconds(queryCpu(set.benchmark, q)) };
  }
  if (isPending(participant, "accuracy")) return { pending: true };
  const differs =
    (q.missing_groups ?? 0) +
    (q.extra_groups ?? 0) +
    (q.differing_text_cells ?? 0);
  return {
    text: fmtError(q.max_relative_error),
    title: differs
      ? `${q.missing_groups ?? 0} missing groups, ${q.extra_groups ?? 0} extra groups, ${q.differing_text_cells ?? 0} differing text cells`
      : q.truth_stable === false
        ? "the truth's own runs disagree: no accuracy"
        : undefined,
  };
}

function PerQuery({ set }) {
  const [view, setView] = useState("status");
  const byParticipant = useMemo(
    () =>
      set.participants.map((p) => [
        p,
        new Map((p.record?.queries ?? []).map((q) => [q.query, q])),
      ]),
    [set],
  );
  return (
    <>
      <div className="table-controls">
        {Object.entries(VIEWS)
          .filter(([key]) => key !== "cpu" || set.benchmark === "one-shot")
          .map(([key, label]) => (
            <label key={key}>
              <input
                type="radio"
                name="per-query-view"
                checked={view === key}
                onChange={() => setView(key)}
              />{" "}
              {label}
            </label>
          ))}
      </div>
      <div className="wide-table">
        <table className="results-table compact">
          <thead>
            <tr>
              <th>Query</th>
              {byParticipant.map(([p]) => (
                <th key={p.key} className="name-cell">
                  <ParticipantName
                    participant={p}
                    workload={set.workload}
                    showId={false}
                  />
                  <div>
                    <ModeBadge mode={p.mode} />
                  </div>
                </th>
              ))}
            </tr>
          </thead>
          <tbody>
            {set.queries.map((query) => (
              <tr key={query}>
                <td
                  className="query-cell"
                  title={set.texts[query] ?? undefined}
                >
                  <strong>{query}</strong>
                  {set.texts[query] && (
                    <div className="query-text">{set.texts[query]}</div>
                  )}
                </td>
                {byParticipant.map(([p, queries]) => {
                  const cell = cellFor(view, set, p, queries.get(query));
                  return (
                    <td
                      key={p.key}
                      title={cell.title}
                      className={cell.className}
                    >
                      {cell.pending ? <Pending /> : cell.text}
                    </td>
                  );
                })}
              </tr>
            ))}
          </tbody>
        </table>
      </div>
    </>
  );
}

function QuerySet() {
  const { benchmark, workload } = useParams();
  const { records, catalog } = useBenchmarkData();
  const set = useMemo(
    () => findQuerySet(querySetsOf(records, catalog), benchmark, workload),
    [records, catalog, benchmark, workload],
  );

  if (!set) {
    return (
      <div className="page">
        <p>
          No query set {benchmark}/{workload} in the loaded results.{" "}
          <Link to="/">All query sets</Link>
        </p>
      </div>
    );
  }

  const pendingParticipants = set.participants.filter((p) => p.pending.length);
  const truth = set.participants.find((p) => p.key === set.truth);

  return (
    <div className="page">
      <Link to="/">← All query sets</Link>
      <h1>{nameOf(catalog, "workload", { workload })}</h1>
      <p className="kind">{nameOf(catalog, "benchmark", { benchmark })}</p>
      {descriptionOf(catalog, "workload", { workload }) && (
        <p>{descriptionOf(catalog, "workload", { workload })}</p>
      )}
      <dl className="facts">
        <dt>Queries</dt>
        <dd>{set.queries.length}</dd>
        <dt>Truth</dt>
        <dd>
          {truth ? (
            <ParticipantName
              participant={truth}
              workload={workload}
              showId={false}
            />
          ) : (
            (set.truthDescription ?? set.truth ?? "not declared")
          )}
          {truth && set.truthDescription && (
            <span className="cell-sub"> — {set.truthDescription}</span>
          )}
        </dd>
        <dt>Participants</dt>
        <dd>
          {set.exact.length} exact, {set.approximate.length} approximate
        </dd>
      </dl>

      {pendingParticipants.length > 0 && (
        <div className="pending-banner">
          <strong>Measurements awaiting a rerun are not shown.</strong>{" "}
          {set.pendingReason}
          <ul>
            {pendingParticipants.map((p) => (
              <li key={p.key}>
                <ParticipantName
                  participant={p}
                  workload={workload}
                  showId={false}
                />
                : {p.pending.join(", ")}
              </li>
            ))}
          </ul>
        </div>
      )}

      <h2>Participants</h2>
      <Participants set={set} />

      {set.exact.length > 0 && (
        <>
          <h2>Exact participants, on the queries all of them answered</h2>
          <ExactTable set={set} />
        </>
      )}

      {set.approximate.length > 0 && (
        <>
          <h2>
            Approximate participants, each against what it is compared with
          </h2>
          <ApproximateTable set={set} />
        </>
      )}

      {set.approximate.length > 0 && (
        <>
          <h2>Error against time, approximate participants</h2>
          <ErrorVsTime key={set.key} set={set} />
        </>
      )}

      <h2>Any two participants</h2>
      <PairComparison key={set.key} set={set} />

      <h2>Per query</h2>
      <PerQuery set={set} />
    </div>
  );
}

export default QuerySet;
