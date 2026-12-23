use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use aqpbm_datagen::GeneratedTimeSeries;
use serde::{Deserialize, Serialize};

use crate::harness::cgroup::CgroupMemory;
use crate::harness::cpu_and_memory_over_time::{
    CpuAndMemoryOverTime, CpuAndMemorySampler, SampledSource,
};
use crate::harness::data::{DataRecord, Sample, SeriesLabels};
use crate::harness::engine::{
    ArmSpec, CpuAccounting, EngineDescription, EngineError, EngineUnderTest, QueryLanguage,
    QueryText, Request, RequestAnswer, RequestError, RequestSender, Response, SampleWriter,
    WorkloadSpec,
};
use crate::harness::machine::MachineDescription;
#[cfg(feature = "import")]
use crate::harness::prepared_data::{PreparedSet, WriterShare};
use crate::harness::protocol::{
    processes_memory, CpuClock, MeasurementClocks, OsCpuClock, ProcessesMemory, ProtocolError,
};
use crate::settings::{additional_percentiles, settings, Area, SettingValues};

fn longest_sleep() -> Duration {
    Duration::from_millis(settings().write_longest_sleep_ms)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WriteLoad {
    pub writers: usize,
    pub samples_per_request: usize,
    pub target_samples_per_second: Option<f64>,
    pub max_event_time_lead_ms: u64,
    pub warmup_ms: u64,
    pub measure_ms: u64,
    pub stop_grace_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visibility_probe: Option<VisibilityProbe>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VisibilityProbe {
    pub interval_ms: u64,
    pub timeout_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProbeOutcome {
    pub data_through_ms: i64,
    pub delay_ms: Option<f64>,
    pub requests: u64,
    pub failed_requests: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VisibilityDelays {
    pub query: String,
    pub probes: Vec<ProbeOutcome>,
    pub visible: u64,
    pub not_visible_within_timeout: u64,
    pub failed_requests: u64,
    pub delay_ms_median: Option<f64>,
    pub delay_ms_p95: Option<f64>,
    pub delay_ms_p99: Option<f64>,
    pub delay_ms_max: Option<f64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub delay_ms_additional: BTreeMap<String, f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WriteThroughputResult {
    pub engine: EngineDescription,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub benchmark_settings: Option<SettingValues>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine: Option<MachineDescription>,
    pub workload: String,
    pub arm: String,
    pub series: u64,
    pub load: WriteLoad,
    pub acknowledged_samples_per_second: f64,
    pub engine_cpu_cores: f64,
    pub harness_cpu_cores: f64,
    pub measured_ms: f64,
    pub cpu_source: String,
    pub server_memory_after: Option<CgroupMemory>,
    pub server_process_memory_after: Option<ProcessesMemory>,
    pub widest_event_time_lead_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub writers_waited_for_data_fraction: Option<f64>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub cpu_frequency_governors: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_and_memory_over_time: Option<CpuAndMemoryOverTime>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visibility: Option<VisibilityDelays>,
}

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum WriteThroughputError {
    #[error(transparent)]
    Engine(#[from] EngineError),
    #[error(transparent)]
    Protocol(#[from] ProtocolError),
    #[error("{0}")]
    Load(String),
}

struct Series {
    records: Vec<RecordSeries>,
    count: usize,
    start_ms: i64,
}

struct RecordSeries {
    metric: String,
    generated: GeneratedTimeSeries,
    labels: Vec<Arc<SeriesLabels>>,
    first_index: usize,
}

impl Series {
    fn generate(data: &[DataRecord]) -> Result<Series, WriteThroughputError> {
        let mut records = Vec::with_capacity(data.len());
        let mut count = 0;
        for record in data {
            let mut generated = record.description.generate().map_err(|error| {
                WriteThroughputError::Load(format!("metric {}: {error}", record.metric))
            })?;
            let labels: Vec<Arc<SeriesLabels>> = std::mem::take(&mut generated.labels)
                .into_iter()
                .map(|pairs| {
                    let mut labels: SeriesLabels = pairs.into_iter().collect();
                    labels.insert("__name__".into(), record.metric.clone());
                    Arc::new(labels)
                })
                .collect();
            let first_index = count;
            count += labels.len();
            records.push(RecordSeries {
                metric: record.metric.clone(),
                generated,
                labels,
                first_index,
            });
        }
        let start_ms = data
            .iter()
            .map(|record| record.description.start_ms)
            .min()
            .unwrap_or(0);
        Ok(Series {
            records,
            count,
            start_ms,
        })
    }
}

struct Shared {
    stop: AtomicBool,
    acknowledged_samples: AtomicU64,
    event_time_ms: Vec<AtomicI64>,
    data_ran_out: AtomicBool,
    widest_lead_ms: AtomicI64,
    waited_for_data_ns: AtomicU64,
    event_time_changed: Condvar,
    event_time_lock: Mutex<()>,
    acknowledged: Mutex<Acknowledged>,
    acknowledged_advanced: Condvar,
    error: Mutex<Option<WriteThroughputError>>,
}

struct Acknowledged {
    completed: Vec<VecDeque<(i64, Instant)>>,
    through: Option<(i64, Instant)>,
}

impl Acknowledged {
    fn complete(&mut self, writer: usize, through_ms: i64, at: Instant) -> bool {
        self.completed[writer].push_back((through_ms, at));
        let Some(slowest_ms) = self
            .completed
            .iter()
            .map(|completed| completed.back().map(|&(ms, _)| ms))
            .min()
            .flatten()
        else {
            return false;
        };
        if self.through.is_some_and(|(ms, _)| ms >= slowest_ms) {
            return false;
        }
        let last_at = self
            .completed
            .iter()
            .filter_map(|completed| completed.iter().find(|&&(ms, _)| ms >= slowest_ms))
            .map(|&(_, at)| at)
            .max()
            .unwrap_or(at);
        for completed in &mut self.completed {
            while completed.front().is_some_and(|&(ms, _)| ms < slowest_ms) {
                completed.pop_front();
            }
        }
        self.through = Some((slowest_ms, last_at));
        true
    }
}

impl Shared {
    fn slowest_event_time_ms(&self) -> i64 {
        self.event_time_ms
            .iter()
            .map(|time| time.load(Ordering::Relaxed))
            .min()
            .unwrap_or(i64::MAX)
    }

    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    fn fail(&self, error: WriteThroughputError) {
        self.error.lock().unwrap().get_or_insert(error);
        self.stop.store(true, Ordering::Relaxed);
        self.event_time_changed.notify_all();
    }

    fn set_event_time(&self, writer: usize, ms: i64) {
        let _guard = self.event_time_lock.lock().unwrap();
        let slowest_before = self.slowest_event_time_ms();
        self.event_time_ms[writer].store(ms, Ordering::Relaxed);
        if self.slowest_event_time_ms() != slowest_before {
            self.event_time_changed.notify_all();
        }
    }

    fn wait_within_lead(&self, first_ms: i64, max_lead_ms: i64) {
        let mut guard = self.event_time_lock.lock().unwrap();
        while !self.stopped() && first_ms > self.slowest_event_time_ms().saturating_add(max_lead_ms)
        {
            guard = self
                .event_time_changed
                .wait_timeout(guard, longest_sleep())
                .unwrap()
                .0;
        }
    }

    fn complete(&self, writer: usize, through_ms: i64, at: Instant) {
        if self
            .acknowledged
            .lock()
            .unwrap()
            .complete(writer, through_ms, at)
        {
            self.acknowledged_advanced.notify_all();
        }
    }

    fn acknowledged_through_ms(&self) -> Option<i64> {
        self.acknowledged.lock().unwrap().through.map(|(ms, _)| ms)
    }

    fn failed(&self) -> bool {
        self.error.lock().unwrap().is_some()
    }

    fn next_acknowledged(
        &self,
        after_ms: Option<i64>,
        probing: &AtomicBool,
    ) -> Option<(i64, Instant)> {
        let mut acknowledged = self.acknowledged.lock().unwrap();
        loop {
            if !probing.load(Ordering::Relaxed) || self.failed() {
                return None;
            }
            match acknowledged.through {
                Some((ms, at)) if after_ms.is_none_or(|after| ms > after) => return Some((ms, at)),
                _ => {}
            }
            acknowledged = self
                .acknowledged_advanced
                .wait_timeout(acknowledged, longest_sleep())
                .unwrap()
                .0;
        }
    }

    fn run_out(&self) {
        if !self.stopped() {
            self.data_ran_out.store(true, Ordering::Relaxed);
            self.stop.store(true, Ordering::Relaxed);
            self.event_time_changed.notify_all();
        }
    }
}

fn panic_text(payload: &(dyn std::any::Any + Send)) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|text| text.to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "a panic without a message".to_string())
}

fn spawn_watched(
    name: String,
    shared: Arc<Shared>,
    done: std::sync::mpsc::Sender<()>,
    body: impl FnOnce(&Shared) + Send + 'static,
) {
    std::thread::spawn(move || {
        if let Err(payload) =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| body(&shared)))
        {
            shared.fail(WriteThroughputError::Load(format!(
                "{name} panicked: {}",
                panic_text(payload.as_ref())
            )));
        }
        let _ = done.send(());
    });
}

fn generate_batches(
    series: &Series,
    slice: Range<usize>,
    samples_per_request: usize,
    batches: SyncSender<Vec<Sample>>,
    shared: &Shared,
) {
    let mut streams = Vec::new();
    for record in &series.records {
        let start = slice.start.max(record.first_index);
        let end = slice.end.min(record.first_index + record.labels.len());
        if start >= end {
            continue;
        }
        match record
            .generated
            .samples_of_series(start - record.first_index..end - record.first_index)
        {
            Ok(samples) => streams.push((record, samples.peekable())),
            Err(error) => {
                shared.fail(WriteThroughputError::Load(format!(
                    "metric {}: {error}",
                    record.metric
                )));
                return;
            }
        }
    }
    let capacity = samples_per_request.min(slice.len());
    let mut batch = Vec::with_capacity(capacity);
    loop {
        if streams
            .iter_mut()
            .any(|(_, samples)| samples.peek().is_none())
        {
            shared.run_out();
            return;
        }
        let next = streams
            .iter_mut()
            .enumerate()
            .filter_map(|(stream, (_, samples))| {
                samples.peek().map(|sample| match sample {
                    Ok((_, ts_ms, _)) => (*ts_ms, stream),
                    Err(_) => (i64::MIN, stream),
                })
            })
            .min();
        let Some((_, stream)) = next else {
            break;
        };
        let (record, samples) = &mut streams[stream];
        let (index, ts_ms, value) = match samples.next().expect("peeked") {
            Ok(sample) => sample,
            Err(error) => {
                shared.fail(WriteThroughputError::Load(format!(
                    "metric {}: {error}",
                    record.metric
                )));
                return;
            }
        };
        if batch
            .last()
            .is_some_and(|last: &Sample| last.ts_ms != ts_ms)
        {
            let full = std::mem::replace(&mut batch, Vec::with_capacity(capacity));
            if batches.send(full).is_err() {
                return;
            }
        }
        batch.push(Sample {
            labels: Arc::clone(&record.labels[index]),
            ts_ms,
            value,
        });
        if batch.len() == samples_per_request {
            let full = std::mem::replace(&mut batch, Vec::with_capacity(capacity));
            if batches.send(full).is_err() {
                return;
            }
        }
    }
    if !batch.is_empty() {
        let _ = batches.send(batch);
    }
    shared.run_out();
}

#[cfg(feature = "import")]
fn read_batches(
    share: WriterShare,
    samples_per_request: usize,
    batches: SyncSender<Vec<Sample>>,
    shared: &Shared,
) {
    let set = PreparedSet {
        files: vec![share.file],
    };
    let mut cursor = match set.cursor(i64::MIN, i64::MAX) {
        Ok(cursor) => cursor,
        Err(error) => return shared.fail(WriteThroughputError::Load(format!("{error:#}"))),
    };
    loop {
        match cursor.take_through(i64::MAX, samples_per_request) {
            Ok(batch) if batch.is_empty() => return shared.run_out(),
            Ok(batch) => {
                if batches.send(batch).is_err() {
                    return;
                }
            }
            Err(error) => return shared.fail(WriteThroughputError::Load(format!("{error:#}"))),
        }
    }
}

type BatchSource = Box<dyn FnOnce(SyncSender<Vec<Sample>>, &Shared) + Send>;

struct WriterData {
    source: BatchSource,
    fraction: f64,
}

struct DataToWrite {
    series: usize,
    start_ms: i64,
    writers: Vec<WriterData>,
}

fn generated_data(
    workload: &WorkloadSpec,
    load: &WriteLoad,
) -> Result<DataToWrite, WriteThroughputError> {
    let first = &workload.data[0].description;
    if let Some(other) = workload.data.iter().find(|record| {
        record.description.start_ms != first.start_ms
            || record.description.sample_interval_ms != first.sample_interval_ms
    }) {
        return Err(WriteThroughputError::Load(format!(
            "metric {} starts at {} ms every {} ms, metric {} at {} ms every {} ms: every metric \
             of a write-throughput workload needs the same start and sample interval, so event \
             time advances alike in every writer",
            workload.data[0].metric,
            first.start_ms,
            first.sample_interval_ms,
            other.metric,
            other.description.start_ms,
            other.description.sample_interval_ms
        )));
    }
    let series = Arc::new(Series::generate(&workload.data)?);
    if series.count < load.writers {
        return Err(too_few_series(workload, load, series.count));
    }
    let writers = (0..load.writers)
        .map(|index| {
            let slice =
                index * series.count / load.writers..(index + 1) * series.count / load.writers;
            let fraction = slice.len() as f64 / series.count as f64;
            let series = Arc::clone(&series);
            let samples_per_request = load.samples_per_request;
            WriterData {
                source: Box::new(move |batches, shared: &Shared| {
                    generate_batches(&series, slice, samples_per_request, batches, shared)
                }),
                fraction,
            }
        })
        .collect();
    Ok(DataToWrite {
        series: series.count,
        start_ms: series.start_ms,
        writers,
    })
}

fn too_few_series(
    workload: &WorkloadSpec,
    load: &WriteLoad,
    series: usize,
) -> WriteThroughputError {
    WriteThroughputError::Load(format!(
        "{} writers need at least as many series; workload {} has {series}",
        load.writers, workload.name
    ))
}

#[cfg(feature = "import")]
fn data_from_files(
    workload: &WorkloadSpec,
    load: &WriteLoad,
    shares: Vec<WriterShare>,
) -> Result<DataToWrite, WriteThroughputError> {
    if shares.len() != load.writers {
        return Err(WriteThroughputError::Load(format!(
            "workload {} was split for {} writers, not {}",
            workload.name,
            shares.len(),
            load.writers
        )));
    }
    if load.visibility_probe.is_some() {
        return Err(WriteThroughputError::Load(format!(
            "workload {} writes data files, whose series do not all have a sample at the same times, so the visibility probe cannot count them; leave the probe out",
            workload.name
        )));
    }
    let samples_per_request = load.samples_per_request;
    Ok(DataToWrite {
        series: shares.iter().map(|share| share.file.series.len()).sum(),
        start_ms: shares
            .iter()
            .filter_map(|share| share.file.manifest.first_ms)
            .min()
            .unwrap_or(0),
        writers: shares
            .into_iter()
            .map(|share| WriterData {
                fraction: share.sample_fraction,
                source: Box::new(move |batches, shared: &Shared| {
                    read_batches(share, samples_per_request, batches, shared)
                }),
            })
            .collect(),
    })
}

fn sleep_until(due: Instant, shared: &Shared) {
    loop {
        let now = Instant::now();
        if now >= due || shared.stopped() {
            return;
        }
        std::thread::sleep((due - now).min(longest_sleep()));
    }
}

fn sleep_until_stopped(shared: &Shared) {
    while !shared.stopped() {
        std::thread::sleep(longest_sleep());
    }
}

fn next_batch(batches: &Receiver<Vec<Sample>>, shared: &Shared) -> Option<Vec<Sample>> {
    loop {
        if shared.stopped() {
            return None;
        }
        let received = match batches.try_recv() {
            Ok(batch) => return Some(batch),
            Err(_) => {
                let waiting = Instant::now();
                let received = batches.recv_timeout(longest_sleep());
                shared
                    .waited_for_data_ns
                    .fetch_add(waiting.elapsed().as_nanos() as u64, Ordering::Relaxed);
                received
            }
        };
        match received {
            Ok(batch) => return Some(batch),
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => {
                shared.run_out();
                return None;
            }
        }
    }
}

fn write_batches(
    mut writer: Box<dyn SampleWriter>,
    index: usize,
    samples_per_second: Option<f64>,
    max_lead_ms: i64,
    started: Instant,
    batches: Receiver<Vec<Sample>>,
    shared: &Shared,
) {
    let mut written: u64 = 0;
    let mut last_acknowledged: Option<(i64, Instant)> = None;
    while let Some(batch) = next_batch(&batches, shared) {
        let first_ms = batch.first().map_or(i64::MIN, |sample| sample.ts_ms);
        if let Some((acknowledged_ms, at)) = last_acknowledged {
            if acknowledged_ms < first_ms {
                shared.complete(index, acknowledged_ms, at);
            }
        }
        shared.set_event_time(index, first_ms);
        shared.wait_within_lead(first_ms, max_lead_ms);
        if shared.stopped() {
            break;
        }
        if let Some(rate) = samples_per_second {
            match Duration::try_from_secs_f64(written as f64 / rate) {
                Ok(offset) => sleep_until(started + offset, shared),
                Err(_) => sleep_until_stopped(shared),
            }
            if shared.stopped() {
                break;
            }
        }
        shared.widest_lead_ms.fetch_max(
            first_ms.saturating_sub(shared.slowest_event_time_ms()),
            Ordering::Relaxed,
        );
        if let Err(error) = writer.write(&batch) {
            shared.fail(error.into());
            break;
        }
        last_acknowledged = Some((first_ms, Instant::now()));
        written += batch.len() as u64;
        shared
            .acknowledged_samples
            .fetch_add(batch.len() as u64, Ordering::Relaxed);
    }
    shared.set_event_time(index, i64::MAX);
}

fn check_load(load: &WriteLoad) -> Result<(), WriteThroughputError> {
    let problem = if load.writers == 0 {
        Some("writers must be at least 1".to_string())
    } else if load.samples_per_request == 0 {
        Some("samples_per_request must be at least 1".to_string())
    } else if load.measure_ms == 0 {
        Some("measure_ms must be above 0".to_string())
    } else if load.max_event_time_lead_ms > i64::MAX as u64 {
        Some("max_event_time_lead_ms is too large".to_string())
    } else if load
        .visibility_probe
        .is_some_and(|probe| probe.interval_ms == 0 || probe.timeout_ms == 0)
    {
        Some("visibility_probe needs interval_ms and timeout_ms above 0".to_string())
    } else {
        match load.target_samples_per_second {
            Some(rate) if !(rate.is_finite() && rate > 0.0) => Some(format!(
                "target_samples_per_second must be above 0, not {rate}"
            )),
            _ => None,
        }
    };
    match problem {
        Some(problem) => Err(WriteThroughputError::Load(problem)),
        None => Ok(()),
    }
}

fn visibility_query(workload: &WorkloadSpec) -> String {
    let metrics: BTreeSet<&str> = workload
        .data
        .iter()
        .map(|record| record.metric.as_str())
        .collect();
    let window_ms = (workload.data[0].description.sample_interval_ms / 2).max(1);
    format!(
        "count(count_over_time({{__name__=~\"{}\"}}[{window_ms}ms]))",
        metrics.into_iter().collect::<Vec<_>>().join("|")
    )
}

fn answered_count(outcome: Result<RequestAnswer, RequestError>) -> Option<f64> {
    let response = match outcome.ok()? {
        RequestAnswer::Parsed(response) => response,
        RequestAnswer::Recorded(text) => serde_json::from_str(&text).ok()?,
    };
    match response {
        Response::Vector { series } => match series.as_slice() {
            [] => Some(0.0),
            [(_, value)] => value.parse().ok(),
            _ => None,
        },
        Response::Scalar { value } => value.parse().ok(),
        _ => None,
    }
}

fn milliseconds(duration: Duration) -> f64 {
    duration.as_nanos() as f64 / 1e6
}

fn probe_once(
    send: &RequestSender,
    request: &Request,
    series: u64,
    acknowledged_at: Instant,
    probe: VisibilityProbe,
    shared: &Shared,
) -> (Option<f64>, u64, u64) {
    let gives_up_at = acknowledged_at + Duration::from_millis(probe.timeout_ms);
    let (mut requests, mut failed_requests) = (0, 0);
    loop {
        let sent_at = Instant::now();
        if sent_at > gives_up_at || shared.failed() {
            return (None, requests, failed_requests);
        }
        requests += 1;
        match answered_count(send(request).outcome) {
            Some(count) if count == series as f64 => {
                return (
                    Some(milliseconds(
                        sent_at.saturating_duration_since(acknowledged_at),
                    )),
                    requests,
                    failed_requests,
                )
            }
            Some(_) => {}
            None => failed_requests += 1,
        }
        let next = sent_at + Duration::from_millis(probe.interval_ms);
        while Instant::now() < next && !shared.failed() {
            std::thread::sleep((next - Instant::now()).min(longest_sleep()));
        }
    }
}

fn probe_visibility(
    send: RequestSender,
    query: &str,
    series: u64,
    probe: VisibilityProbe,
    shared: &Shared,
    probing: &AtomicBool,
) -> Vec<ProbeOutcome> {
    let texts: Arc<[QueryText]> = Arc::from(vec![QueryText {
        language: QueryLanguage::PromQl,
        text: query.to_string(),
        dialect: None,
    }]);
    let mut outcomes = Vec::new();
    let mut probed_ms = shared.acknowledged_through_ms();
    while let Some((data_through_ms, acknowledged_at)) =
        shared.next_acknowledged(probed_ms, probing)
    {
        let request = Request::Instant {
            texts: Arc::clone(&texts),
            time_ms: data_through_ms,
            step_ms: None,
        };
        let (delay_ms, requests, failed_requests) =
            probe_once(&send, &request, series, acknowledged_at, probe, shared);
        outcomes.push(ProbeOutcome {
            data_through_ms,
            delay_ms,
            requests,
            failed_requests,
        });
        probed_ms = shared.acknowledged_through_ms();
    }
    outcomes
}

fn visibility_delays(query: String, probes: Vec<ProbeOutcome>) -> VisibilityDelays {
    let mut delays_ns: Vec<u64> = probes
        .iter()
        .filter_map(|probe| probe.delay_ms)
        .map(|ms| (ms * 1e6).round() as u64)
        .collect();
    delays_ns.sort_unstable();
    let at = |fraction: f64| {
        (!delays_ns.is_empty()).then(|| crate::harness::protocol::percentile(&delays_ns, fraction))
    };
    VisibilityDelays {
        visible: delays_ns.len() as u64,
        not_visible_within_timeout: probes.len() as u64 - delays_ns.len() as u64,
        failed_requests: probes.iter().map(|probe| probe.failed_requests).sum(),
        delay_ms_median: at(0.5),
        delay_ms_p95: at(0.95),
        delay_ms_p99: at(0.99),
        delay_ms_max: at(1.0),
        delay_ms_additional: additional_percentiles(at),
        query,
        probes,
    }
}

pub fn run_write_throughput(
    engine: &dyn EngineUnderTest,
    workload: &WorkloadSpec,
    arm: &ArmSpec,
    load: &WriteLoad,
    clocks: &MeasurementClocks,
    cpu_and_memory_sample_interval_ms: Option<u64>,
) -> Result<WriteThroughputResult, WriteThroughputError> {
    if !workload.data_files.is_empty() {
        return Err(WriteThroughputError::Load(format!(
            "workload {} has data_files, which are split by writer before the measurement",
            workload.name
        )));
    }
    write_data(
        engine,
        workload,
        arm,
        load,
        clocks,
        cpu_and_memory_sample_interval_ms,
        || {
            if workload.data.is_empty() {
                return Err(WriteThroughputError::Load(format!(
                    "workload {} has no data",
                    workload.name
                )));
            }
            generated_data(workload, load)
        },
    )
}

#[cfg(feature = "import")]
#[allow(clippy::too_many_arguments)]
pub fn run_write_throughput_of_files(
    engine: &dyn EngineUnderTest,
    workload: &WorkloadSpec,
    shares: Vec<WriterShare>,
    arm: &ArmSpec,
    load: &WriteLoad,
    clocks: &MeasurementClocks,
    cpu_and_memory_sample_interval_ms: Option<u64>,
) -> Result<WriteThroughputResult, WriteThroughputError> {
    if !workload.data.is_empty() {
        return Err(WriteThroughputError::Load(format!(
            "workload {} has data and data_files: a write-throughput measurement writes one of them",
            workload.name
        )));
    }
    write_data(
        engine,
        workload,
        arm,
        load,
        clocks,
        cpu_and_memory_sample_interval_ms,
        || data_from_files(workload, load, shares),
    )
}

fn write_data(
    engine: &dyn EngineUnderTest,
    workload: &WorkloadSpec,
    arm: &ArmSpec,
    load: &WriteLoad,
    clocks: &MeasurementClocks,
    cpu_and_memory_sample_interval_ms: Option<u64>,
    make_data: impl FnOnce() -> Result<DataToWrite, WriteThroughputError>,
) -> Result<WriteThroughputResult, WriteThroughputError> {
    check_load(load)?;
    let description = engine.description();
    let accounting = engine.cpu_accounting();
    if accounting == CpuAccounting::CallingThread {
        return Err(WriteThroughputError::Load(format!(
            "engine {} runs in the harness process, so its CPU cannot be told apart from the writers'",
            description.id
        )));
    }
    if !workload.metrics.is_empty() {
        return Err(WriteThroughputError::Load(format!(
            "workload {} has metrics, which a write-throughput measurement does not write: give its series as data",
            workload.name
        )));
    }
    let data = make_data()?;
    let series_count = data.series;
    let clock = clocks.clock_for(&accounting)?;
    let mut installed = engine.install(workload, arm)?;
    let writers = installed.sample_writers(load.writers).ok_or_else(|| {
        WriteThroughputError::Load(format!(
            "engine {} has no sample writers, so it cannot be loaded concurrently",
            description.id
        ))
    })?;
    if writers.len() != load.writers {
        return Err(WriteThroughputError::Load(format!(
            "engine {} gave {} sample writers for {} requested",
            description.id,
            writers.len(),
            load.writers
        )));
    }

    let visibility = match load.visibility_probe {
        Some(probe) => {
            let send = installed.request_sender().ok_or_else(|| {
                WriteThroughputError::Load(format!(
                    "engine {} answers no queries, so the delay until written data is visible \
                     cannot be measured; leave out the visibility probe",
                    description.id
                ))
            })?;
            Some((probe, send, visibility_query(workload)))
        }
        None => None,
    };

    let start_ms = data.start_ms;
    let shared = Arc::new(Shared {
        stop: AtomicBool::new(false),
        acknowledged_samples: AtomicU64::new(0),
        event_time_ms: (0..load.writers)
            .map(|_| AtomicI64::new(start_ms))
            .collect(),
        data_ran_out: AtomicBool::new(false),
        widest_lead_ms: AtomicI64::new(0),
        waited_for_data_ns: AtomicU64::new(0),
        event_time_changed: Condvar::new(),
        event_time_lock: Mutex::new(()),
        acknowledged: Mutex::new(Acknowledged {
            completed: vec![VecDeque::new(); load.writers],
            through: None,
        }),
        acknowledged_advanced: Condvar::new(),
        error: Mutex::new(None),
    });
    let started = Instant::now();
    let (done, finished) = std::sync::mpsc::channel();
    for (index, (writer, own)) in writers.into_iter().zip(data.writers).enumerate() {
        let samples_per_second = load
            .target_samples_per_second
            .map(|rate| rate * own.fraction);
        let (sender, receiver) = sync_channel(settings().write_batches_ahead);
        let source = own.source;
        spawn_watched(
            format!("the generator of writer {index}"),
            Arc::clone(&shared),
            done.clone(),
            move |shared| source(sender, shared),
        );
        let max_lead_ms = load.max_event_time_lead_ms as i64;
        spawn_watched(
            format!("writer {index}"),
            Arc::clone(&shared),
            done.clone(),
            move |shared| {
                write_batches(
                    writer,
                    index,
                    samples_per_second,
                    max_lead_ms,
                    started,
                    receiver,
                    shared,
                )
            },
        );
    }
    drop(done);

    let engine_clock = clock.as_clock();
    let harness_clock = OsCpuClock;
    sleep_until(started + Duration::from_millis(load.warmup_ms), &shared);
    let acknowledged_before = shared.acknowledged_samples.load(Ordering::Relaxed);
    let waited_before = shared.waited_for_data_ns.load(Ordering::Relaxed);
    let acknowledged_started = Instant::now();
    let sampler = cpu_and_memory_sample_interval_ms
        .zip(SampledSource::of_accounting(
            &accounting,
            &clocks.process_cpu_files,
        ))
        .map(|(interval_ms, source)| {
            CpuAndMemorySampler::start(Duration::from_millis(interval_ms), source)
        });
    let engine_cpu_before = engine_clock.process_cpu_ns();
    let engine_started = Instant::now();
    let harness_cpu_before = harness_clock.process_cpu_ns();
    let harness_started = Instant::now();
    let probing = Arc::new(AtomicBool::new(true));
    let prober = visibility.map(|(probe, send, query)| {
        let (shared, probing, series_count) = (
            Arc::clone(&shared),
            Arc::clone(&probing),
            series_count as u64,
        );
        std::thread::spawn(move || {
            let probes = probe_visibility(send, &query, series_count, probe, &shared, &probing);
            (query, probes)
        })
    });
    sleep_until(
        acknowledged_started + Duration::from_millis(load.measure_ms),
        &shared,
    );
    let acknowledged_after = shared.acknowledged_samples.load(Ordering::Relaxed);
    let acknowledged_window = acknowledged_started.elapsed();
    let waited_after = shared.waited_for_data_ns.load(Ordering::Relaxed);
    let engine_cpu_after = engine_clock.process_cpu_ns();
    let engine_window = engine_started.elapsed();
    let cpu_and_memory_over_time = sampler.map(CpuAndMemorySampler::finish);
    let harness_cpu_after = harness_clock.process_cpu_ns();
    let harness_window = harness_started.elapsed();
    let stopped_early = shared.stopped();
    probing.store(false, Ordering::Relaxed);
    shared.stop.store(true, Ordering::Relaxed);
    shared.event_time_changed.notify_all();
    let grace_ends = Instant::now() + Duration::from_millis(load.stop_grace_ms);
    let mut running = 2 * load.writers;
    while running > 0 {
        let left = grace_ends.saturating_duration_since(Instant::now());
        match finished.recv_timeout(left) {
            Ok(()) => running -= 1,
            Err(_) => break,
        }
    }

    let visibility = prober.map(|prober| match prober.join() {
        Ok((query, probes)) => Ok(visibility_delays(query, probes)),
        Err(payload) => Err(WriteThroughputError::Load(format!(
            "the visibility probe panicked: {}",
            panic_text(payload.as_ref())
        ))),
    });
    if let Some(error) = shared.error.lock().unwrap().take() {
        return Err(error);
    }
    let visibility = visibility.transpose()?;
    if running > 0 {
        return Err(WriteThroughputError::Load(format!(
            "{running} writer or generator threads were still running {} ms after the stop: a \
             write did not return",
            load.stop_grace_ms
        )));
    }
    if let Some(error) = engine_clock.take_read_error() {
        return Err(error.into());
    }
    if shared.data_ran_out.load(Ordering::Relaxed) {
        return Err(WriteThroughputError::Load(format!(
            "workload {} ran out of samples before the measurement ended; lengthen its duration_ms, or with data files use a shorter warm-up and measurement or a lower target rate",
            workload.name
        )));
    }
    if stopped_early {
        return Err(WriteThroughputError::Load(
            "the load stopped before the measurement ended".into(),
        ));
    }
    let (server_memory_after, server_process_memory_after) = match &accounting {
        CpuAccounting::Processes(pids) => (
            None,
            Some(processes_memory(&clocks.process_cpu_files.proc_root, pids)?),
        ),
        CpuAccounting::Cgroup(source) => {
            (Some(source.memory().map_err(ProtocolError::from)?), None)
        }
        CpuAccounting::CallingThread | CpuAccounting::NotMeasured => (None, None),
    };
    drop(installed);

    let seconds = acknowledged_window.as_secs_f64();
    let cores = |before: u64, after: u64, window: Duration| {
        after.saturating_sub(before) as f64 / 1e9 / window.as_secs_f64()
    };
    Ok(WriteThroughputResult {
        engine: description,
        harness_version: None,
        benchmark_settings: Some(settings().values(Area::System)),
        machine: None,
        workload: workload.name.clone(),
        arm: arm.name.clone(),
        series: series_count as u64,
        load: load.clone(),
        acknowledged_samples_per_second: (acknowledged_after - acknowledged_before) as f64
            / seconds,
        engine_cpu_cores: cores(engine_cpu_before, engine_cpu_after, engine_window),
        harness_cpu_cores: cores(harness_cpu_before, harness_cpu_after, harness_window),
        measured_ms: seconds * 1e3,
        cpu_source: clock.cpu_source(),
        server_memory_after,
        server_process_memory_after,
        widest_event_time_lead_ms: shared.widest_lead_ms.load(Ordering::Relaxed),
        writers_waited_for_data_fraction: Some(
            (waited_after - waited_before) as f64
                / acknowledged_window.as_nanos() as f64
                / load.writers as f64,
        ),
        cpu_frequency_governors: BTreeSet::new(),
        cpu_and_memory_over_time,
        visibility,
    })
}
