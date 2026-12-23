use std::process::Command;

fn scratch(name: &str) -> std::path::PathBuf {
    let directory =
        std::env::temp_dir().join(format!("derive-schedule-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).unwrap();
    directory
}

fn write_schedule(root: &std::path::Path) {
    std::fs::write(
        root.join("q.jsonl"),
        concat!(
            r#"{"id":"every","kind":"instant","texts":[{"language":"PromQl","text":"up"}]}"#,
            "\n",
            r#"{"id":"some","kind":"range","texts":[{"language":"PromQl","text":"rate(x[1m])"}]}"#,
            "\n"
        ),
    )
    .unwrap();
    let mut lines = String::new();
    for t in (0..20).map(|k| 10_000 + k * 1000) {
        lines += &format!(r#"{{"send_ms":{t},"query":"every","class":"rule","time_ms":{t}}}"#);
        lines += "\n";
        if t % 3000 != 0 {
            lines += &format!(
                r#"{{"send_ms":{t},"query":"some","start_ms":{},"end_ms":{},"step_ms":500}}"#,
                t - 5000,
                t - 100
            );
            lines += "\n";
        }
    }
    std::fs::write(root.join("r.jsonl"), lines).unwrap();
}

fn derive(root: &std::path::Path, extra: &[&str]) -> serde_json::Value {
    let root_text = root.display().to_string();
    let file = |name: &str| root.join(name).display().to_string();
    let output = Command::new(env!("CARGO_BIN_EXE_asapbench"))
        .args([
            "system-bench",
            "derive-schedule",
            "--queries",
            &file("q.jsonl"),
            "--requests",
            &file("r.jsonl"),
            "--data-root",
            &root_text,
            "--output",
            &file("s.yaml"),
        ])
        .args(extra)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn derives_a_query_schedule_that_expands_to_the_same_requests() {
    let root = scratch("exact");
    write_schedule(&root);
    let report = derive(&root, &["--non-repetitive-file", "more/requests.jsonl"]);
    assert_eq!(report["identical"], true, "{report}");
    assert_eq!(report["repetitive_queries"], 1);
    assert_eq!(report["repetitive_requests"], 20);
    assert_eq!(report["non_repetitive_requests"], 14);
    let yaml = std::fs::read_to_string(root.join("s.yaml")).unwrap();
    assert!(yaml.contains("from_file: more/requests.jsonl"), "{yaml}");
    assert!(root.join("more/requests.jsonl").exists());
}

#[test]
fn a_tolerant_derivation_reports_how_many_requests_changed() {
    let root = scratch("tolerant");
    write_schedule(&root);
    let report = derive(&root, &["--regular", "tolerant", "--regular-share", "0.6"]);
    assert_eq!(report["identical"], false, "{report}");
    assert!(report["differing_requests"].as_u64().unwrap() > 0);
    assert_eq!(report["repetitive_queries"], 2);
}

fn describe(
    workload: &std::path::Path,
    root: &std::path::Path,
    limit: &str,
) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_asapbench"))
        .args(["--benchmark-setting", limit])
        .args(["system-bench", "describe-schedule", "--workload"])
        .arg(workload)
        .arg("--data-root")
        .arg(root)
        .arg("--output")
        .arg(std::env::temp_dir().join(format!("described-{}.json", std::process::id())))
        .output()
        .unwrap()
}

#[test]
fn a_workload_without_queries_can_be_described() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../workloads/cpu-usage");
    let described = describe(
        &root.join("cpu-usage.json"),
        &root,
        "max_schedule_requests=100",
    );
    assert!(
        described.status.success(),
        "{}",
        String::from_utf8_lossy(&described.stderr)
    );
}

#[test]
fn the_request_limit_counts_single_requests_and_those_of_a_file() {
    let root = scratch("limit");
    std::fs::write(
        root.join("w.json"),
        r#"{"name":"w","schedule":{"query_schedule":"s.yaml"}}"#,
    )
    .unwrap();
    std::fs::write(
        root.join("more.jsonl"),
        "{\"query\":\"up\",\"offset_ms\":0}\n",
    )
    .unwrap();
    std::fs::write(
        root.join("s.yaml"),
        r#"version: 1
name: s
span: {start_ms: 0, duration_ms: 20}
queries:
  - {id: up, kind: instant, texts: [{language: PromQl, text: up}]}
repetitive:
  - {query: up, period_ms: 10}
non_repetitive:
  - {query: up, offset_ms: 5}
  - {from_file: more.jsonl}
"#,
    )
    .unwrap();
    let with = |limit| describe(&root.join("w.json"), &root, limit);
    assert!(with("max_schedule_requests=4").status.success());
    for (limit, place) in [
        ("max_schedule_requests=3", "more.jsonl"),
        ("max_schedule_requests=2", "non_repetitive[0]"),
    ] {
        let refused = with(limit);
        let error = String::from_utf8_lossy(&refused.stderr).to_string();
        assert!(!refused.status.success(), "{limit}");
        assert!(
            error.contains("expands the schedule to more than") && error.contains(place),
            "{error}"
        );
    }
}
