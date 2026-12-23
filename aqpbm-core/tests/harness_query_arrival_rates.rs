use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use aqpbm_core::harness::engine::{EngineDescription, EngineError, SqlDialect, WorkloadSpec};
use aqpbm_core::harness::one_shot::{
    run_one_shot_queries, OneShotQueryEngine, OneShotResult, OneShotSchedule, OneShotSetup,
    QueryRun, ResultTable, ResultValue,
};
use aqpbm_core::harness::query_arrival_rates::{
    run_arrival_rates, ArrivalSettings, QuerySender, SentQuery,
};
use aqpbm_core::harness::run_directory::RunDirectory;

struct SleepingEngine {
    answer_after: Duration,
    fail_every: Option<usize>,
    refuses_senders: bool,
    idle_waits_before_error: Option<usize>,
}

impl Default for SleepingEngine {
    fn default() -> Self {
        SleepingEngine {
            answer_after: Duration::from_millis(50),
            fail_every: None,
            refuses_senders: false,
            idle_waits_before_error: None,
        }
    }
}

impl OneShotQueryEngine for SleepingEngine {
    fn description(&self) -> EngineDescription {
        EngineDescription {
            id: "sleeping".into(),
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
        Ok(None)
    }
    fn restart(&mut self) -> Result<(), EngineError> {
        Ok(())
    }
    fn run_query(&mut self, sql: &str) -> Result<QueryRun, EngineError> {
        if sql.contains("broken") {
            return Err(EngineError("no such column".into()));
        }
        Ok(QueryRun {
            table: ResultTable {
                columns: vec!["n".into()],
                rows: vec![vec![ResultValue::Integer(1)]],
            },
            engine_reported_seconds: None,
            engine_reported_cpu_seconds: None,
            details: Default::default(),
        })
    }
    fn wait_until_idle(&mut self) -> Result<(), EngineError> {
        match &mut self.idle_waits_before_error {
            Some(0) => Err(EngineError("still busy".into())),
            Some(left) => {
                *left -= 1;
                Ok(())
            }
            None => Ok(()),
        }
    }
    fn query_sender(&self, _senders: usize) -> Result<QuerySender, EngineError> {
        if self.refuses_senders {
            return Err(EngineError("one at a time".into()));
        }
        let (answer_after, fail_every) = (self.answer_after, self.fail_every);
        let asked = AtomicUsize::new(0);
        Ok(Arc::new(move |_sql: &str| {
            std::thread::sleep(answer_after);
            let position = asked.fetch_add(1, Ordering::SeqCst) + 1;
            SentQuery {
                outcome: match fail_every {
                    Some(every) if position.is_multiple_of(every) => Err("too many".into()),
                    _ => Ok(()),
                },
                answer_read_at: Some(Instant::now()),
            }
        }))
    }
}

fn answered(engine: &mut SleepingEngine, queries: &[(&str, &str)]) -> OneShotResult {
    let workload: WorkloadSpec = serde_json::from_value(serde_json::json!({
        "name": "events",
        "queries": [],
        "data": [],
        "one_shot_queries": queries
            .iter()
            .map(|(id, sql)| serde_json::json!({
                "id": id,
                "texts": [{"language": "Sql", "text": sql, "dialect": "DuckDb"}]
            }))
            .collect::<Vec<_>>()
    }))
    .unwrap();
    run_one_shot_queries(
        engine,
        &workload,
        &OneShotSetup {
            configuration: "exact",
            schedule: &OneShotSchedule {
                runs: 1,
                cold_first_run: false,
                queries: Vec::new(),
                query_variant: None,
            },
            data_directory: None,
            drop_caches: std::path::Path::new("/nonexistent"),
            cpu_and_memory_sample_interval_ms: None,
        },
        &mut |_| {},
    )
    .unwrap()
}

fn settings(rates: &[f64]) -> ArrivalSettings {
    serde_json::from_value(serde_json::json!({
        "rates_per_second": rates,
        "senders": 2,
        "warmup_seconds": 0.3,
        "measure_seconds": 1.5
    }))
    .unwrap()
}

const TWO: [(&str, &str); 2] = [("a", "SELECT 1"), ("b", "SELECT 2")];

#[test]
fn two_senders_of_50_ms_keep_20_per_second_and_not_80() {
    let mut engine = SleepingEngine::default();
    let answered = answered(&mut engine, &TWO);
    let mut lines = Vec::new();
    let (result, records) = run_arrival_rates(
        &mut engine,
        &answered,
        &settings(&[20.0, 80.0, 100.0]),
        None,
        &mut |line| lines.push(line.to_string()),
    )
    .unwrap();
    assert_eq!(result.highest_rate_kept, Some(20.0), "{result:#?}");
    assert_eq!(result.rates.len(), 2);
    assert!(result.stopped_because.as_ref().unwrap().contains("80"));
    let [kept, overloaded] = &result.rates[..] else {
        unreachable!()
    };
    assert!(kept.kept_up && kept.harness_kept_time);
    assert_eq!((kept.planned, kept.answered, kept.not_sent), (30, 30, 0));
    let latency = kept.from_planned_arrival.as_ref().unwrap();
    assert!((50.0..100.0).contains(&latency.median_ms), "{latency:?}");
    assert_eq!(
        kept.queries
            .iter()
            .map(|query| query.planned)
            .sum::<usize>(),
        30
    );

    assert!(!overloaded.kept_up);
    assert!(overloaded.not_kept_because[0].contains("unanswered queries grew"));
    assert_eq!(overloaded.planned, 120);
    assert_eq!(
        overloaded.planned,
        overloaded.answered + overloaded.failed + overloaded.not_sent
    );
    assert!(overloaded.not_sent > 0);
    assert!(overloaded.arrivals_that_waited_for_a_sender > 0);
    assert!(
        (30.0..42.0).contains(&overloaded.answered_per_second),
        "{}",
        overloaded.answered_per_second
    );
    let from_planned = overloaded.from_planned_arrival.as_ref().unwrap();
    let from_sending = overloaded.from_sending.as_ref().unwrap();
    assert!(from_planned.median_ms > 2.0 * from_sending.median_ms);
    assert_eq!(records.len(), 36 + 144);
    assert_eq!(records.iter().filter(|record| record.measured).count(), 150);
    assert!(lines.iter().any(|line| line.contains("not kept up")));

    let root = std::env::temp_dir().join(format!("aqpbm-arrival-rates-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let run = RunDirectory::create_at(&root.join("run")).unwrap();
    let path = run.write_arrival_rates(&result, &records).unwrap();
    assert!(path.ends_with("results/sleeping/events__exact.arrival-rates.json"));
    run.write_arrival_rates(&result, &records).unwrap();
    let read = run.read_arrival_rates().unwrap();
    assert_eq!(read.len(), 1);
    assert_eq!(read[0].highest_rate_kept, Some(20.0));
    assert_eq!(read[0].rates.len(), 2);
    let written =
        std::fs::read_to_string(path.with_file_name("events__exact.arrivals.jsonl")).unwrap();
    assert_eq!(written.lines().count(), 180);
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn failures_and_a_latency_limit_mean_a_rate_is_not_kept() {
    let mut engine = SleepingEngine {
        fail_every: Some(10),
        ..SleepingEngine::default()
    };
    let answered = answered(&mut engine, &TWO);
    let mut settings = settings(&[20.0]);
    settings.latency_limit_ms = Some(20.0);
    let (result, _) =
        run_arrival_rates(&mut engine, &answered, &settings, None, &mut |_| {}).unwrap();
    let rate = &result.rates[0];
    assert_eq!(result.highest_rate_kept, None);
    assert_eq!(rate.failed, 3);
    assert_eq!(rate.errors["too many"], 3);
    assert_eq!(rate.not_kept_because.len(), 2, "{rate:?}");
    assert!(rate.not_kept_because[1].contains("above 20 ms"));
}

#[test]
fn queries_that_failed_alone_are_left_out_and_named() {
    let mut engine = SleepingEngine::default();
    let answered = answered(&mut engine, &[("a", "SELECT 1"), ("bad", "SELECT broken")]);
    let (result, records) = run_arrival_rates(
        &mut engine,
        &answered,
        &settings(&[10.0]),
        None,
        &mut |_| {},
    )
    .unwrap();
    assert_eq!(result.queries, ["a"]);
    assert_eq!(result.queries_left_out[0].id, "bad");
    assert_eq!(result.queries_left_out[0].reason, "no such column");
    assert!(records.iter().all(|record| record.query == "a"));
}

#[test]
fn a_system_that_stays_busy_keeps_the_rates_already_measured() {
    let mut engine = SleepingEngine::default();
    let answered = answered(&mut engine, &TWO);
    engine.idle_waits_before_error = Some(1);
    let (result, _) = run_arrival_rates(
        &mut engine,
        &answered,
        &settings(&[10.0, 20.0]),
        None,
        &mut |_| {},
    )
    .unwrap();
    assert_eq!(result.rates.len(), 1);
    assert_eq!(result.highest_rate_kept, Some(10.0));
    assert!(result.stopped_because.unwrap().contains("still busy"));
}

#[test]
fn a_system_that_takes_one_query_at_a_time_is_refused() {
    let mut engine = SleepingEngine {
        refuses_senders: true,
        ..SleepingEngine::default()
    };
    let answered = answered(&mut engine, &TWO);
    let error = run_arrival_rates(
        &mut engine,
        &answered,
        &settings(&[10.0]),
        None,
        &mut |_| {},
    )
    .unwrap_err();
    assert!(error.to_string().contains("one at a time"), "{error}");
}
