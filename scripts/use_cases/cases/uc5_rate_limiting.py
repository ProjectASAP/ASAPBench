#!/usr/bin/env python3

from functools import partial

import bounds
import rules
import topk_set
from named_parameters import Parameter, defaults
from rule_text import amount, number
from rules import above, latch

ID = "5"

PARAMETERS = {
    "aws_waf_requests": Parameter(2000.0, "AWS WAF: requests of a client over 5 minutes above this"),
    "cloud_armor_requests": Parameter(500.0, "Google Cloud Armor: requests of a client over 1 minute above this"),
    "cloud_armor_ban_minutes": Parameter(10, "Google Cloud Armor: length of a ban, in minutes"),
    "fastly_requests_per_second": Parameter(20.0, "Fastly: requests per second of a client over 1 minute above this"),
    "fastly_penalty_minutes": Parameter(2, "Fastly: time in the penalty box, in minutes"),
}
DEFAULTS = defaults(PARAMETERS)


def client(labels):
    return labels["client_id"]


def aws_waf(v, p=DEFAULTS):
    return above(v["top10_clients"], p["aws_waf_requests"])


def cloud_armor(v, p=DEFAULTS):
    return above(v["top10_clients_1m"], p["cloud_armor_requests"])


def fastly(v, p=DEFAULTS):
    return above(v["top10_clients_1m"], p["fastly_requests_per_second"] * 60)


def rule_set(p=DEFAULTS):
    return {
        "aws_waf": {
            "queries": ("top10_clients",), "condition": partial(aws_waf, p=p), "entity": client,
            "description": f"A client among the top 10 over 5 minutes with more than "
                           f"{number(p['aws_waf_requests'])} requests is limited "
                           "while it stays over (AWS WAF rate-based rule, the AWS blog's limit)"},
        "cloud_armor": {
            "queries": ("top10_clients_1m",), "condition": partial(cloud_armor, p=p), "entity": client,
            "hold": latch(p["cloud_armor_ban_minutes"]),
            "description": f"A client among the top 10 over 1 minute with more than "
                           f"{number(p['cloud_armor_requests'])} requests is banned for the "
                           f"rest of the interval plus {p['cloud_armor_ban_minutes'] * 60} s (Google Cloud Armor "
                           "default policy's 500 per 60 s; ban_duration_sec ours)"},
        "fastly": {
            "queries": ("top10_clients_1m",), "condition": partial(fastly, p=p), "entity": client,
            "hold": latch(p["fastly_penalty_minutes"]),
            "description": f"A client among the top 10 over 1 minute above "
                           f"{number(p['fastly_requests_per_second'])} requests per second goes into the "
                           f"penalty box for at least {amount(p['fastly_penalty_minutes'], 'minute')} (Fastly; the "
                           "rate ours, over 1 minute instead of 10 s)"},
    }


RULES = rule_set()


def derive(rows, queries, policy=bounds.PLAIN, widen=None, rule_set=RULES):
    if policy != bounds.PLAIN:
        raise ValueError("the top clients rule has no use for an error bound")
    out = topk_set.derive(rows, "top_clients", "top10_clients", "client_id")
    return out + rules.derive(rows, rule_set)


def supported_rules(rows, queries, rule_set=RULES):
    out = topk_set.derive(rows, "top_clients", "top10_clients", "client_id") \
        if "top10_clients" in {q["id"] for q in queries} else []
    usable = rules.planned_rules(rule_set, queries)
    return out + (rules.derive(rows, usable) if usable else [])


DASHBOARD = {"uid": "rate-limiting", "title": "5 · Top clients and rate limiting",
             "figure": "uc5-rate-limiting.svg",
             "entity": "client",
             "data": {"summary": "One stream of requests; each sample is one request, and its value is the client ID.",
                      "columns": {"requests": "ID of the client that sent the request"}}, "parts": ("overview", "runs", "topk", "rules", "cost")}


def case(p):
    changed = rule_set(p)
    return {
        "spec": "uc5_top_clients.json",
        "use_case": "top_clients",
        "arms": ["noraw-ignore-eps0.05", "noraw-ignore-eps0.01", "noraw-ignore-eps0.005", "noraw-ignore-eps0.001"],
        "planeval_flags": ["--executor-max-bytes", str(4 << 30)],
        "signal": lambda query: "top_clients",
        "signals": lambda query: (["top_clients"] if query == "top10_clients" else [])
        + rules.rule_signals(changed)(query),
        "rules": changed,
        "derive": partial(derive, rule_set=changed),
        "supported_rules": partial(supported_rules, rule_set=changed),
        "dashboard": "topk",
        "bounds": False,
        "needs_every_query": True,
        "split": {"app_state": ("client_id", "entity")},
        "parameters": p,
    }


CASE = case(DEFAULTS)
