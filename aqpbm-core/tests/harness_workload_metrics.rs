use std::path::Path;

use aqpbm_core::harness::arm_run::ArmSchedule;
use aqpbm_core::harness::data::{metric_series, workload_sample_chunks, workload_series};
use aqpbm_core::harness::engine::{QueryLanguage, WorkloadSpec};

const START_MS: i64 = 1_767_225_600_000;

fn workload() -> WorkloadSpec {
    let workload: WorkloadSpec = serde_json::from_value(serde_json::json!({
        "name": "groups",
        "start_ms": START_MS,
        "duration_ms": 20000,
        "seed": 3,
        "metrics": [
            {"name": "latency", "sample_interval_ms": 500, "non_negative": true, "series": [
                {"count": 2, "labels": {"host": "h{i}"},
                 "baseline": {"kind": "uniform", "lower_bound": 1.0, "upper_bound": 2.0, "seed": 4},
                 "phases": [{"start_offset_ms": 5000, "end_offset_ms": 15000, "ramp_ms": 0,
                     "change": {"mix": {"share": 0.5, "distribution":
                         {"kind": "uniform", "lower_bound": 10.0, "upper_bound": 11.0, "seed": 5}}}}]}]},
            {"name": "requests", "sample_interval_ms": 250, "floor": true, "label_from_value": "code",
             "planned_series_count": 2, "series": [
                {"labels": {}, "baseline": {"kind": "uniform", "lower_bound": 200, "upper_bound": 202, "seed": 6}}]}
        ],
        "queries": [
            {"id": "p50", "texts": [{"language": "PromQl", "text": "quantile_over_time(0.5, latency[5s])"}],
             "window_ms": 5000, "evaluation_interval_ms": 1000, "threshold": 5.0, "unit": "s",
             "accuracy_metric": "rank"}
        ]
    }))
    .unwrap();
    workload.check().unwrap();
    workload
}

#[test]
fn a_workload_with_metrics_reads_the_use_case_fields() {
    let workload = workload();
    let query = &workload.queries[0];
    assert_eq!(
        query.text_in(QueryLanguage::PromQl),
        Some("quantile_over_time(0.5, latency[5s])")
    );
    assert_eq!(query.threshold, Some(5.0));
    assert_eq!(query.unit.as_deref(), Some("s"));
    assert_eq!(query.accuracy_metric.as_deref(), Some("rank"));
    assert!(workload.data.is_empty());
    assert_eq!(workload.metric_names(), vec!["latency", "requests"]);
    assert_eq!(workload.data_start_ms(), Some(START_MS));
    assert_eq!(workload.data_end_ms(), Some(START_MS + 20000));
    assert_eq!(workload.data_duration_ms(), 20000);
    let text = serde_json::to_string(&workload).unwrap();
    let back: WorkloadSpec = serde_json::from_str(&text).unwrap();
    assert_eq!(back, workload);
}

#[test]
fn each_query_is_evaluated_from_one_window_after_the_start_through_the_end() {
    let workload = workload();
    let times = workload.evaluation_times(&workload.queries[0]);
    assert_eq!(times.first(), Some(&(START_MS + 5000)));
    assert_eq!(times.last(), Some(&(START_MS + 20000)));
    assert!(times.windows(2).all(|w| w[1] - w[0] == 1000));
    let schedule = ArmSchedule::for_workload(&workload).unwrap();
    assert_eq!(schedule.refresh_ms, 1000);
    assert_eq!(schedule.evaluate_at_ms, times);
}

#[test]
fn the_metrics_generate_their_series_with_names_labels_and_values() {
    let workload = workload();
    let series = metric_series(&workload, Path::new(".")).unwrap();
    let drawn = |series: &[aqpbm_core::accuracy::declared_truth::Series]| {
        series
            .iter()
            .map(|s| (s.labels.clone(), s.points.clone()))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        drawn(&series),
        drawn(
            &workload_series(
                &workload,
                Path::new("."),
                &aqpbm_core::harness::data::PreparedDataLocation::default()
            )
            .unwrap()
        )
    );
    let latency: Vec<_> = series
        .iter()
        .filter(|s| s.labels["__name__"] == "latency")
        .collect();
    assert_eq!(latency.len(), 2);
    assert_eq!(latency[1].labels["host"], "h1");
    assert!(latency.iter().all(|s| s.points.len() == 40));
    let mixed = |s: &&aqpbm_core::accuracy::declared_truth::Series| {
        s.points
            .iter()
            .filter(|&&(t, v)| v >= 10.0 && !(START_MS + 5000..START_MS + 15000).contains(&t))
            .count()
    };
    assert!(latency.iter().all(|s| mixed(s) == 0));
    let codes: Vec<&str> = series
        .iter()
        .filter(|s| s.labels["__name__"] == "requests")
        .map(|s| s.labels["code"].as_str())
        .collect();
    assert_eq!(codes, vec!["200", "201"]);
}

#[test]
fn refresh_chunks_hold_every_metric_sample_in_time_order() {
    let workload = workload();
    let series = metric_series(&workload, Path::new(".")).unwrap();
    let mut expected: Vec<(i64, usize, u64)> = series
        .iter()
        .enumerate()
        .flat_map(|(i, s)| s.points.iter().map(move |&(t, v)| (t, i, v.to_bits())))
        .collect();
    expected.sort();
    let mut seen = Vec::new();
    let mut ends = Vec::new();
    for chunk in workload_sample_chunks(
        &workload,
        Path::new("."),
        &aqpbm_core::harness::data::PreparedDataLocation::default(),
        3000,
    )
    .unwrap()
    {
        let chunk = chunk.unwrap();
        assert!(chunk
            .samples
            .iter()
            .all(|s| s.ts_ms > chunk.end_ms - 3000 && s.ts_ms <= chunk.end_ms));
        for sample in &chunk.samples {
            let index = series
                .iter()
                .position(|s| s.labels == *sample.labels)
                .unwrap();
            seen.push((sample.ts_ms, index, sample.value.to_bits()));
        }
        ends.push(chunk.end_ms - START_MS);
    }
    assert_eq!(ends, vec![3000, 6000, 9000, 12000, 15000, 18000, 21000]);
    assert_eq!(seen, expected);
}

#[test]
fn metrics_without_their_start_duration_and_seed_are_refused() {
    let mut workload = workload();
    workload.seed = None;
    let error = workload.check().unwrap_err();
    assert!(error.contains("seed"), "{error}");
    assert!(metric_series(&workload, Path::new(".")).is_err());
}

#[test]
fn an_imported_table_that_cannot_be_read_names_its_metric() {
    let workload: WorkloadSpec = serde_json::from_value(serde_json::json!({
        "name": "imported", "start_ms": 0, "duration_ms": 1000, "seed": 1,
        "metrics": [{"name": "trace", "sample_interval_ms": 10, "planned_series_count": 1,
            "import": {"table": {"source": "custom", "dataset": "missing/trace.csv", "mode": "scalar",
                "value_column": "v", "timestamp_column": "t", "timestamp_unit": "milliseconds"}}}],
        "queries": []
    }))
    .unwrap();
    let Err(error) = metric_series(&workload, Path::new("/nonexistent")) else {
        panic!("a table that cannot be read generates no series");
    };
    let error = error.to_string();
    assert!(error.contains("trace"), "{error}");
}
