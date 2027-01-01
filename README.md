# ASAPBench

A benchmark to tell how approximation is helping.
Current status: a benchmark over sketch instance and over (selected) data processing system.

## Quickstart

The benchmark has two levels:

- **Sketch benchmark**: one sketch instance on data the benchmark generates. It compares sketches, libraries and configurations on throughput, latency, memory and accuracy.
- **System benchmark**: the same queries on real data processing systems, exact and approximate. It compares answers, time, CPU and memory.

### Compile

```sh
cargo build --release
```

The binary is `target/release/asapbench`.

### Sketch benchmark: HyperLogLog

Compares: how fast a HyperLogLog from `asap_sketchlib` takes 1M Zipf keys, and how far its distinct count is from the exact count.

```sh
./target/release/asapbench sketch-bench run \
    --variant hyperloglog --library asap_sketchlib --config 'lg_k=14' \
    --dataset zipf --size 1000000 --zipf-s 1.1 --cardinality 100000 --dtype i64 \
    --runs 10 --warmup-runs 3 \
    --operations insert --metrics throughput,memory --flat --pretty-print

./target/release/asapbench sketch-bench run \
    --variant hyperloglog --library asap_sketchlib --config 'lg_k=14' \
    --dataset zipf --size 1000000 --zipf-s 1.1 --cardinality 100000 --dtype i64 \
    --operations query --metrics accuracy --flat --pretty-print
```

What to expect: one JSON record per command. The first has `insert_throughput_items_per_sec` (about 3×10^8 items/s on our machine) and `memory_bytes` (16400). The second has `query_accuracy` with `estimate`, `truth` and `relative_error` (about 0.006).

| Flag | Meaning |
|---|---|
| `--variant`, `--library` | which sketch, from which library; `sketch-bench list` lists every pair |
| `--config` | the sketch's parameters; `hyperloglog` takes `lg_k`, log2 of the register count |
| `--dataset`, `--size`, `--zipf-s`, `--cardinality` | the generated data: distribution, row count, skew, key space |
| `--dtype` | item type: `i64`, `u64`, `f64` or `string` |
| `--runs`, `--warmup-runs` | measured runs, and runs discarded before them |
| `--operations` × `--metrics` | crossed: every operation is measured on every metric; a pair that means nothing (accuracy of insert) is refused |
| `--flat`, `--pretty-print` | one flat JSON record, printed on several lines |

### Sketch benchmark: Hydra over UnivMon

Compares: the cost of Hydra with UnivMon cells, which keeps one UnivMon for every subset of a record's labels, on insert and on merging 8 shards.

```sh
./target/release/asapbench sketch-bench run \
    --variant hydra-univmon-cardinality --library asap_sketchlib \
    --generated-table configs/datagen/hydra_univmon_columns.yaml --dtype i64 \
    --config "rows=2 cols=8 cell_heap_size=1000 cell_sketch_row=5 cell_sketch_col=2048 cell_layer_size=8" \
    --operations insert,merge --metrics throughput \
    --merge-shards 8 --runs 5 --warmup-runs 2 --flat --pretty-print
```

What to expect: `insert_throughput_items_per_sec` (about 2.3×10^5 records/s), `merge_wall_time_ms` and `merge_folds_per_sec` for folding 8 shards into one. Use `--operations query --metrics accuracy` for the per-group error, and `--library polars` for the exact answer to the same question.

| Flag | Meaning |
|---|---|
| `--generated-table` | a YAML table description instead of `--dataset`: label columns, then the value column |
| `--config` | `rows`, `cols`: the Hydra grid; `cell_*`: each UnivMon cell |
| `--merge-shards`, `--merge-split` | how many shards merge folds, and how the stream is cut (`contiguous` or `interleaved`) |
| `--group-columns` | which label columns a group is taken over; default `0` |

### System benchmark: ClickBench on DuckDB, ClickHouse, TimescaleDB, Druid and PilotDB

Compares: the 43 queries of [ClickBench](https://github.com/ClickHouse/ClickBench) (each engine's `queries.sql`, one query per line), exact on DuckDB and ClickHouse, and 7 of them approximate through PilotDB's sampling over DuckDB, against DuckDB's exact answers. Without `--only`, `comparisons/clickbench-one-shot.yaml` also runs TimescaleDB (exact, and its `COUNT(DISTINCT)` variant) and Druid (exact, and its approximate defaults).

```sh
python3 scripts/dataset_tools/clickbench_workload.py ~/ClickBench --output workloads/clickbench-hits.json
target/release/asapbench system-bench run comparisons/clickbench-one-shot.yaml \
    --table-files-directory /data/clickbench --set cpus=0-15 \
    --only duckdb/exact,clickhouse/exact,pilotdb/relative-error-0.05-failure-probability-0.05
```

What to expect: `one-shot-summary.md` (and `.csv`) in the new run directory under `runs/<machine>/`, one row per arm and query, with its accuracy against `duckdb/exact` and its speedup over each exact run. On a 64-core machine with the data in memory, this takes about 15 minutes.

Before the run:

- **Get the data**: clone [ClickBench](https://github.com/ClickHouse/ClickBench), and download [`hits.parquet`](https://datasets.clickhouse.com/hits_compatible/athena/hits.parquet) (about 14 GB) into the data directory.
- **Install DuckDB and PilotDB**: `system-bench run` installs both into `system-install/` through their recipes, or you can run `asapbench system-bench install systems/duckdb.yaml` and `systems/pilotdb.yaml` ahead of time. PilotDB also needs `libodbc.so.2` (Ubuntu: `apt install libodbc2`).
- **Start ClickHouse**: `system-bench run` starts and stops ClickHouse in Docker from `systems/clickhouse.yaml`, mounting `--table-files-directory` so it can read `hits.parquet`.
- **Druid and TimescaleDB, if measured**: `system-bench run` starts and stops them the same way from `systems/druid.yaml` and `systems/timescaledb.yaml`, mounting `--table-files-directory` so each server can read `hits.parquet`.
- **Skip an engine**: pass `--only <system>/<arm>,...` to run only those arms, or leave `--only` out to run every arm in `comparisons/clickbench-one-shot.yaml`.
- **All options**: `asapbench system-bench run --help`. The same command runs any other comparison file under `comparisons/`.

### System benchmark: a dashboard on VictoriaMetrics and AsapDB

Compares: the same samples and the same dashboard queries on both systems, one after the other. AsapDB plans the queries first and keeps no raw samples.

```sh
asapbench system-bench install systems/victoriametrics.yaml
asapbench system-bench install systems/asapdb.yaml
asapbench system-bench run comparisons/asapdb-victoriametrics-dashboard.yaml
```

What to expect: per system, each request's answer and latency and the server's CPU and memory (`results/victoriametrics/`, and for AsapDB `results/asapquery-backend/`, the name of its adapter), and every answer compared with the truth (`scheduled-comparisons/`). The truth is a third run, VictoriaMetrics with PromQL's `rate` and `increase` (`victoriametrics/promql-rates`), which AsapDB follows: VictoriaMetrics' own do not extrapolate to the edges of the window. `dashboard` has 4 queries over windows of up to 5 minutes, `many-panel-dashboard` 11 over windows of up to 1 hour. Both write 2,000 samples per second for 2,000 series and run 10 times faster than real time.

Both systems wait equally long for late samples here: 0 s, because the generated data arrives in order.

| System | Setting, in its file under `systems/` | Here | Its default |
|---|---|---|---|
| VictoriaMetrics | `-search.latencyOffset`: hides the newest samples | 0 s | 30 s |
| AsapDB | `ingest.allowed_lateness_ms`: waits before it computes a window | 0 s | 15 s |

AsapDB gets no signal that the data is complete, as it would not from ordinary senders. VictoriaMetrics is flushed after each write (`/internal/force_flush`), or its newest samples could be missing from the answers. For data that arrives late, raise both settings by the same amount, and `query_data_age_ms` in the schedule with them.

For another load, change these together:

- more series: `series_num` and the label cardinalities in the workload (`dashboard.json`), and `series_count`, `distinct_values_per_label` and `rows_per_second` in `dashboard.planner.json`
- a longer run: `span.duration_ms` in `dashboard.schedule.yaml`, which the requests and the writes follow, and both kinds of `duration_ms` in the workload, so that there is data for it. Raising only those in the workload changes nothing

### System benchmark: a use case on VictoriaMetrics and ASAPQuery-backend

The use-case study has five use cases. In each one, an application makes decisions from query answers. The five are: 1 DDoS detection, 2 resource scaling, 3 video experience, 4 canary release, 5 rate limiting ([pages](./docs/phase2-use-cases/)). This example runs use case 5, rate limiting, on VictoriaMetrics and ASAPQuery-backend, and compares their answers and the decisions taken from them. To run another use case, change `5` to its number.

```sh
python3 scripts/use_cases/run_use_case_on_systems.py 5 \
    --asapbench target/release/asapbench \
    --reference systems/victoriametrics.yaml \
    --candidate systems/asapquery-backend.yaml
```

What to expect: one directory per arm under `target/grafana-data/on-systems/runs/` (use case 5 has 4 arms, one per error target), which the phase 3 Grafana dashboards read (`tools/grafana/run.sh --phase on-systems`). It also prints, per arm, how many queries the backend supports and how many failed. Use case 5 takes about 10 minutes.

Before the run:

- **Build with `planeval`**: the script uses `asapbench system-bench plan-in-process` to compute the exact answers and score both systems. `cargo build --release -p aqpbm-cli --features planeval`.
- **VictoriaMetrics**: `systems/victoriametrics.yaml` pulls the pinned Docker image when started, or you can pull it ahead of time with `asapbench system-bench install systems/victoriametrics.yaml`.
- **Build ASAPQuery-backend**: `asapbench system-bench install systems/asapquery-backend.yaml` clones it at the pinned commit and builds it.
- **No servers to start**: the script starts and stops both systems itself.
- **All options**: `python3 scripts/use_cases/run_use_case_on_systems.py --help`.

## How to use

The Quickstart above runs one example of each level. For more:

- Sketch benchmark, step by step: [workflow](./docs/sketch-bench-workflow.md).
- System benchmark: [system-bench](./docs/system-bench.md).
- Use-case study: [usecase-study](./usecase-study/README.md).

## Want to add more?

Check this [developer_guide](./docs/developer_guide.md) about how to add a sketch instance, ground truth, data generation, a system or a use case.
Terms used across the repository are in [terminology](./docs/terminology.md).

## Reference

Some crate-oriented design thought is as followed, if anyone is interested:

<!-- separate by functionality / logic, not by crate
docs mimicing code structure is not necessary

dev docs: help developer to achieve new things, like extend/contribute, what do they need; specific to the code; code detail, can be added after code is there;

desgin doc: how something is achieved someway; why something is done this way; design principle;

some concepts can go to one location

separate by crates may not be necessary at this moments -->

Shared by both levels:

- [aqpbm-core](./docs/aqpbm-core.md): metrics, ground truth, result records and the harness.
- [aqpbm-datagen](./docs/aqpbm-datagen.md): data generation.
- [aqpbm-cli](./docs/aqpbm-cli.md): the `asapbench` command.

Operator level:

- [sketch-bench](./docs/sketch-bench.md): sketch wrappers, rows and the registry.

System level:

- [system-bench](./docs/system-bench.md): adapters for external systems and the registry of systems.
- [schedule YAML](./docs/schedule-yaml.md): the file that says which requests a scheduled replay sends, and when.
- [planeval](./docs/planeval.md): part of `system-bench`; runs ASAPPlanner's plans in process.
- [Capability files](./system-bench/capabilities/README.md): part of `system-bench`; what ClickHouse and VictoriaMetrics can run.
- [Harness](./docs/aqpbm-core-harness.md): part of `aqpbm-core`; how every system-level measurement is taken.

Use-case study:

- [usecase-study](./usecase-study/README.md): the five use cases' workloads and the scoring of answers.
- [Use case pages](./docs/phase2-use-cases/): each use case's queries, rules and results.
