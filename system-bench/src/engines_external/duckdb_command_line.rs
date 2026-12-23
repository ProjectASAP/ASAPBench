use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use aqpbm_core::harness::engine::{EngineDescription, EngineError, SqlDialect};
use aqpbm_core::harness::one_shot::{
    OneShotCpuAccounting, OneShotQueryEngine, QueryRun, QueryTime, ResultTable,
};
use aqpbm_core::harness::protocol::SessionProcess;

use super::kept_process::KeptProcess;
use super::settings_object;

pub const DIALECT: &str = "DuckDb";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DuckDbCommandLine {
    pub program: PathBuf,
    pub database: PathBuf,
    pub threads: Option<u32>,
    pub storage_version: Option<String>,
    pub settings: Vec<(String, String)>,
}

impl DuckDbCommandLine {
    fn set_statements(&self) -> Vec<String> {
        let threads = self
            .threads
            .map(|threads| format!("SET threads = {threads}"));
        let settings = self
            .settings
            .iter()
            .map(|(name, value)| format!("SET {} = {}", quoted_name(name), quoted_text(value)));
        threads.into_iter().chain(settings).collect()
    }
}

pub struct DuckDbEngine {
    command_line: DuckDbCommandLine,
    version: String,
    session: Option<KeptProcess>,
    session_process: SessionProcess,
    queries_sent: u64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DuckDbTimer {
    pub real_seconds: f64,
    pub cpu_seconds: f64,
}

pub fn split_timer_lines(output: &str) -> (String, Option<DuckDbTimer>) {
    let mut kept = String::new();
    let mut timer: Option<DuckDbTimer> = None;
    for line in output.lines() {
        match line.strip_prefix("Run Time (s): ") {
            Some(times) => {
                let words: Vec<&str> = times.split_whitespace().collect();
                let value = |name: &str| {
                    words
                        .iter()
                        .position(|word| *word == name)
                        .and_then(|at| words.get(at + 1))
                        .and_then(|value| value.parse::<f64>().ok())
                };
                if let (Some(real), Some(user), Some(system)) =
                    (value("real"), value("user"), value("sys"))
                {
                    let before = timer.unwrap_or(DuckDbTimer {
                        real_seconds: 0.0,
                        cpu_seconds: 0.0,
                    });
                    timer = Some(DuckDbTimer {
                        real_seconds: before.real_seconds + real,
                        cpu_seconds: before.cpu_seconds + user + system,
                    });
                }
            }
            None => {
                kept.push_str(line);
                kept.push('\n');
            }
        }
    }
    (kept, timer)
}

impl DuckDbEngine {
    pub fn new(command_line: DuckDbCommandLine) -> Result<DuckDbEngine, EngineError> {
        let output = Command::new(&command_line.program)
            .arg("--version")
            .output()
            .map_err(|error| EngineError(format!("{}: {error}", command_line.program.display())))?;
        let version = String::from_utf8_lossy(&output.stdout).trim().to_string();
        Ok(DuckDbEngine {
            command_line,
            version,
            session: None,
            session_process: SessionProcess::default(),
            queries_sent: 0,
        })
    }

    fn start_session(&mut self) -> Result<(), EngineError> {
        self.end_session();
        let mut command = Command::new(&self.command_line.program);
        command
            .args(["-readonly", "-bail", "-csv", "-nullvalue", "\\N"])
            .arg(&self.command_line.database);
        let mut session = KeptProcess::start("DuckDB", &mut command)?;
        let mut setup = String::new();
        for statement in self.command_line.set_statements() {
            setup.push_str(&format!("{statement};\n"));
        }
        setup.push_str(".timer on\n");
        session.send(&setup)?;
        self.session_process.set(Some(session.pid()));
        self.session = Some(session);
        Ok(())
    }

    fn end_session(&mut self) {
        self.session_process.set(None);
        drop(self.session.take());
    }

    fn session_query(&mut self, sql: &str) -> Result<String, EngineError> {
        if self.session.is_none() {
            self.start_session()?;
        }
        self.queries_sent += 1;
        let marker = format!("asapbench-end-of-answer-{}", self.queries_sent);
        let sql = sql.trim();
        let terminator = if sql.ends_with(';') { "" } else { "\n;" };
        let session = self.session.as_mut().expect("just started");
        let reply = match session.send(&format!("{sql}{terminator}\n.print {marker}\n")) {
            Ok(()) => session.lines_until(|line| line == marker),
            Err(_) => Err(session.end()),
        };
        match reply {
            Ok(mut lines) => {
                lines.pop();
                Ok(lines.into_iter().map(|line| line + "\n").collect())
            }
            Err(ended) => {
                self.session_process.set(None);
                self.session = None;
                let error = EngineError(ended.describe("DuckDB"));
                let _ = self.start_session();
                Err(error)
            }
        }
    }

    fn run(&self, read_only: bool, statements: &[&str]) -> Result<String, EngineError> {
        let mut command = Command::new(&self.command_line.program);
        if read_only {
            command.arg("-readonly");
        } else if let Some(version) = &self.command_line.storage_version {
            command.args(["-storage_version", version]);
        }
        command
            .args(["-csv", "-nullvalue", "\\N"])
            .arg(&self.command_line.database);
        for statement in self.command_line.set_statements() {
            command.arg("-c").arg(statement);
        }
        command.args(["-c", ".timer on"]);
        for statement in statements {
            command.arg("-c").arg(statement);
        }
        let output = command.output().map_err(|error| {
            EngineError(format!("{}: {error}", self.command_line.program.display()))
        })?;
        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(EngineError(format!(
                "DuckDB exited with {}: {}",
                output.status,
                stderr.trim()
            )));
        }
        Ok(stdout)
    }

    fn single_number(&self, sql: &str) -> Result<u64, EngineError> {
        let (text, _) = split_timer_lines(&self.run(true, &[sql])?);
        let table = ResultTable::from_csv_with_header(&text)?;
        table
            .rows
            .first()
            .and_then(|row| row.first())
            .and_then(|value| value.as_number())
            .map(|number| number as u64)
            .ok_or_else(|| EngineError(format!("no number from {sql}: {text}")))
    }
}

fn quoted_text(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

fn quoted_name(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn file_bytes(path: &Path) -> u64 {
    std::fs::metadata(path).map_or(0, |metadata| metadata.len())
}

impl OneShotQueryEngine for DuckDbEngine {
    fn description(&self) -> EngineDescription {
        EngineDescription {
            id: "duckdb".into(),
            version: self.version.clone(),
            version_dirty: false,
            build_profile: match self.command_line.threads {
                Some(threads) => format!("command line, threads={threads}"),
                None => "command line".into(),
            },
        }
    }

    fn dialect(&self) -> SqlDialect {
        SqlDialect::new(DIALECT)
    }

    fn query_time(&self) -> QueryTime {
        QueryTime::EngineReported
    }

    fn engine_time_covers(&self) -> Option<&'static str> {
        Some("the duckdb shell's .timer: running the statement and printing its result, without starting the shell or opening the database")
    }

    fn configuration(&self) -> serde_json::Value {
        serde_json::json!({
            "database": self.command_line.database,
            "threads": self.command_line.threads,
            "storage_version": self.command_line.storage_version,
            "settings": settings_object(&self.command_line.settings),
        })
    }

    fn table_rows(&mut self, table: &str) -> Result<Option<u64>, EngineError> {
        if !self.command_line.database.exists() {
            return Ok(None);
        }
        let tables = self.single_number(&format!(
            "SELECT count(*) FROM information_schema.tables WHERE table_name = {}",
            quoted_text(table)
        ))?;
        if tables == 0 {
            return Ok(None);
        }
        self.single_number(&format!("SELECT count(*) FROM {}", quoted_name(table)))
            .map(Some)
    }

    fn load_table(&mut self, statements: &[String]) -> Result<(), EngineError> {
        self.end_session();
        let statements: Vec<&str> = statements.iter().map(String::as_str).collect();
        self.run(false, &statements).map(|_| ())
    }

    fn data_size_bytes(&mut self, _table: &str) -> Result<Option<u64>, EngineError> {
        let database = &self.command_line.database;
        let mut wal = database.as_os_str().to_owned();
        wal.push(".wal");
        Ok(Some(file_bytes(database) + file_bytes(Path::new(&wal))))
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
        let (text, timer) = split_timer_lines(&self.session_query(sql)?);
        Ok(QueryRun {
            table: ResultTable::from_csv_with_header(&text)?,
            engine_reported_seconds: timer.map(|timer| timer.real_seconds),
            engine_reported_cpu_seconds: timer.map(|timer| timer.cpu_seconds),
            details: BTreeMap::new(),
        })
    }

    fn cpu_accounting(&self) -> Option<OneShotCpuAccounting> {
        Some(OneShotCpuAccounting::SessionProcess(
            self.session_process.clone(),
        ))
    }
}

#[derive(clap::Args, Debug, Clone)]
pub struct DuckDbOptions {
    #[arg(
        long,
        default_value = "duckdb",
        help = "The DuckDB command-line program, for example /opt/duckdb/duckdb"
    )]
    pub duckdb_program: PathBuf,
    #[command(flatten)]
    pub database: DuckDbDatabaseOptions,
    #[arg(
        long,
        help = "The storage version DuckDB creates the database with, for example latest, as ClickBench; omitted: DuckDB's default"
    )]
    pub duckdb_storage_version: Option<String>,
}

#[derive(clap::Args, Debug, Clone)]
pub struct DuckDbDatabaseOptions {
    #[arg(
        long,
        help = "The DuckDB database file, for example runs/mine/hits.duckdb; engine duckdb creates it and loads the tables on first use, and engine pilotdb reads it"
    )]
    pub duckdb_database: Option<PathBuf>,
    #[arg(
        long,
        help = "DuckDB's threads setting, for example 16 (engines duckdb and pilotdb); omitted: DuckDB's default"
    )]
    pub duckdb_threads: Option<u32>,
    #[arg(
        long = "duckdb-setting",
        value_parser = super::parse_setting,
        help = "A DuckDB setting for every session, as name=value, for example memory_limit=32GB (repeatable; engines duckdb and pilotdb)"
    )]
    pub duckdb_settings: Vec<(String, String)>,
}

impl DuckDbDatabaseOptions {
    pub fn database(&self, engine: &str) -> anyhow::Result<PathBuf> {
        self.duckdb_database
            .clone()
            .ok_or_else(|| anyhow::anyhow!("engine {engine} needs --duckdb-database"))
    }
}

pub fn one_shot_queries(matches: &clap::ArgMatches) -> anyhow::Result<Box<dyn OneShotQueryEngine>> {
    let options = <DuckDbOptions as clap::FromArgMatches>::from_arg_matches(matches)?;
    Ok(Box::new(DuckDbEngine::new(DuckDbCommandLine {
        program: options.duckdb_program,
        database: options.database.database("duckdb")?,
        threads: options.database.duckdb_threads,
        storage_version: options.duckdb_storage_version,
        settings: options.database.duckdb_settings,
    })?))
}

pub fn group_by_column_positions(program: &Path, sql: &str) -> Result<Vec<usize>, String> {
    let output = Command::new(program)
        .args([
            "-json",
            "-c",
            &format!("SELECT json_serialize_sql({}) AS tree", quoted_text(sql)),
        ])
        .output()
        .map_err(|error| {
            format!(
                "declare group_by_column_positions, or give a DuckDB command line that reads them from its SQL: running {}: {error}",
                program.display()
            )
        })?;
    if !output.status.success() {
        return Err(format!(
            "{} could not serialize the query: {}",
            program.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let unreadable = |error: serde_json::Error| {
        format!(
            "reading the syntax tree {} printed: {error}",
            program.display()
        )
    };
    let rows: serde_json::Value = serde_json::from_slice(&output.stdout).map_err(unreadable)?;
    let tree = match &rows[0]["tree"] {
        serde_json::Value::String(text) => serde_json::from_str(text).map_err(unreadable)?,
        tree => tree.clone(),
    };
    group_by_column_positions_of_tree(&tree)
}

pub fn group_by_column_positions_of_tree(tree: &serde_json::Value) -> Result<Vec<usize>, String> {
    if tree["error"] == true {
        return Err(format!(
            "DuckDB cannot parse it: {}",
            tree["error_message"].as_str().unwrap_or("")
        ));
    }
    let ask = "declare group_by_column_positions";
    let node = &tree["statements"][0]["node"];
    if node["type"] != "SELECT_NODE" {
        return Err(format!(
            "{ask}; its group columns are not read from a {}",
            node["type"].as_str().unwrap_or("statement")
        ));
    }
    let list = |value: &serde_json::Value| value.as_array().cloned().unwrap_or_default();
    let items = list(&node["select_list"]);
    let groups = list(&node["group_expressions"]);
    if node["aggregate_handling"] != "STANDARD_HANDLING" || list(&node["group_sets"]).len() > 1 {
        return Err(format!(
            "{ask}; GROUP BY ALL, ROLLUP, CUBE and GROUPING SETS are not read"
        ));
    }
    let distinct = list(&node["modifiers"])
        .iter()
        .any(|modifier| modifier["type"] == "DISTINCT_MODIFIER");
    if groups.is_empty() && !distinct {
        return Ok(Vec::new());
    }
    if items.iter().any(|item| item["class"] == "STAR") {
        return Err(format!(
            "{ask}; a SELECT * with GROUP BY or DISTINCT is not read"
        ));
    }
    if groups.is_empty() {
        return Ok((0..items.len()).collect());
    }
    let mut aliases = BTreeMap::new();
    for (position, item) in items.iter().enumerate() {
        if let Some(alias) = item["alias"].as_str().filter(|alias| !alias.is_empty()) {
            aliases.insert(alias.to_lowercase(), position);
        }
    }
    let shapes: Vec<serde_json::Value> = items.iter().map(without_locations).collect();
    let mut positions = std::collections::BTreeSet::new();
    for group in &groups {
        let column_names = list(&group["column_names"]);
        if group["class"] == "CONSTANT"
            && ["INTEGER", "BIGINT"].contains(&group["value"]["type"]["id"].as_str().unwrap_or(""))
        {
            if let Some(position) = group["value"]["value"]
                .as_u64()
                .and_then(|number| number.checked_sub(1))
            {
                positions.insert(position as usize);
            }
        } else if let Some(position) = (group["class"] == "COLUMN_REF" && column_names.len() == 1)
            .then(|| column_names[0].as_str())
            .flatten()
            .and_then(|name| aliases.get(&name.to_lowercase()))
        {
            positions.insert(*position);
        } else if let Some(position) = shapes
            .iter()
            .position(|shape| *shape == without_locations(group))
        {
            positions.insert(position);
        }
    }
    if positions.is_empty() {
        return Err(format!(
            "{ask}; none of its GROUP BY keys is in its SELECT list"
        ));
    }
    Ok(positions.into_iter().collect())
}

fn without_locations(node: &serde_json::Value) -> serde_json::Value {
    match node {
        serde_json::Value::Object(fields) => fields
            .iter()
            .filter(|(key, _)| *key != "query_location" && *key != "alias")
            .map(|(key, value)| (key.clone(), without_locations(value)))
            .collect(),
        serde_json::Value::Array(values) => values.iter().map(without_locations).collect(),
        value => value.clone(),
    }
}
