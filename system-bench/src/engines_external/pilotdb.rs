use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use super::duckdb_command_line::DuckDbDatabaseOptions;
use aqpbm_core::harness::engine::{EngineDescription, EngineError, SqlDialect};
use aqpbm_core::harness::one_shot::{
    ErrorTarget, OneShotCpuAccounting, OneShotQueryEngine, QueryRun, QueryTime, ResultTable,
    ResultValue,
};
use aqpbm_core::harness::protocol::SessionProcess;
use serde::Deserialize;

use super::kept_process::KeptProcess;

const DRIVER: &str = include_str!("pilotdb_duckdb.py");

const VERSION: &str = "import importlib.metadata as m, os, subprocess, pilotdb, duckdb
root = os.path.dirname(os.path.dirname(pilotdb.__file__))
commit = subprocess.run(['git', '-C', root, 'rev-parse', '--short', 'HEAD'], capture_output=True, text=True).stdout.strip()
print(f\"pilotdb {m.version('pilotdb')} {commit or 'unknown commit'}, duckdb {duckdb.__version__}\")";

#[derive(Debug, Clone, PartialEq)]
pub struct PilotDbOnDuckDb {
    pub python: PathBuf,
    pub database: PathBuf,
    pub relative_error: f64,
    pub failure_probability: f64,
    pub threads: Option<u32>,
    pub scratch_directory: PathBuf,
    pub settings: Vec<(String, String)>,
    pub pilot_sample_rate_percent: f64,
}

pub struct PilotDbEngine {
    setup: PilotDbOnDuckDb,
    version: String,
    session: Option<(KeptProcess, ScratchDirectory)>,
    session_process: SessionProcess,
}

const ANSWER: &str = "asapbench-answer ";
const FAILURE: &str = "asapbench-error ";

#[derive(Debug, Deserialize)]
pub struct DriverAnswer {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<serde_json::Value>>,
    pub wall_seconds: f64,
    pub cpu_seconds: f64,
    pub phases_seconds: BTreeMap<String, f64>,
    pub answered_exactly: bool,
    pub sample_rate_percent: Option<f64>,
}

impl DriverAnswer {
    pub fn into_query_run(self) -> QueryRun {
        let table = ResultTable {
            columns: self.columns,
            rows: self
                .rows
                .iter()
                .map(|row| row.iter().map(ResultValue::from_json).collect())
                .collect(),
        };
        let mut details = BTreeMap::new();
        details.insert("answered_exactly".to_string(), self.answered_exactly.into());
        details.insert(
            "sample_rate_percent".to_string(),
            self.sample_rate_percent.into(),
        );
        details.insert(
            "phases_seconds".to_string(),
            serde_json::to_value(&self.phases_seconds).unwrap_or_default(),
        );
        if let Some(runtime) = self.phases_seconds.get("runtime") {
            details.insert("pilotdb_runtime_seconds".to_string(), (*runtime).into());
        }
        QueryRun {
            table,
            engine_reported_seconds: Some(self.wall_seconds),
            engine_reported_cpu_seconds: Some(self.cpu_seconds),
            details,
        }
    }
}

static CALL_COUNT: AtomicU64 = AtomicU64::new(0);

struct ScratchDirectory(PathBuf);

impl Drop for ScratchDirectory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn last_line(text: &str) -> &str {
    text.lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("")
}

impl PilotDbEngine {
    pub fn new(setup: PilotDbOnDuckDb) -> Result<PilotDbEngine, EngineError> {
        let output = Command::new(&setup.python)
            .args(["-c", VERSION])
            .output()
            .map_err(|error| EngineError(format!("{}: {error}", setup.python.display())))?;
        if !output.status.success() {
            return Err(EngineError(format!(
                "{} cannot import pilotdb and duckdb: {}",
                setup.python.display(),
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        let version = last_line(&String::from_utf8_lossy(&output.stdout)).to_string();
        Ok(PilotDbEngine {
            setup,
            version,
            session: None,
            session_process: SessionProcess::default(),
        })
    }

    fn scratch_directory(&self) -> Result<ScratchDirectory, EngineError> {
        let scratch = ScratchDirectory(self.setup.scratch_directory.join(format!(
            "pilotdb-{}-{}",
            std::process::id(),
            CALL_COUNT.fetch_add(1, Ordering::Relaxed)
        )));
        std::fs::create_dir_all(&scratch.0)
            .map_err(|error| EngineError(format!("{}: {error}", scratch.0.display())))?;
        Ok(scratch)
    }

    fn start_session(&mut self) -> Result<(), EngineError> {
        self.end_session();
        let scratch = self.scratch_directory()?;
        let relative_error = self.setup.relative_error.to_string();
        let failure_probability = self.setup.failure_probability.to_string();
        let mut config = super::settings_object(&self.setup.settings);
        if let Some(threads) = self.setup.threads {
            config["threads"] = threads.into();
        }
        let config = config.to_string();
        let pilot_sample_rate_percent = self.setup.pilot_sample_rate_percent.to_string();
        let process = KeptProcess::start(
            "PilotDB",
            Command::new(&self.setup.python)
                .arg("-c")
                .arg(DRIVER)
                .args([
                    "serve",
                    self.database(),
                    &relative_error,
                    &failure_probability,
                    &config,
                    &pilot_sample_rate_percent,
                ])
                .arg(&scratch.0)
                .current_dir(&scratch.0),
        )?;
        self.session_process.set(Some(process.pid()));
        self.session = Some((process, scratch));
        Ok(())
    }

    fn end_session(&mut self) {
        self.session_process.set(None);
        drop(self.session.take());
    }

    fn session_query(&mut self, sql: &str) -> Result<QueryRun, EngineError> {
        if self.session.is_none() {
            self.start_session()?;
        }
        let request = serde_json::json!({ "sql": sql }).to_string();
        let (process, _) = self.session.as_mut().expect("just started");
        let reply = match process.send(&format!("{request}\n")) {
            Ok(()) => {
                process.lines_until(|line| line.starts_with(ANSWER) || line.starts_with(FAILURE))
            }
            Err(_) => Err(process.end()),
        };
        match reply {
            Ok(lines) => {
                let last = lines.last().expect("the reply line");
                match last.strip_prefix(ANSWER) {
                    Some(answer) => parse_driver_answer(answer),
                    None => {
                        let failure = &last[FAILURE.len()..];
                        let text = serde_json::from_str::<String>(failure)
                            .unwrap_or_else(|_| failure.to_string());
                        let tail: Vec<&str> = text.lines().rev().take(5).collect();
                        Err(EngineError(format!(
                            "PilotDB failed: {}",
                            tail.into_iter().rev().collect::<Vec<_>>().join(" | ")
                        )))
                    }
                }
            }
            Err(ended) => {
                self.session_process.set(None);
                self.session = None;
                let tail: Vec<&str> = ended.stderr.lines().rev().take(5).collect();
                let error = EngineError(format!(
                    "PilotDB exited with {}: {}",
                    ended
                        .status
                        .map_or_else(|| "an unknown status".to_string(), |s| s.to_string()),
                    tail.into_iter().rev().collect::<Vec<_>>().join(" | ")
                ));
                let _ = self.start_session();
                Err(error)
            }
        }
    }

    fn driver(&self, arguments: &[&str]) -> Result<String, EngineError> {
        let scratch = self.scratch_directory()?;
        let output = Command::new(&self.setup.python)
            .arg("-c")
            .arg(DRIVER)
            .args(arguments)
            .current_dir(&scratch.0)
            .output()
            .map_err(|error| EngineError(format!("{}: {error}", self.setup.python.display())))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let tail: Vec<&str> = stderr.lines().rev().take(5).collect();
            return Err(EngineError(format!(
                "PilotDB exited with {}: {}",
                output.status,
                tail.into_iter().rev().collect::<Vec<_>>().join(" | ")
            )));
        }
        Ok(last_line(&String::from_utf8_lossy(&output.stdout)).to_string())
    }

    fn database(&self) -> &str {
        self.setup.database.to_str().unwrap_or_default()
    }
}

pub fn parse_driver_answer(line: &str) -> Result<QueryRun, EngineError> {
    serde_json::from_str::<DriverAnswer>(line)
        .map(DriverAnswer::into_query_run)
        .map_err(|error| EngineError(format!("PilotDB's answer {line}: {error}")))
}

impl OneShotQueryEngine for PilotDbEngine {
    fn description(&self) -> EngineDescription {
        EngineDescription {
            id: "pilotdb".into(),
            version: self.version.clone(),
            version_dirty: false,
            build_profile: match self.setup.threads {
                Some(threads) => format!("on DuckDB, threads={threads}"),
                None => "on DuckDB".into(),
            },
        }
    }

    fn dialect(&self) -> SqlDialect {
        SqlDialect::new(super::duckdb_command_line::DIALECT)
    }

    fn query_time(&self) -> QueryTime {
        QueryTime::EngineReported
    }

    fn engine_time_covers(&self) -> Option<&'static str> {
        Some("execute_aqp in the driver: connecting to DuckDB, rewriting the query, the pilot query when there is one and the final query, without starting Python, importing PilotDB or reading the tables' columns and row counts")
    }

    fn configuration(&self) -> serde_json::Value {
        serde_json::json!({
            "database": self.setup.database,
            "relative_error": self.setup.relative_error,
            "failure_probability": self.setup.failure_probability,
            "threads": self.setup.threads,
            "settings": super::settings_object(&self.setup.settings),
            "pilot_sample_rate_percent": self.setup.pilot_sample_rate_percent,
        })
    }

    fn error_target(&self) -> Option<ErrorTarget> {
        Some(ErrorTarget {
            relative_error: self.setup.relative_error,
            failure_probability: self.setup.failure_probability,
        })
    }

    fn table_rows(&mut self, table: &str) -> Result<Option<u64>, EngineError> {
        self.end_session();
        if !Path::new(&self.setup.database).exists() {
            return Ok(None);
        }
        let line = self.driver(&["table-rows", self.database(), table])?;
        #[derive(Deserialize)]
        struct Rows {
            rows: Option<u64>,
        }
        serde_json::from_str::<Rows>(&line)
            .map(|rows| rows.rows)
            .map_err(|error| EngineError(format!("PilotDB's row count {line}: {error}")))
    }

    fn restart(&mut self) -> Result<(), EngineError> {
        self.start_session()
    }

    fn wait_until_idle(&mut self) -> Result<(), EngineError> {
        match self.session {
            Some(_) => Ok(()),
            None => self.start_session(),
        }
    }

    fn run_query(&mut self, sql: &str) -> Result<QueryRun, EngineError> {
        self.session_query(sql)
    }

    fn cpu_accounting(&self) -> Option<OneShotCpuAccounting> {
        Some(OneShotCpuAccounting::SessionProcess(
            self.session_process.clone(),
        ))
    }
}

#[derive(clap::Args, Debug, Clone)]
pub struct PilotDbOptions {
    #[arg(
        long,
        default_value = "python3",
        help = "A Python interpreter that imports pilotdb and duckdb, for example ~/pilotdb/.venv/bin/python"
    )]
    pub pilotdb_python: PathBuf,
    #[command(flatten)]
    pub database: DuckDbDatabaseOptions,
    #[arg(
        long,
        default_value_t = 0.05,
        help = "The relative error PilotDB targets for each answer, as a fraction: 0.05 is 5%"
    )]
    pub pilotdb_relative_error: f64,
    #[arg(
        long,
        default_value_t = 0.05,
        help = "The probability PilotDB allows that an answer misses the relative error target, as a fraction: 0.05 is 5%"
    )]
    pub pilotdb_failure_probability: f64,
    #[arg(
        long,
        help = "The directory PilotDB's working files go to; omitted: the system's directory for temporary files"
    )]
    pub pilotdb_scratch_directory: Option<PathBuf>,
    #[arg(
        long,
        default_value_t = 0.05,
        help = "The rate, in percent, at which the installed PilotDB takes its pilot sample, recorded as the sample rate of an answer that came from the pilot sample alone; PilotDB fixes it in its own code, so this describes it and does not change it"
    )]
    pub pilotdb_pilot_sample_rate_percent: f64,
}

pub fn one_shot_queries(matches: &clap::ArgMatches) -> anyhow::Result<Box<dyn OneShotQueryEngine>> {
    let options = <PilotDbOptions as clap::FromArgMatches>::from_arg_matches(matches)?;
    Ok(Box::new(PilotDbEngine::new(PilotDbOnDuckDb {
        python: options.pilotdb_python,
        database: options.database.database("pilotdb")?,
        relative_error: options.pilotdb_relative_error,
        failure_probability: options.pilotdb_failure_probability,
        threads: options.database.duckdb_threads,
        scratch_directory: options
            .pilotdb_scratch_directory
            .unwrap_or_else(std::env::temp_dir),
        settings: options.database.duckdb_settings,
        pilot_sample_rate_percent: options.pilotdb_pilot_sample_rate_percent,
    })?))
}
