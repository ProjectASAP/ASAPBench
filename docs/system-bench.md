# `system-bench`

`system-bench` is the system level of the benchmark.
It makes external data processing systems measurable by the harness of `aqpbm-core`, and runs through `approxbench benchmark-external`.
It also holds `planeval`, which runs ASAPPlanner's plans in process (cargo feature `planeval`).

## What it measures

`approxbench benchmark-external` takes three kinds of measurement.
Each system in [registry](../system-bench/src/registry.rs) declares which ones it supports.

| Measurement | Subcommand | What it measures |
|---|---|---|
| Periodic queries | `run`, then `report` | queries evaluated again and again over a window, while data arrives |
| One-shot queries | `one-shot-queries`, then `one-shot-report` | queries asked once over loaded tables, as ClickBench asks them |
| Write throughput | `write-throughput` | samples per second an engine acknowledges under concurrent writers |

| System | Periodic queries | One-shot queries | Write throughput |
|---|---|---|---|
| `duckdb` | | yes | |
| `clickhouse` | yes | yes | |
| `postgresql` (with TimescaleDB) | | yes | |
| `druid` | | yes | |
| `pilotdb` (over DuckDB) | | yes | |
| `victoriametrics` | yes | | |
| `asapquery-backend` | yes | | |
| `asapquery-precompute-engine` | | | yes |
| `fake` (for tests) | yes | | |

The harness does all the timing: an engine never times itself.
How it measures (warm-up and measured runs, pinning, the idle check, CPU and memory) is in [aqpbm-core-harness](./aqpbm-core-harness.md).

## Layout

| Path | What it holds |
|---|---|
| `src/registry.rs` | One entry per system: its name, the measurements it supports, their command-line options, and how to build its adapter. |
| `src/engines_external/` | One adapter per system. The `*_server.rs`, `*_command_line.rs`, `druid_sql.rs` and `pilotdb.rs` files talk to the system; `plan_file.rs`, `clickhouse.rs` and `victoriametrics.rs` translate ASAPPlanner plan files for ClickHouse and VictoriaMetrics. |
| `src/prometheus_api/` | The Prometheus Remote Write client and query client that the VictoriaMetrics, ASAPQuery-backend and ASAPQuery precompute engine adapters share. |
| `src/planeval/`, `src/bin/planeval.rs` | `planeval` (below). |
| `capabilities/` | What ClickHouse and VictoriaMetrics can run, as ASAPPlanner deployment-capabilities files; see its [README](../system-bench/capabilities/README.md). |

Start scripts for the servers are `scripts/extbench-up*.sh`, and install scripts for DuckDB and PilotDB are `scripts/install-*.sh`.

## `planeval`

`planeval` plans each query of a workload with ASAPPlanner and runs the plan with ASAPPlanner's executor, in process, at every evaluation time.
The use-case study uses it twice:

- to run the five use cases without an external system;
- to compute the exact answers and score a system's answers, when the use cases run on systems (`scripts/use_cases/run_use_case_on_systems.py`).

It is the only part of `system-bench` that depends on ASAPPlanner, so it is built only with `--features planeval`:

```sh
cargo build --release -p system-bench --features planeval
```

Its design is in [planeval](./planeval.md).

## How to run

The README's Quickstart runs one example of each: ClickBench on DuckDB, ClickHouse and PilotDB (one-shot queries), and a use case on VictoriaMetrics and ASAPQuery-backend (periodic queries).
`approxbench benchmark-external <subcommand> --help` lists the options of each subcommand.
To add a system, see [developer guide](./developer_guide.md#wire-new-system).
