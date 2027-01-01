#!/usr/bin/env python3
"""Sends every query of a workload to AsapDB and to the compared system, and serves what it
measured on GET /metrics, for the comparison dashboard.

Each query is due at its own interval, and asks for the time DELAY_S ago so that both systems have
the samples. Each system gets its requests from its own process, and each query waits only for its
own last answer: a slow system or query does not delay the others. When a query is due while that
system still works on it, the request is skipped. So every request that was due has one outcome:

  comparison_requests_total{system,query,outcome}  answered (before the query was due again), late
                                                   (answered, but after that), skipped, empty,
                                                   refused (HTTP 4xx), failed (also: no whole
                                                   answer within 60 s), forwarded (in time, but
                                                   by the database behind AsapDB, not by AsapDB)
  comparison_latency_seconds{system,query}         histogram, of the answered ones and the late
                                                   ones, except late ones by the database behind
                                                   AsapDB

  comparison_answer{system,query,series}           the newest value of at most 20 series, of the
                                                   latest answer; none after a failed request

Answers are compared when both systems answered for the same time, or only AsapDB's was empty; the
latest such pair:

  comparison_compared_total{query}                 how many pairs were compared
  comparison_relative_error{query,over}            |AsapDB - compared| / |compared|: "max" and
                                                   "mean" over the values that the compared system
                                                   returned; 1 for each of a series that AsapDB
                                                   did not return
  comparison_unmatched_series{query}               series in only one of the two answers
  comparison_unmatched_points{query}               points in only one of them, of the series in both

  comparison_query_info{query,text}                1, for the text of each query
  comparison_workload_info{text}                   the data and the queries of the workload, and
                                                   where AsapDB says its answers come from, in
                                                   Markdown, for the page
  comparison_expected_samples_per_second           of the sample data, from the workload; missing
                                                   when a metric there has no series_count or is
                                                   a histogram, whose series are not all counted
  comparison_disk_bytes{system,folder}             what the files below /disk/FOLDER take on disk

Settings (environment): ASAPDB_URL, COMPARED_NAME, COMPARED_URL and DELAY_S, 20 by default. The
workload is /workload.json. Mount the data of AsapDB at /disk/asapdb, of the compared system at
/disk/compared, and of a database behind AsapDB, which counts on AsapDB's side, at /disk/database.
CPU and memory are not measured here: each system serves its own on its /metrics.
"""
import bisect
import http.client
import http.server
import json
import math
import multiprocessing
import os
import queue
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
# Folder below DISK -> the system whose data it holds
DISK, FOLDERS = "/disk", {"asapdb": ASAPDB, "database": ASAPDB, "compared": COMPARED}
# AsapDB answers for a time once its allowed lateness (15 s by default) has passed.
DELAY_S = float(os.environ.get("DELAY_S", "20"))
TIMEOUT_S, MAX_SERIES = 60, 20
WORKLOAD = "/workload.json"
BUCKETS = [float(f"{0.0005 * 1.1 ** i:.4g}") for i in range(124)]  # 0.5 ms to 62 s
OUTCOMES = {ASAPDB: ["answered", "late", "skipped", "empty", "refused", "failed", "forwarded"],
            COMPARED: ["answered", "late", "skipped", "empty", "refused", "failed"]}
# What a broken connection or an answer of an unexpected form raises.
BAD_ANSWER = (OSError, http.client.HTTPException, ValueError, LookupError, TypeError,
              AttributeError, OverflowError, RecursionError)

lock = threading.Lock()  # for the measurements below
requests, compared = {}, {}  # (system, query, outcome) -> count, query -> count
latencies = {}  # (system, query) -> [counts per bucket, sum]
gauges = {}  # query, or (system, query) -> the lines of the latest comparison, or answer
unpaired = {}  # query -> {time: {system: answer, or None without one}}, for one system so far
disk = []  # the lines of the disk use
plan = {}  # query text -> where AsapDB says its answer comes from


def queries():
    """The workload's repeating queries as (text, interval, phase, range), times in whole ms: both
    systems' requests are paired by their times, which must not differ by a rounding error."""
    workload = json.load(open(WORKLOAD))["query_workload"]
    if workload["language"] not in ("promql", "metricsql"):
        sys.exit("the comparison sends PromQL queries only; this workload has SQL queries")
    if workload.get("query_batch"):
        print(f"not compared, they do not repeat: the {len(workload['query_batch'])} queries of "
              "query_batch", file=sys.stderr)
    for entry in workload.get("repeating_queries", []):
        demand = entry["demand"]
        if "fixed_interval_at" in demand:
            at = demand["fixed_interval_at"]
            interval, phase = int(at["interval"]), int(at.get("evaluation_phase", 0))
        elif "estimated_rate" in demand:
            interval, phase = max(1, round(1000 / demand["estimated_rate"]["expected_rate"])), 0
        else:
            print(f"not compared, it has no fixed interval: {entry['query']}", file=sys.stderr)
            continue
        yield entry["query"], interval, phase, entry.get("range_evaluation")


def interval_s(source):
    """Seconds between two samples of a series: 1 when not declared, as the generator does."""
    return (source.get("sample_interval") or 1000) / 1000


def samples_per_second(sources):
    """The samples per second of all metrics, or None when the workload does not tell."""
    if not sources or not all(source.get("series_count") for source in sources.values()):
        return None
    # A histogram's _bucket, _sum and _count may be one entry, or one each.
    if any(source.get("metric_type") == "histogram" or metric.endswith("_bucket")
           for metric, source in sources.items()):
        return None
    return sum(source["series_count"] / interval_s(source) for source in sources.values())


def describe(sources, named_queries, plan):
    """The data and the queries of a workload, and AsapDB's plan for them, in Markdown."""
    def every(seconds):
        return "per second" if seconds == 1 else f"every {seconds:g} s"

    parts = [f"{source['series_count']:,} series of `{metric}`, one sample "
             f"{every(interval_s(source))} each" if source.get("series_count") else f"`{metric}`"
             for metric, source in sources.items()]
    total = samples_per_second(sources)
    data = "; ".join(parts) + (f": {total:,.0f} samples per second" if total else "")
    intervals = {interval for _, (_, interval, *_) in named_queries}
    same = len(intervals) == 1
    lines = [text if same else f"{text}  # every {interval / 1000:g} s"
             for _, (text, interval, *_) in named_queries]
    heading = f"**Queries,** each every {intervals.pop() / 1000:g} s:" if same else "**Queries:**"
    answers_from = [plan.get(text) for _, (text, *_) in named_queries]
    if len(set(answers_from)) > 1:  # each below its query
        shown = "\n\n".join(f"`{line}`" + (f"  \nAsapDB: {source}" if source else "")
                            for line, source in zip(lines, answers_from))
    else:
        shown = "```promql\n" + "\n".join(lines) + "\n```"
        if answers_from and answers_from[0]:
            shown += f"\n\n**AsapDB's plan:** {answers_from[0]}."
    return f"**Data:** {data}.\n\n{heading}\n\n{shown}"


def ask(system, query, at, span):
    """One request for the time `at`, in ms: (outcome, seconds, body). An "answered" or "forwarded"
    body is still to be read by `read`."""
    path, params = "query", {"query": query, "time": at / 1000}
    if span:
        path = "query_range"
        params = {"query": query, "start": (at - span["span_ms"]) / 1000, "end": at / 1000,
                  "step": span["step_ms"] / 1000}
    url = urllib.parse.urlsplit(f"{URLS[system]}/api/v1/{path}?{urllib.parse.urlencode(params)}")
    kinds = {"http": http.client.HTTPConnection, "https": http.client.HTTPSConnection}
    connection = kinds[url.scheme](url.netloc, timeout=TIMEOUT_S)
    started, deadline = time.perf_counter(), None
    try:
        connection.connect()
        # The timeout above is for each read. This one ends an answer that never does.
        deadline = threading.Timer(TIMEOUT_S, hang_up, [connection.sock])
        deadline.start()
        connection.request("GET", f"{url.path}?{url.query}")
        response = connection.getresponse()
        body = response.read()
        seconds = time.perf_counter() - started
    except BAD_ANSWER:
        return "failed", None, None
    finally:
        if deadline:
            deadline.cancel()
        connection.close()
    if response.status != 200:
        return ("refused" if 400 <= response.status < 500 else "failed"), None, None
    if seconds >= TIMEOUT_S:
        return "failed", None, None
    forwarded = system == ASAPDB and response.headers.get("x-asap-execution") == "forwarded"
    return ("forwarded" if forwarded else "answered"), seconds, body


def hang_up(connected):
    try:
        connected.shutdown(socket.SHUT_RDWR)
    except OSError:  # it has just ended
        pass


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


def send_query(system, name, query, interval, phase, span, replies):
    """Sends one query to one system each time it is due, forever. Times are in ms."""
    def next_time():
        now = time.time() * 1000 - DELAY_S * 1000
        return (math.floor((now - phase) / interval) + 1) * interval + phase

    at = next_time()
    while True:
        time.sleep(max(0.0, at / 1000 + DELAY_S - time.time()))
        reply = ask(system, query, at, span)
        following = max(next_time(), at + interval)
        replies.put((system, name, at, interval, (following - at) // interval - 1, reply))
        at = following


def send_all(system, named_queries, replies):
    """Sends every query to one system. Runs as a process of its own."""
    for name, query in named_queries:
        threading.Thread(target=send_query, args=(system, name, *query, replies)).start()


def relative_error(ours, theirs):
    if ours == theirs or (math.isnan(ours) and math.isnan(theirs)):
        return 0.0
    if theirs == 0 or not (math.isfinite(ours) and math.isfinite(theirs)):
        return math.inf
    return abs(ours - theirs) / abs(theirs)


def compare(name, ours, theirs):
    """The lines of one comparison of two answers."""
    errors = [relative_error(ours[series][t], value) if series in ours else 1.0
              for series, points in theirs.items()
              for t, value in points.items() if series not in ours or t in ours[series]]
    unmatched = sum(len(ours[series].keys() ^ theirs[series].keys())
                    for series in ours.keys() & theirs.keys())
    lines = [f'comparison_unmatched_series{{query="{name}"}} {len(ours.keys() ^ theirs.keys())}',
             f'comparison_unmatched_points{{query="{name}"}} {unmatched}']
    if errors:
        for over, value in ("max", max(errors)), ("mean", sum(errors) / len(errors)):
            lines.append(f'comparison_relative_error{{query="{name}",over="{over}"}} {number(value)}')
    return lines


def newest_values(system, name, answer):
    """The lines of the newest value of each series, as soon as one system has answered: a graph of
    them shows a slow system's later."""
    return [f'comparison_answer{{system="{system}",query="{name}",series="{escape(series)}"}} '
            f"{number(answer[series][max(answer[series])])}"
            for series in sorted(answer)[:MAX_SERIES]]


def record(system, name, at, interval, skipped, reply):
    """Counts one reply of a system and the requests skipped after it, and compares the answer when
    the other system has answered for the same time."""
    outcome, seconds, answer = read(*reply)
    answered = outcome == "answered"
    if outcome in ("answered", "forwarded") and seconds > interval / 1000:
        outcome = "late"
    times = unpaired[name]
    # A system's requests are in order: it skipped the earlier times that only the other one has.
    for earlier in [time_ for time_, one in times.items() if time_ < at and system not in one]:
        del times[earlier]
    answers = times.setdefault(at, {})
    # An empty answer of AsapDB lacks every series that the other system returned.
    empty = {} if outcome == "empty" and system == ASAPDB else None
    answers[system] = answer if answered else empty
    complete = len(answers) == 2
    comparable = complete and None not in answers.values()
    lines = compare(name, answers[ASAPDB], answers[COMPARED]) if comparable else []
    if complete:
        del times[at]
    values = newest_values(system, name, answer) if answered else []
    with lock:
        gauges[system, name] = values
        requests[system, name, outcome] += 1
        requests[system, name, "skipped"] += skipped
        if answered:
            counts = latencies[system, name]
            counts[0][bisect.bisect_left(BUCKETS, seconds)] += 1
            counts[1] += seconds
        if complete:
            compared[name] += comparable
            gauges[name] = lines


def disk_bytes(folder):
    """The disk blocks of all files below `folder`, as `du` counts them."""
    total = 0
    for parent, _, files in os.walk(folder):
        for file in files:
            try:
                total += os.lstat(os.path.join(parent, file)).st_blocks * 512
            except FileNotFoundError:  # deleted since it was listed
                pass
    return total


def read_plan():
    """Where AsapDB says each answer comes from; {} when it does not say so."""
    with urllib.request.urlopen(f"{URLS[ASAPDB]}/api/v1/status/asap", timeout=10) as response:
        status = json.load(response)
    return dict(zip(status["queries"], status.get("query_sources", [])))


def watch():
    """Measures the disk use and reads AsapDB's plan, every 10 s."""
    global disk, plan
    while True:
        disk = [f'comparison_disk_bytes{{system="{system}",folder="{folder}"}} '
                f"{disk_bytes(f'{DISK}/{folder}')}"
                for folder, system in FOLDERS.items() if os.path.isdir(f"{DISK}/{folder}")]
        try:
            plan = read_plan()
        except BAD_ANSWER:  # AsapDB restarts: keep the last one
            pass
        time.sleep(10)


def escape(text):
    return text.replace("\\", "\\\\").replace('"', '\\"').replace("\n", "\\n")


def number(value):
    return "+Inf" if value == math.inf else "-Inf" if value == -math.inf else repr(value)


def metrics(names, description="", expected=None):
    with lock:
        lines = [f'comparison_workload_info{{text="{escape(description)}"}} 1']
        if expected:
            lines.append(f"comparison_expected_samples_per_second {expected}")
        lines += [f'comparison_query_info{{query="{name}",text="{escape(text)}"}} 1'
                 for name, text in names]
        lines += [f'comparison_requests_total{{system="{s}",query="{q}",outcome="{o}"}} {n}'
                  for (s, q, o), n in requests.items()]
        lines += [f'comparison_compared_total{{query="{q}"}} {n}' for q, n in compared.items()]
        for (system, query), (counts, total) in latencies.items():
            labels, seen = f'system="{system}",query="{query}"', 0
            for bound, count in zip([*map(str, BUCKETS), "+Inf"], counts):
                seen += count
                lines.append(f'comparison_latency_seconds_bucket{{{labels},le="{bound}"}} {seen}')
            lines += [f"comparison_latency_seconds_sum{{{labels}}} {total}",
                      f"comparison_latency_seconds_count{{{labels}}} {seen}"]
        for comparison in gauges.values():
            lines += comparison
        return "\n".join(lines + disk) + "\n"


def next_reply(replies, senders):
    """Waits for a reply. Ends the program when a sender has died, whose numbers would stand still;
    Docker then starts it again."""
    while True:
        if not all(sender.is_alive() for sender in senders):
            sys.exit("a process that sends the queries has ended")
        try:
            return replies.get(timeout=1)
        except queue.Empty:
            pass


def start_at_zero(name):
    """Every counter of a query from 0, so that Prometheus sees the first event as an increase."""
    compared[name], unpaired[name] = 0, {}
    for system, outcomes in OUTCOMES.items():
        latencies[system, name] = [[0] * (len(BUCKETS) + 1), 0.0]
        for outcome in outcomes:
            requests[system, name, outcome] = 0


def main():
    named_queries = [(f"Q{i}", query) for i, query in enumerate(queries(), 1)]
    names = [(name, text) for name, (text, *_) in named_queries]
    for name, _ in names:
        start_at_zero(name)
    sources = json.load(open(WORKLOAD)).get("data_workload", {}).get("sources", {})
    replies = multiprocessing.Queue()
    senders = [multiprocessing.Process(target=send_all, args=(system, named_queries, replies),
                                       daemon=True) for system in URLS]
    for sender in senders:
        sender.start()
    threading.Thread(target=watch, daemon=True).start()

    class Handler(http.server.BaseHTTPRequestHandler):
        def do_GET(self):
            description = describe(sources, named_queries, plan)
            body = metrics(names, description, samples_per_second(sources)).encode()
            self.send_response(200)
            self.send_header("Content-Type", "text/plain; version=0.0.4")
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, *_):
            pass

    server = http.server.ThreadingHTTPServer(("", 9100), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    while True:
        record(*next_reply(replies, senders))


if __name__ == "__main__":
    main()
