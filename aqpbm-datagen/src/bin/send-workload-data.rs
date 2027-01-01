//! Sends sample data for the metrics of an AsapDB workload file to a Prometheus
//! Remote Write URL, in real time, until SIGTERM or SIGINT.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{bail, ensure, Context, Result};
use aqpbm_datagen::data_description::DataDescription;
use aqpbm_datagen::remote_write::{
    encode, post, write_url, Label, Sample, TimeSeries, WriteRequest,
};
use aqpbm_datagen::workload_metrics::{workload_metrics, WorkloadMetric};
use clap::Parser;
use serde::de::DeserializeOwned;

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
    /// A file (JSON) that says what the workload file does not: how the values
    /// of its metrics are spread. Two senders need the same one.
    #[arg(long)]
    data_description: Option<PathBuf>,
    /// The Remote Write URL to send to. `/api/v1/write` is added to a URL
    /// without a path.
    #[arg(long, default_value = "http://localhost:8088/api/v1/write")]
    url: String,
    /// Send one part of the series only: `2/4` is the second of four parts.
    /// Four of these, `1/4` to `4/4`, together send exactly what one without
    /// this option sends, for more series than one can send in time.
    #[arg(long, default_value = "1/1", value_parser = parse_shard)]
    shard: Shard,
}

/// Which label sets this process sends: a histogram's buckets stay together.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Shard {
    /// From 0.
    index: usize,
    count: usize,
}

fn parse_shard(text: &str) -> Result<Shard, String> {
    let numbers = text.split_once('/').and_then(|(number, count)| {
        Some((number.parse::<usize>().ok()?, count.parse::<usize>().ok()?))
    });
    match numbers {
        Some((number, count)) if (1..=count).contains(&number) => Ok(Shard {
            index: number - 1,
            count,
        }),
        _ => Err("must be NUMBER/COUNT with NUMBER from 1 to COUNT, such as 2/4".to_owned()),
    }
}

const SERIES_PER_REQUEST: usize = 2_000;

/// How long the server may take to answer: one sample interval, within these.
const SHORTEST_TIMEOUT: Duration = Duration::from_secs(5);
const LONGEST_TIMEOUT: Duration = Duration::from_secs(30);

/// The pause after a request that was not accepted: a tenth of the sample
/// interval, and at most this.
const LONGEST_RETRY_PAUSE: Duration = Duration::from_secs(1);

fn main() -> Result<()> {
    exit_on_stop_signals();
    let args = Args::parse();
    let workload = read_json(&args.workload)?;
    let description = match &args.data_description {
        Some(path) => read_json(path)?,
        None => DataDescription::default(),
    };
    let metrics = workload_metrics(&workload, &description)?;
    let target: &'static Target = Box::leak(Box::new(Target {
        url: full_url(&args.url)?,
        // A redirected POST would become a GET without the samples.
        agent: ureq::AgentBuilder::new().redirects(0).build(),
        failing: AtomicBool::new(false),
    }));
    let (ended, end) = mpsc::channel();
    for metric in metrics {
        let sets: Vec<usize> = (args.shard.index..metric.label_set_count())
            .step_by(args.shard.count)
            .collect();
        eprintln!(
            "sending {}: {} series, one sample every {} ms",
            metric.name,
            sets.len() * metric.series_per_label_set(),
            metric.sample_interval_ms
        );
        let ended = ended.clone();
        std::thread::spawn(move || ended.send(send_without_end(&metric, &sets, target)));
    }
    // A thread ends only when the server refuses the data for good.
    end.recv().expect("this function holds a sender")
}

fn read_json<T: DeserializeOwned>(path: &Path) -> Result<T> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))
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

/// Sends the samples of `metric`'s label sets `sets` at each multiple of its
/// interval, when that time comes. Samples not accepted before the next ones
/// are due are left out.
fn send_without_end(metric: &WorkloadMetric, sets: &[usize], target: &Target) -> Result<()> {
    let interval_ms = metric.sample_interval_ms;
    let interval = Duration::from_millis(interval_ms);
    let pause = (interval / 10).min(LONGEST_RETRY_PAUSE);
    let timeout = interval.clamp(SHORTEST_TIMEOUT, LONGEST_TIMEOUT);
    let sets_per_request = (SERIES_PER_REQUEST / metric.series_per_label_set()).max(1);
    let mut requests: VecDeque<&[usize]> = sets.chunks(sets_per_request).collect();
    let mut leaving_out = false;
    let mut timestamp = (now_ms() / interval_ms + 1) * interval_ms;
    loop {
        std::thread::sleep(Duration::from_millis(timestamp.saturating_sub(now_ms())));
        let deadline_ms = timestamp + interval_ms;
        let mut unsent = requests.len();
        while unsent > 0 {
            // The unsent requests are in front. What is still there at the
            // deadline is the first to be sent at the next time.
            let sets = requests.pop_front().expect("at least `unsent` requests");
            let body = encode(&request(metric, sets, timestamp as i64));
            if target.send(&body, timeout)? {
                unsent -= 1;
                requests.push_back(sets);
                continue;
            }
            // Behind the other unsent ones, which the server may accept.
            requests.insert(unsent - 1, sets);
            std::thread::sleep(pause);
            if now_ms() >= deadline_ms {
                break;
            }
        }
        // The next multiple, or the latest one when sending fell behind.
        let next = deadline_ms.max(now_ms() / interval_ms * interval_ms);
        let left_out = unsent > 0 || next > deadline_ms;
        if left_out != leaving_out {
            leaving_out = left_out;
            let name = &metric.name;
            if left_out {
                eprintln!(
                    "{name}: some samples are left out, because sending all of them took longer \
                     than the sample interval, {interval_ms} ms"
                );
            } else {
                eprintln!("{name}: all samples are sent in time again");
            }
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

struct Target {
    url: String,
    agent: ureq::Agent,
    /// Whether the last request was not accepted: only a change is reported.
    failing: AtomicBool,
}

impl Target {
    /// Sends `body`: whether the server accepted it. `Err` when it refuses the
    /// data itself.
    fn send(&self, body: &[u8], timeout: Duration) -> Result<bool> {
        let request = post(&self.agent, &self.url).timeout(timeout);
        let problem = match request.send_bytes(body) {
            Ok(response) if response.status() < 300 => {
                if self.failing.swap(false, Ordering::Relaxed) {
                    eprintln!("{} accepts data again", self.url);
                }
                // The connection is used again once the body is read.
                let _ = std::io::copy(&mut response.into_reader(), &mut std::io::sink());
                return Ok(true);
            }
            Ok(response) => bail!(
                "{} answered {}, a redirect to {}: give that address as --url",
                self.url,
                response.status(),
                response.header("Location").unwrap_or("nowhere")
            ),
            Err(ureq::Error::Status(code @ (429 | 500..=599), response)) => {
                let _ = std::io::copy(&mut response.into_reader(), &mut std::io::sink());
                format!("is busy or not ready yet (it answered {code})")
            }
            Err(ureq::Error::Status(code, response)) => {
                let text = response.into_string().unwrap_or_default();
                bail!("{} answered {code}: {text}", self.url);
            }
            Err(error) => format!("did not answer ({error})"),
        };
        if !self.failing.swap(true, Ordering::Relaxed) {
            eprintln!("{} {problem}; trying again until it accepts data", self.url);
        }
        Ok(false)
    }
}
