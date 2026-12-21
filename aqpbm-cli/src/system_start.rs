use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use anyhow::{anyhow, bail, Context, Result};
use aqpbm_core::harness::cgroup::CgroupSource;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::system_file::{CpuAndMemory, StartedBy, SystemFile, LOCAL_MACHINE};

pub const RECIPE_HELPERS: &str = include_str!("../../systems/recipes/helpers.sh");
pub const STATE_DIRECTORY_MARKER: &str = ".asapbench-state-directory";
pub const DEPLOYMENT_RECORD: &str = "deployment.json";
pub const DEFAULT_STATE_ROOT: &str = "system-state";

pub const RECIPE_CONTRACT: &str = "\
Start a system whose system file says started_by: benchmark: run its recipe's install and up verbs on placement.machine (local, or an SSH destination), then check it and write its deployment record.

Before the start, placement.listen_address must be a loopback (127.0.0.0/8, ::1) or private (10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16) address. After it: the listening sockets of the system's processes (the record's control group or process ids, listed with ss -ltunp on its machine) are on that address or a loopback one; the record's control group is readable (unless the system file says cpu_and_memory: not-measured); the cores, memory node and memory limit of resources are the ones applied; every field of version equals the one the record reports. If any check fails, the system is stopped and start fails.

The recipe is a bash file that defines one shell function per verb: install (optional; makes up possible, such as pulling an image), up (starts the system from an empty state directory and writes the deployment record), restart (restarts it with its data deleted and writes the record again; reach and cpu_and_memory must not change), down (stops it). It runs with set -euo pipefail after the shared helpers of systems/recipes/helpers.sh, which define server_flags (an array), json_string, refuse_setting, require_own_state_directory, new_state_directory, existing_state_directory and thread_siblings.

Settings reach the recipe as environment variables:
  ASAPBENCH_SYSTEM_NAME              the system file's name without extension
  ASAPBENCH_SYSTEM_FILE              the system file
  ASAPBENCH_MACHINE                  placement.machine
  ASAPBENCH_LISTEN_ADDRESS           placement.listen_address
  ASAPBENCH_PORT_<NAME>              placement.ports.<name>, such as ASAPBENCH_PORT_HTTP
  ASAPBENCH_STATE_DIRECTORY          placement.state_directory, default system-state/<system file name> in the current directory (on an SSH machine, in its login directory)
  ASAPBENCH_STATE_DIRECTORY_MARKER   the file that marks a state directory the benchmark made
  ASAPBENCH_DEPLOYMENT_RECORD        where up and restart write the record: <state directory>/deployment.json
  ASAPBENCH_VERSION_<KEY>            version.<key>, such as ASAPBENCH_VERSION_IMAGE
  ASAPBENCH_SERVER_FLAGS             flags, one per line
  ASAPBENCH_CORES                    resources.cores
  ASAPBENCH_MEMORY_NODE              resources.memory_node
  ASAPBENCH_MEMORY_LIMIT             resources.memory_limit
  ASAPBENCH_MOUNT_<NAME>             mounts.<name>
A setting the system file leaves out is not set.

The deployment record (JSON) the recipe writes: reach (how the benchmark talks to the system, by the adapter's option names without the system's prefix, such as url), cpu_and_memory ({\"cgroup\": {\"directory\": ...}} or {\"process\": {\"id\": ...}}), version (what the running system reports, with the keys of the system file's version), resources (cores and memory_node as applied, and what else describes the machine), state_directory. The benchmark adds system_file, recipe, machine, state_directory_marker, listening_sockets, listening_sockets_checked, and the restart and stop command lines. Measuring commands given the system file read the record for reach, cpu_and_memory and the restart command.";

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DeploymentRecord {
    #[serde(default)]
    pub reach: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_and_memory: Option<CpuAndMemory>,
    #[serde(default)]
    pub version: BTreeMap<String, String>,
    #[serde(default)]
    pub resources: BTreeMap<String, Value>,
    pub state_directory: PathBuf,
    #[serde(default)]
    pub state_directory_marker: String,
    #[serde(default)]
    pub system_file: PathBuf,
    #[serde(default)]
    pub recipe: PathBuf,
    #[serde(default)]
    pub machine: String,
    #[serde(default)]
    pub listening_sockets: Vec<String>,
    #[serde(default)]
    pub listening_sockets_checked: bool,
    #[serde(default)]
    pub restart: String,
    #[serde(default)]
    pub stop: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Machine {
    Local,
    Ssh(String),
}

const SSH_OPTIONS: [&str; 4] = ["-o", "BatchMode=yes", "-o", "ConnectTimeout=10"];

impl Machine {
    fn new(machine: &str) -> Machine {
        if machine == LOCAL_MACHINE {
            Machine::Local
        } else {
            Machine::Ssh(machine.to_string())
        }
    }

    fn name(&self) -> &str {
        match self {
            Machine::Local => LOCAL_MACHINE,
            Machine::Ssh(destination) => destination,
        }
    }

    fn command(&self, line: &str) -> Command {
        match self {
            Machine::Local => {
                let mut command = Command::new("sh");
                command.arg("-c").arg(line);
                command
            }
            Machine::Ssh(destination) => {
                let mut command = Command::new("ssh");
                command
                    .args(SSH_OPTIONS)
                    .arg("--")
                    .arg(destination)
                    .arg(line);
                command
            }
        }
    }

    fn output(&self, line: &str) -> Result<Output> {
        self.command(line)
            .stdin(Stdio::null())
            .output()
            .with_context(|| format!("running `{line}` on {}", self.name()))
    }

    fn read_file(&self, path: &Path) -> Result<Option<String>> {
        if *self == Machine::Local {
            return match std::fs::read_to_string(path) {
                Ok(text) => Ok(Some(text)),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
            };
        }
        let path = shell_word(&path.display().to_string());
        let output = self.output(&format!("test -e {path} || exit 3; cat {path}"))?;
        match output.status.code() {
            Some(0) => Ok(Some(String::from_utf8_lossy(&output.stdout).into_owned())),
            Some(3) => Ok(None),
            _ => bail!(
                "reading {path} on {}: {}",
                self.name(),
                String::from_utf8_lossy(&output.stderr).trim()
            ),
        }
    }

    fn write_file(&self, path: &Path, text: &str) -> Result<()> {
        if *self == Machine::Local {
            return std::fs::write(path, text)
                .with_context(|| format!("writing {}", path.display()));
        }
        let mut child = self
            .command(&format!(
                "cat > {}",
                shell_word(&path.display().to_string())
            ))
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .with_context(|| format!("writing {} on {}", path.display(), self.name()))?;
        child
            .stdin
            .take()
            .ok_or_else(|| anyhow!("no standard input"))?
            .write_all(text.as_bytes())?;
        let status = child.wait()?;
        if !status.success() {
            bail!(
                "writing {} on {}: exited with {status}",
                path.display(),
                self.name()
            );
        }
        Ok(())
    }

    fn remove_file(&self, path: &Path) -> Result<()> {
        if *self == Machine::Local {
            return match std::fs::remove_file(path) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                    Err(error).with_context(|| format!("removing {}", path.display()))
                }
                _ => Ok(()),
            };
        }
        let output = self.output(&format!(
            "rm -f {}",
            shell_word(&path.display().to_string())
        ))?;
        if !output.status.success() {
            bail!(
                "removing {} on {}: {}",
                path.display(),
                self.name(),
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Ok(())
    }

    fn cgroup_source(&self, directory: &Path, ssh_destination: Option<&str>) -> CgroupSource {
        match ssh_destination.or(match self {
            Machine::Local => None,
            Machine::Ssh(destination) => Some(destination),
        }) {
            Some(host) => CgroupSource::Remote {
                ssh_program: "ssh".into(),
                host: host.to_string(),
                cgroup_directory: directory.to_path_buf(),
            },
            None => CgroupSource::Local(directory.to_path_buf()),
        }
    }

    fn has_ss(&self) -> Result<bool> {
        Ok(self
            .output("command -v ss >/dev/null 2>&1")?
            .status
            .success())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SocketCheck {
    Check,
    Skip,
}

impl SocketCheck {
    pub fn from_skip_flag(skip: bool) -> SocketCheck {
        if skip {
            SocketCheck::Skip
        } else {
            SocketCheck::Check
        }
    }
}

pub struct StartedSystem {
    pub path: PathBuf,
    pub file: SystemFile,
    pub name: String,
    pub machine: Machine,
    pub state_directory: PathBuf,
    pub record_path: PathBuf,
}

impl StartedSystem {
    pub fn read(path: &Path) -> Result<StartedSystem> {
        StartedSystem::new(path, SystemFile::read(path)?)
    }

    pub fn new(path: &Path, file: SystemFile) -> Result<StartedSystem> {
        if file.started_by != StartedBy::Benchmark {
            bail!(
                "system file {}: the benchmark starts and stops only a system whose file says started_by: benchmark",
                path.display()
            );
        }
        let placement = file
            .placement
            .clone()
            .ok_or_else(|| anyhow!("system file {}: no placement", path.display()))?;
        let path = std::path::absolute(path)?;
        let name = path
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .ok_or_else(|| anyhow!("system file {}: no file name", path.display()))?;
        let machine = Machine::new(&placement.machine);
        let state_directory = placement
            .state_directory
            .clone()
            .unwrap_or_else(|| Path::new(DEFAULT_STATE_ROOT).join(&name));
        let state_directory = match machine {
            Machine::Local => std::path::absolute(&state_directory)?,
            Machine::Ssh(_) => state_directory,
        };
        let record_path = state_directory.join(DEPLOYMENT_RECORD);
        Ok(StartedSystem {
            path,
            file,
            name,
            machine,
            state_directory,
            record_path,
        })
    }

    fn recipe(&self) -> Result<PathBuf> {
        let recipe = self
            .file
            .recipe
            .as_ref()
            .ok_or_else(|| anyhow!("system file {}: no recipe", self.path.display()))?;
        Ok(std::path::absolute(recipe)?)
    }

    pub fn read_record(&self) -> Result<Option<DeploymentRecord>> {
        let Some(text) = self.machine.read_file(&self.record_path)? else {
            return Ok(None);
        };
        serde_json::from_str(&text)
            .with_context(|| {
                format!(
                    "the deployment record {} on {}",
                    self.record_path.display(),
                    self.machine.name()
                )
            })
            .map(Some)
    }

    pub fn running_record(&self) -> Result<DeploymentRecord> {
        self.read_record()?.ok_or_else(|| {
            anyhow!(
                "system file {}: the benchmark starts this system, and it is not running: no deployment record at {} on {}; start it with: approxbench system-bench start {}",
                self.path.display(),
                self.record_path.display(),
                self.machine.name(),
                self.path.display()
            )
        })
    }

    pub fn environment(&self) -> Vec<(String, String)> {
        let file = &self.file;
        let mut environment = vec![
            ("ASAPBENCH_SYSTEM_NAME".to_string(), self.name.clone()),
            (
                "ASAPBENCH_SYSTEM_FILE".to_string(),
                self.path.display().to_string(),
            ),
            (
                "ASAPBENCH_MACHINE".to_string(),
                self.machine.name().to_string(),
            ),
            (
                "ASAPBENCH_STATE_DIRECTORY".to_string(),
                self.state_directory.display().to_string(),
            ),
            (
                "ASAPBENCH_STATE_DIRECTORY_MARKER".to_string(),
                STATE_DIRECTORY_MARKER.to_string(),
            ),
            (
                "ASAPBENCH_DEPLOYMENT_RECORD".to_string(),
                self.record_path.display().to_string(),
            ),
            ("ASAPBENCH_SERVER_FLAGS".to_string(), file.flags.join("\n")),
        ];
        if let Some(placement) = &file.placement {
            environment.push((
                "ASAPBENCH_LISTEN_ADDRESS".to_string(),
                placement.listen_address.clone(),
            ));
            for (name, port) in &placement.ports {
                environment.push((
                    format!("ASAPBENCH_PORT_{}", name.to_uppercase()),
                    port.to_string(),
                ));
            }
        }
        for (key, value) in &file.version {
            environment.push((
                format!("ASAPBENCH_VERSION_{}", key.to_uppercase()),
                value.clone(),
            ));
        }
        for (name, value) in [
            ("ASAPBENCH_CORES", &file.resources.cores),
            ("ASAPBENCH_MEMORY_NODE", &file.resources.memory_node),
            ("ASAPBENCH_MEMORY_LIMIT", &file.resources.memory_limit),
        ] {
            if let Some(value) = value {
                environment.push((name.to_string(), value.clone()));
            }
        }
        for (name, directory) in &file.mounts {
            let directory = match self.machine {
                Machine::Local => std::path::absolute(directory).unwrap_or(directory.clone()),
                Machine::Ssh(_) => directory.clone(),
            };
            environment.push((
                format!("ASAPBENCH_MOUNT_{}", name.to_uppercase()),
                directory.display().to_string(),
            ));
        }
        environment
    }

    pub fn recipe_script(&self) -> Result<(PathBuf, String)> {
        let recipe = self.recipe()?;
        let text = std::fs::read_to_string(&recipe)
            .with_context(|| format!("reading the recipe {}", recipe.display()))?;
        Ok((recipe, recipe_script(&text)))
    }

    pub fn run_recipe(&self, verb: &str) -> Result<()> {
        let (recipe, script) = self.recipe_script()?;
        let environment = self.environment();
        let mut command = match &self.machine {
            Machine::Local => {
                let mut command = Command::new("bash");
                command
                    .arg("-c")
                    .arg(&script)
                    .arg(recipe.display().to_string())
                    .arg(verb);
                for (name, _) in std::env::vars_os() {
                    if name.to_string_lossy().starts_with("ASAPBENCH_") {
                        command.env_remove(name);
                    }
                }
                command.envs(environment);
                command
            }
            Machine::Ssh(destination) => {
                let line = format!(
                    "env {} bash -c {} {} {}",
                    environment
                        .iter()
                        .map(|(name, value)| format!("{name}={}", shell_word(value)))
                        .collect::<Vec<_>>()
                        .join(" "),
                    shell_word(&script),
                    shell_word(&recipe.display().to_string()),
                    shell_word(verb)
                );
                let mut command = Command::new("ssh");
                command
                    .args(SSH_OPTIONS)
                    .arg("--")
                    .arg(destination)
                    .arg(line);
                command
            }
        };
        let status = command
            .stdin(Stdio::null())
            .stdout(std::io::stderr())
            .status()
            .with_context(|| format!("running the recipe {}", recipe.display()))?;
        if !status.success() {
            bail!(
                "{verb} of the recipe {} on {} exited with {status}",
                recipe.display(),
                self.machine.name()
            );
        }
        Ok(())
    }

    fn command_line(&self, verb: &str, sockets: SocketCheck) -> Result<String> {
        let program = std::env::current_exe().context("finding approxbench")?;
        let mut words = vec![
            program.display().to_string(),
            "system-bench".to_string(),
            verb.to_string(),
            self.path.display().to_string(),
        ];
        if verb != "stop" && sockets == SocketCheck::Skip {
            words.push("--skip-listening-socket-check".to_string());
        }
        Ok(words
            .iter()
            .map(|word| shell_word(word))
            .collect::<Vec<_>>()
            .join(" "))
    }

    pub fn start(&self, sockets: SocketCheck) -> Result<DeploymentRecord> {
        if self.read_record()?.is_some() {
            bail!(
                "system file {}: the system is running, its deployment record {} exists on {}; stop it first: approxbench system-bench stop {}",
                self.path.display(),
                self.record_path.display(),
                self.machine.name(),
                self.path.display()
            );
        }
        if sockets == SocketCheck::Check && !self.machine.has_ss()? {
            bail!(
                "cannot list the listening sockets on {}: it has no ss (iproute2, Linux), so the check after start cannot run; give --skip-listening-socket-check to start without it",
                self.machine.name()
            );
        }
        self.run_recipe("install")?;
        match self
            .run_recipe("up")
            .and_then(|()| self.finish(None, sockets))
        {
            Ok(record) => Ok(record),
            Err(error) => Err(self.stop_after(error)),
        }
    }

    pub fn restart(&self, sockets: SocketCheck) -> Result<DeploymentRecord> {
        let before = self.running_record()?;
        self.run_recipe("restart")?;
        self.finish(Some(&before), sockets)
            .map_err(|error| self.stop_after(error))
    }

    pub fn stop(&self) -> Result<()> {
        self.run_recipe("down")?;
        self.machine.remove_file(&self.record_path)
    }

    fn stop_after(&self, error: anyhow::Error) -> anyhow::Error {
        match self.stop() {
            Ok(()) => error.context(format!(
                "system file {}: the system was stopped",
                self.path.display()
            )),
            Err(stop) => error.context(format!(
                "system file {}: stopping the system failed too: {stop:#}",
                self.path.display()
            )),
        }
    }

    fn finish(
        &self,
        before: Option<&DeploymentRecord>,
        sockets: SocketCheck,
    ) -> Result<DeploymentRecord> {
        let mut record = self.read_record()?.ok_or_else(|| {
            anyhow!(
                "the recipe wrote no deployment record at {} on {}",
                self.record_path.display(),
                self.machine.name()
            )
        })?;
        record.system_file = self.path.clone();
        record.recipe = self.recipe()?;
        record.machine = self.machine.name().to_string();
        record.state_directory_marker = STATE_DIRECTORY_MARKER.to_string();
        record.restart = self.command_line("restart", sockets)?;
        record.stop = self.command_line("stop", sockets)?;
        if let (
            Machine::Ssh(destination),
            Some(CpuAndMemory::Cgroup {
                ssh_destination, ..
            }),
        ) = (&self.machine, &mut record.cpu_and_memory)
        {
            ssh_destination.get_or_insert(destination.clone());
        }
        if sockets == SocketCheck::Check {
            record.listening_sockets = self.check_listening_sockets(&record)?;
            record.listening_sockets_checked = true;
        }
        if let Some(before) = before {
            for (what, same) in [
                ("reach", before.reach == record.reach),
                (
                    "cpu_and_memory",
                    before.cpu_and_memory == record.cpu_and_memory,
                ),
            ] {
                if !same {
                    bail!(
                        "after the restart the deployment record's {what} is not the one before it"
                    );
                }
            }
        }
        self.check_cpu_and_memory(&record)?;
        self.check_resources(&record)?;
        self.check_version(&record)?;
        let mut text = serde_json::to_string_pretty(&record)?;
        text.push('\n');
        self.machine.write_file(&self.record_path, &text)?;
        Ok(record)
    }

    fn process_ids(&self, record: &DeploymentRecord) -> Result<BTreeSet<u32>> {
        match &record.cpu_and_memory {
            Some(CpuAndMemory::Cgroup { directory, .. }) => {
                let output = self.machine.output(&format!(
                    "find {} -name cgroup.procs -exec cat {{}} +",
                    shell_word(&directory.display().to_string())
                ))?;
                if !output.status.success() {
                    bail!(
                        "listing the processes of {} on {}: {}",
                        directory.display(),
                        self.machine.name(),
                        String::from_utf8_lossy(&output.stderr).trim()
                    );
                }
                Ok(String::from_utf8_lossy(&output.stdout)
                    .split_whitespace()
                    .filter_map(|id| id.parse().ok())
                    .collect())
            }
            Some(CpuAndMemory::Process { id }) => Ok(id.ids().into_iter().collect()),
            _ => Ok(BTreeSet::new()),
        }
    }

    fn check_listening_sockets(&self, record: &DeploymentRecord) -> Result<Vec<String>> {
        let ids = self.process_ids(record)?;
        if ids.is_empty() {
            bail!(
                "no process of the system is known, so its listening sockets cannot be listed: the deployment record names no control group or process ids with processes in them; give --skip-listening-socket-check to start without the check"
            );
        }
        let output = self.machine.output("ss -H -l -n -t -u -p")?;
        if !output.status.success() {
            bail!(
                "ss on {}: {}",
                self.machine.name(),
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        let sockets = listening_sockets(&String::from_utf8_lossy(&output.stdout), &ids);
        if sockets.is_empty() {
            bail!(
                "ss on {} shows no listening socket of the system's processes {ids:?}; ss shows the processes of another user only to root: run approxbench as the user the system runs as, or as root",
                self.machine.name()
            );
        }
        let listen_address = self
            .file
            .placement
            .as_ref()
            .map(|placement| placement.listen_address.as_str())
            .unwrap_or_default();
        let refused: Vec<String> = sockets
            .iter()
            .filter(|(address, _)| !address_allowed(address, listen_address))
            .map(|(address, port)| format!("{address}:{port}"))
            .collect();
        if !refused.is_empty() {
            bail!(
                "the system listens on {}, which is neither placement.listen_address {listen_address} nor a loopback address",
                refused.join(", ")
            );
        }
        Ok(sockets
            .iter()
            .map(|(address, port)| format!("{address}:{port}"))
            .collect())
    }

    fn check_cpu_and_memory(&self, record: &DeploymentRecord) -> Result<()> {
        if self.file.cpu_and_memory == Some(CpuAndMemory::NotMeasured) {
            return Ok(());
        }
        let advice = "write cpu_and_memory: not-measured in the system file to run without them";
        match &record.cpu_and_memory {
            Some(CpuAndMemory::Cgroup {
                directory,
                ssh_destination,
            }) => {
                let source = self
                    .machine
                    .cgroup_source(directory, ssh_destination.as_deref());
                source
                    .cpu()
                    .map(|_| ())
                    .and_then(|()| source.memory_current_bytes().map(|_| ()))
                    .map_err(|error| {
                        anyhow!(
                            "the CPU and memory of {} cannot be read: {error}; {advice}",
                            directory.display()
                        )
                    })
            }
            Some(CpuAndMemory::Process { .. }) => {
                let ids = self.process_ids(record)?;
                let line = ids
                    .iter()
                    .map(|id| format!("test -r /proc/{id}/stat"))
                    .collect::<Vec<_>>()
                    .join(" && ");
                if ids.is_empty() || !self.machine.output(&line)?.status.success() {
                    bail!(
                        "the processes {ids:?} of the deployment record cannot be read on {}; {advice}",
                        self.machine.name()
                    );
                }
                Ok(())
            }
            _ => bail!(
                "the deployment record says nowhere the system's CPU and memory are read; {advice}"
            ),
        }
    }

    fn check_resources(&self, record: &DeploymentRecord) -> Result<()> {
        let applied = |key: &str| -> Option<String> {
            match record.resources.get(key)? {
                Value::String(text) => Some(text.clone()),
                Value::Number(number) => Some(number.to_string()),
                _ => None,
            }
        };
        let resources = &self.file.resources;
        for (key, stated) in [
            ("cores", &resources.cores),
            ("memory_node", &resources.memory_node),
        ] {
            let Some(stated) = stated else {
                continue;
            };
            let applied = applied(key).unwrap_or_default();
            if cpu_list(stated)? != cpu_list(&applied).unwrap_or_default() {
                bail!(
                    "resources.{key}: the system file says {stated}, the recipe applied '{applied}'"
                );
            }
        }
        if let (
            Some(cores),
            Some(CpuAndMemory::Cgroup {
                directory,
                ssh_destination,
            }),
        ) = (&resources.cores, &record.cpu_and_memory)
        {
            let effective = self
                .machine
                .cgroup_source(directory, ssh_destination.as_deref())
                .cpus_effective()
                .map_err(|error| {
                    anyhow!("reading the cores of {}: {error}", directory.display())
                })?;
            if cpu_list(cores)? != cpu_list(effective.trim())? {
                bail!(
                    "resources.cores: the system file says {cores}, the control group {} runs on {}",
                    directory.display(),
                    effective.trim()
                );
            }
        }
        if let Some(limit) = &resources.memory_limit {
            let applied = applied("memory_limit").unwrap_or_default();
            if &applied != limit {
                bail!("resources.memory_limit: the system file says {limit}, the recipe applied '{applied}'");
            }
        }
        Ok(())
    }

    fn check_version(&self, record: &DeploymentRecord) -> Result<()> {
        for (key, stated) in &self.file.version {
            match record.version.get(key) {
                Some(running) if running == stated => {}
                running => bail!(
                    "version.{key}: the system file says {stated}, the running system {}",
                    running.map_or("reports none".to_string(), |running| format!(
                        "reports {running}"
                    ))
                ),
            }
        }
        Ok(())
    }
}

pub fn recipe_script(recipe: &str) -> String {
    format!(
        "set -euo pipefail\n{RECIPE_HELPERS}\n{recipe}\n\
         if declare -F \"$1\" >/dev/null; then\n  \"$1\"\n\
         elif [ \"$1\" = install ]; then\n  :\n\
         else\n  echo \"the recipe has no verb $1\" >&2\n  exit 2\nfi\n"
    )
}

pub fn shell_word(word: &str) -> String {
    if !word.is_empty()
        && word
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_-./=:,+@%".contains(c))
    {
        word.to_string()
    } else {
        format!("'{}'", word.replace('\'', "'\\''"))
    }
}

fn address_allowed(address: &str, listen_address: &str) -> bool {
    match address.parse::<IpAddr>() {
        Ok(address) => address.is_loopback() || listen_address.parse::<IpAddr>() == Ok(address),
        Err(_) => false,
    }
}

pub fn listening_sockets(ss: &str, ids: &BTreeSet<u32>) -> Vec<(String, String)> {
    let mut sockets = Vec::new();
    for line in ss.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        let (Some(local), Some(process)) = (fields.get(4), fields.get(6..)) else {
            continue;
        };
        let process = process.join(" ");
        let owned = process.split("pid=").skip(1).any(|rest| {
            rest.split(|c: char| !c.is_ascii_digit())
                .next()
                .and_then(|id| id.parse::<u32>().ok())
                .is_some_and(|id| ids.contains(&id))
        });
        if !owned {
            continue;
        }
        let Some((address, port)) = local.rsplit_once(':') else {
            continue;
        };
        let address = address.trim_start_matches('[').trim_end_matches(']');
        let address = address.split('%').next().unwrap_or(address);
        let socket = (address.to_string(), port.to_string());
        if !sockets.contains(&socket) {
            sockets.push(socket);
        }
    }
    sockets
}

pub fn cpu_list(list: &str) -> Result<BTreeSet<u32>> {
    let mut cpus = BTreeSet::new();
    for part in list
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
    {
        let number = |text: &str| -> Result<u32> {
            text.trim()
                .parse()
                .map_err(|_| anyhow!("'{list}' is not a list such as 2,22 or 0-3"))
        };
        match part.split_once('-') {
            Some((first, last)) => cpus.extend(number(first)?..=number(last)?),
            None => {
                cpus.insert(number(part)?);
            }
        }
    }
    Ok(cpus)
}

#[derive(clap::Parser, Debug)]
pub struct StartArgs {
    #[arg(help = "The system file, YAML, with started_by: benchmark")]
    pub system_file: PathBuf,
    #[arg(
        long,
        help = "Start without listing the listening sockets of the system's processes, such as on a machine without ss (macOS); the deployment record says they were not checked"
    )]
    pub skip_listening_socket_check: bool,
}

#[derive(clap::Parser, Debug)]
pub struct StopArgs {
    #[arg(help = "The system file, YAML, with started_by: benchmark")]
    pub system_file: PathBuf,
}

pub fn start_cmd(args: StartArgs) -> Result<()> {
    let system = StartedSystem::read(&args.system_file)?;
    system.start(SocketCheck::from_skip_flag(
        args.skip_listening_socket_check,
    ))?;
    println!("{}", system.record_path.display());
    Ok(())
}

pub fn restart_cmd(args: StartArgs) -> Result<()> {
    let system = StartedSystem::read(&args.system_file)?;
    system.restart(SocketCheck::from_skip_flag(
        args.skip_listening_socket_check,
    ))?;
    println!("{}", system.record_path.display());
    Ok(())
}

pub fn stop_cmd(args: StopArgs) -> Result<()> {
    let system = StartedSystem::read(&args.system_file)?;
    system.stop()?;
    eprintln!("stopped {}", system.path.display());
    Ok(())
}

const MACHINE_PROBE: &str = r#"
if command -v ss >/dev/null 2>&1; then echo "ss yes"; else echo "ss no"; fi
if [ -f /sys/fs/cgroup/cgroup.controllers ]; then echo "cgroup-v2 yes"; else echo "cgroup-v2 no"; fi
if command -v docker >/dev/null 2>&1; then echo "docker $(docker info -f '{{.CgroupDriver}} {{.CgroupVersion}}' 2>&1 | grep -m 1 '[^[:space:]]')"; else echo "docker none"; fi
if command -v systemd-run >/dev/null 2>&1 && systemctl --user show-environment >/dev/null 2>&1; then echo "systemd-run-user yes"; else echo "systemd-run-user no"; fi
echo "lingering $(loginctl show-user "$(id -un)" -p Linger --value 2>/dev/null || echo unknown)"
"#;

pub fn check_cmd(args: StopArgs) -> Result<()> {
    let system = StartedSystem::read(&args.system_file)?;
    let mut missing = Vec::new();
    let mut line = |item: &str, ok: Option<bool>, text: String| {
        let mark = match ok {
            Some(true) => "ok",
            Some(false) => {
                missing.push(item.to_string());
                "missing"
            }
            None => "",
        };
        println!("{item:<20} {mark:<8} {text}");
    };
    if let Some(placement) = &system.file.placement {
        line(
            "listen address",
            Some(true),
            format!("{} (loopback or private)", placement.listen_address),
        );
    }
    let (recipe, script) = system.recipe_script()?;
    let parsed = Command::new("bash")
        .arg("-n")
        .arg("-c")
        .arg(&script)
        .stdin(Stdio::null())
        .output()
        .context("running bash")?;
    line(
        "recipe",
        Some(parsed.status.success()),
        format!(
            "{} {}",
            recipe.display(),
            if parsed.status.success() {
                "parses".to_string()
            } else {
                String::from_utf8_lossy(&parsed.stderr).trim().to_string()
            }
        ),
    );
    let probe = system.machine.output(MACHINE_PROBE)?;
    if !probe.status.success() {
        bail!(
            "cannot reach {}: {}",
            system.machine.name(),
            String::from_utf8_lossy(&probe.stderr).trim()
        );
    }
    let probe = String::from_utf8_lossy(&probe.stdout).into_owned();
    let found = |key: &str| {
        probe
            .lines()
            .find_map(|line| line.strip_prefix(&format!("{key} ")))
            .unwrap_or("unknown")
            .to_string()
    };
    line(
        "ss",
        Some(found("ss") == "yes"),
        "lists the listening sockets of the system's processes after start; without it start needs --skip-listening-socket-check".into(),
    );
    let measured = system.file.cpu_and_memory != Some(CpuAndMemory::NotMeasured);
    line(
        "control groups v2",
        measured.then_some(found("cgroup-v2") == "yes"),
        if measured {
            "the system's CPU and memory are read from its control group".into()
        } else {
            "not needed: cpu_and_memory: not-measured".into()
        },
    );
    let docker = found("docker");
    line(
        "docker",
        None,
        match docker.as_str() {
            "systemd 2" => "on the systemd cgroup driver with control groups v2 (for recipes that run Docker containers)".into(),
            "none" => "not installed (for recipes that run Docker containers)".into(),
            other => format!("{other} (recipes that run Docker containers need the systemd cgroup driver with control groups v2, as \"systemd 2\")"),
        },
    );
    line(
        "systemd-run --user",
        None,
        format!(
            "{} (for recipes that start processes in systemd-run --user scopes)",
            if found("systemd-run-user") == "yes" {
                "available"
            } else {
                "not available"
            }
        ),
    );
    line(
        "lingering",
        None,
        format!(
            "{} (systemd-run --user scopes outlive the login session only with lingering on)",
            found("lingering")
        ),
    );
    let state = system.machine.output(&format!(
        "if [ ! -e {directory} ]; then echo absent; elif [ -f {directory}/{STATE_DIRECTORY_MARKER} ]; then echo made-by-the-benchmark; else echo other; fi",
        directory = shell_word(&system.state_directory.display().to_string())
    ))?;
    let state = String::from_utf8_lossy(&state.stdout).trim().to_string();
    line(
        "state directory",
        Some(state != "other"),
        format!(
            "{} {}",
            system.state_directory.display(),
            match state.as_str() {
                "absent" => "is absent",
                "made-by-the-benchmark" => "was made by the benchmark",
                _ => "exists and was not made by the benchmark: start refuses it",
            }
        ),
    );
    line(
        "deployment record",
        None,
        if system.read_record()?.is_some() {
            format!(
                "{} exists: the system is running",
                system.record_path.display()
            )
        } else {
            "absent: the system is not running".into()
        },
    );
    if !missing.is_empty() {
        bail!("{} lacks: {}", system.machine.name(), missing.join(", "));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_sockets_of_the_systems_processes_are_found_in_ss_output() {
        let ss = "\
tcp   LISTEN 0      4096       127.0.0.1:18428      0.0.0.0:*    users:((\"victoria-metric\",pid=4242,fd=7))
tcp   LISTEN 0      4096         0.0.0.0:22         0.0.0.0:*    users:((\"sshd\",pid=1,fd=3))
tcp   LISTEN 0      4096            [::]:9000          [::]:*    users:((\"server\",pid=4243,fd=3),(\"server\",pid=9,fd=3))
udp   UNCONN 0      0      127.0.0.53%lo:53         0.0.0.0:*    users:((\"systemd-resolve\",pid=4244,fd=13))
tcp   LISTEN 0      4096       127.0.0.1:35133      0.0.0.0:*
";
        let ids: BTreeSet<u32> = [4242, 4243, 4244].into();
        let sockets = listening_sockets(ss, &ids);
        assert_eq!(
            sockets,
            [
                ("127.0.0.1".to_string(), "18428".to_string()),
                ("::".to_string(), "9000".to_string()),
                ("127.0.0.53".to_string(), "53".to_string()),
            ]
        );
        let allowed: Vec<bool> = sockets
            .iter()
            .map(|(address, _)| address_allowed(address, "10.0.0.2"))
            .collect();
        assert_eq!(allowed, [true, false, true]);
        assert!(address_allowed("10.0.0.2", "10.0.0.2"));
        assert!(!address_allowed("10.0.0.3", "10.0.0.2"));
        assert!(!address_allowed("*", "10.0.0.2"));
    }

    #[test]
    fn core_lists_compare_as_sets() {
        assert_eq!(cpu_list("2,22").unwrap(), [2, 22].into());
        assert_eq!(cpu_list("0-2,8").unwrap(), cpu_list("0,1,2,8").unwrap());
        assert!(cpu_list("").unwrap().is_empty());
        assert!(cpu_list("a").is_err());
    }
}
