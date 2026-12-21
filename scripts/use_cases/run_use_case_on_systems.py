#!/usr/bin/env python3

import argparse
import hashlib
import json
import os
import re
import shutil
import signal
import socket
import statistics
import subprocess
import sys
import threading
import time
import urllib.error
import urllib.parse
import urllib.request

sys.path.insert(0, os.path.join(os.path.dirname(os.path.dirname(os.path.abspath(__file__))), "dataset_tools"))
sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.abspath(__file__))))

import bounds
import cases
import data_root
import leaderboard_catalog
import run_use_case as in_process
import scenario
from approx_rows import row, write_run

REPO = in_process.REPO
VICTORIAMETRICS = "VictoriaMetrics"
BACKEND = "ASAPQuery-backend"
NAMES = {"victoriametrics": VICTORIAMETRICS, "asapquery-backend": BACKEND}
PLANNED = {"asapquery-backend"}
NOT_MEASURED = "not measured"
SPEC_ARM = "noraw"
REFERENCE_ARM = "noraw"
BACKEND_ENV = "ASAPQUERY_BACKEND_DIR"
BACKEND_SYSTEM_FILE = os.path.join(REPO, "systems", "asapquery-backend.yaml")
BACKEND_BINARIES = ("control_plane", "data_plane")
READY_SECONDS = 60


def raw_retained(arm):
    return "noraw" not in arm.split("-")


def backend_arms(case):
    return [arm for arm in case["arms"] if "noraw" in arm.split("-")]


def requirements(query, max_error, failure_probability):
    if max_error is None:
        return {}
    accuracy = {"max_error": max_error, "failure_probability": failure_probability}
    if query.get("accuracy_metric"):
        accuracy["accuracy_metric"] = query["accuracy_metric"]
    return {"accuracy": accuracy}


def rows_per_second(metric):
    if "label_from_value" in metric:
        streams = 1
    elif "import" in metric:
        streams = metric["planned_series_count"]
    else:
        return sum(1000.0 / g.get("sample_interval_ms", metric["sample_interval_ms"]) * g.get("count", 1)
                   for g in metric["series"])
    return streams * 1000.0 / metric["sample_interval_ms"]


def series_count(metric):
    return metric.get("planned_series_count") or sum(g.get("count", 1) for g in metric["series"])


def planned_sample_interval(metric):
    if "label_from_value" in metric:
        return metric["sample_interval_ms"] * series_count(metric)
    return metric["sample_interval_ms"]


def workload(spec, queries, max_error, failure_probability):
    sources = {}
    for metric in spec["metrics"]:
        source = {"series_count": series_count(metric), "sample_interval": planned_sample_interval(metric)}
        if "max_distinct_per_evaluation" in metric:
            source["max_distinct_per_evaluation"] = metric["max_distinct_per_evaluation"]
        if metric.get("non_negative"):
            source["column_signs"] = {"value": "non_negative"}
        sources[metric["name"]] = source
    return {
        "query_workload": {
            "language": "promql",
            "repeating_queries": [{
                "query": cases.promql(q),
                "demand": {"fixed_interval_at": {"interval": q["evaluation_interval_ms"], "evaluation_phase": 0}},
                "requirements": requirements(q, max_error, failure_probability),
                "predictability": {"predictable": {"known_at": None}},
            } for q in queries],
        },
        "data_workload": {
            "arrival": {"ingesting": {"rows_per_second": sum(rows_per_second(m) for m in spec["metrics"])}},
            "sources": sources,
        },
    }


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def directory_bytes(path):
    total = 0
    for root, _, files in os.walk(path):
        for name in files:
            try:
                total += os.path.getsize(os.path.join(root, name))
            except OSError:
                pass
    return total


def get(url, timeout=5):
    with urllib.request.urlopen(url, timeout=timeout) as response:
        return response.status, response.read().decode()


def own_cgroup_available():
    if sys.platform != "linux" or not shutil.which("systemd-run"):
        return False
    probe = subprocess.run(["systemd-run", "--user", "--scope", "--quiet", "true"], capture_output=True)
    return probe.returncode == 0


class Server:
    def __init__(self, name, cmd, ready_url, log, own_cgroup, slice_=None):
        self.name, self.ready_url = name, ready_url
        self.companions, self.data_directories = [], []
        if own_cgroup:
            cmd = ["systemd-run", "--user", "--scope", "--quiet", "--collect"] + \
                ([f"--slice={slice_}"] if slice_ else []) + cmd
        print("$ " + " ".join(cmd), file=sys.stderr)
        self.log = open(log, "w")
        self.started = time.monotonic()
        self.proc = subprocess.Popen(cmd, stdout=self.log, stderr=subprocess.STDOUT)
        deadline = time.monotonic() + READY_SECONDS
        while True:
            if self.proc.poll() is not None:
                self.log.close()
                with open(log) as f:
                    tail = f.read()[-2000:]
                raise RuntimeError(f"{name} exited with {self.proc.returncode} before it was ready: {tail}")
            try:
                if get(ready_url, timeout=1)[0] == 200:
                    break
            except (urllib.error.URLError, ConnectionError, OSError):
                pass
            if time.monotonic() > deadline:
                self.proc.kill()
                raise RuntimeError(f"{name} was not ready within {READY_SECONDS} s")
            time.sleep(0.1)
        self.cgroup_directory = self.cgroup_of(self.proc.pid) if own_cgroup else None

    @staticmethod
    def cgroup_of(pid):
        with open(f"/proc/{pid}/cgroup") as f:
            for line in f:
                if line.startswith("0::"):
                    return "/sys/fs/cgroup" + line[3:].strip()
        raise RuntimeError(f"process {pid} is in no cgroup v2 group")

    def stop(self):
        self.proc.send_signal(signal.SIGTERM)
        self.proc.wait()
        self.log.close()
        for companion in self.companions:
            companion.stop()


def use_case_label(spec):
    return cases.use_case_of(spec)


def workload_name(query_id):
    name = re.sub(r"[^A-Za-z0-9._-]+", "-", query_id)
    return re.sub(r"_{2,}", "_", name).strip("-.") or "query"


def run_directory(path, spec, queries, variant, name):
    shutil.rmtree(path, ignore_errors=True)
    for sub in ("workloads", "data", "plans", "results"):
        os.makedirs(os.path.join(path, sub))
    os.makedirs(os.path.join(path, "plans", variant))
    with open(os.path.join(path, "plans", variant, "variant.json"), "w") as f:
        json.dump({"substitutions_allowed": True, "plans": False}, f)
    return added_workload(path, spec, queries, name)


def added_workload(path, spec, queries, name):
    name = workload_name(name)
    with open(os.path.join(path, "workloads", f"{name}.json"), "w") as f:
        json.dump({**spec, "name": name, "queries": list(queries), "each_query_from_own_window": True}, f)
    return name


def workloads_directory(path, spec, groups, variant):
    (first, queries), rest = groups[0], groups[1:]
    names = [run_directory(path, spec, queries, variant, first)]
    names += [added_workload(path, spec, members, name) for name, members in rest]
    return [(name, members) for name, (_, members) in zip(names, groups)]


def interval_groups(name, queries):
    by_interval = {}
    for q in queries:
        by_interval.setdefault(q["evaluation_interval_ms"], []).append(q)
    if len(by_interval) == 1:
        return [(name, list(queries))]
    return [(f"{name}-every-{interval}ms", members) for interval, members in by_interval.items()]


def benchmark_external(args, engine, path, flags, server):
    cmd = [args.approxbench, "system-bench", "periodic-queries", "--run-directory", path, "--system", engine,
           "--warmup-runs", "0", "--runs", "1", "--max-core-busy", str(args.max_core_busy),
           "--data-root", args.data_root] + flags
    if server.cgroup_directory:
        cmd += ["--server-cgroup-directory", server.cgroup_directory]
    elif "--victoriametrics-deployment" not in flags:
        cmd += ["--cpu-and-memory", "not-measured"]
    if args.speed is not None:
        cmd += ["--speed", str(args.speed)]
    print("$ " + " ".join(cmd), file=sys.stderr)
    subprocess.run(cmd, check=True, stdout=subprocess.DEVNULL)


def read_json(path):
    with open(path) as f:
        return json.load(f)


def cell_of(path, engine, workload_name_, variant):
    results = os.path.join(path, "results", engine)
    cell = read_json(os.path.join(results, f"{workload_name_}__{variant}.cell.json"))
    outcome = cell["outcome"]
    if outcome == "Ran":
        return read_json(os.path.join(results, f"{workload_name_}__{variant}.json")), None
    if "NoPlan" in outcome:
        return None, {"unsupported": outcome["NoPlan"]["reason"]}
    return None, {"failed": outcome["NotRun"]["error"]}


def engine_run_record(path, engine):
    results = os.path.join(path, "results", engine)
    records = sorted(f for f in os.listdir(results) if f.startswith("engine-run-") and f.endswith(".json")) \
        if os.path.isdir(results) else []
    return read_json(os.path.join(results, records[-1])) if records else {}


def harness_fields(*documents):
    return {key: next((d[key] for d in documents if d and d.get(key) is not None), None)
            for key in ("harness_version", "machine")}


def threshold_of(query):
    return None if query.get("threshold") is None else float(query["threshold"])


def answered_query(query, result):
    answers, costs, not_finite = [], [], 0
    for (time_ms, by_query), job in zip(result["answers"], result["evaluate"]):
        if query["id"] not in by_query:
            continue
        pairs = by_query[query["id"]]
        for labels, value in pairs:
            if value is None:
                not_finite += 1
            else:
                answers.append({"time": time_ms, "series": labels, "value": value})
        cost = {"time": time_ms, "series_returned": len(pairs)}
        query_wall_ns = job["median"].get("report", {}).get("query_wall_ns", {})
        if query["id"] in query_wall_ns:
            cost["query_seconds"] = query_wall_ns[query["id"]] / 1e9
        costs.append(cost)
    return {"id": query["id"], "promql": cases.promql(query), "unit": query.get("unit", ""),
            "threshold": threshold_of(query), "evaluations": len(costs), "failed_evaluations": 0,
            "failures": [], "not_finite_answers": not_finite, "costs": costs, "answers": answers}


def unanswered_query(query, why):
    return {"id": query["id"], "promql": cases.promql(query), "unit": query.get("unit", ""),
            "threshold": threshold_of(query), "evaluations": 0, "failed_evaluations": 0,
            "failures": [why["failed"]] if "failed" in why else [], "not_finite_answers": 0, "costs": [], **why}


def unsupported_query(query, reason):
    return unanswered_query(query, {"unsupported": reason})


def failed_queries(document):
    return {q["id"]: q["failed"] for q in document["queries"] if "failed" in q}


def write_stats(results):
    ran = [r for r in results if r]
    samples = ran[0]["ingested_samples"] if ran else 0
    ingested = sum(r["ingested_samples"] for r in ran)
    seconds = sum(job["median"]["wall_ns"] for r in ran for job in r["ingest"]) / 1e9
    return {"samples": samples, "requests": None, "compressed_bytes": None, "retries": None,
            "speed": None, "batch_samples": None, "send_seconds": seconds, "barrier_seconds": None,
            "barriers": None, "samples_per_second": ingested / seconds if seconds else None,
            "max_lag_seconds": None, "status": None, "cells": len(ran)}


def evaluation_steps(result):
    if not result:
        return []
    return [{"time": time_ms, "step seconds": job["median"]["wall_ns"] / 1e9, "queries": sorted(by_query)}
            for (time_ms, by_query), job in zip(result["answers"], result["evaluate"])]


def asked_document(spec, system, queries, outcome, speed, record=None):
    result, why = outcome
    out = [answered_query(q, result) if result else unanswered_query(q, why) for q in queries]
    stats = write_stats([result])
    stats["speed"] = speed
    return {"schema_version": 1, "use_case": use_case_label(spec), "system": system, "samples": stats["samples"],
            "run_seconds": None, "write": stats, "queries": out, "evaluation steps": evaluation_steps(result),
            **harness_fields(record)}


def failed_together(members, outcome):
    return len(members) > 1 and outcome[1] is not None and "failed" in outcome[1]


def failed_alone(document, members, outcome):
    why = outcome[1] or {}
    if len(members) == 1 and f"query {members[0]['id']}: " in why.get("failed", ""):
        document["queries"][0]["failed_evaluations"] = 1
    return document


def asked_cells(spec, system, cells, speed, record=None):
    if not cells:
        return asked_document(spec, system, [], (None, None), speed, record)
    documents = [failed_alone(asked_document(spec, system, members, outcome, speed, record), members, outcome)
                 for members, outcome in cells]
    if len(documents) == 1:
        return documents[0]
    stats = write_stats([outcome[0] for _, outcome in cells])
    stats["speed"] = speed
    by_id = {q["id"]: q for document in documents for q in document["queries"]}
    return {**documents[0], "samples": stats["samples"], "write": stats,
            "queries": [by_id[q["id"]] for q in spec["queries"] if q["id"] in by_id],
            "evaluation steps": [step for document in documents for step in document["evaluation steps"]]}


def scored(args, spec_path, document, exact_path, out):
    answers = out.replace(".json", "-answers.json")
    with open(answers, "w") as f:
        json.dump(document, f)
    cmd = [args.approxbench, "system-bench", "score-answers", "--workload", spec_path, "--answers", answers, "--exact",
           exact_path, "--output", out, "--data-root", args.data_root]
    print("$ " + " ".join(cmd), file=sys.stderr)
    subprocess.run(cmd, check=True)
    return read_json(out)


def scored_if_exact(args, spec_path, document, exact_path, out):
    if exact_path:
        return scored(args, spec_path, document, exact_path, out)
    with open(out, "w") as f:
        json.dump(document, f)
    return document


def unanswered_document(spec, system, unsupported):
    return {"schema_version": 1, "use_case": use_case_label(spec), "system": NAMES[system], "samples": 0,
            "run_seconds": None, "write": None, "evaluation steps": [],
            "queries": [unsupported_query(q, unsupported[q["id"]]) for q in spec["queries"]]}


def milliseconds(what, seconds):
    ordered = sorted(seconds)
    return {f"mean {what} ms": statistics.fmean(seconds) * 1e3, f"median {what} ms": ordered[len(ordered) // 2] * 1e3,
            f"p99 {what} ms": ordered[min(len(ordered) - 1, int(0.99 * len(ordered)))] * 1e3}


def latency(document):
    seconds = [c["query_seconds"] for q in document["queries"] if "unsupported" not in q for c in q["costs"]
               if "query_seconds" in c]
    steps = document.get("evaluation steps", [])
    out = {}
    if seconds:
        out.update(milliseconds("query", seconds))
        out["evaluations"] = len(seconds)
    if steps:
        out.update(milliseconds("evaluation step", [step["step seconds"] for step in steps]))
        out["evaluation steps"] = len(steps)
        out["queries per evaluation step"] = statistics.fmean(len(s["queries"]) for s in steps)
        out["an evaluation step asks"] = "every query due at that time, one after another"
    return out


def harness_measurements(results):
    ran = [r for r in results if r]
    sources = sorted({r["cpu_source"] for r in ran})
    measured = bool(ran) and NOT_MEASURED not in sources
    cpu = [r.get("server_cpu_ns_whole_arm") for r in ran]
    after = [r.get("server_memory_after") for r in ran]
    peaks = [m["lifetime_peak_bytes"] for m in after if m and m.get("lifetime_peak_bytes") is not None]
    step_cpu = lambda kind: sum(job["median"]["process_cpu_ns"] for r in ran for job in r[kind]) / 1e9
    return {"cpu and memory": ", ".join(sources) if ran else None,
            "cpu seconds": sum(cpu) / 1e9 if measured and None not in cpu else None,
            "ingest cpu seconds": step_cpu("ingest") if measured else None,
            "query cpu seconds": step_cpu("evaluate") if measured else None,
            "peak resident bytes": max(peaks) if measured and peaks else None,
            "resident bytes at end": after[-1]["current_bytes"] if measured and after and after[-1] else None,
            "harness thread pinned": not any("NotPinned" in job["marks"] for r in ran
                                             for job in r["ingest"] + r["evaluate"])}


def system_summary(asked, results, disk_bytes=None):
    stats = asked["write"]
    out = {"insert samples per second": stats["samples_per_second"], "samples": stats["samples"],
           "write seconds": stats["send_seconds"], "visibility seconds": stats["barrier_seconds"],
           "write retries": stats["retries"], "disk bytes": disk_bytes,
           "max replay lag seconds": stats.get("max_lag_seconds"), "data writes": stats.get("cells")}
    out.update(harness_measurements(results))
    out.update(latency(asked))
    out["unsupported"] = {q["id"]: q["unsupported"] for q in asked["queries"] if "unsupported" in q}
    out["failed"] = failed_queries(asked)
    out["failed evaluations"] = {q["id"]: q["failed_evaluations"] for q in asked["queries"]
                                 if q["failed_evaluations"] and "unsupported" not in q}
    return out


def queries_asked(document):
    return sorted(q["id"] for q in document["queries"] if "unsupported" not in q) if document else []


def latency_over(document, ids):
    seconds = [c["query_seconds"] for q in document["queries"] if q["id"] in ids and "unsupported" not in q
               for c in q.get("costs", []) if "query_seconds" in c]
    return milliseconds("query", seconds) if seconds else {}


def cost_comparison(names, documents, summaries):
    asked = [queries_asked(document) for document in documents]
    both = sorted(set(asked[0]) & set(asked[1]))
    for document, summary, ids in zip(documents, summaries, asked):
        summary["queries asked"] = ids
        if document:
            summary["latency over the queries both systems asked"] = latency_over(document, set(both))
    comparable = asked[0] == asked[1]
    return {"queries both systems asked": both,
            "cpu and memory comparable": comparable,
            "cpu and memory": "cover the same queries on both systems" if comparable else
            f"not comparable: {names[0]} asked {', '.join(asked[0]) or 'no query'} and {names[1]} asked "
            f"{', '.join(asked[1]) or 'no query'}; each system's CPU and memory are read over its whole run, so "
            "they cover different queries"}


def merged_exact(reference, truth, name=VICTORIAMETRICS):
    truth_by_id = {q["id"]: q for q in truth["queries"]}
    queries, sources = [], {}
    for q in reference["queries"]:
        if "unsupported" in q:
            queries.append({**truth_by_id[q["id"]], "costs": []})
            sources[q["id"]] = f"the in-process exact plan: {name} does not support the query"
        elif "failed" in q:
            queries.append(q)
            sources[q["id"]] = f"none: {name} failed while running: {q['failed']}"
        else:
            queries.append(q)
            sources[q["id"]] = name
    return {**reference, "queries": queries}, sources


def truth_errors(reference):
    out = {}
    for q in reference["queries"]:
        compared = [a["exact_plan"]["relative_error"] for a in q.get("answers", []) if "exact_plan" in a]
        errors = [e for e in compared if e is not None]
        if compared:
            out[q["id"]] = {"max relative error": "inf" if len(errors) < len(compared) else max(errors),
                            "answers differing": sum(e > 1e-9 for e in errors) + len(compared) - len(errors),
                            "answers": len(compared)}
    return out


def truth_check_fields(reference, name):
    out = {"reference_vs_truth": truth_errors(reference)}
    if name == VICTORIAMETRICS:
        out["victoriametrics_vs_truth"] = out["reference_vs_truth"]
    return out


def reachable(dag, root):
    producers = {}
    for edge in dag.get("edges", []):
        producers.setdefault(edge["consumer"], []).append(edge["producer"])
    seen, stack = set(), [root]
    while stack:
        node = stack.pop()
        if node not in seen:
            seen.add(node)
            stack += producers.get(node, [])
    return seen


def is_materialized_view(node):
    scan = "Scan" in node["payload"].get("NonASAP", {})
    return isinstance(node.get("lifetime"), dict) and "AcrossEvaluations" in node["lifetime"] and not scan


def describe_backend_plan(plan, promql):
    dag = plan["dag"]
    root = dag["roots"][plan["query_texts"].index(promql)]
    nodes = [n for n in dag["nodes"] if n["id"] in reachable(dag, root)]
    found = []
    for node in nodes:
        if isinstance(node.get("parameters"), dict) and node["parameters"] not in found:
            found.append(node["parameters"])
    names = [f"{sketch} {json.dumps(parameters, separators=(',', ':'))}"
             for given in found for sketch, parameters in given.items()]
    views = sum(map(is_materialized_view, nodes))
    return f"{'; '.join(names) or 'exact'} ({views} materialized views)"


def control_plane(binary, spec, queries, arm, workdir, name, calls=None, timeout=None):
    max_error = in_process.max_error_of(arm)
    path = os.path.join(workdir, f"{name}-workload.json")
    with open(path, "w") as f:
        json.dump(workload(spec, queries, max_error, 0.01), f)
    capabilities = os.path.join(workdir, "capabilities.json")
    with open(capabilities, "w") as f:
        json.dump({"raw_data_retained": raw_retained(arm)}, f)
    out = os.path.join(workdir, f"{name}-plan.json")
    cmd = [binary, "--workload", path, "--deployment-capabilities", capabilities, "--out", out]
    if "ignore" in arm.split("-"):
        cmd.append("--ignore-accuracy-guarantees")
    log = os.path.join(workdir, f"{name}-control-plane.log")
    started = time.monotonic()
    timed_out = []
    with open(log, "w") as stderr:
        proc = subprocess.Popen(cmd, stdout=subprocess.DEVNULL, stderr=stderr)
        timer = None
        if timeout is not None:
            timer = threading.Timer(timeout, lambda: (timed_out.append(True), proc.kill()))
            timer.start()
        _, status, usage = os.wait4(proc.pid, 0)
        if timer is not None:
            timer.cancel()
    with open(log) as f:
        lines = f.read().strip().splitlines()
    os.remove(log)
    failed = bool(timed_out) or os.waitstatus_to_exitcode(status) != 0
    if calls is not None:
        calls.append({"name": name, "queries": len(queries), "planned": not failed, "timed out": bool(timed_out),
                      "seconds": time.monotonic() - started,
                      "peak resident bytes": usage.ru_maxrss * (1 if sys.platform == "darwin" else 1024),
                      "plan bytes": None if failed else os.path.getsize(out)})
    if timed_out:
        return None, f"planning did not finish in {timeout:g} s"
    if failed:
        return None, (lines or ["control plane failed"])[-1]
    with open(out) as f:
        return out, json.load(f)


def plan_groups(binary, spec, arm, workdir, calls=None, timeout=None):
    planned, plan = control_plane(binary, spec, spec["queries"], arm, workdir, arm, calls=calls, timeout=timeout)
    if planned:
        return [(planned, plan, list(spec["queries"]))], {}
    groups, unsupported = [], {}
    for q in spec["queries"]:
        path, result = control_plane(binary, spec, [q], arm, workdir, f"{arm}-{q['id']}", calls=calls)
        if path:
            groups.append((path, result, [q]))
        else:
            unsupported[q["id"]] = result
    if 1 < len(groups) < len(spec["queries"]):
        supported = [q for _, _, members in groups for q in members]
        planned, plan = control_plane(binary, spec, supported, arm, workdir, f"{arm}-supported", calls=calls,
                                      timeout=timeout)
        if planned:
            print(f"{arm}: {len(supported)} of {len(spec['queries'])} queries plan; they plan together, one "
                  "instance", file=sys.stderr)
            return [(planned, plan, supported)], unsupported
        print(f"{arm}: the {len(supported)} queries that plan alone do not plan together ({plan})",
              file=sys.stderr)
    if len(groups) > 1:
        print(f"{arm}: the queries do not plan together; {len(groups)} plan alone, one instance each",
              file=sys.stderr)
    return groups, unsupported


def query_costs(run_id, use_case, signal, query, arm):
    labels = {"use_case": use_case, "signal": signal, "query": query["id"], "arm": arm}
    return [row(c["time"], "low_level", run_id, labels, "query_latency", c["query_seconds"], "s")
            for c in query["costs"] if c.get("series_returned", 0) is not None and "query_seconds" in c]


def failure_rows(run_id, use_case, case, spec, exact_by_id, approx, failed):
    rows = []
    for q in approx["queries"]:
        if q["id"] not in failed:
            continue
        for arm, query in (("approx", q), ("exact", exact_by_id[q["id"]])):
            if "failed" in query:
                labels = {"use_case": use_case, "signal": case["signal"](q["id"]), "query": q["id"], "arm": arm}
                rows.append(row(spec["start_ms"], "low_level", run_id, labels, "failed_evaluations",
                                query.get("failed_evaluations", 0), "count"))
    return rows


def write_arm(data, case, run_id, exact, approx, unsupported, details, spec, candidate=BACKEND):
    use_case = exact["use_case"]
    exact_by_id = {q["id"]: q for q in exact["queries"]}
    rows, errors, relative, costs, planned, failed = [], [], [], [], [], {}
    for q in approx["queries"]:
        signal = case["signal"](q["id"])
        if q["id"] in unsupported:
            costs += query_costs(run_id, use_case, signal, exact_by_id[q["id"]], "exact")
            continue
        if "failed" in q or "failed" in exact_by_id[q["id"]]:
            failed[q["id"]] = q.get("failed") or exact_by_id[q["id"]]["failed"]
            costs += query_costs(run_id, use_case, signal, q, "approx")
            costs += query_costs(run_id, use_case, signal, exact_by_id[q["id"]], "exact")
            continue
        rows += in_process.query_rows(run_id, use_case, signal, exact_by_id[q["id"]], q)
        errors += in_process.rank_errors(run_id, use_case, signal, q)
        relative += in_process.relative_errors(run_id, use_case, signal, q)
        costs += query_costs(run_id, use_case, signal, q, "approx")
        costs += query_costs(run_id, use_case, signal, exact_by_id[q["id"]], "exact")
        planned.append(q)
    if not rows:
        if not costs and failed:
            write_run(data, run_id, use_case, failure_rows(run_id, use_case, case, spec, exact_by_id, approx, failed),
                      details, case["split"])
            print(f"{run_id}: every query that ran failed; only the failures written", file=sys.stderr)
            return
        if not costs:
            print(f"{run_id}: no query was asked; nothing written", file=sys.stderr)
            return
        write_run(data, run_id, use_case, costs, details, case["split"])
        print(f"{run_id}: no query answered by {candidate}; only costs written", file=sys.stderr)
        return
    if unsupported or failed:
        partial = case.get("supported_rules")
        if partial is None and unsupported:
            raise RuntimeError(f"{run_id}: {use_case} has no rules without {sorted(unsupported)}")
        if partial is None:
            write_run(data, run_id, use_case, rows + costs, details, case["split"])
            print(f"{run_id}: no decisions: {use_case} has no rules without the failed queries {failed}",
                  file=sys.stderr)
            return
        derived = partial(rows, planned)
    else:
        derived = case["derive"](rows, planned, bounds.PLAIN, None)
    derived += relative + errors
    scored_rows, scored_scenario = scenario.derive(run_id, spec, case.get("scenario_entity"), derived,
                                                   case.get("signals", case["signal"]))
    derived += scored_rows
    details["scenario"] = scored_scenario
    details["max_relative_error"] = in_process.max_relative_errors(derived)
    details["fidelity"] = in_process.headlines(derived)
    for signal, by_arm in details.get("scenario", {}).items():
        if signal in details["fidelity"]:
            details["fidelity"][signal]["fidelity"] += in_process.caught_text(by_arm)
    if "stage2" in case and not unsupported and not failed:
        details["stage2"] = case["stage2"](derived, errors)
    write_run(data, run_id, use_case, rows + derived + costs, details, case["split"])
    print(f"{run_id}: {len(planned)} queries, {len(unsupported)} not supported by {candidate}, {len(failed)} failed",
          file=sys.stderr)


def backend_source(backend_dir):
    build = os.path.dirname(os.path.dirname(os.path.abspath(backend_dir)))
    built_from = os.path.join(build, "source")
    return built_from if os.path.isdir(os.path.join(built_from, ".git")) else build


def backend_build_record(backend_dir):
    return os.path.join(os.path.dirname(os.path.dirname(os.path.abspath(backend_dir))), "build.txt")


def file_sha256(path):
    digest = hashlib.sha256()
    with open(path, "rb") as f:
        for block in iter(lambda: f.read(1 << 20), b""):
            digest.update(block)
    return digest.hexdigest()


def recorded_build(backend_dir):
    record = backend_build_record(backend_dir)
    if not os.path.exists(record):
        return None, []
    with open(record) as f:
        text = f.read()
    found = re.search(r"^commit ([0-9a-f]{40})$", text, re.M)
    if not found:
        return None, []
    unrecorded = []
    for binary in BACKEND_BINARIES:
        recorded = re.search(rf"^{binary}_sha256 ([0-9a-f]{{64}})$", text, re.M)
        path = os.path.join(backend_dir, binary)
        if not recorded or not os.path.isfile(path) or file_sha256(path) != recorded.group(1):
            unrecorded.append(binary)
    return found.group(1), unrecorded


def backend_commit(backend_dir):
    recorded, unrecorded = recorded_build(backend_dir)
    if recorded:
        return None if unrecorded else recorded
    repo = backend_source(backend_dir)
    if not os.path.isdir(os.path.join(repo, ".git")):
        return None
    proc = subprocess.run(["git", "-C", repo, "rev-parse", "HEAD"], capture_output=True, text=True)
    return proc.stdout.strip() or None


def pinned_backend_commit():
    with open(BACKEND_SYSTEM_FILE) as f:
        found = re.search(r"^\s*commit: ([0-9a-f]{40})$", f.read(), re.M)
    return found.group(1) if found else None


def backend_rev(backend_dir):
    repo = backend_source(backend_dir)
    commit = backend_commit(backend_dir)
    pin = None
    manifest = os.path.join(repo, "Cargo.toml")
    if os.path.exists(manifest):
        with open(manifest) as f:
            found = re.search(r'asap-planner = \{[^}]*rev = "([0-9a-f]+)"', f.read())
            pin = found.group(1) if found else None
    return (commit[:8] if commit else None), pin


def check_backend_pin(parser, args):
    if BACKEND not in (NAMES[args.reference], NAMES[args.candidate]):
        return
    unrecorded = recorded_build(args.backend_dir)[1]
    if unrecorded:
        parser.error(f"{os.path.join(args.backend_dir, unrecorded[0])} is not the {unrecorded[0]} "
                     f"{backend_build_record(args.backend_dir)} records: build it again with "
                     "approxbench system-bench install systems/asapquery-backend.yaml and pass --backend-dir "
                     "<its install directory>/target/release")
    pinned, commit = pinned_backend_commit(), backend_commit(args.backend_dir)
    accepted = getattr(args, "accept_backend_commit", None)
    if commit is None:
        print(f"cannot tell which commit the {BACKEND} in {args.backend_dir} is; this script writes the planner "
              f"input of {pinned[:8]}, the commit systems/asapquery-backend.yaml pins", file=sys.stderr)
    elif commit != pinned and accepted and commit.startswith(accepted.lower()):
        print(f"the {BACKEND} in {args.backend_dir} is {commit[:8]}, accepted by --accept-backend-commit; this script "
              f"writes the planner input of {pinned[:8]}", file=sys.stderr)
    elif commit != pinned:
        parser.error(f"the {BACKEND} in {args.backend_dir} is {commit[:8]}, but this script writes the planner input "
                     f"of {pinned[:8]}: build it with approxbench system-bench install systems/asapquery-backend.yaml "
                     f"and pass --backend-dir <its install directory>/target/release, or accept {commit[:8]} with "
                     "--accept-backend-commit")


def backend_pin_fields(args):
    if not getattr(args, "accept_backend_commit", None):
        return {}
    return {"backend_rev_accepted": args.accept_backend_commit, "backend_pinned_rev": pinned_backend_commit()[:8]}


def default_backend_dir():
    return os.environ.get(BACKEND_ENV) or os.path.join(os.path.dirname(REPO), "ASAPQuery-backend", "target",
                                                       "release")


def start_victoriametrics(args, workdir, name, slice_=None):
    data = os.path.join(workdir, f"{name}-data")
    shutil.rmtree(data, ignore_errors=True)
    port = free_port()
    url = f"http://127.0.0.1:{port}"
    server = Server(VICTORIAMETRICS, [args.victoriametrics, f"-storageDataPath={data}", "-retentionPeriod=100y",
                                      f"-httpListenAddr=127.0.0.1:{port}", "-loggerLevel=ERROR",
                                      *(getattr(args, "victoriametrics_flag", None) or [])],
                    url + "/health", os.path.join(workdir, f"{name}.log"), args.own_cgroup, slice_)
    return server, ["--victoriametrics-url", url], data


class ClusterTarget:
    cgroup_directory = None

    def stop(self):
        pass


def cluster_select_base(path, scope=None):
    deployment = read_json(path)
    entries = deployment["select_entry_points"]
    entry = next((e for e in entries if scope is not None and scope in e.get("scopes", [])), None)
    entry = entry or next((e for e in entries if not e.get("scopes")), None)
    if entry is None and scope is None and len(entries) == 1:
        entry = entries[0]
    if entry is None:
        raise SystemExit(f"{path}: no select entry point answers scope {scope}")
    return f"{entry['url'].rstrip('/')}/select/{deployment.get('tenant', 0)}/prometheus"


def victoriametrics_reference(args, workdir, name):
    deployment = getattr(args, "victoriametrics_deployment", None)
    if deployment:
        return ClusterTarget(), ["--victoriametrics-deployment", deployment], None, cluster_select_base(deployment)
    server, flags, data = start_victoriametrics(args, workdir, name)
    return server, flags, data, flags[1]


def start_backend(args, workdir, name, spec, plan, raw_store=False):
    port = free_port()
    url = f"http://127.0.0.1:{port}"
    views = os.path.join(workdir, f"{name}-views")
    shutil.rmtree(views, ignore_errors=True)
    slice_ = f"asapbenchrawstore{port}.slice" if raw_store and args.own_cgroup else None
    store = None
    if raw_store:
        store, store_flags, store_data = start_victoriametrics(args, workdir, f"{name}-raw-store", slice_)
        forward = ["--raw-store-url", store_flags[1]]
    else:
        forward = ["--no-forward"]
    try:
        server = Server(BACKEND, [os.path.join(args.backend_dir, "data_plane"), "--plan", plan, *forward,
                                  "--stream-start-ms", str(spec["start_ms"]), "--listen", f"127.0.0.1:{port}",
                                  "--view-dir", views, *(getattr(args, "backend_flag", None) or [])],
                        url + "/-/ready", os.path.join(workdir, f"{name}-data-plane.log"), args.own_cgroup, slice_)
    except RuntimeError:
        if store:
            store.stop()
        raise
    if store:
        server.companions.append(store)
        server.data_directories.append(store_data)
        if server.cgroup_directory:
            server.cgroup_directory = os.path.dirname(server.cgroup_directory)
    return server, ["--asapquery-backend-url", url], views


def victoriametrics_text(query):
    return next((t["text"] for t in query["texts"] if t["language"] == "MetricsQl"), cases.promql(query))


def refused_queries(url, queries, at_ms):
    refused = {}
    for q in queries:
        target = f"{url}/api/v1/query?" + urllib.parse.urlencode(
            {"query": victoriametrics_text(q), "time": f"{at_ms / 1000:.3f}", "nocache": "1"})
        try:
            get(target, timeout=60)
        except urllib.error.HTTPError as error:
            if not 400 <= error.code < 500:
                raise
            body = error.read().decode(errors="replace")
            try:
                refused[q["id"]] = json.loads(body).get("error") or body
            except ValueError:
                refused[q["id"]] = body
    return refused


def victoriametrics_cells(args, engine, workdir, name, spec, queries, alone=False):
    path = os.path.join(workdir, f"{name}-run")
    shutil.rmtree(path, ignore_errors=True)
    server, flags, data, query_base = victoriametrics_reference(args, workdir, name)
    try:
        refused = {} if alone else refused_queries(query_base, queries, spec.get("start_ms", 0))
        asked = [q for q in queries if q["id"] not in refused]
        groups = [(q["id"], [q]) for q in asked] if alone else interval_groups(name, asked)
        workloads = workloads_directory(path, spec, groups, "query-text") if asked else []
        if asked:
            benchmark_external(args, engine, path, flags, server)
        disk = directory_bytes(data) if data else None
    finally:
        server.stop()
    if data:
        disk = max(disk, directory_bytes(data))
        if not args.keep_data:
            shutil.rmtree(data, ignore_errors=True)
    cells = [(members, cell_of(path, engine, workload_, "query-text")) for workload_, members in workloads]
    return refused, cells, disk, engine_run_record(path, engine)


def ran_again(failed, where):
    out = [{"queries": [q["id"] for q in members], "failed": outcome[1]["failed"]} for members, outcome in failed]
    for together in out:
        print(f"{where}: queries {', '.join(together['queries'])} failed in one workload ({together['failed']}); "
              "running each of them alone", file=sys.stderr)
    return out


def run_unplanned(args, system, spec_path, spec, workdir, truth_path):
    engine = system
    name = engine
    refused, cells, disk, record = victoriametrics_cells(args, engine, workdir, name, spec, spec["queries"])
    together = [(members, outcome) for members, outcome in cells if failed_together(members, outcome)]
    rerun = ran_again(together, NAMES[system])
    if together:
        _, alone, alone_disk, record = victoriametrics_cells(args, engine, workdir, f"{name}-each-query", spec,
                                                             [q for members, _ in together for q in members],
                                                             alone=True)
        cells = [(members, outcome) for members, outcome in cells if not failed_together(members, outcome)] + alone
        disk = None if disk is None or alone_disk is None else max(disk, alone_disk)
    document = asked_cells(spec, NAMES[system], cells, args.speed, record)
    by_id = {q["id"]: q for q in document["queries"]}
    document["queries"] = [by_id[q["id"]] if q["id"] in by_id else unsupported_query(q, refused[q["id"]])
                           for q in spec["queries"]]
    document = scored_if_exact(args, spec_path, document, truth_path, os.path.join(workdir, f"{name}.json"))
    summary = system_summary(document, [outcome[0] for _, outcome in cells], disk)
    if rerun:
        summary["ran again one query per workload"] = rerun
    return document, summary


def backend_cell(args, system, spec, planned, queries, name, workdir, raw_store=False):
    path = os.path.join(workdir, f"{name}-run")
    workload_ = run_directory(path, spec, queries, name, name)
    server, flags, views = start_backend(args, workdir, name, spec, planned, raw_store=raw_store)
    directories = [views] + getattr(server, "data_directories", [])
    try:
        benchmark_external(args, system, path, flags, server)
        disk = sum(map(directory_bytes, directories))
    finally:
        server.stop()
    disk = max(disk, sum(map(directory_bytes, directories)))
    if not args.keep_data:
        for directory in directories:
            shutil.rmtree(directory, ignore_errors=True)
    return cell_of(path, system, workload_, name), disk, engine_run_record(path, system)


def data_plane_refusal(refused):
    lines = str(refused).strip().splitlines()
    return f"the data plane did not start with the plan: {lines[-1] if lines else refused}"


def run_group(args, system, spec_path, spec, planned, members, name, workdir, exact_path, raw_store=False):
    cells, together, disk, record = [], [], 0, None
    for part, queries in interval_groups(name, members):
        try:
            outcome, used, record = backend_cell(args, system, spec, planned, queries, part, workdir, raw_store)
        except RuntimeError as refused:
            return None, data_plane_refusal(refused)
        disk = max(disk, used)
        if not failed_together(queries, outcome):
            cells.append((queries, outcome))
            continue
        together += ran_again([(queries, outcome)], part)
        for q in queries:
            try:
                outcome, used, record = backend_cell(args, system, spec, planned, [q],
                                                     f"{part}-query-{workload_name(q['id'])}", workdir, raw_store)
            except RuntimeError as refused:
                outcome, used = (None, {"failed": data_plane_refusal(refused)}), 0
            disk = max(disk, used)
            cells.append(([q], outcome))
    document = asked_cells(spec, NAMES[system], cells, args.speed, record)
    document = scored_if_exact(args, spec_path, document, exact_path, os.path.join(workdir, f"{name}.json"))
    summary = system_summary(document, [outcome[0] for _, outcome in cells], disk)
    if together:
        summary["ran again one query per workload"] = together
    return document, summary


def merged_groups(spec, ran):
    if len(ran) == 1:
        return ran[0]
    by_id = {q["id"]: q for asked, _ in ran for q in asked["queries"]}
    asked = {**ran[0][0], "queries": [by_id[q["id"]] for q in spec["queries"] if q["id"] in by_id],
             "run_seconds": None, "write": None,
             "evaluation steps": [step for a, _ in ran for step in a.get("evaluation steps", [])],
             "groups": [{"queries": [q["id"] for q in a["queries"]], "write": a["write"],
                         "run_seconds": a["run_seconds"]} for a, _ in ran]}
    summaries = [s for _, s in ran]
    cpu = [s["cpu seconds"] for s in summaries]

    def total(key):
        values = [s.get(key) for s in summaries]
        return None if None in values else sum(values)

    def largest(key):
        values = [s.get(key) for s in summaries if s.get(key) is not None]
        return max(values) if values else None

    peaks = [s["peak resident bytes"] for s in summaries if s["peak resident bytes"] is not None]
    summary = {"instances": len(ran), "per instance": summaries,
               "data writes": sum(s.get("data writes") or 0 for s in summaries),
               "cpu seconds": None if None in cpu else sum(cpu),
               "ingest cpu seconds": total("ingest cpu seconds"),
               "largest instance ingest cpu seconds": largest("ingest cpu seconds"),
               "query cpu seconds": total("query cpu seconds"),
               "ingest cpu seconds are": f"every instance ingests the whole data, so the data was ingested "
                                         f"{len(ran)} times; the largest instance's is one ingest",
               "peak resident bytes": sum(peaks) if len(peaks) == len(summaries) else None,
               "largest instance peak resident bytes": max(peaks) if peaks else None,
               "peak resident bytes are": "the sum of every instance's peak, as a deployment runs the instances "
                                          "at the same time; the benchmark runs them one after another"}
    summary.update(latency(asked))
    summary["failed evaluations"] = {k: v for s in summaries for k, v in s["failed evaluations"].items()}
    summary["failed"] = failed_queries(asked)
    return asked, summary


def planner_summary(calls):
    if not calls:
        return {}
    return {"planner calls": len(calls), "planner timeouts": sum(1 for c in calls if c.get("timed out")),
            "planner seconds": sum(c["seconds"] for c in calls),
            "planner peak resident bytes": max(c["peak resident bytes"] for c in calls),
            "largest plan bytes": max((c["plan bytes"] or 0) for c in calls)}


def run_planned(args, system, spec_path, spec, arm, workdir, exact_path):
    calls = []
    groups, unsupported = plan_groups(os.path.join(args.backend_dir, "control_plane"), spec, arm, workdir,
                                      calls=calls, timeout=args.joint_plan_timeout)
    planner = planner_summary(calls)
    ran, installed = [], []
    for planned, plan, members in groups:
        name = arm if len(groups) == 1 else f"{arm}-{workload_name(members[0]['id'])}"
        asked, summary = run_group(args, system, spec_path, spec, planned, members, name, workdir, exact_path,
                                   raw_retained(arm) and args.forward_unplanned_queries)
        if asked is None:
            for q in members:
                unsupported[q["id"]] = summary
            print(f"{name}: {summary}", file=sys.stderr)
            continue
        summary["queries"] = [q["id"] for q in members]
        ran.append((asked, summary))
        installed.append((plan, members))
    if not ran:
        return None, ({**planner, "unsupported": dict(unsupported)} if planner else None), {}, unsupported
    asked, summary = merged_groups(spec, ran)
    summary.update(planner)
    for q in asked["queries"]:
        if "unsupported" in q:
            unsupported[q["id"]] = q["unsupported"]
    summary["unsupported"] = dict(unsupported)
    plans = {q["id"]: plan for plan, members in installed for q in members}
    return asked, summary, plans, unsupported


def run_system(args, system, spec_path, spec, arm, workdir, exact_path):
    if system in PLANNED:
        return run_planned(args, system, spec_path, spec, arm, workdir, exact_path)
    asked, summary = run_unplanned(args, system, spec_path, spec, workdir, exact_path)
    unsupported = {q["id"]: q["unsupported"] for q in asked["queries"] if "unsupported" in q}
    return asked, summary, {}, unsupported


def returned_by_time(query):
    return {c["time"]: c.get("series_returned") for c in query.get("costs", [])}


def evaluation_counts(query):
    costs = query.get("costs", [])
    returned = [c.get("series_returned") for c in costs]
    seconds = [c["query_seconds"] for c in costs if isinstance(c.get("query_seconds"), (int, float))]
    return {"evaluations": query.get("evaluations", len(returned)),
            "failed evaluations": query.get("failed_evaluations", 0),
            "empty evaluations": sum(r == 0 for r in returned),
            "median query ms": statistics.median(seconds) * 1000 if seconds else None}


def plan_text(plans, query):
    return describe_backend_plan(plans[query["id"]], cases.promql(query)) if query["id"] in plans else "query text"


def query_report(spec, reference, approx, unsupported, plans, names):
    reference_name, candidate_name = names
    exact_by_id = {q["id"]: q for q in reference["queries"]}
    approx_by_id = {q["id"]: q for q in approx["queries"]} if approx else {}
    agreement = truth_errors(approx) if approx else {}
    out = {}
    for q in spec["queries"]:
        exact = exact_by_id[q["id"]]
        report_row = {"promql": cases.promql(q), reference_name: evaluation_counts(exact)}
        for why in ("unsupported", "failed"):
            if why in exact:
                report_row[reference_name][why] = exact[why]
        if q["id"] in unsupported or q["id"] not in approx_by_id:
            report_row[candidate_name] = {"supported": False, "reason": unsupported.get(q["id"], "not asked")}
        else:
            answered = approx_by_id[q["id"]]
            expected = returned_by_time(exact)
            report_row[candidate_name] = {
                "supported": True, **({"failed": answered["failed"]} if "failed" in answered else {}),
                **evaluation_counts(answered), "plan": plan_text(plans, q),
                "evaluations returning a different series count":
                    sum(expected.get(t) != n for t, n in returned_by_time(answered).items()),
                f"answers against {reference_name}": agreement.get(q["id"])}
        out[q["id"]] = report_row
    return out


def candidate_arms(args, case=None):
    if args.candidate not in PLANNED:
        return [args.candidate]
    if case is None:
        return args.arm or [SPEC_ARM]
    return args.arm or backend_arms(case)


def arm_details(args, arm):
    if args.candidate not in PLANNED:
        return {"max_error": None, "failure_probability": None, "raw_data_retained": True,
                "ignore_guarantees": False}
    return {"max_error": in_process.max_error_of(arm), "failure_probability": 0.01,
            "raw_data_retained": raw_retained(arm), "ignore_guarantees": "ignore" in arm.split("-"),
            "raw_store": raw_store_of(args, arm)}


def raw_store_of(args, arm):
    if args.candidate not in PLANNED or not raw_retained(arm) or not args.forward_unplanned_queries:
        return None
    return f"{VICTORIAMETRICS} {os.path.basename(args.victoriametrics)}"


def write_mode(args):
    return "as fast as each system accepts" if args.speed is None else f"replay at {args.speed:g}x the data rate"


def run_reference(args, spec_path, spec, workdir, truth_path):
    asked, summary, plans, unsupported = run_system(args, args.reference, spec_path, spec, REFERENCE_ARM, workdir,
                                                    truth_path)
    if asked is None:
        return unanswered_document(spec, args.reference, unsupported), summary, plans, unsupported
    by_id = {q["id"]: q for q in asked["queries"]}
    asked["queries"] = [by_id[q["id"]] if q["id"] in by_id else unsupported_query(q, unsupported[q["id"]])
                        for q in spec["queries"] if q["id"] in by_id or q["id"] in unsupported]
    return asked, summary, plans, unsupported


def trial_name(name, trial):
    return name if trial == 1 else f"{name}-trial{trial}"


def run_spec(args):
    spec_path = os.path.abspath(args.workload)
    with open(spec_path) as f:
        spec = json.load(f)
    mode = "bulk" if args.speed is None else f"speed{args.speed:g}"
    name = os.path.splitext(os.path.basename(spec_path))[0]
    for trial in range(1, args.trials + 1):
        workdir = os.path.join(args.runs_root, trial_name(f"{name}-systems-{mode}", trial))
        os.makedirs(workdir, exist_ok=True)
        run_spec_trial(args, spec_path, spec, name, workdir)


def run_spec_trial(args, spec_path, spec, name, workdir):
    reference, reference_summary, _, _ = run_reference(args, spec_path, spec, workdir, None)
    exact_path = os.path.join(workdir, f"{args.reference}.json")
    with open(exact_path, "w") as f:
        json.dump(reference, f)
    rev, planner_pin = backend_rev(args.backend_dir)
    names = (NAMES[args.reference], NAMES[args.candidate])
    for arm in candidate_arms(args):
        approx, candidate_summary, plans, unsupported = run_system(args, args.candidate, spec_path, spec, arm,
                                                                   workdir, exact_path)
        queries = query_report(spec, reference, approx, unsupported, plans, names)
        groups = (approx.get("groups") or [{"queries": [q["id"] for q in approx["queries"]
                                                        if q["id"] not in unsupported]}]) if approx else []
        report = {
            "spec": spec_path,
            "use_case": use_case_label(spec),
            "workload": name,
            "reference": names[0],
            "candidate": names[1],
            "arm": arm,
            "start_ms": spec["start_ms"],
            "duration_ms": spec["duration_ms"],
            "queries": len(spec["queries"]),
            f"supported by {names[1]}": sum(r[names[1]]["supported"] for r in queries.values()),
            f"{names[1]} deployment": {"raw_data_retained": arm_details(args, arm)["raw_data_retained"],
                                       "forwards queries": raw_store_of(args, arm) is not None,
                                       "raw store": raw_store_of(args, arm),
                                       "accuracy requirement": None if arm_details(args, arm)["max_error"] is None
                                       else {"max_error": in_process.max_error_of(arm),
                                             "failure_probability": 0.01}},
            f"{names[1]} instances": [g["queries"] for g in groups],
            "write mode": write_mode(args),
            "planner_rev": planner_pin,
            **harness_fields(approx, reference),
            "backend_rev": rev,
            **backend_pin_fields(args),
            "systems": {names[0]: reference_summary, names[1]: candidate_summary},
            "cost comparison": cost_comparison(names, (reference, approx),
                                               (reference_summary, candidate_summary)),
            "per query": queries,
        }
        out = os.path.join(workdir, f"{arm}-summary.json")
        with open(out, "w") as f:
            json.dump(report, f, indent=1)
        print(f"{name} {arm}: {report[f'supported by {names[1]}']} of {len(spec['queries'])} queries supported by "
              f"{names[1]} in {len(groups)} instances; {out}", file=sys.stderr)
        leaderboard_catalog.write_sidecar(workdir, *leaderboard_catalog.spec_catalog(
            [out], leaderboard_catalog.load_texts()))


def main(argv=None):
    parser = argparse.ArgumentParser(
        description="Run a use case on a reference system, by default VictoriaMetrics, which keeps every raw "
                    "sample, and on a candidate system, by default ASAPQuery-backend planned to keep none, through "
                    "approxbench system-bench periodic-queries, then score both"
    )
    parser.add_argument("use_case", nargs="?", choices=sorted(in_process.USE_CASES))
    parser.add_argument("--workload", help="run this workload file instead of a use case; the reference system's answers "
                                       "are the reference")
    parser.add_argument("--reference", choices=sorted(NAMES), default="victoriametrics",
                        help="the system whose answers are the exact arm")
    parser.add_argument("--candidate", choices=sorted(NAMES), default="asapquery-backend",
                        help="the system whose answers are the approx arm; asapquery-backend is planned per arm")
    parser.add_argument("--approxbench", default=os.environ.get("APPROXBENCH", "approxbench"),
                        help="the approxbench binary, built with --features planeval; default $APPROXBENCH, else "
                             "approxbench on PATH")
    parser.add_argument("--backend-dir", default=default_backend_dir(),
                        help=f"directory with {BACKEND}'s control_plane and data_plane binaries, built from the "
                             "commit systems/asapquery-backend.yaml pins (approxbench system-bench install writes them "
                             "to <install directory>/target/release); default "
                             f"${BACKEND_ENV}, else ../ASAPQuery-backend/target/release beside this repository")
    parser.add_argument("--accept-backend-commit", metavar="COMMIT",
                        help=f"run a {BACKEND} built from this commit (a prefix of its hash, at least 8 characters) "
                             "although systems/asapquery-backend.yaml pins another; the output records "
                             "both; default refuses any commit but the pinned one")
    parser.add_argument("--victoriametrics", default=shutil.which("victoria-metrics") or "victoria-metrics")
    parser.add_argument("--victoriametrics-deployment", metavar="FILE",
                        help=f"run {VICTORIAMETRICS} as the cluster this deployment file describes (as "
                             "approxbench system-bench start systems/victoriametrics-cluster.yaml writes it, as "
                             "<state directory>/cluster.json) instead of starting a "
                             "single-node server; its select entry point that lists no scopes answers the queries; "
                             "default a single-node server on this host")
    parser.add_argument("--grafana-data", default=os.path.join(REPO, "target", "grafana-data", "on-systems"))
    parser.add_argument("--runs-root", default=os.path.join(REPO, "target", "systems"))
    parser.add_argument("--arm", action="append", help="repeatable; default every arm of the use case that keeps "
                                                       "no raw samples")
    parser.add_argument("--speed", type=float,
                        help="replay the data at this many times its own rate; default writes as fast as each "
                             "system accepts")
    parser.add_argument("--max-core-busy", type=float, default=0.1,
                        help="passed to approxbench system-bench periodic-queries: a server core busier than this "
                             "fraction before a step refuses the step")
    parser.add_argument("--real", nargs="?", const="", metavar="DATASET",
                        help="read the use case's recorded data from --data-root, as run_use_case.py does")
    parser.add_argument("--data-root", default=data_root.default(),
                        help=f"default ${data_root.ENV}, else datasets/ in the current directory")
    parser.add_argument("--forward-unplanned-queries", action="store_true",
                        help=f"give {BACKEND} a {VICTORIAMETRICS} raw store for arms that keep raw samples: the "
                             "data plane copies its writes there and forwards the queries its plan does not answer; "
                             "default runs those arms with --no-forward, and the data plane keeps the raw samples "
                             "itself")
    parser.add_argument("--keep-data", action="store_true",
                        help=f"keep {VICTORIAMETRICS}'s data directory and {BACKEND}'s view directories")
    parser.add_argument("--joint-plan-timeout", type=float, default=1800, metavar="SECONDS",
                        help=f"how long {BACKEND}'s control_plane may take to plan several queries together; past "
                             "it the queries plan alone, one instance each [1800]")
    parser.add_argument("--trials", type=int, default=1,
                        help="runs of both systems; each starts both systems afresh and writes the data again, "
                             "and runs after the first are named -trialN, as run_use_case.py names them")
    args = parser.parse_args(argv)
    if args.trials < 1:
        parser.error("--trials must be at least 1")
    if (args.use_case is None) == (args.workload is None):
        parser.error("give either a use case or --workload")
    if args.reference == args.candidate:
        parser.error("--reference and --candidate name the same system")
    if args.accept_backend_commit is not None and not re.fullmatch(r"[0-9a-fA-F]{8,40}",
                                                                  args.accept_backend_commit):
        parser.error("--accept-backend-commit needs 8 to 40 hexadecimal characters of a commit hash")
    check_backend_pin(parser, args)
    args.own_cgroup = own_cgroup_available()
    if not args.own_cgroup:
        print("the servers run without a cgroup v2 group of their own (systemd-run --user is not available "
              "here), so their CPU and memory are not measured", file=sys.stderr)
    if args.workload:
        run_spec(args)
        return
    case = in_process.USE_CASES[args.use_case]
    arms = candidate_arms(args, case)
    if args.candidate in PLANNED:
        for arm in arms:
            if arm not in case["arms"]:
                parser.error(f"arm {arm} is not one of {case['arms']}")
    real = args.real is not None
    suffix = f"real-{args.real}" if args.real else "real"
    prefix = f"uc{args.use_case}-{suffix}" if real else f"uc{args.use_case}"
    spec_name = case["spec"].replace(".json", f"_{suffix.replace('-', '_')}.json") if real else case["spec"]
    spec_path = os.path.join(cases.WORKLOADS, spec_name)
    if not os.path.exists(spec_path):
        parser.error(f"use case {args.use_case} has no {spec_name}")
    with open(spec_path) as f:
        spec = json.load(f)
    if real:
        for metric in spec["metrics"]:
            table = metric.get("import", {}).get("table")
            if table:
                data_root.existing(os.path.join(args.data_root, table["dataset"]), args.data_root)
    mode = "bulk" if args.speed is None else f"speed{args.speed:g}"
    run_prefix = f"{prefix}-systems-{mode}"
    workdir = os.path.join(args.runs_root, run_prefix)
    os.makedirs(workdir, exist_ok=True)

    truth_path = os.path.join(workdir, "truth.json")
    truth = in_process.run_binary(args.approxbench, spec_path, truth_path,
                                  case.get("planeval_flags", []) + ["--data-root", args.data_root]
                                  + in_process.ANSWERS_ONLY)
    for trial in range(1, args.trials + 1):
        trial_workdir = workdir if trial == 1 else os.path.join(args.runs_root, trial_name(run_prefix, trial))
        os.makedirs(trial_workdir, exist_ok=True)
        run_case_trial(args, case, arms, spec_path, spec, run_prefix, trial_workdir, truth, truth_path, trial)


def run_case_trial(args, case, arms, spec_path, spec, run_prefix, workdir, truth, truth_path, trial):
    reference, reference_summary, _, _ = run_reference(args, spec_path, spec, workdir, truth_path)
    names = (NAMES[args.reference], NAMES[args.candidate])
    exact, sources = merged_exact(reference, truth, names[0])
    exact_path = os.path.join(workdir, "exact.json")
    with open(exact_path, "w") as f:
        json.dump(exact, f)
    rev, planner_pin = backend_rev(args.backend_dir)
    for arm in arms:
        approx, candidate_summary, plans, unsupported = run_system(args, args.candidate, spec_path, spec, arm,
                                                                   workdir, exact_path)
        run_id = trial_name(f"{run_prefix}-{arm}", trial)
        if approx is None:
            print(f"{run_id}: no query is supported by {names[1]}: {unsupported}", file=sys.stderr)
            continue
        details = {
            "arm": arm_details(args, arm),
            "arm_name": arm,
            "reference": names[0],
            "candidate": names[1],
            "trial": trial,
            "plans": {q["id"]: plan_text(plans, q) for q in spec["queries"] if q["id"] not in unsupported},
            "unsupported": {q: f"not supported by {names[1]}: {reason}" for q, reason in unsupported.items()},
            "failed": {**{q: f"{names[0]} failed while running: {reason}"
                          for q, reason in failed_queries(reference).items()},
                       **{q: f"{names[1]} failed while running: {reason}"
                          for q, reason in failed_queries(approx).items()}},
            "exact_plans": {q: source for q, source in sources.items()},
            "promql": {q["id"]: cases.promql(q) for q in spec["queries"]},
            "planner_rev": planner_pin,
            **harness_fields(approx, reference),
            "backend_rev": rev,
            **backend_pin_fields(args),
            "dashboard": case["dashboard"],
            "signals": {q["id"]: case.get("signals", case["signal"])(q["id"]) for q in spec["queries"]},
            "write mode": write_mode(args),
            "systems": {names[0]: reference_summary, names[1]: candidate_summary},
            "cost comparison": cost_comparison(names, (reference, approx),
                                               (reference_summary, candidate_summary)),
            **truth_check_fields(reference, names[0]),
        }
        if "rules" in case:
            details["rules"] = {name: rule["description"] for name, rule in case["rules"].items()}
            details["signal_dashboards"] = {name: "rules" for name in case["rules"]}
        write_arm(args.grafana_data, case, run_id, exact, approx, unsupported, details, spec, names[1])
        runs = os.path.join(args.grafana_data, "runs")
        leaderboard_catalog.write_sidecar(runs, *leaderboard_catalog.use_case_catalog(
            os.path.join(runs, "index.json"), leaderboard_catalog.load_texts()))


if __name__ == "__main__":
    main()
