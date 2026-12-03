import { Link, useParams } from "react-router-dom";
import { useBenchmarkData } from "../hooks/useBenchmarkData";
import ModeBadge from "../components/ModeBadge";
import BaselineLink from "../components/BaselineLink";
import { SourceTag } from "../components/RecordName";
import { descriptionOf, nameOf } from "../utils/catalog";
import {
  benchmarkLabel,
  insertThroughput,
  answeredPerHotSecond,
  inverseMedianLatency,
  instancesNote,
  fmtMemory,
  fmtRate,
  fmtSeconds,
  fmtError,
  fmtSpeedup,
  accuracyRows,
} from "../utils/metrics";
import "./ResultDetails.css";
import "./ResultTable.css";

function fmtNum(v, digits = 4) {
  if (v == null) return "—";
  if (Number.isInteger(v)) return v.toLocaleString();
  return v.toLocaleString(undefined, { maximumFractionDigits: digits });
}

function fmtMs(v) {
  if (v == null) return "—";
  return `${v.toFixed(2)} ms`;
}

function fmtOptions(options) {
  const entries = Object.entries(options ?? {});
  if (entries.length === 0) return "—";
  return entries
    .map(([k, v]) => `${k}=${typeof v === "object" ? JSON.stringify(v) : v}`)
    .join(", ");
}

function Stat({ label, value, sub }) {
  return (
    <div className="stat">
      <div className="stat-label">{label}</div>
      <div className="stat-value" style={{ overflowWrap: "anywhere" }}>
        {value}
      </div>
      {sub && <div className="stat-sub">{sub}</div>}
    </div>
  );
}

function Card({ title, children }) {
  return (
    <section className="detail-card">
      <h2>{title}</h2>
      <div className="stat-grid">{children}</div>
    </section>
  );
}

const textCell = {
  textAlign: "left",
  fontFamily: "monospace",
  fontSize: "0.8em",
  overflowWrap: "anywhere",
};

function OneShotQueries({ queries }) {
  return (
    <table className="results-table">
      <thead>
        <tr>
          <th>Query</th>
          <th>SQL</th>
          <th>Status</th>
          <th>Hot min</th>
          <th>Speedup</th>
          <th>Max Error (%)</th>
          <th>Missing / extra groups</th>
        </tr>
      </thead>
      <tbody>
        {queries.map((q) => (
          <tr key={q.query}>
            <td>{q.query}</td>
            <td style={textCell}>{q.text ?? "-"}</td>
            <td>{q.status}</td>
            <td>{fmtSeconds(q.hot_min_seconds)}</td>
            <td>{fmtSpeedup(q.speedup_over_baseline)}</td>
            <td>
              {fmtError(q.max_relative_error)}
              {q.truth_stable === false && (
                <div style={{ color: "#888", fontSize: "0.8em" }}>
                  truth unstable, not compared
                </div>
              )}
            </td>
            <td>
              {q.missing_groups ?? "-"} / {q.extra_groups ?? "-"}
            </td>
          </tr>
        ))}
      </tbody>
    </table>
  );
}

function PeriodicQueries({ queries }) {
  return (
    <table className="results-table">
      <thead>
        <tr>
          <th>Query</th>
          <th>PromQL</th>
          <th>Status</th>
          <th>Plan</th>
          <th>Median latency</th>
          <th>Max Error (%)</th>
        </tr>
      </thead>
      <tbody>
        {queries.map((q) => (
          <tr key={q.query}>
            <td>{q.query}</td>
            <td style={textCell}>{q.text ?? "-"}</td>
            <td>{q.status}</td>
            <td style={textCell}>{q.reason ?? q.plan ?? "-"}</td>
            <td>{fmtMs(q.median_query_ms)}</td>
            <td>{fmtError(q.max_relative_error)}</td>
          </tr>
        ))}
      </tbody>
    </table>
  );
}

function cellText(value) {
  if (value == null) return "—";
  if (typeof value === "object") return JSON.stringify(value);
  return String(value);
}

function GenericQueries({ queries }) {
  const keys = [...new Set(queries.flatMap((q) => Object.keys(q)))];
  return (
    <table className="results-table">
      <thead>
        <tr>
          {keys.map((k) => (
            <th key={k}>{k}</th>
          ))}
        </tr>
      </thead>
      <tbody>
        {queries.map((q, i) => (
          <tr key={q.query ?? i}>
            {keys.map((k) => (
              <td key={k} style={k === "text" ? textCell : undefined}>
                {cellText(q[k])}
              </td>
            ))}
          </tr>
        ))}
      </tbody>
    </table>
  );
}

function ResultDetails() {
  const { index } = useParams();
  const { records, loading, catalog } = useBenchmarkData();

  if (loading) {
    return <div style={{ padding: "20px" }}>Loading…</div>;
  }

  const item = records[Number(index)];
  if (!item) {
    return (
      <div style={{ padding: "20px" }}>
        <p>Run not found.</p>
        <Link to="/" className="back-link">
          ← All query sets
        </Link>
      </div>
    );
  }

  const oneShot = item.benchmark === "one-shot";
  const periodic = item.benchmark === "periodic";
  const insert = insertThroughput(item);
  const accs = accuracyRows(item);
  const queries = item.queries ?? [];
  const instances = instancesNote(item);
  const descriptions = [
    ["System", descriptionOf(catalog, "system", item)],
    ["Configuration", descriptionOf(catalog, "configuration", item)],
    ["Workload", descriptionOf(catalog, "workload", item)],
  ].filter(([, text]) => text);

  return (
    <div className="detail-page">
      <Link
        to={`/sets/${encodeURIComponent(item.benchmark)}/${encodeURIComponent(item.workload)}`}
        className="back-link"
      >
        ← {nameOf(catalog, "workload", item)}
      </Link>

      <header className="detail-header">
        <h1>
          {nameOf(catalog, "system", item)} ·{" "}
          {nameOf(catalog, "configuration", item)}
          <SourceTag item={item} />
        </h1>
        <div className="badges">
          <ModeBadge mode={item.mode} />
          <span className="badge">{nameOf(catalog, "workload", item)}</span>
          <span className="badge">
            {benchmarkLabel(item.benchmark, catalog)}
          </span>
          {item.mode === "approximate" && (
            <span className="badge">
              compared with <BaselineLink records={records} item={item} />
            </span>
          )}
          <span className="badge">from {item.source ?? "—"}</span>
        </div>
        {descriptions.map(([label, text]) => (
          <p key={label} style={{ margin: "6px 0", color: "#555" }}>
            <strong>{label}:</strong> {text}
          </p>
        ))}
        {instances && (
          <p style={{ margin: "6px 0", color: "#b35c00" }}>⚠ {instances}</p>
        )}
        {item.pending?.length > 0 && (
          <p style={{ margin: "6px 0", color: "#666" }}>
            Awaiting a rerun, so left out: {item.pending.join(", ")}.
          </p>
        )}
      </header>

      {!oneShot && !periodic && (
        <section className="detail-card">
          <h2>Measurements</h2>
          <div className="stat-grid">
            {Object.entries(item)
              .filter(
                ([k, v]) =>
                  k !== "queries" && (v == null || typeof v !== "object"),
              )
              .map(([k, v]) => (
                <Stat key={k} label={k} value={cellText(v)} />
              ))}
          </div>
        </section>
      )}

      {(oneShot || periodic) && (
        <>
          <Card title="Throughput">
            <Stat
              label={
                oneShot ? "Answered / total hot time" : "1 / median latency"
              }
              value={fmtRate(
                oneShot
                  ? answeredPerHotSecond(item)
                  : inverseMedianLatency(item),
              )}
              sub={
                oneShot
                  ? "answered queries / total hot time"
                  : "one query at the median latency"
              }
            />
            {!oneShot && (
              <Stat
                label="Insert throughput"
                value={fmtRate(insert)}
                sub="samples per second"
              />
            )}
            <Stat
              label="Speedup over baseline"
              value={fmtSpeedup(item.speedup_over_baseline)}
              sub={
                item.mode === "exact"
                  ? "exact reference"
                  : oneShot
                    ? "geomean per-query speedup, queries both answered"
                    : "ratio of whole-run median latencies"
              }
            />
          </Card>

          <Card title="Timing (query)">
            {oneShot ? (
              <>
                <Stat
                  label="Total hot time"
                  value={fmtSeconds(item.total_hot_seconds)}
                  sub="sum of answered queries"
                />
                <Stat
                  label="Geomean hot time"
                  value={fmtSeconds(item.geomean_hot_seconds)}
                  sub="per answered query"
                />
                <Stat
                  label="Load time"
                  value={fmtSeconds(item.load_seconds)}
                  sub="table load"
                />
              </>
            ) : (
              <>
                <Stat
                  label="Median latency"
                  value={fmtMs(item.median_query_ms)}
                />
                <Stat label="p99 latency" value={fmtMs(item.p99_query_ms)} />
                <Stat
                  label="Query CPU"
                  value={fmtSeconds(item.query_cpu_seconds)}
                  sub="server CPU around the evaluations"
                />
                <Stat
                  label="Ingest CPU"
                  value={fmtSeconds(item.ingest_cpu_seconds)}
                  sub="server CPU around the writes"
                />
                <Stat
                  label="CPU time"
                  value={fmtSeconds(item.cpu_seconds)}
                  sub="whole run"
                />
              </>
            )}
          </Card>

          <Card title="Memory">
            <Stat
              label="Peak memory"
              value={fmtMemory(item.peak_memory_bytes)}
              sub={
                oneShot ? "largest query" : "resident, summed over instances"
              }
            />
            {periodic && (
              <Stat
                label="Largest instance"
                value={fmtMemory(item.largest_instance_peak_memory_bytes)}
                sub="peak resident of one instance"
              />
            )}
            {oneShot ? (
              <Stat
                label="Data size"
                value={fmtMemory(item.data_size_bytes)}
                sub="loaded table"
              />
            ) : (
              <Stat
                label="Disk"
                value={fmtMemory(item.disk_bytes)}
                sub="stored after the run"
              />
            )}
          </Card>
        </>
      )}

      <Card title="Accuracy">
        {accs.map((a) => (
          <Stat key={a.label} label={a.label} value={a.value} sub={a.sub} />
        ))}
      </Card>

      <Card title="Run setup">
        <Stat label="Workload" value={item.workload} />
        <Stat label="System id" value={item.system} />
        <Stat label="Configuration id" value={item.configuration} />
        <Stat label="Benchmark" value={item.benchmark} />
        <Stat
          label="Answered"
          value={`${item.answered_count} / ${item.query_count}`}
        />
        <Stat label="Trials" value={fmtNum(item.trials)} />
        {item.instances != null && (
          <Stat label="Instances" value={fmtNum(item.instances)} />
        )}
        <Stat label="Runs per query" value={fmtNum(item.runs_per_query)} />
        <Stat label="Version" value={item.version ?? "—"} />
        <Stat label="Build profile" value={item.build_profile ?? "—"} />
        <Stat label="Options" value={fmtOptions(item.options)} />
        <Stat label="Machine" value={item.machine ?? "—"} />
        <Stat label="Harness" value={item.harness_version ?? "—"} />
        <Stat
          label="Schema"
          value={item.schema_version != null ? `v${item.schema_version}` : "—"}
        />
      </Card>

      <section className="detail-card">
        <h2>Queries ({queries.length})</h2>
        {oneShot ? (
          <OneShotQueries queries={queries} />
        ) : periodic ? (
          <PeriodicQueries queries={queries} />
        ) : (
          <GenericQueries queries={queries} />
        )}
      </section>

      <details className="raw">
        <summary>Raw record</summary>
        <pre>{JSON.stringify(item, null, 2)}</pre>
      </details>
    </div>
  );
}

export default ResultDetails;
