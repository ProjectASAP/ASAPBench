import { Link, useParams } from "react-router-dom";
import { useBenchmarkData } from "../hooks/useBenchmarkData";
import ModeBadge from "../components/ModeBadge";
import BaselineLink from "../components/BaselineLink";
import {
  benchmarkLabel,
  insertThroughput,
  queryThroughput,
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
            <td>{fmtError(q.max_relative_error)}</td>
          </tr>
        ))}
      </tbody>
    </table>
  );
}

function ResultDetails() {
  const { index } = useParams();
  const { records, loading } = useBenchmarkData();

  if (loading) {
    return <div style={{ padding: "20px" }}>Loading…</div>;
  }

  const item = records[Number(index)];
  if (!item) {
    return (
      <div style={{ padding: "20px" }}>
        <p>Run not found.</p>
        <Link to="/results" className="back-link">
          ← Back to Results
        </Link>
      </div>
    );
  }

  const oneShot = item.benchmark === "one-shot";
  const insert = insertThroughput(item);
  const query = queryThroughput(item);
  const accs = accuracyRows(item);
  const queries = item.queries ?? [];

  return (
    <div className="detail-page">
      <Link to="/results" className="back-link">
        ← Back to Results
      </Link>

      <header className="detail-header">
        <h1>
          {item.system} · {item.configuration}
        </h1>
        <div className="badges">
          <ModeBadge mode={item.mode} />
          <span className="badge">{item.workload}</span>
          <span className="badge">{benchmarkLabel(item.benchmark)}</span>
          {item.mode === "approximate" && (
            <span className="badge">
              compared with <BaselineLink records={records} item={item} />
            </span>
          )}
        </div>
      </header>

      <Card title="Throughput">
        <Stat
          label="Query throughput"
          value={fmtRate(query)}
          sub={
            oneShot
              ? "answered queries / total hot time"
              : "1000 / median query latency"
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
                ? "geomean per-query speedup"
                : "median latency ratio"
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
            <Stat label="Median latency" value={fmtMs(item.median_query_ms)} />
            <Stat label="p99 latency" value={fmtMs(item.p99_query_ms)} />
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
          sub={oneShot ? "largest query" : "resident, all instances"}
        />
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

      <Card title="Accuracy">
        {accs.map((a) => (
          <Stat key={a.label} label={a.label} value={a.value} sub={a.sub} />
        ))}
      </Card>

      <Card title="Run setup">
        <Stat label="Workload" value={item.workload} />
        <Stat label="Benchmark" value={benchmarkLabel(item.benchmark)} />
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
        ) : (
          <PeriodicQueries queries={queries} />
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
