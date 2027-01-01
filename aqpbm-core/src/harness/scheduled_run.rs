use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::harness::cgroup::CgroupMemory;
use crate::harness::cpu_and_memory_over_time::{
    CpuAndMemoryOverTime, CpuAndMemorySampler, SampledSource,
};
use crate::harness::cpu_by_thread_name::{CpuByThreadName, ServerThreads};
use crate::harness::cpu_profile::CpuProfiler;
use crate::harness::data::{PreparedDataLocation, SampleChunk};
use crate::harness::engine::{
    ArmSpec, CpuAccounting, EngineUnderTest, Footprint, InstalledArm, RequestAnswer, RequestError,
    RequestExchange, RequestSender, TransferredBytes, WorkloadSpec,
};
use crate::harness::prepared_data::{check_scheduled_data, PreparedSet, ReadAhead};
use crate::harness::protocol::{percentile, LoadProbe, ProcessCpuFiles, Protocol};
use crate::harness::schedule::{
    read_schedule, requests_of_users, ScheduledRequest, ScheduledRunSettings, WrittenThrough,
};
use crate::harness::server_machines::{
    HostAccess, InterfaceCounters, InterfaceReading, NetworkInterface, NetworkSampler,
    ServerCgroups, ServerComponent,
};
use crate::settings::{additional_percentiles, milliseconds, settings, Area, SettingValues};

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum ScheduledRunError {
    #[error("{0}")]
    Setup(String),
    #[error("writing data through {through_ms} ms: {message}")]
    Write { through_ms: i64, message: String },
    #[error("recording the run: {0}")]
    Record(String),
}

fn setup(message: impl std::fmt::Display) -> ScheduledRunError {
    ScheduledRunError::Setup(message.to_string())
}

fn record_error(error: impl std::fmt::Display) -> ScheduledRunError {
    ScheduledRunError::Record(error.to_string())
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WriteTotals {
    pub writes: u64,
    pub samples: u64,
    pub wall_ns: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_cpu_ns: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sent_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub received_bytes: Option<u64>,
}

impl WriteTotals {
    fn add(
        &mut self,
        samples: u64,
        wall_ns: u64,
        server_cpu_ns: Option<u64>,
        transferred: Option<TransferredBytes>,
    ) {
        self.writes += 1;
        self.samples += samples;
        self.wall_ns += wall_ns;
        if let Some(cpu) = server_cpu_ns {
            *self.server_cpu_ns.get_or_insert(0) += cpu;
        }
        if let Some(bytes) = transferred {
            *self.sent_bytes.get_or_insert(0) += bytes.sent_bytes;
            *self.received_bytes.get_or_insert(0) += bytes.received_bytes;
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RequestTotals {
    pub class: String,
    pub kind: String,
    pub requests: u64,
    pub answered: u64,
    pub failed: u64,
    pub wall_ms_median: f64,
    pub wall_ms_p90: f64,
    pub wall_ms_p99: f64,
    pub wall_ms_max: f64,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub wall_ms_additional: BTreeMap<String, f64>,
    pub wall_ms_sum: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_cpu_ms_sum: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sent_bytes_sum: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub received_bytes_sum: Option<u64>,
}

/// How many of a repeating query's answers arrived before the user that asked
/// sent the query again. The time counts from when the request was due, so
/// waiting for a free sender counts too.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OnTimeTotals {
    pub query: String,
    /// The query's period as the run replays it: divided by the speed.
    pub period_wall_ms: f64,
    pub requests: u64,
    pub on_time: u64,
    pub answered_late: u64,
    /// Failed, or not sent because the run stopped.
    pub not_answered: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NetworkTotals {
    pub machine: String,
    pub interface: String,
    pub received_bytes: u64,
    pub sent_bytes: u64,
    pub seconds: f64,
    pub received_bytes_per_second: f64,
    pub sent_bytes_per_second: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ComponentTotals {
    pub component: String,
    pub machine: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_cpu_ns_whole_run: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_memory_before: Option<CgroupMemory>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_memory_after: Option<CgroupMemory>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Stopped {
    pub written_through_ms: i64,
    pub error: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScheduledSummary {
    pub engine: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub benchmark_settings: Option<SettingValues>,
    pub workload: String,
    pub arm: String,
    pub settings: ScheduledRunSettings,
    pub data_after_ms: i64,
    pub data_through_ms: i64,
    pub data_first_ms: Option<i64>,
    pub requests: u64,
    pub answered: u64,
    pub failed: u64,
    #[serde(default)]
    pub not_sent: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stopped: Option<Stopped>,
    pub window_before_data: u64,
    /// Requests answered although, when they were sent, a sample of their window
    /// that was due had not been written yet. Such an answer may lack it.
    #[serde(default)]
    pub answered_before_data_written: u64,
    pub core_busy: u64,
    pub idle_checks: u64,
    pub idle_checks_busy: u64,
    pub samples_not_written: u64,
    pub writes_before_first_request: WriteTotals,
    pub writes_after_first_request: WriteTotals,
    pub by_class_and_kind: Vec<RequestTotals>,
    /// Per repeating query, in a run with a speed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub on_time_by_query: Vec<OnTimeTotals>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sent_late_ms_p99: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sent_late_ms_max: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness_write_late_ms_p99: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness_write_late_ms_max: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness_request_late_ms_p99: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness_request_late_ms_max: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness_kept_time: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queued_ms_p99: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queued_ms_max: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_behind_requests: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_behind_ms_p99: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_behind_ms_max: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_cpu_ns_whole_run: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_cpu_by_thread_name_whole_run: Option<CpuByThreadName>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_memory_before: Option<CgroupMemory>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_memory_after: Option<CgroupMemory>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub server_components: Vec<ComponentTotals>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_bytes: Option<TransferredBytes>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub network: Vec<NetworkTotals>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub footprint: Option<Footprint>,
    pub wall_seconds: f64,
    pub requests_file: String,
    pub writes_file: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_cpu_by_second_file: Option<String>,
    /// One SVG per server component, in a run with flame graphs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub flame_graph_files: Vec<String>,
    /// The components without one, and why: the run's numbers stand without it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub flame_graph_errors: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_and_memory_over_time: Option<CpuAndMemoryOverTime>,
}

#[derive(Serialize)]
struct WriteRecord {
    through_ms: i64,
    samples: u64,
    wall_ns: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    server_cpu_ns: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    harness_late_ms: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sent_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    received_bytes: Option<u64>,
    before_first_request: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    flush_only: bool,
}

#[derive(Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
enum Outcome<'a> {
    Answered {},
    Failed { status: Option<u16>, error: &'a str },
}

type Answer = Result<String, RequestError>;

fn wall_ns_until_answer_read(started: Instant, exchange: &RequestExchange) -> u64 {
    exchange
        .answer_read_at
        .unwrap_or_else(Instant::now)
        .saturating_duration_since(started)
        .as_nanos() as u64
}

fn answer_of(exchange: RequestExchange) -> (Answer, Option<TransferredBytes>) {
    let answer = exchange.outcome.and_then(|answer| match answer {
        RequestAnswer::Recorded(text) => Ok(text),
        RequestAnswer::Parsed(response) => {
            serde_json::to_string(&response).map_err(|error| RequestError {
                status: None,
                message: format!("writing the answer as JSON: {error}"),
            })
        }
    });
    (answer, exchange.transferred_bytes)
}

#[derive(Serialize)]
struct RequestRecord<'a> {
    index: u64,
    send_ms: i64,
    #[serde(skip_serializing_if = "is_first_user")]
    user: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    on_time: Option<bool>,
    query: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    class: Option<&'a str>,
    kind: &'static str,
    query_data_age_ms: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    sent_late_ms: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    harness_late_ms: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    queued_ms: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    data_written_through_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    data_behind_ms: Option<i64>,
    wall_ns: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    server_cpu_ns: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sent_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    received_bytes: Option<u64>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    core_busy: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    window_before_data: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    answered_before_data_written: bool,
    #[serde(flatten)]
    outcome: Outcome<'a>,
}

fn is_first_user(user: &usize) -> bool {
    *user == 0
}

type JsonLinesOut = zstd::stream::write::Encoder<'static, BufWriter<File>>;

fn create_json_lines(path: &Path) -> Result<JsonLinesOut, ScheduledRunError> {
    let file = File::create(path)
        .map_err(|error| record_error(format!("creating {}: {error}", path.display())))?;
    let mut out = zstd::stream::write::Encoder::new(
        BufWriter::with_capacity(settings().file_buffer_bytes, file),
        settings().result_compression_level,
    )
    .map_err(record_error)?;
    out.multithread(settings().result_compression_threads)
        .map_err(record_error)?;
    Ok(out)
}

fn write_line(out: &mut JsonLinesOut, value: &impl Serialize) -> Result<(), ScheduledRunError> {
    serde_json::to_writer(&mut *out, value).map_err(record_error)?;
    out.write_all(b"\n").map_err(record_error)
}

fn write_request_line(
    out: &mut JsonLinesOut,
    record: &RequestRecord,
    response: Option<&str>,
) -> Result<(), ScheduledRunError> {
    let Some(response) = response else {
        return write_line(out, record);
    };
    let line = serde_json::to_vec(record).map_err(record_error)?;
    let head = line
        .strip_suffix(b"}")
        .ok_or_else(|| record_error("a record is a JSON object"))?;
    out.write_all(head).map_err(record_error)?;
    out.write_all(b",\"response\":").map_err(record_error)?;
    out.write_all(response.as_bytes()).map_err(record_error)?;
    out.write_all(b"}\n").map_err(record_error)
}

fn finish_json_lines(out: JsonLinesOut) -> Result<(), ScheduledRunError> {
    out.finish()
        .map_err(record_error)?
        .flush()
        .map_err(record_error)
}

fn cgroup_cpu(cgroups: Option<&ServerCgroups>) -> Option<u64> {
    cgroups.and_then(ServerCgroups::cpu_ns)
}

#[derive(Default)]
struct Group {
    requests: u64,
    answered: u64,
    failed: u64,
    wall_ns: Vec<u64>,
    server_cpu_ns: Option<u64>,
    transferred: Option<TransferredBytes>,
}

fn group_totals(groups: BTreeMap<(String, &'static str), Group>) -> Vec<RequestTotals> {
    groups
        .into_iter()
        .map(|((class, kind), mut group)| {
            group.wall_ns.sort_unstable();
            RequestTotals {
                class,
                kind: kind.to_string(),
                requests: group.requests,
                answered: group.answered,
                failed: group.failed,
                wall_ms_median: percentile(&group.wall_ns, 0.5),
                wall_ms_p90: percentile(&group.wall_ns, 0.9),
                wall_ms_p99: percentile(&group.wall_ns, 0.99),
                wall_ms_max: percentile(&group.wall_ns, 1.0),
                wall_ms_additional: additional_percentiles(|fraction| {
                    (!group.wall_ns.is_empty()).then(|| percentile(&group.wall_ns, fraction))
                }),
                wall_ms_sum: group.wall_ns.iter().sum::<u64>() as f64 / 1e6,
                server_cpu_ms_sum: group.server_cpu_ns.map(|ns| ns as f64 / 1e6),
                sent_bytes_sum: group.transferred.map(|bytes| bytes.sent_bytes),
                received_bytes_sum: group.transferred.map(|bytes| bytes.received_bytes),
            }
        })
        .collect()
}

#[derive(Clone, Copy)]
struct Pace {
    paced_from: Instant,
    first_send: i64,
    speed: f64,
    written_through: WrittenThrough,
}

impl Pace {
    fn wall_at(&self, send_ms: i64) -> Instant {
        self.paced_from
            + Duration::from_secs_f64(
                (send_ms - self.first_send).max(0) as f64 / 1000.0 / self.speed,
            )
    }

    fn data_due_ms(&self, now: Instant) -> i64 {
        let elapsed_ms =
            now.saturating_duration_since(self.paced_from).as_secs_f64() * 1000.0 * self.speed;
        target_of(self.written_through, self.first_send + elapsed_ms as i64)
    }

    fn data_due_at(&self, data_ms: i64) -> Instant {
        match self.written_through {
            WrittenThrough::SendTime { lag_ms } => self.wall_at(data_ms.saturating_add(lag_ms)),
            WrittenThrough::DataEnd => self.paced_from,
        }
    }
}

/// How far the data is written.
#[derive(Debug, Clone, Copy)]
struct Written {
    through_ms: i64,
    /// The time of the first sample not written yet; `None` after the last one.
    next_sample_ms: Option<i64>,
}

struct DataWriter {
    cursor: ReadAhead,
    written_through_ms: i64,
    samples_per_write: usize,
    flush_each_write: bool,
    batch_samples: usize,
    batch_wait: Duration,
    empty_writes_advance_visible_time: bool,
    out: JsonLinesOut,
    before: WriteTotals,
    after: WriteTotals,
    pace: Option<Pace>,
    acked: Arc<Mutex<Written>>,
    last_acked_at: Option<Instant>,
    harness_late_ms: Vec<f64>,
}

impl DataWriter {
    fn written(&mut self) -> Result<Written, ScheduledRunError> {
        let through_ms = self.written_through_ms;
        let next_sample_ms = self
            .cursor
            .next_ms()
            .map_err(|error| ScheduledRunError::Write {
                through_ms,
                message: format!("{error:#}"),
            })?;
        Ok(Written {
            through_ms,
            next_sample_ms,
        })
    }

    /// Tells the senders how far the data is written.
    fn publish_written(&mut self) -> Result<(), ScheduledRunError> {
        let written = self.written()?;
        *self.acked.lock().expect("acked lock") = written;
        Ok(())
    }

    fn write_through(
        &mut self,
        install: &mut dyn InstalledArm,
        target_ms: i64,
        cgroup: Option<&ServerCgroups>,
        before_first_request: bool,
    ) -> Result<(), ScheduledRunError> {
        if !self.empty_writes_advance_visible_time && !self.samples_due(target_ms)? {
            if target_ms > self.written_through_ms {
                self.written_through_ms = target_ms;
                self.publish_written()?;
            }
            return Ok(());
        }
        self.write_samples_through(install, target_ms, cgroup, before_first_request)
    }

    fn write_samples_through(
        &mut self,
        install: &mut dyn InstalledArm,
        target_ms: i64,
        cgroup: Option<&ServerCgroups>,
        before_first_request: bool,
    ) -> Result<(), ScheduledRunError> {
        let write_error = |error: anyhow::Error| ScheduledRunError::Write {
            through_ms: target_ms,
            message: format!("{error:#}"),
        };
        if target_ms <= self.written_through_ms
            && self
                .cursor
                .next_ms()
                .map_err(write_error)?
                .is_none_or(|next| next > target_ms)
        {
            return Ok(());
        }
        loop {
            let samples = self
                .cursor
                .take_through(target_ms, self.samples_per_write)
                .map_err(write_error)?;
            let more = self
                .cursor
                .next_ms()
                .map_err(write_error)?
                .is_some_and(|next| next <= target_ms);
            let end_ms = match (more, target_ms) {
                (false, i64::MAX) => samples.last().map_or(self.written_through_ms, |s| s.ts_ms),
                (false, target) => target,
                (true, _) => samples.last().map_or(target_ms, |s| s.ts_ms),
            };
            let count = samples.len() as u64;
            if count == 0 && end_ms <= self.written_through_ms {
                return Ok(());
            }
            let first_ms = samples.first().map_or(end_ms, |sample| sample.ts_ms);
            let chunk = SampleChunk { end_ms, samples };
            let cpu_before = cgroup_cpu(cgroup);
            let started = Instant::now();
            let harness_late_ms = self.pace.map(|pace| {
                let waited = pace.data_due_at(first_ms) + self.batch_wait;
                let batch_ready = chunk
                    .samples
                    .get(self.batch_samples - 1)
                    .map_or(waited, |sample| waited.min(pace.data_due_at(sample.ts_ms)));
                let ready = self
                    .last_acked_at
                    .map_or(batch_ready, |acked| acked.max(batch_ready));
                started.saturating_duration_since(ready).as_secs_f64() * 1000.0
            });
            let transferred = install
                .ingest(&chunk)
                .and_then(|report| {
                    if self.flush_each_write {
                        install.flush()?;
                    }
                    Ok(report.transferred_bytes)
                })
                .map_err(|error| ScheduledRunError::Write {
                    through_ms: end_ms,
                    message: error.to_string(),
                })?;
            let wall_ns = started.elapsed().as_nanos() as u64;
            let server_cpu_ns = cpu_before
                .zip(cgroup_cpu(cgroup))
                .map(|(a, b)| b.saturating_sub(a));
            self.written_through_ms = self.written_through_ms.max(end_ms);
            self.publish_written()?;
            self.last_acked_at = Some(Instant::now());
            self.cursor.discard(chunk.samples);
            if let Some(late) = harness_late_ms {
                self.harness_late_ms.push(late);
            }
            write_line(
                &mut self.out,
                &WriteRecord {
                    through_ms: end_ms,
                    samples: count,
                    wall_ns,
                    server_cpu_ns,
                    harness_late_ms,
                    sent_bytes: transferred.map(|bytes| bytes.sent_bytes),
                    received_bytes: transferred.map(|bytes| bytes.received_bytes),
                    before_first_request,
                    flush_only: false,
                },
            )?;
            if before_first_request {
                self.before.add(count, wall_ns, server_cpu_ns, transferred);
            } else {
                self.after.add(count, wall_ns, server_cpu_ns, transferred);
            }
            if !more {
                return Ok(());
            }
        }
    }

    fn flush_unless_each_write_was(
        &mut self,
        install: &mut dyn InstalledArm,
        cgroup: Option<&ServerCgroups>,
    ) -> Result<(), ScheduledRunError> {
        if self.flush_each_write {
            return Ok(());
        }
        let cpu_before = cgroup_cpu(cgroup);
        let started = Instant::now();
        install.flush().map_err(|error| ScheduledRunError::Write {
            through_ms: self.written_through_ms,
            message: error.to_string(),
        })?;
        let wall_ns = started.elapsed().as_nanos() as u64;
        let server_cpu_ns = cpu_before
            .zip(cgroup_cpu(cgroup))
            .map(|(a, b)| b.saturating_sub(a));
        write_line(
            &mut self.out,
            &WriteRecord {
                through_ms: self.written_through_ms,
                samples: 0,
                wall_ns,
                server_cpu_ns,
                harness_late_ms: None,
                sent_bytes: None,
                received_bytes: None,
                before_first_request: true,
                flush_only: true,
            },
        )?;
        self.before.add(0, wall_ns, server_cpu_ns, None);
        Ok(())
    }

    fn samples_due(&mut self, target_ms: i64) -> Result<bool, ScheduledRunError> {
        Ok(self
            .cursor
            .next_ms()
            .map_err(|error| ScheduledRunError::Write {
                through_ms: target_ms,
                message: format!("{error:#}"),
            })?
            .is_some_and(|next| next <= target_ms))
    }

    fn advance_without_samples(
        &mut self,
        install: &mut dyn InstalledArm,
        target_ms: i64,
        cgroup: Option<&ServerCgroups>,
    ) -> Result<(), ScheduledRunError> {
        if target_ms <= self.written_through_ms {
            return Ok(());
        }
        if !self.empty_writes_advance_visible_time {
            self.written_through_ms = target_ms;
            self.publish_written()?;
            return Ok(());
        }
        if self
            .last_acked_at
            .is_some_and(|acked| acked.elapsed() < milliseconds(settings().empty_write_interval_ms))
        {
            return Ok(());
        }
        self.write_through(install, target_ms, cgroup, false)
    }

    fn batch_due(&mut self, target_ms: i64, now: Instant) -> Result<bool, ScheduledRunError> {
        let pace = self.pace.expect("a paced writer");
        let peek_error = |error: anyhow::Error| ScheduledRunError::Write {
            through_ms: target_ms,
            message: format!("{error:#}"),
        };
        if self
            .cursor
            .ms_at(self.batch_samples - 1)
            .map_err(peek_error)?
            .is_some_and(|ms| ms <= target_ms)
        {
            return Ok(true);
        }
        let opened_ms = match self.cursor.next_ms().map_err(peek_error)? {
            Some(next) if next <= target_ms => next,
            _ if target_ms > self.written_through_ms => self.written_through_ms.saturating_add(1),
            _ => return Ok(false),
        };
        Ok(now >= pace.data_due_at(opened_ms) + self.batch_wait)
    }

    fn next_batch_at(&mut self, final_target: i64) -> Result<Option<Instant>, ScheduledRunError> {
        let pace = self.pace.expect("a paced writer");
        let peek_error = |error: anyhow::Error| ScheduledRunError::Write {
            through_ms: final_target,
            message: format!("{error:#}"),
        };
        let Some(next) = self
            .cursor
            .next_ms()
            .map_err(peek_error)?
            .filter(|next| *next <= final_target)
        else {
            return Ok(None);
        };
        let waited = pace.data_due_at(next) + self.batch_wait;
        Ok(Some(
            match self
                .cursor
                .ms_at(self.batch_samples - 1)
                .map_err(peek_error)?
                .filter(|ms| *ms <= final_target)
            {
                Some(full) => waited.min(pace.data_due_at(full)),
                None => waited,
            },
        ))
    }
}

fn target_of(written_through: WrittenThrough, send_ms: i64) -> i64 {
    match written_through {
        WrittenThrough::SendTime { lag_ms } => send_ms.saturating_sub(lag_ms),
        WrittenThrough::DataEnd => i64::MAX,
    }
}

struct RequestLog {
    out: JsonLinesOut,
    groups: BTreeMap<(String, &'static str), Group>,
    sent_late: Vec<f64>,
    answered: u64,
    failed: u64,
    not_sent: u64,
    recorded: std::collections::HashSet<u64>,
    held: BTreeMap<usize, Finished>,
    next_to_record: usize,
    window_before_data: u64,
    answered_before_data_written: u64,
    written_through: WrittenThrough,
    core_busy: u64,
    harness_late: Vec<f64>,
    queued: Vec<f64>,
    data_behind: Vec<f64>,
    transferred: Option<TransferredBytes>,
    speed: Option<f64>,
    on_time: BTreeMap<String, OnTimeTotals>,
}

#[derive(Debug, Clone, Copy)]
struct SentTiming {
    sent_late_ms: f64,
    harness_late_ms: f64,
    queued_ms: f64,
    written: Written,
    data_behind_ms: i64,
}

struct Finished {
    position: usize,
    outcome: Answer,
    transferred: Option<TransferredBytes>,
    wall_ns: u64,
    timing: Option<SentTiming>,
}

impl RequestLog {
    /// Counts the request toward its query's [`OnTimeTotals`]. `arrived_ms`:
    /// how long after the request was due its answer arrived; `None` without
    /// an answer. Returns `None` for a request without a deadline.
    fn count_on_time(
        &mut self,
        request: &ScheduledRequest,
        arrived_ms: Option<f64>,
    ) -> Option<bool> {
        let period_wall_ms = request.period_ms? as f64 / self.speed?;
        let on_time = arrived_ms.is_some_and(|ms| ms <= period_wall_ms);
        let totals = self
            .on_time
            .entry(request.query.id.clone())
            .or_insert_with(|| OnTimeTotals {
                query: request.query.id.clone(),
                period_wall_ms,
                ..OnTimeTotals::default()
            });
        // A query of several rules: the shortest period.
        totals.period_wall_ms = totals.period_wall_ms.min(period_wall_ms);
        totals.requests += 1;
        match arrived_ms {
            Some(_) if on_time => totals.on_time += 1,
            Some(_) => totals.answered_late += 1,
            None => totals.not_answered += 1,
        }
        Some(on_time)
    }

    fn hold(&mut self, finished: Finished) {
        self.held.insert(finished.position, finished);
    }

    fn record_held_in_order(
        &mut self,
        requests: &[ScheduledRequest],
        window_before: &dyn Fn(&ScheduledRequest) -> bool,
    ) -> Result<(), ScheduledRunError> {
        while let Some(held) = self.held.remove(&self.next_to_record) {
            let request = &requests[self.next_to_record];
            self.record(
                request,
                &held.outcome,
                held.transferred,
                held.wall_ns,
                None,
                None,
                held.timing,
                held.timing.map(|timing| timing.written),
                false,
                window_before(request),
            )?;
            self.next_to_record += 1;
        }
        Ok(())
    }

    fn record_not_sent(
        &mut self,
        request: &ScheduledRequest,
        error: &str,
        window_before_data: bool,
    ) -> Result<(), ScheduledRunError> {
        self.not_sent += 1;
        let on_time = self.count_on_time(request, None);
        self.recorded.insert(request.index);
        write_line(
            &mut self.out,
            &RequestRecord {
                index: request.index,
                send_ms: request.send_ms,
                user: request.user,
                on_time,
                query: &request.query.id,
                class: request.class.as_deref(),
                kind: request.kind.name(),
                query_data_age_ms: request.query_data_age_ms(),
                sent_late_ms: None,
                harness_late_ms: None,
                queued_ms: None,
                data_written_through_ms: None,
                data_behind_ms: None,
                wall_ns: 0,
                server_cpu_ns: None,
                sent_bytes: None,
                received_bytes: None,
                core_busy: false,
                window_before_data,
                answered_before_data_written: false,
                outcome: Outcome::Failed {
                    status: None,
                    error,
                },
            },
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn record(
        &mut self,
        request: &ScheduledRequest,
        outcome: &Answer,
        transferred: Option<TransferredBytes>,
        wall_ns: u64,
        server_cpu_ns: Option<u64>,
        sent_late_ms: Option<f64>,
        sent: Option<SentTiming>,
        written: Option<Written>,
        core_busy: bool,
        window_before_data: bool,
    ) -> Result<(), ScheduledRunError> {
        let sent_late_ms = sent_late_ms.or(sent.map(|timing| timing.sent_late_ms));
        let on_time = self.count_on_time(
            request,
            outcome
                .is_ok()
                .then(|| sent_late_ms.unwrap_or(0.0) + wall_ns as f64 / 1e6),
        );
        if let Some(timing) = sent {
            self.harness_late.push(timing.harness_late_ms);
            self.queued.push(timing.queued_ms);
            if timing.data_behind_ms > 0 {
                self.data_behind.push(timing.data_behind_ms as f64);
            }
        }
        // Data the schedule holds back on purpose (written_through_lag_ms) is not missing.
        let due_ms = target_of(self.written_through, request.send_ms);
        let needed_ms = request.request.query_end_ms().min(due_ms);
        let answered_before_data_written = outcome.is_ok()
            && written
                .and_then(|written| written.next_sample_ms)
                .is_some_and(|next_sample_ms| next_sample_ms <= needed_ms);
        self.answered_before_data_written += answered_before_data_written as u64;
        let kind = request.kind.name();
        let group = self
            .groups
            .entry((request.class.clone().unwrap_or_default(), kind))
            .or_default();
        group.requests += 1;
        group.wall_ns.push(wall_ns);
        if let Some(cpu) = server_cpu_ns {
            *group.server_cpu_ns.get_or_insert(0) += cpu;
        }
        if let Some(bytes) = transferred {
            group.transferred.get_or_insert_default().add(bytes);
            self.transferred.get_or_insert_default().add(bytes);
        }
        let (outcome, response) = match outcome {
            Ok(response) => {
                group.answered += 1;
                self.answered += 1;
                (Outcome::Answered {}, Some(response.as_str()))
            }
            Err(error) => {
                group.failed += 1;
                self.failed += 1;
                (
                    Outcome::Failed {
                        status: error.status,
                        error: &error.message,
                    },
                    None,
                )
            }
        };
        if let Some(late) = sent_late_ms {
            self.sent_late.push(late);
        }
        self.window_before_data += window_before_data as u64;
        self.core_busy += core_busy as u64;
        self.recorded.insert(request.index);
        write_request_line(
            &mut self.out,
            &RequestRecord {
                index: request.index,
                send_ms: request.send_ms,
                user: request.user,
                on_time,
                query: &request.query.id,
                class: request.class.as_deref(),
                kind,
                query_data_age_ms: request.query_data_age_ms(),
                sent_late_ms,
                harness_late_ms: sent.map(|timing| timing.harness_late_ms),
                queued_ms: sent.map(|timing| timing.queued_ms),
                data_written_through_ms: written.map(|written| written.through_ms),
                data_behind_ms: sent.map(|timing| timing.data_behind_ms),
                wall_ns,
                server_cpu_ns,
                sent_bytes: transferred.map(|bytes| bytes.sent_bytes),
                received_bytes: transferred.map(|bytes| bytes.received_bytes),
                core_busy,
                window_before_data,
                answered_before_data_written,
                outcome,
            },
            response,
        )
    }
}

struct IdleChecks {
    every: Duration,
    next: Instant,
    busy: bool,
    checks: u64,
    busy_checks: u64,
    limit: f64,
}

impl IdleChecks {
    fn check(&mut self, probe: &mut dyn LoadProbe, core: usize) -> Result<bool, ScheduledRunError> {
        if !probe.checks_idle() || self.every.is_zero() {
            return Ok(false);
        }
        if Instant::now() >= self.next {
            let fraction = probe.core_busy_fraction(core).map_err(setup)?;
            self.busy = fraction > self.limit;
            self.checks += 1;
            self.busy_checks += self.busy as u64;
            self.next = Instant::now() + self.every;
        }
        Ok(self.busy)
    }
}

fn sorted_stats(values: &mut [f64]) -> (Option<f64>, Option<f64>) {
    if values.is_empty() {
        return (None, None);
    }
    values.sort_by(f64::total_cmp);
    let p99 = values[((values.len() - 1) as f64 * 0.99).round() as usize];
    (Some(p99), values.last().copied())
}

pub fn check_write_batching(settings: &ScheduledRunSettings) -> Result<(), ScheduledRunError> {
    if settings.write_batch_samples == 0 {
        return Err(setup("a write batch holds at least 1 sample"));
    }
    if settings.write_batch_samples > 1 && settings.write_flush_interval_ms == 0 {
        return Err(setup(format!(
            "--write-batch-samples {} needs --write-flush-interval-ms above 0: with an interval of 0 every write goes out as soon as its first sample is due, so no batch ever fills",
            settings.write_batch_samples
        )));
    }
    if settings.senders == 1
        && (settings.write_batch_samples > 1 || settings.write_flush_interval_ms > 0)
    {
        return Err(setup(
            "--write-batch-samples and --write-flush-interval-ms batch the writes of a run with more than one sender; with one sender the data each request needs is written right before it, so leave them out or give --senders 2 or more",
        ));
    }
    Ok(())
}

pub fn check_scheduled_settings(settings: &ScheduledRunSettings) -> Result<(), ScheduledRunError> {
    if settings.senders == 0 {
        return Err(setup("senders must be at least 1"));
    }
    if settings.users == 0 {
        return Err(setup("users must be at least 1"));
    }
    if settings.users > 1 && settings.speed.is_none() {
        return Err(setup(
            "several users refresh their queries at the schedule's times, so they need a speed",
        ));
    }
    if settings.senders > 1
        && settings.speed.is_none()
        && settings.written_through != WrittenThrough::DataEnd
    {
        return Err(setup(
            "more than one sender sends at the schedule's times, so it needs a speed; only with all data written before the first request may they send as fast as they can",
        ));
    }
    check_write_batching(settings)?;
    if settings
        .speed
        .is_some_and(|speed| speed <= 0.0 || !speed.is_finite())
    {
        return Err(setup("the speed must be a positive number"));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn run_scheduled(
    engine: &dyn EngineUnderTest,
    workload: &WorkloadSpec,
    data_root: &Path,
    prepared: &PreparedDataLocation,
    arm: &ArmSpec,
    settings: &ScheduledRunSettings,
    protocol: &Protocol,
    core: impl Into<Option<usize>>,
    probe: &mut dyn LoadProbe,
    out_directory: &Path,
    base_name: &str,
) -> Result<ScheduledSummary, ScheduledRunError> {
    let core = core.into();
    let files = workload
        .schedule
        .as_ref()
        .ok_or_else(|| setup(format!("workload {} has no schedule", workload.name)))?;
    if protocol.warmup_runs + protocol.measured_runs != 1 {
        return Err(setup(
            "a scheduled run installs the arm once: pass --warmup-runs 0 --runs 1",
        ));
    }
    check_scheduled_settings(settings)?;
    let requests = requests_of_users(
        read_schedule(files, data_root).map_err(setup)?,
        settings.users,
    );
    check_scheduled_data(workload).map_err(|error| setup(format!("{error:#}")))?;
    let after_ms = workload.start_ms.unwrap_or_default();
    let through_ms = after_ms + workload.duration_ms.unwrap_or_default();
    let set = PreparedSet::open_scheduled(
        workload,
        data_root,
        prepared,
        &out_directory.join("prepared-data"),
    )
    .map_err(|error| setup(format!("{error:#}")))?;
    let data_first_ms = set.span_ms().map(|(first, _)| first.max(after_ms + 1));
    let cursor = set
        .cursor(after_ms, through_ms)
        .map_err(|error| setup(format!("{error:#}")))?;
    std::fs::create_dir_all(out_directory).map_err(record_error)?;
    let requests_file = format!("{base_name}.requests.jsonl.zst");
    let writes_file = format!("{base_name}.writes.jsonl.zst");
    let named_components = engine.server_components();
    let cgroup = if named_components.is_empty() {
        match engine.cpu_accounting() {
            CpuAccounting::Cgroup(source) => Some(ServerCgroups {
                components: vec![ServerComponent {
                    name: "server".into(),
                    machine: "server".into(),
                    cgroup: source,
                }],
            }),
            _ => None,
        }
    } else {
        Some(ServerCgroups {
            components: named_components.clone(),
        })
    };
    let threads = match engine.cpu_accounting() {
        CpuAccounting::Cgroup(source) if !engine.cpu_by_thread_name().is_empty() => {
            Some(ServerThreads {
                source,
                proc_root: crate::harness::protocol::ProcessCpuFiles::os().proc_root,
                groups: engine.cpu_by_thread_name(),
            })
        }
        _ => None,
    };
    let mut network = open_network_sampler(engine, settings)?;
    let memory_before = cgroup.as_ref().and_then(ServerCgroups::memory);
    let components_before: Vec<(Option<u64>, Option<CgroupMemory>)> =
        named_components.iter().map(component_reading).collect();
    let cpu_at_start = cgroup_cpu(cgroup.as_ref());
    let sampled = match &cgroup {
        Some(groups) => Some(SampledSource::Cgroups(
            groups
                .components
                .iter()
                .map(|component| component.cgroup.clone())
                .collect(),
        )),
        None => SampledSource::of_accounting(&engine.cpu_accounting(), &ProcessCpuFiles::os()),
    };
    let sampler =
        settings
            .cpu_and_memory_sample_interval_ms
            .zip(sampled)
            .map(|(interval_ms, source)| {
                CpuAndMemorySampler::start(Duration::from_millis(interval_ms), source)
            });
    let threads_at_start = threads
        .as_ref()
        .map(ServerThreads::read)
        .transpose()
        .map_err(|error| setup(format!("{error:#}")))?;
    let network_at_start = network
        .as_mut()
        .map(|sampler| (Instant::now(), sampler.read()));
    let started = Instant::now();
    let mut install = engine.install(workload, arm).map_err(setup)?;
    install
        .prepare_for_metrics(&|| set.label_names())
        .map_err(setup)?;
    install
        .route_series_by_region(&|| set.series_regions())
        .map_err(setup)?;
    let mut writer = DataWriter {
        cursor: ReadAhead::new(cursor, settings.samples_per_write.max(1).saturating_mul(2)),
        written_through_ms: after_ms,
        samples_per_write: settings.samples_per_write.max(1),
        flush_each_write: settings.flush_each_write,
        batch_samples: settings.write_batch_samples,
        batch_wait: Duration::from_millis(settings.write_flush_interval_ms),
        empty_writes_advance_visible_time: install.empty_writes_advance_visible_time(),
        out: create_json_lines(&out_directory.join(&writes_file))?,
        before: WriteTotals::default(),
        after: WriteTotals::default(),
        pace: None,
        acked: Arc::new(Mutex::new(Written {
            through_ms: after_ms,
            next_sample_ms: None,
        })),
        last_acked_at: None,
        harness_late_ms: Vec::new(),
    };
    let mut log = RequestLog {
        out: create_json_lines(&out_directory.join(&requests_file))?,
        groups: BTreeMap::new(),
        sent_late: Vec::new(),
        answered: 0,
        failed: 0,
        not_sent: 0,
        recorded: std::collections::HashSet::new(),
        held: BTreeMap::new(),
        next_to_record: 0,
        harness_late: Vec::new(),
        queued: Vec::new(),
        data_behind: Vec::new(),
        transferred: None,
        window_before_data: 0,
        answered_before_data_written: 0,
        written_through: settings.written_through,
        core_busy: 0,
        speed: settings.speed,
        on_time: BTreeMap::new(),
    };
    let mut idle = IdleChecks {
        every: Duration::from_millis(settings.idle_check_interval_ms),
        next: Instant::now(),
        busy: false,
        checks: 0,
        busy_checks: 0,
        limit: protocol.max_core_busy_fraction,
    };
    let window_before = |request: &ScheduledRequest| {
        data_first_ms.is_some_and(|first| request.window_starts_before(first))
    };
    let mut server_cpu_by_second_file = None;
    let mut profiler = None;
    let ran = (|| -> Result<(), ScheduledRunError> {
        if let Some(first) = requests.first() {
            writer.write_through(
                install.as_mut(),
                target_of(settings.written_through, first.send_ms),
                cgroup.as_ref(),
                true,
            )?;
        }
        writer.flush_unless_each_write_was(install.as_mut(), cgroup.as_ref())?;
        std::thread::sleep(Duration::from_millis(settings.pause_after_first_write_ms));
        if let Some(call_graph) = settings.flame_graphs {
            let components = cgroup.as_ref().ok_or_else(|| {
                setup("flame graphs need the control group of a server, and this engine has none")
            })?;
            let started =
                CpuProfiler::start(&components.components, call_graph, out_directory, base_name);
            profiler = Some(started.map_err(setup)?);
        }
        if settings.senders == 1 {
            let paced_from = Instant::now();
            let first_send = requests.first().map_or(0, |request| request.send_ms);
            for request in &requests {
                writer.write_through(
                    install.as_mut(),
                    target_of(settings.written_through, request.send_ms),
                    cgroup.as_ref(),
                    false,
                )?;
                let sent_late_ms = settings.speed.map(|speed| {
                    let due = paced_from
                        + Duration::from_secs_f64(
                            (request.send_ms - first_send) as f64 / 1000.0 / speed,
                        );
                    let now = Instant::now();
                    if due > now {
                        std::thread::sleep(due - now);
                    }
                    Instant::now().saturating_duration_since(due).as_secs_f64() * 1000.0
                });
                let busy = idle.check(probe, core.unwrap_or(0))?;
                let written = writer.written()?;
                let cpu_before = cgroup_cpu(cgroup.as_ref());
                let asked = Instant::now();
                let exchange = install.execute(&request.request);
                let wall_ns = wall_ns_until_answer_read(asked, &exchange);
                let (outcome, transferred) = answer_of(exchange);
                let server_cpu_ns = cpu_before
                    .zip(cgroup_cpu(cgroup.as_ref()))
                    .map(|(a, b)| b.saturating_sub(a));
                log.record(
                    request,
                    &outcome,
                    transferred,
                    wall_ns,
                    server_cpu_ns,
                    sent_late_ms,
                    None,
                    Some(written),
                    busy,
                    window_before(request),
                )?;
            }
        } else {
            let sender = install
                .request_sender()
                .ok_or_else(|| setup("this engine cannot send requests from several senders"))?;
            let by_second = format!("{base_name}.server-cpu-by-second.jsonl.zst");
            concurrent(
                install.as_mut(),
                &mut writer,
                &mut log,
                &requests,
                settings,
                sender,
                cgroup.as_ref(),
                threads.as_ref(),
                network.as_mut(),
                &window_before,
                &out_directory.join(&by_second),
            )?;
            server_cpu_by_second_file = Some(by_second);
        }
        Ok(())
    })();
    let (mut flame_graph_files, mut flame_graph_errors) = (Vec::new(), Vec::new());
    for graph in profiler.map(CpuProfiler::finish).unwrap_or_default() {
        match graph {
            Ok(file) => flame_graph_files.push(file),
            Err(error) => {
                eprintln!("no flame graph of {error}");
                flame_graph_errors.push(error);
            }
        }
    }
    let stopped = ran.as_ref().err().map(|error| Stopped {
        written_through_ms: writer.written_through_ms,
        error: error.to_string(),
    });
    if let Some(stopped) = &stopped {
        let message = format!("not sent: the run stopped: {}", stopped.error);
        for (position, request) in requests.iter().enumerate() {
            if log.recorded.contains(&request.index) {
                continue;
            }
            match log.held.remove(&position) {
                Some(held) => log.record(
                    request,
                    &held.outcome,
                    held.transferred,
                    held.wall_ns,
                    None,
                    None,
                    held.timing,
                    held.timing.map(|timing| timing.written),
                    false,
                    window_before(request),
                )?,
                None => log.record_not_sent(request, &message, window_before(request))?,
            }
        }
    }
    let written = writer.before.samples + writer.after.samples;
    let samples_not_written = set
        .samples_in(after_ms, through_ms)
        .map_err(|error| setup(format!("{error:#}")))?
        .saturating_sub(written);
    let footprint = match &stopped {
        Some(_) => None,
        None => Some(install.footprint().map_err(setup)?),
    };
    let memory_after = cgroup.as_ref().and_then(ServerCgroups::memory);
    let cpu_and_memory_over_time = sampler.map(CpuAndMemorySampler::finish);
    let server_cpu_ns_whole_run = cpu_at_start
        .zip(cgroup_cpu(cgroup.as_ref()))
        .map(|(a, b)| b.saturating_sub(a));
    let server_cpu_by_thread_name_whole_run = threads
        .as_ref()
        .zip(threads_at_start)
        .and_then(|(threads, start)| Some(threads.between(&start, &threads.read().ok()?)));
    let server_components = named_components
        .iter()
        .zip(components_before)
        .map(|(component, (cpu_before, memory_before))| {
            let (cpu_after, memory_after) = component_reading(component);
            ComponentTotals {
                component: component.name.clone(),
                machine: component.machine.clone(),
                server_cpu_ns_whole_run: cpu_before
                    .zip(cpu_after)
                    .map(|(a, b)| b.saturating_sub(a)),
                server_memory_before: memory_before,
                server_memory_after: memory_after,
            }
        })
        .collect();
    let network_totals = match (network.as_mut(), network_at_start) {
        (Some(sampler), Some((start_at, start))) => {
            let end = sampler.read_reopening_failed_hosts();
            network_totals_of(sampler, &start, &end, start_at.elapsed())
        }
        _ => Vec::new(),
    };
    let network_error = network
        .as_ref()
        .and_then(NetworkSampler::first_error)
        .map(ToString::to_string);
    drop(network);
    drop(install);
    finish_json_lines(writer.out)?;
    finish_json_lines(log.out)?;
    let (sent_late_ms_p99, sent_late_ms_max) = sorted_stats(&mut log.sent_late);
    let several_senders = settings.senders > 1 && settings.speed.is_some();
    let (harness_write_late_ms_p99, harness_write_late_ms_max) =
        sorted_stats(&mut writer.harness_late_ms);
    let (harness_request_late_ms_p99, harness_request_late_ms_max) =
        sorted_stats(&mut log.harness_late);
    let within_limit =
        |p99: Option<f64>| p99.is_none_or(|p99| p99 <= settings.harness_late_limit_ms);
    let harness_kept_time = several_senders.then(|| {
        within_limit(harness_write_late_ms_p99) && within_limit(harness_request_late_ms_p99)
    });
    let (queued_ms_p99, queued_ms_max) = sorted_stats(&mut log.queued);
    let data_behind_requests = several_senders.then_some(log.data_behind.len() as u64);
    let (data_behind_ms_p99, data_behind_ms_max) = sorted_stats(&mut log.data_behind);
    let summary = ScheduledSummary {
        benchmark_settings: Some(crate::settings::settings().values(Area::System)),
        engine: engine.description().id,
        workload: workload.name.clone(),
        arm: arm.name.clone(),
        settings: settings.clone(),
        data_after_ms: after_ms,
        data_through_ms: through_ms,
        data_first_ms,
        requests: requests.len() as u64,
        answered: log.answered,
        failed: log.failed,
        not_sent: log.not_sent,
        stopped,
        window_before_data: log.window_before_data,
        answered_before_data_written: log.answered_before_data_written,
        core_busy: log.core_busy,
        idle_checks: idle.checks,
        idle_checks_busy: idle.busy_checks,
        samples_not_written,
        writes_before_first_request: writer.before,
        writes_after_first_request: writer.after,
        by_class_and_kind: group_totals(log.groups),
        on_time_by_query: log.on_time.into_values().collect(),
        sent_late_ms_p99,
        sent_late_ms_max,
        harness_write_late_ms_p99,
        harness_write_late_ms_max,
        harness_request_late_ms_p99,
        harness_request_late_ms_max,
        harness_kept_time,
        queued_ms_p99,
        queued_ms_max,
        data_behind_requests,
        data_behind_ms_p99,
        data_behind_ms_max,
        server_cpu_ns_whole_run,
        server_cpu_by_thread_name_whole_run,
        server_memory_before: memory_before,
        server_memory_after: memory_after,
        server_components,
        request_bytes: log.transferred,
        network: network_totals,
        network_error,
        footprint,
        wall_seconds: started.elapsed().as_secs_f64(),
        requests_file,
        writes_file,
        server_cpu_by_second_file,
        flame_graph_files,
        flame_graph_errors,
        cpu_and_memory_over_time,
    };
    let path = out_directory.join(format!("{base_name}.scheduled.json"));
    std::fs::write(
        &path,
        serde_json::to_string_pretty(&summary).map_err(record_error)?,
    )
    .map_err(|error| record_error(format!("writing {}: {error}", path.display())))?;
    ran.map(|_| summary)
}

#[derive(Serialize)]
struct SecondRecord {
    wall_second: u64,
    interval_ms: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    server_cpu_ns: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    server_memory_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    server_cpu_by_thread_name: Option<CpuByThreadName>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    network: Vec<InterfaceSecond>,
}

#[derive(Serialize)]
struct InterfaceSecond {
    machine: String,
    interface: String,
    received_bytes: u64,
    sent_bytes: u64,
}

fn component_reading(component: &ServerComponent) -> (Option<u64>, Option<CgroupMemory>) {
    (
        component.cgroup.cpu().ok().map(|cpu| cpu.usage_ns),
        component.cgroup.memory().ok(),
    )
}

fn open_network_sampler(
    engine: &dyn EngineUnderTest,
    settings: &ScheduledRunSettings,
) -> Result<Option<NetworkSampler>, ScheduledRunError> {
    let mut interfaces = engine.network_interfaces();
    interfaces.extend(
        settings
            .network_interfaces
            .iter()
            .map(|interface| NetworkInterface {
                machine: "local".into(),
                access: HostAccess::Local,
                interface: interface.clone(),
            }),
    );
    if interfaces.is_empty() {
        return Ok(None);
    }
    NetworkSampler::open(interfaces)
        .map(Some)
        .map_err(|error| setup(format!("network sampling: {error}")))
}

fn network_totals_of(
    sampler: &NetworkSampler,
    start: &[InterfaceReading],
    end: &[InterfaceReading],
    elapsed: Duration,
) -> Vec<NetworkTotals> {
    let seconds = elapsed.as_secs_f64();
    sampler
        .interfaces()
        .zip(start.iter().zip(end))
        .filter_map(|(interface, (start, end))| {
            let moved = end.as_ref().ok()?.since(start.as_ref().ok()?);
            let per_second = |bytes: u64| {
                if seconds > 0.0 {
                    bytes as f64 / seconds
                } else {
                    0.0
                }
            };
            Some(NetworkTotals {
                machine: interface.machine.clone(),
                interface: interface.interface.clone(),
                received_bytes: moved.received_bytes,
                sent_bytes: moved.sent_bytes,
                seconds,
                received_bytes_per_second: per_second(moved.received_bytes),
                sent_bytes_per_second: per_second(moved.sent_bytes),
            })
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn concurrent(
    install: &mut dyn InstalledArm,
    writer: &mut DataWriter,
    log: &mut RequestLog,
    requests: &[ScheduledRequest],
    settings: &ScheduledRunSettings,
    sender: RequestSender,
    cgroup: Option<&ServerCgroups>,
    threads: Option<&ServerThreads>,
    mut network: Option<&mut NetworkSampler>,
    window_before: &(dyn Fn(&ScheduledRequest) -> bool + Sync),
    by_second_path: &Path,
) -> Result<(), ScheduledRunError> {
    let (Some(first), Some(last)) = (requests.first(), requests.last()) else {
        return Ok(());
    };
    let benchmark = crate::settings::settings();
    let record_interval = milliseconds(benchmark.cpu_record_interval_ms);
    let written_through = settings.written_through;
    let final_target = target_of(written_through, last.send_ms);
    let pace = settings.speed.map(|speed| Pace {
        paced_from: Instant::now(),
        first_send: first.send_ms,
        speed,
        written_through,
    });
    writer.pace = pace;
    writer.last_acked_at = None;
    writer.publish_written()?;
    let acked = Arc::clone(&writer.acked);
    let stop = Arc::new(AtomicBool::new(false));
    let (work_tx, work_rx) = mpsc::sync_channel::<(usize, Option<(Instant, f64)>)>(
        settings.senders * benchmark.queued_requests_per_sender,
    );
    let work_rx = Arc::new(Mutex::new(work_rx));
    let (done_tx, done_rx) = mpsc::channel::<Finished>();
    let recorded = Arc::new(AtomicUsize::new(0));
    let unpaced_ahead = settings.senders * benchmark.unpaced_requests_ahead_per_sender;
    std::thread::scope(|scope| -> Result<(), ScheduledRunError> {
        for _ in 0..settings.senders {
            let work_rx = Arc::clone(&work_rx);
            let done_tx = done_tx.clone();
            let sender = Arc::clone(&sender);
            let acked = Arc::clone(&acked);
            let sender_stop = Arc::clone(&stop);
            scope.spawn(move || loop {
                let next = work_rx.lock().expect("work lock").recv();
                let Ok((position, paced)) = next else {
                    break;
                };
                if sender_stop.load(Ordering::SeqCst) {
                    break;
                }
                let request = &requests[position];
                let picked = Instant::now();
                let written = *acked.lock().expect("acked lock");
                let timing = paced.map(|(due_at, harness_late_ms)| {
                    let sent_late_ms =
                        picked.saturating_duration_since(due_at).as_secs_f64() * 1000.0;
                    SentTiming {
                        sent_late_ms,
                        harness_late_ms,
                        queued_ms: (sent_late_ms - harness_late_ms).max(0.0),
                        written,
                        data_behind_ms: (target_of(written_through, request.send_ms)
                            - written.through_ms)
                            .max(0),
                    }
                });
                let exchange = sender(&request.request);
                let wall_ns = wall_ns_until_answer_read(picked, &exchange);
                let (outcome, transferred) = answer_of(exchange);
                let finished = Finished {
                    position,
                    outcome,
                    transferred,
                    wall_ns,
                    timing,
                };
                if done_tx.send(finished).is_err() {
                    break;
                }
            });
        }
        drop(done_tx);
        drop(work_rx);
        let dispatcher_stop = Arc::clone(&stop);
        let dispatcher_recorded = Arc::clone(&recorded);
        scope.spawn(move || {
            let mut queue_freed_at: Option<Instant> = None;
            'requests: for (position, request) in requests.iter().enumerate() {
                let Some(pace) = pace else {
                    while position >= dispatcher_recorded.load(Ordering::SeqCst) + unpaced_ahead {
                        if dispatcher_stop.load(Ordering::SeqCst) {
                            break 'requests;
                        }
                        std::thread::sleep(milliseconds(benchmark.unpaced_poll_interval_ms));
                    }
                    if dispatcher_stop.load(Ordering::SeqCst)
                        || work_tx.send((position, None)).is_err()
                    {
                        break;
                    }
                    continue;
                };
                let due_at = pace.wall_at(request.send_ms);
                loop {
                    if dispatcher_stop.load(Ordering::SeqCst) {
                        break 'requests;
                    }
                    let now = Instant::now();
                    if due_at <= now {
                        break;
                    }
                    std::thread::sleep(
                        (due_at - now).min(milliseconds(benchmark.schedule_longest_sleep_ms)),
                    );
                }
                let ready = queue_freed_at.map_or(due_at, |freed| freed.max(due_at));
                let harness_late_ms = Instant::now()
                    .saturating_duration_since(ready)
                    .as_secs_f64()
                    * 1000.0;
                if work_tx
                    .send((position, Some((due_at, harness_late_ms))))
                    .is_err()
                {
                    break;
                }
                queue_freed_at = Some(Instant::now());
            }
        });
        let collector_stop = Arc::clone(&stop);
        let collector = scope.spawn(move || -> Result<(), ScheduledRunError> {
            let result = (|| -> Result<(), ScheduledRunError> {
                let mut by_second = create_json_lines(by_second_path)?;
                let collector_started = Instant::now();
                let mut interval_started = collector_started;
                let mut next_second = collector_started + record_interval;
                let mut cpu_mark = cgroup_cpu(cgroup);
                let mut threads_mark = threads.and_then(|threads| threads.read().ok());
                let mut network_mark: Vec<Option<InterfaceCounters>> = network
                    .as_mut()
                    .map(|sampler| sampler.read().into_iter().map(Result::ok).collect())
                    .unwrap_or_default();
                loop {
                    match done_rx.recv_timeout(milliseconds(benchmark.schedule_poll_interval_ms)) {
                        Ok(finished) => {
                            log.hold(finished);
                            log.record_held_in_order(requests, window_before)?;
                            recorded.store(log.next_to_record, Ordering::SeqCst);
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                    if Instant::now() >= next_second {
                        let now_cpu = cgroup_cpu(cgroup);
                        let now_threads = threads.and_then(|threads| threads.read().ok());
                        let mut interfaces = Vec::new();
                        if let Some(sampler) = network.as_mut() {
                            let now_network: Vec<Option<InterfaceCounters>> =
                                sampler.read().into_iter().map(Result::ok).collect();
                            interfaces = sampler
                                .interfaces()
                                .zip(network_mark.iter().zip(&now_network))
                                .filter_map(|(interface, (before, after))| {
                                    let moved = after.as_ref()?.since(before.as_ref()?);
                                    Some(InterfaceSecond {
                                        machine: interface.machine.clone(),
                                        interface: interface.interface.clone(),
                                        received_bytes: moved.received_bytes,
                                        sent_bytes: moved.sent_bytes,
                                    })
                                })
                                .collect();
                            network_mark = now_network;
                        }
                        let now = Instant::now();
                        write_line(
                            &mut by_second,
                            &SecondRecord {
                                wall_second: interval_started
                                    .duration_since(collector_started)
                                    .as_secs(),
                                interval_ms: now.duration_since(interval_started).as_secs_f64()
                                    * 1000.0,
                                server_cpu_ns: cpu_mark
                                    .zip(now_cpu)
                                    .map(|(a, b)| b.saturating_sub(a)),
                                server_memory_bytes: cgroup
                                    .and_then(ServerCgroups::memory_current_bytes),
                                server_cpu_by_thread_name: threads
                                    .zip(threads_mark.as_ref().zip(now_threads.as_ref()))
                                    .map(|(threads, (start, end))| threads.between(start, end)),
                                network: interfaces,
                            },
                        )?;
                        cpu_mark = now_cpu;
                        threads_mark = now_threads;
                        interval_started = now;
                        next_second += record_interval;
                        if next_second <= now {
                            next_second = now + record_interval;
                        }
                    }
                }
                log.record_held_in_order(requests, window_before)?;
                finish_json_lines(by_second)
            })();
            if result.is_err() {
                collector_stop.store(true, Ordering::SeqCst);
            }
            result
        });
        let written = (|| -> Result<(), ScheduledRunError> {
            let Some(pace) = pace else {
                return Ok(());
            };
            loop {
                if stop.load(Ordering::SeqCst) {
                    return Ok(());
                }
                let now = Instant::now();
                let target = pace.data_due_ms(now).min(final_target);
                if target >= final_target || writer.batch_due(target, now)? {
                    if target < final_target && !writer.samples_due(target)? {
                        writer.advance_without_samples(install, target, None)?;
                    } else {
                        writer.write_through(install, target, None, false)?;
                    }
                }
                let next_batch_at = writer.next_batch_at(final_target)?;
                if target >= final_target && next_batch_at.is_none() {
                    return Ok(());
                }
                let mut wake = now + milliseconds(benchmark.schedule_poll_interval_ms);
                if let Some(at) = next_batch_at {
                    wake = wake.min(at);
                }
                let now = Instant::now();
                if wake > now {
                    std::thread::sleep(wake - now);
                }
            }
        })();
        if written.is_err() {
            stop.store(true, Ordering::SeqCst);
        }
        let collected = collector.join().expect("collector thread");
        written.and(collected)
    })
}

pub fn summary_path(out_directory: &Path, base_name: &str) -> PathBuf {
    out_directory.join(format!("{base_name}.scheduled.json"))
}

#[cfg(test)]
mod tests {
    use std::io::Read;

    use super::*;
    use crate::harness::engine::{
        Answers, DataFile, DataFileFormat, EngineDescription, EngineError, PlanSummary, Request,
        Response, StepReport,
    };
    use crate::harness::protocol::NoIdleCheck;
    use crate::harness::schedule::{ScheduleFiles, ScheduleFilter};

    #[test]
    fn a_request_is_timed_until_its_answer_is_read_not_until_it_is_parsed() {
        let started = Instant::now();
        let exchange = RequestExchange {
            outcome: Ok(RequestAnswer::Parsed(Response::Scalar {
                value: "1".into(),
            })),
            transferred_bytes: None,
            answer_read_at: Some(started + Duration::from_millis(5)),
        };
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(wall_ns_until_answer_read(started, &exchange), 5_000_000);
        let unread =
            RequestExchange::without_byte_counts(Ok(Response::Scalar { value: "1".into() }));
        assert!(wall_ns_until_answer_read(started, &unread) >= 30_000_000);
    }

    #[derive(Default)]
    struct Seen {
        written: Vec<(i64, usize)>,
        flushes: u64,
    }

    #[derive(Clone, Default)]
    struct Recorder {
        seen: Arc<Mutex<Seen>>,
        flush_takes: Duration,
        writes_take: Duration,
        answers_take: Duration,
        empty_writes_advance_visible_time: bool,
        components: Vec<ServerComponent>,
    }

    impl EngineUnderTest for Recorder {
        fn description(&self) -> EngineDescription {
            EngineDescription {
                id: "recorder".into(),
                version: "test".into(),
                version_dirty: false,
                build_profile: "test".into(),
            }
        }

        fn cpu_accounting(&self) -> CpuAccounting {
            CpuAccounting::NotMeasured
        }

        fn server_components(&self) -> Vec<ServerComponent> {
            self.components.clone()
        }

        fn install(
            &self,
            _workload: &WorkloadSpec,
            _arm: &ArmSpec,
        ) -> Result<Box<dyn InstalledArm>, EngineError> {
            Ok(Box::new(self.clone()))
        }
    }

    impl InstalledArm for Recorder {
        fn plan_summary(&self) -> PlanSummary {
            PlanSummary::default()
        }

        fn ingest(&mut self, chunk: &SampleChunk) -> Result<StepReport, EngineError> {
            std::thread::sleep(self.writes_take);
            self.seen
                .lock()
                .unwrap()
                .written
                .push((chunk.end_ms, chunk.samples.len()));
            Ok(StepReport {
                transferred_bytes: Some(TransferredBytes {
                    sent_bytes: 8 * chunk.samples.len() as u64,
                    received_bytes: 0,
                }),
                ..StepReport::default()
            })
        }

        fn flush(&mut self) -> Result<(), EngineError> {
            std::thread::sleep(self.flush_takes);
            self.seen.lock().unwrap().flushes += 1;
            Ok(())
        }

        fn evaluate(&mut self, _at_ms: i64) -> Result<(Answers, StepReport), EngineError> {
            Err(EngineError("not used".into()))
        }

        fn request_sender(&self) -> Option<RequestSender> {
            let answers_take = self.answers_take;
            Some(Arc::new(move |request: &Request| {
                std::thread::sleep(answers_take);
                RequestExchange {
                    outcome: Ok(RequestAnswer::Parsed(Response::Scalar {
                        value: request.query_end_ms().to_string(),
                    })),
                    transferred_bytes: Some(TransferredBytes {
                        sent_bytes: 10,
                        received_bytes: 20,
                    }),
                    answer_read_at: None,
                }
            }))
        }

        fn empty_writes_advance_visible_time(&self) -> bool {
            self.empty_writes_advance_visible_time
        }

        fn footprint(&self) -> Result<Footprint, EngineError> {
            Ok(Footprint {
                view_bytes: 0,
                raw_retained_bytes: 0,
                peak_bytes: None,
            })
        }
    }

    fn scratch(name: &str) -> PathBuf {
        let directory =
            std::env::temp_dir().join(format!("scheduled-run-unit-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        directory
    }

    fn workload(root: &Path, timestamps: &[i64], send_times: &[i64]) -> WorkloadSpec {
        std::env::set_var(
            "ASAPBENCH_PREPARED_ROOT",
            std::env::temp_dir().join(format!(
                "scheduled-run-unit-prepared-{}",
                std::process::id()
            )),
        );
        let values: Vec<String> = timestamps.iter().map(|_| "1".to_string()).collect();
        let times: Vec<String> = timestamps.iter().map(i64::to_string).collect();
        std::fs::write(
            root.join("data.jsonl"),
            format!(
                "{{\"metric\":{{\"__name__\":\"m\"}},\"values\":[{}],\"timestamps\":[{}]}}\n",
                values.join(","),
                times.join(",")
            ),
        )
        .unwrap();
        std::fs::write(
            root.join("queries.jsonl"),
            "{\"id\":\"q\",\"kind\":\"instant\",\"texts\":[{\"language\":\"PromQl\",\"text\":\"m\"}],\"lookback_ms\":1000}\n",
        )
        .unwrap();
        let requests: String = send_times
            .iter()
            .map(|ms| format!("{{\"send_ms\":{ms},\"query\":\"q\",\"time_ms\":{ms}}}\n"))
            .collect();
        std::fs::write(root.join("requests.jsonl"), requests).unwrap();
        WorkloadSpec {
            start_ms: Some(0),
            duration_ms: timestamps.last().copied(),
            data_files: vec![DataFile {
                format: DataFileFormat::VictoriaMetricsJsonLines,
                path: "data.jsonl".into(),
                region: None,
                sha256: None,
            }],
            schedule: Some(ScheduleFiles {
                queries: Some("queries.jsonl".into()),
                requests: Some("requests.jsonl".into()),
                query_schedule: None,
                filter: ScheduleFilter::default(),
            }),
            ..WorkloadSpec::periodic("w".into(), Vec::new(), Vec::new())
        }
    }

    fn run(
        engine: &Recorder,
        root: &Path,
        workload: &WorkloadSpec,
        settings: &ScheduledRunSettings,
    ) -> Result<ScheduledSummary, ScheduledRunError> {
        let arm = ArmSpec {
            name: "text".into(),
            raw_data_retained: true,
            engine_options: serde_json::json!({}),
        };
        let protocol = Protocol {
            warmup_runs: 0,
            measured_runs: 1,
            ..Protocol::default()
        };
        run_scheduled(
            engine,
            workload,
            root,
            &PreparedDataLocation::default(),
            &arm,
            settings,
            &protocol,
            0,
            &mut NoIdleCheck,
            &root.join("out"),
            "w__text",
        )
    }

    fn lines(path: &Path) -> Vec<serde_json::Value> {
        let mut text = String::new();
        zstd::stream::read::Decoder::new(File::open(path).unwrap())
            .unwrap()
            .read_to_string(&mut text)
            .unwrap();
        text.lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    #[test]
    fn a_schedule_replays_generated_series() {
        let root = scratch("generated");
        let mut workload = workload(&root, &[1000, 2000, 3000], &[2000, 3000]);
        workload.data_files.clear();
        workload.data = vec![serde_json::from_value(serde_json::json!({
            "metric": "m",
            "description": {
                "labels": [{"name": "host", "cardinality": 4}],
                "series_num": 4,
                "start_ms": 0,
                "sample_interval_ms": 500,
                "duration_ms": 3000,
                "value_distribution": {"kind": "uniform", "lower_bound": 0.0, "upper_bound": 1.0, "seed": 0},
                "counter": false,
                "seed": 1
            }
        }))
        .unwrap()];
        let engine = Recorder::default();
        let summary = run(&engine, &root, &workload, &ScheduledRunSettings::default()).unwrap();
        let written: u64 = lines(&root.join("out/w__text.writes.jsonl.zst"))
            .iter()
            .map(|line| line["samples"].as_u64().unwrap())
            .sum();
        assert_eq!(written, 4 * 6);
        assert_eq!(summary.data_first_ms, Some(500));
        assert!(root.join("out/prepared-data").is_dir());
    }

    #[test]
    fn the_flush_after_the_first_writes_is_timed_and_recorded_as_its_own_write() {
        let root = scratch("flush");
        let workload = workload(&root, &[1000, 2000, 3000], &[2000, 3000]);
        let engine = Recorder {
            flush_takes: Duration::from_millis(50),
            ..Recorder::default()
        };
        let settings = ScheduledRunSettings {
            flush_each_write: false,
            ..ScheduledRunSettings::default()
        };
        let summary = run(&engine, &root, &workload, &settings).unwrap();
        assert_eq!(engine.seen.lock().unwrap().flushes, 1);
        let before = &summary.writes_before_first_request;
        assert_eq!((before.writes, before.samples), (2, 2));
        assert!(before.wall_ns >= 50_000_000, "{before:?}");
        let writes = lines(&root.join("out").join(&summary.writes_file));
        let flushes: Vec<_> = writes
            .iter()
            .filter(|w| w.get("flush_only") == Some(&serde_json::Value::Bool(true)))
            .collect();
        assert_eq!(flushes.len(), 1);
        assert_eq!(flushes[0]["samples"], 0);
        assert_eq!(flushes[0]["before_first_request"], true);
        assert_eq!(flushes[0]["through_ms"], 2000);
        assert!(flushes[0]["wall_ns"].as_u64().unwrap() >= 50_000_000);
    }

    fn empty_writes_during_a_gap(empty_writes_advance_visible_time: bool) -> Vec<(i64, usize)> {
        let name = format!("gap-{empty_writes_advance_visible_time}");
        let root = scratch(&name);
        let workload = workload(&root, &[1000, 2000, 6000], &[2000, 6000]);
        let engine = Recorder {
            empty_writes_advance_visible_time,
            ..Recorder::default()
        };
        let settings = ScheduledRunSettings {
            speed: Some(2.0),
            senders: 2,
            ..ScheduledRunSettings::default()
        };
        run(&engine, &root, &workload, &settings).unwrap();
        let written = std::mem::take(&mut engine.seen.lock().unwrap().written);
        written[1..].to_vec()
    }

    #[test]
    fn an_answer_is_on_time_before_the_users_next_refresh_in_replayed_time() {
        // A period of 2 s at speed 2: each user refreshes every second.
        for (answers_take, on_time) in [(0, 4), (1200, 0)] {
            let root = scratch(&format!("on-time-{answers_take}"));
            let mut workload = workload(&root, &[1000, 2000, 3000, 4000], &[]);
            std::fs::write(
                root.join("s.yaml"),
                "version: 1\nname: s\nspan: {start_ms: 0, duration_ms: 4000}\nqueries:\n  - {id: q, kind: instant, lookback_ms: 1000, texts: [{language: PromQl, text: m}]}\nrepetitive:\n  - {query: q, period_ms: 2000}\n",
            )
            .unwrap();
            workload.schedule = Some(ScheduleFiles {
                queries: None,
                requests: None,
                query_schedule: Some("s.yaml".into()),
                filter: ScheduleFilter::default(),
            });
            let engine = Recorder {
                answers_take: Duration::from_millis(answers_take),
                ..Recorder::default()
            };
            let settings = ScheduledRunSettings {
                speed: Some(2.0),
                senders: 4,
                users: 2,
                ..ScheduledRunSettings::default()
            };
            let summary = run(&engine, &root, &workload, &settings).unwrap();
            assert_eq!(
                summary.on_time_by_query,
                [OnTimeTotals {
                    query: "q".into(),
                    period_wall_ms: 1000.0,
                    requests: 4,
                    on_time,
                    answered_late: 4 - on_time,
                    not_answered: 0,
                }]
            );
        }
    }

    #[test]
    fn answers_to_windows_whose_data_is_still_being_written_are_counted() {
        for (writes_take, answered_early) in [(0, 0), (700, 1)] {
            let root = scratch(&format!("early-{writes_take}"));
            let mut workload = workload(&root, &[1000, 3000], &[]);
            // The second is sent 250 ms after the sample that ends its window was due.
            std::fs::write(
                root.join("requests.jsonl"),
                "{\"send_ms\":1000,\"query\":\"q\",\"time_ms\":1000}\n{\"send_ms\":3500,\"query\":\"q\",\"time_ms\":3000}\n",
            )
            .unwrap();
            workload.duration_ms = Some(3000);
            let engine = Recorder {
                writes_take: Duration::from_millis(writes_take),
                ..Recorder::default()
            };
            let settings = ScheduledRunSettings {
                speed: Some(2.0),
                senders: 2,
                ..ScheduledRunSettings::default()
            };
            let summary = run(&engine, &root, &workload, &settings).unwrap();
            assert_eq!(summary.answered, 2);
            assert_eq!(summary.answered_before_data_written, answered_early);
            // One sender writes before it asks, and a lag holds data back on purpose.
            let settings = ScheduledRunSettings {
                written_through: WrittenThrough::SendTime { lag_ms: 1000 },
                ..ScheduledRunSettings::default()
            };
            let summary = run(&engine, &root, &workload, &settings).unwrap();
            assert_eq!(summary.answered_before_data_written, 0);
        }
    }

    #[test]
    fn with_a_lag_only_answers_that_miss_a_due_sample_are_left_out_of_the_comparison() {
        // The samples of 1000 and 3000 are due at 1500 and 3500. The last request
        // is sent in the 700 ms that the write of the second sample takes.
        let mut sends: Vec<i64> = (0..40).map(|n| 1600 + 40 * n).collect();
        sends.push(3600);
        let root = scratch("lag-several-senders");
        let workload = workload(&root, &[1000, 3000, 9000], &sends);
        let settings = ScheduledRunSettings {
            speed: Some(1.0),
            senders: 8,
            written_through: WrittenThrough::SendTime { lag_ms: 500 },
            ..ScheduledRunSettings::default()
        };
        let engine = Recorder {
            writes_take: Duration::from_millis(700),
            ..Recorder::default()
        };
        let summary = run(&engine, &root, &workload, &settings).unwrap();
        assert_eq!(summary.answered, 41);
        assert_eq!(summary.answered_before_data_written, 1);
        let requests = root.join("out").join(&summary.requests_file);
        let same_arm_twice = crate::harness::scheduled_compare::compare_scheduled(
            &requests,
            &requests,
            &[0],
            crate::harness::series_fidelity::SeriesMissingPoints::DropSeries,
            &root,
            "lag",
        )
        .unwrap()
        .overall;
        assert_eq!(same_arm_twice.both_answered, 41);
        assert_eq!(same_arm_twice.compared, 40);
        assert_eq!(same_arm_twice.points, 40);
        assert_eq!(same_arm_twice.relative_error_max, Some(0.0));
    }

    #[test]
    fn a_data_gap_sends_no_empty_writes_unless_the_engine_needs_time_to_advance() {
        let written = empty_writes_during_a_gap(false);
        assert_eq!(written, vec![(6000, 1)]);
        let written = empty_writes_during_a_gap(true);
        let empty = written.iter().filter(|(_, samples)| *samples == 0).count();
        assert!((1..=3).contains(&empty), "{written:?}");
        assert_eq!(written.last(), Some(&(6000, 1)));
    }

    #[test]
    fn requests_after_the_data_ends_send_no_empty_writes_unless_the_engine_needs_time_to_advance() {
        for senders in [1, 2] {
            let root = scratch(&format!("after-data-{senders}"));
            let workload = workload(&root, &[1000, 2000], &[2000, 6000]);
            let engine = Recorder::default();
            let settings = ScheduledRunSettings {
                speed: Some(4.0),
                senders,
                ..ScheduledRunSettings::default()
            };
            run(&engine, &root, &workload, &settings).unwrap();
            let written = std::mem::take(&mut engine.seen.lock().unwrap().written);
            assert!(
                written.iter().all(|(_, samples)| *samples > 0),
                "{senders} senders: {written:?}"
            );
        }
    }

    #[test]
    fn requests_and_writes_record_their_bytes_and_named_components_their_own_totals() {
        let root = scratch("bytes");
        let workload = workload(&root, &[1000, 2000, 3000], &[2000, 3000]);
        let component = |name: &str, current: u64| {
            let directory = root.join(name);
            std::fs::create_dir_all(&directory).unwrap();
            std::fs::write(directory.join("cpu.stat"), "usage_usec 5\n").unwrap();
            std::fs::write(directory.join("memory.current"), format!("{current}\n")).unwrap();
            std::fs::write(directory.join("memory.stat"), "anon 1\nfile 2\n").unwrap();
            ServerComponent {
                name: name.into(),
                machine: "a".into(),
                cgroup: crate::harness::cgroup::CgroupSource::Local(directory),
            }
        };
        let engine = Recorder {
            components: vec![component("storage", 100), component("select", 50)],
            ..Recorder::default()
        };
        let settings = ScheduledRunSettings {
            written_through: WrittenThrough::DataEnd,
            senders: 2,
            ..ScheduledRunSettings::default()
        };
        let summary = run(&engine, &root, &workload, &settings).unwrap();
        assert_eq!(
            summary.request_bytes,
            Some(TransferredBytes {
                sent_bytes: 20,
                received_bytes: 40
            })
        );
        assert_eq!(summary.writes_before_first_request.sent_bytes, Some(24));
        let requests = lines(&root.join("out").join(&summary.requests_file));
        assert!(requests
            .iter()
            .all(|r| r["sent_bytes"] == 10 && r["received_bytes"] == 20));
        let writes = lines(&root.join("out").join(&summary.writes_file));
        assert_eq!(writes[0]["sent_bytes"], 24);
        assert_eq!(
            summary.server_memory_before.map(|m| m.current_bytes),
            Some(150)
        );
        let named: Vec<(&str, Option<u64>)> = summary
            .server_components
            .iter()
            .map(|c| {
                (
                    c.component.as_str(),
                    c.server_memory_after.map(|m| m.current_bytes),
                )
            })
            .collect();
        assert_eq!(named, vec![("storage", Some(100)), ("select", Some(50))]);
        assert_eq!(summary.server_cpu_ns_whole_run, Some(0));
        assert!(summary.network.is_empty());
    }

    #[test]
    fn a_named_interface_of_this_host_gets_totals_and_a_reading_each_second() {
        if !Path::new("/proc/net/dev").exists() {
            return;
        }
        let root = scratch("network");
        let send_times: Vec<i64> = (0..6).map(|n| 2000 + n * 500).collect();
        let workload = workload(&root, &[1000, 2000, 3000, 4500], &send_times);
        let settings = ScheduledRunSettings {
            speed: Some(1.0),
            senders: 2,
            network_interfaces: vec!["lo".into()],
            ..ScheduledRunSettings::default()
        };
        let summary = run(&Recorder::default(), &root, &workload, &settings).unwrap();
        assert_eq!(summary.network.len(), 1, "{summary:?}");
        let lo = &summary.network[0];
        assert_eq!(
            (lo.machine.as_str(), lo.interface.as_str()),
            ("local", "lo")
        );
        assert!(lo.seconds > 2.0, "{lo:?}");
        let seconds = lines(
            &root
                .join("out")
                .join(summary.server_cpu_by_second_file.as_ref().unwrap()),
        );
        assert!(!seconds.is_empty());
        assert!(seconds
            .iter()
            .all(|second| second["network"][0]["interface"] == "lo"));
        let error = run(
            &Recorder::default(),
            &root,
            &workload,
            &ScheduledRunSettings {
                network_interfaces: vec!["no-such-interface-0".into()],
                ..ScheduledRunSettings::default()
            },
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("no-such-interface-0"), "{error}");
    }

    #[test]
    fn write_batches_without_a_flush_interval_are_refused() {
        let root = scratch("batching");
        let workload = workload(&root, &[1000, 2000], &[2000]);
        let settings = ScheduledRunSettings {
            write_batch_samples: 10,
            ..ScheduledRunSettings::default()
        };
        let error = run(&Recorder::default(), &root, &workload, &settings)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("--write-batch-samples") && error.contains("--write-flush-interval-ms"),
            "{error}"
        );
    }

    #[test]
    fn a_failing_collector_ends_the_run_with_its_error_while_the_queue_is_full() {
        let root = scratch("collector");
        let send_times: Vec<i64> = (0..2000).map(|n| 2000 + n).collect();
        let workload = workload(&root, &[1000, 2000], &send_times);
        std::fs::create_dir_all(
            root.join("out")
                .join("w__text.server-cpu-by-second.jsonl.zst"),
        )
        .unwrap();
        let settings = ScheduledRunSettings {
            written_through: WrittenThrough::DataEnd,
            senders: 2,
            ..ScheduledRunSettings::default()
        };
        let (done_tx, done_rx) = mpsc::channel();
        let run_root = root.clone();
        std::thread::spawn(move || {
            let ran = run(&Recorder::default(), &run_root, &workload, &settings);
            let _ = done_tx.send(ran);
        });
        let ran = done_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("the run ends");
        let error = ran.unwrap_err();
        assert!(
            matches!(&error, ScheduledRunError::Record(message) if message.contains("server-cpu-by-second")),
            "{error}"
        );
    }
}
