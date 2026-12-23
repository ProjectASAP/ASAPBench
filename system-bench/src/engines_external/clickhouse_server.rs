//! A ClickHouse server as an engine under test: each arm is a plan file
//! translated by [`super::clickhouse::translate`] and installed in a fresh
//! database of the server over HTTP.
//!
//! Example: an arm whose `engine_options` are `{"plan_file": "sum_over_time.plan.json"}`
//! installs `src_latency` in database `bench_4711_0`. Each refresh chunk is
//! one `INSERT` per source table, and each evaluation at `t` runs the plan's
//! queries with `param_t=<t>`.
//!
//! Series: a sample's series identity is its full label map as compact
//! JSON with sorted keys, e.g. `{"__name__":"latency","job":"a"}`. Answers
//! carry PromQL's output labels: a per-series answer is keyed by that map,
//! and an aggregated one by its label columns with empty values left out,
//! as PromQL leaves out an empty label; `__name__` is kept only by a root
//! that is a bare selector, since a function or aggregation drops it.
//!
//! CPU: the server runs in its own cgroup, read over SSH or on this host.
//! The server's HTTP summary header has no CPU counter, so
//! [`StepReport::engine_reported_cpu_ns`] is `None`; `scanned_bytes` is the
//! summed `read_bytes` of the step's statements (for an insert, the bytes
//! of input it parsed).

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use aqpbm_core::harness::cgroup::CgroupSource;
use aqpbm_core::harness::engine::{
    Answers, ArmSpec, CpuAccounting, EngineDescription, EngineError, EngineUnderTest, Footprint,
    InstalledArm, MetricLabelNames, PlanSummary, QueryLanguage, Request, RequestAnswer,
    RequestError, RequestExchange, RequestSender, Response, SampleChunk, SeriesLabels, StepReport,
    WorkloadSpec,
};

use super::clickhouse::{
    query_text_source, quoted, translate, SourceTable, INSERT_SETTINGS, SERIES_IDENTITY,
};
use super::clickhouse_connection::ClickHouseConnectionOptions;
use super::clickhouse_connection::{ClickHouseConnection, Http};
use super::clickhouse_query_text::DIALECT;
use super::plan_file::{PlanFile, PlanOperator, RangeKind};
use super::server_cgroup::ServerCgroupOptions;
use crate::prometheus_api::query_text_arm::request_senders;
use aqpbm_core::harness::protocol::Protocol;

/// How to reach the server and how to run its queries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClickHouseServer {
    pub connection: ClickHouseConnection,
    /// Where the server's cgroup is read, e.g. over SSH from `bench@10.0.0.1`.
    pub cgroup: CgroupSource,
    /// `max_threads` of every statement (1 for the main figures).
    pub max_threads: u32,
    pub settings: Vec<(String, String)>,
}

/// A ClickHouse server; see the module docs.
pub struct ClickHouseEngine {
    server: ClickHouseServer,
    http: Http,
    description: EngineDescription,
    /// Each install's database is `<database_prefix>_<n>`, with `n` from
    /// [`INSTALL_COUNT`].
    database_prefix: String,
}

/// Installs made by this process, over every engine: numbers each install's
/// database.
static INSTALL_COUNT: AtomicU64 = AtomicU64::new(0);

impl ClickHouseEngine {
    /// Connects to the server and reads its version and git hash. A
    /// database of an earlier run (`bench_*`) is refused: dropping it, or its
    /// background merges, would be charged to this run's measurements.
    pub fn new(server: ClickHouseServer) -> Result<ClickHouseEngine, EngineError> {
        ClickHouseEngine::with_request_senders(server, 1)
    }

    pub fn with_request_senders(
        server: ClickHouseServer,
        request_senders: usize,
    ) -> Result<ClickHouseEngine, EngineError> {
        let http = Http::with_idle_connections(&server.connection, request_senders + 1);
        let (leftovers, _) = http.run(
            "SELECT name FROM system.databases WHERE startsWith(name, 'bench_') FORMAT TabSeparated",
            &[],
            None,
        )?;
        if !leftovers.trim().is_empty() {
            return Err(EngineError(format!(
                "the server holds databases of an earlier run: {}; start it from an empty data dir",
                leftovers.trim().replace('\n', ", ")
            )));
        }
        let (text, _) = http.run(
            "SELECT version(), (SELECT value FROM system.build_options \
             WHERE name = 'VERSION_GITHASH') FORMAT TabSeparated",
            &[],
            None,
        )?;
        let (version, git_hash) = text
            .trim_end()
            .split_once('\t')
            .ok_or_else(|| EngineError(format!("unexpected version answer '{text}'")))?;
        let description = EngineDescription {
            id: "clickhouse".into(),
            version: format!("{version} ({git_hash})"),
            version_dirty: false,
            build_profile: format!("max_threads={}", server.max_threads),
        };
        Ok(ClickHouseEngine {
            database_prefix: format!("bench_{}", std::process::id()),
            server,
            http,
            description,
        })
    }
}

impl ClickHouseEngine {
    fn create_database(&self) -> Result<String, EngineError> {
        let database = format!(
            "{}_{}",
            self.database_prefix,
            INSTALL_COUNT.fetch_add(1, Ordering::Relaxed)
        );
        self.http
            .run(&format!("CREATE DATABASE {database}"), &[], None)?;
        Ok(database)
    }

    fn install_query_text(&self) -> Result<Box<dyn InstalledArm>, EngineError> {
        Ok(Box::new(ClickHouseArm {
            http: self.http.clone(),
            database: self.create_database()?,
            max_threads: self.server.max_threads,
            settings: self.server.settings.clone(),
            sources: Vec::new(),
            queries: Vec::new(),
            stored_tables: Vec::new(),
            summary: PlanSummary::default(),
            answers_query_text: true,
        }))
    }
}

impl EngineUnderTest for ClickHouseEngine {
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
        let plan_file = arm.engine_options.get("plan_file").and_then(|p| p.as_str());
        let path = match (plan_file, workload.schedule.is_some()) {
            (Some(path), false) => path,
            (None, true) => return self.install_query_text(),
            (Some(path), true) => {
                return Err(EngineError(format!(
                    "workload {} has a schedule, whose requests come at any time, but the plan {path} answers only at the workload's evaluation times: leave the plan out, and ClickHouse answers the requests' own SQL texts",
                    workload.name
                )))
            }
            (None, false) => {
                return Err(EngineError(
                    "engine_options has no plan_file; without a plan ClickHouse answers only a workload with a schedule".into(),
                ))
            }
        };
        let text = std::fs::read_to_string(path)
            .map_err(|error| EngineError(format!("plan file {path}: {error}")))?;
        let plan = PlanFile::from_json(&text)
            .map_err(|error| EngineError(format!("plan file {path}: {error}")))?;
        let query_ids = query_ids_of(&plan, workload)?;
        let deployment =
            translate(&plan).map_err(|error| EngineError(format!("plan file {path}: {error}")))?;
        check_evaluation_times(workload, &deployment.query_time_steps_ms)?;
        for source in &deployment.sources {
            check_label_columns(&source.metric, source.label_columns.iter())?;
        }

        let database = self.create_database()?;
        // From here on, dropping the arm drops the database.
        let installed = ClickHouseArm {
            http: self.http.clone(),
            database,
            max_threads: self.server.max_threads,
            settings: self.server.settings.clone(),
            sources: deployment
                .sources
                .iter()
                .map(|source| SourceInsert {
                    statement: insert_statement(source),
                    source: source.clone(),
                })
                .collect(),
            queries: query_ids
                .into_iter()
                .zip(&deployment.queries)
                .zip(&plan.roots)
                .map(|((id, sql), &root)| RootQuery {
                    asked_from_ms: workload
                        .query(&id)
                        .and_then(|query| workload.asked_from_ms(query)),
                    id,
                    sql: sql.clone(),
                    keeps_metric_name: matches!(
                        plan.nodes[root].operator,
                        PlanOperator::TimeRange {
                            kind: RangeKind::Instant,
                            ..
                        }
                    ),
                })
                .collect(),
            stored_tables: deployment.stored_tables.clone(),
            summary: plan_summary(&plan, &deployment),
            answers_query_text: false,
        };
        // TTL statements are never applied: the harness replays data, and a
        // TTL deletes by wall-clock time.
        for statement in deployment
            .tables
            .iter()
            .chain(&deployment.materialized_views)
        {
            installed.run(statement, &[], None)?;
        }
        Ok(Box::new(installed))
    }
}

fn check_label_columns<'a>(
    metric: &str,
    mut labels: impl Iterator<Item = &'a String>,
) -> Result<(), EngineError> {
    if labels.any(|label| label == "ts" || label == "value") {
        return Err(EngineError(format!(
            "metric {metric} has a label named ts or value, the names of its sample columns"
        )));
    }
    Ok(())
}

/// Every evaluation time is a multiple of the evaluation interval from an
/// aligned data start ([`aqpbm_core::harness::arm_run::ArmSchedule`]), so a query
/// that reads stored windows answers right only when its step divides the
/// interval and the data start. Refused at install, not at the first
/// evaluation.
fn check_evaluation_times(workload: &WorkloadSpec, steps_ms: &[u64]) -> Result<(), EngineError> {
    let data_start_ms = workload.data_start_ms().unwrap_or(0);
    for (query, &step_ms) in workload.queries.iter().zip(steps_ms) {
        let step = step_ms as i64;
        if (query.evaluation_interval_ms as i64) % step != 0 || data_start_ms % step != 0 {
            return Err(EngineError(format!(
                "query {} reads stored windows of {step_ms} ms, which do not divide its \
                 evaluation interval ({} ms) and the data start ({data_start_ms} ms)",
                query.id, query.evaluation_interval_ms
            )));
        }
    }
    Ok(())
}

/// The workload query id of each plan root: root i answers query i, whose
/// texts (in any language) must include the plan's text of root i.
fn query_ids_of(plan: &PlanFile, workload: &WorkloadSpec) -> Result<Vec<String>, EngineError> {
    if plan.query_texts.len() != workload.queries.len() {
        return Err(EngineError(format!(
            "the plan has {} queries but workload {} has {}",
            plan.query_texts.len(),
            workload.name,
            workload.queries.len()
        )));
    }
    plan.query_texts
        .iter()
        .zip(&workload.queries)
        .map(|(plan_text, query)| {
            if query.texts.iter().any(|text| &text.text == plan_text) {
                Ok(query.id.clone())
            } else {
                let texts: Vec<&str> = query.texts.iter().map(|t| t.text.as_str()).collect();
                Err(EngineError(format!(
                    "query {}: the plan answers '{plan_text}', but the workload's texts are {texts:?}",
                    query.id
                )))
            }
        })
        .collect()
}

fn plan_summary(
    plan: &PlanFile,
    deployment: &super::clickhouse::ClickHouseDeployment,
) -> PlanSummary {
    PlanSummary {
        text: deployment.script(),
        node_kinds: plan
            .nodes
            .iter()
            .map(|node| operator_kind(&node.operator))
            .collect(),
        stored_outputs: deployment.stored_tables.clone(),
        substitutions: deployment
            .substitutions
            .iter()
            .map(|s| format!("{} at node {}: {}", s.rule, s.node, s.guarantee_difference))
            .collect(),
        sharing_lost: deployment
            .sharing_lost
            .iter()
            .map(|lost| {
                let readers: Vec<String> = lost.readers.iter().map(|r| r.to_string()).collect();
                format!("node {} for nodes {}", lost.node, readers.join(", "))
            })
            .collect(),
    }
}

/// The planner's operator name of `operator`, e.g. `SummaryAgg`.
fn operator_kind(operator: &PlanOperator) -> String {
    match operator {
        PlanOperator::Scan { .. } => "Scan",
        PlanOperator::TimeRange { .. } => "TimeRange",
        PlanOperator::SummaryTumblingWindowChain { .. } => "SummaryTumblingWindowChain",
        PlanOperator::SummaryAgg { .. } => "SummaryAgg",
        PlanOperator::SummaryMerge { .. } => "SummaryMerge",
        PlanOperator::FinalizeExactAccumulator { .. } => "FinalizeExactAccumulator",
        PlanOperator::SummaryEstimate { .. } => "SummaryEstimate",
        PlanOperator::Aggregate { .. } => "Aggregate",
        PlanOperator::Project { .. } => "Project",
        PlanOperator::BinaryOp { .. } => "BinaryOp",
        PlanOperator::Other { kind } => kind,
    }
    .to_string()
}

/// One installed arm: its database and the queries it answers.
struct ClickHouseArm {
    http: Http,
    database: String,
    max_threads: u32,
    settings: Vec<(String, String)>,
    /// Each source table and the statement that inserts into it.
    sources: Vec<SourceInsert>,
    /// Per plan root: the workload query id, its SQL, and whether its
    /// answers keep `__name__`.
    queries: Vec<RootQuery>,
    stored_tables: Vec<String>,
    summary: PlanSummary,
    answers_query_text: bool,
}

/// One query root as the arm runs it.
struct RootQuery {
    id: String,
    sql: String,
    /// PromQL's output labels: only a bare selector keeps `__name__`; a
    /// function or aggregation drops it, e.g. `quantile_over_time(0.99,
    /// latency[1m])` answers `{instance="i1", job="a"}`.
    keeps_metric_name: bool,
    asked_from_ms: Option<i64>,
}

/// A source table and its `INSERT … FORMAT TabSeparated` statement.
struct SourceInsert {
    source: SourceTable,
    statement: String,
}

impl ClickHouseArm {
    /// Runs `sql` in the arm's database with its `max_threads`.
    fn run(
        &self,
        sql: &str,
        url_params: &[(&str, &str)],
        insert_rows: Option<&str>,
    ) -> Result<(String, u64), EngineError> {
        let own = self.parameters();
        let mut params = borrowed(&own);
        params.extend_from_slice(url_params);
        self.http.run(sql, &params, insert_rows)
    }
}

fn borrowed(parameters: &[(String, String)]) -> Vec<(&str, &str)> {
    parameters
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_str()))
        .collect()
}

impl ClickHouseArm {
    fn parameters(&self) -> Vec<(String, String)> {
        let mut parameters = vec![
            ("database".to_string(), self.database.clone()),
            ("max_threads".to_string(), self.max_threads.to_string()),
        ];
        parameters.extend(self.settings.iter().cloned());
        parameters
    }
}

fn refused(message: impl Into<String>) -> RequestError {
    RequestError {
        status: None,
        message: message.into(),
    }
}

fn sql_text(request: &Request) -> Result<&str, RequestError> {
    let mut sql = request
        .texts()
        .iter()
        .filter(|text| text.language == QueryLanguage::Sql);
    sql.clone()
        .find(|text| text.dialect.as_ref().is_some_and(|d| d.name() == DIALECT))
        .or_else(|| sql.find(|text| text.dialect.is_none()))
        .map(|text| text.text.as_str())
        .ok_or_else(|| {
            refused(format!(
                "no SQL text for ClickHouse: the query needs a text with language Sql and either dialect {DIALECT} or no dialect"
            ))
        })
}

fn answer_request(
    http: &Http,
    parameters: &[(String, String)],
    request: &Request,
) -> RequestExchange {
    let times: Vec<(&str, String)> = match request {
        Request::Instant { time_ms, .. } => vec![("param_t", time_ms.to_string())],
        Request::Range {
            start_ms,
            end_ms,
            step_ms,
            ..
        } => vec![
            ("param_start_ms", start_ms.to_string()),
            ("param_end_ms", end_ms.to_string()),
            ("param_step_ms", step_ms.to_string()),
        ],
        Request::Labels { .. } | Request::LabelValues { .. } => {
            return RequestExchange::without_byte_counts(Err(refused(
                "ClickHouse answers instant and range requests, not labels or label values",
            )))
        }
    };
    let sql = match sql_text(request) {
        Ok(sql) => sql,
        Err(error) => return RequestExchange::without_byte_counts(Err(error)),
    };
    let mut params = borrowed(parameters);
    params.extend(times.iter().map(|(name, value)| (*name, value.as_str())));
    params.push(("default_format", "TabSeparatedWithNames"));
    let answer = http.ask(sql, &params);
    RequestExchange {
        outcome: answer.text.and_then(|text| {
            parse_response(&text, matches!(request, Request::Range { .. }))
                .map(RequestAnswer::Parsed)
                .map_err(refused)
        }),
        transferred_bytes: answer.transferred_bytes,
        answer_read_at: answer.answer_read_at,
    }
}

const TIME_COLUMN: &str = "ts_ms";

fn parse_response(text: &str, range: bool) -> Result<Response, String> {
    let mut lines = text.lines();
    let header = lines
        .next()
        .ok_or("the answer has no column names: a query is one SELECT without a FORMAT")?;
    let names: Vec<String> = header.split('\t').map(tsv_unescaped).collect();
    if names.last().is_none_or(|name| name != "value") {
        return Err(format!(
            "the last column of an answer is named value; its columns are {names:?}"
        ));
    }
    let time_column = names.iter().position(|name| name == TIME_COLUMN);
    if time_column.is_some() != range {
        return Err(if range {
            format!("the answer to a range request has a column {TIME_COLUMN}, the time of each value in milliseconds; its columns are {names:?}")
        } else {
            format!("the answer to an instant request has no column {TIME_COLUMN}; its columns are {names:?}")
        });
    }
    let mut series: BTreeMap<SeriesLabels, BTreeMap<i64, String>> = BTreeMap::new();
    for line in lines {
        let fields: Vec<String> = line.split('\t').map(tsv_unescaped).collect();
        if fields.len() != names.len() {
            return Err(format!("row '{line}' does not match the header '{header}'"));
        }
        let (value, others) = fields.split_last().expect("at least the value");
        let mut time_ms = 0;
        let mut labels = SeriesLabels::new();
        for (at, (name, field)) in names.iter().zip(others).enumerate() {
            if Some(at) == time_column {
                time_ms = field.parse().map_err(|_| {
                    format!("{TIME_COLUMN} '{field}' is not a whole number of milliseconds")
                })?;
            } else if name == SERIES_IDENTITY {
                let identity: SeriesLabels = serde_json::from_str(field)
                    .map_err(|error| format!("series identity '{field}': {error}"))?;
                labels.extend(identity);
            } else if !field.is_empty() {
                labels.insert(name.clone(), field.clone());
            }
        }
        let value = prometheus_number(value)?;
        if series
            .entry(labels)
            .or_default()
            .insert(time_ms, value)
            .is_some()
        {
            return Err(format!("two rows for one series and time: '{line}'"));
        }
    }
    Ok(if range {
        Response::Matrix {
            series: series
                .into_iter()
                .map(|(labels, points)| (labels, points.into_iter().collect()))
                .collect(),
        }
    } else {
        Response::Vector {
            series: series
                .into_iter()
                .filter_map(|(labels, points)| Some((labels, points.into_values().next()?)))
                .collect(),
        }
    })
}

fn prometheus_number(text: &str) -> Result<String, String> {
    let value = parse_float(text).ok_or_else(|| format!("value '{text}' is not a number"))?;
    Ok(if value.is_nan() {
        "NaN".into()
    } else if value.is_infinite() {
        if value > 0.0 { "+Inf" } else { "-Inf" }.into()
    } else {
        text.to_string()
    })
}

impl Drop for ClickHouseArm {
    fn drop(&mut self) {
        // Best effort: a server that is gone keeps nothing anyway.
        let _ = self.http.run(
            &format!("DROP DATABASE IF EXISTS {} SYNC", self.database),
            &[],
            None,
        );
    }
}

impl InstalledArm for ClickHouseArm {
    fn plan_summary(&self) -> PlanSummary {
        self.summary.clone()
    }

    fn prepare_for_metrics(
        &mut self,
        label_names: &dyn Fn() -> MetricLabelNames,
    ) -> Result<(), EngineError> {
        if !self.answers_query_text {
            return Ok(());
        }
        let mut script = Vec::new();
        for (metric, labels) in label_names() {
            check_label_columns(&metric, labels.iter())?;
            if labels.contains(TIME_COLUMN) {
                return Err(EngineError(format!(
                    "metric {metric} has a label named {TIME_COLUMN}, the time column of a range answer"
                )));
            }
            let (source, statement) = query_text_source(&metric, &labels);
            if let Some(held) = self.sources.iter().find(|s| s.source.table == source.table) {
                return Err(EngineError(format!(
                    "metrics {} and {metric} would share the table {}",
                    held.source.metric, source.table
                )));
            }
            self.run(&statement, &[], None)?;
            script.push(statement);
            self.sources.push(SourceInsert {
                statement: insert_statement(&source),
                source,
            });
        }
        self.summary.text = script.join(";\n\n");
        Ok(())
    }

    fn execute(&mut self, request: &Request) -> RequestExchange {
        if !self.answers_query_text {
            return RequestExchange::without_byte_counts(Err(refused(
                "a ClickHouse plan answers no scheduled requests",
            )));
        }
        answer_request(&self.http, &self.parameters(), request)
    }

    fn request_sender(&self) -> Option<RequestSender> {
        if !self.answers_query_text {
            return None;
        }
        let http = self.http.clone();
        let parameters = self.parameters();
        Some(Arc::new(move |request: &Request| {
            answer_request(&http, &parameters, request)
        }))
    }

    fn ingest(&mut self, chunk: &SampleChunk) -> Result<StepReport, EngineError> {
        // A stored window's key is `(intDiv(ts - 1, w) + 1) * w`, and
        // `intDiv` truncates toward zero, so a sample at or before 0 would
        // land in the wrong window. Checked before any insert, so a refused
        // chunk inserts nothing.
        if let Some(sample) = chunk.samples.iter().find(|sample| sample.ts_ms <= 0) {
            return Err(EngineError(format!(
                "a sample at {} ms: timestamps must be after 0",
                sample.ts_ms
            )));
        }
        // One pass over the chunk: each sample's rows go to its metric's
        // source table; a metric the plan does not read is skipped.
        let mut rows: Vec<String> = vec![String::new(); self.sources.len()];
        for sample in &chunk.samples {
            let Some(at) = sample.labels.get("__name__").and_then(|metric| {
                self.sources
                    .iter()
                    .position(|insert| &insert.source.metric == metric)
            }) else {
                continue;
            };
            let out = &mut rows[at];
            out.push_str(&sample.ts_ms.to_string());
            out.push('\t');
            out.push_str(&float_text(sample.value));
            for label in &self.sources[at].source.label_columns {
                out.push('\t');
                if label == SERIES_IDENTITY {
                    push_tsv_escaped(out, &series_identity(&sample.labels));
                } else {
                    push_tsv_escaped(out, sample.labels.get(label).map_or("", String::as_str));
                }
            }
            out.push('\n');
        }
        let mut scanned_bytes = 0;
        for (insert, rows) in self.sources.iter().zip(&rows) {
            if rows.is_empty() {
                continue;
            }
            let (_, read_bytes) = self.run(&insert.statement, &[], Some(rows))?;
            scanned_bytes += read_bytes;
        }
        Ok(StepReport {
            scanned_bytes: Some(scanned_bytes),
            ..StepReport::default()
        })
    }

    fn evaluate(&mut self, at_ms: i64) -> Result<(Answers, StepReport), EngineError> {
        let t = at_ms.to_string();
        let mut answers = BTreeMap::new();
        let mut scanned_bytes = 0;
        for RootQuery {
            id,
            sql,
            keeps_metric_name,
            asked_from_ms,
        } in &self.queries
        {
            if asked_from_ms.is_some_and(|from_ms| at_ms < from_ms) {
                continue;
            }
            let (text, read_bytes) = self.run(
                &format!("{sql} FORMAT TabSeparatedWithNames"),
                &[("param_t", &t)],
                None,
            )?;
            scanned_bytes += read_bytes;
            answers.insert(
                id.clone(),
                parse_answer(&text, *keeps_metric_name)
                    .map_err(|e| EngineError(format!("query {id}: {e}")))?,
            );
        }
        Ok((
            Answers(answers),
            StepReport {
                scanned_bytes: Some(scanned_bytes),
                ..StepReport::default()
            },
        ))
    }

    fn footprint(&self) -> Result<Footprint, EngineError> {
        let (text, _) = self.run(
            &format!(
                "SELECT table, sum(bytes_on_disk) FROM system.parts \
                 WHERE database = '{}' AND active GROUP BY table FORMAT TabSeparated",
                self.database
            ),
            &[],
            None,
        )?;
        let mut footprint = Footprint::default();
        for line in text.lines() {
            let (table, bytes) = line
                .split_once('\t')
                .ok_or_else(|| EngineError(format!("unexpected parts row '{line}'")))?;
            let bytes: u64 = bytes
                .parse()
                .map_err(|_| EngineError(format!("unexpected parts row '{line}'")))?;
            if self.stored_tables.iter().any(|t| t == table) {
                footprint.view_bytes += bytes;
            } else if self
                .sources
                .iter()
                .any(|insert| insert.source.table == table)
            {
                footprint.raw_retained_bytes += bytes;
            }
        }
        Ok(footprint)
    }
}

/// `INSERT … SELECT … FROM input(…) FORMAT TabSeparated` into `source`: rows
/// of `ts_ms`, `value`, then one column per label column.
fn insert_statement(source: &SourceTable) -> String {
    let inputs: Vec<String> = (0..source.label_columns.len())
        .map(|i| format!("c{i} String"))
        .collect();
    let selected: Vec<String> = (0..source.label_columns.len())
        .map(|i| format!("c{i}"))
        .collect();
    let columns: Vec<String> = source.label_columns.iter().map(|l| quoted(l)).collect();
    format!(
        "INSERT INTO {table} (ts, value, {columns}) SETTINGS {INSERT_SETTINGS} \
         SELECT fromUnixTimestamp64Milli(ts_ms), value, {selected} \
         FROM input('ts_ms Int64, value Float64, {inputs}') FORMAT TabSeparated",
        table = source.table,
        columns = columns.join(", "),
        selected = selected.join(", "),
        inputs = inputs.join(", "),
    )
}

/// A series' identity: its label map as compact JSON, keys sorted.
pub fn series_identity(labels: &SeriesLabels) -> String {
    serde_json::to_string(labels).expect("a string map serializes")
}

/// `value` as TabSeparated reads it: `nan`, `inf`, `-inf`, or the shortest
/// decimal that reads back exactly.
fn float_text(value: f64) -> String {
    if value.is_nan() {
        "nan".into()
    } else {
        value.to_string()
    }
}

fn push_tsv_escaped(out: &mut String, value: &str) {
    for c in value.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            c => out.push(c),
        }
    }
}

fn tsv_unescaped(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('t') => out.push('\t'),
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some('b') => out.push('\u{8}'),
            Some('f') => out.push('\u{c}'),
            Some('0') => out.push('\0'),
            Some(other) => out.push(other),
            None => out.push('\\'),
        }
    }
    out
}

/// The rows of one query answer (`TabSeparatedWithNames`, the value
/// column last) as series and values.
fn parse_answer(
    text: &str,
    keeps_metric_name: bool,
) -> Result<BTreeMap<SeriesLabels, f64>, String> {
    let mut lines = text.lines();
    let Some(header) = lines.next() else {
        return Ok(BTreeMap::new());
    };
    let names: Vec<String> = header.split('\t').map(tsv_unescaped).collect();
    let identity = names.iter().position(|name| name == SERIES_IDENTITY);
    let mut series = BTreeMap::new();
    for line in lines {
        let fields: Vec<String> = line.split('\t').map(tsv_unescaped).collect();
        if fields.len() != names.len() {
            return Err(format!("row '{line}' does not match the header '{header}'"));
        }
        let (value, labels) = fields.split_last().expect("at least the value");
        let mut key: SeriesLabels = match identity {
            Some(at) => serde_json::from_str(&labels[at])
                .map_err(|e| format!("series identity '{}': {e}", labels[at]))?,
            None => names
                .iter()
                .zip(labels)
                .filter(|(_, value)| !value.is_empty())
                .map(|(name, value)| (name.clone(), value.clone()))
                .collect(),
        };
        if !keeps_metric_name {
            key.remove("__name__");
        }
        let value = parse_float(value).ok_or_else(|| format!("value '{value}' is not a number"))?;
        if series.insert(key.clone(), value).is_some() {
            return Err(format!("two rows for the series {key:?}"));
        }
    }
    Ok(series)
}

fn parse_float(text: &str) -> Option<f64> {
    match text {
        "nan" | "-nan" => Some(f64::NAN),
        "inf" | "+inf" => Some(f64::INFINITY),
        "-inf" => Some(f64::NEG_INFINITY),
        _ => text.parse().ok(),
    }
}

#[derive(clap::Args, Debug, Clone)]
pub struct ClickHouseServerOptions {
    #[command(flatten)]
    pub connection: ClickHouseConnectionOptions,
    #[command(flatten)]
    pub cgroup: ServerCgroupOptions,
    /// `max_threads` of every ClickHouse statement; 1 for the main figures.
    #[arg(long, default_value_t = 1)]
    pub clickhouse_max_threads: u32,
    #[arg(
        long = "clickhouse-setting",
        value_parser = super::parse_setting,
        help = "A ClickHouse setting for every statement, as name=value, for example use_query_condition_cache=0 (repeatable)"
    )]
    pub clickhouse_settings: Vec<(String, String)>,
}

pub fn periodic_queries(
    matches: &clap::ArgMatches,
    _: &Protocol,
) -> anyhow::Result<Box<dyn EngineUnderTest>> {
    let options = <ClickHouseServerOptions as clap::FromArgMatches>::from_arg_matches(matches)?;
    let (Some(connection), Some(cgroup)) =
        (options.connection.connection(), options.cgroup.source())
    else {
        anyhow::bail!("engine clickhouse needs --clickhouse-url and --server-cgroup-directory");
    };
    Ok(Box::new(ClickHouseEngine::with_request_senders(
        ClickHouseServer {
            connection,
            cgroup,
            max_threads: options.clickhouse_max_threads,
            settings: options.clickhouse_settings,
        },
        request_senders(matches),
    )?))
}
