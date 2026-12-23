#!/usr/bin/env python3
"""Tables for the §6.3.1 case studies (performance monitoring, anomaly
detection), each swept one knob at a time, for `autosketch_vs_asap synthetic`.

Each table is one workload in the format `export_autosketch_eval_table.py
--synthetic` writes, holding only the fields the runner reads. The anomaly
metric's groups and coverage come from that script's `grouping_cardinality`
and `group_coverage`. The metric is named `requests`, not `http`, so no Hydra
grid (measured at `http`'s schema only) is a candidate.

Writes OUT/<case>-<knob>-<value>.json, OUT/plan.tsv (table, SLA grid) and
OUT/parameters.json.

    python3 scripts/studies/case_study_tables.py --out DIR
"""

import argparse
import json
import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import export_autosketch_eval_table as exporter  # noqa: E402

import named_parameters  # noqa: E402
from named_parameters import Parameter  # noqa: E402

MIN, HOUR = 60, 3600
EXPERIMENT_PARAMETERS = {
    "rank_error_target": Parameter(0.01, "largest rank error of a KLL quantile"),
    "relative_value_error_target": Parameter(0.01, "largest relative error of a DDSketch quantile"),
    "pareto_shape": Parameter(2.0, "Pareto shape of the values"),
    "curves_first_items": exporter.EXPERIMENT_PARAMETERS["curves_first_items"],
    # Around each case's cheapest plan's latency (perf 24 s, anomaly 3.3 ms,
    # with the drill-down 7-165 ms).
    "perf_latency_limits_ms": Parameter((10, 30, 100, 300, 1_000, 3_000, 10_000),
                                        "performance: latency limits of a batch, in plan.tsv"),
    "anomaly_latency_limits_ms": Parameter((0.3, 0.5, 1, 2, 3),
                                           "anomaly detection: the same"),
    "drilldown_latency_limits_ms": Parameter((3, 10, 30, 100),
                                             "anomaly detection with the drill-down: the same"),
    "perf_series": Parameter(10_000, "performance: series"),
    "perf_jobs": Parameter(10, "performance: jobs"),
    "perf_samples_per_second": Parameter(200, "performance: samples per second of each series"),
    "perf_long_interval_seconds": Parameter(30 * MIN, "performance: seconds between evaluations "
                                                      "of the 6h and 24h queries"),
    "anomaly_regions": Parameter(4, "anomaly detection: values of the label region"),
    "anomaly_region_skew": Parameter(0.5, "anomaly detection: Zipf skew of region"),
    "anomaly_services": Parameter(25, "anomaly detection: values of the label service"),
    "anomaly_service_skew": Parameter(1.1, "anomaly detection: Zipf skew of service"),
    "anomaly_endpoints": Parameter(25, "anomaly detection: endpoints of each service"),
    "anomaly_endpoint_skew": Parameter(1.1, "anomaly detection: Zipf skew of endpoint"),
    "anomaly_statuses": Parameter(4, "anomaly detection: values of the label status"),
    "anomaly_status_skew": Parameter(2.0, "anomaly detection: Zipf skew of status"),
    "anomaly_records_per_second": Parameter(2_000_000, "anomaly detection: records per second"),
    "anomaly_lookback_seconds": Parameter(5 * MIN, "anomaly detection: seconds a query reads"),
    "drilldown_share": Parameter(0.01, "anomaly detection: share of the records a group of the "
                                       "drill-down must hold to be held to the target"),
    "sweep_perf_long_interval": Parameter((15, MIN, 5 * MIN, 30 * MIN),
                                          "values of perf_long_interval_seconds, one table each"),
    # From 1e4 series: at 1e3 the per-job instant queries (100 series per
    # job) fall below the curves' first N.
    "sweep_perf_series": Parameter((10_000, 30_000, 100_000), "the same of perf_series"),
    # At least 20 samples/s per series, so the 1m and per-job instant
    # queries hold the curves' first N (1e3 items).
    "sweep_perf_per_series": Parameter((20, 50, 100, 200, 500, 1000),
                                       "the same of perf_samples_per_second"),
    "sweep_anomaly_endpoints": Parameter((2, 5, 10, 25, 50, 100), "the same of anomaly_endpoints"),
    "sweep_anomaly_drilldown_endpoints": Parameter(
        (2, 5, 10, 25, 50, 100), "the same of anomaly_endpoints, with the drill-down"),
    "sweep_anomaly_statuses": Parameter((2, 4, 8, 16), "the same of anomaly_statuses"),
    "sweep_anomaly_rate": Parameter((250_000, 500_000, 2_000_000, 20_000_000),
                                    "the same of anomaly_records_per_second"),
    "sweep_anomaly_interval": Parameter((15, MIN, 5 * MIN), "anomaly detection: seconds between "
                                                            "evaluations of every query"),
}
SETTINGS = named_parameters.settings(EXPERIMENT_PARAMETERS)
ORIGIN = """These defaults are the workloads of the case studies of section 6.3.1; the first table of each
case (perf-base, anomaly-base) is the paper's workload."""


def quantile_families():
    return [{"family": family, "sketch": sketch, "target": target,
             "grid_param": SETTINGS.pareto_shape, "grid_K": None}
            for family, sketch, target in
            [("kll", "kll-percall", SETTINGS.rank_error_target),
             ("dd", "ddsketch", SETTINGS.relative_value_error_target)]]


def latency_limits(case, knob):
    name = "drilldown" if knob == "drilldown_endpoints" else case
    return getattr(SETTINGS, f"{name}_latency_limits_ms")


def quantile_rqe(dataset, query_id, stream, metric, groups, rate, lookback_secs,
                 interval_secs, grouping=None, coverage=None, covers_share=None):
    rqe = {
        "id": f"{dataset}/{query_id}/values/{lookback_secs}s",
        "query_id": query_id, "kind": "values", "capability": "quantile",
        "stream": stream, "metric": metric,
        "lookback_secs": lookback_secs, "interval_secs": interval_secs,
        "label_set": {"groups": groups, "arrival_rate_per_sec": rate, "keys_per_window": None},
        "queries_per_instance": 1, "families": quantile_families(),
    }
    if grouping is not None:
        covered, min_share, max_share = coverage
        rqe.update({"grouping": grouping, "covers_share": covers_share, "covered_groups": covered,
                    "min_covered_share": min_share, "max_covered_share": max_share})
    return rqe


def table(dataset, rqes, schemas=None, samples_per_sec_per_series=None):
    workload = {"dataset": dataset, "rqes": rqes, "schemas": schemas or {}}
    if samples_per_sec_per_series:
        workload["e2e"] = {"metrics": {"data": {
            "samples_per_sec_per_series": samples_per_sec_per_series}}}
    return {"schema_version": 1, "plan": "sketch-bench case studies (§6.3.1)",
            "workloads": [workload]}


def performance(dataset, series=None, per_series=None, long_interval=None):
    """Three dashboards on one gauge: instant p50/p90 by job and p50/p90 over
    1m every 15 s; p90 over 10m and 30m every minute; p90 over 6h and 24h
    every `long_interval`. One scrape is 1/`per_series` s."""
    series, jobs = series or SETTINGS.perf_series, SETTINGS.perf_jobs
    per_series = per_series or SETTINGS.perf_samples_per_second
    long_interval = long_interval or SETTINGS.perf_long_interval_seconds
    rate = series * per_series
    scrape = 1 / per_series
    by_job = lambda q: quantile_rqe(dataset, f"quantile_by_job_p{q}", "job/dist", "data",
                                    jobs, rate, scrape, 15)
    over = lambda q, lookback, interval: quantile_rqe(
        dataset, f"quantile_over_time_p{q}", "series/dist", "data", series, rate,
        lookback, interval)
    rqes = [by_job("0.5"), by_job("0.9"), over("0.5", MIN, 15), over("0.9", MIN, 15),
            over("0.9", 10 * MIN, MIN), over("0.9", 30 * MIN, MIN),
            over("0.9", 6 * HOUR, long_interval), over("0.9", 24 * HOUR, long_interval)]
    return table(dataset, rqes, samples_per_sec_per_series=per_series)


ANOMALY_QUERIES = [  # (grouping, interval, covers_share)
    (["service"], 15, None), (["region"], 15, None),
    (["service", "region"], MIN, None), (["service", "endpoint"], MIN, None),
    (["service", "region", "status"], 5 * MIN, None), (["region", "endpoint"], 5 * MIN, None),
]
# A drill-down over every label, for groups holding at least drilldown_share
# of the requests (the smallest groups fall below the curves' first N).
DRILLDOWN = (["region", "service", "endpoint", "status"], 5 * MIN)


def anomaly(dataset, endpoints=None, statuses=None, rate=None, interval=None, drilldown=False):
    """p99 latency over 5m by six groupings of (region, service, endpoint,
    status), every group covered, plus DRILLDOWN with `drilldown`.
    `interval` replaces ANOMALY_QUERIES' intervals."""
    endpoints = endpoints or SETTINGS.anomaly_endpoints
    statuses = statuses or SETTINGS.anomaly_statuses
    rate = rate or SETTINGS.anomaly_records_per_second
    lookback = SETTINGS.anomaly_lookback_seconds
    schema = {
        "labels": [
            {"name": "region", "cardinality": SETTINGS.anomaly_regions,
             "skew": SETTINGS.anomaly_region_skew},
            {"name": "service", "cardinality": SETTINGS.anomaly_services,
             "skew": SETTINGS.anomaly_service_skew},
            {"name": "endpoint", "cardinality": endpoints, "child_of": "service",
             "skew": SETTINGS.anomaly_endpoint_skew},
            {"name": "status", "cardinality": statuses, "skew": SETTINGS.anomaly_status_skew},
        ],
        "rate": rate,
        "values": {"latency": {"pareto": SETTINGS.pareto_shape}},
    }
    exporter.SCHEMAS["requests"] = schema
    rqes = []
    queries = ANOMALY_QUERIES + ([(*DRILLDOWN, SETTINGS.drilldown_share)] if drilldown else [])
    for grouping, own_interval, covers in queries:
        coverage = exporter.group_coverage("requests", grouping, covers)
        smallest = rate * lookback * coverage[1]
        assert smallest >= SETTINGS.curves_first_items, (dataset, grouping, smallest)
        rqes.append(quantile_rqe(
            dataset, f"p99_by_{','.join(grouping)}", "requests/latency", "requests",
            exporter.grouping_cardinality("requests", grouping), rate, lookback,
            interval or own_interval, grouping, coverage, covers))
    return table(dataset, rqes, schemas={"requests": schema})


# (case, knob, table builder for one value). The first case of each
# knob's default value is the paper's workload. A knob's values are the
# parameter sweep_<case>_<knob>; base has one table.
SWEEPS = [
    ("perf", "base", lambda d, v: performance(d)),
    ("perf", "long_interval", lambda d, v: performance(d, long_interval=v)),
    ("perf", "series", lambda d, v: performance(d, series=v)),
    ("perf", "per_series", lambda d, v: performance(d, per_series=v)),
    ("anomaly", "base", lambda d, v: anomaly(d)),
    ("anomaly", "endpoints", lambda d, v: anomaly(d, endpoints=v)),
    ("anomaly", "drilldown_endpoints", lambda d, v: anomaly(d, endpoints=v, drilldown=True)),
    ("anomaly", "statuses", lambda d, v: anomaly(d, statuses=v)),
    ("anomaly", "rate", lambda d, v: anomaly(d, rate=v)),
    # Every query at one interval.
    ("anomaly", "interval", lambda d, v: anomaly(d, interval=v)),
]


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__,
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--out", required=True)
    named_parameters.add_experiment_argument(parser, EXPERIMENT_PARAMETERS, ORIGIN)
    args = parser.parse_args(argv)
    named_parameters.use(SETTINGS, EXPERIMENT_PARAMETERS, args.parameter)
    os.makedirs(args.out, exist_ok=True)
    plan = []
    for case, knob, build in SWEEPS:
        for value in getattr(SETTINGS, f"sweep_{case}_{knob}", (0,)):
            name = f"{case}-{knob}-{value}"
            with open(os.path.join(args.out, f"{name}.json"), "w") as f:
                json.dump(build(f"synthetic/case/{case}/{knob}={value}", value), f, indent=1)
                f.write("\n")
            plan.append((name, latency_limits(case, knob)))
    with open(os.path.join(args.out, "plan.tsv"), "w") as f:
        f.writelines(f"{name}.json\t{named_parameters.text_of(slas)}\n" for name, slas in plan)
    named_parameters.write_used(os.path.join(args.out, "parameters.json"), __file__, vars(SETTINGS))
    print(f"{len(plan)} tables in {args.out}")


if __name__ == "__main__":
    main()
