//! A single-node VictoriaMetrics server as an engine under test. An arm with
//! a plan file is translated by [`super::victoriametrics::translate`], its
//! stream aggregation loaded into the server, its data fed in real time with
//! wall-clock timestamps, and its queries run over HTTP. An arm without one
//! is the server used the normal way: its data written by Remote Write with
//! the data's own timestamps, as fast as the server accepts, and each
//! query's MetricsQL or PromQL text asked as written; the workload's
//! metrics are deleted when it installs and when it is dropped. The rest of
//! these notes are about arms with a plan file.
//!
//! Stream aggregation runs on wall-clock time (see the capability README's
//! run contract), so an arm maps data time to wall time by an offset: a
//! sample at data time `ts` is sent with timestamp `ts + offset`, and an
//! evaluation at data time `t` queries `t + offset`. The offset is a whole
//! number of every window width and of the evaluation interval, so window
//! ends stay window ends. Example: windows of 10 s, evaluations every 10 s,
//! data from 0 ms, installed at wall time 1,794,932,831.4 s: offset
//! 1,794,932,840,000 ms, and the sample at data time 5,000 ms is sent with
//! timestamp 1,794,932,845,000 at wall time 1,794,932,840.5 s (the slice
//! `(4 s, 5 s]` sent 4.5 s early: `h` = 4.5 s).
//!
//! Feeding: each refresh chunk is cut into 1 s slices, and each slice is
//! sent a lead early: `max(1 s, h)`, `h = (w − 1 s) / 2` the narrowest
//! window's read shift. Every sample still lands in its own window (the
//! lead stays below the width), and a sample lags behind the wall clock
//! (which delays the server's flush by the lag) only when the harness's own
//! work between two chunks (the evaluation, the idle probe) takes longer
//! than the gap to the next chunk's first sample; the flush-lag check below
//! catches that. A slice that reaches the server less than 100 ms before
//! its window's end fails the step. The ingest of the chunk ending at `t`
//! then waits until `t`, then until every stream aggregation flushed once
//! for each of its ticks in the chunk (failing if that lags by `h` or more,
//! or if the server dropped a late sample), and makes the new rows
//! searchable, so this work is ingest CPU and an evaluation runs only its
//! queries. An arm that reads counters starts its data at least 10 minutes
//! plus its longest range after the previous arm's newest sample, so
//! MetricsQL's look-back for the sample before a range (`rate`, `increase`)
//! never reaches another arm's data; other arms start right away, since a
//! window rollup reads only its window, which holds only the arm's own data. One arm at a time per engine: the server's stream-aggregation
//! config is one file, and wall-clock data cannot be replayed into a second
//! arm, so run the engine with no warm-up and one measured run.
//!
//! Series: an answer is keyed by its labels without `__name__`, as PromQL
//! drops it in every function and aggregation; a bare selector's answer
//! keeps it (as the other engines key their answers).
//!
//! CPU: the server runs in its own cgroup, read over SSH or on this host, the
//! same way the server's `-streamAggr.config` file is replaced; without a
//! cgroup the harness reads no CPU or memory, and an arm with a plan file is
//! refused. VictoriaMetrics keeps no per-query CPU counter, so [`StepReport`]
//! carries none, only each query request's wall time as the client saw it.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use aqpbm_core::harness::cgroup::CgroupSource;
use aqpbm_core::harness::data::Sample;
use aqpbm_core::harness::engine::{
    Answers, ArmSpec, CpuAccounting, EngineDescription, EngineError, EngineUnderTest, Footprint,
    InstalledArm, PlanSummary, QueryLanguage, Request, RequestError, RequestExchange,
    RequestSender, SampleChunk, SampleWriter, SeriesLabels, SeriesRegions, StepReport,
    TransferredBytes, WorkloadSpec,
};
use aqpbm_core::harness::server_machines::{NetworkInterface, ServerComponent};
use serde_json::Value;

use super::plan_file::{PlanFile, PlanOperator, RangeKind, SummaryFamily};
use super::restart_command::restart_and_wait;
use super::server_cgroup::ServerCgroupOptions;
use super::victoriametrics::{
    translate, MetricsQlQuery, StreamAggregation, VictoriaMetricsDeployment,
};
use super::victoriametrics_cluster::ClusterDeployment;
use super::victoriametrics_promql_rates::{request_with_promql_rates, with_promql_rates};
use super::NodeId;
use crate::prometheus_api::query_text_arm::{
    ask_every_query, check_speed, connection_writers, queries_to_ask, replay_batches,
    request_senders, samples_in_time_order, write_chunk, write_samples, ConnectionWriters,
    QueryToAsk, Replay,
};
use crate::prometheus_api::remote_write::{PointerMap, RemoteWriteSampleWriter};
use aqpbm_core::harness::protocol::Protocol;
use aqpbm_core::settings::{milliseconds, settings};

#[derive(Debug, Clone, PartialEq)]
pub enum VictoriaMetricsAddress {
    SingleNode(String),
    Cluster {
        deployment: ClusterDeployment,
        scope: Option<String>,
        ssh_program: String,
    },
}

/// How to reach the server.
#[derive(Debug, Clone, PartialEq)]
pub struct VictoriaMetricsServer {
    pub address: VictoriaMetricsAddress,
    /// Where the server's cgroup is read, e.g. over SSH from `bench@10.0.0.1`;
    /// `None` when the harness reads no CPU or memory.
    pub cgroup: Option<CgroupSource>,
    /// The server's `-streamAggr.config` file on the server host, replaced
    /// for each arm with a plan file through `cgroup`'s host access; such an
    /// arm is refused without it.
    pub stream_aggregation_config: Option<PathBuf>,
    /// How long one request may take, e.g. 600 s.
    pub request_timeout: Duration,
    pub speed: Option<f64>,
    pub write_connections: usize,
}

/// A VictoriaMetrics server; see the module docs.
pub struct VictoriaMetricsEngine {
    query_parameters: Vec<(String, String)>,
    /// Ask for PromQL's extrapolated `rate` and `increase`.
    promql_rates: bool,
    server: VictoriaMetricsServer,
    http: VictoriaMetricsConnection,
    endpoints: Endpoints,
    description: EngineDescription,
    /// Set while an arm is installed.
    arm_installed: Arc<AtomicBool>,
    /// The wall time of the newest sample any arm of this engine sent, in
    /// ms (0 before any).
    newest_sample_wall_ms: Arc<AtomicI64>,
    runs_per_arm: u32,
    installed_once: AtomicBool,
    restart_command: Option<String>,
}

/// Installs so far in this process, for each install's config nonce.
static INSTALLS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub const CLUSTER_REFUSES_PLAN_FILES: &str = "an arm with a plan file loads stream aggregation into the server, which a single-node VictoriaMetrics server runs but the cluster's vminsert does not (it has no -streamAggr.config): run it on a single-node server";

/// How far before a range MetricsQL reads a series for an instant query:
/// its silence interval (5 min) plus the larger of the range and the step
/// (5 min by default), where it finds the sample before the range that
/// `rate` and `increase` start from. An arm's data starts at least this
/// plus its longest range after the previous arm's newest sample, so no arm
/// reads another arm's samples of the same series.
const PREVIOUS_SAMPLE_LOOKBACK_MS: i64 = 600_000;

fn default_query_parameters() -> Vec<(String, String)> {
    vec![("nocache".into(), "1".into())]
}

fn borrowed(parameters: &[(String, String)]) -> Vec<(&str, &str)> {
    parameters
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_str()))
        .collect()
}

impl VictoriaMetricsEngine {
    /// Connects to the server and reads its version.
    pub fn new(server: VictoriaMetricsServer) -> Result<VictoriaMetricsEngine, EngineError> {
        VictoriaMetricsEngine::with_request_senders(server, 1)
    }

    pub fn with_request_senders(
        server: VictoriaMetricsServer,
        request_senders: usize,
    ) -> Result<VictoriaMetricsEngine, EngineError> {
        let (root_url, endpoints, build_profile) = match &server.address {
            VictoriaMetricsAddress::SingleNode(url) => {
                (url.clone(), Endpoints::single_node(url), "single-node")
            }
            VictoriaMetricsAddress::Cluster {
                deployment, scope, ..
            } => {
                let select = deployment
                    .select_for(scope.as_deref())
                    .map_err(EngineError)?;
                (
                    select.url.clone(),
                    Endpoints::cluster(deployment, select),
                    "cluster",
                )
            }
        };
        let inserts = endpoints.inserts.len().max(1);
        let http = VictoriaMetricsConnection::new(
            &root_url,
            server.request_timeout,
            server.write_connections * inserts + request_senders,
        );
        let metrics = ServerMetrics::parse(&http.get("/metrics", &[])?, "");
        let version = metrics
            .app_version
            .ok_or_else(|| EngineError("the server's /metrics has no vm_app_version".into()))?;
        Ok(VictoriaMetricsEngine {
            query_parameters: default_query_parameters(),
            promql_rates: false,
            description: EngineDescription {
                id: "victoriametrics".into(),
                version,
                version_dirty: false,
                build_profile: build_profile.into(),
            },
            server,
            http,
            endpoints,
            arm_installed: Arc::new(AtomicBool::new(false)),
            newest_sample_wall_ms: Arc::new(AtomicI64::new(0)),
            runs_per_arm: 1,
            installed_once: AtomicBool::new(false),
            restart_command: None,
        })
    }

    fn restart_after_the_first_install(&self) -> Result<(), EngineError> {
        if !self.installed_once.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        let Some(command) = self.restart_command.as_deref() else {
            return Ok(());
        };
        restart_and_wait(
            "VictoriaMetrics",
            Some(command),
            Duration::from_secs(settings().restart_ready_timeout_seconds),
            || {
                self.endpoints
                    .component_metrics_urls
                    .iter()
                    .all(|url| self.http.agent.get(url).call().is_ok())
            },
        )
        .inspect_err(|_| self.arm_installed.store(false, Ordering::SeqCst))
    }

    fn install_query_text(
        &self,
        workload: &WorkloadSpec,
    ) -> Result<Box<dyn InstalledArm>, EngineError> {
        let languages = languages_asked(self.promql_rates);
        let mut queries = queries_to_ask(workload, languages)?;
        if self.promql_rates {
            for query in &mut queries {
                query.text = with_promql_rates(&query.text).map_err(EngineError)?;
            }
        }
        if self
            .arm_installed
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Err(EngineError(
                "a VictoriaMetrics arm is already installed: run this engine with --warmup-runs 0 \
                 --runs 1"
                    .into(),
            ));
        }
        self.restart_after_the_first_install()?;
        let mut installed = VictoriaMetricsQueryTextArm {
            query_parameters: self.query_parameters.clone(),
            promql_rates: self.promql_rates,
            agent: self.http.agent.clone(),
            endpoints: self.endpoints.clone(),
            arm_installed: Arc::clone(&self.arm_installed),
            queries,
            metrics: workload.metric_names(),
            data_bytes_at_install: 0,
            replay: self
                .server
                .speed
                .filter(|_| workload.schedule.is_none())
                .map(|speed| Replay::new(speed, data_start_ms(workload))),
            request_timeout: self.server.request_timeout,
            encoders: self
                .endpoints
                .inserts
                .iter()
                .map(|_| connection_writers(self.server.write_connections))
                .collect(),
            routing: None,
            stored_rows_target: None,
        };
        installed.delete_series()?;
        installed.endpoints.force_flush(&installed.agent)?;
        installed.stored_rows_target = installed.endpoints.stored_rows_target(&installed.agent)?;
        installed.data_bytes_at_install = installed.endpoints.data_size_bytes(&installed.agent)?;
        Ok(Box::new(installed))
    }
}

impl EngineUnderTest for VictoriaMetricsEngine {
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

    fn server_components(&self) -> Vec<ServerComponent> {
        match &self.server.address {
            VictoriaMetricsAddress::Cluster {
                deployment,
                ssh_program,
                ..
            } => deployment.server_components(ssh_program),
            VictoriaMetricsAddress::SingleNode(_) => Vec::new(),
        }
    }

    fn network_interfaces(&self) -> Vec<NetworkInterface> {
        match &self.server.address {
            VictoriaMetricsAddress::Cluster {
                deployment,
                ssh_program,
                ..
            } => deployment.network_interfaces(ssh_program),
            VictoriaMetricsAddress::SingleNode(_) => Vec::new(),
        }
    }

    fn install(
        &self,
        workload: &WorkloadSpec,
        arm: &ArmSpec,
    ) -> Result<Box<dyn InstalledArm>, EngineError> {
        let Some(path) = arm.engine_options.get("plan_file").and_then(|p| p.as_str()) else {
            return self.install_query_text(workload);
        };
        if self.endpoints.cluster.is_some() {
            return Err(EngineError(CLUSTER_REFUSES_PLAN_FILES.into()));
        }
        if self.runs_per_arm != 1 {
            return Err(EngineError(
                "an arm with a plan file feeds its data on the wall clock, so it runs once: run \
                 it with --warmup-runs 0 --runs 1"
                    .into(),
            ));
        }
        if self.server.speed.is_some() && workload.schedule.is_none() {
            return Err(EngineError(
                "--speed replays an arm without a plan file; an arm with a plan file is fed in \
                 real time"
                    .into(),
            ));
        }
        let Some(cgroup) = self.server.cgroup.clone() else {
            return Err(EngineError(
                "an arm with a plan file replaces the server's stream-aggregation config through \
                 its cgroup source: it needs --server-cgroup-directory"
                    .into(),
            ));
        };
        let Some(stream_aggregation_config) = self.server.stream_aggregation_config.clone() else {
            return Err(EngineError(
                "an arm with a plan file replaces the server's stream-aggregation config: it \
                 needs the config file (--victoriametrics-stream-aggregation-config)"
                    .into(),
            ));
        };
        let text = std::fs::read_to_string(path)
            .map_err(|error| EngineError(format!("plan file {path}: {error}")))?;
        let plan = PlanFile::from_json(&text)
            .map_err(|error| EngineError(format!("plan file {path}: {error}")))?;
        let query_ids = query_ids_of(&plan, workload)?;
        let deployment =
            translate(&plan).map_err(|error| EngineError(format!("plan file {path}: {error}")))?;
        let interval_ms = evaluation_interval_ms(workload)?;
        check_time_steps(workload, &deployment.queries, interval_ms)?;
        if self
            .arm_installed
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Err(EngineError(
                "a VictoriaMetrics arm is already installed: wall-clock data runs one arm at a \
                 time, so run this engine with --warmup-runs 0 --runs 1"
                    .into(),
            ));
        }
        self.restart_after_the_first_install()?;
        // From here on, dropping the arm unloads its config and frees the engine.
        let mut installed = VictoriaMetricsArm {
            query_parameters: self.query_parameters.clone(),
            http: self.http.clone(),
            cgroup,
            stream_aggregation_config,
            arm_installed: Arc::clone(&self.arm_installed),
            newest_sample_wall_ms: Arc::clone(&self.newest_sample_wall_ms),
            aggregation_name: String::new(),
            flush_counts: (0, BTreeMap::new()),
            queries: query_ids
                .into_iter()
                .zip(&deployment.queries)
                .zip(&plan.roots)
                .map(|((id, query), &root)| RootQuery {
                    asked_from_ms: workload
                        .query(&id)
                        .and_then(|query| workload.asked_from_ms(query)),
                    id,
                    expr: query.expr.clone(),
                    metric_name: answer_metric_name(&plan, root, query),
                })
                .collect(),
            aggregations: deployment.stream_aggregations.clone(),
            offset_ms: 0,
            lead_ms: lead_ms(&deployment.stream_aggregations),
            too_old_at_install: 0,
            data_bytes_at_install: 0,
            summary: plan_summary(&plan, &deployment),
        };
        // Each install names its aggregators, so its config always differs
        // from the last one (a reload with unchanged bytes keeps the old
        // aggregators) and its metrics are told apart from earlier ones.
        installed.aggregation_name = format!(
            "install-{}-{}",
            std::process::id(),
            INSTALLS.fetch_add(1, Ordering::Relaxed)
        );
        let config = deployment.stream_aggregation_config_named(&installed.aggregation_name);
        installed.load_config(&config, deployment.stream_aggregations.len())?;
        installed.http.force_flush()?;
        let metrics = installed.metrics()?;
        installed.too_old_at_install = metrics.too_old_samples;
        installed.data_bytes_at_install = metrics.data_size_bytes;
        let flushes_at_install = metrics.flushes_by_position;
        let step_ms = deployment
            .stream_aggregations
            .iter()
            .fold(least_common_multiple(1000, interval_ms), |step, a| {
                least_common_multiple(step, a.interval_ms)
            });
        let data_start = data_start_ms(workload);
        let earliest_start = now_ms()
            .max(self.newest_sample_wall_ms.load(Ordering::SeqCst) + previous_arm_gap_ms(&plan));
        installed.offset_ms = wall_offset_ms(earliest_start, data_start, step_ms);
        // Flushes are counted for the ticks after the data start; earlier
        // ones (empty windows) only add to the counts.
        installed.flush_counts = (data_start + installed.offset_ms, flushes_at_install);
        // The wait for the data start is the install's, not the first
        // chunk's.
        sleep_until_wall_ms(data_start + installed.offset_ms - installed.lead_ms);
        Ok(Box::new(installed))
    }
}

/// How long after the previous arm's newest sample this arm's data must
/// start, in ms: 0 for a plan that reads only its windows, and
/// [`PREVIOUS_SAMPLE_LOOKBACK_MS`] plus the longest range for one that reads
/// counters (`rate` and `increase` start from the sample before their
/// range, which MetricsQL looks for that far back). Example: `sum by (job)
/// (rate(m[1m]))`: 660,000 ms; `max_over_time(m[1m])`: 0.
pub fn previous_arm_gap_ms(plan: &PlanFile) -> i64 {
    let reads_counters = plan.nodes.iter().any(|node| match &node.operator {
        PlanOperator::SummaryTumblingWindowChain { family, .. }
        | PlanOperator::SummaryAgg { family, .. } => matches!(
            family,
            SummaryFamily::Exact(kind) if matches!(kind.as_str(), "Rate" | "Increase" | "IRate")
        ),
        _ => false,
    });
    if !reads_counters {
        return 0;
    }
    let longest_range_ms = plan
        .nodes
        .iter()
        .filter_map(|node| match node.operator {
            PlanOperator::TimeRange { range_ms, .. } => Some(range_ms as i64),
            _ => None,
        })
        .max()
        .unwrap_or(0);
    PREVIOUS_SAMPLE_LOOKBACK_MS + longest_range_ms
}

/// The one evaluation interval of `workload`'s queries.
fn evaluation_interval_ms(workload: &WorkloadSpec) -> Result<u64, EngineError> {
    let mut intervals = workload.queries.iter().map(|q| q.evaluation_interval_ms);
    let first = intervals
        .next()
        .ok_or_else(|| EngineError(format!("workload {} has no queries", workload.name)))?;
    if first == 0 || intervals.any(|i| i != first) {
        return Err(EngineError(format!(
            "workload {}: one evaluation interval, above 0, for every query",
            workload.name
        )));
    }
    Ok(first)
}

/// A query that reads stream outputs answers right only at a window end, so
/// its step must divide the evaluation interval (the data start is moved to
/// a window end by the wall offset).
fn check_time_steps(
    workload: &WorkloadSpec,
    queries: &[MetricsQlQuery],
    interval_ms: u64,
) -> Result<(), EngineError> {
    for (query, plan_query) in workload.queries.iter().zip(queries) {
        if !interval_ms.is_multiple_of(plan_query.time_step_ms) {
            return Err(EngineError(format!(
                "query {} reads stream outputs of {} ms windows, which do not divide its \
                 evaluation interval ({interval_ms} ms)",
                query.id, plan_query.time_step_ms
            )));
        }
    }
    Ok(())
}

/// The workload's data start, or 0 when the spec carries no data (the
/// samples then come from the caller).
fn data_start_ms(workload: &WorkloadSpec) -> i64 {
    workload.data_start_ms().unwrap_or(0)
}

/// The offset from data time to wall time: the smallest multiple of
/// `step_ms` that puts the data start's step boundary (the data start
/// rounded down to a multiple of `step_ms`) at least the `victoriametrics_start_margin_ms` setting
/// after `now_ms`. So the data's first window starts on a tick after the
/// config's load, even for a data start that is not a window end. Example:
/// now 1,000,000,500 ms, data from 10,000 ms, step 60,000 ms: 1,000,020,000
/// ms (the data starts at wall time 1,000,030,000 ms, after the tick at
/// 1,000,020,000 ms).
pub fn wall_offset_ms(now_ms: i64, data_start_ms: i64, step_ms: u64) -> i64 {
    let step = step_ms as i64;
    let boundary = data_start_ms.div_euclid(step) * step;
    let earliest = now_ms + settings().victoriametrics_start_margin_ms - boundary;
    earliest.div_euclid(step) * step
        + if earliest.rem_euclid(step) == 0 {
            0
        } else {
            step
        }
}

/// How early the feeder sends a slice: `max(1 s, h)` with `h = (w − 1 s) /
/// 2` the read shift of the narrowest window; 1 s with no stream
/// aggregation. Below the width, so a sample still lands in its own window.
/// Example: windows of 60 s and 10 s: 4,500 ms.
pub fn lead_ms(aggregations: &[StreamAggregation]) -> i64 {
    aggregations
        .iter()
        .map(|a| (a.interval_ms as i64 - 1000) / 2)
        .min()
        .unwrap_or(0)
        .max(1000)
}

/// The feeder's slice length.
pub const SLICE_MS: i64 = 1000;

/// One slice of a chunk: the samples in `(end − slice, end]` (data time),
/// to be sent at wall time `send_at_wall_ms`.
#[derive(Debug, Clone, PartialEq)]
pub struct Slice<'a> {
    pub end_ms: i64,
    pub send_at_wall_ms: i64,
    pub samples: Vec<&'a Sample>,
}

/// `chunk`'s samples cut into slices of [`SLICE_MS`] ending at its
/// multiples, in time order, each to be sent `lead_ms` before its end in
/// wall time. Example: 1 Hz samples at 1,000..3,000 ms, offset 10,000, lead
/// 1,000: three slices sent at 10,000, 11,000 and 12,000.
pub fn slices(chunk: &SampleChunk, offset_ms: i64, lead_ms: i64) -> Vec<Slice<'_>> {
    let mut by_end: BTreeMap<i64, Vec<&Sample>> = BTreeMap::new();
    for sample in &chunk.samples {
        let end = (sample.ts_ms + SLICE_MS - 1).div_euclid(SLICE_MS) * SLICE_MS;
        by_end.entry(end).or_default().push(sample);
    }
    by_end
        .into_iter()
        .map(|(end_ms, samples)| Slice {
            end_ms,
            send_at_wall_ms: end_ms + offset_ms - lead_ms,
            samples,
        })
        .collect()
}

/// `/api/v1/import` JSON lines: one line per series, its values and
/// timestamps (data time + `offset_ms`) in order. NaN and ±Inf are written
/// as VictoriaMetrics reads them (`NaN`, `Inf`, `-Inf`, as JSON strings
/// would not be read).
pub fn import_body(samples: &[&Sample], offset_ms: i64) -> String {
    let mut series: BTreeMap<&SeriesLabels, (Vec<String>, Vec<i64>)> = BTreeMap::new();
    for sample in samples {
        let (values, timestamps) = series.entry(&*sample.labels).or_default();
        values.push(number_text(sample.value));
        timestamps.push(sample.ts_ms + offset_ms);
    }
    let mut body = String::new();
    for (labels, (values, timestamps)) in series {
        let timestamps: Vec<String> = timestamps.iter().map(i64::to_string).collect();
        body.push_str(&format!(
            "{{\"metric\":{},\"values\":[{}],\"timestamps\":[{}]}}\n",
            serde_json::to_string(labels).expect("a string map serializes"),
            values.join(","),
            timestamps.join(",")
        ));
    }
    body
}

fn number_text(value: f64) -> String {
    if value.is_nan() {
        "NaN".into()
    } else if value == f64::INFINITY {
        "Inf".into()
    } else if value == f64::NEG_INFINITY {
        "-Inf".into()
    } else {
        value.to_string()
    }
}

/// What the adapter reads from the server's `/metrics`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServerMetrics {
    /// `vm_app_version`'s `version` label.
    pub app_version: Option<String>,
    /// `vminsert_streamagg_config_reloads_total`.
    pub config_reloads: u64,
    /// `vminsert_streamagg_config_reloads_errors_total`.
    pub config_reload_errors: u64,
    /// The positions of the aggregations named `aggregation_name` the server
    /// runs (they have an ignored-samples counter from their start).
    pub running_positions: std::collections::BTreeSet<u32>,
    /// Per stream aggregation named `aggregation_name`, by its 1-based
    /// `position` in the config: `vm_streamaggr_flush_duration_seconds_count`,
    /// the flushes so far.
    pub flushes_by_position: BTreeMap<u32, u64>,
    /// `vm_streamaggr_ignored_samples_total{reason="too_old"}` of the
    /// aggregations named `aggregation_name`, summed: samples that arrived
    /// after their window had flushed.
    pub too_old_samples: u64,
    /// `vm_data_size_bytes`, summed over every type: the server's whole data.
    pub data_size_bytes: u64,
}

impl ServerMetrics {
    /// The metrics of `/metrics` text; the stream-aggregation counters of the
    /// aggregations named `aggregation_name` only.
    pub fn parse(text: &str, aggregation_name: &str) -> ServerMetrics {
        let mut metrics = ServerMetrics::default();
        for line in text.lines() {
            let (name_and_labels, value) = match line.rsplit_once(' ') {
                Some(pair) if !line.starts_with('#') => pair,
                _ => continue,
            };
            let (name, labels) = match name_and_labels.split_once('{') {
                Some((name, labels)) => (name, labels.trim_end_matches('}')),
                None => (name_and_labels, ""),
            };
            let count = || value.parse::<f64>().map(|v| v as u64).unwrap_or(0);
            let ours = || label(labels, "name").as_deref() == Some(aggregation_name);
            match name {
                "vm_app_version" => metrics.app_version = label(labels, "version"),
                "vminsert_streamagg_config_reloads_total" => metrics.config_reloads = count(),
                "vminsert_streamagg_config_reloads_errors_total" => {
                    metrics.config_reload_errors = count()
                }
                "vm_streamaggr_flush_duration_seconds_count" if ours() => {
                    if let Some(position) = label(labels, "position").and_then(|p| p.parse().ok()) {
                        *metrics.flushes_by_position.entry(position).or_default() += count();
                    }
                }
                "vm_streamaggr_ignored_samples_total" if ours() => {
                    if let Some(position) = label(labels, "position").and_then(|p| p.parse().ok()) {
                        metrics.running_positions.insert(position);
                    }
                    if label(labels, "reason").as_deref() == Some("too_old") {
                        metrics.too_old_samples += count();
                    }
                }
                "vm_data_size_bytes" => metrics.data_size_bytes += count(),
                _ => {}
            }
        }
        metrics
    }
}

/// The value of `name="value"` in a Prometheus label list such as
/// `a="1",name="x"` (not the `name` inside `short_name`).
fn label(labels: &str, name: &str) -> Option<String> {
    let mut rest = labels;
    loop {
        let (key, after) = rest.split_once("=\"")?;
        let end = after.find('"')?;
        if key.trim_start_matches([',', ' ']) == name {
            return Some(after[..end].to_string());
        }
        rest = &after[end + 1..];
    }
}

/// The series of one `/api/v1/query` answer: labels without `__name__`,
/// plus `__name__ = metric` when given (a bare selector's answer, see
/// [`answer_metric_name`]).
pub fn parse_answer(
    body: &str,
    metric_name: Option<&str>,
) -> Result<BTreeMap<SeriesLabels, f64>, String> {
    let answer: Value = serde_json::from_str(body).map_err(|e| format!("answer: {e}"))?;
    if answer["status"] != "success" {
        return Err(format!("answer: {body}"));
    }
    if answer["data"]["resultType"] != "vector" {
        return Err(format!("answer of type {}", answer["data"]["resultType"]));
    }
    let mut series = BTreeMap::new();
    for result in answer["data"]["result"].as_array().into_iter().flatten() {
        let mut labels: SeriesLabels = result["metric"]
            .as_object()
            .ok_or_else(|| format!("result without labels: {result}"))?
            .iter()
            .filter(|(name, _)| name.as_str() != "__name__")
            .map(|(name, value)| (name.clone(), value.as_str().unwrap_or("").to_string()))
            .collect();
        if let Some(metric) = metric_name {
            labels.insert("__name__".into(), metric.into());
        }
        let text = result["value"][1]
            .as_str()
            .ok_or_else(|| format!("result without a value: {result}"))?;
        let value = match text {
            "NaN" => f64::NAN,
            "+Inf" | "Inf" => f64::INFINITY,
            "-Inf" => f64::NEG_INFINITY,
            _ => text
                .parse()
                .map_err(|_| format!("value '{text}' is not a number"))?,
        };
        if series.insert(labels.clone(), value).is_some() {
            return Err(format!("two series with the labels {labels:?}"));
        }
    }
    Ok(series)
}

/// The workload query id of each plan root: root i answers query i, whose
/// texts must include the plan's text of root i.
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

fn plan_summary(plan: &PlanFile, deployment: &VictoriaMetricsDeployment) -> PlanSummary {
    let queries: Vec<&str> = deployment.queries.iter().map(|q| q.expr.as_str()).collect();
    PlanSummary {
        text: format!(
            "# -streamAggr.config\n{}# queries\n{}\n",
            deployment.stream_aggregation_config(),
            queries.join("\n")
        ),
        node_kinds: plan
            .nodes
            .iter()
            .map(|node| operator_kind(&node.operator))
            .collect(),
        stored_outputs: deployment
            .stream_aggregations
            .iter()
            .flat_map(|a| a.outputs.iter().map(|&o| a.output_metric(o)))
            .collect(),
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

/// One query of an arm: its workload query id, its MetricsQL, and the
/// `__name__` its answers keep (see [`answer_metric_name`]).
struct RootQuery {
    id: String,
    expr: String,
    metric_name: Option<String>,
    asked_from_ms: Option<i64>,
}

/// The `__name__` the answers of `query` (the translation of `root`) keep:
/// the metric for a root that is a bare selector (an instant `TimeRange`,
/// e.g. `latency`), and none otherwise, since PromQL drops it in every
/// function and aggregation (e.g. `max_over_time(latency[1m])` answers
/// `{job="a"}`). The other engines key their answers the same way.
pub fn answer_metric_name(plan: &PlanFile, root: NodeId, query: &MetricsQlQuery) -> Option<String> {
    let bare_selector = matches!(
        plan.nodes[root].operator,
        PlanOperator::TimeRange {
            kind: RangeKind::Instant,
            ..
        }
    );
    query.per_series_of.clone().filter(|_| bare_selector)
}

/// The installed arm: its stream aggregations, queries and wall offset.
struct VictoriaMetricsArm {
    query_parameters: Vec<(String, String)>,
    http: VictoriaMetricsConnection,
    cgroup: CgroupSource,
    stream_aggregation_config: PathBuf,
    arm_installed: Arc<AtomicBool>,
    newest_sample_wall_ms: Arc<AtomicI64>,
    /// The `name` of this install's stream aggregations, e.g. `install-41-0`.
    aggregation_name: String,
    /// The flush counts per position, and the wall time (ms) whose later
    /// ticks they do not include yet: the data start, then each chunk end.
    flush_counts: (i64, BTreeMap<u32, u64>),
    /// Per plan root, in root order.
    queries: Vec<RootQuery>,
    /// In config order: aggregation `i` has `position` `i + 1`.
    aggregations: Vec<StreamAggregation>,
    offset_ms: i64,
    lead_ms: i64,
    /// The server's too-old count after the config loaded.
    too_old_at_install: u64,
    /// The server's data size after the config loaded.
    data_bytes_at_install: u64,
    summary: PlanSummary,
}

impl VictoriaMetricsArm {
    fn metrics(&self) -> Result<ServerMetrics, EngineError> {
        Ok(ServerMetrics::parse(
            &self.http.get("/metrics", &[])?,
            &self.aggregation_name,
        ))
    }

    /// Writes `config` as the server's `-streamAggr.config`, reloads it, and
    /// waits until the server runs its `aggregations` aggregations (named
    /// [`Self::aggregation_name`]); a refused config is an error.
    fn load_config(&self, config: &str, aggregations: usize) -> Result<(), EngineError> {
        let before = self.metrics()?;
        self.cgroup
            .replace_file_on_server_host(&self.stream_aggregation_config, config)
            .map_err(|error| {
                EngineError(format!("writing the stream-aggregation config: {error}"))
            })?;
        self.http.post("/-/reload")?;
        let deadline =
            Instant::now() + Duration::from_secs(settings().victoriametrics_reload_timeout_seconds);
        loop {
            let metrics = self.metrics()?;
            if metrics.config_reload_errors > before.config_reload_errors {
                return Err(EngineError(
                    "the server refused the stream-aggregation config (see its log)".into(),
                ));
            }
            // The reload counter grows when a reload starts; the named
            // aggregations' counters appear once it has loaded them.
            if metrics.config_reloads > before.config_reloads
                && metrics.running_positions.len() == aggregations
            {
                if aggregations == 0 {
                    // Nothing to see for an empty config: give the reload
                    // its few milliseconds.
                    std::thread::sleep(milliseconds(settings().victoriametrics_poll_interval_ms));
                }
                return Ok(());
            }
            if Instant::now() > deadline {
                return Err(EngineError("the server did not reload its config".into()));
            }
            std::thread::sleep(milliseconds(settings().victoriametrics_poll_interval_ms));
        }
    }

    /// The read shift `h` of the narrowest window, in ms: the most a flush
    /// may lag.
    fn narrowest_shift_ms(&self) -> Option<i64> {
        self.aggregations
            .iter()
            .map(|a| (a.interval_ms as i64 - 1000) / 2)
            .min()
    }

    /// Waits until every aggregation flushed once for each of its ticks in
    /// `(counted up to, tick]`, failing if that takes `h` or more after
    /// `tick`.
    fn wait_for_flushes(&mut self, tick: i64) -> Result<(), EngineError> {
        let Some(shift_ms) = self.narrowest_shift_ms() else {
            return Ok(());
        };
        let (counted_at, before) = self.flush_counts.clone();
        let expected: Vec<(u32, u64)> = self
            .aggregations
            .iter()
            .enumerate()
            .map(|(i, a)| {
                let width = a.interval_ms as i64;
                let ticks = tick.div_euclid(width) - counted_at.div_euclid(width);
                let position = i as u32 + 1;
                (
                    position,
                    before.get(&position).copied().unwrap_or(0) + ticks.max(0) as u64,
                )
            })
            .collect();
        loop {
            let metrics = self.metrics()?;
            let flushed = expected.iter().all(|(position, count)| {
                metrics
                    .flushes_by_position
                    .get(position)
                    .copied()
                    .unwrap_or(0)
                    >= *count
            });
            let lag = now_ms() - tick;
            if lag >= shift_ms {
                return Err(EngineError(format!(
                    "the stream flushes up to wall time {tick} ms took {lag} ms, at least the \
                     read's shift {shift_ms} ms"
                )));
            }
            if flushed {
                if metrics.too_old_samples > self.too_old_at_install {
                    return Err(EngineError(format!(
                        "the server dropped {} samples that arrived after their window",
                        metrics.too_old_samples - self.too_old_at_install
                    )));
                }
                self.flush_counts = (tick, metrics.flushes_by_position);
                return Ok(());
            }
            std::thread::sleep(milliseconds(settings().victoriametrics_poll_interval_ms));
        }
    }
}

impl Drop for VictoriaMetricsArm {
    fn drop(&mut self) {
        // Best effort: stop the aggregators, so the next arm's server does
        // no work for this one.
        let _ = self.load_config("[]\n", 0);
        self.arm_installed.store(false, Ordering::SeqCst);
    }
}

impl InstalledArm for VictoriaMetricsArm {
    fn plan_summary(&self) -> PlanSummary {
        self.summary.clone()
    }

    fn ingest(&mut self, chunk: &SampleChunk) -> Result<StepReport, EngineError> {
        for slice in slices(chunk, self.offset_ms, self.lead_ms) {
            sleep_until_wall_ms(slice.send_at_wall_ms);
            // Every sample must arrive before its window's flush: for each
            // stream aggregation, its window ending at or after the slice end.
            let wall_end = slice.end_ms + self.offset_ms;
            let now = now_ms();
            for aggregation in &self.aggregations {
                let width = aggregation.interval_ms as i64;
                let window_end = (wall_end + width - 1).div_euclid(width) * width;
                if now >= window_end - settings().victoriametrics_window_end_margin_ms {
                    return Err(EngineError(format!(
                        "pacing: the slice ending at data time {} ms was sent {} ms before its \
                         {width} ms window ended, under {} ms",
                        slice.end_ms,
                        window_end - now,
                        settings().victoriametrics_window_end_margin_ms
                    )));
                }
            }
            if !slice.samples.is_empty() {
                self.http.post_body(
                    "/api/v1/import",
                    &import_body(&slice.samples, self.offset_ms),
                )?;
                self.newest_sample_wall_ms
                    .fetch_max(wall_end, Ordering::SeqCst);
            }
        }
        // The chunk's windows end at its end: wait for it, then for their
        // flushes (the flush is ingest work).
        let tick = chunk.end_ms + self.offset_ms;
        sleep_until_wall_ms(tick);
        self.wait_for_flushes(tick)?;
        Ok(StepReport::default())
    }

    fn flush(&mut self) -> Result<(), EngineError> {
        self.http.force_flush().map(|_| ())
    }

    fn evaluate(&mut self, at_ms: i64) -> Result<(Answers, StepReport), EngineError> {
        let wall_ms = at_ms + self.offset_ms;
        // The chunk ending at `at_ms` was ingested (and flushed) already.
        if now_ms() < wall_ms {
            return Err(EngineError(format!(
                "evaluation at data time {at_ms} ms before its data was ingested"
            )));
        }
        let time = crate::prometheus_api::query::seconds_text(wall_ms);
        let mut answers = BTreeMap::new();
        let mut query_wall_ns = BTreeMap::new();
        for query in &self.queries {
            if query.asked_from_ms.is_some_and(|from_ms| at_ms < from_ms) {
                continue;
            }
            let asked = Instant::now();
            let mut parameters = vec![("query", query.expr.as_str()), ("time", time.as_str())];
            parameters.extend(borrowed(&self.query_parameters));
            let body = self.http.get("/api/v1/query", &parameters)?;
            query_wall_ns.insert(query.id.clone(), asked.elapsed().as_nanos() as u64);
            let series = parse_answer(&body, query.metric_name.as_deref())
                .map_err(|e| EngineError(format!("query {}: {e}", query.id)))?;
            answers.insert(query.id.clone(), series);
        }
        Ok((
            Answers(answers),
            StepReport {
                query_wall_ns,
                ..StepReport::default()
            },
        ))
    }

    fn footprint(&self) -> Result<Footprint, EngineError> {
        // The server's data growth since this arm's install: raw series and
        // stream outputs together (VictoriaMetrics does not split them).
        self.http.force_flush()?;
        Ok(Footprint {
            view_bytes: 0,
            raw_retained_bytes: self
                .metrics()?
                .data_size_bytes
                .saturating_sub(self.data_bytes_at_install),
            peak_bytes: None,
        })
    }
}

#[derive(Debug, Clone)]
struct Endpoints {
    cluster: Option<ClusterDeployment>,
    inserts: Vec<String>,
    select_base: String,
    delete_series_urls: Vec<String>,
    force_flush_urls: Vec<String>,
    storage_metrics_urls: Vec<String>,
    insert_metrics_urls: Vec<String>,
    component_metrics_urls: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InsertRows {
    pub replication_factor: u64,
    pub ignored_rows: u64,
    pub idle: bool,
}

impl InsertRows {
    pub fn parse(insert_metrics: &str) -> InsertRows {
        let mut replication_factor = 1;
        let mut ignored_rows = 0;
        let mut pending = 0.0;
        for (name, labels, value) in metric_lines(insert_metrics) {
            match name {
                "flag" if labels.contains("name=\"replicationFactor\"") => {
                    if let Some(factor) = label_value(labels, "value").and_then(|v| v.parse().ok())
                    {
                        replication_factor = factor;
                    }
                }
                "vm_rows_ignored_total" => ignored_rows += value as u64,
                "vm_rpc_rows_pending" | "vm_rpc_buf_pending_bytes"
                    if labels.contains("rpc_call=\"metric_rows\"") =>
                {
                    pending += value
                }
                _ => {}
            }
        }
        InsertRows {
            replication_factor,
            ignored_rows,
            idle: pending == 0.0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct StoredRowsTarget {
    stored_at_start: u64,
    inserts: Vec<WrittenThroughInsert>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct WrittenThroughInsert {
    replication_factor: u64,
    ignored_at_start: u64,
    written: u64,
}

impl StoredRowsTarget {
    fn starting_at(stored: u64, inserts: &[InsertRows]) -> StoredRowsTarget {
        StoredRowsTarget {
            stored_at_start: stored,
            inserts: inserts
                .iter()
                .map(|insert| WrittenThroughInsert {
                    replication_factor: insert.replication_factor,
                    ignored_at_start: insert.ignored_rows,
                    written: 0,
                })
                .collect(),
        }
    }

    fn expected_rows(&self, now: &[InsertRows]) -> u64 {
        self.stored_at_start
            + self
                .inserts
                .iter()
                .zip(now)
                .map(|(insert, now)| {
                    let ignored = now.ignored_rows.saturating_sub(insert.ignored_at_start);
                    insert.written.saturating_sub(ignored) * insert.replication_factor
                })
                .sum::<u64>()
    }
}

fn metric_lines(metrics: &str) -> impl Iterator<Item = (&str, &str, f64)> {
    metrics
        .lines()
        .filter(|line| !line.starts_with('#'))
        .filter_map(|line| {
            let (name_and_labels, value) = line.rsplit_once(' ')?;
            let (name, labels) = name_and_labels
                .split_once('{')
                .unwrap_or((name_and_labels, ""));
            Some((name, labels, value.parse::<f64>().unwrap_or(0.0)))
        })
}

fn label_value<'a>(labels: &'a str, label: &str) -> Option<&'a str> {
    let start = labels.find(&format!("{label}=\""))? + label.len() + 2;
    let rest = &labels[start..];
    Some(&rest[..rest.find('"')?])
}

impl Endpoints {
    fn single_node(url: &str) -> Endpoints {
        let url = url.trim_end_matches('/');
        Endpoints {
            cluster: None,
            inserts: vec![url.to_string()],
            select_base: url.to_string(),
            delete_series_urls: vec![format!("{url}/api/v1/admin/tsdb/delete_series")],
            force_flush_urls: vec![format!("{url}/internal/force_flush")],
            storage_metrics_urls: vec![format!("{url}/metrics")],
            insert_metrics_urls: Vec::new(),
            component_metrics_urls: vec![format!("{url}/metrics")],
        }
    }

    fn cluster(
        deployment: &ClusterDeployment,
        select: &super::victoriametrics_cluster::SelectEntryPoint,
    ) -> Endpoints {
        let storage = |path: &str| {
            deployment
                .storage_nodes
                .iter()
                .map(|node| format!("{}{path}", node.url.trim_end_matches('/')))
                .collect()
        };
        Endpoints {
            cluster: Some(deployment.clone()),
            inserts: deployment
                .insert_entry_points
                .iter()
                .map(|entry| deployment.insert_base(entry))
                .collect(),
            select_base: deployment.select_base(select),
            delete_series_urls: deployment
                .select_entry_points
                .iter()
                .map(|entry| deployment.delete_series_url(entry))
                .collect(),
            force_flush_urls: storage("/internal/force_flush"),
            storage_metrics_urls: storage("/metrics"),
            insert_metrics_urls: deployment
                .insert_entry_points
                .iter()
                .map(|entry| format!("{}/metrics", entry.url.trim_end_matches('/')))
                .collect(),
            component_metrics_urls: deployment
                .component_urls()
                .map(|(_, url)| format!("{}/metrics", url.trim_end_matches('/')))
                .collect(),
        }
    }

    fn insert_rows(&self, agent: &ureq::Agent) -> Result<Vec<InsertRows>, EngineError> {
        self.insert_metrics_urls
            .iter()
            .map(|url| {
                VictoriaMetricsConnection::text(agent.get(url).call(), url)
                    .map(|text| InsertRows::parse(&text))
            })
            .collect()
    }

    fn stored_rows_target(
        &self,
        agent: &ureq::Agent,
    ) -> Result<Option<StoredRowsTarget>, EngineError> {
        let Some(stored) = self.stored_rows(agent)? else {
            return Ok(None);
        };
        Ok(Some(StoredRowsTarget::starting_at(
            stored,
            &self.insert_rows(agent)?,
        )))
    }

    fn stored_rows(&self, agent: &ureq::Agent) -> Result<Option<u64>, EngineError> {
        if self.cluster.is_none() {
            return Ok(None);
        }
        let mut total = 0;
        for url in &self.storage_metrics_urls {
            let text = VictoriaMetricsConnection::text(agent.get(url).call(), url)?;
            total += stored_rows(&text);
        }
        Ok(Some(total))
    }

    fn wait_until_stored(
        &self,
        agent: &ureq::Agent,
        target: Option<&StoredRowsTarget>,
    ) -> Result<Option<StoredRowsTarget>, EngineError> {
        let Some(target) = target else {
            return Ok(None);
        };
        let deadline = Instant::now()
            + Duration::from_secs(settings().victoriametrics_stored_rows_timeout_seconds);
        let mut settled: Option<(u64, Instant)> = None;
        loop {
            let Some(stored) = self.stored_rows(agent)? else {
                return Ok(None);
            };
            let inserts = self.insert_rows(agent)?;
            let expected = target.expected_rows(&inserts);
            settled = match settled {
                _ if !inserts.iter().all(|insert| insert.idle) => None,
                Some((rows, since)) if rows == stored => Some((rows, since)),
                _ => Some((stored, Instant::now())),
            };
            if stored >= expected
                || settled.is_some_and(|(_, since)| {
                    since.elapsed()
                        >= milliseconds(settings().victoriametrics_stored_rows_settled_ms)
                })
            {
                return Ok(Some(StoredRowsTarget::starting_at(stored, &inserts)));
            }
            if Instant::now() > deadline {
                return Err(EngineError(format!(
                    "the storage nodes stored {stored} of the {expected} rows expected within {} s of the last write",
                    Duration::from_secs(settings().victoriametrics_stored_rows_timeout_seconds).as_secs()
                )));
            }
            std::thread::sleep(milliseconds(
                settings().victoriametrics_stored_rows_poll_interval_ms,
            ));
        }
    }

    fn force_flush(&self, agent: &ureq::Agent) -> Result<(), EngineError> {
        for url in &self.force_flush_urls {
            VictoriaMetricsConnection::text(agent.get(url).call(), url)?;
        }
        Ok(())
    }

    fn data_size_bytes(&self, agent: &ureq::Agent) -> Result<u64, EngineError> {
        let mut total = 0;
        for url in &self.storage_metrics_urls {
            let text = VictoriaMetricsConnection::text(agent.get(url).call(), url)?;
            total += ServerMetrics::parse(&text, "").data_size_bytes;
        }
        Ok(total)
    }

    fn delete_series(&self, agent: &ureq::Agent, metric: &str) -> Result<(), EngineError> {
        for url in &self.delete_series_urls {
            VictoriaMetricsConnection::text(
                agent
                    .post(url)
                    .query("match[]", &format!("{{__name__={metric:?}}}"))
                    .call(),
                url,
            )?;
        }
        Ok(())
    }
}

pub fn stored_rows(storage_metrics: &str) -> u64 {
    storage_metrics
        .lines()
        .filter(|line| !line.starts_with('#'))
        .filter_map(|line| {
            let (name_and_labels, value) = line.rsplit_once(' ')?;
            let name = name_and_labels
                .split_once('{')
                .map_or(name_and_labels, |(name, _)| name);
            matches!(
                name,
                "vm_rows_added_to_storage_total" | "vm_rows_ignored_total"
            )
            .then(|| value.parse::<f64>().map_or(0, |v| v as u64))
        })
        .sum()
}

#[derive(Debug, Clone, Default)]
pub struct SeriesRouting {
    insert_of_series: HashMap<SeriesLabels, usize>,
    unrouted_insert: Option<usize>,
    seen: PointerMap<(Arc<SeriesLabels>, Option<usize>)>,
}

impl SeriesRouting {
    pub fn new(
        deployment: &ClusterDeployment,
        regions: SeriesRegions,
    ) -> Result<SeriesRouting, EngineError> {
        let mut insert_of_region: HashMap<String, usize> = HashMap::new();
        let mut insert_of_series = HashMap::with_capacity(regions.len());
        for (labels, region) in regions {
            let insert = match insert_of_region.get(&region) {
                Some(insert) => *insert,
                None => {
                    let insert = deployment.insert_for(Some(&region)).map_err(EngineError)?;
                    insert_of_region.insert(region, insert);
                    insert
                }
            };
            insert_of_series.insert(labels, insert);
        }
        Ok(SeriesRouting {
            insert_of_series,
            unrouted_insert: deployment.insert_for(None).ok(),
            seen: PointerMap::default(),
        })
    }

    pub fn insert_of(&mut self, labels: &Arc<SeriesLabels>) -> Result<usize, EngineError> {
        let key = Arc::as_ptr(labels) as usize;
        let found = match self.seen.get(&key) {
            Some((held, insert)) if Arc::ptr_eq(held, labels) => *insert,
            _ => {
                let insert = self
                    .insert_of_series
                    .get(&**labels)
                    .copied()
                    .or(self.unrouted_insert);
                self.seen.insert(key, (Arc::clone(labels), insert));
                insert
            }
        };
        found.ok_or_else(|| {
            EngineError(format!(
                "the series {labels:?} has no region, and no insert entry point receives data without a region"
            ))
        })
    }
}

/// The query languages an arm reads, the preferred one first. PromQL's rates
/// are written out from the PromQL text.
fn languages_asked(promql_rates: bool) -> &'static [QueryLanguage] {
    if promql_rates {
        &[QueryLanguage::PromQl]
    } else {
        &[QueryLanguage::MetricsQl, QueryLanguage::PromQl]
    }
}

struct VictoriaMetricsQueryTextArm {
    query_parameters: Vec<(String, String)>,
    promql_rates: bool,
    agent: ureq::Agent,
    endpoints: Endpoints,
    arm_installed: Arc<AtomicBool>,
    queries: Vec<QueryToAsk>,
    metrics: Vec<String>,
    data_bytes_at_install: u64,
    replay: Option<Replay>,
    request_timeout: Duration,
    encoders: Vec<ConnectionWriters>,
    routing: Option<SeriesRouting>,
    stored_rows_target: Option<StoredRowsTarget>,
}

impl VictoriaMetricsQueryTextArm {
    fn flush_written_rows(&self) -> Result<Option<StoredRowsTarget>, EngineError> {
        let target = self
            .endpoints
            .wait_until_stored(&self.agent, self.stored_rows_target.as_ref())?;
        self.endpoints.force_flush(&self.agent)?;
        Ok(target)
    }

    fn routes_series(&self) -> bool {
        self.endpoints.inserts.len() > 1
            || self.endpoints.cluster.as_ref().is_some_and(|deployment| {
                deployment
                    .insert_entry_points
                    .iter()
                    .any(|entry| !entry.routing_groups.is_empty())
            })
    }

    fn count_written(&mut self, insert: usize, rows: usize) {
        if let Some(target) = &mut self.stored_rows_target {
            if let Some(written) = target.inserts.get_mut(insert) {
                written.written += rows as u64;
            }
        }
    }

    fn write_routed(
        &mut self,
        samples: &[aqpbm_core::harness::data::Sample],
    ) -> Result<TransferredBytes, EngineError> {
        let samples = samples_in_time_order(samples);
        let parts = self.parts_by_insert(&samples)?;
        let agent = &self.agent;
        let written: Vec<Result<TransferredBytes, EngineError>> = std::thread::scope(|scope| {
            let writers: Vec<_> = self
                .endpoints
                .inserts
                .iter()
                .zip(self.encoders.iter_mut())
                .zip(&parts)
                .filter(|(_, part)| !part.is_empty())
                .map(|((insert, writers), part)| {
                    scope.spawn(move || write_samples(agent, insert, writers, part))
                })
                .collect();
            writers
                .into_iter()
                .map(|writer| writer.join().expect("an insert writer"))
                .collect()
        });
        let mut transferred = TransferredBytes::default();
        for result in written {
            transferred.add(result?);
        }
        for (insert, part) in parts.iter().enumerate() {
            if !part.is_empty() {
                self.count_written(insert, part.len());
            }
        }
        Ok(transferred)
    }

    fn delete_series(&self) -> Result<(), EngineError> {
        for metric in &self.metrics {
            self.endpoints.delete_series(&self.agent, metric)?;
        }
        Ok(())
    }

    fn parts_by_insert<'a>(
        &mut self,
        samples: &'a [aqpbm_core::harness::data::Sample],
    ) -> Result<Vec<Vec<&'a aqpbm_core::harness::data::Sample>>, EngineError> {
        let mut parts: Vec<Vec<&aqpbm_core::harness::data::Sample>> =
            vec![Vec::new(); self.endpoints.inserts.len()];
        if self.routing.is_none() {
            let deployment = self
                .endpoints
                .cluster
                .as_ref()
                .expect("routed insert entry points come from a cluster");
            self.routing = Some(SeriesRouting::new(deployment, SeriesRegions::new())?);
        }
        let routing = self.routing.as_mut().expect("set above");
        for sample in samples {
            parts[routing.insert_of(&sample.labels)?].push(sample);
        }
        Ok(parts)
    }
}

impl Drop for VictoriaMetricsQueryTextArm {
    fn drop(&mut self) {
        let _ = self.delete_series();
        self.arm_installed.store(false, Ordering::SeqCst);
    }
}

impl InstalledArm for VictoriaMetricsQueryTextArm {
    fn plan_summary(&self) -> PlanSummary {
        PlanSummary::default()
    }

    fn ingest(&mut self, chunk: &SampleChunk) -> Result<StepReport, EngineError> {
        let transferred = if !self.routes_series() {
            let transferred = write_chunk(
                &self.agent,
                &self.endpoints.inserts[0],
                &mut self.encoders[0],
                chunk,
                self.replay.as_mut(),
            )?;
            self.count_written(0, chunk.samples.len());
            transferred
        } else if self.replay.is_none() {
            self.write_routed(&chunk.samples)?
        } else {
            let samples = samples_in_time_order(&chunk.samples);
            let mut transferred = TransferredBytes::default();
            for batch in replay_batches(&samples) {
                if let (Some(replay), Some(last)) = (&mut self.replay, batch.last()) {
                    replay.wait_until(last.ts_ms);
                }
                transferred.add(self.write_routed(batch)?);
            }
            transferred
        };
        if let Some(replay) = &mut self.replay {
            replay.wait_until(chunk.end_ms);
        }
        Ok(StepReport {
            transferred_bytes: Some(transferred),
            ..StepReport::default()
        })
    }

    fn route_series_by_region(
        &mut self,
        series_regions: &dyn Fn() -> Result<SeriesRegions, String>,
    ) -> Result<(), EngineError> {
        let Some(deployment) = &self.endpoints.cluster else {
            return Ok(());
        };
        if !self.routes_series() {
            return Ok(());
        }
        self.routing = Some(SeriesRouting::new(
            deployment,
            series_regions().map_err(EngineError)?,
        )?);
        Ok(())
    }

    fn flush(&mut self) -> Result<(), EngineError> {
        self.stored_rows_target = self.flush_written_rows()?;
        Ok(())
    }

    fn evaluate(&mut self, at_ms: i64) -> Result<(Answers, StepReport), EngineError> {
        ask_every_query(
            &self.agent,
            &self.endpoints.select_base,
            &self.queries,
            at_ms,
            &borrowed(&self.query_parameters),
        )
    }

    fn execute(&mut self, request: &Request) -> RequestExchange {
        match self.request_sender() {
            Some(send) => send(request),
            None => unreachable!("the arm has a request sender"),
        }
    }

    fn request_sender(&self) -> Option<RequestSender> {
        let send = crate::prometheus_api::request::sender(
            self.agent.clone(),
            self.endpoints.select_base.clone(),
            languages_asked(self.promql_rates).to_vec(),
            self.query_parameters.clone(),
        );
        if !self.promql_rates {
            return Some(send);
        }
        Some(Arc::new(
            move |request: &Request| match request_with_promql_rates(request) {
                Ok(request) => send(&request),
                Err(message) => RequestExchange::without_byte_counts(Err(RequestError {
                    status: None,
                    message,
                })),
            },
        ))
    }

    fn footprint(&self) -> Result<Footprint, EngineError> {
        self.flush_written_rows()?;
        Ok(Footprint {
            view_bytes: 0,
            raw_retained_bytes: self
                .endpoints
                .data_size_bytes(&self.agent)?
                .saturating_sub(self.data_bytes_at_install),
            peak_bytes: None,
        })
    }

    fn sample_writers(&mut self, count: usize) -> Option<Vec<Box<dyn SampleWriter>>> {
        if self.endpoints.cluster.is_some() {
            return None;
        }
        let base = self.endpoints.inserts.first()?;
        Some(
            (0..count)
                .map(|_| {
                    let connection = VictoriaMetricsConnection::new(base, self.request_timeout, 1);
                    Box::new(RemoteWriteSampleWriter::new(connection.agent, base))
                        as Box<dyn SampleWriter>
                })
                .collect(),
        )
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("after 1970")
        .as_millis() as i64
}

fn sleep_until_wall_ms(wall_ms: i64) {
    let wait = wall_ms - now_ms();
    if wait > 0 {
        std::thread::sleep(Duration::from_millis(wait as u64));
    }
}

fn least_common_multiple(a: u64, b: u64) -> u64 {
    let (mut x, mut y) = (a, b);
    while y != 0 {
        (x, y) = (y, x % y);
    }
    a / x * b
}

/// The server's HTTP interface.
#[derive(Clone)]
pub struct VictoriaMetricsConnection {
    pub agent: ureq::Agent,
    pub url: String,
}

impl VictoriaMetricsConnection {
    pub fn force_flush(&self) -> Result<String, EngineError> {
        self.get("/internal/force_flush", &[])
    }

    pub fn new(url: &str, timeout: Duration, idle_connections: usize) -> VictoriaMetricsConnection {
        VictoriaMetricsConnection {
            agent: ureq::AgentBuilder::new()
                .timeout_connect(Duration::from_secs(settings().connect_timeout_seconds))
                .max_idle_connections(idle_connections)
                .max_idle_connections_per_host(idle_connections)
                .timeout(timeout)
                .build(),
            url: url.trim_end_matches('/').to_string(),
        }
    }

    fn get(&self, path: &str, params: &[(&str, &str)]) -> Result<String, EngineError> {
        let mut request = self.agent.get(&format!("{}{path}", self.url));
        for (name, value) in params {
            request = request.query(name, value);
        }
        Self::text(request.call(), &self.url)
    }

    fn post(&self, path: &str) -> Result<String, EngineError> {
        Self::text(
            self.agent.post(&format!("{}{path}", self.url)).call(),
            &self.url,
        )
    }

    fn post_body(&self, path: &str, body: &str) -> Result<String, EngineError> {
        Self::text(
            self.agent
                .post(&format!("{}{path}", self.url))
                .send_string(body),
            &self.url,
        )
    }

    pub fn text(
        sent: Result<ureq::Response, ureq::Error>,
        url: &str,
    ) -> Result<String, EngineError> {
        match sent {
            Ok(response) => {
                let mut text = String::new();
                std::io::Read::read_to_string(&mut response.into_reader(), &mut text)
                    .map_err(|error| EngineError(format!("reading the answer: {error}")))?;
                Ok(text)
            }
            Err(ureq::Error::Status(code, response)) => Err(EngineError(format!(
                "VictoriaMetrics answered {code}: {}",
                response.into_string().unwrap_or_default().trim_end()
            ))),
            Err(error) => Err(EngineError(format!("VictoriaMetrics at {url}: {error}"))),
        }
    }
}

#[derive(clap::Args, Debug, Clone)]
pub struct VictoriaMetricsOptions {
    /// The VictoriaMetrics server's HTTP interface, e.g. `http://10.0.0.1:8428`
    /// (engine `victoriametrics`).
    #[arg(long, conflicts_with = "victoriametrics_deployment")]
    pub victoriametrics_url: Option<String>,
    #[arg(
        long,
        help = "A VictoriaMetrics cluster instead of a single-node server (engine victoriametrics): a JSON file of its storage nodes (vmstorage URL, optional routing group), insert entry points (vminsert URL, the routing groups whose data it receives; none for the data of every other group and of data without a region), select entry points (vmselect URL, the scopes it answers; none for every other scope), the tenant (default 0), and machines (name, ssh_destination or none for this host, network_interface, and the control group directory of each component on it). Writes go to <vminsert>/insert/<tenant>/prometheus, queries to <vmselect>/select/<tenant>/prometheus, and series deletion to <vmselect>/delete/<tenant>/prometheus; each storage node is flushed. asapbench system-bench start systems/victoriametrics-cluster.yaml writes one, as <state directory>/cluster.json"
    )]
    pub victoriametrics_deployment: Option<PathBuf>,
    #[arg(
        long,
        requires = "victoriametrics_deployment",
        help = "The scope the run's queries belong to, such as a region: they go to the cluster's select entry point that lists it, else to the one that lists no scopes"
    )]
    pub victoriametrics_scope: Option<String>,
    /// The server's `-streamAggr.config` file on the server host, replaced
    /// for each arm with a plan file (engine `victoriametrics`).
    #[arg(long)]
    pub victoriametrics_stream_aggregation_config: Option<PathBuf>,
    #[arg(
        long,
        help = "Replay the data of a workload without a schedule at this many times its own rate: a sample is written no earlier than its time after the data start divided by this, counted from the first write (arms without a plan file); a workload with a schedule is paced by its schedule at the same speed instead; omitted writes as fast as the server accepts"
    )]
    pub speed: Option<f64>,
    #[command(flatten)]
    pub cgroup: ServerCgroupOptions,
    #[arg(
        long,
        help = "A shell command that restarts the VictoriaMetrics server with its data deleted, e.g. `asapbench system-bench restart systems/victoriametrics.yaml` (a system file with started_by: benchmark gives it from its deployment record), run before every install after the first and followed by a wait of up to 120 s (the benchmark setting restart_ready_timeout_seconds) for the server to answer: each run of an arm then starts on an empty server, so an arm without a plan file can run with warm-up and more than one measured run (engine `victoriametrics`)"
    )]
    pub victoriametrics_restart_command: Option<String>,
    #[arg(
        long = "victoriametrics-query-parameter",
        value_parser = super::parse_setting,
        default_value = "nocache=1",
        help = "An HTTP parameter sent with every query, as name=value, for example latency_offset=0s (repeatable); giving any replaces the default, which turns the server's rollup result cache off"
    )]
    pub victoriametrics_query_parameters: Vec<(String, String)>,
    #[arg(
        long,
        help = "Ask for PromQL's rate and increase, which extrapolate to the edges of the window: each rate(selector[window]) and increase(selector[window]) of a query's PromQL text is sent written out in MetricsQL, whose own functions do not extrapolate. For an arm that is the truth of systems that follow PromQL; its latencies are of the longer queries"
    )]
    pub victoriametrics_promql_rates: bool,
    #[arg(
        long,
        default_value_t = 600,
        help = "How long one HTTP request to the server may take, in seconds: a write, a mark that data is written through a time, or a query"
    )]
    pub request_timeout_seconds: u64,
    #[arg(
        long,
        default_value_t = 1,
        help = "Write each chunk over this many connections at once; a series always goes over the same one, so its samples stay in time order (arms without a plan file)"
    )]
    pub write_connections: usize,
}

pub fn periodic_queries(
    matches: &clap::ArgMatches,
    protocol: &Protocol,
) -> anyhow::Result<Box<dyn EngineUnderTest>> {
    let options = <VictoriaMetricsOptions as clap::FromArgMatches>::from_arg_matches(matches)?;
    let cgroup = options.cgroup.source();
    let address = match (options.victoriametrics_url, &options.victoriametrics_deployment) {
        (Some(url), None) => VictoriaMetricsAddress::SingleNode(url),
        (None, Some(path)) => {
            if cgroup.is_some() {
                anyhow::bail!(
                    "a VictoriaMetrics cluster reads each component's control group from its deployment file, not from --server-cgroup-directory"
                );
            }
            VictoriaMetricsAddress::Cluster {
                deployment: ClusterDeployment::read(path).map_err(anyhow::Error::msg)?,
                scope: options.victoriametrics_scope.clone(),
                ssh_program: options.cgroup.ssh_program.clone(),
            }
        }
        _ => anyhow::bail!(
            "engine victoriametrics needs --victoriametrics-url (a single-node server) or --victoriametrics-deployment (a cluster)"
        ),
    };
    if protocol.warmup_runs + protocol.measured_runs != 1
        && options.victoriametrics_restart_command.is_none()
    {
        anyhow::bail!(
            "engine victoriametrics deletes an earlier run's series but the server keeps their data until a background merge drops it: pass --warmup-runs 0 --runs 1, or give --victoriametrics-restart-command"
        );
    }
    check_speed(options.speed)?;
    if options.write_connections == 0 {
        anyhow::bail!("--write-connections must be at least 1");
    }
    let mut engine = VictoriaMetricsEngine::with_request_senders(
        VictoriaMetricsServer {
            address,
            cgroup,
            stream_aggregation_config: options.victoriametrics_stream_aggregation_config,
            request_timeout: Duration::from_secs(options.request_timeout_seconds),
            speed: options.speed,
            write_connections: options.write_connections,
        },
        request_senders(matches),
    )?;
    engine.runs_per_arm = protocol.warmup_runs + protocol.measured_runs;
    engine.restart_command = options.victoriametrics_restart_command;
    engine.query_parameters = options.victoriametrics_query_parameters;
    engine.promql_rates = options.victoriametrics_promql_rates;
    Ok(Box::new(engine))
}

#[derive(clap::Args, Debug, Clone)]
pub struct VictoriaMetricsWriteThroughputOptions {
    #[arg(
        long,
        help = "The single-node VictoriaMetrics server's HTTP interface, for example http://127.0.0.1:8428; the load is written to its /api/v1/write"
    )]
    pub victoriametrics_url: Option<String>,
    #[command(flatten)]
    pub cgroup: ServerCgroupOptions,
    #[arg(
        long,
        default_value_t = 60,
        help = "How long one HTTP request to the server may take, in seconds"
    )]
    pub request_timeout_seconds: u64,
}

pub fn write_throughput(matches: &clap::ArgMatches) -> anyhow::Result<Box<dyn EngineUnderTest>> {
    let options =
        <VictoriaMetricsWriteThroughputOptions as clap::FromArgMatches>::from_arg_matches(matches)?;
    let Some(url) = options.victoriametrics_url else {
        anyhow::bail!(
            "engine victoriametrics measures write throughput on a single-node server: give --victoriametrics-url"
        );
    };
    Ok(Box::new(VictoriaMetricsEngine::new(
        VictoriaMetricsServer {
            address: VictoriaMetricsAddress::SingleNode(url),
            cgroup: options.cgroup.source(),
            stream_aggregation_config: None,
            request_timeout: Duration::from_secs(options.request_timeout_seconds),
            speed: None,
            write_connections: 1,
        },
    )?))
}
