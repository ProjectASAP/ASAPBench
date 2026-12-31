//! `send-workload-data`, run as a process against a small HTTP server.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::process::{Command, Stdio};

use aqpbm_datagen::remote_write::WriteRequest;
use prost::Message;

/// Reads the requests that arrive at `listener`, one connection each, and
/// answers them with `statuses`; the body of each.
fn answer(listener: TcpListener, statuses: &[&str]) -> Vec<Vec<u8>> {
    let mut bodies = Vec::new();
    for status in statuses {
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
        bodies.push(body);
        let head = format!("HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: 0\r\n\r\n");
        stream.get_mut().write_all(head.as_bytes()).unwrap();
    }
    bodies
}

/// A sender whose server is not ready says so and sends the samples again:
/// they are at a multiple of the sample interval. SIGTERM ends it with code 0.
#[test]
fn it_waits_for_the_server_and_stops_on_sigterm() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let workload = std::env::temp_dir().join(format!("workload-{}.json", std::process::id()));
    std::fs::write(
        &workload,
        r#"{"query_workload": {"language": "promql"}, "data_workload": {"sources":
            {"up": {"series_count": 3, "sample_interval": 3000}}}}"#,
    )
    .unwrap();
    let sender = Command::new(env!("CARGO_BIN_EXE_send-workload-data"))
        .args(["--workload", workload.to_str().unwrap(), "--url", &url])
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let bodies = answer(
        listener.try_clone().unwrap(),
        &["503 Service Unavailable", "204 No Content"],
    );
    assert_eq!(bodies[0], bodies[1]);
    let bytes = snap::raw::Decoder::new()
        .decompress_vec(&bodies[1])
        .unwrap();
    let request = WriteRequest::decode(bytes.as_slice()).unwrap();
    assert_eq!(request.timeseries.len(), 3);
    for series in &request.timeseries {
        assert_eq!(series.samples[0].timestamp % 3000, 0);
    }
    // The next request comes only after the answer was read.
    answer(listener, &["204 No Content"]);

    // SAFETY: the process is this test's child, not yet waited for.
    unsafe { libc::kill(sender.id() as i32, libc::SIGTERM) };
    let output = sender.wait_with_output().unwrap();
    std::fs::remove_file(&workload).unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    assert!(stderr.contains("not ready yet"), "{stderr}");
    assert!(stderr.contains("accepts data again"), "{stderr}");
}
