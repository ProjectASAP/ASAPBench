//! Sends sample data for the metrics of an AsapDB workload file to a Prometheus
//! Remote Write URL, in real time, until SIGTERM or SIGINT.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{mpsc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{bail, ensure, Context, Result};
use aqpbm_datagen::remote_write::{
    encode, post, write_url, Label, Sample, TimeSeries, WriteRequest,
};
use aqpbm_datagen::workload_metrics::{workload_metrics, WorkloadMetric};
use clap::Parser;

/// Send sample data for the metrics that an AsapDB workload file describes, in
/// real time, until stopped. Two of these with the same file send the same
/// samples. Label values are made up (`job_0`), so a query for one certain
/// value finds no data.
#[derive(Parser)]
struct Args {
    /// The workload file (JSON). Its `data_workload.sources` describes the
    /// metrics.
    #[arg(long)]
    workload: PathBuf,
    /// The Remote Write URL to send to. `/api/v1/write` is added to a URL
    /// without a path.
    #[arg(long, default_value = "http://localhost:8088/api/v1/write")]
    url: String,
    /// First send the samples of this many past seconds, as fast as the server
    /// takes them, and then go on in real time without a gap. For a server
    /// without data: one that has newer samples may refuse the older ones.
    #[arg(long, value_name = "SECONDS", default_value_t = 0)]
    backfill_seconds: u64,
    /// Create this empty file when the backfill is done, at once without one. A
    /// file left from an earlier run is removed first. A container's health
    /// check can test for it.
    #[arg(long, value_name = "FILE")]
    backfill_done_file: Option<PathBuf>,
}

const SERIES_PER_REQUEST: usize = 2_000;

/// How many requests are sent at the same time: in a backfill in all, in real time
/// for each metric. They have different series and the same sample time. All are
/// answered before the next time begins, because AsapDB may drop a sample that is
/// older than the newest it has.
const PARALLEL_REQUESTS: usize = 4;

/// How long the server may take to answer: one sample interval, within these.
const SHORTEST_TIMEOUT: Duration = Duration::from_secs(5);
const LONGEST_TIMEOUT: Duration = Duration::from_secs(30);

/// The pause once the server has refused every unsent request in a row: a tenth
/// of the sample interval, and at most this.
const LONGEST_RETRY_PAUSE: Duration = Duration::from_secs(1);

/// The pause during a backfill once the server has refused every request of a
/// round.
const BACKFILL_RETRY_PAUSE: Duration = Duration::from_millis(100);

/// How often a backfill says how far it is.
const BACKFILL_PROGRESS_EVERY: Duration = Duration::from_secs(10);

/// A change is reported once it has held for this long, so that a server that
/// refuses some of the requests does not fill the log.
const REPORTED_AFTER: Duration = Duration::from_secs(5);

fn main() -> Result<()> {
    exit_on_stop_signals();
    let args = Args::parse();
    if let Some(file) = &args.backfill_done_file {
        // Created too, so that a path that cannot be written fails now and not
        // after the backfill.
        std::fs::write(file, "")
            .and_then(|()| std::fs::remove_file(file))
            .with_context(|| format!("creating and removing {}", file.display()))?;
    }
    let text = std::fs::read_to_string(&args.workload)
        .with_context(|| format!("reading {}", args.workload.display()))?;
    let workload = serde_json::from_str(&text)
        .with_context(|| format!("parsing {}", args.workload.display()))?;
    let metrics = workload_metrics(&workload)?;
    let target: &'static Target = Box::leak(Box::new(Target {
        url: full_url(&args.url)?,
        // A redirected POST would become a GET without the samples.
        // By default, it would keep only one connection open between requests.
        agent: ureq::AgentBuilder::new()
            .redirects(0)
            .max_idle_connections_per_host(PARALLEL_REQUESTS * metrics.len())
            .build(),
        trouble: Mutex::default(),
    }));
    for metric in &metrics {
        eprintln!(
            "sending {}: {} series, one sample every {} ms",
            metric.name,
            metric.label_set_count() * metric.series_per_label_set(),
            metric.sample_interval_ms
        );
    }
    let sent_until = match args.backfill_seconds {
        0 => now_ms(),
        seconds => backfill(&metrics, seconds, target)?,
    };
    if let Some(file) = &args.backfill_done_file {
        std::fs::write(file, "").with_context(|| format!("creating {}", file.display()))?;
    }
    let (ended, end) = mpsc::channel();
    for metric in metrics {
        let first = next_multiple(sent_until, metric.sample_interval_ms);
        let ended = ended.clone();
        std::thread::spawn(move || ended.send(send_without_end(&metric, first, target)));
    }
    // A thread ends only when the server refuses the data for good.
    end.recv().expect("this function holds a sender")
}

/// SIGTERM and SIGINT end the process with code 0. As a container's first
/// process it would otherwise ignore SIGTERM.
fn exit_on_stop_signals() {
    extern "C" fn exit(_signal: libc::c_int) {
        // SAFETY: `_exit` may be called in a signal handler.
        unsafe { libc::_exit(0) }
    }
    let handler = exit as extern "C" fn(libc::c_int);
    for signal in [libc::SIGTERM, libc::SIGINT] {
        // SAFETY: the handler calls nothing but `_exit`.
        unsafe { libc::signal(signal, handler as libc::sighandler_t) };
    }
}

fn full_url(url: &str) -> Result<String> {
    let rest = url
        .strip_prefix("http://")
        .with_context(|| format!("--url {url}: must start with http://"))?;
    let has_server = !rest.is_empty() && !rest.starts_with('/');
    ensure!(has_server, "--url {url}: names no server");
    let full = match rest.split_once('/') {
        None | Some((_, "")) => write_url(url.trim_end_matches('/')),
        Some(_) => url.to_owned(),
    };
    let parsed = ureq::post(&full)
        .request_url()
        .with_context(|| format!("--url {url}"))?;
    ensure!(parsed.port() != Some(0), "--url {url}: 0 is not a port");
    Ok(full)
}

fn now_ms() -> u64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    now.expect("the clock is past 1970").as_millis() as u64
}

/// The first multiple of `interval_ms` after `time_ms`.
fn next_multiple(time_ms: u64, interval_ms: u64) -> u64 {
    (time_ms / interval_ms + 1) * interval_ms
}

/// The label sets of `metric`, in the parts that are sent as one request.
fn parts(metric: &WorkloadMetric) -> Vec<Vec<usize>> {
    let sets_per_request = (SERIES_PER_REQUEST / metric.series_per_label_set()).max(1);
    let sets: Vec<usize> = (0..metric.label_set_count()).collect();
    sets.chunks(sets_per_request).map(<[_]>::to_vec).collect()
}

/// Sends the samples of the last `seconds` seconds, and those that become due
/// meanwhile. Returns the time up to which every sample has been sent.
///
/// The samples of all metrics in the order of their times: AsapDB compares a
/// sample's time with the newest one of any metric, and may drop it when it is
/// older. So a refused request is sent again before any later sample, as often as
/// it takes.
fn backfill(metrics: &[WorkloadMetric], seconds: u64, target: &Target) -> Result<u64> {
    let begun = Instant::now();
    let from = now_ms().saturating_sub(seconds.saturating_mul(1000)).max(1);
    let requests: Vec<_> = metrics
        .iter()
        .map(|metric| (metric, parts(metric)))
        .collect();
    let (mut samples, mut refused) = (0, 0);
    let mut next_progress = BACKFILL_PROGRESS_EVERY;
    let mut sent_until = from - 1;
    loop {
        let next = metrics
            .iter()
            .map(|metric| next_multiple(sent_until, metric.sample_interval_ms))
            .min()
            .expect("a workload has metrics");
        if next > now_ms() {
            break;
        }
        let due = |(metric, _): &&(&WorkloadMetric, _)| next % metric.sample_interval_ms == 0;
        let due_requests: Vec<_> = requests
            .iter()
            .filter(due)
            .flat_map(|(metric, parts)| parts.iter().map(move |sets| (*metric, sets)))
            .collect();
        let count =
            |metric: &WorkloadMetric, sets: &[usize]| sets.len() * metric.series_per_label_set();
        samples += due_requests
            .iter()
            .map(|(metric, sets)| count(metric, sets))
            .sum::<usize>();
        let refused = Mutex::new(&mut refused);
        send_in_rounds(
            due_requests,
            None,
            BACKFILL_RETRY_PAUSE,
            |(metric, sets)| {
                let body = encode(&request(metric, sets, next as i64));
                let error = match target.send(&body, LONGEST_TIMEOUT) {
                    Err(error) => error.downcast::<BadRequest>()?,
                    answer => return answer,
                };
                let mut refused = lock(&refused);
                if **refused == 0 {
                    eprintln!("backfill: samples are left out, because {error}");
                }
                **refused += count(metric, sets);
                Ok(None) // not to be sent again
            },
        )?;
        sent_until = next;
        if begun.elapsed() >= next_progress {
            let behind = now_ms().saturating_sub(sent_until) / 1000;
            eprintln!("backfill: {behind} s behind");
            next_progress = begun.elapsed() + BACKFILL_PROGRESS_EVERY;
        }
    }
    eprintln!(
        "backfill done in {:.1} s: {samples} samples up to Unix time {} s, {refused} of them \
         refused by the server",
        begun.elapsed().as_secs_f64(),
        sent_until as f64 / 1000.0
    );
    Ok(sent_until)
}

/// What has become of some requests.
struct Sent<T> {
    accepted: Vec<T>,
    unsent: VecDeque<T>,
    /// What the server last did when it refused one.
    refusal: Option<String>,
}

/// Sends `requests` in rounds, each of them once per round, until the server has
/// accepted all or `deadline_ms` is reached. After a round in which it accepted
/// none, there is a `pause`. `send` returns what the server did when it refused the
/// request for the moment. Its error ends everything.
fn send_in_rounds<T: Send>(
    requests: impl Into<VecDeque<T>>,
    deadline_ms: Option<u64>,
    pause: Duration,
    send: impl Fn(&T) -> Result<Option<String>> + Sync,
) -> Result<Sent<T>> {
    let mut sent = Sent {
        accepted: Vec::new(),
        unsent: requests.into(),
        refusal: None,
    };
    while !sent.unsent.is_empty() {
        let accepted_before = sent.accepted.len();
        send_round(&mut sent, deadline_ms, &send)?;
        if sent.accepted.len() == accepted_before {
            std::thread::sleep(pause);
        }
        if deadline_ms.is_some_and(|deadline_ms| now_ms() >= deadline_ms) {
            break;
        }
    }
    Ok(sent)
}

/// Sends each unsent request once, up to [`PARALLEL_REQUESTS`] at the same time.
/// A thread stops early when a request is refused after the deadline. Without a
/// deadline it stops at any refusal, so that a busy server gets few requests
/// between two pauses.
fn send_round<T: Send>(
    sent: &mut Sent<T>,
    deadline_ms: Option<u64>,
    send: impl Fn(&T) -> Result<Option<String>> + Sync,
) -> Result<()> {
    let threads = sent.unsent.len().min(PARALLEL_REQUESTS);
    let unsent = Mutex::new(std::mem::take(&mut sent.unsent));
    let send_some = || {
        let (mut accepted, mut refused, mut refusal) = (Vec::new(), Vec::new(), None);
        loop {
            let Some(request) = lock(&unsent).pop_front() else {
                break;
            };
            match send(&request) {
                Ok(None) => accepted.push(request),
                Ok(Some(problem)) => {
                    refused.push(request);
                    refusal = Some(problem);
                    if deadline_ms.is_none_or(|deadline_ms| now_ms() >= deadline_ms) {
                        break;
                    }
                }
                Err(error) => {
                    // So that the other threads end too.
                    lock(&unsent).clear();
                    return Err(error);
                }
            }
        }
        Ok((accepted, refused, refusal))
    };
    let results: Vec<_> = std::thread::scope(|scope| {
        let threads: Vec<_> = (0..threads).map(|_| scope.spawn(send_some)).collect();
        let results = threads.into_iter().map(|thread| thread.join());
        results
            .map(|result| result.expect("no thread panics"))
            .collect()
    });
    sent.unsent = unsent.into_inner().expect("no thread panics");
    for result in results {
        let (accepted, refused, refusal) = result?;
        sent.accepted.extend(accepted);
        // Behind the others, which the server may accept.
        sent.unsent.extend(refused);
        sent.refusal = refusal.or(sent.refusal.take());
    }
    Ok(())
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().expect("no thread panics")
}

/// Sends `metric`'s samples at each multiple of its interval from `first` on,
/// when that time comes. Samples not accepted before the next ones are due are
/// left out.
fn send_without_end(metric: &WorkloadMetric, first: u64, target: &Target) -> Result<()> {
    let interval_ms = metric.sample_interval_ms;
    let interval = Duration::from_millis(interval_ms);
    let pause = (interval / 10).min(LONGEST_RETRY_PAUSE);
    let timeout = interval.clamp(SHORTEST_TIMEOUT, LONGEST_TIMEOUT);
    let mut requests = VecDeque::from(parts(metric));
    let mut leaving_out = Trouble::default();
    let mut timestamp = first;
    loop {
        std::thread::sleep(Duration::from_millis(timestamp.saturating_sub(now_ms())));
        let deadline_ms = timestamp + interval_ms;
        let sent = send_in_rounds(requests, Some(deadline_ms), pause, |sets| {
            let body = encode(&request(metric, sets, timestamp as i64));
            target.send(&body, timeout)
        })?;
        let (unsent, refusal) = (sent.unsent.len(), sent.refusal);
        // What is still unsent is the first to be sent at the next time.
        requests = sent.unsent;
        requests.extend(sent.accepted);
        // The next multiple, or the latest one when sending fell behind.
        let next = deadline_ms.max(now_ms() / interval_ms * interval_ms);
        let left_out = unsent > 0 || next > deadline_ms;
        let name = &metric.name;
        // Lost samples are reported at once: a sender that is a little too slow
        // loses them only now and then.
        match leaving_out.changed(left_out, Duration::ZERO) {
            Some(true) => {
                let reason = refusal.map_or_else(
                    || {
                        format!("sending all of them takes longer than the sample interval, {interval_ms} ms")
                    },
                    |problem| format!("the server {problem}"),
                );
                eprintln!("{name}: some samples are left out, because {reason}");
            }
            Some(false) => eprintln!("{name}: all samples are sent in time again"),
            None => {}
        }
        timestamp = next;
    }
}

/// The samples of `metric`'s label sets `sets` at `timestamp`.
fn request(metric: &WorkloadMetric, sets: &[usize], timestamp: i64) -> WriteRequest {
    let label = |(name, value)| Label { name, value };
    let series = sets.iter().flat_map(|&set| metric.series(set, timestamp));
    let timeseries = series.map(|(labels, value)| TimeSeries {
        labels: labels.into_iter().map(label).collect(),
        samples: vec![Sample { value, timestamp }],
    });
    WriteRequest {
        timeseries: timeseries.collect(),
    }
}

/// Whether something is known to go wrong: what was last reported about it.
#[derive(Default)]
struct Trouble {
    reported: bool,
    /// Since when it has been the other way round.
    changed_at: Option<Instant>,
}

impl Trouble {
    /// Takes in whether it goes wrong now. The new state when it is time to
    /// report it: trouble after it has held for `trouble_after`, its end after
    /// [`REPORTED_AFTER`].
    fn changed(&mut self, trouble: bool, trouble_after: Duration) -> Option<bool> {
        if trouble == self.reported {
            self.changed_at = None;
            return None;
        }
        let held = self.changed_at.get_or_insert_with(Instant::now).elapsed();
        if held
            < (if trouble {
                trouble_after
            } else {
                REPORTED_AFTER
            })
        {
            return None;
        }
        self.changed_at = None;
        self.reported = trouble;
        Some(trouble)
    }
}

/// The server answered 400: these samples will never be accepted. Prometheus
/// does so for samples older than those it has.
#[derive(Debug)]
struct BadRequest(String);

impl std::fmt::Display for BadRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for BadRequest {}

struct Target {
    url: String,
    agent: ureq::Agent,
    /// Whether the server refuses requests, those of all metrics.
    trouble: Mutex<Trouble>,
}

impl Target {
    /// Sends `body`. `None` when the server accepted it, else what it did, such
    /// as `answered 503`. `Err` when it refuses the data itself, a
    /// [`BadRequest`] when it answered 400.
    fn send(&self, body: &[u8], timeout: Duration) -> Result<Option<String>> {
        let request = post(&self.agent, &self.url).timeout(timeout);
        let problem = match request.send_bytes(body) {
            Ok(response) if response.status() < 300 => {
                if self.trouble(false) {
                    eprintln!("{} accepts data again", self.url);
                }
                // The connection is used again once the body is read.
                let _ = std::io::copy(&mut response.into_reader(), &mut std::io::sink());
                return Ok(None);
            }
            Ok(response) => bail!(
                "{} answered {}, a redirect to {}: give that address as --url",
                self.url,
                response.status(),
                response.header("Location").unwrap_or("nowhere")
            ),
            Err(ureq::Error::Status(code @ (429 | 500..=599), response)) => {
                let _ = std::io::copy(&mut response.into_reader(), &mut std::io::sink());
                format!("is busy or not ready (it answered {code})")
            }
            Err(ureq::Error::Status(code, response)) => {
                let text = response.into_string().unwrap_or_default();
                let problem = format!("{} answered {code}: {text}", self.url);
                if code == 400 {
                    bail!(BadRequest(problem));
                }
                bail!(problem);
            }
            Err(error) => format!("did not answer ({error})"),
        };
        if self.trouble(true) {
            eprintln!("{} {problem}; trying again until it accepts data", self.url);
        }
        Ok(Some(problem))
    }

    /// Takes in whether the server refused a request; whether to report it.
    fn trouble(&self, refused: bool) -> bool {
        let mut trouble = lock(&self.trouble);
        trouble.changed(refused, REPORTED_AFTER).is_some()
    }
}
