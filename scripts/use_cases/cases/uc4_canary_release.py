#!/usr/bin/env python3

from functools import partial

import bounds
import rollout
from named_parameters import Parameter, defaults

ID = "4"
RULES = rollout.RULES
MEANINGS = {
    "checks": "the assumed rule: checks of a rollout",
    "streak": "the assumed rule: failed checks in a row that roll back",
    "tolerance": "the assumed rule: a check fails when the canary's p99 is above this many times the stable version's",
    "max_p99": "Flagger and CloudWatch: a check fails when the canary's p99 is above this, in seconds",
    "flagger_min_success_rate": "Flagger: a check fails when the success rate is below this",
    "failure_threshold": "Flagger: failed checks in total that roll back",
    "passes_to_promote": "Flagger: passed checks in total that promote",
    "argo_rollouts_min_success_rate": "Argo Rollouts: a check fails when the success rate is below this",
    "argo_rollouts_interval": "Argo Rollouts: evaluations from one check to the next",
    "argo_rollouts_count": "Argo Rollouts: checks of a rollout",
    "failure_limit": "Argo Rollouts: more failed checks than this roll back",
    "cloudwatch_checks": "CloudWatch: checks of a rollout",
    "breaching_points": "CloudWatch: failed checks among the last evaluated_points that roll back",
    "evaluated_points": "CloudWatch: last checks in which failed ones are counted",
    "keptn_interval": "Keptn: evaluations from one check to the next",
    "keptn_relative": "Keptn: a check fails when p95 is above this many times the average of the last passing ones",
    "keptn_max_p95": "Keptn: a check fails when p95 is at or above this, in seconds",
    "keptn_passing": "Keptn: last passing evaluations the average is taken from",
}
PARAMETERS = {name: Parameter(value, MEANINGS[name], 0 if name == "failure_limit" else None)
              for name, value in rollout.PARAMETERS.items()}
DEFAULTS = defaults(PARAMETERS)
QUERY_COLORS = {"p99_canary": "orange", "p99_stable": "blue", "success_rate_canary": "green", "p95_canary": "purple"}


def derive(rows, queries, policy=bounds.PLAIN, widen=None, rules=RULES, tolerance=rollout.TOLERANCE):
    return rollout.derive(rows, rules, policy, widen, tolerance)


def stage2(derived, errors, rules=RULES):
    ranked = {r["labels"]["query"] for r in errors}
    relative = [r for r in derived if r["kind"] == "low_level" and r["metric"] == "relative_error"
                and r["labels"]["query"] not in ranked]
    return rollout.rollout_errors(derived, errors + relative, rules)


DASHBOARD = {"uid": "canary-release", "title": "4 · Canary release", "figure": "uc4-canary-release.svg",
             "data": {"summary": "Requests to two versions of one service, the stable release and the canary; each "
                                 "sample is one request.",
                      "columns": {"version": "Which version served the request: stable or canary",
                                  "request_latency": "Latency of the request, in seconds",
                                  "requests": "HTTP status code of the request (200 or 500)"}},
             "parts": ("overview", "runs", "rollout")}


def case(p):
    changed = rollout.rule_set(p)
    return {
        "spec": "uc4_canary.json",
        "use_case": "canary_release",
        "arms": ["raw-eps0.01", "noraw-eps0.05", "noraw-eps0.01", "noraw-eps0.005", "noraw-eps0.001"],
        "signal": lambda query: "rollout",
        "signals": lambda query: [name for name, rule in changed.items() if query in rule["queries"]],
        "derive": partial(derive, rules=changed, tolerance=p["tolerance"]),
        "dashboard": "rollout",
        "needs_every_query": True,
        "split": {},
        "stage2": partial(stage2, rules=changed),
        "parameters": p,
    }


CASE = case(DEFAULTS)
