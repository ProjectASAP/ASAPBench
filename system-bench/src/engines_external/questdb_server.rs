//! A QuestDB server as an engine under test. Each arm's plan file names a
//! variant, `{"questdb_variant": "native"}` (`native`, `materialized-views`
//! or `approximate`); [`super::questdb::deploy`] writes the arm's tables,
//! views and SQL from the workload's PromQL texts.
//!
//! Example: an arm of variant `materialized-views` over `max_over_time(latency[1m])`
//! creates table `bench_4711_0_latency` and view `bench_4711_0_q1`
//! (`SAMPLE BY 10s`, refreshed incrementally); each refresh chunk is one
//! InfluxDB Line Protocol request over HTTP to `/write`, and each evaluation
//! at `t` runs `SELECT … FROM bench_4711_0_q1 WHERE ts >= t - 60 s AND ts < t`
//! over `/exec`.
//!
//! Ingest waits until the server applied the chunk's WAL transactions to each
//! table and every view refreshed up to them, so that work is ingest CPU and
//! an evaluation runs only its queries.
//!
//! NaN: QuestDB stores a NaN `DOUBLE` as NULL, so a NaN sample is refused at
//! ingest; an answer row whose value is NULL (an aggregate of no rows) is
//! left out, as PromQL returns no series.
//!
//! CPU and memory: the server runs in its own cgroup, read over SSH or on
//! this host. QuestDB keeps no per-query CPU counter; [`StepReport`] carries
//! each query request's wall time as the client saw it.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use aqpbm_core::harness::cgroup::CgroupSource;
use aqpbm_core::harness::engine::{
    Answers, ArmSpec, CpuAccounting, EngineDescription, EngineError, EngineUnderTest, Footprint,
    InstalledArm, PlanSummary, SampleChunk, SeriesLabels, StepReport, WorkloadSpec,
};
use aqpbm_core::harness::protocol::Protocol;
use serde_json::Value;

use super::questdb::{deploy, QuestDbDeployment, SourceTable, Variant};
use super::server_cgroup::ServerCgroupOptions;

/// How to reach the server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuestDbServer {
    /// The HTTP interface, e.g. `http://10.0.0.1:9000`.
    pub url: String,
    /// Where the server's cgroup is read, e.g. over SSH from `bench@10.0.0.1`.
    pub cgroup: CgroupSource,
    /// How long one request, or one ingest's wait for the server to apply
    /// it, may take, e.g. 600 s.
    pub request_timeout: Duration,
}

/// The server's HTTP interface: `/exec` for SQL, `/write` for ILP.
#[derive(Clone)]
pub struct QuestDbHttp {
    agent: ureq::Agent,
    url: String,
}

impl QuestDbHttp {
    pub fn new(url: &str, request_timeout: Duration) -> QuestDbHttp {
        QuestDbHttp {
            agent: ureq::AgentBuilder::new()
                .timeout_connect(Duration::from_secs(5))
                .timeout(request_timeout)
                .build(),
            url: url.trim_end_matches('/').to_string(),
        }
    }

    /// Runs `sql`; the answer's JSON (`columns`, `dataset`, or `ddl`).
    pub fn exec(&self, sql: &str) -> Result<Value, EngineError> {
        let response = self
            .agent
            .get(&format!("{}/exec", self.url))
            .query("query", sql)
            .call();
        let text = match response {
            Ok(response) => response.into_string(),
            Err(ureq::Error::Status(_, response)) => response.into_string(),
            Err(error) => return Err(EngineError(format!("{sql}: {error}"))),
        }
        .map_err(|error| EngineError(format!("{sql}: {error}")))?;
        let body: Value = serde_json::from_str(&text)
            .map_err(|error| EngineError(format!("{sql}: {error}: {text}")))?;
        if let Some(error) = body.get("error") {
            return Err(EngineError(format!("{sql}: {error}")));
        }
        Ok(body)
    }

    /// The rows of `sql`'s answer.
    pub fn rows(&self, sql: &str) -> Result<Vec<Vec<Value>>, EngineError> {
        let body = self.exec(sql)?;
        Ok(body["dataset"]
            .as_array()
            .map(|rows| {
                rows.iter()
                    .map(|row| row.as_array().cloned().unwrap_or_default())
                    .collect()
            })
            .unwrap_or_default())
    }

    /// Writes ILP `lines` with microsecond timestamps.
    pub fn write(&self, lines: &str) -> Result<(), EngineError> {
        let response = self
            .agent
            .post(&format!("{}/write", self.url))
            .query("precision", "u")
            .send_string(lines);
        match response {
            Ok(_) => Ok(()),
            Err(ureq::Error::Status(status, response)) => Err(EngineError(format!(
                "ILP write: status {status}: {}",
                response.into_string().unwrap_or_default()
            ))),
            Err(error) => Err(EngineError(format!("ILP write: {error}"))),
        }
    }
}

/// A QuestDB server; see the module docs.
pub struct QuestDbEngine {
    server: QuestDbServer,
    http: QuestDbHttp,
    description: EngineDescription,
    /// Each install's tables and views start with `<prefix>_<n>_`.
    prefix: String,
}

/// Installs made by this process: numbers each install's tables.
static INSTALL_COUNT: AtomicU64 = AtomicU64::new(0);

/// The server settings recorded in the build profile: whether a query runs
/// on one thread or several, and the worker pools.
const PROFILE_PARAMETERS: &[&str] = &[
    "cairo.sql.parallel.filter.enabled",
    "cairo.sql.parallel.groupby.enabled",
    "cairo.sql.parallel.window.join.enabled",
    "cairo.sql.parallel.read.parquet.enabled",
    "shared.query.worker.count",
    "shared.network.worker.count",
    "shared.write.worker.count",
    "query.timeout",
];

/// How often an ingest polls whether the server applied its writes.
const APPLY_POLL_INTERVAL: Duration = Duration::from_millis(5);

impl QuestDbEngine {
    /// Connects to the server and reads its version and settings. Tables of
    /// an earlier run (`bench_*`) are refused: dropping them, or their WAL
    /// apply and view refresh, would be charged to this run.
    pub fn new(server: QuestDbServer) -> Result<QuestDbEngine, EngineError> {
        let http = QuestDbHttp::new(&server.url, server.request_timeout);
        let leftovers: Vec<String> = http
            .rows("SELECT table_name FROM tables() WHERE table_name LIKE 'bench_%'")?
            .iter()
            .filter_map(|row| row.first()?.as_str().map(String::from))
            .collect();
        if !leftovers.is_empty() {
            return Err(EngineError(format!(
                "the server holds tables of an earlier run: {}; start it from an empty data dir",
                leftovers.join(", ")
            )));
        }
        let build = http
            .rows("SELECT build()")?
            .first()
            .and_then(|row| row.first()?.as_str().map(String::from))
            .ok_or_else(|| EngineError("no answer to build()".into()))?;
        // "Build Information: QuestDB 10.2.0, JDK 25.0.2, Commit Hash 14d5…"
        let version = build
            .strip_prefix("Build Information: QuestDB ")
            .unwrap_or(&build)
            .to_string();
        let mut settings = Vec::new();
        for row in http.rows("SHOW PARAMETERS")? {
            let name = row.first().and_then(Value::as_str).unwrap_or_default();
            if PROFILE_PARAMETERS.contains(&name) {
                let value = row.get(2).and_then(Value::as_str).unwrap_or("null");
                settings.push(format!("{name}={value}"));
            }
        }
        settings.sort();
        Ok(QuestDbEngine {
            description: EngineDescription {
                id: "questdb".into(),
                version,
                version_dirty: false,
                build_profile: settings.join(" "),
            },
            prefix: format!("bench_{}", std::process::id()),
            server,
            http,
        })
    }
}

impl EngineUnderTest for QuestDbEngine {
    fn description(&self) -> EngineDescription {
        self.description.clone()
    }

    fn cpu_accounting(&self) -> CpuAccounting {
        CpuAccounting::Cgroup(self.server.cgroup.clone())
    }

    fn install(
        &self,
        workload: &WorkloadSpec,
        arm: &ArmSpec,
    ) -> Result<Box<dyn InstalledArm>, EngineError> {
        let variant = variant_of(arm)?;
        let prefix = format!(
            "{}_{}",
            self.prefix,
            INSTALL_COUNT.fetch_add(1, Ordering::Relaxed)
        );
        let deployment = deploy(workload, variant, &prefix).map_err(EngineError)?;
        check_evaluation_times(workload, &deployment)?;
        let installed = QuestDbArm {
            http: self.http.clone(),
            timeout: self.server.request_timeout,
            asked_from_ms: workload
                .queries
                .iter()
                .map(|query| workload.asked_from_ms(query))
                .collect(),
            summary: PlanSummary {
                text: deployment.script(),
                node_kinds: deployment
                    .queries
                    .iter()
                    .map(|query| query.rule.clone())
                    .collect(),
                stored_outputs: deployment
                    .views
                    .iter()
                    .map(|view| view.name.clone())
                    .collect(),
                substitutions: deployment.substitutions.clone(),
                sharing_lost: Vec::new(),
            },
            deployment,
        };
        // From here on, dropping the arm drops what it created.
        for statement in &installed.deployment.statements {
            installed.http.exec(statement)?;
        }
        Ok(Box::new(installed))
    }
}

/// The variant a plan file names: `{"questdb_variant": "native"}`.
fn variant_of(arm: &ArmSpec) -> Result<Variant, EngineError> {
    let path = arm
        .engine_options
        .get("plan_file")
        .and_then(|p| p.as_str())
        .ok_or_else(|| EngineError("engine_options has no plan_file".into()))?;
    let text = std::fs::read_to_string(path)
        .map_err(|error| EngineError(format!("plan file {path}: {error}")))?;
    let plan: Value = serde_json::from_str(&text)
        .map_err(|error| EngineError(format!("plan file {path}: {error}")))?;
    let name = plan
        .get("questdb_variant")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            EngineError(format!(
                "plan file {path} is not a QuestDB variant file ({{\"questdb_variant\": \"native\"}})"
            ))
        })?;
    Variant::parse(name).ok_or_else(|| {
        EngineError(format!(
            "plan file {path}: unknown QuestDB variant {name}; known: native, materialized-views, approximate"
        ))
    })
}

/// Every evaluation time is a multiple of the evaluation interval from an
/// aligned data start, so a query over a view's buckets answers right only
/// when its bucket divides the interval and the data start. Refused at
/// install.
fn check_evaluation_times(
    workload: &WorkloadSpec,
    deployment: &QuestDbDeployment,
) -> Result<(), EngineError> {
    let data_start_ms = workload.data_start_ms().unwrap_or(0);
    for (query, sql) in workload.queries.iter().zip(&deployment.queries) {
        let step = sql.step_ms as i64;
        if (query.evaluation_interval_ms as i64) % step != 0 || data_start_ms % step != 0 {
            return Err(EngineError(format!(
                "query {} reads buckets of {step} ms, which do not divide its evaluation \
                 interval ({} ms) and the data start ({data_start_ms} ms)",
                query.id, query.evaluation_interval_ms
            )));
        }
    }
    Ok(())
}

/// One installed arm: its tables, views and queries.
struct QuestDbArm {
    http: QuestDbHttp,
    timeout: Duration,
    deployment: QuestDbDeployment,
    /// Per query: the first evaluation that asks it, when not every one does.
    asked_from_ms: Vec<Option<i64>>,
    summary: PlanSummary,
}

impl Drop for QuestDbArm {
    fn drop(&mut self) {
        // Best effort: a server that is gone keeps nothing anyway.
        for view in &self.deployment.views {
            let _ = self
                .http
                .exec(&format!("DROP MATERIALIZED VIEW IF EXISTS {}", view.name));
        }
        for source in &self.deployment.sources {
            let _ = self
                .http
                .exec(&format!("DROP TABLE IF EXISTS {}", source.table));
        }
    }
}

impl QuestDbArm {
    /// Waits until the server applied every WAL transaction of `tables` and
    /// every view refreshed up to its base table's newest transaction.
    fn wait_applied(&self, tables: &[&str]) -> Result<(), EngineError> {
        let started = Instant::now();
        let names: Vec<String> = tables
            .iter()
            .copied()
            .chain(self.deployment.views.iter().map(|view| view.name.as_str()))
            .map(|name| format!("'{name}'"))
            .collect();
        let wal = format!(
            "SELECT name, suspended, writerTxn, sequencerTxn, errorMessage FROM wal_tables() \
             WHERE name IN ({})",
            names.join(", ")
        );
        let views = format!(
            "SELECT view_name, view_status, refresh_base_table_txn, base_table_txn, \
             invalidation_reason FROM materialized_views() WHERE view_name IN ({})",
            names.join(", ")
        );
        loop {
            let mut pending = Vec::new();
            let mut base_txn: BTreeMap<String, i64> = BTreeMap::new();
            for row in self.http.rows(&wal)? {
                let name = row[0].as_str().unwrap_or_default().to_string();
                if row[1].as_bool() == Some(true) {
                    return Err(EngineError(format!(
                        "table {name}'s WAL apply is suspended: {}",
                        row[4]
                    )));
                }
                let (writer, sequencer) = (row[2].as_i64(), row[3].as_i64());
                if writer != sequencer {
                    pending.push(format!("table {name} at {writer:?} of {sequencer:?}"));
                }
                base_txn.insert(name, sequencer.unwrap_or(0));
            }
            for row in self.http.rows(&views)? {
                let name = row[0].as_str().unwrap_or_default();
                let status = row[1].as_str().unwrap_or_default();
                if status == "invalid" {
                    return Err(EngineError(format!("view {name} is invalid: {}", row[4])));
                }
                let refreshed = row[2].as_i64().unwrap_or(-1);
                let base = self
                    .deployment
                    .views
                    .iter()
                    .find(|view| view.name == name)
                    .and_then(|view| base_txn.get(&view.base_table).copied());
                let target = base.unwrap_or_else(|| row[3].as_i64().unwrap_or(0));
                if status != "valid" || refreshed < target {
                    pending.push(format!("view {name} {status} at {refreshed} of {target}"));
                }
            }
            if pending.is_empty() {
                return Ok(());
            }
            if started.elapsed() > self.timeout {
                return Err(EngineError(format!(
                    "the server did not apply the chunk in {:?}: {}",
                    self.timeout,
                    pending.join(", ")
                )));
            }
            std::thread::sleep(APPLY_POLL_INTERVAL);
        }
    }
}

impl InstalledArm for QuestDbArm {
    fn plan_summary(&self) -> PlanSummary {
        self.summary.clone()
    }

    fn ingest(&mut self, chunk: &SampleChunk) -> Result<StepReport, EngineError> {
        let shift = self.deployment.timestamp_shift_us;
        let mut lines: Vec<String> = vec![String::new(); self.deployment.sources.len()];
        for sample in &chunk.samples {
            let Some(at) = sample.labels.get("__name__").and_then(|metric| {
                self.deployment
                    .sources
                    .iter()
                    .position(|source| &source.metric == metric)
            }) else {
                continue;
            };
            if !sample.value.is_finite() {
                return Err(EngineError(format!(
                    "a sample of {:?} at {} ms is {}: QuestDB stores NaN as NULL and the \
                     Line Protocol has no infinity",
                    sample.labels, sample.ts_ms, sample.value
                )));
            }
            push_line(
                &mut lines[at],
                &self.deployment.sources[at],
                &sample.labels,
                sample.value,
                sample.ts_ms * 1000 - shift,
            );
        }
        let mut written = Vec::new();
        for (source, lines) in self.deployment.sources.iter().zip(&lines) {
            if lines.is_empty() {
                continue;
            }
            self.http.write(lines)?;
            written.push(source.table.as_str());
        }
        if !written.is_empty() {
            self.wait_applied(&written)?;
        }
        Ok(StepReport::default())
    }

    fn evaluate(&mut self, at_ms: i64) -> Result<(Answers, StepReport), EngineError> {
        let mut answers = BTreeMap::new();
        let mut report = StepReport::default();
        for (query, asked_from_ms) in self.deployment.queries.iter().zip(&self.asked_from_ms) {
            if asked_from_ms.is_some_and(|from_ms| at_ms < from_ms) {
                continue;
            }
            let sql = query
                .sql
                .replace(
                    "{lo}",
                    &((at_ms - query.window_ms as i64) * 1000).to_string(),
                )
                .replace("{hi}", &(at_ms * 1000).to_string());
            let started = Instant::now();
            let body = self.http.exec(&sql)?;
            report
                .query_wall_ns
                .insert(query.id.clone(), started.elapsed().as_nanos() as u64);
            answers.insert(
                query.id.clone(),
                parse_answer(&body).map_err(|e| EngineError(format!("query {}: {e}", query.id)))?,
            );
        }
        Ok((Answers(answers), report))
    }

    fn footprint(&self) -> Result<Footprint, EngineError> {
        let mut footprint = Footprint::default();
        for row in self
            .http
            .rows("SELECT tableName, diskSize FROM table_storage()")?
        {
            let name = row[0].as_str().unwrap_or_default();
            let bytes = row[1].as_u64().unwrap_or(0);
            if self.deployment.views.iter().any(|view| view.name == name) {
                footprint.view_bytes += bytes;
            } else if self.deployment.sources.iter().any(|s| s.table == name) {
                footprint.raw_retained_bytes += bytes;
            }
        }
        Ok(footprint)
    }
}

/// One InfluxDB Line Protocol line: `table,job=a,instance=i1 value=1.5 <µs>`.
/// An empty label is left out (a NULL symbol), as PromQL has no empty label.
pub fn push_line(
    out: &mut String,
    source: &SourceTable,
    labels: &SeriesLabels,
    value: f64,
    ts_us: i64,
) {
    out.push_str(&source.table);
    for label in &source.label_columns {
        let Some(text) = labels.get(label).filter(|text| !text.is_empty()) else {
            continue;
        };
        out.push(',');
        push_escaped(out, label);
        out.push('=');
        push_escaped(out, text);
    }
    out.push_str(" value=");
    // Rust prints the shortest text that reads back exactly; ILP reads a
    // field without a suffix as a double.
    out.push_str(&value.to_string());
    out.push(' ');
    out.push_str(&ts_us.to_string());
    out.push('\n');
}

/// A tag key or value: space, comma, equals sign and backslash escaped; a
/// line break, which ILP cannot carry, as a space.
fn push_escaped(out: &mut String, text: &str) {
    for c in text.chars() {
        match c {
            ' ' | ',' | '=' | '\\' => {
                out.push('\\');
                out.push(c);
            }
            '\n' | '\r' => out.push(' '),
            c => out.push(c),
        }
    }
}

/// An `/exec` answer (label columns, then the value column last) as series
/// and values. NULL labels are left out; a row whose value is NULL is
/// skipped.
pub fn parse_answer(body: &Value) -> Result<BTreeMap<SeriesLabels, f64>, String> {
    let names: Vec<&str> = body["columns"]
        .as_array()
        .ok_or("the answer has no columns")?
        .iter()
        .map(|column| column["name"].as_str().unwrap_or_default())
        .collect();
    let mut series = BTreeMap::new();
    for row in body["dataset"]
        .as_array()
        .ok_or("the answer has no dataset")?
    {
        let row = row.as_array().ok_or("a row is not an array")?;
        if row.len() != names.len() {
            return Err(format!("row {row:?} does not match the columns {names:?}"));
        }
        let (value, labels) = row.split_last().ok_or("a row without a value")?;
        let value = match value {
            Value::Null => continue,
            Value::Number(number) => number.as_f64().ok_or("a value out of range")?,
            other => return Err(format!("value {other} is not a number")),
        };
        let key: SeriesLabels = names
            .iter()
            .zip(labels)
            .filter_map(|(name, label)| match label {
                Value::String(text) if !text.is_empty() => Some((name.to_string(), text.clone())),
                _ => None,
            })
            .collect();
        if series.insert(key.clone(), value).is_some() {
            return Err(format!("two rows for the series {key:?}"));
        }
    }
    Ok(series)
}

#[derive(clap::Args, Debug, Clone)]
pub struct QuestDbOptions {
    /// The QuestDB server's HTTP interface (engine `questdb`), e.g.
    /// `http://10.0.0.1:9000`.
    #[arg(long)]
    pub questdb_url: Option<String>,
    /// How long one QuestDB request, or one ingest's wait for the server to
    /// apply its chunk, may take, in seconds.
    #[arg(long, default_value_t = 600)]
    pub questdb_request_timeout_seconds: u64,
    #[command(flatten)]
    pub cgroup: ServerCgroupOptions,
}

pub fn periodic_queries(
    matches: &clap::ArgMatches,
    _: &Protocol,
) -> anyhow::Result<Box<dyn EngineUnderTest>> {
    for (id, flag) in [
        ("speed", "--speed"),
        ("clickhouse_url", "--clickhouse-url"),
        ("victoriametrics_url", "--victoriametrics-url"),
        ("asapquery_backend_url", "--asapquery-backend-url"),
    ] {
        if matches!(matches.try_get_raw(id), Ok(Some(_))) {
            anyhow::bail!("{flag} is not an option of engine questdb");
        }
    }
    let options = <QuestDbOptions as clap::FromArgMatches>::from_arg_matches(matches)?;
    let (Some(url), Some(cgroup)) = (options.questdb_url, options.cgroup.source()) else {
        anyhow::bail!("engine questdb needs --questdb-url and --server-cgroup-directory");
    };
    Ok(Box::new(QuestDbEngine::new(QuestDbServer {
        url,
        cgroup,
        request_timeout: Duration::from_secs(options.questdb_request_timeout_seconds),
    })?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_line_escapes_tags_and_leaves_out_empty_labels() {
        let source = SourceTable {
            metric: "latency".into(),
            table: "p_latency".into(),
            label_columns: vec!["job".into(), "instance".into(), "zone".into()],
        };
        let labels: SeriesLabels = [("__name__", "latency"), ("job", "a b,c=d\\"), ("zone", "")]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let mut out = String::new();
        push_line(&mut out, &source, &labels, 7.0, 1_700_000_041_000_000 - 1);
        push_line(&mut out, &source, &labels, 0.1, 5);
        assert_eq!(
            out,
            "p_latency,job=a\\ b\\,c\\=d\\\\ value=7 1700000040999999\n\
             p_latency,job=a\\ b\\,c\\=d\\\\ value=0.1 5\n"
        );
    }

    #[test]
    fn an_answer_drops_null_labels_and_null_values() {
        let body = json!({
            "columns": [{"name": "job", "type": "SYMBOL"}, {"name": "instance", "type": "SYMBOL"},
                        {"name": "value", "type": "DOUBLE"}],
            "dataset": [["a", "i1", 1.5], ["a", null, 2], ["b", "i1", null]]
        });
        let answer = parse_answer(&body).unwrap();
        let key = |pairs: &[(&str, &str)]| -> SeriesLabels {
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect()
        };
        assert_eq!(answer.len(), 2);
        assert_eq!(answer[&key(&[("job", "a"), ("instance", "i1")])], 1.5);
        assert_eq!(answer[&key(&[("job", "a")])], 2.0);
        let twice = json!({"columns": [{"name": "value"}], "dataset": [[1.0], [2.0]]});
        assert!(parse_answer(&twice).unwrap_err().contains("two rows"));
    }
}
