use std::path::Path;

use aqpbm_core::accuracy::declared_truth::{Statistic, Truth};
use aqpbm_core::harness::data::metric_series as generate;
use aqpbm_core::harness::engine::WorkloadSpec;
use aqpbm_core::harness::machine::MachineDescription;
use usecase_study::accuracy::Labels;
use usecase_study::data::{read_workload, Series};
use usecase_study::output::PlanevalOutput;

fn small_spec() -> WorkloadSpec {
    let spec: WorkloadSpec = serde_json::from_value(serde_json::json!({
        "name": "test",
        "start_ms": 1767225600000i64,
        "duration_ms": 60000,
        "seed": 1,
        "metrics": [{
            "name": "src_ip",
            "sample_interval_ms": 10,
            "max_distinct_per_evaluation": 1000,
            "floor": true,
            "series": [{
                "labels": {"vm": "instance1"},
                "baseline": {"kind": "zipf", "skewness": 1.1, "population_size": 200, "seed": 2},
                "phases": [{"start_offset_ms": 20000, "end_offset_ms": 40000, "ramp_ms": 2000,
                    "change": {"mix": {"share": 0.5, "distribution":
                        {"kind": "uniform", "lower_bound": 1000000, "upper_bound": 4294967296u64, "seed": 3}}}}]
            }]
        }],
        "queries": [
            {"id": "distinct_10s", "texts": [{"language": "PromQl", "text": "distinct_over_time(src_ip{vm=\"instance1\"}[10s])"}],
             "window_ms": 10000, "evaluation_interval_ms": 5000, "threshold": 300, "unit": "addresses"}
        ]
    }))
    .unwrap();
    spec.check().unwrap();
    spec
}

#[test]
fn evaluation_times_start_one_window_in_and_stay_on_the_grid() {
    let spec = small_spec();
    let times = spec.evaluation_times(&spec.queries[0]);
    assert_eq!(times.first(), Some(&(spec.start_ms.unwrap() + 10000)));
    assert_eq!(times.last(), spec.data_end_ms().as_ref());
    assert!(times.windows(2).all(|w| w[1] - w[0] == 5000));
}

/// uc1 is all rate phases, so its sample times do not depend on the grid; the
/// hash pins the values drawn under `aqpbm_datagen::series_stream_seed`.
#[test]
fn the_use_case_1_spec_draws_a_fixed_sample_stream() {
    let spec = read_workload(Path::new("workloads/uc1_syn_flood.json")).unwrap();
    let series = generate(&spec, std::path::Path::new(".")).unwrap();
    assert_eq!(series.len(), 1);
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &(t, v) in &series[0].points {
        for byte in t.to_le_bytes().into_iter().chain(v.to_bits().to_le_bytes()) {
            hash ^= byte as u64;
            hash = hash.wrapping_mul(0x100_0000_01b3);
        }
    }
    assert_eq!(series[0].points.len(), 11_340_033);
    assert_eq!(hash, 0xe0fe_1275_cc4b_add1);
}

#[test]
fn a_quantile_answer_is_scored_by_rank_within_its_window_and_series() {
    let labels = |k: &str| -> Labels {
        [("__name__", "m"), ("k", k)]
            .iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect()
    };
    let series = vec![
        Series {
            labels: labels("a"),
            points: vec![(1, 5.0), (2, 1.0), (3, 3.0), (4, 3.0), (5, 2.0)],
        },
        Series {
            labels: labels("b"),
            points: vec![(2, 10.0), (4, 20.0)],
        },
    ];
    let mut spec = small_spec();
    spec.metrics[0].name = "m".into();
    spec.queries[0].texts[0].text = "quantile_over_time(0.5, m[4ms])".into();
    spec.queries[0].window_ms = 4;
    spec.queries[0].truth = Some(Truth {
        statistic: Statistic::Quantile(0.5),
        metric: "m".into(),
        matchers: Default::default(),
    });
    let truth = spec.queries[0]
        .declared_truth()
        .expect("the query declares its truth");
    let cells = truth
        .score(&series, &[5], &[(5, labels("a"), 1.0)])
        .unwrap();
    assert_eq!(cells.len(), 2);
    let (_, a, scores) = &cells[0];
    assert_eq!(a.get("k").map(String::as_str), Some("a"));
    assert_eq!(scores.as_ref().unwrap()["rank_err_q0.5"], 0.25);
    assert!(cells[1].2.is_none());
}

#[test]
fn a_rate_phase_writes_more_samples_while_it_holds_and_none_change_elsewhere() {
    let mut spec = small_spec();
    let baseline = generate(&spec, std::path::Path::new(".")).unwrap()[0]
        .points
        .clone();
    spec.metrics[0].series[0].phases = serde_json::from_value(serde_json::json!([
        {"start_offset_ms": 20000, "end_offset_ms": 30000, "ramp_ms": 0, "change": {"rate": {"factor": 4}}}
    ]))
    .unwrap();
    spec.check().unwrap();
    let points = generate(&spec, std::path::Path::new(".")).unwrap()[0]
        .points
        .clone();
    let start_ms = spec.start_ms.unwrap();
    let count = |points: &[(i64, f64)], from: i64, to: i64| {
        points
            .iter()
            .filter(|(t, _)| *t > start_ms + from && *t <= start_ms + to)
            .count()
    };
    assert_eq!(count(&baseline, 0, 20000), 2000);
    assert_eq!(count(&points, 0, 20000), 2000);
    assert_eq!(count(&points, 20000, 30000), 4000);
    assert_eq!(count(&points, 30010, 60000), 2999);
    assert!(points.windows(2).all(|w| w[0].0 <= w[1].0));
}

#[test]
fn a_rate_phase_needs_a_positive_factor() {
    let mut spec = small_spec();
    spec.metrics[0].series[0].phases = serde_json::from_value(serde_json::json!([
        {"start_offset_ms": 20000, "end_offset_ms": 30000, "ramp_ms": 0, "change": {"rate": {"factor": 0}}}
    ]))
    .unwrap();
    assert!(spec.check().is_err());
}

#[test]
fn a_planeval_output_records_the_harness_version_and_machine_and_one_without_them_reads() {
    let old: PlanevalOutput = serde_json::from_str(
        r#"{"schema_version":1,"use_case":"count","arm":{"failure_probability":null,"ignore_guarantees":false,"max_error":null,"raw_data_retained":true},"planner_rev":"b822553f1ea7e5fc60940dd23536d1f6c99c5334","samples":600000,"queries":[{"id":"q1","promql":"sum(m)","unsupported":"no plan"}]}"#,
    )
    .unwrap();
    assert_eq!((&old.harness_version, &old.machine), (&None, &None));
    let mut new = old.clone();
    new.harness_version = Some("0.1.0+test".into());
    new.machine = Some(MachineDescription {
        cpu_architecture: "x86_64".into(),
        cpu_model: "Test CPU".into(),
        logical_cores: 4,
        memory_type: "unknown-memory".into(),
        memory_kib: 1024,
        os: "Linux 6.8.0".into(),
    });
    let written = serde_json::to_value(&new).unwrap();
    assert_eq!(written["harness_version"], "0.1.0+test");
    assert_eq!(written["machine"]["cpu_model"], "Test CPU");
    assert_eq!(
        written["planner_rev"],
        "b822553f1ea7e5fc60940dd23536d1f6c99c5334"
    );
    let read: PlanevalOutput = serde_json::from_value(written).unwrap();
    assert_eq!(read.machine, new.machine);
    assert!(serde_json::to_value(&old)
        .unwrap()
        .get("harness_version")
        .is_none());
}
