#!/usr/bin/env python3

import math
from functools import partial

from approx_rows import row
from bounds import PLAIN, any_of, ge, gt, judge, lt, point, ratio, widen_values
from threshold_alert import EVENT_LABELS, NOTHING, annotations, cells_of, delay_summary, episodes_of, series

APP = "rollout_controller"
ROLLBACK, PROMOTE = "rollback", "promote"
FAILED, PASSED = "failed", "passed"
CHECKS, STREAK, TOLERANCE = 10, 3, 1.1
MAX_P99 = 0.5
FLAGGER_MIN_SUCCESS_RATE, FAILURE_THRESHOLD, PASSES_TO_PROMOTE = 0.99, 10, 25
ARGO_ROLLOUTS_MIN_SUCCESS_RATE, ARGO_ROLLOUTS_INTERVAL, ARGO_ROLLOUTS_COUNT, FAILURE_LIMIT = 0.95, 5, 10, 3
CLOUDWATCH_CHECKS, BREACHING_POINTS, EVALUATED_POINTS = 10, 4, 5
KEPTN_INTERVAL, KEPTN_RELATIVE, KEPTN_MAX_P95, KEPTN_PASSING = 10, 1.1, 0.6, 3
PARAMETERS = {"checks": CHECKS, "streak": STREAK, "tolerance": TOLERANCE, "max_p99": MAX_P99,
              "flagger_min_success_rate": FLAGGER_MIN_SUCCESS_RATE, "failure_threshold": FAILURE_THRESHOLD,
              "passes_to_promote": PASSES_TO_PROMOTE,
              "argo_rollouts_min_success_rate": ARGO_ROLLOUTS_MIN_SUCCESS_RATE,
              "argo_rollouts_interval": ARGO_ROLLOUTS_INTERVAL, "argo_rollouts_count": ARGO_ROLLOUTS_COUNT,
              "failure_limit": FAILURE_LIMIT, "cloudwatch_checks": CLOUDWATCH_CHECKS,
              "breaching_points": BREACHING_POINTS, "evaluated_points": EVALUATED_POINTS,
              "keptn_interval": KEPTN_INTERVAL, "keptn_relative": KEPTN_RELATIVE, "keptn_max_p95": KEPTN_MAX_P95,
              "keptn_passing": KEPTN_PASSING}
NOT_FAILING = {"tolerance": 1.0, "max_p99": 0.0, "flagger_min_success_rate": 1.0,
               "argo_rollouts_min_success_rate": 1.0, "keptn_relative": 1.0, "keptn_max_p95": 0.0}
FAILURE_COUNTS = ("streak", "failure_threshold", "failure_limit", "breaching_points", "evaluated_points")


def slower(p99_canary, p99_stable, tolerance=TOLERANCE):
    return [gt(ratio(c, s), tolerance) for c, s in zip(p99_canary, p99_stable)]


def flagger_failed(p99_canary, success_rate_canary, max_p99=MAX_P99, min_success_rate=FLAGGER_MIN_SUCCESS_RATE):
    return [any_of(gt(p, max_p99), lt(s, min_success_rate))
            for p, s in zip(p99_canary, success_rate_canary)]


def argo_rollouts_failed(success_rate_canary, min_success_rate=ARGO_ROLLOUTS_MIN_SUCCESS_RATE):
    return [lt(s, min_success_rate) for s in success_rate_canary]


def cloudwatch_breaching(p99_canary, max_p99=MAX_P99):
    return [gt(p, max_p99) for p in p99_canary]


def keptn_failed(p95_canary, factor=KEPTN_RELATIVE, max_p95=KEPTN_MAX_P95, baseline_size=KEPTN_PASSING):
    """Keptn's objective: p95 at most 10% above the average of the last 3 passing evaluations, and below 600 ms.

    Only a passing evaluation joins the baseline; an unsure one does not. The first evaluation has no baseline
    and is judged on the absolute criterion alone.
    """
    out, passing = [], []
    for p in p95_canary:
        baseline = sum(passing[-baseline_size:]) / len(passing[-baseline_size:]) if passing else None
        relative = gt(p, factor * baseline) if baseline is not None else False
        failed = any_of(relative, ge(p, max_p95))
        if failed is False:
            passing.append(point(p))
        out.append(failed)
    return out


def each_check(failed):
    return 0, ROLLBACK if failed[0] else PROMOTE


def in_a_row(failed, streak=STREAK):
    run = 0
    for i, f in enumerate(failed):
        run = run + 1 if f else 0
        if run == streak:
            return i, ROLLBACK
    return len(failed) - 1, PROMOTE


def failures_or_passes(failed, failure_threshold=FAILURE_THRESHOLD, passes_to_promote=PASSES_TO_PROMOTE):
    failures = passes = 0
    for i, f in enumerate(failed):
        failures += f
        passes += not f
        if failures == failure_threshold:
            return i, ROLLBACK
        if passes == passes_to_promote:
            return i, PROMOTE
    return len(failed) - 1, PROMOTE


def failures_over_limit(failed, failure_limit=FAILURE_LIMIT):
    failures = 0
    for i, f in enumerate(failed):
        failures += f
        if failures > failure_limit:
            return i, ROLLBACK
    return len(failed) - 1, PROMOTE


def m_of_last_n(failed, breaching_points=BREACHING_POINTS, evaluated_points=EVALUATED_POINTS):
    for i in range(len(failed)):
        if sum(failed[max(0, i - evaluated_points + 1):i + 1]) >= breaching_points:
            return i, ROLLBACK
    return len(failed) - 1, PROMOTE


def rule_set(changed=None):
    unknown = set(changed or {}) - set(PARAMETERS)
    if unknown:
        raise ValueError(f"no rule parameters {sorted(unknown)}; they are {sorted(PARAMETERS)}")
    p = {**PARAMETERS, **(changed or {})}
    return {
        "ours": {"queries": ("p99_canary", "p99_stable"), "check": partial(slower, tolerance=p["tolerance"]),
                 "every": 1, "checks": p["checks"], "decide": partial(in_a_row, streak=p["streak"])},
        "flagger": {"queries": ("p99_canary", "success_rate_canary"),
                    "check": partial(flagger_failed, max_p99=p["max_p99"],
                                     min_success_rate=p["flagger_min_success_rate"]),
                    "every": 1, "checks": p["failure_threshold"] - 1 + p["passes_to_promote"],
                    "decide": partial(failures_or_passes, failure_threshold=p["failure_threshold"],
                                      passes_to_promote=p["passes_to_promote"])},
        "argo_rollouts": {"queries": ("success_rate_canary",),
                          "check": partial(argo_rollouts_failed, min_success_rate=p["argo_rollouts_min_success_rate"]),
                          "every": p["argo_rollouts_interval"], "checks": p["argo_rollouts_count"],
                          "decide": partial(failures_over_limit, failure_limit=p["failure_limit"])},
        "cloudwatch": {"queries": ("p99_canary",), "check": partial(cloudwatch_breaching, max_p99=p["max_p99"]),
                       "every": 1, "checks": p["cloudwatch_checks"],
                       "decide": partial(m_of_last_n, breaching_points=p["breaching_points"],
                                         evaluated_points=p["evaluated_points"])},
        "keptn": {"queries": ("p95_canary",),
                  "check": partial(keptn_failed, factor=p["keptn_relative"], max_p95=p["keptn_max_p95"],
                                   baseline_size=p["keptn_passing"]),
                  "every": p["keptn_interval"], "checks": 1, "decide": each_check},
    }


RULES = rule_set()


def scaled(threshold=1.0, count=1.0, base=None):
    base = base or PARAMETERS
    out = {}
    for name, passing in NOT_FAILING.items():
        out[name] = base[name] if threshold == 1 else round(
            passing + (base[name] - passing) * threshold, 12)
    for name in FAILURE_COUNTS:
        out[name] = base[name] if count == 1 else max(1, math.floor(base[name] * count + 0.5))
    return out


def decisions_of(failed, checks=CHECKS, decide=in_a_row):
    out = []
    for first in range(0, len(failed) - checks + 1, checks):
        i, decision = decide(failed[first:first + checks])
        out.append((first + i, decision))
    return out


def outcome(exact, approx):
    if exact == ROLLBACK:
        return "true_positive" if approx == ROLLBACK else "false_negative"
    return "false_positive" if approx == ROLLBACK else "true_negative"


def rollouts(exact_failed, approx_failed, checks=CHECKS, decide=in_a_row):
    found = episodes_of(exact_failed, approx_failed)
    gaps = [(i, length) for i, metric, length in found["events"] if metric == "gap"]
    cells = cells_of(found["events"], ("gap",))
    decided = []
    for n, ((i, exact), (j, approx)) in enumerate(zip(decisions_of(exact_failed, checks, decide),
                                                     decisions_of(approx_failed, checks, decide))):
        result = outcome(exact, approx)
        delay = j - i if exact == approx else None
        if delay:
            cells.append((j, j + 1, EVENT_LABELS["decision_delay"]))
        if result == "false_positive":
            cells.append((j, j + 1, EVENT_LABELS["false_positive"]))
        if result == "false_negative":
            cells.append((i, i + 1, EVENT_LABELS["false_negative"]))
        decided.append({"rollout": n + 1, "first": n * checks, "exact": (i, exact), "approx": (j, approx),
                        "outcome": result, "delay": delay})
    return {"rollouts": decided, "gaps": gaps, "annotations": annotations(len(exact_failed), cells)}


def actions(length, decided, arm):
    out = [NOTHING] * length
    for rollout in decided:
        i, decision = rollout[arm]
        out[i] = decision
    return out


def derive(query_rows, rules=RULES, policy=PLAIN, widen=None, tolerance=TOLERANCE):
    if any(r["kind"] != "query_result" for r in query_rows):
        raise ValueError("derive reads query_result rows only")
    run_ids = {r["run_id"] for r in query_rows}
    if len(run_ids) != 1:
        raise ValueError(f"rows span runs {sorted(run_ids)}, not one")
    (run_id,) = run_ids
    queries = sorted({q for rule in rules.values() for q in rule["queries"]})
    found = {q: series(query_rows, q) for q in queries}
    labels, _, times, _, _ = found[queries[0]]
    out = []
    values = {"exact": {}, "approx": {}}
    for q in queries:
        q_labels, _, q_times, exact, approx = found[q]
        if q_times != times:
            raise ValueError(f"queries {queries[0]} and {q} are not evaluated at the same times")
        values["exact"][q], values["approx"][q] = exact, widen_values(widen, q, times, q_labels, approx)
    app = {"use_case": labels["use_case"], "app": APP}
    for n, t in enumerate(times):
        for arm, by_query in values.items():
            out.append(row(t, "app_state", run_id, {**app, "arm": arm}, "ratio",
                           point(by_query["p99_canary"][n]) / point(by_query["p99_stable"][n]), "ratio"))
        out.append(row(t, "app_state", run_id, app, "tolerance", tolerance, "ratio"))
    for name, rule in rules.items():
        out += rule_rows(run_id, {**app, "signal": name}, rule, times, values, policy)
    return out


def rule_rows(run_id, app, rule, times, values, policy=PLAIN):
    every = rule["every"]
    checked = times[::every]
    args = {arm: [values[arm][q][::every] for q in rule["queries"]] for arm in values}
    failed = {"exact": rule["check"](*args["exact"])}
    failed["approx"], unsure = judge(rule["check"], args["approx"], args["exact"], policy)
    found = rollouts(failed["exact"], failed["approx"], rule["checks"], rule["decide"])
    decided = found["rollouts"]
    acted = {arm: actions(len(checked), decided, arm) for arm in values}
    out = []
    for n, t in enumerate(checked):
        for arm in values:
            here = {**app, "arm": arm}
            out.append(row(t, "app_state", run_id, here, "check", FAILED if failed[arm][n] else PASSED, "state"))
            out.append(row(t, "app_state", run_id, here, "action", acted[arm][n], "state"))
        out.append(row(t, "app_state", run_id, app, "annotation", found["annotations"][n], "state"))

    for i, length in found["gaps"]:
        out.append(row(checked[i], "fidelity_event", run_id, app, "gap", length * every, "evaluations"))
    for rollout in decided:
        (i, exact), (j, approx) = rollout["exact"], rollout["approx"]
        labels = {**app, "rollout": str(rollout["rollout"]), "exact": exact, "approx": approx}
        out.append(row(checked[rollout["first"]], "fidelity_event", run_id, labels, "rollout", rollout["outcome"],
                       "outcome"))
        if rollout["delay"]:
            out.append(row(checked[j], "fidelity_event", run_id, app, "decision_delay", rollout["delay"] * every,
                           "evaluations"))

    outcomes = [rollout["outcome"] for rollout in decided]
    summary = [(metric, outcomes.count(metric), "rollouts")
               for metric in ("true_positive", "false_positive", "false_negative", "true_negative")]
    summary += [("rollouts", len(decided), "rollouts"),
                ("agreement", (outcomes.count("true_positive") + outcomes.count("true_negative")) / len(decided)
                 if decided else 1.0, "ratio"),
                ("gaps", len(found["gaps"]), "gaps")]
    if policy != PLAIN:
        summary.append(("unsure_checks", unsure, "checks"))
    summary += delay_summary([rollout["delay"] * every for rollout in decided
                              if rollout["outcome"] == "true_positive"],
                             "rollback_delay", "rollbacks", "early_rollbacks", "late_rollbacks")
    out += [row(checked[-1], "fidelity_summary", run_id, app, metric, value, unit) for metric, value, unit in summary]
    return out


def rollout_errors(derived, errors, rule_set):
    by_query = {}
    for r in errors:
        by_query.setdefault(r["labels"]["query"], {})[r["time"]] = r["value"]
    out = []
    for name, rule in rule_set.items():
        times = sorted({r["time"] for r in derived
                        if r["kind"] == "app_state" and r["labels"].get("signal") == name})
        for r in derived:
            if r["kind"] != "fidelity_event" or r["metric"] != "rollout" or r["labels"].get("signal") != name:
                continue
            first = times.index(r["time"])
            span = times[first:first + rule["checks"]]
            out.append({"rule": name, "rollout": int(r["labels"]["rollout"]), "outcome": r["value"],
                        "exact": r["labels"]["exact"], "approx": r["labels"]["approx"],
                        "max error": {q: max(e[t] for t in span if t in e) for q, e in sorted(by_query.items())
                                      if q in rule["queries"]}})
    return sorted(out, key=lambda x: (x["rule"], x["rollout"]))
