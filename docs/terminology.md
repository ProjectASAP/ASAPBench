# Terminology

Terminology used across this repository is aggregated here.
Ideally, this document can help reduce potential confusion in other docs.

## Repository layout

The benchmark has two levels, and one study built on the system level.

- **Operator level**: one sketch instance, measured on data the benchmark generates. Crate `sketch-bench`, run through `asapbench sketch-bench run`.
- **System level**: queries run on a data processing system, measured by the harness. Crate `system-bench`, run through `asapbench system-bench`.
- **Use-case study**: five applications whose decisions depend on query answers, run on in-process plans (`planeval`) and on systems. Crate `usecase-study` and `scripts/use_cases/`.

| Crate | What it holds |
|---|---|
| `aqpbm-datagen` | Data generation from descriptions: distributions, columns, time series. |
| `aqpbm-core` | Metrics, ground truth and comparators, result records, and the harness. |
| `sketch-bench` | Sketch wrappers, rows and the registry of the operator level. |
| `aqpbm-cli` | The `asapbench` binary. |
| `system-bench` | Engine adapters for external systems, plan file translation, and `planeval` (cargo feature `planeval`). |
| `usecase-study` | The use cases' workloads and the scoring of answers to them. |

## Operator level

Terms of the sketch benchmark (`sketch-bench`, `asapbench sketch-bench run`).

### Metrics

Metrics is defined in `aqpbm-core` to describe what can be tested.

Primary metrics are following:

- `throughput`: how many item can be processed by an operation in a certain amount of time (per sec)
- `latency`: how long one operation can take
- `accuracy`: how accurate one operation is, comparing to ground-truth

Secondary metrics that are helpful includes:

- memory usage
  - `rss_peak_kb`: process RSS peak, Linux only
  - `heap_allocated_kb`: jemalloc `stats.allocated`
  - `memory_bytes`: reported by sketch itself
  - `heap_bytes_net`: reported by `heap-track`, a cargo feature
  - `heap_bytes_peak`: reported by `heap-track`, a cargo feature
    - the `heap-track` cargo feature may affect throughput number
- cpu time
  - unix-only: user and sys ns delta from `getrusage`

### Operations

Operation is a general group of operations.
There are four operations considered at this moment:

- `insert`: ingest data
- `prepare`: to better serve a query, `prepare` is necessary sometimes
- `query`: answer a request, get a result
- `merge`: if two objects can be combined into one, which is common for sketch

Not all metrics is applicable to all operations.
`accuracy` is meaningful against `query` and `merge` (the merged sketch is asked the query's questions), not against `insert`.
`query` doesn't have `latency`.
`prepare` only have `latency`.

### Capabilities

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

Capabilities are defined in `sketch-bench`.
Capability-related ground-truth and comparators are defined in `aqpbm-core`.

### Ground Truth

Ground-truth is defined based on capabilities.
Ground-truth will take necessary arguments.
For example, `k` value for `topk`.
For example, `&GeneratedTable` that a benchmark target will receive.

However, sometime capabilities are hard to be deterministic.
For example, quantile is a capability doesn't take specific argument.
Quantile is asked at the fractions `--quantiles` gives; without it, at 101 fractions from 0 to 1.
It's user's job to ensure these operations (from `wrapper` and in GroundTruth) are doing the same job.
If the operation doesn't match, the accuracy will be inaccurate.
Also, quantile error of most sketches is calculated based on Rank-error instead of relative error.
DDSketch is the exception: it is scored by relative value error (`relative-value-error`).
Such difference can be outstanding sometime.

Ground-truth is calculated by exact data structure.
For example, `cardinality` is calculated based on hash-set.
For example, `frequency` and `heavy-hitter` are both supported by a hash-map.

### SketchId

`SketchId` is a descriptive entry of one sketch instance.
The struct definition is defined as follow:

```rust
pub struct SketchId {
    pub algorithm: &'static str,
    pub variant: &'static str,
    pub library: &'static str,
    pub description: &'static str,
    pub capability: Capability,
    pub comparator: Option<&'static str>,
    pub operations: OperationMask,
    pub metrics: MetricsMask,
    pub row: RowBinding,
    pub takes_seed: bool,
}
```

Sketch names follow the papers' names (`count-min-sketch`, `hyperloglog`, `ddsketch`, `kll`, `univmon`). Two examples of variants:

- example: `hyperloglog` vs `hyperloglog-ertl`
  - `hyperloglog`: the classic algorithm
  - `hyperloglog-ertl`: the same registers, with Ertl's estimator for the cardinality query
  - reason as a `variance`: both claim themselves to be "HyperLogLog"
- another example: `count-min-sketch` vs `count-min-sketch-fastpath-fixedmatrix`
  - FixedMatrix: the matrix shape is baked at compile time; `rows` and `cols` pick one of the shapes compiled in (`FIXED_SHAPES`)
  - FastPath: hash reuse optimization such that hash elment once and insert to multiple rows (instead of independent hash at each row, in a regular CountMin sketch algorithm)
  - reason as a `variance`: the same algorithm with some optimization techniques

`description`: one-line description about what this instance is

`capability`: what this sketch is used for, with [capability](./terminology.md#capabilities) defined above

`comparator`: what this sketch should be compared against

- sometimes a sketch can have multiple capabilities, so this sketch can be registered multiple times, with different comparators

`operations`: what operation this sketch provides

`metrics`: what metrics can this sketch be benchmarked against

`row`: the function that builds this sketch and its closures

`takes_seed`: whether the sketch has a `seed` in its config, which `--trial-mode reseed` needs

### Variant, library, algorithm and config

- `variant`: one sketch instance to measure, such as `hyperloglog` or `hydra-univmon-cardinality` (`--variant`).
- `library`: where the implementation comes from (`--library`): `asap_sketchlib`, `sketch_oxide`, `datasketches`; `polars` is an exact baseline answering the same question.
- `algorithm`: the family a variant belongs to; variants of one algorithm share the same configuration knobs.
- `config`: the variant's parameters (`--config`), such as `lg_k=14`.

### Row and registry

- `row`: the function that builds a variant's wrapper and runs the asked operations on it (`sketch-bench/src/rows/`).
- `registry`: the list of every `SketchId` (`sketch-bench/src/registry.rs`); `asapbench sketch-bench list` prints it.

### Hydra and subpopulation

- `Hydra`: a grid of sketches where each record is inserted into every non-empty subset of its labels, so one structure answers a statistic for any label subset.
- `subpopulation`: the records carrying one set of label values; the `subpop-*` capabilities answer per subpopulation.
- `group columns`: which label columns a subpopulation is taken over (`--group-columns`).

### Merge shards and split

- `merge shards`: how many sketches `merge` folds into one (`--merge-shards`); the stream is split that many ways and one sketch is fed per shard.
- `merge split`: how the stream is cut into shards (`--merge-split`): `contiguous` or `interleaved`.

### Record

- `record`: one JSON result of `asapbench sketch-bench run`; `schema_version` names its layout.
- `flat record`: every measurement of one run in one JSON object (`--flat`).

## System level

Terms of the harness (`aqpbm_core::harness`) and of `asapbench system-bench`.

### Workload

- `workload` (`WorkloadSpec`): the data and the queries of one comparison, in every query language they are written in.
- `periodic query`: a query evaluated every `evaluation_interval_ms` over the window `(t - window_ms, t]`.
- `one-shot query`: a query asked once over loaded tables, as ClickBench asks its queries.
- `query variant`: another text of a one-shot query for one dialect, such as `approximate`; a run with a variant asks only the queries that have it.
- `dialect`: one engine's SQL (`DuckDb`, `ClickHouse`, `PostgreSql`, `Druid`).
- `suite`: a directory of workloads with their ASAPPlanner planning workloads (`suites/`).

### Engine, arm and configuration

- `engine` (engine under test): what the harness measures: ASAPPlanner's executor, a fake, or an external server such as ClickHouse or VictoriaMetrics.
- `arm`: one way the engine is asked to run a workload, such as `exact`, `planned` or `noraw`, and whether it keeps raw samples.
- `install`: one installation of an arm on the engine; the harness installs an arm once per run.
- `configuration` (`--arm`): for one-shot queries, the arm name a run's results are written under, as `<system>/<arm>`, such as `duckdb/exact` or `pilotdb/relative-error-0.05-failure-probability-0.05`.
- `comparison file`: a YAML file (examples in `comparisons/`) passed to `asapbench system-bench run` listing the measurement, workloads, arms, truth and baselines; resolved into `<run-directory>/comparison.json`.

### Run directory

- `run directory`: one comparison on disk: its workloads, plans and every engine's results (`results/<engine>/`), and the reports.
- `plan file`: an ASAPPlanner plan, which `system-bench` translates for an external engine.
- `capability file`: an ASAPPlanner deployment-capabilities file saying what an engine can run (`system-bench/capabilities/`): `equivalent-only` lets the planner use only steps the engine computes with the same answer; `with-substitutes` also lets it use steps the engine computes with a stated difference.

### Measurement protocol

- `job`: one step (a refresh chunk, an evaluation, or a calibration size), measured `measured runs` times after the `warm-up runs`; the median is taken by the engine's CPU time.
- `idle check`: a core busier than `max_core_busy_fraction` (default 10%) before a job refuses the job; a core that turns busy during it marks the job.
- `CPU accounting`: where the engine's CPU time is read: the calling thread (in-process engines), the server processes, or the server's cgroup.
- `engine time` and `harness time`: the time the engine reports for itself, and the wall time the harness measures around the call.
- `first run` and `hot runs`: the first run of a one-shot query, and the runs after it; with `--cold-first-run` (or `repetition.cold_first_run: true`) the first run follows an engine restart and a dropped page cache.
- `truth` and `baseline`: in a one-shot report, the configuration answers are compared with, and the configurations speedups are computed over.
- `write throughput`: acknowledged samples per second while concurrent writers load an engine (`system-bench write-throughput`).

## Use-case study

Terms of `usecase-study`, `planeval` and `scripts/use_cases/`.

- `use case`: one application of query answers (DDoS detection, resource scaling, video experience, canary release, rate limiting), with its workload and its rules.
- `rule`: how an application turns answers into a decision, such as an alert firing or a client being capped; most rules follow a public source, and the page of each use case names it.
- `decision`: a rule's output at one evaluation time.
- `exact arm` and `approx arm`: the run whose answers are exact, and the run whose answers are approximate; a rule's decisions on the two are compared.
- `planner arm name`: an arm of `planeval` or ASAPQuery-backend, written as parts: `noraw` (keeps no raw samples), `ignore` (accepts a plan without an accuracy guarantee), `eps<x>` (the error target), such as `noraw-ignore-eps0.01`.
- `reference system` and `candidate system`: in `run_use_case_on_systems.py`, the system whose answers are the exact arm (default VictoriaMetrics) and the system whose answers are the approx arm (default ASAPQuery-backend).
- `declared truth`: the statistic a query declares in its workload (`truth`: quantile, entropy, distinct or top-k), which its answers are scored against without parsing the query.
- `computed truth`: the scores of the answers against the declared truth.
- `exact plan`: ASAPPlanner's plan for the exact answer, run in process by `planeval`; its answers are the truth a system's answers are checked against, and stand in where the reference system cannot answer a query.
- `agreement`: the share of decisions on the approx arm equal to those on the exact arm.
- `policy`: what a rule does with an answer's error bound: `plain` (ignores it), `bound` (takes no action while the interval leaves the check open), `rerun` (reruns the check's queries with the exact plan).
- `scenario`: the change injected into a use case's generated data (a scale, a rate or a mix), which a rule's decisions are scored against.
- `error injection`: adding error of a chosen size to exact answers to see where decisions change (`scripts/use_cases/inject_errors.py`).
- `planning group`: queries ASAPQuery-backend plans together and serves from one data plane.
