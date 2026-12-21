"""ASAPQuery as a system of a scheduled run: its own planner (asap-planner) writes the sketch configuration for the
schedule's queries, its query engine (query_engine_rust) answers from it and forwards every query it cannot answer to
a VictoriaMetrics raw store, which receives every sample too."""

import json
import os
import re
import shutil
import statistics
import subprocess
import sys
from concurrent.futures import ThreadPoolExecutor

import run_use_case_on_systems as systems

NAME = "ASAPQuery"
ENGINE_DEFAULT_INGESTION_INTERVAL_MS = 15_000
PLANNED_FILES = ("inference_config.yaml", "streaming_config.yaml")
DESTINATION = re.compile(r"query='(.*)' destination=(\w+)")


def promql_text(entry):
    return next((t["text"] for t in entry["query"]["texts"] if t["language"] == "PromQl"), None)


def repeat_interval_ms(evaluation_times_ms):
    """The median gap between a query's evaluations; ASAPQuery's planner takes one repeat interval per query."""
    times = sorted(set(evaluation_times_ms))
    gaps = [b - a for a, b in zip(times, times[1:])]
    return max(1000, int(statistics.median(gaps))) if gaps else 60_000


def metric_labels(prepared):
    """Label names per metric over the prepared data files' series, as ASAPQuery's planner takes them."""
    labels = {}
    for file in prepared["files"]:
        series = os.path.join(file["prepared"], "series.jsonl.zst")
        out = subprocess.run(["zstd", "-dc", series], capture_output=True, check=True).stdout
        for line in out.splitlines():
            names = json.loads(line)["labels"]
            labels.setdefault(names["__name__"], set()).update(n for n in names if n != "__name__")
    return {metric: sorted(names) for metric, names in sorted(labels.items())}


def controller_config(queries, labels):
    """ASAPQuery's planner input: each query in a group of its own, with its repeat interval."""
    return {"query_groups": [{"id": number, "queries": [text], "repetition_delay_ms": interval,
                              "controller_options": {"accuracy_sla": 0.95, "latency_sla_ms": 1000}}
                             for number, (_, text, interval) in enumerate(queries, start=1)],
            "metrics": [{"metric": metric, "labels": names} for metric, names in labels.items()],
            "aggregate_cleanup": {"policy": "read_based"}}


def run_planner(args, config, out):
    os.makedirs(out, exist_ok=True)
    path = os.path.join(out, "planner-input.yaml")
    with open(path, "w") as f:
        json.dump(config, f, indent=1)  # JSON is YAML
    done = subprocess.run([os.path.join(args.asapquery_dir, "asap-planner"), "--input_config", path,
                           "--output_dir", out, "--streaming_engine", "precompute",
                           "--data-ingestion-interval-ms", str(args.asapquery_ingestion_interval_ms)],
                          capture_output=True, text=True, timeout=args.probe_timeout)
    if done.returncode != 0:
        lines = (done.stderr + done.stdout).strip().splitlines()
        return None, (lines or ["asap-planner failed"])[-1]
    return out, None


def planned_query_texts(out):
    import yaml
    with open(os.path.join(out, "inference_config.yaml")) as f:
        return [q["query"] for q in (yaml.safe_load(f) or {}).get("queries") or []]


def plan(args, described, prepared, workdir):
    """Plans each query alone, then every query the planner accepted alone together. Returns the planned directory
    and, per query id, what ASAPQuery's planner did: `planned` (it wrote a query config), `no config` (it ran but
    wrote none, so the query engine forwards the query) or the planner's error (forwarded too)."""
    root = os.path.join(workdir, "asapquery-planning")
    shutil.rmtree(root, ignore_errors=True)
    labels = metric_labels(prepared)
    queries = [(entry["id"], promql_text(entry), repeat_interval_ms(entry["evaluation_times_ms"]))
               for entry in described["queries"] if promql_text(entry) is not None]

    def probe(item):
        number, query = item
        out, error = run_planner(args, controller_config([query], labels), os.path.join(root, f"q{number}"))
        if error:
            return query[0], error
        return query[0], "planned" if planned_query_texts(out) else "no config"

    with ThreadPoolExecutor(max_workers=args.probe_parallel) as pool:
        outcome = dict(pool.map(probe, enumerate(queries)))
    accepted = [query for query in queries if outcome[query[0]] in ("planned", "no config")]
    out, error = run_planner(args, controller_config(accepted, labels), os.path.join(root, "together"))
    if error:
        raise RuntimeError(f"ASAPQuery's planner refused the queries it accepted one by one: {error}")
    return out, outcome


def start(args, workdir, name, planned):
    store, store_flags, store_data = systems.start_victoriametrics(args, workdir, f"{name}-raw-store")
    query_port, ingest_port = systems.free_port(), systems.free_port()
    output = os.path.join(workdir, f"{name}-output")
    shutil.rmtree(output, ignore_errors=True)
    os.makedirs(output)
    config = os.path.join(workdir, f"{name}-engine-config.yaml")
    with open(config, "w") as f:
        json.dump({"output_dir": output, "data_ingestion_interval_ms": args.asapquery_ingestion_interval_ms,
                   "http_server": {"port": query_port},
                   "backend": {"type": "prometheus", "server": store_flags[1], "health_endpoint": "/health",
                               "forward_unsupported_queries": True},
                   "ingest": {"type": "http_remote_write", "port": ingest_port},
                   **{key: os.path.join(os.path.abspath(planned), f"{key}.yaml")
                      for key in ("inference_config", "streaming_config")}}, f)
    url = f"http://127.0.0.1:{query_port}"
    try:
        server = systems.Server(NAME, [os.path.join(args.asapquery_dir, "query_engine_rust"), "--config-file", config,
                                       *args.asapquery_flag],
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
    # Each component is measured by its own cgroup: the engine takes no --server-cgroup-directory.
    server.cgroup_directory = None
    return server, flags, store_data


def destinations(log_directory, described):
    """Per query id, how many of its requests the query engine answered itself (`asap`), forwarded
    (`prometheus`) or failed (`none_*`), from the engine's log."""
    by_text = {}
    for name in sorted(os.listdir(log_directory)):
        with open(os.path.join(log_directory, name), errors="replace") as f:
            for line in f:
                found = DESTINATION.search(line)
                if found:
                    counts = by_text.setdefault(found.group(1), {})
                    counts[found.group(2)] = counts.get(found.group(2), 0) + 1
    return {entry["id"]: by_text.get(promql_text(entry), {}) for entry in described["queries"]}


def check_tools(parser, args):
    for binary in ("asap-planner", "query_engine_rust"):
        if not os.path.isfile(os.path.join(args.asapquery_dir, binary)):
            parser.error(f"--asapquery-dir {args.asapquery_dir} has no {binary}")
    if not shutil.which("zstd"):
        parser.error("ASAPQuery's planner needs the metrics' label names, read from the prepared data with zstd")
    try:
        import yaml  # noqa: F401
    except ImportError:
        print("ASAPQuery's planner output is read with PyYAML: pip install pyyaml", file=sys.stderr)
        raise
