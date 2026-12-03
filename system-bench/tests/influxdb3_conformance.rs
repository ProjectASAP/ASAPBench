//! Conformance of the InfluxDB 3 adapter against a real server (`#[ignore]`:
//! set `AQPBM_INFLUXDB3_URL` to the server's HTTP interface and, to read its
//! CPU and memory, `AQPBM_SERVER_CGROUP_DIRECTORY` (and
//! `AQPBM_SERVER_SSH_HOST` for a server on another host), e.g. a server
//! started with `scripts/extbench-up-influxdb3.sh`). Each case installs
//! arms of the three variants, feeds hand-made or generated samples and
//! compares the answers with hand-computed ones or with a reference
//! evaluator written here from PromQL's definitions, to 1e-9 relative.
//! InfluxDB 3 Core holds 5 databases, so each case drops an arm before it
//! installs the next: run with `--test-threads 1`.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use aqpbm_core::harness::cgroup::CgroupSource;
use aqpbm_core::harness::data::Sample;
use aqpbm_core::harness::engine::{
    Answers, ArmSpec, CpuAccounting, EngineDescription, EngineError, EngineUnderTest, InstalledArm,
    QueryLanguage, QueryText, SampleChunk, SeriesLabels, WorkloadQuery, WorkloadSpec,
};
use serde_json::json;
use system_bench::engines_external::influxdb3_server::{InfluxDb3Engine, InfluxDb3Server};

const MODES: [&str; 3] = ["native", "downsampled", "approximate"];

fn server() -> InfluxDb3Server {
    InfluxDb3Server {
        url: std::env::var("AQPBM_INFLUXDB3_URL").expect("AQPBM_INFLUXDB3_URL"),
        cgroup: std::env::var("AQPBM_SERVER_CGROUP_DIRECTORY")
            .ok()
            .map(|directory| match std::env::var("AQPBM_SERVER_SSH_HOST") {
                Ok(host) => CgroupSource::Remote {
                    ssh_program: "ssh".into(),
                    host,
                    cgroup_directory: directory.into(),
                },
                Err(_) => CgroupSource::Local(directory.into()),
            }),
        request_timeout: Duration::from_secs(120),
    }
}

fn engine() -> InfluxDb3Engine {
    InfluxDb3Engine::new(server()).expect("the server answers")
}

/// Queries `texts` (ids `q1`, `q2`, …) with window `window_ms`, evaluated
/// every `interval_ms`, data supplied by the test from 0 ms.
fn workload(texts: &[&str], window_ms: u64, interval_ms: u64) -> WorkloadSpec {
    WorkloadSpec::periodic(
        "conformance".into(),
        texts
            .iter()
            .enumerate()
            .map(|(i, text)| WorkloadQuery {
                id: format!("q{}", i + 1),
                texts: vec![QueryText {
                    language: QueryLanguage::PromQl,
                    text: text.to_string(),
                    dialect: None,
                }],
                window_ms,
                evaluation_interval_ms: interval_ms,
                truth: None,
                threshold: None,
                unit: None,
                accuracy_metric: None,
            })
            .collect(),
        vec![],
    )
}

fn arm(mode: &str) -> ArmSpec {
    ArmSpec {
        name: format!("influxdb3.{mode}"),
        raw_data_retained: true,
        engine_options: json!({}),
    }
}

fn install(engine: &InfluxDb3Engine, mode: &str, spec: &WorkloadSpec) -> Box<dyn InstalledArm> {
    engine
        .install(spec, &arm(mode))
        .unwrap_or_else(|e| panic!("{mode}: {e}"))
}

fn series(pairs: &[(&str, &str)]) -> Arc<SeriesLabels> {
    Arc::new(
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
    )
}

/// `samples` cut into chunks ending at every multiple of `chunk_ms` from
/// `chunk_ms` to `end_ms` (empty ones included), time-major.
fn chunks(mut samples: Vec<Sample>, chunk_ms: i64, end_ms: i64) -> Vec<SampleChunk> {
    samples.sort_by_key(|s| s.ts_ms);
    (1..=end_ms / chunk_ms)
        .map(|k| SampleChunk {
            end_ms: k * chunk_ms,
            samples: samples
                .iter()
                .filter(|s| s.ts_ms > (k - 1) * chunk_ms && s.ts_ms <= k * chunk_ms)
                .cloned()
                .collect(),
        })
        .collect()
}

/// The answers of query `q<index>` as (labels joined by `,`, value).
fn rows(answers: &Answers, index: usize) -> BTreeMap<String, f64> {
    answers
        .0
        .get(&format!("q{index}"))
        .into_iter()
        .flatten()
        .map(|(labels, value)| (key(labels), *value))
        .collect()
}

fn key(labels: &SeriesLabels) -> String {
    labels
        .iter()
        .filter(|(name, _)| name.as_str() != "__name__")
        .map(|(name, value)| format!("{name}={value}"))
        .collect::<Vec<_>>()
        .join(",")
}

fn assert_rows(what: &str, got: &BTreeMap<String, f64>, expected: &[(&str, f64)]) {
    assert_rows_within(what, got, expected, 0.0);
}

/// [`assert_rows`] with an absolute tolerance added to the relative one.
fn assert_rows_within(
    what: &str,
    got: &BTreeMap<String, f64>,
    expected: &[(&str, f64)],
    absolute: f64,
) {
    assert_eq!(got.len(), expected.len(), "{what}: {got:?} vs {expected:?}");
    for (key, want) in expected {
        let value = got
            .get(*key)
            .unwrap_or_else(|| panic!("{what}: no {key} in {got:?}"));
        assert!(
            (value - want).abs() <= 1e-9 * want.abs().max(1.0) + absolute,
            "{what} {key}: {value} vs {want}"
        );
    }
}

/// Runs `texts` in `mode` over `samples` (10 s chunks up to `end_ms`) and
/// evaluates at `at_ms`.
fn answers_at(
    engine: &InfluxDb3Engine,
    mode: &str,
    spec: &WorkloadSpec,
    samples: &[Sample],
    end_ms: i64,
    at_ms: i64,
) -> Answers {
    let mut installed = install(engine, mode, spec);
    for chunk in chunks(samples.to_vec(), 10_000, end_ms) {
        installed.ingest(&chunk).expect("ingest");
    }
    installed.evaluate(at_ms).expect("evaluate").0
}

#[test]
#[ignore = "needs an InfluxDB 3 server"]
fn the_server_is_the_pinned_version() {
    let description = engine().description();
    println!("{description:?}");
    assert_eq!(description.id, "influxdb3");
    assert!(
        description.version.starts_with("InfluxDB 3 Core 3.12.3"),
        "{}",
        description.version
    );
}

/// C1, C2: a sample at T − w is out of the window and one at T is in; sums,
/// counts and maxima, natively and downsampled. Job a: series 1 (1.0 each
/// second) and 2 (0.5), job b: series 1 (2.0), samples 1..120 s, plus
/// 1,000 at 60 s for a/1: at 120 s, sum a 90, b 120; count a 120, b 60;
/// max a/1 1, a/2 0.5, b/1 2.
#[test]
#[ignore = "needs an InfluxDB 3 server"]
fn sums_counts_and_maxima_over_left_open_windows() {
    let engine = engine();
    let mut samples: Vec<Sample> = (1..=120)
        .flat_map(|s: i64| {
            [("a", "1", 1.0), ("a", "2", 0.5), ("b", "1", 2.0)]
                .into_iter()
                .map(move |(job, id, value)| Sample {
                    labels: series(&[("__name__", "latency"), ("job", job), ("id", id)]),
                    ts_ms: s * 1000,
                    value: if s == 60 && job == "a" && id == "1" {
                        1000.0
                    } else {
                        value
                    },
                })
        })
        .collect();
    samples.sort_by_key(|s| s.ts_ms);
    let spec = workload(
        &[
            "sum by (job) (sum_over_time(latency[1m]))",
            "sum by (job) (count_over_time(latency[1m]))",
            "max_over_time(latency[1m])",
            "avg by (job) (max_over_time(latency[1m]))",
            "avg_over_time(latency[1m])",
        ],
        60_000,
        10_000,
    );
    for mode in ["native", "downsampled"] {
        let answers = answers_at(&engine, mode, &spec, &samples, 120_000, 120_000);
        assert_rows(
            mode,
            &rows(&answers, 1),
            &[("job=a", 90.0), ("job=b", 120.0)],
        );
        assert_rows(
            mode,
            &rows(&answers, 2),
            &[("job=a", 120.0), ("job=b", 60.0)],
        );
        assert_rows(
            mode,
            &rows(&answers, 3),
            &[
                ("id=1,job=a", 1.0),
                ("id=2,job=a", 0.5),
                ("id=1,job=b", 2.0),
            ],
        );
        assert_rows(mode, &rows(&answers, 4), &[("job=a", 0.75), ("job=b", 2.0)]);
        assert_rows(
            mode,
            &rows(&answers, 5),
            &[
                ("id=1,job=a", 1.0),
                ("id=2,job=a", 0.5),
                ("id=1,job=b", 2.0),
            ],
        );
    }
    let refused = engine
        .install(&spec, &arm("approximate"))
        .err()
        .expect("nothing to approximate");
    assert!(refused.0.contains("approx_percentile_cont"), "{refused:?}");
}

/// C3: values 1..60 over (60 s, 120 s] for a/1 and 2·(1..60) for a/2: the
/// 0.99 quantiles 59.41 and 118.82; avg by job of the 0.9 quantiles
/// (54.1 + 108.2) / 2 = 81.15. InfluxDB's `percentile_cont` rounds the
/// interpolation fraction to 6 decimals (0.41 -> 0.409999), so its answers
/// are within 1e-6 of the gap between the two neighbour values (here 1 and
/// 2). Approximate answers within 1% of these.
#[test]
#[ignore = "needs an InfluxDB 3 server"]
fn quantiles_interpolate_as_promql() {
    let engine = engine();
    let samples: Vec<Sample> = (61..=120)
        .flat_map(|s: i64| {
            [("1", 1.0), ("2", 2.0)]
                .into_iter()
                .map(move |(id, m)| Sample {
                    labels: series(&[("__name__", "latency"), ("job", "a"), ("id", id)]),
                    ts_ms: s * 1000,
                    value: m * (s - 60) as f64,
                })
        })
        .collect();
    let spec = workload(
        &[
            "quantile_over_time(0.99, latency[1m])",
            "avg by (job) (quantile_over_time(0.9, latency[1m]))",
        ],
        60_000,
        10_000,
    );
    let answers = answers_at(&engine, "native", &spec, &samples, 120_000, 120_000);
    assert_rows_within(
        "native",
        &rows(&answers, 1),
        &[("id=1,job=a", 59.41), ("id=2,job=a", 118.82)],
        2e-6,
    );
    assert_rows_within("native", &rows(&answers, 2), &[("job=a", 81.15)], 2e-6);
    let answers = answers_at(&engine, "approximate", &spec, &samples, 120_000, 120_000);
    for (index, expected) in [
        (1, vec![("id=1,job=a", 59.41), ("id=2,job=a", 118.82)]),
        (2, vec![("job=a", 81.15)]),
    ] {
        let got = rows(&answers, index);
        assert_eq!(got.len(), expected.len());
        for (key, want) in expected {
            let value = got[key];
            println!("approximate q{index} {key}: {value} vs exact {want}");
            assert!(
                (value - want).abs() <= 0.01 * want,
                "{key}: {value} vs {want}"
            );
        }
    }
    let refused = engine
        .install(&spec, &arm("downsampled"))
        .err()
        .expect("nothing to downsample");
    assert!(refused.0.contains("not decomposable"), "{refused:?}");
}

/// The counter data of the ClickHouse conformance case (x, y, z, w), each
/// series in its own job, over 600 s, with resets.
fn counter_samples() -> Vec<Sample> {
    let mut samples = Vec::new();
    for s in 1..=600i64 {
        let x = if s <= 450 { s } else { s - 450 } as f64;
        let y = if s <= 360 { 3 * s } else { s - 360 } as f64;
        let z = if s < 400 {
            s as f64
        } else if s < 500 {
            (s - 5) as f64
        } else {
            (s - 500) as f64 / 2.0
        };
        for (job, value) in [("x", x), ("y", y), ("z", z)] {
            samples.push(Sample {
                labels: series(&[("__name__", "requests_total"), ("job", job)]),
                ts_ms: s * 1000,
                value,
            });
        }
        if s % 10 == 5 {
            samples.push(Sample {
                labels: series(&[("__name__", "requests_total"), ("job", "w")]),
                ts_ms: s * 1000,
                value: s as f64,
            });
        }
    }
    samples
}

/// C4: PromQL's rates over 5 m at 600 s, resets included: x 1, y 417/299,
/// z 642/299, w 1 (the ClickHouse query-time case); increases are the
/// rates × 300; natively and from 10 s downsampled buckets alike.
#[test]
#[ignore = "needs an InfluxDB 3 server"]
fn rates_and_increases_are_promql() {
    let engine = engine();
    let spec = workload(
        &[
            "rate(requests_total[5m])",
            "sum by (job) (increase(requests_total[5m]))",
            "sum(rate(requests_total[5m]))",
        ],
        300_000,
        10_000,
    );
    let rates = [
        ("job=x", 1.0),
        ("job=y", 417.0 / 299.0),
        ("job=z", 642.0 / 299.0),
        ("job=w", 1.0),
    ];
    let increases: Vec<(&str, f64)> = rates.iter().map(|(k, v)| (*k, v * 300.0)).collect();
    let total: f64 = rates.iter().map(|(_, v)| v).sum();
    for mode in ["native", "downsampled"] {
        let answers = answers_at(&engine, mode, &spec, &counter_samples(), 600_000, 600_000);
        assert_rows(mode, &rows(&answers, 1), &rates);
        assert_rows(mode, &rows(&answers, 2), &increases);
        assert_rows(mode, &rows(&answers, 3), &[("", total)]);
    }
}

/// A deterministic pseudo-random sequence (64-bit LCG), in [0, 1).
struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> f64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (self.0 >> 11) as f64 / (1u64 << 53) as f64
    }
}

/// Generated data: 20 latency series (jobs a, b, and one series with no
/// job) and 20 counters with resets, 1 s samples with random gaps, over
/// 180 s from 1,700,000,000,000 ms.
fn generated() -> (Vec<Sample>, i64) {
    let start_ms: i64 = 1_700_000_000_000;
    let mut random = Lcg(42);
    let mut samples = Vec::new();
    let mut counters = [0.0f64; 20];
    for s in 1..=180i64 {
        for (i, counter) in counters.iter_mut().enumerate() {
            let job = match i {
                19 => "",
                i if i % 2 == 0 => "a",
                _ => "b",
            };
            let instance = format!("i{i}");
            if random.next() < 0.9 {
                samples.push(Sample {
                    labels: series(&[
                        ("__name__", "latency"),
                        ("job", job),
                        ("instance", &instance),
                    ]),
                    ts_ms: start_ms + s * 1000 - (random.next() * 500.0) as i64,
                    value: (random.next() * 1000.0).round() / 4.0,
                });
            }
            if random.next() < 0.8 {
                *counter = if random.next() < 0.02 {
                    random.next() * 3.0
                } else {
                    *counter + random.next() * 10.0
                };
                samples.push(Sample {
                    labels: series(&[
                        ("__name__", "requests_total"),
                        ("job", job),
                        ("instance", &instance),
                    ]),
                    ts_ms: start_ms + s * 1000,
                    value: *counter,
                });
            }
        }
    }
    (samples, start_ms)
}

/// PromQL over `samples` of `metric` in `(t − range, t]`, per series.
fn per_series(
    samples: &[Sample],
    metric: &str,
    t_ms: i64,
    range_ms: i64,
) -> BTreeMap<SeriesLabels, Vec<(i64, f64)>> {
    let mut out: BTreeMap<SeriesLabels, Vec<(i64, f64)>> = BTreeMap::new();
    for sample in samples {
        if sample.labels["__name__"] != metric
            || sample.ts_ms <= t_ms - range_ms
            || sample.ts_ms > t_ms
        {
            continue;
        }
        let labels: SeriesLabels = sample
            .labels
            .iter()
            .filter(|(k, v)| k.as_str() != "__name__" && !v.is_empty())
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        out.entry(labels)
            .or_default()
            .push((sample.ts_ms, sample.value));
    }
    for points in out.values_mut() {
        points.sort_by_key(|p| p.0);
    }
    out
}

fn quantile(phi: f64, points: &[(i64, f64)]) -> f64 {
    let mut values: Vec<f64> = points.iter().map(|p| p.1).collect();
    values.sort_by(f64::total_cmp);
    let rank = phi * (values.len() - 1) as f64;
    let (lo, hi) = (rank.floor() as usize, rank.ceil() as usize);
    values[lo] + (values[hi] - values[lo]) * (rank - lo as f64)
}

/// Prometheus `extrapolatedRate` (promql/functions.go, v3).
fn extrapolated(points: &[(i64, f64)], t_ms: i64, range_ms: i64, rate: bool) -> Option<f64> {
    if points.len() < 2 {
        return None;
    }
    let (first_t, first) = points[0];
    let (last_t, last) = points[points.len() - 1];
    let mut increase = last - first;
    for pair in points.windows(2) {
        if pair[1].1 < pair[0].1 {
            increase += pair[0].1;
        }
    }
    let sampled = (last_t - first_t) as f64 / 1000.0;
    let average = sampled / (points.len() - 1) as f64;
    let mut to_start = (first_t - (t_ms - range_ms)) as f64 / 1000.0;
    let mut to_end = (t_ms - last_t) as f64 / 1000.0;
    if to_start >= average * 1.1 {
        to_start = average / 2.0;
    }
    if to_end >= average * 1.1 {
        to_end = average / 2.0;
    }
    if increase > 0.0 && first >= 0.0 {
        to_start = to_start.min(sampled * first / increase);
    }
    let value = increase * (sampled + to_start + to_end) / sampled;
    Some(if rate {
        value / (range_ms as f64 / 1000.0)
    } else {
        value
    })
}

fn by_job(
    values: BTreeMap<SeriesLabels, f64>,
    aggregate: fn(&[f64]) -> f64,
) -> BTreeMap<String, f64> {
    let mut groups: BTreeMap<String, Vec<f64>> = BTreeMap::new();
    for (labels, value) in values {
        let group = labels
            .get("job")
            .map(|job| format!("job={job}"))
            .unwrap_or_default();
        groups.entry(group).or_default().push(value);
    }
    groups
        .into_iter()
        .map(|(k, v)| (k, aggregate(&v)))
        .collect()
}

fn sum(values: &[f64]) -> f64 {
    values.iter().sum()
}

fn avg(values: &[f64]) -> f64 {
    sum(values) / values.len() as f64
}

/// The reference answers of the generated workload's queries at `t_ms`.
fn reference(samples: &[Sample], t_ms: i64) -> Vec<BTreeMap<String, f64>> {
    let range = 60_000;
    let latency = per_series(samples, "latency", t_ms, range);
    let counters = per_series(samples, "requests_total", t_ms, range);
    type PerSeries<'a> = &'a dyn Fn(&[(i64, f64)]) -> f64;
    let each = |f: PerSeries| -> BTreeMap<SeriesLabels, f64> {
        latency.iter().map(|(k, p)| (k.clone(), f(p))).collect()
    };
    let keyed = |m: BTreeMap<SeriesLabels, f64>| -> BTreeMap<String, f64> {
        m.into_iter().map(|(k, v)| (key(&k), v)).collect()
    };
    let rates: BTreeMap<SeriesLabels, f64> = counters
        .iter()
        .filter_map(|(k, p)| Some((k.clone(), extrapolated(p, t_ms, range, true)?)))
        .collect();
    let increases: BTreeMap<SeriesLabels, f64> = counters
        .iter()
        .filter_map(|(k, p)| Some((k.clone(), extrapolated(p, t_ms, range, false)?)))
        .collect();
    vec![
        keyed(each(&|p| quantile(0.99, p))),
        keyed(each(&|p| quantile(0.5, p))),
        by_job(each(&|p| quantile(0.9, p)), avg),
        keyed(each(&|p| {
            p.iter().map(|x| x.1).fold(f64::NEG_INFINITY, f64::max)
        })),
        by_job(rates.clone(), sum),
        by_job(each(&|p| p.iter().map(|x| x.1).sum()), sum),
        by_job(each(&|p| p.len() as f64), sum),
        keyed(increases),
        keyed(rates),
    ]
}

const GENERATED_QUERIES: [&str; 9] = [
    "quantile_over_time(0.99, latency[1m])",
    "quantile_over_time(0.5, latency[1m])",
    "avg by (job) (quantile_over_time(0.9, latency[1m]))",
    "max_over_time(latency[1m])",
    "sum by (job) (rate(requests_total[1m]))",
    "sum by (job) (sum_over_time(latency[1m]))",
    "sum by (job) (count_over_time(latency[1m]))",
    "increase(requests_total[1m])",
    "rate(requests_total[1m])",
];

/// C5, C6: every query shape of the suites (and a few more) over generated
/// data, at every evaluation from 60 s to 180 s: native and downsampled
/// equal the reference to 1e-9 relative (quantiles: plus 1e-6 of the
/// values' range, `percentile_cont`'s rounded fraction); approximate
/// per-series quantiles lie within two ranks of the exact ones (t-digest
/// does not interpolate as PromQL), and every other approximate answer
/// equals the reference.
#[test]
#[ignore = "needs an InfluxDB 3 server"]
fn generated_data_matches_the_reference_evaluator() {
    let engine = engine();
    let (samples, start_ms) = generated();
    let spec = workload(&GENERATED_QUERIES, 60_000, 10_000);
    let times: Vec<i64> = (6..=18).map(|k| start_ms + k * 10_000).collect();
    for mode in MODES {
        let mut installed = install(&engine, mode, &spec);
        let summary = installed.plan_summary();
        println!("{mode}: {}", summary.text);
        let mut shifted = samples.clone();
        for sample in &mut shifted {
            sample.ts_ms -= start_ms;
        }
        let mut evaluated = 0;
        let mut largest_approximate_error: f64 = 0.0;
        for chunk in chunks(shifted, 10_000, 180_000) {
            let chunk = SampleChunk {
                end_ms: chunk.end_ms + start_ms,
                samples: chunk
                    .samples
                    .into_iter()
                    .map(|mut s| {
                        s.ts_ms += start_ms;
                        s
                    })
                    .collect(),
            };
            installed.ingest(&chunk).expect("ingest");
            if !times.contains(&chunk.end_ms) {
                continue;
            }
            let answers = installed.evaluate(chunk.end_ms).expect("evaluate").0;
            let expected = reference(&samples, chunk.end_ms);
            for (index, want) in expected.iter().enumerate() {
                let got = rows(&answers, index + 1);
                let approximate_quantile = mode == "approximate" && index < 3;
                assert_eq!(
                    got.keys().collect::<Vec<_>>(),
                    want.keys().collect::<Vec<_>>(),
                    "{mode} q{} at {}",
                    index + 1,
                    chunk.end_ms
                );
                let latency = per_series(&samples, "latency", chunk.end_ms, 60_000);
                for (key, want) in want {
                    let value = got[key];
                    if approximate_quantile {
                        let error = (value - want).abs();
                        largest_approximate_error = largest_approximate_error.max(error);
                        if index < 2 {
                            // Within two ranks of the exact quantile.
                            let phi = [0.99, 0.5][index];
                            let points = latency
                                .iter()
                                .find(|(labels, _)| &self::key(labels) == key)
                                .map(|(_, points)| points)
                                .expect("the series");
                            let mut values: Vec<f64> = points.iter().map(|p| p.1).collect();
                            values.sort_by(f64::total_cmp);
                            let rank = phi * (values.len() - 1) as f64;
                            let low = values[(rank.floor() as usize).saturating_sub(2)];
                            let high = values[(rank.ceil() as usize + 2).min(values.len() - 1)];
                            assert!(
                                low <= value && value <= high,
                                "approximate q{} {key} at {}: {value} outside [{low}, {high}] (exact {want})",
                                index + 1,
                                chunk.end_ms
                            );
                        }
                        continue;
                    }
                    let tolerance = if index < 3 {
                        1e-9 * want.abs().max(1.0) + 1e-6 * 250.0
                    } else {
                        1e-9 * want.abs().max(1.0)
                    };
                    assert!(
                        (value - want).abs() <= tolerance,
                        "{mode} q{} {key} at {}: {value} vs {want}",
                        index + 1,
                        chunk.end_ms
                    );
                }
            }
            evaluated += 1;
        }
        assert_eq!(evaluated, times.len());
        if mode == "approximate" {
            println!(
                "approximate: largest quantile error {largest_approximate_error} (values 0..250)"
            );
        }
        println!("{mode}: footprint {:?}", installed.footprint().unwrap());
    }
}

/// C7: a text outside the accepted shapes is refused at install, and so is
/// a label named like a column, and a NaN value.
#[test]
#[ignore = "needs an InfluxDB 3 server"]
fn unsupported_queries_and_samples_are_refused() {
    let engine = engine();
    for text in [
        "topk(3, rate(x[1m]))",
        "max_over_time(latency{job=\"a\"}[1m])",
    ] {
        assert!(engine
            .install(&workload(&[text], 60_000, 10_000), &arm("native"))
            .is_err());
    }
    let spec = workload(&["max_over_time(latency[1m])"], 60_000, 10_000);
    let refused_names = engine.install(&spec, &arm("exact")).err().unwrap();
    assert!(
        refused_names.0.contains("influxdb3.native"),
        "{refused_names:?}"
    );
    let mut installed = install(&engine, "native", &spec);
    for (labels, value) in [
        (series(&[("__name__", "latency"), ("value", "x")]), 1.0),
        (series(&[("__name__", "latency")]), f64::NAN),
    ] {
        let chunk = SampleChunk {
            end_ms: 10_000,
            samples: vec![Sample {
                labels,
                ts_ms: 5_000,
                value,
            }],
        };
        assert!(installed.ingest(&chunk).is_err());
    }
    let (answers, _) = installed.evaluate(10_000).unwrap();
    assert!(
        rows(&answers, 1).is_empty(),
        "a refused chunk writes nothing"
    );
}

/// C8: the harness's conformance kit (deterministic answers, left-open
/// windows) on the native arm.
#[test]
#[ignore = "needs an InfluxDB 3 server"]
fn the_harness_conformance_kit_passes() {
    struct Native(InfluxDb3Engine);
    impl EngineUnderTest for Native {
        fn description(&self) -> EngineDescription {
            self.0.description()
        }
        fn cpu_accounting(&self) -> CpuAccounting {
            self.0.cpu_accounting()
        }
        fn holds_one_install_at_a_time(&self) -> bool {
            true
        }
        fn install(
            &self,
            workload: &WorkloadSpec,
            arm_spec: &ArmSpec,
        ) -> Result<Box<dyn InstalledArm>, EngineError> {
            let mut native = arm("native");
            native.raw_data_retained = arm_spec.raw_data_retained;
            self.0.install(workload, &native)
        }
    }
    let mut engine = Native(engine());
    let clock = aqpbm_core::harness::protocol::OsCpuClock;
    let clocks = aqpbm_core::harness::protocol::MeasurementClocks::with_calling_thread(&clock);
    let report = aqpbm_core::harness::conformance::check(&mut engine, &clocks);
    println!("harness kit: {report:?}");
    let passed = report.expect("the kit passes").passed;
    assert!(
        passed.contains(&aqpbm_core::harness::conformance::ConformanceCheck::DeterministicAnswers)
    );
    assert!(passed.contains(&aqpbm_core::harness::conformance::ConformanceCheck::LeftOpenWindow));
}

/// C9: suite size: 1,000 series in 10 jobs, 1 s samples for 10 min,
/// `sum by (job) (sum_over_time(latency[1m]))` every 10 s, natively and
/// downsampled: at the last evaluation each job's answer is the sum of its
/// last minute; the server's CPU grows; wall times printed.
#[test]
#[ignore = "needs an InfluxDB 3 server"]
fn suite_sized_workload() {
    let engine = engine();
    let start_ms: i64 = 1_700_000_040_000;
    let mut random = Lcg(7);
    let mut samples = Vec::new();
    let labels: Vec<Arc<SeriesLabels>> = (0..1000)
        .map(|i| {
            series(&[
                ("__name__", "latency"),
                ("job", &format!("j{}", i % 10)),
                ("instance", &format!("i{i}")),
            ])
        })
        .collect();
    for s in 1..=600i64 {
        for l in &labels {
            samples.push(Sample {
                labels: l.clone(),
                ts_ms: start_ms + s * 1000,
                value: (random.next() * 1000.0).round(),
            });
        }
    }
    let end_ms = start_ms + 600_000;
    let mut last_minute: BTreeMap<String, f64> = BTreeMap::new();
    for sample in &samples {
        if sample.ts_ms > end_ms - 60_000 {
            *last_minute
                .entry(format!("job={}", sample.labels["job"]))
                .or_default() += sample.value;
        }
    }
    let spec = workload(
        &["sum by (job) (sum_over_time(latency[1m]))"],
        60_000,
        10_000,
    );
    for mode in ["native", "downsampled"] {
        let mut installed = install(&engine, mode, &spec);
        let cpu = |engine: &InfluxDb3Engine| match engine.cpu_accounting() {
            CpuAccounting::Cgroup(source) => Some(source.cpu().unwrap().usage_ns),
            _ => None,
        };
        let cpu_before = cpu(&engine);
        let (mut ingest, mut evaluate) = (Duration::ZERO, Duration::ZERO);
        let mut answers = Answers::default();
        for k in 1..=60i64 {
            let chunk = SampleChunk {
                end_ms: start_ms + k * 10_000,
                samples: samples
                    .iter()
                    .filter(|s| {
                        s.ts_ms > start_ms + (k - 1) * 10_000 && s.ts_ms <= start_ms + k * 10_000
                    })
                    .cloned()
                    .collect(),
            };
            assert_eq!(chunk.samples.len(), 10_000);
            let started = std::time::Instant::now();
            installed.ingest(&chunk).unwrap();
            ingest += started.elapsed();
            if k >= 6 {
                let started = std::time::Instant::now();
                answers = installed.evaluate(chunk.end_ms).unwrap().0;
                evaluate += started.elapsed();
            }
        }
        let expected: Vec<(&str, f64)> =
            last_minute.iter().map(|(k, v)| (k.as_str(), *v)).collect();
        assert_rows(mode, &rows(&answers, 1), &expected);
        let cpu_after = cpu(&engine);
        println!(
            "{mode}: 60 chunks of 10,000 rows: ingest wall {:.1} s, 55 evaluations wall {:.2} s, server CPU {:?} s, footprint {:?}",
            ingest.as_secs_f64(),
            evaluate.as_secs_f64(),
            cpu_before.zip(cpu_after).map(|(b, a)| (a - b) as f64 / 1e9),
            installed.footprint().unwrap()
        );
        if let (Some(before), Some(after)) = (cpu_before, cpu_after) {
            assert!(after > before);
        }
    }
}
