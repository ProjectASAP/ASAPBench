#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

struct Fixture(PathBuf);

impl Fixture {
    fn new(test: &str) -> Fixture {
        let root =
            std::env::temp_dir().join(format!("asapbench-run-{}-{test}", std::process::id()));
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

    fn asapbench(&self, arguments: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_asapbench"))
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
    let output = fixture.asapbench(&[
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
    assert!(lines[1].starts_with("asapbench system-bench one-shot-queries "));
    assert!(lines[1].contains(&format!(
        "--duckdb-database={}/events.duckdb",
        run.display()
    )));
    assert!(lines[2].contains("--runs 1 --query-variant approximate"));
    assert!(lines[2].contains("--duckdb-threads=2"));
    assert!(lines[3].starts_with("asapbench system-bench one-shot-report "));
    assert!(lines[3].ends_with("--truth duckdb/exact --baseline duckdb/exact"));
    let summary = std::fs::read_to_string(run.join("one-shot-summary.csv")).unwrap();
    assert_eq!(summary.lines().count(), 4, "{summary}");
    assert!(stdout.contains("Accuracy against duckdb/exact"), "{stdout}");

    let again = fixture.asapbench(&[
        comparison.to_str().unwrap(),
        "--only",
        "duckdb/exact,duckdb/approximate",
        "--run-directory",
        run.to_str().unwrap(),
    ]);
    succeeded(&again);
    assert!(String::from_utf8_lossy(&again.stderr).contains("keeping"));
    let different = fixture.asapbench(&[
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
    let output = fixture.asapbench(&[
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
fn a_sample_interval_records_cpu_and_memory_over_time_with_each_result_and_in_one_csv() {
    let fixture = Fixture::new("over-time");
    let comparison = fixture.comparison("one-shot-queries", "");
    let output = fixture.asapbench(&[
        comparison.to_str().unwrap(),
        "--only",
        "duckdb/total-only",
        "--set",
        "truth=",
        "--set",
        "cpu_and_memory_sample_interval_ms=5",
        "--benchmark-setting",
        "process_memory_sample_interval_ms=7",
        "--benchmark-setting",
        "additional_percentiles=0.9",
        "--run-directory",
        "sampled-run",
    ]);
    succeeded(&output);
    let run = fixture.0.join("sampled-run");
    let commands = std::fs::read_to_string(run.join("command-lines.txt")).unwrap_or_default();
    let result = json(&run.join("results/duckdb/events__total-only.one-shot.json"));
    let over_time = &result["cpu_and_memory_over_time"];
    assert_eq!(over_time["interval_ms"], 5, "{result:#}\n{commands}");
    let settings = &result["benchmark_settings"];
    assert_eq!(settings["process_memory_sample_interval_ms"], 7);
    assert_eq!(settings["idle_check_window_ms"], 100);
    assert_eq!(settings["additional_percentiles"], serde_json::json!([0.9]));
    let comparison_as_run = json(&run.join("comparison.json"));
    assert_eq!(
        comparison_as_run["benchmark_settings"]["process_memory_sample_interval_ms"],
        "7"
    );
    assert!(!over_time["source"].as_str().unwrap().is_empty());
    assert_eq!(
        over_time["summary"]["samples"].as_u64().unwrap() as usize,
        over_time["samples"].as_array().unwrap().len()
    );
    let csv = std::fs::read_to_string(run.join("cpu-and-memory-over-time.csv")).unwrap();
    let lines: Vec<&str> = csv.lines().collect();
    assert!(lines[0].starts_with("system,arm,workload,measurement,source,interval_ms,"));
    assert_eq!(lines.len(), 2, "{csv}");
    assert!(lines[1].starts_with("duckdb,total-only,events,,"), "{csv}");
    let error = failure(&fixture.asapbench(&[
        comparison.to_str().unwrap(),
        "--set",
        "cpu_and_memory_sample_interval_ms=0",
    ]));
    assert!(
        error.contains("cpu_and_memory_sample_interval_ms"),
        "{error}"
    );
}

#[test]
fn a_comparison_run_cannot_take_is_refused_before_anything_runs() {
    let fixture = Fixture::new("refused");
    let periodic = fixture.comparison("periodic-queries", "");
    let error = failure(&fixture.asapbench(&[periodic.to_str().unwrap()]));
    assert!(
        error.contains("baselines: only a comparison of one-shot-queries has it"),
        "{error}"
    );
    let foreign = fixture.comparison("one-shot-queries", ", druid_url: http://127.0.0.1:8888");
    let error = failure(&fixture.asapbench(&[foreign.to_str().unwrap()]));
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
        (
            &["--set", "speed=2"][..],
            "speed: only a comparison of periodic-queries has it",
        ),
        (&["--set", "pace=2"][..], "unknown field `pace`"),
    ] {
        let error =
            failure(&fixture.asapbench(&[&[comparison.to_str().unwrap()][..], arguments].concat()));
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
    let output = fixture.asapbench(&[comparison.to_str().unwrap(), "--run-directory", "run"]);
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
    let error = failure(&fixture.asapbench(&[comparison.to_str().unwrap()]));
    assert!(
        error.contains("system file") && error.contains("duckdb has no option druid_url"),
        "{error}"
    );
}

fn periodic_workload(name: &str) -> String {
    use aqpbm_core::harness::data::DataRecord;
    use aqpbm_core::harness::engine::{QueryLanguage, QueryText, WorkloadQuery, WorkloadSpec};
    use aqpbm_datagen::{
        DataDistribution, SeriesLabelSpec, TimeSeriesDescription, UniformParameter,
    };
    serde_json::to_string(&WorkloadSpec::periodic(
        name.into(),
        vec![WorkloadQuery {
            id: "sum".into(),
            texts: vec![QueryText {
                language: QueryLanguage::PromQl,
                text: "sum_over_time(m[10s])".into(),
                dialect: None,
            }],
            window_ms: 10_000,
            evaluation_interval_ms: 10_000,
            truth: None,
            threshold: None,
            unit: None,
            accuracy_metric: None,
        }],
        vec![DataRecord {
            metric: "m".into(),
            description: TimeSeriesDescription {
                labels: vec![SeriesLabelSpec {
                    name: "s".into(),
                    cardinality: 2,
                    skewness: 0.0,
                }],
                series_num: 2,
                start_ms: 0,
                sample_interval_ms: 1_000,
                duration_ms: 60_000,
                value_distribution: DataDistribution::Uniform(UniformParameter {
                    lower_bound: 0.0,
                    upper_bound: 10.0,
                    seed: 0,
                }),
                counter: false,
                seed: 1,
            },
        }],
    ))
    .unwrap()
}

const PERIODIC_ARMS: &str = "\
\x20 - system: fake\n\
\x20   arm: text\n\
\x20 - system: fake\n\
\x20   arm: from-file\n\
\x20   plan: {source: file, file: \"{workload_directory}/w1.{plan_suffix}\"}\n\
\x20 - system: fake\n\
\x20   arm: by-command\n\
\x20   plan:\n\
\x20     source: command\n\
\x20     command: [sh, -c, 'if [ -f \"$1\" ]; then cp \"$1\" \"$2\"; else echo \"error: nothing to plan $0\"; exit 1; fi', \"{workload}\", \"{workload_directory}/{workload}.{plan_suffix}\", \"{plan_file}\"]\n\
\x20     substitutions_allowed: true\n";

impl Fixture {
    fn periodic_comparison(&self, arms: &str) -> PathBuf {
        std::fs::create_dir_all(self.0.join("suite")).unwrap();
        for name in ["w1", "w2"] {
            std::fs::write(
                self.0.join(format!("suite/{name}.workload.json")),
                periodic_workload(name),
            )
            .unwrap();
        }
        std::fs::write(self.0.join("suite/w1.plan.json"), "{}").unwrap();
        let path = self.0.join("periodic.yaml");
        std::fs::write(
            &path,
            format!(
                "name: stub-periodic\n\
                 measurement: periodic-queries\n\
                 workloads: [suite/w1.workload.json, suite/w2.workload.json]\n\
                 placeholders: {{plan_suffix: plan.json}}\n\
                 max_core_busy: 1.0\n\
                 repetition: {{runs: 1, warmup_runs: 0}}\n\
                 arms:\n{arms}\
                 truth: fake/text\n"
            ),
        )
        .unwrap();
        path
    }
}

#[test]
fn a_periodic_comparison_makes_every_arms_plans_then_runs_each_cell_and_reports() {
    let fixture = Fixture::new("periodic");
    let comparison = fixture.periodic_comparison(PERIODIC_ARMS);
    let output = fixture.asapbench(&[
        comparison.to_str().unwrap(),
        "--run-directory",
        "run",
        "--set",
        "series_missing_points=drop-points",
    ]);
    succeeded(&output);
    let run = fixture.0.join("run");
    assert_eq!(
        json(&run.join("plans/text/variant.json")),
        serde_json::json!({"substitutions_allowed": false, "plans": false})
    );
    assert_eq!(
        json(&run.join("plans/by-command/variant.json")),
        serde_json::json!({"substitutions_allowed": true})
    );
    for workload in ["w1", "w2"] {
        assert!(run
            .join(format!("plans/from-file/{workload}.plan.json"))
            .is_file());
    }
    assert!(run.join("plans/by-command/w1.plan.json").is_file());
    assert!(!run.join("plans/by-command/w2.plan.json").exists());
    assert_eq!(
        json(&run.join("plans/by-command/w2.no-plan.json")),
        serde_json::json!({"reason": "error: nothing to plan w2"})
    );
    assert!(run.join("plan-logs/by-command/w2.log").is_file());
    for workload in ["w1", "w2"] {
        let cost = json(&run.join(format!("planning-costs/by-command/{workload}.json")));
        assert!(cost["wall_seconds"].as_f64().unwrap() > 0.0, "{cost}");
    }
    for (cell, outcome) in [
        ("w1__text", serde_json::json!("Ran")),
        ("w1__from-file", serde_json::json!("Ran")),
        ("w2__from-file", serde_json::json!("Ran")),
        ("w1__by-command", serde_json::json!("Ran")),
        (
            "w2__by-command",
            serde_json::json!({"NoPlan": {"reason": "error: nothing to plan w2"}}),
        ),
    ] {
        let read = json(&run.join(format!("results/fake/{cell}.cell.json")));
        if cfg!(target_os = "linux") || outcome != "Ran" {
            assert_eq!(read["outcome"], outcome, "{cell}: {read}");
        }
    }
    let lines = std::fs::read_to_string(run.join("command-lines.txt")).unwrap();
    let lines: Vec<&str> = lines.lines().collect();
    assert!(lines[1].starts_with("sh -c "), "{}", lines[1]);
    assert!(lines.iter().any(|line| line.starts_with(
        "asapbench system-bench periodic-queries "
    ) && line.contains("--workload w2 --system fake --arm by-command --runs 1 --warmup-runs 0 --max-core-busy 1")));
    assert!(lines
        .last()
        .unwrap()
        .starts_with("asapbench system-bench periodic-report "));
    assert!(lines
        .last()
        .unwrap()
        .contains("--series-missing-points=drop-points"));
    assert!(run.join("summary.csv").is_file());
    if cfg!(target_os = "linux") {
        let fidelity = std::fs::read_to_string(run.join("fidelity.csv")).unwrap();
        assert!(fidelity.contains(",drop-points,"), "{fidelity}");
    }

    let again = fixture.asapbench(&[
        comparison.to_str().unwrap(),
        "--run-directory",
        "run",
        "--set",
        "series_missing_points=drop-points",
    ]);
    succeeded(&again);
    let stderr = String::from_utf8_lossy(&again.stderr);
    assert!(stderr.contains("keeping its plan"), "{stderr}");
    assert!(stderr.contains("keeping"), "{stderr}");
}

#[test]
fn a_periodic_comparison_whose_plans_cannot_be_made_is_refused_before_anything_runs() {
    let fixture = Fixture::new("periodic-refused");
    std::fs::create_dir_all(fixture.0.join("systems")).unwrap();
    std::fs::write(
        fixture.0.join("systems/backend.yaml"),
        "adapter: asapquery-backend\nstarted_by: benchmark\nrecipe: backend.sh\nversion: {commit: x}\n\
         placement: {listen_address: 127.0.0.1, ports: {http: 1}}\nsettings: {plan_file: \"{plan_file}\"}\n",
    )
    .unwrap();
    for (arms, expected) in [
        (
            "  - system: fake\n    arm: a\n    plan: {source: command, command: [\"{planner}\"]}\n",
            "no placeholder {planner}",
        ),
        (
            "  - system: fake\n    arm: a\n    plan: {source: file}\n",
            "source file needs file",
        ),
        (
            "  - system: fake\n    arm: a\n    plan: {source: file, file: x}\n  - system: victoriametrics\n    arm: a\n",
            "share plans/a/",
        ),
        (
            "  - system: systems/backend.yaml\n    arm: a\n",
            "give the arm a plan",
        ),
        (
            "  - system: fake\n    arm: a\n    query_variant: approximate\n",
            "only an arm of one-shot-queries",
        ),
        #[cfg(not(feature = "planeval"))]
        (
            "  - system: asapplanner-in-process\n    arm: exact\n",
            "cargo build --release -p aqpbm-cli --features planeval",
        ),
        #[cfg(feature = "planeval")]
        (
            "  - system: asapplanner-in-process\n    arm: exact\n    options: {output: x}\n",
            "system-bench run sets it",
        ),
    ] {
        let comparison = fixture.periodic_comparison(&format!("{arms}  - system: fake\n    arm: text\n"));
        let error = failure(&fixture.asapbench(&[comparison.to_str().unwrap()]));
        assert!(error.contains(expected), "{arms}: {error}");
    }
    let one_shot = fixture.comparison("one-shot-queries", "");
    let text = std::fs::read_to_string(&one_shot).unwrap().replacen(
        "    arm: exact\n",
        "    arm: exact\n    plan: {source: none}\n",
        1,
    );
    std::fs::write(&one_shot, text).unwrap();
    let error = failure(&fixture.asapbench(&[one_shot.to_str().unwrap()]));
    assert!(error.contains("only an arm of periodic-queries"), "{error}");
    assert!(!fixture.0.join("runs").exists());
}

const SCHEDULED_COMPARISON: &str = "\
name: stub-scheduled
measurement: periodic-queries
workloads: [scheduled/w.workload.json]
data_root: scheduled
max_core_busy: 1.0
repetition: {runs: 1, warmup_runs: 0}
schedule: {written_through: data-end, query_data_age_bounds_ms: [0]}
series_missing_points: drop-points
arms:
  - {system: fake, arm: reference}
  - {system: fake, arm: candidate}
truth: fake/reference
";

impl Fixture {
    fn scheduled_comparison(&self, text: &str) -> PathBuf {
        let directory = self.0.join("scheduled");
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(
            directory.join("data.jsonl"),
            concat!(
                r#"{"metric":{"__name__":"m","job":"a"},"values":[1,2,3,4,5],"timestamps":[1000,2000,3000,4000,5000]}"#,
                "\n"
            ),
        )
        .unwrap();
        std::fs::write(
            directory.join("queries.jsonl"),
            concat!(
                r#"{"id":"q","kind":"instant","texts":[{"language":"PromQl","text":"m"}],"lookback_ms":2000}"#,
                "\n"
            ),
        )
        .unwrap();
        std::fs::write(
            directory.join("requests.jsonl"),
            concat!(
                r#"{"send_ms":2000,"query":"q","class":"rule","time_ms":2000}"#,
                "\n",
                r#"{"send_ms":4000,"query":"q","class":"rule","time_ms":4000}"#,
                "\n"
            ),
        )
        .unwrap();
        std::fs::write(
            directory.join("w.workload.json"),
            serde_json::json!({
                "name": "w",
                "start_ms": 0,
                "duration_ms": 6000,
                "data_files": [{"format": "victoriametrics-json-lines", "path": "data.jsonl"}],
                "schedule": {"queries": "queries.jsonl", "requests": "requests.jsonl"}
            })
            .to_string(),
        )
        .unwrap();
        let path = self.0.join("scheduled.yaml");
        std::fs::write(&path, text).unwrap();
        path
    }
}

#[test]
fn a_scheduled_comparison_prepares_and_describes_each_workload_runs_each_arm_once_and_compares() {
    let fixture = Fixture::new("scheduled");
    let comparison = fixture.scheduled_comparison(SCHEDULED_COMPARISON);
    let output = fixture.asapbench(&[comparison.to_str().unwrap(), "--run-directory", "run"]);
    succeeded(&output);
    let run = fixture.0.join("run");
    assert!(run.join("prepared-data/w.metric-facts.json").is_file());
    assert_eq!(json(&run.join("schedules/w.json"))["requests"], 2);
    let lines = std::fs::read_to_string(run.join("command-lines.txt")).unwrap();
    for step in ["prepare-data", "describe-schedule"] {
        assert!(
            lines.contains(&format!("asapbench system-bench {step} --workload ")),
            "{lines}"
        );
    }
    assert!(lines
        .lines()
        .any(|line| line.contains("periodic-queries --run-directory")
            && line.contains("--arm candidate --runs 1 --warmup-runs 0")
            && line.contains("--written-through data-end")));
    for arm in ["reference", "candidate"] {
        assert!(run
            .join(format!("results/fake/w__{arm}.cell.json"))
            .is_file());
    }
    let summary = std::fs::read_to_string(run.join("scheduled-summary.md")).unwrap();
    for arm in ["fake/reference", "fake/candidate"] {
        assert!(
            summary.contains(&format!(
                "| w | {arm} | server | not measured | not measured | not measured | not measured |"
            )),
            "{summary}"
        );
    }
    assert!(!summary.contains("Planning"), "{summary}");
    if cfg!(target_os = "linux") {
        assert!(lines.contains("compare-scheduled --reference "), "{lines}");
        assert!(lines.contains("--query-data-age-bounds-ms=0"), "{lines}");
        assert!(
            lines.contains("--series-missing-points=drop-points"),
            "{lines}"
        );
        assert!(run
            .join("scheduled-comparisons/w__fake__candidate.comparison.json")
            .is_file());
    }
    let again = fixture.asapbench(&[comparison.to_str().unwrap(), "--run-directory", "run"]);
    succeeded(&again);
    let stderr = String::from_utf8_lossy(&again.stderr);
    assert!(stderr.contains("metric-facts.json"), "{stderr}");
}

#[test]
fn a_scheduled_comparison_replays_the_series_its_workload_generates() {
    let fixture = Fixture::new("scheduled-generated");
    let comparison = fixture.scheduled_comparison(SCHEDULED_COMPARISON);
    let path = fixture.0.join("scheduled/w.workload.json");
    let mut workload = json(&path);
    workload.as_object_mut().unwrap().remove("data_files");
    workload["data"] = serde_json::json!([{"metric": "m", "description": {
        "labels": [{"name": "job", "cardinality": 3}],
        "series_num": 3,
        "start_ms": 0,
        "sample_interval_ms": 1000,
        "duration_ms": 5000,
        "value_distribution": {"kind": "uniform", "lower_bound": 0.0, "upper_bound": 1.0, "seed": 0},
        "counter": false,
        "seed": 1
    }}]);
    std::fs::write(&path, workload.to_string()).unwrap();
    let arguments = [comparison.to_str().unwrap(), "--run-directory", "run"];
    let error = failure(&fixture.asapbench(&arguments));
    assert!(error.contains("covers (0, 5000]"), "{error}");
    assert!(!fixture.0.join("run/workloads/w.json").exists());
    workload["data"][0]["description"]["duration_ms"] = 6000.into();
    std::fs::write(&path, workload.to_string()).unwrap();
    succeeded(&fixture.asapbench(&arguments));
    let run = fixture.0.join("run");
    let facts = json(&run.join("prepared-data/w.metric-facts.json"));
    assert_eq!(facts["metrics"][0]["samples"], 18);
    let kept: Vec<String> = std::fs::read_dir(run.join("prepared-data"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("w-generated-"))
        .collect();
    assert_eq!(kept.len(), 1, "{kept:?}");
    for arm in ["reference", "candidate"] {
        assert!(run
            .join(format!("results/fake/w__{arm}.cell.json"))
            .is_file());
    }
}

#[test]
fn a_scheduled_or_paced_comparison_run_cannot_take_is_refused_before_anything_runs() {
    let fixture = Fixture::new("scheduled-refused");
    for (from, to, expected) in [
        (
            "schedule: {written_through: data-end, query_data_age_bounds_ms: [0]}\n",
            "",
            "has a schedule: give the comparison a schedule block",
        ),
        (
            "repetition: {runs: 1, warmup_runs: 0}",
            "repetition: {runs: 3, warmup_runs: 0}",
            "sends each workload's schedule once per arm",
        ),
        (
            "truth: fake/reference",
            "truth: declared",
            "the truth declared",
        ),
        ("written_through: data-end,", "senders: 2,", "needs a speed"),
        (
            "written_through: data-end,",
            "written_through: sometime,",
            "schedule",
        ),
    ] {
        let comparison = fixture.scheduled_comparison(&SCHEDULED_COMPARISON.replace(from, to));
        let error = failure(&fixture.asapbench(&[comparison.to_str().unwrap()]));
        assert!(error.contains(expected), "{to}: {error}");
    }
    let paced = fixture.periodic_comparison("  - system: fake\n    arm: text\n");
    let error = failure(&fixture.asapbench(&[paced.to_str().unwrap(), "--set", "speed=2"]));
    assert!(error.contains("which system fake does not do"), "{error}");
    assert!(error.contains("victoriametrics"), "{error}");
}

fn write_throughput_workload() -> String {
    serde_json::json!({
        "name": "series",
        "data": [{
            "metric": "m",
            "description": {
                "labels": [{"name": "s", "cardinality": 8, "skewness": 0.0}],
                "series_num": 8,
                "start_ms": 1_700_000_000_000_i64,
                "sample_interval_ms": 1000,
                "duration_ms": 10_000_000_000_i64,
                "value_distribution": {"kind": "uniform", "lower_bound": 0.0, "upper_bound": 10.0, "seed": 0},
                "counter": false,
                "seed": 1
            }
        }]
    })
    .to_string()
}

fn answer_like_victoriametrics(stream: std::net::TcpStream, writes: &std::sync::atomic::AtomicU64) {
    use std::io::{BufRead, Read, Write};
    let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
    let mut stream = stream;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        let mut length = 0;
        let mut header = String::new();
        while reader.read_line(&mut header).unwrap_or(0) > 0 && header.trim() != "" {
            if let Some(value) = header.to_ascii_lowercase().strip_prefix("content-length:") {
                length = value.trim().parse().unwrap();
            }
            header.clear();
        }
        let mut body = vec![0; length];
        if reader.read_exact(&mut body).is_err() {
            return;
        }
        let path = line.split_whitespace().nth(1).unwrap_or("");
        let (status, answer) = if path.starts_with("/metrics") {
            (
                "200 OK",
                "vm_app_version{version=\"stub\", short_version=\"stub\"} 1\n",
            )
        } else if path.starts_with("/api/v1/write") {
            writes.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            ("204 No Content", "")
        } else if path.starts_with("/api/v1/query?") {
            (
                "200 OK",
                "{\"status\":\"success\",\"data\":{\"resultType\":\"vector\",\"result\":[{\"metric\":{},\"value\":[0,\"8\"]}]}}",
            )
        } else {
            ("200 OK", "")
        };
        if write!(
            stream,
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\n\r\n{answer}",
            answer.len()
        )
        .is_err()
        {
            return;
        }
    }
}

fn stub_victoriametrics() -> (String, std::sync::Arc<std::sync::atomic::AtomicU64>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let writes = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let counted = std::sync::Arc::clone(&writes);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let counted = std::sync::Arc::clone(&counted);
            std::thread::spawn(move || answer_like_victoriametrics(stream.unwrap(), &counted));
        }
    });
    (url, writes)
}

impl Fixture {
    fn write_throughput_comparison(&self, arms: &str, rest: &str) -> PathBuf {
        std::fs::write(self.0.join("series.json"), write_throughput_workload()).unwrap();
        let path = self.0.join("write-throughput.yaml");
        std::fs::write(
            &path,
            format!(
                "name: stub-write-throughput\n\
                 measurement: write-throughput\n\
                 workloads: [series.json]\n\
                 arms:\n{arms}\
                 {rest}"
            ),
        )
        .unwrap();
        path
    }
}

#[test]
fn a_write_throughput_comparison_measures_each_arm_and_keeps_measurements_when_resumed() {
    let fixture = Fixture::new("write-throughput");
    let (url, writes) = stub_victoriametrics();
    let comparison = fixture.write_throughput_comparison(
        &format!(
            "  - system: victoriametrics\n    arm: two-writers\n    options: {{victoriametrics_url: \"{url}\", cpu_and_memory: not-measured}}\n"
        ),
        "repetition: {runs: 1}\n\
         load: {writers: 2, max_event_time_lead_ms: 2000, samples_per_request: 4, warmup_seconds: 0, measure_seconds: 1, stop_grace_seconds: 5}\n",
    );
    let output = fixture.asapbench(&[comparison.to_str().unwrap(), "--run-directory", "run"]);
    let stdout = succeeded(&output);
    assert!(
        stdout.contains("victoriametrics/two-writers series: "),
        "{stdout}"
    );
    assert!(writes.load(std::sync::atomic::Ordering::SeqCst) > 0);
    let run = fixture.0.join("run");
    let results =
        std::fs::read_to_string(run.join("results/victoriametrics/write-throughput.jsonl"))
            .unwrap();
    assert_eq!(results.lines().count(), 1);
    let result: serde_json::Value = serde_json::from_str(results.lines().next().unwrap()).unwrap();
    assert_eq!(result["load"]["writers"], 2);
    assert_eq!(result["arm"], "two-writers");
    let lines = std::fs::read_to_string(run.join("command-lines.txt")).unwrap();
    assert!(
        lines.contains("asapbench system-bench write-throughput --run-directory ")
            && lines.contains("--writers 2 --max-event-time-lead-ms 2000 --samples-per-request 4"),
        "{lines}"
    );

    let again = fixture.asapbench(&[comparison.to_str().unwrap(), "--run-directory", "run"]);
    succeeded(&again);
    let stderr = String::from_utf8_lossy(&again.stderr);
    assert!(stderr.contains("keeping 1 of 1 measurements"), "{stderr}");
}

#[test]
fn a_write_throughput_comparison_with_a_visibility_probe_records_and_prints_the_delays() {
    let fixture = Fixture::new("write-throughput-visibility");
    let (url, _) = stub_victoriametrics();
    let comparison = fixture.write_throughput_comparison(
        &format!(
            "  - system: victoriametrics\n    arm: probed\n    options: {{victoriametrics_url: \"{url}\", cpu_and_memory: not-measured}}\n"
        ),
        "repetition: {runs: 1}\n\
         load: {writers: 2, max_event_time_lead_ms: 2000, samples_per_request: 4, target_samples_per_second: 800, warmup_seconds: 0, measure_seconds: 1, stop_grace_seconds: 5, visibility_probe_interval_ms: 50, visibility_timeout_ms: 2000}\n",
    );
    let output = fixture.asapbench(&[comparison.to_str().unwrap(), "--run-directory", "run"]);
    let stdout = succeeded(&output);
    assert!(
        stdout.contains("victoriametrics/probed series: "),
        "{stdout}"
    );
    assert!(stdout.contains("; visible after median "), "{stdout}");
    let run = fixture.0.join("run");
    let results =
        std::fs::read_to_string(run.join("results/victoriametrics/write-throughput.jsonl"))
            .unwrap();
    let result: serde_json::Value = serde_json::from_str(results.lines().next().unwrap()).unwrap();
    assert_eq!(
        result["load"]["visibility_probe"],
        serde_json::json!({"interval_ms": 50, "timeout_ms": 2000})
    );
    let visibility = &result["visibility"];
    assert_eq!(
        visibility["query"],
        "count(count_over_time({__name__=~\"m\"}[500ms]))"
    );
    assert!(visibility["visible"].as_u64().unwrap() > 0, "{visibility}");
    assert_eq!(visibility["not_visible_within_timeout"], 0);
    assert!(
        visibility["delay_ms_p99"].as_f64().is_some(),
        "{visibility}"
    );
    let lines = std::fs::read_to_string(run.join("command-lines.txt")).unwrap();
    assert!(
        lines.contains("--visibility-probe-interval-ms 50 --visibility-timeout-ms 2000"),
        "{lines}"
    );
}

#[test]
fn a_write_throughput_comparison_writes_recorded_data_files_split_by_writer() {
    let fixture = Fixture::new("write-throughput-files");
    let (url, writes) = stub_victoriametrics();
    let comparison = fixture.write_throughput_comparison(
        &format!(
            "  - system: victoriametrics\n    arm: recorded\n    options: {{victoriametrics_url: \"{url}\", cpu_and_memory: not-measured}}\n"
        ),
        "repetition: {runs: 1}\n\
         data_root: recorded\n\
         load: {writers: 2, max_event_time_lead_ms: 5000, samples_per_request: 4, target_samples_per_second: 800, warmup_seconds: 0, measure_seconds: 1, stop_grace_seconds: 5}\n",
    );
    let recorded = fixture.0.join("recorded");
    std::fs::create_dir_all(&recorded).unwrap();
    let write_lines = |samples: i64| {
        let lines: String = (0..3)
            .map(|series| {
                let times: Vec<i64> = (1..=samples).map(|step| step * 1000 + series).collect();
                let values = vec![1; times.len()];
                format!(
                    "{}\n",
                    serde_json::json!({"metric": {"__name__": "m", "s": series.to_string()}, "values": values, "timestamps": times})
                )
            })
            .collect();
        std::fs::write(recorded.join("m.jsonl"), lines).unwrap();
    };
    let workload = |extra: serde_json::Value| {
        let mut workload = serde_json::json!({
            "name": "series",
            "data_files": [{"format": "victoriametrics-json-lines", "path": "m.jsonl"}]
        });
        workload
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        std::fs::write(fixture.0.join("series.json"), workload.to_string()).unwrap();
    };
    workload(serde_json::json!({}));
    write_lines(1000);
    let run = |directory: &str| {
        fixture.asapbench(&[comparison.to_str().unwrap(), "--run-directory", directory])
    };
    succeeded(&run("run"));
    assert!(writes.load(std::sync::atomic::Ordering::SeqCst) > 0);
    let results = std::fs::read_to_string(
        fixture
            .0
            .join("run/results/victoriametrics/write-throughput.jsonl"),
    )
    .unwrap();
    let result: serde_json::Value = serde_json::from_str(results.lines().next().unwrap()).unwrap();
    assert_eq!(result["series"], 3);
    let waited = result["writers_waited_for_data_fraction"].as_f64().unwrap();
    assert!((0.0..=1.1).contains(&waited), "{waited}");
    let shares: Vec<_> = std::fs::read_dir(fixture.0.join("run/prepared-data"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(shares.len(), 1);
    assert!(shares[0].starts_with("series-2-writers-"), "{shares:?}");

    write_lines(20);
    let error = failure(&run("too-short"));
    assert!(error.contains("ran out of samples"), "{error}");

    let generated: serde_json::Value = serde_json::from_str(&write_throughput_workload()).unwrap();
    workload(serde_json::json!({"data": generated["data"]}));
    let error = failure(&run("both"));
    assert!(error.contains("either data"), "{error}");
}

#[test]
fn a_write_throughput_comparison_run_cannot_take_is_refused_before_anything_runs() {
    let fixture = Fixture::new("write-throughput-refused");
    let arm = "  - system: victoriametrics\n    arm: a\n    options: {victoriametrics_url: \"http://127.0.0.1:1\", cpu_and_memory: not-measured}\n";
    let load = "load: {writers: 2, max_event_time_lead_ms: 2000}\n";
    for (arms, rest, expected) in [
        (
            arm,
            "",
            "load: a comparison of write-throughput says the load",
        ),
        (
            "  - system: fake\n    arm: a\n",
            load,
            "unknown system 'fake' for write throughput",
        ),
        (
            arm,
            "repetition: {runs: 2}\nload: {writers: 2, max_event_time_lead_ms: 2000}\n",
            "each needs a freshly started system",
        ),
        (
            arm,
            "truth: victoriametrics/a\nload: {writers: 2, max_event_time_lead_ms: 2000}\n",
            "truth: only a comparison of one-shot-queries or periodic-queries has it",
        ),
        (arm, "load: {writers: 2}\n", "max_event_time_lead_ms"),
        (
            arm,
            "load: {writers: 2, max_event_time_lead_ms: 2000, visibility_timeout_ms: 100}\n",
            "load.visibility_timeout_ms: only a load with visibility_probe_interval_ms has it",
        ),
    ] {
        let comparison = fixture.write_throughput_comparison(arms, rest);
        let error = failure(&fixture.asapbench(&[comparison.to_str().unwrap()]));
        assert!(error.contains(expected), "{rest}: {error}");
    }
    assert!(!fixture.0.join("runs").exists());
}

#[test]
fn every_shipped_comparison_file_reads() {
    let repository = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    for entry in std::fs::read_dir(repository.join("comparisons")).unwrap() {
        let path = entry.unwrap().path();
        let output = Command::new(env!("CARGO_BIN_EXE_asapbench"))
            .current_dir(&repository)
            .args(["system-bench", "run"])
            .arg(&path)
            .args(["--only", "none/none"])
            .output()
            .unwrap();
        let error = failure(&output);
        let in_process = std::fs::read_to_string(&path)
            .unwrap()
            .contains("system: asapplanner-in-process");
        let expected = if in_process && !cfg!(feature = "planeval") {
            "cargo build --release -p aqpbm-cli --features planeval"
        } else {
            "--only none/none: the comparison has no such arm"
        };
        assert!(error.contains(expected), "{}: {error}", path.display());
    }
}

fn stub_clickhouse() -> String {
    use std::io::{BufRead, Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let answer = |stream: std::net::TcpStream| {
        let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
        let mut stream = stream;
        loop {
            let mut length = 0;
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                return;
            }
            line.clear();
            while reader.read_line(&mut line).unwrap_or(0) > 0 && line.trim() != "" {
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = value.trim().parse().unwrap();
                }
                line.clear();
            }
            let mut body = vec![0; length];
            if reader.read_exact(&mut body).is_err() {
                return;
            }
            let sql = String::from_utf8(body).unwrap();
            let answer = if sql.contains("version()") {
                "26.1.1\n"
            } else if sql.contains("system.merges") {
                "0\n"
            } else {
                "k,s\n1,30\n2,5\n"
            };
            if write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{answer}",
                answer.len()
            )
            .is_err()
            {
                return;
            }
        }
    };
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            std::thread::spawn(move || answer(stream.unwrap()));
        }
    });
    url
}

#[test]
fn a_one_shot_comparison_with_arrivals_sends_the_queries_at_each_rate() {
    let fixture = Fixture::new("arrivals");
    let url = stub_clickhouse();
    let duckdb = fixture.0.join("duckdb");
    let duckdb = duckdb.display();
    let clickhouse = |arm: &str, rest: &str| {
        format!(
            "  - system: clickhouse\n    arm: {arm}\n    options: {{clickhouse_url: \"{url}\", cpu_and_memory: not-measured}}\n{rest}"
        )
    };
    let duckdb_arm = |arm: &str| {
        format!(
            "  - system: duckdb\n    arm: {arm}\n    options: {{duckdb_program: {duckdb}, duckdb_database: \"{{run_directory}}/{arm}.duckdb\"}}\n"
        )
    };
    let arrivals = "arrivals: {rates_per_second: [10, 40], senders: 4, warmup_seconds: 0.1, measure_seconds: 1}\n";
    let write = |arms: String, rest: &str| {
        let path = fixture.0.join("arrivals.yaml");
        std::fs::write(
            &path,
            format!(
                "name: stub-arrivals\nmeasurement: one-shot-queries\nworkloads: [events.json]\nduckdb_program: {duckdb}\narms:\n{arms}repetition: {{runs: 1}}\ntruth: duckdb/exact\nbenchmark_settings: {{idle_poll_interval_ms: 10}}\n{rest}"
            ),
        )
        .unwrap();
        path
    };
    let arms = duckdb_arm("exact")
        + &clickhouse("exact", "")
        + &clickhouse("approximate", "    query_variant: approximate\n");
    let comparison = write(arms.clone(), arrivals);
    let run = |comparison: &Path| {
        fixture.asapbench(&[comparison.to_str().unwrap(), "--run-directory", "run"])
    };
    let output = run(&comparison);
    let stdout = succeeded(&output);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stdout.contains("clickhouse/exact events: highest rate kept 40 queries per second"),
        "{stdout}"
    );
    assert!(
        stderr.contains("arm duckdb/exact runs the queries one at a time only"),
        "{stderr}"
    );
    assert!(
        stderr.contains("the arms did not send the same queries"),
        "{stderr}"
    );
    let results = fixture.0.join("run/results");
    let result = json(&results.join("clickhouse/events__exact.arrival-rates.json"));
    assert_eq!(result["queries"], serde_json::json!(["by-key", "total"]));
    assert_eq!(result["rates"][1]["planned"], 40);
    assert_eq!(result["rates"][1]["answered"], 40);
    assert_eq!(result["arrivals"]["arrival_times"], "evenly-spaced");
    let approximate = json(&results.join("clickhouse/events__approximate.arrival-rates.json"));
    assert_eq!(approximate["queries"], serde_json::json!(["by-key"]));
    assert!(!results
        .join("duckdb/events__exact.arrival-rates.json")
        .exists());
    let csv = std::fs::read_to_string(fixture.0.join("run/arrival-rates.csv")).unwrap();
    assert_eq!(csv.lines().count(), 5, "{csv}");
    assert!(csv.starts_with("system,arm,workload,queries,rate_per_second,kept_up,"));
    let commands = std::fs::read_to_string(fixture.0.join("run/command-lines.txt")).unwrap();
    assert!(commands.contains("--arrival-rates-per-second=10,40"));
    let again = succeeded(&run(&comparison));
    assert!(again.contains("clickhouse/approximate events: highest rate kept 40"));

    for (arms, rest, expected) in [
        (
            arms.clone() + &duckdb_arm("second"),
            arrivals.to_string(),
            "duckdb answers one query at a time",
        ),
        (
            arms.clone(),
            "arrivals: {rates_per_second: [2, 1]}\n".to_string(),
            "above the one before it",
        ),
        (
            arms.clone(),
            "arrivals: {rates_per_second: [1], pace: 2}\n".to_string(),
            "unknown field `pace`",
        ),
        (
            arms.clone(),
            "arrivals: {rates_per_second: [1], measure_seconds: 1}\n".to_string(),
            "measure at least 2 s",
        ),
    ] {
        let comparison = write(arms, &rest);
        let error = failure(&fixture.asapbench(&[comparison.to_str().unwrap()]));
        assert!(error.contains(expected), "{expected}: {error}");
    }
}
