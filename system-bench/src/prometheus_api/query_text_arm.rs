use std::borrow::Cow;
use std::collections::BTreeMap;
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use aqpbm_core::harness::data::SampleChunk;
use aqpbm_core::harness::engine::{
    Answers, EngineError, QueryLanguage, SeriesLabels, StepReport, TransferredBytes, WorkloadSpec,
};

use super::query::ask_with_parameters;
use super::remote_write::{send_until_accepted, PointerMap, RemoteWriteEncoder, BUSY_RETRY_LIMIT};

pub const BATCH_SAMPLES: usize = 10_000;

pub const REPLAY_REQUEST_SPAN_MS: i64 = 1000;

#[derive(Debug, Clone)]
pub struct Replay {
    speed: f64,
    data_start_ms: i64,
    started: Option<Instant>,
}

impl Replay {
    pub fn new(speed: f64, data_start_ms: i64) -> Replay {
        Replay {
            speed,
            data_start_ms,
            started: None,
        }
    }

    pub fn wait_until(&mut self, data_ms: i64) {
        let started = *self.started.get_or_insert_with(Instant::now);
        let due = Duration::from_secs_f64(
            (data_ms - self.data_start_ms).max(0) as f64 / 1e3 / self.speed,
        );
        let elapsed = started.elapsed();
        if due > elapsed {
            std::thread::sleep(due - elapsed);
        }
    }
}

pub const SLOWEST_SPEED: f64 = 0.001;

pub fn check_speed(speed: Option<f64>) -> anyhow::Result<()> {
    match speed {
        Some(speed) if !(speed.is_finite() && speed > 0.0) => {
            anyhow::bail!("--speed must be a positive number, not {speed}")
        }
        Some(speed) if speed < SLOWEST_SPEED => {
            anyhow::bail!(
                "--speed must be at least {SLOWEST_SPEED} (a thousandth of the data's own rate), not {speed}"
            )
        }
        _ => Ok(()),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueryToAsk {
    pub id: String,
    pub text: String,
    pub keeps_metric_name: bool,
    pub asked_from_ms: Option<i64>,
}

pub fn queries_to_ask(
    workload: &WorkloadSpec,
    languages: &[QueryLanguage],
) -> Result<Vec<QueryToAsk>, EngineError> {
    workload
        .queries
        .iter()
        .map(|query| {
            languages
                .iter()
                .find_map(|language| query.texts.iter().find(|text| &text.language == language))
                .map(|text| QueryToAsk {
                    id: query.id.clone(),
                    text: text.text.clone(),
                    keeps_metric_name: is_bare_selector(&text.text),
                    asked_from_ms: workload.asked_from_ms(query),
                })
                .ok_or_else(|| {
                    EngineError(format!("query {} has no text in {:?}", query.id, languages))
                })
        })
        .collect()
}

pub fn is_bare_selector(text: &str) -> bool {
    let text = text.trim();
    let (name, matchers) = match text.find('{') {
        Some(open) => (&text[..open], Some(&text[open..])),
        None => (text, None),
    };
    let name = name.trim();
    let name_ok = name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == ':')
        && !name.starts_with(|c: char| c.is_ascii_digit());
    let matchers_ok = matchers.is_none_or(|m| m.ends_with('}') && m.matches('}').count() == 1);
    name_ok && matchers_ok && (!name.is_empty() || matchers.is_some())
}

pub fn request_senders(matches: &clap::ArgMatches) -> usize {
    matches
        .try_get_one::<usize>("senders")
        .ok()
        .flatten()
        .copied()
        .unwrap_or(1)
}

pub struct ConnectionWriters {
    encoders: Vec<RemoteWriteEncoder>,
    connection_of_series: PointerMap<(Arc<SeriesLabels>, usize)>,
    prune_at: usize,
}

const FIRST_CONNECTION_PRUNE_AT: usize = 1024;

impl ConnectionWriters {
    pub fn new(connections: usize) -> ConnectionWriters {
        ConnectionWriters {
            encoders: (0..connections.max(1))
                .map(|_| RemoteWriteEncoder::default())
                .collect(),
            connection_of_series: PointerMap::default(),
            prune_at: FIRST_CONNECTION_PRUNE_AT,
        }
    }

    fn connection_of(&mut self, labels: &Arc<SeriesLabels>) -> usize {
        let connections = self.encoders.len();
        let key = Arc::as_ptr(labels) as usize;
        match self.connection_of_series.get(&key) {
            Some((held, connection)) if Arc::ptr_eq(held, labels) => *connection,
            _ => {
                let connection = connection_of(labels, connections);
                self.connection_of_series
                    .insert(key, (Arc::clone(labels), connection));
                connection
            }
        }
    }

    fn forget_series_no_one_else_holds(&mut self) {
        if self.connection_of_series.len() >= self.prune_at {
            self.connection_of_series
                .retain(|_, (series, _)| Arc::strong_count(series) > 1);
            self.prune_at = FIRST_CONNECTION_PRUNE_AT.max(2 * self.connection_of_series.len());
        }
    }
}

pub fn connection_writers(connections: usize) -> ConnectionWriters {
    ConnectionWriters::new(connections)
}

fn connection_of(labels: &SeriesLabels, connections: usize) -> usize {
    let mut hasher = std::hash::DefaultHasher::new();
    labels.hash(&mut hasher);
    (hasher.finish() % connections as u64) as usize
}

pub fn write_samples(
    agent: &ureq::Agent,
    base: &str,
    writers: &mut ConnectionWriters,
    samples: &[&aqpbm_core::harness::data::Sample],
) -> Result<TransferredBytes, EngineError> {
    let connections = writers.encoders.len();
    let mut parts: Vec<Vec<&aqpbm_core::harness::data::Sample>> = vec![Vec::new(); connections];
    if connections == 1 {
        parts[0].extend_from_slice(samples);
    } else {
        for sample in samples {
            parts[writers.connection_of(&sample.labels)].push(*sample);
        }
        writers.forget_series_no_one_else_holds();
    }
    let stop = AtomicBool::new(false);
    let first_error: Mutex<Option<EngineError>> = Mutex::new(None);
    let transferred: Mutex<TransferredBytes> = Mutex::new(TransferredBytes::default());
    std::thread::scope(|scope| {
        for (encoder, part) in writers.encoders.iter_mut().zip(&parts) {
            if part.is_empty() {
                continue;
            }
            let (stop, first_error, transferred) = (&stop, &first_error, &transferred);
            scope.spawn(move || {
                for batch in part.chunks(BATCH_SAMPLES) {
                    if stop.load(Ordering::SeqCst) {
                        return;
                    }
                    match send_until_accepted(
                        agent,
                        base,
                        &encoder.encode(batch),
                        stop,
                        BUSY_RETRY_LIMIT,
                    ) {
                        Ok(bytes) => transferred.lock().expect("transferred lock").add(bytes),
                        Err(error) => {
                            if !stop.swap(true, Ordering::SeqCst) {
                                *first_error.lock().expect("first error lock") =
                                    Some(EngineError(format!("{error:#}")));
                            }
                            return;
                        }
                    }
                }
            });
        }
    });
    match first_error.into_inner().expect("first error lock") {
        Some(error) => Err(error),
        None => Ok(transferred.into_inner().expect("transferred lock")),
    }
}

pub fn samples_in_time_order(
    samples: &[aqpbm_core::harness::data::Sample],
) -> Cow<'_, [aqpbm_core::harness::data::Sample]> {
    if samples.is_sorted_by_key(|sample| sample.ts_ms) {
        Cow::Borrowed(samples)
    } else {
        let mut samples = samples.to_vec();
        samples.sort_by_key(|sample| sample.ts_ms);
        Cow::Owned(samples)
    }
}

pub fn replay_batches(
    samples: &[aqpbm_core::harness::data::Sample],
) -> impl Iterator<Item = &[aqpbm_core::harness::data::Sample]> {
    let mut rest = samples;
    std::iter::from_fn(move || {
        let first = rest.first()?;
        let count = rest
            .iter()
            .take(BATCH_SAMPLES)
            .take_while(|sample| sample.ts_ms - first.ts_ms < REPLAY_REQUEST_SPAN_MS)
            .count();
        let (batch, after) = rest.split_at(count);
        rest = after;
        Some(batch)
    })
}

pub fn write_chunk(
    agent: &ureq::Agent,
    base: &str,
    writers: &mut ConnectionWriters,
    chunk: &SampleChunk,
    replay: Option<&mut Replay>,
) -> Result<TransferredBytes, EngineError> {
    let samples = samples_in_time_order(&chunk.samples);
    let Some(replay) = replay else {
        let samples: Vec<&aqpbm_core::harness::data::Sample> = samples.iter().collect();
        return write_samples(agent, base, writers, &samples);
    };
    let encoder = &mut writers.encoders[0];
    let never_stopped = AtomicBool::new(false);
    let mut transferred = TransferredBytes::default();
    let mut send = |batch: &[aqpbm_core::harness::data::Sample]| {
        send_until_accepted(
            agent,
            base,
            &encoder.encode(batch),
            &never_stopped,
            BUSY_RETRY_LIMIT,
        )
        .map(|bytes| transferred.add(bytes))
        .map_err(|error| EngineError(format!("{error:#}")))
    };
    for batch in replay_batches(&samples) {
        replay.wait_until(batch[batch.len() - 1].ts_ms);
        send(batch)?;
    }
    Ok(transferred)
}

pub fn ask_every_query(
    agent: &ureq::Agent,
    base: &str,
    queries: &[QueryToAsk],
    at_ms: i64,
    parameters: &[(&str, &str)],
) -> Result<(Answers, StepReport), EngineError> {
    let mut answers = BTreeMap::new();
    let mut query_wall_ns = BTreeMap::new();
    for query in queries {
        if query.asked_from_ms.is_some_and(|from_ms| at_ms < from_ms) {
            continue;
        }
        let asked = ask_with_parameters(agent, base, &query.text, at_ms, parameters);
        query_wall_ns.insert(query.id.clone(), (asked.seconds * 1e9).round() as u64);
        let samples = asked
            .outcome
            .map_err(|error| EngineError(format!("query {}: {error}", query.id)))?;
        let mut series: BTreeMap<SeriesLabels, f64> = BTreeMap::new();
        for (mut labels, value) in samples {
            if !query.keeps_metric_name {
                labels.remove("__name__");
            }
            if series.insert(labels.clone(), value).is_some() {
                return Err(EngineError(format!(
                    "query {}: two answers for the series {labels:?}",
                    query.id
                )));
            }
        }
        answers.insert(query.id.clone(), series);
    }
    Ok((
        Answers(answers),
        StepReport {
            query_wall_ns,
            ..StepReport::default()
        },
    ))
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    use aqpbm_core::harness::data::{Sample, SeriesLabels};
    use prost::Message;

    use super::*;
    use crate::prometheus_api::remote_write::WriteRequest;

    fn receiver() -> (String, Arc<Mutex<Vec<Vec<u8>>>>) {
        receiver_answering(|_| 204)
    }

    fn receiver_answering(
        status_of_request: fn(usize) -> u16,
    ) -> (String, Arc<Mutex<Vec<Vec<u8>>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let bodies = Arc::new(Mutex::new(Vec::new()));
        let kept = Arc::clone(&bodies);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut header = String::new();
                let mut length = 0;
                while reader.read_line(&mut header).unwrap() > 0 && header.trim() != "" {
                    if let Some(v) = header.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = v.trim().parse().unwrap();
                    }
                    header.clear();
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                let status = {
                    let mut kept = kept.lock().unwrap();
                    kept.push(body);
                    status_of_request(kept.len() - 1)
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} Answer\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
            }
        });
        (url, bodies)
    }

    fn written_points(bodies: &[Vec<u8>]) -> Vec<(String, i64, f64)> {
        bodies
            .iter()
            .flat_map(|body| {
                let bytes = snap::raw::Decoder::new().decompress_vec(body).unwrap();
                WriteRequest::decode(bytes.as_slice()).unwrap().timeseries
            })
            .flat_map(|series| {
                let name = series
                    .labels
                    .iter()
                    .find(|l| l.name == "__name__")
                    .unwrap()
                    .value
                    .clone();
                series
                    .samples
                    .into_iter()
                    .map(move |s| (name.clone(), s.timestamp, s.value))
            })
            .collect()
    }

    #[test]
    fn writes_every_sample_in_time_order_whether_or_not_the_chunk_is_sorted() {
        let labels = |name: &str| {
            Arc::new(SeriesLabels::from([(
                "__name__".to_string(),
                name.to_string(),
            )]))
        };
        let (a, b) = (labels("a"), labels("b"));
        let sample = |labels: &Arc<SeriesLabels>, ts_ms, value| Sample {
            labels: Arc::clone(labels),
            ts_ms,
            value,
        };
        let sorted = vec![sample(&a, 1, 1.0), sample(&b, 2, 2.0), sample(&a, 3, 3.0)];
        let shuffled = vec![sample(&a, 3, 3.0), sample(&a, 1, 1.0), sample(&b, 2, 2.0)];
        let agent = ureq::AgentBuilder::new().build();
        let mut encoders = connection_writers(1);
        for samples in [sorted, shuffled] {
            let (url, bodies) = receiver();
            let chunk = SampleChunk { end_ms: 3, samples };
            let transferred = write_chunk(&agent, &url, &mut encoders, &chunk, None).unwrap();
            let sent: u64 = bodies.lock().unwrap().iter().map(|b| b.len() as u64).sum();
            assert_eq!(transferred.sent_bytes, sent);
            let mut points = written_points(&bodies.lock().unwrap());
            points.sort_by(|x, y| x.0.cmp(&y.0));
            assert_eq!(
                points,
                vec![
                    ("a".to_string(), 1, 1.0),
                    ("a".to_string(), 3, 3.0),
                    ("b".to_string(), 2, 2.0)
                ]
            );
        }
    }

    #[test]
    fn request_senders_come_from_the_senders_option_or_are_one() {
        let command = clap::Command::new("run").arg(
            clap::Arg::new("senders")
                .long("senders")
                .value_parser(clap::value_parser!(usize)),
        );
        let given = command
            .clone()
            .try_get_matches_from(["run", "--senders", "8"])
            .unwrap();
        assert_eq!(request_senders(&given), 8);
        let omitted = command.try_get_matches_from(["run"]).unwrap();
        assert_eq!(request_senders(&omitted), 1);
        let unknown = clap::Command::new("other")
            .try_get_matches_from(["other"])
            .unwrap();
        assert_eq!(request_senders(&unknown), 1);
    }

    #[test]
    fn a_busy_server_is_retried_only_until_the_limit_or_a_stop() {
        let (url, bodies) = receiver_answering(|_| 429);
        let agent = ureq::AgentBuilder::new().build();
        let running = AtomicBool::new(false);
        let started = Instant::now();
        let error = send_until_accepted(&agent, &url, b"x", &running, Duration::from_millis(200))
            .unwrap_err()
            .to_string();
        assert!(error.contains("busy"), "{error}");
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(bodies.lock().unwrap().len() > 1);
        let sent = bodies.lock().unwrap().len();
        let stopped = AtomicBool::new(true);
        let error = send_until_accepted(&agent, &url, b"x", &stopped, BUSY_RETRY_LIMIT)
            .unwrap_err()
            .to_string();
        assert!(error.contains("stopped"), "{error}");
        assert_eq!(bodies.lock().unwrap().len(), sent);
    }

    #[test]
    fn the_first_failing_connection_stops_the_others() {
        let series: Vec<Arc<SeriesLabels>> = (0..20)
            .map(|n| {
                Arc::new(SeriesLabels::from([(
                    "__name__".to_string(),
                    format!("m{n:02}"),
                )]))
            })
            .collect();
        let samples: Vec<Sample> = (0..2_000i64)
            .map(|n| Sample {
                labels: Arc::clone(&series[(n % 20) as usize]),
                ts_ms: n,
                value: n as f64,
            })
            .collect();
        let (url, _) = receiver_answering(|request| if request == 0 { 500 } else { 429 });
        let agent = ureq::AgentBuilder::new().build();
        let mut encoders = connection_writers(4);
        let chunk = SampleChunk {
            end_ms: 2_000,
            samples,
        };
        let started = Instant::now();
        let error = write_chunk(&agent, &url, &mut encoders, &chunk, None).unwrap_err();
        assert!(error.0.contains("answered 500"), "{error:?}");
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn several_connections_write_every_sample_once_and_each_series_in_time_order() {
        let series: Vec<Arc<SeriesLabels>> = (0..20)
            .map(|n| {
                Arc::new(SeriesLabels::from([(
                    "__name__".to_string(),
                    format!("m{n:02}"),
                )]))
            })
            .collect();
        let samples: Vec<Sample> = (0..25_000i64)
            .map(|n| Sample {
                labels: Arc::clone(&series[(n % 20) as usize]),
                ts_ms: n,
                value: n as f64,
            })
            .collect();
        let (url, bodies) = receiver();
        let agent = ureq::AgentBuilder::new().build();
        let mut encoders = connection_writers(4);
        let chunk = SampleChunk {
            end_ms: 25_000,
            samples,
        };
        let transferred = write_chunk(&agent, &url, &mut encoders, &chunk, None).unwrap();
        let bodies = bodies.lock().unwrap();
        assert_eq!(
            transferred,
            TransferredBytes {
                sent_bytes: bodies.iter().map(|body| body.len() as u64).sum(),
                received_bytes: 0
            }
        );
        assert!(bodies.len() >= 4, "{}", bodies.len());
        let mut times_of_series: BTreeMap<String, Vec<i64>> = BTreeMap::new();
        for body in bodies.iter() {
            for (name, ts, _) in written_points(std::slice::from_ref(body)) {
                times_of_series.entry(name).or_default().push(ts);
            }
        }
        assert_eq!(times_of_series.len(), 20);
        assert_eq!(
            times_of_series.values().map(Vec::len).sum::<usize>(),
            25_000
        );
        assert!(times_of_series
            .values()
            .all(|times| times.windows(2).all(|pair| pair[0] < pair[1])));
        let connections: std::collections::BTreeSet<usize> = series
            .iter()
            .map(|labels| connection_of(labels, 4))
            .collect();
        assert!(connections.len() > 1);
        for labels in &series {
            assert_eq!(
                connection_of(labels, 4),
                connection_of(&(**labels).clone(), 4)
            );
        }
    }
}
