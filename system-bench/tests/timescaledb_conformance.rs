//! Conformance of the TimescaleDB adapter against a real server
//! (`#[ignore]`: set `AQPBM_POSTGRESQL_CONNECTION` to a libpq connection
//! string of a server started with `scripts/extbench-up-timescaledb.sh`).
//! Each case installs a workload on every variant, ingests hand-made chunks
//! and compares the answers with hand-computed ones: exact variants to 1e-9
//! relative, sketch variants within the stated bound. Run with
//! `--test-threads 1`: the cases share the server.

use std::collections::BTreeMap;
use std::sync::Arc;

use aqpbm_core::harness::data::Sample;
use aqpbm_core::harness::engine::{
    Answers, ArmSpec, EngineUnderTest, InstalledArm, QueryLanguage, QueryText, SampleChunk,
    SeriesLabels, WorkloadQuery, WorkloadSpec,
};
use system_bench::engines_external::timescaledb_server::{
    QuantileMethod, TimescaleDbEngine, TimescaleDbServer, VARIANTS,
};

fn engine() -> TimescaleDbEngine {
    TimescaleDbEngine::new(TimescaleDbServer {
        connection: std::env::var("AQPBM_POSTGRESQL_CONNECTION")
            .expect("AQPBM_POSTGRESQL_CONNECTION"),
        settings: vec![("max_parallel_workers_per_gather".into(), "0".into())],
        cgroup: None,
    })
    .expect("the server answers")
}

fn arm(variant: &str) -> ArmSpec {
    ArmSpec {
        name: variant.into(),
        raw_data_retained: true,
        engine_options: serde_json::json!({}),
    }
}

/// Queries `q0`, `q1`, … of `texts`, each over `window_ms`, every 10 s.
fn workload(texts: &[&str], window_ms: u64) -> WorkloadSpec {
    WorkloadSpec::periodic(
        "conformance".into(),
        texts
            .iter()
            .enumerate()
            .map(|(i, text)| WorkloadQuery {
                id: format!("q{i}"),
                texts: vec![QueryText {
                    language: QueryLanguage::PromQl,
                    text: text.to_string(),
                    dialect: None,
                }],
                window_ms,
                evaluation_interval_ms: 10_000,
                truth: None,
                threshold: None,
                unit: None,
                accuracy_metric: None,
            })
            .collect(),
        vec![],
    )
}

fn series(pairs: &[(&str, &str)]) -> Arc<SeriesLabels> {
    Arc::new(
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
    )
}

/// `samples` cut into time-ordered 10 s chunks `(end − 10 s, end]`.
fn chunks(mut samples: Vec<Sample>) -> Vec<SampleChunk> {
    samples.sort_by_key(|s| s.ts_ms);
    let mut out: Vec<SampleChunk> = Vec::new();
    for sample in samples {
        let end_ms = (sample.ts_ms + 9_999).div_euclid(10_000) * 10_000;
        match out.last_mut() {
            Some(chunk) if chunk.end_ms == end_ms => chunk.samples.push(sample),
            _ => out.push(SampleChunk {
                end_ms,
                samples: vec![sample],
            }),
        }
    }
    out
}

/// Answers of query `q<index>` as (labels joined by `,`, value).
fn rows(answers: &Answers, index: usize) -> BTreeMap<String, f64> {
    answers
        .0
        .get(&format!("q{index}"))
        .into_iter()
        .flatten()
        .map(|(labels, value)| {
            assert!(!labels.contains_key("__name__"), "{labels:?}");
            let key: Vec<String> = labels.iter().map(|(n, v)| format!("{n}={v}")).collect();
            (key.join(","), *value)
        })
        .collect()
}

fn assert_rows(
    context: &str,
    got: &BTreeMap<String, f64>,
    expected: &[(&str, f64)],
    tolerance: f64,
) {
    assert_eq!(got.len(), expected.len(), "{context}: {got:?}");
    for (key, want) in expected {
        let value = got
            .get(*key)
            .unwrap_or_else(|| panic!("{context}: no {key} in {got:?}"));
        assert!(
            (value - want).abs() <= tolerance * want.abs().max(1.0),
            "{context}: {key}: {value} vs {want}"
        );
    }
}

/// Every variant: install `texts`, ingest `samples`, evaluate at `at_ms`.
fn answers_of_every_variant(
    engine: &TimescaleDbEngine,
    texts: &[&str],
    window_ms: u64,
    samples: &[Sample],
    at_ms: i64,
) -> Vec<(&'static str, QuantileMethod, Answers, Box<dyn InstalledArm>)> {
    let chunks = chunks(samples.to_vec());
    VARIANTS
        .iter()
        .map(|(variant, mode)| {
            let mut installed = engine
                .install(&workload(texts, window_ms), &arm(variant))
                .unwrap_or_else(|e| panic!("{variant}: {e}"));
            for chunk in chunks.iter().filter(|chunk| chunk.end_ms <= at_ms) {
                installed
                    .ingest(chunk)
                    .unwrap_or_else(|e| panic!("{variant}: {e}"));
            }
            let (answers, _) = installed
                .evaluate(at_ms)
                .unwrap_or_else(|e| panic!("{variant}: {e}"));
            (*variant, mode.quantile, answers, installed)
        })
        .collect()
}

/// A sketch's bound around the order statistics next to PromQL's rank:
/// the toolkit's `approx_percentile` returns a value near one order
/// statistic, not PromQL's linear interpolation between two, so with 60
/// samples its 0.99 quantile is near the 59th or 60th value, not 59.41.
/// uddsketch(200, 0.001) is within 0.1 % relative of a value while it has
/// not collapsed (here, values 1..120); tdigest(100) within 2 %.
fn assert_quantile(
    context: &str,
    method: QuantileMethod,
    got: &BTreeMap<String, f64>,
    expected: &[(&str, f64, (f64, f64))],
) {
    if method == QuantileMethod::Exact {
        let exact: Vec<(&str, f64)> = expected.iter().map(|(k, v, _)| (*k, *v)).collect();
        return assert_rows(context, got, &exact, 1e-9);
    }
    let tolerance = if method == QuantileMethod::UddSketch {
        0.002
    } else {
        0.02
    };
    assert_eq!(got.len(), expected.len(), "{context}: {got:?}");
    for (key, _, (low, high)) in expected {
        let value = got[*key];
        assert!(
            value >= low * (1.0 - tolerance) && value <= high * (1.0 + tolerance),
            "{context}: {key}: {value} outside [{low}, {high}] ± {tolerance}"
        );
    }
}

/// `sum/count/min/max/avg_over_time` grouped by job at 1 m over job a (1.0
/// and 0.5 each second) and b (2.0): at 120 s sum a 90, b 120; count a 120,
/// b 60; min a 0.5, b 2; max a 1, b 2; avg a 0.75, b 2.
#[test]
#[ignore = "needs a TimescaleDB server"]
fn grouped_sums_counts_minimums_maximums_and_averages() {
    let engine = engine();
    let samples: Vec<Sample> = (1..=120)
        .flat_map(|s: i64| {
            [("a", "1", 1.0), ("a", "2", 0.5), ("b", "1", 2.0)]
                .into_iter()
                .map(move |(job, id, value)| Sample {
                    labels: series(&[("__name__", "latency"), ("job", job), ("id", id)]),
                    ts_ms: s * 1000,
                    value,
                })
        })
        .collect();
    let texts = [
        "sum by (job) (sum_over_time(latency[1m]))",
        "sum by (job) (count_over_time(latency[1m]))",
        "min by (job) (min_over_time(latency[1m]))",
        "max by (job) (max_over_time(latency[1m]))",
        "avg by (job) (avg_over_time(latency[1m]))",
    ];
    for (variant, _, answers, installed) in
        answers_of_every_variant(&engine, &texts, 60_000, &samples, 120_000)
    {
        for (index, expected) in [
            [("job=a", 90.0), ("job=b", 120.0)],
            [("job=a", 120.0), ("job=b", 60.0)],
            [("job=a", 0.5), ("job=b", 2.0)],
            [("job=a", 1.0), ("job=b", 2.0)],
            [("job=a", 0.75), ("job=b", 2.0)],
        ]
        .iter()
        .enumerate()
        {
            assert_rows(variant, &rows(&answers, index), expected, 1e-9);
        }
        let footprint = installed.footprint().unwrap();
        let continuous = variant.starts_with("timescaledb.continuous-aggregate");
        assert!(
            footprint.raw_retained_bytes > 0 && (footprint.view_bytes > 0) == continuous,
            "{variant}: {footprint:?}"
        );
        assert!(
            installed.plan_summary().substitutions.is_empty(),
            "{variant}"
        );
    }
}

/// `quantile_over_time(0.99)` of 1..60 per series over (60 s, 120 s]: 1 +
/// 0.99 · 59 = 59.41 and twice that; `avg by (job)` of the 0.9 quantiles
/// (54.1 and 108.2): 81.15. A sketch variant answers near the order
/// statistics next to those ranks, and reports its substitution.
#[test]
#[ignore = "needs a TimescaleDB server"]
fn quantiles_and_their_averages() {
    let engine = engine();
    let samples: Vec<Sample> = (61..=120)
        .flat_map(|s: i64| {
            [("1", 1.0), ("2", 2.0)]
                .into_iter()
                .map(move |(id, base)| Sample {
                    labels: series(&[("__name__", "latency"), ("job", "a"), ("id", id)]),
                    ts_ms: s * 1000,
                    value: base * (s - 60) as f64,
                })
        })
        .collect();
    let texts = [
        "quantile_over_time(0.99, latency[1m])",
        "avg by (job) (quantile_over_time(0.9, latency[1m]))",
    ];
    for (variant, method, answers, installed) in
        answers_of_every_variant(&engine, &texts, 60_000, &samples, 120_000)
    {
        assert_quantile(
            variant,
            method,
            &rows(&answers, 0),
            &[
                ("id=1,job=a", 59.41, (59.0, 60.0)),
                ("id=2,job=a", 2.0 * 59.41, (118.0, 120.0)),
            ],
        );
        assert_quantile(
            variant,
            method,
            &rows(&answers, 1),
            &[("job=a", 81.15, (81.0, 82.5))],
        );
        println!("{variant}: {:?} {:?}", rows(&answers, 0), rows(&answers, 1));
        assert_eq!(
            installed.plan_summary().substitutions.len(),
            if method == QuantileMethod::Exact {
                0
            } else {
                2
            },
            "{variant}"
        );
    }
}

/// The counter data of the ClickHouse conformance case (x, y, z, w), each
/// series in its own job, over 600 s.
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

/// Prometheus' rate over (300 s, 600 s] (the ClickHouse query-time case):
/// x 1, y 417/299, z 642/299, w 1, per series and summed by job; increase
/// is the rate times 300.
#[test]
#[ignore = "needs a TimescaleDB server"]
fn rate_and_increase_are_promql() {
    let engine = engine();
    let texts = [
        "rate(requests_total[5m])",
        "sum by (job) (rate(requests_total[5m]))",
        "increase(requests_total[5m])",
    ];
    let rates = [
        ("job=x", 1.0),
        ("job=y", 417.0 / 299.0),
        ("job=z", 642.0 / 299.0),
        ("job=w", 1.0),
    ];
    let increases: Vec<(&str, f64)> = rates.iter().map(|(k, v)| (*k, v * 300.0)).collect();
    for (variant, _, answers, _) in
        answers_of_every_variant(&engine, &texts, 300_000, &counter_samples(), 600_000)
    {
        assert_rows(variant, &rows(&answers, 0), &rates, 1e-9);
        assert_rows(variant, &rows(&answers, 1), &rates, 1e-9);
        assert_rows(variant, &rows(&answers, 2), &increases, 1e-9);
    }
}

/// The window is (T − 1 m, T]: at 120 s, samples at 60 s and 120 s, 30 s
/// apart, give one sample in the window plus one on its start; only the one
/// at 120 s counts. At 130 s the sample at 120 s is still counted.
#[test]
#[ignore = "needs a TimescaleDB server"]
fn the_window_is_left_open() {
    let engine = engine();
    let samples: Vec<Sample> = [60, 90, 120]
        .into_iter()
        .map(|s: i64| Sample {
            labels: series(&[("__name__", "latency"), ("job", "a")]),
            ts_ms: s * 1000,
            value: s as f64,
        })
        .collect();
    let chunks = chunks(samples);
    for (variant, _) in VARIANTS {
        let mut installed = engine
            .install(
                &workload(
                    &["count_over_time(latency[1m])", "sum_over_time(latency[1m])"],
                    60_000,
                ),
                &arm(variant),
            )
            .unwrap();
        let mut ingested = 0;
        for at_ms in [120_000, 130_000, 150_000] {
            while ingested < chunks.len() && chunks[ingested].end_ms <= at_ms {
                installed.ingest(&chunks[ingested]).unwrap();
                ingested += 1;
            }
            if at_ms == 130_000 {
                installed
                    .ingest(&SampleChunk {
                        end_ms: 130_000,
                        samples: vec![],
                    })
                    .unwrap();
            }
            if at_ms == 150_000 {
                for end_ms in [140_000, 150_000] {
                    installed
                        .ingest(&SampleChunk {
                            end_ms,
                            samples: vec![],
                        })
                        .unwrap();
                }
            }
            let (answers, _) = installed.evaluate(at_ms).unwrap();
            let (count, sum) = match at_ms {
                120_000 => (2.0, 210.0),
                130_000 => (2.0, 210.0),
                _ => (1.0, 120.0),
            };
            assert_rows(
                &format!("{variant} at {at_ms}"),
                &rows(&answers, 0),
                &[("job=a", count)],
                1e-9,
            );
            assert_rows(
                &format!("{variant} at {at_ms}"),
                &rows(&answers, 1),
                &[("job=a", sum)],
                1e-9,
            );
        }
    }
}

/// Two installs of one workload hold their own data and answer alike; a
/// dropped arm leaves no schema, and a server holding one is refused.
#[test]
#[ignore = "needs a TimescaleDB server"]
fn installs_are_isolated_and_dropped() {
    let engine = engine();
    let samples: Vec<Sample> = (1..=60)
        .map(|s: i64| Sample {
            labels: series(&[("__name__", "latency"), ("job", "a")]),
            ts_ms: s * 1000,
            value: s as f64,
        })
        .collect();
    let chunks = chunks(samples);
    let texts = ["sum_over_time(latency[1m])"];
    let mut first = engine
        .install(
            &workload(&texts, 60_000),
            &arm("timescaledb.continuous-aggregate"),
        )
        .unwrap();
    let mut second = engine
        .install(
            &workload(&texts, 60_000),
            &arm("timescaledb.continuous-aggregate"),
        )
        .unwrap();
    for chunk in &chunks {
        first.ingest(chunk).unwrap();
        second.ingest(chunk).unwrap();
    }
    let a = first.evaluate(60_000).unwrap().0;
    let b = second.evaluate(60_000).unwrap().0;
    assert_eq!(a, b);
    assert_rows("isolated", &rows(&a, 0), &[("job=a", 1830.0)], 1e-9);
    // A third engine while both are installed sees their schemas.
    assert!(TimescaleDbEngine::new(TimescaleDbServer {
        connection: std::env::var("AQPBM_POSTGRESQL_CONNECTION").unwrap(),
        settings: vec![],
        cgroup: None,
    })
    .is_err());
    drop(first);
    drop(second);
    let _ = self::engine();
    assert!(engine
        .install(
            &workload(&texts, 60_000),
            &arm("clickhouse.equivalent-only")
        )
        .is_err());
    assert!(engine
        .install(
            &workload(&texts, 60_000),
            &ArmSpec {
                name: "timescaledb.hypertable".into(),
                raw_data_retained: true,
                engine_options: serde_json::json!({"plan_file": "x.plan.json"}),
            }
        )
        .is_err());
}
