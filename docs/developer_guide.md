# Developer Guidance

The target audience is who wants to add functionality to the benchmark.

## Pre-requirement

Rust toolchain is necessary.
Modification will require a re-compile of benchmark.
To get correct number, `cargo build --release` is necessary.

The crates and what each holds are listed in [terminology](./terminology.md#repository-layout).

## Wire New Sketch

To add a new sketch, either from a new library or just a new algorithm / variance, will need to touch `wrappers`, `rows` and the `registry`.

### Location

`wrappers` refers to this [folder](../sketch-bench/src/wrappers/) under `sketch-bench` crate.
Currently, the directory is grouped by algorithm name.
Add algorithm name as necessary.

For each operation of that sketch, make a closure for that operation.
Other existing wrappers can be used as examples.

### Row

A row builds the wrapper and runs the asked operations on it.
Add one under [rows](../sketch-bench/src/rows/), next to the rows of the same algorithm.

### Registry

To register the wrapper (such that `cli` is aware of it), add an entry to [registry](../sketch-bench/src/registry.rs).
The entry names its row (`row: rows::row_...`), its capability, its comparator, and the operations and metrics it supports.
`approxbench sketchbench --list-impls` shows whether it is registered.

## Ground Truth

Accuracy comparison needs ground-truth to compare against.
All ground-truth are defined under [accuracy](../aqpbm-core/src/accuracy/).
Ground-truth is categorized by functionality.

### Adjustment of existing functionality

Some functionalities (like `quantile`) require a parameter.
`--quantiles` gives the fractions a quantile sketch is asked at, for example `--quantiles 0.5,0.99`.
Without it, `quantile` ground truth means 101 queries from `p0` `p1` to `p100`.
`quantile` error is rank error for most sketches; DDSketch is scored by relative value error (`relative-value-error`).

### Add a new ground-truth

1. Implement the `GroundTruth` trait in [accuracy](../aqpbm-core/src/accuracy/): the exact answer (`truth`), what to ask the sketch (`probes`), and the error metrics (`score`).
2. In `sketch-bench`, add a row helper that scores with it, next to the existing ones in [statistic.rs](../sketch-bench/src/rows/statistic.rs).
3. Name it as the `comparator` of the registry entries it scores, and add the name to the list the registry test checks (`every_declared_comparator_is_one_core_ships`).
4. If it answers a new kind of question, add a `Capability` in [request.rs](../sketch-bench/src/request.rs).

## Wire New Data Generation

Data generation is in [aqpbm-datagen](../aqpbm-datagen/src/).
A distribution goes in `dist.rs`, a column rule in `rule.rs`, and time series in `timeseries.rs`.
Imported datasets are read by `import.rs`.
A new distribution in `DataDistribution` (`dist.rs`) is readable from a `--spec` YAML file; to also name it with `--dataset`, add it to the match in `aqpbm-cli/src/sketchbench.rs`, next to `zipf`.

## Wire New System

A system is an external engine the system level measures, such as ClickHouse or VictoriaMetrics.

### Adapter

Adapters are under [engines_external](../system-bench/src/engines_external/).
An adapter implements one of the harness traits of `aqpbm-core`:

- `EngineUnderTest` (`aqpbm-core/src/harness/engine.rs`) for periodic queries and write throughput: install an arm, ingest data, evaluate queries.
- `OneShotQueryEngine` (`aqpbm-core/src/harness/one_shot.rs`) for one-shot queries: load tables, run one query.

The engine never times itself; the harness reads the clocks around every call.
The checks every adapter must pass are in `aqpbm-core/src/harness/conformance.rs`.

### Registry

To make `approxbench benchmark-external` aware of it, add a `System` entry to [registry](../system-bench/src/registry.rs).
The entry declares which measurements the system takes (periodic queries, write throughput, one-shot queries), the command-line options each one needs, and the function that builds the adapter from them.

### Start script

If the system is a server, add `scripts/extbench-up-<system>.sh` to start and stop it at a pinned version, as the existing ones do.

## Wire New Use Case

A use case needs a workload, a module of rules, and a page.

- Workload: a `WorkloadSpec` JSON in [usecase-study/workloads](../usecase-study/workloads/), with each query's `truth` declared where it is a quantile, entropy, distinct count or top-k.
- Module: `scripts/use_cases/cases/uc<N>_<name>.py`, with an `ID` and a `CASE` dictionary: the workload file (`spec`), the arms, the rules, and how answers are turned into decisions (`derive`). `scripts/use_cases/cases/__init__.py` loads every module in that directory, so `run_use_case.py <N>` and `run_use_case_on_systems.py <N>` pick it up.
- Page: `docs/phase2-use-cases/<name>.md`, describing the queries, the rules and where each rule comes from.

## Check the Output

A number that looks fine can still be wrong.
A few checks help:

- **Run the exact baseline.** The same command with `--library polars` computes the exact answer through the same machinery. Its error should be 0; any error it shows is the benchmark's, not the sketch's.
- **Compare with the theory.** For example, HyperLogLog with `lg_k=14` has a standard error of about `1.04 / sqrt(2^14)` ≈ 0.008. A relative error far above that points to a wrong configuration or a wrong comparator.
- **Check the memory.** `memory_bytes` should match the configuration: `lg_k=14` is 2^14 registers, and the record says 16400 bytes.
- **Check the spread.** `stddev` of throughput should be small next to `mean`, and `n` should equal `--runs`. A large spread usually means something else is running on the machine.

<!-- ## TO-ADD: data generation ( as shared functionality )

## To be continued

Many detail missing at this moment

## developer guide

What a developer need.
interface or folder to find
such architechture as the first section in developer guide

after this common knowledge, based on functionality, user need to add new func1 func2 ec

related to architechture in the first section

need more detail about interface to add new functionality / component

share a list of task that a developer will want to do:
i.e.: add a new sketch
i.e.: add a new ground-truth
i.e.: add new data generation method

developer may want to know what output they will receive and how to interpret that output
output of benchmark

e.g.: if there is a python script to process the jsonl result to a plot (unnecessary) (lower priority)
e.g.: if the result really makes sense
e.g.: how to verify the output is reasonale (like which part I should look into to check if the output makes sense) (higher priority) -->
