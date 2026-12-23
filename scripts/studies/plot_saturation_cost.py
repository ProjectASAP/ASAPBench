"""CPU per operation and memory vs distribution parameter, from serial cost JSONL.

Usage: plot_saturation_cost.py out.png cost.jsonl [override.jsonl ...]
Later files override earlier records for the same (sketch, distribution).
"""
import argparse
import itertools
import json
import os
import sys

import matplotlib
matplotlib.use("Agg")
import matplotlib.pyplot as plt  # noqa: E402

sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
import named_parameters  # noqa: E402
from named_parameters import Parameter  # noqa: E402
from sketch_names import current  # noqa: E402

EXPERIMENT_PARAMETERS = {
    "frequency_config": Parameter("rows=3 cols=1024", "configuration shown of Count-Min, CountSketch "
                                                      "and Count-Min with a heap"),
    "hyperloglog_config": Parameter("lg_k=12", "configuration shown of HyperLogLog"),
    "kll_config": Parameter("k=200", "configuration shown of KLL"),
    "ddsketch_config": Parameter("alpha=0.01", "configuration shown of DDSketch"),
    "distinct_keys": Parameter((1000, 100000, 10000000), "distinct keys, one line each"),
    "run_description": Parameter("N = 10⁷ (3 runs + 1 warmup, 16 merge shards, seed 1)",
                                 "how the costs were measured, for the title; the script does not "
                                 "read it from the records"),
}
SETTINGS = named_parameters.settings(EXPERIMENT_PARAMETERS)
ORIGIN = "These defaults are the configurations the figures of docs/saturation_study.md show."

parser = argparse.ArgumentParser(description=__doc__,
                                 formatter_class=argparse.RawDescriptionHelpFormatter)
parser.add_argument("out")
parser.add_argument("cost_jsonl", nargs="+")
named_parameters.add_experiment_argument(parser, EXPERIMENT_PARAMETERS, ORIGIN)
args = parser.parse_args()
named_parameters.use(SETTINGS, EXPERIMENT_PARAMETERS, args.parameter)

INK, INK2, MUTED, SURF = "#0b0b0b", "#52514e", "#898781", "#fcfcfb"
CAT = dict(zip(SETTINGS.distinct_keys, itertools.cycle(("#2a78d6", "#eb6834", "#1baf7a"))))
KLAB = {1000: "K=1K", 100000: "K=100K", 10000000: "K=10M"}
SKETCHES = [
    ("count-min-sketch-fastpath-vector2d", f"CMS ({SETTINGS.frequency_config})"),
    ("count-sketch-fastpath-vector2d", f"CountSketch ({SETTINGS.frequency_config})"),
    ("count-min-sketch-heap-topk-fastpath-vector2d", f"CMS-heap top-k ({SETTINGS.frequency_config})"),
    ("hyperloglog", f"HLL ({SETTINGS.hyperloglog_config})"),
    ("kll-percall", f"KLL ({SETTINGS.kll_config})"),
    ("ddsketch", f"DDSketch ({SETTINGS.ddsketch_config})"),
]
# The config each column shows; the JSONL may hold the whole config grid.
def config_params(config):
    return {name: json.loads(value) for name, value in (part.split("=") for part in config.split())}


PARAMS = {
    "count-min-sketch-fastpath-vector2d": config_params(SETTINGS.frequency_config),
    "count-sketch-fastpath-vector2d": config_params(SETTINGS.frequency_config),
    "count-min-sketch-heap-topk-fastpath-vector2d": config_params(SETTINGS.frequency_config),
    "hyperloglog": config_params(SETTINGS.hyperloglog_config),
    "kll-percall": config_params(SETTINGS.kll_config),
    "ddsketch": config_params(SETTINGS.ddsketch_config),
}
plt.rcParams.update({
    "font.size": 9, "axes.edgecolor": MUTED, "axes.labelcolor": INK2,
    "xtick.color": MUTED, "ytick.color": MUTED, "axes.titlecolor": INK,
    "axes.spines.top": False, "axes.spines.right": False,
    "axes.grid": True, "grid.color": "#e8e7e3", "grid.linewidth": 0.6,
    "figure.facecolor": SURF, "axes.facecolor": SURF, "legend.frameon": False,
})


def per_op(rec, op, rate_key):
    """CPU seconds per operation: phase CPU / (ops per second * phase wall seconds)."""
    cpu, wall, rate = rec.get(f"{op}_cpu_time_ms"), rec.get(f"{op}_wall_time_ms"), rec.get(rate_key)
    if not (cpu and wall and rate):
        return None
    ops = rate["mean"] * wall["mean"] / 1000.0
    return (cpu["user_ms"]["mean"] + cpu["sys_ms"]["mean"]) / 1000.0 / ops


recs = {}
for path in args.cost_jsonl:
    for line in open(path):
        r = json.loads(line)
        r["sketch"] = current(r["sketch"])
        if r["sketch_config"]["params"] != PARAMS.get(r["sketch"]):
            continue
        d = r["workload"]["synthetic"]["description"]["column_spec"][0]["distribution"]
        if d["kind"] == "zipf":
            key = (r["sketch"], d["skewness"], d["population_size"])
        else:
            key = (r["sketch"], d.get("alpha"), None)
        recs[key] = r

ROWS = [
    ("insert", "insert_throughput_items_per_sec", 1e9, "insert CPU (ns / item)"),
    ("merge", "merge_folds_per_sec", 1e6, "merge CPU (µs / fold)"),
    ("query", "query_throughput_items_per_sec", 1e6, "query CPU (µs / query)"),
    ("memory", None, 1.0, "memory_bytes (sketch's own formula)"),
]
fig, axes = plt.subplots(4, 6, figsize=(24, 13), constrained_layout=True)
for col, (sk, title) in enumerate(SKETCHES):
    pts = {k: r for k, r in recs.items() if k[0] == sk}
    pareto = all(k[2] is None for k in pts)
    groups = {None: sorted(pts)} if pareto else {
        K: sorted(k for k in pts if k[2] == K) for K in CAT}
    for row, (op, rate, scale, ylab) in enumerate(ROWS):
        ax = axes[row, col]
        for K, keys in groups.items():
            xs, ys = [], []
            for k in keys:
                r = pts[k]
                v = r.get("memory_bytes") if op == "memory" else per_op(r, op, rate)
                if v is not None:
                    xs.append(k[1])
                    ys.append(v * scale)
            ax.plot(xs, ys, "-o", color=CAT.get(K, "#2a78d6"), lw=2, ms=7, mec=SURF, mew=2,
                    label=KLAB.get(K, "Pareto" if K is None else f"K={K}"))
        ax.set_ylim(bottom=0)
        ax.set_xlabel("Pareto α" if pareto else "Zipf θ")
        if row == 0:
            ax.set_title(title, loc="left", fontsize=11)
            if not pareto:
                ax.legend(fontsize=8, labelcolor=INK2)
        if col == 0:
            ax.set_ylabel(ylab)
fig.suptitle(f"Serial cost at {SETTINGS.run_description}. "
             "Per-op CPU = phase user+sys CPU / operations in the phase.",
             x=0.01, ha="left", color=INK, fontsize=12)
fig.savefig(args.out, dpi=110)
named_parameters.write_used(args.out + ".parameters.json", __file__, vars(SETTINGS))
print(args.out)
