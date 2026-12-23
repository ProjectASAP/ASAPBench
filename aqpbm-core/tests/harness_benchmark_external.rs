//! Engine runs over one run directory and the report that joins them.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use aqpbm_core::accuracy::declared_truth::{Statistic, Truth};
use aqpbm_core::harness::benchmark_external::{
    read_variants, read_workloads, report, run_engine, write_report, CellOutcome, EngineRunCell,
    EngineRunRecord, EngineRunSetup, PlanEntry, ReportTruth, SERVER_CPU_BY_THREAD_NAME_CSV_HEADER,
    SUMMARY_CSV_HEADER,
};
use aqpbm_core::harness::cgroup::CgroupMemory;
use aqpbm_core::harness::cpu_by_thread_name::{CpuByThreadName, ThreadGroupCpu};
use aqpbm_core::harness::data::{DataRecord, SeriesLabels};
use aqpbm_core::harness::engine::{
    Answers, Footprint, PlanSummary, QueryLanguage, QueryText, StepCost, StepReport, WorkloadQuery,
    WorkloadSpec,
};
use aqpbm_core::harness::fake::FakeEngine;
use aqpbm_core::harness::machine::MachineDescription;
use aqpbm_core::harness::protocol::{
    JobRecord, LoadProbe, MeasurementClocks, ProcessesMemory, Protocol, ProtocolError,
};
use aqpbm_core::harness::records::ArmResult;
use aqpbm_core::harness::run_directory::RunDirectory;
use aqpbm_core::harness::series_fidelity::SeriesMissingPoints;
use aqpbm_datagen::{DataDistribution, SeriesLabelSpec, TimeSeriesDescription, UniformParameter};

struct TempDir(PathBuf);

impl TempDir {
    fn new(test: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "aqpbm-core-harness-benchmark-external-{}-{test}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        TempDir(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct IdleProbe;

impl LoadProbe for IdleProbe {
    fn core_busy_fraction(&mut self, _core: usize) -> Result<f64, ProtocolError> {
        Ok(0.0)
    }
    fn loadavg(&mut self) -> f64 {
        0.0
    }
}

/// `sum_over_time(m[10s])` every 10 s over 2 series, 1 sample per second
/// for 60 s.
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

/// Workloads w1 and w2; variant v1 (no substitutions allowed) with a plan
/// for w1 and none for w2; variant v2 (substitutions allowed) with the
/// given plan texts for w1 and w2.
fn fixture(temp: &TempDir, v2_w1: &str, v2_w2: &str) -> RunDirectory {
    let run = RunDirectory::create_at(&temp.0.join("run")).unwrap();
    for name in ["w1", "w2"] {
        write(
            &run.path().join("workloads").join(format!("{name}.json")),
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
    write(&plans.join("v2/w1.plan.json"), v2_w1);
    write(&plans.join("v2/w2.plan.json"), v2_w2);
    run
}

fn protocol() -> Protocol {
    Protocol {
        warmup_runs: 0,
        measured_runs: 1,
        max_core_busy_fraction: 1.0,
    }
}

fn run_fake(run: &RunDirectory, only: Option<&[String]>) -> Result<Vec<EngineRunCell>, String> {
    let engine = FakeEngine::default();
    let clocks = MeasurementClocks::with_calling_thread(&engine.clock);
    let protocol = protocol();
    run_engine(
        run,
        &engine,
        only,
        None,
        EngineRunSetup {
            data_root: std::path::Path::new("."),
            prepared: &aqpbm_core::harness::data::PreparedDataLocation::default(),
            protocol: &protocol,
            core: Some(0),
            probe: &mut IdleProbe,
            clocks: &clocks,
            args: vec!["test".into()],
            harness_version: "0.1.0+test".into(),
            machine: Some(test_machine()),
            scheduled: Default::default(),
            cpu_and_memory_sample_interval_ms: None,
        },
    )
    .map_err(|error| error.to_string())
}

fn test_machine() -> MachineDescription {
    MachineDescription {
        cpu_architecture: "x86_64".into(),
        cpu_model: "Test CPU".into(),
        logical_cores: 4,
        memory_type: "unknown-memory".into(),
        memory_kib: 1024,
        os: "Linux 6.8.0".into(),
    }
}

fn outcomes(cells: &[EngineRunCell]) -> Vec<(String, String, CellOutcome)> {
    cells
        .iter()
        .map(|cell| {
            (
                cell.workload.clone(),
                cell.variant.clone(),
                cell.outcome.clone(),
            )
        })
        .collect()
}

fn read_result(run: &RunDirectory, workload: &str, variant: &str) -> ArmResult {
    let path = run
        .path()
        .join(format!("results/fake/{workload}__{variant}.json"));
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// L1: every cell is written; ran cells got the absolute plan file path.
#[test]
fn an_engine_run_runs_every_cell_and_passes_the_plan_file() {
    let temp = TempDir::new("l1");
    let run = fixture(&temp, "{}", "{}");
    let cells = run_fake(&run, None).unwrap();
    assert_eq!(
        outcomes(&cells),
        vec![
            ("w1".into(), "v1".into(), CellOutcome::Ran),
            (
                "w2".into(),
                "v1".into(),
                CellOutcome::NoPlan {
                    reason: "ExcludedByDeployment".into()
                }
            ),
            ("w1".into(), "v2".into(), CellOutcome::Ran),
            ("w2".into(), "v2".into(), CellOutcome::Ran),
        ]
    );
    for (workload, variant) in [("w1", "v1"), ("w1", "v2"), ("w2", "v2")] {
        let result = read_result(&run, workload, variant);
        let plan = std::path::absolute(
            run.path()
                .join(format!("plans/{variant}/{workload}.plan.json")),
        )
        .unwrap();
        assert!(
            result
                .plan
                .text
                .contains(&format!("plan_file = {}", plan.display())),
            "{}",
            result.plan.text
        );
        assert_eq!(result.ingested_samples, 120);
        assert!(run
            .path()
            .join(format!("results/fake/{workload}__{variant}.cell.json"))
            .is_file());
    }
    assert!(!run.path().join("results/fake/w2__v1.json").exists());
    let engine_run_records: Vec<PathBuf> = std::fs::read_dir(run.path().join("results/fake"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|path| {
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("engine-run-")
        })
        .collect();
    assert_eq!(engine_run_records.len(), 1);
    let record: EngineRunRecord =
        serde_json::from_str(&std::fs::read_to_string(&engine_run_records[0]).unwrap()).unwrap();
    assert_eq!(record.harness_version.as_deref(), Some("0.1.0+test"));
    assert_eq!(record.machine, Some(test_machine()));
}

#[test]
fn an_engine_run_record_without_harness_version_and_machine_reads() {
    let record: EngineRunRecord = serde_json::from_str(
        r#"{
  "engine": {"id": "fake", "version": "0.1.0", "version_dirty": false, "build_profile": "release"},
  "cpu_accounting": "CallingThread",
  "protocol": {"warmup_runs": 1, "measured_runs": 3, "max_core_busy_fraction": 1.0},
  "core": 0,
  "args": ["asapbench", "benchmark-external", "run"]
}"#,
    )
    .unwrap();
    assert_eq!(record.harness_version, None);
    assert_eq!(record.machine, None);
    assert_eq!(record.args.len(), 3);
}

/// L2 + L5: an engine run can go variant by variant; a cell is never rerun.
#[test]
fn an_engine_run_goes_variant_by_variant_and_never_reruns_a_cell() {
    let temp = TempDir::new("l5");
    let run = fixture(&temp, "{}", "{}");
    let v2 = run_fake(&run, Some(&["v2".to_string()])).unwrap();
    assert_eq!(v2.len(), 2);
    assert!(v2.iter().all(|cell| cell.variant == "v2"));
    assert_eq!(run_fake(&run, Some(&["v1".to_string()])).unwrap().len(), 2);
    let error = run_fake(&run, Some(&["v1".to_string()])).unwrap_err();
    assert!(
        error.contains("w1__v1.cell.json") && error.contains("never overwritten"),
        "{error}"
    );
    let unknown = run_fake(&run, Some(&["v9".to_string()])).unwrap_err();
    assert!(unknown.contains("v9"), "{unknown}");
}

/// L3 + L7: an install error, and a substitution under a variant that
/// allows none, are `NotRun` cells; the other cells still run.
#[test]
fn failed_cells_are_written_and_the_engine_run_goes_on() {
    let temp = TempDir::new("l3");
    let run = fixture(
        &temp,
        r#"{"refuse": "refused: UnsupportedShape filter@node 3"}"#,
        "{}",
    );
    write(
        &run.path().join("plans/v1/w1.plan.json"),
        r#"{"substitutions": ["quantileDD for Kll at node 2"]}"#,
    );
    let cells = run_fake(&run, None).unwrap();
    let by_cell: BTreeMap<(String, String), CellOutcome> = outcomes(&cells)
        .into_iter()
        .map(|(w, v, o)| ((w, v), o))
        .collect();
    assert_eq!(
        by_cell[&("w1".into(), "v2".into())],
        CellOutcome::NotRun {
            error: "refused: UnsupportedShape filter@node 3".into()
        }
    );
    match &by_cell[&("w1".into(), "v1".into())] {
        CellOutcome::NotRun { error } => {
            assert!(error.contains("quantileDD for Kll at node 2"), "{error}")
        }
        other => panic!("expected NotRun, got {other:?}"),
    }
    assert_eq!(by_cell[&("w2".into(), "v2".into())], CellOutcome::Ran);
    assert!(!run.path().join("results/fake/w1__v1.json").exists());
}

/// L4 + L6: an ambiguous or unknown file in a variant is refused before
/// anything runs.
#[test]
fn a_bad_variant_layout_is_refused_before_any_cell() {
    let temp = TempDir::new("l4");
    let run = fixture(&temp, "{}", "{}");
    write(
        &run.path().join("plans/v2/w2.no-plan.json"),
        r#"{"reason": "x"}"#,
    );
    let error = run_fake(&run, None).unwrap_err();
    assert!(
        error.contains("w2.plan.json") && error.contains("w2.no-plan.json"),
        "{error}"
    );
    assert!(!run.path().join("results/fake").exists());

    let temp = TempDir::new("l6");
    let run = fixture(&temp, "{}", "{}");
    write(&run.path().join("plans/v1/w1.txt"), "");
    let error = run_fake(&run, None).unwrap_err();
    assert!(error.contains("w1.txt"), "{error}");

    let temp = TempDir::new("l6b");
    let run = fixture(&temp, "{}", "{}");
    std::fs::remove_file(run.path().join("plans/v2/variant.json")).unwrap();
    let workloads = read_workloads(&run).unwrap();
    let error = read_variants(&run, &workloads).unwrap_err().to_string();
    assert!(error.contains("variant.json"), "{error}");
}

fn series(name: &str) -> SeriesLabels {
    [("s".to_string(), name.to_string())].into_iter().collect()
}

fn answers(values: &[(&str, f64)]) -> Answers {
    let mut per_series = BTreeMap::new();
    for (name, value) in values {
        per_series.insert(series(name), *value);
    }
    Answers([("q".to_string(), per_series)].into_iter().collect())
}

fn job(cost: StepCost) -> JobRecord {
    JobRecord {
        core: Some(0),
        busy_before: 0.0,
        busy_after: 0.0,
        loadavg: [None, None],
        marks: Vec::new(),
        samples: vec![cost.clone()],
        median: cost,
        median_run: 0,
    }
}

fn thread_job(ns: u64) -> JobRecord {
    job(StepCost {
        thread_cpu_ns: Some(ns),
        process_cpu_ns: ns,
        wall_ns: ns,
        report: StepReport::default(),
    })
}

fn server_job(ns: u64, counter_ns: Option<u64>) -> JobRecord {
    job(StepCost {
        thread_cpu_ns: None,
        process_cpu_ns: ns,
        wall_ns: ns,
        report: StepReport {
            engine_reported_cpu_ns: counter_ns,
            ..StepReport::default()
        },
    })
}

fn result(engine: &str, workload: &str, variant: &str, answers: Vec<(i64, Answers)>) -> ArmResult {
    ArmResult {
        engine: engine.into(),
        workload: workload.into(),
        arm: variant.into(),
        plan: PlanSummary::default(),
        predicted: None,
        ingest: vec![thread_job(1_000)],
        evaluate: vec![thread_job(1_000)],
        answers,
        footprint: Footprint::default(),
        measured_engine_cost_per_second: None,
        node_profiles: None,
        ingested_samples: 4,
        server_memory_before: None,
        server_memory_after: None,
        server_process_memory_before: None,
        server_process_memory_after: None,
        server_cpu_ns_whole_arm: None,
        server_cpu_by_thread_name_whole_arm: None,
        cpu_and_memory_over_time: None,
        cpu_source: "calling-thread".into(),
        installs_held: 1,
    }
}

/// Writes a cell, and its result when it ran.
fn put(
    run: &RunDirectory,
    engine: &str,
    workload: &str,
    variant: &str,
    outcome: CellOutcome,
    arm: Option<ArmResult>,
) {
    if let Some(arm) = arm {
        run.write_arm(&arm).unwrap();
    }
    let cell = EngineRunCell {
        engine: engine.into(),
        workload: workload.into(),
        variant: variant.into(),
        outcome,
    };
    write(
        &run.path()
            .join(format!("results/{engine}/{workload}__{variant}.cell.json")),
        &serde_json::to_string(&cell).unwrap(),
    );
}

fn truth_answers() -> Vec<(i64, Answers)> {
    vec![
        (10, answers(&[("s1", 10.0), ("s2", 0.0)])),
        (20, answers(&[])),
    ]
}

/// The P1 fixture: truth `a/v1`, `b/v1` a cgroup engine that ran, `b/v2` no
/// plan, `c/v1` not run, and workload w2 where the truth has no plan.
fn report_fixture(temp: &TempDir) -> RunDirectory {
    let run = RunDirectory::create_at(&temp.0.join("run")).unwrap();
    put(
        &run,
        "a",
        "w1",
        "v1",
        CellOutcome::Ran,
        Some(result("a", "w1", "v1", truth_answers())),
    );
    let mut b = result(
        "b",
        "w1",
        "v1",
        vec![
            (10, answers(&[("s1", 11.0), ("s2", 0.0), ("s3", 7.0)])),
            (20, answers(&[])),
        ],
    );
    b.ingest = vec![server_job(3_000, None), server_job(5_000, None)];
    b.evaluate = vec![
        server_job(1_500_000, Some(1_000_000)),
        server_job(2_500_000, Some(3_000_000)),
    ];
    let spread = |job: &mut JobRecord, [low, high]: [u64; 2]| {
        let median = job.median.clone();
        job.samples = vec![
            StepCost {
                process_cpu_ns: low,
                wall_ns: low,
                ..median.clone()
            },
            median.clone(),
            StepCost {
                process_cpu_ns: high,
                wall_ns: high,
                ..median
            },
        ];
        job.median_run = 1;
    };
    spread(&mut b.ingest[0], [1_000, 7_000]);
    spread(&mut b.ingest[1], [4_000, 6_000]);
    spread(&mut b.evaluate[0], [1_000_000, 2_000_000]);
    spread(&mut b.evaluate[1], [2_000_000, 4_500_000]);
    b.server_cpu_ns_whole_arm = Some(9_000_000);
    b.server_cpu_by_thread_name_whole_arm = Some(CpuByThreadName {
        process_cpu_ns: 9_000_000,
        groups: vec![
            ThreadGroupCpu {
                group: "query".into(),
                cpu_ns: 7_000_000,
                thread_names: ["query-0".to_string(), "query-1".to_string()].into(),
            },
            ThreadGroupCpu {
                group: "other".into(),
                cpu_ns: 2_000_000,
                thread_names: ["data_plane".to_string()].into(),
            },
        ],
    });
    b.cpu_source =
        "cgroup bench@192.0.2.1:/sys/fs/cgroup/system.slice/docker-1a2b.scope/cpu.stat over SSH"
            .into();
    let memory = CgroupMemory {
        current_bytes: 3 * 1_048_576,
        anon_bytes: 0,
        file_bytes: 0,
        lifetime_peak_bytes: Some(5 * 1_048_576),
    };
    b.server_memory_before = Some(memory);
    b.server_memory_after = Some(memory);
    b.installs_held = 6;
    b.footprint = Footprint {
        view_bytes: 100,
        raw_retained_bytes: 20,
        peak_bytes: None,
    };
    b.plan.substitutions = vec!["quantileDD for Kll at node 3".into(), "x".into()];
    b.plan.sharing_lost = vec!["node 4 for nodes 6, 7".into()];
    put(&run, "b", "w1", "v1", CellOutcome::Ran, Some(b));
    put(
        &run,
        "b",
        "w1",
        "v2",
        CellOutcome::NoPlan {
            reason: "ExcludedByDeployment".into(),
        },
        None,
    );
    put(
        &run,
        "c",
        "w1",
        "v1",
        CellOutcome::NotRun {
            error: "refused: filter@node 3".into(),
        },
        None,
    );
    put(
        &run,
        "a",
        "w2",
        "v1",
        CellOutcome::NoPlan {
            reason: "ExcludedByDeployment".into(),
        },
        None,
    );
    put(
        &run,
        "b",
        "w2",
        "v1",
        CellOutcome::Ran,
        Some(result("b", "w2", "v1", truth_answers())),
    );
    run
}

/// P1, P2, P5, P6: the summary rows, by hand.
#[test]
fn the_summary_has_absolute_numbers_and_errors_against_the_truth() {
    let temp = TempDir::new("p1");
    let run = report_fixture(&temp);
    let report = report(
        &run,
        &ReportTruth::Cells {
            engine: "a".into(),
            variant: "v1".into(),
        },
        std::path::Path::new("."),
        &aqpbm_core::harness::data::PreparedDataLocation::default(),
        SeriesMissingPoints::DropSeries,
    )
    .unwrap();
    let csv = report.summary_csv();
    let lines: Vec<&str> = csv.lines().collect();
    assert_eq!(lines[0], SUMMARY_CSV_HEADER);
    assert_eq!(SUMMARY_CSV_HEADER.split(',').count(), 32);
    assert!(SUMMARY_CSV_HEADER.ends_with(
        ",sharing_lost,ingest_cpu_ns_per_sample_measured_runs,ingest_cpu_ns_per_sample_min,ingest_cpu_ns_per_sample_max,query_cpu_ms_per_evaluation_measured_runs,query_cpu_ms_per_evaluation_min,query_cpu_ms_per_evaluation_max,ingest_cpu_ns_per_sample_median_run,query_cpu_ms_per_evaluation_median_run"
    ));
    let empty_after_status = ",".repeat(28);
    let expected = [
        "w1,a,v1,ok,thread,250,0.001,,,,,,,,,1,0,0,0,2,0,0,,,1,250,250,1,0.001,0.001,250,0.001".to_string(),
        "w2,a,v1,no plan: ExcludedByDeployment".to_string() + &empty_after_status,
        "w1,b,v1,ok,cgroup,2000,2,2,9,3145728,3145728,5242880,,,,6,120,0.1,0.05,2,0,1,quantileDD for Kll at node 3;x,\"node 4 for nodes 6, 7\",3,1250,3250,3,1.5,3.25,2000,2".to_string(),
        "w1,b,v2,no plan: ExcludedByDeployment".to_string() + &empty_after_status,
        "w2,b,v1,ok,thread,250,0.001,,,,,,,,,1,0,,,,,,,,1,250,250,1,0.001,0.001,250,0.001".to_string(),
        "w1,c,v1,not run: refused: filter@node 3".to_string() + &empty_after_status,
    ];
    assert_eq!(
        lines[1..].to_vec(),
        expected.iter().map(String::as_str).collect::<Vec<_>>()
    );

    let accuracy = report.accuracy_csv();
    assert!(
        accuracy
            .lines()
            .any(|line| line == "w1,b,v1,q,0.1,0.05,2,0,1"),
        "{accuracy}"
    );

    let fidelity = report.fidelity_csv();
    assert_eq!(
        fidelity.lines().collect::<Vec<_>>(),
        [
            "workload,engine,variant,query,series_missing_points,truth_series,scored_series,truth_points,answered_points,correlation,l1,l2,mean_absolute_percentage_error,root_mean_square_percentage_error",
            "w1,a,v1,q,drop-series,2,2,2,2,,0,0,0,0",
            "w1,b,v1,q,drop-series,2,2,2,2,,0.05,0.05,5,5",
        ],
        "{fidelity}"
    );

    let markdown = report.summary_markdown();
    assert!(
        markdown.contains("| q 2.000 ms, i 2000.0 ns/sample, err 0.100 [cgroup] |"),
        "{markdown}"
    );
    assert!(
        markdown.contains("| not run: refused: filter@node 3 |"),
        "{markdown}"
    );
    assert!(
        markdown.contains("| no plan: ExcludedByDeployment |"),
        "{markdown}"
    );

    write_report(&run, &report).unwrap();
    for file in ["summary.csv", "summary.md", "accuracy.csv", "fidelity.csv"] {
        assert!(run.path().join(file).is_file(), "{file}");
    }
    assert!(report_error(&run, "a", "v9").contains("a/v9"));
}

#[test]
fn the_server_cpu_by_thread_name_is_one_line_per_group_of_each_arm_that_has_it() {
    let temp = TempDir::new("by-thread-name");
    let run = report_fixture(&temp);
    let report = report(
        &run,
        &ReportTruth::Cells {
            engine: "a".into(),
            variant: "v1".into(),
        },
        std::path::Path::new("."),
        &aqpbm_core::harness::data::PreparedDataLocation::default(),
        SeriesMissingPoints::DropSeries,
    )
    .unwrap();
    assert_eq!(
        report.server_cpu_by_thread_name_csv(),
        format!(
            "{SERVER_CPU_BY_THREAD_NAME_CSV_HEADER}\nw1,b,v1,query,7,query-0 query-1\nw1,b,v1,other,2,data_plane\n"
        )
    );
    write_report(&run, &report).unwrap();
    let path = run.path().join("server-cpu-by-thread-name.csv");
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        report.server_cpu_by_thread_name_csv()
    );
    let mut without = report.clone();
    for row in &mut without.rows {
        row.server_cpu_by_thread_name_whole_arm = None;
    }
    write_report(&run, &without).unwrap();
    assert!(!path.exists());
}

#[test]
fn cpu_min_and_max_are_the_cheapest_and_dearest_whole_run() {
    let temp = TempDir::new("run-totals");
    let run = RunDirectory::create_at(&temp.0.join("run")).unwrap();
    let steps = |per_step: [[u64; 3]; 2]| -> Vec<JobRecord> {
        per_step
            .iter()
            .map(|samples| {
                let mut job = thread_job(samples[1]);
                job.samples = samples
                    .iter()
                    .map(|&ns| StepCost {
                        thread_cpu_ns: Some(ns),
                        process_cpu_ns: ns,
                        wall_ns: ns,
                        report: StepReport::default(),
                    })
                    .collect();
                job.median_run = 1;
                job
            })
            .collect()
    };
    let mut arm = result("a", "w1", "v1", truth_answers());
    arm.ingest = steps([[1, 5, 10], [10, 6, 1]]);
    arm.ingested_samples = 1;
    arm.evaluate = steps([
        [1_000_000, 5_000_000, 10_000_000],
        [10_000_000, 6_000_000, 1_000_000],
    ]);
    put(&run, "a", "w1", "v1", CellOutcome::Ran, Some(arm));
    let report = report(
        &run,
        &ReportTruth::Cells {
            engine: "a".into(),
            variant: "v1".into(),
        },
        Path::new("."),
        &aqpbm_core::harness::data::PreparedDataLocation::default(),
        SeriesMissingPoints::DropSeries,
    )
    .unwrap();
    let row = &report.rows[0];
    assert_eq!(
        (
            row.ingest_cpu_ns_per_sample_measured_runs,
            row.ingest_cpu_ns_per_sample_min,
            row.ingest_cpu_ns_per_sample_max
        ),
        (Some(3), Some(11.0), Some(11.0))
    );
    assert_eq!(
        (
            row.query_cpu_ms_per_evaluation_measured_runs,
            row.query_cpu_ms_per_evaluation_min,
            row.query_cpu_ms_per_evaluation_max
        ),
        (Some(3), Some(5.5), Some(5.5))
    );
    assert_eq!(
        (
            row.ingest_cpu_ns_per_sample_median_run,
            row.query_cpu_ms_per_evaluation_median_run
        ),
        (Some(11.0), Some(5.5))
    );
}

#[test]
fn the_median_whole_run_lies_between_the_cheapest_and_dearest_run() {
    let temp = TempDir::new("median-run");
    let run = RunDirectory::create_at(&temp.0.join("run")).unwrap();
    let steps = |unit: u64| -> Vec<JobRecord> {
        [[1, 1, 10], [1, 10, 1], [10, 1, 1]]
            .iter()
            .map(|per_run: &[u64; 3]| {
                let mut job = thread_job(unit);
                job.samples = per_run
                    .iter()
                    .map(|&units| StepCost {
                        thread_cpu_ns: Some(units * unit),
                        process_cpu_ns: units * unit,
                        wall_ns: units * unit,
                        report: StepReport::default(),
                    })
                    .collect();
                job.median_run = per_run.iter().position(|&units| units == 1).unwrap();
                job
            })
            .collect()
    };
    let mut arm = result("a", "w1", "v1", truth_answers());
    arm.ingest = steps(1);
    arm.ingested_samples = 1;
    arm.evaluate = steps(1_000_000);
    put(&run, "a", "w1", "v1", CellOutcome::Ran, Some(arm));
    let report = report(
        &run,
        &ReportTruth::Cells {
            engine: "a".into(),
            variant: "v1".into(),
        },
        Path::new("."),
        &aqpbm_core::harness::data::PreparedDataLocation::default(),
        SeriesMissingPoints::DropSeries,
    )
    .unwrap();
    let row = &report.rows[0];
    assert_eq!(
        (
            row.ingest_cpu_ns_per_sample,
            row.ingest_cpu_ns_per_sample_min,
            row.ingest_cpu_ns_per_sample_median_run,
            row.ingest_cpu_ns_per_sample_max
        ),
        (Some(3.0), Some(12.0), Some(12.0), Some(12.0))
    );
    assert_eq!(
        (
            row.query_cpu_ms_per_evaluation,
            row.query_cpu_ms_per_evaluation_min,
            row.query_cpu_ms_per_evaluation_median_run,
            row.query_cpu_ms_per_evaluation_max
        ),
        (Some(1.0), Some(4.0), Some(4.0), Some(4.0))
    );
    let csv = report.summary_csv();
    let line = csv.lines().nth(1).unwrap();
    assert!(line.ends_with(",3,12,12,3,4,4,12,4"), "{line}");
}

#[test]
fn without_harness_cpu_the_engine_counter_is_the_median_of_its_own_values() {
    let temp = TempDir::new("counter-median");
    let run = RunDirectory::create_at(&temp.0.join("run")).unwrap();
    let mut job = server_job(0, Some(1_000_000));
    job.samples = [5_000_000, 1_000_000, 3_000_000]
        .map(|counter_ns| {
            let mut cost = job.median.clone();
            cost.report.engine_reported_cpu_ns = Some(counter_ns);
            cost
        })
        .to_vec();
    job.median_run = 1;
    let mut arm = result("a", "w1", "v1", truth_answers());
    arm.cpu_source = "not measured".into();
    arm.evaluate = vec![job];
    put(&run, "a", "w1", "v1", CellOutcome::Ran, Some(arm));
    let report = report(
        &run,
        &ReportTruth::Cells {
            engine: "a".into(),
            variant: "v1".into(),
        },
        Path::new("."),
        &aqpbm_core::harness::data::PreparedDataLocation::default(),
        SeriesMissingPoints::DropSeries,
    )
    .unwrap();
    let row = &report.rows[0];
    assert_eq!(
        (
            row.cpu_accounting,
            row.query_cpu_ms_per_evaluation,
            row.engine_counter_cpu_ms_per_evaluation
        ),
        (Some("not measured"), None, Some(3.0))
    );
}

fn report_error(run: &RunDirectory, engine: &str, variant: &str) -> String {
    report(
        run,
        &ReportTruth::Cells {
            engine: engine.into(),
            variant: variant.into(),
        },
        std::path::Path::new("."),
        &aqpbm_core::harness::data::PreparedDataLocation::default(),
        SeriesMissingPoints::DropSeries,
    )
    .unwrap_err()
    .to_string()
}

/// P2: the relative-error rules.
#[test]
fn relative_errors_follow_the_stated_rules() {
    use aqpbm_core::harness::benchmark_external::relative_error;
    assert_eq!(relative_error(11.0, 10.0), 0.1);
    assert_eq!(relative_error(0.0, 0.0), 0.0);
    assert_eq!(relative_error(1.0, 0.0), f64::INFINITY);
    assert_eq!(relative_error(f64::NAN, f64::NAN), 0.0);
    assert_eq!(relative_error(f64::NAN, 1.0), f64::INFINITY);
    assert_eq!(relative_error(1.0, f64::NAN), f64::INFINITY);
    assert_eq!(relative_error(1.0, f64::INFINITY), f64::INFINITY);
    assert_eq!(relative_error(f64::INFINITY, 1.0), f64::INFINITY);
    assert_eq!(
        relative_error(f64::NEG_INFINITY, f64::INFINITY),
        f64::INFINITY
    );
    assert_eq!(relative_error(f64::INFINITY, f64::INFINITY), 0.0);
}

/// Review items 5 and 7: engine runs that read different data, or answered at
/// other times than the truth, are refused by the report.
#[test]
fn the_report_refuses_engine_runs_that_did_not_run_the_same_data_or_times() {
    let temp = TempDir::new("p7");
    let run = RunDirectory::create_at(&temp.0.join("run")).unwrap();
    put(
        &run,
        "a",
        "w1",
        "v1",
        CellOutcome::Ran,
        Some(result("a", "w1", "v1", truth_answers())),
    );
    put(
        &run,
        "b",
        "w1",
        "v1",
        CellOutcome::Ran,
        Some(result("b", "w1", "v1", vec![(10, answers(&[]))])),
    );
    let error = report_error(&run, "a", "v1");
    assert!(
        error.contains("[10]") && error.contains("[10, 20]"),
        "{error}"
    );

    let temp = TempDir::new("p8");
    let run = RunDirectory::create_at(&temp.0.join("run")).unwrap();
    put(
        &run,
        "a",
        "w1",
        "v1",
        CellOutcome::Ran,
        Some(result("a", "w1", "v1", truth_answers())),
    );
    let mut other = result("b", "w1", "v1", truth_answers());
    other.ingested_samples = 5;
    put(&run, "b", "w1", "v1", CellOutcome::Ran, Some(other));
    let error = report_error(&run, "a", "v1");
    assert!(
        error.contains("4") && error.contains("5") && error.contains("same data"),
        "{error}"
    );
}

/// A workload or variant name that cannot be part of a result file name is
/// refused before any cell runs, not after its arm ran.
#[test]
fn result_file_names_are_checked_before_any_cell_runs() {
    let temp = TempDir::new("names");
    let run = fixture(&temp, "{}", "{}");
    let workloads = run.path().join("workloads");
    let spec = workload("w__3");
    write(
        &workloads.join("w__3.json"),
        &serde_json::to_string(&spec).unwrap(),
    );
    for variant in ["v1", "v2"] {
        write(
            &run.path().join(format!("plans/{variant}/w__3.plan.json")),
            "{}",
        );
    }
    let error = run_fake(&run, None).unwrap_err();
    assert!(error.contains("w__3") && error.contains("__"), "{error}");
    assert!(!run.path().join("results/fake").exists());
}

#[test]
fn variants_without_plans_and_variants_run_only_when_named() {
    let temp = TempDir::new("plan-free");
    let run = fixture(&temp, "{}", "{}");
    let plans = run.path().join("plans");
    write(
        &plans.join("normal/variant.json"),
        r#"{"substitutions_allowed": true, "plans": false}"#,
    );
    write(
        &plans.join("named/variant.json"),
        r#"{"substitutions_allowed": true, "plans": false, "run_by_default": false}"#,
    );
    let workloads = read_workloads(&run).unwrap();
    let variants = read_variants(&run, &workloads).unwrap();
    let normal = variants.iter().find(|v| v.name == "normal").unwrap();
    assert!(normal
        .entries
        .values()
        .all(|e| *e == PlanEntry::QueryTextOnly));
    assert_eq!(normal.entries.len(), 2);

    let cells = run_fake(&run, None).unwrap();
    let ran: std::collections::BTreeSet<(String, String)> = cells
        .iter()
        .map(|c| (c.workload.clone(), c.variant.clone()))
        .collect();
    assert!(ran.contains(&("w1".into(), "normal".into())));
    assert!(ran.contains(&("w2".into(), "normal".into())));
    assert!(!ran.iter().any(|(_, v)| v == "named"));

    let named = run_fake(&run, Some(&["named".to_string()])).unwrap();
    let only_named = TempDir::new("only-named");
    let lone = fixture(&only_named, "{}", "{}");
    for variant in ["v1", "v2"] {
        let path = lone.path().join(format!("plans/{variant}/variant.json"));
        let text = std::fs::read_to_string(&path).unwrap();
        write(&path, &text.replace('}', r#", "run_by_default": false}"#));
    }
    let error = run_fake(&lone, None).unwrap_err();
    assert!(error.contains("--arm"), "{error}");
    assert_eq!(named.len(), 2);
    assert!(named.iter().all(|c| c.variant == "named"));

    write(&plans.join("normal/w1.plan.json"), "{}");
    let error = read_variants(&run, &workloads).unwrap_err().to_string();
    assert!(error.contains("plans: false"), "{error}");
}

#[test]
fn answers_are_scored_against_each_queries_declared_statistic() {
    let temp = TempDir::new("declared");
    let run = RunDirectory::create_at(&temp.0.join("run")).unwrap();
    let mut spec = workload("w1");
    spec.queries[0].id = "distinct".into();
    spec.queries[0].truth = Some(Truth {
        statistic: Statistic::Distinct,
        metric: "m".into(),
        matchers: BTreeMap::new(),
    });
    let mut undeclared = spec.queries[0].clone();
    undeclared.id = "undeclared".into();
    undeclared.truth = None;
    spec.queries.push(undeclared);
    let mut quantile = spec.queries[0].clone();
    quantile.id = "median".into();
    quantile.truth = Some(Truth {
        statistic: Statistic::Quantile(0.5),
        metric: "m".into(),
        matchers: BTreeMap::new(),
    });
    spec.queries.push(quantile);
    write(
        &run.path().join("workloads/w1.json"),
        &serde_json::to_string(&spec).unwrap(),
    );
    let mut plain = workload("w2");
    plain.queries[0].truth = None;
    write(
        &run.path().join("workloads/w2.json"),
        &serde_json::to_string(&plain).unwrap(),
    );
    let mut labels: Vec<SeriesLabels> = Vec::new();
    let mut generated = 0u64;
    for chunk in aqpbm_core::harness::data::workload_chunks(&spec.data, 10_000).unwrap() {
        let chunk = chunk.unwrap();
        generated += chunk.samples.len() as u64;
        for sample in chunk.samples {
            let mut l = (*sample.labels).clone();
            l.remove("__name__");
            if !labels.contains(&l) {
                labels.push(l);
            }
        }
    }
    labels.sort();
    assert_eq!(labels.len(), 2);
    let at = |values: Vec<(SeriesLabels, f64)>| {
        Answers(
            [
                ("distinct".to_string(), values.clone().into_iter().collect()),
                ("undeclared".to_string(), BTreeMap::new()),
                ("median".to_string(), values.into_iter().collect()),
            ]
            .into_iter()
            .collect(),
        )
    };
    let mut extra = labels[0].clone();
    extra.insert("s".into(), "nowhere".into());
    let answers = vec![
        (
            10_000,
            at(vec![(labels[0].clone(), 10.0), (labels[1].clone(), 10.0)]),
        ),
        (20_000, at(vec![(labels[0].clone(), 12.0)])),
        (
            30_000,
            at(vec![
                (labels[0].clone(), 10.0),
                (labels[1].clone(), 10.0),
                (extra, 3.0),
            ]),
        ),
    ];
    let mut w1 = result("e", "w1", "v", answers);
    w1.ingested_samples = generated;
    put(&run, "e", "w1", "v", CellOutcome::Ran, Some(w1.clone()));
    let mut w2 = result("e", "w2", "v", vec![(10_000, answers_of_sum())]);
    w2.ingested_samples = generated;
    put(&run, "e", "w2", "v", CellOutcome::Ran, Some(w2));
    let report = report(
        &run,
        &ReportTruth::Declared,
        std::path::Path::new("."),
        &aqpbm_core::harness::data::PreparedDataLocation::default(),
        SeriesMissingPoints::DropSeries,
    )
    .unwrap();
    assert_eq!(report.truth, "declared");
    let distinct: Vec<_> = report
        .accuracy
        .iter()
        .filter(|a| a.workload == "w1" && a.query == "distinct")
        .collect();
    assert_eq!(distinct.len(), 1, "{:?}", report.accuracy);
    assert!(!report.accuracy.iter().any(|a| a.query == "undeclared"));
    let median = report
        .accuracy
        .iter()
        .find(|a| a.query == "median")
        .unwrap();
    assert_eq!(median.errors.points, 5);
    assert_eq!(median.errors.missing_points, 1);
    assert_eq!(median.errors.max_relative_error, None);
    assert!(
        median.scores.keys().any(|name| name.contains("rank")),
        "{:?}",
        median.scores
    );
    let errors = &distinct[0].errors;
    assert_eq!(errors.points, 5);
    assert_eq!(errors.missing_points, 1);
    assert_eq!(errors.extra_points, 1);
    assert!((errors.max_relative_error.unwrap() - 0.2).abs() < 1e-12);
    assert_eq!(errors.median_relative_error, Some(0.0));
    assert!(distinct[0].scores.contains_key("relative_error"));
    assert!(!distinct[0].scores.contains_key("truth"));
    assert!(!distinct[0].scores.contains_key("estimate"));
    let fidelity = distinct[0].fidelity.as_ref().unwrap();
    assert_eq!((fidelity.truth_series, fidelity.scored_series), (2, 1));
    assert_eq!(median.fidelity, None);
    let w2 = report.rows.iter().find(|r| r.workload == "w2").unwrap();
    assert!(w2.no_truth);
    write_report(&run, &report).unwrap();
    let scores = std::fs::read_to_string(run.path().join("scores.csv")).unwrap();
    let mut edited = spec.clone();
    edited.data[0].description.duration_ms = 30_000;
    write(
        &run.path().join("workloads/w1.json"),
        &serde_json::to_string(&edited).unwrap(),
    );
    let error = aqpbm_core::harness::benchmark_external::report(
        &run,
        &ReportTruth::Declared,
        std::path::Path::new("."),
        &aqpbm_core::harness::data::PreparedDataLocation::default(),
        SeriesMissingPoints::DropSeries,
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("generates"), "{error}");
    assert!(scores.starts_with("workload,engine,variant,query,score,max,median,points\n"));
    assert!(
        scores.contains("w1,e,v,distinct,relative_error,0.2,0,5"),
        "{scores}"
    );
}

fn answers_of_sum() -> Answers {
    Answers([("sum".to_string(), BTreeMap::new())].into_iter().collect())
}

#[test]
fn the_truth_is_declared_or_one_engines_cells() {
    assert_eq!(
        ReportTruth::parse("declared").unwrap(),
        ReportTruth::Declared
    );
    assert_eq!(
        ReportTruth::parse("fake/v1").unwrap(),
        ReportTruth::Cells {
            engine: "fake".into(),
            variant: "v1".into()
        }
    );
    assert!(ReportTruth::parse("fake").is_err());
}

#[test]
fn the_summary_has_a_processes_engine_memory_in_its_own_columns() {
    let temp = TempDir::new("process-memory");
    let run = RunDirectory::create_at(&temp.0.join("run")).unwrap();
    put(
        &run,
        "a",
        "w1",
        "v1",
        CellOutcome::Ran,
        Some(result("a", "w1", "v1", truth_answers())),
    );
    let mut p = result("p", "w1", "v1", truth_answers());
    p.cpu_source = "schedstat".into();
    p.server_process_memory_before = Some(ProcessesMemory {
        proportional_set_size_bytes: 1_048_576,
        peak_resident_set_size_bytes: Some(2_097_152),
    });
    p.server_process_memory_after = Some(ProcessesMemory {
        proportional_set_size_bytes: 3_145_728,
        peak_resident_set_size_bytes: Some(5_242_880),
    });
    put(&run, "p", "w1", "v1", CellOutcome::Ran, Some(p));
    let csv = report(
        &run,
        &ReportTruth::Cells {
            engine: "a".into(),
            variant: "v1".into(),
        },
        std::path::Path::new("."),
        &aqpbm_core::harness::data::PreparedDataLocation::default(),
        SeriesMissingPoints::DropSeries,
    )
    .unwrap()
    .summary_csv();
    let row: Vec<&str> = csv
        .lines()
        .find(|line| line.starts_with("w1,p,v1,"))
        .unwrap()
        .split(',')
        .collect();
    assert_eq!(row[4], "processes");
    assert_eq!(&row[9..15], ["", "", "", "1048576", "3145728", "5242880"]);
}

#[test]
fn a_workload_of_series_groups_runs_and_answers_over_its_generated_samples() {
    let temp = TempDir::new("series-groups");
    let run = RunDirectory::create_at(&temp.0.join("run")).unwrap();
    let workload: WorkloadSpec = serde_json::from_value(serde_json::json!({
        "name": "groups",
        "start_ms": 0,
        "duration_ms": 60000,
        "seed": 7,
        "metrics": [{"name": "m", "sample_interval_ms": 1000, "series": [
            {"count": 2, "labels": {"s": "s{i}"},
             "baseline": {"kind": "uniform", "lower_bound": 0.0, "upper_bound": 10.0, "seed": 1},
             "phases": [{"start_offset_ms": 20000, "end_offset_ms": 40000, "ramp_ms": 0,
                 "change": {"scale": {"factor": 3.0}}}]}]}],
        "queries": [{"id": "sum", "texts": [{"language": "PromQl", "text": "sum_over_time(m[10s])"}],
            "window_ms": 10000, "evaluation_interval_ms": 10000}]
    }))
    .unwrap();
    write(
        &run.path().join("workloads/groups.json"),
        &serde_json::to_string(&workload).unwrap(),
    );
    write(
        &run.path().join("plans/text/variant.json"),
        r#"{"substitutions_allowed": false, "plans": false}"#,
    );
    let cells = run_fake(&run, None).unwrap();
    assert_eq!(
        outcomes(&cells),
        vec![("groups".into(), "text".into(), CellOutcome::Ran)]
    );
    let result = read_result(&run, "groups", "text");
    let series = aqpbm_core::harness::data::metric_series(&workload, Path::new(".")).unwrap();
    assert_eq!(result.ingested_samples, 120);
    let times: Vec<i64> = result.answers.iter().map(|(t, _)| *t).collect();
    assert_eq!(times, workload.evaluation_times(&workload.queries[0]));
    for (t, answers) in &result.answers {
        for generated in &series {
            let mut labels = generated.labels.clone();
            labels.remove("__name__");
            let sum: f64 = generated.between(t - 10_000, *t).iter().map(|p| p.1).sum();
            let answer = answers.get("sum", &labels).unwrap();
            assert!((answer - sum).abs() < 1e-9, "{t} {labels:?}");
        }
    }
}

#[test]
fn a_workload_asking_each_query_from_its_own_window_answers_as_its_one_query_workloads_do() {
    let temp = TempDir::new("own-window");
    let run = RunDirectory::create_at(&temp.0.join("run")).unwrap();
    let query = |id: &str, window_s: u64| {
        serde_json::json!({"id": id, "texts": [{"language": "PromQl",
            "text": format!("sum_over_time(m[{window_s}s])")}],
            "window_ms": window_s * 1000, "evaluation_interval_ms": 10000,
            "truth": {"statistic": "distinct", "metric": "m"}})
    };
    let spec = |name: &str, queries: Vec<serde_json::Value>, own_window: bool| -> WorkloadSpec {
        let mut spec = serde_json::json!({
            "name": name, "start_ms": 0, "duration_ms": 60000, "seed": 7,
            "metrics": [{"name": "m", "sample_interval_ms": 1000, "series": [
                {"count": 2, "labels": {"s": "s{i}"},
                 "baseline": {"kind": "uniform", "lower_bound": 0.0, "upper_bound": 10.0, "seed": 1}}]}],
            "queries": queries
        });
        if own_window {
            spec["each_query_from_own_window"] = serde_json::Value::Bool(true);
        }
        serde_json::from_value(spec).unwrap()
    };
    let both = spec("both", vec![query("short", 10), query("long", 30)], true);
    for workload in [
        &both,
        &spec("short", vec![query("short", 10)], false),
        &spec("long", vec![query("long", 30)], false),
    ] {
        write(
            &run.path().join(format!("workloads/{}.json", workload.name)),
            &serde_json::to_string(workload).unwrap(),
        );
    }
    write(
        &run.path().join("plans/text/variant.json"),
        r#"{"substitutions_allowed": false, "plans": false}"#,
    );
    let cells = run_fake(&run, None).unwrap();
    assert!(cells.iter().all(|cell| cell.outcome == CellOutcome::Ran));
    let combined = read_result(&run, "both", "text");
    let asked = |result: &ArmResult, query: &str| -> Vec<(i64, Vec<(SeriesLabels, f64)>)> {
        result
            .answers
            .iter()
            .filter_map(|(t, answers)| {
                answers
                    .0
                    .get(query)
                    .map(|series| (*t, series.clone().into_iter().collect()))
            })
            .collect()
    };
    let times = |answers: &[(i64, Vec<(SeriesLabels, f64)>)]| -> Vec<i64> {
        answers.iter().map(|(t, _)| *t).collect()
    };
    assert_eq!(
        combined.answers.iter().map(|(t, _)| *t).collect::<Vec<_>>(),
        (1..=6).map(|k| k * 10_000).collect::<Vec<i64>>()
    );
    assert_eq!(
        times(&asked(&combined, "long")),
        both.evaluation_times(&both.queries[1])
    );
    for ((t, answers), job) in combined.answers.iter().zip(&combined.evaluate) {
        for cost in job.samples.iter().chain([&job.median]) {
            assert_eq!(
                cost.report.query_wall_ns.keys().collect::<Vec<_>>(),
                answers.0.keys().collect::<Vec<_>>(),
                "{t}"
            );
        }
    }
    for query in ["short", "long"] {
        assert_eq!(
            asked(&combined, query),
            asked(&read_result(&run, query, "text"), query),
            "{query}"
        );
    }
    let report = report(
        &run,
        &ReportTruth::Declared,
        Path::new("."),
        &aqpbm_core::harness::data::PreparedDataLocation::default(),
        SeriesMissingPoints::DropSeries,
    )
    .unwrap();
    let scored = |workload: &str, query: &str| {
        report
            .accuracy
            .iter()
            .find(|a| a.workload == workload && a.query == query)
            .unwrap()
            .errors
            .clone()
    };
    for query in ["short", "long"] {
        assert_eq!(scored("both", query), scored(query, query), "{query}");
    }
    assert_eq!(scored("both", "long").missing_points, 0);
    assert_eq!(scored("both", "long").points, 8);
}

#[test]
fn an_engine_whose_cpu_is_not_measured_runs_with_empty_cpu_and_memory() {
    use aqpbm_core::harness::engine::CpuAccounting;
    use aqpbm_core::harness::protocol::{load_probe_for, JobMark, ProcessCpuFiles, PINS_THREADS};
    let temp = TempDir::new("not-measured");
    let run = fixture(&temp, "{}", "{}");
    let engine = FakeEngine {
        cpu_accounting: CpuAccounting::NotMeasured,
        engine_reported_cpu_ns: Some(2_000_000),
        ..FakeEngine::default()
    };
    let clocks = MeasurementClocks::with_calling_thread(&engine.clock);
    let mut probe = load_probe_for(&CpuAccounting::NotMeasured, &ProcessCpuFiles::os()).unwrap();
    let protocol = Protocol {
        max_core_busy_fraction: 0.1,
        ..protocol()
    };
    let cells = run_engine(
        &run,
        &engine,
        Some(&["v1".to_string()]),
        None,
        EngineRunSetup {
            data_root: Path::new("."),
            prepared: &aqpbm_core::harness::data::PreparedDataLocation::default(),
            protocol: &protocol,
            core: Some(0),
            probe: probe.as_mut(),
            clocks: &clocks,
            args: vec!["test".into()],
            harness_version: "0.1.0+test".into(),
            machine: None,
            scheduled: Default::default(),
            cpu_and_memory_sample_interval_ms: None,
        },
    )
    .unwrap();
    assert_eq!(cells[0].outcome, CellOutcome::Ran);
    let result = read_result(&run, "w1", "v1");
    assert_eq!(result.cpu_source, "not measured");
    assert!(result.server_memory_after.is_none() && result.server_cpu_ns_whole_arm.is_none());
    assert!(result
        .ingest
        .iter()
        .chain(&result.evaluate)
        .all(|job| job.marks.contains(&JobMark::IdleNotChecked)
            && job.marks.contains(&JobMark::NotPinned) != PINS_THREADS));
    let csv = report(
        &run,
        &ReportTruth::Cells {
            engine: "fake".into(),
            variant: "v1".into(),
        },
        Path::new("."),
        &aqpbm_core::harness::data::PreparedDataLocation::default(),
        SeriesMissingPoints::DropSeries,
    )
    .unwrap()
    .summary_csv();
    let row: Vec<&str> = csv
        .lines()
        .find(|line| line.starts_with("w1,fake,v1,"))
        .unwrap()
        .split(',')
        .collect();
    assert_eq!(&row[4..9], ["not measured", "", "", "2", ""]);
}
