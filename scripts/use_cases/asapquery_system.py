"""ASAPQuery as a system of a scheduled run: its own planner (asap-planner) writes the sketch configuration for the
schedule's queries, its query engine (query_engine_rust) answers from it and forwards every query it cannot answer to
a VictoriaMetrics raw store, which receives every sample too."""

import json
import os
import re
import shutil
import statistics
import subprocess
from concurrent.futures import ThreadPoolExecutor

NAME = "ASAPQuery"
PLANNED_FILES = ("inference_config.yaml", "streaming_config.yaml")
SINGLE_EVALUATION_INTERVAL_MS = 60_000
MINIMUM_INTERVAL_MS = 1000
AGGREGATE_CLEANUP = "read_based"
DESTINATION = re.compile(r"query='(.*)' destination=(\w+)")


def promql_text(entry):
    return next((t["text"] for t in entry["query"]["texts"] if t["language"] == "PromQl"), None)


def add_arguments(parser):
    """What ASAPQuery's planner is asked for."""
    parser.add_argument("--asapquery-accuracy-sla", type=float, default=0.95,
                        help="the accuracy each query asks ASAPQuery's planner for; default 0.95")
    parser.add_argument("--asapquery-latency-sla-ms", type=int, default=1000,
                        help="the latency, in ms, each query asks ASAPQuery's planner for; default 1000")
    parser.add_argument("--asapquery-aggregate-cleanup", default=AGGREGATE_CLEANUP, metavar="POLICY",
                        help="aggregate_cleanup policy in ASAPQuery's planner input: when its query engine drops the "
                             f"sketches it holds; default {AGGREGATE_CLEANUP}")
    parser.add_argument("--asapquery-single-evaluation-interval-ms", type=int, default=SINGLE_EVALUATION_INTERVAL_MS,
                        help="the repeat interval, in ms, ASAPQuery's planner is given for a query evaluated once; "
                             f"default {SINGLE_EVALUATION_INTERVAL_MS}")
    parser.add_argument("--asapquery-minimum-interval-ms", type=int, default=MINIMUM_INTERVAL_MS,
                        help="the shortest repeat interval, in ms, ASAPQuery's planner is given; "
                             f"default {MINIMUM_INTERVAL_MS}")


def settings_of(args):
    return {name: getattr(args, name) for name in (
        "asapquery_accuracy_sla", "asapquery_latency_sla_ms", "asapquery_aggregate_cleanup",
        "asapquery_single_evaluation_interval_ms", "asapquery_minimum_interval_ms")}


def repeat_interval_ms(evaluation_times_ms, single=SINGLE_EVALUATION_INTERVAL_MS, minimum=MINIMUM_INTERVAL_MS):
    """The median gap between a query's evaluations; ASAPQuery's planner takes one repeat interval per query."""
    times = sorted(set(evaluation_times_ms))
    gaps = [b - a for a, b in zip(times, times[1:])]
    return max(minimum, int(statistics.median(gaps))) if gaps else single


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


def controller_config(queries, labels, accuracy_sla, latency_sla_ms, aggregate_cleanup=AGGREGATE_CLEANUP):
    """ASAPQuery's planner input: each query in a group of its own, with its repeat interval."""
    return {"query_groups": [{"id": number, "queries": [text], "repetition_delay_ms": interval,
                              "controller_options": {"accuracy_sla": accuracy_sla,
                                                     "latency_sla_ms": latency_sla_ms}}
                             for number, (_, text, interval) in enumerate(queries, start=1)],
            "metrics": [{"metric": metric, "labels": names} for metric, names in labels.items()],
            "aggregate_cleanup": {"policy": aggregate_cleanup}}


def run_planner(args, config, out):
    os.makedirs(out, exist_ok=True)
    path = os.path.join(out, "planner-input.yaml")
    with open(path, "w") as f:
        json.dump(config, f, indent=1)  # JSON is YAML
    done = subprocess.run([args.asapquery_planner, "--input_config", path,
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


def plan(args, described, labels, root):
    """Plans each query alone, then every query the planner accepted alone together. Returns the planned directory
    and, per query id, what ASAPQuery's planner did: `planned` (it wrote a query config), `no config` (it ran but
    wrote none, so the query engine forwards the query) or the planner's error (forwarded too)."""
    shutil.rmtree(root, ignore_errors=True)
    queries = [(entry["id"], promql_text(entry),
                repeat_interval_ms(entry["evaluation_times_ms"], args.asapquery_single_evaluation_interval_ms,
                                   args.asapquery_minimum_interval_ms))
               for entry in described["queries"] if promql_text(entry) is not None]

    def planned(members, name):
        return run_planner(args, controller_config(members, labels, args.asapquery_accuracy_sla,
                                                   args.asapquery_latency_sla_ms, args.asapquery_aggregate_cleanup),
                           os.path.join(root, name))

    def probe(item):
        number, query = item
        out, error = planned([query], f"q{number}")
        if error:
            return query[0], error
        return query[0], "planned" if planned_query_texts(out) else "no config"

    with ThreadPoolExecutor(max_workers=args.probe_parallel) as pool:
        outcome = dict(pool.map(probe, enumerate(queries)))
    accepted = [query for query in queries if outcome[query[0]] in ("planned", "no config")]
    out, error = planned(accepted, "together")
    if error:
        raise RuntimeError(f"ASAPQuery's planner refused the queries it accepted one by one: {error}")
    return out, outcome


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


def check_tools(parser, reads_prepared_data=True):
    if reads_prepared_data and not shutil.which("zstd"):
        parser.error("ASAPQuery's planner needs the metrics' label names, read from the prepared data with zstd")
    try:
        import yaml  # noqa: F401
    except ImportError:
        parser.error("ASAPQuery's planner output is read with PyYAML: pip install pyyaml")


def ingestion_interval_ms(parser, system_file):
    import yaml
    with open(system_file) as f:
        settings = (yaml.safe_load(f) or {}).get("settings") or {}
    interval = str(settings.get("data_ingestion_interval_ms", ""))
    if not interval.isdigit() or int(interval) == 0:
        parser.error(f"{system_file}: settings.data_ingestion_interval_ms, the sample interval ASAPQuery's planner "
                     "and query engine assume, is a positive number of milliseconds")
    return int(interval)
