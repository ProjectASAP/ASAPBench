use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context, Result};
use aqpbm_core::harness::benchmark_external::{
    write_cpu_and_memory_over_time, CellOutcome, EngineRunCell, NoPlanRecord, VariantRecord,
};
use aqpbm_core::harness::cpu_and_memory_over_time::{
    write_over_time_csv, CpuAndMemoryOverTime, OverTimeRow,
};
use aqpbm_core::harness::engine::{QueryLanguage, SqlDialect, WorkloadSpec};
use aqpbm_core::harness::prepared_data::{check_scheduled_data, has_generated_series};
use aqpbm_core::harness::query_arrival_rates::{write_arrival_rates_csv, ArrivalSettings};
use aqpbm_core::harness::run_directory::RunDirectory;
use aqpbm_core::harness::series_fidelity::SeriesMissingPoints;
use clap::Parser;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use system_bench::engines_external::duckdb_command_line;
use system_bench::registry::{self, OneShotQueries, PeriodicQueries, WriteThroughput};

use crate::benchmark_external_cmd::{
    arrival_flags, compare_scheduled_cmd, one_shot_queries_cmd, one_shot_report_cmd,
    periodic_queries_cmd, periodic_report_cmd, replays_data, scheduled_settings,
    write_throughput_cmd, CompareScheduledArgs, OneShotQueriesArgs, OneShotReportArgs,
    PeriodicQueriesArgs, PeriodicReportArgs, WriteThroughputArgs, WrittenThroughChoice,
};
use crate::describe_schedule_cmd::{self, DescribeScheduleArgs};
use crate::planning_cost::{run_measured, PlanningCost};
use crate::prepare_data_cmd::{self, PrepareDataArgs};
use crate::scheduled_report::{write_scheduled_report, ArmResult, ComponentStorage};
use crate::system_file::{
    expand_system, is_system_file, option_arguments, parse_measurement, StartedBy, SystemFile,
};
use crate::system_start::{
    stop_started_systems_when_interrupted, wait_when_interrupted, SocketCheck, StartedSystem,
};

#[derive(Parser, Debug)]
pub struct RunArgs {
    #[arg(
        help = "The comparison file, YAML: name, measurement (one-shot-queries, periodic-queries or write-throughput), workloads, arms (system, arm, options, query_variant, queries, runs, plan), repetition (runs, warmup_runs, cold_first_run), truth, baselines, table_files_directory, duckdb_program, data_root, max_core_busy, placeholders, cpus, cpu_frequency_governor, core (periodic queries: the --core of periodic-queries), benchmark_settings (the benchmark's own settings by name, those of --benchmark-setting, which overrides them), speed, schedule, load, cpu_and_memory_sample_interval_ms (each measurement's --cpu-and-memory-sample-interval-ms: the system's CPU and memory sampled this often, the summaries written to cpu-and-memory-over-time.csv); periodic queries: series_missing_points (drop-series or drop-points: the --series-missing-points of periodic-report and compare-scheduled); speed runs the workloads' time this many times faster (periodic-queries --speed), and a comparison whose workloads have a schedule has a schedule block (written_through, written_through_lag_ms, senders, users, idle_check_interval_ms, samples_per_write, harness_late_limit_ms, flush_each_write, write_batch_samples, write_flush_interval_ms, pause_after_first_write_ms, network_interface: the flags of periodic-queries; query_data_age_bounds_ms: that of compare-scheduled; schedule: {} takes their defaults): run prepares the workloads' data files, describes each schedule into schedules/, runs every arm once and compares each arm's answers with the truth arm's into scheduled-comparisons/; write throughput: load (writers, max_event_time_lead_ms, samples_per_request, target_samples_per_second, warmup_seconds, measure_seconds, stop_grace_seconds, visibility_probe_interval_ms, visibility_timeout_ms: the flags of write-throughput), each run one measurement on a freshly started system; one-shot queries: arrivals (rates_per_second, senders, warmup_seconds, measure_seconds, arrival_times, query_order, seed, after_a_rate_not_kept, backlog_growth_limit_fraction, latency_limit_ms, harness_late_limit_ms: the arrival flags of one-shot-queries): after the runs one at a time, each arm on a system that takes concurrent queries gets the queries at each rate, summarized in arrival-rates.csv; an arm's system is a system file (YAML), a system's name, or asapplanner-in-process (periodic queries planned and run in this process with ASAPPlanner, in an asapbench built with --features planeval), and an arm is named <system's adapter or name>/<arm>; an arm of periodic queries may say where its plan comes from: plan: {source: none (the query text), file (file: a plan file per workload, or for a system started with its plan a directory of plan files) or command (command: a command that writes {plan_file}, run once per workload before any arm runs), substitutions_allowed}, with {workload}, {workload_file}, {workload_directory}, {plan_file}, {run_directory}, {install_directory} and the names under placeholders replaced; a system whose system file has {plan_file} in its settings starts with the plan instead, once per workload, and one with {data_start_ms} in its flags or settings starts with the time, in milliseconds, at which the workload's data starts; relative paths in it are relative to the current directory"
    )]
    pub comparison: PathBuf,
    #[arg(
        long,
        conflicts_with = "run_directory",
        help = "The directory the run directory is created under, as <runs-root>/runs/<machine>/<UTC time>-<measurement>-<name>; default the current directory"
    )]
    pub runs_root: Option<PathBuf>,
    #[arg(
        long,
        help = "The run directory itself, created if missing; an existing one written by the same resolved comparison resumes: an arm whose result exists is kept"
    )]
    pub run_directory: Option<PathBuf>,
    #[arg(
        long,
        value_delimiter = ',',
        value_name = "SYSTEM/ARM",
        help = "Run only this arm of the comparison file, for example duckdb/exact (repeatable, or comma-separated); every arm by default"
    )]
    pub only: Vec<String>,
    #[arg(
        long = "set",
        value_name = "FIELD=VALUE",
        help = "Replace one field of the comparison file that holds a single value, for example truth=duckdb/exact, repetition.runs=5 or cpus=0-15; an empty value removes an optional field (repeatable)"
    )]
    pub set: Vec<String>,
    #[arg(
        long,
        help = "The directory that holds each table's source file, the same as --set table_files_directory=<directory>, for example /data/clickbench"
    )]
    pub table_files_directory: Option<PathBuf>,
    #[arg(
        long,
        help = "The machine's memory type, recorded in each result and in the run directory's machine key, for example Registered-DDR4; omitted: read from the EDAC DIMM types, else unknown-memory"
    )]
    pub memory_type: Option<String>,
    #[arg(
        long,
        help = "Leave the system the run started last (started_by: benchmark) running after the run, also when the run fails; a started system is still stopped before the next one starts. Stop it with asapbench system-bench stop <system file>"
    )]
    pub keep_running: bool,
    #[arg(
        long,
        help = "Scheduled periodic queries: draw a CPU flame graph of each arm's server while requests are sent, with the call_graph its system file states (periodic-queries --flame-graphs). Sampling costs CPU time, so do not compare such a run's numbers"
    )]
    pub flame_graphs: bool,
    #[arg(
        long,
        help = "Start the systems the run starts without listing their listening sockets, as system-bench start --skip-listening-socket-check"
    )]
    pub skip_listening_socket_check: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Comparison {
    pub name: String,
    pub measurement: Measurement,
    pub workloads: Vec<PathBuf>,
    pub arms: Vec<Arm>,
    #[serde(default)]
    pub repetition: Repetition,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truth: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub baselines: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub table_files_directory: Option<PathBuf>,
    #[serde(default = "default_duckdb_program")]
    pub duckdb_program: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpus: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_frequency_governor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_root: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_core_busy: Option<f64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub placeholders: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speed: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule: Option<Schedule>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub load: Option<Load>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arrivals: Option<ArrivalSettings>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_and_memory_sample_interval_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub series_missing_points: Option<SeriesMissingPoints>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub core: Option<Value>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub benchmark_settings: BTreeMap<String, Value>,
}

fn setting_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Array(items) => items.iter().map(setting_text).collect::<Vec<_>>().join(","),
        value => value.to_string(),
    }
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Schedule {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub written_through: Option<WrittenThroughChoice>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub written_through_lag_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub senders: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub users: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_check_interval_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub samples_per_write: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness_late_limit_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flush_each_write: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub write_batch_samples: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub write_flush_interval_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pause_after_first_write_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub network_interface: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub query_data_age_bounds_ms: Vec<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Load {
    pub writers: usize,
    pub max_event_time_lead_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub samples_per_request: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_samples_per_second: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warmup_seconds: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub measure_seconds: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_grace_seconds: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visibility_probe_interval_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visibility_timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Measurement {
    PeriodicQueries,
    OneShotQueries,
    WriteThroughput,
}

impl Measurement {
    fn name(self) -> &'static str {
        match self {
            Measurement::PeriodicQueries => "periodic-queries",
            Measurement::OneShotQueries => "one-shot-queries",
            Measurement::WriteThroughput => "write-throughput",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Repetition {
    #[serde(default = "default_runs")]
    pub runs: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warmup_runs: Option<u32>,
    #[serde(default)]
    pub cold_first_run: bool,
}

impl Default for Repetition {
    fn default() -> Self {
        Repetition {
            runs: default_runs(),
            warmup_runs: None,
            cold_first_run: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Arm {
    pub system: String,
    pub arm: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub options: BTreeMap<String, Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query_variant: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub queries: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runs: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<Plan>,
    #[serde(skip)]
    pub system_file: Option<SystemFile>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    pub source: PlanSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub command: Vec<String>,
    #[serde(default)]
    pub substitutions_allowed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PlanSource {
    None,
    File,
    Command,
}

pub const IN_PROCESS_SYSTEM: &str = "asapplanner-in-process";

const DECLARED_TRUTH: &str = "declared";

const BUILT_IN_PLACEHOLDERS: [&str; 6] = [
    "workload",
    "workload_file",
    "workload_directory",
    "plan_file",
    "run_directory",
    "install_directory",
];

impl Arm {
    fn adapter(&self) -> &str {
        self.system_file
            .as_ref()
            .map_or(&self.system, |file| &file.adapter)
    }

    fn name(&self) -> String {
        format!("{}/{}", self.adapter(), self.arm)
    }

    fn in_process(&self) -> bool {
        self.system_file.is_none() && self.system == IN_PROCESS_SYSTEM
    }

    fn plan_source(&self) -> PlanSource {
        self.plan
            .as_ref()
            .map_or(PlanSource::None, |plan| plan.source)
    }

    fn takes_plan_at_start(&self) -> bool {
        self.system_file
            .as_ref()
            .is_some_and(|file| file.started_by == StartedBy::Benchmark && file.takes_plan_file())
    }

    fn variant_record(&self) -> VariantRecord {
        VariantRecord {
            substitutions_allowed: self
                .plan
                .as_ref()
                .is_some_and(|plan| plan.substitutions_allowed),
            plans: self.plan_source() != PlanSource::None && !self.takes_plan_at_start(),
            run_by_default: true,
        }
    }

    fn option(&self, key: &str) -> Option<&Value> {
        self.options.get(key).or_else(|| {
            self.system_file
                .as_ref()
                .and_then(|file| file.options.get(key))
        })
    }
}

fn default_runs() -> u32 {
    3
}

fn default_duckdb_program() -> PathBuf {
    PathBuf::from("duckdb")
}

pub fn read_comparison(args: &RunArgs) -> Result<Comparison> {
    let path = &args.comparison;
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let comparison: Comparison =
        serde_norway::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
    let mut fields = serde_json::to_value(&comparison)?;
    let mut sets = args.set.clone();
    if let Some(directory) = &args.table_files_directory {
        sets.push(format!("table_files_directory={}", directory.display()));
    }
    for set in &sets {
        set_field(&mut fields, set)?;
    }
    let mut comparison: Comparison = serde_json::from_value(fields)
        .with_context(|| format!("{} after --set {}", path.display(), sets.join(" --set ")))?;
    for arm in &mut comparison.arms {
        if is_system_file(&arm.system) {
            let file = std::path::absolute(&arm.system)?;
            arm.system_file = Some(SystemFile::read(&file)?);
            arm.system = file.display().to_string();
        }
    }
    for (name, text) in aqpbm_core::settings::chosen() {
        comparison
            .benchmark_settings
            .insert(name, Value::String(text));
    }
    let settings = comparison
        .benchmark_settings
        .iter()
        .map(|(name, value)| (name.clone(), setting_text(value)))
        .collect();
    aqpbm_core::settings::choose(&settings)
        .map_err(|error| anyhow!("{}: {error}", path.display()))?;
    check_comparison(&comparison)?;
    if !args.only.is_empty() {
        let names: Vec<String> = comparison.arms.iter().map(Arm::name).collect();
        for only in &args.only {
            if !names.contains(only) {
                bail!(
                    "--only {only}: the comparison has no such arm; its arms: {}",
                    names.join(", ")
                );
            }
        }
        comparison
            .arms
            .retain(|arm| args.only.contains(&arm.name()));
        comparison
            .baselines
            .retain(|baseline| args.only.contains(baseline));
        if let Some(truth) = comparison
            .truth
            .as_ref()
            .filter(|truth| *truth != DECLARED_TRUTH && !args.only.contains(truth))
        {
            bail!("--only leaves out the truth {truth}; keep it, or report without accuracy with --set truth=");
        }
    }
    for arm in &comparison.arms {
        if let Some(file) = &arm.system_file {
            file.check_cpu_and_memory_written()
                .with_context(|| format!("arm {}: system file {}", arm.name(), arm.system))?;
        }
    }
    for workload in &mut comparison.workloads {
        *workload = std::path::absolute(&*workload)?;
    }
    if let Some(directory) = &mut comparison.table_files_directory {
        *directory = std::path::absolute(&*directory)?;
    }
    if let Some(directory) = &mut comparison.data_root {
        *directory = std::path::absolute(&*directory)?;
    }
    Ok(comparison)
}

fn set_field(fields: &mut Value, set: &str) -> Result<()> {
    let Some((path, text)) = set.split_once('=') else {
        bail!("--set {set}: write FIELD=VALUE");
    };
    let mut keys: Vec<&str> = path.split('.').collect();
    let last = keys.pop().unwrap_or_default();
    let mut object = fields;
    for key in keys {
        object = object
            .get_mut(key)
            .filter(|value| value.is_object())
            .ok_or_else(|| anyhow!("--set {set}: the comparison has no section {key}"))?;
    }
    let object = object
        .as_object_mut()
        .ok_or_else(|| anyhow!("--set {set}: {path} is not a field"))?;
    if object
        .get(last)
        .is_some_and(|value| value.is_array() || value.is_object())
    {
        bail!("--set {set}: {path} holds a list or a section; change it in the comparison file");
    }
    let value = match serde_norway::from_str::<Value>(text) {
        Ok(Value::Array(_) | Value::Object(_)) | Err(_) => Value::String(text.to_string()),
        Ok(value) => value,
    };
    if value.is_null() {
        object.remove(last);
    } else {
        object.insert(last.to_string(), value);
    }
    Ok(())
}

fn check_comparison(comparison: &Comparison) -> Result<()> {
    let periodic = comparison.measurement == Measurement::PeriodicQueries;
    if comparison.name.is_empty()
        || !comparison
            .name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
    {
        bail!(
            "name '{}': lowercase letters, digits and '-', as it names the run directory",
            comparison.name
        );
    }
    if comparison.workloads.is_empty() {
        bail!("the comparison names no workloads");
    }
    if comparison.arms.is_empty() {
        bail!("the comparison has no arms");
    }
    if comparison.cpu_and_memory_sample_interval_ms == Some(0) {
        bail!(
            "cpu_and_memory_sample_interval_ms: at least 1 ms, or leave it out to take no samples"
        );
    }
    use Measurement::{
        OneShotQueries as OneShot, PeriodicQueries as Periodic, WriteThroughput as Write,
    };
    let fields: [(&str, bool, &[Measurement]); 15] = [
        ("baselines", !comparison.baselines.is_empty(), &[OneShot]),
        (
            "cpu_frequency_governor",
            comparison.cpu_frequency_governor.is_some(),
            &[OneShot, Periodic, Write],
        ),
        (
            "repetition.cold_first_run",
            comparison.repetition.cold_first_run,
            &[OneShot],
        ),
        (
            "data_root",
            comparison.data_root.is_some(),
            &[Periodic, Write],
        ),
        (
            "max_core_busy",
            comparison.max_core_busy.is_some(),
            &[Periodic],
        ),
        (
            "placeholders",
            !comparison.placeholders.is_empty(),
            &[Periodic],
        ),
        (
            "repetition.warmup_runs",
            comparison.repetition.warmup_runs.is_some(),
            &[Periodic],
        ),
        ("core", comparison.core.is_some(), &[Periodic]),
        ("speed", comparison.speed.is_some(), &[Periodic]),
        ("schedule", comparison.schedule.is_some(), &[Periodic]),
        (
            "series_missing_points",
            comparison.series_missing_points.is_some(),
            &[Periodic],
        ),
        ("load", comparison.load.is_some(), &[Write]),
        ("arrivals", comparison.arrivals.is_some(), &[OneShot]),
        ("truth", comparison.truth.is_some(), &[OneShot, Periodic]),
        (
            "table_files_directory",
            comparison.table_files_directory.is_some(),
            &[OneShot, Periodic],
        ),
    ];
    for (field, given, measurements) in fields {
        if given && !measurements.contains(&comparison.measurement) {
            bail!(
                "{field}: only a comparison of {} has it",
                measurements
                    .iter()
                    .map(|measurement| measurement.name())
                    .collect::<Vec<_>>()
                    .join(" or ")
            );
        }
    }
    if comparison.measurement == Write && comparison.load.is_none() {
        bail!("load: a comparison of write-throughput says the load it writes, at least load: {{writers: <writers at once>, max_event_time_lead_ms: <ms>}}");
    }
    if comparison.load.as_ref().is_some_and(|load| {
        load.visibility_timeout_ms.is_some() && load.visibility_probe_interval_ms.is_none()
    }) {
        bail!("load.visibility_timeout_ms: only a load with visibility_probe_interval_ms has it");
    }
    if let Some(speed) = comparison.speed {
        system_bench::prometheus_api::query_text_arm::check_speed(Some(speed))?;
    }
    if comparison.schedule.is_some() {
        check_schedule(comparison)?;
    }
    for name in comparison.placeholders.keys() {
        if BUILT_IN_PLACEHOLDERS.contains(&name.as_str())
            || name.is_empty()
            || !name
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        {
            bail!(
                "placeholders.{name}: a name is lowercase letters, digits and '_', other than {}",
                BUILT_IN_PLACEHOLDERS.join(", ")
            );
        }
    }
    let mut names = Vec::new();
    for arm in &comparison.arms {
        let name = arm.name();
        match comparison.measurement {
            Periodic => check_periodic_arm(arm, comparison),
            OneShot => {
                check_one_shot_arm(arm).and_then(|()| check_arrival_rates_arm(arm, comparison))
            }
            Write => check_write_throughput_arm(arm),
        }
        .with_context(|| format!("arm {name}"))?;
        if !result_name(&arm.arm) {
            bail!("arm {name}: an arm is letters, digits, '.', '-' and '_', not starting with '.' and without '__'");
        }
        if names.contains(&name) {
            bail!("arm {name} is listed twice");
        }
        if arm.runs.unwrap_or(comparison.repetition.runs) == 0 {
            bail!("arm {name}: runs must be at least 1");
        }
        names.push(name);
    }
    if comparison.measurement == Write {
        check_fresh_systems(comparison)?;
    }
    if periodic {
        check_plans_directories(comparison)?;
        if let Some(truth) = comparison
            .truth
            .as_ref()
            .filter(|truth| truth.starts_with(&format!("{IN_PROCESS_SYSTEM}/")))
        {
            bail!("the truth {truth}: an arm on {IN_PROCESS_SYSTEM} writes its own output, not cells of the report; name declared or an arm on another system");
        }
        if comparison.schedule.is_some() && comparison.truth.as_deref() == Some(DECLARED_TRUTH) {
            bail!("the truth declared: a scheduled comparison compares each arm's answers with those of the truth arm; name an arm, or leave truth out");
        }
    }
    for (what, named) in comparison.truth.iter().map(|truth| ("truth", truth)).chain(
        comparison
            .baselines
            .iter()
            .map(|baseline| ("baseline", baseline)),
    ) {
        if periodic && named == DECLARED_TRUTH {
            continue;
        }
        if !names.contains(named) {
            bail!(
                "the {what} {named} is not one of the arms: {}",
                names.join(", ")
            );
        }
    }
    Ok(())
}

fn takes_arrival_rates(arm: &Arm) -> bool {
    registry::takes_arrival_rates().contains(&arm.adapter())
}

fn check_arrival_rates_arm(arm: &Arm, comparison: &Comparison) -> Result<()> {
    let Some(arrivals) = &comparison.arrivals else {
        return Ok(());
    };
    arrivals
        .check()
        .map_err(|error| anyhow!("arrivals: {error}"))?;
    if comparison.repetition.cold_first_run {
        bail!("repetition.cold_first_run: a comparison with arrivals keeps each system running; leave it out");
    }
    if !takes_arrival_rates(arm) && comparison.truth.as_ref() != Some(&arm.name()) {
        bail!(
            "arrivals: {} answers one query at a time here, so it takes no queries at an arrival rate; systems that do: {}; another system can be the truth arm, which only runs the queries one at a time",
            arm.adapter(),
            registry::takes_arrival_rates().join(", ")
        );
    }
    Ok(())
}

fn check_one_shot_arm(arm: &Arm) -> Result<()> {
    let Some(measurement) = registry::find::<OneShotQueries>(arm.adapter()) else {
        bail!(
            "unknown system '{}' for one-shot queries; known systems: {}",
            arm.adapter(),
            registry::names::<OneShotQueries>().join(", ")
        );
    };
    if let Some(file) = &arm.system_file {
        file.arguments(measurement, None)
            .with_context(|| format!("system file {}", arm.system))?;
    }
    if arm.plan.is_some() {
        bail!("plan: only an arm of periodic-queries has a plan");
    }
    option_arguments(
        arm.adapter(),
        &(measurement.options)(clap::Command::new("options")),
        &arm.options,
        &|text| text.to_string(),
    )?;
    Ok(())
}

fn check_periodic_arm(arm: &Arm, comparison: &Comparison) -> Result<()> {
    if arm.query_variant.is_some() || !arm.queries.is_empty() {
        bail!("query_variant and queries: only an arm of one-shot-queries has them");
    }
    if arm.in_process() {
        if arm.plan.is_some() {
            bail!("plan: {IN_PROCESS_SYSTEM} plans each query itself; its options say how, such as max_error");
        }
        if comparison.speed.is_some() || comparison.schedule.is_some() {
            bail!("{IN_PROCESS_SYSTEM} runs each query in this process as fast as it can, so a comparison with speed or a schedule cannot have it");
        }
        return check_in_process_arm(arm);
    }
    let Some(measurement) = registry::find::<PeriodicQueries>(arm.adapter()) else {
        bail!(
            "unknown system '{}' for periodic queries; known systems: {}, {IN_PROCESS_SYSTEM}",
            arm.adapter(),
            registry::names::<PeriodicQueries>().join(", ")
        );
    };
    if let Some(file) = &arm.system_file {
        file.arguments(measurement, None)
            .with_context(|| format!("system file {}", arm.system))?;
    }
    option_arguments(
        arm.adapter(),
        &(measurement.options)(clap::Command::new("options")),
        &arm.options,
        &|text| text.to_string(),
    )?;
    if comparison.speed.is_some() && comparison.schedule.is_none() && !replays_data(measurement) {
        bail!(
            "speed: without a schedule, speed replays each workload's data at that rate, which system {} does not do; the systems that do: {}",
            arm.adapter(),
            registry::names::<PeriodicQueries>()
                .into_iter()
                .filter(|name| registry::find::<PeriodicQueries>(name).is_some_and(replays_data))
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    if let Some(plan) = &arm.plan {
        match (plan.source, &plan.file, plan.command.is_empty()) {
            (PlanSource::None, None, true)
            | (PlanSource::File, Some(_), true)
            | (PlanSource::Command, None, false) => {}
            (PlanSource::None, _, _) => {
                bail!("plan: source none runs the query text and has no file or command")
            }
            (PlanSource::File, _, _) => {
                bail!("plan: source file needs file (the plan file, {{workload}} replaced) and no command")
            }
            (PlanSource::Command, _, _) => {
                bail!("plan: source command needs command (a list: the program and its arguments, writing {{plan_file}}) and no file")
            }
        }
        let install_directory = arm
            .system_file
            .as_ref()
            .and_then(|file| file.install_directory.as_ref());
        for text in plan.file.iter().chain(&plan.command) {
            let mut values: BTreeMap<&str, String> = BUILT_IN_PLACEHOLDERS
                .iter()
                .map(|name| (*name, String::new()))
                .collect();
            if install_directory.is_none() {
                values.remove("install_directory");
            }
            for name in comparison.placeholders.keys() {
                values.insert(name, String::new());
            }
            replace_placeholders(text, &values).context("plan")?;
        }
    }
    if arm.takes_plan_at_start() && arm.plan_source() == PlanSource::None {
        bail!(
            "system file {} starts the system with a plan ({{plan_file}} in its settings): give the arm a plan, source file or command",
            arm.system
        );
    }
    Ok(())
}

fn check_write_throughput_arm(arm: &Arm) -> Result<()> {
    let Some(measurement) = registry::find::<WriteThroughput>(arm.adapter()) else {
        bail!(
            "unknown system '{}' for write throughput; known systems: {}",
            arm.adapter(),
            registry::names::<WriteThroughput>().join(", ")
        );
    };
    if let Some(file) = &arm.system_file {
        file.arguments(measurement, None)
            .with_context(|| format!("system file {}", arm.system))?;
    }
    if arm.plan.is_some() {
        bail!("plan: only an arm of periodic-queries has a plan");
    }
    if arm.query_variant.is_some() || !arm.queries.is_empty() {
        bail!("query_variant and queries: only an arm of one-shot-queries has them");
    }
    option_arguments(
        arm.adapter(),
        &(measurement.options)(clap::Command::new("options")),
        &arm.options,
        &|text| text.to_string(),
    )?;
    Ok(())
}

fn check_fresh_systems(comparison: &Comparison) -> Result<()> {
    let mut measurements: BTreeMap<&str, (u32, &Arm)> = BTreeMap::new();
    for arm in &comparison.arms {
        let entry = measurements.entry(&arm.system).or_insert((0, arm));
        entry.0 +=
            arm.runs.unwrap_or(comparison.repetition.runs) * comparison.workloads.len() as u32;
    }
    for (system, (count, arm)) in measurements {
        let started = arm
            .system_file
            .as_ref()
            .is_some_and(|file| file.started_by == StartedBy::Benchmark);
        if count > 1 && !started {
            bail!(
                "system {system}: {count} measurements, and each needs a freshly started system, which run gives only to a system whose system file says started_by: benchmark; give this one a single measurement (runs: 1, one arm and one workload on it)"
            );
        }
    }
    Ok(())
}

fn check_schedule(comparison: &Comparison) -> Result<()> {
    let runs = |arm: &Arm| arm.runs.unwrap_or(comparison.repetition.runs);
    if comparison.repetition.warmup_runs != Some(0)
        || comparison.arms.iter().any(|arm| runs(arm) != 1)
    {
        bail!("schedule: a scheduled comparison sends each workload's schedule once per arm: repetition: {{runs: 1, warmup_runs: 0}}, and no arm with other runs");
    }
    let mut step = vec![
        "periodic-queries".to_string(),
        "--run-directory".to_string(),
        "run".to_string(),
        "--system".to_string(),
        "fake".to_string(),
    ];
    step.extend(speed_and_schedule_flags(comparison));
    let settings =
        scheduled_settings(&parse_step::<PeriodicQueriesArgs>(&step).context("schedule")?)
            .context("schedule")?;
    aqpbm_core::harness::scheduled_run::check_scheduled_settings(&settings).context("schedule")?;
    Ok(())
}

fn speed_and_schedule_flags(comparison: &Comparison) -> Vec<String> {
    let mut flags = Vec::new();
    if let Some(speed) = comparison.speed {
        flags.extend(["--speed".to_string(), speed.to_string()]);
    }
    let Some(schedule) = &comparison.schedule else {
        return flags;
    };
    if let Some(choice) = schedule.written_through {
        let value = serde_json::to_value(choice).unwrap_or_default();
        flags.extend([
            "--written-through".to_string(),
            value.as_str().unwrap_or_default().to_string(),
        ]);
    }
    let numbers = [
        (
            "--written-through-lag-ms",
            schedule.written_through_lag_ms.map(|n| n.to_string()),
        ),
        ("--senders", schedule.senders.map(|n| n.to_string())),
        ("--users", schedule.users.map(|n| n.to_string())),
        (
            "--idle-check-interval-ms",
            schedule.idle_check_interval_ms.map(|n| n.to_string()),
        ),
        (
            "--samples-per-write",
            schedule.samples_per_write.map(|n| n.to_string()),
        ),
        (
            "--harness-late-limit-ms",
            schedule.harness_late_limit_ms.map(|n| n.to_string()),
        ),
        (
            "--flush-each-write",
            schedule.flush_each_write.map(|flag| flag.to_string()),
        ),
        (
            "--write-batch-samples",
            schedule.write_batch_samples.map(|n| n.to_string()),
        ),
        (
            "--write-flush-interval-ms",
            schedule.write_flush_interval_ms.map(|n| n.to_string()),
        ),
        (
            "--pause-after-first-write-ms",
            schedule.pause_after_first_write_ms.map(|n| n.to_string()),
        ),
    ];
    for (flag, value) in numbers {
        if let Some(value) = value {
            flags.extend([flag.to_string(), value]);
        }
    }
    for interface in &schedule.network_interface {
        flags.extend(["--network-interface".to_string(), interface.clone()]);
    }
    flags
}

fn load_flags(load: &Load) -> Vec<String> {
    let mut flags = vec![
        "--writers".to_string(),
        load.writers.to_string(),
        "--max-event-time-lead-ms".to_string(),
        load.max_event_time_lead_ms.to_string(),
    ];
    let optional = [
        (
            "--samples-per-request",
            load.samples_per_request.map(|n| n.to_string()),
        ),
        (
            "--target-samples-per-second",
            load.target_samples_per_second.map(|n| n.to_string()),
        ),
        (
            "--warmup-seconds",
            load.warmup_seconds.map(|n| n.to_string()),
        ),
        (
            "--measure-seconds",
            load.measure_seconds.map(|n| n.to_string()),
        ),
        (
            "--stop-grace-seconds",
            load.stop_grace_seconds.map(|n| n.to_string()),
        ),
        (
            "--visibility-probe-interval-ms",
            load.visibility_probe_interval_ms.map(|n| n.to_string()),
        ),
        (
            "--visibility-timeout-ms",
            load.visibility_timeout_ms.map(|n| n.to_string()),
        ),
    ];
    for (flag, value) in optional {
        if let Some(value) = value {
            flags.extend([flag.to_string(), value]);
        }
    }
    flags
}

#[cfg(feature = "planeval")]
const IN_PROCESS_SET_BY_RUN: [&str; 8] = [
    "workload",
    "output",
    "runs",
    "warmup_runs",
    "data_root",
    "max_core_busy",
    "memory_type",
    "query",
];

#[cfg(feature = "planeval")]
#[derive(Parser, Debug)]
struct InProcessStep {
    #[command(flatten)]
    args: system_bench::planeval::plan_in_process::PlanInProcessArgs,
}

#[cfg(feature = "planeval")]
fn in_process_options() -> clap::Command {
    <InProcessStep as clap::CommandFactory>::command()
}

#[cfg(feature = "planeval")]
fn check_in_process_arm(arm: &Arm) -> Result<()> {
    if let Some(key) = arm
        .options
        .keys()
        .find(|key| IN_PROCESS_SET_BY_RUN.contains(&key.as_str()))
    {
        bail!("options.{key}: system-bench run sets it for {IN_PROCESS_SYSTEM}");
    }
    option_arguments(
        IN_PROCESS_SYSTEM,
        &in_process_options(),
        &arm.options,
        &|text| text.to_string(),
    )?;
    Ok(())
}

#[cfg(not(feature = "planeval"))]
fn check_in_process_arm(_arm: &Arm) -> Result<()> {
    bail!(
        "{IN_PROCESS_SYSTEM} plans and runs each query in this process with ASAPPlanner, and this asapbench was built without it; build it with the planeval feature: cargo build --release -p aqpbm-cli --features planeval"
    )
}

fn check_plans_directories(comparison: &Comparison) -> Result<()> {
    let mut seen: BTreeMap<&str, (&Arm, VariantRecord)> = BTreeMap::new();
    for arm in comparison.arms.iter().filter(|arm| !arm.in_process()) {
        let record = arm.variant_record();
        let Some((other, other_record)) = seen.get(arm.arm.as_str()) else {
            seen.insert(&arm.arm, (arm, record));
            continue;
        };
        let writes_plans = |arm: &Arm| arm.plan_source() != PlanSource::None;
        if writes_plans(arm) || writes_plans(other) || &record != other_record {
            bail!(
                "arms {} and {} share plans/{}/ of the run directory, which holds the plans of one arm; name them differently",
                other.name(),
                arm.name(),
                arm.arm
            );
        }
    }
    Ok(())
}

fn replace_placeholders(text: &str, values: &BTreeMap<&str, String>) -> Result<String> {
    let mut replaced = String::new();
    let mut rest = text;
    while let Some(open) = rest.find('{') {
        replaced.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        let name_end = after
            .find(|c: char| !(c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'))
            .unwrap_or(after.len());
        if after[name_end..].starts_with('}') && name_end > 0 {
            let name = &after[..name_end];
            let Some(value) = values.get(name) else {
                bail!(
                    "{text}: no placeholder {{{name}}}; the placeholders: {}",
                    values
                        .keys()
                        .map(|name| format!("{{{name}}}"))
                        .collect::<Vec<_>>()
                        .join(", ")
                );
            };
            replaced.push_str(value);
            rest = &after[name_end + 1..];
        } else {
            replaced.push('{');
            rest = after;
        }
    }
    replaced.push_str(rest);
    Ok(replaced)
}

fn result_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && !name.contains("__")
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_')
}

pub fn run(args: RunArgs) -> Result<()> {
    stop_started_systems_when_interrupted();
    let comparison = read_comparison(&args)?;
    if let Some(cpus) = &comparison.cpus {
        pin_process(cpus)?;
    }
    let (run_directory, created) = match &args.run_directory {
        Some(path) if path.exists() => (RunDirectory::open(path)?, Vec::new()),
        Some(path) => (RunDirectory::create_at(path)?, Vec::new()),
        None => {
            let root = args.runs_root.clone().unwrap_or_else(|| PathBuf::from("."));
            let machine = system_bench::this_machine(args.memory_type.as_deref())?;
            if let Some(warning) = machine.warning() {
                eprintln!("{warning}");
            }
            let key = machine.machine_key();
            let measurement = serde_json::to_value(comparison.measurement)?;
            let directory = RunDirectory::create(
                &root,
                &key,
                chrono::Utc::now(),
                measurement.as_str().unwrap_or_default(),
                &comparison.name,
            )?;
            (
                directory,
                vec![root.join("runs"), root.join("runs").join(key)],
            )
        }
    };
    let run = std::path::absolute(run_directory.path())?;
    println!("{}", run.display());
    let measured = run_in(&run, &comparison, &args);
    wait_when_interrupted();
    give_back_to_sudo_user(&run, &created, &comparison);
    measured
}

fn run_in(run: &Path, comparison: &Comparison, args: &RunArgs) -> Result<()> {
    write_comparison(run, comparison)?;
    append_command_line(run, &std::env::args().collect::<Vec<_>>())?;
    let mut workloads = Vec::new();
    for path in &comparison.workloads {
        let workload = prepare_workload(path, run, comparison)?;
        if workloads
            .iter()
            .any(|known: &WorkloadSpec| known.name == workload.name)
        {
            bail!("two workloads are named {}", workload.name);
        }
        workloads.push(workload);
    }
    check_arms_against_workloads(comparison, &workloads)?;
    let periodic = comparison.measurement == Measurement::PeriodicQueries;
    if periodic {
        make_plans(run, comparison, &workloads)?;
        prepare_and_describe(run, comparison, &workloads)?;
    }
    let mut running = None;
    let ran = match comparison.measurement {
        Measurement::PeriodicQueries => {
            run_periodic_arms(run, comparison, &workloads, args, &mut running)
        }
        Measurement::OneShotQueries => run_arms(run, comparison, &workloads, args, &mut running),
        Measurement::WriteThroughput => {
            run_write_throughput_arms(run, comparison, &workloads, args, &mut running)
        }
    };
    let stopped = match running {
        Some(system) if args.keep_running => {
            system.keep_running();
            eprintln!(
                "{} keeps running; stop it with: asapbench system-bench stop {}",
                system.name,
                system.path.display()
            );
            Ok(())
        }
        Some(system) => stop_system(run, &system),
        None => Ok(()),
    };
    ran.and(stopped)?;
    match comparison.measurement {
        Measurement::PeriodicQueries if comparison.schedule.is_some() => {
            compare_scheduled(run, comparison, &workloads)?;
            scheduled_report(run, comparison, &workloads)?;
            periodic_cpu_and_memory_over_time(run, comparison)
        }
        Measurement::PeriodicQueries => {
            periodic_report(run, comparison)?;
            periodic_cpu_and_memory_over_time(run, comparison)
        }
        Measurement::OneShotQueries => {
            report(run, comparison)?;
            if comparison.arrivals.is_some() {
                arrival_rates_summary(run)?;
            }
            Ok(())
        }
        Measurement::WriteThroughput => write_throughput_summary(run, comparison),
    }
}

fn periodic_cpu_and_memory_over_time(run: &Path, comparison: &Comparison) -> Result<()> {
    if comparison.cpu_and_memory_sample_interval_ms.is_none() {
        return Ok(());
    }
    if let Some(path) = write_cpu_and_memory_over_time(&RunDirectory::open(run)?)? {
        eprintln!("wrote {}", path.display());
    }
    Ok(())
}

fn prepare_and_describe(
    run: &Path,
    comparison: &Comparison,
    workloads: &[WorkloadSpec],
) -> Result<()> {
    let data_root: Vec<String> = comparison
        .data_root
        .iter()
        .flat_map(|directory| ["--data-root".to_string(), directory.display().to_string()])
        .collect();
    for workload in workloads {
        let stored = run
            .join("workloads")
            .join(format!("{}.json", workload.name))
            .display()
            .to_string();
        let generates = workload.schedule.is_some() && has_generated_series(workload);
        if !workload.data_files.is_empty() || generates {
            let directory = run.join("prepared-data");
            std::fs::create_dir_all(&directory)
                .with_context(|| format!("creating {}", directory.display()))?;
            let facts = directory.join(format!("{}.metric-facts.json", workload.name));
            if facts.is_file() {
                eprintln!("keeping {}", facts.display());
            } else {
                let mut step = vec![
                    "prepare-data".to_string(),
                    "--workload".to_string(),
                    stored.clone(),
                    "--facts-output".to_string(),
                    facts.display().to_string(),
                ];
                if generates {
                    step.extend([
                        "--generated-directory".to_string(),
                        directory.display().to_string(),
                    ]);
                }
                step.extend(data_root.iter().cloned());
                append_command_line(run, &step_command_line(&step))?;
                prepare_data_cmd::run(parse_step::<PrepareDataArgs>(&step)?)
                    .with_context(|| format!("preparing the data of workload {}", workload.name))?;
            }
        }
        if workload.schedule.is_some() {
            let directory = run.join("schedules");
            std::fs::create_dir_all(&directory)
                .with_context(|| format!("creating {}", directory.display()))?;
            let output = directory.join(format!("{}.json", workload.name));
            if output.is_file() {
                eprintln!("keeping {}", output.display());
                continue;
            }
            let mut step = vec![
                "describe-schedule".to_string(),
                "--workload".to_string(),
                stored,
                "--output".to_string(),
                output.display().to_string(),
            ];
            step.extend(data_root.iter().cloned());
            append_command_line(run, &step_command_line(&step))?;
            describe_schedule_cmd::run(parse_step::<DescribeScheduleArgs>(&step)?).with_context(
                || format!("describing the schedule of workload {}", workload.name),
            )?;
        }
    }
    Ok(())
}

fn compare_scheduled(
    run: &Path,
    comparison: &Comparison,
    workloads: &[WorkloadSpec],
) -> Result<()> {
    let Some(truth) = comparison
        .truth
        .as_ref()
        .and_then(|truth| comparison.arms.iter().find(|arm| &arm.name() == truth))
    else {
        eprintln!(
            "no truth, so no comparison; compare an arm with another with: asapbench system-bench compare-scheduled --reference {}/results/<system>/<workload>__<arm>.requests.jsonl.zst --candidate ... --output-directory {}/scheduled-comparisons --name <name>",
            run.display(),
            run.display()
        );
        return Ok(());
    };
    let requests = |arm: &Arm, workload: &str| {
        run.join("results")
            .join(arm.adapter())
            .join(format!("{workload}__{}.requests.jsonl.zst", arm.arm))
    };
    let output = run.join("scheduled-comparisons");
    for workload in workloads {
        let reference = requests(truth, &workload.name);
        for arm in comparison
            .arms
            .iter()
            .filter(|arm| arm.name() != truth.name())
        {
            let name = format!("{}__{}__{}", workload.name, arm.adapter(), arm.arm);
            if output.join(format!("{name}.comparison.json")).is_file() {
                eprintln!("keeping the comparison {name}");
                continue;
            }
            let candidate = requests(arm, &workload.name);
            if let Some(missing) = [&reference, &candidate]
                .into_iter()
                .find(|path| !path.is_file())
            {
                eprintln!(
                    "{name}: not compared, {} is missing (see that arm's .cell.json)",
                    missing.display()
                );
                continue;
            }
            std::fs::create_dir_all(&output)
                .with_context(|| format!("creating {}", output.display()))?;
            let mut step = vec![
                "compare-scheduled".to_string(),
                "--reference".to_string(),
                reference.display().to_string(),
                "--candidate".to_string(),
                candidate.display().to_string(),
                "--output-directory".to_string(),
                output.display().to_string(),
                "--name".to_string(),
                name,
            ];
            let bounds = comparison
                .schedule
                .as_ref()
                .map(|schedule| &schedule.query_data_age_bounds_ms)
                .filter(|bounds| !bounds.is_empty());
            if let Some(bounds) = bounds {
                step.push(format!(
                    "--query-data-age-bounds-ms={}",
                    bounds
                        .iter()
                        .map(i64::to_string)
                        .collect::<Vec<_>>()
                        .join(",")
                ));
            }
            if let Some(setting) = comparison.series_missing_points {
                step.push(format!("--series-missing-points={}", setting.name()));
            }
            append_command_line(run, &step_command_line(&step))?;
            compare_scheduled_cmd(parse_step::<CompareScheduledArgs>(&step)?)?;
        }
    }
    Ok(())
}

fn write_throughput_results(run: &Path, adapter: &str) -> Result<Vec<Value>> {
    let path = run
        .join("results")
        .join(adapter)
        .join("write-throughput.jsonl");
    if !path.is_file() {
        return Ok(Vec::new());
    }
    std::fs::read_to_string(&path)
        .with_context(|| format!("reading {}", path.display()))?
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            serde_json::from_str(line).with_context(|| format!("parsing {}", path.display()))
        })
        .collect()
}

fn measured(results: &[Value], workload: &str, arm: &str) -> usize {
    results
        .iter()
        .filter(|result| result["workload"] == workload && result["arm"] == arm)
        .count()
}

fn run_write_throughput_arms(
    run: &Path,
    comparison: &Comparison,
    workloads: &[WorkloadSpec],
    args: &RunArgs,
    running: &mut Option<StartedSystem>,
) -> Result<()> {
    let load = comparison
        .load
        .as_ref()
        .ok_or_else(|| anyhow!("a comparison of write-throughput has a load"))?;
    let mut installed = Vec::new();
    for arm in &comparison.arms {
        let measurement = registry::find::<WriteThroughput>(arm.adapter())
            .ok_or_else(|| anyhow!("unknown system {}", arm.adapter()))?;
        let runs = arm.runs.unwrap_or(comparison.repetition.runs) as usize;
        for workload in workloads {
            let done = measured(
                &write_throughput_results(run, arm.adapter())?,
                &workload.name,
                &arm.arm,
            );
            if done > 0 {
                eprintln!(
                    "keeping {} of {runs} measurements of arm {} on workload {}",
                    done.min(runs),
                    arm.name(),
                    workload.name
                );
            }
            for _ in done..runs {
                install_system(run, arm, &mut installed)?;
                if let Some(system) = running.take() {
                    stop_system(run, &system)?;
                }
                start_system(run, arm, comparison, args, running, None, Some(workload))?;
                let mut step = vec![
                    "write-throughput".to_string(),
                    "--run-directory".to_string(),
                    run.display().to_string(),
                    "--workload".to_string(),
                    workload.name.clone(),
                    "--system".to_string(),
                    arm.system.clone(),
                    "--arm".to_string(),
                    arm.arm.clone(),
                ];
                step.extend(load_flags(load));
                if let Some(directory) = &comparison.data_root {
                    step.extend(["--data-root".to_string(), directory.display().to_string()]);
                }
                step.extend(sample_interval_flags(comparison));
                if let Some(governor) = &comparison.cpu_frequency_governor {
                    step.extend(["--cpu-frequency-governor".to_string(), governor.clone()]);
                }
                if let Some(memory_type) = &args.memory_type {
                    step.extend(["--memory-type".to_string(), memory_type.clone()]);
                }
                step.extend(option_arguments(
                    arm.adapter(),
                    &(measurement.options)(clap::Command::new("options")),
                    &arm.options,
                    &|text: &str| substitute(text, run, &workload.name),
                )?);
                let mut words = step.iter().map(std::ffi::OsString::from).collect();
                expand_system::<WriteThroughput>(&mut words, "write-throughput")?;
                let step: Vec<String> = words
                    .into_iter()
                    .map(|word| word.to_string_lossy().into_owned())
                    .collect();
                append_command_line(run, &step_command_line(&step))?;
                write_throughput_cmd(parse_measurement::<WriteThroughputArgs, WriteThroughput>(
                    &step,
                )?)
                .with_context(|| format!("arm {} on workload {}", arm.name(), workload.name))?;
            }
        }
    }
    Ok(())
}

fn write_throughput_summary(run: &Path, comparison: &Comparison) -> Result<()> {
    let adapters: BTreeSet<&str> = comparison.arms.iter().map(Arm::adapter).collect();
    let mut over_time_rows = Vec::new();
    for adapter in adapters {
        let mut measurements: BTreeMap<(String, String), usize> = BTreeMap::new();
        for result in write_throughput_results(run, adapter)? {
            let number = |key: &str| result[key].as_f64().unwrap_or(f64::NAN);
            let arm = result["arm"].as_str().unwrap_or_default().to_string();
            let workload = result["workload"].as_str().unwrap_or_default().to_string();
            let over_time: Option<CpuAndMemoryOverTime> =
                serde_json::from_value(result["cpu_and_memory_over_time"].clone())
                    .with_context(|| format!("the CPU and memory samples of {adapter}/{arm}"))?;
            let sampled = over_time.as_ref().map_or_else(String::new, |over_time| {
                let summary = &over_time.summary;
                format!(
                    "; sampled every {} ms: mean {:.2}, peak {:.2} CPU cores, peak memory {} bytes",
                    over_time.interval_ms,
                    summary.mean_cores.unwrap_or(f64::NAN),
                    summary.peak_cores.unwrap_or(f64::NAN),
                    summary
                        .peak_memory_bytes
                        .map_or_else(|| "-".to_string(), |bytes| bytes.to_string()),
                )
            });
            let visibility = &result["visibility"];
            let visible = if visibility.is_object() {
                let delay = |key: &str| visibility[key].as_f64().unwrap_or(f64::NAN);
                format!(
                    "; visible after median {:.0} ms, p95 {:.0} ms, p99 {:.0} ms, max {:.0} ms ({} times visible, {} not visible within the timeout)",
                    delay("delay_ms_median"),
                    delay("delay_ms_p95"),
                    delay("delay_ms_p99"),
                    delay("delay_ms_max"),
                    visibility["visible"],
                    visibility["not_visible_within_timeout"],
                )
            } else {
                String::new()
            };
            println!(
                "{adapter}/{arm} {workload}: {:.0} acknowledged samples/s, system {:.2} CPU cores, harness {:.2} CPU cores{sampled}{visible}",
                number("acknowledged_samples_per_second"),
                number("engine_cpu_cores"),
                number("harness_cpu_cores"),
            );
            let measurement = measurements
                .entry((arm.clone(), workload.clone()))
                .or_default();
            *measurement += 1;
            if let Some(over_time) = over_time {
                over_time_rows.push(OverTimeRow {
                    system: adapter.to_string(),
                    arm,
                    workload,
                    measurement: Some(*measurement),
                    over_time,
                });
            }
        }
    }
    if let Some(path) = write_over_time_csv(run, &over_time_rows)? {
        eprintln!("wrote {}", path.display());
    }
    Ok(())
}

fn periodic_report(run: &Path, comparison: &Comparison) -> Result<()> {
    if comparison.arms.iter().all(Arm::in_process) {
        return Ok(());
    }
    let Some(truth) = &comparison.truth else {
        eprintln!(
            "no truth, so no report; report with: asapbench system-bench periodic-report --run-directory {} --truth <declared or system/arm>",
            run.display()
        );
        return Ok(());
    };
    let mut report = vec![
        "periodic-report".to_string(),
        "--run-directory".to_string(),
        run.display().to_string(),
        "--truth".to_string(),
        truth.clone(),
    ];
    if let Some(directory) = &comparison.data_root {
        report.extend(["--data-root".to_string(), directory.display().to_string()]);
    }
    if let Some(setting) = comparison.series_missing_points {
        report.push(format!("--series-missing-points={}", setting.name()));
    }
    append_command_line(run, &step_command_line(&report))?;
    periodic_report_cmd(parse_step::<PeriodicReportArgs>(&report)?)
}

fn report(run: &Path, comparison: &Comparison) -> Result<()> {
    let mut report = vec![
        "one-shot-report".to_string(),
        "--run-directory".to_string(),
        run.display().to_string(),
    ];
    if let Some(truth) = &comparison.truth {
        report.extend(["--truth".to_string(), truth.clone()]);
    }
    for baseline in &comparison.baselines {
        report.extend(["--baseline".to_string(), baseline.clone()]);
    }
    append_command_line(run, &step_command_line(&report))?;
    one_shot_report_cmd(parse_step::<OneShotReportArgs>(&report)?)
}

fn arrival_rates_summary(run: &Path) -> Result<()> {
    let results = RunDirectory::open(run)?.read_arrival_rates()?;
    let path = write_arrival_rates_csv(run, &results)?;
    let mut query_sets = BTreeMap::new();
    for result in &results {
        let name = format!("{}/{}", result.engine.id, result.configuration);
        for rate in &result.rates {
            println!("{name} {}: {}", result.workload, rate.describe());
        }
        println!(
            "{name} {}: highest rate kept {}{}",
            result.workload,
            result.highest_rate_kept.map_or_else(
                || "none of those tried".to_string(),
                |rate| format!("{rate} queries per second")
            ),
            result
                .stopped_because
                .as_ref()
                .map_or_else(String::new, |reason| format!("; stopped: {reason}"))
        );
        query_sets
            .entry(result.workload.clone())
            .or_insert_with(BTreeMap::new)
            .entry(result.queries.clone())
            .or_insert_with(Vec::new)
            .push(name);
    }
    eprintln!("wrote {}", path.display());
    for (workload, sets) in query_sets.iter().filter(|(_, sets)| sets.len() > 1) {
        let sets: Vec<String> = sets
            .iter()
            .map(|(queries, arms)| format!("{} ran {}", arms.join(", "), queries.join(" ")))
            .collect();
        eprintln!(
            "workload {workload}: the arms did not send the same queries, so their rates do not compare: {}",
            sets.join("; ")
        );
    }
    Ok(())
}

fn substitute(text: &str, run: &Path, workload: &str) -> String {
    text.replace("{run_directory}", &run.display().to_string())
        .replace("{workload}", workload)
}

fn stop_system(run: &Path, system: &StartedSystem) -> Result<()> {
    append_command_line(
        run,
        &step_command_line(&["stop".to_string(), system.path.display().to_string()]),
    )?;
    system.stop()
}

fn install_system(run: &Path, arm: &Arm, installed: &mut Vec<String>) -> Result<()> {
    let Some(file) = arm
        .system_file
        .as_ref()
        .filter(|file| file.started_by == StartedBy::Adapter && file.recipe.is_some())
    else {
        return Ok(());
    };
    if installed.contains(&arm.system) {
        return Ok(());
    }
    let system = StartedSystem::installed(Path::new(&arm.system), file.clone())?;
    append_command_line(
        run,
        &step_command_line(&["install".to_string(), system.path.display().to_string()]),
    )?;
    system
        .install()
        .with_context(|| format!("installing the system of arm {}", arm.name()))?;
    installed.push(arm.system.clone());
    Ok(())
}

fn start_system(
    run: &Path,
    arm: &Arm,
    comparison: &Comparison,
    args: &RunArgs,
    running: &mut Option<StartedSystem>,
    plan_file: Option<&Path>,
    workload: Option<&WorkloadSpec>,
) -> Result<()> {
    let started = arm
        .system_file
        .as_ref()
        .filter(|file| file.started_by == StartedBy::Benchmark);
    let data_start_ms = started
        .filter(|file| file.takes_data_start())
        .and(workload)
        .and_then(WorkloadSpec::data_start_ms);
    if running.as_ref().is_some_and(|system| {
        started.is_some()
            && system.path == Path::new(&arm.system)
            && system.plan_file.as_deref() == plan_file
            && system.data_start_ms == data_start_ms
    }) {
        return Ok(());
    }
    if let Some(system) = running.take() {
        stop_system(run, &system)?;
    }
    let Some(file) = started else {
        return Ok(());
    };
    let mut system = StartedSystem::new(Path::new(&arm.system), file.clone())?;
    system.table_files_directory = comparison.table_files_directory.clone();
    system.plan_file = plan_file.map(Path::to_path_buf);
    system.data_start_ms = data_start_ms;
    let mut start = vec!["start".to_string(), system.path.display().to_string()];
    if args.skip_listening_socket_check {
        start.push("--skip-listening-socket-check".to_string());
    }
    if let Some(directory) = &system.table_files_directory {
        start.extend([
            "--table-files-directory".to_string(),
            directory.display().to_string(),
        ]);
    }
    if let Some(plan) = &system.plan_file {
        start.extend(["--plan-file".to_string(), plan.display().to_string()]);
    }
    if let Some(ms) = system.data_start_ms {
        start.push(format!("--data-start-ms={ms}"));
    }
    append_command_line(run, &step_command_line(&start))?;
    system
        .start(SocketCheck::from_skip_flag(
            args.skip_listening_socket_check,
        ))
        .with_context(|| format!("starting the system of arm {}", arm.name()))?;
    *running = Some(system);
    Ok(())
}

fn run_arms(
    run: &Path,
    comparison: &Comparison,
    workloads: &[WorkloadSpec],
    args: &RunArgs,
    running: &mut Option<StartedSystem>,
) -> Result<()> {
    let memory_type = args.memory_type.as_deref();
    let mut installed = Vec::new();
    for arm in &comparison.arms {
        let measurement = registry::find::<OneShotQueries>(arm.adapter())
            .ok_or_else(|| anyhow!("unknown system {}", arm.adapter()))?;
        for workload in workloads {
            let result = run
                .join("results")
                .join(arm.adapter())
                .join(format!("{}__{}.one-shot.json", workload.name, arm.arm));
            if result.is_file() {
                eprintln!("keeping {}", result.display());
                continue;
            }
            install_system(run, arm, &mut installed)?;
            start_system(run, arm, comparison, args, running, None, None)?;
            let placeholders = |text: &str| substitute(text, run, &workload.name);
            let mut step = vec![
                "one-shot-queries".to_string(),
                "--run-directory".to_string(),
                run.display().to_string(),
                "--workload".to_string(),
                workload.name.clone(),
                "--system".to_string(),
                arm.system.clone(),
                "--arm".to_string(),
                arm.arm.clone(),
                "--runs".to_string(),
                arm.runs.unwrap_or(comparison.repetition.runs).to_string(),
            ];
            if let Some(variant) = &arm.query_variant {
                step.extend(["--query-variant".to_string(), variant.clone()]);
            }
            for query in &arm.queries {
                step.extend(["--query".to_string(), query.clone()]);
            }
            if comparison.repetition.cold_first_run {
                step.push("--cold-first-run".to_string());
            }
            if let Some(directory) = &comparison.table_files_directory {
                step.extend([
                    "--table-files-directory".to_string(),
                    directory.display().to_string(),
                ]);
            }
            if let Some(governor) = &comparison.cpu_frequency_governor {
                step.extend(["--cpu-frequency-governor".to_string(), governor.clone()]);
            }
            if let Some(memory_type) = memory_type {
                step.extend(["--memory-type".to_string(), memory_type.to_string()]);
            }
            step.extend(sample_interval_flags(comparison));
            match &comparison.arrivals {
                Some(arrivals) if takes_arrival_rates(arm) => step.extend(arrival_flags(arrivals)),
                Some(_) => eprintln!(
                    "arm {} runs the queries one at a time only: it is the truth, and its system takes no queries at an arrival rate",
                    arm.name()
                ),
                None => {}
            }
            step.extend(option_arguments(
                arm.adapter(),
                &(measurement.options)(clap::Command::new("options")),
                &arm.options,
                &placeholders,
            )?);
            let mut words = step.iter().map(std::ffi::OsString::from).collect();
            expand_system::<OneShotQueries>(&mut words, "one-shot-queries")?;
            let step: Vec<String> = words
                .into_iter()
                .map(|word| word.to_string_lossy().into_owned())
                .collect();
            append_command_line(run, &step_command_line(&step))?;
            one_shot_queries_cmd(parse_measurement::<OneShotQueriesArgs, OneShotQueries>(
                &step,
            )?)
            .with_context(|| format!("arm {} on workload {}", arm.name(), workload.name))?;
        }
    }
    Ok(())
}

fn plans_directory(run: &Path, arm: &Arm) -> PathBuf {
    let directory = if arm.takes_plan_at_start() {
        "start-plans"
    } else {
        "plans"
    };
    run.join(directory).join(&arm.arm)
}

fn write_new_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let mut text = serde_json::to_string_pretty(value)?;
    text.push('\n');
    std::fs::write(path, text).with_context(|| format!("writing {}", path.display()))
}

fn make_plans(run: &Path, comparison: &Comparison, workloads: &[WorkloadSpec]) -> Result<()> {
    for arm in comparison.arms.iter().filter(|arm| !arm.in_process()) {
        let variant = run.join("plans").join(&arm.arm);
        std::fs::create_dir_all(&variant)
            .with_context(|| format!("creating {}", variant.display()))?;
        let record_path = variant.join("variant.json");
        let record = arm.variant_record();
        if record_path.exists() {
            let written: VariantRecord = serde_json::from_str(
                &std::fs::read_to_string(&record_path)
                    .with_context(|| format!("reading {}", record_path.display()))?,
            )
            .with_context(|| format!("parsing {}", record_path.display()))?;
            if written != record {
                bail!(
                    "{} is not the arm {}'s; use a new run directory",
                    record_path.display(),
                    arm.name()
                );
            }
        } else {
            write_new_json(&record_path, &record)?;
        }
        let Some(plan) = arm
            .plan
            .as_ref()
            .filter(|plan| plan.source != PlanSource::None)
        else {
            continue;
        };
        let directory = plans_directory(run, arm);
        std::fs::create_dir_all(&directory)
            .with_context(|| format!("creating {}", directory.display()))?;
        for (workload, source) in workloads.iter().zip(&comparison.workloads) {
            let plan_file = directory.join(format!("{}.plan.json", workload.name));
            let no_plan = directory.join(format!("{}.no-plan.json", workload.name));
            if plan_file.exists() || no_plan.exists() {
                eprintln!("{} {}: keeping its plan", workload.name, arm.arm);
                continue;
            }
            let values =
                placeholder_values(run, comparison, arm, &workload.name, source, &plan_file);
            let reason = match plan.source {
                PlanSource::File => {
                    let text = plan.file.as_deref().unwrap_or_default();
                    let path = std::path::absolute(replace_placeholders(text, &values)?)?;
                    if !path.is_file() && !(path.is_dir() && arm.takes_plan_at_start()) {
                        bail!(
                            "arm {}: plan.file {text} is {}, and there is no such file",
                            arm.name(),
                            path.display()
                        );
                    }
                    copy_plan(&path, &plan_file).with_context(|| {
                        format!("copying {} to {}", path.display(), plan_file.display())
                    })?;
                    None
                }
                PlanSource::Command => {
                    plan_by_command(run, arm, &plan.command, &values, &workload.name, &plan_file)?
                }
                PlanSource::None => None,
            };
            match reason {
                None => eprintln!("{} {}: plan", workload.name, arm.arm),
                Some(reason) => {
                    eprintln!("{} {}: no plan ({reason})", workload.name, arm.arm);
                    let _ = if plan_file.is_dir() {
                        std::fs::remove_dir_all(&plan_file)
                    } else {
                        std::fs::remove_file(&plan_file)
                    };
                    write_new_json(&no_plan, &NoPlanRecord { reason })?;
                }
            }
        }
    }
    Ok(())
}

fn placeholder_values<'a>(
    run: &Path,
    comparison: &'a Comparison,
    arm: &Arm,
    workload: &str,
    source: &Path,
    plan_file: &Path,
) -> BTreeMap<&'a str, String> {
    let mut values: BTreeMap<&str, String> = comparison
        .placeholders
        .iter()
        .map(|(name, value)| (name.as_str(), value.clone()))
        .collect();
    values.insert("workload", workload.to_string());
    values.insert("workload_file", source.display().to_string());
    values.insert(
        "workload_directory",
        source
            .parent()
            .unwrap_or(Path::new("."))
            .display()
            .to_string(),
    );
    values.insert("plan_file", plan_file.display().to_string());
    values.insert("run_directory", run.display().to_string());
    if let Some(directory) = arm
        .system_file
        .as_ref()
        .and_then(|file| file.install_directory.as_ref())
    {
        values.insert("install_directory", directory.display().to_string());
    }
    values
}

fn copy_plan(from: &Path, to: &Path) -> std::io::Result<()> {
    if from.is_file() {
        return std::fs::copy(from, to).map(|_| ());
    }
    std::fs::create_dir(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        copy_plan(&entry.path(), &to.join(entry.file_name()))?;
    }
    Ok(())
}

fn planning_cost_path(run: &Path, arm: &Arm, workload: &str) -> PathBuf {
    run.join("planning-costs")
        .join(&arm.arm)
        .join(format!("{workload}.json"))
}

fn plan_by_command(
    run: &Path,
    arm: &Arm,
    command: &[String],
    values: &BTreeMap<&str, String>,
    workload: &str,
    plan_file: &Path,
) -> Result<Option<String>> {
    let words = command
        .iter()
        .map(|word| replace_placeholders(word, values))
        .collect::<Result<Vec<_>>>()
        .with_context(|| format!("arm {}: plan.command", arm.name()))?;
    append_command_line(run, &words)?;
    let logs = run.join("plan-logs").join(&arm.arm);
    std::fs::create_dir_all(&logs).with_context(|| format!("creating {}", logs.display()))?;
    let log_path = logs.join(format!("{workload}.log"));
    let log = std::fs::File::create(&log_path)
        .with_context(|| format!("creating {}", log_path.display()))?;
    let measured = run_measured(
        std::process::Command::new(&words[0])
            .args(&words[1..])
            .stdin(std::process::Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log),
    );
    let (status, cost) = match measured {
        Ok(measured) => measured,
        Err(error) => return Ok(Some(format!("running {}: {error}", words[0]))),
    };
    let cost_path = planning_cost_path(run, arm, workload);
    std::fs::create_dir_all(cost_path.parent().unwrap_or(run))
        .with_context(|| format!("creating the directory of {}", cost_path.display()))?;
    write_new_json(&cost_path, &cost)?;
    let written = if plan_file.is_dir() {
        arm.takes_plan_at_start() && std::fs::read_dir(plan_file)?.next().is_some()
    } else {
        std::fs::metadata(plan_file).is_ok_and(|file| file.len() > 0)
    };
    if status.success() && written {
        return Ok(None);
    }
    let text = std::fs::read_to_string(&log_path).unwrap_or_default();
    let lines: Vec<&str> = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    let error = lines.iter().rev().find(|line| {
        let lower = line.to_ascii_lowercase();
        lower.starts_with("error:") || lower.starts_with("error ")
    });
    Ok(Some(error.or(lines.last()).map_or_else(
        || "no plan file written".to_string(),
        |line| line.to_string(),
    )))
}

enum StartPlan {
    NotNeeded,
    Plan(PathBuf),
    NoPlan(String),
}

fn start_plan(run: &Path, arm: &Arm, workload: &str) -> Result<StartPlan> {
    if !arm.takes_plan_at_start() {
        return Ok(StartPlan::NotNeeded);
    }
    let directory = plans_directory(run, arm);
    let plan_file = directory.join(format!("{workload}.plan.json"));
    if plan_file.exists() {
        return Ok(StartPlan::Plan(plan_file));
    }
    let no_plan = directory.join(format!("{workload}.no-plan.json"));
    let record: NoPlanRecord = serde_json::from_str(
        &std::fs::read_to_string(&no_plan)
            .with_context(|| format!("reading {}", no_plan.display()))?,
    )
    .with_context(|| format!("parsing {}", no_plan.display()))?;
    Ok(StartPlan::NoPlan(record.reason))
}

fn run_periodic_arms(
    run: &Path,
    comparison: &Comparison,
    workloads: &[WorkloadSpec],
    args: &RunArgs,
    running: &mut Option<StartedSystem>,
) -> Result<()> {
    let mut installed = Vec::new();
    for arm in &comparison.arms {
        for workload in workloads {
            if arm.in_process() {
                if let Some(system) = running.take() {
                    stop_system(run, &system)?;
                }
                run_in_process(run, comparison, arm, workload, args)?;
                continue;
            }
            let results = run.join("results").join(arm.adapter());
            let cell = results.join(format!("{}__{}.cell.json", workload.name, arm.arm));
            if cell.is_file() {
                eprintln!("keeping {}", cell.display());
                continue;
            }
            let plan_file = match start_plan(run, arm, &workload.name)? {
                StartPlan::NotNeeded => None,
                StartPlan::Plan(path) => Some(path),
                StartPlan::NoPlan(reason) => {
                    std::fs::create_dir_all(&results)
                        .with_context(|| format!("creating {}", results.display()))?;
                    write_new_json(
                        &cell,
                        &EngineRunCell {
                            engine: arm.adapter().to_string(),
                            workload: workload.name.clone(),
                            variant: arm.arm.clone(),
                            outcome: CellOutcome::NoPlan { reason },
                        },
                    )?;
                    eprintln!("{} {}: no plan to start with", workload.name, arm.name());
                    continue;
                }
            };
            install_system(run, arm, &mut installed)?;
            start_system(
                run,
                arm,
                comparison,
                args,
                running,
                plan_file.as_deref(),
                Some(workload),
            )?;
            let mut step = vec![
                "periodic-queries".to_string(),
                "--run-directory".to_string(),
                run.display().to_string(),
                "--workload".to_string(),
                workload.name.clone(),
                "--system".to_string(),
                arm.system.clone(),
                "--arm".to_string(),
                arm.arm.clone(),
                "--runs".to_string(),
                arm.runs.unwrap_or(comparison.repetition.runs).to_string(),
            ];
            step.extend(common_periodic_flags(comparison, args));
            if let Some(core) = &comparison.core {
                step.extend(["--core".to_string(), setting_text(core)]);
            }
            if let Some(governor) = &comparison.cpu_frequency_governor {
                step.extend(["--cpu-frequency-governor".to_string(), governor.clone()]);
            }
            step.extend(speed_and_schedule_flags(comparison));
            step.extend(sample_interval_flags(comparison));
            if args.flame_graphs {
                let call_graph = arm
                    .system_file
                    .as_ref()
                    .and_then(|file| file.call_graph)
                    .ok_or_else(|| {
                        anyhow!(
                            "arm {}: --flame-graphs needs call_graph in its system file",
                            arm.name()
                        )
                    })?;
                let call_graph = serde_json::to_value(call_graph)?;
                step.push(format!("--flame-graphs={}", setting_text(&call_graph)));
            }
            let measurement = registry::find::<PeriodicQueries>(arm.adapter())
                .ok_or_else(|| anyhow!("unknown system {}", arm.adapter()))?;
            step.extend(option_arguments(
                arm.adapter(),
                &(measurement.options)(clap::Command::new("options")),
                &arm.options,
                &|text: &str| substitute(text, run, &workload.name),
            )?);
            let mut words = step.iter().map(std::ffi::OsString::from).collect();
            expand_system::<PeriodicQueries>(&mut words, "periodic-queries")?;
            let step: Vec<String> = words
                .into_iter()
                .map(|word| word.to_string_lossy().into_owned())
                .collect();
            append_command_line(run, &step_command_line(&step))?;
            periodic_queries_cmd(parse_measurement::<PeriodicQueriesArgs, PeriodicQueries>(
                &step,
            )?)
            .with_context(|| format!("arm {} on workload {}", arm.name(), workload.name))?;
            if comparison.schedule.is_some() && !args.keep_running {
                if let Some(system) = running.take() {
                    measure_storage(run, arm, &workload.name, &system)?;
                    stop_system(run, &system)?;
                }
            }
        }
    }
    Ok(())
}

fn storage_path(run: &Path, arm: &Arm, workload: &str) -> PathBuf {
    run.join("results")
        .join(arm.adapter())
        .join(format!("{workload}__{}.storage.json", arm.arm))
}

/// A failure is printed and the run goes on: the arm's answers and times are
/// already on disk, and its storage reads "not measured".
fn measure_storage(run: &Path, arm: &Arm, workload: &str, system: &StartedSystem) -> Result<()> {
    match system.measure_storage() {
        Ok(Some(storage)) => write_new_json(&storage_path(run, arm, workload), &storage),
        Ok(None) => Ok(()),
        Err(error) => {
            eprintln!("{workload} {}: storage not measured: {error:#}", arm.name());
            Ok(())
        }
    }
}

fn read_json_if_written<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    if !path.is_file() {
        return Ok(None);
    }
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    serde_json::from_str(&text)
        .with_context(|| format!("parsing {}", path.display()))
        .map(Some)
}

fn scheduled_report(run: &Path, comparison: &Comparison, workloads: &[WorkloadSpec]) -> Result<()> {
    let mut arms = Vec::new();
    for workload in workloads {
        for arm in comparison.arms.iter().filter(|arm| !arm.in_process()) {
            let summary = run
                .join("results")
                .join(arm.adapter())
                .join(format!("{}__{}.scheduled.json", workload.name, arm.arm));
            arms.push(ArmResult {
                workload: workload.name.clone(),
                system: arm.name(),
                server_flags: arm
                    .system_file
                    .as_ref()
                    .map(|file| file.flags.clone())
                    .unwrap_or_default(),
                summary: read_json_if_written(&summary)?,
                storage: read_json_if_written::<Vec<ComponentStorage>>(&storage_path(
                    run,
                    arm,
                    &workload.name,
                ))?,
                planning: read_json_if_written::<PlanningCost>(&planning_cost_path(
                    run,
                    arm,
                    &workload.name,
                ))?,
            });
        }
    }
    write_scheduled_report(run, &arms)?;
    eprintln!("wrote {}", run.join("scheduled-summary.md").display());
    Ok(())
}

fn sample_interval_flags(comparison: &Comparison) -> Vec<String> {
    comparison
        .cpu_and_memory_sample_interval_ms
        .map(|interval_ms| {
            vec![
                "--cpu-and-memory-sample-interval-ms".to_string(),
                interval_ms.to_string(),
            ]
        })
        .unwrap_or_default()
}

fn common_periodic_flags(comparison: &Comparison, args: &RunArgs) -> Vec<String> {
    let mut flags = Vec::new();
    if let Some(warmup_runs) = comparison.repetition.warmup_runs {
        flags.extend(["--warmup-runs".to_string(), warmup_runs.to_string()]);
    }
    if let Some(directory) = &comparison.data_root {
        flags.extend(["--data-root".to_string(), directory.display().to_string()]);
    }
    if let Some(fraction) = comparison.max_core_busy {
        flags.extend(["--max-core-busy".to_string(), fraction.to_string()]);
    }
    if let Some(memory_type) = &args.memory_type {
        flags.extend(["--memory-type".to_string(), memory_type.clone()]);
    }
    flags
}

#[cfg(feature = "planeval")]
fn run_in_process(
    run: &Path,
    comparison: &Comparison,
    arm: &Arm,
    workload: &WorkloadSpec,
    args: &RunArgs,
) -> Result<()> {
    let results = run.join("results").join(IN_PROCESS_SYSTEM);
    let output = results.join(format!(
        "{}__{}.plan-in-process.json",
        workload.name, arm.arm
    ));
    if output.is_file() {
        eprintln!("keeping {}", output.display());
        return Ok(());
    }
    std::fs::create_dir_all(&results).with_context(|| format!("creating {}", results.display()))?;
    let mut step = vec![
        "plan-in-process".to_string(),
        "--workload".to_string(),
        run.join("workloads")
            .join(format!("{}.json", workload.name))
            .display()
            .to_string(),
        "--output".to_string(),
        output.display().to_string(),
        "--runs".to_string(),
        arm.runs.unwrap_or(comparison.repetition.runs).to_string(),
    ];
    step.extend(common_periodic_flags(comparison, args));
    if let Some(core) = comparison.core.as_ref().map(setting_text) {
        if core != "none" {
            step.extend(["--core".to_string(), core]);
        }
    }
    step.extend(option_arguments(
        IN_PROCESS_SYSTEM,
        &in_process_options(),
        &arm.options,
        &|text: &str| substitute(text, run, &workload.name),
    )?);
    append_command_line(run, &step_command_line(&step))?;
    let parsed = parse_step::<InProcessStep>(&step)?;
    crate::benchmark_external_cmd::holding_governor(
        comparison.cpu_frequency_governor.as_deref(),
        || system_bench::planeval::plan_in_process::plan_in_process(parsed.args),
    )
    .with_context(|| format!("arm {} on workload {}", arm.name(), workload.name))?;
    println!("{}", output.display());
    Ok(())
}

#[cfg(not(feature = "planeval"))]
fn run_in_process(
    _run: &Path,
    _comparison: &Comparison,
    arm: &Arm,
    _workload: &WorkloadSpec,
    _args: &RunArgs,
) -> Result<()> {
    check_in_process_arm(arm)
}

fn parse_step<T: Parser>(step: &[String]) -> Result<T> {
    T::try_parse_from(step).map_err(|error| anyhow!("{}: {error}", step[0]))
}

fn step_command_line(step: &[String]) -> Vec<String> {
    ["asapbench", "system-bench"]
        .into_iter()
        .map(String::from)
        .chain(step.iter().cloned())
        .chain(
            aqpbm_core::settings::chosen()
                .into_iter()
                .flat_map(|(name, value)| {
                    ["--benchmark-setting".to_string(), format!("{name}={value}")]
                }),
        )
        .collect()
}

fn append_command_line(run: &Path, words: &[String]) -> Result<()> {
    let path = run.join("command-lines.txt");
    let mut line = words
        .iter()
        .map(|word| shell_word(word))
        .collect::<Vec<_>>()
        .join(" ");
    line.push('\n');
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .and_then(|mut file| file.write_all(line.as_bytes()))
        .with_context(|| format!("writing {}", path.display()))
}

fn shell_word(word: &str) -> String {
    if !word.is_empty()
        && word
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_-./=:,+@%{}".contains(c))
    {
        word.to_string()
    } else {
        format!("'{}'", word.replace('\'', "'\\''"))
    }
}

fn write_comparison(run: &Path, comparison: &Comparison) -> Result<()> {
    let path = run.join("comparison.json");
    let mut text = serde_json::to_string_pretty(comparison)?;
    text.push('\n');
    if path.exists() {
        let written: Value = serde_json::from_str(
            &std::fs::read_to_string(&path)
                .with_context(|| format!("reading {}", path.display()))?,
        )
        .with_context(|| format!("parsing {}", path.display()))?;
        if written != serde_json::to_value(comparison)? {
            bail!(
                "{} was written by a different comparison; resume with the same comparison file and command-line settings, or use a new run directory",
                path.display()
            );
        }
        return Ok(());
    }
    std::fs::write(&path, text).with_context(|| format!("writing {}", path.display()))
}

fn prepare_workload(source: &Path, run: &Path, comparison: &Comparison) -> Result<WorkloadSpec> {
    let text =
        std::fs::read_to_string(source).with_context(|| format!("reading {}", source.display()))?;
    let mut value: Value =
        serde_json::from_str(&text).with_context(|| format!("parsing {}", source.display()))?;
    let fields = value
        .as_object_mut()
        .ok_or_else(|| anyhow!("{}: a workload is a JSON object", source.display()))?;
    fields.entry("queries").or_insert(Value::Array(Vec::new()));
    fields.entry("data").or_insert(Value::Array(Vec::new()));
    let workload: WorkloadSpec = serde_json::from_value(value.clone())
        .with_context(|| format!("reading the workload {}", source.display()))?;
    if comparison.measurement == Measurement::PeriodicQueries {
        check_periodic_workload(&workload)
            .with_context(|| format!("workload {}", source.display()))?;
        return store_workload(run, workload, value);
    }
    if comparison.measurement == Measurement::WriteThroughput {
        check_write_throughput_workload(&workload)
            .with_context(|| format!("workload {}", source.display()))?;
        return store_workload(run, workload, value);
    }
    check_workload(&workload, comparison.table_files_directory.as_deref())
        .with_context(|| format!("workload {}", source.display()))?;
    for (query, written) in workload.one_shot_queries.iter().zip(
        value["one_shot_queries"]
            .as_array_mut()
            .into_iter()
            .flatten(),
    ) {
        if written.get("group_by_column_positions").is_some() {
            continue;
        }
        let sql = |dialect: Option<&SqlDialect>| {
            query.texts.iter().find(|text| {
                text.language == QueryLanguage::Sql && text.dialect.as_ref() == dialect
            })
        };
        let text = sql(Some(&SqlDialect::new(duckdb_command_line::DIALECT)))
            .or_else(|| sql(None))
            .ok_or_else(|| anyhow!("query {} has no plain or DuckDB SQL text", query.id))?;
        let positions =
            duckdb_command_line::group_by_column_positions(&comparison.duckdb_program, &text.text)
                .map_err(|error| anyhow!("query {}: {error}", query.id))?;
        eprintln!("query {}: group columns {positions:?}", query.id);
        written["group_by_column_positions"] = serde_json::to_value(positions)?;
    }
    let workload: WorkloadSpec = serde_json::from_value(value.clone())?;
    store_workload(run, workload, value)
}

fn store_workload(run: &Path, workload: WorkloadSpec, value: Value) -> Result<WorkloadSpec> {
    let path = run
        .join("workloads")
        .join(format!("{}.json", workload.name));
    if path.exists() {
        let stored: Value = serde_json::from_str(
            &std::fs::read_to_string(&path)
                .with_context(|| format!("reading {}", path.display()))?,
        )
        .with_context(|| format!("parsing {}", path.display()))?;
        if stored != value && has_results(run, &workload.name)? {
            bail!(
                "{} holds a different workload {} with results; use a new run directory",
                path.display(),
                workload.name
            );
        }
    }
    let mut text = serde_json::to_string_pretty(&value)?;
    text.push('\n');
    std::fs::write(&path, text).with_context(|| format!("writing {}", path.display()))?;
    Ok(workload)
}

fn has_results(run: &Path, workload: &str) -> Result<bool> {
    let prefix = format!("{workload}__");
    for system in std::fs::read_dir(run.join("results"))? {
        let system = system?.path();
        if !system.is_dir() {
            continue;
        }
        let adapter = system.file_name().unwrap_or_default().to_string_lossy();
        if write_throughput_results(run, &adapter)?
            .iter()
            .any(|result| result["workload"] == workload)
        {
            return Ok(true);
        }
        for file in std::fs::read_dir(&system)? {
            let name = file?.file_name();
            let name = name.to_string_lossy();
            if name.starts_with(&prefix)
                && [".one-shot.json", ".cell.json", ".plan-in-process.json"]
                    .iter()
                    .any(|suffix| name.ends_with(suffix))
            {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn check_periodic_workload(workload: &WorkloadSpec) -> Result<()> {
    if !result_name(&workload.name) {
        bail!("the name must be letters, digits, '-', '_' and '.', not start with '.', and not contain '__'");
    }
    if workload.schedule.is_some() {
        check_scheduled_data(workload)?;
    } else if workload.queries.is_empty() {
        bail!("no queries");
    }
    workload.check().map_err(anyhow::Error::msg)
}

fn check_write_throughput_workload(workload: &WorkloadSpec) -> Result<()> {
    if !result_name(&workload.name) {
        bail!("the name must be letters, digits, '-', '_' and '.', not start with '.', and not contain '__'");
    }
    if workload.data.is_empty() == workload.data_files.is_empty() || workload.schedule.is_some() {
        bail!("a write-throughput workload has either data (each metric's description, generated while it is written) or data_files (recorded samples), and no schedule");
    }
    Ok(())
}

fn check_workload(workload: &WorkloadSpec, table_files_directory: Option<&Path>) -> Result<()> {
    if !result_name(&workload.name) {
        bail!("the name must be letters, digits, '-', '_' and '.', not start with '.', and not contain '__'");
    }
    if workload.one_shot_queries.is_empty() {
        bail!("no one_shot_queries");
    }
    if let Some(directory) = table_files_directory {
        for table in &workload.tables {
            if !directory.join(&table.file_name).is_file() {
                bail!(
                    "table {}: no {} in {}",
                    table.name,
                    table.file_name,
                    directory.display()
                );
            }
        }
    }
    let mut ids = BTreeSet::new();
    for query in &workload.one_shot_queries {
        if query.id.is_empty()
            || query.id.chars().any(char::is_whitespace)
            || !ids.insert(&query.id)
        {
            bail!(
                "query id '{}' must be unique, non-empty and without spaces",
                query.id
            );
        }
        if query.texts.is_empty() {
            bail!("query {}: needs a list of texts", query.id);
        }
        for (variant, texts) in &query.variants {
            if variant.is_empty()
                || variant.contains("__")
                || variant == "exact"
                || variant == "defaults"
                || !variant
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
            {
                bail!("query {} variant {variant}: a variant is named with letters, digits, '-' and '_', other than exact and defaults", query.id);
            }
            if texts.is_empty() {
                bail!(
                    "query {} variant {variant}: needs a list of texts",
                    query.id
                );
            }
        }
    }
    Ok(())
}

fn check_arms_against_workloads(comparison: &Comparison, workloads: &[WorkloadSpec]) -> Result<()> {
    if comparison.measurement == Measurement::PeriodicQueries {
        for workload in workloads {
            match (comparison.schedule.is_some(), workload.schedule.is_some()) {
                (false, true) => bail!(
                    "workload {} has a schedule: give the comparison a schedule block, schedule: {{}} for the defaults",
                    workload.name
                ),
                (true, false) => bail!(
                    "workload {} has no schedule, and the comparison's schedule block is for workloads that have one; run it in a comparison without a schedule",
                    workload.name
                ),
                _ => {}
            }
        }
    }
    for arm in &comparison.arms {
        for workload in workloads {
            if let Some(variant) = &arm.query_variant {
                let variants: BTreeSet<&String> = workload
                    .one_shot_queries
                    .iter()
                    .flat_map(|query| query.variants.keys())
                    .collect();
                if !variants.contains(variant) {
                    bail!(
                        "arm {}: workload {} has no variant '{variant}'; it has {variants:?}",
                        arm.name(),
                        workload.name
                    );
                }
            }
            for query in &arm.queries {
                if !workload
                    .one_shot_queries
                    .iter()
                    .any(|known| &known.id == query)
                {
                    bail!(
                        "arm {}: workload {} has no query {query}",
                        arm.name(),
                        workload.name
                    );
                }
            }
            check_arrivals_against_workload(comparison, arm, workload)?;
        }
    }
    Ok(())
}

fn check_arrivals_against_workload(
    comparison: &Comparison,
    arm: &Arm,
    workload: &WorkloadSpec,
) -> Result<()> {
    let (Some(arrivals), Some(system)) = (
        &comparison.arrivals,
        registry::find::<OneShotQueries>(arm.adapter()).filter(|system| system.arrival_rates),
    ) else {
        return Ok(());
    };
    let dialect = SqlDialect::new(system.dialect);
    let queries = workload
        .one_shot_queries
        .iter()
        .filter(|query| arm.queries.is_empty() || arm.queries.contains(&query.id))
        .filter(|query| {
            query
                .sql_for(&dialect, arm.query_variant.as_deref())
                .is_some()
        })
        .count();
    arrivals.check_for_queries(queries).map_err(|error| {
        anyhow!(
            "arrivals: arm {} on workload {}: {error}",
            arm.name(),
            workload.name
        )
    })
}

#[cfg(target_os = "linux")]
fn pin_process(cpus: &str) -> Result<()> {
    let cpus = aqpbm_core::harness::protocol::parse_cpu_list(cpus)?;
    let set_bytes = std::mem::size_of::<libc::cpu_set_t>();
    let status = unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        for cpu in &cpus {
            if *cpu >= 8 * set_bytes {
                bail!(
                    "cpu {cpu} is beyond the {} CPUs a CPU set holds",
                    8 * set_bytes
                );
            }
            libc::CPU_SET(*cpu, &mut set);
        }
        libc::sched_setaffinity(0, set_bytes, &set)
    };
    if status != 0 {
        bail!(
            "pinning to cpus {cpus:?}: {}",
            std::io::Error::last_os_error()
        );
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn pin_process(_cpus: &str) -> Result<()> {
    bail!("cpus pins the run with Linux's sched_setaffinity; on this system leave cpus out")
}

#[cfg(unix)]
fn give_back_to_sudo_user(run: &Path, created: &[PathBuf], comparison: &Comparison) {
    let (Some(uid), Some(gid)) = (
        std::env::var("SUDO_UID")
            .ok()
            .and_then(|id| id.parse().ok()),
        std::env::var("SUDO_GID")
            .ok()
            .and_then(|id| id.parse().ok()),
    ) else {
        return;
    };
    if unsafe { libc::geteuid() } != 0 {
        return;
    }
    let give = |path: &Path| {
        if let Err(error) = std::os::unix::fs::chown(path, Some(uid), Some(gid)) {
            eprintln!("giving {} back to user {uid}: {error}", path.display());
        }
    };
    for path in created {
        give(path);
    }
    let mut directories = vec![run.to_path_buf()];
    while let Some(directory) = directories.pop() {
        give(&directory);
        for entry in std::fs::read_dir(&directory)
            .into_iter()
            .flatten()
            .flatten()
        {
            let path = entry.path();
            if path.is_dir() && !path.is_symlink() {
                directories.push(path);
            } else {
                give(&path);
            }
        }
    }
    let workloads: Vec<String> = std::fs::read_dir(run.join("workloads"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().to_string();
            name.strip_suffix(".json").map(str::to_string)
        })
        .collect();
    for arm in &comparison.arms {
        let Some(Value::String(database)) = arm.option("duckdb_database") else {
            continue;
        };
        for workload in &workloads {
            let database = substitute(database, run, workload);
            for file in [database.clone(), format!("{database}.wal")] {
                if Path::new(&file).exists() {
                    give(Path::new(&file));
                }
            }
        }
    }
}

#[cfg(not(unix))]
fn give_back_to_sudo_user(_run: &Path, _created: &[PathBuf], _comparison: &Comparison) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plan_that_is_a_directory_is_copied_with_every_file() {
        let root = std::env::temp_dir().join(format!("asapbench-copy-plan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("plan/more")).unwrap();
        std::fs::write(root.join("plan/a.yaml"), "a").unwrap();
        std::fs::write(root.join("plan/more/b.yaml"), "b").unwrap();
        copy_plan(&root.join("plan"), &root.join("copy")).unwrap();
        assert_eq!(std::fs::read(root.join("copy/a.yaml")).unwrap(), b"a");
        assert_eq!(std::fs::read(root.join("copy/more/b.yaml")).unwrap(), b"b");
        std::fs::remove_dir_all(&root).unwrap();
    }
}
