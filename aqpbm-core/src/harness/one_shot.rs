use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::harness::cgroup::CgroupSource;
use crate::harness::cpu_and_memory_over_time::{
    CpuAndMemoryOverTime, CpuAndMemorySampler, SampledSource,
};
use crate::harness::engine::{EngineDescription, EngineError, SqlDialect, WorkloadSpec};
use crate::harness::machine::MachineDescription;
use crate::harness::protocol::{
    process_memory_sampler, processes_cpu_ns, reset_peak_resident_bytes, CgroupCpuClock,
    ChildProcesses, CpuClock, PeakMemorySampler, PeakMemorySource, ProtocolError, SessionProcess,
    SAMPLES_PROCESS_MEMORY,
};
use crate::harness::query_arrival_rates::QuerySender;
use crate::settings::{milliseconds, settings, Area, SettingValues};

pub const LINUX_DROP_CACHES: &str = "/proc/sys/vm/drop_caches";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ResultValue {
    Null,
    Integer(i64),
    Number(f64),
    Text(String),
}

fn looks_numeric(text: &str) -> bool {
    text.bytes().any(|byte| byte.is_ascii_digit())
        && text
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'+' | b'-' | b'.' | b'e' | b'E'))
}

fn midnight_as_date(text: &str) -> &str {
    let bytes = text.as_bytes();
    let is_date = bytes.len() >= 10
        && bytes[..10].iter().enumerate().all(|(index, byte)| {
            if index == 4 || index == 7 {
                *byte == b'-'
            } else {
                byte.is_ascii_digit()
            }
        });
    if !is_date {
        return text;
    }
    let midnight = text[10..]
        .strip_prefix(' ')
        .or_else(|| text[10..].strip_prefix('T'))
        .and_then(|time| time.strip_prefix("00:00:00"))
        .is_some_and(|fraction| {
            fraction.is_empty()
                || fraction
                    .strip_prefix('.')
                    .is_some_and(|zeros| zeros.bytes().all(|byte| byte == b'0'))
        });
    if midnight {
        &text[..10]
    } else {
        text
    }
}

impl ResultValue {
    pub fn from_text(text: &str) -> ResultValue {
        if text == "\\N" {
            return ResultValue::Null;
        }
        if !looks_numeric(text) {
            return ResultValue::Text(text.to_string());
        }
        if let Ok(integer) = text.parse::<i64>() {
            return ResultValue::Integer(integer);
        }
        match text.parse::<f64>() {
            Ok(number) => ResultValue::Number(number),
            Err(_) => ResultValue::Text(text.to_string()),
        }
    }

    pub fn from_json(value: &serde_json::Value) -> ResultValue {
        match value {
            serde_json::Value::Null => ResultValue::Null,
            serde_json::Value::Bool(flag) => ResultValue::Integer(i64::from(*flag)),
            serde_json::Value::Number(number) => match number.as_i64() {
                Some(integer) => ResultValue::Integer(integer),
                None => number
                    .as_f64()
                    .map_or(ResultValue::Null, ResultValue::Number),
            },
            serde_json::Value::String(text) => ResultValue::from_text(text),
            other => ResultValue::Text(other.to_string()),
        }
    }

    pub fn as_number(&self) -> Option<f64> {
        match self {
            ResultValue::Integer(integer) => Some(*integer as f64),
            ResultValue::Number(number) => Some(*number),
            _ => None,
        }
    }

    pub fn key_text(&self) -> String {
        match self {
            ResultValue::Null => "\\N".to_string(),
            ResultValue::Integer(integer) => integer.to_string(),
            ResultValue::Number(number) if number.fract() == 0.0 && number.abs() < 1e15 => {
                format!("{}", *number as i64)
            }
            ResultValue::Number(number) => format!("{number}"),
            ResultValue::Text(text) => midnight_as_date(text).to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResultTable {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<ResultValue>>,
}

impl ResultTable {
    pub fn from_csv_with_header(text: &str) -> Result<ResultTable, EngineError> {
        let mut reader = csv::ReaderBuilder::new()
            .has_headers(true)
            .flexible(false)
            .from_reader(text.as_bytes());
        let columns = reader
            .headers()
            .map_err(|error| EngineError(format!("result header: {error}")))?
            .iter()
            .map(str::to_string)
            .collect::<Vec<_>>();
        let mut rows = Vec::new();
        for record in reader.records() {
            let record = record.map_err(|error| EngineError(format!("result row: {error}")))?;
            rows.push(record.iter().map(ResultValue::from_text).collect());
        }
        Ok(ResultTable { columns, rows })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ErrorTarget {
    pub relative_error: f64,
    pub failure_probability: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct QueryRun {
    pub table: ResultTable,
    pub engine_reported_seconds: Option<f64>,
    pub engine_reported_cpu_seconds: Option<f64>,
    pub details: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueryTime {
    HarnessWall,
    EngineReported,
}

impl QueryTime {
    pub fn describe(self) -> &'static str {
        match self {
            QueryTime::HarnessWall => {
                "the harness's wall time around the run, as the adapter keeps its connection between runs"
            }
            QueryTime::EngineReported => {
                "the time the engine reports, as ClickBench reports it, which leaves out starting the process the adapter starts for each run"
            }
        }
    }
}

#[derive(Debug, Clone)]
pub enum OneShotCpuAccounting {
    Cgroup(CgroupSource),
    ChildProcesses(ChildProcesses),
    SessionProcess(SessionProcess),
}

pub trait OneShotQueryEngine {
    fn description(&self) -> EngineDescription;
    fn dialect(&self) -> SqlDialect;
    fn engine_time_covers(&self) -> Option<&'static str>;
    fn query_time(&self) -> QueryTime {
        QueryTime::HarnessWall
    }
    fn configuration(&self) -> serde_json::Value {
        serde_json::Value::Null
    }
    fn error_target(&self) -> Option<ErrorTarget> {
        None
    }
    fn table_rows(&mut self, table: &str) -> Result<Option<u64>, EngineError>;
    fn load_table(&mut self, statements: &[String]) -> Result<(), EngineError> {
        let _ = statements;
        Err(EngineError(format!(
            "{} does not load tables; load them with the engine whose database it reads",
            self.description().id
        )))
    }
    fn data_size_bytes(&mut self, table: &str) -> Result<Option<u64>, EngineError> {
        let _ = table;
        Ok(None)
    }
    fn restart(&mut self) -> Result<(), EngineError>;
    fn run_query(&mut self, sql: &str) -> Result<QueryRun, EngineError>;
    fn last_query_cpu_seconds(&mut self) -> Option<f64> {
        None
    }
    fn wait_until_idle(&mut self) -> Result<(), EngineError> {
        Ok(())
    }
    fn cpu_accounting(&self) -> Option<OneShotCpuAccounting> {
        None
    }
    fn query_sender(&self, senders: usize) -> Result<QuerySender, EngineError> {
        let _ = senders;
        Err(EngineError(format!(
            "{} answers one query at a time here, so it takes no queries at an arrival rate",
            self.description().id
        )))
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct OneShotSchedule {
    pub runs: u32,
    pub cold_first_run: bool,
    pub queries: Vec<String>,
    pub query_variant: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OneShotResult {
    pub engine: EngineDescription,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub benchmark_settings: Option<SettingValues>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine: Option<MachineDescription>,
    pub workload: String,
    pub configuration: String,
    pub configuration_options: serde_json::Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_target: Option<ErrorTarget>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query_variant: Option<String>,
    pub cold_first_run: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine_time_covers: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query_time: Option<QueryTime>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_and_memory_source: Option<String>,
    pub tables: Vec<TableRecord>,
    pub queries: Vec<QueryRecord>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub cpu_frequency_governors: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_and_memory_over_time: Option<CpuAndMemoryOverTime>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TableRecord {
    pub name: String,
    pub rows: u64,
    pub loaded_in_this_run: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub load_seconds: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_size_bytes: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueryRecord {
    pub id: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub group_by_column_positions: Vec<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sql: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skipped: Option<String>,
    pub runs: Vec<RunRecord>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunRecord {
    pub cold: bool,
    pub wall_seconds: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine_reported_seconds: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine_reported_cpu_seconds: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness_cpu_seconds: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peak_memory_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sampled_peak_memory_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_samples_during_run: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_peak_since_group_started_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_peak_memory_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_peak_memory_source: Option<PeakMemorySource>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub details: BTreeMap<String, serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<ResultTable>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum OneShotError {
    #[error("{0}")]
    Engine(#[from] EngineError),
    #[error("workload {workload} has no query {query}")]
    UnknownQuery { workload: String, query: String },
    #[error("workload {0} has no one-shot queries")]
    NoQueries(String),
    #[error("no query of workload {workload} has a {variant} variant")]
    NoVariant { workload: String, variant: String },
    #[error("runs must be at least 1")]
    NoRuns,
    #[error("table {table} holds {held} rows, the workload expects {expected}; drop it to load it again")]
    RowsDiffer {
        table: String,
        held: u64,
        expected: u64,
    },
    #[error("table {table} is not loaded and no data directory was given to load it from")]
    NoDataDirectory { table: String },
    #[error("table {table}: no source file at {path}")]
    NoSourceFile { table: String, path: PathBuf },
    #[error("table {table} has no load statements for {dialect:?}")]
    NoLoadStatements { table: String, dialect: SqlDialect },
    #[error("a cold run drops the page cache through {path}: {source}{}", root_hint(.source))]
    DropPageCache {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("queries at arrival rates: {0}")]
    Arrivals(String),
    #[error("reading the engine's CPU and memory: {0}")]
    Measurement(#[from] ProtocolError),
}

fn root_hint(source: &std::io::Error) -> &'static str {
    if source.kind() == std::io::ErrorKind::PermissionDenied {
        "; dropping the page cache needs root"
    } else {
        ""
    }
}

pub fn drop_page_cache(drop_caches: &Path) -> Result<(), OneShotError> {
    #[cfg(unix)]
    unsafe {
        libc::sync();
    }
    std::fs::write(drop_caches, "3\n").map_err(|source| OneShotError::DropPageCache {
        path: drop_caches.to_path_buf(),
        source,
    })
}

fn drop_page_cache_of(
    accounting: Option<&OneShotCpuAccounting>,
    drop_caches: &Path,
) -> Result<(), OneShotError> {
    match accounting {
        Some(OneShotCpuAccounting::Cgroup(source @ CgroupSource::Remote { .. })) => source
            .drop_page_cache(drop_caches)
            .map_err(|source| OneShotError::Measurement(source.into())),
        _ => drop_page_cache(drop_caches),
    }
}

enum CpuAndMemory {
    Cgroup {
        source: CgroupSource,
        clock: Box<CgroupCpuClock>,
    },
    ChildProcesses(ChildProcesses),
    SessionProcess(SessionProcess),
}

struct RunStart {
    cpu_ns: u64,
    memory: Option<PeakMemorySampler>,
    session_pid: Option<u32>,
}

#[derive(Default)]
struct RunUsage {
    cpu_seconds: Option<f64>,
    sampled_peak_memory_bytes: Option<u64>,
    memory_samples_during_run: Option<u32>,
    memory_peak_since_group_started_bytes: Option<u64>,
    run_peak_memory_bytes: Option<u64>,
    run_peak_memory_source: Option<PeakMemorySource>,
}

impl CpuAndMemory {
    fn new(accounting: OneShotCpuAccounting) -> Result<CpuAndMemory, ProtocolError> {
        Ok(match accounting {
            OneShotCpuAccounting::Cgroup(source) => {
                let clock = Box::new(CgroupCpuClock::new(source.clone())?);
                if let CgroupSource::Local(_) = &source {
                    source.memory_current_bytes()?;
                }
                CpuAndMemory::Cgroup { source, clock }
            }
            OneShotCpuAccounting::ChildProcesses(children) => {
                CpuAndMemory::ChildProcesses(children)
            }
            OneShotCpuAccounting::SessionProcess(session) => CpuAndMemory::SessionProcess(session),
        })
    }

    fn source(&self) -> String {
        let every = format!("every {} ms", settings().process_memory_sample_interval_ms);
        match self {
            CpuAndMemory::Cgroup {
                source: CgroupSource::Local(directory),
                ..
            } => format!(
                "cgroup {}: cpu.stat around each run; memory.current read right before each run, {every} during it and right after it, the largest reading as the run's peak",
                directory.display()
            ),
            CpuAndMemory::Cgroup {
                source:
                    CgroupSource::Remote {
                        host,
                        cgroup_directory,
                        ..
                    },
                ..
            } => format!(
                "cgroup {host}:{} over SSH: cpu.stat around each run; memory.peak after each run, the most the group has held since the group started, as SSH cannot read memory.current {every}",
                cgroup_directory.display()
            ),
            CpuAndMemory::ChildProcesses(_) if SAMPLES_PROCESS_MEMORY => format!(
                "the processes the adapter started for each run: their user and system CPU from wait4; the run's peak memory is the larger of wait4's maximum resident set size of the process and the descendants it waited for, taken only when above the harness's own VmHWM read after wait4 (below that it can be the harness's memory, which the process shared until exec), and the largest VmHWM from /proc/<pid>/status, summed over each process and its descendants, read {every} while it runs, taken only when at least one such reading got a value; empty when neither is taken; run_peak_memory_source names which"
            ),
            CpuAndMemory::ChildProcesses(_) => "the processes the adapter started for each run: their user and system CPU from wait4; memory not measured, as VmHWM is read from /proc/<pid>/status, which only Linux has".into(),
            CpuAndMemory::SessionProcess(_) if SAMPLES_PROCESS_MEMORY => format!(
                "the engine's process, which the adapter keeps between runs and starts again only to restart the engine: its CPU from /proc/<pid>/task/*/schedstat around each run; the run's peak memory is the largest VmHWM from /proc/<pid>/status, summed over the process and its descendants, after resetting it through /proc/<pid>/clear_refs right before the run, read {every} while it runs; empty for a run in which the process started or exited"
            ),
            CpuAndMemory::SessionProcess(_) => "the engine's process, which the adapter keeps between runs: CPU and memory not measured, as they are read from /proc, which only Linux has".into(),
        }
    }

    fn before_run(&self) -> RunStart {
        match self {
            CpuAndMemory::Cgroup { source, clock } => {
                let memory = match source {
                    CgroupSource::Local(_) => {
                        let source = source.clone();
                        Some(PeakMemorySampler::start(
                            milliseconds(settings().process_memory_sample_interval_ms),
                            move || source.memory_current_bytes().ok(),
                        ))
                    }
                    CgroupSource::Remote { .. } => None,
                };
                RunStart {
                    cpu_ns: clock.process_cpu_ns(),
                    memory,
                    session_pid: None,
                }
            }
            CpuAndMemory::ChildProcesses(children) => {
                children.take();
                RunStart {
                    cpu_ns: 0,
                    memory: None,
                    session_pid: None,
                }
            }
            CpuAndMemory::SessionProcess(session) => {
                let proc_root = Path::new("/proc");
                let started = session
                    .pid()
                    .filter(|_| SAMPLES_PROCESS_MEMORY)
                    .and_then(|pid| {
                        let cpu_ns = processes_cpu_ns(proc_root, &[pid]).ok()?;
                        reset_peak_resident_bytes(proc_root, pid).ok()?;
                        Some((pid, cpu_ns))
                    });
                match started {
                    Some((pid, cpu_ns)) => RunStart {
                        cpu_ns,
                        memory: process_memory_sampler(pid),
                        session_pid: Some(pid),
                    },
                    None => RunStart {
                        cpu_ns: 0,
                        memory: None,
                        session_pid: None,
                    },
                }
            }
        }
    }

    fn after_run(&self, start: RunStart) -> Result<RunUsage, ProtocolError> {
        match self {
            CpuAndMemory::Cgroup { source, clock } => {
                let cpu_seconds =
                    Some(clock.process_cpu_ns().saturating_sub(start.cpu_ns) as f64 / 1e9);
                let memory = start.memory.map(PeakMemorySampler::finish);
                if let Some(error) = clock.take_read_error() {
                    return Err(error);
                }
                Ok(match memory {
                    Some(memory) => RunUsage {
                        cpu_seconds,
                        sampled_peak_memory_bytes: memory.peak_bytes,
                        memory_samples_during_run: Some(memory.samples),
                        memory_peak_since_group_started_bytes: None,
                        run_peak_memory_bytes: memory.peak_bytes,
                        run_peak_memory_source: Some(match memory.peak_bytes {
                            Some(_) => PeakMemorySource::LargestReading,
                            None => PeakMemorySource::NoReadingDuringRun,
                        }),
                    },
                    None => RunUsage {
                        cpu_seconds,
                        memory_peak_since_group_started_bytes: source.memory()?.lifetime_peak_bytes,
                        ..RunUsage::default()
                    },
                })
            }
            CpuAndMemory::ChildProcesses(children) => {
                let usage = children.take();
                Ok(match usage.processes {
                    0 => RunUsage::default(),
                    _ => RunUsage {
                        cpu_seconds: Some(usage.cpu_ns as f64 / 1e9),
                        sampled_peak_memory_bytes: usage.sampled_peak_memory_bytes,
                        memory_samples_during_run: SAMPLES_PROCESS_MEMORY
                            .then_some(usage.memory_samples),
                        memory_peak_since_group_started_bytes: None,
                        run_peak_memory_bytes: usage.peak_memory_bytes,
                        run_peak_memory_source: usage.peak_memory_source,
                    },
                })
            }
            CpuAndMemory::SessionProcess(session) => {
                let memory = start.memory.map(PeakMemorySampler::finish);
                let Some(pid) = start.session_pid.filter(|pid| session.pid() == Some(*pid)) else {
                    return Ok(RunUsage::default());
                };
                let Ok(cpu_ns) = processes_cpu_ns(Path::new("/proc"), &[pid]) else {
                    return Ok(RunUsage::default());
                };
                let memory = memory.unwrap_or_default();
                Ok(RunUsage {
                    cpu_seconds: Some(cpu_ns.saturating_sub(start.cpu_ns) as f64 / 1e9),
                    sampled_peak_memory_bytes: memory.peak_bytes,
                    memory_samples_during_run: Some(memory.samples),
                    memory_peak_since_group_started_bytes: None,
                    run_peak_memory_bytes: memory.peak_bytes,
                    run_peak_memory_source: Some(match memory.peak_bytes {
                        Some(_) => PeakMemorySource::LargestReading,
                        None => PeakMemorySource::NoReadingDuringRun,
                    }),
                })
            }
        }
    }
}

pub struct OneShotSetup<'a> {
    pub configuration: &'a str,
    pub schedule: &'a OneShotSchedule,
    pub data_directory: Option<&'a Path>,
    pub drop_caches: &'a Path,
    pub cpu_and_memory_sample_interval_ms: Option<u64>,
}

pub fn run_one_shot_queries(
    engine: &mut dyn OneShotQueryEngine,
    workload: &WorkloadSpec,
    setup: &OneShotSetup<'_>,
    progress: &mut dyn FnMut(&str),
) -> Result<OneShotResult, OneShotError> {
    let schedule = setup.schedule;
    if schedule.runs == 0 {
        return Err(OneShotError::NoRuns);
    }
    if workload.one_shot_queries.is_empty() {
        return Err(OneShotError::NoQueries(workload.name.clone()));
    }
    for id in &schedule.queries {
        if !workload
            .one_shot_queries
            .iter()
            .any(|query| &query.id == id)
        {
            return Err(OneShotError::UnknownQuery {
                workload: workload.name.clone(),
                query: id.clone(),
            });
        }
    }
    let variant = schedule.query_variant.as_deref();
    if let Some(variant) = variant {
        if !workload
            .one_shot_queries
            .iter()
            .any(|query| query.variants.contains_key(variant))
        {
            return Err(OneShotError::NoVariant {
                workload: workload.name.clone(),
                variant: variant.to_string(),
            });
        }
    }
    let cpu_and_memory = engine.cpu_accounting().map(CpuAndMemory::new).transpose()?;
    let dialect = engine.dialect();
    let mut tables = Vec::with_capacity(workload.tables.len());
    for table in &workload.tables {
        let held = engine.table_rows(&table.name)?;
        let (loaded_in_this_run, load_seconds) = match held {
            Some(rows) if rows == table.rows => (false, None),
            Some(rows) => {
                return Err(OneShotError::RowsDiffer {
                    table: table.name.clone(),
                    held: rows,
                    expected: table.rows,
                })
            }
            None => {
                let directory =
                    setup
                        .data_directory
                        .ok_or_else(|| OneShotError::NoDataDirectory {
                            table: table.name.clone(),
                        })?;
                let file = std::path::absolute(directory.join(&table.file_name))
                    .unwrap_or_else(|_| directory.join(&table.file_name));
                if !file.is_file() {
                    return Err(OneShotError::NoSourceFile {
                        table: table.name.clone(),
                        path: file,
                    });
                }
                let statements = table.statements_for(&dialect, &file).ok_or_else(|| {
                    OneShotError::NoLoadStatements {
                        table: table.name.clone(),
                        dialect: dialect.clone(),
                    }
                })?;
                progress(&format!("loading {} from {}", table.name, file.display()));
                let start = Instant::now();
                engine.load_table(&statements)?;
                let seconds = start.elapsed().as_secs_f64();
                let rows = engine.table_rows(&table.name)?.unwrap_or(0);
                if rows != table.rows {
                    return Err(OneShotError::RowsDiffer {
                        table: table.name.clone(),
                        held: rows,
                        expected: table.rows,
                    });
                }
                (true, Some(seconds))
            }
        };
        tables.push(TableRecord {
            name: table.name.clone(),
            rows: table.rows,
            loaded_in_this_run,
            load_seconds,
            data_size_bytes: engine.data_size_bytes(&table.name)?,
        });
    }
    engine.wait_until_idle()?;
    let sampler = setup
        .cpu_and_memory_sample_interval_ms
        .zip(engine.cpu_accounting())
        .map(|(interval_ms, accounting)| {
            CpuAndMemorySampler::start(
                Duration::from_millis(interval_ms),
                SampledSource::of_one_shot(&accounting),
            )
        });
    let mut queries = Vec::new();
    for query in &workload.one_shot_queries {
        if !schedule.queries.is_empty() && !schedule.queries.contains(&query.id) {
            continue;
        }
        if variant.is_some_and(|variant| !query.variants.contains_key(variant)) {
            continue;
        }
        let Some(sql) = query.sql_for(&dialect, variant) else {
            queries.push(QueryRecord {
                id: query.id.clone(),
                group_by_column_positions: query.group_by_column_positions.clone(),
                sql: None,
                skipped: Some(match variant {
                    Some(variant) => format!("no {variant} SQL text for {dialect:?}"),
                    None => format!("no SQL text for {dialect:?}"),
                }),
                runs: Vec::new(),
            });
            continue;
        };
        let mut runs = Vec::with_capacity(schedule.runs as usize);
        for run in 0..schedule.runs {
            let cold = schedule.cold_first_run && run == 0;
            let prepared = if cold {
                engine
                    .restart()
                    .map_err(|error| format!("restarting for a cold run: {error}"))
                    .and_then(|()| {
                        drop_page_cache_of(engine.cpu_accounting().as_ref(), setup.drop_caches)
                            .map_err(|error| error.to_string())
                    })
            } else {
                Ok(())
            };
            if let Err(error) = prepared {
                runs.push(RunRecord {
                    cold,
                    wall_seconds: 0.0,
                    engine_reported_seconds: None,
                    engine_reported_cpu_seconds: None,
                    harness_cpu_seconds: None,
                    peak_memory_bytes: None,
                    sampled_peak_memory_bytes: None,
                    memory_samples_during_run: None,
                    memory_peak_since_group_started_bytes: None,
                    run_peak_memory_bytes: None,
                    run_peak_memory_source: None,
                    details: BTreeMap::new(),
                    result: None,
                    error: Some(error),
                });
                break;
            }
            let run_start = cpu_and_memory.as_ref().map(CpuAndMemory::before_run);
            let start = Instant::now();
            let outcome = engine.run_query(sql);
            let wall_seconds = start.elapsed().as_secs_f64();
            let usage = match (&cpu_and_memory, run_start) {
                (Some(cpu_and_memory), Some(run_start)) => cpu_and_memory.after_run(run_start)?,
                _ => RunUsage::default(),
            };
            match outcome {
                Ok(answer) => runs.push(RunRecord {
                    cold,
                    wall_seconds,
                    engine_reported_seconds: answer.engine_reported_seconds,
                    engine_reported_cpu_seconds: answer
                        .engine_reported_cpu_seconds
                        .or_else(|| engine.last_query_cpu_seconds()),
                    harness_cpu_seconds: usage.cpu_seconds,
                    peak_memory_bytes: None,
                    sampled_peak_memory_bytes: usage.sampled_peak_memory_bytes,
                    memory_samples_during_run: usage.memory_samples_during_run,
                    memory_peak_since_group_started_bytes: usage
                        .memory_peak_since_group_started_bytes,
                    run_peak_memory_bytes: usage.run_peak_memory_bytes,
                    run_peak_memory_source: usage.run_peak_memory_source,
                    details: answer.details,
                    result: Some(answer.table),
                    error: None,
                }),
                Err(error) => {
                    runs.push(RunRecord {
                        cold,
                        wall_seconds,
                        engine_reported_seconds: None,
                        engine_reported_cpu_seconds: None,
                        harness_cpu_seconds: usage.cpu_seconds,
                        peak_memory_bytes: None,
                        sampled_peak_memory_bytes: usage.sampled_peak_memory_bytes,
                        memory_samples_during_run: usage.memory_samples_during_run,
                        memory_peak_since_group_started_bytes: usage
                            .memory_peak_since_group_started_bytes,
                        run_peak_memory_bytes: usage.run_peak_memory_bytes,
                        run_peak_memory_source: usage.run_peak_memory_source,
                        details: BTreeMap::new(),
                        result: None,
                        error: Some(error.0),
                    });
                    break;
                }
            }
        }
        let last = runs.last().expect("at least one run");
        progress(&format!(
            "query {}: {}",
            query.id,
            match &last.error {
                Some(error) => format!("failed: {error}"),
                None => format!(
                    "{} runs, last {:.3} s",
                    runs.len(),
                    last.engine_reported_seconds.unwrap_or(last.wall_seconds)
                ),
            }
        ));
        queries.push(QueryRecord {
            id: query.id.clone(),
            group_by_column_positions: query.group_by_column_positions.clone(),
            sql: Some(sql.to_string()),
            skipped: None,
            runs,
        });
    }
    Ok(OneShotResult {
        engine: engine.description(),
        harness_version: None,
        benchmark_settings: Some(settings().values(Area::System)),
        machine: None,
        workload: workload.name.clone(),
        configuration: setup.configuration.to_string(),
        configuration_options: engine.configuration(),
        error_target: engine.error_target(),
        query_variant: schedule.query_variant.clone(),
        cold_first_run: schedule.cold_first_run,
        engine_time_covers: engine.engine_time_covers().map(str::to_string),
        query_time: Some(engine.query_time()),
        cpu_and_memory_source: cpu_and_memory.as_ref().map(CpuAndMemory::source),
        tables,
        queries,
        cpu_frequency_governors: BTreeSet::new(),
        cpu_and_memory_over_time: sampler.map(CpuAndMemorySampler::finish),
    })
}
