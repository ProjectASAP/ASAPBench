export function formatConfig(item) {
  return item.configuration ?? "—";
}

export function runLabel(item) {
  return `${item.system}/${item.configuration}`;
}

export function workloadsOf(records) {
  return [...new Set(records.map((r) => r.workload))];
}

export function benchmarkLabel(benchmark) {
  if (benchmark === "one-shot") return "One-shot SQL";
  if (benchmark === "periodic") return "Periodic PromQL";
  return benchmark ?? "—";
}

export function finiteNumber(v) {
  return typeof v === "number" && Number.isFinite(v) ? v : null;
}

export function isInfinite(v) {
  return v === "inf";
}

export function baselineIndex(records, item) {
  if (!item.baseline) return -1;
  return records.findIndex(
    (r) =>
      r.mode === "exact" &&
      r.workload === item.workload &&
      runLabel(r) === item.baseline,
  );
}

export function insertThroughput(item) {
  if (item.benchmark !== "periodic") return null;
  return finiteNumber(item.ingest_samples_per_second);
}

export function queryThroughput(item) {
  if (item.benchmark === "periodic") {
    const ms = finiteNumber(item.median_query_ms);
    return ms ? 1000 / ms : null;
  }
  const total = finiteNumber(item.total_hot_seconds);
  return total ? item.answered_count / total : null;
}

export function queryLatencySeconds(item) {
  if (item.benchmark === "periodic") {
    const ms = finiteNumber(item.median_query_ms);
    return ms != null ? ms / 1000 : null;
  }
  return finiteNumber(item.geomean_hot_seconds);
}

export function fmtMemory(bytes) {
  if (isInfinite(bytes)) return "∞";
  if (bytes == null) return "—";
  if (bytes >= 1024 ** 3) return `${(bytes / 1024 ** 3).toFixed(1)} GB`;
  if (bytes >= 1048576) return `${(bytes / 1048576).toFixed(1)} MB`;
  if (bytes >= 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${Math.round(bytes)} B`;
}

export function fmtRate(v) {
  if (v == null) return "—";
  if (v >= 1e6) return `${(v / 1e6).toFixed(2)} M/s`;
  if (v >= 1e3) return `${(v / 1e3).toFixed(2)} K/s`;
  return `${v.toFixed(2)} /s`;
}

export function fmtSeconds(v) {
  if (isInfinite(v)) return "∞";
  if (v == null) return "—";
  if (v < 1) return `${(v * 1000).toFixed(2)} ms`;
  return `${v.toFixed(2)} s`;
}

export function fmtError(v) {
  if (isInfinite(v)) return "∞";
  if (v === "nan") return "NaN";
  if (v == null) return "—";
  return `${(v * 100).toFixed(2)}%`;
}

export function fmtSpeedup(v) {
  if (v == null || isInfinite(v)) return "—";
  return `${v.toFixed(2)}×`;
}

export function accuracyRows(item) {
  const rows = [
    {
      label: "Max relative error",
      value: fmtError(item.max_relative_error),
      sub: "worst query",
    },
    {
      label: "Median relative error",
      value: fmtError(item.median_relative_error),
      sub: "middle query",
    },
  ];
  if (item.compared_count != null) {
    rows.push({
      label: "Matching truth",
      value: `${item.matching_truth_count ?? "—"} / ${item.compared_count}`,
      sub: "queries compared",
    });
  }
  for (const [rule, value] of Object.entries(item.decision_agreement ?? {})) {
    rows.push({
      label: `Decision: ${rule}`,
      value: value != null ? `${(value * 100).toFixed(2)}%` : "—",
      sub: "agreement with exact",
    });
  }
  return rows;
}
