//! `send-workload-data`, run as a process against a small HTTP server.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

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

fn now_ms() -> i64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    now.unwrap().as_millis() as i64
}

fn listen() -> (TcpListener, String) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    (listener, url)
}

/// The next connection, which must come within 30 seconds.
fn accept(listener: &TcpListener) -> TcpStream {
    listener.set_nonblocking(true).unwrap();
    let begun = Instant::now();
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false).unwrap();
                return stream;
            }
            Err(error) if error.kind() == ErrorKind::WouldBlock => {
                assert!(begun.elapsed() < Duration::from_secs(30), "no request");
                std::thread::sleep(Duration::from_millis(1));
            }
            Err(error) => panic!("{error}"),
        }
    }
}

/// The next request at `listener`, one connection each; not yet answered.
fn receive(listener: &TcpListener) -> (TcpStream, WriteRequest) {
    let mut stream = BufReader::new(accept(listener));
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

/// A backfill sends every past sample once and in the order of time, over all
/// metrics, also those that become due while it runs, and real time goes on
/// from there. The server here is slow and refuses one request in three.
#[test]
fn a_backfill_has_no_gap_and_no_duplicate() {
    let (listener, url) = listen();
    let sources = r#"{"fast": {"series_count": 3, "sample_interval": 1000},
        "slow": {"series_count": 2, "sample_interval": 2000}}"#;
    let started_ms = now_ms();
    let sender = send_sources(&url, sources, &["--backfill-seconds", "10"]);
    let mut times: BTreeMap<(String, String), Vec<i64>> = BTreeMap::new();
    let mut newest = 0;
    for number in 0.. {
        std::thread::sleep(Duration::from_millis(100));
        if number % 3 == 1 {
            answer(&listener, "503 Service Unavailable");
            continue;
        }
        let request = answer(&listener, "204 No Content");
        let time = request.timeseries[0].samples[0].timestamp;
        if time <= started_ms {
            assert!(time >= newest, "{time} after {newest}");
        }
        newest = newest.max(time);
        for series in request.timeseries {
            let label = |name: &str| {
                let found = series.labels.iter().find(|label| label.name == name);
                found.map_or(String::new(), |label| label.value.clone())
            };
            let series_times = times
                .entry((label("__name__"), label("instance")))
                .or_default();
            series_times.push(series.samples[0].timestamp);
        }
        // Until real time has gone on for a while.
        if newest >= started_ms + 6000 {
            break;
        }
    }
    let (_, stderr) = sender.stop();
    assert_eq!(times.len(), 5);
    for ((metric, _), times) in times {
        let interval = if metric == "fast" { 1000 } else { 2000 };
        assert!(
            times.windows(2).all(|pair| pair[1] - pair[0] == interval),
            "{times:?}"
        );
        let first = times[0] - (started_ms - 10_000);
        // The sender reads the clock a little later than this test.
        assert!((0..interval + 1000).contains(&first), "{first}");
    }
    assert_eq!(stderr.matches("backfill done").count(), 1, "{stderr}");
    assert!(stderr.contains(" 0 of them refused"), "{stderr}");
}

/// Four requests are sent at the same time, with different series. None has a
/// later sample time than one that is not answered yet: a server may drop samples
/// older than the newest it has. Both in a backfill and in real time.
#[test]
fn parallel_requests_have_one_sample_time() {
    for options in [&["--backfill-seconds", "20"][..], &[]] {
        let (listener, url) = listen();
        let sources = r#"{"up": {"series_count": 8000, "sample_interval": 2000}}"#;
        let sender = send_sources(&url, sources, options);
        let mut previous = None;
        for _ in 0..3 {
            // All four come before the first is answered.
            let requests: Vec<_> = (0..4).map(|_| receive(&listener)).collect();
            let series = || requests.iter().flat_map(|(_, request)| &request.timeseries);
            let time = series().next().unwrap().samples[0].timestamp;
            assert!(series().all(|series| series.samples[0].timestamp == time));
            let labels: BTreeSet<_> = series().map(|s| format!("{:?}", s.labels)).collect();
            assert_eq!(labels.len(), 8000);
            if let Some(previous) = previous.replace(time) {
                assert_eq!(time - previous, 2000);
            }
            // With three answered, no request for the next time comes.
            let mut streams: Vec<_> = requests.into_iter().map(|(stream, _)| stream).collect();
            let last = streams.pop().unwrap();
            for stream in streams {
                reply(stream, "204 No Content");
            }
            std::thread::sleep(Duration::from_millis(300));
            let early = listener.accept().map(|_| ());
            assert_eq!(early.unwrap_err().kind(), ErrorKind::WouldBlock);
            reply(last, "204 No Content");
        }
        sender.stop();
    }
}

/// A status that will not change ends the sender, also while the other parallel
/// requests are refused only for the moment: nothing is sent again.
#[test]
fn a_permanent_error_ends_all_parallel_requests() {
    for options in [&["--backfill-seconds", "20"][..], &[]] {
        let (listener, url) = listen();
        let sources = r#"{"up": {"series_count": 8000, "sample_interval": 3000}}"#;
        let sender = send_sources(&url, sources, options);
        let requests: Vec<_> = (0..4).map(|_| receive(&listener)).collect();
        for (number, (stream, _)) in requests.into_iter().enumerate() {
            let busy = "503 Service Unavailable";
            reply(
                stream,
                if number == 0 {
                    "401 Unauthorized"
                } else {
                    busy
                },
            );
        }
        std::thread::sleep(Duration::from_millis(500));
        let again = listener.accept().map(|_| ());
        assert_eq!(again.unwrap_err().kind(), ErrorKind::WouldBlock);
        let (code, stderr) = sender.end();
        assert_eq!(code, Some(1), "{stderr}");
        assert!(stderr.contains("answered 401"), "{stderr}");
    }
}

/// A server that refuses everything gets a pause: in real time after all eight
/// requests, a tenth of the interval; in a backfill after the four parallel ones,
/// 100 ms.
#[test]
fn a_server_that_refuses_everything_gets_a_pause() {
    for (options, requests, pause_ms) in [
        (&[][..], 8, 500),
        (&["--backfill-seconds", "20"][..], 4, 100),
    ] {
        let (listener, url) = listen();
        let sources = r#"{"up": {"series_count": 16000, "sample_interval": 5000}}"#;
        let sender = send_sources(&url, sources, options);
        for _ in 0..3 {
            for _ in 0..requests {
                answer(&listener, "503 Service Unavailable");
            }
            let refused = Instant::now();
            let (stream, _) = receive(&listener);
            let paused = refused.elapsed();
            assert!(paused >= Duration::from_millis(pause_ms - 20), "{paused:?}");
            reply(stream, "503 Service Unavailable");
            for _ in 1..requests {
                answer(&listener, "503 Service Unavailable");
            }
        }
        sender.stop();
    }
}

/// Two senders send the same values for the same times, whenever they start and
/// however far back they begin.
#[test]
fn backfills_of_two_senders_agree() {
    let sources = r#"{"c": {"metric_type": "counter", "series_count": 3},
        "g": {"series_count": 3}}"#;
    let mut samples = Vec::new();
    for seconds in ["10", "15"] {
        let (listener, url) = listen();
        let sender = send_sources(&url, sources, &["--backfill-seconds", seconds]);
        let mut of_sender = BTreeMap::new();
        // Two metrics at 12 times or more.
        for _ in 0..24 {
            for series in answer(&listener, "204 No Content").timeseries {
                let sample = &series.samples[0];
                let key = (sample.timestamp, format!("{:?}", series.labels));
                assert_eq!(of_sender.insert(key, sample.value.to_bits()), None);
            }
        }
        sender.stop();
        samples.push(of_sender);
    }
    let shared = samples[0]
        .iter()
        .filter(|(key, _)| samples[1].contains_key(key));
    let shared: Vec<_> = shared.collect();
    assert!(shared.len() >= 6 * 5, "{}", shared.len());
    for (key, value) in shared {
        assert_eq!(samples[1][key], *value, "{key:?}");
    }
}

/// The file that says that the backfill is done is there only then, also when an
/// earlier run left one. Without a backfill it is there at once. A path that
/// cannot be written fails before anything is sent.
#[test]
fn a_file_tells_that_the_backfill_is_done() {
    let file = std::env::temp_dir().join(format!("backfill-done-{}", std::process::id()));
    std::fs::write(&file, "").unwrap();
    let sources = r#"{"up": {"series_count": 3}}"#;
    let (listener, url) = listen();
    let done_file = ["--backfill-done-file", file.to_str().unwrap()];
    let options = ["--backfill-seconds", "5"];
    let sender = send_sources(&url, sources, &[options, done_file].concat());
    for _ in 0..5 {
        let (stream, _) = receive(&listener);
        assert!(!file.exists());
        reply(stream, "204 No Content");
    }
    // In real time.
    answer(&listener, "204 No Content");
    answer(&listener, "204 No Content");
    assert!(file.exists());
    sender.stop();

    std::fs::remove_file(&file).unwrap();
    let sender = send_sources(&url, sources, &done_file);
    answer(&listener, "204 No Content");
    assert!(file.exists());
    sender.stop();
    std::fs::remove_file(&file).unwrap();

    let unwritable = ["--backfill-done-file", "/no/such/directory/done"];
    let (code, stderr) = send_sources(&url, sources, &unwritable).end();
    assert_eq!(code, Some(1), "{stderr}");
    assert!(stderr.contains("/no/such/directory/done"), "{stderr}");
}

/// Past samples that the server will never take, as when it has newer ones, are
/// counted and reported, and the sender goes on. In real time they end it.
#[test]
fn a_backfill_reports_refused_samples_and_goes_on() {
    let (listener, url) = listen();
    let sender = send_sources(
        &url,
        r#"{"up": {"series_count": 3}}"#,
        &["--backfill-seconds", "5"],
    );
    for _ in 0..2 {
        answer(&listener, "400 Bad Request");
    }
    for _ in 0..5 {
        answer(&listener, "204 No Content");
    }
    answer(&listener, "400 Bad Request");
    let (code, stderr) = sender.end();
    assert_eq!(code, Some(1), "{stderr}");
    assert_eq!(
        stderr.matches("samples are left out").count(),
        1,
        "{stderr}"
    );
    assert!(stderr.contains(" 6 of them refused"), "{stderr}");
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
