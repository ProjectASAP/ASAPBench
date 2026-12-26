# Planner benchmark results

Measurements of the ASAP planner itself: how long each planning stage takes,
and how much memory it uses, as SQL workloads grow. Each job plans one
generated workload with the `planner_bench` binary and records per-stage wall
time, per-stage peak RSS, memo and candidate counts and the MILP's size.

The scripts that generate the workloads, run the jobs on a set of nodes and
analyze the results live with the planner, in ASAPQuery's
`tools/planner/planner-bench/`; its README says how to run them. Until
ProjectASAP/ASAPQuery#983 and the PRs below it reach `main`, that folder and
README are on the
[`migrate/tools-cleanup`](https://github.com/ProjectASAP/ASAPQuery/tree/migrate/tools-cleanup/tools/planner/planner-bench)
branch.

`analyze.py` writes a run's `analysis/` folder and `compare_pruning.py`
writes `pruning.csv` and `pruning.md`. The pruning run's
`analysis/pruning_on/` and `analysis/pruning_off/` were each made by
running `analyze.py` over that setting's node files only (nodes 0–3 ran
with pruning on, nodes 4–7 with it off); `analyze.py --pruning on|off` now
does that split itself.

## Source

These files are copied from the planner repository, unchanged except for
one thing: each result row's `workload` field (and the `workload` column of
the `results.csv` files) held the absolute path of the workload file on the
machine that ran the job; only that path prefix was removed, leaving the
workload's file name (`<job id>.json`, the job's `id`).

- added by ProjectASAP/ASAPPlanner#1431, commit
  [`ce23b6f1`](https://github.com/ProjectASAP/ASAPPlanner/commit/ce23b6f17d15d4980d3a90817acb0752a10c729e)
  (`tools/planner-bench/results/`);
- carried into ASAPQuery when the planner moved there, and removed from
  ASAPQuery's `tools/planner/planner-bench/results/` after commit
  `0811f70834e3ec7b2f9f99f8f75decf9ee157aa1` (ProjectASAP/ASAPQuery#957).

The numbers describe the planner at the commit each run used, not today's
planner.

## Runs

| Folder | What it measured | Files |
|---|---|---|
| `sql-2026-11-19/` | One full run: 1563 jobs (scaling ladders up to 1024 queries, one-factor-at-a-time sweeps, random configs; three seeds) on four nodes | `raw/node*_results.jsonl` (one line per job), `analysis/results.csv`, `scaling.png`, `drivers.png`, `summary.md` |
| `sql-2026-12-01-pruning/` | The same 1563 jobs with search-space pruning on and off, on eight nodes (four per setting); compares time, memory and the selected plans | `raw/node*_results.jsonl`, `analysis/pruning_on/` and `analysis/pruning_off/` (as above), `analysis/pruning.csv`, `analysis/pruning.md` |

Start with each run's `summary.md` or `pruning.md`. A `*_probe_results.jsonl`
file holds the small probe jobs a node ran before its shard.
