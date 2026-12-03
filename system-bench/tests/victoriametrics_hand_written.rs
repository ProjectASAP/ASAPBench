//! The hand-written VictoriaMetrics variant without a server: the generator
//! (`scripts/victoriametrics-hand-written.py`, run with `python3`) writes the
//! committed fixtures for the showcase suites, the adapter reads them, refuses
//! malformed files, and renders the configs it loads.

use std::path::{Path, PathBuf};

use aqpbm_core::harness::engine::WorkloadSpec;
use serde_json::{json, Value};
use system_bench::engines_external::victoriametrics_hand_written::{
    is_hand_written, last_evaluation, loaded_rules, HandWritten, VmalertMetrics,
};

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..")
}

fn fixtures(suite: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/hand-written/victoriametrics")
        .join(suite)
}

fn suite_workload(suite: &str, name: &str) -> WorkloadSpec {
    let path = repo().join(format!("suites/{suite}/{name}.workload.json"));
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn fixture_text(suite: &str, name: &str) -> String {
    std::fs::read_to_string(fixtures(suite).join(format!("{name}.plan.json"))).unwrap()
}

const WORKLOADS: [&str; 8] = [
    "avg_quantile",
    "count",
    "joint",
    "max",
    "quantile",
    "quantile_rank",
    "sum_over_time",
    "sum_rate",
];

#[test]
fn the_generator_writes_the_fixtures() {
    for suite in ["showcase-1m", "showcase-1h"] {
        let run = std::env::temp_dir().join(format!(
            "victoriametrics-hand-written-{}-{suite}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&run);
        std::fs::create_dir_all(run.join("workloads")).unwrap();
        for name in WORKLOADS {
            std::fs::copy(
                repo().join(format!("suites/{suite}/{name}.workload.json")),
                run.join(format!("workloads/{name}.json")),
            )
            .unwrap();
        }
        let out = std::process::Command::new("python3")
            .arg(repo().join("scripts/victoriametrics-hand-written.py"))
            .arg(&run)
            .output()
            .expect("python3 runs");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let variant = run.join("plans/victoriametrics.hand-written");
        for name in WORKLOADS {
            let written =
                std::fs::read_to_string(variant.join(format!("{name}.plan.json"))).unwrap();
            assert_eq!(written, fixture_text(suite, name), "{suite}/{name}");
        }
        let native: Value = serde_json::from_str(
            &std::fs::read_to_string(run.join("plans/victoriametrics.native/variant.json"))
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            native,
            json!({"substitutions_allowed": true, "plans": false, "run_by_default": false})
        );
        std::fs::remove_dir_all(&run).unwrap();
    }
}

#[test]
fn every_fixture_reads_and_answers_its_workload() {
    for suite in ["showcase-1m", "showcase-1h"] {
        for name in WORKLOADS {
            let text = fixture_text(suite, name);
            assert!(is_hand_written(&text));
            let spec = HandWritten::from_json(&text).unwrap();
            spec.check_workload(&suite_workload(suite, name))
                .unwrap_or_else(|e| panic!("{suite}/{name}: {e}"));
            // One stream aggregation or one rule per query, nothing shared.
            assert_eq!(
                spec.stream_aggregations.len() + spec.recording_rules.len(),
                spec.queries.len(),
                "{suite}/{name}"
            );
        }
    }
    // A planner plan file is not a hand-written one.
    let plan = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join(
        "tests/fixtures/plans/public/max__1m_1hz_10s.victoriametrics.equivalent-only.plan.json",
    ))
    .unwrap();
    assert!(!is_hand_written(&plan));
}

#[test]
fn the_showcase_rules_per_query() {
    let rules = |suite: &str, name: &str| -> Vec<String> {
        let spec = HandWritten::from_json(&fixture_text(suite, name)).unwrap();
        spec.queries
            .iter()
            .map(|q| format!("{} -> {}", q.precompute, q.expr))
            .collect()
    };
    assert_eq!(
        rules("showcase-1m", "sum_over_time"),
        ["stream aggregation -> sum_over_time(latency:10s_by_job_sum_samples[60s] offset -4500ms)"]
    );
    assert_eq!(
        rules("showcase-1m", "count"),
        ["stream aggregation -> sum_over_time(latency:10s_by_job_count_samples[60s] offset -4500ms)"]
    );
    assert_eq!(
        rules("showcase-1h", "max"),
        ["stream aggregation -> max_over_time(latency:60s_max[3600s] offset -29500ms)"]
    );
    assert_eq!(
        rules("showcase-1m", "sum_rate"),
        ["recording rule -> last_over_time(job:requests_total:sum_rate_1m_q1[10s])"]
    );
    assert_eq!(
        rules("showcase-1m", "joint"),
        [
            "recording rule -> last_over_time(series:latency:quantile_over_time_0_99_1m_q1[10s])",
            "recording rule -> last_over_time(series:latency:quantile_over_time_0_5_1m_q2[10s])",
            "recording rule -> last_over_time(job:latency:avg_quantile_over_time_0_9_1m_q3[10s])",
            "stream aggregation -> max_over_time(latency:10s_max[60s] offset -4500ms)",
            "recording rule -> last_over_time(job:requests_total:sum_rate_1m_q5[10s])",
        ]
    );
}

#[test]
fn the_configs_it_loads() {
    let spec = HandWritten::from_json(&fixture_text("showcase-1m", "joint")).unwrap();
    assert_eq!(
        spec.stream_aggregation_config(Some("install-1-0")),
        "- match: 'latency'\n  name: 'install-1-0'\n  interval: 10s\n  outputs: [max]\n  \
         enable_windows: true\n  ignore_first_intervals: 0\n  flush_on_shutdown: false\n"
    );
    let rules = spec.rules_yaml(Some("install-1-0"));
    assert!(rules.starts_with(
        "groups:\n  - name: 'install-1-0-joint-q1'\n    interval: 10s\n    eval_alignment: true\n    \
         eval_delay: 0s\n    rules:\n      - record: 'series:latency:quantile_over_time_0_99_1m_q1'\n        \
         expr: 'quantile_over_time(0.99, latency[1m])'\n"
    ), "{rules}");
    assert_eq!(rules.matches("- name:").count(), 4);
    assert_eq!(spec.longest_counter_range_ms(), Some(60_000));
    let spec = HandWritten::from_json(&fixture_text("showcase-1m", "max")).unwrap();
    assert_eq!(spec.rules_yaml(None), "groups: []\n");
    assert_eq!(spec.longest_counter_range_ms(), None);
    assert_eq!(spec.recorded_series(), ["latency:10s_max"]);
}

#[test]
fn malformed_files_are_refused() {
    let base: Value = serde_json::from_str(&fixture_text("showcase-1m", "joint")).unwrap();
    let refused = |change: &dyn Fn(&mut Value), needle: &str| {
        let mut file = base.clone();
        change(&mut file["victoriametrics_hand_written"]);
        let error = HandWritten::from_json(&file.to_string()).unwrap_err();
        assert!(error.contains(needle), "{error} does not contain {needle}");
    };
    refused(&|s| s["extra"] = json!(1), "unknown field");
    refused(
        &|s| s["stream_aggregations"][0]["outputs"] = json!(["histogram_bucket"]),
        "unknown stream output",
    );
    refused(
        &|s| s["stream_aggregations"][0]["interval_ms"] = json!(7_000),
        "dividing a day",
    );
    refused(
        &|s| s["recording_rules"][1]["record"] = s["recording_rules"][0]["record"].clone(),
        "two writers",
    );
    refused(
        &|s| s["recording_rules"][1]["group"] = s["recording_rules"][0]["group"].clone(),
        "two rules in the group",
    );
    refused(
        &|s| s["recording_rules"][0]["interval_ms"] = json!(1_500),
        "whole seconds",
    );
    refused(
        &|s| s["recording_rules"][0]["query"] = json!("q9"),
        "unknown query",
    );
    refused(
        &|s| s["queries"][0]["time_step_ms"] = json!(0),
        "time_step_ms 0",
    );

    let spec = HandWritten::from_json(&base.to_string()).unwrap();
    let workload = suite_workload("showcase-1m", "joint");
    let mut fewer = workload.clone();
    fewer.queries.pop();
    assert!(spec.check_workload(&fewer).unwrap_err().contains("has 4"));
    let mut other_text = workload.clone();
    other_text.queries[0].texts[0].text = "max_over_time(latency[1m])".into();
    assert!(spec
        .check_workload(&other_text)
        .unwrap_err()
        .contains("is not workload query q1"));
    // The 1h file does not answer the 1m workload.
    let hour = HandWritten::from_json(&fixture_text("showcase-1h", "joint")).unwrap();
    assert!(hour.check_workload(&workload).is_err());
}

#[test]
fn vmalert_answers_it_reads() {
    let rules = r#"{"status":"success","data":{"groups":[{"name":"install-1-0-joint-q1","id":"44",
        "rules":[{"name":"series:latency:quantile_over_time_0_99_1m_q1","id":"69","group_id":"44"}]}]}}"#;
    let wanted = [(
        "install-1-0-joint-q1".to_string(),
        "series:latency:quantile_over_time_0_99_1m_q1".to_string(),
        10_000,
    )];
    let loaded = loaded_rules(rules, &wanted).unwrap().unwrap();
    assert_eq!(
        (loaded[0].group_id.as_str(), loaded[0].rule_id.as_str()),
        ("44", "69")
    );
    let missing = [("install-1-1-joint-q1".to_string(), "x".to_string(), 10_000)];
    assert_eq!(loaded_rules(rules, &missing).unwrap(), None);

    let rule = r#"{"name":"r","updates":[{"time":"2026-12-03T07:24:20.241503191Z","at":"2026-12-03T07:24:20Z","error":null,"samples":1},
        {"at":"2026-12-03T07:24:10Z","error":null}]}"#;
    assert_eq!(
        last_evaluation(rule).unwrap(),
        Some((1_796_282_660_000, None))
    );
    let failed = r#"{"updates":[{"at":"2026-12-03T07:24:20Z","error":"bad query"}]}"#;
    assert_eq!(
        last_evaluation(failed).unwrap(),
        Some((1_796_282_660_000, Some("\"bad query\"".into())))
    );
    assert_eq!(last_evaluation(r#"{"updates":[]}"#).unwrap(), None);

    let metrics = VmalertMetrics::parse(
        "# HELP x\nvmalert_config_last_reload_total 3\nvmalert_config_last_reload_errors_total 1\n\
         vmalert_remotewrite_total 10\nvmalert_remotewrite_sent_rows_total 9\n\
         vmalert_remotewrite_dropped_rows_total 1\nvmalert_remotewrite_errors_total 0\n\
         vmalert_remotewrite_sent_rows_count 4\n",
    );
    assert_eq!(
        metrics,
        VmalertMetrics {
            reloads: 3,
            reload_errors: 1,
            rows_queued: 10,
            rows_sent: 9,
            rows_dropped: 1,
            write_errors: 0,
        }
    );
}
