//! `aqpbm-core` — the benchmark framework: everything needed to measure *a*
//! sketch, nothing that knows *which* sketches exist. See `docs/aqpbm-core.md`.
//! Hand a sketch's primed closures to [`measure()`](fn@measure); it times them.
//! To measure a whole engine (a planner and executor, or an external server)
//! instead of one sketch, see [`harness`] (`docs/aqpbm-core-harness.md`).

pub mod accuracy;
pub mod benchmark_result;
pub mod error;
pub mod harness;
pub mod measure;
pub mod metrics;
pub mod settings;

// The generator is its own crate: independent product surface, no knowledge of
// sketches, and no file format — it hands back in-memory columns.
// Re-exported so callers find it here.
pub use accuracy::GroundTruth;
pub use aqpbm_datagen::{
    ColumnData, ColumnItem, ColumnSpec, DataDistribution, DataGenError, GeneratedTable, KeyOffset,
    NormalParameter, ParetoParameter, StringOpts, TableDescription, UniformParameter,
    ZipfParameter, RULE_MONOTONIC_INCREASE, RULE_NONE,
};
pub use benchmark_result::{
    BenchReport, BenchSection, CpuTime, ExternalWorkload, InsertMetrics, LatencySummary,
    MergeMetrics, MergeSplit, MergedRecord, Mode, PrepareMetrics, QueryMetrics, Record, RunStats,
    Source, TrialMode, WorkloadDescription, SCHEMA_VERSION,
};
pub use error::RunError;
pub use measure::{
    measure, record_calls, runs_for, MeasureConfig, Measurement, Pass, Report, RunOutcome,
    DEFAULT_MAX_CORE_BUSY_FRACTION, MIN_MERGE_SHARDS,
};
pub use metrics::{LatencyRecorder, LatencySnapshot, MetricsMask, RunMetrics};
