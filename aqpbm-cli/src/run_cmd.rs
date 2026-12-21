use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context, Result};
use aqpbm_core::harness::engine::{QueryLanguage, SqlDialect, WorkloadSpec};
use aqpbm_core::harness::run_directory::RunDirectory;
use clap::Parser;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use system_bench::engines_external::duckdb_command_line;
use system_bench::registry::{self, OneShotQueries};

use crate::benchmark_external_cmd::{
    one_shot_queries_cmd, one_shot_report_cmd, OneShotQueriesArgs, OneShotReportArgs,
};
use crate::system_file::{
    expand_system, is_system_file, option_arguments, parse_measurement, StartedBy, SystemFile,
};
use crate::system_start::{
    stop_started_systems_when_interrupted, wait_when_interrupted, SocketCheck, StartedSystem,
};

#[derive(Parser, Debug)]
pub struct RunArgs {
    #[arg(
        help = "The comparison file, YAML: name, measurement, workloads, arms (system, arm, options, query_variant, queries, runs), repetition (runs, cold_first_run), truth, baselines, table_files_directory, duckdb_program, cpus, cpu_frequency_governor; an arm's system is a system file (YAML) or a system's name, and an arm is named <system's adapter or name>/<arm>; relative paths in it are relative to the current directory"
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
        help = "Leave the system the run started last (started_by: benchmark) running after the run, also when the run fails; a started system is still stopped before the next one starts. Stop it with approxbench system-bench stop <system file>"
    )]
    pub keep_running: bool,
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
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Measurement {
    PeriodicQueries,
    OneShotQueries,
    WriteThroughput,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Repetition {
    #[serde(default = "default_runs")]
    pub runs: u32,
    #[serde(default)]
    pub cold_first_run: bool,
}

impl Default for Repetition {
    fn default() -> Self {
        Repetition {
            runs: default_runs(),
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
    #[serde(skip)]
    pub system_file: Option<SystemFile>,
}

impl Arm {
    fn adapter(&self) -> &str {
        self.system_file
            .as_ref()
            .map_or(&self.system, |file| &file.adapter)
    }

    fn name(&self) -> String {
        format!("{}/{}", self.adapter(), self.arm)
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
            .filter(|truth| !args.only.contains(truth))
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
    match comparison.measurement {
        Measurement::OneShotQueries => {}
        Measurement::PeriodicQueries => bail!(
            "system-bench run reads comparisons of one-shot-queries only; for periodic-queries run approxbench system-bench periodic-queries on each system, then approxbench system-bench periodic-report"
        ),
        Measurement::WriteThroughput => bail!(
            "system-bench run reads comparisons of one-shot-queries only; for write-throughput run approxbench system-bench write-throughput on each system"
        ),
    }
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
    let mut names = Vec::new();
    for arm in &comparison.arms {
        let name = arm.name();
        let Some(measurement) = registry::find::<OneShotQueries>(arm.adapter()) else {
            bail!(
                "arm {name}: unknown system '{}' for one-shot queries; known systems: {}",
                arm.adapter(),
                registry::names::<OneShotQueries>().join(", ")
            );
        };
        if let Some(file) = &arm.system_file {
            file.arguments(measurement, None)
                .with_context(|| format!("arm {name}: system file {}", arm.system))?;
        }
        if !result_name(&arm.arm) {
            bail!("arm {name}: an arm is letters, digits, '.', '-' and '_', not starting with '.' and without '__'");
        }
        if names.contains(&name) {
            bail!("arm {name} is listed twice");
        }
        if arm.runs.unwrap_or(comparison.repetition.runs) == 0 {
            bail!("arm {name}: runs must be at least 1");
        }
        option_arguments(
            arm.adapter(),
            &(measurement.options)(clap::Command::new("options")),
            &arm.options,
            &|text| text.to_string(),
        )
        .with_context(|| format!("arm {name}"))?;
        names.push(name);
    }
    for (what, named) in comparison.truth.iter().map(|truth| ("truth", truth)).chain(
        comparison
            .baselines
            .iter()
            .map(|baseline| ("baseline", baseline)),
    ) {
        if !names.contains(named) {
            bail!(
                "the {what} {named} is not one of the arms: {}",
                names.join(", ")
            );
        }
    }
    Ok(())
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
    let mut running = None;
    let ran = run_arms(run, comparison, &workloads, args, &mut running);
    let stopped = match running {
        Some(system) if args.keep_running => {
            system.keep_running();
            eprintln!(
                "{} keeps running; stop it with: approxbench system-bench stop {}",
                system.name,
                system.path.display()
            );
            Ok(())
        }
        Some(system) => stop_system(run, &system),
        None => Ok(()),
    };
    ran.and(stopped)?;
    report(run, comparison)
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
) -> Result<()> {
    let started = arm
        .system_file
        .as_ref()
        .filter(|file| file.started_by == StartedBy::Benchmark);
    if running
        .as_ref()
        .is_some_and(|system| started.is_some() && system.path == Path::new(&arm.system))
    {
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
            start_system(run, arm, comparison, args, running)?;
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

fn parse_step<T: Parser>(step: &[String]) -> Result<T> {
    T::try_parse_from(step).map_err(|error| anyhow!("{}: {error}", step[0]))
}

fn step_command_line(step: &[String]) -> Vec<String> {
    ["approxbench", "system-bench"]
        .into_iter()
        .map(String::from)
        .chain(step.iter().cloned())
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
        for file in std::fs::read_dir(&system)? {
            let name = file?.file_name();
            let name = name.to_string_lossy();
            if name.starts_with(&prefix) && name.ends_with(".one-shot.json") {
                return Ok(true);
            }
        }
    }
    Ok(false)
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
        }
    }
    Ok(())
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
