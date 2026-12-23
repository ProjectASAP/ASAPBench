#!/usr/bin/env python3

from functools import partial

import bounds
import decision
import rules
from bounds import any_of, gt, lt
from named_parameters import Parameter, defaults
from rule_text import amount, number, percent
from rules import above, at_least, below, both, for_consecutive

ID = "2"

PARAMETERS = {
    "cpu_request": Parameter(0.6, "Vertical Pod Autoscaler and Grafana Labs: CPU request of a container, in cores"),
    "memory_request": Parameter(1.6e9, "Vertical Pod Autoscaler: memory request of a container, in bytes"),
    "ec2_scale_out_cpu": Parameter(0.6, "EC2 Auto Scaling: p95 CPU at or above this adds capacity, in cores"),
    "ec2_scale_in_cpu": Parameter(0.4, "EC2 Auto Scaling: p95 CPU below this removes capacity, in cores"),
    "ec2_periods": Parameter(3, "EC2 Auto Scaling: periods in a row the condition must hold"),
    "vpa_margin": Parameter(1.15, "Vertical Pod Autoscaler: factor on the recommended resources", 1),
    "smaller_cpu": Parameter(0.5, "Azure Advisor: CPU of the smaller size, in cores"),
    "smaller_memory": Parameter(1e9, "Azure Advisor: memory of the smaller size, in bytes"),
    "advisor_cpu": Parameter(0.4, "Azure Advisor: highest p95 CPU, as a share of the smaller size"),
    "advisor_memory": Parameter(0.6, "Azure Advisor: highest p99 memory, as a share of the smaller size"),
    "cpu_up": Parameter(0.8, "scaling decision: p95 CPU above this scales up, in cores"),
    "memory_up": Parameter(1.5e9, "scaling decision: p95 memory above this scales up, in bytes"),
    "cpu_down": Parameter(0.4, "scaling decision: scales down with p95 CPU below this, in cores, and memory below "
                               "memory_down"),
    "memory_down": Parameter(0.75e9, "scaling decision: scales down with p95 memory below this, in bytes, and CPU "
                                     "below cpu_down"),
    "match_window": Parameter(decision.MATCH_WINDOW, "scoring: evaluations by which an approximate scaling action "
                                                     "may be early or late and still match the exact one", 0),
}
DEFAULTS = defaults(PARAMETERS)


def container(labels):
    return labels["container"]


def ec2_scale_out(v, p=DEFAULTS):
    return at_least(v["p95_cpu"], p["ec2_scale_out_cpu"])


def ec2_scale_in(v, p=DEFAULTS):
    return below(v["p95_cpu"], p["ec2_scale_in_cpu"])


def vpa(v, p=DEFAULTS):
    cpu, memory = p["cpu_request"] / p["vpa_margin"], p["memory_request"] / p["vpa_margin"]
    return [any_of(gt(p50, cpu), lt(p95, cpu), gt(peak, memory))
            for p50, p95, peak in zip(v["p50_cpu_1h"], v["p95_cpu_1h"], v["max_memory_1h"])]


def grafana_labs(v, p=DEFAULTS):
    return above(v["p95_cpu_1h"], p["cpu_request"])


def azure_advisor(v, p=DEFAULTS):
    return both(below(v["p95_cpu_1h"], p["advisor_cpu"] * p["smaller_cpu"]),
                below(v["p99_memory_1h"], p["advisor_memory"] * p["smaller_memory"]))


def rule_set(p=DEFAULTS):
    cpu = number(p["cpu_request"])
    margin = number(p["vpa_margin"])
    periods = amount(p["ec2_periods"], "period")
    default_size = all(p[name] == DEFAULTS[name] for name in ("smaller_cpu", "smaller_memory"))
    return {
        "ec2_scale_out": {
            "queries": ("p95_cpu",), "condition": partial(ec2_scale_out, p=p), "entity": container,
            "hold": for_consecutive(p["ec2_periods"]),
            "description": f"p95 CPU over 5 minutes at or above {percent(p['ec2_scale_out_cpu'])} of one core for "
                           f"{periods} in a row: the step "
                           f"alarm that adds capacity (AWS EC2 Auto Scaling; {periods} ours)"},
        "ec2_scale_in": {
            "queries": ("p95_cpu",), "condition": partial(ec2_scale_in, p=p), "entity": container,
            "hold": for_consecutive(p["ec2_periods"]),
            "description": f"p95 CPU over 5 minutes below {percent(p['ec2_scale_in_cpu'])} of one core for {periods} "
                           "in a row: the step alarm "
                           f"that removes capacity (AWS EC2 Auto Scaling; {periods} ours)"},
        "vpa": {
            "queries": ("p50_cpu_1h", "p95_cpu_1h", "max_memory_1h"), "condition": partial(vpa, p=p),
            "entity": container,
            "description": f"The CPU request of {cpu} cores falls outside [p50, p95] × {margin} of the last hour, or "
                           f"the memory peak × {margin} exceeds the {number(p['memory_request'] / 1e9)} GB request: "
                           "the updater resizes the pod "
                           "(Kubernetes Vertical Pod Autoscaler; 1 hour instead of 8 days; requests ours)"},
        "grafana_labs": {
            "queries": ("p95_cpu_1h",), "condition": partial(grafana_labs, p=p), "entity": container,
            "description": f"p95 CPU of the last hour above the {cpu}-core request: under-provisioned "
                           "(Grafana Labs; 1 hour instead of 7 days; request ours)"},
        "azure_advisor": {
            "queries": ("p95_cpu_1h", "p99_memory_1h"), "condition": partial(azure_advisor, p=p),
            "entity": container,
            "description": f"On {'half the size' if default_size else 'the smaller size'} "
                           f"({number(p['smaller_cpu'])} cores, {number(p['smaller_memory'] / 1e9)} GB), p95 CPU of "
                           f"the last hour stays at most {percent(p['advisor_cpu'])} and p99 "
                           f"memory at most {percent(p['advisor_memory'])}: recommend the smaller size (Azure "
                           "Advisor, user-facing; 1 hour instead of 7 days; sizes ours)"},
    }


RULES = rule_set()
DECISION = {"signal": "scale_decision", "cpu": "p95_cpu", "memory": "p95_memory", "entity": "container"}


def derive(rows, queries, policy=bounds.PLAIN, widen=None, p=DEFAULTS, rule_set=RULES):
    out = decision.derive(rows, DECISION["signal"], DECISION["cpu"], DECISION["memory"], DECISION["entity"], p,
                          policy, widen, p["match_window"])
    return out + rules.derive(rows, rule_set, policy, widen)


DASHBOARD = {"uid": "autoscaling", "title": "2 · Autoscaling", "figure": "uc2-resource-scaling.svg",
             "entity": "container",
             "data": {"summary": "CPU and memory use of each container; one series per container.",
                      "columns": {"container": "Container name, in four groups: steady (no change), surge (CPU "
                                               "rises), leak (memory grows), idle (low CPU that later rises)",
                                  "dimension": "Always used: the queries read used CPU and memory",
                                  "container_cpu": "CPU used, in cores",
                                  "container_memory": "Memory used, in bytes"}},
             "parts": ("overview", "runs", "decision", "rules", "rule_error", "cost"),
             "rule_error": {"metrics": ("relative_error", "rank_error"), "file_var": "entity_in_run"}}


def case(p):
    changed = rule_set(p)
    return {
        "spec": "uc2_autoscaling.json",
        "use_case": "k8s_autoscaling",
        "arms": ["raw-eps0.01", "noraw-eps0.1", "noraw-eps0.05", "noraw-eps0.01", "noraw-eps0.005"],
        "planeval_flags": ["--executor-max-bytes", str(2 << 30)],
        "signal": lambda query: "scale_decision",
        "signals": lambda query: (["scale_decision"] if query in ("p95_cpu", "p95_memory") else [])
        + rules.rule_signals(changed)(query),
        "rules": changed,
        "scenario_entity": container,
        "derive": partial(derive, p=p, rule_set=changed),
        "dashboard": "decision",
        "needs_every_query": True,
        "split": {"query_result": "container", "low_level": "container", "app_state": ("container", "entity")},
        "parameters": p,
    }


CASE = case(DEFAULTS)
