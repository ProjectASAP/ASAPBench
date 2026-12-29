//! `asapbench system-bench periodic-queries` and `periodic-report` on the fake engine.

use std::path::{Path, PathBuf};
use std::process::Command;

use aqpbm_core::harness::data::DataRecord;
use aqpbm_core::harness::engine::{QueryLanguage, QueryText, WorkloadQuery, WorkloadSpec};
use aqpbm_core::harness::run_directory::RunDirectory;
use aqpbm_datagen::{DataDistribution, SeriesLabelSpec, TimeSeriesDescription, UniformParameter};

fn workload(name: &str) -> WorkloadSpec {
    WorkloadSpec::periodic(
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
    )
}

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn fixture(test: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "asapbench-benchmark-external-{}-{test}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let run = RunDirectory::create_at(&root.join("run")).unwrap();
    for name in ["w1", "w2"] {
        write(
            &run.path().join(format!("workloads/{name}.json")),
            &serde_json::to_string(&workload(name)).unwrap(),
        );
    }
    let plans = run.path().join("plans");
    write(
        &plans.join("v1/variant.json"),
        r#"{"substitutions_allowed": false}"#,
    );
    write(&plans.join("v1/w1.plan.json"), "{}");
    write(
        &plans.join("v1/w2.no-plan.json"),
        r#"{"reason": "ExcludedByDeployment"}"#,
    );
    write(
        &plans.join("v2/variant.json"),
        r#"{"substitutions_allowed": true}"#,
    );
    write(&plans.join("v2/w1.plan.json"), "{}");
    write(&plans.join("v2/w2.plan.json"), "{}");
    run.path().to_path_buf()
}

fn asapbench(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_asapbench"))
        .args(args)
        .output()
        .unwrap()
}

/// X1: a fake engine runs every cell, and the report has one row per cell.
#[test]
fn a_fake_engine_runs_and_reports() {
    let run = fixture("x1");
    let run_directory = run.to_str().unwrap();
    let out = asapbench(&[
        "system-bench",
        "periodic-queries",
        "--run-directory",
        run_directory,
        "--system",
        "fake",
        "--warmup-runs",
        "0",
        "--runs",
        "1",
        "--max-core-busy",
        "1.0",
    ]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let engine_run = std::fs::read_dir(run.join("results/fake"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| {
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("engine-run-")
        })
        .unwrap();
    let record: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(engine_run).unwrap()).unwrap();
    assert_eq!(record["harness_version"], system_bench::HARNESS_VERSION);
    assert!(system_bench::HARNESS_VERSION.starts_with(env!("CARGO_PKG_VERSION")));
    assert!(
        record["machine"]["logical_cores"].as_u64().unwrap() > 0,
        "{record}"
    );
    let out = asapbench(&[
        "system-bench",
        "periodic-report",
        "--run-directory",
        run_directory,
        "--truth",
        "fake/v2",
    ]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let summary = std::fs::read_to_string(run.join("summary.csv")).unwrap();
    assert_eq!(summary.lines().count(), 5, "{summary}");
    assert!(
        summary
            .lines()
            .any(|line| line.starts_with("w1,fake,v1,ok,thread,")),
        "{summary}"
    );
    assert!(
        summary
            .lines()
            .any(|line| line.starts_with("w2,fake,v1,no plan: ExcludedByDeployment")),
        "{summary}"
    );
    let _ = std::fs::remove_dir_all(run.parent().unwrap());
}

/// X2: an unknown engine names the known ones.
#[test]
fn an_unknown_engine_names_the_known_engines() {
    let run = fixture("x2");
    let out = asapbench(&[
        "system-bench",
        "periodic-queries",
        "--run-directory",
        run.to_str().unwrap(),
        "--system",
        "no-such-engine",
    ]);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("clickhouse") && stderr.contains("fake"),
        "{stderr}"
    );
    let _ = std::fs::remove_dir_all(run.parent().unwrap());
}

/// X3: the clickhouse engine needs the server and its cgroup directory.
#[test]
fn the_clickhouse_engine_needs_its_server() {
    let run = fixture("x3");
    let out = asapbench(&[
        "system-bench",
        "periodic-queries",
        "--run-directory",
        run.to_str().unwrap(),
        "--system",
        "clickhouse",
        "--clickhouse-url",
        "http://10.0.0.2:8123",
    ]);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("--clickhouse-url") && stderr.contains("--server-cgroup-directory"),
        "{stderr}"
    );
    let _ = std::fs::remove_dir_all(run.parent().unwrap());
}

/// X4: engine `victoriametrics` needs its server, cgroup directory and
/// config file; it takes any warm-up and run count with a restart command,
/// since it runs one install at a time and an arm with a plan file is
/// refused more than one run when it installs.
#[test]
fn the_victoriametrics_engine_needs_its_server() {
    let run = fixture("x4");
    let base = [
        "system-bench",
        "periodic-queries",
        "--run-directory",
        run.to_str().unwrap(),
        "--system",
        "victoriametrics",
    ];
    let out = asapbench(&base);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("--victoriametrics-url"), "{stderr}");
    let mut with_server = base.to_vec();
    with_server.extend([
        "--victoriametrics-url",
        "http://127.0.0.1:1",
        "--server-cgroup-directory",
        "/sys/fs/cgroup/system.slice/docker-1.scope",
        "--victoriametrics-stream-aggregation-config",
        "/data/victoriametrics/config/stream-aggregation.yaml",
    ]);
    let out = asapbench(&with_server);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("--warmup-runs 0 --runs 1")
            && stderr.contains("--victoriametrics-restart-command"),
        "{stderr}"
    );
    with_server.extend(["--victoriametrics-restart-command", "true"]);
    let out = asapbench(&with_server);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!stderr.contains("--warmup-runs 0 --runs 1"), "{stderr}");
    assert!(stderr.contains("127.0.0.1:1"), "{stderr}");
    let _ = std::fs::remove_dir_all(run.parent().unwrap());
}

#[test]
fn the_asapquery_backend_and_asapdb_engines_need_their_server_and_one_run() {
    needs_its_server_and_one_run("asapquery-backend");
    needs_its_server_and_one_run("asapdb");
}

fn needs_its_server_and_one_run(system: &str) {
    let run = fixture(&format!("one-run-{system}"));
    let url = format!("--{system}-url");
    let restart_command = format!("--{system}-restart-command");
    let base = [
        "system-bench",
        "periodic-queries",
        "--run-directory",
        run.to_str().unwrap(),
        "--system",
        system,
    ];
    let out = asapbench(&base);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains(&url), "{stderr}");
    let mut with_server = base.to_vec();
    with_server.extend([
        url.as_str(),
        "http://127.0.0.1:1",
        "--server-cgroup-directory",
        "/sys/fs/cgroup/system.slice/docker-1.scope",
    ]);
    let out = asapbench(&with_server);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("--warmup-runs 0 --runs 1"), "{stderr}");
    with_server.extend([restart_command.as_str(), "true"]);
    let out = asapbench(&with_server);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!stderr.contains("--warmup-runs 0 --runs 1"), "{stderr}");
    assert!(stderr.contains("127.0.0.1:1"), "{stderr}");
    let _ = std::fs::remove_dir_all(run.parent().unwrap());
}

#[test]
fn the_fake_engine_refuses_server_flags() {
    let run = fixture("x6");
    let out = asapbench(&[
        "system-bench",
        "periodic-queries",
        "--run-directory",
        run.to_str().unwrap(),
        "--system",
        "fake",
        "--asapquery-backend-url",
        "http://127.0.0.1:1",
    ]);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("--asapquery-backend-url"), "{stderr}");
    let _ = std::fs::remove_dir_all(run.parent().unwrap());
}

#[test]
fn the_clickhouse_engine_refuses_speed() {
    let run = fixture("clickhouse-speed");
    let out = asapbench(&[
        "system-bench",
        "periodic-queries",
        "--run-directory",
        run.to_str().unwrap(),
        "--system",
        "clickhouse",
        "--clickhouse-url",
        "http://127.0.0.1:1",
        "--server-cgroup-directory",
        "/sys/fs/cgroup/system.slice/docker-1.scope",
        "--speed",
        "2",
    ]);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("--speed") && !stderr.contains("127.0.0.1:1"),
        "{stderr}"
    );
    let _ = std::fs::remove_dir_all(run.parent().unwrap());
}

#[test]
fn the_fake_and_clickhouse_engines_refuse_the_restart_commands() {
    let clickhouse = [
        "clickhouse",
        "--clickhouse-url",
        "http://127.0.0.1:1",
        "--server-cgroup-directory",
        "/sys/fs/cgroup/system.slice/docker-1.scope",
    ];
    for flag in [
        "--victoriametrics-restart-command",
        "--asapquery-backend-restart-command",
    ] {
        for engine in [&["fake"][..], &clickhouse[..]] {
            let run = fixture(&format!("refuses-{}{flag}", engine[0]));
            let mut args = vec![
                "system-bench",
                "periodic-queries",
                "--run-directory",
                run.to_str().unwrap(),
                "--system",
            ];
            args.extend_from_slice(engine);
            args.extend([flag, "true"]);
            let out = asapbench(&args);
            assert!(!out.status.success(), "{engine:?} {flag}");
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(
                stderr.contains(flag) && !stderr.contains("127.0.0.1:1"),
                "{engine:?} {flag}: {stderr}"
            );
            let _ = std::fs::remove_dir_all(run.parent().unwrap());
        }
    }
}

#[test]
fn write_throughput_names_its_engines_and_needs_the_precompute_engine_url() {
    let run = fixture("write-throughput");
    let run_directory = run.to_str().unwrap();
    let base = [
        "system-bench",
        "write-throughput",
        "--run-directory",
        run_directory,
        "--workload",
        "w1",
        "--writers",
        "2",
        "--max-event-time-lead-ms",
        "2000",
        "--system",
    ];
    let out = asapbench(&[&base[..], &["fake"]].concat());
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("asapquery-precompute-engine"), "{stderr}");

    let out = asapbench(&[&base[..], &["asapquery-precompute-engine"]].concat());
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("--asapquery-precompute-engine-url") && stderr.contains("--server-pid"),
        "{stderr}"
    );
    let _ = std::fs::remove_dir_all(run.parent().unwrap());
}

#[test]
fn a_system_file_names_the_system_and_its_options() {
    let run = fixture("system-file");
    let system = run.parent().unwrap().join("fake.yaml");
    write(&system, "adapter: fake\nstarted_by: adapter\n");
    let out = asapbench(&[
        "system-bench",
        "periodic-queries",
        "--run-directory",
        run.to_str().unwrap(),
        "--system",
        system.to_str().unwrap(),
        "--warmup-runs",
        "0",
        "--runs",
        "1",
        "--max-core-busy",
        "1.0",
    ]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("w1 v1"), "{stdout}");
    assert!(run.join("results/fake/w1__v1.cell.json").is_file());
    write(
        &system,
        "adapter: fake\nstarted_by: adapter\noptions: {clickhouse_url: \"http://127.0.0.1:1\"}\n",
    );
    let out = asapbench(&[
        "system-bench",
        "periodic-queries",
        "--run-directory",
        run.to_str().unwrap(),
        "--system",
        system.to_str().unwrap(),
    ]);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("fake has no option clickhouse_url"),
        "{stderr}"
    );
    let _ = std::fs::remove_dir_all(run.parent().unwrap());
}

#[test]
fn a_server_system_says_where_its_cpu_and_memory_are_read() {
    let run = fixture("not-measured");
    let base = [
        "system-bench",
        "periodic-queries",
        "--run-directory",
        run.to_str().unwrap(),
        "--warmup-runs",
        "0",
        "--runs",
        "1",
        "--system",
    ];
    let system = run.parent().unwrap().join("victoriametrics.yaml");
    write(
        &system,
        "adapter: victoriametrics\nstarted_by: someone-else\nreach: {url: \"http://127.0.0.1:1\"}\n",
    );
    let out = asapbench(&[&base[..], &[system.to_str().unwrap()]].concat());
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("cpu_and_memory: not-measured"), "{stderr}");
    assert!(!stderr.contains("127.0.0.1:1"), "{stderr}");
    let out = asapbench(
        &[
            &base[..],
            &[
                "victoriametrics",
                "--server-cgroup-directory",
                "/sys/fs/cgroup/x.scope",
                "--cpu-and-memory",
                "not-measured",
            ],
        ]
        .concat(),
    );
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("cannot be used with"), "{stderr}");
    let _ = std::fs::remove_dir_all(run.parent().unwrap());
}
