use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use aqpbm_core::harness::data::Sample;
use aqpbm_core::harness::engine::{
    ArmSpec, EngineUnderTest, QueryLanguage, QueryText, SampleChunk, SeriesLabels, SeriesRegions,
    WorkloadQuery, WorkloadSpec,
};
use aqpbm_core::harness::protocol::Protocol;
use aqpbm_datagen::{DataDistribution, SeriesLabelSpec, TimeSeriesDescription, UniformParameter};
use clap::Args;
use prost::Message;
use serde_json::json;
use system_bench::engines_external::asapquery_backend_server::{
    self, AsapDbOptions, AsapqueryBackendEngine, AsapqueryBackendOptions, AsapqueryBackendServer,
};
use system_bench::engines_external::asapquery_precompute_engine_server::{
    AsapqueryPrecomputeEngine, AsapqueryPrecomputeEngineServer,
};
use system_bench::engines_external::asapquery_server::{
    self, AsapqueryEngine, AsapqueryOptions, AsapqueryServer,
};
use system_bench::engines_external::victoriametrics_cluster::ClusterDeployment;
use system_bench::engines_external::victoriametrics_server::{
    self, VictoriaMetricsAddress, VictoriaMetricsEngine, VictoriaMetricsOptions,
    VictoriaMetricsServer,
};
use system_bench::prometheus_api::remote_write::WriteRequest;

struct Request {
    method: String,
    target: String,
    body: Vec<u8>,
    at: std::time::Instant,
}

fn recording_server() -> (String, Arc<Mutex<Vec<Request>>>) {
    recording_storage_server(0)
}

fn recording_storage_server(
    stored_rows_per_metrics_read: u64,
) -> (String, Arc<Mutex<Vec<Request>>>) {
    let metrics_reads = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&seen);
    let busy_once = Arc::new(std::sync::atomic::AtomicBool::new(true));
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let mut length = 0;
            let mut header = String::new();
            while reader.read_line(&mut header).unwrap() > 0 && header.trim() != "" {
                if let Some(v) = header.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = v.trim().parse().unwrap();
                }
                header.clear();
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            let mut words = line.split_whitespace();
            let method = words.next().unwrap_or("").to_string();
            let target = words.next().unwrap_or("").to_string();
            let query = target
                .split_once("query=")
                .map(|(_, rest)| rest.split('&').next().unwrap_or("").to_string())
                .unwrap_or_default();
            let (status, answer) = if target == "/api/v1/write"
                && busy_once.swap(false, std::sync::atomic::Ordering::SeqCst)
            {
                (503, String::new())
            } else if target.starts_with("/api/v1/query") && query.contains("duplicate") {
                (
                    200,
                    "{\"status\":\"success\",\"data\":{\"resultType\":\"vector\",\"result\":[\
                     {\"metric\":{\"__name__\":\"m\",\"job\":\"a\"},\"value\":[60,\"1\"]},\
                     {\"metric\":{\"__name__\":\"n\",\"job\":\"a\"},\"value\":[60,\"2\"]}]}}"
                        .to_string(),
                )
            } else if target.starts_with("/api/v1/query") {
                (
                    200,
                    "{\"status\":\"success\",\"data\":{\"resultType\":\"vector\",\"result\":[\
                     {\"metric\":{\"__name__\":\"m\",\"job\":\"a\"},\"value\":[60,\"42\"]},\
                     {\"metric\":{\"job\":\"b\"},\"value\":[60,\"NaN\"]}]}}"
                        .to_string(),
                )
            } else if target.starts_with("/api/v1/status/asap") {
                (200, "{\"engine_running\":true}".to_string())
            } else if target.starts_with("/metrics") {
                let reads = metrics_reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                (
                    200,
                    format!(
                        "vm_app_version{{version=\"victoria-metrics-fake-v1.154.1\"}} 1\n\
                         vm_data_size_bytes{{type=\"storage/small\"}} 0\n\
                         vm_rows_added_to_storage_total {}\n\
                         asap_raw_data_bytes 100\n\
                         asap_view_bytes 40\n",
                        reads * stored_rows_per_metrics_read
                    ),
                )
            } else {
                (200, String::new())
            };
            log.lock().unwrap().push(Request {
                method,
                target,
                body,
                at: std::time::Instant::now(),
            });
            let _ = write!(
                stream,
                "HTTP/1.1 {status} OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
                answer.len()
            );
        }
    });
    (url, seen)
}

fn workload() -> WorkloadSpec {
    WorkloadSpec::periodic(
        "w".into(),
        [("q", "max_over_time(m[1m])"), ("selector", "m{job=\"a\"}")]
            .into_iter()
            .map(|(id, text)| WorkloadQuery {
                id: id.into(),
                texts: vec![QueryText {
                    language: QueryLanguage::PromQl,
                    text: text.into(),
                    dialect: None,
                }],
                window_ms: 60_000,
                evaluation_interval_ms: 60_000,
                truth: None,
                threshold: None,
                unit: None,
                accuracy_metric: None,
            })
            .collect(),
        vec![aqpbm_core::harness::data::DataRecord {
            metric: "m".into(),
            description: TimeSeriesDescription {
                labels: vec![SeriesLabelSpec {
                    name: "job".into(),
                    cardinality: 1,
                    skewness: 0.0,
                }],
                series_num: 1,
                start_ms: 0,
                sample_interval_ms: 20_000,
                duration_ms: 60_000,
                value_distribution: DataDistribution::Uniform(UniformParameter {
                    lower_bound: 0.0,
                    upper_bound: 1.0,
                    seed: 0,
                }),
                counter: false,
                seed: 1,
            },
        }],
    )
}

fn query_text_arm() -> ArmSpec {
    ArmSpec {
        name: "normal".into(),
        raw_data_retained: true,
        engine_options: json!({}),
    }
}

fn labels(metric: &str) -> Arc<SeriesLabels> {
    Arc::new(
        [("__name__", metric), ("job", "a")]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
    )
}

fn chunk() -> SampleChunk {
    let late = labels("m");
    let early = labels("n");
    let mut samples: Vec<Sample> = (0..10_001)
        .map(|i| Sample {
            labels: Arc::clone(&late),
            ts_ms: 30_000 + i,
            value: 1.0,
        })
        .collect();
    samples.extend((0..10_000).map(|i| Sample {
        labels: Arc::clone(&early),
        ts_ms: 1 + i,
        value: 1.0,
    }));
    SampleChunk {
        end_ms: 60_000,
        samples,
    }
}

fn written_time_ranges(requests: &[Request]) -> Vec<(i64, i64)> {
    requests
        .iter()
        .filter(|r| r.method == "POST" && r.target == "/api/v1/write")
        .map(|r| {
            let raw = snap::raw::Decoder::new().decompress_vec(&r.body).unwrap();
            let request = WriteRequest::decode(raw.as_slice()).unwrap();
            let times: Vec<i64> = request
                .timeseries
                .iter()
                .flat_map(|series| series.samples.iter().map(|s| s.timestamp))
                .collect();
            (*times.iter().min().unwrap(), *times.iter().max().unwrap())
        })
        .collect()
}

fn check_writes(requests: &[Request]) {
    let ranges = written_time_ranges(requests);
    assert_eq!(ranges.len(), 4, "a busy answer, then three batches");
    let accepted = &ranges[1..];
    assert!(
        accepted.windows(2).all(|pair| pair[0].1 <= pair[1].0),
        "{ranges:?}"
    );
    assert_eq!(written_samples(requests) - 10_000, 20_001);
}

fn written_samples(requests: &[Request]) -> usize {
    requests
        .iter()
        .filter(|r| r.method == "POST" && r.target == "/api/v1/write")
        .map(|r| {
            let raw = snap::raw::Decoder::new().decompress_vec(&r.body).unwrap();
            WriteRequest::decode(raw.as_slice())
                .unwrap()
                .timeseries
                .iter()
                .map(|series| series.samples.len())
                .sum::<usize>()
        })
        .sum()
}

fn check_answers(answers: &aqpbm_core::harness::engine::Answers) {
    let job = |job: &str| -> SeriesLabels {
        [("job".to_string(), job.to_string())].into_iter().collect()
    };
    let function = &answers.0["q"];
    assert_eq!(function.get(&job("a")), Some(&42.0));
    assert!(function.get(&job("b")).unwrap().is_nan());
    let mut named = job("a");
    named.insert("__name__".into(), "m".into());
    assert_eq!(answers.0["selector"].get(&named), Some(&42.0));
}

fn duplicate_workload() -> WorkloadSpec {
    let mut workload = workload();
    workload.queries.truncate(1);
    workload.queries[0].texts[0].text = "duplicate_over_time(m[1m])".into();
    workload
}

fn cgroup() -> aqpbm_core::harness::cgroup::CgroupSource {
    aqpbm_core::harness::cgroup::CgroupSource::Local(std::env::temp_dir())
}

#[test]
fn asapquery_backend_writes_closes_panes_and_asks_the_promql() {
    let (url, seen) = recording_server();
    let engine = AsapqueryBackendEngine::new(AsapqueryBackendServer {
        url,
        cgroup: Some(cgroup()),
        request_timeout: Duration::from_secs(5),
        speed: None,
        write_connections: 1,
    })
    .unwrap();
    let with_plan = ArmSpec {
        engine_options: json!({ "plan_file": "p.plan.json" }),
        ..query_text_arm()
    };
    assert!(engine.install(&workload(), &with_plan).is_err());
    let mut arm = engine.install(&workload(), &query_text_arm()).unwrap();
    arm.ingest(&chunk()).unwrap();
    arm.flush().unwrap();
    let (answers, report) = arm.evaluate(60_000).unwrap();
    check_answers(&answers);
    assert_eq!(
        report.query_wall_ns.keys().collect::<Vec<_>>(),
        answers.0.keys().collect::<Vec<_>>()
    );
    let footprint = arm.footprint().unwrap();
    assert_eq!(
        (footprint.view_bytes, footprint.raw_retained_bytes),
        (40, 100)
    );
    let requests = seen.lock().unwrap();
    check_writes(&requests);
    let last_write = requests
        .iter()
        .rposition(|r| r.target == "/api/v1/write")
        .unwrap();
    let watermark = requests
        .iter()
        .position(|r| r.target == "/api/v1/precompute/watermark?time_ms=60000")
        .unwrap();
    assert!(last_write < watermark);
    assert!(requests
        .iter()
        .any(|r| r.target.starts_with("/api/v1/query?") && r.target.contains("time=60.000")));
    drop(requests);
    drop(arm);
    assert!(engine.install(&workload(), &query_text_arm()).is_err());
}

#[test]
fn asapquery_writes_every_sample_to_its_engine_and_its_raw_store_and_asks_its_engine() {
    for speed in [None, Some(600.0)] {
        check_asapquery_writes(speed);
    }
}

fn check_asapquery_writes(speed: Option<f64>) {
    let (engine_url, engine_seen) = recording_server();
    let (store_url, store_seen) = recording_server();
    let engine = AsapqueryEngine::new(
        AsapqueryServer {
            query_url: engine_url.clone(),
            ingest_url: engine_url,
            raw_store_url: store_url,
            server_cgroup: None,
            query_engine_cgroup: Some(cgroup()),
            raw_store_cgroup: Some(cgroup()),
            request_timeout: Duration::from_secs(5),
            write_connections: 1,
            speed,
        },
        1,
    )
    .unwrap();
    let names: Vec<String> = engine
        .server_components()
        .into_iter()
        .map(|component| component.name)
        .collect();
    assert_eq!(names, ["query engine", "raw store"]);
    let with_plan = ArmSpec {
        engine_options: json!({ "plan_file": "p.plan.json" }),
        ..query_text_arm()
    };
    assert!(engine.install(&workload(), &with_plan).is_err());
    let mut arm = engine.install(&workload(), &query_text_arm()).unwrap();
    let started = std::time::Instant::now();
    arm.ingest(&chunk()).unwrap();
    if speed.is_some() {
        assert!(started.elapsed() >= Duration::from_millis(50));
    }
    arm.flush().unwrap();
    let (answers, _) = arm.evaluate(60_000).unwrap();
    check_answers(&answers);
    arm.footprint().unwrap();
    let engine_requests = engine_seen.lock().unwrap();
    let store_requests = store_seen.lock().unwrap();
    if speed.is_some() {
        for requests in [&engine_requests, &store_requests] {
            let writes = requests
                .iter()
                .filter(|r| r.target == "/api/v1/write")
                .count();
            assert_eq!(writes, 1 + 21, "a busy answer, then a batch per second");
        }
    } else {
        check_writes(&engine_requests);
        check_writes(&store_requests);
    }
    assert!(engine_requests
        .iter()
        .any(|r| r.target.starts_with("/api/v1/query?") && r.target.contains("time=60.000")));
    assert!(!store_requests
        .iter()
        .any(|r| r.target.starts_with("/api/v1/query")));
    assert!(store_requests
        .iter()
        .any(|r| r.target == "/internal/force_flush"));
}

#[test]
fn asapquery_needs_its_three_addresses_and_one_run_per_server_start() {
    let protocol = |runs| Protocol {
        warmup_runs: 0,
        measured_runs: runs,
        ..Protocol::default()
    };
    let (url, _) = recording_server();
    let missing = periodic_options::<AsapqueryOptions>(&["--asapquery-url", &url]);
    let refused = asapquery_server::periodic_queries(&missing, &protocol(1))
        .err()
        .unwrap();
    assert!(
        refused.to_string().contains("--asapquery-raw-store-url"),
        "{refused}"
    );
    let all = periodic_options::<AsapqueryOptions>(&[
        "--asapquery-url",
        &url,
        "--asapquery-ingest-url",
        &url,
        "--asapquery-raw-store-url",
        &url,
    ]);
    assert!(asapquery_server::periodic_queries(&all, &protocol(2)).is_err());
    let engine = asapquery_server::periodic_queries(&all, &protocol(1)).unwrap();
    drop(engine.install(&workload(), &query_text_arm()).unwrap());
    let error = engine
        .install(&workload(), &query_text_arm())
        .err()
        .unwrap();
    assert!(
        error.0.contains("--asapquery-restart-command"),
        "{}",
        error.0
    );
    let restarted = std::env::temp_dir().join(format!(
        "system-bench-asapquery-restarted-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&restarted);
    let restart_command = format!("touch '{}'", restarted.display());
    let with_restart = periodic_options::<AsapqueryOptions>(&[
        "--asapquery-url",
        &url,
        "--asapquery-ingest-url",
        &url,
        "--asapquery-raw-store-url",
        &url,
        "--asapquery-restart-command",
        &restart_command,
    ]);
    let engine = asapquery_server::periodic_queries(&with_restart, &protocol(2)).unwrap();
    drop(engine.install(&workload(), &query_text_arm()).unwrap());
    assert!(!restarted.exists());
    drop(engine.install(&workload(), &query_text_arm()).unwrap());
    assert!(restarted.exists());
    let _ = std::fs::remove_file(&restarted);
}

#[test]
fn asapquery_reads_both_component_cgroups_or_one_server_cgroup_over_ssh_too() {
    let (url, _) = recording_server();
    let reach = [
        "--asapquery-url",
        &url,
        "--asapquery-ingest-url",
        &url,
        "--asapquery-raw-store-url",
        &url,
    ];
    let with = |more: &[&str]| -> Vec<String> {
        reach
            .iter()
            .chain(more)
            .map(|word| word.to_string())
            .collect()
    };
    let one_component = with(&["--asapquery-query-engine-cgroup-directory", "/e"]);
    assert!(AsapqueryOptions::augment_args(clap::Command::new("run"))
        .try_get_matches_from(std::iter::once("run".to_string()).chain(one_component))
        .is_err());
    let words = with(&[
        "--asapquery-query-engine-cgroup-directory",
        "/e",
        "--asapquery-raw-store-cgroup-directory",
        "/s",
        "--server-ssh-host",
        "bench@10.0.0.2",
    ]);
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    let protocol = Protocol {
        warmup_runs: 0,
        measured_runs: 1,
        ..Protocol::default()
    };
    let engine = asapquery_server::periodic_queries(
        &periodic_options::<AsapqueryOptions>(&words),
        &protocol,
    )
    .unwrap();
    let components: Vec<(String, bool)> = engine
        .server_components()
        .into_iter()
        .map(|component| {
            let remote = matches!(
                component.cgroup,
                aqpbm_core::harness::cgroup::CgroupSource::Remote { ref host, .. }
                    if host == "bench@10.0.0.2"
            );
            (component.name, remote)
        })
        .collect();
    assert_eq!(
        components,
        [
            ("query engine".to_string(), true),
            ("raw store".to_string(), true)
        ]
    );
    let both = with(&[
        "--asapquery-query-engine-cgroup-directory",
        "/e",
        "--asapquery-raw-store-cgroup-directory",
        "/s",
        "--server-cgroup-directory",
        "/all",
    ]);
    let both: Vec<&str> = both.iter().map(String::as_str).collect();
    assert!(asapquery_server::periodic_queries(
        &periodic_options::<AsapqueryOptions>(&both),
        &protocol
    )
    .is_err());
}

fn periodic_options<O: Args>(arguments: &[&str]) -> clap::ArgMatches {
    O::augment_args(clap::Command::new("run"))
        .try_get_matches_from(std::iter::once("run").chain(arguments.iter().copied()))
        .unwrap()
}

#[test]
fn repeated_runs_install_one_after_another_and_a_plan_file_runs_once() {
    let (url, _) = recording_server();
    let group = std::env::temp_dir();
    let group = group.to_str().unwrap();
    let with_plan = ArmSpec {
        engine_options: json!({ "plan_file": "p.plan.json" }),
        ..query_text_arm()
    };

    let without_restart = periodic_options::<VictoriaMetricsOptions>(&[
        "--victoriametrics-url",
        &url,
        "--server-cgroup-directory",
        group,
    ]);
    let refused = victoriametrics_server::periodic_queries(&without_restart, &Protocol::default())
        .err()
        .unwrap();
    assert!(
        refused
            .to_string()
            .contains("--victoriametrics-restart-command"),
        "{refused}"
    );
    let one_run = Protocol {
        warmup_runs: 0,
        measured_runs: 1,
        ..Protocol::default()
    };
    let engine = victoriametrics_server::periodic_queries(&without_restart, &one_run).unwrap();
    drop(engine.install(&workload(), &query_text_arm()).unwrap());
    drop(engine.install(&workload(), &query_text_arm()).unwrap());
    let restarted = std::env::temp_dir().join(format!(
        "system-bench-victoriametrics-restarted-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&restarted);
    let restart_command = format!("touch '{}'", restarted.display());
    let with_restart = periodic_options::<VictoriaMetricsOptions>(&[
        "--victoriametrics-url",
        &url,
        "--server-cgroup-directory",
        group,
        "--victoriametrics-restart-command",
        &restart_command,
    ]);
    let engine =
        victoriametrics_server::periodic_queries(&with_restart, &Protocol::default()).unwrap();
    assert!(engine.holds_one_install_at_a_time());
    let refused = engine.install(&workload(), &with_plan).err().unwrap();
    assert!(
        refused.0.contains("--warmup-runs 0 --runs 1"),
        "{}",
        refused.0
    );
    drop(engine.install(&workload(), &query_text_arm()).unwrap());
    assert!(!restarted.exists());
    drop(engine.install(&workload(), &query_text_arm()).unwrap());
    assert!(restarted.exists());
    let _ = std::fs::remove_file(&restarted);

    let without_restart = periodic_options::<AsapqueryBackendOptions>(&[
        "--asapquery-backend-url",
        &url,
        "--server-cgroup-directory",
        group,
    ]);
    let refused =
        asapquery_backend_server::periodic_queries(&without_restart, &Protocol::default())
            .err()
            .unwrap();
    assert!(
        refused
            .to_string()
            .contains("--asapquery-backend-restart-command"),
        "{refused}"
    );
    let restarted = std::env::temp_dir().join(format!(
        "system-bench-asapquery-backend-restarted-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&restarted);
    let restart_command = format!("touch '{}'", restarted.display());
    let with_restart = periodic_options::<AsapqueryBackendOptions>(&[
        "--asapquery-backend-url",
        &url,
        "--server-cgroup-directory",
        group,
        "--asapquery-backend-restart-command",
        &restart_command,
    ]);
    let engine =
        asapquery_backend_server::periodic_queries(&with_restart, &Protocol::default()).unwrap();
    assert!(engine.holds_one_install_at_a_time());
    assert!(engine.cpu_by_thread_name().is_empty());
    drop(engine.install(&workload(), &query_text_arm()).unwrap());
    assert!(!restarted.exists());
    drop(engine.install(&workload(), &query_text_arm()).unwrap());
    assert!(restarted.exists());
    let _ = std::fs::remove_file(&restarted);

    let asapdb = periodic_options::<AsapDbOptions>(&[
        "--asapdb-url",
        &url,
        "--asapdb-version",
        "commit=c",
        "--asapdb-restart-command",
        &restart_command,
    ]);
    let engine =
        asapquery_backend_server::asapdb_periodic_queries(&asapdb, &Protocol::default()).unwrap();
    let described = engine.description();
    assert_eq!(
        (described.id.as_str(), described.version.as_str()),
        ("asapdb", "commit=c")
    );
    drop(engine.install(&workload(), &query_text_arm()).unwrap());
    assert!(!restarted.exists());
    drop(engine.install(&workload(), &query_text_arm()).unwrap());
    assert!(restarted.exists());
    let _ = std::fs::remove_file(&restarted);

    let one_run = Protocol {
        warmup_runs: 0,
        measured_runs: 1,
        ..Protocol::default()
    };
    let split = periodic_options::<AsapqueryBackendOptions>(&[
        "--asapquery-backend-url",
        &url,
        "--server-cgroup-directory",
        group,
        "--server-cpu-by-thread-name",
        "query=query-",
        "--server-cpu-by-thread-name",
        "precompute=precompute,ingest",
    ]);
    let engine = asapquery_backend_server::periodic_queries(&split, &one_run).unwrap();
    let groups: Vec<(String, Vec<String>)> = engine
        .cpu_by_thread_name()
        .into_iter()
        .map(|group| (group.name, group.prefixes))
        .collect();
    assert_eq!(
        groups,
        vec![
            ("query".to_string(), vec!["query-".to_string()]),
            (
                "precompute".to_string(),
                vec!["precompute".to_string(), "ingest".to_string()]
            ),
        ]
    );
    for (arguments, refusal) in [
        (
            vec![
                "--asapquery-backend-url",
                &url,
                "--cpu-and-memory",
                "not-measured",
                "--server-cpu-by-thread-name",
                "query=query-",
            ],
            "--server-cgroup-directory",
        ),
        (
            vec![
                "--asapquery-backend-url",
                &url,
                "--server-cgroup-directory",
                group,
                "--server-cpu-by-thread-name",
                "other=query-",
            ],
            "other",
        ),
    ] {
        let options = periodic_options::<AsapqueryBackendOptions>(&arguments);
        let refused = asapquery_backend_server::periodic_queries(&options, &one_run)
            .err()
            .unwrap()
            .to_string();
        assert!(refused.contains(refusal), "{refused}");
    }
}

#[test]
fn two_answers_for_one_series_are_refused() {
    let (url, _) = recording_server();
    let engine = VictoriaMetricsEngine::new(VictoriaMetricsServer {
        address: VictoriaMetricsAddress::SingleNode(url),
        cgroup: Some(cgroup()),
        stream_aggregation_config: None,
        request_timeout: Duration::from_secs(5),
        speed: None,
        write_connections: 1,
    })
    .unwrap();
    let mut arm = engine
        .install(&duplicate_workload(), &query_text_arm())
        .unwrap();
    let error = arm.evaluate(60_000).err().unwrap();
    assert!(error.0.contains("two answers"), "{}", error.0);
}

#[test]
fn a_query_is_asked_only_from_its_own_window_when_the_workload_says_so() {
    let (url, seen) = recording_server();
    let engine = VictoriaMetricsEngine::new(VictoriaMetricsServer {
        address: VictoriaMetricsAddress::SingleNode(url),
        cgroup: Some(cgroup()),
        stream_aggregation_config: None,
        request_timeout: Duration::from_secs(5),
        speed: None,
        write_connections: 1,
    })
    .unwrap();
    let mut spec = workload();
    spec.queries[0].window_ms = 120_000;
    spec.each_query_from_own_window = true;
    let mut arm = engine.install(&spec, &query_text_arm()).unwrap();
    let asked = |seen: &Arc<Mutex<Vec<Request>>>| {
        seen.lock()
            .unwrap()
            .iter()
            .filter(|r| r.target.starts_with("/api/v1/query?"))
            .count()
    };
    let (answers, report) = arm.evaluate(60_000).unwrap();
    assert_eq!(answers.0.keys().collect::<Vec<_>>(), ["selector"]);
    assert_eq!(
        report.query_wall_ns.keys().collect::<Vec<_>>(),
        ["selector"]
    );
    assert_eq!(asked(&seen), 1);
    let (answers, report) = arm.evaluate(120_000).unwrap();
    assert_eq!(answers.0.keys().collect::<Vec<_>>(), ["q", "selector"]);
    assert_eq!(
        report.query_wall_ns.keys().collect::<Vec<_>>(),
        ["q", "selector"]
    );
    assert!(report.query_wall_ns.values().all(|&ns| ns > 0));
    assert_eq!(asked(&seen), 3);
}

#[test]
fn victoriametrics_without_a_plan_writes_the_samples_and_asks_the_query_text() {
    let (url, seen) = recording_server();
    let engine = VictoriaMetricsEngine::new(VictoriaMetricsServer {
        address: VictoriaMetricsAddress::SingleNode(url),
        cgroup: Some(cgroup()),
        stream_aggregation_config: None,
        request_timeout: Duration::from_secs(5),
        speed: None,
        write_connections: 1,
    })
    .unwrap();
    let with_plan = ArmSpec {
        engine_options: json!({ "plan_file": "p.plan.json" }),
        ..query_text_arm()
    };
    let refused = engine.install(&workload(), &with_plan).err().unwrap();
    assert!(refused.0.contains("config"), "{}", refused.0);
    let mut arm = engine.install(&workload(), &query_text_arm()).unwrap();
    assert!(engine.install(&workload(), &query_text_arm()).is_err());
    arm.ingest(&chunk()).unwrap();
    arm.flush().unwrap();
    let (answers, _) = arm.evaluate(60_000).unwrap();
    check_answers(&answers);
    drop(arm);
    drop(engine.install(&workload(), &query_text_arm()).unwrap());
    let requests = seen.lock().unwrap();
    check_writes(&requests);
    assert!(requests.iter().any(|r| r.method == "POST"
        && r.target.starts_with("/api/v1/admin/tsdb/delete_series?")
        && r.target.contains("__name__")));
    let deletes = requests
        .iter()
        .filter(|r| r.target.starts_with("/api/v1/admin/tsdb/delete_series?"))
        .count();
    assert_eq!(deletes, 4);
    assert!(requests
        .iter()
        .any(|r| r.target.starts_with("/api/v1/query?") && r.target.contains("nocache=1")));
    assert!(requests.iter().any(|r| r.target == "/internal/force_flush"));
}

#[test]
fn a_victoriametrics_cluster_routes_writes_by_region_and_asks_the_select_of_its_scope() {
    let (storage_east, storage_east_seen) = recording_storage_server(10_000);
    let (storage_west, storage_west_seen) = recording_storage_server(10_000);
    let (insert_east, insert_east_seen) = recording_server();
    let (insert_west, insert_west_seen) = recording_server();
    let (select_east, select_east_seen) = recording_server();
    let (select_all, select_all_seen) = recording_server();
    let deployment: ClusterDeployment = serde_json::from_value(json!({
        "tenant": 3,
        "storage_nodes": [
            {"name": "storage-east", "url": storage_east, "routing_group": "east"},
            {"name": "storage-west", "url": storage_west, "routing_group": "west"}
        ],
        "insert_entry_points": [
            {"name": "insert-east", "url": insert_east, "routing_groups": ["east"]},
            {"name": "insert-west", "url": insert_west, "routing_groups": ["west"]}
        ],
        "select_entry_points": [
            {"name": "select-east", "url": select_east, "scopes": ["east"]},
            {"name": "select-all", "url": select_all}
        ]
    }))
    .unwrap();
    deployment.check().unwrap();
    let engine = VictoriaMetricsEngine::new(VictoriaMetricsServer {
        address: VictoriaMetricsAddress::Cluster {
            deployment,
            scope: Some("east".into()),
            ssh_program: "ssh".into(),
        },
        cgroup: None,
        stream_aggregation_config: None,
        request_timeout: Duration::from_secs(5),
        speed: None,
        write_connections: 1,
    })
    .unwrap();
    assert_eq!(engine.description().build_profile, "cluster");
    let mut arm = engine.install(&workload(), &query_text_arm()).unwrap();
    let mut regions = SeriesRegions::new();
    regions.insert((*labels("m")).clone(), "east".into());
    regions.insert((*labels("n")).clone(), "west".into());
    arm.route_series_by_region(&|| Ok(regions.clone())).unwrap();
    let report = arm.ingest(&chunk()).unwrap();
    arm.flush().unwrap();
    let request = aqpbm_core::harness::engine::Request::Instant {
        texts: Arc::from(vec![QueryText {
            language: QueryLanguage::PromQl,
            text: "up".into(),
            dialect: None,
        }]),
        time_ms: 60_000,
        step_ms: None,
    };
    let exchange = arm.execute(&request);
    assert!(exchange.transferred_bytes.is_some());
    drop(arm);
    let with_plan = ArmSpec {
        engine_options: json!({ "plan_file": "p.plan.json" }),
        ..query_text_arm()
    };
    let refused = engine.install(&workload(), &with_plan).err().unwrap();
    assert_eq!(
        refused.0,
        victoriametrics_server::CLUSTER_REFUSES_PLAN_FILES
    );
    let names_written = |seen: &Arc<Mutex<Vec<Request>>>| -> Vec<String> {
        let mut names: Vec<String> = seen
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.method == "POST" && r.target == "/insert/3/prometheus/api/v1/write")
            .flat_map(|r| {
                let raw = snap::raw::Decoder::new().decompress_vec(&r.body).unwrap();
                WriteRequest::decode(raw.as_slice()).unwrap().timeseries
            })
            .flat_map(|series| series.labels)
            .filter(|label| label.name == "__name__")
            .map(|label| label.value)
            .collect();
        names.sort();
        names.dedup();
        names
    };
    assert_eq!(names_written(&insert_east_seen), vec!["m"]);
    assert_eq!(names_written(&insert_west_seen), vec!["n"]);
    let written: u64 = [&insert_east_seen, &insert_west_seen]
        .iter()
        .flat_map(|seen| {
            seen.lock()
                .unwrap()
                .iter()
                .filter(|r| r.target.starts_with("/insert/"))
                .map(|r| r.body.len() as u64)
                .collect::<Vec<_>>()
        })
        .sum();
    assert_eq!(report.transferred_bytes.unwrap().sent_bytes, written);
    for seen in [&storage_east_seen, &storage_west_seen] {
        assert!(seen
            .lock()
            .unwrap()
            .iter()
            .any(|r| r.target == "/internal/force_flush"));
    }
    for seen in [&select_east_seen, &select_all_seen] {
        assert!(seen.lock().unwrap().iter().any(|r| r.method == "POST"
            && r.target
                .starts_with("/delete/3/prometheus/api/v1/admin/tsdb/delete_series?")));
    }
    assert!(select_east_seen
        .lock()
        .unwrap()
        .iter()
        .any(|r| r.target.starts_with("/select/3/prometheus/api/v1/query?")));
    assert!(!select_all_seen
        .lock()
        .unwrap()
        .iter()
        .any(|r| r.target.starts_with("/select/")));
}

#[test]
fn a_cluster_refuses_a_series_whose_region_no_insert_entry_point_receives() {
    let (url, _) = recording_server();
    let deployment: ClusterDeployment = serde_json::from_value(json!({
        "storage_nodes": [{"name": "storage", "url": url}],
        "insert_entry_points": [
            {"name": "insert-east", "url": url, "routing_groups": ["east"]},
            {"name": "insert-west", "url": url, "routing_groups": ["west"]}
        ],
        "select_entry_points": [{"name": "select", "url": url}]
    }))
    .unwrap();
    let engine = VictoriaMetricsEngine::new(VictoriaMetricsServer {
        address: VictoriaMetricsAddress::Cluster {
            deployment,
            scope: None,
            ssh_program: "ssh".into(),
        },
        cgroup: None,
        stream_aggregation_config: None,
        request_timeout: Duration::from_secs(5),
        speed: None,
        write_connections: 1,
    })
    .unwrap();
    let mut arm = engine.install(&workload(), &query_text_arm()).unwrap();
    let mut regions = SeriesRegions::new();
    regions.insert((*labels("m")).clone(), "north".into());
    let error = arm
        .route_series_by_region(&|| Ok(regions.clone()))
        .err()
        .unwrap();
    assert!(error.0.contains("north"), "{}", error.0);
    let error = arm.ingest(&chunk()).err().unwrap();
    assert!(error.0.contains("no region"), "{}", error.0);
}

fn two_region_cluster(
    insert_east: &str,
    insert_west: &str,
    other: &str,
    speed: Option<f64>,
) -> VictoriaMetricsEngine {
    let deployment: ClusterDeployment = serde_json::from_value(json!({
        "storage_nodes": [{"name": "storage", "url": other}],
        "insert_entry_points": [
            {"name": "insert-east", "url": insert_east, "routing_groups": ["east"]},
            {"name": "insert-west", "url": insert_west, "routing_groups": ["west"]}
        ],
        "select_entry_points": [{"name": "select", "url": other}]
    }))
    .unwrap();
    VictoriaMetricsEngine::new(VictoriaMetricsServer {
        address: VictoriaMetricsAddress::Cluster {
            deployment,
            scope: None,
            ssh_program: "ssh".into(),
        },
        cgroup: None,
        stream_aggregation_config: None,
        request_timeout: Duration::from_secs(5),
        speed,
        write_connections: 1,
    })
    .unwrap()
}

#[test]
fn a_replayed_cluster_write_reaches_each_insert_entry_point_in_time_order() {
    let (insert_east, insert_east_seen) = recording_server();
    let (insert_west, insert_west_seen) = recording_server();
    let (other, _) = recording_server();
    let engine = two_region_cluster(&insert_east, &insert_west, &other, Some(4.0));
    let mut arm = engine.install(&workload(), &query_text_arm()).unwrap();
    let mut regions = SeriesRegions::new();
    regions.insert((*labels("m")).clone(), "east".into());
    regions.insert((*labels("n")).clone(), "west".into());
    arm.route_series_by_region(&|| Ok(regions.clone())).unwrap();
    let (east, west) = (labels("m"), labels("n"));
    let samples: Vec<Sample> = (0..40)
        .flat_map(|i| {
            [&east, &west].map(|labels| Sample {
                labels: Arc::clone(labels),
                ts_ms: i * 100,
                value: 1.0,
            })
        })
        .collect();
    arm.ingest(&SampleChunk {
        end_ms: 4000,
        samples,
    })
    .unwrap();
    let write_times = |seen: &Arc<Mutex<Vec<Request>>>| -> Vec<std::time::Instant> {
        seen.lock()
            .unwrap()
            .iter()
            .filter(|r| r.method == "POST" && r.target.ends_with("/api/v1/write"))
            .map(|r| r.at)
            .collect()
    };
    let (east_writes, west_writes) = (
        write_times(&insert_east_seen),
        write_times(&insert_west_seen),
    );
    assert!(east_writes.len() > 1 && west_writes.len() > 1);
    assert!(
        west_writes[0] < *east_writes.last().unwrap(),
        "every write to insert-west came after the last write to insert-east"
    );
}

#[test]
fn a_single_insert_entry_point_that_lists_routing_groups_refuses_other_regions() {
    let (url, _) = recording_server();
    let deployment: ClusterDeployment = serde_json::from_value(json!({
        "storage_nodes": [{"name": "storage", "url": url}],
        "insert_entry_points": [
            {"name": "insert-east", "url": url, "routing_groups": ["east"]}
        ],
        "select_entry_points": [{"name": "select", "url": url}]
    }))
    .unwrap();
    let engine = VictoriaMetricsEngine::new(VictoriaMetricsServer {
        address: VictoriaMetricsAddress::Cluster {
            deployment,
            scope: None,
            ssh_program: "ssh".into(),
        },
        cgroup: None,
        stream_aggregation_config: None,
        request_timeout: Duration::from_secs(5),
        speed: None,
        write_connections: 1,
    })
    .unwrap();
    let mut arm = engine.install(&workload(), &query_text_arm()).unwrap();
    let mut regions = SeriesRegions::new();
    regions.insert((*labels("m")).clone(), "west".into());
    let error = arm
        .route_series_by_region(&|| Ok(regions.clone()))
        .err()
        .unwrap();
    assert!(error.0.contains("west"), "{}", error.0);
    let error = arm.ingest(&chunk()).err().unwrap();
    assert!(error.0.contains("no region"), "{}", error.0);
}

fn metrics_server(metrics: impl Fn() -> String + Send + 'static) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let mut length = 0;
            let mut header = String::new();
            while reader.read_line(&mut header).unwrap() > 0 && header.trim() != "" {
                if let Some(v) = header.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = v.trim().parse().unwrap();
                }
                header.clear();
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            let target = line.split_whitespace().nth(1).unwrap_or("");
            let answer = if target.starts_with("/metrics") {
                format!(
                    "vm_app_version{{version=\"victoria-metrics-fake-v1.154.1\"}} 1\n{}",
                    metrics()
                )
            } else {
                String::new()
            };
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
                answer.len()
            );
        }
    });
    url
}

fn slow_write_server(delay: Duration) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let mut length = 0;
                let mut header = String::new();
                while reader.read_line(&mut header).unwrap() > 0 && header.trim() != "" {
                    if let Some(v) = header.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = v.trim().parse().unwrap();
                    }
                    header.clear();
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                if line.contains("/api/v1/write") {
                    std::thread::sleep(delay);
                }
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
            });
        }
    });
    url
}

#[test]
fn a_cluster_write_reaches_every_insert_entry_point_at_once() {
    let delay = Duration::from_millis(500);
    let (insert_east, insert_west) = (slow_write_server(delay), slow_write_server(delay));
    let (other, _) = recording_server();
    let engine = two_region_cluster(&insert_east, &insert_west, &other, None);
    let mut arm = engine.install(&workload(), &query_text_arm()).unwrap();
    let mut regions = SeriesRegions::new();
    regions.insert((*labels("m")).clone(), "east".into());
    regions.insert((*labels("n")).clone(), "west".into());
    arm.route_series_by_region(&|| Ok(regions.clone())).unwrap();
    let samples: Vec<Sample> = [labels("m"), labels("n")]
        .iter()
        .map(|labels| Sample {
            labels: Arc::clone(labels),
            ts_ms: 1000,
            value: 1.0,
        })
        .collect();
    let started = std::time::Instant::now();
    arm.ingest(&SampleChunk {
        end_ms: 2000,
        samples,
    })
    .unwrap();
    assert!(
        started.elapsed() < Duration::from_millis(900),
        "{:?}",
        started.elapsed()
    );
}

fn cluster_whose_storage_never_counts_rows(
    insert_holds_rows_until: Arc<Mutex<std::time::Instant>>,
) -> VictoriaMetricsEngine {
    let storage = metrics_server(|| "vm_rows_added_to_storage_total 0\n".to_string());
    let insert = metrics_server(move || {
        let held = u64::from(std::time::Instant::now() < *insert_holds_rows_until.lock().unwrap());
        format!(
            "vm_rpc_rows_pending{{name=\"vminsert\",addr=\"storage\",rpc_call=\"metric_rows\"}} {held}\n"
        )
    });
    let (select, _) = recording_server();
    let deployment: ClusterDeployment = serde_json::from_value(json!({
        "storage_nodes": [{"name": "storage", "url": storage}],
        "insert_entry_points": [{"name": "insert", "url": insert}],
        "select_entry_points": [{"name": "select", "url": select}]
    }))
    .unwrap();
    VictoriaMetricsEngine::new(VictoriaMetricsServer {
        address: VictoriaMetricsAddress::Cluster {
            deployment,
            scope: None,
            ssh_program: "ssh".into(),
        },
        cgroup: None,
        stream_aggregation_config: None,
        request_timeout: Duration::from_secs(5),
        speed: None,
        write_connections: 1,
    })
    .unwrap()
}

#[test]
fn a_cluster_flush_waits_a_settled_second_after_the_inserts_stop_holding_rows() {
    let holds_until = Arc::new(Mutex::new(std::time::Instant::now()));
    let engine = cluster_whose_storage_never_counts_rows(Arc::clone(&holds_until));
    let mut arm = engine.install(&workload(), &query_text_arm()).unwrap();
    arm.ingest(&chunk()).unwrap();
    let started = std::time::Instant::now();
    *holds_until.lock().unwrap() = started + Duration::from_millis(1500);
    arm.flush().unwrap();
    assert!(
        started.elapsed() >= Duration::from_millis(2500),
        "{:?}",
        started.elapsed()
    );
}

#[test]
fn rows_the_storage_nodes_never_count_delay_only_the_flush_after_their_write() {
    let engine =
        cluster_whose_storage_never_counts_rows(Arc::new(Mutex::new(std::time::Instant::now())));
    let mut arm = engine.install(&workload(), &query_text_arm()).unwrap();
    arm.ingest(&chunk()).unwrap();
    let started = std::time::Instant::now();
    arm.flush().unwrap();
    assert!(started.elapsed() >= Duration::from_secs(1));
    let started = std::time::Instant::now();
    arm.flush().unwrap();
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "{:?}",
        started.elapsed()
    );
}

fn streaming_config(test: &str, metric: &str) -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!(
        "system-bench-precompute-engine-{}-{test}.yaml",
        std::process::id()
    ));
    std::fs::write(
        &path,
        format!(
            "aggregations:\n- aggregationId: 1\n  aggregationType: DatasketchesKLL\n  \
             metric: {metric}\n  windowType: tumbling\nmetrics:\n  {metric}: [job]\n"
        ),
    )
    .unwrap();
    path
}

fn precompute_engine_server(
    url: &str,
    streaming_config: std::path::PathBuf,
) -> AsapqueryPrecomputeEngineServer {
    AsapqueryPrecomputeEngineServer {
        url: url.into(),
        pids: vec![std::process::id()],
        streaming_config,
        version: "test".into(),
        request_timeout: Duration::from_secs(10),
    }
}

fn precompute_engine(url: &str, test: &str) -> AsapqueryPrecomputeEngine {
    let config = streaming_config(test, "m");
    let engine = AsapqueryPrecomputeEngine::new(precompute_engine_server(url, config.clone()));
    let _ = std::fs::remove_file(config);
    engine.unwrap()
}

fn workload_without_queries() -> WorkloadSpec {
    WorkloadSpec {
        queries: Vec::new(),
        ..workload()
    }
}

#[test]
fn asapquery_precompute_engine_writes_through_each_sample_writer() {
    let (url, seen) = recording_server();
    let engine = precompute_engine(&url, "writes");
    assert_eq!(
        engine.cpu_accounting(),
        aqpbm_core::harness::engine::CpuAccounting::Processes(vec![std::process::id()])
    );
    let mut arm = engine
        .install(&workload_without_queries(), &query_text_arm())
        .unwrap();
    let mut writers = arm.sample_writers(2).unwrap();
    assert_eq!(writers.len(), 2);
    let samples = chunk().samples;
    let busy = writers[0].write(&samples[..1]).unwrap_err();
    assert!(busy.0.contains("busy"), "{busy}");
    seen.lock().unwrap().clear();
    writers[0].write(&samples[..100]).unwrap();
    writers[1].write(&samples[100..300]).unwrap();
    let requests = seen.lock().unwrap();
    let writes: Vec<&Request> = requests
        .iter()
        .filter(|r| r.method == "POST" && r.target == "/api/v1/write")
        .collect();
    assert_eq!(writes.len(), 2);
    assert_eq!(written_samples(&requests), 300);
    assert_eq!(engine.description().version, "test");
}

#[test]
fn asapquery_precompute_engine_answers_no_queries() {
    let (url, _) = recording_server();
    let engine = precompute_engine(&url, "no-queries");
    let error = engine
        .install(&workload(), &query_text_arm())
        .err()
        .unwrap();
    assert!(error.0.contains("answers no queries"), "{error}");
    let mut arm = engine
        .install(&workload_without_queries(), &query_text_arm())
        .unwrap();
    assert!(arm.evaluate(60_000).is_err());
    let plan_arm = ArmSpec {
        engine_options: json!({"plan_file": "plan.json"}),
        ..query_text_arm()
    };
    assert!(engine
        .install(&workload_without_queries(), &plan_arm)
        .is_err());
}

#[test]
fn asapquery_precompute_engine_needs_a_pid_and_a_listening_server() {
    let (url, _) = recording_server();
    let config = streaming_config("checks", "m");
    let no_pid = AsapqueryPrecomputeEngine::new(AsapqueryPrecomputeEngineServer {
        pids: Vec::new(),
        ..precompute_engine_server(&url, config.clone())
    });
    assert!(no_pid.is_err());
    let unused = TcpListener::bind("127.0.0.1:0").unwrap();
    let closed = format!("http://{}", unused.local_addr().unwrap());
    drop(unused);
    let refused = AsapqueryPrecomputeEngine::new(precompute_engine_server(&closed, config.clone()));
    assert!(refused.is_err());
    let _ = std::fs::remove_file(config);
    let missing = AsapqueryPrecomputeEngine::new(precompute_engine_server(
        &url,
        std::env::temp_dir().join("system-bench-no-such-streaming-config.yaml"),
    ));
    assert!(missing.is_err());
}

#[test]
fn asapquery_precompute_engine_refuses_a_metric_its_streaming_config_does_not_aggregate() {
    let (url, _) = recording_server();
    let config = streaming_config("other-metric", "other_metric");
    let engine =
        AsapqueryPrecomputeEngine::new(precompute_engine_server(&url, config.clone())).unwrap();
    let _ = std::fs::remove_file(config);
    let error = engine
        .install(&workload_without_queries(), &query_text_arm())
        .err()
        .unwrap();
    assert!(error.0.contains("no aggregation"), "{error}");
}

#[test]
fn a_server_without_a_cgroup_is_run_with_cpu_and_memory_not_measured() {
    use aqpbm_core::harness::engine::CpuAccounting;
    let (url, _) = recording_server();
    let victoriametrics = VictoriaMetricsEngine::new(VictoriaMetricsServer {
        address: VictoriaMetricsAddress::SingleNode(url.clone()),
        cgroup: None,
        stream_aggregation_config: Some(std::env::temp_dir().join("stream-aggregation.yaml")),
        request_timeout: Duration::from_secs(5),
        speed: None,
        write_connections: 1,
    })
    .unwrap();
    assert_eq!(victoriametrics.cpu_accounting(), CpuAccounting::NotMeasured);
    let with_plan = ArmSpec {
        engine_options: json!({ "plan_file": "p.plan.json" }),
        ..query_text_arm()
    };
    let error = victoriametrics
        .install(&workload(), &with_plan)
        .err()
        .unwrap();
    assert!(error.0.contains("--server-cgroup-directory"), "{error}");
    let mut arm = victoriametrics
        .install(&workload(), &query_text_arm())
        .unwrap();
    arm.ingest(&chunk()).unwrap();
    drop(arm);
    let backend = AsapqueryBackendEngine::new(AsapqueryBackendServer {
        url,
        cgroup: None,
        request_timeout: Duration::from_secs(5),
        speed: None,
        write_connections: 1,
    })
    .unwrap();
    assert_eq!(backend.cpu_accounting(), CpuAccounting::NotMeasured);
}

type Acknowledged = Arc<Mutex<std::collections::BTreeMap<i64, Vec<(usize, std::time::Instant)>>>>;

fn answer_with_delayed_visibility(
    stream: std::net::TcpStream,
    acknowledged: &Acknowledged,
    visible_after: Duration,
) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut stream = stream;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        let mut length = 0;
        let mut header = String::new();
        while reader.read_line(&mut header).unwrap_or(0) > 0 && header.trim() != "" {
            if let Some(v) = header.to_ascii_lowercase().strip_prefix("content-length:") {
                length = v.trim().parse().unwrap();
            }
            header.clear();
        }
        let mut body = vec![0; length];
        if reader.read_exact(&mut body).is_err() {
            return;
        }
        let target = line.split_whitespace().nth(1).unwrap_or("").to_string();
        let (status, answer) = if target.starts_with("/api/v1/write") {
            let raw = snap::raw::Decoder::new().decompress_vec(&body).unwrap();
            let request = WriteRequest::decode(raw.as_slice()).unwrap();
            let mut counts = std::collections::BTreeMap::<i64, usize>::new();
            for series in &request.timeseries {
                for sample in &series.samples {
                    *counts.entry(sample.timestamp).or_default() += 1;
                }
            }
            let at = std::time::Instant::now();
            let mut acknowledged = acknowledged.lock().unwrap();
            for (ts_ms, count) in counts {
                acknowledged.entry(ts_ms).or_default().push((count, at));
            }
            ("204 No Content", String::new())
        } else if target.starts_with("/api/v1/query?") {
            let time = target
                .split_once("time=")
                .map(|(_, rest)| rest.split('&').next().unwrap_or(""))
                .unwrap_or("");
            let time_ms: i64 = time.replace('.', "").parse().unwrap();
            let visible: usize = acknowledged
                .lock()
                .unwrap()
                .get(&time_ms)
                .into_iter()
                .flatten()
                .filter(|(_, at)| at.elapsed() >= visible_after)
                .map(|(count, _)| count)
                .sum();
            (
                "200 OK",
                format!(
                    "{{\"status\":\"success\",\"data\":{{\"resultType\":\"vector\",\"result\":[\
                     {{\"metric\":{{}},\"value\":[{time},\"{visible}\"]}}]}}}}"
                ),
            )
        } else if target.starts_with("/metrics") {
            (
                "200 OK",
                "vm_app_version{version=\"victoria-metrics-stub\"} 1\n\
                 vm_data_size_bytes{type=\"storage/small\"} 0\n\
                 vm_rows_added_to_storage_total 0\n"
                    .to_string(),
            )
        } else {
            ("200 OK", String::new())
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

fn delayed_visibility_server(visible_after: Duration) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let acknowledged: Acknowledged = Arc::default();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let acknowledged = Arc::clone(&acknowledged);
            std::thread::spawn(move || {
                answer_with_delayed_visibility(stream.unwrap(), &acknowledged, visible_after)
            });
        }
    });
    url
}

#[test]
fn victoriametrics_write_throughput_measures_how_long_written_samples_take_to_be_counted() {
    use aqpbm_core::harness::protocol::{MeasurementClocks, OsCpuClock};
    use aqpbm_core::harness::write_throughput::{run_write_throughput, VisibilityProbe, WriteLoad};
    let url = delayed_visibility_server(Duration::from_millis(300));
    let engine = VictoriaMetricsEngine::new(VictoriaMetricsServer {
        address: VictoriaMetricsAddress::SingleNode(url),
        cgroup: None,
        stream_aggregation_config: None,
        request_timeout: Duration::from_secs(5),
        speed: None,
        write_connections: 1,
    })
    .unwrap();
    let mut workload = workload_without_queries();
    workload.data[0].description.series_num = 8;
    workload.data[0].description.labels[0].cardinality = 8;
    workload.data[0].description.sample_interval_ms = 1_000;
    workload.data[0].description.duration_ms = 1_000_000_000;
    let load = WriteLoad {
        writers: 2,
        samples_per_request: 4,
        target_samples_per_second: Some(800.0),
        max_event_time_lead_ms: 2_000,
        warmup_ms: 0,
        measure_ms: 2_000,
        stop_grace_ms: 5_000,
        visibility_probe: Some(VisibilityProbe {
            interval_ms: 25,
            timeout_ms: 5_000,
        }),
    };
    let clocks = MeasurementClocks::with_calling_thread(&OsCpuClock);
    let result =
        run_write_throughput(&engine, &workload, &query_text_arm(), &load, &clocks, None).unwrap();
    let visibility = result.visibility.unwrap();
    assert_eq!(
        visibility.query,
        "count(count_over_time({__name__=~\"m\"}[500ms]))"
    );
    assert!(visibility.visible >= 3, "{visibility:?}");
    assert_eq!(visibility.not_visible_within_timeout, 0, "{visibility:?}");
    assert_eq!(visibility.failed_requests, 0, "{visibility:?}");
    let median = visibility.delay_ms_median.unwrap();
    assert!((200.0..800.0).contains(&median), "{visibility:?}");
    assert!(visibility.delay_ms_max.unwrap() < 1_500.0, "{visibility:?}");
}
