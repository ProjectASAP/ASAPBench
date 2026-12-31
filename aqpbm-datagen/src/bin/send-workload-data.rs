//! Sends sample data for the metrics of an AsapDB workload file to a Prometheus
//! Remote Write URL, in real time, until SIGTERM or SIGINT.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{ensure, Context, Result};
use aqpbm_datagen::remote_write::{
    encode, send_to, write_url, Label, Sample, Sent, TimeSeries, WriteRequest,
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
}

const SERIES_PER_REQUEST: usize = 2_000;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// The pause before a request that was not accepted is sent again.
const RETRY_PAUSE: Duration = Duration::from_secs(1);

fn main() -> Result<()> {
    exit_on_stop_signals();
    let args = Args::parse();
    let text = std::fs::read_to_string(&args.workload)
        .with_context(|| format!("reading {}", args.workload.display()))?;
    let workload = serde_json::from_str(&text)
        .with_context(|| format!("parsing {}", args.workload.display()))?;
    let metrics = workload_metrics(&workload)?;
    let target: &'static Target = Box::leak(Box::new(Target {
        url: full_url(&args.url)?,
        agent: ureq::AgentBuilder::new().timeout(REQUEST_TIMEOUT).build(),
        failing: AtomicBool::new(false),
    }));
    let (ended, end) = mpsc::channel();
    for metric in metrics {
        eprintln!(
            "sending {}: {} series, one sample every {} ms",
            metric.name,
            metric.label_set_count() * metric.series_per_label_set(),
            metric.sample_interval_ms
        );
        let ended = ended.clone();
        std::thread::spawn(move || ended.send(send_without_end(&metric, target)));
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
    ensure!(!rest.is_empty(), "--url {url}: names no server");
    Ok(match rest.split_once('/') {
        None | Some((_, "")) => write_url(url.trim_end_matches('/')),
        Some(_) => url.to_owned(),
    })
}

fn now_ms() -> u64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    now.expect("the clock is past 1970").as_millis() as u64
}

/// Sends `metric`'s samples at each multiple of its interval, when that time
/// comes. Samples not accepted before the next ones are due are left out.
fn send_without_end(metric: &WorkloadMetric, target: &Target) -> Result<()> {
    let interval = metric.sample_interval_ms;
    let sets_per_request = (SERIES_PER_REQUEST / metric.series_per_label_set()).max(1);
    let sets: Vec<usize> = (0..metric.label_set_count()).collect();
    let mut timestamp = (now_ms() / interval + 1) * interval;
    loop {
        std::thread::sleep(Duration::from_millis(timestamp.saturating_sub(now_ms())));
        for sets in sets.chunks(sets_per_request) {
            let body = encode(&request(metric, sets, timestamp as i64));
            if !target.send(&body, timestamp + interval)? {
                break;
            }
        }
        // The next multiple, or the latest one when sending fell behind.
        timestamp = (timestamp + interval).max(now_ms() / interval * interval);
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

struct Target {
    url: String,
    agent: ureq::Agent,
    /// Whether the last request was not accepted: only a change is reported.
    failing: AtomicBool,
}

impl Target {
    /// Sends `body` until it is accepted (`true`) or it is `deadline_ms`
    /// (`false`). `Err` when the server refuses the data itself.
    fn send(&self, body: &[u8], deadline_ms: u64) -> Result<bool> {
        loop {
            let problem = match send_to(&self.agent, &self.url, body) {
                Ok(Sent::Accepted) => {
                    if self.failing.swap(false, Ordering::Relaxed) {
                        eprintln!("{} accepts data again", self.url);
                    }
                    return Ok(true);
                }
                Ok(Sent::Busy) => "is busy or not ready yet (429 or 503)".to_owned(),
                // Without an answer there is a transport error.
                Err(error) if error.is::<ureq::Error>() => format!("did not answer ({error:#})"),
                Err(error) => return Err(error),
            };
            if !self.failing.swap(true, Ordering::Relaxed) {
                eprintln!("{} {problem}; trying again until it accepts data", self.url);
            }
            std::thread::sleep(RETRY_PAUSE);
            if now_ms() >= deadline_ms {
                return Ok(false);
            }
        }
    }
}
