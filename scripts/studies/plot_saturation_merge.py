"""Accuracy after merging: error vs N, one line per shard count m, per sketch and distribution.

Usage: plot_saturation_merge.py saturation_merge_curve.csv OUT_DIR  (needs matplotlib)
Writes merge_error_vs_N__<sketch>__<config>.png per sketch config and merge_ratio_at_nmax.png.
"""
import argparse
import csv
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
    "seeds_description": Parameter("3 for Zipf, 10 for Pareto", "seeds behind each mean, for the "
                                   "title; the script does not read it from the CSV"),
}
SETTINGS = named_parameters.settings(EXPERIMENT_PARAMETERS)
ORIGIN = "These defaults are this script's own values."

parser = argparse.ArgumentParser(description=__doc__,
                                 formatter_class=argparse.RawDescriptionHelpFormatter)
parser.add_argument("merge_curve_csv")
parser.add_argument("out_dir")
named_parameters.add_experiment_argument(parser, EXPERIMENT_PARAMETERS, ORIGIN)
args = parser.parse_args()
named_parameters.use(SETTINGS, EXPERIMENT_PARAMETERS, args.parameter)
rows = list(csv.DictReader(open(args.merge_curve_csv)))
out = args.out_dir
os.makedirs(out, exist_ok=True)
INK, INK2, MUTED, SURF = "#0b0b0b", "#52514e", "#898781", "#fcfcfb"
SHARD_COLORS = {"1": "#2a78d6", "4": "#eb6834", "16": "#1baf7a", "64": "#eda100"}
plt.rcParams.update({
    "font.size": 9, "axes.edgecolor": MUTED, "axes.labelcolor": INK2,
    "xtick.color": MUTED, "ytick.color": MUTED, "axes.titlecolor": INK,
    "axes.spines.top": False, "axes.spines.right": False,
    "axes.grid": True, "grid.color": "#e8e7e3", "grid.linewidth": 0.6,
    "figure.facecolor": SURF, "axes.facecolor": SURF, "legend.frameon": False,
})
METRIC = {"count-min-sketch-fastpath-vector2d": "are_top100", "count-sketch-fastpath-vector2d": "are_top100",
          "count-min-sketch-heap-topk-fastpath-vector2d": "precision@k (higher is better)",
          "hyperloglog": "relative error", "kll-percall": "mean rank error", "ddsketch": "mean rank error"}
KLAB = {"1000": "1K", "100000": "100K", "10000000": "10M"}

curves = {}
for r in rows:
    key = (current(r["sketch"]), r["config"], r["dist"], r["param"], r["cardinality"])
    curves.setdefault(key, {}).setdefault(r["shards"], []).append(
        (int(r["n"]), float(r["seed_mean_error"]), float(r["seed_se"])))
SHARDS = sorted({int(r["shards"]) for r in rows})
if 1 not in SHARDS:
    sys.exit(f"{args.merge_curve_csv} has no m=1 rows, the single-sketch baseline every ratio needs")
MERGED = [m for m in SHARDS if m != 1]
# ponytail: shard counts beyond the four fixed colours cycle tab10, which repeats past 10 more.
extra = plt.get_cmap("tab10").colors
for i, m in enumerate(m for m in MERGED if str(m) not in SHARD_COLORS):
    SHARD_COLORS[str(m)] = extra[i % len(extra)]

ratio = {}
for sk, cfg in dict.fromkeys((k[0], k[1]) for k in curves):
    keys = sorted((k for k in curves if k[0] == sk and k[1] == cfg),
                  key=lambda k: (float(k[3]), float(k[4] or 0)))
    params = sorted({k[3] for k in keys}, key=float)
    ks = sorted({k[4] for k in keys}, key=lambda v: float(v or 0))
    fig, axes = plt.subplots(len(ks), len(params), figsize=(3.4 * len(params) + 0.5, 2.6 * len(ks) + 1.1),
                             squeeze=False, sharex=True, constrained_layout=True)
    for key in keys:
        ax = axes[ks.index(key[4]), params.index(key[3])]
        base = None
        for m in sorted(curves[key], key=int):
            pts = sorted(curves[key][m])
            ns = [p[0] for p in pts]
            ys = [p[1] for p in pts]
            ses = [p[2] for p in pts]
            ax.fill_between(ns, [y - 2 * s for y, s in zip(ys, ses)], [y + 2 * s for y, s in zip(ys, ses)],
                            color=SHARD_COLORS[m], alpha=0.12, lw=0)
            ax.plot(ns, ys, color=SHARD_COLORS[m], lw=2 if m != "1" else 2.6, label=f"m={m}")
            if m == "1":
                base = ys[-1]
            elif base:
                ratio.setdefault(f"{sk.replace('-fastpath-vector2d', '')}\n{cfg}", []).append(
                    (key, int(m), ys[-1] / base))
        ax.set_xscale("log")
        if all(y > 0 for m in curves[key] for _, y, _ in curves[key][m]) and "topk" not in sk:
            ax.set_yscale("log")
        head = f"α={key[3]}" if key[2] == "pareto" else f"θ={key[3]}, K={KLAB.get(key[4], key[4])}"
        ax.set_title(head, loc="left", fontsize=9)
        ax.set_xlabel("items inserted N")
    axes[0, 0].legend(fontsize=8, labelcolor=INK2)
    for a in axes[:, 0]:
        a.set_ylabel(METRIC.get(sk, "error"))
    fig.suptitle(f"{sk} ({keys[0][1]})\nerror after merging m contiguous shards vs one sketch (m=1); "
                 f"mean over seeds ({SETTINGS.seeds_description}), band = ±2 SE", x=0.01, ha="left", color=INK, fontsize=11)
    fig.savefig(os.path.join(out, f"merge_error_vs_N__{sk}__{cfg.replace(' ', '_')}.png"), dpi=110)
    plt.close(fig)

# Summary: merged / single error at the largest N, per sketch and shard count.
fig, ax = plt.subplots(figsize=(max(9, 1.1 * len(ratio)), 4.6), constrained_layout=True)
sks = list(ratio)
width = 0.66 / len(MERGED)
for j, m in enumerate(MERGED):
    for i, sk in enumerate(sks):
        vals = [v for (_, mm, v) in ratio[sk] if mm == m]
        xs = [i + (j - (len(MERGED) - 1) / 2) * width] * len(vals)
        ax.plot(xs, vals, "o", ms=6, color=SHARD_COLORS[str(m)], mec=SURF, mew=1.5,
                label=f"m={m}" if i == 0 else None)
ax.axhline(1.0, color=MUTED, lw=1, ls=":")
ax.set_xticks(range(len(sks)))
ax.set_xticklabels(sks, fontsize=7)
ax.set_ylabel("merged / single at N = max\n(precision for top-k: < 1 is worse)")
ax.set_title("Each dot is one distribution; 1.0 = merging is exact", loc="left", fontsize=10)
ax.legend(fontsize=8, labelcolor=INK2)
fig.savefig(os.path.join(out, "merge_ratio_at_nmax.png"), dpi=110)
named_parameters.write_used(os.path.join(out, "plot_saturation_merge.parameters.json"), __file__, vars(SETTINGS))
print(out)
