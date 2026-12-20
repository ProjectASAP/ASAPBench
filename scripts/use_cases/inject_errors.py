#!/usr/bin/env python3

import argparse
import bisect
import csv
import json
import math
import os
import random
import sys
from array import array

import bounds
import cases
import run_use_case as in_process
import scenario
import topk_set
from approx_rows import write_run

REPO = in_process.REPO
SIZES = (0.001, 0.005, 0.01, 0.05, 0.1, 0.2, 0.5, 1.0)
HIGH, LOW, RANDOM = "high", "low", "random"
SHAPES = (HIGH, LOW, RANDOM)
DIRECTION = {HIGH: 1.0, LOW: -1.0}
SEEDS = 5
KEPT = ("id", "promql", "unit", "threshold")
NOT_IN_TABLE = {topk_set.APP: "a membership error would need counts beyond the top 10, which the exact answers "
                              "do not hold"}
TABLE_FIELDS = ("run_id", "signal", "application", "shape", "size", "seed", "agreement", "queries_not_expressed",
                "queries_capped")
MARKS = (("queries_not_expressed", "n"), ("queries_capped", "c"))
LEGEND = ("n: at this size a query the rule reads took no error in some answers: a rank step of "
          "floor(|error| x window samples) = 0, the error being the size, or for the random shape the size times "
          "that answer's draw, or a relative error on an answer of 0\n"
          "c: at this size a query the rule reads stopped at its window's smallest or largest sample in some "
          "answers, so its rank error there is less than the size (upward at most 1 - q for quantile q)")


def quantile_queries(spec):
    return {q["id"]: q for q in spec["queries"]
            if isinstance((q.get("truth") or {}).get("statistic"), dict) and "quantile" in q["truth"]["statistic"]}


def selects(truth, labels):
    return labels.get("__name__") == truth["metric"] and all(
        labels.get(name, "") == value for name, value in (truth.get("matchers") or {}).items())


def series_key(labels):
    return tuple(sorted((k, v) for k, v in labels.items() if k != "__name__" and v != ""))


def read_samples(path, truths):
    out = []
    with open(path) as f:
        for line in f:
            series = json.loads(line)
            if any(selects(truth, series["labels"]) for truth in truths):
                out.append(series)
    return out


class Windows:
    def __init__(self, samples, truth, window_ms):
        self.width = window_ms
        self.series = {series_key(s["labels"]): (s["times"], s["values"])
                       for s in samples if selects(truth, s["labels"])}

    def sorted_at(self, time, labels):
        found = self.series.get(series_key(labels))
        if found is None:
            raise ValueError(f"no samples for series {dict(series_key(labels))}")
        times, values = found
        return sorted(values[bisect.bisect_right(times, time - self.width):bisect.bisect_right(times, time)])


def shifted_by_rank(window, exact, error):
    steps = math.floor(abs(error) * len(window))
    if steps == 0:
        return exact, False
    if error > 0:
        index = bisect.bisect_right(window, exact) + steps
    else:
        index = bisect.bisect_left(window, exact) - 1 - steps
    return window[min(len(window) - 1, max(0, index))], not 0 <= index < len(window)


def rank_distance(window, reference, estimate):
    n = len(window)
    if n == 0:
        return 0.0
    return max(0.0, (bisect.bisect_left(window, estimate) - bisect.bisect_right(window, reference)) / n,
               (bisect.bisect_left(window, reference) - bisect.bisect_right(window, estimate)) / n)


def shifted_by_ratio(exact, error):
    return exact + abs(exact) * error


def scalar_error(truth, estimate):
    absolute = abs(estimate - truth)
    return {"truth": truth, "estimate": estimate, "absolute_error": absolute,
            "relative_error": absolute / abs(truth) if truth != 0 else 0.0}


def injections_of(sizes, shapes, seeds):
    out = []
    for shape in shapes:
        for size in sizes:
            if shape == RANDOM:
                out += [(size, shape, seed) for seed in range(1, seeds + 1)]
            else:
                out.append((size, shape, None))
    return out


def arm_name(size, shape, seed):
    name = f"inject-{shape}-{size:g}"
    return name if seed is None else f"{name}-seed{seed}"


def inject(exact, windows, injections):
    streams = {seed: random.Random(seed) for _, shape, seed in injections if shape == RANDOM}
    values = [{} for _ in injections]
    ranks = [{} for _ in injections]
    reached = [{} for _ in injections]
    for q in exact["queries"]:
        found = windows.get(q["id"])
        for k in range(len(injections)):
            values[k][q["id"]] = array("d")
            reached[k][q["id"]] = {"answers": 0, "not_expressed": 0, "capped": 0, "total": 0.0, "max": 0.0}
            if found is not None:
                ranks[k][q["id"]] = array("d")
        for a in q["answers"]:
            draws = {seed: stream.uniform(-1.0, 1.0) for seed, stream in streams.items()}
            window = found.sorted_at(a["time"], a["series"]) if found is not None else None
            for k, (size, shape, seed) in enumerate(injections):
                error = size * (draws[seed] if shape == RANDOM else DIRECTION[shape])
                stats = reached[k][q["id"]]
                stats["answers"] += 1
                if window is None:
                    value = shifted_by_ratio(a["value"], error)
                    achieved = scalar_error(a["value"], value)["relative_error"]
                    stats["not_expressed"] += error != 0 and a["value"] == 0
                else:
                    value, capped = shifted_by_rank(window, a["value"], error)
                    achieved = rank_distance(window, a["value"], value)
                    ranks[k][q["id"]].append(achieved)
                    stats["not_expressed"] += error != 0 and math.floor(abs(error) * len(window)) == 0
                    stats["capped"] += capped
                values[k][q["id"]].append(value)
                stats["total"] += achieved
                stats["max"] = max(stats["max"], achieved)
    return values, ranks, reached


def reached_rows(run_id, injection, reached, ranked):
    size, shape, seed = injection
    return [{"run_id": run_id, "query": query, "error_metric": "rank" if query in ranked else "relative",
             "shape": shape, "size": size, "seed": "" if seed is None else seed, "answers": s["answers"],
             "mean_achieved_error": s["total"] / s["answers"] if s["answers"] else "",
             "max_achieved_error": s["max"], "answers_not_expressed": s["not_expressed"],
             "answers_capped": s["capped"]}
            for query, s in reached.items()]


def queries_of_signals(case, queries):
    out = {}
    for q in queries:
        signals = case.get("signals", case["signal"])(q["id"])
        for signal in [signals] if isinstance(signals, str) else signals:
            out.setdefault(signal, set()).add(q["id"])
    return out


def flagged_queries(reads, reached, column):
    return ";".join(sorted(q for q in reads if reached[q][column]))


def not_in_table(fidelity):
    return {signal: NOT_IN_TABLE[found["application"]] for signal, found in sorted(fidelity.items())
            if found["application"] in NOT_IN_TABLE}


def approx_document(exact, values, ranks, arm):
    queries = []
    for q in exact["queries"]:
        answers = []
        for n, a in enumerate(q["answers"]):
            value = values[q["id"]][n]
            scored = scalar_error(a["value"], value)
            if q["id"] in ranks:
                scored["rank_error"] = ranks[q["id"]][n]
            answers.append({"time": a["time"], "series": a["series"], "value": value, "exact_plan": scored})
        queries.append({**{k: q[k] for k in KEPT if k in q}, "answers": answers})
    return {"use_case": exact["use_case"], "arm": arm, "queries": queries}


def max_rank_errors(errors):
    out = {}
    for r in errors:
        query = r["labels"]["query"]
        out[query] = max(out.get(query, 0.0), r["value"])
    return out


def write_injected(data, case, prefix, exact, approx, spec):
    arm = approx["arm"]
    run_id = f"{prefix}-{arm_name(arm['injected_error'], arm['shape'], arm['seed'])}"
    use_case = case["use_case"]
    exact_by_id = {q["id"]: q for q in exact["queries"]}
    rows, errors, relative = [], [], []
    for q in approx["queries"]:
        signal = case["signal"](q["id"])
        rows += in_process.query_rows(run_id, use_case, signal, exact_by_id[q["id"]], q)
        errors += in_process.rank_errors(run_id, use_case, signal, q)
        relative += in_process.relative_errors(run_id, use_case, signal, q)
    derived = case["derive"](rows, approx["queries"], bounds.PLAIN, None) + relative + errors
    scored_rows, scored = scenario.derive(run_id, spec, case.get("scenario_entity"), derived,
                                          case.get("signals", case["signal"]))
    derived += scored_rows
    details = {
        "arm": arm,
        "exact_plans": {q["id"]: in_process.describe_plan(q["plan"]) for q in exact["queries"] if "plan" in q},
        "promql": {q["id"]: q["promql"] for q in exact["queries"]},
        "planner_rev": exact.get("planner_rev"),
        "harness_version": exact.get("harness_version"),
        "machine": exact.get("machine"),
        "process": {"exact": exact.get("process")},
        "dashboard": case["dashboard"],
        "signals": {q["id"]: case.get("signals", case["signal"])(q["id"]) for q in exact["queries"]},
        "scenario": scored,
        "max_relative_error": in_process.max_relative_errors(derived),
        "max_rank_error": max_rank_errors(errors),
        "fidelity": in_process.headlines(derived),
    }
    if "rules" in case:
        details["rules"] = {name: rule["description"] for name, rule in case["rules"].items()}
        details["signal_dashboards"] = {name: "rules" for name in case["rules"]}
    for signal, by_arm in scored.items():
        if signal in details["fidelity"]:
            details["fidelity"][signal]["fidelity"] += in_process.caught_text(by_arm)
    if "stage2" in case:
        details["stage2"] = case["stage2"](derived, errors)
    excluded = not_in_table(details["fidelity"])
    if excluded:
        details["not_in_injection_table"] = excluded
    write_run(data, run_id, use_case, rows + derived, details, case["split"])
    return run_id, details["fidelity"]


def first_changes(table, sizes):
    out, flagged = {}, {}
    for r in table:
        key = (r["signal"], r["shape"])
        flagged.setdefault((*key, r["size"]), set()).update(mark for column, mark in MARKS if r.get(column))
        if r["agreement"] < 1:
            out[key] = min(out.get(key, math.inf), r["size"])

    def marks(signal, shape):
        return "".join(sorted(flagged.get((signal, shape, out.get((signal, shape), max(sizes))), ())))

    def cell(signal, shape):
        size = out.get((signal, shape), max(sizes))
        text = f"{size:g}" if (signal, shape) in out else f"> {size:g}"
        return f"{text} {marks(signal, shape)}".rstrip()

    signals = sorted({r["signal"] for r in table})
    shapes = [s for s in SHAPES if any(r["shape"] == s for r in table)]
    lines = ["signal".ljust(24) + "".join(s.ljust(12) for s in shapes)]
    for signal in signals:
        lines.append(signal.ljust(24) + "".join(cell(signal, s).ljust(12) for s in shapes))
    if any(marks(signal, s) for signal in signals for s in shapes):
        lines.append(LEGEND)
    return out, "\n".join(lines)


def main(argv=None):
    parser = argparse.ArgumentParser(
        description="Add error of chosen sizes and shapes to the exact answers of a use case, without any sketch, "
                    "and score each use case rule's decisions on them against the exact decisions"
    )
    parser.add_argument("use_case", choices=sorted(in_process.USE_CASES))
    parser.add_argument("--approxbench", default=os.environ.get("APPROXBENCH", "approxbench"),
                        help="the approxbench binary, built with --features planeval; default $APPROXBENCH, else "
                             "approxbench on PATH")
    parser.add_argument("--grafana-data", default=os.path.join(REPO, "target", "grafana-data", "injected"))
    parser.add_argument("--runs-root", default=os.path.join(REPO, "target", "planeval"))
    parser.add_argument("--size", type=float, action="append",
                        help="repeatable; error size: rank error for quantile queries, relative error for the "
                             f"others; default {', '.join(f'{s:g}' for s in SIZES)}")
    parser.add_argument("--shape", action="append", choices=SHAPES,
                        help="repeatable; high always adds the size, low always subtracts it, random adds a size "
                             "drawn uniformly from minus to plus the size for each answer; default every shape")
    parser.add_argument("--seeds", type=int, default=SEEDS,
                        help="random shape: runs with seeds 1 to this, each drawing its own errors")
    parser.add_argument("--exact", help="approxbench system-bench plan-in-process output of the exact run to inject "
                                        "into, instead of running it")
    parser.add_argument("--samples", help="with --exact: samples of the same spec written by approxbench system-bench "
                                          "plan-in-process --samples-output; needed when the use case has quantile "
                                          "queries")
    args = parser.parse_args(argv)
    sizes = args.size or list(SIZES)
    if any(s < 0 for s in sizes):
        parser.error("--size must not be negative")
    if args.seeds < 1:
        parser.error("--seeds must be at least 1")
    case = in_process.USE_CASES[args.use_case]
    prefix = f"uc{args.use_case}"
    spec_path = os.path.join(cases.WORKLOADS, case["spec"])
    with open(spec_path) as f:
        spec = json.load(f)
    ranked = quantile_queries(spec)
    if args.exact:
        if ranked and not args.samples:
            parser.error(f"use case {args.use_case} has quantile queries {sorted(ranked)}: give --samples")
        with open(args.exact) as f:
            exact = json.load(f)
        samples_path = args.samples
    else:
        os.makedirs(args.runs_root, exist_ok=True)
        samples_path = os.path.join(args.runs_root, f"{prefix}-samples.jsonl") if ranked else None
        exact_out = os.path.join(args.runs_root, f"{prefix}-injected-exact.json")
        exact = in_process.run_binary(args.approxbench, spec_path, exact_out, case.get("planeval_flags", [])
                                      + (["--samples-output", samples_path] if samples_path else [])
                                      + in_process.ANSWERS_ONLY)
    for q in exact["queries"]:
        if "unsupported" in q:
            sys.exit(f"the exact plan of {q['id']} is unsupported: {q['unsupported']}")
    samples = read_samples(samples_path, [q["truth"] for q in ranked.values()]) if ranked else []
    windows = {query: Windows(samples, q["truth"], q["window_ms"]) for query, q in ranked.items()}
    injections = injections_of(sizes, args.shape or SHAPES, args.seeds)
    values, ranks, reached = inject(exact, windows, injections)
    del samples, windows
    reads = queries_of_signals(case, exact["queries"])
    table, achieved, excluded = [], [], {}
    for k, (size, shape, seed) in enumerate(injections):
        arm = {"injected_error": size, "shape": shape, "seed": seed,
               "error_metric": {q["id"]: "rank" if q["id"] in ranked else "relative" for q in exact["queries"]}}
        run_id, fidelity = write_injected(args.grafana_data, case, prefix, exact,
                                          approx_document(exact, values[k], ranks[k], arm), spec)
        values[k] = ranks[k] = None
        achieved += reached_rows(run_id, injections[k], reached[k], ranked)
        excluded.update(not_in_table(fidelity))
        for signal, found in sorted(fidelity.items()):
            if signal in excluded:
                continue
            read = reads.get(signal, ())
            table.append({"run_id": run_id, "signal": signal, "application": found["application"], "shape": shape,
                          "size": size, "seed": "" if seed is None else seed, "agreement": found["agreement"],
                          "queries_not_expressed": flagged_queries(read, reached[k], "not_expressed"),
                          "queries_capped": flagged_queries(read, reached[k], "capped")})
        print(f"{run_id}: written", file=sys.stderr)
    out = os.path.join(args.grafana_data, f"{prefix}-injected.csv")
    with open(out, "w", newline="") as f:
        writer = csv.DictWriter(f, fieldnames=TABLE_FIELDS)
        writer.writeheader()
        writer.writerows(table)
    queries_out = os.path.join(args.grafana_data, f"{prefix}-injected-queries.csv")
    with open(queries_out, "w", newline="") as f:
        writer = csv.DictWriter(f, fieldnames=list(achieved[0]))
        writer.writeheader()
        writer.writerows(achieved)
    _, text = first_changes(table, sizes)
    print(f"smallest injected error at which a decision differs from the exact one ({out}):")
    print(text)
    print(f"error each query reached in each run: {queries_out}")
    for signal, reason in sorted(excluded.items()):
        print(f"{signal} is not in the table: {reason}")


if __name__ == "__main__":
    main()
