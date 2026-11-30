//! The schedule every engine run uses for a workload.

use aqpbm_core::harness::arm_run::{ArmSchedule, ScheduleError};
use aqpbm_core::harness::data::DataRecord;
use aqpbm_core::harness::engine::{QueryLanguage, QueryText, WorkloadQuery, WorkloadSpec};
use aqpbm_datagen::{DataDistribution, SeriesLabelSpec, TimeSeriesDescription, UniformParameter};

fn query(id: &str, window_ms: u64, evaluation_interval_ms: u64) -> WorkloadQuery {
    WorkloadQuery {
        id: id.into(),
        texts: vec![QueryText {
            language: QueryLanguage::PromQl,
            text: format!("sum_over_time(m[{window_ms}ms])"),
            dialect: None,
        }],
        window_ms,
        evaluation_interval_ms,
        truth: None,
        threshold: None,
        unit: None,
        accuracy_metric: None,
    }
}

fn workload(queries: Vec<WorkloadQuery>, start_ms: i64, duration_ms: u64) -> WorkloadSpec {
    WorkloadSpec::periodic(
        "w".into(),
        queries,
        vec![DataRecord {
            metric: "m".into(),
            description: TimeSeriesDescription {
                labels: vec![SeriesLabelSpec {
                    name: "s".into(),
                    cardinality: 1,
                    skewness: 0.0,
                }],
                series_num: 1,
                start_ms,
                sample_interval_ms: 1_000,
                duration_ms,
                value_distribution: DataDistribution::Uniform(UniformParameter {
                    lower_bound: 0.0,
                    upper_bound: 1.0,
                    seed: 0,
                }),
                counter: false,
                seed: 1,
            },
        }],
    )
}

/// Windows 30 s and 20 s every 10 s over data from 0 ms for 120 s: the
/// multiples of 10 s from 30,000 ms (start + longest window) to 120,000 ms.
#[test]
fn evaluations_are_the_interval_multiples_after_the_longest_window() {
    let spec = workload(
        vec![query("a", 30_000, 10_000), query("b", 20_000, 10_000)],
        0,
        120_000,
    );
    let schedule = ArmSchedule::for_workload(&spec).unwrap();
    assert_eq!(schedule.refresh_ms, 10_000);
    assert_eq!(
        schedule.evaluate_at_ms,
        (3..=12).map(|k| k * 10_000).collect::<Vec<i64>>()
    );
    // 125 s of data: the last multiple inside the data is still 120,000.
    let longer = workload(vec![query("a", 30_000, 10_000)], 0, 125_000);
    assert_eq!(
        ArmSchedule::for_workload(&longer)
            .unwrap()
            .evaluate_at_ms
            .last(),
        Some(&120_000)
    );
}

#[test]
fn workloads_no_schedule_fits_are_refused() {
    let mixed = workload(
        vec![query("a", 30_000, 10_000), query("b", 30_000, 15_000)],
        0,
        120_000,
    );
    assert!(matches!(
        ArmSchedule::for_workload(&mixed),
        Err(ScheduleError::MixedEvaluationIntervals {
            first_ms: 10_000,
            other_ms: 15_000,
            ..
        })
    ));
    let empty = workload(Vec::new(), 0, 120_000);
    assert!(matches!(
        ArmSchedule::for_workload(&empty),
        Err(ScheduleError::NoQueries { .. })
    ));
    // Data from 1,000 ms: chunks end at 11,000, 21,000, ..., so an
    // evaluation at 40,000 would run after a chunk holding later samples.
    let unaligned = workload(vec![query("a", 30_000, 10_000)], 1_000, 120_000);
    assert!(matches!(
        ArmSchedule::for_workload(&unaligned),
        Err(ScheduleError::UnalignedStart {
            start_ms: 1_000,
            interval_ms: 10_000,
            ..
        })
    ));
    let too_long = workload(vec![query("a", 200_000, 10_000)], 0, 120_000);
    assert!(matches!(
        ArmSchedule::for_workload(&too_long),
        Err(ScheduleError::NoEvaluationTime { .. })
    ));
}

#[test]
fn each_query_from_own_window_starts_at_the_shortest_window_and_asks_each_query_from_its_own() {
    let mut spec = workload(
        vec![query("a", 30_000, 10_000), query("b", 20_000, 10_000)],
        0,
        120_000,
    );
    let unchanged = serde_json::to_value(&spec).unwrap();
    assert!(unchanged.get("each_query_from_own_window").is_none());
    assert_eq!(
        spec.queries_due_at(10_000)
            .map(|q| q.id.as_str())
            .collect::<Vec<_>>(),
        ["a", "b"]
    );
    spec.each_query_from_own_window = true;
    let schedule = ArmSchedule::for_workload(&spec).unwrap();
    assert_eq!(
        schedule.evaluate_at_ms,
        (2..=12).map(|k| k * 10_000).collect::<Vec<i64>>()
    );
    let due = |at_ms: i64| {
        spec.queries_due_at(at_ms)
            .map(|q| q.id.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(due(20_000), ["b"]);
    assert_eq!(due(30_000), ["a", "b"]);
    assert_eq!(spec.asked_from_ms(&spec.queries[0]), Some(30_000));
    let read: WorkloadSpec = serde_json::from_value(serde_json::to_value(&spec).unwrap()).unwrap();
    assert!(read.each_query_from_own_window);
    let mut too_long = workload(
        vec![query("a", 200_000, 10_000), query("b", 20_000, 10_000)],
        0,
        120_000,
    );
    too_long.each_query_from_own_window = true;
    assert!(matches!(
        ArmSchedule::for_workload(&too_long),
        Err(ScheduleError::NoEvaluationTime {
            longest_window_ms: 200_000,
            ..
        })
    ));
}
