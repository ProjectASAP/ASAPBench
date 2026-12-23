//! The engine under test: the traits every engine implements, and the
//! records it exchanges with the harness.
//!
//! An engine never times its steps. [`InstalledArm::ingest`] and
//! [`InstalledArm::evaluate`] return a [`StepReport`] with the counters the
//! engine keeps (scanned bytes, a per-query CPU counter of its own) and, from
//! an adapter that asks each query by its own request, each request's wall
//! time as the client saw it; the harness builds the [`StepCost`] of the step
//! from its own clock.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

pub use crate::harness::data::{
    Change, DataRecord, Import, MetricSpec, Phase, Sample, SampleChunk, SeriesGroup, SeriesLabels,
};

/// An engine the harness can measure: the Planner's executor, a fake, or an
/// external server such as ClickHouse.
pub trait EngineUnderTest {
    /// Id, version and build profile, recorded in every run.
    fn description(&self) -> EngineDescription;
    /// Where the harness reads this engine's CPU time.
    fn cpu_accounting(&self) -> CpuAccounting;
    /// Plan (if the engine plans) and install one arm of one workload.
    fn install(
        &self,
        workload: &WorkloadSpec,
        arm: &ArmSpec,
    ) -> Result<Box<dyn InstalledArm>, EngineError>;
    /// The engine's cost calibration, when it has a cost model to calibrate.
    fn calibration(&mut self) -> Option<&mut dyn Calibratable> {
        None
    }
    fn holds_one_install_at_a_time(&self) -> bool {
        false
    }
    fn server_components(&self) -> Vec<crate::harness::server_machines::ServerComponent> {
        Vec::new()
    }
    fn network_interfaces(&self) -> Vec<crate::harness::server_machines::NetworkInterface> {
        Vec::new()
    }
    fn cpu_by_thread_name(&self) -> Vec<crate::harness::cpu_by_thread_name::ThreadGroup> {
        Vec::new()
    }
}

/// Which engine and which build a measurement ran on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EngineDescription {
    /// Short id, such as `fake`, `asap` or `clickhouse`.
    pub id: String,
    /// A commit for an in-tree engine; a server version for an external one.
    pub version: String,
    /// The working tree had uncommitted changes when the engine was built.
    pub version_dirty: bool,
    /// Cargo profile or server build, such as `release`.
    pub build_profile: String,
}

/// Where an engine's CPU time is read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CpuAccounting {
    /// In-process: the work of a step runs on the thread that calls it, and
    /// the harness reads that thread's CPU clock.
    CallingThread,
    /// External servers: the harness reads the CPU of these processes
    /// around each step (their own cgroup's `cpu.stat`, or their threads'
    /// `schedstat`; see [`crate::harness::protocol::ProcessesCpuClock`]).
    Processes(Vec<u32>),
    /// An external server in its own cgroup v2 group (a container), whose
    /// `cpu.stat` and memory files the harness reads, on this host or over
    /// SSH on the server host ([`crate::harness::cgroup::CgroupSource`]).
    Cgroup(crate::harness::cgroup::CgroupSource),
    NotMeasured,
}

/// One arm of a workload: how the engine is asked to run it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArmSpec {
    /// `exact`, `planned`, `noraw`, `stored`, ...
    pub name: String,
    /// Whether the engine keeps raw samples it could answer exactly from.
    pub raw_data_retained: bool,
    /// Opaque to the harness; read only by the engine adapter.
    pub engine_options: serde_json::Value,
}

/// The queries of a workload in every language it is written in, and the
/// data they run over; an engine picks the language it reads.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkloadSpec {
    pub name: String,
    #[serde(default)]
    pub queries: Vec<WorkloadQuery>,
    #[serde(default)]
    pub data: Vec<DataRecord>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tables: Vec<TableSource>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub one_shot_queries: Vec<OneShotQuery>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub metrics: Vec<MetricSpec>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub data_files: Vec<DataFile>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule: Option<crate::harness::schedule::ScheduleFiles>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub each_query_from_own_window: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    Instant {
        texts: std::sync::Arc<[QueryText]>,
        time_ms: i64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        step_ms: Option<u64>,
    },
    Range {
        texts: std::sync::Arc<[QueryText]>,
        start_ms: i64,
        end_ms: i64,
        step_ms: u64,
    },
    Labels {
        matchers: std::sync::Arc<[String]>,
        start_ms: i64,
        end_ms: i64,
    },
    LabelValues {
        label: std::sync::Arc<str>,
        matchers: std::sync::Arc<[String]>,
        start_ms: i64,
        end_ms: i64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<u64>,
    },
}

impl Request {
    pub fn texts(&self) -> &[QueryText] {
        match self {
            Request::Instant { texts, .. } | Request::Range { texts, .. } => texts,
            Request::Labels { .. } | Request::LabelValues { .. } => &[],
        }
    }

    pub fn query_end_ms(&self) -> i64 {
        match self {
            Request::Instant { time_ms, .. } => *time_ms,
            Request::Range { end_ms, .. }
            | Request::Labels { end_ms, .. }
            | Request::LabelValues { end_ms, .. } => *end_ms,
        }
    }

    pub fn reads_from_ms(&self, lookback_ms: u64) -> i64 {
        match self {
            Request::Instant { time_ms, .. } => time_ms - lookback_ms as i64,
            Request::Range { start_ms, .. } => start_ms - lookback_ms as i64,
            Request::Labels { start_ms, .. } | Request::LabelValues { start_ms, .. } => *start_ms,
        }
    }
}

pub type RequestSender = std::sync::Arc<dyn Fn(&Request) -> RequestExchange + Send + Sync>;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TransferredBytes {
    pub sent_bytes: u64,
    pub received_bytes: u64,
}

impl TransferredBytes {
    pub fn add(&mut self, other: TransferredBytes) {
        self.sent_bytes += other.sent_bytes;
        self.received_bytes += other.received_bytes;
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum RequestAnswer {
    Parsed(Response),
    Recorded(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct RequestExchange {
    pub outcome: Result<RequestAnswer, RequestError>,
    pub transferred_bytes: Option<TransferredBytes>,
    pub answer_read_at: Option<std::time::Instant>,
}

impl RequestExchange {
    pub fn without_byte_counts(outcome: Result<Response, RequestError>) -> RequestExchange {
        RequestExchange {
            outcome: outcome.map(RequestAnswer::Parsed),
            transferred_bytes: None,
            answer_read_at: None,
        }
    }
}

pub type MetricLabelNames = std::collections::BTreeMap<String, std::collections::BTreeSet<String>>;

pub type SeriesRegions = std::collections::HashMap<SeriesLabels, String>;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Response {
    Vector {
        series: Vec<(SeriesLabels, String)>,
    },
    Matrix {
        series: Vec<(SeriesLabels, Vec<(i64, String)>)>,
    },
    Scalar {
        value: String,
    },
    String {
        value: String,
    },
    Strings {
        values: Vec<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[error("{}{message}", status.map(|code| format!("HTTP {code}: ")).unwrap_or_default())]
pub struct RequestError {
    pub status: Option<u16>,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DataFileFormat {
    #[serde(rename = "victoriametrics-json-lines")]
    VictoriaMetricsJsonLines,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DataFile {
    pub format: DataFileFormat,
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

impl WorkloadSpec {
    pub fn periodic(
        name: String,
        queries: Vec<WorkloadQuery>,
        data: Vec<DataRecord>,
    ) -> WorkloadSpec {
        WorkloadSpec {
            name,
            queries,
            data,
            tables: Vec::new(),
            one_shot_queries: Vec::new(),
            start_ms: None,
            duration_ms: None,
            seed: None,
            metrics: Vec::new(),
            data_files: Vec::new(),
            schedule: None,
            each_query_from_own_window: false,
        }
    }

    pub fn one_shot(
        name: String,
        tables: Vec<TableSource>,
        one_shot_queries: Vec<OneShotQuery>,
    ) -> WorkloadSpec {
        WorkloadSpec {
            name,
            queries: Vec::new(),
            data: Vec::new(),
            tables,
            one_shot_queries,
            start_ms: None,
            duration_ms: None,
            seed: None,
            metrics: Vec::new(),
            data_files: Vec::new(),
            schedule: None,
            each_query_from_own_window: false,
        }
    }

    pub fn data_start_ms(&self) -> Option<i64> {
        self.data
            .iter()
            .map(|record| record.description.start_ms)
            .chain(self.metrics_span().map(|(start_ms, _)| start_ms))
            .min()
    }

    pub fn data_end_ms(&self) -> Option<i64> {
        self.data
            .iter()
            .map(|record| record.description.start_ms + record.description.duration_ms as i64)
            .chain(self.metrics_span().map(|(_, end_ms)| end_ms))
            .max()
    }

    pub fn data_duration_ms(&self) -> u64 {
        self.data
            .iter()
            .map(|record| record.description.duration_ms)
            .chain(
                self.metrics_span()
                    .map(|(start_ms, end_ms)| (end_ms - start_ms).max(0) as u64),
            )
            .max()
            .unwrap_or(0)
    }

    fn metrics_span(&self) -> Option<(i64, i64)> {
        if self.metrics.is_empty() && self.data_files.is_empty() {
            return None;
        }
        let start_ms = self.start_ms.unwrap_or(0);
        Some((start_ms, start_ms + self.duration_ms.unwrap_or(0)))
    }

    pub fn metric_names(&self) -> Vec<String> {
        let mut names: Vec<String> = Vec::new();
        for name in self
            .data
            .iter()
            .map(|record| &record.metric)
            .chain(self.metrics.iter().map(|metric| &metric.name))
        {
            if !names.contains(name) {
                names.push(name.clone());
            }
        }
        names
    }

    pub fn query(&self, id: &str) -> Option<&WorkloadQuery> {
        self.queries.iter().find(|query| query.id == id)
    }

    pub fn evaluation_times(&self, query: &WorkloadQuery) -> Vec<i64> {
        let (Some(first), Some(end_ms)) = (self.first_evaluation_ms(query), self.data_end_ms())
        else {
            return Vec::new();
        };
        let interval_ms = query.evaluation_interval_ms as i64;
        (0..)
            .map(|i| first + i * interval_ms)
            .take_while(|&t| t <= end_ms)
            .collect()
    }

    pub fn first_evaluation_ms(&self, query: &WorkloadQuery) -> Option<i64> {
        let start_ms = self.data_start_ms()?;
        let interval_ms = query.evaluation_interval_ms as i64;
        if interval_ms <= 0 {
            return None;
        }
        let first = start_ms + query.window_ms as i64;
        Some(first + (interval_ms - first.rem_euclid(interval_ms)) % interval_ms)
    }

    pub fn asked_from_ms(&self, query: &WorkloadQuery) -> Option<i64> {
        if self.each_query_from_own_window {
            self.first_evaluation_ms(query)
        } else {
            None
        }
    }

    pub fn is_due(&self, query: &WorkloadQuery, at_ms: i64) -> bool {
        self.asked_from_ms(query)
            .is_none_or(|from_ms| at_ms >= from_ms)
    }

    pub fn queries_due_at(&self, at_ms: i64) -> impl Iterator<Item = &WorkloadQuery> {
        self.queries
            .iter()
            .filter(move |query| self.is_due(query, at_ms))
    }

    pub fn check(&self) -> Result<(), String> {
        for query in &self.queries {
            if query.window_ms == 0 || query.evaluation_interval_ms == 0 {
                return Err(format!(
                    "query {} needs a positive window and interval",
                    query.id
                ));
            }
        }
        if self.metrics.is_empty() {
            return Ok(());
        }
        let (Some(start_ms), Some(duration_ms), Some(_)) =
            (self.start_ms, self.duration_ms, self.seed)
        else {
            return Err(format!(
                "workload {} has metrics, so it needs start_ms, duration_ms and seed",
                self.name
            ));
        };
        if duration_ms <= 0 {
            return Err("duration_ms must be positive".into());
        }
        for metric in &self.metrics {
            metric.check()?;
        }
        for query in &self.queries {
            if start_ms.rem_euclid(query.evaluation_interval_ms as i64) != 0 {
                return Err(format!(
                    "start_ms is not on query {}'s interval grid",
                    query.id
                ));
            }
        }
        Ok(())
    }

    pub fn dialects(&self) -> impl Iterator<Item = &SqlDialect> {
        let periodic = self.queries.iter().flat_map(|query| &query.texts);
        let one_shot = self
            .one_shot_queries
            .iter()
            .flat_map(|query| query.texts.iter().chain(query.variants.values().flatten()));
        periodic
            .chain(one_shot)
            .filter_map(|text| text.dialect.as_ref())
            .chain(
                self.tables
                    .iter()
                    .flat_map(|table| &table.load_statements)
                    .map(|load| &load.dialect),
            )
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TableSource {
    pub name: String,
    pub file_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    pub rows: u64,
    pub load_statements: Vec<LoadStatements>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LoadStatements {
    pub dialect: SqlDialect,
    pub statements: Vec<String>,
}

impl TableSource {
    pub fn statements_for(
        &self,
        dialect: &SqlDialect,
        file: &std::path::Path,
    ) -> Option<Vec<String>> {
        let file = file.to_string_lossy();
        self.load_statements
            .iter()
            .find(|load| &load.dialect == dialect)
            .map(|load| {
                load.statements
                    .iter()
                    .map(|statement| statement.replace("{file}", &file))
                    .collect()
            })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OneShotQuery {
    pub id: String,
    pub texts: Vec<QueryText>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub group_by_column_positions: Vec<usize>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub variants: BTreeMap<String, Vec<QueryText>>,
}

impl OneShotQuery {
    pub fn sql_for(&self, dialect: &SqlDialect, variant: Option<&str>) -> Option<&str> {
        let texts = match variant {
            Some(variant) => self.variants.get(variant)?,
            None => &self.texts,
        };
        let sql = |wanted: Option<&SqlDialect>| {
            texts
                .iter()
                .find(|text| text.language == QueryLanguage::Sql && text.dialect.as_ref() == wanted)
        };
        sql(Some(dialect))
            .or_else(|| sql(None))
            .map(|text| text.text.as_str())
    }
}

/// One recurring query: evaluated every `evaluation_interval_ms` over the
/// left-open window `(t - window_ms, t]`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkloadQuery {
    pub id: String,
    pub texts: Vec<QueryText>,
    pub window_ms: u64,
    pub evaluation_interval_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truth: Option<crate::accuracy::declared_truth::Truth>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub threshold: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accuracy_metric: Option<String>,
}

impl WorkloadQuery {
    pub fn text_in(&self, language: QueryLanguage) -> Option<&str> {
        self.texts
            .iter()
            .find(|text| text.language == language)
            .map(|text| text.text.as_str())
    }

    pub fn declared_truth(&self) -> Option<crate::accuracy::declared_truth::QueryTruth> {
        Some(crate::accuracy::declared_truth::QueryTruth::new(
            self.truth.as_ref()?,
            self.window_ms as i64,
        ))
    }
}

/// A query text in one language.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueryText {
    pub language: QueryLanguage,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dialect: Option<SqlDialect>,
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SqlDialect(String);

impl SqlDialect {
    pub fn new(name: &str) -> SqlDialect {
        SqlDialect(name.to_string())
    }

    pub fn name(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for SqlDialect {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum QueryLanguage {
    PromQl,
    Sql,
    /// MetricsQL: read natively by VictoriaMetrics and planned by
    /// ASAPPlanner's MetricsQL frontend.
    MetricsQl,
}

/// One installed arm. The harness calls `ingest` per refresh chunk and
/// `evaluate` per evaluation time, and times each call itself.
pub trait InstalledArm {
    /// What the engine installed: plan text, node kinds, stored outputs.
    fn plan_summary(&self) -> PlanSummary;
    /// The engine's own predicted cost; `None` for an engine that does not plan.
    fn predicted(&self) -> Option<PredictedCost> {
        None
    }
    /// One refresh chunk; the harness times the call.
    fn ingest(&mut self, chunk: &SampleChunk) -> Result<StepReport, EngineError>;
    fn flush(&mut self) -> Result<(), EngineError> {
        Ok(())
    }
    /// Answers of every query at `at_ms`; the harness times the call.
    fn evaluate(&mut self, at_ms: i64) -> Result<(Answers, StepReport), EngineError>;
    fn execute(&mut self, _request: &Request) -> RequestExchange {
        RequestExchange::without_byte_counts(Err(RequestError {
            status: None,
            message: "this engine does not answer scheduled requests".into(),
        }))
    }
    fn request_sender(&self) -> Option<RequestSender> {
        None
    }
    fn empty_writes_advance_visible_time(&self) -> bool {
        false
    }
    fn prepare_for_metrics(
        &mut self,
        _label_names: &dyn Fn() -> MetricLabelNames,
    ) -> Result<(), EngineError> {
        Ok(())
    }
    fn route_series_by_region(
        &mut self,
        _series_regions: &dyn Fn() -> Result<SeriesRegions, String>,
    ) -> Result<(), EngineError> {
        Ok(())
    }
    /// Bytes held after the run.
    fn footprint(&self) -> Result<Footprint, EngineError>;
    /// Per-operator timing hook: per node, per batch, the CPU the node itself
    /// used during the evaluations since the last call.
    fn node_profiles(&mut self) -> Option<Vec<NodeProfile>> {
        None
    }
    /// Measured usage priced at the engine's own prices (the Planner: cost
    /// model 1). `None` for an engine without a cost model.
    fn price(&self, usage: &MeasuredUsage) -> Option<f64> {
        let _ = usage;
        None
    }
    fn sample_writers(&mut self, count: usize) -> Option<Vec<Box<dyn SampleWriter>>> {
        let _ = count;
        None
    }
}

pub trait SampleWriter: Send {
    fn write(&mut self, samples: &[Sample]) -> Result<(), EngineError>;
}

/// What an engine reports about one step besides the step's time. It never
/// reports its own CPU time, only counters it keeps itself, such as
/// ClickHouse's per-query CPU counter, and, from an adapter that asks each
/// query by its own request, the wall time of each request in ns by query
/// id, timed by the client; empty when the adapter does not time them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StepReport {
    /// Bytes the step scanned, when the engine counts them.
    pub scanned_bytes: Option<u64>,
    /// The engine's own CPU counter for the step, in ns, when it keeps one.
    pub engine_reported_cpu_ns: Option<u64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub query_wall_ns: BTreeMap<String, u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transferred_bytes: Option<TransferredBytes>,
}

/// What the harness measured for one step.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StepCost {
    /// CPU of the calling thread, in ns; `None` for a `Processes` engine.
    pub thread_cpu_ns: Option<u64>,
    /// CPU of the measured processes (this process for `CallingThread`), in ns.
    pub process_cpu_ns: u64,
    /// Wall time of the call, in ns.
    pub wall_ns: u64,
    /// The engine's own counters for the step.
    pub report: StepReport,
}

/// The answers of one evaluation: per query id, one value per output series.
/// An output series carries PromQL's output labels: a function or an
/// aggregation drops `__name__`, and only a bare selector keeps it; every
/// engine uses this convention so the report can join engine runs by label set. The
/// query id is the outer key, so two queries over one metric never share a
/// key and no label name is reserved. Example: `sum_over_time(probe[10s])`
/// with id `sum` over the series `probe{instance="instance_0"}` answers
/// under `"sum" -> {instance="instance_0"}`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Answers(pub BTreeMap<String, BTreeMap<SeriesLabels, f64>>);

impl Answers {
    /// Every answer as `(query id, series, value)`, by query id, then series.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &SeriesLabels, f64)> {
        self.0.iter().flat_map(|(query, series)| {
            series
                .iter()
                .map(move |(labels, value)| (query.as_str(), labels, *value))
        })
    }

    /// The answer of `query` for `series`, if any.
    pub fn get(&self, query: &str, series: &SeriesLabels) -> Option<f64> {
        self.0.get(query)?.get(series).copied()
    }
}

/// Serialized as `{query id: [[labels, value], ...]}`: JSON object keys must
/// be strings, and a series is a label map.
impl Serialize for Answers {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_map(
            self.0
                .iter()
                .map(|(query, series)| (query, series.iter().collect::<Vec<_>>())),
        )
    }
}

impl<'de> Deserialize<'de> for Answers {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let per_query = BTreeMap::<String, Vec<(SeriesLabels, f64)>>::deserialize(deserializer)?;
        Ok(Answers(
            per_query
                .into_iter()
                .map(|(query, pairs)| (query, pairs.into_iter().collect()))
                .collect(),
        ))
    }
}

/// `name{a="1",b="2"}`: a series as PromQL writes it, `__name__` in front.
pub fn format_series(labels: &SeriesLabels) -> String {
    let name = labels.get("__name__").map(String::as_str).unwrap_or("");
    let rest: Vec<String> = labels
        .iter()
        .filter(|(label, _)| label.as_str() != "__name__")
        .map(|(label, value)| format!("{label}={value:?}"))
        .collect();
    format!("{name}{{{}}}", rest.join(","))
}

/// What an engine installed for one arm.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlanSummary {
    /// The engine's own plan text.
    pub text: String,
    /// The kind of each node, such as `scan` or `sum`.
    pub node_kinds: Vec<String>,
    /// Outputs the arm stores between evaluations (views, sketches).
    pub stored_outputs: Vec<String>,
    /// Rules of a translating engine whose answers differ from the plan's
    /// guarantee, such as `quantileDD for Kll at node 3`.
    #[serde(default)]
    pub substitutions: Vec<String>,
    /// Shared query-time nodes the engine recomputes for each reader, such
    /// as `node 4 for nodes 6, 7`.
    #[serde(default)]
    pub sharing_lost: Vec<String>,
}

/// The engine's own predicted cost of an arm, recorded in each
/// [`crate::harness::records::ArmResult`] beside the measured cost so a sweep can
/// rank arms by both ([`crate::harness::sweep::ranking_agreement`]).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PredictedCost {
    /// In the engine's cost units per second of data (the Planner: cost model 1).
    pub engine_cost_per_second: f64,
}

/// Bytes an arm holds.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Footprint {
    /// Bytes of stored outputs (views, sketches).
    pub view_bytes: u64,
    /// Bytes of raw samples kept.
    pub raw_retained_bytes: u64,
    /// Peak bytes during the run, when the engine can tell.
    pub peak_bytes: Option<u64>,
}

/// What the harness measured over a run, per second of data, for
/// [`InstalledArm::price`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MeasuredUsage {
    pub ingest_cpu_ns_per_second: f64,
    pub query_cpu_ns_per_second: f64,
    /// Bytes the arm holds after the run: stored outputs (views, sketches)
    /// plus raw samples kept, [`Footprint::view_bytes`] +
    /// [`Footprint::raw_retained_bytes`].
    pub held_bytes: u64,
}

/// One node's own CPU per batch, from the per-operator timing hook (the
/// executor times each operator per batch).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeProfile {
    pub node: String,
    /// The node's own CPU in each batch, in ns. A node shared by two
    /// consumers is timed once per batch.
    pub cpu_ns_per_batch: Vec<u64>,
}

/// An engine whose cost constants the harness can calibrate.
pub trait Calibratable {
    /// What to measure: one target per constant and operator family.
    fn cost_targets(&self) -> Vec<CostTarget>;
    /// The harness pins, warms up and times each call; the closure returns the
    /// units it processed.
    #[allow(clippy::type_complexity)]
    fn prepare_cost_target(
        &mut self,
        target: &CostTarget,
        size: u64,
    ) -> Result<Box<dyn FnMut() -> Result<u64, EngineError>>, EngineError>;
    /// The units the engine's own cost model charges `target.constant` at `size`.
    fn charged_units(&self, target: &CostTarget, size: u64) -> f64;
}

/// One calibration target.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CostTarget {
    /// Opaque to the harness; the engine maps it back to its operator.
    pub key: serde_json::Value,
    /// The name of the engine's own cost constant this target measures, such
    /// as `ns_per_unit`; [`Calibratable::charged_units`] gives the units the
    /// engine's cost model charges it.
    pub constant: String,
    /// What one unit is, such as `samples`.
    pub unit: String,
    /// The sizes to run, in units.
    pub sizes: Vec<u64>,
}

/// An engine failure, with the engine's own message.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct EngineError(pub String);
