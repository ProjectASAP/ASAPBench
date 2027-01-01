#![cfg(feature = "import")]

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use aqpbm_core::harness::data::SampleChunk;
use aqpbm_core::harness::engine::{
    Answers, ArmSpec, CpuAccounting, DataFile, DataFileFormat, EngineDescription, EngineError,
    EngineUnderTest, Footprint, InstalledArm, PlanSummary, Request, RequestError, RequestExchange,
    RequestSender, Response, StepReport, WorkloadSpec,
};
use aqpbm_core::harness::protocol::{NoIdleCheck, Protocol};
use aqpbm_core::harness::schedule::{
    ScheduleFiles, ScheduleFilter, ScheduledRunSettings, WrittenThrough,
};
use aqpbm_core::harness::scheduled_run::run_scheduled;

#[derive(Default)]
struct Seen {
    written: Vec<(i64, Vec<i64>)>,
    flushed: Vec<i64>,
    asked: Vec<(i64, i64)>,
}

#[derive(Default)]
struct SlowFirstRequest {
    first_ms: i64,
    first_answered: AtomicBool,
    latest_started_meanwhile_ms: AtomicI64,
}

struct Recorder {
    seen: Arc<Mutex<Seen>>,
    fail_writing_past_ms: Option<i64>,
    slow_first: Option<Arc<SlowFirstRequest>>,
}

struct RecorderArm {
    seen: Arc<Mutex<Seen>>,
    through_ms: i64,
    fail_writing_past_ms: Option<i64>,
    slow_first: Option<Arc<SlowFirstRequest>>,
}

impl EngineUnderTest for Recorder {
    fn description(&self) -> EngineDescription {
        EngineDescription {
            id: "recorder".into(),
            version: "test".into(),
            version_dirty: false,
            build_profile: "test".into(),
        }
    }

    fn cpu_accounting(&self) -> CpuAccounting {
        CpuAccounting::NotMeasured
    }

    fn install(
        &self,
        _workload: &WorkloadSpec,
        _arm: &ArmSpec,
    ) -> Result<Box<dyn InstalledArm>, EngineError> {
        Ok(Box::new(RecorderArm {
            seen: Arc::clone(&self.seen),
            through_ms: i64::MIN,
            fail_writing_past_ms: self.fail_writing_past_ms,
            slow_first: self.slow_first.clone(),
        }))
    }
}

impl InstalledArm for RecorderArm {
    fn plan_summary(&self) -> PlanSummary {
        PlanSummary::default()
    }

    fn ingest(&mut self, chunk: &SampleChunk) -> Result<StepReport, EngineError> {
        if self
            .fail_writing_past_ms
            .is_some_and(|limit| chunk.end_ms > limit)
        {
            return Err(EngineError("timed out".into()));
        }
        self.through_ms = chunk.end_ms;
        self.seen.lock().unwrap().written.push((
            chunk.end_ms,
            chunk.samples.iter().map(|s| s.ts_ms).collect(),
        ));
        Ok(StepReport::default())
    }

    fn flush(&mut self) -> Result<(), EngineError> {
        self.seen.lock().unwrap().flushed.push(self.through_ms);
        Ok(())
    }

    fn empty_writes_advance_visible_time(&self) -> bool {
        true
    }

    fn evaluate(&mut self, _at_ms: i64) -> Result<(Answers, StepReport), EngineError> {
        Err(EngineError("periodic evaluation is not used here".into()))
    }

    fn execute(&mut self, request: &Request) -> RequestExchange {
        let answer = || -> Result<Response, RequestError> {
            let Request::Instant { time_ms, .. } = request else {
                return Err(RequestError {
                    status: Some(400),
                    message: "only instant requests".into(),
                });
            };
            self.seen
                .lock()
                .unwrap()
                .asked
                .push((*time_ms, self.through_ms));
            Ok(Response::Scalar {
                value: self.through_ms.to_string(),
            })
        };
        RequestExchange::without_byte_counts(answer())
    }

    fn request_sender(&self) -> Option<RequestSender> {
        if let Some(slow) = self.slow_first.clone() {
            return Some(Arc::new(move |request: &Request| {
                let answer = || -> Result<Response, RequestError> {
                    let Request::Instant { time_ms, .. } = request else {
                        return Err(RequestError {
                            status: Some(400),
                            message: "only instant requests".into(),
                        });
                    };
                    if *time_ms == slow.first_ms {
                        std::thread::sleep(std::time::Duration::from_millis(500));
                        slow.first_answered.store(true, Ordering::SeqCst);
                    } else if !slow.first_answered.load(Ordering::SeqCst) {
                        slow.latest_started_meanwhile_ms
                            .fetch_max(*time_ms, Ordering::SeqCst);
                    }
                    Ok(Response::Scalar {
                        value: time_ms.to_string(),
                    })
                };
                RequestExchange::without_byte_counts(answer())
            }));
        }
        Some(Arc::new(|request: &Request| {
            let answer = || -> Result<Response, RequestError> {
                let Request::Instant { time_ms, .. } = request else {
                    return Err(RequestError {
                        status: Some(400),
                        message: "only instant requests".into(),
                    });
                };
                std::thread::sleep(std::time::Duration::from_millis(
                    (6000 - *time_ms as u64) / 20,
                ));
                Ok(Response::Scalar {
                    value: time_ms.to_string(),
                })
            };
            RequestExchange::without_byte_counts(answer())
        }))
    }

    fn footprint(&self) -> Result<Footprint, EngineError> {
        Ok(Footprint {
            view_bytes: 0,
            raw_retained_bytes: 0,
            peak_bytes: None,
        })
    }
}

fn scratch(name: &str) -> PathBuf {
    let directory =
        std::env::temp_dir().join(format!("scheduled-run-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).unwrap();
    directory
}

fn setup(root: &Path) -> WorkloadSpec {
    std::fs::write(
        root.join("data.jsonl"),
        concat!(
            r#"{"metric":{"__name__":"m","job":"a"},"values":[1,2,3,4,5],"timestamps":[1000,2000,3000,4000,5000]}"#,
            "\n",
            r#"{"metric":{"__name__":"m","job":"b"},"values":[1,2],"timestamps":[1500,4500]}"#,
            "\n"
        ),
    )
    .unwrap();
    std::fs::write(
        root.join("queries.jsonl"),
        concat!(
            r#"{"id":"q","kind":"instant","texts":[{"language":"PromQl","text":"m"}],"lookback_ms":2000}"#,
            "\n",
            r#"{"id":"l","kind":"labels"}"#,
            "\n"
        ),
    )
    .unwrap();
    std::fs::write(
        root.join("requests.jsonl"),
        concat!(
            r#"{"send_ms":2000,"query":"q","class":"rule","time_ms":2000}"#,
            "\n",
            r#"{"send_ms":2600,"query":"q","class":"rule","time_ms":2500}"#,
            "\n",
            r#"{"send_ms":4600,"query":"l","class":"adhoc","start_ms":0,"end_ms":4600}"#,
            "\n",
            r#"{"send_ms":4700,"query":"q","class":"rule","time_ms":4700}"#,
            "\n"
        ),
    )
    .unwrap();
    WorkloadSpec {
        start_ms: Some(0),
        duration_ms: Some(6000),
        data_files: vec![DataFile {
            format: DataFileFormat::VictoriaMetricsJsonLines,
            path: "data.jsonl".into(),
            region: None,
            sha256: None,
        }],
        schedule: Some(ScheduleFiles {
            queries: Some("queries.jsonl".into()),
            requests: Some("requests.jsonl".into()),
            query_schedule: None,
            filter: ScheduleFilter::default(),
        }),
        ..WorkloadSpec::periodic("w".into(), Vec::new(), Vec::new())
    }
}

fn lines(path: &Path) -> Vec<serde_json::Value> {
    let mut text = String::new();
    zstd::stream::read::Decoder::new(std::fs::File::open(path).unwrap())
        .unwrap()
        .read_to_string(&mut text)
        .unwrap();
    text.lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

type Ran = (
    Seen,
    PathBuf,
    Result<
        aqpbm_core::harness::scheduled_run::ScheduledSummary,
        aqpbm_core::harness::scheduled_run::ScheduledRunError,
    >,
);

fn run(
    name: &str,
    written_through: WrittenThrough,
) -> (
    Seen,
    PathBuf,
    aqpbm_core::harness::scheduled_run::ScheduledSummary,
) {
    let settings = ScheduledRunSettings {
        written_through,
        ..ScheduledRunSettings::default()
    };
    let (seen, root, summary) = run_with(name, settings, None);
    (seen, root, summary.unwrap())
}

fn run_failing(
    name: &str,
    written_through: WrittenThrough,
    fail_writing_past_ms: Option<i64>,
) -> Ran {
    let settings = ScheduledRunSettings {
        written_through,
        ..ScheduledRunSettings::default()
    };
    run_with(name, settings, fail_writing_past_ms)
}

fn run_with(name: &str, settings: ScheduledRunSettings, fail_writing_past_ms: Option<i64>) -> Ran {
    std::env::set_var(
        "ASAPBENCH_PREPARED_ROOT",
        std::env::temp_dir().join(format!("scheduled-run-prepared-{}", std::process::id())),
    );
    let root = scratch(name);
    let workload = setup(&root);
    let seen = Arc::new(Mutex::new(Seen::default()));
    let engine = Recorder {
        seen: Arc::clone(&seen),
        fail_writing_past_ms,
        slow_first: None,
    };
    let arm = ArmSpec {
        name: "text".into(),
        raw_data_retained: true,
        engine_options: serde_json::json!({}),
    };
    let protocol = Protocol {
        warmup_runs: 0,
        measured_runs: 1,
        ..Protocol::default()
    };
    let summary = run_scheduled(
        &engine,
        &workload,
        &root,
        &aqpbm_core::harness::data::PreparedDataLocation::default(),
        &arm,
        &settings,
        &protocol,
        0,
        &mut NoIdleCheck,
        &root.join("out"),
        "w__text",
    );
    let seen = std::mem::take(&mut *seen.lock().unwrap());
    (seen, root, summary)
}

#[test]
fn writes_data_through_each_send_time_before_its_request() {
    let (seen, root, summary) = run("send-time", WrittenThrough::SendTime { lag_ms: 0 });
    assert_eq!(seen.asked, vec![(2000, 2000), (2500, 2600), (4700, 4700)]);
    assert_eq!(seen.written[0], (2000, vec![1000, 1500, 2000]));
    assert_eq!(
        seen.written[seen.written.len() - 2],
        (4600, vec![3000, 4000, 4500])
    );
    assert_eq!(seen.written.last().unwrap(), &(4700, vec![]));
    assert_eq!(
        seen.flushed,
        seen.written.iter().map(|(end, _)| *end).collect::<Vec<_>>()
    );
    assert_eq!(
        (summary.requests, summary.answered, summary.failed),
        (4, 3, 1)
    );
    assert_eq!(summary.samples_not_written, 1);
    assert_eq!(summary.window_before_data, 2);
    assert_eq!(summary.writes_before_first_request.samples, 3);
    let records = lines(&root.join("out").join(&summary.requests_file));
    assert_eq!(records.len(), 4);
    assert_eq!(records[2]["outcome"], "failed");
    assert_eq!(records[2]["status"], 400);
    assert_eq!(records[0]["window_before_data"], true);
    assert_eq!(records[1]["response"]["value"], "2600");
    let ages: Vec<_> = records
        .iter()
        .map(|r| r["query_data_age_ms"].as_i64().unwrap())
        .collect();
    assert_eq!(ages, vec![0, 100, 0, 0]);
    let totals: Vec<_> = summary
        .by_class_and_kind
        .iter()
        .map(|t| (t.class.as_str(), t.kind.as_str(), t.requests))
        .collect();
    assert_eq!(totals, vec![("adhoc", "labels", 1), ("rule", "instant", 3)]);
}

#[test]
fn writes_every_sample_before_the_first_request_when_told_to() {
    let (seen, _, summary) = run("data-end", WrittenThrough::DataEnd);
    assert_eq!(seen.written.len(), 1);
    assert_eq!(seen.written[0].1.len(), 7);
    assert!(seen.asked.iter().all(|(_, through)| *through == 5000));
    assert_eq!(summary.writes_before_first_request.samples, 7);
    assert_eq!(summary.writes_after_first_request.writes, 0);
    assert_eq!(summary.samples_not_written, 0);
}

#[test]
fn lags_the_data_behind_each_send_time() {
    let (seen, _, _) = run("lag", WrittenThrough::SendTime { lag_ms: 600 });
    assert_eq!(seen.asked, vec![(2000, 1400), (2500, 2000), (4700, 4100)]);
}

#[test]
fn a_write_that_fails_keeps_the_logs_and_counts_the_rest_as_not_sent() {
    let (seen, root, ran) = run_failing(
        "stopped",
        WrittenThrough::SendTime { lag_ms: 0 },
        Some(3000),
    );
    assert!(ran.is_err());
    assert_eq!(seen.asked, vec![(2000, 2000), (2500, 2600)]);
    let out = root.join("out");
    let summary: aqpbm_core::harness::scheduled_run::ScheduledSummary =
        serde_json::from_str(&std::fs::read_to_string(out.join("w__text.scheduled.json")).unwrap())
            .unwrap();
    let stopped = summary.stopped.as_ref().unwrap();
    assert_eq!(stopped.written_through_ms, 2600);
    assert!(stopped.error.contains("timed out"));
    assert_eq!(
        (summary.answered, summary.failed, summary.not_sent),
        (2, 0, 2)
    );
    assert!(summary.footprint.is_none());
    let records = lines(&out.join(&summary.requests_file));
    let indexes: Vec<_> = records
        .iter()
        .map(|r| r["index"].as_u64().unwrap())
        .collect();
    assert_eq!(indexes, vec![1, 2, 3, 4]);
    assert_eq!(records[2]["outcome"], "failed");
    assert!(records[2]["error"]
        .as_str()
        .unwrap()
        .starts_with("not sent: the run stopped"));
    assert_eq!(lines(&out.join(&summary.writes_file)).len(), 2);
}

#[test]
fn the_first_request_waits_for_the_pause_after_the_first_write() {
    for senders in [1, 4] {
        let settings = ScheduledRunSettings {
            speed: Some(1000.0),
            senders,
            pause_after_first_write_ms: 300,
            ..ScheduledRunSettings::default()
        };
        let started = std::time::Instant::now();
        let (_, _, ran) = run_with(&format!("paused-{senders}"), settings, None);
        let summary = ran.unwrap();
        assert!(started.elapsed() >= std::time::Duration::from_millis(300));
        assert_eq!(summary.not_sent, 0);
    }
}

#[test]
fn several_senders_stop_sending_soon_after_a_write_fails() {
    let settings = ScheduledRunSettings {
        speed: Some(0.5),
        senders: 4,
        ..ScheduledRunSettings::default()
    };
    let started = std::time::Instant::now();
    let (_, root, ran) = run_with("senders-stopped", settings, Some(3000));
    let elapsed = started.elapsed();
    assert!(ran.is_err());
    assert!(
        elapsed < std::time::Duration::from_millis(5000),
        "{elapsed:?}"
    );
    let out = root.join("out");
    let summary: aqpbm_core::harness::scheduled_run::ScheduledSummary =
        serde_json::from_str(&std::fs::read_to_string(out.join("w__text.scheduled.json")).unwrap())
            .unwrap();
    assert_eq!(summary.not_sent, 2);
    let records = lines(&out.join(&summary.requests_file));
    assert!(records[2..].iter().all(|r| r["error"]
        .as_str()
        .unwrap()
        .starts_with("not sent: the run stopped")));
}

#[test]
fn several_senders_record_answers_in_request_order() {
    let settings = ScheduledRunSettings {
        speed: Some(1000.0),
        senders: 4,
        ..ScheduledRunSettings::default()
    };
    let (_, root, ran) = run_with("senders", settings, None);
    let summary = ran.unwrap();
    assert_eq!(
        (summary.requests, summary.answered, summary.failed),
        (4, 3, 1)
    );
    let out = root.join("out");
    let records = lines(&out.join(&summary.requests_file));
    let indexes: Vec<_> = records
        .iter()
        .map(|r| r["index"].as_u64().unwrap())
        .collect();
    assert_eq!(indexes, vec![1, 2, 3, 4]);
    assert_eq!(records[0]["response"]["value"], "2000");
    assert_eq!(records[3]["response"]["value"], "4700");
    assert!(records
        .iter()
        .all(|r| r["data_written_through_ms"].is_i64() && r["queued_ms"].is_f64()));
    assert!(summary.harness_kept_time.is_some());
    assert!(summary.data_behind_requests.is_some());
    let writes = lines(&out.join(&summary.writes_file));
    assert!(writes
        .iter()
        .filter(|w| w["before_first_request"] == false)
        .all(|w| w["harness_late_ms"].is_f64()));
    assert_eq!(writes.last().unwrap()["through_ms"], 4700);
    let compared = aqpbm_core::harness::scheduled_compare::compare_scheduled(
        &out.join(&summary.requests_file),
        &out.join(&summary.requests_file),
        &aqpbm_core::harness::scheduled_compare::QUERY_DATA_AGE_BOUNDS_MS,
        aqpbm_core::harness::series_fidelity::SeriesMissingPoints::DropSeries,
        &out,
        "self",
    )
    .unwrap();
    assert_eq!(compared.overall.both_answered, 3);
}

#[test]
fn without_a_flush_each_write_the_data_before_the_first_request_is_flushed_once() {
    let settings = ScheduledRunSettings {
        flush_each_write: false,
        ..ScheduledRunSettings::default()
    };
    let (seen, _, ran) = run_with("flush-once", settings, None);
    ran.unwrap();
    assert!(seen.written.len() > 1);
    assert_eq!(seen.flushed, vec![2000]);
}

fn samples_written_after_the_first_request(seen: &Seen) -> Vec<Vec<i64>> {
    seen.written[1..]
        .iter()
        .map(|(_, samples)| samples.clone())
        .filter(|samples| !samples.is_empty())
        .collect()
}

#[test]
fn several_senders_write_once_a_batch_is_full_or_the_data_ends() {
    let unbatched = ScheduledRunSettings {
        speed: Some(5.0),
        senders: 4,
        ..ScheduledRunSettings::default()
    };
    let (seen, _, ran) = run_with("unbatched", unbatched.clone(), None);
    ran.unwrap();
    assert_eq!(
        samples_written_after_the_first_request(&seen),
        vec![vec![3000], vec![4000], vec![4500]]
    );
    let batched = ScheduledRunSettings {
        write_batch_samples: 2,
        write_flush_interval_ms: 60_000,
        flush_each_write: false,
        ..unbatched
    };
    let (seen, _, ran) = run_with("batched", batched, None);
    let summary = ran.unwrap();
    assert_eq!(
        samples_written_after_the_first_request(&seen),
        vec![vec![3000, 4000], vec![4500]]
    );
    assert_eq!(seen.flushed, vec![2000]);
    assert!(
        summary.harness_write_late_ms_max.unwrap() < summary.settings.harness_late_limit_ms,
        "{:?}",
        summary.harness_write_late_ms_max
    );
    assert_eq!(summary.harness_kept_time, Some(true));
}

#[test]
fn several_senders_write_a_part_batch_once_its_first_sample_waited_long_enough() {
    let settings = ScheduledRunSettings {
        speed: Some(5.0),
        senders: 4,
        write_batch_samples: 100,
        write_flush_interval_ms: 1,
        ..ScheduledRunSettings::default()
    };
    let (seen, _, ran) = run_with("batch-waited", settings, None);
    ran.unwrap();
    let written = samples_written_after_the_first_request(&seen);
    assert_eq!(written.concat(), vec![3000, 4000, 4500]);
    assert!(written.len() > 1, "{written:?}");
}

#[test]
fn with_all_data_written_first_several_senders_need_no_speed() {
    let settings = ScheduledRunSettings {
        written_through: WrittenThrough::DataEnd,
        senders: 4,
        ..ScheduledRunSettings::default()
    };
    let (seen, root, ran) = run_with("unpaced", settings, None);
    let summary = ran.unwrap();
    assert_eq!(seen.written.len(), 1);
    assert_eq!(
        (summary.requests, summary.answered, summary.failed),
        (4, 3, 1)
    );
    assert_eq!(summary.harness_kept_time, None);
    assert_eq!(summary.data_behind_requests, None);
    let records = lines(&root.join("out").join(&summary.requests_file));
    let indexes: Vec<_> = records
        .iter()
        .map(|r| r["index"].as_u64().unwrap())
        .collect();
    assert_eq!(indexes, vec![1, 2, 3, 4]);
    assert!(records
        .iter()
        .all(|r| r.get("sent_late_ms").is_none() && r.get("queued_ms").is_none()));
    let paced_without_speed = ScheduledRunSettings {
        senders: 4,
        ..ScheduledRunSettings::default()
    };
    assert!(run_with("send-time-unpaced", paced_without_speed, None)
        .2
        .is_err());
    let empty_batch = ScheduledRunSettings {
        write_batch_samples: 0,
        ..ScheduledRunSettings::default()
    };
    assert!(run_with("empty-batch", empty_batch, None).2.is_err());
}

#[test]
fn a_query_schedule_file_runs_like_the_queries_and_requests_files_it_was_derived_from() {
    let settings = ScheduledRunSettings::default();
    let (_, root, ran) = run_with("from-lines", settings.clone(), None);
    let from_lines = ran.unwrap();
    std::fs::write(
        root.join("schedule.yaml"),
        r#"
version: 1
name: w
span: {start_ms: 2000, duration_ms: 2701}
queries:
  - {id: q, kind: instant, texts: [{language: PromQl, text: m}], lookback_ms: 2000}
  - {id: l, kind: labels}
repetitive:
  - {query: q, class: rule, period_ms: 2700}
non_repetitive:
  - {query: q, class: rule, offset_ms: 600, query_data_age_ms: 100}
  - {query: l, class: adhoc, offset_ms: 2600, range_span_ms: 4600}
"#,
    )
    .unwrap();
    let workload = WorkloadSpec {
        schedule: Some(ScheduleFiles {
            queries: None,
            requests: None,
            query_schedule: Some("schedule.yaml".into()),
            filter: ScheduleFilter::default(),
        }),
        ..setup(&root)
    };
    let seen = Arc::new(Mutex::new(Seen::default()));
    let engine = Recorder {
        seen: Arc::clone(&seen),
        fail_writing_past_ms: None,
        slow_first: None,
    };
    let arm = ArmSpec {
        name: "text".into(),
        raw_data_retained: true,
        engine_options: serde_json::json!({}),
    };
    let protocol = Protocol {
        warmup_runs: 0,
        measured_runs: 1,
        ..Protocol::default()
    };
    let from_yaml = run_scheduled(
        &engine,
        &workload,
        &root,
        &aqpbm_core::harness::data::PreparedDataLocation::default(),
        &arm,
        &settings,
        &protocol,
        0,
        &mut NoIdleCheck,
        &root.join("yaml"),
        "w__text",
    )
    .unwrap();
    let without_timing = |path: PathBuf| {
        lines(&path)
            .into_iter()
            .map(|mut record| {
                record.as_object_mut().unwrap().remove("wall_ns");
                record
            })
            .collect::<Vec<_>>()
    };
    let expected = without_timing(root.join("out").join(&from_lines.requests_file));
    assert_eq!(expected.len(), 4);
    assert_eq!(
        without_timing(root.join("yaml").join(&from_yaml.requests_file)),
        expected
    );
}

#[test]
fn unpaced_senders_stop_sending_far_ahead_of_a_slow_request() {
    std::env::set_var(
        "ASAPBENCH_PREPARED_ROOT",
        std::env::temp_dir().join(format!("scheduled-run-prepared-{}", std::process::id())),
    );
    let root = scratch("slow-first");
    let workload = setup(&root);
    let count = 3000i64;
    let requests: String = (0..count)
        .map(|n| {
            format!(
                "{{\"send_ms\":{},\"query\":\"q\",\"class\":\"rule\",\"time_ms\":{}}}\n",
                2000 + n,
                2000 + n
            )
        })
        .collect();
    std::fs::write(root.join("requests.jsonl"), requests).unwrap();
    let slow = Arc::new(SlowFirstRequest {
        first_ms: 2000,
        ..SlowFirstRequest::default()
    });
    let engine = Recorder {
        seen: Arc::new(Mutex::new(Seen::default())),
        fail_writing_past_ms: None,
        slow_first: Some(Arc::clone(&slow)),
    };
    let arm = ArmSpec {
        name: "text".into(),
        raw_data_retained: true,
        engine_options: serde_json::json!({}),
    };
    let protocol = Protocol {
        warmup_runs: 0,
        measured_runs: 1,
        ..Protocol::default()
    };
    let senders = 4;
    let settings = ScheduledRunSettings {
        written_through: WrittenThrough::DataEnd,
        senders,
        ..ScheduledRunSettings::default()
    };
    let summary = run_scheduled(
        &engine,
        &workload,
        &root,
        &aqpbm_core::harness::data::PreparedDataLocation::default(),
        &arm,
        &settings,
        &protocol,
        0,
        &mut NoIdleCheck,
        &root.join("out"),
        "w__text",
    )
    .unwrap();
    assert_eq!(summary.answered, count as u64);
    let ahead = (slow.latest_started_meanwhile_ms.load(Ordering::SeqCst) - 2000) as usize;
    let limit =
        senders * aqpbm_core::settings::settings().unpaced_requests_ahead_per_sender + senders * 5;
    assert!(ahead > 0 && ahead <= limit, "{ahead} > {limit}");
    let indexes: Vec<u64> = lines(&root.join("out").join(&summary.requests_file))
        .iter()
        .map(|r| r["index"].as_u64().unwrap())
        .collect();
    assert_eq!(indexes, (1..=count as u64).collect::<Vec<_>>());
}

#[test]
fn a_workload_or_settings_a_scheduled_run_would_not_use_are_refused() {
    let refused = |change: fn(&mut WorkloadSpec), settings: ScheduledRunSettings| {
        let root = scratch("refused");
        let mut workload = setup(&root);
        change(&mut workload);
        run_scheduled(
            &Recorder {
                seen: Arc::default(),
                fail_writing_past_ms: None,
                slow_first: None,
            },
            &workload,
            &root,
            &aqpbm_core::harness::data::PreparedDataLocation::default(),
            &ArmSpec {
                name: "text".into(),
                raw_data_retained: true,
                engine_options: serde_json::json!({}),
            },
            &settings,
            &Protocol {
                warmup_runs: 0,
                measured_runs: 1,
                ..Protocol::default()
            },
            0,
            &mut NoIdleCheck,
            &root.join("out"),
            "w__text",
        )
        .unwrap_err()
        .to_string()
    };
    let error = refused(
        |workload| workload.data_files.clear(),
        ScheduledRunSettings::default(),
    );
    assert!(error.contains("no data to write"), "{error}");
    let error = refused(
        |_| {},
        ScheduledRunSettings {
            write_flush_interval_ms: 100,
            ..ScheduledRunSettings::default()
        },
    );
    assert!(error.contains("--senders 2 or more"), "{error}");
}
