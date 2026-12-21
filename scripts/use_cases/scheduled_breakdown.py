#!/usr/bin/env python3
"""Per system of scheduled runs: requests answered, latency percentiles, total latency, server CPU and peak memory
(also per component), and where a system spends more time than the reference: each request's latency minus the
reference's latency of the same request, summed by query trait.

    scheduled_breakdown.py OUT.json --reference RUN --run NAME=RUN... [--queries queries.jsonl]
        [--scope-dir DIR]... [--wide-series 300]

RUN is a run's results base: <run folder>/results/<engine>/<workload>__<variant> (without .scheduled.json).
--scope-dir is a scope's run folder; its schedule-described.json gives the query texts, and its ASAPQuery output
(if any) how many requests ASAPQuery answered itself or forwarded.

Traits, in this order (a request counts in the first that applies): failed on the system; the first request of its
query; a query whose reference answer has more than --wide-series series; a window longer than one day; the rest.
"""

import argparse
import collections
import json
import os
import re
import statistics
import subprocess

import asapquery_system

DURATION = re.compile(r"\[(\d+)([smhdwy])(?::[^\]]*)?\]")
UNIT_MS = {"s": 1000, "m": 60_000, "h": 3_600_000, "d": 86_400_000, "w": 604_800_000, "y": 31_536_000_000}
DAY_MS = 86_400_000


def window_ms(text):
    """The longest range in a PromQL text, in ms; 0 without one."""
    return max((int(n) * UNIT_MS[u] for n, u in DURATION.findall(text)), default=0)


def zstd_lines(path):
    if not os.path.exists(path):
        return []
    return subprocess.run(["zstd", "-dc", path], capture_output=True, check=True).stdout.splitlines()


def requests_of(base):
    rows = {}
    for line in zstd_lines(base + ".requests.jsonl.zst"):
        r = json.loads(line)
        response = r.get("response") or {}
        rows[r["index"]] = {"query": r["query"], "answered": r["outcome"] == "answered",
                            "ms": r.get("wall_ns", 0) / 1e6, "series": len(response.get("series") or [])}
    return rows


def percentile(values, share):
    if not values:
        return None
    values = sorted(values)
    position = (len(values) - 1) * share
    low = int(position)
    high = min(low + 1, len(values) - 1)
    return values[low] + (values[high] - values[low]) * (position - low)


def peak_memory(base):
    """The highest memory the per-second samples saw: the whole server and each component. The summary's own peak
    needs memory.peak, which kernels before 5.19 do not have."""
    whole, components = None, collections.defaultdict(int)
    for line in zstd_lines(base + ".server-cpu-by-second.jsonl.zst"):
        second = json.loads(line)
        if second.get("server_memory_bytes") is not None:
            whole = max(whole or 0, second["server_memory_bytes"])
        for name, bytes_ in (second.get("component_memory_bytes") or {}).items():
            components[name] = max(components[name], bytes_)
    return whole, dict(components)


def totals(base, rows):
    with open(base + ".scheduled.json") as f:
        summary = json.load(f)
    answered = [r["ms"] for r in rows.values() if r["answered"]]
    peak, component_peaks = peak_memory(base)
    after = summary.get("server_memory_after") or {}
    before_first = summary.get("writes_before_first_request") or {}
    return {"requests": len(rows), "answered": len(answered), "failed": len(rows) - len(answered),
            "latency_ms": {"p50": percentile(answered, .5), "p90": percentile(answered, .9),
                           "p99": percentile(answered, .99), "max": max(answered, default=None)},
            "total_latency_answered_s": sum(answered) / 1000,
            "total_latency_all_s": sum(r["ms"] for r in rows.values()) / 1000,
            "server_cpu_s": (summary.get("server_cpu_ns_whole_run") or 0) / 1e9,
            "server_cpu_writes_before_first_request_s": (before_first.get("server_cpu_ns") or 0) / 1e9,
            "writes_before_first_request_wall_s": (before_first.get("wall_ns") or 0) / 1e9,
            "peak_memory_bytes": after.get("lifetime_peak_bytes") or peak,
            "peak_memory_sampled_bytes": peak, "component_peak_memory_sampled_bytes": component_peaks,
            "components": summary.get("server_components"), "harness_kept_time": summary.get("harness_kept_time"),
            "samples_not_written": summary.get("samples_not_written")}


def query_texts(paths, scope_dirs):
    texts = {}
    for path in paths:
        with open(path) as f:
            for line in f:
                q = json.loads(line)
                texts[q["id"]] = next((t["text"] for t in q["texts"] if t["language"] == "PromQl"), "")
    for directory in scope_dirs:
        with open(os.path.join(directory, "schedule-described.json")) as f:
            for entry in json.load(f)["queries"]:
                texts.setdefault(entry["id"], asapquery_system.promql_text(entry) or "")
    return texts


def asapquery_destinations(scope_dirs):
    out = {}
    for directory in scope_dirs:
        result_path = os.path.join(directory, "scope-result.json")
        recorded = {}
        if os.path.exists(result_path):
            with open(result_path) as f:
                recorded = (json.load(f).get("asapquery") or {}).get("destinations") or {}
        logs = os.path.join(directory, "asapquery-output")
        if not recorded and os.path.isdir(logs):
            with open(os.path.join(directory, "schedule-described.json")) as f:
                recorded = asapquery_system.destinations(logs, json.load(f))
        out.update(recorded)
    return out


def breakdown(reference, rows, texts, wide_series):
    series = collections.defaultdict(list)
    first = {}
    for index in sorted(reference):
        series[reference[index]["query"]].append(reference[index]["series"])
        first.setdefault(reference[index]["query"], index)
    median_series = {q: statistics.median(v) for q, v in series.items()}
    traits = collections.defaultdict(lambda: {"queries": set(), "requests": 0, "extra_s": 0.0})
    per_query = collections.defaultdict(lambda: {"requests": 0, "failed": 0, "total_ms": 0.0,
                                                 "reference_total_ms": 0.0})
    for index, r in rows.items():
        ref = reference.get(index)
        if ref is None:
            continue
        q = r["query"]
        if not r["answered"]:
            trait = "failed on the system"
        elif first.get(q) == index:
            trait = "first request of its query"
        elif median_series.get(q, 0) > wide_series:
            trait = f"answer has more than {wide_series} series"
        elif window_ms(texts.get(q, "")) > DAY_MS:
            trait = "window longer than one day"
        else:
            trait = "the rest"
        traits[trait]["queries"].add(q)
        traits[trait]["requests"] += 1
        traits[trait]["extra_s"] += (r["ms"] - ref["ms"]) / 1000
        row = per_query[q]
        row["requests"] += 1
        row["failed"] += not r["answered"]
        row["total_ms"] += r["ms"]
        row["reference_total_ms"] += ref["ms"]
    return ({trait: {"queries": len(v["queries"]), "requests": v["requests"], "extra_s": v["extra_s"]}
             for trait, v in traits.items()},
            {q: {**v, "window_ms": window_ms(texts.get(q, "")), "reference_series": median_series.get(q)}
             for q, v in per_query.items()})


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("out")
    parser.add_argument("--reference", required=True)
    parser.add_argument("--run", action="append", default=[], help="NAME=RUN; repeatable")
    parser.add_argument("--queries", action="append", default=[])
    parser.add_argument("--scope-dir", action="append", default=[])
    parser.add_argument("--wide-series", type=int, default=300)
    args = parser.parse_args(argv)
    runs = [("reference", args.reference)] + [tuple(run.split("=", 1)) for run in args.run]
    texts = query_texts(args.queries, args.scope_dir)
    rows = {name: requests_of(base) for name, base in runs}
    result = {"systems": {name: totals(base, rows[name]) for name, base in runs}, "breakdown": {}, "per_query": {}}
    for name, _ in runs[1:]:
        result["breakdown"][name], result["per_query"][name] = breakdown(rows["reference"], rows[name], texts,
                                                                         args.wide_series)
    destinations = asapquery_destinations(args.scope_dir)
    if destinations:
        result["asapquery_destinations"] = {
            "queries": dict(collections.Counter("+".join(sorted(d)) or "never asked" for d in destinations.values())),
            "requests": dict(sum((collections.Counter(d) for d in destinations.values()), collections.Counter())),
            "per_query": destinations}
    with open(args.out, "w") as f:
        json.dump(result, f, indent=1)


if __name__ == "__main__":
    main()
