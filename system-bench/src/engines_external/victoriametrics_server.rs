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

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use aqpbm_core::harness::cgroup::CgroupSource;
use aqpbm_core::harness::data::Sample;
use aqpbm_core::harness::engine::{
    Answers, ArmSpec, CpuAccounting, EngineDescription, EngineError, EngineUnderTest, Footprint,
    InstalledArm, PlanSummary, QueryLanguage, SampleChunk, SeriesLabels, StepReport, WorkloadSpec,
};
use serde_json::Value;

use super::plan_file::{PlanFile, PlanOperator, RangeKind, SummaryFamily};
use super::restart_command::restart_and_wait;
use super::server_cgroup::ServerCgroupOptions;
use super::victoriametrics::{
    translate, MetricsQlQuery, StreamAggregation, VictoriaMetricsDeployment,
};
use super::victoriametrics_hand_written::{
    is_hand_written, last_evaluation, loaded_rules, HandWritten, LoadedRule, VmalertMetrics,
};
use super::NodeId;
use crate::prometheus_api::query_text_arm::{
    ask_every_query, check_speed, queries_to_ask, write_chunk, QueryToAsk, Replay,
};
use aqpbm_core::harness::protocol::Protocol;

/// How to reach the server.
#[derive(Debug, Clone, PartialEq)]
pub struct VictoriaMetricsServer {
    /// The HTTP interface, e.g. `http://10.0.0.1:8428`.
    pub url: String,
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
}

/// A VictoriaMetrics server; see the module docs.
pub struct VictoriaMetricsEngine {
    server: VictoriaMetricsServer,
    http: VictoriaMetricsConnection,
    description: EngineDescription,
    /// Set while an arm is installed.
    arm_installed: Arc<AtomicBool>,
    /// The wall time of the newest sample any arm of this engine sent, in
    /// ms (0 before any).
    newest_sample_wall_ms: Arc<AtomicI64>,
    runs_per_arm: u32,
    installed_once: AtomicBool,
    restart_command: Option<String>,
    vmalert: Option<VmalertServer>,
}

/// A vmalert that evaluates the recording rules of hand-written arms against
/// the server and writes their results back to it (run in the server's
/// container, so its CPU and memory are in the server's cgroup).
#[derive(Debug, Clone, PartialEq)]
pub struct VmalertServer {
    /// Its HTTP interface, e.g. `http://10.0.0.1:8880`.
    pub url: String,
    /// Its `-rule` file on the server host, replaced for each arm with
    /// recording rules through the server's cgroup source.
    pub rules_file: PathBuf,
}

/// Installs so far in this process, for each install's config nonce.
static INSTALLS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// How long to wait for the server to apply a reloaded config.
const RELOAD_TIMEOUT: Duration = Duration::from_secs(10);
/// How often a wait polls the server's `/metrics`.
const POLL_INTERVAL: Duration = Duration::from_millis(50);
/// The least time a slice reaches the server before its window ends.
const BEFORE_WINDOW_END_MARGIN_MS: i64 = 100;
/// How far before a range MetricsQL reads a series for an instant query:
/// its silence interval (5 min) plus the larger of the range and the step
/// (5 min by default), where it finds the sample before the range that
/// `rate` and `increase` start from. An arm's data starts at least this
/// plus its longest range after the previous arm's newest sample, so no arm
/// reads another arm's samples of the same series.
const PREVIOUS_SAMPLE_LOOKBACK_MS: i64 = 600_000;
/// The least time between installing an arm and its first data, so the
/// data starts after the reloaded config's first tick.
const START_MARGIN_MS: i64 = 2_000;
const RESTART_READY_TIMEOUT: Duration = Duration::from_secs(120);

impl VictoriaMetricsEngine {
    /// Connects to the server and reads its version.
    pub fn new(server: VictoriaMetricsServer) -> Result<VictoriaMetricsEngine, EngineError> {
        let http = VictoriaMetricsConnection::new(&server.url, server.request_timeout);
        let metrics = ServerMetrics::parse(&http.get("/metrics", &[])?, "");
        let version = metrics
            .app_version
            .ok_or_else(|| EngineError("the server's /metrics has no vm_app_version".into()))?;
        Ok(VictoriaMetricsEngine {
            description: EngineDescription {
                id: "victoriametrics".into(),
                version,
                version_dirty: false,
                build_profile: "single-node".into(),
            },
            server,
            http,
            arm_installed: Arc::new(AtomicBool::new(false)),
            newest_sample_wall_ms: Arc::new(AtomicI64::new(0)),
            runs_per_arm: 1,
            installed_once: AtomicBool::new(false),
            restart_command: None,
            vmalert: None,
        })
    }

    /// The vmalert that runs hand-written arms' recording rules.
    pub fn with_vmalert(mut self, vmalert: VmalertServer) -> VictoriaMetricsEngine {
        self.vmalert = Some(vmalert);
        self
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
            RESTART_READY_TIMEOUT,
            || self.http.get("/metrics", &[]).is_ok(),
        )
        .inspect_err(|_| self.arm_installed.store(false, Ordering::SeqCst))
    }

    fn install_query_text(
        &self,
        workload: &WorkloadSpec,
    ) -> Result<Box<dyn InstalledArm>, EngineError> {
        let queries = queries_to_ask(workload, &[QueryLanguage::MetricsQl, QueryLanguage::PromQl])?;
        if self
            .arm_installed
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Err(EngineError(
                "a VictoriaMetrics arm is already installed: run this engine with --warmup 0 \
                 --runs 1"
                    .into(),
            ));
        }
        self.restart_after_the_first_install()?;
        let mut installed = VictoriaMetricsQueryTextArm {
            http: self.http.clone(),
            arm_installed: Arc::clone(&self.arm_installed),
            queries,
            metrics: workload.metric_names(),
            data_bytes_at_install: 0,
            replay: self
                .server
                .speed
                .map(|speed| Replay::new(speed, data_start_ms(workload))),
        };
        installed.delete_series()?;
        installed.http.force_flush()?;
        installed.data_bytes_at_install =
            ServerMetrics::parse(&installed.http.get("/metrics", &[])?, "").data_size_bytes;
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

    fn install(
        &self,
        workload: &WorkloadSpec,
        arm: &ArmSpec,
    ) -> Result<Box<dyn InstalledArm>, EngineError> {
        let Some(path) = arm.engine_options.get("plan_file").and_then(|p| p.as_str()) else {
            return self.install_query_text(workload);
        };
        if self.runs_per_arm != 1 {
            return Err(EngineError(
                "an arm with a plan file feeds its data on the wall clock, so it runs once: run \
                 it with --warmup 0 --runs 1"
                    .into(),
            ));
        }
        if self.server.speed.is_some() {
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
        let setup = if is_hand_written(&text) {
            hand_written_setup(&text, workload)
        } else {
            plan_setup(&text, workload)
        }
        .map_err(|error| EngineError(format!("plan file {path}: {error}")))?;
        let interval_ms = evaluation_interval_ms(workload)?;
        check_time_steps(workload, &setup.time_steps_ms, interval_ms)?;
        let vmalert = match (&setup.rules, &self.vmalert) {
            (Some(_), None) => {
                return Err(EngineError(
                    "an arm with recording rules loads them into vmalert: it needs \
                     --victoriametrics-vmalert-url and --victoriametrics-vmalert-rules-file"
                        .into(),
                ))
            }
            (Some(_), Some(vmalert)) => Some(vmalert.clone()),
            (None, _) => None,
        };
        if self
            .arm_installed
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Err(EngineError(
                "a VictoriaMetrics arm is already installed: wall-clock data runs one arm at a \
                 time, so run this engine with --warmup 0 --runs 1"
                    .into(),
            ));
        }
        self.restart_after_the_first_install()?;
        // From here on, dropping the arm unloads its config and frees the engine.
        let mut installed = VictoriaMetricsArm {
            http: self.http.clone(),
            cgroup,
            stream_aggregation_config,
            arm_installed: Arc::clone(&self.arm_installed),
            newest_sample_wall_ms: Arc::clone(&self.newest_sample_wall_ms),
            aggregation_name: String::new(),
            flush_counts: (0, BTreeMap::new()),
            queries: setup.queries,
            lead_ms: lead_ms(&setup.aggregations),
            aggregations: setup.aggregations,
            offset_ms: 0,
            too_old_at_install: 0,
            data_bytes_at_install: 0,
            summary: setup.summary,
            rules: None,
        };
        // Each install names its aggregators, so its config always differs
        // from the last one (a reload with unchanged bytes keeps the old
        // aggregators) and its metrics are told apart from earlier ones.
        installed.aggregation_name = format!(
            "install-{}-{}",
            std::process::id(),
            INSTALLS.fetch_add(1, Ordering::Relaxed)
        );
        let config = VictoriaMetricsDeployment {
            stream_aggregations: installed.aggregations.clone(),
            queries: Vec::new(),
            substitutions: Vec::new(),
            sharing_lost: Vec::new(),
        }
        .stream_aggregation_config_named(&installed.aggregation_name);
        installed.load_config(&config, installed.aggregations.len())?;
        if let (Some(spec), Some(vmalert)) = (&setup.rules, vmalert) {
            installed.rules = Some(InstalledRules::load(
                vmalert,
                installed.cgroup.clone(),
                spec,
                &installed.aggregation_name,
            )?);
        }
        installed.http.force_flush()?;
        let metrics = installed.metrics()?;
        installed.too_old_at_install = metrics.too_old_samples;
        installed.data_bytes_at_install = metrics.data_size_bytes;
        let flushes_at_install = metrics.flushes_by_position;
        let step_ms = installed
            .aggregations
            .iter()
            .map(|a| a.interval_ms)
            .chain(setup.time_steps_ms.iter().copied())
            .fold(
                least_common_multiple(1000, interval_ms),
                least_common_multiple,
            );
        let data_start = data_start_ms(workload);
        let earliest_start = now_ms()
            .max(self.newest_sample_wall_ms.load(Ordering::SeqCst) + setup.previous_arm_gap_ms);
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

/// What an arm with a plan file installs: from an ASAPPlanner plan or a
/// hand-written file.
struct ArmSetup {
    aggregations: Vec<StreamAggregation>,
    queries: Vec<RootQuery>,
    /// Per workload query: the evaluation time must be a multiple of it.
    time_steps_ms: Vec<u64>,
    summary: PlanSummary,
    previous_arm_gap_ms: i64,
    /// The recording rules to load into vmalert, if any.
    rules: Option<HandWritten>,
}

/// An ASAPPlanner plan file, translated by [`translate`].
fn plan_setup(text: &str, workload: &WorkloadSpec) -> Result<ArmSetup, String> {
    let plan = PlanFile::from_json(text).map_err(|error| error.to_string())?;
    let query_ids = query_ids_of(&plan, workload).map_err(|error| error.0)?;
    let deployment = translate(&plan).map_err(|error| error.to_string())?;
    let queries = query_ids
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
        .collect();
    let summary = plan_summary(&plan, &deployment);
    Ok(ArmSetup {
        aggregations: deployment.stream_aggregations.clone(),
        queries,
        time_steps_ms: deployment.queries.iter().map(|q| q.time_step_ms).collect(),
        summary,
        previous_arm_gap_ms: previous_arm_gap_ms(&plan),
        rules: None,
    })
}

/// A hand-written file: its stream aggregations, its recording rules (loaded
/// into vmalert) and its dashboard queries, which read the recorded series
/// (so no answer keeps `__name__`).
fn hand_written_setup(text: &str, workload: &WorkloadSpec) -> Result<ArmSetup, String> {
    let spec = HandWritten::from_json(text)?;
    spec.check_workload(workload)?;
    let queries = spec
        .queries
        .iter()
        .map(|query| RootQuery {
            id: query.id.clone(),
            expr: query.expr.clone(),
            metric_name: None,
            asked_from_ms: workload
                .query(&query.id)
                .and_then(|asked| workload.asked_from_ms(asked)),
        })
        .collect();
    let queries_text: Vec<&str> = spec.queries.iter().map(|q| q.expr.as_str()).collect();
    let summary = PlanSummary {
        text: format!(
            "# -streamAggr.config\n{}# vmalert rules\n{}# queries\n{}\n",
            spec.stream_aggregation_config(None),
            spec.rules_yaml(None),
            queries_text.join("\n")
        ),
        node_kinds: Vec::new(),
        stored_outputs: spec.recorded_series(),
        substitutions: spec
            .queries
            .iter()
            .filter_map(|q| {
                let difference = q.difference.as_ref()?;
                Some(format!(
                    "victoriametrics.hand_written ({}) at query {}: {difference}",
                    q.precompute, q.id
                ))
            })
            .collect(),
        sharing_lost: Vec::new(),
    };
    let previous_arm_gap_ms = spec
        .longest_counter_range_ms()
        .map_or(0, |range_ms| PREVIOUS_SAMPLE_LOOKBACK_MS + range_ms as i64);
    Ok(ArmSetup {
        aggregations: spec.stream_aggregations(),
        queries,
        time_steps_ms: spec.queries.iter().map(|q| q.time_step_ms).collect(),
        summary,
        previous_arm_gap_ms,
        rules: (!spec.recording_rules.is_empty()).then_some(spec),
    })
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

/// A query that reads stream outputs (or recorded series) answers right only
/// at a window end (or a rule's evaluation time), so its step must divide the
/// evaluation interval (the data start is moved to a step boundary by the
/// wall offset).
fn check_time_steps(
    workload: &WorkloadSpec,
    time_steps_ms: &[u64],
    interval_ms: u64,
) -> Result<(), EngineError> {
    for (query, &step_ms) in workload.queries.iter().zip(time_steps_ms) {
        if !interval_ms.is_multiple_of(step_ms) {
            return Err(EngineError(format!(
                "query {} reads stream outputs of {step_ms} ms windows, which do not divide its \
                 evaluation interval ({interval_ms} ms)",
                query.id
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
/// rounded down to a multiple of `step_ms`) at least [`START_MARGIN_MS`]
/// after `now_ms`. So the data's first window starts on a tick after the
/// config's load, even for a data start that is not a window end. Example:
/// now 1,000,000,500 ms, data from 10,000 ms, step 60,000 ms: 1,000,020,000
/// ms (the data starts at wall time 1,000,030,000 ms, after the tick at
/// 1,000,020,000 ms).
pub fn wall_offset_ms(now_ms: i64, data_start_ms: i64, step_ms: u64) -> i64 {
    let step = step_ms as i64;
    let boundary = data_start_ms.div_euclid(step) * step;
    let earliest = now_ms + START_MARGIN_MS - boundary;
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
    /// A hand-written arm's recording rules, loaded into vmalert.
    rules: Option<InstalledRules>,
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
        let deadline = Instant::now() + RELOAD_TIMEOUT;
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
                    std::thread::sleep(POLL_INTERVAL);
                }
                return Ok(());
            }
            if Instant::now() > deadline {
                return Err(EngineError("the server did not reload its config".into()));
            }
            std::thread::sleep(POLL_INTERVAL);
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
            std::thread::sleep(POLL_INTERVAL);
        }
    }
}

impl Drop for VictoriaMetricsArm {
    fn drop(&mut self) {
        // Best effort: stop the rules and the aggregators, so the next arm's
        // server does no work for this one.
        if let Some(rules) = &self.rules {
            let _ = rules.unload();
        }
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
                if now >= window_end - BEFORE_WINDOW_END_MARGIN_MS {
                    return Err(EngineError(format!(
                        "pacing: the slice ending at data time {} ms was sent {} ms before its \
                         {width} ms window ended, under {BEFORE_WINDOW_END_MARGIN_MS} ms",
                        slice.end_ms,
                        window_end - now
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
        let tick = chunk.end_ms + self.offset_ms;
        if self.rules.is_some() {
            // vmalert evaluates its rules at the tick plus its start phase
            // (0.1 s to 1.1 s), over what is searchable then: the chunk must
            // be searchable before the tick.
            self.http.force_flush()?;
            let now = now_ms();
            if now >= tick {
                return Err(EngineError(format!(
                    "pacing: the chunk ending at data time {} ms was searchable {} ms after its \
                     end, when vmalert may already have evaluated its rules",
                    chunk.end_ms,
                    now - tick
                )));
            }
        }
        // The chunk's windows end at its end: wait for it, then for their
        // flushes (the flush is ingest work).
        sleep_until_wall_ms(tick);
        self.wait_for_flushes(tick)?;
        if let Some(rules) = &self.rules {
            // The rules evaluated at the tick and written back are ingest
            // work too.
            rules.wait_for_evaluations(tick)?;
        }
        // Make the new rows and stream outputs searchable.
        self.http.force_flush()?;
        Ok(StepReport::default())
    }

    fn evaluate(&mut self, at_ms: i64) -> Result<(Answers, StepReport), EngineError> {
        let wall_ms = at_ms + self.offset_ms;
        // The chunk ending at `at_ms` was ingested (and flushed) already.
        if now_ms() < wall_ms {
            return Err(EngineError(format!(
                "evaluation at data time {at_ms} ms before its data was ingested"
            )));
        }
        let time = format!(
            "{}.{:03}",
            wall_ms.div_euclid(1000),
            wall_ms.rem_euclid(1000)
        );
        let mut answers = BTreeMap::new();
        let mut query_wall_ns = BTreeMap::new();
        for query in &self.queries {
            if query.asked_from_ms.is_some_and(|from_ms| at_ms < from_ms) {
                continue;
            }
            let asked = Instant::now();
            let body = self.http.get(
                "/api/v1/query",
                &[("query", &query.expr), ("time", &time), ("nocache", "1")],
            )?;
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

/// A hand-written arm's recording rules as vmalert runs them.
struct InstalledRules {
    http: VictoriaMetricsConnection,
    cgroup: CgroupSource,
    rules_file: PathBuf,
    rules: Vec<LoadedRule>,
    /// vmalert's counters after the rules loaded.
    at_install: VmalertMetrics,
}

/// How far after an interval boundary the rules are reloaded: with
/// `-group.maxStartDelay=1s`, each group then runs 0.1 s to 1.1 s after each
/// of its ticks.
const RULES_RELOAD_AFTER_TICK_MS: i64 = 100;

impl InstalledRules {
    /// Writes `spec`'s rules (groups named `<name>-<group>`) as vmalert's rule
    /// file, reloads it just after a tick of the rules' interval, and waits
    /// until vmalert runs every rule.
    fn load(
        vmalert: VmalertServer,
        cgroup: CgroupSource,
        spec: &HandWritten,
        name: &str,
    ) -> Result<InstalledRules, EngineError> {
        let http = VictoriaMetricsConnection::new(&vmalert.url, Duration::from_secs(60));
        let mut installed = InstalledRules {
            http,
            cgroup,
            rules_file: vmalert.rules_file,
            rules: Vec::new(),
            at_install: VmalertMetrics::default(),
        };
        let groups: Vec<(String, String, u64)> = spec
            .recording_rules
            .iter()
            .map(|rule| {
                (
                    spec.group_name(rule, Some(name)),
                    rule.record.clone(),
                    rule.interval_ms,
                )
            })
            .collect();
        let interval_ms = groups.iter().fold(1000, |step, &(_, _, interval)| {
            least_common_multiple(step, interval)
        }) as i64;
        let tick = now_ms().div_euclid(interval_ms) * interval_ms + interval_ms;
        installed.reload(
            &spec.rules_yaml(Some(name)),
            Some(tick + RULES_RELOAD_AFTER_TICK_MS),
        )?;
        let deadline = Instant::now() + RELOAD_TIMEOUT;
        loop {
            if let Some(rules) = loaded_rules(&installed.http.get("/api/v1/rules", &[])?, &groups)
                .map_err(EngineError)?
            {
                installed.rules = rules;
                break;
            }
            if Instant::now() > deadline {
                return Err(EngineError(
                    "vmalert did not load the recording rules".into(),
                ));
            }
            std::thread::sleep(POLL_INTERVAL);
        }
        installed.at_install = installed.metrics()?;
        Ok(installed)
    }

    fn metrics(&self) -> Result<VmalertMetrics, EngineError> {
        Ok(VmalertMetrics::parse(&self.http.get("/metrics", &[])?))
    }

    /// Replaces the rule file with `rules` and reloads it at wall time
    /// `at_ms` (or now); a refused file is an error.
    fn reload(&self, rules: &str, at_ms: Option<i64>) -> Result<(), EngineError> {
        let before = self.metrics()?;
        self.cgroup
            .replace_file_on_server_host(&self.rules_file, rules)
            .map_err(|error| EngineError(format!("writing the vmalert rules: {error}")))?;
        if let Some(at_ms) = at_ms {
            sleep_until_wall_ms(at_ms);
        }
        self.http.post("/-/reload")?;
        let deadline = Instant::now() + RELOAD_TIMEOUT;
        loop {
            let metrics = self.metrics()?;
            if metrics.reload_errors > before.reload_errors {
                return Err(EngineError(
                    "vmalert refused the recording rules (see its log)".into(),
                ));
            }
            if metrics.reloads > before.reloads {
                return Ok(());
            }
            if Instant::now() > deadline {
                return Err(EngineError("vmalert did not reload its rules".into()));
            }
            std::thread::sleep(POLL_INTERVAL);
        }
    }

    fn unload(&self) -> Result<(), EngineError> {
        self.reload("groups: []\n", None)
    }

    /// Waits until every rule due at wall time `tick` has evaluated at `tick`
    /// without an error and vmalert has written every row it made, failing
    /// if that takes past the rule's next tick.
    fn wait_for_evaluations(&self, tick: i64) -> Result<(), EngineError> {
        for rule in &self.rules {
            let interval = rule.interval_ms as i64;
            if tick.rem_euclid(interval) != 0 {
                continue;
            }
            loop {
                let answer = self.http.get(
                    "/api/v1/rule",
                    &[("group_id", &rule.group_id), ("rule_id", &rule.rule_id)],
                )?;
                match last_evaluation(&answer).map_err(EngineError)? {
                    Some((at, Some(error))) if at >= tick => {
                        return Err(EngineError(format!(
                            "vmalert rule {} at wall time {tick} ms: {error}",
                            rule.record
                        )))
                    }
                    Some((at, None)) if at >= tick => break,
                    _ => {}
                }
                if now_ms() > tick + interval {
                    return Err(EngineError(format!(
                        "vmalert did not evaluate rule {} at wall time {tick} ms within its \
                         interval",
                        rule.record
                    )));
                }
                std::thread::sleep(POLL_INTERVAL);
            }
        }
        loop {
            let metrics = self.metrics()?;
            if metrics.rows_dropped > self.at_install.rows_dropped
                || metrics.write_errors > self.at_install.write_errors
            {
                return Err(EngineError(format!(
                    "vmalert dropped {} rows ({} write errors) since the install",
                    metrics.rows_dropped - self.at_install.rows_dropped,
                    metrics.write_errors - self.at_install.write_errors
                )));
            }
            if metrics.rows_sent + metrics.rows_dropped >= metrics.rows_queued {
                return Ok(());
            }
            if now_ms() > tick + 60_000 {
                return Err(EngineError(
                    "vmalert did not write its rows to the server within 60 s".into(),
                ));
            }
            std::thread::sleep(POLL_INTERVAL);
        }
    }
}

struct VictoriaMetricsQueryTextArm {
    http: VictoriaMetricsConnection,
    arm_installed: Arc<AtomicBool>,
    queries: Vec<QueryToAsk>,
    metrics: Vec<String>,
    data_bytes_at_install: u64,
    replay: Option<Replay>,
}

impl VictoriaMetricsQueryTextArm {
    fn delete_series(&self) -> Result<(), EngineError> {
        for metric in &self.metrics {
            VictoriaMetricsConnection::text(
                self.http
                    .agent
                    .post(&format!(
                        "{}/api/v1/admin/tsdb/delete_series",
                        self.http.url
                    ))
                    .query("match[]", &format!("{{__name__={metric:?}}}"))
                    .call(),
                &self.http.url,
            )?;
        }
        Ok(())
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
        write_chunk(
            &self.http.agent,
            &self.http.url,
            chunk,
            self.replay.as_mut(),
        )?;
        if let Some(replay) = &mut self.replay {
            replay.wait_until(chunk.end_ms);
        }
        self.http.force_flush()?;
        Ok(StepReport::default())
    }

    fn evaluate(&mut self, at_ms: i64) -> Result<(Answers, StepReport), EngineError> {
        ask_every_query(
            &self.http.agent,
            &self.http.url,
            &self.queries,
            at_ms,
            &[("nocache", "1")],
        )
    }

    fn footprint(&self) -> Result<Footprint, EngineError> {
        self.http.force_flush()?;
        Ok(Footprint {
            view_bytes: 0,
            raw_retained_bytes: ServerMetrics::parse(&self.http.get("/metrics", &[])?, "")
                .data_size_bytes
                .saturating_sub(self.data_bytes_at_install),
            peak_bytes: None,
        })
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

    pub fn new(url: &str, timeout: Duration) -> VictoriaMetricsConnection {
        VictoriaMetricsConnection {
            agent: ureq::AgentBuilder::new()
                .timeout_connect(Duration::from_secs(5))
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

    fn text(sent: Result<ureq::Response, ureq::Error>, url: &str) -> Result<String, EngineError> {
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
    #[arg(long)]
    pub victoriametrics_url: Option<String>,
    /// The server's `-streamAggr.config` file on the server host, replaced
    /// for each arm with a plan file (engine `victoriametrics`).
    #[arg(long)]
    pub victoriametrics_stream_aggregation_config: Option<PathBuf>,
    #[arg(
        long,
        help = "Replay the data at this many times its own rate: a sample is written no earlier than its time after the data start divided by this, counted from the first write (arms without a plan file); omitted writes as fast as the server accepts"
    )]
    pub speed: Option<f64>,
    #[command(flatten)]
    pub cgroup: ServerCgroupOptions,
    #[arg(
        long,
        help = "A shell command that restarts the VictoriaMetrics server with its data deleted, e.g. `scripts/extbench-up-victoriametrics.sh restart /data/run-1/victoriametrics`, run before every install after the first and followed by a wait of up to 120 s for the server to answer: each run of an arm then starts on an empty server, so an arm without a plan file can run with warm-up and more than one measured run (engine `victoriametrics`)"
    )]
    pub victoriametrics_restart_command: Option<String>,
    /// A vmalert's HTTP interface, e.g. `http://10.0.0.1:8880`, that runs the
    /// recording rules of hand-written arms against the server (engine
    /// `victoriametrics`; `scripts/extbench-up-victoriametrics.sh` starts one
    /// with `VMALERT_PORT`).
    #[arg(long)]
    pub victoriametrics_vmalert_url: Option<String>,
    /// That vmalert's `-rule` file on the server host, replaced for each arm
    /// with recording rules (engine `victoriametrics`).
    #[arg(long)]
    pub victoriametrics_vmalert_rules_file: Option<PathBuf>,
}

pub fn periodic_queries(
    matches: &clap::ArgMatches,
    protocol: &Protocol,
) -> anyhow::Result<Box<dyn EngineUnderTest>> {
    let options = <VictoriaMetricsOptions as clap::FromArgMatches>::from_arg_matches(matches)?;
    let Some(url) = options.victoriametrics_url else {
        anyhow::bail!("engine victoriametrics needs --victoriametrics-url");
    };
    let cgroup = options.cgroup.source();
    if protocol.warmup_runs + protocol.measured_runs != 1
        && options.victoriametrics_restart_command.is_none()
    {
        anyhow::bail!(
            "engine victoriametrics deletes an earlier run's series but the server keeps their data until a background merge drops it: pass --warmup 0 --runs 1, or give --victoriametrics-restart-command"
        );
    }
    check_speed(options.speed)?;
    let mut engine = VictoriaMetricsEngine::new(VictoriaMetricsServer {
        url,
        cgroup,
        stream_aggregation_config: options.victoriametrics_stream_aggregation_config,
        request_timeout: Duration::from_secs(600),
        speed: options.speed,
    })?;
    engine.runs_per_arm = protocol.warmup_runs + protocol.measured_runs;
    engine.restart_command = options.victoriametrics_restart_command;
    match (
        options.victoriametrics_vmalert_url,
        options.victoriametrics_vmalert_rules_file,
    ) {
        (Some(url), Some(rules_file)) => {
            engine = engine.with_vmalert(VmalertServer { url, rules_file });
        }
        (None, None) => {}
        _ => anyhow::bail!(
            "--victoriametrics-vmalert-url and --victoriametrics-vmalert-rules-file go together"
        ),
    }
    Ok(Box::new(engine))
}
