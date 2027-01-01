#!/usr/bin/env python3
"""Sends every query of a workload to AsapDB and to the compared system, and serves what it
measured on GET /metrics, for the comparison dashboard.

Each query is sent at its own interval, to both systems at the same moment and for the same
evaluation time, DELAY_S behind now so that both have the samples. An answer that AsapDB forwarded
from the database behind it is not AsapDB's. Latencies count, and answers are compared, only when
both systems answered, so both are over the same queries.

  comparison_requests_total{system,query,outcome}  answered, empty, refused (HTTP 4xx), failed,
                                                   forwarded (answered by the database behind AsapDB)
  comparison_latency_seconds{system,query}         histogram, when both answered
  comparison_relative_error{query,over}            |AsapDB - compared| / |compared|, latest answer:
                                                   "max" and "mean" over its values
  comparison_unmatched_series{query}               series in only one of the two latest answers
  comparison_answer{system,query,series}           the latest answer, at most 20 series
  comparison_cpu_seconds_total{system,service}, comparison_memory_bytes{system,service}
                                                   of the containers, from Docker
  comparison_disk_bytes{system,service}            of the containers' volumes, from Docker

Settings (environment): ASAPDB_URL, COMPARED_NAME, COMPARED_URL, and PROJECT, the Compose project
whose services are `asapdb`, `compared` and, optionally, `database`: the one behind AsapDB, whose
cost counts on AsapDB's side. DELAY_S is 20 by default. The workload is /workload.json.
"""
import bisect
import http.client
import http.server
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
from collections import defaultdict

NAMES = {"prometheus": "Prometheus", "victoriametrics": "VictoriaMetrics"}
ASAPDB, COMPARED = "AsapDB", NAMES.get(os.environ["COMPARED_NAME"], os.environ["COMPARED_NAME"])
URLS = {ASAPDB: os.environ["ASAPDB_URL"], COMPARED: os.environ["COMPARED_URL"]}
# Compose service -> the system its cost belongs to
SERVICES = {"asapdb": ASAPDB, "database": ASAPDB, "compared": COMPARED}
# AsapDB answers for a time once its allowed lateness (15 s by default) has passed.
DELAY_S = float(os.environ.get("DELAY_S", "20"))
TIMEOUT_S, MAX_SERIES = 60, 20
BUCKETS = [round(0.0005 * 1.4 ** i, 6) for i in range(35)]  # 0.5 ms to 46 s

lock = threading.Lock()
requests = defaultdict(int)
latencies = defaultdict(lambda: [[0] * (len(BUCKETS) + 1), 0.0])  # counts per bucket, sum
gauges = {}  # query -> its lines of the latest comparison
costs = []


def queries():
    """The workload's repeating queries as (text, interval, phase, range), times in seconds."""
    workload = json.load(open("/workload.json"))["query_workload"]
    if workload["language"] not in ("promql", "metricsql"):
        sys.exit("the comparison sends PromQL queries only; this workload has SQL queries")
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
    """One request: (outcome, seconds, {series: {time: value}})."""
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
            forwarded = response.headers.get("x-asap-execution") == "forwarded"
    except urllib.error.HTTPError as error:
        return ("refused" if error.code < 500 else "failed"), None, {}
    except OSError:
        return "failed", None, {}
    seconds = time.perf_counter() - started
    data = json.loads(body)["data"]
    if data["resultType"] == "scalar":
        data["result"] = [{"metric": {}, "value": data["result"]}]
    answer = {}
    for series in data["result"]:
        labels = ", ".join(f"{k}={v}" for k, v in sorted(series["metric"].items()) if v)
        points = series.get("values") or [series["value"]]
        answer[labels or "(no labels)"] = {float(t): float(v) for t, v in points}
    outcome = "forwarded" if forwarded else "answered" if answer else "empty"
    return outcome, seconds, answer


def relative_error(ours, theirs):
    if ours == theirs or (math.isnan(ours) and math.isnan(theirs)):
        return 0.0
    if theirs == 0 or math.isnan(ours) or math.isnan(theirs):
        return math.inf
    return abs(ours - theirs) / abs(theirs)


def compare(name, ours, theirs):
    """The lines of one comparison of two answers."""
    errors = [relative_error(value, theirs[series][t])
              for series, points in ours.items() if series in theirs
              for t, value in points.items() if t in theirs[series]]
    lines = [f'comparison_unmatched_series{{query="{name}"}} {len(ours.keys() ^ theirs.keys())}']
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


def run_query(name, query, interval, phase, span):
    """Sends one query to both systems at each of its evaluation times, forever."""
    while True:
        now = time.time() - DELAY_S - phase
        at = (math.floor(now / interval) + 1) * interval + phase
        time.sleep(max(0.0, at + DELAY_S - time.time()))
        results = {}
        threads = [threading.Thread(target=lambda s=s: results.update({s: ask(s, query, at, span)}))
                   for s in URLS]
        for thread in threads:
            thread.start()
        for thread in threads:
            thread.join()
        both_answered = all(result[0] == "answered" for result in results.values())
        with lock:
            for system, (outcome, seconds, _) in results.items():
                requests[system, name, outcome] += 1
                if both_answered:
                    counts = latencies[system, name]
                    counts[0][bisect.bisect_left(BUCKETS, seconds)] += 1
                    counts[1] += seconds
            if both_answered:
                gauges[name] = compare(name, results[ASAPDB][2], results[COMPARED][2])
            else:
                gauges.pop(name, None)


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
        disk = sum(volume_bytes[mount["Name"]] for mount in container["Mounts"]
                   if mount["Type"] == "volume")
        lines.append(f"comparison_disk_bytes{labels} {disk}")
    return lines


def watch_costs():
    global costs
    while True:
        lines = []
        try:
            volumes = docker("/system/df?type=volume")["Volumes"]
            volume_bytes = {volume["Name"]: volume["UsageData"]["Size"] for volume in volumes}
            for service, system in SERVICES.items():
                lines += service_costs(service, system, volume_bytes)
        except (OSError, LookupError, http.client.HTTPException) as error:
            print(f"costs not read: {error!r}", file=sys.stderr)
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


def main():
    names = []
    for number_, (text, *when) in enumerate(queries(), 1):
        name = f"Q{number_}"
        names.append((name, text))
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
