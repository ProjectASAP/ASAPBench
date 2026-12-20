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
    let output = Command::new(env!("CARGO_BIN_EXE_approxbench"))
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
