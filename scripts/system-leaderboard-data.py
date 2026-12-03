#!/usr/bin/env python3
import argparse
import csv
import glob
import json
import math
import os
import statistics
import sys

SCHEMA_VERSION = 2

DESCRIPTION = "Write the system leaderboard's data file from saved approxbench benchmark-external outputs."

EPILOG = """\
--data      a data directory as scripts/leaderboard-data.sh packs it: one-shot/<run>/ for each
            one-shot run directory and phase3/runs/index.json for the use cases on systems
--one-shot  a run directory of scripts/one-shot-workload.sh after one-shot-report: its
            one-shot-summary.csv, one-shot-tables.csv and results/<engine>/*.one-shot.json
--periodic  the runs/index.json scripts/use_cases/run_use_case_on_systems.py writes

Every line of the output is one record: one system in one configuration on one workload, with
its per-query results under "queries". Nothing is rerun; only saved results are read.
"""

EXACT_PERIODIC_SYSTEMS = {"VictoriaMetrics"}


def number(value):
    if value is None or value == "":
        return None
    value = float(value)
    return value if math.isfinite(value) else str(value)


def count(text):
    return None if text in (None, "") else int(text)


def finite(values):
    return [v for v in values if isinstance(v, (int, float)) and math.isfinite(v)]


def geomean(values):
    values = [v for v in finite(values) if v > 0]
    return math.exp(sum(math.log(v) for v in values) / len(values)) if values else None


def largest_error(values):
    if "inf" in values:
        return "inf"
    values = finite(values)
    return max(values) if values else None


def median(values):
    values = finite(values)
    return statistics.median(values) if values else None


def machine_text(machine):
    if not machine:
        return None
    memory = machine.get("memory_kib")
    memory = f", {memory / 1024 / 1024:.0f} GiB {machine.get('memory_type', '')}".rstrip() if memory else ""
    return f"{machine.get('cpu_model')}, {machine.get('logical_cores')} logical cores{memory}, {machine.get('os')}"


def query_seconds(row, which):
    query = row.get(f"{which}_query_seconds")
    return number(query) if query is not None else number(row[f"{which}_wall_seconds"])


def one_shot_baseline(system, configuration, configurations):
    if configuration == "exact":
        return None
    if (system, "exact") in configurations:
        return f"{system}/exact"
    return "duckdb/exact" if ("duckdb", "exact") in configurations else None


def one_shot(run_directory):
    summary = os.path.join(run_directory, "one-shot-summary.csv")
    tables = os.path.join(run_directory, "one-shot-tables.csv")
    for path in (summary, tables):
        if not os.path.isfile(path):
            sys.exit(f"no {path}; run approxbench benchmark-external one-shot-report first")
    results = {}
    for path in sorted(glob.glob(os.path.join(run_directory, "results", "*", "*.one-shot.json"))):
        with open(path) as file:
            result = json.load(file)
        results[(result["engine"]["id"], result["configuration"])] = result
    rows = {}
    with open(summary, newline="") as file:
        for row in csv.DictReader(file):
            rows.setdefault((row["engine"], row["configuration"]), []).append(row)
    loads = {}
    with open(tables, newline="") as file:
        for row in csv.DictReader(file):
            loads.setdefault((row["engine"], row["configuration"]), []).append(row)
    hot = {key: {r["query"]: query_seconds(r, "hot_min") for r in group if r["status"] == "ok"}
           for key, group in rows.items()}
    for (system, configuration), group in rows.items():
        result = results.get((system, configuration), {})
        texts = {q["id"]: q.get("sql") for q in result.get("queries", [])}
        baseline = one_shot_baseline(system, configuration, rows)
        baseline_key = tuple(baseline.split("/")) if baseline else None
        queries = []
        for r in group:
            answered = r["status"] == "ok"
            reference = hot.get(baseline_key, {}).get(r["query"]) if baseline_key else None
            own = query_seconds(r, "hot_min") if answered else None
            queries.append({
                "query": r["query"],
                "text": texts.get(r["query"]),
                "status": r["status"],
                "first_run_seconds": query_seconds(r, "first_run"),
                "hot_min_seconds": own,
                "hot_median_seconds": query_seconds(r, "hot_median"),
                "hot_min_engine_seconds": number(r["hot_min_engine_seconds"]),
                "speedup_over_baseline": reference / own if reference and own else None,
                "max_relative_error": number(r["max_relative_error"]),
                "missing_groups": count(r["max_missing_groups"]),
                "extra_groups": count(r["max_extra_groups"]),
                "differing_text_cells": count(r["differing_text_cells"]),
                "truth_stable": r["truth_runs_agree"] != "false",
                "peak_memory_bytes": number(r["hot_median_peak_memory_bytes"]),
            })
        ok = [q for q in queries if q["status"] == "ok"]
        compared = [q for q in ok if q["truth_stable"]]
        load = loads.get((system, configuration), [])
        load_seconds = [number(t["load_seconds"]) for t in load if t["load_seconds"]]
        yield {
            "schema_version": SCHEMA_VERSION,
            "benchmark": "one-shot",
            "workload": r["workload"],
            "system": system,
            "configuration": configuration,
            "mode": "exact" if configuration == "exact" else "approximate",
            "baseline": baseline,
            "version": (result.get("engine") or {}).get("version"),
            "build_profile": (result.get("engine") or {}).get("build_profile"),
            "options": {k: v for k, v in (result.get("configuration_options") or {}).items()
                        if k not in ("database", "connection", "url", "program", "python")},
            "machine": machine_text(result.get("machine")),
            "harness_version": result.get("harness_version"),
            "trials": 1,
            "runs_per_query": max((count(q["runs"]) or 0) for q in group),
            "query_count": len(queries),
            "answered_count": len(ok),
            "matching_truth_count": sum(
                1 for q in compared
                if isinstance(q["max_relative_error"], (int, float)) and q["max_relative_error"] <= 1e-6
                and not q["missing_groups"] and not q["extra_groups"] and not q["differing_text_cells"]),
            "compared_count": len(compared),
            "total_hot_seconds": sum(q["hot_min_seconds"] or 0 for q in ok),
            "geomean_hot_seconds": geomean([q["hot_min_seconds"] for q in ok]),
            "speedup_over_baseline": geomean([q["speedup_over_baseline"] for q in ok]),
            "max_relative_error": largest_error([q["max_relative_error"] for q in compared]),
            "median_relative_error": median([q["max_relative_error"] for q in compared]),
            "peak_memory_bytes": largest_error([q["peak_memory_bytes"] for q in ok]),
            "data_size_bytes": sum(count(t["data_size_bytes"]) or 0 for t in load) or None,
            "load_seconds": sum(load_seconds) if load_seconds else None,
            "ingest_samples_per_second": None,
            "median_query_ms": None,
            "p99_query_ms": None,
            "cpu_seconds": None,
            "query_cpu_seconds": None,
            "ingest_cpu_seconds": None,
            "ingest_cpu_seconds_one_instance": None,
            "cpu_and_memory_comparable": None,
            "query_time": group[0].get("query_time") or "harness_wall",
            "disk_bytes": None,
            "decision_agreement": {},
            "queries": queries,
        }


def instance_totals(measured):
    instances = measured.get("per instance") or [measured]
    rates = finite([i.get("insert samples per second") for i in instances])
    disks = finite([i.get("disk bytes") for i in instances])
    peaks = finite([i.get("peak resident bytes") for i in instances])
    return {
        "instances": len(instances),
        "ingest_samples_per_second": min(rates) if rates else None,
        "disk_bytes": sum(disks) if disks else None,
        "peak_memory_bytes": sum(peaks) if peaks else None,
    }


def comparable(trials):
    flags = [(d.get("cost comparison") or {}).get("cpu and memory comparable") for _, d, _, _ in trials]
    return None if None in flags else all(flags)


def names(value):
    return sorted(value) if isinstance(value, dict) else list(value or [])


def periodic(index_path):
    with open(index_path) as file:
        runs = json.load(file)
    groups = {}
    for run in runs:
        details = run["details"]
        arm = run["run_id"].split("-systems-bulk-", 1)[-1].split("-trial")[0]
        for system, measured in (details.get("systems") or {}).items():
            exact = system in EXACT_PERIODIC_SYSTEMS
            key = (run["use_case"], system, "exact" if exact else arm)
            groups.setdefault(key, []).append((run, details, measured, exact))
    for (use_case, system, configuration), trials in groups.items():
        run, details, _, exact = trials[0]
        reasons = {} if exact else (details.get("unsupported") or {})
        totals = [instance_totals(m) for _, _, m, _ in trials]
        errors = {}
        for _, d, _, ex in trials:
            source = {q: (v or {}).get("max relative error") for q, v in (d.get("victoriametrics_vs_truth") or {}).items()} \
                if ex else (d.get("max_relative_error") or {})
            for query, value in source.items():
                errors.setdefault(query, []).append(value)
        unsupported = sorted({n for _, _, m, _ in trials for n in names(m.get("unsupported"))})
        plans = (details.get("exact_plans") if exact else details.get("plans")) or {}
        queries = [{
            "query": query,
            "text": text,
            "status": "unsupported" if query in unsupported else "ok",
            "reason": reasons.get(query) if query in unsupported else None,
            "plan": plans.get(query),
            "max_relative_error": largest_error(errors.get(query, [])),
        } for query, text in (details.get("promql") or {}).items()]
        agreement = {}
        if not exact:
            for _, d, _, _ in trials:
                for rule, values in (d.get("fidelity") or {}).items():
                    agreement.setdefault(rule, []).append(values.get("agreement"))
        yield {
            "schema_version": SCHEMA_VERSION,
            "benchmark": "periodic",
            "workload": use_case,
            "system": system,
            "configuration": configuration,
            "mode": "exact" if exact else "approximate",
            "baseline": None if exact else "VictoriaMetrics/exact",
            "version": None if exact else details.get("backend_rev"),
            "build_profile": details.get("write mode"),
            "options": {} if exact else (details.get("arm") or {}),
            "machine": None,
            "harness_version": None,
            "trials": len(trials),
            "instances": max(t["instances"] for t in totals),
            "runs_per_query": None,
            "query_count": len(queries),
            "answered_count": sum(1 for q in queries if q["status"] == "ok"),
            "matching_truth_count": None,
            "compared_count": None,
            "total_hot_seconds": None,
            "geomean_hot_seconds": None,
            "speedup_over_baseline": None,
            "max_relative_error": largest_error([q["max_relative_error"] for q in queries]),
            "median_relative_error": median([q["max_relative_error"] for q in queries]),
            "peak_memory_bytes": median([t["peak_memory_bytes"] for t in totals]),
            "data_size_bytes": None,
            "load_seconds": None,
            "ingest_samples_per_second": median([t["ingest_samples_per_second"] for t in totals]),
            "median_query_ms": median([m.get("median query ms") for _, _, m, _ in trials]),
            "p99_query_ms": median([m.get("p99 query ms") for _, _, m, _ in trials]),
            "cpu_seconds": median([m.get("cpu seconds") for _, _, m, _ in trials]),
            "query_cpu_seconds": median([m.get("query cpu seconds") for _, _, m, _ in trials]),
            "ingest_cpu_seconds": median([m.get("ingest cpu seconds") for _, _, m, _ in trials]),
            "ingest_cpu_seconds_one_instance": median([m.get("largest instance ingest cpu seconds",
                                                             m.get("ingest cpu seconds"))
                                                       for _, _, m, _ in trials]),
            "cpu_and_memory_comparable": comparable(trials),
            "query_time": None,
            "disk_bytes": median([t["disk_bytes"] for t in totals]),
            "decision_agreement": {rule: median(values) for rule, values in agreement.items()},
            "queries": queries,
        }


def periodic_speedups(records):
    exact = {(r["workload"]): r for r in records if r["benchmark"] == "periodic" and r["mode"] == "exact"}
    for record in records:
        if record["benchmark"] == "periodic" and record["mode"] == "approximate":
            reference = exact.get(record["workload"])
            if reference and reference["median_query_ms"] and record["median_query_ms"]:
                record["speedup_over_baseline"] = reference["median_query_ms"] / record["median_query_ms"]


def main():
    parser = argparse.ArgumentParser(
        description=DESCRIPTION, epilog=EPILOG, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    parser.add_argument("--data", action="append", default=[], metavar="DATA_DIRECTORY")
    parser.add_argument("--one-shot", action="append", default=[], metavar="RUN_DIRECTORY")
    parser.add_argument("--periodic", action="append", default=[], metavar="INDEX_JSON")
    parser.add_argument("--output", default="system-leaderboard/public/data/all.jsonl")
    parser.add_argument("--format", choices=("jsonl", "json"), default="jsonl",
                        help="jsonl: one record per line, as the web leaderboard reads; json: one array, as "
                             "the Grafana dashboards read [jsonl]")
    args = parser.parse_args()
    one_shot_runs = list(args.one_shot)
    periodic_indexes = list(args.periodic)
    for data in args.data:
        one_shot_runs += sorted(os.path.dirname(p) for p in glob.glob(os.path.join(data, "one-shot", "*", "one-shot-summary.csv")))
        index = os.path.join(data, "phase3", "runs", "index.json")
        if os.path.isfile(index):
            periodic_indexes.append(index)
    if not one_shot_runs and not periodic_indexes:
        sys.exit("no results found; give --data, --one-shot or --periodic")
    records = []
    for run_directory in one_shot_runs:
        records.extend(one_shot(run_directory))
    for index in periodic_indexes:
        records.extend(periodic(index))
    periodic_speedups(records)
    records.sort(key=lambda r: (r["benchmark"], r["workload"], r["mode"] != "exact", r["system"], r["configuration"]))
    os.makedirs(os.path.dirname(os.path.abspath(args.output)), exist_ok=True)
    with open(args.output, "w") as file:
        if args.format == "json":
            json.dump(records, file, sort_keys=True)
        else:
            for record in records:
                file.write(json.dumps(record, sort_keys=True))
                file.write("\n")
    print(f"{len(records)} records to {args.output}")


if __name__ == "__main__":
    main()
