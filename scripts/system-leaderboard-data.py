#!/usr/bin/env python3
import argparse
import csv
import glob
import json
import math
import os
import re
import statistics
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import leaderboard_catalog  # noqa: E402

SCHEMA_VERSION = 3

DESCRIPTION = "Write the system leaderboard's data files from saved approxbench benchmark-external outputs."

EPILOG = """\
--data          a data directory as scripts/leaderboard-data.sh packs it: one-shot/<run>/ for each
                one-shot run directory, phase3/runs/index.json for the use cases on systems and
                spec/<name>/ for each directory of --spec summaries
--one-shot      a run directory of scripts/one-shot-workload.sh after one-shot-report: its
                one-shot-summary.csv, one-shot-tables.csv and results/<engine>/*.one-shot.json
--periodic      the runs/index.json scripts/use_cases/run_use_case_on_systems.py writes
--spec-summary  an <arm>-summary.json run_use_case_on_systems.py --spec writes

Every line of the records file is one record: one system in one configuration on one workload,
with its per-query results under "queries". The catalog file beside it holds the query sets (what
is compared with what, which answers are the truth, which measurements are pending) and the
display names and descriptions, merged from the leaderboard.json each result directory carries
(scripts/leaderboard_catalog.py), or made from scripts/leaderboard-catalog.json for a directory
without one. A record takes its mode and its reference from its query set; a measurement its
query set marks pending is left out. Nothing is rerun; only saved results are read.
"""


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


def largest(values):
    values = finite(values)
    return max(values) if values else None


def machine_text(machine):
    if not machine:
        return None
    memory = machine.get("memory_kib")
    memory = f", {memory / 1024 / 1024:.0f} GiB {machine.get('memory_type', '')}".rstrip() if memory else ""
    return f"{machine.get('cpu_model')}, {machine.get('logical_cores')} logical cores{memory}, {machine.get('os')}"


def query_seconds(row, which):
    query = row.get(f"{which}_query_seconds")
    return number(query) if query is not None else number(row[f"{which}_wall_seconds"])


def answers_of(reference):
    return f"{reference} answers" if reference else None


def summary_truth(run_directory):
    path = os.path.join(run_directory, "one-shot-summary.md")
    if not os.path.isfile(path):
        return None
    with open(path) as file:
        match = re.search(r"^Accuracy against (\S+?)\.?(?:\s|$)", file.read(), re.MULTILINE)
    return match.group(1) if match else None


def one_shot(run_directory, query_sets):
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
        key = f"{system}/{configuration}"
        declared = query_sets.get(f"one-shot/{group[0]['workload']}") or {}
        participant = (declared.get("participants") or {}).get(key) or {}
        exact = participant.get("mode", "exact" if configuration == "exact" else "approximate") == "exact"
        baseline = None if exact else participant.get("reference")
        result = results.get((system, configuration), {})
        texts = {q["id"]: q.get("sql") for q in result.get("queries", [])}
        baseline_key = tuple(baseline.split("/", 1)) if baseline else None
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
                "cpu_seconds": number(r.get("hot_median_harness_cpu_seconds"))
                if r.get("cpu_and_memory_source") else None,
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
            "mode": "exact" if exact else "approximate",
            "baseline": baseline,
            "error_reference": truth_text(declared) or answers_of(summary_truth(run_directory)),
            "version": (result.get("engine") or {}).get("version"),
            "build_profile": (result.get("engine") or {}).get("build_profile"),
            "options": {k: v for k, v in (result.get("configuration_options") or {}).items()
                        if k not in ("database", "connection", "url", "program", "python")},
            "machine": machine_text(result.get("machine")),
            "harness_version": result.get("harness_version"),
            "trials": 1,
            "instances": 1,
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
            "largest_instance_peak_memory_bytes": None,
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
        "largest_instance_peak_memory_bytes": max(peaks) if peaks else None,
    }


def comparable(trials):
    flags = [(d.get("cost comparison") or {}).get("cpu and memory comparable") for _, d, _, _, _ in trials]
    return None if None in flags else all(flags)


def names(value):
    return sorted(value) if isinstance(value, dict) else list(value or [])


def truth_text(declared):
    return declared.get("truth_description") or declared.get("truth")


def participant_of(query_sets, benchmark, workload, key):
    declared = query_sets.get(f"{benchmark}/{workload}") or {}
    return declared, (declared.get("participants") or {}).get(key) or {}


def latency(measured, field):
    common = measured.get("latency over the queries both systems asked") or {}
    return common.get(field, measured.get(field))


def query_latencies(runs_directory, run_id):
    path = os.path.join(runs_directory, run_id, "low_level.json")
    if not os.path.isfile(path):
        return {}
    with open(path) as file:
        rows = json.load(file)
    out = {}
    for row in rows:
        if row.get("metric") == "query_latency" and row.get("unit") == "s":
            labels = row.get("labels") or {}
            out.setdefault((labels.get("arm"), labels.get("query")), []).append(row["value"] * 1000)
    return out


def periodic(index_path, query_sets):
    runs_directory = os.path.dirname(index_path)
    with open(index_path) as file:
        runs = json.load(file)
    groups = {}
    for run in runs:
        details = run["details"]
        reference, _ = leaderboard_catalog.periodic_roles(details)
        arm = leaderboard_catalog.arm_name(run)
        for system, measured in (details.get("systems") or {}).items():
            exact = system == reference
            key = (run["use_case"], system, "exact" if exact else arm)
            groups.setdefault(key, []).append((run, details, measured, exact, reference))
    for (use_case, system, configuration), trials in groups.items():
        run, details, _, exact, reference = trials[0]
        declared, participant = participant_of(query_sets, "periodic", use_case, f"{system}/{configuration}")
        exact = participant.get("mode", "exact" if exact else "approximate") == "exact"
        baseline = None if exact else participant.get("reference", f"{reference}/exact")
        reasons = {} if exact else (details.get("unsupported") or {})
        totals = [instance_totals(m) for _, _, m, _, _ in trials]
        errors = {}
        latencies = {}
        for r, d, _, ex, _ in trials:
            source = {q: (v or {}).get("max relative error")
                      for q, v in (d.get("reference_vs_truth") or d.get("victoriametrics_vs_truth") or {}).items()} \
                if ex else (d.get("max_relative_error") or {})
            for query, value in source.items():
                errors.setdefault(query, []).append(value)
            for (role, query), values in query_latencies(runs_directory, r["run_id"]).items():
                if role == ("exact" if ex else "approx"):
                    latencies.setdefault(query, []).extend(values)
        unsupported = sorted({n for _, _, m, _, _ in trials for n in names(m.get("unsupported"))})
        plans = (details.get("exact_plans") if exact else details.get("plans")) or {}
        queries = [{
            "query": query,
            "text": text,
            "status": "unsupported" if query in unsupported else "ok",
            "reason": reasons.get(query) if query in unsupported else None,
            "plan": plans.get(query),
            "max_relative_error": largest_error(errors.get(query, [])),
            "median_query_ms": median(latencies.get(query, [])),
        } for query, text in (details.get("promql") or {}).items()]
        agreement = {}
        if not exact:
            for _, d, _, _, _ in trials:
                for rule, values in (d.get("fidelity") or {}).items():
                    agreement.setdefault(rule, []).append(values.get("agreement"))
        yield {
            "schema_version": SCHEMA_VERSION,
            "benchmark": "periodic",
            "workload": use_case,
            "system": system,
            "configuration": configuration,
            "mode": "exact" if exact else "approximate",
            "baseline": baseline,
            "error_reference": truth_text(declared),
            "version": None if exact else details.get("backend_rev"),
            "build_profile": details.get("write mode"),
            "options": {} if exact else (details.get("arm") or {}),
            "machine": machine_text(details.get("machine")),
            "harness_version": details.get("harness_version"),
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
            "largest_instance_peak_memory_bytes": median([t["largest_instance_peak_memory_bytes"] for t in totals]),
            "data_size_bytes": None,
            "load_seconds": None,
            "ingest_samples_per_second": median([t["ingest_samples_per_second"] for t in totals]),
            "median_query_ms": median([latency(m, "median query ms") for _, _, m, _, _ in trials]),
            "p99_query_ms": median([latency(m, "p99 query ms") for _, _, m, _, _ in trials]),
            "cpu_seconds": median([m.get("cpu seconds") for _, _, m, _, _ in trials]),
            "query_cpu_seconds": median([m.get("query cpu seconds") for _, _, m, _, _ in trials]),
            "ingest_cpu_seconds": median([m.get("ingest cpu seconds") for _, _, m, _, _ in trials]),
            "ingest_cpu_seconds_one_instance": median([m.get("largest instance ingest cpu seconds",
                                                             m.get("ingest cpu seconds"))
                                                       for _, _, m, _, _ in trials]),
            "cpu_and_memory_comparable": comparable(trials),
            "query_time": None,
            "disk_bytes": median([t["disk_bytes"] for t in totals]),
            "decision_agreement": {rule: median(values) for rule, values in agreement.items()},
            "queries": queries,
        }


def instance_query_ms(measured):
    out = {}
    for instance in measured.get("per instance") or []:
        asked = instance.get("queries") or []
        if len(asked) == 1:
            out[asked[0]] = instance.get("median query ms")
    return out


def spec(summary_paths, query_sets):
    groups = {}
    for path in summary_paths:
        with open(path) as file:
            summary = json.load(file)
        reference, candidate = leaderboard_catalog.summary_roles(summary)
        arm = leaderboard_catalog.summary_arm(path, summary)
        workload = leaderboard_catalog.spec_workload(summary)
        for system in (reference, candidate):
            exact = system == reference
            key = (workload, system, "exact" if exact else arm)
            groups.setdefault(key, []).append((summary, exact, reference, candidate))
    for (workload, system, configuration), trials in groups.items():
        summary, exact, reference, candidate = trials[0]
        declared, participant = participant_of(query_sets, "periodic", workload, f"{system}/{configuration}")
        exact = participant.get("mode", "exact" if exact else "approximate") == "exact"
        baseline = None if exact else participant.get("reference", f"{reference}/exact")
        measured = [(s.get("systems") or {}).get(system) or {} for s, _, _, _ in trials]
        totals = [instance_totals(m) for m in measured]
        errors, latencies, status, reasons, plans = {}, {}, {}, {}, {}
        for s, m in zip((t[0] for t in trials), measured):
            fallback_ms = instance_query_ms(m)
            for query, row in (s.get("per query") or {}).items():
                own = row.get(system) or {}
                if exact:
                    supported = "unsupported" not in own
                else:
                    supported = bool(own.get("supported"))
                    agreement = own.get(f"answers against {reference}") or {}
                    errors.setdefault(query, []).append(agreement.get("max relative error"))
                    if own.get("plan"):
                        plans[query] = own["plan"]
                if not supported:
                    status[query] = "unsupported"
                    reasons[query] = own.get("reason") or own.get("unsupported")
                elif own.get("failed"):
                    status.setdefault(query, "failed")
                    reasons.setdefault(query, str(own["failed"]))
                else:
                    status.setdefault(query, "ok")
                value = own.get("median query ms", fallback_ms.get(query))
                if value is not None:
                    latencies.setdefault(query, []).append(value)
        queries = [{
            "query": query,
            "text": row.get("promql"),
            "status": status.get(query, "ok"),
            "reason": reasons.get(query),
            "plan": plans.get(query),
            "max_relative_error": None if exact else largest_error(errors.get(query, [])),
            "median_query_ms": median(latencies.get(query, [])),
        } for query, row in (summary.get("per query") or {}).items()]
        deployment = summary.get(f"{candidate} deployment") or {}
        yield {
            "schema_version": SCHEMA_VERSION,
            "benchmark": "periodic",
            "workload": workload,
            "system": system,
            "configuration": configuration,
            "mode": "exact" if exact else "approximate",
            "baseline": baseline,
            "error_reference": truth_text(declared) or answers_of(reference),
            "version": None if exact else summary.get("backend_rev"),
            "build_profile": summary.get("write mode"),
            "options": {} if exact else deployment,
            "machine": machine_text(summary.get("machine")),
            "harness_version": summary.get("harness_version"),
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
            "max_relative_error": None if exact else largest_error([q["max_relative_error"] for q in queries]),
            "median_relative_error": None if exact else median([q["max_relative_error"] for q in queries]),
            "peak_memory_bytes": median([t["peak_memory_bytes"] for t in totals]),
            "largest_instance_peak_memory_bytes": median([t["largest_instance_peak_memory_bytes"] for t in totals]),
            "data_size_bytes": None,
            "load_seconds": None,
            "ingest_samples_per_second": median([t["ingest_samples_per_second"] for t in totals]),
            "median_query_ms": median([latency(m, "median query ms") for m in measured]),
            "p99_query_ms": median([latency(m, "p99 query ms") for m in measured]),
            "cpu_seconds": median([m.get("cpu seconds") for m in measured]),
            "query_cpu_seconds": median([m.get("query cpu seconds") for m in measured]),
            "ingest_cpu_seconds": median([m.get("ingest cpu seconds") for m in measured]),
            "ingest_cpu_seconds_one_instance": median([m.get("largest instance ingest cpu seconds",
                                                             m.get("ingest cpu seconds")) for m in measured]),
            "cpu_and_memory_comparable": (lambda flags: None if None in flags else all(flags))(
                [(s.get("cost comparison") or {}).get("cpu and memory comparable") for s, _, _, _ in trials]),
            "query_time": None,
            "disk_bytes": median([t["disk_bytes"] for t in totals]),
            "decision_agreement": {},
            "queries": queries,
        }


PENDING_FIELDS = {
    "time": ("total_hot_seconds", "geomean_hot_seconds", "speedup_over_baseline", "median_query_ms",
             "p99_query_ms"),
    "cpu": ("cpu_seconds", "query_cpu_seconds", "ingest_cpu_seconds", "ingest_cpu_seconds_one_instance"),
    "memory": ("peak_memory_bytes", "largest_instance_peak_memory_bytes"),
    "accuracy": ("max_relative_error", "median_relative_error", "matching_truth_count", "compared_count"),
    "decision": ("decision_agreement",),
}
PENDING_QUERY_FIELDS = {
    "time": ("first_run_seconds", "hot_min_seconds", "hot_median_seconds", "hot_min_engine_seconds",
             "speedup_over_baseline", "median_query_ms"),
    "cpu": ("cpu_seconds",),
    "memory": ("peak_memory_bytes",),
    "accuracy": ("max_relative_error", "missing_groups", "extra_groups", "differing_text_cells"),
}


def withhold_pending(records, query_sets):
    pending = {}
    for record in records:
        _, participant = participant_of(query_sets, record["benchmark"], record["workload"],
                                        f"{record['system']}/{record['configuration']}")
        record["pending"] = sorted(participant.get("pending") or [])
        pending[(record["benchmark"], record["workload"], f"{record['system']}/{record['configuration']}")] = \
            set(record["pending"])
    for record in records:
        own = set(record["pending"])
        reference = pending.get((record["benchmark"], record["workload"], record["baseline"]), set())
        for measurement in own:
            for field in PENDING_FIELDS.get(measurement, ()):
                record[field] = {} if field == "decision_agreement" else None
            for query in record["queries"]:
                for field in PENDING_QUERY_FIELDS.get(measurement, ()):
                    if field in query:
                        query[field] = None
        if "time" in reference:
            record["speedup_over_baseline"] = None
            for query in record["queries"]:
                if "speedup_over_baseline" in query:
                    query["speedup_over_baseline"] = None


def periodic_speedups(records):
    exact = {(r["workload"], f"{r['system']}/{r['configuration']}"): r
             for r in records if r["benchmark"] == "periodic" and r["mode"] == "exact"}
    for record in records:
        if record["benchmark"] == "periodic" and record["mode"] == "approximate":
            reference = exact.get((record["workload"], record["baseline"]))
            if reference and reference["median_query_ms"] and record["median_query_ms"]:
                record["speedup_over_baseline"] = reference["median_query_ms"] / record["median_query_ms"]


def directory_catalog(directory, make):
    sidecar = leaderboard_catalog.read_sidecar(directory)
    if sidecar.get("query_sets"):
        return sidecar.get("catalog") or {}, sidecar["query_sets"]
    return make()


def main():
    parser = argparse.ArgumentParser(
        description=DESCRIPTION, epilog=EPILOG, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    parser.add_argument("--data", action="append", default=[], metavar="DATA_DIRECTORY")
    parser.add_argument("--one-shot", action="append", default=[], metavar="RUN_DIRECTORY")
    parser.add_argument("--periodic", action="append", default=[], metavar="INDEX_JSON")
    parser.add_argument("--spec-summary", action="append", default=[], metavar="SUMMARY_JSON")
    parser.add_argument("--output", default="system-leaderboard/public/data/all.jsonl")
    parser.add_argument("--catalog-output", metavar="CATALOG_JSON",
                        help="where to write the merged catalog [catalog.json beside --output]")
    parser.add_argument("--texts", action="append", default=[], metavar="CATALOG_JSON",
                        help="repeatable; more names and descriptions for result directories without "
                             "leaderboard.json, over scripts/leaderboard-catalog.json")
    parser.add_argument("--format", choices=("jsonl", "json"), default="jsonl",
                        help="jsonl: one record per line, as the web leaderboard reads; json: one array, as "
                             "the Grafana dashboards read [jsonl]")
    args = parser.parse_args()
    one_shot_runs = list(args.one_shot)
    periodic_indexes = list(args.periodic)
    spec_summaries = list(args.spec_summary)
    for data in args.data:
        one_shot_runs += sorted(os.path.dirname(p) for p in glob.glob(os.path.join(data, "one-shot", "*", "one-shot-summary.csv")))
        index = os.path.join(data, "phase3", "runs", "index.json")
        if os.path.isfile(index):
            periodic_indexes.append(index)
        spec_summaries += sorted(glob.glob(os.path.join(data, "spec", "*", "*-summary.json")))
    if not one_shot_runs and not periodic_indexes and not spec_summaries:
        sys.exit("no results found; give --data, --one-shot, --periodic or --spec-summary")
    texts = leaderboard_catalog.load_texts(args.texts)
    catalog = leaderboard_catalog.empty_catalog()
    query_sets = {}

    def declare(found):
        leaderboard_catalog.merge_catalogs(catalog, found[0])
        leaderboard_catalog.merge_query_sets(query_sets, found[1])
        return found[1]

    records = []
    for run_directory in one_shot_runs:
        declared = declare(directory_catalog(run_directory, lambda: leaderboard_catalog.one_shot_catalog(
            run_directory, summary_truth(run_directory), texts)))
        records.extend(one_shot(run_directory, declared))
    for index in periodic_indexes:
        declared = declare(directory_catalog(
            os.path.dirname(index), lambda: leaderboard_catalog.use_case_catalog(index, texts)))
        records.extend(periodic(index, declared))
    by_directory = {}
    for path in spec_summaries:
        by_directory.setdefault(os.path.dirname(os.path.abspath(path)), []).append(path)
    for directory, paths in by_directory.items():
        declared = declare(directory_catalog(directory, lambda: leaderboard_catalog.spec_catalog(paths, texts)))
        records.extend(spec(paths, declared))
    withhold_pending(records, query_sets)
    periodic_speedups(records)
    catalog["query_sets"] = query_sets
    records.sort(key=lambda r: (r["benchmark"], r["workload"], r["mode"] != "exact", r["system"], r["configuration"]))
    os.makedirs(os.path.dirname(os.path.abspath(args.output)), exist_ok=True)
    with open(args.output, "w") as file:
        if args.format == "json":
            json.dump(records, file, sort_keys=True)
        else:
            for record in records:
                file.write(json.dumps(record, sort_keys=True))
                file.write("\n")
    catalog_output = args.catalog_output or os.path.join(os.path.dirname(os.path.abspath(args.output)), "catalog.json")
    with open(catalog_output, "w") as file:
        json.dump(catalog, file, indent=1, sort_keys=True)
    print(f"{len(records)} records to {args.output}; catalog to {catalog_output}")


if __name__ == "__main__":
    main()
