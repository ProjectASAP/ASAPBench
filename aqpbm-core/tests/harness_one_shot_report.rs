use std::collections::{BTreeMap, BTreeSet};

use aqpbm_core::harness::engine::EngineDescription;
use aqpbm_core::harness::one_shot::{
    ErrorTarget, OneShotResult, QueryRecord, QueryTime, ResultTable, ResultValue, RunRecord,
    TableRecord,
};
use aqpbm_core::harness::one_shot_report::{compare_tables, one_shot_report, ConfigurationName};

fn n(value: f64) -> ResultValue {
    ResultValue::Number(value)
}

fn t(value: &str) -> ResultValue {
    ResultValue::Text(value.into())
}

fn table(rows: Vec<Vec<ResultValue>>) -> ResultTable {
    ResultTable {
        columns: (0..rows[0].len()).map(|i| format!("c{i}")).collect(),
        rows,
    }
}

#[test]
fn groups_are_matched_by_key_not_by_row_order() {
    let truth = table(vec![vec![n(2.0), n(100.0)], vec![n(3.0), n(50.0)]]);
    let answer = table(vec![vec![n(3.0), n(55.0)], vec![n(2.0), n(99.0)]]);
    let comparison = compare_tables(&answer, &truth, &[0]).unwrap();
    assert_eq!(comparison.compared_cells, 2);
    assert!((comparison.max_relative_error.unwrap() - 0.1).abs() < 1e-12);
    assert_eq!((comparison.missing_groups, comparison.extra_groups), (0, 0));
}

#[test]
fn missing_and_extra_groups_are_counted() {
    let truth = table(vec![vec![t("a"), n(1.0)], vec![t("b"), n(1.0)]]);
    let answer = table(vec![vec![t("a"), n(1.0)], vec![t("c"), n(1.0)]]);
    let comparison = compare_tables(&answer, &truth, &[0]).unwrap();
    assert_eq!(comparison.max_relative_error, Some(0.0));
    assert_eq!((comparison.missing_groups, comparison.extra_groups), (1, 1));
}

#[test]
fn without_group_columns_rows_are_matched_in_value_order() {
    let truth = table(vec![vec![n(10.0), t("x"), n(4.0)]]);
    let answer = table(vec![vec![n(9.0), t("y"), n(4.0)]]);
    let comparison = compare_tables(&answer, &truth, &[]).unwrap();
    assert!((comparison.max_relative_error.unwrap() - 0.1).abs() < 1e-12);
    assert_eq!(comparison.differing_text_cells, 1);
    assert!(compare_tables(&table(vec![vec![n(1.0)]]), &truth, &[]).is_err());
    assert!(compare_tables(&answer, &truth, &[5]).is_err());
    let tied = table(vec![
        vec![t("b"), n(2.0)],
        vec![t("a"), n(1.0)],
        vec![t("c"), n(3.0)],
    ]);
    let reordered = table(vec![
        vec![t("a"), n(1.0)],
        vec![t("c"), n(3.0)],
        vec![t("b"), n(2.0)],
    ]);
    let comparison = compare_tables(&reordered, &tied, &[]).unwrap();
    assert_eq!(comparison.max_relative_error, Some(0.0));
    assert_eq!(comparison.differing_text_cells, 0);
}

fn run(seconds: f64, value: f64, exact: Option<bool>) -> RunRecord {
    RunRecord {
        cold: false,
        wall_seconds: seconds + 1.0,
        engine_reported_seconds: Some(seconds),
        engine_reported_cpu_seconds: Some(seconds * 4.0),
        harness_cpu_seconds: None,
        peak_memory_bytes: None,
        sampled_peak_memory_bytes: None,
        memory_samples_during_run: None,
        memory_peak_since_group_started_bytes: None,
        run_peak_memory_bytes: None,
        run_peak_memory_source: None,
        details: exact
            .map(|exact| BTreeMap::from([("answered_exactly".to_string(), exact.into())]))
            .unwrap_or_default(),
        result: Some(table(vec![vec![n(value)]])),
        error: None,
    }
}

fn result(
    engine: &str,
    configuration: &str,
    runs: Vec<RunRecord>,
    error_target: Option<ErrorTarget>,
) -> OneShotResult {
    OneShotResult {
        engine: EngineDescription {
            id: engine.into(),
            version: "1".into(),
            version_dirty: false,
            build_profile: String::new(),
        },
        benchmark_settings: None,
        harness_version: None,
        machine: None,
        workload: "clickbench".into(),
        configuration: configuration.into(),
        configuration_options: serde_json::Value::Null,
        error_target,
        query_variant: None,
        cold_first_run: true,
        engine_time_covers: None,
        query_time: None,
        cpu_and_memory_source: None,
        tables: vec![TableRecord {
            name: "hits".into(),
            rows: 10,
            loaded_in_this_run: true,
            load_seconds: Some(3.0),
            data_size_bytes: Some(100),
        }],
        queries: vec![QueryRecord {
            id: "1".into(),
            group_by_column_positions: Vec::new(),
            sql: Some("SELECT COUNT(*) FROM hits".into()),
            skipped: None,
            runs,
        }],
        cpu_frequency_governors: BTreeSet::new(),
        cpu_and_memory_over_time: None,
    }
}

#[test]
fn the_report_times_hot_runs_scores_against_the_truth_and_counts_misses() {
    let target = ErrorTarget {
        relative_error: 0.05,
        failure_probability: 0.05,
    };
    let mut results = vec![
        result(
            "duckdb",
            "exact",
            vec![
                run(4.0, 100.0, None),
                run(2.0, 100.0, None),
                run(2.2, 100.0, None),
            ],
            None,
        ),
        result(
            "pilotdb",
            "five-percent",
            vec![
                run(1.0, 101.0, Some(false)),
                run(0.5, 98.0, Some(false)),
                run(0.4, 90.0, Some(false)),
                run(0.6, 100.0, Some(true)),
            ],
            Some(target),
        ),
    ];
    results[1].engine_time_covers = Some("the driver's timer".into());
    let truth = ConfigurationName::parse("duckdb/exact").unwrap();
    let report = one_shot_report(&results, Some(&truth), std::slice::from_ref(&truth)).unwrap();
    let pilotdb = &report.rows[1];
    assert_eq!(pilotdb.configuration.to_string(), "pilotdb/five-percent");
    assert_eq!(
        pilotdb.engine_time_covers.as_deref(),
        Some("the driver's timer")
    );
    assert_eq!(pilotdb.first_run_wall_seconds, Some(2.0));
    assert_eq!(pilotdb.hot_min_wall_seconds, Some(1.4));
    assert_eq!(pilotdb.hot_median_wall_seconds, Some(1.5));
    assert_eq!(pilotdb.first_run_engine_seconds, Some(1.0));
    assert_eq!(pilotdb.hot_min_engine_seconds, Some(0.4));
    assert_eq!(pilotdb.hot_median_engine_seconds, Some(0.5));
    assert_eq!(pilotdb.hot_median_engine_cpu_seconds, Some(2.0));
    assert_eq!(pilotdb.hot_max_wall_seconds, Some(1.6));
    assert_eq!(pilotdb.hot_max_engine_seconds, Some(0.6));
    assert_eq!(pilotdb.hot_min_engine_cpu_seconds, Some(1.6));
    assert_eq!(pilotdb.hot_max_engine_cpu_seconds, Some(2.4));
    assert!((pilotdb.speedups[0].1.unwrap() - 3.1 / 1.5).abs() < 1e-12);
    assert!((pilotdb.max_relative_error.unwrap() - 0.1).abs() < 1e-12);
    assert_eq!(pilotdb.runs_over_target, Some(1));
    assert_eq!(pilotdb.runs_answered_exactly, Some(1));
    assert_eq!(pilotdb.target_relative_error, Some(0.05));
    let duckdb = &report.rows[0];
    assert_eq!(duckdb.max_relative_error, Some(0.0));
    assert_eq!(duckdb.runs_over_target, None);
    assert_eq!(duckdb.speedups[0].1, Some(1.0));

    let csv = report.summary_csv();
    assert!(
        csv.lines()
            .next()
            .unwrap()
            .contains("speedup_over_duckdb/exact"),
        "{csv}"
    );
    assert_eq!(csv.lines().count(), 3);
    assert!(csv.lines().next().unwrap().contains("engine_time_covers"));
    let markdown = report.summary_markdown();
    let table: Vec<&str> = markdown
        .lines()
        .skip_while(|line| !line.starts_with("| workload |"))
        .collect();
    assert_eq!(
        table[0],
        "| workload | engine/configuration | query | status | first run wall s | hot median wall s | hot median engine s | hot median query s | speedup over duckdb/exact | max relative error | runs over target | truth runs agree | answered exactly | hot median harness CPU s | hot median peak memory MiB |"
    );
    assert!(table[2..]
        .iter()
        .all(|row| row.matches(" | ").count() == table[0].matches(" | ").count()));
    assert!(markdown.contains("1/4 (target 0.05)"));
    assert!(markdown.contains("- pilotdb/five-percent: the driver's timer"));
    assert!(!markdown.contains("- duckdb/exact"));
    assert_eq!(
        report.tables_csv().lines().nth(1),
        Some("duckdb,exact,hits,10,3,100")
    );
}

#[test]
fn a_failed_query_and_an_unknown_truth_are_reported() {
    let mut failed = run(1.0, 1.0, None);
    failed.error = Some("timeout".into());
    failed.result = None;
    failed.engine_reported_seconds = None;
    let results = vec![result("clickhouse", "exact", vec![failed], None)];
    let report = one_shot_report(&results, None, &[]).unwrap();
    assert_eq!(report.rows[0].status, "failed: timeout");
    assert_eq!(report.rows[0].first_run_wall_seconds, None);
    assert_eq!(report.rows[0].first_run_engine_seconds, None);
    let missing = ConfigurationName::parse("duckdb/exact").unwrap();
    assert!(one_shot_report(&results, Some(&missing), &[]).is_err());
    assert!(ConfigurationName::parse("duckdb").is_err());
}

#[test]
fn a_null_or_text_where_the_truth_has_a_number_is_an_infinite_error() {
    let truth = table(vec![vec![n(7.0), t("2013-07-15")]]);
    let answer = table(vec![vec![ResultValue::Null, t("2013-07-15 00:00:00")]]);
    let comparison = compare_tables(&answer, &truth, &[]).unwrap();
    assert_eq!(comparison.max_relative_error, Some(f64::INFINITY));
    assert_eq!(comparison.differing_text_cells, 0);
    let answer = table(vec![vec![t("seven"), t("2013-07-16")]]);
    let comparison = compare_tables(&answer, &truth, &[]).unwrap();
    assert_eq!(comparison.max_relative_error, Some(f64::INFINITY));
    assert_eq!(comparison.differing_text_cells, 1);
}

#[test]
fn empty_results_compare_whatever_their_header() {
    let empty_without_header = ResultTable {
        columns: Vec::new(),
        rows: Vec::new(),
    };
    let empty = ResultTable {
        columns: vec!["k".into(), "c".into()],
        rows: Vec::new(),
    };
    let comparison = compare_tables(&empty_without_header, &empty, &[0]).unwrap();
    assert_eq!(comparison.compared_cells, 0);
    assert_eq!((comparison.missing_groups, comparison.extra_groups), (0, 0));
    let truth = table(vec![vec![n(1.0), n(5.0)], vec![n(2.0), n(6.0)]]);
    let comparison = compare_tables(&empty_without_header, &truth, &[0]).unwrap();
    assert_eq!((comparison.missing_groups, comparison.extra_groups), (2, 0));
}

#[test]
fn a_truth_whose_runs_differ_is_flagged_scores_nothing_and_one_run_gives_no_speedup() {
    let mut differing = run(2.0, 100.0, None);
    differing.result = Some(table(vec![vec![n(99.0)]]));
    let results = vec![
        result(
            "duckdb",
            "exact",
            vec![run(4.0, 100.0, None), differing, run(2.0, 100.0, None)],
            None,
        ),
        result("clickhouse", "exact", vec![run(1.0, 100.0, None)], None),
    ];
    let truth = ConfigurationName::parse("duckdb/exact").unwrap();
    let report = one_shot_report(&results, Some(&truth), std::slice::from_ref(&truth)).unwrap();
    assert_eq!(report.rows[0].truth_runs_agree, Some(false));
    assert_eq!(report.rows[1].truth_runs_agree, Some(false));
    assert_eq!(report.rows[1].max_relative_error, None);
    assert_eq!(report.rows[1].differing_text_cells, None);
    assert_eq!(report.rows[1].hot_median_wall_seconds, None);
    assert_eq!(report.rows[1].speedups[0].1, None);
    assert!(report
        .summary_csv()
        .lines()
        .next()
        .unwrap()
        .contains("truth_runs_agree"));
}

#[test]
fn csv_fields_with_commas_and_quotes_are_quoted() {
    let mut failed = run(1.0, 1.0, None);
    failed.error = Some("Code: 62, \"syntax\"".into());
    failed.result = None;
    let results = vec![result("clickhouse", "exact", vec![failed], None)];
    let csv = one_shot_report(&results, None, &[]).unwrap().summary_csv();
    let mut reader = csv::Reader::from_reader(csv.as_bytes());
    let record = reader.records().next().unwrap().unwrap();
    assert_eq!(&record[4], "failed: Code: 62, \"syntax\"");
}

#[test]
fn speedups_divide_wall_times_whatever_each_engine_reports() {
    let mut without_engine_time = run(1.0, 100.0, None);
    without_engine_time.engine_reported_seconds = None;
    let results = vec![
        result(
            "duckdb",
            "exact",
            vec![run(4.0, 100.0, None), run(2.0, 100.0, None)],
            None,
        ),
        result(
            "druid",
            "exact",
            vec![
                run(4.0, 100.0, None),
                without_engine_time,
                run(1.0, 100.0, None),
            ],
            None,
        ),
    ];
    let baseline = ConfigurationName::parse("duckdb/exact").unwrap();
    let report = one_shot_report(&results, None, std::slice::from_ref(&baseline)).unwrap();
    let druid = &report.rows[1];
    assert_eq!(druid.first_run_engine_seconds, Some(4.0));
    assert_eq!(druid.hot_min_engine_seconds, None);
    assert_eq!(druid.hot_median_engine_seconds, None);
    assert_eq!(druid.hot_median_wall_seconds, Some(2.0));
    assert_eq!(druid.speedups[0].1, Some(3.0 / 2.0));
}

#[test]
fn speedups_divide_each_configurations_query_time() {
    let mut duckdb = result(
        "duckdb",
        "exact",
        vec![run(4.0, 100.0, None), run(2.0, 100.0, None)],
        None,
    );
    duckdb.query_time = Some(QueryTime::EngineReported);
    let mut druid_run = run(9.0, 100.0, None);
    druid_run.engine_reported_seconds = None;
    druid_run.wall_seconds = 1.0;
    let druid = result(
        "druid",
        "exact",
        vec![run(4.0, 100.0, None), druid_run],
        None,
    );
    let baseline = ConfigurationName::parse("duckdb/exact").unwrap();
    let report = one_shot_report(&[duckdb, druid], None, std::slice::from_ref(&baseline)).unwrap();
    assert_eq!(report.rows[0].query_time, QueryTime::EngineReported);
    assert_eq!(report.rows[0].hot_median_query_seconds, Some(2.0));
    assert_eq!(report.rows[0].hot_median_wall_seconds, Some(3.0));
    assert_eq!(report.rows[1].query_time, QueryTime::HarnessWall);
    assert_eq!(report.rows[1].hot_median_query_seconds, Some(1.0));
    assert_eq!(report.rows[1].speedups[0].1, Some(2.0));
    let csv = report.summary_csv();
    let header: Vec<&str> = csv.lines().next().unwrap().split(',').collect();
    let column = |name: &str| header.iter().position(|field| *field == name).unwrap();
    let duckdb_row: Vec<&str> = csv.lines().nth(1).unwrap().split(',').collect();
    assert_eq!(duckdb_row[column("query_time")], "engine_reported");
    assert_eq!(duckdb_row[column("hot_median_query_seconds")], "2");
    assert!(report
        .summary_markdown()
        .contains("- duckdb/exact: the time the engine reports"));
    let mut below_the_timer = report_input_with_zero();
    below_the_timer[0].query_time = Some(QueryTime::EngineReported);
    let report = one_shot_report(&below_the_timer, None, std::slice::from_ref(&baseline)).unwrap();
    assert_eq!(report.rows[0].hot_median_query_seconds, Some(0.0));
    assert_eq!(report.rows[0].speedups[0].1, None);
    assert_eq!(report.rows[1].speedups[0].1, None);
}

fn report_input_with_zero() -> Vec<OneShotResult> {
    let mut zero = run(0.0, 100.0, None);
    zero.wall_seconds = 0.1;
    vec![
        result("duckdb", "exact", vec![run(4.0, 100.0, None), zero], None),
        result(
            "druid",
            "exact",
            vec![run(4.0, 100.0, None), run(1.0, 100.0, None)],
            None,
        ),
    ]
}

const SUMMARY_COLUMNS_BEFORE_HARNESS_CPU: [&str; 24] = [
    "workload",
    "engine",
    "configuration",
    "query",
    "status",
    "runs",
    "first_run_cold",
    "engine_time_covers",
    "first_run_wall_seconds",
    "hot_min_wall_seconds",
    "hot_median_wall_seconds",
    "first_run_engine_seconds",
    "hot_min_engine_seconds",
    "hot_median_engine_seconds",
    "hot_median_engine_cpu_seconds",
    "target_relative_error",
    "max_relative_error",
    "median_max_relative_error",
    "runs_over_target",
    "max_missing_groups",
    "max_extra_groups",
    "differing_text_cells",
    "truth_runs_agree",
    "runs_answered_exactly",
];

#[test]
fn harness_cpu_and_peak_memory_are_reported_after_the_existing_columns() {
    let mut runs = vec![
        run(4.0, 100.0, None),
        run(2.0, 100.0, None),
        run(3.0, 100.0, None),
        run(1.0, 100.0, None),
    ];
    for (run, (cpu, memory)) in
        runs.iter_mut()
            .zip([(8.0, 400), (2.0, 100), (6.0, 300), (4.0, 200)])
    {
        run.harness_cpu_seconds = Some(cpu);
        run.run_peak_memory_bytes = Some(memory);
    }
    let mut measured = result("duckdb", "exact", runs, None);
    measured.cpu_and_memory_source = Some("the processes of each run".into());
    let unmeasured = result("clickhouse", "exact", vec![run(1.0, 100.0, None)], None);
    let mut remote_runs = vec![run(1.0, 100.0, None), run(1.0, 100.0, None)];
    for (run, peak) in remote_runs.iter_mut().zip([7_000, 9_000]) {
        run.memory_peak_since_group_started_bytes = Some(peak);
    }
    let remote = result("druid", "exact", remote_runs, None);
    let report = one_shot_report(&[measured, unmeasured, remote], None, &[]).unwrap();
    let row = &report.rows[0];
    assert_eq!(row.first_run_harness_cpu_seconds, Some(8.0));
    assert_eq!(
        (
            row.hot_min_harness_cpu_seconds,
            row.hot_median_harness_cpu_seconds,
            row.hot_max_harness_cpu_seconds
        ),
        (Some(2.0), Some(4.0), Some(6.0))
    );
    assert_eq!(row.first_run_peak_memory_bytes, Some(400.0));
    assert_eq!(
        (
            row.hot_min_peak_memory_bytes,
            row.hot_median_peak_memory_bytes,
            row.hot_max_peak_memory_bytes
        ),
        (Some(100.0), Some(200.0), Some(300.0))
    );

    let csv = report.summary_csv();
    let mut reader = csv::Reader::from_reader(csv.as_bytes());
    let header: Vec<String> = reader.headers().unwrap().iter().map(String::from).collect();
    assert_eq!(
        header[..SUMMARY_COLUMNS_BEFORE_HARNESS_CPU.len()],
        SUMMARY_COLUMNS_BEFORE_HARNESS_CPU
    );
    let records: Vec<csv::StringRecord> = reader.records().map(Result::unwrap).collect();
    let field = |record: usize, name: &str| {
        let column = header.iter().position(|known| known == name).unwrap();
        records[record][column].to_string()
    };
    assert_eq!(
        field(0, "cpu_and_memory_source"),
        "the processes of each run"
    );
    assert_eq!(field(0, "hot_median_harness_cpu_seconds"), "4");
    assert_eq!(field(0, "hot_max_peak_memory_bytes"), "300");
    for name in [
        "cpu_and_memory_source",
        "first_run_harness_cpu_seconds",
        "hot_min_harness_cpu_seconds",
        "hot_median_harness_cpu_seconds",
        "hot_max_harness_cpu_seconds",
        "first_run_peak_memory_bytes",
        "hot_min_peak_memory_bytes",
        "hot_median_peak_memory_bytes",
        "hot_max_peak_memory_bytes",
        "memory_peak_since_group_started_bytes",
    ] {
        assert_eq!(field(1, name), "", "{name}");
    }
    assert_eq!(field(0, "memory_peak_since_group_started_bytes"), "");
    assert_eq!(field(2, "memory_peak_since_group_started_bytes"), "9000");
    assert_eq!(field(2, "hot_median_peak_memory_bytes"), "");
    assert_eq!(
        header[header.len() - 9..],
        [
            "hot_max_wall_seconds",
            "hot_max_engine_seconds",
            "hot_min_engine_cpu_seconds",
            "hot_max_engine_cpu_seconds",
            "query_time",
            "first_run_query_seconds",
            "hot_min_query_seconds",
            "hot_median_query_seconds",
            "hot_max_query_seconds"
        ]
    );
    assert_eq!(field(0, "hot_max_wall_seconds"), "4");
    assert_eq!(field(0, "hot_max_engine_cpu_seconds"), "12");

    let markdown = report.summary_markdown();
    assert!(markdown.contains("- duckdb/exact: the processes of each run"));
    assert!(!markdown.contains("- clickhouse/exact:"));
}
