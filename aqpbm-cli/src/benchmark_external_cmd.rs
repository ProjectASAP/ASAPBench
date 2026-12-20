//! `approxbench benchmark-external`: run one engine over a run directory, or join
//! every engine run's cells into the report.
//!
//! Example: `approxbench benchmark-external run --run-directory R --engine fake`, then
//! `approxbench benchmark-external report --run-directory R --truth fake/v1`.

use std::collections::BTreeMap;
use std::path::PathBuf;

use anyhow::{bail, Context, Result};
use aqpbm_core::harness::benchmark_external::{
    check_dialects, read_workloads, report, run_engine, write_report, EngineRunSetup, ReportTruth,
};
use aqpbm_core::harness::cpu_frequency::{governors, HeldGovernor, LINUX_CPU_ROOT};
use aqpbm_core::harness::data::PreparedDataLocation;
use aqpbm_core::harness::engine::ArmSpec;
use aqpbm_core::harness::engine::WorkloadSpec;
use aqpbm_core::harness::machine::MachineDescription;
use aqpbm_core::harness::one_shot::{
    run_one_shot_queries, OneShotSchedule, OneShotSetup, LINUX_DROP_CACHES,
};
use aqpbm_core::harness::one_shot_report::{
    one_shot_report, write_one_shot_report, ConfigurationName,
};
use aqpbm_core::harness::protocol::{
    load_probe_for, MeasurementClocks, OsCpuClock, ProcessCpuFiles, Protocol,
};
use aqpbm_core::harness::run_directory::RunDirectory;
use aqpbm_core::harness::schedule::{ScheduledRunSettings, WrittenThrough};
use aqpbm_core::harness::scheduled_run::check_write_batching;
use aqpbm_core::harness::write_throughput::{run_write_throughput, WriteLoad};
use clap::{Parser, Subcommand};
use system_bench::registry::{
    self, OneShotQueries, PeriodicQueries, SystemOptions, WriteThroughput,
};

#[derive(Parser, Debug)]
pub struct BenchmarkExternalArgs {
    #[command(subcommand)]
    pub command: BenchmarkExternalCmd,
}

#[derive(Subcommand, Debug)]
pub enum BenchmarkExternalCmd {
    /// Run every (workload, variant) cell of the run directory on one engine.
    Run(Box<RunArgs>),
    /// Join every engine run's cells into summary.csv, summary.md, accuracy.csv and scores.csv.
    Report(ReportArgs),
    #[command(
        about = "Load one engine through concurrent sample writers and append its acknowledged samples per second, CPU and memory to results/<engine>/write-throughput.jsonl"
    )]
    WriteThroughput(Box<WriteThroughputArgs>),
    #[command(
        about = "Run a workload's one-shot queries on one engine configuration and write results/<engine>/<workload>__<configuration>.one-shot.json"
    )]
    OneShotQueries(Box<OneShotQueriesArgs>),
    #[command(
        about = "Join the one-shot results into one-shot-summary.csv, one-shot-summary.md and one-shot-tables.csv"
    )]
    OneShotReport(OneShotReportArgs),
    #[command(
        about = "Compare two scheduled runs of one workload request by request: the reference's answers against the candidate's, and each side's failures"
    )]
    CompareScheduled(CompareScheduledArgs),
}

#[derive(Parser, Debug)]
#[command(next_line_help = true)]
pub struct CompareScheduledArgs {
    #[arg(
        long,
        help = "The reference run's <workload>__<variant>.requests.jsonl.zst"
    )]
    pub reference: PathBuf,
    #[arg(
        long,
        required = true,
        help = "The candidate run's <workload>__<variant>.requests.jsonl.zst; give it once per part when the candidate ran its queries in parts"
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
        help = "Directory that gets <name>.comparison.json, <name>.queries.json and <name>.compared.jsonl.zst"
    )]
    pub out_directory: PathBuf,
    #[arg(long, help = "The name the written files start with")]
    pub name: String,
}

#[derive(Parser, Debug)]
pub struct RunArgs {
    /// The run directory: workloads/, plans/<variant>/, results/.
    #[arg(long)]
    pub run_directory: PathBuf,
    /// The engine: `fake` (the harness's own fake engine), `clickhouse`,
    /// `victoriametrics` or `asapquery-backend`.
    #[arg(long)]
    pub engine: String,
    /// Only these variants (repeatable); every variant under plans/ by default.
    #[arg(long = "variant")]
    pub variants: Vec<String>,
    /// The core the harness pins each step to.
    #[arg(long, default_value_t = 0)]
    pub core: usize,
    /// Runs discarded before measuring, per step.
    #[arg(long, default_value_t = Protocol::default().warmup_runs)]
    pub warmup: u32,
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
        help = "Directory that approxbench prepare-data wrote the data files' time-ordered copies to; default $ASAPBENCH_PREPARED_ROOT, else <data-root>/.asapbench-prepared"
    )]
    pub prepared_root: Option<PathBuf>,
    #[arg(
        long,
        help = "The --block-samples approxbench prepare-data was given, so its copies are found rather than prepared again; default that command's default"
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
        help = "A workload with a schedule: send each request no earlier than its send time after the first divided by this; omitted sends each request as soon as the previous one is answered"
    )]
    pub schedule_speed: Option<f64>,
    #[arg(
        long,
        default_value_t = ScheduledRunSettings::default().senders,
        help = "A workload with a schedule: requests in flight at once; more than 1 sends at the schedule's times (needs --schedule-speed, unless --written-through data-end, where omitting it sends every request as soon as a sender is free) and reports latency and server totals per second instead of each request's server CPU"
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
        long = "network-interface",
        help = "A workload with a schedule: a network interface of this host, such as eth1, whose received and sent bytes are read from /proc/net/dev at the run's start and end, and every second with more than one sender (repeatable); omitted reads none"
    )]
    pub network_interfaces: Vec<String>,
    #[command(flatten)]
    pub systems: SystemOptions<PeriodicQueries>,
}

#[derive(clap::ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum WrittenThroughChoice {
    SendTime,
    DataEnd,
}

#[derive(Parser, Debug)]
#[command(next_line_help = true)]
pub struct WriteThroughputArgs {
    #[arg(
        long,
        help = "The run directory: the workload is read from its workloads/, and the result is appended to results/<engine>/write-throughput.jsonl"
    )]
    pub run_directory: PathBuf,
    #[arg(long, help = "The engine to load: asapquery-precompute-engine")]
    pub engine: String,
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
        help = "A CPU frequency governor held on every CPU during the measurement and restored afterwards, for example performance; needs root; omitted: the governor is left as it is"
    )]
    pub cpu_frequency_governor: Option<String>,
    #[command(flatten)]
    pub systems: SystemOptions<WriteThroughput>,
}

#[derive(Parser, Debug)]
pub struct OneShotQueriesArgs {
    #[arg(
        long,
        help = "The run directory: the workload is read from its workloads/, and the result is written under results/<engine>/"
    )]
    pub run_directory: PathBuf,
    #[arg(
        long,
        help = "The engine to run the queries on: duckdb, clickhouse, pilotdb, postgresql or druid"
    )]
    pub engine: String,
    #[arg(
        long,
        help = "The workload whose one-shot queries run, by name: the run directory holds it as workloads/<name>.json"
    )]
    pub workload: String,
    #[arg(
        long,
        help = "The name the result is written under, as results/<engine>/<workload>__<configuration>.one-shot.json, for example exact; letters, digits, '.', '-' and '_'"
    )]
    pub configuration: String,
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
        help = "Before each query's first run, restart a server engine with its restart command and drop the page cache, as ClickBench's cold runs; needs root"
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
        help = "The directory that holds each table's source file, named by the workload's file_name, for loading a table the engine does not hold yet, for example /data/clickbench"
    )]
    pub data_directory: Option<PathBuf>,
    #[arg(
        long,
        help = "A CPU frequency governor held on every CPU during the run and restored afterwards, for example performance; needs root; omitted: the governor is left as it is"
    )]
    pub cpu_frequency_governor: Option<String>,
    #[command(flatten)]
    pub systems: SystemOptions<OneShotQueries>,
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
pub struct ReportArgs {
    #[arg(long)]
    pub run_directory: PathBuf,
    /// What answers are compared with: `declared` (each query's declared
    /// statistic, computed from the workload's data) or the cells of
    /// `<engine>/<variant>`.
    #[arg(long)]
    pub truth: String,
    #[arg(
        long,
        env = "ASAP_DATASETS",
        default_value = "datasets",
        help = "Directory that imported tables' dataset paths are relative to"
    )]
    pub data_root: PathBuf,
    #[arg(
        long,
        help = "Directory that approxbench prepare-data wrote the data files' time-ordered copies to; default $ASAPBENCH_PREPARED_ROOT, else <data-root>/.asapbench-prepared"
    )]
    pub prepared_root: Option<PathBuf>,
    #[arg(
        long,
        help = "The --block-samples approxbench prepare-data was given, so its copies are found rather than prepared again; default that command's default"
    )]
    pub block_samples: Option<usize>,
}

pub fn run(args: BenchmarkExternalArgs) -> Result<()> {
    match args.command {
        BenchmarkExternalCmd::Run(args) => run_engine_cmd(*args),
        BenchmarkExternalCmd::Report(args) => report_cmd(args),
        BenchmarkExternalCmd::WriteThroughput(args) => write_throughput_cmd(*args),
        BenchmarkExternalCmd::OneShotQueries(args) => one_shot_queries_cmd(*args),
        BenchmarkExternalCmd::OneShotReport(args) => one_shot_report_cmd(args),
        BenchmarkExternalCmd::CompareScheduled(args) => {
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
                        &args.out_directory,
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
                        &args.out_directory,
                        &args.name,
                    )?
                }
            };
            println!("{}", serde_json::to_string_pretty(&comparison)?);
            Ok(())
        }
    }
}

fn one_shot_queries_cmd(args: OneShotQueriesArgs) -> Result<()> {
    let run_directory = RunDirectory::open(&args.run_directory)?;
    let mut workloads = workloads(&run_directory)?;
    let Some(workload) = workloads.remove(&args.workload) else {
        bail!(
            "no workload {} under workloads/; known workloads: {}",
            args.workload,
            workloads.keys().cloned().collect::<Vec<_>>().join(", ")
        );
    };
    let Some(system) = registry::find::<OneShotQueries>(&args.engine) else {
        bail!(
            "unknown engine '{}' for one-shot queries; known engines: {}",
            args.engine,
            registry::names::<OneShotQueries>().join(", ")
        );
    };
    let mut engine = (system.build)(&args.systems.matches)?;
    let schedule = OneShotSchedule {
        runs: args.runs,
        cold_first_run: args.cold_first_run,
        queries: args.queries.clone(),
        query_variant: args.query_variant.clone(),
    };
    let setup = OneShotSetup {
        configuration: &args.configuration,
        schedule: &schedule,
        data_directory: args.data_directory.as_deref(),
        drop_caches: &args.drop_caches_file,
    };
    let cpu_root = std::path::Path::new(LINUX_CPU_ROOT);
    let held = args
        .cpu_frequency_governor
        .as_deref()
        .map(|governor| HeldGovernor::hold(cpu_root, governor))
        .transpose()?;
    if let Some(held) = &held {
        held.restore_on_interrupt_or_panic();
    }
    let in_effect = governors(cpu_root).unwrap_or_default();
    let machine = this_machine();
    let measured = run_one_shot_queries(engine.as_mut(), &workload, &setup, &mut |line| {
        eprintln!("{line}")
    });
    let restored = held.map_or(Ok(()), HeldGovernor::restore);
    if let (Err(error), Err(_)) = (&restored, &measured) {
        eprintln!("restoring the CPU frequency governor: {error}");
    }
    let mut result = measured?;
    result.cpu_frequency_governors = in_effect;
    result.harness_version = Some(system_bench::HARNESS_VERSION.to_string());
    result.machine = machine;
    let path = run_directory.write_one_shot(&result)?;
    println!("{}", path.display());
    restored?;
    Ok(())
}

fn one_shot_report_cmd(args: OneShotReportArgs) -> Result<()> {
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

fn write_throughput_cmd(args: WriteThroughputArgs) -> Result<()> {
    let Some(system) = registry::find::<WriteThroughput>(&args.engine) else {
        bail!(
            "unknown engine '{}' for write throughput; known engines: {}",
            args.engine,
            registry::names::<WriteThroughput>().join(", ")
        );
    };
    let engine = (system.build)(&args.systems.matches)?;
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
    };
    let cpu_root = std::path::Path::new(LINUX_CPU_ROOT);
    let held = args
        .cpu_frequency_governor
        .as_deref()
        .map(|governor| HeldGovernor::hold(cpu_root, governor))
        .transpose()?;
    if let Some(held) = &held {
        held.restore_on_interrupt_or_panic();
    }
    let in_effect = governors(cpu_root).unwrap_or_default();
    let machine = this_machine();
    let clocks = MeasurementClocks::with_calling_thread(&OsCpuClock);
    let measured = run_write_throughput(engine.as_ref(), &workload, &arm, &load, &clocks);
    let restored = held.map_or(Ok(()), HeldGovernor::restore);
    if let (Err(error), Err(_)) = (&restored, &measured) {
        eprintln!("restoring the CPU frequency governor: {error}");
    }
    let mut result = measured?;
    result.cpu_frequency_governors = in_effect;
    result.harness_version = Some(system_bench::HARNESS_VERSION.to_string());
    result.machine = machine;
    run_directory.append_write_throughput(&result)?;
    println!("{}", serde_json::to_string(&result)?);
    restored?;
    Ok(())
}

fn scheduled_settings(args: &RunArgs) -> Result<ScheduledRunSettings> {
    let settings = ScheduledRunSettings {
        written_through: match args.written_through {
            WrittenThroughChoice::SendTime => WrittenThrough::SendTime {
                lag_ms: args.written_through_lag_ms,
            },
            WrittenThroughChoice::DataEnd => WrittenThrough::DataEnd,
        },
        speed: args.schedule_speed,
        senders: args.senders,
        idle_check_interval_ms: args.idle_check_interval_ms,
        samples_per_write: args.samples_per_write,
        harness_late_limit_ms: args.harness_late_limit_ms,
        flush_each_write: args.flush_each_write,
        write_batch_samples: args.write_batch_samples,
        write_flush_interval_ms: args.write_flush_interval_ms,
        network_interfaces: args.network_interfaces.clone(),
    };
    check_write_batching(&settings)?;
    Ok(settings)
}

fn run_engine_cmd(args: RunArgs) -> Result<()> {
    let scheduled = scheduled_settings(&args)?;
    let protocol = Protocol {
        warmup_runs: args.warmup,
        measured_runs: args.runs,
        max_core_busy_fraction: args.max_core_busy,
    };
    let Some(system) = registry::find::<PeriodicQueries>(&args.engine) else {
        bail!(
            "unknown engine '{}'; known engines: {}",
            args.engine,
            registry::names::<PeriodicQueries>().join(", ")
        );
    };
    let engine = (system.build)(&args.systems.matches, &protocol)?;
    let run_directory = RunDirectory::open(&args.run_directory)?;
    let clocks = MeasurementClocks::with_calling_thread(&OsCpuClock);
    // The idle check watches the server's cores for an external server, the
    // harness core for an in-process engine.
    let mut probe = load_probe_for(&engine.cpu_accounting(), &ProcessCpuFiles::os())?;
    workloads(&run_directory)?;
    let only = (!args.variants.is_empty()).then_some(args.variants.as_slice());
    let cells = run_engine(
        &run_directory,
        engine.as_ref(),
        only,
        EngineRunSetup {
            data_root: &args.data_root,
            prepared: &PreparedDataLocation {
                root: args.prepared_root.clone(),
                block_samples: args.block_samples,
            },
            protocol: &protocol,
            core: args.core,
            probe: probe.as_mut(),
            clocks: &clocks,
            args: std::env::args().collect(),
            harness_version: system_bench::HARNESS_VERSION.to_string(),
            machine: this_machine(),
            scheduled,
        },
    )?;
    for cell in cells {
        println!("{} {} {:?}", cell.workload, cell.variant, cell.outcome);
    }
    Ok(())
}

fn report_cmd(args: ReportArgs) -> Result<()> {
    let truth = ReportTruth::parse(&args.truth).map_err(anyhow::Error::msg)?;
    let run_directory = RunDirectory::open(&args.run_directory)?;
    if truth == ReportTruth::Declared {
        workloads(&run_directory)?;
    }
    let prepared = PreparedDataLocation {
        root: args.prepared_root.clone(),
        block_samples: args.block_samples,
    };
    let report = report(&run_directory, &truth, &args.data_root, &prepared)?;
    write_report(&run_directory, &report)?;
    print!("{}", report.summary_markdown());
    Ok(())
}

fn this_machine() -> Option<MachineDescription> {
    system_bench::this_machine()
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

    fn parsed(arguments: &[&str]) -> Result<BenchmarkExternalArgs, clap::Error> {
        BenchmarkExternalArgs::try_parse_from(
            ["benchmark-external"].iter().chain(arguments).copied(),
        )
    }

    fn run_args(arguments: &[&str]) -> RunArgs {
        let mut all = vec!["run", "--run-directory", "r", "--engine", "fake"];
        all.extend_from_slice(arguments);
        match parsed(&all).unwrap().command {
            BenchmarkExternalCmd::Run(args) => *args,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn negative_milliseconds_parse_as_values() {
        let command = parsed(&[
            "compare-scheduled",
            "--reference",
            "r",
            "--candidate",
            "c",
            "--out-directory",
            "o",
            "--name",
            "n",
            "--query-data-age-bounds-ms",
            "-1000,0,1000",
        ])
        .unwrap()
        .command;
        let BenchmarkExternalCmd::CompareScheduled(args) = command else {
            panic!("{command:?}");
        };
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
            "50"
        ]))
        .is_ok());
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
