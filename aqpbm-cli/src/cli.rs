//! CLI surface: the clap argument structs; the logic consuming them is in
//! `sketchbench.rs` and the subcommand modules.

use aqpbm_core::{MergeSplit, TrialMode};
use clap::builder::TypedValueParser;
use clap::{Parser, Subcommand};

use crate::atomic_costs_cmd;
use crate::benchmark_external_cmd;
use crate::derive_schedule_cmd;
use crate::describe_schedule_cmd;
use crate::flatten_cmd;
use crate::prepare_data_cmd;
use crate::run_cmd;
use crate::system_file;
use crate::system_start;

#[derive(Parser, Debug)]
// `max_term_width` is pinned so `--help` renders identically under any
// terminal.
#[command(
    name = "asapbench",
    version,
    about = "Approximate query processing benchmark suite",
    max_term_width = 96
)]
pub struct Cli {
    #[arg(
        long = "benchmark-setting",
        global = true,
        value_name = "NAME=VALUE",
        value_parser = parse_benchmark_setting,
        help = "One of the benchmark's own settings, for example connect_timeout_seconds=10 (repeatable); asapbench benchmark-settings lists them with their defaults, and results record the values used"
    )]
    pub benchmark_settings: Vec<(String, String)>,
    #[command(subcommand)]
    pub command: Cmd,
}

#[derive(Subcommand, Debug)]
#[allow(clippy::large_enum_variant)]
pub enum Cmd {
    #[command(
        subcommand,
        about = "Sketch level: measure one sketch implementation, list them, or reduce their records"
    )]
    SketchBench(SketchBenchCmd),
    #[command(
        subcommand,
        about = "System level: run a workload on one system, report the runs, and prepare workloads"
    )]
    SystemBench(SystemBenchCmd),
    #[command(
        about = "Print every setting of the benchmark itself, set by --benchmark-setting NAME=VALUE or benchmark_settings in a comparison file, with the value in effect and what it means"
    )]
    BenchmarkSettings,
}

fn parse_benchmark_setting(text: &str) -> Result<(String, String), String> {
    let (name, value) = text
        .split_once('=')
        .ok_or_else(|| format!("'{text}' is not NAME=VALUE"))?;
    aqpbm_core::settings::Settings::default().set(name, value)?;
    Ok((name.to_string(), value.to_string()))
}

pub fn print_benchmark_settings() {
    use aqpbm_core::settings::{descriptions, settings, Area};
    for (area, title) in [
        (Area::Sketch, "sketch-bench"),
        (Area::System, "system-bench"),
    ] {
        println!("{title}");
        let values = settings().values(area);
        for setting in descriptions().iter().filter(|setting| setting.area == area) {
            println!("  {} = {}", setting.name, values[setting.name]);
            println!("      {}", setting.meaning);
        }
    }
}

#[derive(Subcommand, Debug)]
#[allow(clippy::large_enum_variant)]
pub enum SketchBenchCmd {
    /// Measure one target of the sketch bundle.
    Run(SketchBenchRunArgs),
    #[command(
        about = "Print every (variant, library) pair this bundle offers, grouped by the algorithm they share knobs with; measures nothing"
    )]
    List,
    /// Reduce a `--flat` JSONL stream to ASAPQuery's atomic-cost table.
    AtomicCosts(atomic_costs_cmd::AtomicCostsArgs),
    /// Group raw (non-`--flat`) JSONL by (sketch, impl, sketch_config,
    /// workload) and fold each group into one `--flat`-shaped row — for
    /// records that came from several invocations of the same cell rather
    /// than one.
    Flatten(flatten_cmd::FlattenArgs),
}

#[derive(Subcommand, Debug)]
pub enum SystemBenchCmd {
    #[command(
        about = "Run a comparison file of one-shot or periodic queries: create the run directory, make each arm's plans, run every arm of every workload, then report"
    )]
    Run(Box<run_cmd::RunArgs>),
    /// Run every (workload, arm) cell of the run directory on one system.
    PeriodicQueries(Box<benchmark_external_cmd::PeriodicQueriesArgs>),
    /// Join every system run's cells into summary.csv, summary.md, accuracy.csv, scores.csv and fidelity.csv.
    PeriodicReport(benchmark_external_cmd::PeriodicReportArgs),
    #[command(
        about = "Run a workload's one-shot queries on one system arm and write results/<system>/<workload>__<arm>.one-shot.json"
    )]
    OneShotQueries(Box<benchmark_external_cmd::OneShotQueriesArgs>),
    #[command(
        about = "Join the one-shot results into one-shot-summary.csv, one-shot-summary.md and one-shot-tables.csv"
    )]
    OneShotReport(benchmark_external_cmd::OneShotReportArgs),
    #[command(
        about = "Load one system through concurrent sample writers and append its acknowledged samples per second, CPU and memory to results/<system>/write-throughput.jsonl"
    )]
    WriteThroughput(Box<benchmark_external_cmd::WriteThroughputArgs>),
    #[command(
        about = "Compare two scheduled runs of one workload request by request: the reference's answers against the candidate's, and each side's failures"
    )]
    CompareScheduled(benchmark_external_cmd::CompareScheduledArgs),
    #[command(
        about = "Prepare a workload's data files once: a time-ordered copy beside the data, and optionally its metric facts"
    )]
    PrepareData(prepare_data_cmd::PrepareDataArgs),
    #[command(
        about = "Describe a workload's schedule, its filter applied: per query its requests' kinds, classes, evaluation times and range steps"
    )]
    DescribeSchedule(describe_schedule_cmd::DescribeScheduleArgs),
    #[command(
        about = "Write a schedule's queries and requests files as one YAML query schedule: each query whose requests repeat at a fixed period as one rule, the rest one by one; then expand it and report whether it gives the same requests"
    )]
    DeriveSchedule(derive_schedule_cmd::DeriveScheduleArgs),
    #[command(
        about = "Plan each query of a workload with ASAPPlanner and run the plan with its executor in this process at every evaluation time; needs asapbench built with --features planeval"
    )]
    PlanInProcess(PlanInProcessArgs),
    #[command(
        about = "Score answers in plan-in-process's output layout, such as another system's, against an exact run's answers and each query's declared truth; plans and runs nothing"
    )]
    ScoreAnswers(system_bench::score_answers::ScoreAnswersArgs),
    #[command(
        about = "List the systems with the measurements each supports; with a system's name, the options it takes in each"
    )]
    Systems(system_file::SystemsArgs),
    #[command(
        about = "Start a system whose system file says started_by: benchmark with its recipe, check it, and write its deployment record",
        long_about = system_start::RECIPE_CONTRACT
    )]
    Start(system_start::StartArgs),
    #[command(
        about = "Run the install verb of a system file's recipe (started_by: benchmark or adapter) and print the install directory; start runs it too, and so does run before the first arm on a system the adapter starts"
    )]
    Install(system_start::InstallArgs),
    #[command(
        about = "Restart a system the benchmark started, with its data deleted, through its recipe's restart verb, and check it again"
    )]
    Restart(system_start::StartArgs),
    #[command(
        about = "Stop a system the benchmark started, through its recipe's down verb, and remove its deployment record"
    )]
    Stop(system_start::StopArgs),
    #[command(
        about = "Report what the machine of a system the benchmark starts lacks (ss, control groups v2, Docker with control groups v2, systemd-run --user, lingering) and the state of its state directory; starts nothing"
    )]
    Check(system_start::StopArgs),
}

#[cfg(feature = "sketch-bench")]
pub type SketchBenchRunArgs = SketchbenchArgs;
#[cfg(not(feature = "sketch-bench"))]
pub type SketchBenchRunArgs = NotInThisBuildArgs;

#[cfg(feature = "planeval")]
pub type PlanInProcessArgs = Box<system_bench::planeval::plan_in_process::PlanInProcessArgs>;
#[cfg(not(feature = "planeval"))]
pub type PlanInProcessArgs = NotInThisBuildArgs;

#[cfg(any(not(feature = "planeval"), not(feature = "sketch-bench")))]
#[derive(clap::Args, Debug)]
pub struct NotInThisBuildArgs {
    #[arg(trailing_var_arg = true, allow_hyphen_values = true, hide = true)]
    pub arguments: Vec<String>,
}

/// One target of the sketch bundle: one variant, one library, one construction
/// point, one dataset.
// `help` is declared by hand at the end so its block lands last, as the reference has it.
#[derive(Parser, Debug)]
#[command(
    disable_help_flag = true,
    override_usage = "asapbench sketch-bench run [OPTIONS] --variant <VARIANT> --library <LIBRARY>"
)]
pub struct SketchbenchArgs {
    /// Accumulator variant, structural detail included: `count-min-sketch` and
    /// `count-min-sketch-fastpath-vector2d` are two of them, because a different hash
    /// strategy gives different estimates. Matched exactly, since one
    /// invocation measures one target. `sketch-bench list` prints every
    /// (variant, library) pair, grouped by the algorithm they share knobs with.
    #[arg(long, required = true, help_heading = "Identity")]
    pub variant: Option<String>,
    /// Implementing library, and only that: `sketch_oxide`, `datasketches`, `asap_sketchlib` or
    /// `polars`. `sketch-bench list` shows which the variant offers. One
    /// invocation measures one (library, config) point; to race several, invoke
    /// once per library.
    #[arg(long = "library", required = true, help_heading = "Identity")]
    pub library: Option<String>,

    /// Construction config for this run: `'k1=v1 k2=v2'`, one value per key.
    /// A comma list is an error: one invocation is one point, never a series.
    /// Nothing is clamped or rounded, so `sketch_config` is the config that ran.
    #[arg(long, help_heading = "Construction")]
    pub config: Option<String>,
    /// Worker threads for the parallel-insert algorithms (`*-parallel`). Every
    /// other target ignores it; `1` is single-threaded.
    #[arg(long, default_value_t = 1, help_heading = "Construction")]
    pub workers: usize,

    /// Generate in-process from a `datagen` spec file (examples in
    /// `configs/datagen/`). Wins over the inline options.
    /// A *list* of specs is a multi-column stream, which only `hydra-*` targets take.
    #[arg(long, help_heading = "Dataset")]
    pub generated_table: Option<String>,
    /// Inline shape: "uniform", "zipf" or "pareto". Ignored when `--generated-table` is
    /// set. Required unless `--generated-table` or `--external-table` is given: a run either
    /// names its shape or names its file, never falls back to one unasked.
    #[arg(
        long,
        required_unless_present_any = ["generated_table", "external_table"],
        help_heading = "Dataset"
    )]
    pub dataset: Option<String>,
    /// Number of items in the dataset. Required unless `--generated-table` or
    /// `--external-table` is given.
    #[arg(
        long,
        required_unless_present_any = ["generated_table", "external_table"],
        help_heading = "Dataset"
    )]
    pub size: Option<usize>,
    /// Cardinality (uniform: max key; zipf: key-space size; pareto: ignored,
    /// it is unbounded). Required unless
    /// `--generated-table` or `--external-table` is given.
    #[arg(
        long,
        required_unless_present_any = ["generated_table", "external_table"],
        help_heading = "Dataset"
    )]
    pub cardinality: Option<u64>,
    /// Zipf `s` exponent. Required when `--dataset zipf` is given; ignored
    /// otherwise.
    #[arg(long, required_if_eq("dataset", "zipf"), help_heading = "Dataset")]
    pub zipf_s: Option<f64>,
    /// Pareto shape `alpha`. Required when `--dataset pareto` is given;
    /// ignored otherwise.
    #[arg(long, required_if_eq("dataset", "pareto"), help_heading = "Dataset")]
    pub pareto_alpha: Option<f64>,
    /// Pareto scale (the minimum value). Only read by `--dataset pareto`.
    #[arg(long, default_value_t = 1.0, help_heading = "Dataset")]
    pub pareto_scale: f64,
    /// Item type the value column is generated at: `i64`, `u64`, `f64` or
    /// `string`
    /// Required unless `--external-table` is given: read regardless of `--generated-table`.
    #[arg(
        long,
        required_unless_present = "external_table",
        help_heading = "Dataset"
    )]
    pub dtype: Option<String>,
    /// Alphabet for generated string keys, for the targets whose wrappers take
    /// text. Character order is the digit order of the positional encoding, so
    /// a rank always renders the same key. Overridden by `--generated-table`'s own
    /// `string:` block.
    #[arg(
        long,
        default_value = "abcdefghijklmnopqrstuvwxyz0123456789",
        help_heading = "Dataset"
    )]
    pub alphabet: String,
    /// Inclusive length bounds for generated string keys; equal values give a
    /// fixed length. Key length dominates the cost of a hashing insert path, so
    /// it is the knob worth sweeping.
    #[arg(
        long = "key-len",
        num_args = 1..=2,
        default_values_t = [8usize, 24usize],
        help_heading = "Dataset"
    )]
    pub key_len: Vec<usize>,
    /// Seed for reproducibility.
    #[arg(long, default_value_t = 42, help_heading = "Dataset")]
    pub seed: u64,
    /// Rows per traffic interval when injecting AutoSketch-style bursts.
    #[arg(long, requires = "burst_intervals", help_heading = "Dataset")]
    pub burst_interval_rows: Option<usize>,
    /// Number of randomly selected intervals that receive extra traffic.
    #[arg(long, requires = "burst_interval_rows", help_heading = "Dataset")]
    pub burst_intervals: Option<usize>,
    /// Extra rows as a fraction of each selected interval.
    #[arg(
        long,
        default_value_t = 0.0,
        requires = "burst_intervals",
        help_heading = "Dataset"
    )]
    pub burst_extra_fraction: f64,

    /// YAML/JSON external workload selection. The dataset path inside the
    /// spec is resolved relative to --data-root.
    #[arg(long, conflicts_with = "generated_table", help_heading = "Dataset")]
    pub external_table: Option<String>,
    /// Root directory for logical paths named by --external-table.
    #[arg(
        long,
        env = "ASAP_DATASETS",
        default_value = "datasets",
        help_heading = "Dataset"
    )]
    pub data_root: String,
    /// Override the external window start. Must be supplied with --window-end.
    #[arg(long, requires = "window_end", help_heading = "Dataset")]
    pub window_start: Option<String>,
    /// Override the external window end. Must be supplied with --window-start.
    #[arg(long, requires = "window_start", help_heading = "Dataset")]
    pub window_end: Option<String>,

    /// Measured runs inside one process, summarised as mean / stddev /
    /// `throughput_samples`. They share a process, so they support no
    /// confidence interval. See `--repeat-experiment`.
    #[arg(long, default_value_t = 10, help_heading = "Repetition")]
    pub runs: usize,
    /// Runs discarded before measurement begins. A cold allocator and a cold
    /// cache measure the wrong thing.
    #[arg(long, default_value_t = 3, help_heading = "Repetition")]
    pub warmup_runs: usize,
    #[arg(
        long,
        default_value_t = 10,
        help_heading = "Repetition",
        help = "Seconds of CPU work before the first measured run, once per process, so the CPU frequency has risen when timing starts; a run whose only metric is accuracy does none"
    )]
    pub cpu_warmup_seconds: u64,
    #[arg(
        long,
        help_heading = "Repetition",
        help = "Pin the measuring thread to this core and check the core is idle around every run; omitted, or with --workers above 1: not pinned and not checked, and each record says so"
    )]
    pub core: Option<usize>,
    #[arg(
        long,
        default_value_t = aqpbm_core::DEFAULT_MAX_CORE_BUSY_FRACTION,
        help_heading = "Repetition",
        help = "A core busier than this fraction before a run refuses it; after a run, marks it"
    )]
    pub max_core_busy: f64,
    /// Re-execute the whole invocation in this many separate processes and
    /// report the 95% CI over their means. The only setting that makes `ci95`
    /// appear. At 1 no interval is claimed. Costs R times the wall clock.
    #[arg(long, default_value_t = 1, help_heading = "Repetition")]
    pub repeat_experiment: usize,
    #[arg(
        long,
        default_value_t = 1,
        help = "Independent accuracy trials, each over a fresh sketch and written as its own \
                record carrying `bench.trial`. Accuracy is the only metric it takes, and it is \
                not combined with --repeat-experiment. 1 with no other trial option is a plain \
                run. See --trial-mode for what a trial draws again.",
        help_heading = "Repetition"
    )]
    pub trials: u64,
    #[arg(
        long,
        help = "The first trial's index: the run covers trials S..S+T, and trial t writes the \
                same record whatever S and T are, so a grid splits across processes. Omitted \
                is 0.",
        help_heading = "Repetition"
    )]
    pub trial_start: Option<u64>,
    #[arg(
        long,
        value_parser = clap::builder::PossibleValuesParser::new(["fresh", "relabel", "reseed"])
            .try_map(|s| s.parse::<TrialMode>()),
        help = "What a trial t draws again. `fresh`: every dataset seed (--seed, each \
                column's distribution seed, the burst seed) becomes mix(seed, t), and the key \
                columns are offset. `relabel`: the data is drawn once and only the key columns \
                are offset, for rows scored on keys. `reseed`: the data is drawn once and the \
                row's `seed` config field becomes mix(seed, t), from the --config seed or 0. \
                Trial 0 keeps the dataset seeds and keys. The offset adds t*2^40 to an integer \
                or f64 key and prefixes a string key with \"t:\". mix(a, b) is splitmix64 of \
                a ^ b*0x9E3779B97F4A7C15. Omitted is `fresh`.",
        help_heading = "Repetition"
    )]
    pub trial_mode: Option<TrialMode>,

    /// Comma-separated: throughput,latency,accuracy,cpu,memory. What is
    /// measured. Crossed with `--operations` to give the measurements this run
    /// takes; cpu and memory attach to every one instead of forming their own.
    /// Required: nothing is measured that was not asked for.
    #[arg(long, required = true, help_heading = "Measurement content")]
    pub metrics: Option<String>,
    /// Which comparator scores this target, by name. A target admits only the
    /// comparators its capabilities can answer, and the registry is what lists
    /// them; omitted takes the target's default.
    #[arg(long, help_heading = "Measurement content")]
    pub comparator: Option<String>,
    #[arg(
        long,
        value_delimiter = ',',
        help = "Comma-separated fractions in [0, 1] a rank-error row is asked at, one error per fraction; omitted asks the 101-point grid",
        help_heading = "Measurement content"
    )]
    pub quantiles: Vec<f64>,
    /// Comma-separated: insert,query,merge,prepare. What each metric is
    /// measured over. Required, like `--metrics`: a pair nothing measures is
    /// refused by name, so a request states which measurements it wants rather than
    /// inheriting a guess.
    #[arg(long, required = true, help_heading = "Measurement content")]
    pub operations: Option<String>,
    /// How many shards the merge operation folds. A knob, never a selector:
    /// measuring merge is asked for with `--operations merge`. With
    /// `--metrics accuracy` the folded sketch is asked the query's questions and
    /// scored against the whole stream, as `merge_accuracy`. Linear sketches
    /// merge exactly, so a gap is a defect; for KLL it is the result.
    #[arg(long, default_value_t = 2, help_heading = "Measurement content")]
    pub merge_shards: usize,
    /// Which label columns the `hydra-*` rows group by, comma-separated
    /// indices into the columns before the value column: any non-empty subset
    /// (`0`, `1`, `0,1`). The grid stores every subset, so this picks the one
    /// asked and scored. Every other target ignores it.
    #[arg(
        long,
        value_delimiter = ',',
        default_value = "0",
        help_heading = "Measurement content"
    )]
    pub group_columns: Vec<usize>,
    /// How the merge operation splits the stream into its shards: `contiguous`
    /// cuts it into stretches, `interleaved` deals it round-robin by record, so
    /// each shard is a sample of the whole stream. The shard sizes are the same
    /// either way.
    #[arg(
        long,
        default_value = "contiguous",
        value_parser = clap::builder::PossibleValuesParser::new(["contiguous", "interleaved"])
            .try_map(|s| s.parse::<MergeSplit>()),
        help_heading = "Measurement content"
    )]
    pub merge_split: MergeSplit,

    /// Path to append JSONL records to. `-` or omitted sends them to stdout.
    #[arg(long, help_heading = "Output")]
    pub output: Option<String>,
    /// Write a subpopulation row's per-group errors to this CSV, one row per group:
    /// `group_key,n_q,error,d_q,l2_q` (`n_q` is the group's record count, `error` the
    /// row's own metric, empty for a group that cannot be scored, such as one
    /// with zero entropy). The `n_q` sum to the stream's records; the record's
    /// `err_*` fields summarise the scored rows. Takes exactly one accuracy
    /// measurement: query or merge.
    #[arg(long, help_heading = "Output")]
    pub per_group_output: Option<String>,
    /// Write one line for the whole invocation instead of one per measurement,
    /// folding its records into a single flattened row: one slot per operation,
    /// one field per metric. One record per measurement is the default; this is the
    /// shape a leaderboard reads.
    #[arg(long, default_value_t = false, help_heading = "Output")]
    pub flat: bool,
    #[arg(
        long,
        default_value_t = false,
        help = "Indent each record over several lines instead of one JSON object per line. \
                Readable, not a JSONL stream: `flatten` and `atomic-costs` read a line at a \
                time, so a report meant to be piped back in stays compact.",
        help_heading = "Output"
    )]
    pub pretty_print: bool,

    #[arg(
        short = 'h',
        long = "help",
        action = clap::ArgAction::Help,
        help = "Print help",
        long_help = "Print help (see a summary with '-h')",
        help_heading = "Options"
    )]
    pub help: Option<bool>,
}
