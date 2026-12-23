#!/usr/bin/env python3

import argparse
import csv
import json
import os
import sys

import apply_rules
import bounds
import cases
import named_parameters
import rollout
from approx_rows import read_index
from cases import uc4_canary_release as uc4

REPO = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
USE_CASE = uc4.ID
PREFIX = f"uc{USE_CASE}"
THRESHOLDS = (0.8, 0.9, 1.0, 1.1, 1.25)
COUNTS = (0.5, 1.0, 2.0)


def parameter_suffix(threshold, count):
    return "" if threshold == 1 and count == 1 else f"-threshold{threshold:g}x-count{count:g}x"


def raw_path(raw_out, arm, trial):
    return os.path.join(raw_out, f"{PREFIX}-{arm if trial == 1 else f'{arm}-trial{trial}'}.json")


def read(path):
    with open(path) as f:
        return json.load(f)


def sweep(data, case, exact, approx, arm, trial, policies, groups, spec):
    max_error = apply_rules.max_error_of(arm)
    widen = bounds.Widen(approx, max_error) if max_error is not None else None
    written = []
    for policy in policies:
        if policy != bounds.PLAIN and not (widen and widen.bounded_queries()):
            print(f"{apply_rules.run_name(PREFIX, arm, trial, policy)}: no plan has an error bound; not written",
                  file=sys.stderr)
            continue
        for threshold, count in groups:
            changed = {**case["parameters"], **rollout.scaled(threshold, count, case["parameters"])}
            label = arm + cases.rule_parameter_suffix(USE_CASE, case) + parameter_suffix(threshold, count)
            extra = None if threshold == 1 and count == 1 else {
                "rule_multipliers": {"threshold": threshold, "count": count}}
            apply_rules.write_arm(data, uc4.case(changed), PREFIX, label, exact, approx, trial, policy,
                                 widen if policy != bounds.PLAIN else None, spec, extra)
            written.append({"run_id": apply_rules.run_name(PREFIX, label, trial, policy), "arm": arm,
                            "trial": trial, "policy": policy, "threshold": threshold, "count": count,
                            "rule_parameters": changed})
    return written


def agreement_table(data, written):
    fidelity = {e["run_id"]: e["details"]["fidelity"] for e in read_index(data)}
    table = []
    for w in written:
        for signal, found in sorted(fidelity.get(w["run_id"], {}).items()):
            table.append({**{k: v for k, v in w.items() if k != "rule_parameters"}, "rule": signal,
                          "agreement": found["agreement"]})
    return table


def grid_text(table, thresholds, counts):
    lines = []
    for run in sorted({(r["arm"], r["trial"], r["policy"]) for r in table}):
        at = {(r["rule"], r["threshold"], r["count"]): r["agreement"] for r in table
              if (r["arm"], r["trial"], r["policy"]) == run}
        lines.append(f"{run[0]} trial {run[1]} {run[2]}: agreement at count x " + "/".join(f"{c:g}" for c in counts))
        lines.append("  rule".ljust(16) + "".join(f"threshold x{t:g}".ljust(18) for t in thresholds))
        for rule in sorted({key[0] for key in at}):
            lines.append(f"  {rule}".ljust(16) + "".join(
                "/".join(f"{at[(rule, t, c)]:.2f}" if (rule, t, c) in at else "-" for c in counts).ljust(18)
                for t in thresholds))
    return "\n".join(lines)


def main(argv=None):
    parser = argparse.ArgumentParser(
        description=f"Score use case {USE_CASE}'s approximate arms again for each set of rule parameters: every "
                    "rule's check thresholds and failure counts scaled by a multiplier from their --rule-parameter values, "
                    "on the planeval outputs "
                    f"run_use_case.py {USE_CASE} wrote, so every set scores the same answers"
    )
    parser.add_argument("--runs-root", default=os.path.join(REPO, "target", "planeval"),
                        help=f"where run_use_case.py {USE_CASE} wrote {PREFIX}-exact.json and one output per arm")
    parser.add_argument("--grafana-data", default=os.path.join(REPO, "target", "grafana-data", "rollout-parameters"))
    parser.add_argument("--arm", action="append",
                        help=f"repeatable; default every arm of use case {USE_CASE} with an output in --runs-root")
    parser.add_argument("--trials", type=int, default=1,
                        help="trials of each arm to score, as run_use_case.py --trials wrote them")
    parser.add_argument("--policy", action="append", choices=bounds.POLICIES,
                        help="repeatable; default every policy an arm's output supports")
    parser.add_argument("--threshold", type=float, action="append",
                        help="repeatable; multiplier on each threshold's distance from where a check surely "
                             f"passes: tolerance 1 + {rollout.TOLERANCE - 1:g} x, success rate 1 - "
                             f"{1 - rollout.FLAGGER_MIN_SUCCESS_RATE:g} x, p99 limit {rollout.MAX_P99:g} s x "
                             "at the default rule parameters; "
                             f"default {', '.join(f'{t:g}' for t in THRESHOLDS)}")
    parser.add_argument("--count", type=float, action="append",
                        help="repeatable; multiplier on the failed checks each rule rolls back after (CloudWatch's "
                             "M and the N it counts them in), rounded half up and at least 1; default "
                             f"{', '.join(f'{c:g}' for c in COUNTS)}")
    cases.add_rule_parameter_argument(parser, USE_CASE)
    args = parser.parse_args(argv)
    if any(t <= 0 for t in args.threshold or []) or any(c <= 0 for c in args.count or []):
        parser.error("multipliers must be positive")
    case = cases.with_rule_parameters(USE_CASE, args.rule_parameter)
    exact_path = os.path.join(args.runs_root, f"{PREFIX}-exact.json")
    if not os.path.exists(exact_path):
        parser.error(f"no {exact_path}: run run_use_case.py {USE_CASE} first")
    arms = args.arm or [arm for arm in case["arms"] if os.path.exists(raw_path(args.runs_root, arm, 1))]
    for arm in arms:
        if arm not in case["arms"]:
            parser.error(f"arm {arm} is not one of {case['arms']}")
        for trial in range(1, args.trials + 1):
            if not os.path.exists(raw_path(args.runs_root, arm, trial)):
                parser.error(f"no {raw_path(args.runs_root, arm, trial)}: run run_use_case.py {USE_CASE} first")
    if not arms:
        parser.error(f"no arm of use case {USE_CASE} has an output in {args.runs_root}")
    with open(os.path.join(cases.WORKLOADS, case["spec"])) as f:
        spec = json.load(f)
    exact = read(exact_path)
    thresholds, counts = args.threshold or list(THRESHOLDS), args.count or list(COUNTS)
    groups = [(t, c) for t in thresholds for c in counts]
    written = []
    for arm in arms:
        for trial in range(1, args.trials + 1):
            written += sweep(args.grafana_data, case, exact, read(raw_path(args.runs_root, arm, trial)), arm, trial,
                             args.policy or bounds.POLICIES, groups, spec)
    table = agreement_table(args.grafana_data, written)
    out = os.path.join(args.grafana_data, f"{PREFIX}-rollout-parameters.csv")
    with open(out, "w", newline="") as f:
        writer = csv.DictWriter(f, fieldnames=["run_id", "arm", "trial", "policy", "threshold", "count", "rule",
                                               "agreement"])
        writer.writeheader()
        writer.writerows(table)
    used = os.path.join(args.grafana_data, f"{PREFIX}-rollout-parameters.json")
    named_parameters.write_used(used, "sweep_rollout_parameters.py", {
        "rule_parameters": case["parameters"], "threshold_multipliers": thresholds, "count_multipliers": counts,
        "rule_parameters_of_runs": {w["run_id"]: w["rule_parameters"] for w in written}})
    print(f"decision agreement of approx with exact ({out}):")
    print(grid_text(table, thresholds, counts))


if __name__ == "__main__":
    main()
