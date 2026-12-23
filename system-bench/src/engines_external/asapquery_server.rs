//! ASAPQuery as deployed: its query engine answers PromQL from the sketches its
//! precompute engine builds and forwards every query it cannot answer to a
//! Prometheus-compatible raw store. Every sample therefore goes to both: to
//! the query engine's ingest endpoint and to the raw store.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use aqpbm_core::harness::cgroup::CgroupSource;
use aqpbm_core::harness::data::SampleChunk;
use aqpbm_core::harness::engine::{
    Answers, ArmSpec, CpuAccounting, EngineDescription, EngineError, EngineUnderTest, Footprint,
    InstalledArm, PlanSummary, QueryLanguage, Request, RequestExchange, RequestSender, StepReport,
    TransferredBytes, WorkloadSpec,
};
use aqpbm_core::harness::protocol::Protocol;
use aqpbm_core::harness::server_machines::ServerComponent;
use aqpbm_core::settings::settings;

use super::restart_command::restart_and_wait;
use super::server_cgroup::ServerCgroupOptions;
use super::victoriametrics_server::{ServerMetrics, VictoriaMetricsConnection};
use crate::prometheus_api::query_text_arm::{
    ask_every_query, check_speed, connection_writers, queries_to_ask, replay_batches,
    request_senders, samples_in_time_order, write_samples, ConnectionWriters, QueryToAsk, Replay,
};

#[derive(Debug, Clone, PartialEq)]
pub struct AsapqueryServer {
    /// The query engine's PromQL HTTP interface.
    pub query_url: String,
    /// The query engine's ingest endpoint (Prometheus Remote Write).
    pub ingest_url: String,
    /// The VictoriaMetrics server the query engine forwards to.
    pub raw_store_url: String,
    pub server_cgroup: Option<CgroupSource>,
    pub query_engine_cgroup: Option<CgroupSource>,
    pub raw_store_cgroup: Option<CgroupSource>,
    pub request_timeout: Duration,
    pub write_connections: usize,
    pub speed: Option<f64>,
}

pub struct AsapqueryEngine {
    server: AsapqueryServer,
    agent: ureq::Agent,
    raw_store: VictoriaMetricsConnection,
    pub version: String,
    restart_command: Option<String>,
    installed_once: AtomicBool,
}

impl AsapqueryEngine {
    fn answers(&self) -> bool {
        self.raw_store.force_flush().is_ok()
            && matches!(
                self.agent.get(&self.server.query_url).call(),
                Ok(_) | Err(ureq::Error::Status(..))
            )
    }

    pub fn new(
        server: AsapqueryServer,
        request_senders: usize,
    ) -> Result<AsapqueryEngine, EngineError> {
        // Writes go to two endpoints, each over `write_connections`.
        let idle_connections = 2 * server.write_connections + request_senders;
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(settings().connect_timeout_seconds))
            .max_idle_connections(idle_connections)
            .max_idle_connections_per_host(idle_connections)
            .timeout(server.request_timeout)
            .build();
        let raw_store =
            VictoriaMetricsConnection::new(&server.raw_store_url, server.request_timeout, 1);
        raw_store.force_flush().map_err(|error| {
            EngineError(format!(
                "ASAPQuery's raw store at {}: {error}",
                server.raw_store_url
            ))
        })?;
        Ok(AsapqueryEngine {
            server,
            agent,
            raw_store,
            version: "unreported".into(),
            restart_command: None,
            installed_once: AtomicBool::new(false),
        })
    }
}

impl EngineUnderTest for AsapqueryEngine {
    fn description(&self) -> EngineDescription {
        EngineDescription {
            id: "asapquery".into(),
            version: self.version.clone(),
            version_dirty: false,
            build_profile: "server".into(),
        }
    }

    fn cpu_accounting(&self) -> CpuAccounting {
        match &self.server.server_cgroup {
            Some(source) => CpuAccounting::Cgroup(source.clone()),
            None => CpuAccounting::NotMeasured,
        }
    }

    fn server_components(&self) -> Vec<ServerComponent> {
        let (Some(engine), Some(store)) = (
            &self.server.query_engine_cgroup,
            &self.server.raw_store_cgroup,
        ) else {
            return Vec::new();
        };
        [("query engine", engine), ("raw store", store)]
            .into_iter()
            .map(|(name, cgroup)| ServerComponent {
                name: name.into(),
                machine: "server".into(),
                cgroup: cgroup.clone(),
            })
            .collect()
    }

    fn holds_one_install_at_a_time(&self) -> bool {
        true
    }

    fn install(
        &self,
        workload: &WorkloadSpec,
        arm: &ArmSpec,
    ) -> Result<Box<dyn InstalledArm>, EngineError> {
        if arm.engine_options.get("plan_file").is_some() {
            return Err(EngineError(
                "ASAPQuery runs the configuration its planner wrote before the server started; \
                 this adapter installs no plan file, so give it a variant with plans: false"
                    .into(),
            ));
        }
        let queries = queries_to_ask(workload, &[QueryLanguage::PromQl])?;
        if self.installed_once.swap(true, Ordering::SeqCst) {
            let Some(command) = self.restart_command.as_deref() else {
                return Err(EngineError(
                    "ASAPQuery keeps every sample written to it: restart it before the next arm, \
                     and run this system with --warmup-runs 0 --runs 1, or give \
                     --asapquery-restart-command"
                        .into(),
                ));
            };
            restart_and_wait(
                "ASAPQuery",
                Some(command),
                Duration::from_secs(settings().restart_ready_timeout_seconds),
                || self.answers(),
            )?;
        }
        Ok(Box::new(AsapqueryArm {
            agent: self.agent.clone(),
            query_url: self.server.query_url.trim_end_matches('/').to_string(),
            ingest_url: self.server.ingest_url.trim_end_matches('/').to_string(),
            raw_store: self.raw_store.clone(),
            queries,
            ingest_writers: connection_writers(self.server.write_connections),
            raw_store_writers: connection_writers(self.server.write_connections),
            replay: self
                .server
                .speed
                .filter(|_| workload.schedule.is_none())
                .map(|speed| Replay::new(speed, workload.data_start_ms().unwrap_or(0))),
        }))
    }
}

struct AsapqueryArm {
    agent: ureq::Agent,
    query_url: String,
    ingest_url: String,
    raw_store: VictoriaMetricsConnection,
    queries: Vec<QueryToAsk>,
    ingest_writers: ConnectionWriters,
    raw_store_writers: ConnectionWriters,
    replay: Option<Replay>,
}

impl AsapqueryArm {
    fn wait_until(&mut self, data_ms: i64) {
        if let Some(replay) = &mut self.replay {
            replay.wait_until(data_ms);
        }
    }

    fn write_to_both(
        &mut self,
        samples: &[aqpbm_core::harness::data::Sample],
    ) -> Result<TransferredBytes, EngineError> {
        let samples: Vec<&aqpbm_core::harness::data::Sample> = samples.iter().collect();
        let (agent, samples) = (&self.agent, &samples);
        let (ingest, raw_store) = std::thread::scope(|scope| {
            let ingest = scope.spawn(|| {
                write_samples(agent, &self.ingest_url, &mut self.ingest_writers, samples)
            });
            let raw_store = write_samples(
                agent,
                &self.raw_store.url,
                &mut self.raw_store_writers,
                samples,
            );
            (ingest.join().expect("ingest writer"), raw_store)
        });
        let mut transferred = ingest?;
        transferred.add(raw_store?);
        Ok(transferred)
    }
}

impl InstalledArm for AsapqueryArm {
    fn plan_summary(&self) -> PlanSummary {
        PlanSummary::default()
    }

    /// Writes the chunk to the query engine and to the raw store at once; the
    /// step ends when both accepted it.
    fn ingest(&mut self, chunk: &SampleChunk) -> Result<StepReport, EngineError> {
        let ordered = samples_in_time_order(&chunk.samples);
        let transferred = if self.replay.is_some() {
            let mut transferred = TransferredBytes::default();
            for batch in replay_batches(&ordered) {
                self.wait_until(batch[batch.len() - 1].ts_ms);
                transferred.add(self.write_to_both(batch)?);
            }
            self.wait_until(chunk.end_ms);
            transferred
        } else {
            self.write_to_both(&ordered)?
        };
        Ok(StepReport {
            transferred_bytes: Some(transferred),
            ..StepReport::default()
        })
    }

    /// Makes the raw store's samples searchable. The query engine has no such
    /// call: its precompute engine closes windows as samples arrive.
    fn flush(&mut self) -> Result<(), EngineError> {
        self.raw_store.force_flush().map(|_| ())
    }

    fn evaluate(&mut self, at_ms: i64) -> Result<(Answers, StepReport), EngineError> {
        ask_every_query(&self.agent, &self.query_url, &self.queries, at_ms, &[])
    }

    fn execute(&mut self, request: &Request) -> RequestExchange {
        crate::prometheus_api::request::send(
            &self.agent,
            &self.query_url,
            request,
            &[QueryLanguage::PromQl],
            &[],
        )
    }

    fn request_sender(&self) -> Option<RequestSender> {
        Some(crate::prometheus_api::request::sender(
            self.agent.clone(),
            self.query_url.clone(),
            vec![QueryLanguage::PromQl],
            Vec::new(),
        ))
    }

    /// The raw store's data size; the query engine keeps its sketches in
    /// memory and reports no size, so its share shows only in memory.
    fn footprint(&self) -> Result<Footprint, EngineError> {
        self.raw_store.force_flush()?;
        let url = format!("{}/metrics", self.raw_store.url);
        let text = VictoriaMetricsConnection::text(self.agent.get(&url).call(), &url)?;
        Ok(Footprint {
            view_bytes: 0,
            raw_retained_bytes: ServerMetrics::parse(&text, "").data_size_bytes,
            peak_bytes: None,
        })
    }
}

#[derive(clap::Args, Debug, Clone)]
pub struct AsapqueryOptions {
    #[arg(
        long,
        default_value = "unreported",
        help = "The server's version, recorded in the result as given, for example a git commit; a system file with started_by: benchmark gives it from its deployment record"
    )]
    pub asapquery_version: String,
    /// ASAPQuery's query engine PromQL HTTP interface, e.g.
    /// `http://127.0.0.1:8088` (system `asapquery`).
    #[arg(long)]
    pub asapquery_url: Option<String>,
    /// The query engine's Prometheus Remote Write ingest endpoint, e.g.
    /// `http://127.0.0.1:9091` (system `asapquery`).
    #[arg(long)]
    pub asapquery_ingest_url: Option<String>,
    /// The VictoriaMetrics server the query engine forwards unanswered queries
    /// to; every sample is written to it too (system `asapquery`).
    #[arg(long)]
    pub asapquery_raw_store_url: Option<String>,
    /// The query engine's control group (cgroup v2) directory. With
    /// `--asapquery-raw-store-cgroup-directory`, CPU and memory are reported
    /// per component and summed; read over SSH with `--server-ssh-host`
    /// (system `asapquery`).
    #[arg(long, requires = "asapquery_raw_store_cgroup_directory")]
    pub asapquery_query_engine_cgroup_directory: Option<PathBuf>,
    /// The raw store's control group (cgroup v2) directory (system `asapquery`).
    #[arg(long, requires = "asapquery_query_engine_cgroup_directory")]
    pub asapquery_raw_store_cgroup_directory: Option<PathBuf>,
    #[arg(
        long,
        help = "A shell command that restarts ASAPQuery's query engine and raw store with their data deleted, e.g. `asapbench system-bench restart systems/asapquery.yaml` (a system file with started_by: benchmark gives it from its deployment record), run before every install after the first and followed by a wait of up to 120 s (the benchmark setting restart_ready_timeout_seconds) for both to answer: each run of an arm then starts on an empty server, so an arm can run with warm-up and more than one measured run (system `asapquery`)"
    )]
    pub asapquery_restart_command: Option<String>,
    #[arg(
        long,
        help = "Replay the data of a workload without a schedule at this many times its own rate: a sample is written no earlier than its time after the data start divided by this, counted from the first write; a workload with a schedule is paced by its schedule at the same speed instead; omitted writes as fast as the server accepts"
    )]
    pub speed: Option<f64>,
    #[command(flatten)]
    pub cgroup: ServerCgroupOptions,
    #[arg(
        long,
        default_value_t = 600,
        help = "How long one HTTP request to ASAPQuery may take, in seconds: a write or a query"
    )]
    pub request_timeout_seconds: u64,
    #[arg(
        long,
        default_value_t = 1,
        help = "Write each chunk to each endpoint over this many connections at once; a series always goes over the same one, so its samples stay in time order"
    )]
    pub write_connections: usize,
}

pub fn periodic_queries(
    matches: &clap::ArgMatches,
    protocol: &Protocol,
) -> anyhow::Result<Box<dyn EngineUnderTest>> {
    let options = <AsapqueryOptions as clap::FromArgMatches>::from_arg_matches(matches)?;
    let (Some(query_url), Some(ingest_url), Some(raw_store_url)) = (
        options.asapquery_url,
        options.asapquery_ingest_url,
        options.asapquery_raw_store_url,
    ) else {
        anyhow::bail!(
            "system asapquery needs --asapquery-url, --asapquery-ingest-url and --asapquery-raw-store-url"
        );
    };
    if protocol.warmup_runs + protocol.measured_runs != 1
        && options.asapquery_restart_command.is_none()
    {
        anyhow::bail!(
            "system asapquery keeps every sample written to it: run one arm per server start with --warmup-runs 0 --runs 1, or give --asapquery-restart-command"
        );
    }
    if options.asapquery_query_engine_cgroup_directory.is_some()
        && options.cgroup.server_cgroup_directory.is_some()
    {
        anyhow::bail!(
            "system asapquery reads its CPU and memory from one control group (--server-cgroup-directory) or from one per component (--asapquery-query-engine-cgroup-directory and --asapquery-raw-store-cgroup-directory), not both"
        );
    }
    let component = |directory: Option<PathBuf>| {
        let mut options = options.cgroup.clone();
        options.server_cgroup_directory = directory;
        options.source()
    };
    check_speed(options.speed)?;
    if options.write_connections == 0 {
        anyhow::bail!("--write-connections must be at least 1");
    }
    let mut engine = AsapqueryEngine::new(
        AsapqueryServer {
            query_url,
            ingest_url,
            raw_store_url,
            server_cgroup: options.cgroup.source(),
            query_engine_cgroup: component(options.asapquery_query_engine_cgroup_directory),
            raw_store_cgroup: component(options.asapquery_raw_store_cgroup_directory),
            request_timeout: Duration::from_secs(options.request_timeout_seconds),
            write_connections: options.write_connections,
            speed: options.speed,
        },
        request_senders(matches),
    )?;
    engine.version = options.asapquery_version;
    engine.restart_command = options.asapquery_restart_command;
    Ok(Box::new(engine))
}
