import { useState } from "react";
import { Link } from "react-router-dom";
import { useBenchmarkData } from "../hooks/useBenchmarkData";
import ModeBadge from "../components/ModeBadge";
import BaselineLink from "../components/BaselineLink";
import {
  workloadsOf,
  benchmarkLabel,
  queryThroughput,
  insertThroughput,
  fmtRate,
  fmtError,
  fmtMemory,
  fmtSpeedup,
} from "../utils/metrics";
import "./ResultTable.css";

function ResultTable() {
  const { records: results } = useBenchmarkData();
  const [workloadFilter, setWorkloadFilter] = useState("all");

  const workloads = workloadsOf(results);
  const shown = results
    .map((item, index) => ({ item, index }))
    .filter(
      ({ item }) =>
        workloadFilter === "all" || item.workload === workloadFilter,
    );

  return (
    <div style={{ padding: "20px" }}>
      <h1>Benchmark Results</h1>

      <div style={{ margin: "12px 0" }}>
        <label>
          Workload:{" "}
          <select
            value={workloadFilter}
            onChange={(e) => setWorkloadFilter(e.target.value)}
          >
            <option value="all">All</option>
            {workloads.map((w) => (
              <option key={w} value={w}>
                {w}
              </option>
            ))}
          </select>
        </label>
      </div>

      <p>
        Showing {shown.length} of {results.length} records. Exact rows are the
        reference; each approximate row is compared with the exact row named in
        “Compared with”, and its speedup and error are measured against it.
      </p>

      <div style={{ overflowX: "auto" }}>
        <table className="results-table" style={{ fontSize: "0.9em" }}>
          <thead>
            <tr>
              <th>System</th>
              <th>Configuration</th>
              <th>Mode</th>
              <th>Compared with</th>
              <th>Workload</th>
              <th>Query Throughput</th>
              <th>Insert Throughput</th>
              <th>Speedup</th>
              <th>
                Error (%)
                <div style={{ fontWeight: "normal", fontSize: "0.8em" }}>
                  max / median
                </div>
              </th>
              <th>Memory</th>
              <th>Details</th>
            </tr>
          </thead>

          <tbody>
            {shown.map(({ item, index }) => (
              <tr key={index}>
                <td>{item.system}</td>

                <td>{item.configuration}</td>

                <td>
                  <ModeBadge mode={item.mode} />
                </td>

                <td>
                  <BaselineLink records={results} item={item} />
                </td>

                <td>
                  {item.workload}
                  <div style={{ color: "#888", fontSize: "0.8em" }}>
                    {benchmarkLabel(item.benchmark)} · {item.answered_count}/
                    {item.query_count} answered
                  </div>
                </td>

                <td>{fmtRate(queryThroughput(item))}</td>

                <td>
                  {insertThroughput(item) != null
                    ? fmtRate(insertThroughput(item))
                    : "-"}
                </td>

                <td>
                  {item.speedup_over_baseline != null
                    ? fmtSpeedup(item.speedup_over_baseline)
                    : "-"}
                </td>

                <td>
                  {fmtError(item.max_relative_error)}
                  <div style={{ color: "#888", fontSize: "0.8em" }}>
                    {fmtError(item.median_relative_error)}
                  </div>
                </td>

                <td>
                  {item.peak_memory_bytes != null
                    ? fmtMemory(item.peak_memory_bytes)
                    : "-"}
                </td>

                <td>
                  <Link to={`/results/${index}`}>View</Link>
                </td>
              </tr>
            ))}
          </tbody>
        </table>
      </div>
    </div>
  );
}

export default ResultTable;
