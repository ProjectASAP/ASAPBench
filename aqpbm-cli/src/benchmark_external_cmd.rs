//! `asapbench system-bench`: run one system over a run directory, or join
//! every system run's cells into the report.
//!
//! Example: `asapbench system-bench periodic-queries --run-directory R --system fake`, then
//! `asapbench system-bench periodic-report --run-directory R --truth fake/v1`.

use std::collections::BTreeMap;
use std::path::PathBuf;

use anyhow::{bail, Context, Result};
use aqpbm_core::harness::benchmark_external::{
    check_dialects, read_workloads, report, run_engine, write_report, EngineRunSetup, ReportTruth,
};
use aqpbm_core::harness::cpu_frequency::{governors, HeldGovernor, LINUX_CPU_ROOT};
use aqpbm_core::harness::data::PreparedDataLocation;
use aqpbm_core::harness::engine::WorkloadSpec;
use aqpbm_core::harness::engine::{ArmSpec, CpuAccounting};
use aqpbm_core::harness::machine::MachineDescription;
use aqpbm_core::harness::one_shot::{
    run_one_shot_queries, OneShotSchedule, OneShotSetup, LINUX_DROP_CACHES,
};
use aqpbm_core::harness::one_shot_report::{
    one_shot_report, write_one_shot_report, ConfigurationName,
};
use aqpbm_core::harness::prepared_data::writer_shares;
use aqpbm_core::harness::protocol::{
    load_probe_for, MeasurementClocks, OsCpuClock, ProcessCpuFiles, Protocol,
};
use aqpbm_core::harness::query_arrival_rates::{
    default_after_a_rate_not_kept, default_arrival_times, default_backlog_growth_limit_fraction,
    default_harness_late_limit_ms, default_measure_seconds, default_query_order, default_senders,
    default_warmup_seconds, run_arrival_rates, AfterARateNotKept, ArrivalSettings, ArrivalTimes,
    QueryOrder,
};
use aqpbm_core::harness::run_directory::RunDirectory;
use aqpbm_core::harness::schedule::{CallGraph, ScheduledRunSettings, WrittenThrough};
use aqpbm_core::harness::scheduled_run::check_write_batching;
use aqpbm_core::harness::series_fidelity::SeriesMissingPoints;
use aqpbm_core::harness::write_throughput::{
    run_write_throughput, run_write_throughput_of_files, VisibilityProbe, WriteLoad,
};
use clap::builder::{PossibleValuesParser, TypedValueParser};
use clap::Parser;
use system_bench::engines_external::server_cgroup::check_cpu_and_memory;
use system_bench::registry::{
    self, OneShotQueries, PeriodicQueries, SystemOptions, WriteThroughput,
};

const SERIES_MISSING_POINTS_HELP: &str = "How series fidelity takes a series that lacks a point on either side: drop-series leaves it unscored, as calculate_fidelity.py does; drop-points scores it on the points both sides answered (l1 and l2 sum over those points alone), and a query's values are the mean over its scored series. truth_points and answered_points are given either way";

fn series_missing_points() -> impl TypedValueParser<Value = SeriesMissingPoints> {
    let settings = [
        SeriesMissingPoints::DropSeries,
        SeriesMissingPoints::DropPoints,
    ];
    PossibleValuesParser::new(settings.map(SeriesMissingPoints::name)).map(move |name| {
        settings
            .into_iter()
            .find(|setting| setting.name() == name)
            .expect("a listed value")
    })
}

#[derive(Parser, Debug)]
#[command(next_line_help = true)]
pub struct CompareScheduledArgs {
    #[arg(
        long,
        help = "The reference run's <workload>__<arm>.requests.jsonl.zst"
    )]
    pub reference: PathBuf,
    #[arg(
        long,
        required = true,
        help = "The candidate run's <workload>__<arm>.requests.jsonl.zst; give it once per part when the candidate ran its queries in parts"
    )]
    pub candidate: Vec<PathBuf>,
    #[arg(
        long,
        help = "JSON object from query to why the candidate did not answer it. With it, the candidate files are parts that each answered some of the reference's requests, matched by index; a request no part answered counts as failed with the reason given for its query"
    )]
    pub not_answered: Option<PathBuf>,
    #[arg(
        long,
        value_delimiter = ',',
        allow_hyphen_values = true,
        default_values_t = aqpbm_core::harness::scheduled_compare::QUERY_DATA_AGE_BOUNDS_MS,
        help = "Increasing bounds, in ms, that split requests by how far their query's end is behind their send time; each group gets its own agreement in by_query_data_age"
    )]
    pub query_data_age_bounds_ms: Vec<i64>,
    #[arg(
        long,
        default_value = SeriesMissingPoints::DropSeries.name(),
        value_parser = series_missing_points(),
        help = SERIES_MISSING_POINTS_HELP
    )]
    pub series_missing_points: SeriesMissingPoints,
    #[arg(
        long,
        help = "Directory that gets <name>.comparison.json, <name>.queries.json and <name>.compared.jsonl.zst"
    )]
    pub output_directory: PathBuf,
    #[arg(long, help = "The name the written files start with")]
    pub name: String,
}

#[derive(Parser, Debug)]
#[command(
    after_help = "The system's own options are listed by asapbench system-bench systems <name>, and shown in this help when --system <name or system file> is given"
)]
pub struct PeriodicQueriesArgs {
    /// The run directory: workloads/, plans/<arm>/, results/.
    #[arg(long)]
    pub run_directory: PathBuf,
    /// The system: a system file (YAML, such as systems/clickhouse.yaml),
    /// whose fields become this system's options, which options given after it
    /// override; or a name: `fake` (the harness's own fake engine),
    /// `clickhouse`, `victoriametrics` or `asapquery-backend`.
    #[arg(long)]
    pub system: String,
    /// Only these arms (repeatable); every arm under plans/ by default.
    #[arg(long = "arm")]
    pub arms: Vec<String>,
    #[arg(
        long = "workload",
        help = "Only this workload of the run directory's workloads/, by name (repeatable); every workload by default"
    )]
    pub workloads: Vec<String>,
    #[arg(
        long,
        default_value = "0",
        value_parser = parse_core,
        help = "The core the harness pins each step to, or none: do not pin; the idle check then watches only an external server's cores"
    )]
    pub core: CoreChoice,
    #[arg(
        long,
        help = "A CPU frequency governor held on every CPU during the measurement and restored afterwards, for example performance; needs root; omitted: the governor is left as it is"
    )]
    pub cpu_frequency_governor: Option<String>,
    /// Runs discarded before measuring, per step.
    #[arg(long, default_value_t = Protocol::default().warmup_runs)]
    pub warmup_runs: u32,
    /// Runs measured per step; odd.
    #[arg(long, default_value_t = Protocol::default().measured_runs)]
    pub runs: u32,
    /// A core busier than this fraction before a step refuses it.
    #[arg(long, default_value_t = Protocol::default().max_core_busy_fraction)]
    pub max_core_busy: f64,
    #[arg(
        long,
        env = "ASAP_DATASETS",
        default_value = "datasets",
        help = "Directory that imported tables' dataset paths are relative to"
    )]
    pub data_root: PathBuf,
    #[arg(
        long,
        help = "Directory that asapbench prepare-data wrote the data files' time-ordered copies to; default $ASAPBENCH_PREPARED_ROOT, else <data-root>/.asapbench-prepared"
    )]
    pub prepared_root: Option<PathBuf>,
    #[arg(
        long,
        help = "The --block-samples asapbench prepare-data was given, so its copies are found rather than prepared again; default that command's default"
    )]
    pub block_samples: Option<usize>,
    #[arg(
        long,
        value_enum,
        default_value_t = WrittenThroughChoice::SendTime,
        help = "A workload with a schedule: before each request, write data through its send time (minus --written-through-lag-ms), or write all data before the first request"
    )]
    pub written_through: WrittenThroughChoice,
    #[arg(
        long,
        default_value_t = 0,
        allow_negative_numbers = true,
        help = "A workload with a schedule and --written-through send-time: data is written through this many ms before each send time"
    )]
    pub written_through_lag_ms: i64,
    #[arg(
        long,
        help = "Run the workload's time this many times faster than it passed: a workload with a schedule sends each request no earlier than its send time after the first divided by this, and writes its data on the same clock; a workload without a schedule has its data replayed at this many times its own rate (systems victoriametrics and asapquery-backend), each step's queries asked once its data is written. Omitted: requests are sent as soon as the previous one is answered, and data is written as fast as the system accepts"
    )]
    pub speed: Option<f64>,
    #[arg(
        long,
        default_value_t = ScheduledRunSettings::default().senders,
        help = "A workload with a schedule: requests in flight at once; more than 1 sends at the schedule's times (needs --speed, unless --written-through data-end, where omitting it sends every request as soon as a sender is free) and reports latency and server totals per second instead of each request's server CPU"
    )]
    pub senders: usize,
    #[arg(
        long,
        default_value_t = ScheduledRunSettings::default().idle_check_interval_ms,
        help = "A workload with a schedule: check that the server's core is idle once every this many ms; 0 never checks"
    )]
    pub idle_check_interval_ms: u64,
    #[arg(
        long,
        default_value_t = ScheduledRunSettings::default().samples_per_write,
        help = "A workload with a schedule: the most samples one write sends"
    )]
    pub samples_per_write: usize,
    #[arg(
        long,
        default_value_t = ScheduledRunSettings::default().harness_late_limit_ms,
        help = "A workload with a schedule and more than one sender: the run kept its own time when the 99th percentile of how late the harness itself sent its writes, and that of its requests, beyond what the server held them up, are each at most this many ms; past it the run is marked as not having kept time"
    )]
    pub harness_late_limit_ms: f64,
    #[arg(
        long,
        default_value_t = ScheduledRunSettings::default().flush_each_write,
        action = clap::ArgAction::Set,
        help = "A workload with a schedule: make each write searchable before the next step (an engine without a flush does nothing); false makes the data written before the first request searchable once, and leaves later writes to the engine"
    )]
    pub flush_each_write: bool,
    #[arg(
        long,
        default_value_t = ScheduledRunSettings::default().write_batch_samples,
        help = "A workload with a schedule and more than one sender: after the first request, write as soon as this many samples are due"
    )]
    pub write_batch_samples: usize,
    #[arg(
        long,
        default_value_t = ScheduledRunSettings::default().write_flush_interval_ms,
        help = "A workload with a schedule and more than one sender: after the first request, write at the latest this many ms after the earliest unwritten data came due"
    )]
    pub write_flush_interval_ms: u64,
    #[arg(
        long,
        default_value_t = ScheduledRunSettings::default().users,
        help = "A workload with a schedule, with --speed: this many simulated users each send every request; user u of N sends its copy u/N of the query's period later than user 0, for the same evaluation time"
    )]
    pub users: usize,
    #[arg(
        long,
        default_value_t = ScheduledRunSettings::default().pause_after_first_write_ms,
        help = "A workload with a schedule: wait this many ms after writing the data due before the first request, which is much at once, so that a system can finish taking it in; the same for every system"
    )]
    pub pause_after_first_write_ms: u64,
    #[arg(
        long = "network-interface",
        help = "A workload with a schedule: a network interface of this host, such as eth1, whose received and sent bytes are read from /proc/net/dev at the run's start and end, and every second with more than one sender (repeatable); omitted reads none"
    )]
    pub network_interfaces: Vec<String>,
    #[arg(
        long,
        value_name = "frame-pointers|unwind-tables",
        value_parser = call_graph,
        help = "A workload with a schedule: sample the server's CPU with perf from the first request to the last and draw a flame graph of each component (<workload>__<arm>.<component>.flame-graph.svg, and the stacks it draws in .stacks.txt); the value is how perf finds a function's callers: frame-pointers for a Go program, unwind-tables for a Rust release build. Needs a server on this host, perf, and kernel.perf_event_paranoid at most 0. Sampling costs CPU time, so do not compare such a run's numbers"
    )]
    pub flame_graphs: Option<CallGraph>,
    #[arg(
        long,
        value_parser = clap::value_parser!(u64).range(1..),
        help = "Sample the CPU and memory of the system under test once every this many milliseconds while it is measured, for example 1000, and record the samples (time, CPU seconds and cores used in each interval, memory in bytes) and their summary (CPU seconds, mean, median, 95th and 99th percentile and peak cores, median, percentiles and peak memory) with the result; read where cpu_and_memory says (a control group, here or over SSH, process ids, or the processes the adapter starts); omitted: no samples"
    )]
    pub cpu_and_memory_sample_interval_ms: Option<u64>,
    #[arg(
        long,
        help = "The machine's memory type recorded in the result, for example Registered-DDR4; omitted: read from the EDAC DIMM types, else unknown-memory"
    )]
    pub memory_type: Option<String>,
    #[command(flatten)]
    pub systems: SystemOptions<PeriodicQueries>,
}

#[derive(
    clap::ValueEnum, Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "kebab-case")]
pub enum WrittenThroughChoice {
    SendTime,
    DataEnd,
}

#[derive(Parser, Debug)]
#[command(
    next_line_help = true,
    after_help = "The system's own options are listed by asapbench system-bench systems <name>, and shown in this help when --system <name or system file> is given"
)]
pub struct WriteThroughputArgs {
    #[arg(
        long,
        help = "The run directory: the workload is read from its workloads/, and the result is appended to results/<system>/write-throughput.jsonl"
    )]
    pub run_directory: PathBuf,
    #[arg(
        long,
        help = "The system to load: a system file (YAML), whose fields become this system's options, which options given after it override; or a name: asapquery-precompute-engine or victoriametrics"
    )]
    pub system: String,
    #[arg(
        long,
        help = "The workload whose series are written, by name: the run directory holds it as workloads/<name>.json"
    )]
    pub workload: String,
    #[arg(
        long,
        default_value = "write-only",
        help = "The arm name the result is recorded under"
    )]
    pub arm: String,
    #[arg(
        long,
        help = "How many writers write at the same time, each with one request in flight, for example 16"
    )]
    pub writers: usize,
    #[arg(
        long,
        default_value_t = 2000,
        help = "At most this many samples in one Remote Write request"
    )]
    pub samples_per_request: usize,
    #[arg(
        long,
        help = "The rate all writers together aim for, in samples per second, for example 500000; omitted: write as fast as the engine acknowledges"
    )]
    pub target_samples_per_second: Option<f64>,
    #[arg(
        long,
        help = "How far a writer may run ahead of the slowest writer, in milliseconds of event time, for example 2000; keep it below the engine's allowed lateness, or the engine drops the slowest writer's samples while acknowledging them"
    )]
    pub max_event_time_lead_ms: u64,
    #[arg(
        long,
        default_value_t = 15,
        help = "How long the writers write before the measurement starts, in seconds"
    )]
    pub warmup_seconds: u64,
    #[arg(
        long,
        default_value_t = 30,
        help = "How long the measurement lasts, in seconds"
    )]
    pub measure_seconds: u64,
    #[arg(
        long,
        default_value_t = 10,
        help = "How long the writers have after the measurement to finish their requests in flight, in seconds; a writer still running then fails the measurement"
    )]
    pub stop_grace_seconds: u64,
    #[arg(
        long,
        value_parser = clap::value_parser!(u64).range(1..),
        help = "Sample the CPU and memory of the system under test once every this many milliseconds while it is measured, for example 1000, and record the samples (time, CPU seconds and cores used in each interval, memory in bytes) and their summary (CPU seconds, mean, median, 95th and 99th percentile and peak cores, median, percentiles and peak memory) with the result; read where cpu_and_memory says (a control group, here or over SSH, process ids, or the processes the adapter starts); omitted: no samples"
    )]
    pub cpu_and_memory_sample_interval_ms: Option<u64>,
    #[arg(
        long,
        help = "Measure the delay from written to visible in query answers, asking every this many milliseconds, for example 100: during the measurement, each time the writers together have every sample up to a time acknowledged, ask the system count(count_over_time({__name__=~\"<the workload's metrics>\"}[<half the sample interval>])) at that time until it counts every series of the workload; the delay of that time is from the last acknowledgment to the sending of the first request that counts them all, and the result records each time asked with its delay, and the count, median, p95, p99 and maximum of the delays; the requests add load to the system; omitted: not measured"
    )]
    pub visibility_probe_interval_ms: Option<u64>,
    #[arg(
        long,
        requires = "visibility_probe_interval_ms",
        help = "How long the visibility probe asks about one time before it counts the time as not visible, in milliseconds from its last acknowledgment [default: 30000]"
    )]
    pub visibility_timeout_ms: Option<u64>,
    #[arg(
        long,
        help = "A CPU frequency governor held on every CPU during the measurement and restored afterwards, for example performance; needs root; omitted: the governor is left as it is"
    )]
    pub cpu_frequency_governor: Option<String>,
    #[arg(
        long,
        help = "The machine's memory type recorded in the result, for example Registered-DDR4; omitted: read from the EDAC DIMM types, else unknown-memory"
    )]
    pub memory_type: Option<String>,
    #[arg(
        long,
        env = "ASAP_DATASETS",
        default_value = "datasets",
        help = "Directory that the paths of the workload's data files are relative to"
    )]
    pub data_root: PathBuf,
    #[arg(
        long,
        help = "Directory that holds the data files' time-ordered copies; default $ASAPBENCH_PREPARED_ROOT, else <data-root>/.asapbench-prepared; the copy split by writer goes under <run directory>/prepared-data"
    )]
    pub prepared_root: Option<PathBuf>,
    #[command(flatten)]
    pub systems: SystemOptions<WriteThroughput>,
}

#[derive(Parser, Debug)]
#[command(
    after_help = "The system's own options are listed by asapbench system-bench systems <name>, and shown in this help when --system <name or system file> is given"
)]
pub struct OneShotQueriesArgs {
    #[arg(
        long,
        help = "The run directory: the workload is read from its workloads/, and the result is written under results/<system>/"
    )]
    pub run_directory: PathBuf,
    #[arg(
        long,
        help = "The system to run the queries on: a system file (YAML, such as systems/duckdb.yaml), whose fields become this system's options, which options given after it override; or a name: duckdb, clickhouse, pilotdb, postgresql or druid"
    )]
    pub system: String,
    #[arg(
        long,
        help = "The workload whose one-shot queries run, by name: the run directory holds it as workloads/<name>.json"
    )]
    pub workload: String,
    #[arg(
        long,
        help = "The name the result is written under, as results/<system>/<workload>__<arm>.one-shot.json, for example exact; letters, digits, '.', '-' and '_'"
    )]
    pub arm: String,
    #[arg(
        long = "query",
        help = "Run only the query with this id in the workload, for example q1 (repeatable); every query by default"
    )]
    pub queries: Vec<String>,
    #[arg(
        long,
        help = "Run only the queries that have a text in this variant of the workload, with that text, for example approximate; every query with its plain text by default"
    )]
    pub query_variant: Option<String>,
    #[arg(
        long,
        default_value_t = 3,
        help = "How many times each query runs, for example 6 for one first run and 5 warm runs"
    )]
    pub runs: u32,
    #[arg(
        long,
        help = "Before each query's first run, restart a server engine with its restart command and drop the page cache of the machine the server's control group is read on (this one, or over SSH with --server-ssh-host), as ClickBench's cold runs; needs root there"
    )]
    pub cold_first_run: bool,
    #[arg(
        long,
        default_value = LINUX_DROP_CACHES,
        help = "The file that 3 is written to, to drop the page cache before a cold first run"
    )]
    pub drop_caches_file: PathBuf,
    #[arg(
        long,
        help = "The directory that holds each table's source file, named by the workload's file_name, for loading a table the system does not hold yet, for example /data/clickbench"
    )]
    pub table_files_directory: Option<PathBuf>,
    #[arg(
        long,
        value_parser = clap::value_parser!(u64).range(1..),
        help = "Sample the CPU and memory of the system under test once every this many milliseconds while it is measured, for example 1000, and record the samples (time, CPU seconds and cores used in each interval, memory in bytes) and their summary (CPU seconds, mean, median, 95th and 99th percentile and peak cores, median, percentiles and peak memory) with the result; read where cpu_and_memory says (a control group, here or over SSH, process ids, or the processes the adapter starts); omitted: no samples"
    )]
    pub cpu_and_memory_sample_interval_ms: Option<u64>,
    #[arg(
        long,
        help = "A CPU frequency governor held on every CPU during the run and restored afterwards, for example performance; needs root; omitted: the governor is left as it is"
    )]
    pub cpu_frequency_governor: Option<String>,
    #[arg(
        long,
        help = "The machine's memory type recorded in the result, for example Registered-DDR4; omitted: read from the EDAC DIMM types, else unknown-memory"
    )]
    pub memory_type: Option<String>,
    #[command(flatten)]
    pub arrivals: ArrivalArgs,
    #[command(flatten)]
    pub systems: SystemOptions<OneShotQueries>,
}

fn named<T: serde::de::DeserializeOwned>(text: &str) -> Result<T, String> {
    serde_json::from_value(serde_json::Value::String(text.to_string()))
        .map_err(|error| error.to_string())
}

#[derive(clap::Args, Debug, Clone)]
pub struct ArrivalArgs {
    #[arg(
        long = "arrival-rates-per-second",
        value_delimiter = ',',
        help = "After the runs one at a time, send the queries that succeeded at each of these rates in turn, in queries per second, rising, for example 0.5,1,2,4; each query is sent at its planned time whether or not earlier ones are answered, and results/<system>/<workload>__<arm>.arrival-rates.json says how fast they were answered and which rates the system kept up with; clickhouse and druid only; omitted: no arrival rates"
    )]
    pub rates_per_second: Vec<f64>,
    #[arg(
        long = "arrival-senders",
        default_value_t = default_senders(),
        help = "The most queries unanswered at the system at once; a query that arrives when all senders wait for answers waits too, and its latency includes that"
    )]
    pub senders: usize,
    #[arg(
        long = "arrival-warmup-seconds",
        default_value_t = default_warmup_seconds(),
        help = "How long queries are sent at each rate before it is measured, in seconds"
    )]
    pub warmup_seconds: f64,
    #[arg(
        long = "arrival-measure-seconds",
        default_value_t = default_measure_seconds(),
        help = "How long each rate is measured, in seconds; the lowest rate must hold at least one arrival of every query"
    )]
    pub measure_seconds: f64,
    #[arg(
        long = "arrival-times",
        value_parser = named::<ArrivalTimes>,
        default_value_t = default_arrival_times(),
        help = "evenly-spaced (every 1/rate seconds) or poisson (independent exponential gaps with that mean)"
    )]
    pub arrival_times: ArrivalTimes,
    #[arg(
        long = "arrival-query-order",
        value_parser = named::<QueryOrder>,
        default_value_t = default_query_order(),
        help = "shuffled (every query once in each cycle, in a new order each time) or listed (the workload's order)"
    )]
    pub query_order: QueryOrder,
    #[arg(
        long = "arrival-seed",
        default_value_t = 0,
        help = "The seed of the arrival times and the query order; arms with the same queries, rates and seed get the same arrivals"
    )]
    pub seed: u64,
    #[arg(
        long = "after-a-rate-not-kept",
        value_parser = named::<AfterARateNotKept>,
        default_value_t = default_after_a_rate_not_kept(),
        help = "stop (leave out the higher rates) or continue"
    )]
    pub after_a_rate_not_kept: AfterARateNotKept,
    #[arg(
        long = "backlog-growth-limit-fraction",
        default_value_t = default_backlog_growth_limit_fraction(),
        help = "The system keeps up with a rate when no query fails and the unanswered queries grow during the measurement by at most this fraction of the arrivals (never less than one query)"
    )]
    pub backlog_growth_limit_fraction: f64,
    #[arg(
        long = "arrival-latency-limit-ms",
        help = "A rate is also not kept when the 99th percentile of the latency from the planned arrival is above this; omitted: no limit"
    )]
    pub latency_limit_ms: Option<f64>,
    #[arg(
        long = "arrival-harness-late-limit-ms",
        default_value_t = default_harness_late_limit_ms(),
        help = "A rate at which the 99th percentile of the benchmark's own delay in handing over a query is above this is not counted as kept"
    )]
    pub harness_late_limit_ms: f64,
}

impl ArrivalArgs {
    fn settings(&self) -> Option<ArrivalSettings> {
        (!self.rates_per_second.is_empty()).then(|| ArrivalSettings {
            rates_per_second: self.rates_per_second.clone(),
            senders: self.senders,
            warmup_seconds: self.warmup_seconds,
            measure_seconds: self.measure_seconds,
            arrival_times: self.arrival_times,
            query_order: self.query_order,
            seed: self.seed,
            after_a_rate_not_kept: self.after_a_rate_not_kept,
            backlog_growth_limit_fraction: self.backlog_growth_limit_fraction,
            latency_limit_ms: self.latency_limit_ms,
            harness_late_limit_ms: self.harness_late_limit_ms,
        })
    }
}

pub fn arrival_flags(arrivals: &ArrivalSettings) -> Vec<String> {
    let rates: Vec<String> = arrivals
        .rates_per_second
        .iter()
        .map(f64::to_string)
        .collect();
    let mut flags = vec![
        format!("--arrival-rates-per-second={}", rates.join(",")),
        format!("--arrival-senders={}", arrivals.senders),
        format!("--arrival-warmup-seconds={}", arrivals.warmup_seconds),
        format!("--arrival-measure-seconds={}", arrivals.measure_seconds),
        format!("--arrival-times={}", arrivals.arrival_times),
        format!("--arrival-query-order={}", arrivals.query_order),
        format!("--arrival-seed={}", arrivals.seed),
        format!("--after-a-rate-not-kept={}", arrivals.after_a_rate_not_kept),
        format!(
            "--backlog-growth-limit-fraction={}",
            arrivals.backlog_growth_limit_fraction
        ),
        format!(
            "--arrival-harness-late-limit-ms={}",
            arrivals.harness_late_limit_ms
        ),
    ];
    if let Some(limit) = arrivals.latency_limit_ms {
        flags.push(format!("--arrival-latency-limit-ms={limit}"));
    }
    flags
}

#[derive(Parser, Debug)]
pub struct OneShotReportArgs {
    #[arg(long)]
    pub run_directory: PathBuf,
    #[arg(long)]
    pub truth: Option<String>,
    #[arg(long = "baseline")]
    pub baselines: Vec<String>,
}

#[derive(Parser, Debug)]
pub struct PeriodicReportArgs {
    #[arg(long)]
    pub run_directory: PathBuf,
    /// What answers are compared with: `declared` (each query's declared
    /// statistic, computed from the workload's data) or the cells of
    /// `<system>/<arm>`.
    #[arg(long)]
    pub truth: String,
    #[arg(
        long,
        default_value = SeriesMissingPoints::DropSeries.name(),
        value_parser = series_missing_points(),
        help = SERIES_MISSING_POINTS_HELP
    )]
    pub series_missing_points: SeriesMissingPoints,
    #[arg(
        long,
        env = "ASAP_DATASETS",
        default_value = "datasets",
        help = "Directory that imported tables' dataset paths are relative to"
    )]
    pub data_root: PathBuf,
    #[arg(
        long,
        help = "Directory that asapbench prepare-data wrote the data files' time-ordered copies to; default $ASAPBENCH_PREPARED_ROOT, else <data-root>/.asapbench-prepared"
    )]
    pub prepared_root: Option<PathBuf>,
    #[arg(
        long,
        help = "The --block-samples asapbench prepare-data was given, so its copies are found rather than prepared again; default that command's default"
    )]
    pub block_samples: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CoreChoice(pub Option<usize>);

fn parse_core(text: &str) -> Result<CoreChoice, String> {
    if text == "none" {
        return Ok(CoreChoice(None));
    }
    text.parse()
        .map(|core| CoreChoice(Some(core)))
        .map_err(|_| format!("'{text}' is neither a core number nor none"))
}

pub fn holding_governor<T>(
    governor: Option<&str>,
    measure: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let cpu_root = std::path::Path::new(LINUX_CPU_ROOT);
    let held = governor
        .map(|governor| HeldGovernor::hold(cpu_root, governor))
        .transpose()?;
    if let Some(held) = &held {
        held.restore_on_interrupt_or_panic();
    }
    let measured = measure();
    let restored = held.map_or(Ok(()), HeldGovernor::restore);
    if let (Err(error), Err(_)) = (&restored, &measured) {
        eprintln!("restoring the CPU frequency governor: {error}");
    }
    let measured = measured?;
    restored?;
    Ok(measured)
}

pub fn compare_scheduled_cmd(args: CompareScheduledArgs) -> Result<()> {
    let comparison = match &args.not_answered {
        Some(path) => {
            let text = std::fs::read_to_string(path)
                .with_context(|| format!("reading {}", path.display()))?;
            let not_answered: BTreeMap<String, String> = serde_json::from_str(&text)
                .with_context(|| format!("parsing {}", path.display()))?;
            aqpbm_core::harness::scheduled_compare::compare_scheduled_parts(
                &args.reference,
                &args.candidate,
                &not_answered,
                &args.query_data_age_bounds_ms,
                args.series_missing_points,
                &args.output_directory,
                &args.name,
            )?
        }
        None => {
            let [candidate] = args.candidate.as_slice() else {
                bail!("several --candidate files are parts: say which queries no part answered with --not-answered");
            };
            aqpbm_core::harness::scheduled_compare::compare_scheduled(
                &args.reference,
                candidate,
                &args.query_data_age_bounds_ms,
                args.series_missing_points,
                &args.output_directory,
                &args.name,
            )?
        }
    };
    println!("{}", serde_json::to_string_pretty(&comparison)?);
    Ok(())
}

pub fn one_shot_queries_cmd(args: OneShotQueriesArgs) -> Result<()> {
    let run_directory = RunDirectory::open(&args.run_directory)?;
    let mut workloads = workloads(&run_directory)?;
    let Some(workload) = workloads.remove(&args.workload) else {
        bail!(
            "no workload {} under workloads/; known workloads: {}",
            args.workload,
            workloads.keys().cloned().collect::<Vec<_>>().join(", ")
        );
    };
    let Some(system) = registry::find::<OneShotQueries>(&args.system) else {
        bail!(
            "unknown system '{}' for one-shot queries; known systems: {}",
            args.system,
            registry::names::<OneShotQueries>().join(", ")
        );
    };
    let mut engine = (system.build)(&args.systems.matches)?;
    check_cpu_and_memory(
        &args.system,
        engine.cpu_accounting().is_some(),
        &args.systems.matches,
    )?;
    let schedule = OneShotSchedule {
        runs: args.runs,
        cold_first_run: args.cold_first_run,
        queries: args.queries.clone(),
        query_variant: args.query_variant.clone(),
    };
    let setup = OneShotSetup {
        configuration: &args.arm,
        schedule: &schedule,
        data_directory: args.table_files_directory.as_deref(),
        drop_caches: &args.drop_caches_file,
        cpu_and_memory_sample_interval_ms: args.cpu_and_memory_sample_interval_ms,
    };
    let arrivals = args.arrivals.settings();
    if let Some(arrivals) = &arrivals {
        if !system.arrival_rates {
            bail!(
                "{} answers one query at a time here, so it takes no queries at an arrival rate; systems that do: {}",
                args.system,
                registry::takes_arrival_rates().join(", ")
            );
        }
        if args.cold_first_run {
            bail!("--cold-first-run restarts the system for each query's first run; run it without --arrival-rates-per-second");
        }
        let dialect = engine.dialect();
        let answerable = workload
            .one_shot_queries
            .iter()
            .filter(|query| args.queries.is_empty() || args.queries.contains(&query.id))
            .filter(|query| {
                query
                    .sql_for(&dialect, args.query_variant.as_deref())
                    .is_some()
            })
            .count();
        arrivals
            .check_for_queries(answerable)
            .map_err(anyhow::Error::msg)?;
    }
    let machine = this_machine(args.memory_type.as_deref());
    let (mut result, at_rates) = holding_governor(args.cpu_frequency_governor.as_deref(), || {
        let in_effect = governors(std::path::Path::new(LINUX_CPU_ROOT)).unwrap_or_default();
        let progress = &mut |line: &str| eprintln!("{line}");
        let mut result = run_one_shot_queries(engine.as_mut(), &workload, &setup, progress)?;
        result.cpu_frequency_governors = in_effect.clone();
        let at_rates = arrivals
            .as_ref()
            .map(|arrivals| {
                run_arrival_rates(
                    engine.as_mut(),
                    &result,
                    arrivals,
                    args.cpu_and_memory_sample_interval_ms,
                    progress,
                )
            })
            .transpose()?
            .map(|(mut at_rates, records)| {
                at_rates.cpu_frequency_governors = in_effect;
                (at_rates, records)
            });
        Ok((result, at_rates))
    })?;
    result.harness_version = Some(system_bench::HARNESS_VERSION.to_string());
    result.machine = machine;
    if let Some((mut at_rates, records)) = at_rates {
        at_rates.harness_version = result.harness_version.clone();
        at_rates.machine = result.machine.clone();
        let path = run_directory.write_arrival_rates(&at_rates, &records)?;
        println!("{}", path.display());
    }
    let path = run_directory.write_one_shot(&result)?;
    println!("{}", path.display());
    Ok(())
}

pub fn one_shot_report_cmd(args: OneShotReportArgs) -> Result<()> {
    let run_directory = RunDirectory::open(&args.run_directory)?;
    let results = run_directory.read_one_shot_results()?;
    let truth = args
        .truth
        .as_deref()
        .map(ConfigurationName::parse)
        .transpose()
        .map_err(anyhow::Error::msg)?;
    let baselines = args
        .baselines
        .iter()
        .map(|baseline| ConfigurationName::parse(baseline))
        .collect::<Result<Vec<_>, _>>()
        .map_err(anyhow::Error::msg)?;
    let report =
        one_shot_report(&results, truth.as_ref(), &baselines).map_err(anyhow::Error::msg)?;
    write_one_shot_report(run_directory.path(), &report)?;
    print!("{}", report.summary_markdown());
    Ok(())
}

pub fn write_throughput_cmd(args: WriteThroughputArgs) -> Result<()> {
    let Some(system) = registry::find::<WriteThroughput>(&args.system) else {
        bail!(
            "unknown system '{}' for write throughput; known systems: {}",
            args.system,
            registry::names::<WriteThroughput>().join(", ")
        );
    };
    let engine = (system.build)(&args.systems.matches)?;
    check_cpu_and_memory(
        &args.system,
        !matches!(engine.cpu_accounting(), CpuAccounting::NotMeasured),
        &args.systems.matches,
    )?;
    let run_directory = RunDirectory::open(&args.run_directory)?;
    let mut workloads = workloads(&run_directory)?;
    let Some(workload) = workloads.remove(&args.workload) else {
        bail!(
            "no workload {} under workloads/; known workloads: {}",
            args.workload,
            workloads.keys().cloned().collect::<Vec<_>>().join(", ")
        );
    };
    let arm = ArmSpec {
        name: args.arm.clone(),
        raw_data_retained: true,
        engine_options: serde_json::json!({}),
    };
    let load = WriteLoad {
        writers: args.writers,
        samples_per_request: args.samples_per_request,
        target_samples_per_second: args.target_samples_per_second,
        max_event_time_lead_ms: args.max_event_time_lead_ms,
        warmup_ms: args.warmup_seconds * 1_000,
        measure_ms: args.measure_seconds * 1_000,
        stop_grace_ms: args.stop_grace_seconds * 1_000,
        visibility_probe: args
            .visibility_probe_interval_ms
            .map(|interval_ms| VisibilityProbe {
                interval_ms,
                timeout_ms: args.visibility_timeout_ms.unwrap_or(30_000),
            }),
    };
    let shares = (!workload.data_files.is_empty())
        .then(|| {
            writer_shares(
                &workload,
                &args.data_root,
                &PreparedDataLocation {
                    root: args.prepared_root.clone(),
                    ..PreparedDataLocation::default()
                },
                args.writers,
                &args.run_directory.join("prepared-data"),
            )
        })
        .transpose()?;
    let machine = this_machine(args.memory_type.as_deref());
    let mut result = holding_governor(args.cpu_frequency_governor.as_deref(), || {
        let in_effect = governors(std::path::Path::new(LINUX_CPU_ROOT)).unwrap_or_default();
        let clocks = MeasurementClocks::with_calling_thread(&OsCpuClock);
        let mut result = match shares {
            Some(shares) => run_write_throughput_of_files(
                engine.as_ref(),
                &workload,
                shares,
                &arm,
                &load,
                &clocks,
                args.cpu_and_memory_sample_interval_ms,
            )?,
            None => run_write_throughput(
                engine.as_ref(),
                &workload,
                &arm,
                &load,
                &clocks,
                args.cpu_and_memory_sample_interval_ms,
            )?,
        };
        result.cpu_frequency_governors = in_effect;
        Ok(result)
    })?;
    result.harness_version = Some(system_bench::HARNESS_VERSION.to_string());
    result.machine = machine;
    run_directory.append_write_throughput(&result)?;
    println!("{}", serde_json::to_string(&result)?);
    Ok(())
}

fn call_graph(name: &str) -> Result<CallGraph, String> {
    serde_json::from_value(name.into()).map_err(|error| error.to_string())
}

pub fn scheduled_settings(args: &PeriodicQueriesArgs) -> Result<ScheduledRunSettings> {
    let settings = ScheduledRunSettings {
        written_through: match args.written_through {
            WrittenThroughChoice::SendTime => WrittenThrough::SendTime {
                lag_ms: args.written_through_lag_ms,
            },
            WrittenThroughChoice::DataEnd => WrittenThrough::DataEnd,
        },
        speed: args.speed,
        senders: args.senders,
        users: args.users,
        flame_graphs: args.flame_graphs,
        idle_check_interval_ms: args.idle_check_interval_ms,
        samples_per_write: args.samples_per_write,
        harness_late_limit_ms: args.harness_late_limit_ms,
        flush_each_write: args.flush_each_write,
        write_batch_samples: args.write_batch_samples,
        write_flush_interval_ms: args.write_flush_interval_ms,
        pause_after_first_write_ms: args.pause_after_first_write_ms,
        network_interfaces: args.network_interfaces.clone(),
        cpu_and_memory_sample_interval_ms: args.cpu_and_memory_sample_interval_ms,
    };
    check_write_batching(&settings)?;
    Ok(settings)
}

pub fn periodic_queries_cmd(args: PeriodicQueriesArgs) -> Result<()> {
    let scheduled = scheduled_settings(&args)?;
    let protocol = Protocol {
        warmup_runs: args.warmup_runs,
        measured_runs: args.runs,
        max_core_busy_fraction: args.max_core_busy,
    };
    let Some(system) = registry::find::<PeriodicQueries>(&args.system) else {
        bail!(
            "unknown system '{}'; known systems: {}",
            args.system,
            registry::names::<PeriodicQueries>().join(", ")
        );
    };
    let run_directory = RunDirectory::open(&args.run_directory)?;
    check_speed_replays(&args, system, &workloads(&run_directory)?)?;
    let engine = (system.build)(&args.systems.matches, &protocol)?;
    check_cpu_and_memory(
        &args.system,
        !matches!(engine.cpu_accounting(), CpuAccounting::NotMeasured)
            || !engine.server_components().is_empty(),
        &args.systems.matches,
    )?;
    let clocks = MeasurementClocks::with_calling_thread(&OsCpuClock);
    // The idle check watches the server's cores for an external server, the
    // harness core for an in-process engine.
    let mut probe = match (engine.cpu_accounting(), args.core.0) {
        (CpuAccounting::CallingThread, None) => {
            Box::new(aqpbm_core::harness::protocol::NoIdleCheck) as Box<_>
        }
        (accounting, _) => load_probe_for(&accounting, &ProcessCpuFiles::os())?,
    };
    workloads(&run_directory)?;
    let only = (!args.arms.is_empty()).then_some(args.arms.as_slice());
    let only_workloads = (!args.workloads.is_empty()).then_some(args.workloads.as_slice());
    let cells = holding_governor(args.cpu_frequency_governor.as_deref(), || {
        Ok(run_engine(
            &run_directory,
            engine.as_ref(),
            only,
            only_workloads,
            EngineRunSetup {
                data_root: &args.data_root,
                prepared: &PreparedDataLocation {
                    root: args.prepared_root.clone(),
                    block_samples: args.block_samples,
                    generated: Some(args.run_directory.join("prepared-data")),
                },
                protocol: &protocol,
                core: args.core.0,
                probe: probe.as_mut(),
                clocks: &clocks,
                args: std::env::args().collect(),
                harness_version: system_bench::HARNESS_VERSION.to_string(),
                machine: this_machine(args.memory_type.as_deref()),
                scheduled,
                cpu_and_memory_sample_interval_ms: args.cpu_and_memory_sample_interval_ms,
            },
        )?)
    })?;
    for cell in cells {
        println!("{} {} {:?}", cell.workload, cell.variant, cell.outcome);
    }
    Ok(())
}

pub fn replays_data(system: &PeriodicQueries) -> bool {
    (system.options)(clap::Command::new("options"))
        .get_arguments()
        .any(|option| option.get_id() == "speed")
}

fn check_speed_replays(
    args: &PeriodicQueriesArgs,
    system: &PeriodicQueries,
    workloads: &BTreeMap<String, WorkloadSpec>,
) -> Result<()> {
    if args.speed.is_none() || replays_data(system) {
        return Ok(());
    }
    if let Some(name) = workloads
        .iter()
        .filter(|(name, _)| args.workloads.is_empty() || args.workloads.contains(name))
        .find(|(_, workload)| workload.schedule.is_none())
        .map(|(name, _)| name)
    {
        bail!(
            "--speed paces a workload without a schedule by replaying its data, which system {} does not do, and workload {name} has no schedule; the systems that replay data: {}",
            args.system,
            registry::names::<PeriodicQueries>()
                .into_iter()
                .filter(|name| registry::find::<PeriodicQueries>(name).is_some_and(replays_data))
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    Ok(())
}

pub fn periodic_report_cmd(args: PeriodicReportArgs) -> Result<()> {
    let truth = ReportTruth::parse(&args.truth).map_err(anyhow::Error::msg)?;
    let run_directory = RunDirectory::open(&args.run_directory)?;
    if truth == ReportTruth::Declared {
        workloads(&run_directory)?;
    }
    let prepared = PreparedDataLocation {
        root: args.prepared_root.clone(),
        block_samples: args.block_samples,
        generated: None,
    };
    let report = report(
        &run_directory,
        &truth,
        &args.data_root,
        &prepared,
        args.series_missing_points,
    )?;
    write_report(&run_directory, &report)?;
    print!("{}", report.summary_markdown());
    Ok(())
}

fn this_machine(memory_type: Option<&str>) -> Option<MachineDescription> {
    system_bench::this_machine(memory_type)
        .inspect_err(|error| eprintln!("the result records no machine description: {error}"))
        .ok()
}

fn workloads(run_directory: &RunDirectory) -> Result<BTreeMap<String, WorkloadSpec>> {
    let workloads = read_workloads(run_directory)?;
    check_dialects(run_directory, &workloads, &registry::dialects())?;
    Ok(workloads)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_args(arguments: &[&str]) -> PeriodicQueriesArgs {
        let mut all = vec![
            "periodic-queries",
            "--run-directory",
            "r",
            "--system",
            "fake",
        ];
        all.extend_from_slice(arguments);
        PeriodicQueriesArgs::try_parse_from(all).unwrap()
    }

    #[test]
    fn negative_milliseconds_parse_as_values() {
        let args = CompareScheduledArgs::try_parse_from([
            "compare-scheduled",
            "--reference",
            "r",
            "--candidate",
            "c",
            "--output-directory",
            "o",
            "--name",
            "n",
            "--query-data-age-bounds-ms",
            "-1000,0,1000",
        ])
        .unwrap();
        assert_eq!(args.query_data_age_bounds_ms, vec![-1000, 0, 1000]);
        let args = run_args(&["--written-through-lag-ms", "-1000"]);
        assert_eq!(args.written_through_lag_ms, -1000);
        assert_eq!(
            scheduled_settings(&args).unwrap().written_through,
            WrittenThrough::SendTime { lag_ms: -1000 }
        );
    }

    #[test]
    fn write_batches_need_a_flush_interval() {
        let error = scheduled_settings(&run_args(&["--write-batch-samples", "100"])).unwrap_err();
        let message = error.to_string();
        assert!(
            message.contains("--write-batch-samples")
                && message.contains("--write-flush-interval-ms"),
            "{message}"
        );
        assert!(scheduled_settings(&run_args(&[
            "--write-batch-samples",
            "100",
            "--write-flush-interval-ms",
            "50",
            "--senders",
            "2"
        ]))
        .is_ok());
        let error = scheduled_settings(&run_args(&["--write-flush-interval-ms", "50"]))
            .unwrap_err()
            .to_string();
        assert!(error.contains("--senders 2 or more"), "{error}");
        assert!(scheduled_settings(&run_args(&[])).is_ok());
    }

    #[test]
    fn network_interfaces_are_repeatable_and_none_by_default() {
        assert!(scheduled_settings(&run_args(&[]))
            .unwrap()
            .network_interfaces
            .is_empty());
        let settings = scheduled_settings(&run_args(&[
            "--network-interface",
            "lo",
            "--network-interface",
            "eth1",
        ]))
        .unwrap();
        assert_eq!(settings.network_interfaces, vec!["lo", "eth1"]);
    }
}
