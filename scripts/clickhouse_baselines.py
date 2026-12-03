#!/usr/bin/env python3
"""Write the ClickHouse baseline variants of a benchmark-external run directory.

    scripts/clickhouse_baselines.py <run-directory>

For each workload in <run-directory>/workloads/, writes hand-written ClickHouse
SQL, the way a ClickHouse user would write it today, as one variant each:

    plans/clickhouse.native/             raw MergeTree table, every query at query time, exact
    plans/clickhouse.hand-mv/            one materialized view per query (no sharing), -State/-Merge, exact
    plans/clickhouse.sketch-functions/   native, quantiles by quantileTDigest(q)
    plans/clickhouse.sketch-functions-dd/ native, quantiles by quantileDD(0.01, q)
    plans/clickhouse.sketch-mv/          hand-mv, quantiles kept as quantileTDigestState(q)

Each <workload>.plan.json is a hand-written deployment the `clickhouse` engine
installs (`{"clickhouse_hand_written": {...}}`): source tables, statements,
then one SQL query per workload query with the parameter {t:Int64}. A
workload with a query no rule covers gets <workload>.no-plan.json with the
reason; a sketch variant over a workload with no quantile query too (its SQL
would equal the exact variant's). docs/clickhouse-baselines.md has the rule
table.
"""

import json
import math
import os
import re
import shutil
import sys
from dataclasses import dataclass, field
from typing import List, Optional

# Variant -> whether it approximates (its variant.json's substitutions_allowed).
VARIANTS = {
    "clickhouse.native": False,
    "clickhouse.hand-mv": False,
    "clickhouse.sketch-functions": True,
    "clickhouse.sketch-functions-dd": True,
    "clickhouse.sketch-mv": True,
}

# Per variant: is the query answered by a view per query, and which quantile.
LAYOUT = {
    "clickhouse.native": ("native", "exact"),
    "clickhouse.hand-mv": ("hand-mv", "exact"),
    "clickhouse.sketch-functions": ("native", "tdigest"),
    "clickhouse.sketch-functions-dd": ("native", "dd"),
    "clickhouse.sketch-mv": ("hand-mv", "tdigest"),
}

# quantileDD's relative accuracy: the one the ClickHouse docs' examples use.
DD_RELATIVE_ACCURACY = 0.01

APPROXIMATIONS = {
    "tdigest": "quantileTDigest({q}): ClickHouse's t-digest (Float32 centroids, epsilon 0.01, "
               "at most 2,048 centroids, src/AggregateFunctions/QuantileTDigest.h); no stated error bound",
    "dd": "quantileDD(" + str(DD_RELATIVE_ACCURACY) + ", {q}): DDSketch with relative accuracy "
          + str(DD_RELATIVE_ACCURACY) + " at rank q*(n-1)",
}

OVER_TIME = {"sum", "count", "min", "max", "avg"}
OUTER = {"sum", "min", "max", "avg", "count"}
# (outer, inner) pairs a user writes as one GROUP BY over the samples: the
# outer aggregation of per-series values equals it over the samples.
COLLAPSED = {("sum", "sum"), ("sum", "count"), ("min", "min"), ("max", "max")}

NOTES = {
    "native": [
        "Raw samples in a MergeTree table sorted by the labels and ts, with a minmax index on ts "
        "(the planner lane's raw-table layout); every query reads (t - w, t] at query time.",
        "Float sums run in another order than PromQL's; they agree to rounding, not bit for bit.",
    ],
    "hand-mv": [
        "One materialized view per query, written for that query alone: queries never share a view, "
        "even when two read the same per-series state.",
        "The raw table is ENGINE = Null (ClickHouse's pre-aggregation pattern): no raw rows are kept.",
        "Buckets are gcd(window, evaluation interval) wide, keyed (intDiv(ts_ms - 1, b) + 1) * b, so a "
        "bucket is (end - b, end]; a query merges the buckets in (t - w, t] and fails (throwIf) at a t "
        "that is not a bucket end.",
        "rate/increase: no built-in state merges PromQL's counter-reset rule (deltaSumTimestamp drops "
        "the first value after a reset), so the view stores one row per insert, series and bucket: "
        "count, first and last time and value, and the reset-corrected increase inside it, in a "
        "MergeTree; the query joins a series' rows in time order (an overlap is an error) and applies "
        "Prometheus extrapolatedRate. Each series must be inserted in time order, as the harness does.",
        "Float sums run in another order than PromQL's; they agree to rounding, not bit for bit.",
    ],
}


class NoRule(Exception):
    pass


@dataclass
class Shape:
    text: str
    outer: Optional[str]
    by: List[str]
    inner: str  # sum, count, min, max, avg, quantile, rate, increase
    metric: str
    range_ms: int
    level: Optional[float] = None


IDENT = r"[a-zA-Z_][a-zA-Z0-9_]*"
DURATION = {"ms": 1, "s": 1000, "m": 60_000, "h": 3_600_000, "d": 86_400_000}


def _range_ms(text):
    match = re.fullmatch(r"(\d+)(ms|s|m|h|d)", text)
    if not match:
        raise NoRule(f"range [{text}]")
    return int(match.group(1)) * DURATION[match.group(2)]


def parse_query(text):
    """The rule shape of PromQL `text`; NoRule when no rule covers it."""
    body = text.strip()
    outer, by = None, []
    match = re.fullmatch(rf"({IDENT})\s+by\s*\(([^)]*)\)\s*\((.*)\)", body)
    if match:
        outer = match.group(1)
        by = [label.strip() for label in match.group(2).split(",") if label.strip()]
        body = match.group(3).strip()
        if outer not in OUTER or not by or not all(re.fullmatch(IDENT, label) for label in by):
            raise NoRule(f"no rule for {text}")
    match = re.fullmatch(rf"({IDENT})\((?:\s*([0-9.]+)\s*,)?\s*({IDENT})\[([^\]]+)\]\s*\)", body)
    if not match:
        raise NoRule(f"no rule for {text}")
    function, level, metric, range_text = match.groups()
    level = float(level) if level is not None else None
    if function.endswith("_over_time") and function[:-len("_over_time")] in OVER_TIME and level is None:
        inner = function[:-len("_over_time")]
    elif function == "quantile_over_time" and level is not None and 0.0 <= level <= 1.0:
        inner = "quantile"
    elif function in ("rate", "increase") and level is None:
        inner = function
    else:
        raise NoRule(f"no rule for {text}")
    return Shape(text, outer, by, inner, metric, _range_ms(range_text), level)


def bucket_ms(window_ms, interval_ms):
    return math.gcd(window_ms, interval_ms)


def quoted(name):
    return "`" + name.replace("\\", "\\\\").replace("`", "\\`") + "`"


def columns(labels):
    return ", ".join(quoted(label) for label in labels)


def table_name(metric):
    return "src_" + re.sub(r"[^A-Za-z0-9_]", "_", metric)


def level_text(q):
    return repr(float(q)).rstrip("0").rstrip(".") if q not in (0.0, 1.0) else str(int(q))


def window_sql(range_ms):
    return (f"ts > fromUnixTimestamp64Milli({{t:Int64}} - {range_ms}) "
            f"AND ts <= fromUnixTimestamp64Milli({{t:Int64}})")


def grouped(labels, value, source):
    """SELECT labels, value FROM source GROUP BY labels; without labels, one
    row only when the input has one (PromQL gives no series for no input)."""
    if not labels:
        return f"SELECT {value} AS value FROM {source} HAVING count() > 0"
    return f"SELECT {columns(labels)}, {value} AS value FROM {source} GROUP BY {columns(labels)}"


def outer_function(outer):
    return "count()" if outer == "count" else f"{outer}(value)"


def quantile_function(kind, q, combinator=""):
    q = level_text(q)
    if kind == "exact":
        return f"quantileExactInclusive{combinator}({q})"
    if kind == "tdigest":
        return f"quantileTDigest{combinator}({q})"
    return f"quantileDD{combinator}({DD_RELATIVE_ACCURACY}, {q})"


def aggregate_function(inner, quantile_kind, level, combinator=""):
    """The ClickHouse aggregate of an over_time or quantile inner function."""
    if inner == "quantile":
        return quantile_function(quantile_kind, level, combinator)
    return inner + combinator


def extrapolated(labels, inner_sql, range_ms, kind):
    """Prometheus extrapolatedRate (promql/functions.go, v3.15.1) over inner_sql,
    which gives per series n, first_ms, last_ms, v_first and the reset-corrected
    increase of the samples in (t - range, t]."""
    per_second = f" / {range_ms / 1000:g}" if kind == "rate" else ""
    group = columns(labels)
    start = f"(first_ms - ({{t:Int64}} - {range_ms})) / 1000"
    end = "({t:Int64} - last_ms) / 1000"
    return (f"SELECT {group}, increase * (sampled + least(d_start, d_zero) + d_end) / sampled{per_second} "
            f"AS value FROM (SELECT {group}, increase, (last_ms - first_ms) / 1000 AS sampled, "
            f"sampled / (n - 1) AS avg_gap, "
            f"if({start} >= 1.1 * avg_gap, avg_gap / 2, {start}) AS d_start, "
            f"if(increase > 0 AND v_first >= 0, sampled * v_first / increase, d_start) AS d_zero, "
            f"if({end} >= 1.1 * avg_gap, avg_gap / 2, {end}) AS d_end "
            f"FROM ({inner_sql}))")


# Reset-corrected increase of a time-sorted array `vals`: a drop means the
# counter restarted from 0, so the step adds the new value (PromQL).
INCREASE_OF_VALS = "arraySum(arrayMap((c, p) -> if(c < p, c, c - p), arrayPopFront(vals), arrayPopBack(vals)))"
SORTED_POINTS = ("arraySort(groupArray((toUnixTimestamp64Milli(ts), value))) AS pts, "
                 "arrayMap(p -> p.2, pts) AS vals, length(pts) AS n")


@dataclass
class Workload:
    name: str
    queries: list
    labels: dict  # metric -> label names in the data description's order
    interval_ms: int


@dataclass
class Deployment:
    sources: list = field(default_factory=list)
    statements: list = field(default_factory=list)
    stored_tables: list = field(default_factory=list)
    queries: list = field(default_factory=list)


def read_workload(path):
    with open(path) as file:
        spec = json.load(file)
    labels = {}
    for record in spec.get("data", []):
        labels[record["metric"]] = [label["name"] for label in record["description"]["labels"]]
    if spec.get("metrics"):
        raise NoRule("workload metrics given as metric specs: no rule (data descriptions only)")
    intervals = {query["evaluation_interval_ms"] for query in spec["queries"]}
    return Workload(spec["name"], spec["queries"], labels, intervals.pop() if len(intervals) == 1 else 0)


def query_text(query):
    texts = [t["text"] for t in query["texts"] if t["language"] == "PromQl"]
    if not texts:
        raise NoRule(f"query {query['id']} has no PromQL text")
    return texts[0]


def native_query(shape, labels, quantile_kind):
    """(rule, sql) of one query at query time over the raw table."""
    source = f"{table_name(shape.metric)} WHERE {window_sql(shape.range_ms)}"
    if shape.outer and (shape.outer, shape.inner) in COLLAPSED:
        value = "count()" if shape.inner == "count" else f"{shape.inner}(value)"
        return (f"{shape.outer} by of {shape.inner}_over_time: one GROUP BY over the samples",
                grouped(shape.by, value, source))
    if shape.inner in ("rate", "increase"):
        inner = (f"SELECT {columns(labels)}, {SORTED_POINTS}, pts[1].1 AS first_ms, pts[n].1 AS last_ms, "
                 f"vals[1] AS v_first, {INCREASE_OF_VALS} AS increase "
                 f"FROM {source} GROUP BY {columns(labels)} HAVING n >= 2")
        per_series = extrapolated(labels, inner, shape.range_ms, shape.inner)
        rule = f"{shape.inner}: extrapolatedRate over the sorted samples per series"
    else:
        function = aggregate_function(shape.inner, quantile_kind, shape.level)
        value = "count()" if shape.inner == "count" else f"{function}(value)"
        per_series = grouped(labels, value, source)
        rule = f"{shape.inner}{'_over_time' if shape.inner != 'quantile' else ''} per series: {function}"
    if shape.outer:
        return (f"{shape.outer} by over ({rule})", grouped(shape.by, outer_function(shape.outer), f"({per_series})"))
    return rule, per_series


def hand_mv_query(shape, labels, quantile_kind, number, bucket, deployment):
    """(rule, sql) of one query over its own view; adds the view's statements."""
    src = table_name(shape.metric)
    state_table, view = f"q{number}_state", f"q{number}_view"
    window_end = f"(intDiv(toUnixTimestamp64Milli(ts) - 1, {bucket}) + 1) * {bucket} AS window_end_ms"
    buckets = (f"window_end_ms > {{t:Int64}} - {shape.range_ms} AND window_end_ms <= {{t:Int64}} "
               f"AND (SELECT throwIf({{t:Int64}} % {bucket} != 0, "
               f"'the evaluation time is not a multiple of the bucket width, {bucket} ms')) = 0")
    if shape.inner in ("rate", "increase"):
        state_table = f"q{number}_segments"
        deployment.statements.append(
            f"CREATE TABLE {state_table} ({', '.join(quoted(l) + ' LowCardinality(String)' for l in labels)}, "
            f"window_end_ms Int64, n UInt64, first_ms Int64, last_ms Int64, first_value Float64, "
            f"last_value Float64, increase Float64) ENGINE = MergeTree "
            f"ORDER BY (window_end_ms, {columns(labels)}, first_ms)")
        deployment.statements.append(
            f"CREATE MATERIALIZED VIEW {view} TO {state_table} AS SELECT {columns(labels)}, window_end_ms, n, "
            f"first_ms, last_ms, first_value, last_value, increase FROM (SELECT {columns(labels)}, {window_end}, "
            f"{SORTED_POINTS}, pts[1].1 AS first_ms, pts[n].1 AS last_ms, vals[1] AS first_value, "
            f"vals[n] AS last_value, {INCREASE_OF_VALS} AS increase "
            f"FROM {src} GROUP BY {columns(labels)}, window_end_ms)")
        deployment.stored_tables.append(state_table)
        group = columns(labels)
        # The segments are read one row each, never merged as states: the
        # step into a segment comes from the series' previous segment.
        joined = (f"SELECT {group}, sum(seg_n) AS n, min(seg_first_ms) AS first_ms, max(seg_last_ms) AS last_ms, "
                  f"argMin(seg_first_value, seg_first_ms) AS v_first, "
                  f"sum(seg_increase) + sum(step_in) AS increase "
                  f"FROM (SELECT {group}, seg_n, seg_first_ms, seg_last_ms, seg_first_value, seg_increase, "
                  f"if(prev_last_ms < 0, 0, if(seg_first_value < prev_last_value, seg_first_value, "
                  f"seg_first_value - prev_last_value)) AS step_in, "
                  f"throwIf(prev_last_ms >= seg_first_ms, 'segments of a series overlap in time: insert each "
                  f"series in time order') AS overlap "
                  f"FROM (SELECT {group}, n AS seg_n, first_ms AS seg_first_ms, last_ms AS seg_last_ms, "
                  f"first_value AS seg_first_value, increase AS seg_increase, "
                  f"lagInFrame(last_value, 1, 0.) OVER w AS prev_last_value, "
                  f"lagInFrame(last_ms, 1, toInt64(-1)) OVER w AS prev_last_ms "
                  f"FROM {state_table} WHERE {buckets} "
                  f"WINDOW w AS (PARTITION BY {group} ORDER BY first_ms "
                  f"ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW))) "
                  f"GROUP BY {group} HAVING n >= 2 AND max(overlap) = 0")
        per_series = extrapolated(labels, joined, shape.range_ms, shape.inner)
        rule = f"{shape.inner}: per-insert segments in a view, joined in time order, extrapolatedRate"
        if shape.outer:
            return (f"{shape.outer} by over ({rule})",
                    grouped(shape.by, outer_function(shape.outer), f"({per_series})"))
        return rule, per_series

    collapsed = shape.outer is not None and (shape.outer, shape.inner) in COLLAPSED
    keys = shape.by if collapsed else labels
    function = aggregate_function(shape.inner, quantile_kind, shape.level)
    state_type = ("AggregateFunction(count)" if shape.inner == "count"
                  else f"AggregateFunction({function}, Float64)")
    state = ("countState()" if shape.inner == "count"
             else f"{aggregate_function(shape.inner, quantile_kind, shape.level, 'State')}(value)")
    merge = f"{aggregate_function(shape.inner, quantile_kind, shape.level, 'Merge')}(state)"
    key_columns = "".join(f"{quoted(k)} LowCardinality(String), " for k in keys)
    deployment.statements.append(
        f"CREATE TABLE {state_table} ({key_columns}window_end_ms Int64, state {state_type}) "
        f"ENGINE = AggregatingMergeTree ORDER BY (window_end_ms{''.join(', ' + quoted(k) for k in keys)})")
    select_keys = "".join(f"{quoted(k)}, " for k in keys)
    deployment.statements.append(
        f"CREATE MATERIALIZED VIEW {view} TO {state_table} AS SELECT {select_keys}{window_end}, "
        f"{state} AS state FROM {src} GROUP BY {select_keys}window_end_ms")
    deployment.stored_tables.append(state_table)
    merged = grouped(keys, merge, f"{state_table} WHERE {buckets}")
    if collapsed:
        return f"{shape.outer} by of {shape.inner}_over_time: {state} by the kept labels", merged
    rule = f"{shape.inner} per series: {state} per bucket, {merge} over the window"
    if shape.outer:
        return f"{shape.outer} by over ({rule})", grouped(shape.by, outer_function(shape.outer), f"({merged})")
    return rule, merged


def deployment_of(workload, shapes, variant):
    layout, quantile_kind = LAYOUT[variant]
    deployment = Deployment()
    metrics = []
    for shape in shapes:
        if shape.metric not in workload.labels:
            raise NoRule(f"metric {shape.metric} has no data description in the workload")
        if shape.metric not in metrics:
            metrics.append(shape.metric)
    for metric in metrics:
        labels = workload.labels[metric]
        if {"ts", "value"} & set(labels):
            raise NoRule(f"metric {metric} has a label named ts or value")
        label_columns = "".join(f", {quoted(l)} LowCardinality(String)" for l in labels)
        if layout == "native":
            statement = (f"CREATE TABLE {table_name(metric)} (ts DateTime64(3, 'UTC'), value Float64{label_columns}, "
                         f"INDEX ts_minmax ts TYPE minmax GRANULARITY 1) "
                         f"ENGINE = MergeTree ORDER BY ({columns(labels)}, ts)")
        else:
            statement = (f"CREATE TABLE {table_name(metric)} (ts DateTime64(3, 'UTC'), value Float64{label_columns}) "
                         f"ENGINE = Null")
        deployment.statements.append(statement)
        deployment.sources.append({"metric": metric, "table": table_name(metric), "label_columns": labels})
    for number, (query, shape) in enumerate(zip(workload.queries, shapes), start=1):
        labels = workload.labels[shape.metric]
        if layout == "native":
            rule, sql = native_query(shape, labels, quantile_kind)
            step = 1
        else:
            if shape.range_ms != query["window_ms"]:
                raise NoRule(f"query {query['id']}: range {shape.range_ms} ms is not its window {query['window_ms']} ms")
            step = bucket_ms(shape.range_ms, workload.interval_ms)
            rule, sql = hand_mv_query(shape, labels, quantile_kind, number, step, deployment)
        approximation = None
        if shape.inner == "quantile" and quantile_kind != "exact":
            approximation = APPROXIMATIONS[quantile_kind].format(q=level_text(shape.level))
        deployment.queries.append({"query_text": shape.text, "rule": f"{rule} ({variant})", "sql": sql,
                                   "step_ms": step, "approximation": approximation})
    return deployment


def write_json(path, value):
    with open(path, "w") as file:
        json.dump(value, file, indent=1)
        file.write("\n")


def generate(run):
    """Writes the variants into run/plans/. Each variant is written in a
    directory beside plans/ and then renamed into it, so an engine run that
    reads plans/ meanwhile sees a variant whole or not at all."""
    plans = os.path.join(run, "plans")
    existing = [v for v in VARIANTS if os.path.exists(os.path.join(plans, v))]
    if existing:
        sys.exit(f"{', '.join(existing)} exist under {plans}; runs are never overwritten")
    staging = os.path.join(run, "clickhouse-baselines.partial")
    if os.path.exists(staging):
        shutil.rmtree(staging)
    workloads_dir = os.path.join(run, "workloads")
    names = sorted(f[:-len(".json")] for f in os.listdir(workloads_dir) if f.endswith(".json"))
    for variant, approximate in VARIANTS.items():
        os.makedirs(os.path.join(staging, variant))
        write_json(os.path.join(staging, variant, "variant.json"), {"substitutions_allowed": approximate})
    for name in names:
        try:
            workload = read_workload(os.path.join(workloads_dir, f"{name}.json"))
            if not workload.interval_ms:
                raise NoRule("queries with different evaluation intervals")
            shapes = [parse_query(query_text(query)) for query in workload.queries]
            error = None
        except NoRule as no_rule:
            error = str(no_rule)
        for variant in VARIANTS:
            directory = os.path.join(staging, variant)
            reason = error
            if reason is None and LAYOUT[variant][1] != "exact" and not any(s.inner == "quantile" for s in shapes):
                exact = "clickhouse.native" if LAYOUT[variant][0] == "native" else "clickhouse.hand-mv"
                reason = f"no quantile query: the SQL of {variant} would equal {exact}'s"
            if reason is None:
                try:
                    deployment = deployment_of(workload, shapes, variant)
                except NoRule as no_rule:
                    reason = str(no_rule)
            if reason is not None:
                write_json(os.path.join(directory, f"{name}.no-plan.json"), {"reason": reason})
                print(f"{name} {variant}: no plan ({reason})")
                continue
            write_json(os.path.join(directory, f"{name}.plan.json"), {"clickhouse_hand_written": {
                "sources": deployment.sources,
                "statements": deployment.statements,
                "stored_tables": deployment.stored_tables,
                "queries": deployment.queries,
                "notes": NOTES[LAYOUT[variant][0]],
            }})
            print(f"{name} {variant}: plan")
    os.makedirs(plans, exist_ok=True)
    for variant in VARIANTS:
        os.rename(os.path.join(staging, variant), os.path.join(plans, variant))
    os.rmdir(staging)


if __name__ == "__main__":
    if len(sys.argv) != 2:
        sys.exit(__doc__)
    generate(sys.argv[1])
