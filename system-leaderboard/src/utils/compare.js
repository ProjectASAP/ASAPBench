import { finiteNumber, isInfinite } from "./metrics";

export const recordKey = (r) => `${r.system}/${r.configuration}`;

export function queryTime(benchmark, q) {
  if (benchmark === "one-shot") return finiteNumber(q.hot_min_seconds);
  if (benchmark === "periodic") {
    const ms = finiteNumber(q.median_query_ms);
    return ms != null ? ms / 1000 : null;
  }
  return null;
}

export function queryCpu(benchmark, q) {
  return benchmark === "one-shot" ? finiteNumber(q.cpu_seconds) : null;
}

export const queryTimeBasis = (benchmark) =>
  benchmark === "one-shot"
    ? "hot query time per query"
    : benchmark === "periodic"
      ? "median latency per query"
      : null;

export function answered(record) {
  return new Map(
    (record?.queries ?? [])
      .filter((q) => q.status === "ok")
      .map((q) => [q.query, q]),
  );
}

export function geomean(values) {
  const positive = values.filter((v) => Number.isFinite(v) && v > 0);
  if (positive.length === 0) return null;
  return Math.exp(
    positive.reduce((s, v) => s + Math.log(v), 0) / positive.length,
  );
}

function median(values) {
  const finite = values.filter((v) => Number.isFinite(v)).sort((a, b) => a - b);
  if (finite.length === 0) return null;
  const mid = Math.floor(finite.length / 2);
  return finite.length % 2 ? finite[mid] : (finite[mid - 1] + finite[mid]) / 2;
}

export function errorSummary(queries) {
  const values = queries.map((q) => q.max_relative_error);
  if (values.some((v) => isInfinite(v))) {
    return { median: median(values.map(finiteNumber)), max: "inf" };
  }
  const finite = values.map(finiteNumber).filter((v) => v != null);
  if (finite.length === 0) return { median: null, max: null };
  return { median: median(finite), max: Math.max(...finite) };
}

function ratio(numerator, denominator) {
  const n = finiteNumber(numerator);
  const d = finiteNumber(denominator);
  return n != null && d != null && d > 0 ? n / d : null;
}

export function compareRecords(from, to, total) {
  const fromAnswered = answered(from);
  const toAnswered = answered(to);
  const common = [...toAnswered.keys()].filter((q) => fromAnswered.has(q));
  const timed = common.filter(
    (q) =>
      queryTime(from.benchmark, fromAnswered.get(q)) != null &&
      queryTime(to.benchmark, toAnswered.get(q)) != null,
  );
  const timeRatio =
    from.benchmark === to.benchmark && timed.length > 0
      ? geomean(
          timed.map(
            (q) =>
              queryTime(to.benchmark, toAnswered.get(q)) /
              queryTime(from.benchmark, fromAnswered.get(q)),
          ),
        )
      : null;
  const cpuTimed = common.filter(
    (q) =>
      queryCpu(from.benchmark, fromAnswered.get(q)) != null &&
      queryCpu(to.benchmark, toAnswered.get(q)) != null,
  );
  return {
    cpuTimed: cpuTimed.length,
    perQueryCpuRatio:
      from.benchmark === to.benchmark && cpuTimed.length > 0
        ? geomean(
            cpuTimed.map(
              (q) =>
                queryCpu(to.benchmark, toAnswered.get(q)) /
                queryCpu(from.benchmark, fromAnswered.get(q)),
            ),
          )
        : null,
    total:
      total ??
      Math.max(
        from.query_count ?? (from.queries ?? []).length,
        to.query_count ?? (to.queries ?? []).length,
      ),
    fromAnswered: fromAnswered.size,
    toAnswered: toAnswered.size,
    common: common.length,
    timed: timed.length,
    timeRatio,
    latencyRatio: ratio(to.median_query_ms, from.median_query_ms),
    memoryRatio: ratio(to.peak_memory_bytes, from.peak_memory_bytes),
    cpuRatio: ratio(to.cpu_seconds, from.cpu_seconds),
    queryCpuRatio: ratio(to.query_cpu_seconds, from.query_cpu_seconds),
    ingestCpuRatio: ratio(to.ingest_cpu_seconds, from.ingest_cpu_seconds),
    toError: errorSummary(common.map((q) => toAnswered.get(q))),
    fromError: errorSummary(common.map((q) => fromAnswered.get(q))),
    agreement:
      Object.keys(to.decision_agreement ?? {}).length > 0
        ? to.decision_agreement
        : null,
  };
}

export function exactComparison(benchmark, participants) {
  const withRecords = participants.filter((p) => p.record);
  const sets = withRecords.map((p) => answered(p.record));
  const common =
    sets.length === 0
      ? []
      : [...sets[0].keys()].filter((q) => sets.every((s) => s.has(q)));
  const rows = withRecords.map((p, i) => {
    const own = sets[i];
    const times = common.map((q) => queryTime(benchmark, own.get(q)));
    const complete = times.every((t) => t != null) && times.length > 0;
    const cpus = common.map((q) => queryCpu(benchmark, own.get(q)));
    return {
      participant: p,
      answered: own.size,
      time: complete ? geomean(times) : null,
      firstRun:
        benchmark === "one-shot" && complete
          ? geomean(
              common.map((q) => finiteNumber(own.get(q).first_run_seconds)),
            )
          : null,
      cpu:
        cpus.length > 0 && cpus.every((v) => v != null) ? geomean(cpus) : null,
      error: errorSummary(common.map((q) => own.get(q))),
    };
  });
  const fastest = Math.min(...rows.map((r) => r.time).filter((t) => t != null));
  for (const row of rows) {
    row.relative =
      row.time != null && Number.isFinite(fastest) ? row.time / fastest : null;
  }
  return { common, rows };
}
