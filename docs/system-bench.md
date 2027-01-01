# `system-bench` Design

`system-bench` is the crate for the system level.
It makes external data processing systems measurable by the harness in `aqpbm-core`.
User runs it through `asapbench system-bench`.

There are three kinds of measurement at this moment:

- periodic queries: queries evaluated again and again over a window, while data arrives; a workload with a request schedule instead sends each request at its scheduled time (scheduled replay, see [schedule YAML](./schedule-yaml.md))
- one-shot queries: queries asked once over loaded tables, as ClickBench asks them; on ClickHouse and Druid, the same queries can also be sent at given arrival rates
- write throughput: how many samples per second a system acknowledges under concurrent writers

Not every system supports every measurement:

| System | Periodic queries | One-shot queries | Write throughput |
|---|---|---|---|
| `duckdb` | | yes | |
| `clickhouse` | yes | yes | |
| `postgresql` (with TimescaleDB) | | yes | |
| `druid` | | yes | |
| `pilotdb` (over DuckDB) | | yes | |
| `victoriametrics` | yes | | yes |
| `asapquery-backend` (also AsapDB, `systems/asapdb.yaml`) | yes | | |
| `asapquery` | yes | | |
| `asapquery-precompute-engine` | | | yes |
| `fake` (for tests) | yes | | |

## Input

User specifies which system to measure and how to reach it with a system file (`systems/<name>.yaml`) or command line arguments (`asapbench system-bench systems` lists them).
For each kind of measurement, user can check the options by:

```sh
asapbench system-bench periodic-queries --help
asapbench system-bench one-shot-queries --help
asapbench system-bench write-throughput --help
```

What to run comes from a run directory: the workloads, and the plans if a system runs planned queries.
`asapbench system-bench run <comparison.yaml>` prepares a run directory and runs a comparison of periodic queries, one-shot queries or write throughput (examples in `comparisons/`).
For ClickBench, `scripts/dataset_tools/clickbench_workload.py` builds the one-shot workload file first.
`comparisons/asapdb-victoriametrics-dashboard.yaml` and `asapdb-victoriametrics-many-panel-dashboard.yaml` run dashboards on AsapDB and VictoriaMetrics; AsapDB starts with the plan that the arm's `plan.command` writes.
For write throughput, `asapbench system-bench run` loads a system from a comparison file (such as `comparisons/victoriametrics-write-throughput.yaml`) or you can call `asapbench system-bench write-throughput` directly.

A system file can give a system less of its machine, as in `resources: {cores: "2-9", memory_limit: 8g, disk_read_limit: 200m, disk_write_limit: 50m}`.
The disk limits are bytes per second on the disk that holds the system's data. Writes that the system leaves in memory pages are limited when the kernel writes them out.
A limit that the recipe did not apply stops the run before it starts. `victoriametrics`, `asapquery-backend` and `asapdb` take disk limits today.

## Output

Each system's results are written to `results/<system>/` in the run directory:

- periodic queries: `<workload>__<arm>.cell.json`, and the arm's result `<workload>__<arm>.json` beside it when the cell ran; each run also writes `engine-run-<UTC>.json`
  - scheduled replay writes `<workload>__<arm>.scheduled.json` as the arm's result, one line per request in `<workload>__<arm>.requests.jsonl.zst` and one per write in `<workload>__<arm>.writes.jsonl.zst`
- one-shot queries: `<workload>__<arm>.one-shot.json` (at arrival rates also `<workload>__<arm>.arrival-rates.json`, and one line per arrival in `<workload>__<arm>.arrivals.jsonl`; `system-bench run` joins the arms in `arrival-rates.csv`)
- write throughput: `write-throughput.jsonl`

Reports join the results of every system:

- a scheduled comparison writes `scheduled-summary.md`, and its tables as `scheduled-runs.csv`, `scheduled-on-time.csv`, `scheduled-storage.csv` and `scheduled-planning.csv`:
  - on time: per repeating query, the answers that arrived before the same user's next refresh, in a comparison with a `speed`; `schedule.users` sets the number of users
  - storage: each component's bytes read from and written to disk, the size of its data directory after a clean stop, and that size in bits per written sample. A system is measured when its recipe has the verb `storage` (`victoriametrics`, `asapquery-backend` and `asapdb` today); it is stopped for it, so not with `--keep-running`. Disk reads and writes need the `io` controller of control groups v2
  - flame graphs, with `run --flame-graphs`: a CPU profile of each server component while requests are sent (`results/<system>/<workload>__<arm>.<component>.flame-graph.svg`), for finding what to optimize. Sampling costs CPU time, so do not compare such a run's numbers. Needs `perf` (6.0 or newer for AsapDB) and a system file with `call_graph`
  - planning: time, CPU and peak memory of the arm's `plan.command`, a one-time cost that is not in the run's numbers
- `asapbench system-bench periodic-report` writes `summary.csv`, `summary.md`, `accuracy.csv`, `scores.csv` and `fidelity.csv` (plus `server-cpu-by-thread-name.csv` and `cpu-and-memory-over-time.csv` when measured)
  - `--truth` says what the answers are scored against: the answers of one system (`<system>/<arm>`), or the ground truth each query declares (`declared`)
- `asapbench system-bench one-shot-report` writes `one-shot-summary.csv`, `one-shot-summary.md` and `one-shot-tables.csv` (plus `cpu-and-memory-over-time.csv` when measured)

## Major Components

### Registry

[registry](../system-bench/src/registry.rs) has one entry per system.
Each entry declares which measurements the system supports, the command line options each one needs, and how to build the adapter from them.
`asapbench system-bench` only knows a system through this registry.

### Adapters

Adapters are under [engines_external](../system-bench/src/engines_external/), one per system.
An adapter talks to the system: it loads data, sends queries and reads answers.
An adapter never times anything; the harness does.
The VictoriaMetrics, ASAPQuery, ASAPQuery-backend and ASAPQuery precompute engine adapters share a Prometheus Remote Write client and query client in [prometheus_api](../system-bench/src/prometheus_api/).

Servers are started by `asapbench system-bench start systems/<system>.yaml` (or automatically by `system-bench run`), except the ASAPQuery precompute engine and a system file with `started_by: someone-else`, such as `systems/postgresql.yaml`: start those yourself.
`asapbench system-bench write-throughput` takes the precompute engine's URL and process id.
DuckDB and PilotDB are installed by `asapbench system-bench install systems/duckdb.yaml` and `systems/pilotdb.yaml`.

### Plan file translation

`plan_file.rs` reads an ASAPPlanner plan file.
`clickhouse.rs` and `victoriametrics.rs` translate it into what that system can run.
A plan step the translator has no rule for is refused, so the translator is also the check of what the system can run.
What each system can run is written down for the planner in [capabilities](../system-bench/capabilities/README.md).

### planeval

`planeval` (`asapbench system-bench plan-in-process`) plans each query of a workload with ASAPPlanner and runs the plan with ASAPPlanner's executor, in the same process.
The use-case study uses it in two ways:

- to run the five use cases without an external system
- to compute the exact answers and score each system's answers, when the use cases run on systems (`scripts/use_cases/run_use_case_on_systems.py`)

It reads the use-case specs, scores the answers and writes its output through the `usecase-study` crate.
It is the only part of `system-bench` that depends on ASAPPlanner, so it is built only with the `planeval` feature (scoring answers alone through `system-bench score-answers` uses `usecase-study` in the default build):

```sh
cargo build --release -p aqpbm-cli --features planeval
```

Its design is in [planeval](./planeval.md).

## Interaction with `aqpbm-core`

An adapter implements a trait of the harness in `aqpbm-core`:
`EngineUnderTest` for periodic queries and write throughput, and `OneShotQueryEngine` for one-shot queries.
The harness pins threads, checks that cores are idle, reads CPU and memory, and repeats each step.
The details are in [aqpbm-core harness module](./aqpbm-core-harness.md).

## Open questions

- The use cases on systems still need `planeval` for the exact answers, so they depend on ASAPPlanner.
  - Scoring itself is in `usecase-study` and does not need ASAPPlanner, but the exact values of every query would need an exact evaluator of its own.
