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

import run_use_case as in_process
import run_use_case_on_systems as systems

REPO = in_process.REPO
VARIANT = "query-text"
REGULAR_SHARE = 0.9
REGULAR_TOLERANCE_MS = 1000
NO_DISTRIBUTED_MODE = f"{systems.BACKEND} has no distributed mode"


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
    cmd = [args.approxbench, "system-bench", "prepare-data", "--workload", workload_path, "--data-root",
           args.data_root, "--facts-output", facts]
    window = None
    if args.facts_leading_ms is not None:
        workload = read_json(workload_path)
        start = workload["start_ms"]
        window = (start, start + args.facts_leading_ms)
        cmd += ["--facts-after-ms", window[0], "--facts-through-ms", window[1]]
    prepared = json.loads(run(cmd, env=env, capture=True))
    return facts, prepared, window


def regular_interval(times):
    gaps = [b - a for a, b in zip(times, times[1:]) if b > a]
    if len(gaps) < 2:
        return None
    middle = statistics.median(gaps)
    close = sum(1 for gap in gaps if abs(gap - middle) <= REGULAR_TOLERANCE_MS)
    return int(round(middle)) if close >= REGULAR_SHARE * len(gaps) else None


def predictability(classes, ad_hoc_classes):
    if classes and set(classes) <= set(ad_hoc_classes):
        return "ad_hoc"
    return {"predictable": {"known_at": None}}


def describe_query(entry, mode, span_seconds, ad_hoc_classes=()):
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
    interval = regular_interval(times)
    if interval:
        return ("repeating", {**description,
                              "demand": {"fixed_interval_at": {"interval": interval, "evaluation_phase": times[0]}}}), None
    rate = len(entry["evaluation_times_ms"]) / max(span_seconds, 1e-3)
    return ("repeating", {**description,
                          "demand": {"estimated_rate": {"expected_rate": rate, "observed_at": None,
                                                        "valid_for": None}}}), None


def planner_workload(described, facts, mode, max_error, failure_probability, ad_hoc_classes=()):
    first, last = described["first_send_ms"], described["last_send_ms"]
    span_seconds = ((last or 0) - (first or 0)) / 1000.0
    batch, repeating, skipped, chosen = [], [], {}, {}
    batch_ids, repeating_ids = [], []
    for entry in described["queries"]:
        if entry["query"]["kind"] in ("labels", "label_values"):
            skipped[entry["id"]] = "a label request, not a query the planner plans"
            continue
        kept, why = describe_query(entry, mode, span_seconds, ad_hoc_classes)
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
    cmd = [os.path.join(args.backend_dir, "control_plane"), "--workload", path,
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
    if len(parts) > 1 and args.merge_plans_script:
        merged = os.path.join(workdir, f"{arm}-merged-plan.json")
        run([sys.executable, args.merge_plans_script, merged, *[path for path, _ in parts]])
        attempts.append({"merged_parts": len(parts), "queries": sum(len(members) for _, members in parts)})
        parts = [(merged, [q for _, members in parts for q in members])]
    return parts, unsupported, attempts


ASAPQUERY = "ASAPQuery"


def start_asapquery(args, workdir, name):
    """ASAPQuery's query engine with the planner output it was given, in front of a VictoriaMetrics raw store it
    forwards unanswered queries to; each in its own cgroup."""
    store, store_flags, store_data = systems.start_victoriametrics(args, workdir, f"{name}-raw-store")
    query_port, ingest_port = systems.free_port(), systems.free_port()
    output = os.path.join(workdir, f"{name}-output")
    shutil.rmtree(output, ignore_errors=True)
    os.makedirs(output)
    planned = os.path.abspath(args.asapquery_planner_output)
    config = os.path.join(workdir, f"{name}-engine-config.yaml")
    with open(config, "w") as f:
        json.dump({"output_dir": output, "http_server": {"port": query_port},
                   "backend": {"type": "prometheus", "server": store_flags[1], "health_endpoint": "/health",
                               "forward_unsupported_queries": True},
                   "ingest": {"type": "http_remote_write", "port": ingest_port},
                   "inference_config": os.path.join(planned, "inference_config.yaml"),
                   "streaming_config": os.path.join(planned, "streaming_config.yaml")}, f)
    url = f"http://127.0.0.1:{query_port}"
    try:
        server = systems.Server(ASAPQUERY, [os.path.join(args.asapquery_dir, "query_engine_rust"),
                                            "--config-file", config, *args.asapquery_flag],
                                url + "/api/v1/query?query=1", os.path.join(workdir, f"{name}-query-engine.log"),
                                args.own_cgroup)
    except RuntimeError:
        store.stop()
        raise
    server.companions.append(store)
    flags = ["--asapquery-url", url, "--asapquery-ingest-url", f"http://127.0.0.1:{ingest_port}",
             "--asapquery-raw-store-url", store_flags[1]]
    if server.cgroup_directory and store.cgroup_directory:
        flags += ["--asapquery-query-engine-cgroup-directory", server.cgroup_directory,
                  "--asapquery-raw-store-cgroup-directory", store.cgroup_directory]
    # The runner measures each component by its own cgroup, so the server needs no cgroup of its own here.
    server.cgroup_directory = None
    return server, flags, store_data


def saved_victoriametrics_run(path, workload):
    base = os.path.join(path, "results", "victoriametrics", f"{workload['name']}__{VARIANT}")
    if os.path.exists(base + ".scheduled.json"):
        print(f"reusing the VictoriaMetrics run in {path}", file=sys.stderr)
        return base, read_json(base + ".scheduled.json")
    return None


def loopback_only(server):
    if not shutil.which("ss"):
        return
    pids = {str(server.proc.pid)}
    children = subprocess.run(["pgrep", "-P", str(server.proc.pid)], capture_output=True, text=True).stdout.split()
    pids.update(children)
    listening = subprocess.run(["ss", "-ltnpH"], capture_output=True, text=True).stdout.splitlines()
    for line in listening:
        if any(f"pid={pid}," in line for pid in pids):
            address = line.split()[3]
            if not (address.startswith("127.") or address.startswith("[::1]") or address.startswith("[::ffff:127.")):
                server.stop()
                raise SystemExit(f"{server.name} listens on {address}, not only on loopback; stopped it")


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
        flags += ["--schedule-speed", args.speed]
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
    cmd = [args.approxbench, "system-bench", "compare-scheduled", "--reference", reference,
           "--output-directory", workdir, "--name", name]
    for candidate in candidates:
        cmd += ["--candidate", candidate + ".requests.jsonl.zst"]
    if not_answered_file is not None:
        cmd += ["--not-answered", not_answered_file]
    if args.query_data_age_bounds_ms:
        cmd += ["--query-data-age-bounds-ms", args.query_data_age_bounds_ms]
    return json.loads(run(cmd, capture=True))


def run_engine(args, engine, server, flags, workload, path, env):
    run_directory(path, workload)
    cmd = [args.approxbench, "system-bench", "periodic-queries", "--run-directory", path, "--system", engine,
           "--warmup-runs", "0", "--runs", "1", "--max-core-busy", args.max_core_busy, "--data-root", args.data_root,
           *flags, *scheduled_flags(args)]
    if server.cgroup_directory:
        cmd += ["--server-cgroup-directory", server.cgroup_directory]
    elif "--victoriametrics-deployment" not in flags:
        cmd += ["--cpu-and-memory", "not-measured"]
    run(cmd, env=env)
    results = os.path.join(path, "results", engine)
    base = f"{workload['name']}__{VARIANT}"
    summary = os.path.join(results, f"{base}.scheduled.json")
    if os.path.exists(summary):
        return os.path.join(results, base), read_json(summary)
    return None, read_json(os.path.join(results, f"{base}.cell.json"))["outcome"]


def not_run(error):
    return {"NotRun": {"error": str(error)}}


def start_and_run(args, engine, start, workload, path, env):
    try:
        server, flags, data = start()
    except Exception as error:
        return None, not_run(f"{engine} did not start: {error}")
    try:
        if engine == "asapquery":
            print("ASAPQuery's query engine listens on every address and has no setting for it: keep its ports "
                  "closed to other hosts while it runs", file=sys.stderr)
        else:
            loopback_only(server)
        return run_engine(args, engine, server, flags, workload, path, env)
    except Exception as error:
        return None, not_run(error)
    finally:
        server.stop()
        if not args.keep_data:
            shutil.rmtree(data, ignore_errors=True)


def run_on_cluster(args, scope, workload, path, env):
    flags = ["--victoriametrics-deployment", args.victoriametrics_deployment,
             "--victoriametrics-scope", scope["name"]]
    try:
        return run_engine(args, "victoriametrics", systems.ClusterTarget(), flags, workload, path, env)
    except Exception as error:
        return None, not_run(error)


def not_run_on_cluster():
    return {"planning": {"planned": False, "instances": 0, "attempts": [], "planned_queries": 0,
                         "why": NO_DISTRIBUTED_MODE},
            "descriptions": None, "not_planned": 0,
            "candidate": {"system": systems.BACKEND, "summary": {"NotRun": {"reason": NO_DISTRIBUTED_MODE}},
                          "parts": None}}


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
    run([args.approxbench, "system-bench", "describe-schedule", "--workload", workload_path, "--data-root",
         args.data_root, "--output", described_path], env=env)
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
    reference_path = os.path.join(workdir, "victoriametrics-run")
    if args.victoriametrics_deployment:
        reference = run_on_cluster(args, scope, workload, reference_path, env)
    elif args.reuse_victoriametrics_run and saved_victoriametrics_run(reference_path, workload):
        reference = saved_victoriametrics_run(reference_path, workload)
    else:
        reference = start_and_run(args, "victoriametrics",
                                  lambda: systems.start_victoriametrics(args, workdir, "victoriametrics"), workload,
                                  reference_path, env)
    result["reference"] = {"system": systems.VICTORIAMETRICS, "summary": reference[1]}
    reference_requests = reference[0] and reference[0] + ".requests.jsonl.zst"
    if args.reference_requests:
        reference_requests = args.reference_requests
        result["reference_requests"] = reference_requests
        if reference[0]:
            result["victoriametrics_comparison"] = compare_scheduled(args, reference_requests, [reference[0]],
                                                                     workdir, "victoriametrics")
    if args.asapquery_planner_output:
        output, summary = start_and_run(args, "asapquery", lambda: start_asapquery(args, workdir, "asapquery"),
                                        workload, os.path.join(workdir, "asapquery-run"), env)
        result["asapquery"] = {"system": ASAPQUERY, "summary": summary}
        if reference_requests and output:
            result["asapquery"]["comparison"] = compare_scheduled(args, reference_requests, [output], workdir,
                                                                  "asapquery")
    for arm in args.arm:
        if args.victoriametrics_deployment:
            print(f"{arm}: not run: {NO_DISTRIBUTED_MODE}", file=sys.stderr)
            result["arms"][arm] = not_run_on_cluster()
            continue
        max_error = in_process.max_error_of(arm)
        planner_input, chosen, skipped, ids = planner_workload(described, facts, args.describe, max_error, 0.01,
                                                               scope.get("ad_hoc_classes", []))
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
                args, "asapquery-backend",
                lambda: systems.start_backend(args, workdir, f"backend-{arm}-{number}", part_workload, plan_path,
                                              raw_store=False),
                part_workload, os.path.join(workdir, f"backend-{arm}-run-{number}"), env)
            if output:
                outputs.append(output)
            else:
                why = f"not sent: part {number} did not run: {why_not_run(summary)}"
                absent.update({q: why for q in members})
            summaries.append(summary)
            if isinstance(summary, dict) and summary.get("stopped"):
                stopped_part = (number, summary["stopped"])
        arm_result["candidate"] = {"system": systems.BACKEND, "summary": summaries[0] if len(parts) == 1 else None,
                                   "parts": summaries if len(parts) > 1 else None}
        if reference_requests and outputs:
            not_answered = None
            if filtered:
                not_answered = os.path.join(workdir, f"backend-{arm}-not-answered.json")
                write_json(not_answered, absent)
            arm_result["comparison"] = compare_scheduled(args, reference_requests, outputs, workdir, arm,
                                                         not_answered)
    write_json(os.path.join(workdir, "scope-result.json"), result)
    if result["reference"]["summary"]:
        append_records(os.path.join(args.grafana_data, "scheduled", "records.json"),
                       records_of(spec, result, time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())))
    return result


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
    return {"group": group, "requests": a["requests"], "both_answered": a["both_answered"],
            "identical": a["identical_answers"], "candidate_failed": a["candidate_failed"],
            "reference_failed": a["reference_failed"], "points": a["points"], "exact_points": a["exact_points"],
            "missing_points": a["missing_points"], "extra_points": a["extra_points"],
            "unbounded_error_points": a["unbounded_error_points"], "median_relative_error": a["relative_error_median"], "p99_relative_error": a["relative_error_p99"],
            "max_relative_error": a["relative_error_max"], "window_before_data": a["window_before_data"]}


def part_system(number):
    return f"{systems.BACKEND} part {number}"


def part_rows(parts):
    rows = []
    for number, summary in enumerate(parts or [], start=1):
        system = part_system(number)
        if isinstance(summary, dict) and "skipped" in summary:
            rows.append({"system": system, "stopped_because": summary["skipped"]})
        else:
            rows.append(total_row(system, summary))
    return rows


def records_of(spec, result, started):
    out = []
    reference = result["reference"]["summary"]
    for arm, arm_result in result["arms"].items():
        candidate = (arm_result.get("candidate") or {}).get("summary")
        parts = (arm_result.get("candidate") or {}).get("parts") or []
        systems_run = ([(systems.VICTORIAMETRICS, reference), (systems.BACKEND, candidate)] +
                       [(part_system(number), summary) for number, summary in enumerate(parts, start=1)])
        comparison = arm_result.get("comparison") or {}
        record = {"benchmark": "scheduled", "workload": spec["name"], "scope": result["scope"], "arm": arm,
                  "run_id": f"{spec['name']}-{result['scope']}-{arm}-{started}", "start": started,
                  "settings": result["settings"], "requests": result["requests"], "planning": arm_result["planning"],
                  "not_planned": arm_result["not_planned"],
                  "latency": [row for system, summary in systems_run for row in latency_rows(system, summary)],
                  "writes": [row for system, summary in systems_run for row in write_rows(system, summary)],
                  "network": [row for system, summary in systems_run for row in network_rows(system, summary)],
                  "totals": [total_row(systems.VICTORIAMETRICS, reference)] +
                            ([total_row(systems.BACKEND, candidate)] if candidate else []) + part_rows(parts),
                  "agreement": ([agreement_row("all", comparison["overall"]),
                                 agreement_row("windows inside the data", comparison["without_window_before_data"])] +
                                [agreement_row(group, a) for group, a in comparison["by_class_and_kind"].items()])
                  if comparison else [],
                  "failures": [{"side": side, "kind": kind, "requests": count}
                               for side, kinds in comparison.get("failures", {}).items()
                               for kind, count in kinds.items()]}
        out.append(record)
    if "asapquery" in result:
        summary, comparison = result["asapquery"]["summary"], result["asapquery"].get("comparison") or {}
        systems_run = [(systems.VICTORIAMETRICS, reference), (ASAPQUERY, summary)]
        out.append({"benchmark": "scheduled", "workload": spec["name"], "scope": result["scope"], "arm": "asapquery",
                    "run_id": f"{spec['name']}-{result['scope']}-asapquery-{started}", "start": started,
                    "settings": result["settings"], "requests": result["requests"],
                    "latency": [row for system, s in systems_run for row in latency_rows(system, s)],
                    "writes": [row for system, s in systems_run for row in write_rows(system, s)],
                    "network": [row for system, s in systems_run for row in network_rows(system, s)],
                    "totals": [total_row(system, s) for system, s in systems_run],
                    "agreement": ([agreement_row("all", comparison["overall"]),
                                   agreement_row("windows inside the data", comparison["without_window_before_data"])] +
                                  [agreement_row(group, a) for group, a in comparison["by_class_and_kind"].items()])
                    if comparison else [],
                    "failures": [{"side": side, "kind": kind, "requests": count}
                                 for side, kinds in comparison.get("failures", {}).items()
                                 for kind, count in kinds.items()]})
    return out


def append_records(path, records):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    existing = read_json(path) if os.path.exists(path) else []
    ids = {r["run_id"] for r in records}
    write_json(path, [r for r in existing if r["run_id"] not in ids] + records)


def settings_of(args):
    return {"written_through": args.written_through, "written_through_lag_ms": args.written_through_lag_ms,
            "speed": args.speed, "senders": args.senders, "idle_check_interval_ms": args.idle_check_interval_ms,
            "describe": args.describe, "facts_leading_ms": args.facts_leading_ms, "deployment": args.deployment,
            "filter": args.filter, "arms": args.arm, "victoriametrics_flags": args.victoriametrics_flag,
            "backend_flags": args.backend_flag, "request_timeout_seconds": args.request_timeout_seconds,
            "harness_late_limit_ms": args.harness_late_limit_ms, "flush_each_write": args.flush_each_write,
            "write_batch_samples": args.write_batch_samples, "write_flush_interval_ms": args.write_flush_interval_ms,
            "write_connections": args.write_connections,
            "reference_requests": args.reference_requests, "victoriametrics_only": args.victoriametrics_only,
            "victoriametrics_deployment": args.victoriametrics_deployment,
            "network_interfaces": args.network_interface, "merge_plans_script": args.merge_plans_script,
            "asapquery_planner_output": args.asapquery_planner_output, "asapquery_flags": args.asapquery_flag,
            "reuse_victoriametrics_run": args.reuse_victoriametrics_run}


def main(argv=None):
    parser = argparse.ArgumentParser(description="Run a scheduled workload on VictoriaMetrics and on "
                                                 "ASAPQuery-backend, each schedule on its own instances, and "
                                                 "compare their answers request by request")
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
                        help="the Grafana data directory; each run is added to scheduled/records.json under it")
    parser.add_argument("--approxbench", default=os.environ.get("APPROXBENCH", "approxbench"),
                        help="the approxbench binary; default $APPROXBENCH, else approxbench on PATH")
    parser.add_argument("--backend-dir", default=systems.default_backend_dir())
    parser.add_argument("--accept-backend-commit", metavar="COMMIT")
    parser.add_argument("--victoriametrics", default=shutil.which("victoria-metrics") or "victoria-metrics")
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
                        help="repeatable; one more flag for the single-node VictoriaMetrics server, such as "
                             "-search.maxQueryDuration=5m; default the server's own limits; a cluster's components "
                             "take theirs from the layout file's flag lines")
    parser.add_argument("--backend-flag", action="append", default=[],
                        help="repeatable; one more data_plane argument")
    parser.add_argument("--request-timeout-seconds", type=int,
                        help="how long one HTTP request to either system may take: a write, a mark that data is "
                             "written through a time, or a query; default the benchmark's own, 600")
    parser.add_argument("--harness-late-limit-ms", type=float,
                        help="with more than one sender: the run kept its own time when the 99th percentile of how "
                             "late the harness itself sent its writes, and that of its requests, are each at most this; default 100")
    parser.add_argument("--victoriametrics-deployment", metavar="FILE",
                        help="run VictoriaMetrics as the cluster this deployment file describes (as "
                             "scripts/extbench-up-victoriametrics-cluster.sh writes it) instead of starting a "
                             "single-node server: each schedule's requests go to the select entry point that lists "
                             "its name; ASAPQuery-backend has no distributed mode, so its arms are recorded as not "
                             "run; default a single-node server on this host")
    parser.add_argument("--network-interface", action="append", default=[],
                        help="repeatable; a network interface of this host, such as eth1, whose received and sent "
                             "bytes each run records; a cluster's deployment file names its machines' own; default "
                             "none")
    parser.add_argument("--merge-plans-script",
                        help="ASAPQuery-backend's eval/harness/merge_plans.py: when the queries plan only in parts, "
                             "merge the parts into one plan that one backend instance runs, so data is written once; "
                             "default each part on an instance of its own")
    parser.add_argument("--asapquery-planner-output",
                        help="a directory with ASAPQuery's planner output (inference_config.yaml, "
                             "streaming_config.yaml): also run ASAPQuery, its query engine in front of a "
                             "VictoriaMetrics raw store it forwards unanswered queries to; default not run")
    parser.add_argument("--asapquery-dir", help="the directory of ASAPQuery's query_engine_rust binary")
    parser.add_argument("--asapquery-flag", action="append", default=[],
                        help="repeatable; one more KEY=VALUE override for ASAPQuery's engine configuration, such as "
                             "precompute_engine.num_workers=16")
    parser.add_argument("--asapquery-only", action="store_true",
                        help="run no ASAPQuery-backend arm, only VictoriaMetrics and ASAPQuery")
    parser.add_argument("--reuse-victoriametrics-run", action="store_true",
                        help="use the VictoriaMetrics run already in a schedule's run folder, such as one copied "
                             "from a run on another host, instead of running VictoriaMetrics again")
    parser.add_argument("--keep-data", action="store_true")
    args = parser.parse_args(argv)
    if args.victoriametrics_deployment and args.victoriametrics_flag:
        parser.error("--victoriametrics-flag is for the single-node server and would do nothing on a cluster: give "
                     "the cluster's components their flags in the layout file's flag lines")
    if args.deployment == "shared-storage":
        parser.error("shared-storage needs VictoriaMetrics cluster binaries and is not implemented yet")
    if args.asapquery_planner_output and not args.asapquery_dir:
        parser.error("--asapquery-planner-output needs --asapquery-dir")
    if args.asapquery_only and not args.asapquery_planner_output:
        parser.error("--asapquery-only needs --asapquery-planner-output")
    args.arm = [] if args.victoriametrics_only or args.asapquery_only else args.arm or ["noraw-eps0.01"]
    args.reference, args.candidate = "victoriametrics", "asapquery-backend"
    if args.arm and not args.victoriametrics_deployment:
        systems.check_backend_pin(parser, args)
    args.own_cgroup = systems.own_cgroup_available()
    if not args.own_cgroup:
        print("the servers run without a cgroup v2 group of their own, so their CPU and memory are not measured",
              file=sys.stderr)
    args.forward_unplanned_queries = False
    spec = read_json(args.spec)
    wanted = args.schedules or [s["name"] for s in spec["schedules"]]
    unknown = set(wanted) - {s["name"] for s in spec["schedules"]}
    if unknown:
        parser.error(f"the spec has no schedules {sorted(unknown)}")
    if args.victoriametrics_deployment and len(wanted) > 1:
        parser.error("a VictoriaMetrics cluster keeps the data of an earlier schedule's run: run one schedule per "
                     "cluster start (--schedule)")
    env = prepared_environment(args)
    results = [run_scope(args, spec, scope, env) for scope in spec["schedules"] if scope["name"] in wanted]
    print(json.dumps([{"scope": r["scope"], "requests": r["requests"],
                       "arms": {arm: {"planning": a["planning"], "comparison": a.get("comparison", {}).get("overall")}
                                for arm, a in r["arms"].items()}} for r in results], indent=1))


if __name__ == "__main__":
    main()
