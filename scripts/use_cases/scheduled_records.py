#!/usr/bin/env python3

import argparse
import glob
import json
import os
import sys
import time

RECORDS = os.path.join("scheduled", "records.json")
SCOPE_RESULT = "scope-result.json"


def read_json(path):
    with open(path) as f:
        return json.load(f)


def write_json(path, value):
    with open(path, "w") as f:
        json.dump(value, f, indent=1)


def is_summary(summary):
    return isinstance(summary, dict) and "requests" in summary


def latency_rows(system, summary):
    if not is_summary(summary):
        return []
    return [{"system": system, "class": g["class"], "kind": g["kind"], "requests": g["requests"],
             "answered": g["answered"], "failed": g["failed"], "median_ms": g["wall_ms_median"],
             "p90_ms": g["wall_ms_p90"], "p99_ms": g["wall_ms_p99"], "max_ms": g["wall_ms_max"],
             "server_cpu_ms": g.get("server_cpu_ms_sum")} for g in summary["by_class_and_kind"]]


def write_rows(system, summary):
    if not is_summary(summary):
        return []
    return [{"system": system, "phase": phase, "writes": totals["writes"], "samples": totals["samples"],
             "wall_s": totals["wall_ns"] / 1e9,
             "server_cpu_s": None if totals.get("server_cpu_ns") is None else totals["server_cpu_ns"] / 1e9}
            for phase, totals in (("before the first request", summary["writes_before_first_request"]),
                                  ("after the first request", summary["writes_after_first_request"]))]


def network_rows(system, summary):
    if not is_summary(summary):
        return []
    rows = [{"system": system, "machine": n["machine"], "interface": n["interface"],
             "received_bytes": n["received_bytes"], "sent_bytes": n["sent_bytes"],
             "received_bytes_per_second": n["received_bytes_per_second"],
             "sent_bytes_per_second": n["sent_bytes_per_second"]} for n in summary.get("network", [])]
    seconds = summary["wall_seconds"]
    per_second = (lambda b: None if b is None or not seconds else b / seconds)
    harness = [("query requests", summary.get("request_bytes") or {})]
    for phase in ("writes_before_first_request", "writes_after_first_request"):
        totals = summary[phase]
        harness.append((phase.replace("_", " "), {"sent_bytes": totals.get("sent_bytes"),
                                                   "received_bytes": totals.get("received_bytes")}))
    for name, moved in harness:
        if moved.get("sent_bytes") is None and moved.get("received_bytes") is None:
            continue
        rows.append({"system": system, "machine": "harness", "interface": name,
                     "received_bytes": moved.get("received_bytes"), "sent_bytes": moved.get("sent_bytes"),
                     "received_bytes_per_second": per_second(moved.get("received_bytes")),
                     "sent_bytes_per_second": per_second(moved.get("sent_bytes"))})
    return rows


def why_not_run(summary):
    if isinstance(summary, dict) and len(summary) == 1:
        detail = next(iter(summary.values()))
        if isinstance(detail, dict) and ("error" in detail or "reason" in detail):
            return detail.get("error", detail.get("reason"))
    return summary


def total_row(system, summary):
    if not is_summary(summary):
        return {"system": system, "stopped_because": f"did not run: {why_not_run(summary)}"}
    memory = (summary.get("server_memory_after") or {}).get("current_bytes")
    cpu = summary.get("server_cpu_ns_whole_run")
    footprint = summary.get("footprint")
    return {"system": system, "requests": summary["requests"], "answered": summary["answered"],
            "failed": summary["failed"], "wall_s": summary["wall_seconds"],
            "server_cpu_s": None if cpu is None else cpu / 1e9, "server_memory_after_bytes": memory,
            "held_bytes": None if footprint is None else footprint["view_bytes"] + footprint["raw_retained_bytes"],
            "samples_not_written": summary["samples_not_written"], "not_sent": summary.get("not_sent", 0),
            "stopped_through_ms": (summary.get("stopped") or {}).get("written_through_ms"),
            "stopped_because": (summary.get("stopped") or {}).get("error"),
            "harness_kept_time": summary.get("harness_kept_time"),
            "harness_write_late_p99_ms": summary.get("harness_write_late_ms_p99"),
            "harness_request_late_p99_ms": summary.get("harness_request_late_ms_p99"),
            "queued_p99_ms": summary.get("queued_ms_p99"),
            "data_behind_requests": summary.get("data_behind_requests"),
            "data_behind_p99_ms": summary.get("data_behind_ms_p99")}


def agreement_row(group, a):
    # Results saved before these counts existed compared every request that both answered.
    return {"group": group, "requests": a["requests"], "both_answered": a["both_answered"],
            "compared": a.get("compared", a["both_answered"]),
            "reference_before_data_written": a.get("reference_before_data_written", 0),
            "candidate_before_data_written": a.get("candidate_before_data_written", 0),
            "identical": a["identical_answers"], "candidate_failed": a["candidate_failed"],
            "reference_failed": a["reference_failed"], "points": a["points"], "exact_points": a["exact_points"],
            "missing_points": a["missing_points"], "extra_points": a["extra_points"],
            "unbounded_error_points": a["unbounded_error_points"], "median_relative_error": a["relative_error_median"], "p99_relative_error": a["relative_error_p99"],
            "max_relative_error": a["relative_error_max"], "window_before_data": a["window_before_data"]}


def part_system(candidate, number):
    return f"{candidate} part {number}"


def part_rows(candidate, parts):
    rows = []
    for number, summary in enumerate(parts or [], start=1):
        system = part_system(candidate, number)
        if isinstance(summary, dict) and "skipped" in summary:
            rows.append({"system": system, "stopped_because": summary["skipped"]})
        else:
            rows.append(total_row(system, summary))
    return rows


def asapquery_arm(asapquery):
    planning = asapquery.get("planning")
    return {"planning": planning,
            "not_planned": None if planning is None else sum(outcome != "planned" for outcome in planning.values()),
            "candidate": {"system": asapquery["system"], "summary": asapquery["summary"], "parts": None},
            "comparison": asapquery.get("comparison"), "destinations": asapquery.get("destinations")}


def records_of(workload, result, started):
    out = []
    reference_system = result["reference"]["system"]
    reference = result["reference"]["summary"]
    arms = list(result["arms"].items())
    if result.get("asapquery"):
        arms.append(("asapquery", asapquery_arm(result["asapquery"])))
    for arm, arm_result in arms:
        candidate_system = (arm_result.get("candidate") or {}).get("system")
        candidate = (arm_result.get("candidate") or {}).get("summary")
        parts = (arm_result.get("candidate") or {}).get("parts") or []
        systems_run = ([(reference_system, reference), (candidate_system, candidate)] +
                       [(part_system(candidate_system, number), summary)
                        for number, summary in enumerate(parts, start=1)])
        comparison = arm_result.get("comparison") or {}
        record = {"benchmark": "scheduled", "workload": workload, "scope": result["scope"], "arm": arm,
                  "run_id": f"{workload}-{result['scope']}-{arm}-{started}", "start": started,
                  "settings": result["settings"], "requests": result["requests"], "planning": arm_result["planning"],
                  "not_planned": arm_result["not_planned"],
                  "latency": [row for system, summary in systems_run for row in latency_rows(system, summary)],
                  "writes": [row for system, summary in systems_run for row in write_rows(system, summary)],
                  "network": [row for system, summary in systems_run for row in network_rows(system, summary)],
                  "totals": [total_row(reference_system, reference)] +
                            ([total_row(candidate_system, candidate)] if candidate else []) +
                            part_rows(candidate_system, parts),
                  "agreement": ([agreement_row("all", comparison["overall"]),
                                 agreement_row("windows inside the data", comparison["without_window_before_data"])] +
                                [agreement_row(group, a) for group, a in comparison["by_class_and_kind"].items()])
                  if comparison else [],
                  "failures": [{"side": side, "kind": kind, "requests": count}
                               for side, kinds in comparison.get("failures", {}).items()
                               for kind, count in kinds.items()]}
        if "destinations" in arm_result:
            record["destinations"] = arm_result["destinations"]
        out.append(record)
    return out


def append_records(path, records):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    existing = read_json(path) if os.path.exists(path) else []
    ids = {r["run_id"] for r in records}
    write_json(path, [r for r in existing if r["run_id"] not in ids] + records)


def written_at(path):
    return time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(os.path.getmtime(path)))


def scope_result_records(path):
    result = read_json(path)
    workload = result["workload"]["name"][:-len(result["scope"]) - 1]
    return records_of(workload, result, written_at(path))


def adapters_of(run, workload, arm):
    cells = os.path.join(glob.escape(run), "results", "*", f"{glob.escape(workload)}__{glob.escape(arm)}.cell.json")
    return sorted(os.path.basename(os.path.dirname(path)) for path in glob.glob(cells))


def outcome(run, adapter, workload, arm):
    base = os.path.join(run, "results", adapter, f"{workload}__{arm}")
    if os.path.exists(base + ".scheduled.json"):
        return read_json(base + ".scheduled.json")
    if os.path.exists(base + ".cell.json"):
        return read_json(base + ".cell.json")["outcome"]
    return None


def planning(run, arm, workload):
    for directory in ("start-plans", "plans"):
        base = os.path.join(run, directory, arm, workload)
        if os.path.exists(base + ".plan.json"):
            return {"planned": True, "plan": os.path.relpath(base + ".plan.json", run)}
        if os.path.exists(base + ".no-plan.json"):
            return {"planned": False, "why": read_json(base + ".no-plan.json")["reason"]}
    return None


def run_directory_records(run):
    comparison = read_json(os.path.join(run, "comparison.json"))
    truth = comparison.get("truth")
    if not truth or truth.count("/") != 1:
        raise SystemExit(f"{run}: the comparison names no truth arm, so no arm was compared")
    truth_adapter, truth_arm = truth.split("/")
    settings = {"speed": comparison.get("speed"), **(comparison.get("schedule") or {})}
    out = []
    for path in sorted(glob.glob(os.path.join(glob.escape(run), "schedules", "*.json"))):
        workload = os.path.splitext(os.path.basename(path))[0]
        result = {"scope": workload, "settings": settings, "requests": read_json(path)["requests"],
                  "reference": {"system": truth, "summary": outcome(run, truth_adapter, workload, truth_arm)},
                  "arms": {}}
        compared = os.path.join(run, "scheduled-comparisons")
        times = []
        for arm in comparison["arms"]:
            for adapter in adapters_of(run, workload, arm["arm"]):
                name = f"{adapter}/{arm['arm']}"
                if name == truth or name in result["arms"]:
                    continue
                comparison_file = os.path.join(compared, f"{workload}__{adapter}__{arm['arm']}.comparison.json")
                candidate = {"system": name, "summary": outcome(run, adapter, workload, arm["arm"]), "parts": None}
                result["arms"][name] = {"planning": planning(run, arm["arm"], workload), "not_planned": None,
                                        "candidate": candidate}
                if os.path.exists(comparison_file):
                    result["arms"][name]["comparison"] = read_json(comparison_file)
                    times.append(comparison_file)
        if result["arms"]:
            out += records_of(comparison["name"], result, written_at(max(times, key=os.path.getmtime))
                              if times else written_at(path))
    return out


def saved_records(path):
    if os.path.isdir(path) and os.path.exists(os.path.join(path, "comparison.json")):
        return run_directory_records(path)
    if os.path.isdir(path):
        path = os.path.join(path, SCOPE_RESULT)
    return scope_result_records(path)


def main(argv=None):
    parser = argparse.ArgumentParser(
        description="Write the rows of the scheduled workload dashboard from saved comparisons: each candidate "
                    "arm's run, its reference's run and their request-by-request comparison, added to "
                    f"{RECORDS} under --grafana-data; it starts no system and runs no query"
    )
    parser.add_argument("saved", nargs="+",
                        help="a run directory asapbench system-bench run wrote for a comparison of workloads with "
                             "a schedule (its truth arm is the reference), or a schedule's directory, or its "
                             f"{SCOPE_RESULT}, that run_scheduled_on_systems.py wrote")
    parser.add_argument("--grafana-data", required=True, help=f"the Grafana data directory; {RECORDS} is under it")
    args = parser.parse_args(argv)
    records = [record for path in args.saved for record in saved_records(path)]
    append_records(os.path.join(args.grafana_data, RECORDS), records)
    print(f"{len(records)} records added to {os.path.join(args.grafana_data, RECORDS)}", file=sys.stderr)


if __name__ == "__main__":
    main()
