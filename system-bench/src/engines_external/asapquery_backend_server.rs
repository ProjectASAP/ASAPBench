use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use aqpbm_core::harness::cgroup::CgroupSource;
use aqpbm_core::harness::cpu_by_thread_name::ThreadGroup;
use aqpbm_core::harness::data::SampleChunk;
use aqpbm_core::harness::engine::{
    Answers, ArmSpec, CpuAccounting, EngineDescription, EngineError, EngineUnderTest, Footprint,
    InstalledArm, PlanSummary, QueryLanguage, Request, RequestExchange, RequestSender, StepReport,
    WorkloadSpec,
};

use super::restart_command::restart_and_wait;
use super::server_cgroup::ServerCgroupOptions;
use crate::prometheus_api::query_text_arm::{
    ask_every_query, check_speed, connection_writers, queries_to_ask, request_senders, write_chunk,
    ConnectionWriters, QueryToAsk, Replay,
};
use aqpbm_core::harness::protocol::Protocol;
use aqpbm_core::settings::settings;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DataPlaneSystem {
    pub adapter: &'static str,
    pub name: &'static str,
}

pub const ASAPQUERY_BACKEND: DataPlaneSystem = DataPlaneSystem {
    adapter: "asapquery-backend",
    name: "ASAPQuery-backend",
};

pub const ASAPDB: DataPlaneSystem = DataPlaneSystem {
    adapter: "asapdb",
    name: "AsapDB",
};

#[derive(Debug, Clone, PartialEq)]
pub struct AsapqueryBackendServer {
    pub url: String,
    pub cgroup: Option<CgroupSource>,
    pub request_timeout: Duration,
    pub speed: Option<f64>,
    pub write_connections: usize,
}

pub struct AsapqueryBackendEngine {
    pub version: String,
    system: DataPlaneSystem,
    server: AsapqueryBackendServer,
    connection: AsapqueryBackendConnection,
    installed_once: AtomicBool,
    restart_command: Option<String>,
    cpu_by_thread_name: Vec<ThreadGroup>,
}

#[derive(Clone)]
pub struct AsapqueryBackendConnection {
    pub agent: ureq::Agent,
    pub base: String,
    pub request_timeout: Duration,
}

impl AsapqueryBackendConnection {
    pub fn new(
        url: &str,
        request_timeout: Duration,
        idle_connections: usize,
    ) -> AsapqueryBackendConnection {
        AsapqueryBackendConnection {
            agent: ureq::AgentBuilder::new()
                .timeout_connect(Duration::from_secs(settings().connect_timeout_seconds))
                .max_idle_connections(idle_connections)
                .max_idle_connections_per_host(idle_connections)
                .timeout(request_timeout)
                .build(),
            base: url.trim_end_matches('/').to_string(),
            request_timeout,
        }
    }

    pub fn make_visible(&self, through_ms: i64) -> anyhow::Result<()> {
        use anyhow::Context;
        self.agent
            .post(&format!(
                "{}/api/v1/precompute/watermark?time_ms={through_ms}",
                self.base
            ))
            .call()
            .with_context(|| {
                format!(
                    "closing panes through {through_ms}, each request allowed {} s",
                    self.request_timeout.as_secs()
                )
            })?;
        Ok(())
    }

    pub fn status(&self) -> anyhow::Result<serde_json::Value> {
        Ok(serde_json::from_str(
            &self
                .agent
                .get(&format!("{}/api/v1/status/asap", self.base))
                .call()?
                .into_string()?,
        )?)
    }

    pub fn held_bytes(&self) -> anyhow::Result<Footprint> {
        let text = self
            .agent
            .get(&format!("{}/metrics", self.base))
            .call()?
            .into_string()?;
        let gauge = |name: &str| -> anyhow::Result<u64> {
            text.lines()
                .find_map(|line| {
                    let (metric, value) = line.split_once(' ')?;
                    (metric == name).then(|| value.trim().parse::<f64>().ok())?
                })
                .map(|value| value as u64)
                .ok_or_else(|| anyhow::anyhow!("the server's /metrics has no {name}"))
        };
        Ok(Footprint {
            view_bytes: gauge("asap_view_bytes")?,
            raw_retained_bytes: gauge("asap_raw_data_bytes")?,
            peak_bytes: None,
        })
    }
}

impl AsapqueryBackendEngine {
    pub fn new(server: AsapqueryBackendServer) -> Result<AsapqueryBackendEngine, EngineError> {
        AsapqueryBackendEngine::with_request_senders(ASAPQUERY_BACKEND, server, 1)
    }

    pub fn with_request_senders(
        system: DataPlaneSystem,
        server: AsapqueryBackendServer,
        request_senders: usize,
    ) -> Result<AsapqueryBackendEngine, EngineError> {
        let connection = AsapqueryBackendConnection::new(
            &server.url,
            server.request_timeout,
            server.write_connections + request_senders,
        );
        connection.status().map_err(|error| {
            EngineError(format!("{} at {}: {error:#}", system.name, server.url))
        })?;
        Ok(AsapqueryBackendEngine {
            system,
            server,
            connection,
            installed_once: AtomicBool::new(false),
            restart_command: None,
            cpu_by_thread_name: Vec::new(),
            version: "unreported".into(),
        })
    }
}

impl EngineUnderTest for AsapqueryBackendEngine {
    fn description(&self) -> EngineDescription {
        EngineDescription {
            id: self.system.adapter.into(),
            version: self.version.clone(),
            version_dirty: false,
            build_profile: "server".into(),
        }
    }

    fn cpu_accounting(&self) -> CpuAccounting {
        match &self.server.cgroup {
            Some(source) => CpuAccounting::Cgroup(source.clone()),
            None => CpuAccounting::NotMeasured,
        }
    }

    fn holds_one_install_at_a_time(&self) -> bool {
        true
    }

    fn cpu_by_thread_name(&self) -> Vec<ThreadGroup> {
        self.cpu_by_thread_name.clone()
    }

    fn install(
        &self,
        workload: &WorkloadSpec,
        arm: &ArmSpec,
    ) -> Result<Box<dyn InstalledArm>, EngineError> {
        if arm.engine_options.get("plan_file").is_some() {
            return Err(EngineError(format!(
                "{} runs the plan it was started with; this adapter installs no plan file, so \
                 give it a variant with plans: false",
                self.system.name
            )));
        }
        let queries = queries_to_ask(workload, &[QueryLanguage::PromQl])?;
        if self.installed_once.swap(true, Ordering::SeqCst) {
            let Some(command) = self.restart_command.as_deref() else {
                return Err(EngineError(format!(
                    "{} keeps every sample written to it: restart the server before the next arm, \
                     and run this engine with --warmup-runs 0 --runs 1, or give \
                     --{}-restart-command",
                    self.system.name, self.system.adapter
                )));
            };
            restart_and_wait(
                self.system.name,
                Some(command),
                Duration::from_secs(settings().restart_ready_timeout_seconds),
                || self.connection.status().is_ok(),
            )?;
        }
        Ok(Box::new(AsapqueryBackendArm {
            connection: self.connection.clone(),
            queries,
            replay: self
                .server
                .speed
                .filter(|_| workload.schedule.is_none())
                .map(|speed| Replay::new(speed, workload.data_start_ms().unwrap_or(0))),
            encoders: connection_writers(self.server.write_connections),
        }))
    }
}

struct AsapqueryBackendArm {
    connection: AsapqueryBackendConnection,
    queries: Vec<QueryToAsk>,
    replay: Option<Replay>,
    encoders: ConnectionWriters,
}

impl InstalledArm for AsapqueryBackendArm {
    fn plan_summary(&self) -> PlanSummary {
        PlanSummary::default()
    }

    fn ingest(&mut self, chunk: &SampleChunk) -> Result<StepReport, EngineError> {
        let transferred = write_chunk(
            &self.connection.agent,
            &self.connection.base,
            &mut self.encoders,
            chunk,
            self.replay.as_mut(),
        )?;
        if let Some(replay) = &mut self.replay {
            replay.wait_until(chunk.end_ms);
        }
        self.connection
            .make_visible(chunk.end_ms)
            .map_err(|error| EngineError(format!("{error:#}")))?;
        Ok(StepReport {
            transferred_bytes: Some(transferred),
            ..StepReport::default()
        })
    }

    fn empty_writes_advance_visible_time(&self) -> bool {
        true
    }

    fn evaluate(&mut self, at_ms: i64) -> Result<(Answers, StepReport), EngineError> {
        ask_every_query(
            &self.connection.agent,
            &self.connection.base,
            &self.queries,
            at_ms,
            &[],
        )
    }

    fn execute(&mut self, request: &Request) -> RequestExchange {
        crate::prometheus_api::request::send(
            &self.connection.agent,
            &self.connection.base,
            request,
            &[QueryLanguage::PromQl],
            &[],
        )
    }

    fn request_sender(&self) -> Option<RequestSender> {
        Some(crate::prometheus_api::request::sender(
            self.connection.agent.clone(),
            self.connection.base.clone(),
            vec![QueryLanguage::PromQl],
            Vec::new(),
        ))
    }

    fn footprint(&self) -> Result<Footprint, EngineError> {
        self.connection
            .held_bytes()
            .map_err(|error| EngineError(format!("{error:#}")))
    }
}

#[derive(clap::Args, Debug, Clone)]
pub struct DataPlaneRunOptions {
    #[arg(
        long,
        help = "Replay the data of a workload without a schedule at this many times its own rate: a sample is written no earlier than its time after the data start divided by this, counted from the first write (arms without a plan file); a workload with a schedule is paced by its schedule at the same speed instead; omitted writes as fast as the server accepts"
    )]
    pub speed: Option<f64>,
    #[command(flatten)]
    pub cgroup: ServerCgroupOptions,
    #[arg(
        long,
        value_name = "GROUP=PREFIX[,PREFIX...]",
        help = "Split the server's CPU by thread name (repeatable; off when not given): the threads of the processes in the server's control group are read from /proc on the server host (over SSH with --server-ssh-host) at the points where the arm's whole-arm server CPU is read (a scheduled run: its start, its end and, with several senders, every second); each thread's CPU (utime plus stime of /proc/<pid>/task/<tid>/stat) goes to the first group with a prefix of its name, and group other gets the rest of the processes' CPU (utime plus stime of /proc/<pid>/stat: unnamed threads and threads that exited), so the groups sum to the processes' CPU; for the data plane of ASAPQuery-backend and AsapDB, for example ingest=ingest, precompute=precompute, query=query-, persist=persist-, view-cache=view-cache; written to the arm's result and to server-cpu-by-thread-name.csv of the report; needs --server-cgroup-directory"
    )]
    pub server_cpu_by_thread_name: Vec<String>,
    #[arg(
        long,
        default_value_t = 600,
        help = "How long one HTTP request to the server may take, in seconds: a write, a mark that data is written through a time, or a query"
    )]
    pub request_timeout_seconds: u64,
    #[arg(
        long,
        default_value_t = 1,
        help = "Write each chunk over this many connections at once; a series always goes over the same one, so its samples stay in time order (arms without a plan file)"
    )]
    pub write_connections: usize,
}

#[derive(clap::Args, Debug, Clone)]
pub struct AsapqueryBackendOptions {
    #[arg(
        long,
        default_value = "unreported",
        help = "The server's version, recorded in the result as given, for example a git commit; a system file with started_by: benchmark gives it from its deployment record"
    )]
    pub asapquery_backend_version: String,
    /// The ASAPQuery-backend server's HTTP interface, e.g.
    /// `http://10.0.0.1:8080` (engine `asapquery-backend`).
    #[arg(long)]
    pub asapquery_backend_url: Option<String>,
    #[arg(
        long,
        help = "A shell command that restarts the ASAPQuery-backend server with its saved views deleted, e.g. `asapbench system-bench restart systems/asapquery-backend.yaml` (a system file with started_by: benchmark gives it from its deployment record; a plain `docker restart` keeps the views the server saved in its view directory, and the server loads them again), run before every install after the first and followed by a wait of up to 120 s (the benchmark setting restart_ready_timeout_seconds) for the server to answer: each run of an arm then starts on an empty server, so an arm can run with warm-up and more than one measured run (engine `asapquery-backend`)"
    )]
    pub asapquery_backend_restart_command: Option<String>,
    #[command(flatten)]
    pub run: DataPlaneRunOptions,
}

#[derive(clap::Args, Debug, Clone)]
pub struct AsapDbOptions {
    #[arg(
        long,
        default_value = "unreported",
        help = "The server's version, recorded in the result as given, for example a git commit; a system file with started_by: benchmark gives it from its deployment record"
    )]
    pub asapdb_version: String,
    #[arg(
        long,
        help = "The AsapDB server's HTTP interface, for example http://10.0.0.1:8088"
    )]
    pub asapdb_url: Option<String>,
    #[arg(
        long,
        help = "A shell command that restarts the AsapDB server with its saved views deleted, e.g. `asapbench system-bench restart systems/asapdb.yaml` (a system file with started_by: benchmark gives it from its deployment record; a plain `docker restart` keeps the views the server saved in its view directory, and the server loads them again), run before every install after the first and followed by a wait of up to 120 s (the benchmark setting restart_ready_timeout_seconds) for the server to answer: each run of an arm then starts on an empty server, so an arm can run with warm-up and more than one measured run (engine `asapdb`)"
    )]
    pub asapdb_restart_command: Option<String>,
    #[command(flatten)]
    pub run: DataPlaneRunOptions,
}

pub fn periodic_queries(
    matches: &clap::ArgMatches,
    protocol: &Protocol,
) -> anyhow::Result<Box<dyn EngineUnderTest>> {
    let options = <AsapqueryBackendOptions as clap::FromArgMatches>::from_arg_matches(matches)?;
    data_plane_engine(
        ASAPQUERY_BACKEND,
        options.asapquery_backend_url,
        options.asapquery_backend_version,
        options.asapquery_backend_restart_command,
        options.run,
        matches,
        protocol,
    )
}

pub fn asapdb_periodic_queries(
    matches: &clap::ArgMatches,
    protocol: &Protocol,
) -> anyhow::Result<Box<dyn EngineUnderTest>> {
    let options = <AsapDbOptions as clap::FromArgMatches>::from_arg_matches(matches)?;
    data_plane_engine(
        ASAPDB,
        options.asapdb_url,
        options.asapdb_version,
        options.asapdb_restart_command,
        options.run,
        matches,
        protocol,
    )
}

fn data_plane_engine(
    system: DataPlaneSystem,
    url: Option<String>,
    version: String,
    restart_command: Option<String>,
    options: DataPlaneRunOptions,
    matches: &clap::ArgMatches,
    protocol: &Protocol,
) -> anyhow::Result<Box<dyn EngineUnderTest>> {
    let adapter = system.adapter;
    let Some(url) = url else {
        anyhow::bail!("engine {adapter} needs --{adapter}-url");
    };
    let cgroup = options.cgroup.source();
    let cpu_by_thread_name = ThreadGroup::parse_all(&options.server_cpu_by_thread_name)
        .map_err(|error| anyhow::anyhow!("--server-cpu-by-thread-name: {error}"))?;
    if !cpu_by_thread_name.is_empty() && cgroup.is_none() {
        anyhow::bail!(
            "--server-cpu-by-thread-name reads the processes of the server's control group: give --server-cgroup-directory (a system file with started_by: benchmark gives it from its deployment record)"
        );
    }
    if protocol.warmup_runs + protocol.measured_runs != 1 && restart_command.is_none() {
        anyhow::bail!(
            "engine {adapter} runs one arm per server start: pass --warmup-runs 0 --runs 1, or give --{adapter}-restart-command"
        );
    }
    check_speed(options.speed)?;
    if options.write_connections == 0 {
        anyhow::bail!("--write-connections must be at least 1");
    }
    let mut engine = AsapqueryBackendEngine::with_request_senders(
        system,
        AsapqueryBackendServer {
            url,
            cgroup,
            request_timeout: Duration::from_secs(options.request_timeout_seconds),
            speed: options.speed,
            write_connections: options.write_connections,
        },
        request_senders(matches),
    )?;
    engine.restart_command = restart_command;
    engine.cpu_by_thread_name = cpu_by_thread_name;
    engine.version = version;
    Ok(Box::new(engine))
}
