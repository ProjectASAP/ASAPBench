use std::path::PathBuf;

use anyhow::bail;
use aqpbm_core::harness::cgroup::CgroupSource;

pub const NOT_MEASURED: &str = "not-measured";

#[derive(clap::Args, Debug, Clone)]
pub struct ServerCgroupOptions {
    /// The server's control group (cgroup v2) directory, for example
    /// `/sys/fs/cgroup/system.slice/docker-<id>.scope`, from which the harness
    /// reads the server's CPU and memory (server engines: `clickhouse`,
    /// `victoriametrics`, `asapquery-backend`, `asapquery`, `postgresql` and
    /// `druid`).
    /// Omitted: the run fails unless `--cpu-and-memory not-measured` is
    /// given; engine `clickhouse` of `periodic-queries` needs it.
    #[arg(long)]
    pub server_cgroup_directory: Option<PathBuf>,
    #[arg(
        long,
        value_parser = clap::builder::PossibleValuesParser::new([NOT_MEASURED]),
        conflicts_with = "server_cgroup_directory",
        help = "not-measured: run without measuring the server's CPU and memory, which the result records; a server system whose CPU and memory are read from nowhere fails unless this is given"
    )]
    pub cpu_and_memory: Option<String>,
    /// The SSH destination of the server host, e.g. `bench@10.0.0.2`; the
    /// cgroup directory is read over SSH. Omitted: it is read on this host.
    #[arg(long)]
    pub server_ssh_host: Option<String>,
    /// The SSH client used with `--server-ssh-host`.
    #[arg(long, default_value = "ssh")]
    pub ssh_program: String,
}

impl ServerCgroupOptions {
    pub fn source(&self) -> Option<CgroupSource> {
        let cgroup_directory = self.server_cgroup_directory.clone()?;
        Some(match self.server_ssh_host.clone() {
            Some(host) => CgroupSource::Remote {
                ssh_program: self.ssh_program.clone(),
                host,
                cgroup_directory,
            },
            None => CgroupSource::Local(cgroup_directory),
        })
    }
}

pub fn check_cpu_and_memory(
    system: &str,
    measured: bool,
    matches: &clap::ArgMatches,
) -> anyhow::Result<()> {
    let not_measured = matches!(
        matches.try_get_one::<String>("cpu_and_memory"),
        Ok(Some(value)) if value == NOT_MEASURED
    );
    match (measured, not_measured) {
        (true, true) => bail!(
            "system {system} measures the server's CPU and memory where its options say, which --cpu-and-memory not-measured contradicts: give one of the two"
        ),
        (false, false) => bail!(
            "system {system} talks to a server, and nothing says where the server's CPU and memory are read: give --server-cgroup-directory (in a system file, cpu_and_memory: {{cgroup: {{directory: ...}}}}), or say they are not measured with --cpu-and-memory not-measured (in a system file, cpu_and_memory: not-measured)"
        ),
        _ => Ok(()),
    }
}
