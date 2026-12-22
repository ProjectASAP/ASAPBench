//! The hand-written ClickHouse deployment file (`scripts/clickhouse_baselines.py`
//! writes one per workload and baseline variant), as the `clickhouse` engine
//! reads it. No server needed.

use aqpbm_core::harness::engine::{QueryLanguage, QueryText, WorkloadQuery, WorkloadSpec};
use serde_json::json;
use system_bench::engines_external::clickhouse_hand_written::{read, HandWrittenDeployment};

fn workload(texts: &[&str]) -> WorkloadSpec {
    WorkloadSpec::periodic(
        "w".into(),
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
                window_ms: 60_000,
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

fn file(label_columns: &[&str], approximation: Option<&str>) -> serde_json::Value {
    json!({"clickhouse_hand_written": {
        "sources": [{"metric": "latency", "table": "src_latency", "label_columns": label_columns}],
        "statements": [
            "CREATE TABLE src_latency (ts DateTime64(3, 'UTC'), value Float64, `job` LowCardinality(String)) ENGINE = Null",
            "CREATE TABLE q1_state (window_end_ms Int64, `job` LowCardinality(String), state AggregateFunction(sum, Float64)) ENGINE = AggregatingMergeTree ORDER BY (window_end_ms, `job`)",
            "CREATE MATERIALIZED VIEW q1_view TO q1_state AS SELECT 1"
        ],
        "stored_tables": ["q1_state"],
        "queries": [{
            "query_text": "sum by (job) (sum_over_time(latency[1m]))",
            "rule": "sum by of sum_over_time / hand-mv",
            "sql": "SELECT `job`, sumMerge(state) AS value FROM q1_state GROUP BY `job`",
            "step_ms": 10000,
            "approximation": approximation
        }],
        "notes": ["the raw table is Null"]
    }})
}

fn deployment(value: serde_json::Value) -> HandWrittenDeployment {
    read(&value.to_string())
        .expect("reads")
        .expect("a hand-written file")
}

#[test]
fn a_planner_plan_file_is_not_hand_written() {
    assert!(read(r#"{"wire_version": 15, "nodes": []}"#)
        .expect("reads")
        .is_none());
}

#[test]
fn reads_sources_statements_queries_and_steps() {
    let deployment = deployment(file(&["job"], None));
    let checked = deployment
        .check(&workload(&["sum by (job) (sum_over_time(latency[1m]))"]))
        .expect("matches the workload");
    assert_eq!(checked.query_ids, vec!["q1".to_string()]);
    assert_eq!(checked.steps_ms, vec![10_000]);
    assert_eq!(deployment.sources()[0].table, "src_latency");
    assert_eq!(
        deployment.sources()[0].label_columns,
        vec!["job".to_string()]
    );
    assert_eq!(deployment.statements().len(), 3);
    assert_eq!(deployment.stored_tables(), &["q1_state".to_string()]);
    assert!(deployment.approximations().is_empty());
    assert!(deployment.script().contains("sumMerge(state)"));
}

#[test]
fn an_approximation_is_reported_as_a_substitution() {
    let deployment = deployment(file(&["job"], Some("quantileTDigest(0.99): t-digest")));
    assert_eq!(
        deployment.approximations(),
        vec![
            "query 1 (sum by of sum_over_time / hand-mv): quantileTDigest(0.99): t-digest"
                .to_string()
        ]
    );
}

#[test]
fn refuses_a_query_text_that_is_not_the_workloads() {
    let error = deployment(file(&["job"], None))
        .check(&workload(&["max_over_time(latency[1m])"]))
        .unwrap_err();
    assert!(error.contains("max_over_time(latency[1m])"), "{error}");
}

#[test]
fn refuses_a_different_number_of_queries() {
    let error = deployment(file(&["job"], None))
        .check(&workload(&[
            "sum by (job) (sum_over_time(latency[1m]))",
            "max_over_time(latency[1m])",
        ]))
        .unwrap_err();
    assert!(
        error.contains("1 queries") && error.contains("2"),
        "{error}"
    );
}

#[test]
fn refuses_a_label_named_like_a_sample_column() {
    let error = deployment(file(&["value"], None))
        .check(&workload(&["sum by (job) (sum_over_time(latency[1m]))"]))
        .unwrap_err();
    assert!(error.contains("ts or value"), "{error}");
}

#[test]
fn refuses_a_zero_step_and_unknown_fields() {
    let mut zero = file(&["job"], None);
    zero["clickhouse_hand_written"]["queries"][0]["step_ms"] = json!(0);
    assert!(deployment(zero)
        .check(&workload(&["sum by (job) (sum_over_time(latency[1m]))"]))
        .is_err());
    let mut unknown = file(&["job"], None);
    unknown["clickhouse_hand_written"]["extra"] = json!(1);
    assert!(read(&unknown.to_string()).is_err());
}
