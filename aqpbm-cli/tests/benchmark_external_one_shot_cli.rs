use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use aqpbm_core::harness::engine::{
    LoadStatements, OneShotQuery, QueryLanguage, QueryText, SqlDialect, TableSource, WorkloadSpec,
};

struct Fixture(PathBuf);

impl Fixture {
    fn new(test: &str) -> Fixture {
        let root = std::env::temp_dir().join(format!(
            "approxbench-one-shot-{}-{test}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        for sub in [
            "run/workloads",
            "run/data",
            "run/plans",
            "run/results",
            "source",
        ] {
            std::fs::create_dir_all(root.join(sub)).unwrap();
        }
        Fixture(root)
    }

    fn run(&self) -> PathBuf {
        self.0.join("run")
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn sql(text: &str) -> QueryText {
    QueryText {
        language: QueryLanguage::Sql,
        text: text.into(),
        dialect: None,
    }
}

fn workload() -> WorkloadSpec {
    WorkloadSpec::one_shot(
        "events".into(),
        vec![TableSource {
            name: "events".into(),
            file_name: "events.csv".into(),
            url: None,
            rows: 4,
            load_statements: vec![LoadStatements {
                dialect: SqlDialect::new("DuckDb"),
                statements: vec![
                    "CREATE TABLE events (k INTEGER, v DOUBLE)".into(),
                    "INSERT INTO events SELECT * FROM read_csv('{file}')".into(),
                ],
            }],
        }],
        vec![
            OneShotQuery {
                id: "total".into(),
                texts: vec![sql("SELECT SUM(v), COUNT(*) FROM events")],
                group_by_column_positions: Vec::new(),
                variants: BTreeMap::new(),
            },
            OneShotQuery {
                id: "by-key".into(),
                texts: vec![sql("SELECT k, SUM(v) FROM events GROUP BY k")],
                group_by_column_positions: vec![0],
                variants: BTreeMap::from([(
                    "approximate".to_string(),
                    vec![sql("SELECT k, SUM(v) * 1.0 FROM events GROUP BY k")],
                )]),
            },
        ],
    )
}

fn write_workload(run: &Path) {
    std::fs::write(
        run.join("workloads/events.json"),
        serde_json::to_string_pretty(&workload()).unwrap(),
    )
    .unwrap();
}

fn approxbench(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_approxbench"))
        .arg("system-bench")
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn an_unknown_engine_and_a_missing_database_are_refused() {
    let fixture = Fixture::new("refused");
    write_workload(&fixture.run());
    let run = fixture.run();
    let run = run.to_str().unwrap();
    let common = [
        "one-shot-queries",
        "--run-directory",
        run,
        "--workload",
        "events",
        "--arm",
        "exact",
    ];
    let output = approxbench(&[&common[..], &["--system", "sqlite"]].concat());
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("duckdb, clickhouse, pilotdb"));
    let output = approxbench(&[&common[..], &["--system", "pilotdb"]].concat());
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("--duckdb-database"));
    let output = approxbench(&[&common[..], &["--system", "postgresql"]].concat());
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("--postgresql-connection"));
    let output = approxbench(&[&common[..], &["--system", "druid"]].concat());
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("--druid-url"));
    let output = approxbench(&[
        "one-shot-report",
        "--run-directory",
        run,
        "--truth",
        "duckdb",
    ]);
    assert!(!output.status.success());
}

#[test]
fn a_dialect_no_system_reads_is_refused() {
    let fixture = Fixture::new("dialect");
    let run = fixture.run();
    let mut spec = workload();
    spec.one_shot_queries[0].texts[0].dialect = Some(SqlDialect::new("SQLite"));
    std::fs::write(
        run.join("workloads/events.json"),
        serde_json::to_string_pretty(&spec).unwrap(),
    )
    .unwrap();
    let output = approxbench(&[
        "one-shot-queries",
        "--run-directory",
        run.to_str().unwrap(),
        "--workload",
        "events",
        "--arm",
        "exact",
        "--system",
        "duckdb",
        "--duckdb-database",
        "/nonexistent",
    ]);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("unknown variant `SQLite`, expected one of `DuckDb`, `ClickHouse`"),
        "{stderr}"
    );
}

#[test]
fn duckdb_loads_runs_and_reports_against_itself() {
    let Ok(duckdb) = std::env::var("AQPBM_DUCKDB") else {
        return;
    };
    let fixture = Fixture::new("duckdb");
    let run = fixture.run();
    write_workload(&run);
    std::fs::write(
        fixture.0.join("source/events.csv"),
        "k,v\n1,10\n1,20\n2,5\n3,1\n",
    )
    .unwrap();
    let database = fixture.0.join("events.db");
    for (configuration, variant) in [
        ("exact", &[][..]),
        ("exact-again", &[][..]),
        ("approximate", &["--query-variant", "approximate"][..]),
    ] {
        let output = approxbench(
            &[
                &[
                    "one-shot-queries",
                    "--run-directory",
                    run.to_str().unwrap(),
                    "--system",
                    "duckdb",
                    "--workload",
                    "events",
                    "--arm",
                    configuration,
                    "--duckdb-program",
                    &duckdb,
                    "--duckdb-database",
                    database.to_str().unwrap(),
                    "--duckdb-threads",
                    "2",
                    "--table-files-directory",
                    fixture.0.join("source").to_str().unwrap(),
                    "--runs",
                    "2",
                ],
                variant,
            ]
            .concat(),
        );
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains(&format!(
            "results/duckdb/events__{configuration}.one-shot.json"
        )));
    }
    let first: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(run.join("results/duckdb/events__exact.one-shot.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(first["tables"][0]["loaded_in_this_run"], true);
    let again: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(run.join("results/duckdb/events__exact-again.one-shot.json"))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(again["tables"][0]["loaded_in_this_run"], false);
    let approximate: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(run.join("results/duckdb/events__approximate.one-shot.json"))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(approximate["query_variant"], "approximate");
    assert_eq!(approximate["queries"].as_array().unwrap().len(), 1);
    assert_eq!(
        approximate["queries"][0]["sql"],
        "SELECT k, SUM(v) * 1.0 FROM events GROUP BY k"
    );
    let output = approxbench(&[
        "one-shot-report",
        "--run-directory",
        run.to_str().unwrap(),
        "--truth",
        "duckdb/exact",
        "--baseline",
        "duckdb/exact",
    ]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let summary = std::fs::read_to_string(run.join("one-shot-summary.csv")).unwrap();
    let rows: Vec<std::collections::HashMap<String, String>> =
        csv::Reader::from_reader(summary.as_bytes())
            .deserialize()
            .collect::<Result<_, _>>()
            .unwrap();
    assert_eq!(rows.len(), 5, "{summary}");
    for row in &rows {
        assert_eq!(row["status"], "ok", "{row:?}");
        assert_eq!(row["target_relative_error"], "", "{row:?}");
        assert_eq!(row["max_relative_error"], "0", "{row:?}");
        assert!(row["engine_time_covers"].contains(".timer"), "{row:?}");
        assert!(!row["hot_median_wall_seconds"].is_empty(), "{row:?}");
        assert!(row["cpu_and_memory_source"].contains("wait4"), "{row:?}");
        for column in [
            "hot_median_harness_cpu_seconds",
            "hot_median_peak_memory_bytes",
        ] {
            assert!(
                row[column].parse::<f64>().is_ok_and(|value| value > 0.0),
                "{column}: {row:?}"
            );
        }
    }
    assert!(run.join("one-shot-summary.md").is_file());
    assert!(std::fs::read_to_string(run.join("one-shot-tables.csv"))
        .unwrap()
        .contains("duckdb,exact,events,4,"));
}

#[cfg(unix)]
#[test]
fn a_server_system_without_a_cpu_and_memory_source_fails_unless_not_measured_is_said() {
    let fixture = Fixture::new("not-measured");
    write_workload(&fixture.run());
    let psql = fixture.0.join("psql");
    std::fs::write(&psql, "#!/bin/sh\necho 1\n").unwrap();
    Command::new("chmod")
        .arg("755")
        .arg(&psql)
        .status()
        .unwrap();
    let run = fixture.run();
    let common = [
        "one-shot-queries",
        "--run-directory",
        run.to_str().unwrap(),
        "--workload",
        "events",
        "--arm",
        "exact",
    ];
    let postgresql = [
        "--system",
        "postgresql",
        "--postgresql-program",
        psql.to_str().unwrap(),
        "--postgresql-connection",
        "host=127.0.0.1",
    ];
    let rule = "nothing says where the server's CPU and memory are read";
    let output = approxbench(&[&common[..], &postgresql[..]].concat());
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains(rule), "{stderr}");
    assert!(stderr.contains("--cpu-and-memory not-measured"), "{stderr}");
    let output = approxbench(
        &[
            &common[..],
            &postgresql[..],
            &["--cpu-and-memory", "not-measured"],
        ]
        .concat(),
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stderr.contains(rule), "{stderr}");
    let system = fixture.0.join("postgresql.yaml");
    std::fs::write(
        &system,
        format!(
            "adapter: postgresql\nstarted_by: someone-else\nreach: {{connection: host=127.0.0.1}}\ncpu_and_memory: not-measured\noptions: {{postgresql_program: {}}}\n",
            psql.display()
        ),
    )
    .unwrap();
    let output = approxbench(&[&common[..], &["--system", system.to_str().unwrap()]].concat());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stderr.contains(rule), "{stderr}");
    assert!(!stderr.contains("system file"), "{stderr}");
}
