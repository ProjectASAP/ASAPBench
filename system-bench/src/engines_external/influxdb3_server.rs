//! An InfluxDB 3 Core server as an engine under test, used the way an
//! InfluxDB user runs periodic queries. An arm has no plan file: its
//! variant name says how its queries run ([`Mode`]):
//!
//! - `influxdb3.native`: each query's PromQL text is translated by
//!   [`super::influxdb3_query`] into one InfluxDB SQL query over the raw rows,
//!   computed at query time, exactly.
//! - `influxdb3.downsampled`: each query with an exact downsample reads a
//!   table that the processing engine fills at ingest: the plugin
//!   `influxdb3_downsample.py` (copied into the server's plugin directory by
//!   `scripts/extbench-up-influxdb3.sh`) behind a request trigger, called
//!   after each chunk is written with the SQL that downsamples it. A
//!   scheduled trigger would run on wall-clock time, and the harness replays
//!   data time faster than that, so the adapter calls the plugin at each data
//!   time boundary instead; its work is ingest work. Quantiles have no exact
//!   downsample and run as in native.
//! - `influxdb3.approximate`: quantiles with `approx_percentile_cont`
//!   (t-digest) at query time, recorded as substitutions; the other queries
//!   run as in native.
//!
//! A downsampled or approximate arm in which every query would run as in
//! native is refused at install: its cell would repeat the native one.
//!
//! Data: one table per metric, one tag per label, the float field `value`,
//! written as line protocol with ms timestamps; a write returns after the
//! server's WAL flush, so the rows are queryable when the ingest step ends.
//! Answers are keyed by their labels without `__name__` (every accepted
//! query is a function or an aggregation).
//!
//! Installs: InfluxDB 3 Core holds at most 5 databases, so the engine holds
//! one install at a time ([`EngineUnderTest::holds_one_install_at_a_time`]),
//! each in a fresh database `bench_<pid>_<n>`, deleted (hard, now) when the
//! arm is dropped.
//!
//! CPU and memory: the server's cgroup, read over SSH or on this host.
//! InfluxDB reports no per-query CPU, so [`StepReport`] carries each query
//! request's wall time only. Footprint: the Parquet files of the database
//! (`system.parquet_files`); rows still in the write buffer are not counted.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use aqpbm_core::harness::cgroup::CgroupSource;
use aqpbm_core::harness::engine::{
    Answers, ArmSpec, CpuAccounting, EngineDescription, EngineError, EngineUnderTest, Footprint,
    InstalledArm, PlanSummary, QueryLanguage, SampleChunk, SeriesLabels, StepReport, WorkloadSpec,
};
use aqpbm_core::harness::protocol::Protocol;
use serde_json::{json, Value};

use super::influxdb3_query::{
    bucket_fields, bucket_keys, downsample_of, downsample_sql, downsampled_sql, parse, parse_csv,
    parse_float, push_line, query_time_sql, Downsample, Mode, QueryShape, RangeFunction,
};
use super::server_cgroup::ServerCgroupOptions;

/// The plugin file the downsampled arms' trigger runs, in the server's
/// plugin directory.
pub const PLUGIN_FILE: &str = "sketch_bench_downsample.py";
/// Its source, which `scripts/extbench-up-influxdb3.sh` copies there.
pub const PLUGIN_SOURCE: &str = include_str!("influxdb3_downsample.py");
/// At most this many lines in one write request (the server takes up to
/// 10 MB per request by default).
const LINES_PER_WRITE: usize = 50_000;

/// How to reach the server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InfluxDb3Server {
    /// The HTTP interface, e.g. `http://10.0.0.1:8181`.
    pub url: String,
    /// Where the server's cgroup is read; `None`: no CPU or memory is read.
    pub cgroup: Option<CgroupSource>,
    /// How long one request may take, e.g. 600 s.
    pub request_timeout: Duration,
}

#[derive(Clone)]
struct Http {
    agent: ureq::Agent,
    url: String,
}

impl Http {
    fn new(server: &InfluxDb3Server) -> Http {
        Http {
            agent: ureq::AgentBuilder::new()
                .timeout_connect(Duration::from_secs(5))
                .timeout(server.request_timeout)
                .build(),
            url: server.url.trim_end_matches('/').to_string(),
        }
    }

    fn answer(
        &self,
        what: &str,
        sent: Result<ureq::Response, ureq::Error>,
    ) -> Result<String, EngineError> {
        match sent {
            Ok(response) => {
                let mut text = String::new();
                std::io::Read::read_to_string(&mut response.into_reader(), &mut text)
                    .map_err(|error| EngineError(format!("{what}: reading the answer: {error}")))?;
                Ok(text)
            }
            Err(ureq::Error::Status(code, response)) => {
                let text = response.into_string().unwrap_or_default();
                Err(EngineError(format!(
                    "{what}: InfluxDB answered {code}: {}",
                    text.trim_end()
                )))
            }
            Err(error) => Err(EngineError(format!(
                "{what}: InfluxDB at {}: {error}",
                self.url
            ))),
        }
    }

    fn get(&self, path: &str) -> Result<String, EngineError> {
        let sent = self.agent.get(&format!("{}{path}", self.url)).call();
        self.answer(path, sent)
    }

    fn post_json(&self, path: &str, body: &Value) -> Result<String, EngineError> {
        let sent = self
            .agent
            .post(&format!("{}{path}", self.url))
            .set("Content-Type", "application/json")
            .send_string(&body.to_string());
        self.answer(path, sent)
    }

    fn delete(&self, path_and_query: &str) -> Result<String, EngineError> {
        let sent = self
            .agent
            .delete(&format!("{}{path_and_query}", self.url))
            .call();
        self.answer(path_and_query, sent)
    }

    /// Runs `sql` in `database`; its answer as CSV rows (a header first,
    /// or nothing for no rows).
    fn query(&self, database: &str, sql: &str) -> Result<Vec<Vec<String>>, EngineError> {
        let text = self.post_json(
            "/api/v3/query_sql",
            &json!({"db": database, "q": sql, "format": "csv"}),
        )?;
        parse_csv(&text).map_err(|error| EngineError(format!("answer of '{sql}': {error}")))
    }

    fn write(&self, database: &str, lines: &str) -> Result<(), EngineError> {
        let sent = self
            .agent
            .post(&format!("{}/api/v3/write_lp", self.url))
            .query("db", database)
            .query("precision", "millisecond")
            .set("Content-Type", "text/plain; charset=utf-8")
            .send_string(lines);
        self.answer("write", sent).map(|_| ())
    }
}

/// An InfluxDB 3 server; see the module docs.
pub struct InfluxDb3Engine {
    server: InfluxDb3Server,
    http: Http,
    description: EngineDescription,
    database_prefix: String,
}

/// Installs made by this process: numbers each install's database.
static INSTALL_COUNT: AtomicU64 = AtomicU64::new(0);

impl InfluxDb3Engine {
    /// Connects to the server and reads its version. A database of an
    /// earlier run (`bench_*`) is refused: its data and background work
    /// would be charged to this run.
    pub fn new(server: InfluxDb3Server) -> Result<InfluxDb3Engine, EngineError> {
        let http = Http::new(&server);
        let ping: Value = serde_json::from_str(&http.get("/ping")?)
            .map_err(|error| EngineError(format!("/ping: {error}")))?;
        let field = |name: &str| ping[name].as_str().unwrap_or("?").to_string();
        let databases = http.get("/api/v3/configure/database?format=csv")?;
        let leftovers: Vec<&str> = databases
            .lines()
            .skip(1)
            .filter(|name| name.starts_with("bench_"))
            .collect();
        if !leftovers.is_empty() {
            return Err(EngineError(format!(
                "the server holds databases of an earlier run: {}; start it from an empty data dir",
                leftovers.join(", ")
            )));
        }
        let description = EngineDescription {
            id: "influxdb3".into(),
            version: format!(
                "{} {} ({})",
                field("product_name"),
                field("version"),
                field("revision")
            ),
            version_dirty: false,
            build_profile: "default server settings".into(),
        };
        Ok(InfluxDb3Engine {
            database_prefix: format!("bench_{}", std::process::id()),
            server,
            http,
            description,
        })
    }
}

/// How one query of an arm runs.
#[derive(Debug, Clone)]
enum Way {
    QueryTime { approximate: bool },
    Downsampled(Downsample),
}

#[derive(Debug, Clone)]
struct ArmQuery {
    id: String,
    text: String,
    shape: QueryShape,
    way: Way,
    asked_from_ms: Option<i64>,
}

fn gcd(a: u64, b: u64) -> u64 {
    if b == 0 {
        a
    } else {
        gcd(b, a % b)
    }
}

/// The arm's queries and how each runs in `mode`; refuses a query outside
/// the accepted shapes and an arm in which nothing differs from native.
fn arm_queries(workload: &WorkloadSpec, mode: Mode) -> Result<Vec<ArmQuery>, EngineError> {
    let mut queries = Vec::new();
    for query in &workload.queries {
        let text = query.text_in(QueryLanguage::PromQl).ok_or_else(|| {
            EngineError(format!("query {}: no PromQL text to translate", query.id))
        })?;
        let shape = parse(text).map_err(|error| {
            EngineError(format!(
                "query {}: no InfluxDB translation: {error}",
                query.id
            ))
        })?;
        if shape.range_ms != query.window_ms {
            return Err(EngineError(format!(
                "query {}: its range is {} ms but its window is {} ms",
                query.id, shape.range_ms, query.window_ms
            )));
        }
        let quantile = matches!(shape.function, RangeFunction::Quantile(_));
        let way = match mode {
            Mode::Native => Way::QueryTime { approximate: false },
            Mode::Approximate => Way::QueryTime {
                approximate: quantile,
            },
            Mode::Downsampled => {
                let bucket_ms = gcd(query.window_ms, query.evaluation_interval_ms);
                let data_start_ms = workload.data_start_ms().unwrap_or(0);
                if data_start_ms.rem_euclid(bucket_ms as i64) != 0 {
                    return Err(EngineError(format!(
                        "query {}: buckets of {bucket_ms} ms do not divide the data start ({data_start_ms} ms)",
                        query.id
                    )));
                }
                match downsample_of(&shape, &query.id, bucket_ms) {
                    Some(downsample) => Way::Downsampled(downsample),
                    None => Way::QueryTime { approximate: false },
                }
            }
        };
        queries.push(ArmQuery {
            id: query.id.clone(),
            text: text.to_string(),
            shape,
            way,
            asked_from_ms: workload.asked_from_ms(query),
        });
    }
    let differs = |query: &ArmQuery| {
        matches!(
            query.way,
            Way::Downsampled(_) | Way::QueryTime { approximate: true }
        )
    };
    match mode {
        Mode::Native => {}
        Mode::Downsampled if !queries.iter().any(differs) => {
            return Err(EngineError(
                "no query of this workload has an exact InfluxDB downsample (quantiles are not \
                 decomposable into buckets): every query would run as in influxdb3.native"
                    .into(),
            ))
        }
        Mode::Approximate if !queries.iter().any(differs) => {
            return Err(EngineError(
                "no query of this workload has an approximate InfluxDB function (only quantiles \
                 do: approx_percentile_cont): every query would run as in influxdb3.native"
                    .into(),
            ))
        }
        _ => {}
    }
    Ok(queries)
}

impl EngineUnderTest for InfluxDb3Engine {
    fn description(&self) -> EngineDescription {
        self.description.clone()
    }

    fn cpu_accounting(&self) -> CpuAccounting {
        match &self.server.cgroup {
            Some(source) => CpuAccounting::Cgroup(source.clone()),
            None => CpuAccounting::NotMeasured,
        }
    }

    fn holds_one_install_at_a_time(&self) -> bool {
        true
    }

    fn install(
        &self,
        workload: &WorkloadSpec,
        arm: &ArmSpec,
    ) -> Result<Box<dyn InstalledArm>, EngineError> {
        let mode = arm
            .engine_options
            .get("influxdb3_mode")
            .and_then(Value::as_str)
            .map(|name| format!("influxdb3.{name}"))
            .as_deref()
            .or(Some(arm.name.as_str()))
            .and_then(Mode::of_variant)
            .ok_or_else(|| {
                EngineError(format!(
                    "arm {}: name one of influxdb3.native, influxdb3.downsampled and \
                     influxdb3.approximate (or set engine_options.influxdb3_mode)",
                    arm.name
                ))
            })?;
        let queries = arm_queries(workload, mode)?;
        let metrics: BTreeSet<String> = queries.iter().map(|q| q.shape.metric.clone()).collect();
        let database = format!(
            "{}_{}",
            self.database_prefix,
            INSTALL_COUNT.fetch_add(1, Ordering::Relaxed)
        );
        self.http
            .post_json("/api/v3/configure/database", &json!({ "db": database }))?;
        let mut installed = InfluxDb3Arm {
            http: self.http.clone(),
            trigger: None,
            tags: metrics
                .iter()
                .map(|m| (m.clone(), BTreeSet::new()))
                .collect(),
            written_metrics: BTreeSet::new(),
            downsampled_tags: BTreeMap::new(),
            previous_chunk_end_ms: None,
            summary: summary(&queries, mode),
            queries,
            database,
        };
        if mode == Mode::Downsampled {
            let trigger = format!("{}_downsample", installed.database);
            self.http.post_json(
                "/api/v3/configure/processing_engine_trigger",
                &json!({
                    "db": installed.database,
                    "plugin_filename": PLUGIN_FILE,
                    "trigger_name": trigger,
                    "trigger_specification": format!("request:{trigger}"),
                    "trigger_settings": {"run_async": false, "error_behavior": "log"},
                    "disabled": false,
                }),
            )?;
            installed.trigger = Some(trigger);
        }
        Ok(Box::new(installed))
    }
}

fn summary(queries: &[ArmQuery], mode: Mode) -> PlanSummary {
    let mut text = format!("InfluxDB 3, {mode:?}\n");
    let mut substitutions = Vec::new();
    let mut stored_outputs = Vec::new();
    let mut node_kinds = Vec::new();
    for query in queries {
        let way = match &query.way {
            Way::QueryTime { approximate: false } => "SQL at query time, exact".to_string(),
            Way::QueryTime { approximate: true } => {
                substitutions.push(format!(
                    "approx_percentile_cont (t-digest, 100 centroids) for quantile_over_time at query {}",
                    query.id
                ));
                "SQL at query time, approx_percentile_cont".to_string()
            }
            Way::Downsampled(downsample) => {
                stored_outputs.push(downsample.table.clone());
                format!(
                    "processing-engine downsample into {} ({} ms buckets), exact",
                    downsample.table, downsample.bucket_ms
                )
            }
        };
        node_kinds.push(
            match &query.way {
                Way::QueryTime { approximate: false } => "QueryTime",
                Way::QueryTime { approximate: true } => "QueryTimeApproximate",
                Way::Downsampled(_) => "Downsampled",
            }
            .to_string(),
        );
        let _ = std::fmt::Write::write_fmt(
            &mut text,
            format_args!("{}: {} -> {way}\n", query.id, query.text),
        );
    }
    PlanSummary {
        text,
        node_kinds,
        stored_outputs,
        substitutions,
        sharing_lost: Vec::new(),
    }
}

/// One installed arm: its database and the queries it answers.
struct InfluxDb3Arm {
    http: Http,
    database: String,
    trigger: Option<String>,
    queries: Vec<ArmQuery>,
    /// Per metric the arm reads: the tag columns its rows carry so far.
    tags: BTreeMap<String, BTreeSet<String>>,
    /// The metrics with at least one row written (their table exists).
    written_metrics: BTreeSet<String>,
    /// Per downsampled table written so far: the tags its rows carry.
    downsampled_tags: BTreeMap<String, BTreeSet<String>>,
    previous_chunk_end_ms: Option<i64>,
    summary: PlanSummary,
}

impl Drop for InfluxDb3Arm {
    fn drop(&mut self) {
        // Best effort: a server that is gone keeps nothing anyway.
        if let Some(trigger) = &self.trigger {
            let _ = self.http.delete(&format!(
                "/api/v3/configure/processing_engine_trigger?db={}&trigger_name={trigger}&force=true",
                self.database
            ));
        }
        let _ = self.http.delete(&format!(
            "/api/v3/configure/database?db={}&hard_delete_at=now",
            self.database
        ));
    }
}

impl InfluxDb3Arm {
    fn tags_of(&self, metric: &str) -> Vec<String> {
        self.tags
            .get(metric)
            .map(|tags| tags.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// Calls the downsampling plugin for the rows of `(from_ms, to_ms]` of
    /// the metrics in `written`.
    fn downsample(
        &mut self,
        trigger: &str,
        written: &BTreeSet<String>,
        from_ms: i64,
        to_ms: i64,
    ) -> Result<(), EngineError> {
        let mut jobs = Vec::new();
        for query in &self.queries {
            let Way::Downsampled(downsample) = &query.way else {
                continue;
            };
            if !written.contains(&query.shape.metric) {
                continue;
            }
            if to_ms.rem_euclid(downsample.bucket_ms as i64) != 0 {
                return Err(EngineError(format!(
                    "query {}: a chunk ends at {to_ms} ms, inside a bucket of {} ms",
                    query.id, downsample.bucket_ms
                )));
            }
            let tags = self.tags_of(&query.shape.metric);
            let fields: Vec<Value> = bucket_fields(query.shape.function)
                .into_iter()
                .map(|(name, integer)| json!([name, integer]))
                .collect();
            jobs.push(json!({
                "sql": downsample_sql(&query.shape, downsample, &tags, from_ms, to_ms),
                "table": downsample.table,
                "keys": bucket_keys(&query.shape, downsample, &tags),
                "fields": fields,
            }));
        }
        if jobs.is_empty() {
            return Ok(());
        }
        let answer = self.http.post_json(
            &format!("/api/v3/engine/{trigger}"),
            &json!({ "jobs": jobs }),
        )?;
        let answer: Value = serde_json::from_str(&answer).map_err(|error| {
            EngineError(format!(
                "the downsampling plugin answered '{answer}': {error}"
            ))
        })?;
        let Some(tables) = answer["tables"].as_object() else {
            return Err(EngineError(format!(
                "the downsampling plugin failed: {answer}"
            )));
        };
        for (table, written) in tables {
            if written["rows"].as_u64().unwrap_or(0) == 0 {
                continue;
            }
            let tags = self.downsampled_tags.entry(table.clone()).or_default();
            for tag in written["tags"].as_array().into_iter().flatten() {
                if let Some(tag) = tag.as_str() {
                    tags.insert(tag.to_string());
                }
            }
        }
        Ok(())
    }
}

impl InstalledArm for InfluxDb3Arm {
    fn plan_summary(&self) -> PlanSummary {
        self.summary.clone()
    }

    fn ingest(&mut self, chunk: &SampleChunk) -> Result<StepReport, EngineError> {
        // Every line is built (and every sample checked) before any write,
        // so a refused chunk writes nothing.
        let mut lines: BTreeMap<&str, (String, usize)> = BTreeMap::new();
        let mut first_ts_ms: Option<i64> = None;
        for sample in &chunk.samples {
            let Some(metric) = sample.labels.get("__name__") else {
                continue;
            };
            let Some(known) = self.tags.get_mut(metric) else {
                continue;
            };
            if sample.ts_ms <= 0 {
                return Err(EngineError(format!(
                    "a sample at {} ms: timestamps must be after 0",
                    sample.ts_ms
                )));
            }
            first_ts_ms = Some(first_ts_ms.map_or(sample.ts_ms, |t| t.min(sample.ts_ms)));
            let mut tags: Vec<(&str, &str)> = Vec::with_capacity(sample.labels.len());
            for (key, value) in sample.labels.iter() {
                if key == "__name__" || value.is_empty() {
                    continue;
                }
                if key == "time" || key == "value" {
                    return Err(EngineError(format!(
                        "metric {metric} has a label named {key}, a column name of InfluxDB's table"
                    )));
                }
                if !known.contains(key) {
                    known.insert(key.clone());
                }
                tags.push((key, value));
            }
            let (text, count) = lines.entry(metric.as_str()).or_default();
            push_line(text, metric, &tags, sample.value, sample.ts_ms).map_err(EngineError)?;
            *count += 1;
        }
        let mut written = BTreeSet::new();
        for (metric, (text, count)) in &lines {
            if *count <= LINES_PER_WRITE {
                self.http.write(&self.database, text)?;
            } else {
                let all: Vec<&str> = text.lines().collect();
                for part in all.chunks(LINES_PER_WRITE) {
                    let mut body = part.join("\n");
                    body.push('\n');
                    self.http.write(&self.database, &body)?;
                }
            }
            written.insert(metric.to_string());
            self.written_metrics.insert(metric.to_string());
        }
        let from_ms = self
            .previous_chunk_end_ms
            .or(first_ts_ms.map(|t| t - 1))
            .unwrap_or(chunk.end_ms);
        self.previous_chunk_end_ms = Some(chunk.end_ms);
        if let Some(trigger) = self.trigger.clone() {
            self.downsample(&trigger, &written, from_ms, chunk.end_ms)?;
        }
        Ok(StepReport::default())
    }

    fn evaluate(&mut self, at_ms: i64) -> Result<(Answers, StepReport), EngineError> {
        let mut answers = BTreeMap::new();
        let mut report = StepReport::default();
        for query in &self.queries {
            if query.asked_from_ms.is_some_and(|from_ms| at_ms < from_ms) {
                continue;
            }
            let sql = match &query.way {
                Way::QueryTime { approximate } => {
                    if !self.written_metrics.contains(&query.shape.metric) {
                        answers.insert(query.id.clone(), BTreeMap::new());
                        continue;
                    }
                    query_time_sql(
                        &query.shape,
                        &self.tags_of(&query.shape.metric),
                        at_ms,
                        *approximate,
                    )
                }
                Way::Downsampled(downsample) => {
                    let Some(written_tags) = self.downsampled_tags.get(&downsample.table) else {
                        answers.insert(query.id.clone(), BTreeMap::new());
                        continue;
                    };
                    let keys: Vec<String> =
                        bucket_keys(&query.shape, downsample, &self.tags_of(&query.shape.metric))
                            .into_iter()
                            .filter(|key| written_tags.contains(key))
                            .collect();
                    downsampled_sql(&query.shape, downsample, &keys, at_ms)
                }
            };
            let started = Instant::now();
            let rows = self.http.query(&self.database, &sql)?;
            report
                .query_wall_ns
                .insert(query.id.clone(), started.elapsed().as_nanos() as u64);
            answers.insert(
                query.id.clone(),
                answer_of(&rows).map_err(|e| EngineError(format!("query {}: {e}", query.id)))?,
            );
        }
        Ok((Answers(answers), report))
    }

    fn footprint(&self) -> Result<Footprint, EngineError> {
        let rows = self.http.query(
            &self.database,
            "SELECT table_name, CAST(sum(size_bytes) AS BIGINT) AS bytes FROM system.parquet_files \
             GROUP BY table_name",
        )?;
        let mut footprint = Footprint::default();
        for row in rows.iter().skip(1) {
            let [table, bytes] = row.as_slice() else {
                return Err(EngineError(format!("unexpected parquet_files row {row:?}")));
            };
            let bytes: u64 = bytes
                .parse()
                .map_err(|_| EngineError(format!("unexpected parquet_files row {row:?}")))?;
            if self.downsampled_tags.contains_key(table) {
                footprint.view_bytes += bytes;
            } else if self.tags.contains_key(table) {
                footprint.raw_retained_bytes += bytes;
            }
        }
        Ok(footprint)
    }
}

/// The rows of one answer (a header, label columns, `value` last) as series
/// and values; an empty label cell is no label.
fn answer_of(rows: &[Vec<String>]) -> Result<BTreeMap<SeriesLabels, f64>, String> {
    let Some((header, rows)) = rows.split_first() else {
        return Ok(BTreeMap::new());
    };
    if header.last().map(String::as_str) != Some("value") {
        return Err(format!("the answer's last column is not value: {header:?}"));
    }
    let mut series = BTreeMap::new();
    for row in rows {
        if row.len() != header.len() {
            return Err(format!("row {row:?} does not match the header {header:?}"));
        }
        let (value, labels) = row.split_last().expect("at least the value");
        let key: SeriesLabels = header
            .iter()
            .zip(labels)
            .filter(|(_, value)| !value.is_empty())
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect();
        let value = if value.is_empty() {
            f64::NAN
        } else {
            parse_float(value).ok_or_else(|| format!("value '{value}' is not a number"))?
        };
        if series.insert(key.clone(), value).is_some() {
            return Err(format!("two rows for the series {key:?}"));
        }
    }
    Ok(series)
}

#[derive(clap::Args, Debug, Clone)]
pub struct InfluxDb3Options {
    /// The InfluxDB 3 server's HTTP interface, e.g. `http://10.0.0.1:8181`
    /// (engine `influxdb3`).
    #[arg(long)]
    pub influxdb3_url: Option<String>,
    /// How long one InfluxDB 3 request may take, in seconds.
    #[arg(long, default_value_t = 600)]
    pub influxdb3_request_timeout_seconds: u64,
    #[command(flatten)]
    pub cgroup: ServerCgroupOptions,
}

pub fn periodic_queries(
    matches: &clap::ArgMatches,
    _: &Protocol,
) -> anyhow::Result<Box<dyn EngineUnderTest>> {
    for (id, flag) in [
        ("speed", "--speed"),
        (
            "victoriametrics_restart_command",
            "--victoriametrics-restart-command",
        ),
        (
            "asapquery_backend_restart_command",
            "--asapquery-backend-restart-command",
        ),
    ] {
        if matches!(matches.try_get_raw(id), Ok(Some(_))) {
            anyhow::bail!("{flag} is not for engine influxdb3");
        }
    }
    let options = <InfluxDb3Options as clap::FromArgMatches>::from_arg_matches(matches)?;
    let Some(url) = options.influxdb3_url else {
        anyhow::bail!("engine influxdb3 needs --influxdb3-url");
    };
    Ok(Box::new(InfluxDb3Engine::new(InfluxDb3Server {
        url,
        cgroup: options.cgroup.source(),
        request_timeout: Duration::from_secs(options.influxdb3_request_timeout_seconds),
    })?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use aqpbm_core::harness::engine::{QueryText, WorkloadQuery};

    fn workload(texts: &[&str]) -> WorkloadSpec {
        WorkloadSpec::periodic(
            "w".into(),
            texts
                .iter()
                .enumerate()
                .map(|(i, text)| WorkloadQuery {
                    id: format!("q{}", i + 1),
                    texts: vec![QueryText {
                        language: QueryLanguage::PromQl,
                        text: text.to_string(),
                        dialect: None,
                    }],
                    window_ms: 60_000,
                    evaluation_interval_ms: 10_000,
                    truth: None,
                    threshold: None,
                    unit: None,
                    accuracy_metric: None,
                })
                .collect(),
            vec![],
        )
    }

    #[test]
    fn variants_that_change_nothing_are_refused() {
        let quantiles = workload(&["quantile_over_time(0.99, latency[1m])"]);
        assert!(arm_queries(&quantiles, Mode::Native).is_ok());
        assert!(arm_queries(&quantiles, Mode::Approximate).is_ok());
        let error = arm_queries(&quantiles, Mode::Downsampled).unwrap_err();
        assert!(error.0.contains("not decomposable"), "{error:?}");
        let rates = workload(&["sum by (job) (rate(requests_total[1m]))"]);
        assert!(arm_queries(&rates, Mode::Downsampled).is_ok());
        let error = arm_queries(&rates, Mode::Approximate).unwrap_err();
        assert!(error.0.contains("approx_percentile_cont"), "{error:?}");
    }

    #[test]
    fn joint_mixes_ways_and_records_substitutions() {
        let joint = workload(&[
            "quantile_over_time(0.99, latency[1m])",
            "max_over_time(latency[1m])",
            "sum by (job) (rate(requests_total[1m]))",
        ]);
        let queries = arm_queries(&joint, Mode::Downsampled).unwrap();
        assert!(matches!(
            queries[0].way,
            Way::QueryTime { approximate: false }
        ));
        assert!(matches!(&queries[1].way, Way::Downsampled(d) if d.bucket_ms == 10_000));
        let downsampled = summary(&queries, Mode::Downsampled);
        assert!(downsampled.substitutions.is_empty());
        assert_eq!(
            downsampled.stored_outputs,
            vec!["downsampled_q2", "downsampled_q3"]
        );
        let queries = arm_queries(&joint, Mode::Approximate).unwrap();
        let approximate = summary(&queries, Mode::Approximate);
        assert_eq!(approximate.substitutions.len(), 1);
        assert!(approximate.substitutions[0].ends_with("query q1"));
    }

    #[test]
    fn a_range_other_than_the_window_is_refused() {
        let error =
            arm_queries(&workload(&["max_over_time(latency[2m])"]), Mode::Native).unwrap_err();
        assert!(error.0.contains("window"), "{error:?}");
        let error = arm_queries(&workload(&["irate(x[1m])"]), Mode::Native).unwrap_err();
        assert!(error.0.contains("no InfluxDB translation"), "{error:?}");
    }

    #[test]
    fn answers_key_by_their_label_columns() {
        let rows = parse_csv("instance,job,value\ni1,a,1.5\n,b,NaN\n").unwrap();
        let answer = answer_of(&rows).unwrap();
        let first: SeriesLabels = [("instance", "i1"), ("job", "a")]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        assert_eq!(answer[&first], 1.5);
        let second: SeriesLabels = [("job".to_string(), "b".to_string())].into_iter().collect();
        assert!(answer[&second].is_nan());
        assert!(answer_of(&[]).unwrap().is_empty());
    }
}
