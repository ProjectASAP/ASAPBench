#!/usr/bin/env python3

import bounds
import rollout

ID = "4"
RULES = rollout.RULES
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

CASE = {
    "spec": "uc4_canary.json",
    "use_case": "canary_release",
    "arms": ["raw-eps0.01", "noraw-eps0.05", "noraw-eps0.01", "noraw-eps0.005", "noraw-eps0.001"],
    "signal": lambda query: "rollout",
    "signals": lambda query: [name for name, rule in RULES.items() if query in rule["queries"]],
    "derive": derive,
    "dashboard": "rollout",
    "needs_every_query": True,
    "split": {},
    "stage2": stage2,
}
