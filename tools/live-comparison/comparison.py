#!/usr/bin/env python3
"""Sends every query of a workload to AsapDB and to the compared system, and serves what it
measured on GET /metrics, for the comparison dashboard.

Each query is sent at its own interval, to both systems at the same moment and for the same
evaluation time, DELAY_S behind now so that both have the samples. An answer that AsapDB forwarded
from the database behind it is not AsapDB's. Latencies count, and answers are compared, only when
both systems answered, so both are over the same queries. One query is sent at a time, and answers
are parsed after both have arrived, so that queries do not slow each other down.

  comparison_requests_total{system,query,outcome}  answered, empty, refused (HTTP 4xx), failed,
                                                   forwarded (answered by the database behind AsapDB)
  comparison_skipped_total{query}                  times not asked for, because the queries before
                                                   took too long
  comparison_latency_seconds{system,query}         histogram, when both answered
  comparison_relative_error{query,over}            |AsapDB - compared| / |compared|, latest answer:
                                                   "max" and "mean" over its values
  comparison_unmatched_series{query}               series in only one of the two latest answers
  comparison_unmatched_points{query}               points in only one of them, of the series in both
  comparison_answer{system,query,series}           the latest answer, at most 20 series
  comparison_cpu_seconds_total{system,service}, comparison_memory_bytes{system,service}
                                                   of the containers, from Docker
  comparison_disk_bytes{system,service}            of the containers' volumes, from Docker, once
                                                   a minute

Settings (environment): ASAPDB_URL, COMPARED_NAME, COMPARED_URL, and PROJECT, the Compose project
whose services are `asapdb`, `compared` and, optionally, `database`: the one behind AsapDB, whose
cost counts on AsapDB's side. DELAY_S is 20 by default. The workload is /workload.json.
"""
import bisect
import http.client
import http.server
import itertools
import json
import math
import os
import socket
import sys
import threading
import time
import urllib.error
import urllib.parse
import urllib.request

NAMES = {"prometheus": "Prometheus", "victoriametrics": "VictoriaMetrics"}
ASAPDB, COMPARED = "AsapDB", NAMES.get(os.environ["COMPARED_NAME"], os.environ["COMPARED_NAME"])
URLS = {ASAPDB: os.environ["ASAPDB_URL"], COMPARED: os.environ["COMPARED_URL"]}
# Compose service -> the system its cost belongs to
SERVICES = {"asapdb": ASAPDB, "database": ASAPDB, "compared": COMPARED}
# AsapDB answers for a time once its allowed lateness (15 s by default) has passed.
DELAY_S = float(os.environ.get("DELAY_S", "20"))
TIMEOUT_S, MAX_SERIES = 60, 20
BUCKETS = [float(f"{0.0005 * 1.1 ** i:.4g}") for i in range(124)]  # 0.5 ms to 62 s
OUTCOMES = {ASAPDB: ["answered", "empty", "refused", "failed", "forwarded"],
            COMPARED: ["answered", "empty", "refused", "failed"]}
# What a broken connection or an answer of an unexpected form raises.
BAD_ANSWER = (OSError, http.client.HTTPException, ValueError, LookupError, TypeError,
              AttributeError)

sending = threading.Lock()  # held while one query is with both systems
lock = threading.Lock()  # for the measurements below
requests, skipped = {}, {}  # (system, query, outcome) -> count, query -> count
latencies = {}  # (system, query) -> [counts per bucket, sum]
gauges = {}  # query -> its lines of the latest comparison
costs = []


def queries():
    """The workload's repeating queries as (text, interval, phase, range), times in seconds."""
    workload = json.load(open("/workload.json"))["query_workload"]
    if workload["language"] not in ("promql", "metricsql"):
        sys.exit("the comparison sends PromQL queries only; this workload has SQL queries")
    if workload.get("query_batch"):
        print(f"not compared, they do not repeat: the {len(workload['query_batch'])} queries of "
              "query_batch", file=sys.stderr)
    for entry in workload.get("repeating_queries", []):
        demand = entry["demand"]
        if "fixed_interval_at" in demand:
            at = demand["fixed_interval_at"]
            interval, phase = at["interval"] / 1000, at.get("evaluation_phase", 0) / 1000
        elif "estimated_rate" in demand:
            interval, phase = 1 / demand["estimated_rate"]["expected_rate"], 0
        else:
            print(f"not compared, it has no fixed interval: {entry['query']}", file=sys.stderr)
            continue
        yield entry["query"], interval, phase, entry.get("range_evaluation")


def ask(system, query, at, span):
    """One request: (outcome, seconds, body). An "answered" body is still to be read by `read`."""
    path, params = "query", {"query": query, "time": at}
    if span:
        path = "query_range"
        params = {"query": query, "start": at - span["span_ms"] / 1000, "end": at,
                  "step": span["step_ms"] / 1000}
    url = f"{URLS[system]}/api/v1/{path}?{urllib.parse.urlencode(params)}"
    started = time.perf_counter()
    try:
        with urllib.request.urlopen(url, timeout=TIMEOUT_S) as response:
            body = response.read()
            forwarded = (system == ASAPDB
                         and response.headers.get("x-asap-execution") == "forwarded")
    except urllib.error.HTTPError as error:
        return ("refused" if error.code < 500 else "failed"), None, None
    except BAD_ANSWER:
        return "failed", None, None
    return ("forwarded" if forwarded else "answered"), time.perf_counter() - started, body


def read(outcome, seconds, body):
    """The result of `ask` with the body parsed: (outcome, seconds, {series: {time: value}})."""
    if outcome != "answered":
        return outcome, seconds, {}
    answer = {}
    try:
        data = json.loads(body)["data"]
        if data["resultType"] == "scalar":
            data["result"] = [{"metric": {}, "value": data["result"]}]
        for series in data["result"]:
            labels = ", ".join(f"{k}={v}" for k, v in sorted(series["metric"].items()) if v)
            points = series.get("values") or [series["value"]]
            answer[labels or "(no labels)"] = {float(t): float(v) for t, v in points}
    except BAD_ANSWER:
        return "failed", None, {}
    return ("answered" if answer else "empty"), seconds, answer


def ask_both(query, at, span, first):
    """Asks both systems at the same moment, `first` a hair earlier: {system: result of `read`}."""
    replies = {}
    threads = [threading.Thread(target=lambda s=s: replies.update({s: ask(s, query, at, span)}))
               for s in sorted(URLS, key=lambda s: s != first)]
    with sending:
        for thread in threads:
            thread.start()
        for thread in threads:
            thread.join()
        # Parsing holds the interpreter: it would count as latency if a request were under way.
        return {system: read(*reply) for system, reply in replies.items()}


def relative_error(ours, theirs):
    if ours == theirs or (math.isnan(ours) and math.isnan(theirs)):
        return 0.0
    if theirs == 0 or not (math.isfinite(ours) and math.isfinite(theirs)):
        return math.inf
    return abs(ours - theirs) / abs(theirs)


def compare(name, ours, theirs):
    """The lines of one comparison of two answers."""
    errors = [relative_error(value, theirs[series][t])
              for series, points in ours.items() if series in theirs
              for t, value in points.items() if t in theirs[series]]
    unmatched = sum(len(ours[series].keys() ^ theirs[series].keys())
                    for series in ours.keys() & theirs.keys())
    lines = [f'comparison_unmatched_series{{query="{name}"}} {len(ours.keys() ^ theirs.keys())}',
             f'comparison_unmatched_points{{query="{name}"}} {unmatched}']
    if errors:
        for over, value in ("max", max(errors)), ("mean", sum(errors) / len(errors)):
            lines.append(f'comparison_relative_error{{query="{name}",over="{over}"}} {number(value)}')
    shown = sorted(ours.keys() | theirs.keys())[:MAX_SERIES]
    for system, answer in (ASAPDB, ours), (COMPARED, theirs):
        for series in shown:
            if series in answer:
                value = answer[series][max(answer[series])]
                lines.append(f'comparison_answer{{system="{system}",query="{name}",'
                             f'series="{escape(series)}"}} {number(value)}')
    return lines


def record(name, results):
    """Counts one query's results from both systems and compares the answers."""
    both_answered = all(outcome == "answered" for outcome, _, _ in results.values())
    compared = compare(name, results[ASAPDB][2], results[COMPARED][2]) if both_answered else []
    with lock:
        for system, (outcome, seconds, _) in results.items():
            requests[system, name, outcome] += 1
            if both_answered:
                counts = latencies[system, name]
                counts[0][bisect.bisect_left(BUCKETS, seconds)] += 1
                counts[1] += seconds
        gauges[name] = compared


def run_query(name, query, interval, phase, span):
    """Sends one query to both systems at each of its evaluation times, forever."""
    def next_time():
        return (math.floor((time.time() - DELAY_S - phase) / interval) + 1) * interval + phase

    at = next_time()
    for first in itertools.cycle(URLS):
        time.sleep(max(0.0, at + DELAY_S - time.time()))
        record(name, ask_both(query, at, span, first))
        following = max(next_time(), at + interval)
        with lock:
            skipped[name] += round((following - at) / interval) - 1
        at = following


class DockerConnection(http.client.HTTPConnection):
    """HTTP to the Docker daemon over its socket."""

    def connect(self):
        self.sock = socket.socket(socket.AF_UNIX)
        self.sock.settimeout(TIMEOUT_S)
        self.sock.connect("/var/run/docker.sock")


def docker(path):
    connection = DockerConnection("localhost")
    connection.request("GET", path)
    body = connection.getresponse().read()
    connection.close()
    return json.loads(body)


def service_costs(service, system, volume_bytes):
    """The lines of one service's CPU time, memory and volumes; none when it does not run."""
    labels = f'{{system="{system}",service="{service}"}}'
    filters = json.dumps({"label": [f"com.docker.compose.project={os.environ['PROJECT']}",
                                    f"com.docker.compose.service={service}"]})
    lines = []
    for container in docker("/containers/json?filters=" + urllib.parse.quote(filters)):
        stats = docker(f"/containers/{container['Id']}/stats?stream=false&one-shot=true")
        memory = stats["memory_stats"]
        # File cache that the kernel can drop at once is not counted, as in `docker stats`.
        detail = memory["stats"]
        cache = detail.get("inactive_file", detail.get("total_inactive_file", 0))
        cpu_s = stats["cpu_stats"]["cpu_usage"]["total_usage"] / 1e9
        lines += [f"comparison_cpu_seconds_total{labels} {cpu_s}",
                  f"comparison_memory_bytes{labels} {memory['usage'] - cache}"]
        volumes = [mount["Name"] for mount in container["Mounts"] if mount["Type"] == "volume"]
        if all(volume in volume_bytes for volume in volumes):
            disk = sum(volume_bytes[volume] for volume in volumes)
            lines.append(f"comparison_disk_bytes{labels} {disk}")
    return lines


def watch_costs():
    """Reads the costs every 5 s; the volume sizes, which Docker adds up by file, every 60 s."""
    global costs
    for turn in itertools.count():
        if turn % 12 == 0:
            volume_bytes = {}
            try:
                for volume in docker("/system/df?type=volume")["Volumes"]:
                    volume_bytes[volume["Name"]] = volume["UsageData"]["Size"]
            except BAD_ANSWER as error:
                print(f"volume sizes not read: {error!r}", file=sys.stderr)
        lines = []
        for service, system in SERVICES.items():
            try:
                lines += service_costs(service, system, volume_bytes)
            except BAD_ANSWER as error:
                print(f"no cost of {service}: {error!r}", file=sys.stderr)
        costs = lines
        time.sleep(5)


def escape(text):
    return text.replace("\\", "\\\\").replace('"', '\\"').replace("\n", "\\n")


def number(value):
    return "+Inf" if value == math.inf else "-Inf" if value == -math.inf else repr(value)


def metrics(names):
    with lock:
        lines = [f'comparison_query_info{{query="{name}",text="{escape(text)}"}} 1'
                 for name, text in names]
        lines += [f'comparison_requests_total{{system="{s}",query="{q}",outcome="{o}"}} {n}'
                  for (s, q, o), n in requests.items()]
        lines += [f'comparison_skipped_total{{query="{q}"}} {n}' for q, n in skipped.items()]
        for (system, query), (counts, total) in latencies.items():
            labels, seen = f'system="{system}",query="{query}"', 0
            for bound, count in zip([*map(str, BUCKETS), "+Inf"], counts):
                seen += count
                lines.append(f'comparison_latency_seconds_bucket{{{labels},le="{bound}"}} {seen}')
            lines += [f"comparison_latency_seconds_sum{{{labels}}} {total}",
                      f"comparison_latency_seconds_count{{{labels}}} {seen}"]
        for comparison in gauges.values():
            lines += comparison
        return "\n".join(lines + costs) + "\n"


def start_at_zero(name):
    """Every counter of a query from 0, so that Prometheus sees the first event as an increase."""
    skipped[name] = 0
    for system, outcomes in OUTCOMES.items():
        latencies[system, name] = [[0] * (len(BUCKETS) + 1), 0.0]
        for outcome in outcomes:
            requests[system, name, outcome] = 0


def main():
    names = []
    for number_, (text, *when) in enumerate(queries(), 1):
        name = f"Q{number_}"
        names.append((name, text))
        start_at_zero(name)
        threading.Thread(target=run_query, args=(name, text, *when), daemon=True).start()
    threading.Thread(target=watch_costs, daemon=True).start()

    class Handler(http.server.BaseHTTPRequestHandler):
        def do_GET(self):
            body = metrics(names).encode()
            self.send_response(200)
            self.send_header("Content-Type", "text/plain; version=0.0.4")
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, *_):
            pass

    http.server.ThreadingHTTPServer(("", 9100), Handler).serve_forever()


if __name__ == "__main__":
    main()
