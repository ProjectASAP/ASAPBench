//! `send-workload-data`, run as a process against a small HTTP server.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use aqpbm_datagen::remote_write::WriteRequest;
use prost::Message;

/// A running sender, and the workload file it reads.
struct Sender {
    process: Child,
    workload: PathBuf,
}

/// Sends `series` series of one metric, a sample each per `interval_ms`.
fn send(url: &str, series: u64, interval_ms: u64) -> Sender {
    let sources =
        format!(r#"{{"up": {{"series_count": {series}, "sample_interval": {interval_ms}}}}}"#);
    send_sources(url, &sources, &[])
}

/// Sends the metrics `sources` of a workload, with more command line options.
fn send_sources(url: &str, sources: &str, options: &[&str]) -> Sender {
    static NUMBER: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let number = NUMBER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let file = format!("workload-{}-{number}.json", std::process::id());
    let workload = std::env::temp_dir().join(file);
    let text = format!(
        r#"{{"query_workload": {{"language": "promql"}}, "data_workload": {{"sources": {sources}}}}}"#
    );
    std::fs::write(&workload, text).unwrap();
    let process = Command::new(env!("CARGO_BIN_EXE_send-workload-data"))
        .args(["--workload", workload.to_str().unwrap(), "--url", url])
        .args(options)
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    Sender { process, workload }
}

impl Sender {
    /// Waits for the process to end: its exit code and standard error.
    fn end(self) -> (Option<i32>, String) {
        let Output { status, stderr, .. } = self.process.wait_with_output().unwrap();
        std::fs::remove_file(&self.workload).unwrap();
        (status.code(), String::from_utf8(stderr).unwrap())
    }

    /// Stops the process as a container runtime does.
    fn stop(self) -> (Option<i32>, String) {
        // SAFETY: the process is this test's child, not yet waited for.
        unsafe { libc::kill(self.process.id() as i32, libc::SIGTERM) };
        self.end()
    }
}

fn listen() -> (TcpListener, String) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    (listener, url)
}

/// The next request at `listener`, one connection each; not yet answered.
fn receive(listener: &TcpListener) -> (TcpStream, WriteRequest) {
    let mut stream = BufReader::new(listener.accept().unwrap().0);
    let (mut line, mut length) = (String::new(), 0);
    stream.read_line(&mut line).unwrap();
    assert!(line.starts_with("POST /api/v1/write "), "{line}");
    while line != "\r\n" {
        line.clear();
        stream.read_line(&mut line).unwrap();
        if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            length = value.trim().parse().unwrap();
        }
    }
    let mut body = vec![0; length];
    stream.read_exact(&mut body).unwrap();
    let bytes = snap::raw::Decoder::new().decompress_vec(&body).unwrap();
    let request = WriteRequest::decode(bytes.as_slice()).unwrap();
    (stream.into_inner(), request)
}

/// Answers the next request at `listener` with `status`; what it held.
fn answer(listener: &TcpListener, status: &str) -> WriteRequest {
    let (stream, request) = receive(listener);
    reply(stream, status);
    request
}

fn reply(mut stream: TcpStream, status: &str) {
    let head = format!("HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: 0\r\n\r\n");
    stream.write_all(head.as_bytes()).unwrap();
}

/// A server that is not ready gets the same samples again, for any status of
/// its own fault: they are at a multiple of the sample interval. SIGTERM ends
/// the sender with code 0.
#[test]
fn it_waits_for_the_server_and_stops_on_sigterm() {
    let (listener, url) = listen();
    let sender = send(&url, 3, 3000);
    let first = answer(&listener, "503 Service Unavailable");
    assert_eq!(answer(&listener, "500 Internal Server Error"), first);
    assert_eq!(answer(&listener, "204 No Content"), first);
    assert_eq!(first.timeseries.len(), 3);
    for series in &first.timeseries {
        assert_eq!(series.samples[0].timestamp % 3000, 0);
    }
    // The next request comes only after the answer was read.
    answer(&listener, "204 No Content");
    let (code, stderr) = sender.stop();
    assert_eq!(code, Some(0), "{stderr}");
    // It was over too soon to be worth a message.
    assert!(!stderr.contains("503"), "{stderr}");
}

/// A server that refuses many requests for the moment still gets every series
/// in time, and the log stays quiet: the sender tries the other series at once,
/// and pauses for 1 s only when all unsent requests were refused.
///
/// Here the 4 requests of one time get 2 refusals each. A pause after each
/// refusal would put 1 s before every next request, so the shortest wait tells
/// whether there is one, on a slow machine too.
#[test]
fn a_busy_server_gets_every_series_in_time() {
    let (listener, url) = listen();
    let sender = send(&url, 6001, 20_000);
    let mut series: BTreeSet<String> = BTreeSet::new();
    let mut times: BTreeSet<i64> = BTreeSet::new();
    let mut shortest_wait = Duration::MAX;
    for _ in 0..4 {
        let mut request = receive(&listener);
        for _ in 0..2 {
            reply(request.0, "429 Too Many Requests");
            let refused = Instant::now();
            request = receive(&listener);
            shortest_wait = shortest_wait.min(refused.elapsed());
        }
        reply(request.0, "204 No Content");
        for one in request.1.timeseries {
            let labels = one.labels.iter();
            let labels = labels.map(|l| format!("{}={};", l.name, l.value));
            assert!(series.insert(labels.collect()), "sent twice");
            times.insert(one.samples[0].timestamp);
        }
    }
    let (_, stderr) = sender.stop();
    assert_eq!(stderr.lines().count(), 1, "{stderr}"); // `sending up`
    assert_eq!(series.len(), 6001);
    assert_eq!(times.len(), 1, "{times:?}");
    let pause = Duration::from_secs(1);
    assert!(shortest_wait < pause, "{shortest_wait:?} after a refusal");
}

/// Nothing listens when the sender starts: it goes on, and sends once a server
/// is there.
#[test]
fn it_waits_for_a_server_that_is_down() {
    let (listener, url) = listen();
    let address = listener.local_addr().unwrap();
    drop(listener);
    let sender = send(&url, 3, 1000);
    std::thread::sleep(Duration::from_millis(7000));
    let listener = TcpListener::bind(address).unwrap();
    for _ in 0..8 {
        assert_eq!(answer(&listener, "204 No Content").timeseries.len(), 3);
    }
    let (code, stderr) = sender.stop();
    assert_eq!(code, Some(0), "{stderr}");
    for message in [
        "left out, because the server did not answer",
        "trying again until it accepts data",
        "accepts data again",
        "sent in time again",
    ] {
        assert_eq!(stderr.matches(message).count(), 1, "{message}: {stderr}");
    }
}

/// A server that takes a request and never answers is given up on, and the
/// sender says that samples are missing.
#[test]
fn it_gives_up_on_a_request_without_an_answer() {
    let (listener, url) = listen();
    let sender = send(&url, 3, 1000);
    let (hanging, request) = receive(&listener);
    let next = answer(&listener, "204 No Content");
    drop(hanging);
    let time = |request: &WriteRequest| request.timeseries[0].samples[0].timestamp;
    assert!(time(&next) >= time(&request) + 5000);
    answer(&listener, "204 No Content");
    let (_, stderr) = sender.stop();
    let message = "left out, because the server did not answer";
    assert!(stderr.contains(message), "{stderr}");
}

/// A server that refuses the data, or sends it elsewhere, ends the sender.
#[test]
fn a_refusal_or_a_redirect_ends_it() {
    for (status, message) in [
        ("400 Bad Request", "answered 400"),
        ("302 Found\r\nLocation: /login", "a redirect to /login"),
    ] {
        let (listener, url) = listen();
        let sender = send(&url, 3, 1000);
        answer(&listener, status);
        let (code, stderr) = sender.end();
        assert_eq!(code, Some(1), "{stderr}");
        assert!(stderr.contains(message), "{stderr}");
    }
}

/// An address that cannot be right is refused at once.
#[test]
fn a_wrong_url_is_refused() {
    for url in [
        "https://localhost",
        "http://",
        "http://:8088",
        "http://localhost:0",
        "http://localhost:99999",
        "http://localhost:80a/api/v1/write",
    ] {
        let (code, stderr) = send(url, 3, 1000).end();
        assert_eq!(code, Some(1), "{url}: {stderr}");
        assert!(stderr.contains("--url"), "{url}: {stderr}");
    }
}

/// Three shards together send the series of one sender, each series once and
/// with the same value at the same time.
#[test]
fn shards_together_send_what_one_sender_sends() {
    // Per time, every (labels, value) that a sender's first requests hold.
    let samples_of = |options: &'static [&'static str]| {
        std::thread::spawn(move || {
            let (listener, url) = listen();
            let sources = r#"{"up": {"series_count": 10, "sample_interval": 1000},
                "d": {"metric_type": "histogram", "sample_interval": 1000},
                "d_bucket": {"series_count": 60}}"#;
            let sender = send_sources(&url, sources, options);
            let mut samples: BTreeMap<i64, Vec<(String, u64)>> = BTreeMap::new();
            // Four metrics, one request each, for 6 seconds.
            for _ in 0..24 {
                for series in answer(&listener, "204 No Content").timeseries {
                    let labels = series.labels.iter();
                    let labels = labels.map(|label| format!("{}={};", label.name, label.value));
                    let sample = (labels.collect(), series.samples[0].value.to_bits());
                    let at = samples.entry(series.samples[0].timestamp).or_default();
                    at.push(sample);
                }
            }
            sender.stop();
            samples
        })
    };
    let one = samples_of(&[]);
    let shards = [
        samples_of(&["--shard", "1/3"]),
        samples_of(&["--shard", "2/3"]),
        samples_of(&["--shard", "3/3"]),
    ];
    let one = one.join().unwrap();
    let shards = shards.map(|shard| shard.join().unwrap());
    // A time in the middle, which every sender has sent in full.
    let time = one.keys().nth(3).unwrap();
    let sorted = |mut samples: Vec<_>| {
        samples.sort_unstable();
        samples
    };
    assert_eq!(one[time].len(), 10 + 60 + 5 + 5);
    let together: Vec<_> = shards
        .iter()
        .flat_map(|shard| shard[time].clone())
        .collect();
    assert!(shards.iter().all(|shard| shard[time].len() < 40));
    assert_eq!(sorted(together), sorted(one[time].clone()));
}

/// A shard that is not one of the shards is refused.
#[test]
fn a_shard_outside_the_count_is_refused() {
    for shard in ["0/3", "4/3", "3", "1/0", "a/b"] {
        let (_, stderr) = send_sources("http://localhost", "{}", &["--shard", shard]).end();
        assert!(stderr.contains("NUMBER/COUNT"), "{shard}: {stderr}");
    }
}
