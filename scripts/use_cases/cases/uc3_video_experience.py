#!/usr/bin/env python3

from functools import partial

import bounds
import rules
from named_parameters import Parameter, defaults
from rule_text import amount, number, percent
from rules import (above, above_band, above_decayed_band, at_least, both, either, for_consecutive, latch,
                   outside_band)

ID = "3"

DIMENSIONS = ("city", "isp", "cdn", "device")
PARAMETERS = {
    "history_minutes": Parameter(30, "Hydra: previous minutes the baseline is taken from; Conviva: minutes of "
                                     "answers needed before the baseline is used"),
    "standard_deviations": Parameter(3.0, "Hydra and Conviva: standard deviations from the baseline"),
    "mux_rebuffering": Parameter(0.05, "Mux: rebuffering ratio above this"),
    "mux_start_seconds": Parameter(4.0, "Mux: p95 start time above this, in seconds"),
    "mux_viewers": Parameter(100.0, "Mux: least number of viewers"),
    "conviva_history_minutes": Parameter(360, "Conviva AI Alerts: longest baseline, in minutes"),
    "conviva_plays": Parameter(25.0, "Conviva AI Alerts: least number of plays"),
    "conviva_hold_minutes": Parameter(60, "Conviva AI Alerts: an alert holds this long, in minutes"),
    "patent_decay": Parameter(0.998, "Conviva patent: factor by which the baseline's weights shrink each minute"),
    "patent_minutes": Parameter(5, "Conviva patent: minutes in a row the condition must hold"),
    "patent_devices": Parameter(100.0, "Conviva patent: least number of devices"),
}
DEFAULTS = defaults(PARAMETERS)


def subpopulation(labels):
    return ".".join(labels[d] for d in DIMENSIONS)


def hydra(v, p=DEFAULTS):
    return above_band(v["buffering_l1"], p["history_minutes"], p["standard_deviations"])


def hydra_entropy(v, p=DEFAULTS):
    return outside_band(v["entropy_bitrate"], p["history_minutes"], p["standard_deviations"])


def mux(v, p=DEFAULTS):
    worse = either(above(v["rebuffer_ratio"], p["mux_rebuffering"]), above(v["startup_p95"], p["mux_start_seconds"]))
    return both(worse, at_least(v["sessions"], p["mux_viewers"]))


def conviva_ai(v, p=DEFAULTS):
    return both(above_band(v["startup_p95"], p["conviva_history_minutes"], p["standard_deviations"],
                           p["history_minutes"]),
                at_least(v["sessions"], p["conviva_plays"]))


def conviva_patent(v, p=DEFAULTS):
    return both(above_decayed_band(v["rebuffer_ratio"], p["patent_decay"], p["standard_deviations"],
                                   p["history_minutes"]),
                at_least(v["distinct_devices"], p["patent_devices"]))


def rule_set(p=DEFAULTS):
    deviations = number(p["standard_deviations"])
    return {
        "hydra": {"queries": ("buffering_l1",), "condition": partial(hydra, p=p), "entity": subpopulation,
                  "description": f"Buffering L1 norm above the mean plus {deviations} standard deviations of the "
                                 f"previous {amount(p['history_minutes'], 'minute')} (Hydra)"},
        "hydra_entropy": {"queries": ("entropy_bitrate",), "condition": partial(hydra_entropy, p=p),
                          "entity": subpopulation,
                          "description": f"Bitrate entropy more than {deviations} standard deviations from the mean "
                                         f"of the previous {amount(p['history_minutes'], 'minute')} (Hydra)"},
        "mux": {"queries": ("rebuffer_ratio", "startup_p95", "sessions"), "condition": partial(mux, p=p),
                "entity": subpopulation,
                "description": f"Rebuffering above {percent(p['mux_rebuffering'])} or p95 start time above "
                               f"{number(p['mux_start_seconds'])} s over 5 minutes, with at least "
                               f"{number(p['mux_viewers'])} viewers (Mux)"},
        "conviva_ai": {"queries": ("startup_p95", "sessions"), "condition": partial(conviva_ai, p=p),
                       "entity": subpopulation, "hold": latch(p["conviva_hold_minutes"], extend=False),
                       "description": f"p95 start time above the mean plus {deviations} standard deviations of up to "
                                      f"{amount(p['conviva_history_minutes'] / 60, 'hour')}, "
                                      f"with at least {number(p['conviva_plays'])} plays; the alert then holds for "
                                      f"{amount(p['conviva_hold_minutes'] / 60, 'hour')} (Conviva AI Alerts)"},
        "conviva_patent": {"queries": ("rebuffer_ratio", "distinct_devices"), "condition": partial(conviva_patent, p=p),
                           "entity": subpopulation, "hold": for_consecutive(p["patent_minutes"]),
                           "description": f"Rebuffering above a baseline decaying by {number(p['patent_decay'])} per "
                                          f"minute plus {deviations} standard deviations for "
                                          f"{amount(p['patent_minutes'], 'minute')}, with at least "
                                          f"{number(p['patent_devices'])} devices (Conviva patent)"},
    }


RULES = rule_set()


def derive(rows, queries, policy=bounds.PLAIN, widen=None, rule_set=RULES):
    return rules.derive(rows, rule_set, policy, widen)


def supported_rules(rows, queries, rule_set=RULES):
    usable = rules.planned_rules(rule_set, queries)
    return rules.derive(rows, usable) if usable else []


DASHBOARD = {"uid": "video-experience", "title": "3 · Video experience", "figure": "uc3-video-experience.svg",
             "entity": "subpopulation",
             "data": {"summary": "Video sessions grouped into subpopulations, one per city, ISP, CDN and device; each "
                                 "sample is one session's measurement, and larger subpopulations send samples more "
                                 "often.",
                      "columns": {"city": "City of the viewer", "isp": "Internet service provider of the viewer",
                                  "cdn": "Content delivery network serving the video",
                                  "device": "Device type of the viewer",
                                  "bitrate": "Bitrate level of the session, one of 10 levels",
                                  "buffering": "Rebuffering time of the session, in seconds",
                                  "play_time": "Play time of the session, in seconds",
                                  "startup_time": "Time until the video starts, in seconds",
                                  "device_id": "ID of the viewer's device"}},
             "parts": ("overview", "runs", "rules", "rule_error", "cost"),
             "open_rows": ("Rule ${signal:text}", "Query cost"),
             "rule_error": {"metrics": ("relative_error", "rank_error"), "file_var": "city", "subpopulation": DIMENSIONS}}


def case(p):
    changed = rule_set(p)
    return {
        "spec": "uc3_video.json",
        "use_case": "video_experience",
        "arms": ["noraw-ignore-eps0.1", "noraw-ignore-eps0.05", "noraw-ignore-eps0.01"],
        "planeval_flags": ["--executor-max-bytes", str(1 << 30)],
        "signal": lambda query: "video",
        "signals": rules.rule_signals(changed),
        "rules": changed,
        "scenario_entity": subpopulation,
        "derive": partial(derive, rule_set=changed),
        "supported_rules": partial(supported_rules, rule_set=changed),
        "dashboard": "rules",
        "needs_every_query": True,
        "split": {"query_result": "city", "low_level": "city", "app_state": "entity"},
        "parameters": p,
    }


CASE = case(DEFAULTS)
