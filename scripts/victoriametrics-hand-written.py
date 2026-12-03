#!/usr/bin/env python3
"""Write the VictoriaMetrics hand-written baseline variant of a run directory.

    scripts/victoriametrics-hand-written.py <run-directory>

For each workload in <run-directory>/workloads/, writes
plans/victoriametrics.hand-written/<w>.plan.json: what an experienced
VictoriaMetrics user writes by hand for each query, one stream aggregation or
one vmalert recording rule per query (nothing shared between queries), and the
dashboard query that reads the recorded series. It also writes
plans/victoriametrics.native/variant.json (the query texts asked as written)
when that variant is missing, so one run of engine `victoriametrics` with
`--variant victoriametrics.native --variant victoriametrics.hand-written`
(and the planner's `victoriametrics.*` variants) fills one report. Both
variants run only when named (`run_by_default: false`).

The rules, with pane p = gcd(window, evaluation interval) and read shift
h = (p - 1 s) / 2:

* `F_over_time(m[W])`, F in sum, count, min, max: a stream aggregation of m
  every p with the one output `sum_samples` / `count_samples` / `min` / `max`
  (no `by`: every label kept), read by `G_over_time(<output>[W] offset -h)`
  (G: sum for sum and count, min, max). Stream outputs are stamped at their
  flush time, in [end - 1 s, end + lag], so an unshifted read counts one
  window too many or too few; the shift reads exactly the windows ending in
  (t - W, t].
* `A by (L) (F_over_time(m[W]))` with (A, F) in (sum, sum), (sum, count),
  (max, max), (min, min): the same with `by: [L]`, so the cardinality is
  reduced at ingestion. With another A: the per-series aggregation and A in
  the dashboard query.
* Anything else (quantile_over_time, rate, increase, an aggregation of them,
  or a pane that is not whole seconds, at least 2 s and a divisor of a day):
  one vmalert group per query, evaluated every evaluation interval with
  `eval_alignment: true` and `eval_delay: 0s` (the server runs with
  `-search.latencyOffset=0`), with one recording rule whose expression is the
  query text; the dashboard query reads the latest evaluation of the
  recorded series, `last_over_time(<record>[<interval>])` (a bare selector
  would also answer series recorded up to 5 minutes earlier and no longer
  written, such as another arm's).

Example: `sum by (job) (rate(requests_total[1m]))` every 10 s becomes the rule
`job:requests_total:sum_rate_1m_q1` and the dashboard query
`last_over_time(job:requests_total:sum_rate_1m_q1[10s])`; `max_over_time(latency[1m])` becomes the
stream aggregation `latency` every 10 s with output `max` and the dashboard
query `max_over_time(latency:10s_max[60s] offset -4500ms)`.
"""

import json
import math
import re
import sys
from pathlib import Path

VARIANT = "victoriametrics.hand-written"
NATIVE = "victoriametrics.native"
DAY_MS = 86_400_000

DURATION_UNITS_MS = {"ms": 1, "s": 1000, "m": 60_000, "h": 3_600_000, "d": DAY_MS}
METRIC = r"[a-zA-Z_:][a-zA-Z0-9_:]*"
LABEL = r"[a-zA-Z_][a-zA-Z0-9_]*"
SELECTOR = rf"(?P<metric>{METRIC})(?P<matchers>\{{[^{{}}]*\}})?"
RANGE = r"\[(?P<range>[0-9a-z]+)\]"
OVER_TIME = re.compile(rf"^(?P<f>sum|count|min|max)_over_time\(\s*{SELECTOR}\s*{RANGE}\s*\)$")
OUTER = re.compile(rf"^(?P<a>sum|count|min|max|avg)\s*(?:by\s*\((?P<by>[^()]*)\))?\s*\((?P<inner>.*)\)$")
COUNTER_FUNCTIONS = re.compile(r"\b(rate|increase|irate|resets|delta|idelta)\s*\(")
ANY_RANGE = re.compile(r"\[([0-9a-z]+)(?::[0-9a-z]*)?\]")

# (outer aggregate, inner function) pairs a grouped stream output answers directly.
GROUPED_STREAM = {("sum", "sum"), ("sum", "count"), ("max", "max"), ("min", "min")}
OUTPUT_OF = {"sum": "sum_samples", "count": "count_samples", "min": "min", "max": "max"}
MERGE_OF = {"sum": "sum_over_time", "count": "sum_over_time", "min": "min_over_time", "max": "max_over_time"}



def duration_ms(text):
    """`1m` is 60000; `1h30m` is 5400000; None for anything else."""
    parts = re.findall(r"(\d+)(ms|s|m|h|d)", text)
    if not parts or "".join(n + u for n, u in parts) != text:
        return None
    return sum(int(n) * DURATION_UNITS_MS[u] for n, u in parts)


def duration(ms):
    """MetricsQL / YAML duration: 300000 is `300s`, 4500 is `4500ms`."""
    return f"{ms // 1000}s" if ms % 1000 == 0 else f"{ms}ms"


def short_duration(ms):
    """A duration for a record name: 60000 is `1m`, 3600000 is `1h`."""
    for unit, size in (("d", DAY_MS), ("h", 3_600_000), ("m", 60_000), ("s", 1000)):
        if ms % size == 0:
            return f"{ms // size}{unit}"
    return f"{ms}ms"


def query_text(query):
    """The query's PromQL (or MetricsQL) text."""
    for language in ("PromQl", "MetricsQl"):
        for text in query["texts"]:
            if text["language"] == language:
                return text["text"]
    raise ValueError(f"query {query['id']} has no PromQL or MetricsQL text")


def stream_pane_ms(window_ms, interval_ms):
    """The stream interval for a window read every interval, or None when
    stream aggregation cannot hold it (whole seconds, at least 2 s, divides a day)."""
    pane = math.gcd(window_ms, interval_ms)
    if pane % 1000 or pane < 2000 or DAY_MS % pane:
        return None
    return pane


def stream_plan(text, interval_ms):
    """The stream aggregation and dashboard query of `text`, or None when no
    stream rule applies."""
    text = text.strip()
    outer = None
    inner = text
    m = OUTER.match(text)
    if m and not OVER_TIME.match(text):
        by = [label.strip() for label in (m["by"] or "").split(",") if label.strip()]
        if not all(re.fullmatch(LABEL, label) for label in by):
            return None
        outer = (m["a"], sorted(set(by)))
        inner = m["inner"].strip()
    m = OVER_TIME.match(inner)
    if not m:
        return None
    window_ms = duration_ms(m["range"])
    if window_ms is None:
        return None
    pane = stream_pane_ms(window_ms, interval_ms)
    if pane is None:
        return None
    f, metric = m["f"], m["metric"]
    selector = metric + (m["matchers"] or "")
    grouped = outer is not None and (outer[0], f) in GROUPED_STREAM and outer[1]
    by = outer[1] if grouped else None
    output = OUTPUT_OF[f]
    name = f"{metric}:{duration(pane)}" + (f"_by_{'_'.join(by)}" if by else "") + f"_{output}"
    shift = duration((pane - 1000) // 2)
    read = f"{MERGE_OF[f]}({name}[{duration(window_ms)}] offset -{shift})"
    if outer is not None and not grouped:
        a, labels = outer
        read = f"{a} by ({', '.join(labels)}) ({read})" if labels else f"{a}({read})"
    return {
        "aggregation": {
            "metric": metric,
            "selector": selector,
            "interval_ms": pane,
            "by": by,
            "outputs": [output],
        },
        "output_metric": name,
        "expr": read,
        "time_step_ms": pane,
        # The translator pairs sum_samples with count_samples in case an
        # empty window is written as 0; VictoriaMetrics v1.154.1 writes none
        # (conformance test H1), so the hand-written read needs no pairing.
        "difference": None,
    }


def record_name(text, query_id):
    """`level:metric:operations` for the recorded series of `text`, made
    unique by the query id, e.g. `job:requests_total:sum_rate_1m_q1`."""
    text = text.strip()
    level, outer_ops = "series", ""
    inner = text
    m = OUTER.match(text)
    if m and not OVER_TIME.match(text):
        by = [label.strip() for label in (m["by"] or "").split(",") if label.strip()]
        level = "_".join(sorted(set(by))) or "all"
        outer_ops = m["a"] + "_"
        inner = m["inner"].strip()
    m = re.match(
        rf"^(?P<f>[a-z_]+)\(\s*(?:(?P<q>[0-9.]+)\s*,\s*)?{SELECTOR}\s*{RANGE}\s*\)$", inner
    )
    if m and duration_ms(m["range"]) is not None:
        q = "_" + m["q"].replace(".", "_") if m["q"] else ""
        ops = f"{outer_ops}{m['f']}{q}_{short_duration(duration_ms(m['range']))}"
        return f"{level}:{m['metric']}:{ops}_{query_id}"
    return f"query:{query_id}"


def rule_plan(text, query_id, workload, interval_ms):
    if interval_ms % 1000:
        raise ValueError(f"query {query_id}: evaluation interval {interval_ms} ms is not whole seconds")
    record = record_name(text, query_id)
    ranges = [duration_ms(r) for r in ANY_RANGE.findall(text)]
    return {
        "rule": {
            "query": query_id,
            "group": f"{workload}-{query_id}",
            "interval_ms": interval_ms,
            "record": record,
            "expr": text.strip(),
            "reads_counters": bool(COUNTER_FUNCTIONS.search(text)),
            "longest_range_ms": max([r for r in ranges if r is not None], default=0),
        },
        # Only the latest evaluation: a bare selector would also answer the
        # series other rules (or arms) recorded in the last 5 minutes
        # (VictoriaMetrics' look-back of an instant query).
        "expr": f"last_over_time({record}[{duration(interval_ms)}])",
        "time_step_ms": interval_ms,
    }


def hand_written(workload):
    """The hand-written deployment of `workload` (a harness WorkloadSpec), or
    a no-plan reason (str)."""
    streams, rules, queries = [], [], []
    seen_names = {}
    for query in workload["queries"]:
        text = query_text(query)
        qid = query["id"]
        interval_ms = query["evaluation_interval_ms"]
        stream = stream_plan(text, interval_ms)
        if stream is not None:
            name = stream["output_metric"]
            if name in seen_names:
                return (
                    f"queries {seen_names[name]} and {qid} would write the same stream output {name}; "
                    "one aggregation per query cannot name them apart"
                )
            seen_names[name] = qid
            streams.append({"query": qid, **stream["aggregation"]})
            queries.append({
                "id": qid,
                "query_text": text,
                "precompute": "stream aggregation",
                "expr": stream["expr"],
                "time_step_ms": stream["time_step_ms"],
                "difference": stream["difference"],
            })
        else:
            rule = rule_plan(text, qid, workload["name"], interval_ms)
            name = rule["rule"]["record"]
            if name in seen_names:
                return f"queries {seen_names[name]} and {qid} would record the same series {name}"
            seen_names[name] = qid
            rules.append(rule["rule"])
            queries.append({
                "id": qid,
                "query_text": text,
                "precompute": "recording rule",
                "expr": rule["expr"],
                "time_step_ms": rule["time_step_ms"],
                "difference": None,
            })
    return {
        "victoriametrics_hand_written": {
            "stream_aggregations": streams,
            "recording_rules": rules,
            "queries": queries,
        }
    }


def write_run_directory(run):
    run = Path(run)
    workloads = sorted((run / "workloads").glob("*.json"))
    if not workloads:
        raise SystemExit(f"{run}/workloads has no workload")
    out = run / "plans" / VARIANT
    if out.exists():
        raise SystemExit(f"{out} exists; variants are never overwritten")
    out.mkdir(parents=True)
    (out / "variant.json").write_text(
        json.dumps({"substitutions_allowed": True, "run_by_default": False}) + "\n"
    )
    native = run / "plans" / NATIVE
    if not native.exists():
        native.mkdir(parents=True)
        (native / "variant.json").write_text(
            json.dumps({"substitutions_allowed": True, "plans": False, "run_by_default": False}) + "\n"
        )
    for path in workloads:
        workload = json.loads(path.read_text())
        result = hand_written(workload)
        name = path.stem
        if isinstance(result, str):
            (out / f"{name}.no-plan.json").write_text(json.dumps({"reason": result}) + "\n")
            print(f"{name} {VARIANT}: no plan ({result})")
        else:
            (out / f"{name}.plan.json").write_text(json.dumps(result, indent=1) + "\n")
            kinds = [q["precompute"] for q in result["victoriametrics_hand_written"]["queries"]]
            print(f"{name} {VARIANT}: {', '.join(kinds)}")


if __name__ == "__main__":
    if len(sys.argv) != 2:
        raise SystemExit(__doc__)
    write_run_directory(sys.argv[1])
