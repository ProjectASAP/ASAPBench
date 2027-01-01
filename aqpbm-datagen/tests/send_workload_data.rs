//! `send-workload-data`, run as a process against a small HTTP server.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};

use aqpbm_datagen::remote_write::WriteRequest;
use prost::Message;

/// A running sender, and the workload file it reads.
struct Sender {
    process: Child,
    workload: PathBuf,
}

/// Sends `series` series of one metric, a sample each per `interval_ms`.
fn send(url: &str, series: u64, interval_ms: u64) -> Sender {
    static NUMBER: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let number = NUMBER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let file = format!("workload-{}-{number}.json", std::process::id());
    let workload = std::env::temp_dir().join(file);
    let text = format!(
        r#"{{"query_workload": {{"language": "promql"}}, "data_workload": {{"sources":
            {{"up": {{"series_count": {series}, "sample_interval": {interval_ms}}}}}}}}}"#
    );
    std::fs::write(&workload, text).unwrap();
    let process = Command::new(env!("CARGO_BIN_EXE_send-workload-data"))
        .args(["--workload", workload.to_str().unwrap(), "--url", url])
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
    let (mut stream, request) = receive(listener);
    let head = format!("HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: 0\r\n\r\n");
    stream.write_all(head.as_bytes()).unwrap();
    request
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
/// at every time, and the log stays quiet: the sender tries the other series at
/// once. First at the shortest usual interval; then with 24 refusals for 8
/// requests, which would not fit in the interval with a pause after each.
#[test]
fn a_busy_server_gets_every_series_each_time() {
    gets_every_series(9000, 1000, |number| number % 3 != 0);
    gets_every_series(16_000, 2000, |number| number % 4 == 0);
}

fn gets_every_series(series_count: usize, interval_ms: u64, accepted: fn(u32) -> bool) {
    let (listener, url) = listen();
    let sender = send(&url, series_count as u64, interval_ms);
    let mut series_at: BTreeMap<i64, BTreeSet<String>> = BTreeMap::new();
    let mut number = 0;
    while series_at.len() < 5 {
        number += 1;
        if !accepted(number) {
            answer(&listener, "429 Too Many Requests");
            continue;
        }
        for series in answer(&listener, "204 No Content").timeseries {
            let labels = series
                .labels
                .iter()
                .map(|l| format!("{}={};", l.name, l.value));
            let at = series_at.entry(series.samples[0].timestamp).or_default();
            assert!(at.insert(labels.collect()), "sent twice");
        }
    }
    let (_, stderr) = sender.stop();
    assert_eq!(stderr.lines().count(), 1, "{stderr}"); // `sending up`
                                                       // The last time is not complete yet.
    for (time, series) in series_at.iter().take(4) {
        assert_eq!(series.len(), series_count, "{time}");
    }
}

/// Nothing listens when the sender starts: it goes on, and sends once a server
/// is there.
#[test]
fn it_waits_for_a_server_that_is_down() {
    let (listener, url) = listen();
    let address = listener.local_addr().unwrap();
    drop(listener);
    let sender = send(&url, 3, 1000);
    std::thread::sleep(std::time::Duration::from_millis(7000));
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
