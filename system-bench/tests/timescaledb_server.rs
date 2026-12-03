//! The TimescaleDB adapter without a server: which query texts and variants
//! it runs, and the SQL it writes. The answers on a real server are in
//! `timescaledb_conformance.rs`.

use std::path::PathBuf;

use aqpbm_core::harness::engine::{QueryLanguage, QueryText, WorkloadQuery, WorkloadSpec};
use system_bench::engines_external::timescaledb_server::{
    parse_query, plan_queries, Aggregation, Mode, Placement, QuantileMethod, RangeFunction,
    RangeQuery, VARIANTS,
};
use system_bench::registry::{self, PeriodicQueries};

fn workload(texts: &[(&str, u64, u64)]) -> WorkloadSpec {
    WorkloadSpec::periodic(
        "w".into(),
        texts
            .iter()
            .enumerate()
            .map(|(i, (text, window_ms, interval_ms))| WorkloadQuery {
                id: format!("q{i}"),
                texts: vec![QueryText {
                    language: QueryLanguage::PromQl,
                    text: text.to_string(),
                    dialect: None,
                }],
                window_ms: *window_ms,
                evaluation_interval_ms: *interval_ms,
                truth: None,
                threshold: None,
                unit: None,
                accuracy_metric: None,
            })
            .collect(),
        vec![],
    )
}

#[test]
fn every_showcase_query_parses() {
    let suites = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../suites");
    let mut parsed = 0;
    for suite in ["showcase-1m", "showcase-1h"] {
        for entry in std::fs::read_dir(suites.join(suite)).unwrap() {
            let path = entry.unwrap().path();
            if !path.to_string_lossy().ends_with(".workload.json") {
                continue;
            }
            let spec: WorkloadSpec =
                serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            for mode in VARIANTS.iter().map(|(_, mode)| *mode) {
                let (queries, _) = plan_queries(&spec, mode, "s")
                    .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
                parsed += queries.len();
            }
        }
    }
    assert_eq!(parsed, 2 * 12 * 6);
}

#[test]
fn the_subset_parses_to_its_parts() {
    assert_eq!(
        parse_query("sum by (job) (rate(requests_total[1m]))").unwrap(),
        RangeQuery {
            aggregation: Some((Aggregation::Sum, vec!["job".into()])),
            function: RangeFunction::Rate,
            metric: "requests_total".into(),
            range_ms: 60_000,
        }
    );
    assert_eq!(
        parse_query(" quantile_over_time( 0.99 , latency [1h30m] ) ").unwrap(),
        RangeQuery {
            aggregation: None,
            function: RangeFunction::QuantileOverTime(0.99),
            metric: "latency".into(),
            range_ms: 5_400_000,
        }
    );
    assert_eq!(
        parse_query("count(max_over_time(latency[10s]))")
            .unwrap()
            .aggregation,
        Some((Aggregation::Count, vec![]))
    );
}

#[test]
fn texts_outside_the_subset_are_refused() {
    for text in [
        "sum without (job) (rate(requests_total[1m]))",
        "rate(requests_total{job=\"a\"}[1m])",
        "rate(requests_total[1m] offset 1m)",
        "stddev_over_time(latency[1m])",
        "quantile_over_time(1.5, latency[1m])",
        "latency",
        "sum by (job) (latency)",
        "rate(requests_total[1m]) * 2",
        "sum(sum by (job) (rate(requests_total[1m])))",
    ] {
        assert!(parse_query(text).is_err(), "{text}");
    }
}

#[test]
fn a_range_other_than_the_window_is_refused() {
    let error = plan_queries(
        &workload(&[("max_over_time(latency[1m])", 120_000, 10_000)]),
        Mode::of_variant("timescaledb.hypertable").unwrap(),
        "s",
    )
    .unwrap_err();
    assert!(error.0.contains("window"), "{error}");
}

#[test]
fn variant_names_pick_the_mode() {
    assert_eq!(
        Mode::of_variant("timescaledb.continuous-aggregate.tdigest").unwrap(),
        Mode {
            placement: Placement::ContinuousAggregate,
            quantile: QuantileMethod::TDigest,
        }
    );
    assert!(Mode::of_variant("clickhouse.equivalent-only").is_err());
}

#[test]
fn continuous_aggregates_bucket_by_the_gcd_and_stay_left_open() {
    let (queries, labels) = plan_queries(
        &workload(&[
            ("sum by (job) (sum_over_time(latency[1m]))", 60_000, 10_000),
            ("quantile_over_time(0.9, latency[90s])", 90_000, 60_000),
        ]),
        Mode::of_variant("timescaledb.continuous-aggregate").unwrap(),
        "s",
    )
    .unwrap();
    assert_eq!(labels["latency"], vec!["job".to_string()]);
    assert_eq!(queries[0].continuous_aggregate.as_ref().unwrap().1, 10_000);
    assert_eq!(queries[1].continuous_aggregate.as_ref().unwrap().1, 30_000);
    let definition = queries[0].continuous_aggregate_sql().unwrap();
    assert!(
        definition.contains("\"offset\" => INTERVAL '1 microsecond'")
            && definition.contains("materialized_only = true"),
        "{definition}"
    );
    let sql = queries[0].sql(120_000);
    assert!(
        sql.contains("bucket > to_timestamp(60.000) AND bucket <= to_timestamp(120.000)"),
        "{sql}"
    );
    let raw = plan_queries(
        &workload(&[("max_over_time(latency[1m])", 60_000, 10_000)]),
        Mode::of_variant("timescaledb.hypertable").unwrap(),
        "s",
    )
    .unwrap()
    .0;
    assert!(raw[0]
        .sql(120_000)
        .contains("ts > to_timestamp(60.000) AND ts <= to_timestamp(120.000)"));
}

#[test]
fn postgresql_runs_periodic_queries() {
    assert!(registry::names::<PeriodicQueries>().contains(&"postgresql"));
}
