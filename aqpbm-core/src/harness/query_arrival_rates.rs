use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use rand::seq::SliceRandom;
use rand::{Rng, SeedableRng};
use rand_xoshiro::Xoshiro256PlusPlus;
use serde::{Deserialize, Serialize};

use crate::harness::cpu_and_memory_over_time::{
    CpuAndMemoryOverTime, CpuAndMemorySampler, SampledSource,
};
use crate::harness::engine::EngineDescription;
use crate::harness::machine::MachineDescription;
use crate::harness::one_shot::{
    OneShotCpuAccounting, OneShotError, OneShotQueryEngine, OneShotResult,
};
use crate::harness::protocol::{nearest_rank, CpuClock, OsCpuClock};
use crate::settings::{additional_percentiles, milliseconds, settings, Area, SettingValues};

const DISTINCT_ERRORS: usize = 20;
const OTHER_ERRORS: &str = "other errors";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ArrivalTimes {
    EvenlySpaced,
    Poisson,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum QueryOrder {
    Shuffled,
    Listed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AfterARateNotKept {
    Stop,
    Continue,
}

fn write_name(value: &impl Serialize, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    let name = serde_json::to_value(value).map_err(|_| fmt::Error)?;
    formatter.write_str(name.as_str().ok_or(fmt::Error)?)
}

impl fmt::Display for ArrivalTimes {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_name(self, formatter)
    }
}

impl fmt::Display for QueryOrder {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_name(self, formatter)
    }
}

impl fmt::Display for AfterARateNotKept {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_name(self, formatter)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArrivalSettings {
    pub rates_per_second: Vec<f64>,
    #[serde(default = "default_senders")]
    pub senders: usize,
    #[serde(default = "default_warmup_seconds")]
    pub warmup_seconds: f64,
    #[serde(default = "default_measure_seconds")]
    pub measure_seconds: f64,
    #[serde(default = "default_arrival_times")]
    pub arrival_times: ArrivalTimes,
    #[serde(default = "default_query_order")]
    pub query_order: QueryOrder,
    #[serde(default)]
    pub seed: u64,
    #[serde(default = "default_after_a_rate_not_kept")]
    pub after_a_rate_not_kept: AfterARateNotKept,
    #[serde(default = "default_backlog_growth_limit_fraction")]
    pub backlog_growth_limit_fraction: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latency_limit_ms: Option<f64>,
    #[serde(default = "default_harness_late_limit_ms")]
    pub harness_late_limit_ms: f64,
}

pub fn default_senders() -> usize {
    32
}

pub fn default_warmup_seconds() -> f64 {
    20.0
}

pub fn default_measure_seconds() -> f64 {
    60.0
}

pub fn default_arrival_times() -> ArrivalTimes {
    ArrivalTimes::EvenlySpaced
}

pub fn default_query_order() -> QueryOrder {
    QueryOrder::Shuffled
}

pub fn default_after_a_rate_not_kept() -> AfterARateNotKept {
    AfterARateNotKept::Stop
}

pub fn default_backlog_growth_limit_fraction() -> f64 {
    0.05
}

pub fn default_harness_late_limit_ms() -> f64 {
    100.0
}

impl ArrivalSettings {
    pub fn check(&self) -> Result<(), String> {
        let positive = |value: f64| value.is_finite() && value > 0.0;
        if self.rates_per_second.is_empty()
            || !self.rates_per_second.iter().copied().all(positive)
            || !self
                .rates_per_second
                .windows(2)
                .all(|pair| pair[0] < pair[1])
        {
            return Err(format!(
                "rates_per_second {:?}: list at least one rate, each above 0 and above the one before it",
                self.rates_per_second
            ));
        }
        if self.senders == 0 {
            return Err("senders must be at least 1".into());
        }
        if !positive(self.measure_seconds) {
            return Err("measure_seconds must be above 0".into());
        }
        if !(self.warmup_seconds.is_finite() && self.warmup_seconds >= 0.0) {
            return Err("warmup_seconds must be 0 or above".into());
        }
        if !(self.backlog_growth_limit_fraction >= 0.0 && self.backlog_growth_limit_fraction < 1.0)
        {
            return Err("backlog_growth_limit_fraction must be from 0 to below 1".into());
        }
        if self.latency_limit_ms.is_some_and(|limit| !positive(limit)) {
            return Err("latency_limit_ms must be above 0".into());
        }
        if !positive(self.harness_late_limit_ms) {
            return Err("harness_late_limit_ms must be above 0".into());
        }
        Ok(())
    }

    pub fn check_for_queries(&self, queries: usize) -> Result<(), String> {
        self.check()?;
        if queries == 0 {
            return Err("no query has a text this system can answer".into());
        }
        let slowest = self.rates_per_second[0];
        if slowest * self.measure_seconds < queries as f64 {
            return Err(format!(
                "at {slowest} queries per second, {} s hold fewer arrivals than the {queries} queries, so some would not be measured; measure at least {} s, raise the lowest rate or list fewer queries",
                self.measure_seconds,
                (queries as f64 / slowest).ceil()
            ));
        }
        Ok(())
    }
}

pub struct SentQuery {
    pub outcome: Result<(), String>,
    pub answer_read_at: Option<Instant>,
}

pub type QuerySender = Arc<dyn Fn(&str) -> SentQuery + Send + Sync>;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Latency {
    pub median_ms: f64,
    pub p95_ms: f64,
    pub p99_ms: f64,
    pub max_ms: f64,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub additional_ms: BTreeMap<String, f64>,
}

impl Latency {
    fn of(mut values: Vec<f64>) -> Option<Latency> {
        values.sort_by(f64::total_cmp);
        Some(Latency {
            median_ms: nearest_rank(&values, 0.5)?,
            p95_ms: nearest_rank(&values, 0.95)?,
            p99_ms: nearest_rank(&values, 0.99)?,
            max_ms: *values.last()?,
            additional_ms: additional_percentiles(|fraction| nearest_rank(&values, fraction)),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueryAtRate {
    pub id: String,
    pub planned: usize,
    pub answered: usize,
    pub failed: usize,
    pub not_sent: usize,
    pub from_planned_arrival: Option<Latency>,
    pub from_sending: Option<Latency>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RateResult {
    pub rate_per_second: f64,
    pub planned: usize,
    pub sent: usize,
    pub answered: usize,
    pub failed: usize,
    pub not_sent: usize,
    pub answered_per_second: f64,
    pub from_planned_arrival: Option<Latency>,
    pub from_sending: Option<Latency>,
    pub unanswered_at_window_start: usize,
    pub unanswered_at_window_end: usize,
    pub kept_up: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub not_kept_because: Vec<String>,
    pub harness_late_ms_p99: f64,
    pub harness_late_ms_max: f64,
    pub harness_kept_time: bool,
    pub harness_cpu_cores: f64,
    pub arrivals_that_waited_for_a_sender: usize,
    pub server_cpu_cores: Option<f64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub errors: BTreeMap<String, usize>,
    pub queries: Vec<QueryAtRate>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_and_memory_over_time: Option<CpuAndMemoryOverTime>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueryLeftOut {
    pub id: String,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArrivalRatesResult {
    pub engine: EngineDescription,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness_version: Option<String>,
    pub benchmark_settings: SettingValues,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine: Option<MachineDescription>,
    pub workload: String,
    pub configuration: String,
    pub configuration_options: serde_json::Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query_variant: Option<String>,
    pub arrivals: ArrivalSettings,
    pub queries: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub queries_left_out: Vec<QueryLeftOut>,
    pub highest_rate_kept: Option<f64>,
    pub rates: Vec<RateResult>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stopped_because: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub cpu_frequency_governors: BTreeSet<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArrivalRecord {
    pub rate_per_second: f64,
    pub query: String,
    pub planned_ms: f64,
    pub measured: bool,
    pub harness_late_ms: Option<f64>,
    pub sent_late_ms: Option<f64>,
    pub from_planned_arrival_ms: Option<f64>,
    pub from_sending_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct PlannedArrival {
    after: Duration,
    query: usize,
}

fn planned_arrivals(
    arrivals: &ArrivalSettings,
    position: usize,
    queries: usize,
) -> Vec<PlannedArrival> {
    let rate = arrivals.rates_per_second[position];
    let end = arrivals.warmup_seconds + arrivals.measure_seconds;
    let seed = arrivals.seed.wrapping_add(position as u64);
    let mut times = Xoshiro256PlusPlus::seed_from_u64(seed);
    let mut orders = Xoshiro256PlusPlus::seed_from_u64(seed);
    let mut cycle: Vec<usize> = (0..queries).collect();
    let mut planned = Vec::new();
    let mut after = 0.0;
    loop {
        let index = planned.len();
        after = match arrivals.arrival_times {
            ArrivalTimes::EvenlySpaced => index as f64 / rate,
            ArrivalTimes::Poisson => after - (1.0 - times.random::<f64>()).ln() / rate,
        };
        if after >= end {
            return planned;
        }
        if index.is_multiple_of(queries) && arrivals.query_order == QueryOrder::Shuffled {
            cycle.shuffle(&mut orders);
        }
        planned.push(PlannedArrival {
            after: Duration::from_secs_f64(after),
            query: cycle[index % queries],
        });
    }
}

fn sleep_until(due: Instant) {
    loop {
        let now = Instant::now();
        if due <= now {
            return;
        }
        std::thread::sleep((due - now).min(milliseconds(settings().schedule_longest_sleep_ms)));
    }
}

fn ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

#[derive(Default)]
struct Arrival {
    dispatched_at: Option<Instant>,
    waited_for_a_sender: bool,
    sent_at: Option<Instant>,
    finished_at: Option<Instant>,
    error: Option<String>,
}

struct Finished {
    position: usize,
    sent_at: Instant,
    finished_at: Instant,
    error: Option<String>,
}

fn server_cpu_ns(accounting: Option<&OneShotCpuAccounting>) -> Option<u64> {
    match accounting? {
        OneShotCpuAccounting::Cgroup(source) => source.cpu().ok().map(|cpu| cpu.usage_ns),
        _ => None,
    }
}

struct Window {
    start: Instant,
    end: Instant,
    harness_cpu_cores: f64,
    server_cpu_cores: Option<f64>,
    cpu_and_memory_over_time: Option<CpuAndMemoryOverTime>,
}

fn send_at_rate(
    planned: &[PlannedArrival],
    texts: &[(String, String)],
    arrivals: &ArrivalSettings,
    sender: &QuerySender,
    accounting: Option<&OneShotCpuAccounting>,
    sample_interval_ms: Option<u64>,
) -> (Vec<Arrival>, Instant, Window) {
    let stop = AtomicBool::new(false);
    let outstanding = AtomicUsize::new(0);
    let (work, waiting) = mpsc::channel::<usize>();
    let waiting = Mutex::new(waiting);
    let (done, finished) = mpsc::channel::<Finished>();
    std::thread::scope(|scope| {
        for _ in 0..arrivals.senders {
            let done = done.clone();
            let (waiting, stop, outstanding) = (&waiting, &stop, &outstanding);
            scope.spawn(move || loop {
                let next = waiting.lock().expect("arrivals lock").recv();
                let Ok(position) = next else {
                    return;
                };
                if stop.load(Ordering::SeqCst) {
                    return;
                }
                let sent_at = Instant::now();
                let sent = sender(&texts[planned[position].query].1);
                let finished_at = sent.answer_read_at.unwrap_or_else(Instant::now);
                outstanding.fetch_sub(1, Ordering::SeqCst);
                let finished = Finished {
                    position,
                    sent_at,
                    finished_at,
                    error: sent.outcome.err(),
                };
                if done.send(finished).is_err() {
                    return;
                }
            });
        }
        drop(done);
        let started = Instant::now();
        let start = started + Duration::from_secs_f64(arrivals.warmup_seconds);
        let end = start + Duration::from_secs_f64(arrivals.measure_seconds);
        let (stop, outstanding) = (&stop, &outstanding);
        let dispatcher = scope.spawn(move || {
            let mut dispatched = Vec::with_capacity(planned.len());
            for (position, arrival) in planned.iter().enumerate() {
                sleep_until(started + arrival.after);
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                let waits = outstanding.fetch_add(1, Ordering::SeqCst) >= arrivals.senders;
                dispatched.push((Instant::now(), waits));
                if work.send(position).is_err() {
                    break;
                }
            }
            dispatched
        });
        let harness = OsCpuClock;
        sleep_until(start);
        let measured_from = Instant::now();
        let harness_before = harness.process_cpu_ns();
        let server_before = server_cpu_ns(accounting);
        let sampler = sample_interval_ms
            .zip(accounting)
            .map(|(interval, accounting)| {
                CpuAndMemorySampler::start(
                    Duration::from_millis(interval),
                    SampledSource::of_one_shot(accounting),
                )
            });
        sleep_until(end);
        stop.store(true, Ordering::SeqCst);
        let wall_ns = measured_from.elapsed().as_nanos() as f64;
        let harness_after = harness.process_cpu_ns();
        let server_after = server_cpu_ns(accounting);
        let window = Window {
            start,
            end,
            harness_cpu_cores: harness_after.saturating_sub(harness_before) as f64 / wall_ns,
            server_cpu_cores: server_before
                .zip(server_after)
                .map(|(before, after)| after.saturating_sub(before) as f64 / wall_ns),
            cpu_and_memory_over_time: sampler.map(CpuAndMemorySampler::finish),
        };
        let mut records: Vec<Arrival> = planned.iter().map(|_| Arrival::default()).collect();
        for finished in finished {
            let record = &mut records[finished.position];
            record.sent_at = Some(finished.sent_at);
            record.finished_at = Some(finished.finished_at);
            record.error = finished.error;
        }
        for (record, (at, waits)) in records
            .iter_mut()
            .zip(dispatcher.join().expect("the dispatcher does not panic"))
        {
            record.dispatched_at = Some(at);
            record.waited_for_a_sender = waits;
        }
        (records, started, window)
    })
}

fn count_error(errors: &mut BTreeMap<String, usize>, error: &str) {
    let known = errors.contains_key(error) || errors.len() < DISTINCT_ERRORS;
    *errors
        .entry(if known { error } else { OTHER_ERRORS }.to_string())
        .or_default() += 1;
}

struct Counts {
    planned: usize,
    sent: usize,
    failed: usize,
    from_planned: Vec<f64>,
    from_sending: Vec<f64>,
}

fn counts<'a>(measured: impl Iterator<Item = &'a (Instant, &'a Arrival)>) -> Counts {
    let mut counts = Counts {
        planned: 0,
        sent: 0,
        failed: 0,
        from_planned: Vec::new(),
        from_sending: Vec::new(),
    };
    for (due, arrival) in measured {
        counts.planned += 1;
        let (Some(sent_at), Some(finished_at)) = (arrival.sent_at, arrival.finished_at) else {
            continue;
        };
        counts.sent += 1;
        if arrival.error.is_some() {
            counts.failed += 1;
            continue;
        }
        counts
            .from_planned
            .push(ms(finished_at.saturating_duration_since(*due)));
        counts
            .from_sending
            .push(ms(finished_at.saturating_duration_since(sent_at)));
    }
    counts
}

fn rate_result(
    rate: f64,
    planned: &[PlannedArrival],
    records: &[Arrival],
    started: Instant,
    window: Window,
    texts: &[(String, String)],
    arrivals: &ArrivalSettings,
) -> RateResult {
    let due: Vec<(Instant, &Arrival)> = planned
        .iter()
        .zip(records)
        .map(|(planned, record)| (started + planned.after, record))
        .collect();
    let unanswered_at = |at: Instant| {
        due.iter()
            .filter(|(due, record)| {
                *due < at && record.finished_at.is_none_or(|finished| finished >= at)
            })
            .count()
    };
    let measured: Vec<(usize, (Instant, &Arrival))> = planned
        .iter()
        .zip(&due)
        .filter(|(_, (due, _))| *due >= window.start)
        .map(|(planned, due)| (planned.query, *due))
        .collect();
    let all = counts(measured.iter().map(|(_, arrival)| arrival));
    let answered_in_window = records
        .iter()
        .filter(|record| {
            record.error.is_none()
                && record
                    .finished_at
                    .is_some_and(|at| at >= window.start && at < window.end)
        })
        .count();
    let mut errors = BTreeMap::new();
    for (_, (_, record)) in &measured {
        if let Some(error) = &record.error {
            count_error(&mut errors, error);
        }
    }
    let mut late: Vec<f64> = measured
        .iter()
        .filter_map(|(_, (due, record))| {
            Some(ms(record.dispatched_at?.saturating_duration_since(*due)))
        })
        .collect();
    late.sort_by(f64::total_cmp);
    let harness_late_ms_p99 = nearest_rank(&late, 0.99).unwrap_or(0.0);
    let dispatched = late.len();
    let unanswered_at_window_start = unanswered_at(window.start);
    let unanswered_at_window_end = unanswered_at(window.end);
    let growth = unanswered_at_window_end as f64 - unanswered_at_window_start as f64;
    let growth_limit = (arrivals.backlog_growth_limit_fraction * all.planned as f64).max(1.0);
    let mut not_kept_because = Vec::new();
    if all.failed > 0 {
        not_kept_because.push(format!("{} of {} queries failed", all.failed, all.planned));
    }
    if growth > growth_limit {
        not_kept_because.push(format!(
            "unanswered queries grew from {unanswered_at_window_start} to {unanswered_at_window_end}, more than {growth_limit:.1}"
        ));
    }
    if let Some(limit) = arrivals.latency_limit_ms {
        let mut latencies = all.from_planned.clone();
        latencies.resize(all.planned, f64::INFINITY);
        latencies.sort_by(f64::total_cmp);
        let p99 = nearest_rank(&latencies, 0.99).unwrap_or(f64::INFINITY);
        if p99 > limit {
            not_kept_because.push(if p99.is_finite() {
                format!("the 99th percentile latency {p99:.1} ms is above {limit} ms")
            } else {
                format!("more than 1% of the queries have no answer, so the 99th percentile latency is above {limit} ms")
            });
        }
    }
    let queries = texts
        .iter()
        .enumerate()
        .map(|(position, (id, _))| {
            let own = counts(
                measured
                    .iter()
                    .filter(|(query, _)| *query == position)
                    .map(|(_, arrival)| arrival),
            );
            QueryAtRate {
                id: id.clone(),
                planned: own.planned,
                answered: own.from_planned.len(),
                failed: own.failed,
                not_sent: own.planned - own.sent,
                from_planned_arrival: Latency::of(own.from_planned),
                from_sending: Latency::of(own.from_sending),
            }
        })
        .collect();
    RateResult {
        rate_per_second: rate,
        planned: all.planned,
        sent: all.sent,
        answered: all.from_planned.len(),
        failed: all.failed,
        not_sent: all.planned - all.sent,
        answered_per_second: answered_in_window as f64 / arrivals.measure_seconds,
        from_planned_arrival: Latency::of(all.from_planned),
        from_sending: Latency::of(all.from_sending),
        unanswered_at_window_start,
        unanswered_at_window_end,
        kept_up: not_kept_because.is_empty(),
        not_kept_because,
        harness_late_ms_p99,
        harness_late_ms_max: late.last().copied().unwrap_or(0.0),
        harness_kept_time: dispatched == all.planned
            && harness_late_ms_p99 <= arrivals.harness_late_limit_ms,
        harness_cpu_cores: window.harness_cpu_cores,
        arrivals_that_waited_for_a_sender: measured
            .iter()
            .filter(|(_, (_, record))| record.waited_for_a_sender)
            .count(),
        server_cpu_cores: window.server_cpu_cores,
        errors,
        queries,
        cpu_and_memory_over_time: window.cpu_and_memory_over_time,
    }
}

fn arrival_records(
    rate: f64,
    planned: &[PlannedArrival],
    records: Vec<Arrival>,
    started: Instant,
    texts: &[(String, String)],
    warmup_seconds: f64,
) -> Vec<ArrivalRecord> {
    let warmup = Duration::from_secs_f64(warmup_seconds);
    planned
        .iter()
        .zip(records)
        .map(|(planned, record)| {
            let due = started + planned.after;
            let after = |from: Option<Instant>, to: Option<Instant>| {
                Some(ms(to?.saturating_duration_since(from?)))
            };
            ArrivalRecord {
                rate_per_second: rate,
                query: texts[planned.query].0.clone(),
                planned_ms: ms(planned.after),
                measured: planned.after >= warmup,
                harness_late_ms: after(Some(due), record.dispatched_at),
                sent_late_ms: after(Some(due), record.sent_at),
                from_planned_arrival_ms: after(Some(due), record.finished_at),
                from_sending_ms: after(record.sent_at, record.finished_at),
                error: record.error,
            }
        })
        .collect()
}

fn queries_to_send(answered: &OneShotResult) -> (Vec<(String, String)>, Vec<QueryLeftOut>) {
    let mut texts = Vec::new();
    let mut left_out = Vec::new();
    for query in &answered.queries {
        let error = query.runs.iter().find_map(|run| run.error.clone());
        match (&query.sql, error) {
            (Some(sql), None) => texts.push((query.id.clone(), sql.clone())),
            (_, error) => left_out.push(QueryLeftOut {
                id: query.id.clone(),
                reason: error
                    .or_else(|| query.skipped.clone())
                    .unwrap_or_else(|| "it was not run".into()),
            }),
        }
    }
    (texts, left_out)
}

pub fn run_arrival_rates(
    engine: &mut dyn OneShotQueryEngine,
    answered: &OneShotResult,
    arrivals: &ArrivalSettings,
    cpu_and_memory_sample_interval_ms: Option<u64>,
    progress: &mut dyn FnMut(&str),
) -> Result<(ArrivalRatesResult, Vec<ArrivalRecord>), OneShotError> {
    let (texts, queries_left_out) = queries_to_send(answered);
    for left_out in &queries_left_out {
        progress(&format!(
            "query {} is not sent at the arrival rates: {}",
            left_out.id, left_out.reason
        ));
    }
    arrivals
        .check_for_queries(texts.len())
        .map_err(OneShotError::Arrivals)?;
    let sender = engine.query_sender(arrivals.senders)?;
    let accounting = engine.cpu_accounting();
    let mut rates: Vec<RateResult> = Vec::new();
    let mut all_records = Vec::new();
    let mut stopped_because = None;
    for (position, &rate) in arrivals.rates_per_second.iter().enumerate() {
        if let Err(error) = engine.wait_until_idle() {
            stopped_because = Some(format!("before {rate} queries per second: {error}"));
            break;
        }
        let planned = planned_arrivals(arrivals, position, texts.len());
        let (records, started, window) = send_at_rate(
            &planned,
            &texts,
            arrivals,
            &sender,
            accounting.as_ref(),
            cpu_and_memory_sample_interval_ms,
        );
        let result = rate_result(rate, &planned, &records, started, window, &texts, arrivals);
        all_records.extend(arrival_records(
            rate,
            &planned,
            records,
            started,
            &texts,
            arrivals.warmup_seconds,
        ));
        progress(&result.describe());
        let kept_up = result.kept_up;
        rates.push(result);
        if !kept_up
            && arrivals.after_a_rate_not_kept == AfterARateNotKept::Stop
            && position + 1 < arrivals.rates_per_second.len()
        {
            stopped_because = Some(format!("{rate} queries per second were not kept up with"));
            break;
        }
    }
    let highest_rate_kept = rates
        .iter()
        .take_while(|rate| rate.kept_up && rate.harness_kept_time)
        .last()
        .map(|rate| rate.rate_per_second);
    let result = ArrivalRatesResult {
        engine: answered.engine.clone(),
        harness_version: None,
        benchmark_settings: settings().values(Area::System),
        machine: None,
        workload: answered.workload.clone(),
        configuration: answered.configuration.clone(),
        configuration_options: answered.configuration_options.clone(),
        query_variant: answered.query_variant.clone(),
        arrivals: arrivals.clone(),
        queries: texts.into_iter().map(|(id, _)| id).collect(),
        queries_left_out,
        highest_rate_kept,
        rates,
        stopped_because,
        cpu_frequency_governors: BTreeSet::new(),
    };
    Ok((result, all_records))
}

impl RateResult {
    pub fn describe(&self) -> String {
        let latency = self.from_planned_arrival.as_ref().map_or_else(
            || "no answers".to_string(),
            |latency| {
                format!(
                    "latency median {:.1} ms, p99 {:.1} ms",
                    latency.median_ms, latency.p99_ms
                )
            },
        );
        let verdict = if self.kept_up {
            "kept up".to_string()
        } else {
            format!("not kept up: {}", self.not_kept_because.join("; "))
        };
        let late = if self.harness_kept_time {
            String::new()
        } else {
            format!(
                "; the benchmark itself sent late (99th percentile {:.1} ms), so this rate is not counted as kept",
                self.harness_late_ms_p99
            )
        };
        format!(
            "{} queries per second: {} of {} answered, {latency}, {verdict}{late}",
            self.rate_per_second, self.answered, self.planned
        )
    }
}

pub fn write_arrival_rates_csv(
    directory: &Path,
    results: &[ArrivalRatesResult],
) -> Result<PathBuf, csv::Error> {
    let path = directory.join("arrival-rates.csv");
    let number = |value: Option<f64>| value.map_or_else(String::new, |value| value.to_string());
    let mut out = csv::Writer::from_path(&path)?;
    let mut header_written = false;
    for result in results {
        for rate in &result.rates {
            let latency = rate.from_planned_arrival.as_ref();
            let sending = rate.from_sending.as_ref();
            let row: [(&str, &dyn fmt::Display); 25] = [
                ("system", &result.engine.id),
                ("arm", &result.configuration),
                ("workload", &result.workload),
                ("queries", &result.queries.len()),
                ("rate_per_second", &rate.rate_per_second),
                ("kept_up", &rate.kept_up),
                ("harness_kept_time", &rate.harness_kept_time),
                ("planned", &rate.planned),
                ("answered", &rate.answered),
                ("failed", &rate.failed),
                ("not_sent", &rate.not_sent),
                ("answered_per_second", &rate.answered_per_second),
                (
                    "latency_median_ms",
                    &number(latency.map(|latency| latency.median_ms)),
                ),
                (
                    "latency_p95_ms",
                    &number(latency.map(|latency| latency.p95_ms)),
                ),
                (
                    "latency_p99_ms",
                    &number(latency.map(|latency| latency.p99_ms)),
                ),
                (
                    "latency_max_ms",
                    &number(latency.map(|latency| latency.max_ms)),
                ),
                (
                    "from_sending_median_ms",
                    &number(sending.map(|latency| latency.median_ms)),
                ),
                (
                    "from_sending_p99_ms",
                    &number(sending.map(|latency| latency.p99_ms)),
                ),
                (
                    "unanswered_at_window_start",
                    &rate.unanswered_at_window_start,
                ),
                ("unanswered_at_window_end", &rate.unanswered_at_window_end),
                (
                    "arrivals_that_waited_for_a_sender",
                    &rate.arrivals_that_waited_for_a_sender,
                ),
                ("server_cpu_cores", &number(rate.server_cpu_cores)),
                ("harness_cpu_cores", &rate.harness_cpu_cores),
                ("harness_late_ms_p99", &rate.harness_late_ms_p99),
                ("not_kept_because", &rate.not_kept_because.join("; ")),
            ];
            if !header_written {
                out.write_record(row.iter().map(|(name, _)| *name))?;
                header_written = true;
            }
            out.write_record(row.iter().map(|(_, value)| value.to_string()))?;
        }
    }
    out.flush()?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn arrivals(rate: f64) -> ArrivalSettings {
        serde_json::from_value(serde_json::json!({
            "rates_per_second": [rate],
            "warmup_seconds": 1.0,
            "measure_seconds": 3.0
        }))
        .unwrap()
    }

    #[test]
    fn evenly_spaced_arrivals_ask_every_query_once_in_each_cycle() {
        let planned = planned_arrivals(&arrivals(10.0), 0, 4);
        assert_eq!(planned.len(), 40);
        assert_eq!(planned[7].after, Duration::from_millis(700));
        for cycle in planned.chunks(4) {
            let mut queries: Vec<usize> = cycle.iter().map(|arrival| arrival.query).collect();
            queries.sort_unstable();
            assert_eq!(queries, [0, 1, 2, 3]);
        }
        assert!(planned
            .chunks(4)
            .any(|cycle| cycle.iter().map(|arrival| arrival.query).ne(0..4)));
        assert_eq!(planned, planned_arrivals(&arrivals(10.0), 0, 4));
        let mut listed = arrivals(10.0);
        listed.query_order = QueryOrder::Listed;
        assert!(planned_arrivals(&listed, 0, 4)
            .iter()
            .enumerate()
            .all(|(index, arrival)| arrival.query == index % 4));
    }

    #[test]
    fn poisson_arrivals_have_the_rate_and_irregular_gaps() {
        let mut settings = arrivals(1000.0);
        settings.arrival_times = ArrivalTimes::Poisson;
        let planned = planned_arrivals(&settings, 0, 1);
        assert!((3700..4300).contains(&planned.len()), "{}", planned.len());
        let gaps: Vec<f64> = planned
            .windows(2)
            .map(|pair| (pair[1].after - pair[0].after).as_secs_f64())
            .collect();
        let longer_than_mean = gaps.iter().filter(|gap| **gap > 0.001).count() as f64;
        let fraction = longer_than_mean / gaps.len() as f64;
        assert!((fraction - (-1.0f64).exp()).abs() < 0.05, "{fraction}");
        settings.seed = 1;
        assert_ne!(planned, planned_arrivals(&settings, 0, 1));
    }

    #[test]
    fn settings_that_measure_nothing_are_refused() {
        let refused = |change: &dyn Fn(&mut ArrivalSettings)| {
            let mut settings = arrivals(1.0);
            change(&mut settings);
            settings.check_for_queries(2).unwrap_err()
        };
        assert!(refused(&|s| s.rates_per_second = vec![]).contains("rates_per_second"));
        assert!(refused(&|s| s.rates_per_second = vec![2.0, 1.0]).contains("rates_per_second"));
        assert!(refused(&|s| s.rates_per_second = vec![0.0]).contains("rates_per_second"));
        assert!(refused(&|s| s.senders = 0).contains("senders"));
        assert!(refused(&|s| s.measure_seconds = 0.0).contains("measure_seconds"));
        assert!(refused(&|s| s.measure_seconds = 1.0).contains("measure at least 2 s"));
        assert!(refused(&|s| s.latency_limit_ms = Some(0.0)).contains("latency_limit_ms"));
        arrivals(1.0).check_for_queries(3).unwrap();
        assert!(arrivals(1.0).check_for_queries(0).is_err());
    }
}
