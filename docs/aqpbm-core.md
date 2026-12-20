# `aqpbm-core` Design

`aqpbm-core` is the crate for shared functionalities across crate.

Shared functionalities at this moment refers to the following:

- time one operation specified by `aqpbm-cli`
- compare output of one operation to ground-truth specified by `aqpbm-cli`
- functionalities to support above operations
  - for example, what kind of ground-truth can be compared to stays in `aqpbm-core`
  - for example, what kind of metrics can exist stays in `aqpbm-core`
- measure a whole engine under test (an in-process planner and executor, or an
  external server) under one measurement protocol: the `harness` module, see
  [`aqpbm-core` harness module](./aqpbm-core-harness.md)

When there are new demand, above functionalities will be extended.
This design doc tracks necessary functionalities as is.

## Input

`aqpbm-core` executes tasks based on request received by `aqpbm-cli`.
`aqpbm-cli` will call corresponding function in `aqpbm-core` to actually perform the benchmark.
`sketch-bench`, `system-bench` and `usecase-study` also call `aqpbm-core` directly.

## Output

Structured benchmark result will be returned to the caller.
The harness also writes its records to a run directory.

## Metrics

Metrics is defined in `aqpbm-core` to describe what can be tested.

Major metrics are following:

- `throughput`: how many item can be processed by an operation in a certain amount of time (per sec)
- `latency`: how long one operation can take
- `accuracy`: how accurate one operation is, comparing to ground-truth

Some other metrics that are helpful includes:

- memory usage
  - especially heap usage tracking
- cpu time
  - user and system cpu time from `getrusage`, measured apart from latency

`aqpbm_core::metrics` also defines two masks.
`MetricsMask` says which metrics a measurement records.
`OperationMask` says which operations a registry entry admits.

The `measure` module defines what core times:

```rust
pub type Pass = Box<dyn FnOnce() -> Report>;
pub type Measurement = Vec<Pass>;
pub fn runs_for(metric: Metric, runs: usize) -> usize;
```

A measurement is one primed pass per run; calling a pass is the work being timed.
`runs_for` gives accuracy one run; other metrics take every run.

## Operations

Operation is a general group of operations.
There are four operations considered at this moment:

- `insert`: ingest data
- `prepare`: to better serve a query, `prepare` is necessary sometimes
- `query`: answer a request, get a result
- `merge`: if two objects can be combined into one, which is common for sketch

Not all metrics is applicable to all operations.
For example, `accuracy` is meaningful against `query` and `merge` (the merged sketch is asked the query's questions), but not against `insert`.

## Capabilities

One important aspect is defined capabilities.
Capabilities are listed in `sketch-bench`; the ground-truth each one is compared to stays in `aqpbm-core`.

Capability is defined as the general, high-level target of an operation.
Current capabilites includes:

```text
cardinality         how many distinct items are there
frequency           how many times did this key occur
quantile            which value sits at this fraction
topk                which k keys are heaviest, and how heavy
heavy-hitter        heavy items and how heavy
membership          is this key in the set
subpop-cardinality  cardinality, within the records carrying a set of labels
subpop-frequency    frequency, within the records carrying a set of labels
subpop-quantile     quantile, within the records carrying a set of labels
subpop-cdf          share at or below a value, within the records carrying a set of labels
subpop-l1-norm      L1-norm of values, within the records carrying a set of labels
subpop-l2-norm      L2-norm of values, within the records carrying a set of labels
subpop-entropy      entropy of values, within the records carrying a set of labels
subpop-sum          sum of values, within the records carrying a set of labels
keyed-cardinality   how many distinct items for a specific key
keyed-entropy       entropy of values for a specific key
keyed-l1-norm       L1-norm of values for a specific key
keyed-l2-norm       L2-norm of values for a specific key
sum-or-count        sum of values, or count, per group
min                 smallest value per group
max                 largest value per group
rate-or-increase    how much a counter increased, per group
key-set             which keys appeared in a window
none                no capability and thus no score
```

Define capabilities brings one advantage:
different targets can be compared to the same ground-truth without re-writing ground-truth repeatively.

### Ground Truth

As introduced previously, ground-truth is defined based on capabilities.
Ground-truth will take necessary arguments.
For example, `k` value for `topk`.
For example, input data that a benchmark target will receive.

Heavy-hitter takes the heaviness bound `phi` and the key column: `HeavyHitterGT { phi, column }` marks a key heavy when it occurs more than `phi * n` times in a stream of `n` items.
The sketch under test has to be asked with the same bound.
It's user's job to ensure these operations are doing the same job.
If the operation doesn't match, the accuracy will be inaccurate.
No registry entry declares the heavy-hitter capability at this moment, so nothing is scored as heavy-hitter yet.

Ground-truth is calculated by exact data structure.
For example, `cardinality` is calculated based on hash-set.
For example, `frequency` and `heavy-hitter` are both supported by a hash-map.

### Windowed and Declared Ground-Truth

Some queries are asked again and again over a sliding window, such as the queries of the use cases.
`Windowed` scores a ground-truth over each window `(t - width, t]`, per group of label columns.

A query of a workload can also declare its ground-truth (`truth`): a quantile, entropy, distinct count or top-k of one metric.
Its answers are then scored against that declared ground-truth, without parsing the query text.
`usecase-study` scores the answers of the use cases this way.
`approxbench system-bench periodic-report --truth declared` also scores each system's answers against the declared ground-truth.

## Results

One measurement produces one record.
The runs of one measurement are folded into a mean and a standard deviation, and the record keeps every run's sample.
Records are written as JSONL.
`schema_version` (5 at this moment) names the layout of a record.

`--flat` folds all records of one invocation into one row, with one slot per operation.
The `workload` field says where the input data came from:

- `synthetic`: a datagen description, and the burst if any
- `external`: a recorded dataset and the window loaded from it

## Open Question

- Ground-truth made assumption about what is tested, and sketch instance needs to do the same thing
  - however, no static check for these two to match
  - static / compile-time check can be helpful
