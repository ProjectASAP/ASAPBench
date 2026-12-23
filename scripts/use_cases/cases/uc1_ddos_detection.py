#!/usr/bin/env python3

from functools import partial

import bounds
import rules
import threshold_alert
from named_parameters import Parameter, defaults
from rules import above, above_band, above_mean_times, cusum_above, either, for_consecutive, latch, x_of_last_y
from rule_text import amount, number, ordinal, percent

ID = "1"

EVALUATION_SECONDS = 5
PARAMETERS = {
    "entropy_10s": Parameter(8.5, "PromSketch: source IP entropy over 10 s above this, in bits"),
    "distinct_10s": Parameter(3000.0, "PromSketch: distinct source IPs over 10 s above this"),
    "distinct_5s": Parameter(1700.0, "PromSketch: distinct source IPs over 5 s above this"),
    "for_seconds": Parameter(15, "PromSketch and Red Hat: the condition must hold this long, in seconds"),
    "datadog_history": Parameter(60, "Datadog: previous evaluations, 5 s apart, the baseline is taken from"),
    "datadog_standard_deviations": Parameter(3.0, "Datadog: standard deviations above the mean"),
    "kentik_history": Parameter(60, "Kentik: previous evaluations, 5 s apart, the mean is taken from"),
    "kentik_factor": Parameter(2.0, "Kentik: times the mean"),
    "kentik_times": Parameter(3, "Kentik: evaluations over the limit that fire the alert"),
    "kentik_window": Parameter(6, "Kentik: last evaluations in which they are counted"),
    "cusum_training": Parameter(50, "NetFlow Logic: first evaluations the mean and standard deviation come from"),
    "cusum_slack": Parameter(0.5, "NetFlow Logic: slack of the cumulative sum, in standard deviations"),
    "cusum_alarm": Parameter(5.0, "NetFlow Logic: cumulative sum that fires the alarm, in standard deviations"),
    "fastnetmon_packets_per_second": Parameter(20000.0, "FastNetMon: packets per second above this"),
    "fastnetmon_ban_seconds": Parameter(1900, "FastNetMon: length of a ban, in seconds"),
    "red_hat_flows_per_second": Parameter(300.0, "Red Hat: SYN-only flows per second above this"),
}
DEFAULTS = defaults(PARAMETERS)
THRESHOLDS = {query: DEFAULTS[query] for query in ("entropy_10s", "distinct_10s", "distinct_5s")}


def server(labels):
    return labels["vm"]


def any_threshold(v, p=DEFAULTS):
    out = [False] * len(v["entropy_10s"])
    for query in THRESHOLDS:
        out = either(out, above(v[query], p[query]))
    return out


def datadog(v, p=DEFAULTS):
    return above_band(v["distinct_10s"], p["datadog_history"], p["datadog_standard_deviations"])


def kentik(v, p=DEFAULTS):
    return above_mean_times(v["distinct_10s"], p["kentik_history"], p["kentik_factor"])


def netflow_logic(v, p=DEFAULTS):
    return cusum_above(v["entropy_10s"], p["cusum_training"], p["cusum_slack"], p["cusum_alarm"])


def fastnetmon(v, p=DEFAULTS):
    return above(v["packets_5s"], p["fastnetmon_packets_per_second"] * 5)


def red_hat(v, p=DEFAULTS):
    return above(v["distinct_1m"], p["red_hat_flows_per_second"] * 60)


def rule_set(p=DEFAULTS):
    held = p["for_seconds"] // EVALUATION_SECONDS + 1
    return {
        "promsketch_for_15s": {
            "queries": tuple(THRESHOLDS), "condition": partial(any_threshold, p=p), "entity": server,
            "hold": for_consecutive(held),
            "description": f"Any of the PromSketch thresholds (entropy_10s > {number(p['entropy_10s'])}, "
                           f"distinct_10s > {number(p['distinct_10s'])}, "
                           f"distinct_5s > {number(p['distinct_5s'])}) holds for {p['for_seconds']} s: firing at the "
                           f"{ordinal(held)} evaluation in a row, as "
                           f"Prometheus does with for: {p['for_seconds']}s at a 5 s interval (Red Hat)"},
        "datadog": {
            "queries": ("distinct_10s",), "condition": partial(datadog, p=p), "entity": server,
            "description": f"Distinct source IPs over 10 s above the mean plus "
                           f"{number(p['datadog_standard_deviations'])} standard deviations of the previous "
                           f"{amount(p['datadog_history'] * EVALUATION_SECONDS / 60, 'minute')} (Datadog baseline "
                           "deviation; window and width ours)"},
        "kentik": {
            "queries": ("distinct_10s",), "condition": partial(kentik, p=p), "entity": server,
            "hold": x_of_last_y(p["kentik_times"], p["kentik_window"]),
            "description": f"Distinct source IPs over 10 s above {percent(p['kentik_factor'])} of the mean of the "
                           f"previous {amount(p['kentik_history'] * EVALUATION_SECONDS / 60, 'minute')}, at least "
                           f"{amount(p['kentik_times'], 'time')} in the last {p['kentik_window']} evaluations "
                           "(Kentik; X, Y and baseline window ours)"},
        "netflow_logic": {
            "queries": ("entropy_10s",), "condition": partial(netflow_logic, p=p), "entity": server,
            "description": "One-sided CUSUM on source IP entropy: mean and standard deviation from the first "
                           f"{p['cusum_training']} evaluations, slack {number(p['cusum_slack'])} and alarm at "
                           f"{number(p['cusum_alarm'])} standard deviations (NetFlow Logic patent; "
                           "parameters ours)"},
        "fastnetmon": {
            "queries": ("packets_5s",), "condition": partial(fastnetmon, p=p), "entity": server,
            "hold": latch(p["fastnetmon_ban_seconds"] // EVALUATION_SECONDS, extend=False, while_held=True),
            "description": f"More than {number(p['fastnetmon_packets_per_second'])} packets per second averaged over "
                           f"5 s; ban for {number(p['fastnetmon_ban_seconds'])} s, and until "
                           "the attack ends (FastNetMon defaults with unban_only_if_attack_finished)"},
        "red_hat": {
            "queries": ("distinct_1m",), "condition": partial(red_hat, p=p), "entity": server,
            "hold": for_consecutive(held),
            "description": f"More than {number(p['red_hat_flows_per_second'])} SYN-only flows per second over 1 "
                           f"minute for {p['for_seconds']} s, counting each source "
                           f"address as one flow; firing at the {ordinal(held)} evaluation in a row (Red Hat Network "
                           "Observability; flows as distinct sources ours)"},
    }


RULES = rule_set()


def derive(rows, queries, policy=bounds.PLAIN, widen=None, rule_set=RULES):
    out = threshold_alert.derive(rows, {q["id"]: q["threshold"] for q in queries}, policy, widen)
    usable = rules.planned_rules(rule_set, queries)
    return out + (rules.derive(rows, usable, policy, widen) if usable else [])


DASHBOARD = {"uid": "ddos-detection", "title": "1 · DDoS detection", "figure": "uc1-ddos-detection.svg",
             "entity": "server",
             "data": {"summary": "One stream of SYN packets to one server; each sample is one packet, and its value is "
                                 "the packet's source IP address.",
                      "columns": {"vm": "The server under attack; there is only one, instance1",
                                  "src_ip": "Source IP address of the packet, as an integer"}},
             "parts": ("overview", "runs", "alert", "rules", "rule_error", "cost"),
             "rule_error": {"metrics": ("relative_error",)}}


def case(p):
    changed = rule_set(p)
    return {
        "spec": "uc1_syn_flood.json",
        "use_case": "ddos_syn_flood",
        "arms": ["raw-eps0.05", "noraw-eps0.1", "noraw-eps0.05", "noraw-eps0.01",
                 "noraw-ignore-eps0.1", "noraw-ignore-eps0.05", "noraw-ignore-eps0.01"],
        "planeval_flags": ["--executor-max-bytes", str(2 << 30)],
        "signal": lambda query: query,
        "signals": lambda query: [query] + rules.rule_signals(changed)(query),
        "rules": changed,
        "scenario_entity": server,
        "derive": partial(derive, rule_set=changed),
        "supported_rules": partial(derive, rule_set=changed),
        "dashboard": "threshold-alert",
        "needs_every_query": False,
        "split": {"app_state": "entity"},
        "parameters": p,
    }


CASE = case(DEFAULTS)
