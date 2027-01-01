//! Prometheus Remote Write v1, the sending side: the request, its encoding, and
//! one POST. Used by `send-workload-data` and by system-bench's engines.

use anyhow::{bail, Context, Result};
use prost::Message;

#[derive(Clone, PartialEq, Message)]
pub struct WriteRequest {
    #[prost(message, repeated, tag = "1")]
    pub timeseries: Vec<TimeSeries>,
}

#[derive(Clone, PartialEq, Message)]
pub struct TimeSeries {
    #[prost(message, repeated, tag = "1")]
    pub labels: Vec<Label>,
    #[prost(message, repeated, tag = "2")]
    pub samples: Vec<Sample>,
}

#[derive(Clone, PartialEq, Message)]
pub struct Label {
    #[prost(string, tag = "1")]
    pub name: String,
    #[prost(string, tag = "2")]
    pub value: String,
}

#[derive(Clone, PartialEq, Message)]
pub struct Sample {
    #[prost(double, tag = "1")]
    pub value: f64,
    #[prost(int64, tag = "2")]
    pub timestamp: i64,
}

/// `request` as the body of a Remote Write request.
pub fn encode(request: &WriteRequest) -> Vec<u8> {
    snap::raw::Encoder::new()
        .compress_vec(&request.encode_to_vec())
        .expect("snappy compresses any buffer")
}

/// What a server did with a request.
pub enum Sent {
    Accepted,
    /// It answered 429 or 503: the same request may be sent again.
    Busy,
}

/// The Remote Write URL of the server at `base`.
pub fn write_url(base: &str) -> String {
    format!("{base}/api/v1/write")
}

/// [`send_counted`] to the server at `base`.
pub fn send(agent: &ureq::Agent, base: &str, body: &[u8]) -> Result<(Sent, u64)> {
    send_counted(agent, &write_url(base), body)
}

/// [`send_counted`] without the count.
pub fn send_to(agent: &ureq::Agent, url: &str, body: &[u8]) -> Result<Sent> {
    send_counted(agent, url, body).map(|(sent, _)| sent)
}

/// A Remote Write request to `url`, whose body ([`encode`]) `send_bytes` takes.
pub fn post(agent: &ureq::Agent, url: &str) -> ureq::Request {
    agent
        .post(url)
        .set("Content-Encoding", "snappy")
        .set("Content-Type", "application/x-protobuf")
        .set("X-Prometheus-Remote-Write-Version", "0.1.0")
}

fn body_bytes(response: ureq::Response) -> u64 {
    std::io::copy(&mut response.into_reader(), &mut std::io::sink()).unwrap_or(0)
}

/// Posts `body` ([`encode`]) to `url`: what the server did, and the bytes it
/// answered with. `Err` for any other status, and when no answer came; then the
/// error holds a [`ureq::Error::Transport`].
pub fn send_counted(agent: &ureq::Agent, url: &str, body: &[u8]) -> Result<(Sent, u64)> {
    match post(agent, url).send_bytes(body) {
        Ok(response) => Ok((Sent::Accepted, body_bytes(response))),
        Err(ureq::Error::Status(429 | 503, response)) => Ok((Sent::Busy, body_bytes(response))),
        Err(ureq::Error::Status(code, response)) => {
            let text = response.into_string().unwrap_or_default();
            bail!("{url} answered {code}: {text}");
        }
        Err(error) => Err(error).with_context(|| format!("writing to {url}")),
    }
}
