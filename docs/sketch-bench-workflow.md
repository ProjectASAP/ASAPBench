# Sketch Benchmark Workflow

This is a roadmap about how `sketch-bench` is executed.

In this document, the following is the example usage:

```sh
% ./target/release/approxbench sketch-bench run \
      --variant hyperloglog --library asap_sketchlib --config 'lg_k=14' \
      --dataset zipf --size 1000000 --zipf-s 1.1 --cardinality 100000 --dtype i64 \
      --runs 10 --warmup-runs 3 \
      --operations insert --metrics throughput
```

Assuming compilation is finished with:

```sh
cargo build --release
```

## CLI

### sketchbench

User starts from specifying `sketch-bench run`.
Command group refers to benchmark against wrappers defined in `sketch-bench`.

### Sketch Instance

The following flag is the sketch instance selection:

```sh
--variant hyperloglog --library asap_sketchlib --config 'lg_k=14'
```

`--variant` means the variant to be tested is `hyperloglog`.
`--library` means which library it is from.
`--config` is the configuration of sketch.
The configuration keys are defined per algorithm in [params.rs](../sketch-bench/src/params.rs) (`SketchParams`), and shared by every library of that algorithm.

### Input Data

Input data is important for benchmark.
User can specify the benchmark through command line argument:

```sh
--dataset zipf --size 1000000 --zipf-s 1.1 --cardinality 100000 --dtype i64
```

The example input data is interpreted as "1M data under zipf distribution, with skewness of 1.1 and 100000 distinct items, as `i64`".
`--dtype` is required: the same sketch is built at the item type asked for.

More detail about data generation can be found at [aqpbm-datagen](./aqpbm-datagen.md).

### Benchmark Specification

The following two lines are about benchmark experiment specification:

```sh
--runs 10 --warmup-runs 3 \
--operations insert --metrics throughput
```

This is specifying that "the experiment will be executed 10 times, with 3 warm-up execution; this experiment is intended to test insertion throughput".

## Sketch-Bench

The wrappers are located in [sketch-bench](../sketch-bench/).

Each benchmark is a wrapper of sketch instance from different library.
Possible operation are wrapped under closure to pass across the benchmark.

### Find the Sketch

CLI looks up `hyperloglog` from `asap_sketchlib` in the `registry` of `sketch-bench`.
The registry entry says this HyperLogLog answers `cardinality`, which operations and metrics it supports, and which row builds it.

Before any data is generated, `registry::check` refuses a request the sketch cannot do.
For example, `--operations insert --metrics accuracy` is refused: nothing measures the accuracy of insert.

### Generate the Data

CLI asks `aqpbm-datagen` for the data described in [Input Data](#input-data).
The whole column exists in memory before any timing starts.

### Build the Closures

The row of this entry (`row_hll_lib`) builds the closures.
For each run, it builds one HyperLogLog with `lg_k=14`, and one closure that inserts the whole column into it.
The sketch is built before the clock starts, so calling the closure is the insert and nothing else.

## Aqpbm-Core

`aqpbm-core` receives the closures and a run count, and nothing else.

It calls the 3 warm-up closures and discards their results.
Then it calls the 10 measured closures and reads the clock around each.
Throughput of one run is the items inserted divided by the wall time of that run.
The 10 runs are folded into a mean and a standard deviation.

Accuracy is measured once instead: `--runs` does not apply to it.
To repeat accuracy, `--trials` runs independent trials, and `--trial-mode` says what each trial draws again.
`--repeat-experiment` re-runs the whole invocation in separate processes; it is the only way to get `ci95`.

More detail about `aqpbm-core` can be found at [aqpbm-core](./aqpbm-core.md).

## Output

The result is one JSON record per measurement, printed on screen.
`--output <file>` appends it to a JSONL file instead, and `--pretty-print` prints it on several lines.

The fields to look at:

- `sketch`, `impl`, `sketch_config`: which sketch was measured
- `workload`: the data it was measured on
- `bench.operation`, `bench.metric`: what was measured
- `bench.throughput_items_per_sec`: `mean`, `stddev`, `n` (the measured runs) and `samples` (one per run)
- `bench.wall_time_ms`: the wall time of each run
- `bench.memory_bytes`: the size the sketch reports for itself

An example record is in the [README](../README.md#sketch-benchmark-hyperloglog).
