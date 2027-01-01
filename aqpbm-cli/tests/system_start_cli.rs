#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const STUB_RECIPE: &str = r#"
log() { echo "$*" >> "$ASAPBENCH_STATE_DIRECTORY.log"; }
write_record() {
  cat > "$ASAPBENCH_DEPLOYMENT_RECORD" <<EOF
{"reach": {"connection": "host=$ASAPBENCH_LISTEN_ADDRESS port=$ASAPBENCH_PORT_SQL dbname=bench"},
 "version": {"image": $(json_string "${STUB_REPORTED_IMAGE:-$ASAPBENCH_VERSION_IMAGE}")},
 "resources": {"cores": $(json_string "${STUB_APPLIED_CORES:-${ASAPBENCH_CORES:-}}")},
 "state_directory": $(json_string "$ASAPBENCH_STATE_DIRECTORY")}
EOF
}
install() { log install; }
up() {
  log up "$ASAPBENCH_SYSTEM_NAME" "$ASAPBENCH_LISTEN_ADDRESS" "$ASAPBENCH_PORT_SQL" "${server_flags[@]}"
  new_state_directory
  [ -z "${STUB_UP_SECONDS:-}" ] || sleep "$STUB_UP_SECONDS"
  write_record
}
restart() { log restart; existing_state_directory; write_record; }
down() { log down; }
"#;

struct Fixture(PathBuf);

impl Fixture {
    fn new(test: &str) -> Fixture {
        let root = std::env::temp_dir().join(format!(
            "asapbench-system-start-{}-{test}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("stub.sh"), STUB_RECIPE).unwrap();
        Fixture(root)
    }

    fn system_file(&self, extra: &str) -> PathBuf {
        let path = self.0.join("stub-postgresql.yaml");
        std::fs::write(
            &path,
            format!(
                "adapter: postgresql\n\
                 started_by: benchmark\n\
                 recipe: {}\n\
                 version: {{image: \"stub@sha256:1\"}}\n\
                 flags: [-a, \"-b c\"]\n\
                 placement: {{listen_address: 127.0.0.1, ports: {{sql: 5999}}, state_directory: {}}}\n\
                 cpu_and_memory: not-measured\n{extra}",
                self.0.join("stub.sh").display(),
                self.state().display()
            ),
        )
        .unwrap();
        path
    }

    fn state(&self) -> PathBuf {
        self.0.join("state")
    }

    fn log(&self) -> Vec<String> {
        std::fs::read_to_string(self.0.join("state.log"))
            .unwrap_or_default()
            .lines()
            .map(String::from)
            .collect()
    }

    fn asapbench(&self, arguments: &[&str], environment: &[(&str, &str)]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_asapbench"))
            .current_dir(&self.0)
            .arg("system-bench")
            .args(arguments)
            .envs(environment.iter().copied())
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
fn the_victoriametrics_recipe_parses_with_the_helpers() {
    let recipe =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../systems/recipes/victoriametrics.sh");
    let script = aqpbm_cli::system_start::recipe_script(&std::fs::read_to_string(recipe).unwrap());
    let output = Command::new("bash")
        .arg("-n")
        .arg("-c")
        .arg(&script)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let file = aqpbm_cli::system_file::SystemFile::read(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("../systems/victoriametrics.yaml"),
    )
    .unwrap();
    assert_eq!(
        file.flags,
        ["-search.latencyOffset=0", "-search.disableCache=true"]
    );
}

#[test]
fn start_restart_and_stop_run_the_recipe_and_keep_the_deployment_record() {
    let fixture = Fixture::new("lifecycle");
    let system = fixture.system_file("");
    let system = system.to_str().unwrap();
    let error = failure(&fixture.asapbench(&["start", system], &[]));
    assert!(error.contains("--skip-listening-socket-check"), "{error}");
    assert!(!fixture.state().join("deployment.json").exists());

    let skip = "--skip-listening-socket-check";
    let printed = succeeded(&fixture.asapbench(&["start", system, skip], &[]));
    let record_path = fixture.state().join("deployment.json");
    assert_eq!(printed.trim(), record_path.to_str().unwrap());
    let log = fixture.log();
    assert_eq!(
        log[log.len() - 2..],
        ["install", "up stub-postgresql 127.0.0.1 5999 -a -b c"]
    );
    assert!(fixture.state().join(".asapbench-state-directory").is_file());
    let record = json(&record_path);
    assert_eq!(
        record["reach"]["connection"],
        "host=127.0.0.1 port=5999 dbname=bench"
    );
    assert_eq!(record["machine"], "local");
    assert_eq!(record["listening_sockets_checked"], false);
    let restart = record["restart"].as_str().unwrap();
    assert!(
        restart.contains("system-bench restart") && restart.ends_with(skip),
        "{restart}"
    );
    assert!(record["stop"]
        .as_str()
        .unwrap()
        .contains("system-bench stop"));

    let error = failure(&fixture.asapbench(&["start", system, skip], &[]));
    assert!(error.contains("stop it first"), "{error}");

    succeeded(&fixture.asapbench(&["restart", system, skip], &[]));
    assert_eq!(fixture.log().last().unwrap(), "restart");

    let check = fixture.asapbench(&["check", system], &[]);
    let report = String::from_utf8_lossy(&check.stdout);
    assert!(
        report.contains("listen address") && report.contains("the system is running"),
        "{report}"
    );

    succeeded(&fixture.asapbench(&["stop", system], &[]));
    assert_eq!(fixture.log().last().unwrap(), "down");
    assert!(!record_path.exists());
    let error = failure(&fixture.asapbench(&["restart", system, skip], &[]));
    assert!(error.contains("is not running"), "{error}");
}

#[test]
fn a_server_flag_given_to_start_follows_the_system_files_flags() {
    let fixture = Fixture::new("server-flag");
    let system = fixture.system_file("");
    let system = system.to_str().unwrap();
    let skip = "--skip-listening-socket-check";
    let error = failure(&fixture.asapbench(&["start", system, skip, "--server-flag=-d\ne"], &[]));
    assert!(error.contains("holds a line break"), "{error}");
    succeeded(&fixture.asapbench(
        &[
            "start",
            system,
            skip,
            "--server-flag",
            "--stream-start-ms=5",
            "--server-flag=-e f",
        ],
        &[],
    ));
    assert_eq!(
        fixture.log().last().unwrap(),
        "up stub-postgresql 127.0.0.1 5999 -a -b c --stream-start-ms=5 -e f"
    );
    succeeded(&fixture.asapbench(&["stop", system], &[]));
}

#[test]
fn a_started_system_that_is_not_the_stated_one_is_stopped() {
    let fixture = Fixture::new("checks");
    let skip = "--skip-listening-socket-check";
    let system = fixture.system_file("");
    let error = failure(&fixture.asapbench(
        &["start", system.to_str().unwrap(), skip],
        &[("STUB_REPORTED_IMAGE", "stub@sha256:2")],
    ));
    assert!(
        error.contains("version.image: the system file says stub@sha256:1, the running system reports stub@sha256:2")
            && error.contains("the system was stopped"),
        "{error}"
    );
    assert_eq!(fixture.log().last().unwrap(), "down");
    assert!(!fixture.state().join("deployment.json").exists());

    let system = fixture.system_file("resources: {cores: \"1,2\"}\n");
    let error = failure(&fixture.asapbench(
        &["start", system.to_str().unwrap(), skip],
        &[("STUB_APPLIED_CORES", "1")],
    ));
    assert!(
        error.contains("resources.cores: the system file says 1,2, the recipe applied '1'"),
        "{error}"
    );
    assert_eq!(fixture.log().last().unwrap(), "down");
    succeeded(&fixture.asapbench(
        &["start", system.to_str().unwrap(), skip],
        &[("STUB_APPLIED_CORES", "1-2")],
    ));
    succeeded(&fixture.asapbench(&["stop", system.to_str().unwrap()], &[]));

    // A recipe that does not know a limit does not report it either.
    let system = fixture.system_file("resources: {disk_write_limit: 50m}\n");
    let error = failure(&fixture.asapbench(&["start", system.to_str().unwrap(), skip], &[]));
    assert!(
        error.contains(
            "resources.disk_write_limit: the system file says 50m, the recipe applied ''"
        ),
        "{error}"
    );
    assert_eq!(fixture.log().last().unwrap(), "down");
}

#[test]
fn a_state_directory_the_benchmark_did_not_make_is_never_deleted() {
    let fixture = Fixture::new("state");
    std::fs::create_dir_all(fixture.state()).unwrap();
    std::fs::write(fixture.state().join("keep"), "data").unwrap();
    let system = fixture.system_file("");
    let error = failure(&fixture.asapbench(
        &[
            "start",
            system.to_str().unwrap(),
            "--skip-listening-socket-check",
        ],
        &[],
    ));
    assert!(error.contains("was not made by the benchmark"), "{error}");
    assert!(fixture.state().join("keep").is_file());
    assert_eq!(fixture.log().last().unwrap(), "down");
    let check = fixture.asapbench(&["check", system.to_str().unwrap()], &[]);
    assert!(!check.status.success());
    let report = String::from_utf8_lossy(&check.stdout);
    assert!(report.contains("start refuses it"), "{report}");
}

#[test]
fn run_starts_a_system_before_its_arms_and_stops_it_after_them_also_on_failure() {
    let fixture = Fixture::new("run");
    let system = fixture.system_file("");
    let psql = fixture.0.join("psql");
    std::fs::write(&psql, "#!/bin/sh\nexit 1\n").unwrap();
    Command::new("chmod")
        .arg("755")
        .arg(&psql)
        .status()
        .unwrap();
    std::fs::write(
        fixture.0.join("events.json"),
        serde_json::json!({
            "name": "events",
            "one_shot_queries": [
                {"id": "total", "group_by_column_positions": [],
                 "texts": [{"language": "Sql", "text": "SELECT SUM(v) FROM events"}]}
            ]
        })
        .to_string(),
    )
    .unwrap();
    let comparison = fixture.0.join("comparison.yaml");
    std::fs::write(
        &comparison,
        format!(
            "name: started\n\
             measurement: one-shot-queries\n\
             workloads: [events.json]\n\
             arms:\n\
             \x20 - system: {}\n\
             \x20   arm: exact\n\
             \x20   options: {{postgresql_program: {}}}\n",
            system.display(),
            psql.display()
        ),
    )
    .unwrap();
    let comparison = comparison.to_str().unwrap();
    let skip = "--skip-listening-socket-check";
    let error =
        failure(&fixture.asapbench(&["run", comparison, "--run-directory", "run", skip], &[]));
    assert!(error.contains("arm postgresql/exact"), "{error}");
    assert_eq!(
        fixture.log(),
        [
            "install",
            "up stub-postgresql 127.0.0.1 5999 -a -b c",
            "down"
        ]
    );
    assert!(!fixture.state().join("deployment.json").exists());
    let lines = std::fs::read_to_string(fixture.0.join("run/command-lines.txt")).unwrap();
    let lines: Vec<&str> = lines.lines().collect();
    assert!(
        lines[1].contains("system-bench start") && lines[1].ends_with(skip),
        "{lines:?}"
    );
    assert!(
        lines[2].contains("'--postgresql-connection=host=127.0.0.1 port=5999 dbname=bench'")
            && lines[2].contains("--cpu-and-memory=not-measured")
            && lines[2].contains("'--postgresql-restart-command="),
        "{lines:?}"
    );
    assert!(lines[3].contains("system-bench stop"), "{lines:?}");

    failure(&fixture.asapbench(
        &[
            "run",
            comparison,
            "--run-directory",
            "run-kept",
            skip,
            "--keep-running",
        ],
        &[],
    ));
    assert_eq!(
        fixture.log().last().unwrap(),
        "up stub-postgresql 127.0.0.1 5999 -a -b c"
    );
    assert!(fixture.state().join("deployment.json").is_file());
    succeeded(&fixture.asapbench(&["stop", system.to_str().unwrap()], &[]));
}

fn wait_for_log(fixture: &Fixture, line: &str) {
    for _ in 0..200 {
        if fixture.log().iter().any(|logged| logged.starts_with(line)) {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    panic!("the recipe never logged {line}: {:?}", fixture.log());
}

#[test]
fn an_interrupted_start_stops_the_system_and_fails() {
    let fixture = Fixture::new("interrupted-start");
    let system = fixture.system_file("");
    let mut child = Command::new(env!("CARGO_BIN_EXE_asapbench"))
        .current_dir(&fixture.0)
        .args([
            "system-bench",
            "start",
            system.to_str().unwrap(),
            "--skip-listening-socket-check",
        ])
        .env("STUB_UP_SECONDS", "2")
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    wait_for_log(&fixture, "up ");
    unsafe {
        libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
    }
    assert!(!child.wait().unwrap().success());
    std::thread::sleep(std::time::Duration::from_millis(2500));
    assert_eq!(fixture.log().last().unwrap(), "down");
    assert!(!fixture.state().join("deployment.json").exists());
}

#[test]
fn an_interrupted_run_stops_the_system_it_started_and_fails() {
    use std::os::unix::process::CommandExt;
    let fixture = Fixture::new("interrupted-run");
    let system = fixture.system_file("");
    let psql = fixture.0.join("psql");
    std::fs::write(&psql, "#!/bin/sh\nsleep 30\n").unwrap();
    Command::new("chmod")
        .arg("755")
        .arg(&psql)
        .status()
        .unwrap();
    std::fs::write(
        fixture.0.join("events.json"),
        serde_json::json!({
            "name": "events",
            "one_shot_queries": [
                {"id": "total", "group_by_column_positions": [],
                 "texts": [{"language": "Sql", "text": "SELECT SUM(v) FROM events"}]}
            ]
        })
        .to_string(),
    )
    .unwrap();
    let comparison = fixture.0.join("comparison.yaml");
    std::fs::write(
        &comparison,
        format!(
            "name: interrupted\n\
             measurement: one-shot-queries\n\
             workloads: [events.json]\n\
             arms:\n\
             \x20 - system: {}\n\
             \x20   arm: exact\n\
             \x20   options: {{postgresql_program: {}}}\n",
            system.display(),
            psql.display()
        ),
    )
    .unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_asapbench"))
        .current_dir(&fixture.0)
        .args([
            "system-bench",
            "run",
            comparison.to_str().unwrap(),
            "--run-directory",
            "run",
            "--skip-listening-socket-check",
        ])
        .process_group(0)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    wait_for_log(&fixture, "up ");
    std::thread::sleep(std::time::Duration::from_millis(500));
    unsafe {
        libc::kill(-(child.id() as libc::pid_t), libc::SIGINT);
    }
    assert!(!child.wait().unwrap().success());
    assert_eq!(fixture.log().last().unwrap(), "down");
    assert!(!fixture.state().join("deployment.json").exists());
}

#[cfg(target_os = "linux")]
#[test]
fn start_lists_the_listening_sockets_of_the_systems_processes() {
    let fixture = Fixture::new("sockets");
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    std::fs::write(
        fixture.0.join("listener.sh"),
        r#"
up() {
  new_state_directory
  python3 -m http.server --bind "$ASAPBENCH_LISTEN_ADDRESS" "$ASAPBENCH_PORT_HTTP" </dev/null >/dev/null 2>&1 &
  echo $! > "$ASAPBENCH_STATE_DIRECTORY/pid"
  for _ in $(seq 1 50); do
    (exec 3<>"/dev/tcp/$ASAPBENCH_LISTEN_ADDRESS/$ASAPBENCH_PORT_HTTP") 2>/dev/null && break
    sleep 0.1
  done
  cat > "$ASAPBENCH_DEPLOYMENT_RECORD" <<RECORD
{"reach": {"url": "http://$ASAPBENCH_LISTEN_ADDRESS:$ASAPBENCH_PORT_HTTP"},
 "cpu_and_memory": {"process": {"id": $(cat "$ASAPBENCH_STATE_DIRECTORY/pid")}},
 "version": {"program": "python3"},
 "state_directory": $(json_string "$ASAPBENCH_STATE_DIRECTORY")}
RECORD
}
down() { [ ! -f "$ASAPBENCH_STATE_DIRECTORY/pid" ] || kill "$(cat "$ASAPBENCH_STATE_DIRECTORY/pid")" 2>/dev/null || true; }
"#,
    )
    .unwrap();
    let system = fixture.0.join("listener.yaml");
    std::fs::write(
        &system,
        format!(
            "adapter: clickhouse\n\
             started_by: benchmark\n\
             recipe: {}\n\
             version: {{program: python3}}\n\
             placement: {{listen_address: 127.0.0.1, ports: {{http: {port}}}, state_directory: {}}}\n",
            fixture.0.join("listener.sh").display(),
            fixture.state().display()
        ),
    )
    .unwrap();
    let system = system.to_str().unwrap();
    succeeded(&fixture.asapbench(&["start", system], &[]));
    let record = json(&fixture.state().join("deployment.json"));
    assert_eq!(record["listening_sockets_checked"], true);
    assert_eq!(
        record["listening_sockets"],
        serde_json::json!([format!("127.0.0.1:{port}")])
    );
    succeeded(&fixture.asapbench(&["stop", system], &[]));
    std::thread::sleep(std::time::Duration::from_millis(500));
    assert!(std::net::TcpStream::connect(("127.0.0.1", port)).is_err());
}

fn periodic_workload(name: &str, start_ms: i64) -> String {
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
                    cardinality: 1,
                    skewness: 0.0,
                }],
                series_num: 1,
                start_ms,
                sample_interval_ms: 1_000,
                duration_ms: 30_000,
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

#[test]
fn the_data_start_replaces_its_placeholder_and_run_starts_the_system_with_each_workloads_own() {
    let fixture = Fixture::new("data-start");
    std::fs::write(
        fixture.0.join("streaming.sh"),
        r#"
log() { echo "$*" >> "$ASAPBENCH_STATE_DIRECTORY.log"; }
up() {
  log up "${server_flags[@]}"
  new_state_directory
  cat > "$ASAPBENCH_DEPLOYMENT_RECORD" <<RECORD
{"reach": {"url": "http://127.0.0.1:9"}, "version": {"image": "stub@sha256:1"},
 "state_directory": $(json_string "$ASAPBENCH_STATE_DIRECTORY")}
RECORD
}
down() { log down; }
"#,
    )
    .unwrap();
    let system = fixture.0.join("streaming.yaml");
    std::fs::write(
        &system,
        format!(
            "adapter: victoriametrics\n\
             started_by: benchmark\n\
             recipe: {}\n\
             version: {{image: \"stub@sha256:1\"}}\n\
             flags: [-a, \"--stream-start-ms={{data_start_ms}}\"]\n\
             placement: {{listen_address: 127.0.0.1, state_directory: {}}}\n\
             cpu_and_memory: not-measured\n",
            fixture.0.join("streaming.sh").display(),
            fixture.state().display()
        ),
    )
    .unwrap();
    let system = system.to_str().unwrap();
    let skip = "--skip-listening-socket-check";
    let started = fixture.asapbench(&["start", system, skip], &[]);
    succeeded(&started);
    assert!(
        String::from_utf8_lossy(&started.stderr).contains(
            "the flag --stream-start-ms={data_start_ms} is left out: no data start was given"
        ),
        "{}",
        String::from_utf8_lossy(&started.stderr)
    );
    succeeded(&fixture.asapbench(&["stop", system], &[]));
    succeeded(&fixture.asapbench(&["start", system, skip, "--data-start-ms", "-5"], &[]));
    succeeded(&fixture.asapbench(&["stop", system], &[]));
    assert_eq!(
        fixture.log(),
        ["up -a", "down", "up -a --stream-start-ms=-5", "down"]
    );

    std::fs::remove_file(fixture.0.join("state.log")).unwrap();
    std::fs::write(fixture.0.join("w.json"), periodic_workload("w", 60_000)).unwrap();
    let comparison = fixture.0.join("comparison.yaml");
    std::fs::write(
        &comparison,
        format!(
            "name: streaming\n\
             measurement: periodic-queries\n\
             workloads: [w.json]\n\
             max_core_busy: 1.0\n\
             repetition: {{runs: 1, warmup_runs: 0}}\n\
             arms:\n\
             \x20 - system: {system}\n\
             \x20   arm: streaming\n"
        ),
    )
    .unwrap();
    let error = failure(&fixture.asapbench(
        &[
            "run",
            comparison.to_str().unwrap(),
            "--run-directory",
            "run",
            skip,
        ],
        &[],
    ));
    assert!(error.contains("arm victoriametrics/streaming"), "{error}");
    assert_eq!(fixture.log(), ["up -a --stream-start-ms=60000", "down"]);
    let lines = std::fs::read_to_string(fixture.0.join("run/command-lines.txt")).unwrap();
    assert!(
        lines
            .lines()
            .any(|line| line.contains("system-bench start")
                && line.ends_with("--data-start-ms=60000")),
        "{lines}"
    );
}
