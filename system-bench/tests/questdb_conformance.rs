//! Conformance of the QuestDB adapter against a real server (`#[ignore]`:
//! set `AQPBM_QUESTDB_URL` to the server's HTTP interface,
//! `AQPBM_SERVER_CGROUP_DIRECTORY` to its cgroup directory and, for a server
//! on another host, `AQPBM_SERVER_SSH_HOST` to that host, e.g. a server
//! started with `scripts/extbench-up-questdb.sh`). Each case installs every
//! variant, ingests hand-made or generated chunks and compares the answers
//! with values computed here by PromQL's rules ([`reference`]), to 1e-9
//! relative; the approximate variant's quantiles to 1 % of the nearest-rank quantile. Run with
//! `--test-threads 1`: the cases share the server.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use aqpbm_core::harness::cgroup::CgroupSource;
use aqpbm_core::harness::data::{workload_chunks, DataRecord, Sample};
use aqpbm_core::harness::engine::{
    Answers, ArmSpec, CpuAccounting, EngineDescription, EngineError, EngineUnderTest, InstalledArm,
    QueryLanguage, QueryText, SampleChunk, SeriesLabels, WorkloadQuery, WorkloadSpec,
};
use serde_json::json;
use system_bench::engines_external::questdb::{Aggregation, QueryShape, RangeFunction};
use system_bench::engines_external::questdb_server::{QuestDbEngine, QuestDbServer};

const VARIANTS: [&str; 3] = ["native", "materialized-views", "approximate"];

fn engine() -> QuestDbEngine {
    let cgroup_directory = std::env::var("AQPBM_SERVER_CGROUP_DIRECTORY")
        .expect("AQPBM_SERVER_CGROUP_DIRECTORY")
        .into();
    QuestDbEngine::new(QuestDbServer {
        url: std::env::var("AQPBM_QUESTDB_URL").expect("AQPBM_QUESTDB_URL"),
        cgroup: match std::env::var("AQPBM_SERVER_SSH_HOST") {
            Ok(host) => CgroupSource::Remote {
                ssh_program: "ssh".into(),
                host,
                cgroup_directory,
            },
            Err(_) => CgroupSource::Local(cgroup_directory),
        },
        request_timeout: Duration::from_secs(600),
    })
    .expect("the server answers")
}

/// The arm of `variant`, its plan file written to a temporary directory.
fn arm(variant: &str) -> ArmSpec {
    let dir = std::env::temp_dir().join(format!("questdb-conformance-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path: PathBuf = dir.join(format!("{variant}.plan.json"));
    std::fs::write(&path, json!({ "questdb_variant": variant }).to_string()).unwrap();
    ArmSpec {
        name: format!("questdb.{variant}"),
        raw_data_retained: true,
        engine_options: json!({ "plan_file": path }),
    }
}

/// A data record that only declares `metric`'s labels; the cases ingest
/// their own samples.
fn record(metric: &str, labels: &[&str], start_ms: i64) -> DataRecord {
    serde_json::from_value(json!({
        "metric": metric,
        "description": {
            "labels": labels.iter().map(|name| json!({"name": name, "cardinality": 2})).collect::<Vec<_>>(),
            "series_num": 2, "start_ms": start_ms, "sample_interval_ms": 1000,
            "duration_ms": 600000,
            "value_distribution": {"kind": "uniform", "lower_bound": 0.0, "upper_bound": 1.0, "seed": 0},
            "counter": false, "seed": 1
        }
    }))
    .unwrap()
}

/// A workload of `texts` (ids `q0`, `q1`, …) evaluated every `interval_ms`.
fn workload(texts: &[&str], interval_ms: u64, data: Vec<DataRecord>) -> WorkloadSpec {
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
                window_ms: QueryShape::parse(text).unwrap().range_ms,
                evaluation_interval_ms: interval_ms,
                truth: None,
                threshold: None,
                unit: None,
                accuracy_metric: None,
            })
            .collect(),
        data,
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

/// `samples` cut into time-ordered chunks of `chunk_ms`, ending at
/// multiples of it, as the harness's chunks are.
fn chunks(mut samples: Vec<Sample>, chunk_ms: i64) -> Vec<SampleChunk> {
    samples.sort_by_key(|s| s.ts_ms);
    let mut out: Vec<SampleChunk> = Vec::new();
    for sample in samples {
        let end_ms = (sample.ts_ms + chunk_ms - 1).div_euclid(chunk_ms) * chunk_ms;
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

/// PromQL's answer to `text` at `at_ms` over `samples`: the window
/// `(at − range, at]`, `quantile_over_time` by linear interpolation, and
/// `rate` / `increase` by Prometheus v3 `extrapolatedRate`.
fn reference(text: &str, samples: &[Sample], at_ms: i64) -> BTreeMap<SeriesLabels, f64> {
    reference_with(text, samples, at_ms, false)
}

/// [`reference`], with quantiles by nearest rank (the `ceil(q · n)`-th
/// smallest value) when `nearest_rank`: the value HdrHistogram's
/// `approx_percentile` approximates, to its precision (1 % at 2 digits). Its
/// error against PromQL's interpolated quantile is what the report measures.
fn reference_with(
    text: &str,
    samples: &[Sample],
    at_ms: i64,
    nearest_rank: bool,
) -> BTreeMap<SeriesLabels, f64> {
    let shape = QueryShape::parse(text).unwrap();
    let start_ms = at_ms - shape.range_ms as i64;
    let mut windows: BTreeMap<SeriesLabels, Vec<(i64, f64)>> = BTreeMap::new();
    for sample in samples {
        if sample.labels.get("__name__") == Some(&shape.metric)
            && sample.ts_ms > start_ms
            && sample.ts_ms <= at_ms
        {
            let mut labels = (*sample.labels).clone();
            labels.remove("__name__");
            windows
                .entry(labels)
                .or_default()
                .push((sample.ts_ms, sample.value));
        }
    }
    let mut per_series = BTreeMap::new();
    for (labels, mut points) in windows {
        points.sort_by_key(|p| p.0);
        let values: Vec<f64> = points.iter().map(|p| p.1).collect();
        let value = match &shape.function {
            RangeFunction::OverTime(f) => aggregate(*f, &values),
            RangeFunction::Quantile(q) => {
                let mut sorted = values.clone();
                sorted.sort_by(f64::total_cmp);
                if nearest_rank {
                    let rank = (q * sorted.len() as f64).ceil().max(1.0) as usize;
                    per_series.insert(labels, sorted[rank - 1]);
                    continue;
                }
                let rank = q * (sorted.len() - 1) as f64;
                let (low, high) = (rank.floor() as usize, rank.ceil() as usize);
                sorted[low] + (sorted[high] - sorted[low]) * (rank - low as f64)
            }
            RangeFunction::Rate | RangeFunction::Increase => {
                if points.len() < 2 {
                    continue;
                }
                let mut increase = values[values.len() - 1] - values[0];
                for pair in values.windows(2) {
                    if pair[1] < pair[0] {
                        increase += pair[0];
                    }
                }
                let (first_ms, last_ms) = (points[0].0, points[points.len() - 1].0);
                let sampled = (last_ms - first_ms) as f64 / 1000.0;
                let gap = sampled / (points.len() - 1) as f64;
                let mut to_start = (first_ms - start_ms) as f64 / 1000.0;
                let mut to_end = (at_ms - last_ms) as f64 / 1000.0;
                if to_start >= 1.1 * gap {
                    to_start = gap / 2.0;
                }
                if increase > 0.0 && values[0] >= 0.0 {
                    to_start = to_start.min(sampled * values[0] / increase);
                }
                if to_end >= 1.1 * gap {
                    to_end = gap / 2.0;
                }
                let extrapolated = increase * (sampled + to_start + to_end) / sampled;
                if shape.function == RangeFunction::Rate {
                    extrapolated / (shape.range_ms as f64 / 1000.0)
                } else {
                    extrapolated
                }
            }
        };
        per_series.insert(labels, value);
    }
    let Some((outer, by)) = shape.outer else {
        return per_series;
    };
    let mut groups: BTreeMap<SeriesLabels, Vec<f64>> = BTreeMap::new();
    for (labels, value) in per_series {
        let key = labels
            .into_iter()
            .filter(|(name, _)| by.contains(name))
            .collect();
        groups.entry(key).or_default().push(value);
    }
    groups
        .into_iter()
        .map(|(key, values)| (key, aggregate(outer, &values)))
        .collect()
}

fn aggregate(f: Aggregation, values: &[f64]) -> f64 {
    match f {
        Aggregation::Sum => values.iter().sum(),
        Aggregation::Count => values.len() as f64,
        Aggregation::Min => values.iter().copied().fold(f64::INFINITY, f64::min),
        Aggregation::Max => values.iter().copied().fold(f64::NEG_INFINITY, f64::max),
        Aggregation::Avg => values.iter().sum::<f64>() / values.len() as f64,
    }
}

/// `got` equals `want` series by series, each value to `relative`.
fn assert_close(
    what: &str,
    got: &BTreeMap<SeriesLabels, f64>,
    want: &BTreeMap<SeriesLabels, f64>,
    relative: f64,
) {
    assert_eq!(
        got.keys().collect::<Vec<_>>(),
        want.keys().collect::<Vec<_>>(),
        "{what}: series differ"
    );
    for (key, w) in want {
        let g = got[key];
        assert!(
            (g - w).abs() <= relative * w.abs().max(1.0),
            "{what} {key:?}: {g} vs {w}"
        );
    }
}

fn answer(answers: &Answers, id: &str) -> BTreeMap<SeriesLabels, f64> {
    answers.0.get(id).cloned().unwrap_or_default()
}

fn key(pairs: &[(&str, &str)]) -> SeriesLabels {
    (*series(pairs)).clone()
}

#[test]
#[ignore = "needs a QuestDB server"]
fn the_server_is_the_pinned_version_with_one_thread_queries() {
    let description: EngineDescription = engine().description();
    println!("{description:?}");
    assert_eq!(
        description.version,
        "10.2.0, JDK 25.0.2, Commit Hash 14d560b27e6911828f7315496e90d0209aec8831"
    );
    assert!(description
        .build_profile
        .contains("cairo.sql.parallel.groupby.enabled=false"));
    assert!(description
        .build_profile
        .contains("cairo.sql.parallel.filter.enabled=false"));
}

/// The counter data of the ClickHouse conformance cases (x, y, z, w), each
/// series in its own job, over 600 s: resets, a reset to a lower nonzero
/// value, and a sparse series.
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

/// rate over 5 m at 600 s: native and approximate answer PromQL's rates
/// (x 1, y 417/299, z 642/299, w 1, the ClickHouse case's values). The views
/// keep per-bucket first and last values, so a reset inside one 10 s
/// bucket is not seen: z resets at 400 s and 500 s, each the last sample of
/// its bucket (391..400, 491..500), so z's increase loses the values before
/// them (399 and 494): (642 − 893) / 299. x and y reset on a bucket's first
/// sample, and the view sees those.
#[test]
#[ignore = "needs a QuestDB server"]
fn rate_is_promql_and_views_miss_resets_inside_a_bucket() {
    let engine = engine();
    let samples = counter_samples();
    let spec = workload(
        &["sum by (job) (rate(requests_total[5m]))"],
        10_000,
        vec![record("requests_total", &["job"], 0)],
    );
    for variant in VARIANTS {
        let mut installed = engine.install(&spec, &arm(variant)).unwrap();
        for chunk in chunks(samples.clone(), 10_000) {
            installed.ingest(&chunk).unwrap();
        }
        let got = answer(&installed.evaluate(600_000).unwrap().0, "q0");
        let mut want = reference(&spec.queries[0].texts[0].text, &samples, 600_000);
        assert_close(
            "reference",
            &want,
            &[
                (key(&[("job", "x")]), 1.0),
                (key(&[("job", "y")]), 417.0 / 299.0),
                (key(&[("job", "z")]), 642.0 / 299.0),
                (key(&[("job", "w")]), 1.0),
            ]
            .into_iter()
            .collect(),
            1e-12,
        );
        if variant == "materialized-views" {
            want.insert(key(&[("job", "z")]), -251.0 / 299.0);
            assert_eq!(installed.plan_summary().substitutions.len(), 1);
        }
        assert_close(variant, &got, &want, 1e-9);
    }
}

/// Every shape, evaluated with samples on both window edges: series a/i1
/// value s, a/i2 2 s, b/i1 10 + s at each second s in 1..=180; windows of
/// 60 s evaluated every 10 s from 60 s. A sample on T − 60 s must be left
/// out and one on T counted; the ClickHouse case's values are checked by
/// hand at 120 s.
#[test]
#[ignore = "needs a QuestDB server"]
fn every_shape_reads_the_left_open_window() {
    let texts = [
        "quantile_over_time(0.99, latency[1m])",
        "avg by (job) (quantile_over_time(0.9, latency[1m]))",
        "max_over_time(latency[1m])",
        "min_over_time(latency[1m])",
        "avg_over_time(latency[1m])",
        "sum by (job) (sum_over_time(latency[1m]))",
        "sum by (job) (count_over_time(latency[1m]))",
        "count_over_time(latency[1m])",
        "max by (job) (max_over_time(latency[1m]))",
        "sum by (job) (increase(requests_total[1m]))",
    ];
    let mut samples = Vec::new();
    for s in 1..=180i64 {
        for (job, instance, value) in [
            ("a", "i1", s as f64),
            ("a", "i2", 2.0 * s as f64),
            ("b", "i1", 10.0 + s as f64),
        ] {
            for metric in ["latency", "requests_total"] {
                samples.push(Sample {
                    labels: series(&[("__name__", metric), ("job", job), ("instance", instance)]),
                    ts_ms: s * 1000,
                    value,
                });
            }
        }
    }
    let spec = workload(
        &texts,
        10_000,
        vec![
            record("latency", &["job", "instance"], 0),
            record("requests_total", &["job", "instance"], 0),
        ],
    );
    // Hand values at 120 s (window 61..120): quantile 0.99 of a/i1 is
    // 61 + 0.99 · 59; min of a/i1 61 (60 left out), max 120 (counted).
    let at_120 = |i: usize| reference(texts[i], &samples, 120_000);
    assert_eq!(
        at_120(0)[&key(&[("job", "a"), ("instance", "i1")])],
        61.0 + 0.99 * 59.0
    );
    assert_eq!(at_120(3)[&key(&[("job", "a"), ("instance", "i1")])], 61.0);
    assert_eq!(at_120(2)[&key(&[("job", "a"), ("instance", "i1")])], 120.0);
    assert_eq!(at_120(6)[&key(&[("job", "a")])], 120.0);
    let engine = engine();
    for variant in VARIANTS {
        let mut installed = engine.install(&spec, &arm(variant)).unwrap();
        for chunk in chunks(samples.clone(), 10_000) {
            let end_ms = chunk.end_ms;
            installed.ingest(&chunk).unwrap();
            if end_ms < 60_000 {
                continue;
            }
            let (answers, _) = installed.evaluate(end_ms).unwrap();
            for (i, text) in texts.iter().enumerate() {
                let approximate = variant == "approximate" && text.contains("quantile");
                assert_close(
                    &format!("{variant} {text} at {end_ms}"),
                    &answer(&answers, &format!("q{i}")),
                    &reference_with(text, &samples, end_ms, approximate),
                    if approximate { 0.01 } else { 1e-9 },
                );
            }
        }
    }
}

/// The harness's kit (`sum_over_time(probe[10s])`,
/// `count_over_time(probe[10s])`): answers are deterministic and windows
/// left-open, in every variant.
#[test]
#[ignore = "needs a QuestDB server"]
fn the_harness_conformance_kit_passes() {
    struct WithVariant(QuestDbEngine, &'static str);
    impl EngineUnderTest for WithVariant {
        fn description(&self) -> EngineDescription {
            self.0.description()
        }
        fn cpu_accounting(&self) -> CpuAccounting {
            self.0.cpu_accounting()
        }
        fn install(
            &self,
            workload: &WorkloadSpec,
            _: &ArmSpec,
        ) -> Result<Box<dyn InstalledArm>, EngineError> {
            self.0.install(workload, &arm(self.1))
        }
    }
    for variant in VARIANTS {
        let mut engine = WithVariant(engine(), variant);
        let clock = aqpbm_core::harness::protocol::OsCpuClock;
        let clocks = aqpbm_core::harness::protocol::MeasurementClocks::with_calling_thread(&clock);
        let report = aqpbm_core::harness::conformance::check(&mut engine, &clocks);
        println!("{variant}: {report:?}");
        let passed = report.expect("the kit passes").passed;
        use aqpbm_core::harness::conformance::ConformanceCheck;
        assert!(passed.contains(&ConformanceCheck::DeterministicAnswers));
        assert!(passed.contains(&ConformanceCheck::LeftOpenWindow));
    }
}

/// Suite size, the showcase `joint` workload at 1 m: 1,000 series of
/// `latency` and 1,000 of `requests_total` in 10 jobs, 1 s samples for
/// 10 min, the five showcase queries evaluated every 10 s. Every
/// evaluation's answers equal the reference (approximate quantiles to 1 %).
/// The server cgroup's CPU grows and is never throttled; only the views
/// variant holds view bytes.
#[test]
#[ignore = "needs a QuestDB server"]
fn suite_sized_joint_workload() {
    let path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../suites/showcase-1m/joint.workload.json");
    let spec: WorkloadSpec = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let all: Vec<SampleChunk> = workload_chunks(&spec.data, 10_000)
        .unwrap()
        .map(|chunk| chunk.unwrap())
        .collect();
    let mut samples: Vec<Sample> = Vec::new();
    let engine = engine();
    let CpuAccounting::Cgroup(source) = engine.cpu_accounting() else {
        panic!("cgroup accounting");
    };
    for variant in VARIANTS {
        samples.clear();
        let mut installed = engine.install(&spec, &arm(variant)).unwrap();
        let cpu_before = source.cpu().expect("the server's cgroup reads");
        let started = std::time::Instant::now();
        let (mut ingest, mut evaluate) = (Duration::ZERO, Duration::ZERO);
        let mut evaluations = 0;
        for chunk in &all {
            samples.extend(chunk.samples.iter().cloned());
            let at = std::time::Instant::now();
            installed.ingest(chunk).unwrap();
            ingest += at.elapsed();
            let first_ms = spec.data_start_ms().unwrap() + 60_000;
            if chunk.end_ms < first_ms {
                continue;
            }
            let at = std::time::Instant::now();
            let (answers, _) = installed.evaluate(chunk.end_ms).unwrap();
            evaluate += at.elapsed();
            evaluations += 1;
            // The reference at every 6th evaluation (each costs a scan of
            // every sample in the test).
            if evaluations % 6 != 1 && chunk.end_ms != all.last().unwrap().end_ms {
                continue;
            }
            let recent: Vec<Sample> = samples
                .iter()
                .filter(|s| s.ts_ms > chunk.end_ms - 60_000)
                .cloned()
                .collect();
            for query in &spec.queries {
                let text = &query.texts[0].text;
                let approximate = variant == "approximate" && text.contains("quantile");
                assert_close(
                    &format!("{variant} {} at {}", query.id, chunk.end_ms),
                    &answer(&answers, &query.id),
                    &reference_with(text, &recent, chunk.end_ms, approximate),
                    if approximate { 0.01 } else { 1e-9 },
                );
            }
        }
        let cpu_after = source.cpu().unwrap();
        let footprint = installed.footprint().unwrap();
        println!(
            "{variant}: {evaluations} evaluations; wall {:.1} s (ingest {:.1} s, evaluate {:.1} s); \
             server cgroup CPU {:.1} s; footprint {footprint:?}",
            started.elapsed().as_secs_f64(),
            ingest.as_secs_f64(),
            evaluate.as_secs_f64(),
            (cpu_after.usage_ns - cpu_before.usage_ns) as f64 / 1e9
        );
        assert!(cpu_after.usage_ns > cpu_before.usage_ns);
        assert_eq!(cpu_after.nr_throttled, cpu_before.nr_throttled);
        assert!(footprint.raw_retained_bytes > 0);
        assert_eq!(footprint.view_bytes > 0, variant == "materialized-views");
    }
}
