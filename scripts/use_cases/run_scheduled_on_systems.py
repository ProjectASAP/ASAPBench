#!/usr/bin/env python3

import argparse
import json
import os
import shutil
import statistics
import subprocess
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

import asapquery_system
import run_use_case as in_process
import run_use_case_on_systems as systems
import scheduled_records

REPO = in_process.REPO
MERGE_PLANS = os.path.join(os.path.dirname(os.path.abspath(__file__)), "merge_plans.py")
VARIANT = "query-text"
REGULAR_SHARE = 0.9
REGULAR_TOLERANCE_MS = 1000
REFERENCE_SETTINGS = ("written_through", "written_through_lag_ms", "speed", "senders", "idle_check_interval_ms",
                      "filter", "victoriametrics_flags", "request_timeout_seconds", "harness_late_limit_ms",
                      "flush_each_write", "write_batch_samples", "write_flush_interval_ms", "write_connections",
                      "network_interfaces", "benchmark_settings")


def read_json(path):
    with open(path) as f:
        return json.load(f)


def write_json(path, value):
    with open(path, "w") as f:
        json.dump(value, f, indent=1)


def run(cmd, env=None, capture=False):
    print("$ " + " ".join(str(c) for c in cmd), file=sys.stderr)
    done = subprocess.run([str(c) for c in cmd], check=True, env=env, text=True,
                          stdout=subprocess.PIPE if capture else subprocess.DEVNULL)
    return done.stdout if capture else None


def scope_workload(spec, scope, args):
    regions = scope.get("regions", [scope["name"]])
    files = [f for f in spec["data_files"] if f.get("region") in regions]
    if not files:
        raise SystemExit(f"schedule {scope['name']} reads regions {regions}, which no data file has")
    schedule = {key: scope[key] for key in ("queries", "requests", "query_schedule") if key in scope}
    schedule_filter = {**scope.get("filter", {}), **args.filter}
    if schedule_filter:
        schedule["filter"] = schedule_filter
    workload = {"name": f"{spec['name']}-{scope['name']}", "queries": [], "data_files": files, "schedule": schedule}
    for key in ("start_ms", "duration_ms"):
        if key in scope or key in spec:
            workload[key] = scope.get(key, spec.get(key))
    return workload


def prepared_environment(args):
    env = dict(os.environ)
    if args.prepared_root:
        env["ASAPBENCH_PREPARED_ROOT"] = args.prepared_root
    return env


def prepare(args, workload_path, workdir, env):
    facts = os.path.join(workdir, "metric-facts.json")
    cmd = [args.asapbench, "system-bench", "prepare-data", "--workload", workload_path, "--data-root",
           args.data_root, "--facts-output", facts, *systems.benchmark_setting_flags(args)]
    window = None
    if args.facts_leading_ms is not None:
        workload = read_json(workload_path)
        start = workload["start_ms"]
        window = (start, start + args.facts_leading_ms)
        cmd += ["--facts-after-ms", window[0], "--facts-through-ms", window[1]]
    prepared = json.loads(run(cmd, env=env, capture=True))
    return facts, prepared, window


def regular_interval(times, regular_share=REGULAR_SHARE, tolerance_ms=REGULAR_TOLERANCE_MS):
    gaps = [b - a for a, b in zip(times, times[1:]) if b > a]
    if len(gaps) < 2:
        return None
    middle = statistics.median(gaps)
    close = sum(1 for gap in gaps if abs(gap - middle) <= tolerance_ms)
    return int(round(middle)) if close >= regular_share * len(gaps) else None


def predictability(classes, ad_hoc_classes):
    if classes and set(classes) <= set(ad_hoc_classes):
        return "ad_hoc"
    return {"predictable": {"known_at": None}}


def describe_query(entry, mode, span_seconds, ad_hoc_classes=(), regular=(REGULAR_SHARE, REGULAR_TOLERANCE_MS)):
    times = sorted(set(entry["evaluation_times_ms"]))
    text = next((t["text"] for t in entry["query"]["texts"] if t["language"] == "PromQl"), None)
    if text is None:
        return None, "the backend reads PromQL, and this query has no PromQL text"
    kinds = entry["kinds"]
    dominant = max(kinds, key=kinds.get)
    description = {"query": text, "requirements": {},
                   "predictability": predictability(entry["classes"], ad_hoc_classes)}
    if dominant == "range" and entry["ranges"]:
        common = max(entry["ranges"], key=lambda r: r["requests"])
        step = common["step_ms"]
        description["range_evaluation"] = {"step_ms": step, "span_ms": -(-common["span_ms"] // step) * step}
    if mode == "exact":
        description["predictability"] = {"predictable": {"known_at": None}}
        return ("repeating", {**description, "demand": {"scheduled": times}}), None
    if len(times) == 1:
        return ("batch", {**description, "invocations": 1, "execute_at": times[0]}), None
    interval = regular_interval(times, *regular)
    if interval:
        return ("repeating", {**description,
                              "demand": {"fixed_interval_at": {"interval": interval, "evaluation_phase": times[0]}}}), None
    rate = len(entry["evaluation_times_ms"]) / max(span_seconds, 1e-3)
    return ("repeating", {**description,
                          "demand": {"estimated_rate": {"expected_rate": rate, "observed_at": None,
                                                        "valid_for": None}}}), None


def planner_workload(described, facts, mode, max_error, failure_probability, ad_hoc_classes=(),
                     regular=(REGULAR_SHARE, REGULAR_TOLERANCE_MS)):
    first, last = described["first_send_ms"], described["last_send_ms"]
    span_seconds = ((last or 0) - (first or 0)) / 1000.0
    batch, repeating, skipped, chosen = [], [], {}, {}
    batch_ids, repeating_ids = [], []
    for entry in described["queries"]:
        if entry["query"]["kind"] in ("labels", "label_values"):
            skipped[entry["id"]] = "a label request, not a query the planner plans"
            continue
        kept, why = describe_query(entry, mode, span_seconds, ad_hoc_classes, regular)
        if kept is None:
            skipped[entry["id"]] = why
            continue
        where, description = kept
        if max_error is not None:
            description["requirements"] = {"accuracy": {"max_error": max_error,
                                                        "failure_probability": failure_probability}}
        (batch if where == "batch" else repeating).append(description)
        (batch_ids if where == "batch" else repeating_ids).append(entry["id"])
        chosen[entry["id"]] = {"as": where, **{k: v for k, v in description.items() if k != "query"}}
        if entry["ranges"] and "range_evaluation" in description:
            chosen[entry["id"]]["range_spans_ms_in_schedule"] = sorted({r["span_ms"] for r in entry["ranges"]})
    ids = batch_ids + repeating_ids
    sources = {}
    for metric in facts["metrics"]:
        source = {"series_count": metric["series"],
                  "sample_interval": max(1, int(round(metric["mean_sample_interval_ms"])))}
        if metric["non_negative"]:
            source["column_signs"] = {"value": "non_negative"}
        sources[metric["name"]] = source
    query_workload = {"language": "promql"}
    if batch:
        query_workload["query_batch"] = batch
    if repeating:
        query_workload["repeating_queries"] = repeating
    return {
        "query_workload": query_workload,
        "data_workload": {
            "arrival": {"ingesting": {"rows_per_second": sum(m["samples_per_second"] for m in facts["metrics"])}},
            "sources": sources,
        },
    }, chosen, skipped, ids


def plan(args, arm, workload, workdir, name=None, timeout=None):
    name = name or arm
    path = os.path.join(workdir, f"{name}-planner-workload.json")
    write_json(path, workload)
    capabilities = os.path.join(workdir, f"{name}-capabilities.json")
    write_json(capabilities, {"raw_data_retained": systems.raw_retained(arm)})
    out = os.path.join(workdir, f"{name}-plan.json")
    cmd = [*systems.plan_command(args, args.candidate), "--workload", path,
           "--deployment-capabilities", capabilities, "--out", out]
    if "ignore" in arm.split("-"):
        cmd.append("--ignore-accuracy-guarantees")
    started = time.monotonic()
    log = os.path.join(workdir, f"{name}-control-plane.log")
    timeout = args.joint_plan_timeout if timeout is None else timeout
    with open(log, "w") as stderr:
        try:
            subprocess.run(cmd, stdout=subprocess.DEVNULL, stderr=stderr, timeout=timeout, check=True)
        except subprocess.TimeoutExpired:
            return None, {"planned": False, "why": f"planning did not finish in {timeout:g} s",
                          "seconds": time.monotonic() - started}
        except subprocess.CalledProcessError:
            with open(log) as f:
                lines = f.read().strip().splitlines()
            return None, {"planned": False, "why": (lines or ["control plane failed"])[-1],
                          "seconds": time.monotonic() - started}
    return out, {"planned": True, "seconds": time.monotonic() - started, "plan_bytes": os.path.getsize(out)}


def with_queries(workload, descriptions):
    query_workload = {"language": "promql"}
    batch = [d for d in descriptions if "invocations" in d]
    repeating = [d for d in descriptions if "invocations" not in d]
    if batch:
        query_workload["query_batch"] = batch
    if repeating:
        query_workload["repeating_queries"] = repeating
    return {**workload, "query_workload": query_workload}


def descriptions_of(workload):
    query_workload = workload["query_workload"]
    return query_workload.get("query_batch", []) + query_workload.get("repeating_queries", [])


def plan_with_fallback(args, arm, workload, ids, workdir):
    attempts = []
    joint, planning = plan(args, arm, workload, workdir)
    attempts.append({"queries": len(ids), **planning})
    if joint:
        return [(joint, list(ids))], {}, attempts
    probes = os.path.join(workdir, f"{arm}-probes")
    os.makedirs(probes, exist_ok=True)
    descriptions = descriptions_of(workload)
    from concurrent.futures import ThreadPoolExecutor

    def probe(item):
        index, (query_id, description) = item
        return query_id, description, plan(args, arm, with_queries(workload, [description]), probes,
                                           name=f"{arm}-q{index}", timeout=args.probe_timeout)

    with ThreadPoolExecutor(max_workers=args.probe_parallel) as pool:
        probed = list(pool.map(probe, enumerate(zip(ids, descriptions))))
    supported = [(query_id, description) for query_id, description, (path, _) in probed if path]
    unsupported = {query_id: result["why"] for query_id, _, (path, result) in probed if not path}
    attempts.append({"probed": len(probed), "supported": len(supported), "unsupported": len(unsupported)})
    if not supported:
        return [], unsupported, attempts
    together, planning = plan(args, arm, with_queries(workload, [d for _, d in supported]), workdir,
                              name=f"{arm}-supported")
    attempts.append({"queries": len(supported), **planning})
    if together:
        return [(together, [q for q, _ in supported])], unsupported, attempts
    parts = []
    for start in range(0, len(supported), args.part_size):
        members = supported[start:start + args.part_size]
        path, planning = plan(args, arm, with_queries(workload, [d for _, d in members]), workdir,
                              name=f"{arm}-part{len(parts) + 1:03d}")
        attempts.append({"part": len(parts) + 1, "queries": len(members), **planning})
        if path:
            parts.append((path, [q for q, _ in members]))
        else:
            unsupported.update({q: f"its part did not plan: {planning['why']}" for q, _ in members})
    if len(parts) > 1 and args.plan_parts == "merged":
        merged = os.path.join(workdir, f"{arm}-merged-plan.json")
        own_script = systems.system_file_setting(args.system_files[args.candidate], "merge_plans_script",
                                                 optional=True)
        script = (os.path.join(systems.backend_source(args.backend_dir), own_script) if own_script
                  else MERGE_PLANS)
        run([sys.executable, script, merged, *[path for path, _ in parts]])
        attempts.append({"merged_parts": len(parts), "queries": sum(len(members) for _, members in parts)})
        parts = [(merged, [q for _, members in parts for q in members])]
    return parts, unsupported, attempts


def comparable(value):
    return json.loads(json.dumps(value))


def saved_victoriametrics_run(args, path, workload, settings, key="victoriametrics"):
    base = os.path.join(path, "results", "victoriametrics", f"{workload['name']}__{VARIANT}")
    if not os.path.exists(base + ".scheduled.json"):
        return None
    saved_path = os.path.join(os.path.dirname(path), scheduled_records.SCOPE_RESULT)
    if not os.path.exists(saved_path):
        raise SystemExit(f"{path} holds a VictoriaMetrics run, but no {saved_path} says with which settings and "
                         "system file it ran: not reused")
    saved = read_json(saved_path)
    differ = [key for key in REFERENCE_SETTINGS
              if comparable(saved["settings"].get(key)) != comparable(settings.get(key))]
    if saved.get("workload") != comparable(workload):
        differ.append("workload")
    if saved["reference"].get("system_file_sha256") != systems.file_sha256(args.system_files[key]):
        differ.append("system file (version or flags)")
    if differ:
        raise SystemExit(f"the VictoriaMetrics run in {path} ran with another {', '.join(differ)}: not reused; "
                         "run without --reuse-victoriametrics-run")
    print(f"reusing the VictoriaMetrics run in {path}", file=sys.stderr)
    return (base, read_json(base + ".scheduled.json")), saved


def run_victoriametrics(args, key, workload, workdir, env, scope):
    started = []

    def start():
        started.append(systems.start_system(args, key, flags=args.victoriametrics_flag))
        return started[-1]

    output, summary = start_and_run(args, key, start, workload, os.path.join(workdir, f"{key}-run"), env,
                                    os.path.join(workdir, f"{key}-data"), scope)
    return output, {"system": systems.display_name(args, key), "summary": summary,
                    "system_file_sha256": systems.file_sha256(args.system_files[key]),
                    "version": started[0].record.get("version") if started else None}, \
        started[0].record["reach"].get("deployment") if started else None


def run_asapquery(args, key, workload, described, prepared, workdir, env):
    name = systems.display_name(args, key)
    try:
        planned, planning = systems.asapquery_plan(args, key, described, asapquery_system.metric_labels(prepared),
                                                   workdir)
    except Exception as error:
        return None, {"system": name, "planning": None, "summary": not_run(f"ASAPQuery's planner: {error}")}
    started = []

    def start():
        started.append(systems.start_system(args, key, planned))
        return started[-1]

    output, summary = start_and_run(args, key, start, workload, os.path.join(workdir, f"{key}-run"),
                                    env, os.path.join(workdir, f"{key}-raw-store-data"))
    log_directory = os.path.join(started[0].record["state_directory"], "output") if started else None
    outcome = {"system": name, "planning": planning, "summary": summary,
               "destinations": asapquery_system.destinations(log_directory, described)
               if log_directory and os.path.isdir(log_directory) else None}
    if started:
        outcome["version"] = started[0].record.get("version")
    return output, outcome


def query_text_candidate(args, key, workload, described, prepared, workdir, env, scope):
    """The arm of a candidate that is asked every request in its query text."""
    if systems.adapter_of(args, key) == "asapquery":
        output, outcome = run_asapquery(args, key, workload, described, prepared, workdir, env)
        arm_result = scheduled_records.asapquery_arm(outcome)
        arm_result["candidate"].update(version=outcome.get("version"),
                                       system_file_sha256=systems.file_sha256(args.system_files[key]))
        return output, arm_result
    output, outcome, _ = run_victoriametrics(args, key, workload, workdir, env, scope)
    return output, {"planning": None, "not_planned": 0, "descriptions": None, "candidate": {**outcome, "parts": None}}


def run_directory(path, workload):
    shutil.rmtree(path, ignore_errors=True)
    for sub in ("workloads", "data", "results", os.path.join("plans", VARIANT)):
        os.makedirs(os.path.join(path, sub))
    write_json(os.path.join(path, "plans", VARIANT, "variant.json"), {"substitutions_allowed": True, "plans": False})
    write_json(os.path.join(path, "workloads", f"{workload['name']}.json"), workload)


def scheduled_flags(args):
    flags = ["--written-through", args.written_through, "--written-through-lag-ms", args.written_through_lag_ms,
             "--senders", args.senders, "--idle-check-interval-ms", args.idle_check_interval_ms]
    if args.speed is not None:
        flags += ["--speed", args.speed]
    if args.request_timeout_seconds is not None:
        flags += ["--request-timeout-seconds", args.request_timeout_seconds]
    if args.harness_late_limit_ms is not None:
        flags += ["--harness-late-limit-ms", args.harness_late_limit_ms]
    if args.flush_each_write is not None:
        flags += ["--flush-each-write", args.flush_each_write]
    if args.write_batch_samples is not None:
        flags += ["--write-batch-samples", args.write_batch_samples]
    if args.write_flush_interval_ms is not None:
        flags += ["--write-flush-interval-ms", args.write_flush_interval_ms]
    if args.write_connections is not None:
        flags += ["--write-connections", args.write_connections]
    for interface in args.network_interface:
        flags += ["--network-interface", interface]
    return flags


def compare_scheduled(args, reference, candidates, workdir, name, not_answered_file=None):
    cmd = [args.asapbench, "system-bench", "compare-scheduled", "--reference", reference,
           "--output-directory", workdir, "--name", name, *systems.benchmark_setting_flags(args)]
    for candidate in candidates:
        cmd += ["--candidate", candidate + ".requests.jsonl.zst"]
    if not_answered_file is not None:
        cmd += ["--not-answered", not_answered_file]
    if args.query_data_age_bounds_ms:
        cmd += ["--query-data-age-bounds-ms", args.query_data_age_bounds_ms]
    if args.series_missing_points:
        cmd += ["--series-missing-points", args.series_missing_points]
    return json.loads(run(cmd, capture=True))


def run_engine(args, engine, flags, workload, path, env):
    run_directory(path, workload)
    cmd = [args.asapbench, "system-bench", "periodic-queries", "--run-directory", path, "--system",
           args.system_files[engine], "--warmup-runs", "0", "--runs", "1", "--max-core-busy", args.max_core_busy,
           "--data-root", args.data_root, *flags, *scheduled_flags(args),
           *systems.benchmark_setting_flags(args)]
    run(cmd, env=env)
    results = os.path.join(path, "results", systems.adapter_of(args, engine))
    base = f"{workload['name']}__{VARIANT}"
    summary = os.path.join(results, f"{base}.scheduled.json")
    if os.path.exists(summary):
        return os.path.join(results, base), read_json(summary)
    return None, read_json(os.path.join(results, f"{base}.cell.json"))["outcome"]


def not_run(error):
    return {"NotRun": {"error": str(error)}}


def start_and_run(args, engine, start, workload, path, env, kept_as, scope=None):
    try:
        server = start()
    except Exception as error:
        return None, not_run(f"{engine} did not start: {error}")
    flags = ["--victoriametrics-scope", scope] if scope and "deployment" in server.record["reach"] else []
    data = server.data_directory()
    try:
        return run_engine(args, engine, flags, workload, path, env)
    except Exception as error:
        return None, not_run(error)
    finally:
        server.stop()
        if data:
            systems.kept_or_deleted(args, data, kept_as)


def no_distributed_mode(args):
    return f"{systems.display_name(args, args.candidate)} has no distributed mode"


def not_run_on_cluster(args):
    return {"planning": {"planned": False, "instances": 0, "attempts": [], "planned_queries": 0,
                         "why": no_distributed_mode(args)},
            "descriptions": None, "not_planned": 0,
            "candidate": {"system": systems.display_name(args, args.candidate),
                          "summary": {"NotRun": {"reason": no_distributed_mode(args)}}, "parts": None}}


def run_scope(args, spec, scope, env):
    workdir = os.path.join(args.runs_root, f"{spec['name']}-{scope['name']}")
    os.makedirs(workdir, exist_ok=True)
    workload = scope_workload(spec, scope, args)
    workload_path = os.path.join(workdir, "workload.json")
    write_json(workload_path, workload)
    facts_path, prepared, window = prepare(args, workload_path, workdir, env)
    if "start_ms" not in workload:
        first, last = prepared["span_ms"]
        workload["start_ms"], workload["duration_ms"] = first - 1, last - first + 1
        write_json(workload_path, workload)
    described_path = os.path.join(workdir, "schedule-described.json")
    run([args.asapbench, "system-bench", "describe-schedule", "--workload", workload_path, "--data-root",
         args.data_root, "--output", described_path, *systems.benchmark_setting_flags(args)], env=env)
    described = read_json(described_path)
    if workload["schedule"].get("filter") and described["queries"]:
        needed_from = min(q["earliest_read_ms"] for q in described["queries"])
        needed_through = described["last_send_ms"]
        if args.written_through == "data-end":
            needed_through = max(max(q["evaluation_times_ms"]) for q in described["queries"])
        start = max(workload["start_ms"], needed_from - 1)
        end = min(workload["start_ms"] + workload["duration_ms"], needed_through)
        workload["start_ms"], workload["duration_ms"] = start, max(1, end - start)
        write_json(workload_path, workload)
    facts = read_json(facts_path)
    result = {"scope": scope["name"], "workload": workload, "settings": settings_of(args), "facts": facts_path,
              "facts_window": window, "prepared": prepared, "requests": described["requests"], "arms": {}}
    reference_path = os.path.join(workdir, f"{args.reference}-run")
    deployment = None
    saved = args.reuse_victoriametrics_run and saved_victoriametrics_run(args, reference_path, workload,
                                                                         result["settings"], args.reference)
    if saved:
        reference, saved_result = saved
        deployment = saved_result["settings"].get("victoriametrics_deployment")
        result["reference"] = {**saved_result["reference"], "summary": reference[1], "reused": reference_path}
    elif systems.adapter_of(args, args.reference) == "asapquery":
        output, outcome = run_asapquery(args, args.reference, workload, described, prepared, workdir, env)
        reference = (output, outcome["summary"])
        result["reference"] = {**outcome,
                               "system_file_sha256": systems.file_sha256(args.system_files[args.reference])}
    else:
        output, outcome, deployment = run_victoriametrics(args, args.reference, workload, workdir, env,
                                                          scope["name"])
        reference = (output, outcome["summary"])
        result["reference"] = outcome
    result["settings"]["victoriametrics_deployment"] = deployment
    reference_requests = reference[0] and reference[0] + ".requests.jsonl.zst"
    if args.reference_requests:
        reference_requests = args.reference_requests
        result["reference_requests"] = reference_requests
        if reference[0]:
            result[f"{args.reference}_comparison"] = compare_scheduled(args, reference_requests, [reference[0]],
                                                                       workdir, args.reference)
    if args.asapquery:
        output, result["asapquery"] = run_asapquery(args, "asapquery", workload, described, prepared, workdir, env)
        if reference_requests and output:
            result["asapquery"]["comparison"] = compare_scheduled(args, reference_requests, [output], workdir,
                                                                  "asapquery")
    if args.query_text_candidate:
        output, arm_result = query_text_candidate(args, args.candidate, workload, described, prepared, workdir, env,
                                                  scope["name"])
        result["arms"][args.candidate] = arm_result
        if reference_requests and output:
            arm_result["comparison"] = compare_scheduled(args, reference_requests, [output], workdir, args.candidate)
    for arm in args.arm:
        if deployment:
            print(f"{arm}: not run: {no_distributed_mode(args)}", file=sys.stderr)
            result["arms"][arm] = not_run_on_cluster(args)
            continue
        if not getattr(args, "backend_dir", None):
            args.backend_dir = systems.installed_backend(args, args.candidate)
        max_error = in_process.max_error_of(arm)
        planner_input, chosen, skipped, ids = planner_workload(described, facts, args.describe, max_error,
                                                               args.failure_probability,
                                                               scope.get("ad_hoc_classes", []),
                                                               (args.regular_share, args.regular_tolerance_ms))
        parts, unsupported, attempts = plan_with_fallback(args, arm, planner_input, ids, workdir)
        not_planned = {**skipped, **unsupported}
        descriptions = os.path.join(workdir, f"{arm}-descriptions.json")
        write_json(descriptions, {"mode": args.describe, "described": chosen, "not_planned": not_planned})
        planning = {"planned": bool(parts), "instances": len(parts), "attempts": attempts,
                    "planned_queries": sum(len(members) for _, members in parts)}
        arm_result = {"planning": planning, "descriptions": descriptions, "not_planned": len(not_planned)}
        result["arms"][arm] = arm_result
        if not parts:
            print(f"{arm}: no query plans", file=sys.stderr)
            continue
        outputs, summaries, absent = [], [], {q: "not planned: " + why for q, why in not_planned.items()}
        stopped_part = None
        filtered = len(parts) > 1 or bool(not_planned)
        for number, (plan_path, members) in enumerate(parts, start=1):
            if stopped_part:
                why = (f"not sent: part {stopped_part[0]} stopped with its data written through "
                       f"{stopped_part[1]['written_through_ms']} ms, so the parts after it were skipped; it stopped "
                       f"{stopped_part[1]['error']}")
                absent.update({q: why for q in members})
                summaries.append({"skipped": why})
                continue
            part_workload = workload
            if filtered:
                part_workload = json.loads(json.dumps(workload))
                if len(parts) > 1:
                    part_workload["name"] = f"{workload['name']}-part{number:03d}"
                part_workload["schedule"].setdefault("filter", {})["queries"] = members
            output, summary = start_and_run(
                args, args.candidate, lambda: systems.start_backend(args, part_workload, plan_path, args.candidate),
                part_workload, os.path.join(workdir, f"backend-{arm}-run-{number}"), env,
                os.path.join(workdir, f"backend-{arm}-{number}-views"))
            if output:
                outputs.append(output)
            else:
                why = f"not sent: part {number} did not run: {scheduled_records.why_not_run(summary)}"
                absent.update({q: why for q in members})
            summaries.append(summary)
            if isinstance(summary, dict) and summary.get("stopped"):
                stopped_part = (number, summary["stopped"])
        arm_result["candidate"] = {"system": systems.display_name(args, args.candidate),
                                   "summary": summaries[0] if len(parts) == 1 else None,
                                   "parts": summaries if len(parts) > 1 else None}
        if reference_requests and outputs:
            not_answered = None
            if filtered:
                not_answered = os.path.join(workdir, f"backend-{arm}-not-answered.json")
                write_json(not_answered, absent)
            arm_result["comparison"] = compare_scheduled(args, reference_requests, outputs, workdir, arm,
                                                         not_answered)
    saved = os.path.join(workdir, scheduled_records.SCOPE_RESULT)
    write_json(saved, result)
    if result["reference"]["summary"]:
        scheduled_records.append_records(os.path.join(args.grafana_data, scheduled_records.RECORDS),
                                         scheduled_records.scope_result_records(saved))
    return result


def settings_of(args):
    return {**asapquery_system.settings_of(args), "failure_probability": args.failure_probability,
            "regular_share": args.regular_share, "regular_tolerance_ms": args.regular_tolerance_ms,
            "system_files": systems.system_file_records(args), "benchmark_settings": args.benchmark_setting or None,
            "written_through": args.written_through, "written_through_lag_ms": args.written_through_lag_ms,
            "speed": args.speed, "senders": args.senders, "idle_check_interval_ms": args.idle_check_interval_ms,
            "describe": args.describe, "facts_leading_ms": args.facts_leading_ms, "deployment": args.deployment,
            "filter": args.filter, "arms": args.arm, "victoriametrics_flags": args.victoriametrics_flag,
            "backend_flags": args.backend_flag, "request_timeout_seconds": args.request_timeout_seconds,
            "harness_late_limit_ms": args.harness_late_limit_ms, "flush_each_write": args.flush_each_write,
            "write_batch_samples": args.write_batch_samples, "write_flush_interval_ms": args.write_flush_interval_ms,
            "write_connections": args.write_connections,
            "reference_requests": args.reference_requests, "victoriametrics_only": args.victoriametrics_only,
            "victoriametrics_deployment": None,
            "network_interfaces": args.network_interface, "plan_parts": args.plan_parts,
            "reuse_victoriametrics_run": args.reuse_victoriametrics_run, "asapquery_only": args.asapquery_only,
            "asapquery_ingestion_interval_ms": args.asapquery_ingestion_interval_ms}


def main(argv=None):
    parser = argparse.ArgumentParser(description="Run a scheduled workload on a reference system, by default "
                                                 "VictoriaMetrics, and on a candidate, by default ASAPQuery-backend, "
                                                 "each schedule on its own instances, and compare their answers "
                                                 "request by request")
    parser.add_argument("--spec", required=True,
                        help="a scheduled spec: name, data_files (each with a region), schedules (each a name, the "
                             "regions it reads, its queries and requests files or one query_schedule file, an "
                             "optional filter and optional ad_hoc_classes, the request classes whose queries are "
                             "described to the planner as ad hoc; default none), and optionally start_ms and "
                             "duration_ms")
    parser.add_argument("--schedule", action="append", dest="schedules",
                        help="repeatable; the spec's schedules to run; default all")
    parser.add_argument("--data-root", required=True, help="directory the data files' and schedule files' paths are "
                                                           "relative to")
    parser.add_argument("--prepared-root", help="directory of prepared data; default $ASAPBENCH_PREPARED_ROOT, else "
                                                "<data-root>/.asapbench-prepared")
    parser.add_argument("--runs-root", default=os.path.join(REPO, "target", "scheduled"))
    parser.add_argument("--grafana-data", default=os.path.join(REPO, "target", "grafana-data"),
                        help="the Grafana data directory; scripts/use_cases/scheduled_records.py adds each run, "
                             "from its saved scope-result.json, to scheduled/records.json under it")
    parser.add_argument("--asapbench", default=os.environ.get("ASAPBENCH", "asapbench"),
                        help="the asapbench binary; default $ASAPBENCH, else asapbench on PATH")
    parser.add_argument("--reference", metavar="SYSTEM_FILE", default=systems.SYSTEM_FILES["victoriametrics"],
                        help="the system file of the system that runs each schedule first and answers every request in "
                             "its query text, a VictoriaMetrics or ASAPQuery one, started with "
                             "asapbench system-bench start and stopped after each run; with a cluster's (such as "
                             "systems/victoriametrics-cluster.yaml) each schedule's requests go to the select entry "
                             "point that lists its name, and as ASAPQuery-backend has no distributed mode its arms "
                             "are recorded as not run; default systems/victoriametrics.yaml")
    parser.add_argument("--candidate", metavar="SYSTEM_FILE", default=systems.SYSTEM_FILES["asapquery-backend"],
                        help="the system file of the system compared with the reference: a VictoriaMetrics or "
                             "ASAPQuery one, which answers every request and runs once, or ASAPQuery-backend or "
                             "AsapDB, which each arm is planned for (with the "
                             "planner asapbench system-bench install builds from it) and started with; "
                             "default systems/asapquery-backend.yaml")
    parser.add_argument("--arm", action="append", help="repeatable backend arm, such as noraw-eps0.01; default "
                                                       "noraw-eps0.01")
    parser.add_argument("--filter", type=json.loads, default={},
                        help="JSON object merged over each schedule's filter, such as "
                             "'{\"through_ms\": 1700000000000, \"classes\": [\"rule\"]}'")
    parser.add_argument("--written-through", choices=["send-time", "data-end"], default="send-time")
    parser.add_argument("--written-through-lag-ms", type=int, default=0)
    parser.add_argument("--speed", type=float, help="send requests at this many times the schedule's pace; default "
                                                    "as fast as each system answers")
    parser.add_argument("--senders", type=int, default=1,
                        help="requests in flight at once; more than 1 needs --speed, unless --written-through "
                             "data-end, where omitting it sends every request as soon as a sender is free")
    parser.add_argument("--flush-each-write", choices=["true", "false"],
                        help="make each write searchable before the next step; false makes the data written before "
                             "the first request searchable once and leaves later writes to each system; default true")
    parser.add_argument("--write-batch-samples", type=int,
                        help="with more than one sender: after the first request, write as soon as this many samples "
                             "are due; default 1")
    parser.add_argument("--write-flush-interval-ms", type=int,
                        help="with more than one sender: after the first request, write at the latest this many ms "
                             "after the earliest unwritten data came due; default 0")
    parser.add_argument("--write-connections", type=int,
                        help="write each chunk to both systems over this many connections at once, a series always "
                             "over the same one; default 1")
    parser.add_argument("--reference-requests",
                        help="a requests.jsonl.zst of an earlier run of the same schedule, such as one with "
                             "--written-through data-end, that both systems' answers are compared against; "
                             "VictoriaMetrics' own run is then compared against it too")
    parser.add_argument("--victoriametrics-only", action="store_true",
                        help="run only VictoriaMetrics, such as to make a reference for --reference-requests")
    parser.add_argument("--series-missing-points", choices=["drop-series", "drop-points"],
                        help="passed to compare-scheduled: how series fidelity takes a series that lacks points on "
                             "either side; omitted, that command's default")
    parser.add_argument("--query-data-age-bounds-ms",
                        help="comma-separated increasing bounds, in ms, that split compared requests by how far "
                             "their query's end is behind their send time; default the comparison's own")
    parser.add_argument("--idle-check-interval-ms", type=int, default=1000)
    parser.add_argument("--max-core-busy", type=float, default=0.1)
    parser.add_argument("--describe", choices=["derived", "exact"], default="derived",
                        help="how each query is described to the planner: derived from its requests' times and "
                             "sender classes, or every evaluation time given as is")
    parser.add_argument("--facts-leading-ms", type=int,
                        help="count the metric facts given to the planner only over this many ms after the data "
                             "start; default the whole span")
    parser.add_argument("--deployment", choices=["separate-instances", "shared-storage"],
                        default="separate-instances")
    parser.add_argument("--joint-plan-timeout", type=float, default=1800,
                        help="how long planning several queries together may take; past it, each query is planned "
                             "alone and the ones that plan are planned together again")
    parser.add_argument("--probe-timeout", type=float, default=120, help="how long planning one query alone may take")
    parser.add_argument("--probe-parallel", type=int, default=8, help="queries planned alone at once")
    parser.add_argument("--part-size", type=int, default=10,
                        help="when the queries that plan alone do not plan together: queries per part, each part "
                             "on a backend instance of its own")
    parser.add_argument("--victoriametrics-flag", action="append", default=[],
                        help="repeatable; one more flag for VictoriaMetrics after its system file's flags "
                             "(asapbench system-bench start --server-flag), such as -search.maxQueryDuration=5m "
                             "for a single-node server or 'select -search.maxQueryDuration=5m' for a cluster's "
                             "components; default the system file's own")
    parser.add_argument("--backend-flag", action="append", default=[],
                        help="repeatable; one more data_plane argument after the system file's flags")
    parser.add_argument("--request-timeout-seconds", type=int,
                        help="how long one HTTP request to either system may take: a write, a mark that data is "
                             "written through a time, or a query; default the benchmark's own, 600")
    parser.add_argument("--harness-late-limit-ms", type=float,
                        help="with more than one sender: the run kept its own time when the 99th percentile of how "
                             "late the harness itself sent its writes, and that of its requests, are each at most this; default 100")
    parser.add_argument("--network-interface", action="append", default=[],
                        help="repeatable; a network interface of this host, such as eth1, whose received and sent "
                             "bytes each run records; a cluster's deployment file names its machines' own; default "
                             "none")
    parser.add_argument("--plan-parts", choices=["separate-instances", "merged"], default="separate-instances",
                        help="when the queries plan only in parts: run each part on a backend instance of its own, "
                             "or merge the parts into one plan that one instance runs, so the data is written "
                             "once, with merge_plans.py or, for a system file with settings.merge_plans_script, "
                             "that script of the installed system; default separate-instances")
    parser.add_argument("--reuse-victoriametrics-run", action="store_true",
                        help="use the VictoriaMetrics run already in a schedule's run folder, such as one copied "
                             "from a run on another host, instead of running VictoriaMetrics again; refused when the "
                             f"{scheduled_records.SCOPE_RESULT} beside it records other settings, another workload "
                             "or another --reference system file; its latencies were measured where it ran")
    parser.add_argument("--asapquery", metavar="SYSTEM_FILE",
                        help="also run ASAPQuery from this system file (such as systems/asapquery.yaml): its "
                             "asap-planner, which asapbench system-bench install builds, plans the schedule's "
                             "queries, then its query engine runs in front of a VictoriaMetrics raw store it forwards "
                             "unanswered queries to, started with asapbench system-bench start with the planner's "
                             "output and stopped after the run; default not run")
    systems.add_benchmark_setting_argument(parser)
    asapquery_system.add_arguments(parser)
    parser.add_argument("--asapquery-only", action="store_true",
                        help="run no ASAPQuery-backend arm, only VictoriaMetrics and ASAPQuery")
    parser.add_argument("--failure-probability", type=float, default=0.01,
                        help="the probability that an answer misses its arm's error target, which "
                             "ASAPQuery-backend's control_plane plans for; default 0.01")
    parser.add_argument("--regular-share", type=float, default=REGULAR_SHARE,
                        help="with --describe derived: a query is described as repeating at a fixed interval when at "
                             "least this share of the gaps between its evaluations is close to their median; "
                             f"default {REGULAR_SHARE}")
    parser.add_argument("--regular-tolerance-ms", type=float, default=REGULAR_TOLERANCE_MS,
                        help="how far from the median, in ms, such a gap may be; "
                             f"default {REGULAR_TOLERANCE_MS}")
    parser.add_argument("--keep-data", action="store_true")
    args = parser.parse_args(argv)
    if args.deployment == "shared-storage":
        parser.error("shared-storage needs VictoriaMetrics cluster binaries and is not implemented yet")
    if not 0 < args.failure_probability < 1:
        parser.error("--failure-probability must be between 0 and 1")
    if not 0 < args.regular_share <= 1 or args.regular_tolerance_ms < 0:
        parser.error("--regular-share must be above 0 and at most 1, and --regular-tolerance-ms not negative")
    if args.asapquery_only and not args.asapquery:
        parser.error("--asapquery-only needs --asapquery")
    args.system_files = systems.system_files(parser, args)
    adapters = [systems.adapter_of(args, key) for key in (args.reference, args.candidate)]
    if adapters[0] == "asapquery-backend":
        parser.error(f"--reference: {systems.display_name(args, args.reference)} answers only the queries its "
                     "planner plans, on one "
                     "instance per plan, and the comparison needs one reference run that answers every request; give "
                     f"a {systems.VICTORIAMETRICS} or {asapquery_system.NAME} system file")
    args.query_text_candidate = adapters[1] != "asapquery-backend" and not (args.victoriametrics_only
                                                                            or args.asapquery_only)
    if args.query_text_candidate and args.arm:
        parser.error(f"--arm says how {systems.BACKEND} is planned; the --candidate is not one")
    args.arm = ([] if args.victoriametrics_only or args.asapquery_only or args.query_text_candidate
                else args.arm or ["noraw-eps0.01"])
    if adapters.count("victoriametrics") == 2 and args.victoriametrics_flag:
        parser.error(f"--victoriametrics-flag: both systems are {systems.VICTORIAMETRICS}; put the flags in their "
                     "system files")
    if adapters[0] != "victoriametrics" and (args.victoriametrics_only or args.reuse_victoriametrics_run):
        parser.error("--victoriametrics-only and --reuse-victoriametrics-run need a VictoriaMetrics --reference")
    if args.asapquery and "asapquery" in adapters:
        parser.error("--asapquery: --reference or --candidate already is an ASAPQuery system file")
    if args.asapquery:
        path = os.path.abspath(args.asapquery)
        if not os.path.isfile(path) or systems.system_file_adapter(path) != "asapquery":
            parser.error(f"--asapquery: {path} is not a system file of asapquery")
        args.system_files["asapquery"] = path
    systems.check_asapquery(parser, args, reads_prepared_data=True)
    intervals = args.asapquery_ingestion_intervals_ms
    args.asapquery_ingestion_interval_ms = intervals if len(intervals) > 1 else next(iter(intervals.values()), None)
    spec = read_json(args.spec)
    wanted = args.schedules or [s["name"] for s in spec["schedules"]]
    unknown = set(wanted) - {s["name"] for s in spec["schedules"]}
    if unknown:
        parser.error(f"the spec has no schedules {sorted(unknown)}")
    env = prepared_environment(args)
    results = [run_scope(args, spec, scope, env) for scope in spec["schedules"] if scope["name"] in wanted]
    print(json.dumps([{"scope": r["scope"], "requests": r["requests"],
                       "arms": {arm: {"planning": a["planning"], "comparison": a.get("comparison", {}).get("overall")}
                                for arm, a in r["arms"].items()}} for r in results], indent=1))


if __name__ == "__main__":
    main()
