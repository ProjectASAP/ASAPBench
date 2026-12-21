#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

struct Fixture(PathBuf);

impl Fixture {
    fn new(test: &str) -> Fixture {
        let root =
            std::env::temp_dir().join(format!("approxbench-run-{}-{test}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let tree = r#"[{"tree": {"error": false, "statements": [{"node": {"type": "SELECT_NODE", "modifiers": [], "select_list": [{"class": "COLUMN_REF", "type": "COLUMN_REF", "alias": "", "query_location": 7, "column_names": ["k"]}, {"class": "FUNCTION", "type": "FUNCTION", "alias": "", "query_location": 10, "function_name": "sum", "children": []}], "group_expressions": [{"class": "COLUMN_REF", "type": "COLUMN_REF", "alias": "", "query_location": 40, "column_names": ["k"]}], "group_sets": [[0]], "aggregate_handling": "STANDARD_HANDLING"}}]}}]"#;
        let program = root.join("duckdb");
        std::fs::write(
            &program,
            format!(
                "#!/bin/sh\n\
                 if [ \"$1\" = --version ]; then echo 'v9.9.9 stub'; exit 0; fi\n\
                 if [ \"$1\" = -json ]; then echo '{tree}'; exit 0; fi\n\
                 while IFS= read -r line; do\n\
                 case \"$line\" in\n\
                 .print*) printf 'k,s\\n1,30\\n2,5\\nRun Time (s): real 0.010 user 0.010000 sys 0.000000\\n'; printf '%s\\n' \"${{line#.print }}\";;\n\
                 esac\n\
                 done\n"
            ),
        )
        .unwrap();
        Command::new("chmod")
            .arg("755")
            .arg(&program)
            .status()
            .unwrap();
        std::fs::write(
            root.join("events.json"),
            serde_json::json!({
                "name": "events",
                "one_shot_queries": [
                    {"id": "by-key", "texts": [{"language": "Sql", "text": "SELECT k, SUM(v) FROM events GROUP BY k"}],
                     "variants": {"approximate": [{"language": "Sql", "text": "SELECT k, SUM(v) * 1.0 FROM events GROUP BY k"}]}},
                    {"id": "total", "group_by_column_positions": [],
                     "texts": [{"language": "Sql", "text": "SELECT SUM(v) FROM events"}]}
                ]
            })
            .to_string(),
        )
        .unwrap();
        Fixture(root)
    }

    fn comparison(&self, measurement: &str, extra_option: &str) -> PathBuf {
        let duckdb = self.0.join("duckdb");
        let duckdb = duckdb.display();
        let path = self.0.join("comparison.yaml");
        std::fs::write(
            &path,
            format!(
                "name: stub-one-shot\n\
                 measurement: {measurement}\n\
                 workloads: [events.json]\n\
                 duckdb_program: {duckdb}\n\
                 arms:\n\
                 \x20 - system: duckdb\n\
                 \x20   arm: exact\n\
                 \x20   options: {{duckdb_program: {duckdb}, duckdb_database: \"{{run_directory}}/{{workload}}.duckdb\"{extra_option}}}\n\
                 \x20 - system: duckdb\n\
                 \x20   arm: approximate\n\
                 \x20   query_variant: approximate\n\
                 \x20   runs: 1\n\
                 \x20   options: {{duckdb_program: {duckdb}, duckdb_database: \"{{run_directory}}/{{workload}}.duckdb\", duckdb_threads: 2}}\n\
                 \x20 - system: duckdb\n\
                 \x20   arm: total-only\n\
                 \x20   queries: [total]\n\
                 \x20   options: {{duckdb_program: {duckdb}, duckdb_database: \"{{run_directory}}/{{workload}}.duckdb\"}}\n\
                 repetition: {{runs: 2}}\n\
                 truth: duckdb/exact\n\
                 baselines: [duckdb/exact, duckdb/total-only]\n"
            ),
        )
        .unwrap();
        path
    }

    fn approxbench(&self, arguments: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_approxbench"))
            .current_dir(&self.0)
            .arg("system-bench")
            .arg("run")
            .args(arguments)
            .output()
            .unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn succeeded(output: &Output) -> String {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).to_string()
}

fn failure(output: &Output) -> String {
    assert!(!output.status.success());
    String::from_utf8_lossy(&output.stderr).to_string()
}

fn json(path: &Path) -> serde_json::Value {
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

#[test]
fn run_creates_the_run_directory_runs_the_kept_arms_and_reports() {
    let fixture = Fixture::new("runs");
    let comparison = fixture.comparison("one-shot-queries", "");
    let output = fixture.approxbench(&[
        comparison.to_str().unwrap(),
        "--only",
        "duckdb/exact,duckdb/approximate",
        "--runs-root",
        "out",
    ]);
    let stdout = succeeded(&output);
    let run = PathBuf::from(stdout.lines().next().unwrap());
    let root = std::fs::canonicalize(&fixture.0).unwrap();
    assert!(run.starts_with(root.join("out/runs")), "{stdout}");
    assert!(run
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .ends_with("Z-one-shot-queries-stub-one-shot"));
    let resolved = json(&run.join("comparison.json"));
    assert_eq!(resolved["arms"].as_array().unwrap().len(), 2);
    assert_eq!(resolved["baselines"], serde_json::json!(["duckdb/exact"]));
    assert_eq!(
        resolved["workloads"][0],
        root.join("events.json").to_str().unwrap()
    );
    let workload = json(&run.join("workloads/events.json"));
    assert_eq!(
        workload["one_shot_queries"][0]["group_by_column_positions"],
        serde_json::json!([0])
    );
    let exact = json(&run.join("results/duckdb/events__exact.one-shot.json"));
    assert_eq!(exact["queries"].as_array().unwrap().len(), 2);
    assert_eq!(exact["queries"][0]["runs"].as_array().unwrap().len(), 2);
    let approximate = json(&run.join("results/duckdb/events__approximate.one-shot.json"));
    assert_eq!(approximate["query_variant"], "approximate");
    assert_eq!(
        approximate["queries"][0]["runs"].as_array().unwrap().len(),
        1
    );
    assert!(!run
        .join("results/duckdb/events__total-only.one-shot.json")
        .exists());
    let lines = std::fs::read_to_string(run.join("command-lines.txt")).unwrap();
    let lines: Vec<&str> = lines.lines().collect();
    assert_eq!(lines.len(), 4, "{lines:?}");
    assert!(lines[0].contains(" system-bench run "), "{}", lines[0]);
    assert!(lines[1].starts_with("approxbench system-bench one-shot-queries "));
    assert!(lines[1].contains(&format!(
        "--duckdb-database={}/events.duckdb",
        run.display()
    )));
    assert!(lines[2].contains("--runs 1 --query-variant approximate"));
    assert!(lines[2].contains("--duckdb-threads=2"));
    assert!(lines[3].starts_with("approxbench system-bench one-shot-report "));
    assert!(lines[3].ends_with("--truth duckdb/exact --baseline duckdb/exact"));
    let summary = std::fs::read_to_string(run.join("one-shot-summary.csv")).unwrap();
    assert_eq!(summary.lines().count(), 4, "{summary}");
    assert!(stdout.contains("Accuracy against duckdb/exact"), "{stdout}");

    let again = fixture.approxbench(&[
        comparison.to_str().unwrap(),
        "--only",
        "duckdb/exact,duckdb/approximate",
        "--run-directory",
        run.to_str().unwrap(),
    ]);
    succeeded(&again);
    assert!(String::from_utf8_lossy(&again.stderr).contains("keeping"));
    let different = fixture.approxbench(&[
        comparison.to_str().unwrap(),
        "--run-directory",
        run.to_str().unwrap(),
    ]);
    assert!(failure(&different).contains("written by a different comparison"));
}

#[test]
fn settings_on_the_command_line_replace_fields_of_the_comparison_file() {
    let fixture = Fixture::new("settings");
    let comparison = fixture.comparison("one-shot-queries", "");
    let output = fixture.approxbench(&[
        comparison.to_str().unwrap(),
        "--only",
        "duckdb/total-only",
        "--set",
        "truth=",
        "--set",
        "repetition.runs=1",
        "--set",
        "name=renamed",
        "--run-directory",
        "exact-run",
    ]);
    succeeded(&output);
    let run = fixture.0.join("exact-run");
    let resolved = json(&run.join("comparison.json"));
    assert_eq!(resolved["name"], "renamed");
    assert_eq!(resolved["repetition"]["runs"], 1);
    assert!(resolved.get("truth").is_none());
    let result = json(&run.join("results/duckdb/events__total-only.one-shot.json"));
    assert_eq!(result["queries"].as_array().unwrap().len(), 1);
    assert_eq!(result["queries"][0]["runs"].as_array().unwrap().len(), 1);
}

#[test]
fn a_comparison_run_cannot_take_is_refused_before_anything_runs() {
    let fixture = Fixture::new("refused");
    let periodic = fixture.comparison("periodic-queries", "");
    let error = failure(&fixture.approxbench(&[periodic.to_str().unwrap()]));
    assert!(
        error.contains("approxbench system-bench periodic-queries"),
        "{error}"
    );
    let foreign = fixture.comparison("one-shot-queries", ", druid_url: http://127.0.0.1:8888");
    let error = failure(&fixture.approxbench(&[foreign.to_str().unwrap()]));
    assert!(error.contains("duckdb has no option druid_url"), "{error}");
    assert!(error.contains("duckdb_database"), "{error}");
    let comparison = fixture.comparison("one-shot-queries", "");
    for (arguments, expected) in [
        (&["--only", "duckdb/missing"][..], "no such arm"),
        (
            &["--only", "duckdb/approximate"][..],
            "leaves out the truth",
        ),
        (
            &["--set", "repetition.runs=0"][..],
            "runs must be at least 1",
        ),
        (&["--set", "arms=none"][..], "holds a list or a section"),
        (&["--set", "speed=2"][..], "unknown field `speed`"),
    ] {
        let error = failure(
            &fixture.approxbench(&[&[comparison.to_str().unwrap()][..], arguments].concat()),
        );
        assert!(error.contains(expected), "{arguments:?}: {error}");
    }
    assert!(!fixture.0.join("runs").exists());
}

#[test]
fn an_arm_takes_its_system_from_a_system_file_and_its_own_options_after_it() {
    let fixture = Fixture::new("system-file");
    let duckdb = fixture.0.join("duckdb");
    std::fs::create_dir_all(fixture.0.join("systems")).unwrap();
    std::fs::write(
        fixture.0.join("systems/stub-duckdb.yaml"),
        format!(
            "adapter: duckdb\nstarted_by: adapter\noptions: {{duckdb_program: {}, duckdb_threads: 4}}\n",
            duckdb.display()
        ),
    )
    .unwrap();
    let comparison = fixture.0.join("system-file.yaml");
    std::fs::write(
        &comparison,
        format!(
            "name: stub-system-file\n\
             measurement: one-shot-queries\n\
             workloads: [events.json]\n\
             duckdb_program: {}\n\
             arms:\n\
             \x20 - system: systems/stub-duckdb.yaml\n\
             \x20   arm: exact\n\
             \x20   options: {{duckdb_database: \"{{run_directory}}/{{workload}}.duckdb\", duckdb_threads: 2}}\n\
             truth: duckdb/exact\n",
            duckdb.display()
        ),
    )
    .unwrap();
    let output = fixture.approxbench(&[comparison.to_str().unwrap(), "--run-directory", "run"]);
    succeeded(&output);
    let run = fixture.0.join("run");
    let resolved = json(&run.join("comparison.json"));
    let root = std::fs::canonicalize(&fixture.0).unwrap();
    assert_eq!(
        resolved["arms"][0]["system"],
        root.join("systems/stub-duckdb.yaml").to_str().unwrap()
    );
    assert!(run
        .join("results/duckdb/events__exact.one-shot.json")
        .is_file());
    let lines = std::fs::read_to_string(run.join("command-lines.txt")).unwrap();
    let step = lines.lines().nth(1).unwrap();
    assert!(step.contains("--system duckdb --duckdb-program="), "{step}");
    let file_threads = step.find("--duckdb-threads=4").unwrap();
    let arm_threads = step.find("--duckdb-threads=2").unwrap();
    assert!(file_threads < arm_threads, "{step}");

    std::fs::write(
        fixture.0.join("systems/stub-duckdb.yaml"),
        "adapter: duckdb\nstarted_by: adapter\noptions: {druid_url: http://127.0.0.1:8888}\n",
    )
    .unwrap();
    let error = failure(&fixture.approxbench(&[comparison.to_str().unwrap()]));
    assert!(
        error.contains("system file") && error.contains("duckdb has no option druid_url"),
        "{error}"
    );
}
