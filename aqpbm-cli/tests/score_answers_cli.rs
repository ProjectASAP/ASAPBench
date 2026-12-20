use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::{json, Value};

fn scratch(name: &str) -> PathBuf {
    let directory =
        std::env::temp_dir().join(format!("score-answers-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).unwrap();
    directory
}

fn write(path: &Path, value: &Value) {
    std::fs::write(path, serde_json::to_string(value).unwrap()).unwrap();
}

fn read(path: &Path) -> Value {
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn workload() -> Value {
    json!({
        "name": "test",
        "start_ms": 1767225600000i64,
        "duration_ms": 30000,
        "seed": 1,
        "metrics": [{
            "name": "src_ip",
            "sample_interval_ms": 10,
            "max_distinct_per_evaluation": 1000,
            "floor": true,
            "series": [{
                "labels": {"vm": "instance1"},
                "baseline": {"kind": "zipf", "skewness": 1.1, "population_size": 200, "seed": 2}
            }]
        }],
        "queries": [
            {"id": "distinct_10s", "texts": [{"language": "PromQl", "text": "distinct_over_time(src_ip{vm=\"instance1\"}[10s])"}],
             "window_ms": 10000, "evaluation_interval_ms": 5000, "threshold": 300, "unit": "addresses"}
        ]
    })
}

fn answers(values: &[(i64, f64)]) -> Value {
    let answers: Vec<Value> = values
        .iter()
        .map(|&(time, value)| json!({"time": time, "series": {"vm": "instance1"}, "value": value}))
        .collect();
    json!({
        "schema_version": 1,
        "use_case": "test",
        "system": "some system",
        "queries": [
            {"id": "distinct_10s", "answers": answers},
            {"id": "not_planned", "unsupported": "no plan"}
        ]
    })
}

fn approxbench(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_approxbench"))
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn score_answers_scores_each_answer_against_the_exact_run_and_keeps_the_rest_of_the_file() {
    let root = scratch("scores");
    let path = |name: &str| root.join(name).display().to_string();
    write(&root.join("workload.json"), &workload());
    write(
        &root.join("exact.json"),
        &answers(&[(1767225610000, 100.0), (1767225615000, 50.0)]),
    );
    write(
        &root.join("answers.json"),
        &answers(&[(1767225610000, 110.0), (1767225615000, 50.0)]),
    );
    let output = approxbench(&[
        "system-bench",
        "score-answers",
        "--workload",
        &path("workload.json"),
        "--answers",
        &path("answers.json"),
        "--exact",
        &path("exact.json"),
        "--output",
        &path("scored.json"),
    ]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let scored = read(&root.join("scored.json"));
    assert_eq!(scored["system"], "some system");
    assert_eq!(
        scored["queries"][1],
        json!({"id": "not_planned", "unsupported": "no plan"})
    );
    let query = &scored["queries"][0];
    let relative: Vec<f64> = query["answers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|answer| answer["exact_plan"]["relative_error"].as_f64().unwrap())
        .collect();
    assert_eq!(relative.len(), 2);
    assert!((relative[0] - 0.1).abs() < 1e-12, "{relative:?}");
    assert_eq!(relative[1], 0.0);
    assert!(query.get("computed_truth").is_some());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn score_answers_needs_the_exact_run() {
    let output = approxbench(&[
        "system-bench",
        "score-answers",
        "--workload",
        "workload.json",
        "--answers",
        "answers.json",
        "--output",
        "scored.json",
    ]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("--exact"));
}

#[cfg(not(feature = "planeval"))]
#[test]
fn plan_in_process_without_the_planeval_feature_gives_the_build_command() {
    let output = approxbench(&[
        "system-bench",
        "plan-in-process",
        "--workload",
        "workload.json",
        "--output",
        "out.json",
    ]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr)
        .contains("cargo build --release -p aqpbm-cli --features planeval"));
}

#[cfg(not(feature = "sketch-bench"))]
#[test]
fn sketch_bench_run_without_the_sketch_libraries_gives_the_build_command() {
    for args in [
        &["sketch-bench", "list"][..],
        &[
            "sketch-bench",
            "run",
            "--variant",
            "count-min-sketch",
            "--library",
            "sketchlib-rust",
        ][..],
    ] {
        let output = approxbench(args);
        assert!(!output.status.success());
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("cargo build --release -p aqpbm-cli")
        );
    }
}

#[cfg(feature = "planeval")]
#[test]
fn score_answers_scores_a_plan_in_process_run_as_plan_in_process_does_with_exact() {
    let root = scratch("in-process");
    let path = |name: &str| root.join(name).display().to_string();
    write(&root.join("workload.json"), &workload());
    let run = |extra: &[&str], out: &str| {
        let mut args = vec![
            "system-bench",
            "plan-in-process",
            "--runs",
            "1",
            "--warmup-runs",
            "0",
        ];
        args.extend_from_slice(extra);
        let workload = path("workload.json");
        let output = path(out);
        args.extend_from_slice(&["--workload", &workload, "--output", &output]);
        let result = approxbench(&args);
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        read(&root.join(out))
    };
    run(&[], "exact.json");
    let exact = path("exact.json");
    let scored_in_process = run(&["--exact", &exact], "exact-scored.json");
    let output = approxbench(&[
        "system-bench",
        "score-answers",
        "--workload",
        &path("workload.json"),
        "--answers",
        &exact,
        "--exact",
        &exact,
        "--output",
        &path("scored.json"),
    ]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let scored = read(&root.join("scored.json"));
    let query = &scored["queries"][0];
    assert!(!query["answers"].as_array().unwrap().is_empty());
    assert_eq!(query["answers"], scored_in_process["queries"][0]["answers"]);
    assert_eq!(
        query["computed_truth"],
        scored_in_process["queries"][0]["computed_truth"]
    );
    let _ = std::fs::remove_dir_all(&root);
}
