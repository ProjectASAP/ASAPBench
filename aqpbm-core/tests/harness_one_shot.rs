use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use aqpbm_core::harness::cgroup::CgroupSource;
use aqpbm_core::harness::engine::{
    EngineDescription, EngineError, LoadStatements, OneShotQuery, QueryLanguage, QueryText,
    SqlDialect, TableSource, WorkloadSpec,
};
use aqpbm_core::harness::machine::MachineDescription;
use aqpbm_core::harness::one_shot::{
    run_one_shot_queries, OneShotCpuAccounting, OneShotError, OneShotQueryEngine, OneShotSchedule,
    OneShotSetup, QueryRun, ResultTable, ResultValue,
};
use aqpbm_core::harness::protocol::{
    ChildProcesses, PeakMemorySampler, PeakMemorySource, SampledPeak, SessionProcess,
    SAMPLES_PROCESS_MEMORY,
};
use aqpbm_core::harness::run_directory::RunDirectory;

struct TempDirectory(PathBuf);

impl TempDirectory {
    fn new(test: &str) -> TempDirectory {
        let path = std::env::temp_dir().join(format!(
            "aqpbm-core-harness-one-shot-{}-{test}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        TempDirectory(path)
    }
}

impl Drop for TempDirectory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[derive(Default)]
struct ScriptedEngine {
    rows: Option<u64>,
    rows_after_load: u64,
    loaded: Vec<String>,
    restarts: u32,
    asked: Vec<String>,
    fail_on_call: Option<usize>,
    fail_restart: bool,
    idle_waits: u32,
}

impl OneShotQueryEngine for ScriptedEngine {
    fn description(&self) -> EngineDescription {
        EngineDescription {
            id: "scripted".into(),
            version: "1".into(),
            version_dirty: false,
            build_profile: "test".into(),
        }
    }
    fn dialect(&self) -> SqlDialect {
        SqlDialect::new("DuckDb")
    }
    fn engine_time_covers(&self) -> Option<&'static str> {
        Some("the scripted seconds")
    }
    fn table_rows(&mut self, _table: &str) -> Result<Option<u64>, EngineError> {
        Ok(self.rows)
    }
    fn load_table(&mut self, statements: &[String]) -> Result<(), EngineError> {
        self.loaded.extend(statements.iter().cloned());
        self.rows = Some(self.rows_after_load);
        Ok(())
    }
    fn data_size_bytes(&mut self, _table: &str) -> Result<Option<u64>, EngineError> {
        Ok(Some(4096))
    }
    fn restart(&mut self) -> Result<(), EngineError> {
        self.restarts += 1;
        if self.fail_restart {
            return Err(EngineError("server did not come back".into()));
        }
        Ok(())
    }
    fn wait_until_idle(&mut self) -> Result<(), EngineError> {
        self.idle_waits += 1;
        Ok(())
    }
    fn run_query(&mut self, sql: &str) -> Result<QueryRun, EngineError> {
        self.asked.push(sql.to_string());
        if self.fail_on_call == Some(self.asked.len()) {
            return Err(EngineError("out of memory".into()));
        }
        Ok(QueryRun {
            table: ResultTable {
                columns: vec!["n".into()],
                rows: vec![vec![ResultValue::Number(self.asked.len() as f64)]],
            },
            engine_reported_seconds: Some(0.5),
            engine_reported_cpu_seconds: None,
            details: BTreeMap::new(),
        })
    }
    fn last_query_cpu_seconds(&mut self) -> Option<f64> {
        Some(2.0)
    }
}

fn sql(text: &str, dialect: Option<SqlDialect>) -> QueryText {
    QueryText {
        language: QueryLanguage::Sql,
        text: text.into(),
        dialect,
    }
}

fn workload() -> WorkloadSpec {
    WorkloadSpec::one_shot(
        "clickbench".into(),
        vec![TableSource {
            name: "hits".into(),
            file_name: "hits.parquet".into(),
            url: None,
            rows: 10,
            load_statements: vec![LoadStatements {
                dialect: SqlDialect::new("DuckDb"),
                statements: vec!["INSERT INTO hits SELECT * FROM read_parquet('{file}')".into()],
            }],
        }],
        vec![
            OneShotQuery {
                id: "1".into(),
                texts: vec![sql("SELECT COUNT(*) FROM hits", None)],
                group_by_column_positions: Vec::new(),
                variants: BTreeMap::new(),
            },
            OneShotQuery {
                id: "2".into(),
                texts: vec![sql("SELECT 2", Some(SqlDialect::new("ClickHouse")))],
                group_by_column_positions: Vec::new(),
                variants: BTreeMap::from([(
                    "approximate".to_string(),
                    vec![sql("SELECT 2.0", Some(SqlDialect::new("ClickHouse")))],
                )]),
            },
            OneShotQuery {
                id: "3".into(),
                texts: vec![sql("SELECT 3", None)],
                group_by_column_positions: Vec::new(),
                variants: BTreeMap::from([(
                    "approximate".to_string(),
                    vec![sql("SELECT 3.0", None)],
                )]),
            },
        ],
    )
}

fn schedule(runs: u32, cold_first_run: bool) -> OneShotSchedule {
    OneShotSchedule {
        runs,
        cold_first_run,
        queries: Vec::new(),
        query_variant: None,
    }
}

fn setup<'a>(
    schedule: &'a OneShotSchedule,
    data: Option<&'a Path>,
    drop_caches: &'a Path,
) -> OneShotSetup<'a> {
    OneShotSetup {
        configuration: "exact",
        schedule,
        data_directory: data,
        drop_caches,
        cpu_and_memory_sample_interval_ms: None,
    }
}

#[test]
fn a_missing_table_is_loaded_from_the_data_directory_and_timed() {
    let directory = TempDirectory::new("load");
    std::fs::write(directory.0.join("hits.parquet"), "x").unwrap();
    let mut engine = ScriptedEngine {
        rows_after_load: 10,
        ..ScriptedEngine::default()
    };
    let schedule = schedule(1, false);
    let drop_caches = directory.0.join("drop_caches");
    let result = run_one_shot_queries(
        &mut engine,
        &workload(),
        &setup(&schedule, Some(&directory.0), &drop_caches),
        &mut |_| {},
    )
    .unwrap();
    assert_eq!(
        engine.loaded,
        vec![format!(
            "INSERT INTO hits SELECT * FROM read_parquet('{}')",
            directory.0.join("hits.parquet").display()
        )]
    );
    let table = &result.tables[0];
    assert!(table.loaded_in_this_run);
    assert!(table.load_seconds.is_some());
    assert_eq!(table.data_size_bytes, Some(4096));
    assert!(!drop_caches.exists());
}

#[test]
fn a_loaded_table_is_kept_and_a_wrong_row_count_is_refused() {
    let directory = TempDirectory::new("rows");
    let drop_caches = directory.0.join("drop_caches");
    let schedule = schedule(1, false);
    let mut engine = ScriptedEngine {
        rows: Some(10),
        ..ScriptedEngine::default()
    };
    let result = run_one_shot_queries(
        &mut engine,
        &workload(),
        &setup(&schedule, None, &drop_caches),
        &mut |_| {},
    )
    .unwrap();
    assert!(!result.tables[0].loaded_in_this_run);
    assert!(engine.loaded.is_empty());

    let mut engine = ScriptedEngine {
        rows: Some(7),
        ..ScriptedEngine::default()
    };
    let error = run_one_shot_queries(
        &mut engine,
        &workload(),
        &setup(&schedule, None, &drop_caches),
        &mut |_| {},
    )
    .unwrap_err();
    assert!(
        matches!(
            error,
            OneShotError::RowsDiffer {
                held: 7,
                expected: 10,
                ..
            }
        ),
        "{error}"
    );

    let mut engine = ScriptedEngine::default();
    let error = run_one_shot_queries(
        &mut engine,
        &workload(),
        &setup(&schedule, None, &drop_caches),
        &mut |_| {},
    )
    .unwrap_err();
    assert!(
        matches!(error, OneShotError::NoDataDirectory { .. }),
        "{error}"
    );
}

#[test]
fn the_first_run_is_cold_and_a_query_without_the_dialect_is_skipped() {
    let directory = TempDirectory::new("cold");
    let drop_caches = directory.0.join("drop_caches");
    let schedule = schedule(3, true);
    let mut engine = ScriptedEngine {
        rows: Some(10),
        ..ScriptedEngine::default()
    };
    let result = run_one_shot_queries(
        &mut engine,
        &workload(),
        &setup(&schedule, None, &drop_caches),
        &mut |_| {},
    )
    .unwrap();
    assert_eq!(std::fs::read_to_string(&drop_caches).unwrap(), "3\n");
    assert_eq!(engine.restarts, 2);
    assert_eq!(
        engine.asked,
        vec!["SELECT COUNT(*) FROM hits"; 3]
            .into_iter()
            .chain(vec!["SELECT 3"; 3])
            .collect::<Vec<_>>()
    );
    let first = &result.queries[0];
    assert_eq!(
        first.runs.iter().map(|run| run.cold).collect::<Vec<_>>(),
        vec![true, false, false]
    );
    assert_eq!(first.runs[2].engine_reported_cpu_seconds, Some(2.0));
    assert_eq!(result.queries[1].id, "2");
    assert!(result.queries[1].runs.is_empty());
    assert!(result.queries[1]
        .skipped
        .as_deref()
        .unwrap()
        .contains("DuckDb"));
}

#[test]
fn a_failed_run_ends_that_query_only() {
    let directory = TempDirectory::new("fails");
    let drop_caches = directory.0.join("drop_caches");
    let schedule = schedule(3, false);
    let mut engine = ScriptedEngine {
        rows: Some(10),
        fail_on_call: Some(2),
        ..ScriptedEngine::default()
    };
    let result = run_one_shot_queries(
        &mut engine,
        &workload(),
        &setup(&schedule, None, &drop_caches),
        &mut |_| {},
    )
    .unwrap();
    let first = &result.queries[0];
    assert_eq!(first.runs.len(), 2);
    assert_eq!(first.runs[1].error.as_deref(), Some("out of memory"));
    assert!(first.runs[1].result.is_none());
    assert_eq!(result.queries[2].runs.len(), 3);
}

#[test]
fn only_the_chosen_queries_run_and_an_unknown_one_is_refused() {
    let directory = TempDirectory::new("subset");
    let drop_caches = directory.0.join("drop_caches");
    let mut chosen = schedule(1, false);
    chosen.queries = vec!["3".into()];
    let mut engine = ScriptedEngine {
        rows: Some(10),
        ..ScriptedEngine::default()
    };
    let result = run_one_shot_queries(
        &mut engine,
        &workload(),
        &setup(&chosen, None, &drop_caches),
        &mut |_| {},
    )
    .unwrap();
    assert_eq!(
        result
            .queries
            .iter()
            .map(|query| query.id.as_str())
            .collect::<Vec<_>>(),
        vec!["3"]
    );
    chosen.queries = vec!["44".into()];
    let error = run_one_shot_queries(
        &mut engine,
        &workload(),
        &setup(&chosen, None, &drop_caches),
        &mut |_| {},
    )
    .unwrap_err();
    assert!(
        matches!(error, OneShotError::UnknownQuery { .. }),
        "{error}"
    );
}

#[test]
fn a_variant_runs_only_the_queries_written_in_it() {
    let directory = TempDirectory::new("variant");
    let drop_caches = directory.0.join("drop_caches");
    let mut approximate = schedule(1, false);
    approximate.query_variant = Some("approximate".into());
    let mut engine = ScriptedEngine {
        rows: Some(10),
        ..ScriptedEngine::default()
    };
    let result = run_one_shot_queries(
        &mut engine,
        &workload(),
        &setup(&approximate, None, &drop_caches),
        &mut |_| {},
    )
    .unwrap();
    assert_eq!(engine.asked, vec!["SELECT 3.0"]);
    assert_eq!(result.query_variant.as_deref(), Some("approximate"));
    let ids: Vec<(&str, Option<&str>)> = result
        .queries
        .iter()
        .map(|query| (query.id.as_str(), query.skipped.as_deref()))
        .collect();
    assert_eq!(
        ids,
        vec![
            ("2", Some("no approximate SQL text for DuckDb")),
            ("3", None)
        ]
    );
    approximate.query_variant = Some("sampled".into());
    let error = run_one_shot_queries(
        &mut engine,
        &workload(),
        &setup(&approximate, None, &drop_caches),
        &mut |_| {},
    )
    .unwrap_err();
    assert!(matches!(error, OneShotError::NoVariant { .. }), "{error}");
}

#[test]
fn csv_results_keep_column_order_and_value_kinds() {
    let table = ResultTable::from_csv_with_header(
        "AdvEngineID,count_star(),d\n2,404602,2013-07-15\n\\N,1.5, x\n",
    )
    .unwrap();
    assert_eq!(table.columns, vec!["AdvEngineID", "count_star()", "d"]);
    assert_eq!(
        table.rows,
        vec![
            vec![
                ResultValue::Integer(2),
                ResultValue::Integer(404_602),
                ResultValue::Text("2013-07-15".into())
            ],
            vec![
                ResultValue::Null,
                ResultValue::Number(1.5),
                ResultValue::Text(" x".into())
            ],
        ]
    );
    assert_eq!(ResultValue::Number(2.0).key_text(), "2");
    assert_eq!(ResultValue::Number(2.5).key_text(), "2.5");
    assert_eq!(
        ResultValue::from_json(&serde_json::json!(3)),
        ResultValue::Integer(3)
    );
}

#[test]
fn large_integers_dates_and_words_keep_their_identity() {
    let big = ResultValue::from_text("435090932899640449");
    assert_eq!(big, ResultValue::Integer(435_090_932_899_640_449));
    assert_ne!(
        big.key_text(),
        ResultValue::from_text("435090932899640450").key_text()
    );
    for word in ["nan", "inf", "infinity", "NaN", "-", "e"] {
        assert_eq!(
            ResultValue::from_text(word),
            ResultValue::Text(word.into()),
            "{word}"
        );
    }
    assert_eq!(ResultValue::from_text("1e3"), ResultValue::Number(1000.0));
    assert_eq!(
        ResultValue::from_text("2013-07-15 00:00:00").key_text(),
        "2013-07-15"
    );
    assert_eq!(
        ResultValue::from_text("2013-07-15T00:00:00.000").key_text(),
        "2013-07-15"
    );
    assert_eq!(
        ResultValue::from_text("2013-07-15 10:01:00").key_text(),
        "2013-07-15 10:01:00"
    );
    assert_eq!(ResultValue::Number(630_500.0).key_text(), "630500");
}

#[test]
fn a_failed_restart_ends_that_query_and_keeps_the_rest() {
    let directory = TempDirectory::new("restart");
    let drop_caches = directory.0.join("drop_caches");
    let schedule = schedule(2, true);
    let mut engine = ScriptedEngine {
        rows: Some(10),
        fail_restart: true,
        ..ScriptedEngine::default()
    };
    let result = run_one_shot_queries(
        &mut engine,
        &workload(),
        &setup(&schedule, None, &drop_caches),
        &mut |_| {},
    )
    .unwrap();
    assert!(engine.asked.is_empty());
    assert_eq!(engine.idle_waits, 1);
    for id in ["1", "3"] {
        let query = result.queries.iter().find(|query| query.id == id).unwrap();
        assert_eq!(query.runs.len(), 1);
        assert!(query.runs[0].cold);
        assert!(query.runs[0]
            .error
            .as_deref()
            .unwrap()
            .contains("server did not come back"));
    }
}

#[test]
fn a_result_is_written_once_and_read_back() {
    let directory = TempDirectory::new("files");
    let run = directory.0.join("run");
    for sub in ["workloads", "data", "plans", "results"] {
        std::fs::create_dir_all(run.join(sub)).unwrap();
    }
    let run_directory = RunDirectory::open(&run).unwrap();
    let drop_caches = directory.0.join("drop_caches");
    let schedule = schedule(1, false);
    let mut engine = ScriptedEngine {
        rows: Some(10),
        ..ScriptedEngine::default()
    };
    let result = run_one_shot_queries(
        &mut engine,
        &workload(),
        &setup(&schedule, None, &drop_caches),
        &mut |_| {},
    )
    .unwrap();
    let path = run_directory.write_one_shot(&result).unwrap();
    assert_eq!(
        result.engine_time_covers.as_deref(),
        Some("the scripted seconds")
    );
    assert!(path.ends_with("results/scripted/clickbench__exact.one-shot.json"));
    assert!(run_directory.write_one_shot(&result).is_err());
    assert_eq!(run_directory.read_one_shot_results().unwrap(), vec![result]);
}

#[test]
fn a_result_records_the_harness_version_and_machine_and_one_without_them_reads() {
    let directory = TempDirectory::new("provenance");
    let run = directory.0.join("run");
    for sub in ["workloads", "data", "plans", "results"] {
        std::fs::create_dir_all(run.join(sub)).unwrap();
    }
    let run_directory = RunDirectory::open(&run).unwrap();
    let drop_caches = directory.0.join("drop_caches");
    let schedule = schedule(1, false);
    let mut engine = ScriptedEngine {
        rows: Some(10),
        ..ScriptedEngine::default()
    };
    let mut result = run_one_shot_queries(
        &mut engine,
        &workload(),
        &setup(&schedule, None, &drop_caches),
        &mut |_| {},
    )
    .unwrap();
    assert_eq!((&result.harness_version, &result.machine), (&None, &None));
    let mut old = serde_json::to_value(&result).unwrap();
    old["configuration"] = "old".into();
    std::fs::create_dir_all(run.join("results/scripted")).unwrap();
    std::fs::write(
        run.join("results/scripted/clickbench__old.one-shot.json"),
        serde_json::to_string_pretty(&old).unwrap(),
    )
    .unwrap();
    result.harness_version = Some("0.1.0+test".into());
    result.machine = Some(MachineDescription {
        cpu_architecture: "x86_64".into(),
        cpu_model: "Test CPU".into(),
        logical_cores: 4,
        memory_type: "unknown-memory".into(),
        memory_kib: 1024,
        os: "Linux 6.8.0".into(),
    });
    let path = run_directory.write_one_shot(&result).unwrap();
    let written: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    assert_eq!(written["harness_version"], "0.1.0+test");
    assert_eq!(written["machine"]["logical_cores"], 4);
    let read = run_directory.read_one_shot_results().unwrap();
    assert_eq!(read.len(), 2);
    assert_eq!(read[0], result);
    assert_eq!(read[1].configuration, "old");
    assert_eq!((&read[1].harness_version, &read[1].machine), (&None, &None));
}

struct KeptShellEngine {
    shell: Option<(
        std::process::Child,
        std::process::ChildStdin,
        std::io::BufReader<std::process::ChildStdout>,
    )>,
    session: SessionProcess,
    runs: usize,
    start_again_in_run: usize,
}

impl KeptShellEngine {
    fn start(&mut self) {
        if let Some((mut child, _, _)) = self.shell.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        let mut child = Command::new("sh")
            .args([
                "-c",
                "while read q; do i=0; while [ $i -lt 20000 ]; do i=$((i+1)); done; echo $i; done",
            ])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = std::io::BufReader::new(child.stdout.take().unwrap());
        self.session.set(Some(child.id()));
        self.shell = Some((child, stdin, stdout));
    }
}

impl Drop for KeptShellEngine {
    fn drop(&mut self) {
        if let Some((mut child, stdin, _)) = self.shell.take() {
            drop(stdin);
            let _ = child.wait();
        }
    }
}

impl OneShotQueryEngine for KeptShellEngine {
    fn description(&self) -> EngineDescription {
        EngineDescription {
            id: "kept".into(),
            version: "1".into(),
            version_dirty: false,
            build_profile: "test".into(),
        }
    }
    fn dialect(&self) -> SqlDialect {
        SqlDialect::new("DuckDb")
    }
    fn engine_time_covers(&self) -> Option<&'static str> {
        None
    }
    fn table_rows(&mut self, _table: &str) -> Result<Option<u64>, EngineError> {
        Ok(Some(10))
    }
    fn restart(&mut self) -> Result<(), EngineError> {
        self.start();
        Ok(())
    }
    fn wait_until_idle(&mut self) -> Result<(), EngineError> {
        self.start();
        Ok(())
    }
    fn run_query(&mut self, _sql: &str) -> Result<QueryRun, EngineError> {
        use std::io::{BufRead, Write};
        self.runs += 1;
        if self.runs == self.start_again_in_run {
            self.start();
        }
        let (_, stdin, stdout) = self.shell.as_mut().unwrap();
        stdin.write_all(b"q\n").unwrap();
        stdin.flush().unwrap();
        let mut line = String::new();
        stdout.read_line(&mut line).unwrap();
        Ok(QueryRun {
            table: ResultTable::from_csv_with_header(&format!("n\n{line}"))?,
            engine_reported_seconds: None,
            engine_reported_cpu_seconds: None,
            details: BTreeMap::new(),
        })
    }
    fn cpu_accounting(&self) -> Option<OneShotCpuAccounting> {
        Some(OneShotCpuAccounting::SessionProcess(self.session.clone()))
    }
}

#[test]
fn the_harness_reads_a_kept_process_around_each_run_and_skips_a_run_it_started_in() {
    let directory = TempDirectory::new("kept");
    let drop_caches = directory.0.join("drop_caches");
    let schedule = schedule(3, false);
    let mut engine = KeptShellEngine {
        shell: None,
        session: SessionProcess::default(),
        runs: 0,
        start_again_in_run: 2,
    };
    let result = run_one_shot_queries(
        &mut engine,
        &workload(),
        &setup(&schedule, None, &drop_caches),
        &mut |_| {},
    )
    .unwrap();
    let source = result.cpu_and_memory_source.as_deref().unwrap();
    assert!(source.contains("keeps between runs"), "{source}");
    let runs: Vec<_> = result
        .queries
        .iter()
        .flat_map(|query| &query.runs)
        .collect();
    assert!(runs.len() >= 3);
    for (index, run) in runs.iter().enumerate() {
        assert_eq!(
            run.result.as_ref().unwrap().rows,
            vec![vec![ResultValue::Integer(20000)]]
        );
        let measured = SAMPLES_PROCESS_MEMORY && index != 1;
        assert_eq!(
            run.harness_cpu_seconds.is_some_and(|cpu| cpu > 0.0),
            measured,
            "{index} {run:?}"
        );
        assert_eq!(run.run_peak_memory_source.is_some(), measured, "{run:?}");
    }
}

struct ChildProcessEngine {
    children: ChildProcesses,
}

impl OneShotQueryEngine for ChildProcessEngine {
    fn description(&self) -> EngineDescription {
        EngineDescription {
            id: "children".into(),
            version: "1".into(),
            version_dirty: false,
            build_profile: "test".into(),
        }
    }
    fn dialect(&self) -> SqlDialect {
        SqlDialect::new("DuckDb")
    }
    fn engine_time_covers(&self) -> Option<&'static str> {
        None
    }
    fn table_rows(&mut self, _table: &str) -> Result<Option<u64>, EngineError> {
        self.children
            .output(Command::new("sh").args(["-c", "exit 0"]))
            .map_err(|error| EngineError(error.to_string()))?;
        Ok(Some(10))
    }
    fn restart(&mut self) -> Result<(), EngineError> {
        Ok(())
    }
    fn run_query(&mut self, _sql: &str) -> Result<QueryRun, EngineError> {
        let output = self
            .children
            .output(Command::new("sh").args([
                "-c",
                "i=0; while [ $i -lt 20000 ]; do i=$((i+1)); done; echo n; echo $i; echo done >&2",
            ]))
            .map_err(|error| EngineError(error.to_string()))?;
        assert!(output.status.success());
        assert_eq!(String::from_utf8_lossy(&output.stderr), "done\n");
        Ok(QueryRun {
            table: ResultTable::from_csv_with_header(&String::from_utf8_lossy(&output.stdout))?,
            engine_reported_seconds: None,
            engine_reported_cpu_seconds: None,
            details: BTreeMap::new(),
        })
    }
    fn cpu_accounting(&self) -> Option<OneShotCpuAccounting> {
        Some(OneShotCpuAccounting::ChildProcesses(self.children.clone()))
    }
}

#[test]
fn the_harness_reads_the_cpu_and_peak_memory_of_each_runs_child_processes() {
    let directory = TempDirectory::new("children");
    let drop_caches = directory.0.join("drop_caches");
    let schedule = schedule(2, false);
    let mut engine = ChildProcessEngine {
        children: ChildProcesses::default(),
    };
    let result = run_one_shot_queries(
        &mut engine,
        &workload(),
        &setup(&schedule, None, &drop_caches),
        &mut |_| {},
    )
    .unwrap();
    let source = result.cpu_and_memory_source.as_deref().unwrap();
    assert!(source.contains("CPU from wait4"), "{source}");
    assert_eq!(
        source.contains("VmHWM from /proc/<pid>/status"),
        SAMPLES_PROCESS_MEMORY,
        "{source}"
    );
    let runs: Vec<_> = result
        .queries
        .iter()
        .flat_map(|query| &query.runs)
        .collect();
    assert_eq!(runs.len(), 4);
    for run in runs {
        assert_eq!(
            run.result.as_ref().unwrap().rows,
            vec![vec![ResultValue::Integer(20000)]]
        );
        assert!(run.harness_cpu_seconds.unwrap() > 0.0, "{run:?}");
        assert_eq!(
            run.memory_samples_during_run.is_some(),
            SAMPLES_PROCESS_MEMORY,
            "{run:?}"
        );
        assert_eq!(
            run.sampled_peak_memory_bytes.is_some_and(|bytes| bytes > 0),
            run.memory_samples_during_run
                .is_some_and(|samples| samples > 0),
            "{run:?}"
        );
        assert_eq!(
            run.run_peak_memory_source.is_some(),
            SAMPLES_PROCESS_MEMORY,
            "{run:?}"
        );
        assert_eq!(
            run.run_peak_memory_bytes.is_some_and(|bytes| bytes > 0),
            run.run_peak_memory_source
                .is_some_and(|source| source != PeakMemorySource::NoReadingDuringRun),
            "{run:?}"
        );
        assert_eq!(
            (
                run.peak_memory_bytes,
                run.memory_peak_since_group_started_bytes
            ),
            (None, None)
        );
    }

    let mut unmeasured = ScriptedEngine {
        rows: Some(10),
        ..ScriptedEngine::default()
    };
    let result = run_one_shot_queries(
        &mut unmeasured,
        &workload(),
        &setup(&schedule, None, &drop_caches),
        &mut |_| {},
    )
    .unwrap();
    assert_eq!(result.cpu_and_memory_source, None);
    assert!(result
        .queries
        .iter()
        .flat_map(|query| &query.runs)
        .all(|run| run.harness_cpu_seconds.is_none()
            && run.sampled_peak_memory_bytes.is_none()
            && run.memory_samples_during_run.is_none()
            && run.run_peak_memory_bytes.is_none()
            && run.run_peak_memory_source.is_none()));
}

#[test]
fn the_sampler_keeps_the_largest_reading_and_counts_the_samples_between_the_first_and_last_reads() {
    let calls = Arc::new(AtomicU64::new(0));
    let counted = Arc::clone(&calls);
    let sampler = PeakMemorySampler::start(Duration::from_millis(5), move || {
        Some(10 * (counted.fetch_add(1, Ordering::SeqCst) + 1))
    });
    std::thread::sleep(Duration::from_millis(60));
    let peak = sampler.finish();
    let calls = calls.load(Ordering::SeqCst);
    assert!(calls >= 3, "{calls}");
    assert_eq!(
        peak,
        SampledPeak {
            peak_bytes: Some(10 * calls),
            samples: calls as u32 - 2,
        }
    );

    let reads = Arc::new(AtomicU64::new(0));
    let counted = Arc::clone(&reads);
    let gone_after_the_first_read = PeakMemorySampler::start(Duration::from_millis(5), move || {
        (counted.fetch_add(1, Ordering::SeqCst) == 0).then_some(42)
    });
    std::thread::sleep(Duration::from_millis(30));
    assert_eq!(
        gone_after_the_first_read.finish(),
        SampledPeak {
            peak_bytes: Some(42),
            samples: 0,
        }
    );
    assert!(reads.load(Ordering::SeqCst) >= 3);
}

#[cfg(target_os = "linux")]
fn own_peak_resident_bytes() -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let kilobytes: u64 = status
        .lines()
        .find_map(|line| line.strip_prefix("VmHWM:"))
        .and_then(|value| value.trim().strip_suffix("kB"))
        .and_then(|value| value.trim().parse().ok())
        .unwrap();
    kilobytes * 1024
}

#[cfg(target_os = "linux")]
#[test]
fn a_childs_peak_memory_is_its_own_and_its_descendants_not_the_harnesss() {
    let mut held = vec![0u8; 384 << 20];
    for page in held.chunks_mut(4096) {
        page[0] = 1;
    }
    let harness_peak_bytes = own_peak_resident_bytes();
    assert!(harness_peak_bytes >= 384 << 20, "{harness_peak_bytes}");
    let children = ChildProcesses::default();
    let output = children
        .output(Command::new("sh").args([
            "-c",
            "dd if=/dev/zero of=/dev/null bs=32M count=40 2>/dev/null; sleep 0.05",
        ]))
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let usage = children.take();
    let peak = usage.sampled_peak_memory_bytes.unwrap();
    assert!(
        peak >= 32 << 20,
        "dd, a child of the shell, fills a 32 MiB buffer and frees it before the shell exits: {peak}"
    );
    assert!(
        peak < 128 << 20,
        "the harness holds {harness_peak_bytes} bytes: {peak}"
    );
    assert!(usage.memory_samples >= 1, "{usage:?}");
    assert_eq!(
        (usage.peak_memory_bytes, usage.peak_memory_source),
        (Some(peak), Some(PeakMemorySource::LargestReading)),
        "wait4's maximum resident set size is the harness's {harness_peak_bytes} bytes the shell shared until exec"
    );
    std::hint::black_box(&held);
}

struct CgroupServerEngine {
    group: PathBuf,
    ssh_program: Option<String>,
    usage_usec: u64,
    throttle_on_call: Option<u32>,
    calls: u32,
}

impl CgroupServerEngine {
    fn new(group: &Path) -> CgroupServerEngine {
        CgroupServerEngine {
            group: group.to_path_buf(),
            ssh_program: None,
            usage_usec: 10_000,
            throttle_on_call: None,
            calls: 0,
        }
    }
}

fn write_group(group: &Path, usage_usec: u64, nr_throttled: u64, current_bytes: u64) {
    std::fs::write(
        group.join("cpu.stat"),
        format!("usage_usec {usage_usec}\nnr_throttled {nr_throttled}\n"),
    )
    .unwrap();
    std::fs::write(group.join("memory.current"), format!("{current_bytes}\n")).unwrap();
    std::fs::write(group.join("memory.peak"), "90000000\n").unwrap();
    std::fs::write(group.join("memory.stat"), "anon 524288\nfile 262144\n").unwrap();
}

impl OneShotQueryEngine for CgroupServerEngine {
    fn description(&self) -> EngineDescription {
        EngineDescription {
            id: "server".into(),
            version: "1".into(),
            version_dirty: false,
            build_profile: "test".into(),
        }
    }
    fn dialect(&self) -> SqlDialect {
        SqlDialect::new("DuckDb")
    }
    fn engine_time_covers(&self) -> Option<&'static str> {
        None
    }
    fn table_rows(&mut self, _table: &str) -> Result<Option<u64>, EngineError> {
        Ok(Some(10))
    }
    fn restart(&mut self) -> Result<(), EngineError> {
        Ok(())
    }
    fn run_query(&mut self, _sql: &str) -> Result<QueryRun, EngineError> {
        self.calls += 1;
        self.usage_usec += 1_500;
        let throttled = u64::from(self.throttle_on_call == Some(self.calls));
        write_group(
            &self.group,
            self.usage_usec,
            throttled,
            2_000_000 + 1_000 * u64::from(self.calls),
        );
        Ok(QueryRun {
            table: ResultTable {
                columns: vec!["n".into()],
                rows: vec![vec![ResultValue::Integer(1)]],
            },
            engine_reported_seconds: None,
            engine_reported_cpu_seconds: None,
            details: BTreeMap::new(),
        })
    }
    fn cpu_accounting(&self) -> Option<OneShotCpuAccounting> {
        Some(OneShotCpuAccounting::Cgroup(match &self.ssh_program {
            Some(ssh_program) => CgroupSource::Remote {
                ssh_program: ssh_program.clone(),
                host: "bench@192.0.2.1".into(),
                cgroup_directory: self.group.clone(),
            },
            None => CgroupSource::Local(self.group.clone()),
        }))
    }
}

#[test]
fn the_harness_samples_a_local_servers_cgroup_during_each_run_and_refuses_a_throttled_one() {
    let directory = TempDirectory::new("cgroup");
    let drop_caches = directory.0.join("drop_caches");
    let group = directory.0.join("group");
    std::fs::create_dir_all(&group).unwrap();
    write_group(&group, 10_000, 0, 1_048_576);
    let mut chosen = schedule(2, false);
    chosen.queries = vec!["1".into()];
    let mut engine = CgroupServerEngine::new(&group);
    let result = run_one_shot_queries(
        &mut engine,
        &workload(),
        &setup(&chosen, None, &drop_caches),
        &mut |_| {},
    )
    .unwrap();
    let source = result.cpu_and_memory_source.unwrap();
    assert!(
        source.starts_with(&format!("cgroup {}: ", group.display()))
            && source.contains("memory.current read right before each run, every 10 ms")
            && !source.contains("since the group started"),
        "{source}"
    );
    let runs = &result.queries[0].runs;
    assert_eq!(
        runs.iter()
            .map(|run| (
                run.harness_cpu_seconds,
                run.sampled_peak_memory_bytes,
                run.memory_peak_since_group_started_bytes,
                run.run_peak_memory_bytes,
                run.run_peak_memory_source
            ))
            .collect::<Vec<_>>(),
        vec![
            (
                Some(0.0015),
                Some(2_001_000),
                None,
                Some(2_001_000),
                Some(PeakMemorySource::LargestReading)
            ),
            (
                Some(0.0015),
                Some(2_002_000),
                None,
                Some(2_002_000),
                Some(PeakMemorySource::LargestReading)
            )
        ]
    );
    assert!(runs
        .iter()
        .all(|run| run.memory_samples_during_run.is_some()));

    let mut throttled = CgroupServerEngine {
        throttle_on_call: Some(2),
        ..CgroupServerEngine::new(&group)
    };
    write_group(&group, 10_000, 0, 1_048_576);
    let error = run_one_shot_queries(
        &mut throttled,
        &workload(),
        &setup(&chosen, None, &drop_caches),
        &mut |_| {},
    )
    .unwrap_err();
    assert!(matches!(error, OneShotError::Measurement(_)), "{error}");

    let mut missing = CgroupServerEngine {
        usage_usec: 0,
        ..CgroupServerEngine::new(&directory.0.join("no-such-group"))
    };
    let error = run_one_shot_queries(
        &mut missing,
        &workload(),
        &setup(&chosen, None, &drop_caches),
        &mut |_| {},
    )
    .unwrap_err();
    assert!(matches!(error, OneShotError::Measurement(_)), "{error}");
    assert_eq!(missing.calls, 0);
}

#[cfg(unix)]
#[test]
fn a_remote_servers_memory_is_the_peak_since_the_group_started_and_says_so() {
    use std::os::unix::fs::PermissionsExt;
    let directory = TempDirectory::new("cgroup-over-ssh");
    let drop_caches = directory.0.join("drop_caches");
    let group = directory.0.join("group");
    std::fs::create_dir_all(&group).unwrap();
    write_group(&group, 10_000, 0, 1_048_576);
    let fake_ssh = directory.0.join("fake-ssh");
    std::fs::write(
        &fake_ssh,
        "#!/bin/sh\nfor last; do :; done\nexec sh -c \"$last\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&fake_ssh, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut chosen = schedule(2, false);
    chosen.queries = vec!["1".into()];
    let mut engine = CgroupServerEngine {
        ssh_program: Some(fake_ssh.display().to_string()),
        ..CgroupServerEngine::new(&group)
    };
    let result = run_one_shot_queries(
        &mut engine,
        &workload(),
        &setup(&chosen, None, &drop_caches),
        &mut |_| {},
    )
    .unwrap();
    let source = result.cpu_and_memory_source.unwrap();
    assert!(
        source.starts_with(&format!(
            "cgroup bench@192.0.2.1:{} over SSH: ",
            group.display()
        )) && source.contains(
            "memory.peak after each run, the most the group has held since the group started"
        ),
        "{source}"
    );
    assert_eq!(
        result.queries[0]
            .runs
            .iter()
            .map(|run| (
                run.harness_cpu_seconds,
                run.sampled_peak_memory_bytes,
                run.memory_samples_during_run,
                run.memory_peak_since_group_started_bytes,
                run.run_peak_memory_bytes,
                run.run_peak_memory_source
            ))
            .collect::<Vec<_>>(),
        vec![
            (Some(0.0015), None, None, Some(90_000_000), None, None),
            (Some(0.0015), None, None, Some(90_000_000), None, None)
        ]
    );
}

#[test]
fn a_result_of_the_earlier_layout_reads_and_keeps_its_peak_memory_apart() {
    let directory = TempDirectory::new("earlier-layout");
    let run = directory.0.join("run");
    for sub in ["workloads", "data", "plans", "results/scripted"] {
        std::fs::create_dir_all(run.join(sub)).unwrap();
    }
    let drop_caches = directory.0.join("drop_caches");
    let schedule = schedule(1, false);
    let mut engine = ScriptedEngine {
        rows: Some(10),
        ..ScriptedEngine::default()
    };
    let result = run_one_shot_queries(
        &mut engine,
        &workload(),
        &setup(&schedule, None, &drop_caches),
        &mut |_| {},
    )
    .unwrap();
    let mut earlier = serde_json::to_value(&result).unwrap();
    earlier["cpu_and_memory_source"] =
        "the processes the adapter started for each run: their user and system CPU and largest resident set size, from wait4".into();
    earlier["queries"][0]["runs"][0]["harness_cpu_seconds"] = 0.25.into();
    earlier["queries"][0]["runs"][0]["peak_memory_bytes"] = 123_456.into();
    std::fs::write(
        run.join("results/scripted/clickbench__exact.one-shot.json"),
        serde_json::to_string_pretty(&earlier).unwrap(),
    )
    .unwrap();
    let read = RunDirectory::open(&run)
        .unwrap()
        .read_one_shot_results()
        .unwrap();
    let first = &read[0].queries[0].runs[0];
    assert_eq!(
        (
            first.harness_cpu_seconds,
            first.peak_memory_bytes,
            first.sampled_peak_memory_bytes,
            first.memory_peak_since_group_started_bytes,
            first.run_peak_memory_bytes,
            first.run_peak_memory_source
        ),
        (Some(0.25), Some(123_456), None, None, None, None)
    );
}
