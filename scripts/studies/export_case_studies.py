#!/usr/bin/env python3
"""The §6.3.1 case-study workloads, as autosketch_vs_asap synthetic tables.

- perf-monitoring: three dashboards over `cpu_usage` (the mixed workload's
  data model: 1e4 series in 10 jobs, 200 samples/s each): per-job instant
  p50/p90 and per-series p50/p90 over 1m every 15 s; per-series p90 over
  10m and 30m every 1 min; and over 6h and 24h every 30 min.
- anomaly-detection: p99 request latency over 5m on the `http` schema, by
  (service) and (region) every 15 s, by (region, service) and (service,
  endpoint) every 1 min, by (region, service, status) and (region, endpoint)
  every 5 min; every group is held to the target.

The RQEs are built with export_autosketch_eval_table.py's helpers, so they
have the evaluation's shape, targets and data.
"""

import argparse
import json
import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

import export_autosketch_eval_table as ex  # noqa: E402
import named_parameters  # noqa: E402
from named_parameters import Parameter  # noqa: E402

SHARED_PARAMETERS = {
    name: parameter._replace(meaning=parameter.meaning.removeprefix("--synthetic: "))
    for name, parameter in ex.EXPERIMENT_PARAMETERS.items()
    if name in ("target_rank_err", "target_relative_value_err", "curves_first_items",
                "synthetic_series", "synthetic_jobs", "synthetic_pareto_shape")
    or name.startswith("http_") and "user_id" not in name}
EXPERIMENT_PARAMETERS = {
    **SHARED_PARAMETERS,
    "samples_per_second_per_series": Parameter(ex.SYNTHETIC_SAMPLES_PER_SEC,
                                               "samples per second of each series; divides 1000"),
    "recent_interval_seconds": Parameter(15, "performance: seconds between evaluations of the "
                                             "instant and 1m queries"),
    "trend_interval_seconds": Parameter(60, "performance: the same of the 10m and 30m queries"),
    "long_interval_seconds": Parameter(1800, "performance: the same of the 6h and 24h queries"),
    "anomaly_windows": Parameter(("5m",), "anomaly detection: lookbacks"),
    "anomaly_intervals_seconds": Parameter(
        (15, 60, 300), "anomaly detection: seconds between evaluations by one label, by region or "
                       "endpoint and service, and by the other two groupings"),
}
SETTINGS = named_parameters.settings(EXPERIMENT_PARAMETERS)
ORIGIN = "These defaults are the workloads of the case studies of section 6.3.1."


def write(out, name, queries, extra=None):
    workload = {"dataset": queries[0]["dataset"],
                "rqes": [ex.synthetic_entry(q) for q in queries], **(extra or {})}
    with open(os.path.join(out, f"{name}.json"), "w") as f:
        json.dump({"schema_version": 1, "plan": "§6.3.1 case studies", "inputs": {},
                   "workloads": [workload]}, f, indent=1)
    print(f"{name}: {len(workload['rqes'])} RQEs", file=sys.stderr)


def perf_monitoring(out):
    series, jobs = ex.SETTINGS.synthetic_series, ex.SETTINGS.synthetic_jobs
    rate = series * ex.SYNTHETIC_SAMPLES_PER_SEC
    scrape = 1 / ex.SYNTHETIC_SAMPLES_PER_SEC  # an instant query's lookback

    def rqe(query_id, stream, rng, lookback, interval, groups):
        return {"dataset": "case/perf-monitoring", "query_id": query_id, "kind": "values",
                "range": rng, "range_s": lookback, "step_s": interval,
                "theta": ex.SETTINGS.synthetic_zipf_skew, "K": None,
                "min_N": rate * lookback / groups, "max_N": rate * lookback / groups,
                "alpha_rank": ex.SETTINGS.synthetic_pareto_shape, "alpha_memory": ex.SETTINGS.synthetic_pareto_shape,
                "tail_class": "", "families": ex.SYNTHETIC_FAMILIES["quantile"],
                "capability": "quantile", "stream": f"cpu_usage/{stream}",
                "metric": "cpu_usage", "groups": groups, "arrival_rate": rate,
                "assumptions": [], **ex.default_targets()}

    recent, trend = SETTINGS.recent_interval_seconds, SETTINGS.trend_interval_seconds
    long = SETTINGS.long_interval_seconds
    queries = [
        rqe("quantile_by_job_p0.5", "job/dist", "1s", scrape, recent, jobs),
        rqe("quantile_by_job_p0.9", "job/dist", "1s", scrape, recent, jobs),
        rqe("quantile_over_time_p0.5", "series/dist", "1m", 60, recent, series),
        rqe("quantile_over_time_p0.9", "series/dist", "1m", 60, recent, series),
        rqe("quantile_over_time_p0.9", "series/dist", "10m", 600, trend, series),
        rqe("quantile_over_time_p0.9", "series/dist", "30m", 1800, trend, series),
        rqe("quantile_over_time_p0.9", "series/dist", "6h", 21600, long, series),
        rqe("quantile_over_time_p0.9", "series/dist", "24h", 86400, long, series),
    ]
    # The runner reads the scrape rate (and so the 5 ms instant lookback)
    # from the e2e metrics block, as for the classic tables.
    metric = {"labels": [{"cardinality": jobs, "name": "job"},
                         {"cardinality": series // jobs, "child_of": "job", "name": "label_0"}],
              "samples_per_sec_per_series": ex.SYNTHETIC_SAMPLES_PER_SEC, "type": "gauge",
              "values": {"dist": {"pareto": ex.SETTINGS.synthetic_pareto_shape}}}
    write(out, "perf-monitoring", queries, {"e2e": {"metrics": {"cpu_usage": metric}}})


def anomaly_detection(out):
    ex.SETTINGS.schema_windows = SETTINGS.anomaly_windows
    queries, seen = [], set()
    for interval, groupings in zip(SETTINGS.anomaly_intervals_seconds, [
            [["service"], ["region"]], [["region", "service"], ["service", "endpoint"]],
            [["region", "service", "status"], ["region", "endpoint"]]]):
        ex.SCHEMA_TEMPLATES = [(16, "p99_latency", "http", "latency", "quantile", groupings,
                                None)]
        queries += ex.schema_queries(interval, "case/anomaly-detection", False, seen)
    write(out, "anomaly-detection", queries,
          {"schemas": {q["metric"]: q["schema"] for q in queries}})


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__,
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("out", help="directory the two tables are written to")
    named_parameters.add_experiment_argument(parser, EXPERIMENT_PARAMETERS, ORIGIN)
    args = parser.parse_args(argv)
    named_parameters.use(SETTINGS, EXPERIMENT_PARAMETERS, args.parameter)
    if not ex.divides_1000(SETTINGS.samples_per_second_per_series):
        parser.error("samples_per_second_per_series must divide 1000")
    if len(SETTINGS.anomaly_intervals_seconds) != 3:
        parser.error("anomaly_intervals_seconds takes three values")
    if not set(SETTINGS.anomaly_windows) <= set(ex.WINDOW_SECS):
        parser.error(f"anomaly_windows are among {', '.join(ex.WINDOW_SECS)}")
    ex.use_parameters({name: getattr(SETTINGS, name) for name in SHARED_PARAMETERS})
    ex.set_samples_per_sec(SETTINGS.samples_per_second_per_series, False)
    out = args.out
    os.makedirs(out, exist_ok=True)
    perf_monitoring(out)
    anomaly_detection(out)
    named_parameters.write_used(os.path.join(out, "parameters.json"), __file__, vars(SETTINGS))


if __name__ == "__main__":
    main()
