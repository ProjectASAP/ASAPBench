#!/usr/bin/env python3

import argparse
import glob
import json
import math
import os
import re
import sys

sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.abspath(__file__))))

import bounds
import cases
import decision
import leaderboard_catalog
import rollout
import rules
import scenario
import threshold_alert
import topk_set
from approx_rows import row, write_run

SAMPLE_BYTES = 16
RECORDS = "rules"
IN_PROCESS = "in-process"
ON_SYSTEMS = "systems"


def max_error_of(arm):
    found = [float(part[3:]) for part in arm.split("-") if part.startswith("eps")]
    return found[0] if found else None


USE_CASES = {case_id: module.CASE for case_id, module in cases.load().items()}


POLICY_TEXT = {
    bounds.BOUND: "An answer whose error-bound interval leaves the check open takes no action",
    bounds.RERUN: "An answer whose error-bound interval leaves the check open reruns the check's queries with "
                  "the exact plan",
}


def describe_plan(plan):
    sketches = [
        f"{s.get('algorithm', '?')} {json.dumps(s.get('params'), separators=(',', ':'))}"
        for s in plan["sketches"]
    ]
    refresh = [v["refresh"] for v in plan["materialized_views"]]
    where = "query time" if not refresh else (
        f"{refresh.count('at_ingestion')} views at ingestion" if "at_ingestion" in refresh
        else f"{len(refresh)} views kept across evaluations")
    return f"{'; '.join(sketches) or 'exact'} ({where})"


def sketch_bounds(query):
    plan = query["plan"]
    rows = []
    for sketch, analytics in zip(plan["sketches"], plan.get("sketch_analytics", [])):
        for readout in analytics["readouts"] or [{}]:
            error = readout.get("error") or {}
            rows.append({
                "query": query["id"],
                "sketch": f"{sketch.get('algorithm', '?')} {json.dumps(sketch.get('params'), separators=(',', ':'))}",
                "statistic": readout.get("statistic"),
                "bound metric": error.get("metric"),
                "epsilon": error.get("epsilon"),
                "delta": error.get("delta"),
                "merged error": readout.get("merged_error"),
                "sketchlib bytes per state": analytics["memory_bytes"],
                "planner peak bytes for the plan": plan["predicted_peak_memory_bytes"],
                "update ops": analytics["update_ops"],
            })
    return rows


def short_reason(reason):
    m = re.search(r'choice \d+: ([^"]+?)(?: AccuracyTarget|")', reason)
    return m.group(1) if m else reason[:160]


def query_rows(run_id, use_case, signal, exact_query, approx_query):
    labels = {"use_case": use_case, "signal": signal, "query": exact_query["id"]}
    rows = []
    for arm, query in (("exact", exact_query), ("approx", approx_query)):
        for a in query["answers"]:
            series = {k: v for k, v in a["series"].items() if k != "__name__"}
            rows.append(row(a["time"], "query_result", run_id, {**labels, **series, "arm": arm}, "value",
                            a["value"], exact_query["unit"]))
    return sorted(rows, key=lambda r: r["time"])


def unnamed(series):
    return {k: v for k, v in series.items() if k != "__name__"}


def exact_plan_errors(run_id, use_case, signal, approx_query, error, metric, unit):
    labels = {"use_case": use_case, "signal": signal, "query": approx_query["id"]}
    return [row(a["time"], "low_level", run_id, {**labels, **unnamed(a["series"])}, metric,
                math.inf if a["exact_plan"][error] is None else a["exact_plan"][error], unit)
            for a in approx_query["answers"] if error in a.get("exact_plan", {})]


def rank_errors(run_id, use_case, signal, approx_query):
    return exact_plan_errors(run_id, use_case, signal, approx_query, "rank_error", "rank_error", "rank")


def relative_errors(run_id, use_case, signal, approx_query):
    return exact_plan_errors(run_id, use_case, signal, approx_query, "relative_error", "relative_error", "ratio")


def query_costs(run_id, use_case, signal, exact_query, approx_query):
    labels = {"use_case": use_case, "signal": signal, "query": exact_query["id"]}
    rows = []
    for arm, query in (("exact", exact_query), ("approx", approx_query)):
        for c in query.get("costs", []):
            rows.append(row(c["time"], "low_level", run_id, {**labels, "arm": arm}, "query_latency",
                            c["query_seconds"], "s"))
            rows.append(row(c["time"], "low_level", run_id, {**labels, "arm": arm}, "query_memory",
                            c["state_bytes"] + raw_bytes_read(c), "bytes"))
    return rows


def raw_bytes_read(cost):
    return cost["samples_read_at_query"] * SAMPLE_BYTES + cost.get("raw_label_bytes_read_at_query", 0)


def measurement_of(document):
    jobs = [c[kind] for q in document.get("queries", []) for c in q.get("costs", [])
            for kind in ("refresh_job", "query_job") if c.get(kind)]
    if not jobs:
        return None
    busy = [b for job in jobs for b in (job.get("busy_before"), job.get("busy_after")) if b is not None]
    return {"cores": sorted({job["core"] for job in jobs if job.get("core") is not None}),
            "query runs": max(job["runs"] for job in jobs),
            "largest core busy fraction": max(busy) if busy else None,
            "marks": sorted({mark for job in jobs for mark in job.get("marks", [])})}


def mean(values):
    return sum(values) / len(values) if values else None


def costs_of(query):
    costs = query.get("costs", [])
    refresh = sum(c["refresh_seconds"] for c in costs)
    return {
        "mean query ms": mean([c["query_seconds"] * 1e3 for c in costs]),
        "mean compile ms": mean([c["compile_seconds"] * 1e3 for c in costs]),
        "mean raw batch ms": mean([c.get("raw_batch_seconds", 0.0) * 1e3 for c in costs]),
        "planning ms": query.get("plan", {}).get("planning_ms"),
        "insert samples per second": sum(c["samples_ingested"] for c in costs) / refresh if refresh else None,
        "peak state bytes": max((c["state_bytes"] for c in costs), default=None),
        "mean samples read at query": mean([c["samples_read_at_query"] for c in costs]),
        "peak raw sample bytes read at query": max((c["samples_read_at_query"] * SAMPLE_BYTES for c in costs),
                                                   default=None),
        "peak raw bytes read at query, labels included": max((raw_bytes_read(c) for c in costs), default=None),
    }


def stage1(arm, exact_query, approx_query, derived):
    query = exact_query["id"]
    ranked = any("rank_error" in a.get("exact_plan", {}) for a in approx_query["answers"])
    metric = "rank_error" if ranked else "relative_error"
    errors = [r["value"] for r in derived
              if r["kind"] == "low_level" and r["metric"] == metric and r["labels"]["query"] == query]
    target = arm["max_error"]
    out = {"query": query, "error metric": metric, "target": target,
           "failure probability": arm["failure_probability"],
           "max error": max(errors, default=None), "mean error": mean(errors), "evaluations": len(errors),
           "evaluations over target": None if target is None else sum(e > target for e in errors)}
    out.update(costs_of(approx_query))
    out.update({f"exact {k}": v for k, v in costs_of(exact_query).items()})
    return out


def delay_text(s, metric, name):
    return f"; {name} {s[metric]:.2f}" if metric in s else ""


def signed_delay_text(s, metric, name, early, late):
    if metric not in s:
        return ""
    return f"; {name} {s[metric]:.2f} ({s[early]} early, {s[late]} late)"


def counted(n, noun, plural=None):
    return f"{n} {noun}" if n == 1 else f"{n} {plural or noun + 's'}"


def headline(app, s):
    if app == threshold_alert.APP:
        total = s["true_positive"] + s["false_positive"] + s["false_negative"] + s["true_negative"]
        return ((s["true_positive"] + s["true_negative"]) / total,
                f"{s['false_positive']} false positive and {s['false_negative']} false negative evaluations; "
                f"{s['missed_episodes']} of {counted(s['episodes'], 'episode')} missed; {counted(s['gaps'], 'gap')}"
                + delay_text(s, "mean_onset_delay", "mean onset delay")
                + signed_delay_text(s, "mean_absolute_end_delay", "mean absolute end delay", "early_ends",
                                    "late_ends"))
    if app == decision.APP:
        return (s["action_agreement"],
                f"{s['true_positive']} matched, {s['false_positive']} false and {s['false_negative']} missed "
                f"scaling actions ({s['up_true_positive']} up, {s['down_true_positive']} down matched)"
                + signed_delay_text(s, "mean_absolute_onset_delay", "mean absolute onset delay", "early_actions",
                                    "late_actions"))
    if app == rollout.APP:
        return (s["agreement"],
                f"{s['true_positive'] + s['true_negative']} of {counted(s['rollouts'], 'rollout')} decided the same; "
                f"{counted(s['false_positive'], 'false rollback')}, "
                f"{counted(s['false_negative'], 'missed rollback')}; {counted(s['gaps'], 'gap')} in failed checks"
                + signed_delay_text(s, "mean_absolute_rollback_delay", "mean absolute rollback delay",
                                    "early_rollbacks", "late_rollbacks"))
    if app == rules.APP:
        return (s["agreement"],
                f"{s['true_positive']} true positive, {s['false_positive']} false positive and "
                f"{s['false_negative']} false negative entity-evaluations over "
                f"{counted(s['entities'], 'entity', 'entities')}; "
                f"{s['missed_entries']} of {counted(s['entries'], 'episode')} missed; {counted(s['gaps'], 'gap')}"
                + delay_text(s, "mean_onset_delay", "mean onset delay"))
    if app == topk_set.APP:
        size = s["mean_list_size"]
        return (s["mean_overlap"] / size,
                f"mean overlap {s['mean_overlap']:.2f} of "
                f"{counted(int(size) if float(size).is_integer() else round(size, 2), 'client')}; "
                f"identical lists {s['identical_sets']} of {s['evaluations']}; "
                f"{s['true_positive']} true positive, {s['false_positive']} false positive and "
                f"{s['false_negative']} false negative client-evaluations; precision {s['precision']:.3f}; "
                f"{s['missed_entries']} of {counted(s['entries'], 'entry', 'entries')} missed; "
                f"{counted(s['gaps'], 'gap')}"
                + delay_text(s, "mean_onset_delay", "mean onset delay"))
    raise ValueError(f"no headline for application {app}")


def headlines(derived):
    by_signal = {}
    for r in derived:
        if r["kind"] == "fidelity_summary" and r["metric"] != "disagreements" and "arm" not in r["labels"]:
            key = (r["labels"]["app"], r["labels"]["signal"])
            by_signal.setdefault(key, {})[r["metric"]] = r["value"]
    out = {}
    for (app, signal), summary in by_signal.items():
        agreement, text = headline(app, summary)
        if "unsure_checks" in summary:
            text += f"; {counted(summary['unsure_checks'], 'unsure check')}"
        out[signal] = {"application": app, "agreement": agreement, "fidelity": text}
    return out


def max_relative_errors(derived):
    out = {}
    for r in derived:
        if r["kind"] == "low_level" and r["metric"] == "relative_error":
            query = r["labels"]["query"]
            out[query] = max(out.get(query, 0.0), r["value"])
    return out


def run_name(prefix, arm, trial, policy):
    name = f"{prefix}-{arm}" if policy == bounds.PLAIN else f"{prefix}-{arm}-{policy}"
    return name if trial == 1 else f"{name}-trial{trial}"


def caught_text(by_arm):
    return "; incidents caught " + ", ".join(
        f"{arm} {by_arm[arm]['caught']} of {by_arm[arm]['incidents']}" for arm in ("exact", "approx") if arm in by_arm)


def write_arm(data, case, prefix, arm, exact, approx, trial=1, policy=bounds.PLAIN, widen=None, spec=None,
              extra_details=None):
    run_id = run_name(prefix, arm, trial, policy)
    use_case = case["use_case"]
    exact_by_id = {q["id"]: q for q in exact["queries"]}
    rows, errors, relative, costs, planned, plans, unsupported = [], [], [], [], [], {}, {}
    for q in approx["queries"]:
        if bounds.is_bound_query(q["id"]):
            continue
        if "unsupported" in q:
            unsupported[q["id"]] = short_reason(q["unsupported"])
            continue
        rows += query_rows(run_id, use_case, case["signal"](q["id"]), exact_by_id[q["id"]], q)
        errors += rank_errors(run_id, use_case, case["signal"](q["id"]), q)
        relative += relative_errors(run_id, use_case, case["signal"](q["id"]), q)
        costs += query_costs(run_id, use_case, case["signal"](q["id"]), exact_by_id[q["id"]], q)
        planned.append(q)
        plans[q["id"]] = describe_plan(q["plan"])
    if not rows or unsupported and case["needs_every_query"]:
        print(f"{run_id}: queries {sorted(unsupported)} have no plan; nothing written", file=sys.stderr)
        return
    details = {
        "arm": approx["arm"],
        "trial": trial,
        "plans": plans,
        "unsupported": unsupported,
        "exact_plans": {q["id"]: describe_plan(q["plan"]) for q in exact["queries"] if "plan" in q},
        "promql": {q["id"]: q["promql"] for q in exact["queries"]},
        "planner_rev": approx["planner_rev"],
        "harness_version": approx.get("harness_version"),
        "machine": approx.get("machine"),
        "process": {"exact": exact.get("process"), "approx": approx.get("process")},
        "measurement": {"exact": measurement_of(exact), "approx": measurement_of(approx)},
        "dashboard": case["dashboard"],
        "signals": {q["id"]: case.get("signals", case["signal"])(q["id"]) for q in exact["queries"]},
        "rule_parameters": case["parameters"],
    }
    if "rules" in case:
        details["rules"] = {name: rule["description"] for name, rule in case["rules"].items()}
        details["signal_dashboards"] = {name: "rules" for name in case["rules"]}
    if policy != bounds.PLAIN:
        details["policy"] = POLICY_TEXT[policy]
        details["bounded_queries"] = widen.bounded_queries()
    derived = case["derive"](rows, planned, policy, widen) + relative + errors
    if spec is not None:
        scored_rows, scored = scenario.derive(run_id, spec, case.get("scenario_entity"), derived,
                                              case.get("signals", case["signal"]))
        derived += scored_rows
        details["scenario"] = scored
    details["max_relative_error"] = max_relative_errors(derived)
    details["sketch_bounds"] = [r for q in planned for r in sketch_bounds(q)]
    details["fidelity"] = headlines(derived)
    for signal, by_arm in details.get("scenario", {}).items():
        if signal in details["fidelity"]:
            details["fidelity"][signal]["fidelity"] += caught_text(by_arm)
    details["stage1"] = [stage1(approx["arm"], exact_by_id[q["id"]], q, derived) for q in planned]
    if "stage2" in case:
        details["stage2"] = case["stage2"](derived, errors)
    details.update(extra_details or {})
    write_run(data, run_id, use_case, rows + derived + costs, details, case["split"])
    print(f"{run_id}: {len(plans)} queries, {len(unsupported)} unsupported", file=sys.stderr)


def system_query_costs(run_id, use_case, signal, query, arm):
    labels = {"use_case": use_case, "signal": signal, "query": query["id"], "arm": arm}
    return [row(c["time"], "low_level", run_id, labels, "query_latency", c["query_seconds"], "s")
            for c in query["costs"] if c.get("series_returned", 0) is not None and "query_seconds" in c]


def failure_rows(run_id, use_case, case, spec, exact_by_id, approx, failed):
    rows = []
    for q in approx["queries"]:
        if q["id"] not in failed:
            continue
        for arm, query in (("approx", q), ("exact", exact_by_id[q["id"]])):
            if "failed" in query:
                labels = {"use_case": use_case, "signal": case["signal"](q["id"]), "query": q["id"], "arm": arm}
                rows.append(row(spec["start_ms"], "low_level", run_id, labels, "failed_evaluations",
                                query.get("failed_evaluations", 0), "count"))
    return rows


def write_systems_arm(data, case, run_id, exact, approx, unsupported, details, spec, candidate):
    use_case = exact["use_case"]
    exact_by_id = {q["id"]: q for q in exact["queries"]}
    rows, errors, relative, costs, planned, failed = [], [], [], [], [], {}
    for q in approx["queries"]:
        signal = case["signal"](q["id"])
        if q["id"] in unsupported:
            costs += system_query_costs(run_id, use_case, signal, exact_by_id[q["id"]], "exact")
            continue
        if "failed" in q or "failed" in exact_by_id[q["id"]]:
            failed[q["id"]] = q.get("failed") or exact_by_id[q["id"]]["failed"]
            costs += system_query_costs(run_id, use_case, signal, q, "approx")
            costs += system_query_costs(run_id, use_case, signal, exact_by_id[q["id"]], "exact")
            continue
        rows += query_rows(run_id, use_case, signal, exact_by_id[q["id"]], q)
        errors += rank_errors(run_id, use_case, signal, q)
        relative += relative_errors(run_id, use_case, signal, q)
        costs += system_query_costs(run_id, use_case, signal, q, "approx")
        costs += system_query_costs(run_id, use_case, signal, exact_by_id[q["id"]], "exact")
        planned.append(q)
    if not rows:
        if not costs and failed:
            write_run(data, run_id, use_case, failure_rows(run_id, use_case, case, spec, exact_by_id, approx, failed),
                      details, case["split"])
            print(f"{run_id}: every query that ran failed; only the failures written", file=sys.stderr)
            return
        if not costs:
            print(f"{run_id}: no query was asked; nothing written", file=sys.stderr)
            return
        write_run(data, run_id, use_case, costs, details, case["split"])
        print(f"{run_id}: no query answered by {candidate}; only costs written", file=sys.stderr)
        return
    if unsupported or failed:
        partial = case.get("supported_rules")
        if partial is None and unsupported:
            raise RuntimeError(f"{run_id}: {use_case} has no rules without {sorted(unsupported)}")
        if partial is None:
            write_run(data, run_id, use_case, rows + costs, details, case["split"])
            print(f"{run_id}: no decisions: {use_case} has no rules without the failed queries {failed}",
                  file=sys.stderr)
            return
        derived = partial(rows, planned)
    else:
        derived = case["derive"](rows, planned, bounds.PLAIN, None)
    derived += relative + errors
    scored_rows, scored_scenario = scenario.derive(run_id, spec, case.get("scenario_entity"), derived,
                                                   case.get("signals", case["signal"]))
    derived += scored_rows
    details["scenario"] = scored_scenario
    details["max_relative_error"] = max_relative_errors(derived)
    details["fidelity"] = headlines(derived)
    for signal, by_arm in details.get("scenario", {}).items():
        if signal in details["fidelity"]:
            details["fidelity"][signal]["fidelity"] += caught_text(by_arm)
    if "stage2" in case and not unsupported and not failed:
        details["stage2"] = case["stage2"](derived, errors)
    write_run(data, run_id, use_case, rows + derived + costs, details, case["split"])
    print(f"{run_id}: {len(planned)} queries, {len(unsupported)} not supported by {candidate}, {len(failed)} failed",
          file=sys.stderr)


def read_json(path):
    with open(path) as f:
        return json.load(f)


def save_record(run_directory, name, record):
    directory = os.path.join(run_directory, RECORDS)
    os.makedirs(directory, exist_ok=True)
    path = os.path.join(directory, f"{name}.json")
    with open(path, "w") as f:
        json.dump(record, f, indent=1)
    return path


def rule_details(case, arm_name, suffix):
    out = {"rule_parameters": case["parameters"]}
    if "rules" in case:
        out["rules"] = {name: rule["description"] for name, rule in case["rules"].items()}
    if arm_name is not None:
        out["arm_name"] = arm_name + suffix
    return out


def apply_record(path, grafana_data, changed=()):
    run_directory = os.path.dirname(os.path.dirname(os.path.abspath(path)))
    record = read_json(path)
    use_case = record["use_case"]
    case = cases.with_rule_parameters(use_case, {**record.get("rule_parameters", {}), **dict(changed)})
    suffix = cases.rule_parameter_suffix(use_case, case)
    exact = read_json(os.path.join(run_directory, record["exact"]))
    approx = read_json(os.path.join(run_directory, record["approx"]))
    spec = read_json(record["spec"])
    if record["answers_from"] == IN_PROCESS:
        prefix, arm, trial = record["prefix"], record["arm"], record["trial"]
        max_error = max_error_of(arm)
        arm += suffix
        widen = bounds.Widen(approx, max_error) if max_error is not None else None
        for policy in record["policies"]:
            if policy != bounds.PLAIN and not (widen and widen.bounded_queries()):
                print(f"{run_name(prefix, arm, trial, policy)}: no plan has an error bound; not written",
                      file=sys.stderr)
                continue
            write_arm(grafana_data, case, prefix, arm, exact, approx, trial, policy,
                      widen if policy != bounds.PLAIN else None, spec)
        return
    write_systems_arm(grafana_data, case, record["run_id"] + suffix, exact, approx, record["unsupported"],
                      {**record["details"], **rule_details(case, record["details"].get("arm_name"), suffix)}, spec,
                      record["candidate"])
    runs = os.path.join(grafana_data, "runs")
    leaderboard_catalog.write_sidecar(runs, *leaderboard_catalog.use_case_catalog(
        os.path.join(runs, "index.json"), leaderboard_catalog.load_texts()))


def main(argv=None):
    parser = argparse.ArgumentParser(
        description="Apply each use case's rules to the answers a run saved, and write the rows the dashboards "
                    "read: the answers, the decisions, where they differ from the exact decisions, and the costs; "
                    "it starts no system and runs no query"
    )
    parser.add_argument("run_directory", nargs="+",
                        help=f"a directory with the saved answers and {RECORDS}/, one record per arm: the "
                             "--runs-root of run_use_case.py, or a run directory under the --runs-root of "
                             "run_use_case_on_systems.py")
    parser.add_argument("--grafana-data", required=True,
                        help="the directory the rows go to, as runs/<run id>/ and runs/index.json")
    cases.add_rule_parameter_argument(parser)
    args = parser.parse_args(argv)
    changed, found = dict(args.rule_parameter), []
    for directory in args.run_directory:
        records = sorted(glob.glob(os.path.join(glob.escape(directory), RECORDS, "*.json")))
        if not records:
            parser.error(f"{directory} has no {RECORDS}/*.json: no run saved answers there")
        found += [(path, cases.load()[read_json(path)["use_case"]].PARAMETERS) for path in records]
    unused = set(changed) - {name for _, parameters in found for name in parameters}
    if unused:
        parser.error(f"--rule-parameter {', '.join(sorted(unused))}: no saved record is of a use case with it")
    for path, parameters in found:
        apply_record(path, args.grafana_data, {name: v for name, v in changed.items() if name in parameters})


if __name__ == "__main__":
    main()
