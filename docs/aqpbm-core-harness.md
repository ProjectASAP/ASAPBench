# `aqpbm-core` Harness Module Design

The `harness` module of `aqpbm-core` (`aqpbm_core::harness`) measures an
engine under test (an in-process planner and executor, an external server
such as ClickHouse, or a fake) under one measurement protocol. The engine never times itself: the harness feeds it
data, asks it for answers and reads the clocks around every call.

Example: the fake engine answers `sum_over_time(probe[10s])` over the
left-open window `(t - 10 s, t]`. One arm of that workload under the default
protocol installs the arm 6 times (1 warm-up + 5 measured runs), ingests each
refresh chunk into every install as one protocol job, and records per job the
5 measured samples and their median. Ingesting 1,000 samples at 50 ns per
sample plus 10 µs per call records 60,000 ns.

`aqpbm-core` with `default-features = false` depends on no sketch library,
no polars, no CLI crate and no planner (`aqpbm-core/tests/dependencies.rs`
checks this), so an engine adapter outside this workspace can depend on it.
The harness reuses core's clocks (`metrics::ThreadCpuTime` for the calling
thread, `metrics::CpuTimeSampler` for the process). Its run records are per
engine arm; core's `benchmark_result` records stay per sketch.

## Components

| Module (`aqpbm_core::harness::…`) | What it holds |
|---|---|
| `engine` | The traits an engine implements (`EngineUnderTest`, `InstalledArm`, `Calibratable`, `SampleWriter`) and the records it exchanges with the harness (`StepReport`, `Answers`, `Footprint`, ...). Write throughput is built on `InstalledArm::sample_writers`, which returns `None` unless the engine overrides it. |
| `protocol` | The clocks, pinning, the idle check, `Protocol::run_job`, `measure_sizes`, the median and the noise band. |
| `arm_run` | `run_arm`: one arm of one workload under the protocol. |
| `data`, `data_stats` | Workload data as `aqpbm-datagen` descriptions, cut into refresh chunks; per-metric statistics (series count, sample interval, distinct label values, value range and sign). |
| `fit` | Relative-weighted least squares over named cost constants, and leave-one-setting-out validation. |
| `error_quantiles` | Error quantiles and the worst accuracy curve over merge counts. Core's `accuracy` comparators produce the per-trial errors it takes. |
| `machine`, `records`, `run_directory` | The machine key, the JSON records of a run, and the run directory they are written to. |
| `gate`, `sweep` | The gate verdict (selected arm against exact) and sweep arithmetic (regret, ranking agreement). |
| `fake`, `conformance` | A deterministic fake engine on a fake clock, and the checks every engine adapter must pass. |
| `benchmark_external` | Engine runs over one run directory (`asapbench system-bench periodic-queries`), and the report that joins them. |
| `one_shot`, `one_shot_report`, `query_arrival_rates` | One-shot queries: the `OneShotQueryEngine` trait, `run_one_shot_queries`, open-loop queries at arrival rates, and the report that compares each arm with the truth and the baselines. |
| `write_throughput` | `run_write_throughput` and `run_write_throughput_of_files`: concurrent sample writers (generated or recorded data files) against one engine, acknowledged samples per second, and optional write-to-visible delay probing. |
| `schedule`, `schedule_yaml`, `prepared_data`, `scheduled_run`, `scheduled_compare` | Open-loop request schedules (JSONL or YAML), time-ordered prepared data, scheduled replay, and request-by-request comparison. |
| `series_fidelity` | Series-level fidelity metrics used by `periodic-report` and `compare-scheduled`. |
| `cgroup`, `cpu_frequency`, `cpu_and_memory_over_time`, `cpu_by_thread_name`, `server_machines` | CPU and memory of a server in its own cgroup v2 group (local or over SSH), periodic CPU and memory sampling, per-thread-name CPU splitting, and holding a CPU frequency governor during a run. |

## The measurement protocol

One job is one step (a refresh chunk, an evaluation, or one calibration size)
measured `measured_runs` times:

1. Refuse an even or zero run count, and a core outside the process's allowed
   set (read once, before the harness pins any thread).
2. Check that the core is idle: busy at most `max_core_busy_fraction` (10%)
   over one `/proc/stat` sampling interval (100 ms). Consecutive jobs share a
   sample: a job's after-sample is the next job's before-sample.
3. Pin the calling thread to the core, run the warm-up calls, then time each
   measured call: CPU clocks, then wall clock, before the call; wall clock,
   then CPU clocks, after it.
4. Sample the core again and mark the job if it turned busy.
5. The median is the sample in the middle by the engine's CPU.

The engine's CPU is read where its `cpu_accounting()` says
(`MeasurementClocks::clock_for` picks the clock):

- `CallingThread` (in-process): the calling thread's CPU clock; the median is
  over thread CPU.
- `Processes(pids)` (the ASAPQuery precompute engine): the servers' own CPU,
  never the harness process's, at µs or ns resolution. When every pid is in
  one cgroup v2 group of its own (not the harness's, not the root), the
  group's `cpu.stat` `usage_usec`, which also counts exited threads and
  children; otherwise the sum of `/proc/<pid>/task/*/schedstat` (ns on CPU of
  the live threads). A pid that is missing or a zombie fails the job. The
  median is over process CPU.
- `Cgroup(CgroupSource)` (ClickHouse; VictoriaMetrics, ASAPQuery and ASAPQuery-backend
  when given a cgroup): a server in its own cgroup v2 group, read on this
  host or over SSH on the server host. CPU is the group's `cpu.stat`
  `usage_usec`. A reading whose `nr_throttled` grew since the baseline fails
  the job, because a CPU quota stopped the server. The median is over
  process CPU.
- `NotMeasured` (VictoriaMetrics, ASAPQuery and ASAPQuery-backend without a cgroup):
  wall clock only; CPU reads 0.

`run_arm` holds `warmup_runs + measured_runs` installs at once (6× one arm's
memory by default), so that each step is one job whose k-th call goes to
install k and every measured ingest is a first ingest. An engine whose
`holds_one_install_at_a_time()` is true (the VictoriaMetrics, ASAPQuery and
ASAPQuery-backend servers) instead runs the arm once per run, one install at a time. Each call's answers
are moved out of the timed call and freed after the job; the answers of the
last run are recorded.

## Calibration and fitting

An engine with a cost model implements `Calibratable`: one `CostTarget` per
constant, a closure per size that runs the operator and returns the units it
processed, and `charged_units`, the units its own cost model charges.
`measure_sizes` runs each size as one protocol job and returns one
`FitPoint { setting: size, terms: [units, 1], measured: median CPU }`;
`fit_constants` fits the constants and `leave_one_setting_out` validates
them on held-out settings. The conformance kit checks that the closure's
units match `charged_units`.

## Code interface

```rust
pub trait EngineUnderTest {
    fn description(&self) -> EngineDescription;
    fn cpu_accounting(&self) -> CpuAccounting;
    fn install(&self, workload: &WorkloadSpec, arm: &ArmSpec) -> Result<Box<dyn InstalledArm>, EngineError>;
    fn calibration(&mut self) -> Option<&mut dyn Calibratable> { None }
    fn holds_one_install_at_a_time(&self) -> bool { false }
}

impl Protocol {
    pub fn run_job(&self, core: impl Into<Option<usize>>, probe: &mut dyn LoadProbe, clock: &EngineClock,
        job: &mut dyn FnMut() -> Result<StepReport, EngineError>) -> Result<JobRecord, ProtocolError>;
}

pub fn run_arm(engine: &dyn EngineUnderTest, workload: &WorkloadSpec, data_root: &Path,
    prepared: &PreparedDataLocation, arm: &ArmSpec, schedule: &ArmSchedule, protocol: &Protocol,
    core: impl Into<Option<usize>>, probe: &mut dyn LoadProbe,
    clocks: &MeasurementClocks) -> Result<ArmResult, ArmRunError>;

pub fn measure_sizes(protocol: &Protocol, core: impl Into<Option<usize>>, probe: &mut dyn LoadProbe,
    clock: &EngineClock, sizes: &[u64], run: &mut dyn FnMut(u64) -> Result<u64, EngineError>)
    -> Result<Vec<FitPoint>, ProtocolError>;

pub fn check(engine: &mut dyn EngineUnderTest, clocks: &MeasurementClocks)
    -> Result<ConformanceReport, Vec<ConformanceFailure>>;
```

A run directory is
`<root>/runs/<machine key>/<UTC>-<subcommand>-<label>/` with `run.json`,
`workloads/`, `data/<metric>.datagen.json`, `plans/`,
`results/<engine>/<workload>__<arm>.json` (one-shot queries:
`<workload>__<arm>.one-shot.json`) and `status.log`; an existing directory or result file is never overwritten.
`asapbench system-bench periodic-queries` also writes
`results/<engine>/<workload>__<arm>.cell.json` per cell and
`results/<engine>/engine-run-<UTC>.json` per run; write throughput appends to
`results/<engine>/write-throughput.jsonl`.
The reports write their files at the root of the run directory, replacing
earlier ones: `summary.csv`, `summary.md`, `accuracy.csv`, `scores.csv` and `fidelity.csv`
(`periodic-report`), and `one-shot-summary.csv`, `one-shot-summary.md` and
`one-shot-tables.csv` (`one-shot-report`), plus `cpu-and-memory-over-time.csv` when sampled.
