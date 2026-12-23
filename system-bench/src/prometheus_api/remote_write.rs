use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use aqpbm_core::harness::data::{Sample as HarnessSample, SeriesLabels};
use aqpbm_core::harness::engine::{EngineError, SampleWriter, TransferredBytes};
use aqpbm_core::settings::{milliseconds, settings};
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

pub fn encode(request: &WriteRequest) -> Vec<u8> {
    snap::raw::Encoder::new()
        .compress_vec(&request.encode_to_vec())
        .expect("snappy compresses any buffer")
}

pub enum Sent {
    Accepted,
    Busy,
}

pub fn write_url(base: &str) -> String {
    format!("{base}/api/v1/write")
}

pub fn send(agent: &ureq::Agent, base: &str, body: &[u8]) -> Result<(Sent, u64)> {
    send_counted(agent, &write_url(base), body)
}

pub fn send_to(agent: &ureq::Agent, url: &str, body: &[u8]) -> Result<Sent> {
    send_counted(agent, url, body).map(|(sent, _)| sent)
}

fn body_bytes(response: ureq::Response) -> u64 {
    std::io::copy(&mut response.into_reader(), &mut std::io::sink()).unwrap_or(0)
}

pub fn send_counted(agent: &ureq::Agent, url: &str, body: &[u8]) -> Result<(Sent, u64)> {
    let response = agent
        .post(url)
        .set("Content-Encoding", "snappy")
        .set("Content-Type", "application/x-protobuf")
        .set("X-Prometheus-Remote-Write-Version", "0.1.0")
        .send_bytes(body);
    match response {
        Ok(response) => Ok((Sent::Accepted, body_bytes(response))),
        Err(ureq::Error::Status(429 | 503, response)) => Ok((Sent::Busy, body_bytes(response))),
        Err(ureq::Error::Status(code, response)) => {
            let text = response.into_string().unwrap_or_default();
            bail!("{url} answered {code}: {text}");
        }
        Err(error) => Err(error).with_context(|| format!("writing to {url}")),
    }
}

pub fn busy_retry_limit() -> Duration {
    Duration::from_secs(settings().busy_retry_limit_seconds)
}

pub fn send_until_accepted(
    agent: &ureq::Agent,
    base: &str,
    body: &[u8],
    stop: &AtomicBool,
    busy_limit: Duration,
) -> Result<TransferredBytes> {
    let started = Instant::now();
    let mut transferred = TransferredBytes::default();
    loop {
        if stop.load(Ordering::SeqCst) {
            bail!("stopped: a write over another connection failed");
        }
        let (sent, received_bytes) = send(agent, base, body)?;
        transferred.add(TransferredBytes {
            sent_bytes: body.len() as u64,
            received_bytes,
        });
        if let Sent::Accepted = sent {
            return Ok(transferred);
        }
        if started.elapsed() >= busy_limit {
            bail!(
                "{} answered busy (429 or 503) to every retry for {} s",
                write_url(base),
                busy_limit.as_secs_f64()
            );
        }
        std::thread::sleep(milliseconds(settings().busy_retry_interval_ms));
    }
}

pub fn request_of(samples: &[HarnessSample]) -> WriteRequest {
    let mut per_series: BTreeMap<&SeriesLabels, Vec<Sample>> = BTreeMap::new();
    for sample in samples {
        per_series.entry(&sample.labels).or_default().push(Sample {
            value: sample.value,
            timestamp: sample.ts_ms,
        });
    }
    WriteRequest {
        timeseries: per_series
            .into_iter()
            .map(|(labels, samples)| TimeSeries {
                labels: labels
                    .iter()
                    .map(|(name, value)| Label {
                        name: name.clone(),
                        value: value.clone(),
                    })
                    .collect(),
                samples,
            })
            .collect(),
    }
}

const FIRST_PRUNE_AT: usize = 1024;

#[derive(Default)]
pub struct PointerHasher(u64);

impl std::hash::Hasher for PointerHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.0 = (self.0.rotate_left(8) ^ *byte as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        }
    }

    fn write_usize(&mut self, value: usize) {
        self.0 = (value as u64)
            .wrapping_mul(0x9e37_79b9_7f4a_7c15)
            .rotate_left(32);
    }
}

pub type PointerMap<V> = HashMap<usize, V, std::hash::BuildHasherDefault<PointerHasher>>;

pub struct RemoteWriteEncoder {
    labels_of_series: PointerMap<(Arc<SeriesLabels>, Vec<Label>)>,
    snappy: snap::raw::Encoder,
    buffer: Vec<u8>,
    prune_at: usize,
}

impl Default for RemoteWriteEncoder {
    fn default() -> Self {
        RemoteWriteEncoder {
            labels_of_series: PointerMap::default(),
            snappy: snap::raw::Encoder::new(),
            buffer: Vec::new(),
            prune_at: FIRST_PRUNE_AT,
        }
    }
}

impl RemoteWriteEncoder {
    pub fn encode<S: std::borrow::Borrow<HarnessSample>>(&mut self, samples: &[S]) -> Vec<u8> {
        let mut request = WriteRequest::default();
        let mut keys: Vec<usize> = Vec::new();
        let mut position_of_series: PointerMap<usize> = PointerMap::default();
        for sample in samples {
            let sample = sample.borrow();
            let key = Arc::as_ptr(&sample.labels) as usize;
            let position = *position_of_series.entry(key).or_insert_with(|| {
                let (_, labels) = self.labels_of_series.entry(key).or_insert_with(|| {
                    let labels = sample
                        .labels
                        .iter()
                        .map(|(name, value)| Label {
                            name: name.clone(),
                            value: value.clone(),
                        })
                        .collect();
                    (Arc::clone(&sample.labels), labels)
                });
                request.timeseries.push(TimeSeries {
                    labels: std::mem::take(labels),
                    samples: Vec::new(),
                });
                keys.push(key);
                request.timeseries.len() - 1
            });
            request.timeseries[position].samples.push(Sample {
                value: sample.value,
                timestamp: sample.ts_ms,
            });
        }
        self.buffer.clear();
        request
            .encode(&mut self.buffer)
            .expect("a Vec grows to fit any message");
        for (series, key) in request.timeseries.into_iter().zip(keys) {
            if let Some((_, labels)) = self.labels_of_series.get_mut(&key) {
                *labels = series.labels;
            }
        }
        if self.labels_of_series.len() >= self.prune_at {
            self.labels_of_series
                .retain(|_, (series, _)| Arc::strong_count(series) > 1);
            self.prune_at = FIRST_PRUNE_AT.max(2 * self.labels_of_series.len());
        }
        self.snappy
            .compress_vec(&self.buffer)
            .expect("snappy compresses any buffer")
    }
}

pub struct RemoteWriteSampleWriter {
    agent: ureq::Agent,
    url: String,
    encoder: RemoteWriteEncoder,
}

impl RemoteWriteSampleWriter {
    pub fn new(agent: ureq::Agent, base: &str) -> RemoteWriteSampleWriter {
        RemoteWriteSampleWriter {
            agent,
            url: write_url(base),
            encoder: RemoteWriteEncoder::default(),
        }
    }
}

impl SampleWriter for RemoteWriteSampleWriter {
    fn write(&mut self, samples: &[HarnessSample]) -> Result<(), EngineError> {
        let body = self.encoder.encode(samples);
        match send_to(&self.agent, &self.url, &body) {
            Ok(Sent::Accepted) => Ok(()),
            Ok(Sent::Busy) => Err(EngineError(format!(
                "{} answered busy, so it refused a write of the load",
                self.url
            ))),
            Err(error) => Err(EngineError(format!("{error:#}"))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type Point = (Vec<(String, String)>, i64, u64);

    fn decoded(body: &[u8]) -> Vec<Point> {
        let bytes = snap::raw::Decoder::new().decompress_vec(body).unwrap();
        let request = WriteRequest::decode(bytes.as_slice()).unwrap();
        let mut points: Vec<_> = request
            .timeseries
            .iter()
            .flat_map(|series| {
                let labels: Vec<_> = series
                    .labels
                    .iter()
                    .map(|l| (l.name.clone(), l.value.clone()))
                    .collect();
                series
                    .samples
                    .iter()
                    .map(move |s| (labels.clone(), s.timestamp, s.value.to_bits()))
            })
            .collect();
        points.sort();
        points
    }

    fn series(name: &str) -> Arc<SeriesLabels> {
        Arc::new(SeriesLabels::from([
            ("__name__".to_string(), name.to_string()),
            ("job".to_string(), "j".to_string()),
        ]))
    }

    fn sample(labels: &Arc<SeriesLabels>, ts_ms: i64, value: f64) -> HarnessSample {
        HarnessSample {
            labels: Arc::clone(labels),
            ts_ms,
            value,
        }
    }

    #[test]
    fn the_cached_encoder_writes_the_same_points_as_a_fresh_request() {
        let (a, b) = (series("a"), series("b"));
        let first = vec![sample(&a, 1, 1.0), sample(&b, 1, 2.0), sample(&a, 2, 3.0)];
        let second = vec![sample(&b, 3, 4.0), sample(&a, 3, f64::NAN)];
        let mut encoder = RemoteWriteEncoder::default();
        for batch in [&first, &second, &first] {
            assert_eq!(
                decoded(&encoder.encode(batch)),
                decoded(&encode(&request_of(batch)))
            );
        }
    }

    #[test]
    fn the_cache_forgets_series_no_one_else_holds() {
        let mut encoder = RemoteWriteEncoder::default();
        let kept = series("kept");
        for round in 0..(4 * FIRST_PRUNE_AT) as i64 {
            let gone = series(&format!("gone{round}"));
            encoder.encode(&[sample(&kept, round, 1.0), sample(&gone, round, 1.0)]);
        }
        assert!(encoder.labels_of_series.len() < 2 * FIRST_PRUNE_AT);
        assert!(encoder
            .labels_of_series
            .contains_key(&(Arc::as_ptr(&kept) as usize)));
    }
}
