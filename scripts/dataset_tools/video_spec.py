#!/usr/bin/env python3

import argparse
import itertools
import json
import os
import sys

sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
import named_parameters  # noqa: E402
from named_parameters import Parameter  # noqa: E402

REPO = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
OUT = os.path.join(REPO, "usecase-study", "workloads", "uc3_video.json")

START_MS = 1767225600000
MINUTE = 60000
EXPERIMENT_PARAMETERS = {
    "sessions_per_minute": Parameter(6000, "sessions that report each minute"),
    "cities": Parameter(6, "cities; an incident is in the second", 2),
    "city_skew": Parameter(0.9, "Zipf skew of the sessions over the cities"),
    "isps": Parameter(3, "internet service providers; an incident is in the third", 3),
    "isp_skew": Parameter(0.8, "Zipf skew of the sessions over the providers"),
    "cdns": Parameter(2, "content delivery networks; an incident is in the second", 2),
    "cdn_skew": Parameter(0.7, "Zipf skew of the sessions over the networks"),
    "device_skew": Parameter(0.7, "Zipf skew of the sessions over mobile and tv"),
    "bitrate_levels": Parameter(10, "bitrate levels"),
    "bitrate_skew": Parameter(1.0, "Zipf skew of the bitrate levels"),
    "buffering_mean": Parameter(0.3, "mean of the buffering time, seconds"),
    "buffering_standard_deviation": Parameter(0.6, "its standard deviation, seconds"),
    "play_time_lowest": Parameter(55, "lowest play time in a minute, seconds", 0),
    "play_time_highest": Parameter(60, "highest play time in a minute, seconds"),
    "startup_pareto_shape": Parameter(3.0, "Pareto shape of the startup time"),
    "startup_pareto_scale": Parameter(1.0, "its scale (smallest value), seconds"),
    "devices_per_session": Parameter(3, "device identifiers of a group, as a multiple of its "
                                        "sessions per minute"),
    "seed": Parameter(31, "seed of the workload; the groups' distributions have their own", 0),
}

INCIDENTS = (
    {"name": "buffering", "match": {"city": "city-0", "cdn": "cdn-1"}, "metric": "buffering",
     "start_minute": 40, "end_minute": 55, "ramp_minutes": 2,
     "change": {"mix": {"share": 0.4, "distribution": {"kind": "uniform", "lower_bound": 5, "upper_bound": 20,
                                                       "seed": 301}}}},
    {"name": "bitrate", "match": {"city": "city-1", "isp": "isp-2"}, "metric": "bitrate",
     "start_minute": 70, "end_minute": 85, "ramp_minutes": 2,
     "change": {"mix": {"share": 0.5, "distribution": {"kind": "uniform", "lower_bound": 8, "upper_bound": 11,
                                                       "seed": 302}}}},
    {"name": "startup", "match": {"cdn": "cdn-0", "device": "tv"}, "metric": "startup_time",
     "start_minute": 95, "end_minute": 110, "ramp_minutes": 2, "change": {"scale": {"factor": 2.0}}},
)


MEANINGS = {"start_minute": "minute it starts", "end_minute": "minute it ends",
            "ramp_minutes": "minutes it takes to grow to full size and to go away again",
            "share": "share of the sessions affected",
            "lower_bound": "lowest value of an affected session", "upper_bound": "highest value",
            "factor": "times the value is multiplied"}


def incident_numbers():
    for incident in INCIDENTS:
        change = incident["change"]
        mix = change.get("mix", {})
        for part in (incident, mix, mix.get("distribution", {}), change.get("scale", {})):
            for key in part.keys() & MEANINGS.keys():
                yield f"{incident['name']}_incident_{key}", part, key


EXPERIMENT_PARAMETERS.update(sorted(
    (name, Parameter(part[key], f"{name.split('_')[0]} incident: {MEANINGS[key]}", 0))
    for name, part, key in incident_numbers()))
SETTINGS = named_parameters.settings(EXPERIMENT_PARAMETERS)
ORIGIN = "These defaults are the synthetic workload of docs/phase2-use-cases/video-experience.md."


def use_parameters(changed):
    named_parameters.use(SETTINGS, EXPERIMENT_PARAMETERS, changed)
    for name, part, key in incident_numbers():
        part[key] = getattr(SETTINGS, name)


def dimensions():
    return {
        "city": ([f"city-{i}" for i in range(SETTINGS.cities)], SETTINGS.city_skew),
        "isp": ([f"isp-{i}" for i in range(SETTINGS.isps)], SETTINGS.isp_skew),
        "cdn": ([f"cdn-{i}" for i in range(SETTINGS.cdns)], SETTINGS.cdn_skew),
        "device": (["mobile", "tv"], SETTINGS.device_skew),
    }


def zipf_weights(n, skew):
    raw = [1 / (k + 1) ** skew for k in range(n)]
    return [w / sum(raw) for w in raw]


def subpopulations():
    groups = dimensions()
    names = list(groups)
    weights = {d: dict(zip(values, zipf_weights(len(values), skew))) for d, (values, skew) in groups.items()}
    for combo in itertools.product(*(groups[d][0] for d in names)):
        labels = dict(zip(names, combo))
        share = 1.0
        for d in names:
            share *= weights[d][labels[d]]
        yield labels, max(1, round(SETTINGS.sessions_per_minute * share))


def baselines(sessions, seed):
    return {
        "bitrate": {"kind": "zipf", "skewness": SETTINGS.bitrate_skew,
                    "population_size": SETTINGS.bitrate_levels, "seed": seed},
        "buffering": {"kind": "normal", "mean": SETTINGS.buffering_mean,
                      "standard_deviation": SETTINGS.buffering_standard_deviation, "seed": seed + 1},
        "play_time": {"kind": "uniform", "lower_bound": SETTINGS.play_time_lowest,
                      "upper_bound": SETTINGS.play_time_highest, "seed": seed + 2},
        "startup_time": {"kind": "pareto", "alpha": SETTINGS.startup_pareto_shape,
                         "scale": SETTINGS.startup_pareto_scale, "seed": seed + 3},
        "device_id": {"kind": "uniform", "lower_bound": 0, "upper_bound": SETTINGS.devices_per_session * sessions, "seed": seed + 4},
    }


METRICS = {"bitrate": {"floor": True}, "buffering": {"non_negative": True}, "play_time": {},
           "startup_time": {"non_negative": True}, "device_id": {"floor": True}}


def phases_of(labels, metric):
    out = []
    for incident in INCIDENTS:
        if incident["metric"] != metric or any(labels[k] != v for k, v in incident["match"].items()):
            continue
        out.append({"start_offset_ms": incident["start_minute"] * MINUTE,
                    "end_offset_ms": incident["end_minute"] * MINUTE,
                    "ramp_ms": incident["ramp_minutes"] * MINUTE, "change": incident["change"]})
    return out


def queries():
    every = {"window_ms": MINUTE, "evaluation_interval_ms": MINUTE}
    five = {"window_ms": 5 * MINUTE, "evaluation_interval_ms": MINUTE}

    def promql(text):
        return {"texts": [{"language": "PromQl", "text": text}]}

    return [
        {"id": "entropy_bitrate", **promql("entropy_over_time(bitrate[1m])"), **every, "unit": "bits",
         "truth": {"statistic": "entropy", "metric": "bitrate"}},
        {"id": "buffering_l1", **promql("sum_over_time(buffering[1m])"), **every, "unit": "s"},
        {"id": "sessions", **promql("count_over_time(bitrate[1m])"), **every, "unit": "sessions"},
        {"id": "distinct_devices", **promql("distinct_over_time(device_id[1m])"), **every, "unit": "devices",
         "truth": {"statistic": "distinct", "metric": "device_id"}},
        {"id": "startup_p95", **promql("quantile_over_time(0.95, startup_time[5m])"), **five, "unit": "s",
         "accuracy_metric": "rank", "truth": {"statistic": {"quantile": 0.95}, "metric": "startup_time"}},
        {"id": "rebuffer_ratio",
         **promql("sum_over_time(buffering[5m]) / (sum_over_time(play_time[5m]) + sum_over_time(buffering[5m]))"),
         **five, "unit": "ratio"},
    ]


def workload_name(path):
    return os.path.splitext(os.path.basename(path))[0]


def spec(duration_minutes, workload=workload_name(OUT)):
    groups = list(subpopulations())
    sessions = sum(MINUTE // max(1, MINUTE // n) for _, n in groups)
    mean_interval = round(len(groups) * MINUTE / sessions)
    metrics = []
    for n, (name, flags) in enumerate(METRICS.items()):
        series = []
        for i, (labels, sessions) in enumerate(groups):
            group = {"sample_interval_ms": max(1, MINUTE // sessions), "labels": labels,
                     "baseline": baselines(sessions, 1000 + 10 * i)[name]}
            phases = phases_of(labels, name)
            if phases:
                group["phases"] = phases
            series.append(group)
        metrics.append({"name": name, "sample_interval_ms": mean_interval, **flags, "series": series})
    return {"name": workload, "start_ms": START_MS, "duration_ms": duration_minutes * MINUTE,
            "seed": SETTINGS.seed, "metrics": metrics, "queries": queries()}


def main(argv=None):
    parser = argparse.ArgumentParser(description="Write the video experience workload: one series per "
                                                 "subpopulation of city, ISP, CDN and device")
    parser.add_argument("--out", default=OUT, help="the workload file; " + named_parameters.WORKLOAD_HELP)
    parser.add_argument("--minutes", type=int, default=120)
    named_parameters.add_experiment_argument(parser, EXPERIMENT_PARAMETERS, ORIGIN)
    parser.formatter_class = named_parameters.HelpFormatter
    args = parser.parse_args(argv)
    use_parameters(args.parameter)
    with open(args.out, "w") as f:
        json.dump(spec(args.minutes, workload_name(args.out)), f, indent=1)
        f.write("\n")
    named_parameters.write_used(named_parameters.path_beside_workload(args.out), __file__,
                                {"minutes": args.minutes, **vars(SETTINGS)})


if __name__ == "__main__":
    main()
