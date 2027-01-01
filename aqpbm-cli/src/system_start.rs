use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use anyhow::{anyhow, bail, Context, Result};
use aqpbm_core::harness::cgroup::CgroupSource;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::scheduled_report::ComponentStorage;
use crate::system_file::{CpuAndMemory, StartedBy, SystemFile, LOCAL_MACHINE};

pub const TABLE_FILES_DIRECTORY_PLACEHOLDER: &str = "{table_files_directory}";
pub const PLAN_FILE_PLACEHOLDER: &str = "{plan_file}";
pub const DATA_START_PLACEHOLDER: &str = "{data_start_ms}";

pub const RECIPE_HELPERS: &str = include_str!("../../systems/recipes/helpers.sh");
pub const STATE_DIRECTORY_MARKER: &str = ".asapbench-state-directory";
pub const DEPLOYMENT_RECORD: &str = "deployment.json";
pub const DEFAULT_STATE_ROOT: &str = "system-state";

pub const RECIPE_CONTRACT: &str = "\
Start a system whose system file says started_by: benchmark: run its recipe's install and up verbs on placement.machine (local, or an SSH destination), then check it and write its deployment record.

Before the start, placement.listen_address and every address in placement.components must be a loopback (127.0.0.0/8, ::1) or private (10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16) address. After it: the listening sockets of the system's processes (the record's control groups or process ids, listed with ss -ltunp on their machines) and every listening socket on a port of placement.ports (such as a port Docker publishes for a container with a network of its own) are on one of those addresses or a loopback one; the record's control groups are readable (unless the system file says cpu_and_memory: not-measured); the cores, memory node and limits of resources are the ones applied; every field of version equals the one the record reports. If any check fails, the system is stopped and start fails. Interrupted (SIGINT, SIGTERM) or failing, start and run stop every system they started.

The recipe is a bash file that defines one shell function per verb: install (optional; makes up possible, such as pulling an image or building a binary, into the install directory; does nothing when what it installs is there), up (starts the system from an empty state directory and writes the deployment record), restart (optional; restarts it, either keeping its data or deleting it, and writes the record again; reach and cpu_and_memory must not change), storage (optional; system-bench run calls it after a scheduled run: it writes storage.json in the state directory, a list of component, disk_read_bytes, disk_written_bytes and stored_bytes, each null when not known, and leaves the system stopped with its data), down (stops it). It runs with set -euo pipefail after the shared helpers of systems/recipes/helpers.sh, which define server_flags (an array), json_string, refuse_setting, require_own_state_directory, new_state_directory, existing_state_directory, thread_siblings, seconds_setting, true_or_false, memory_bytes, container_resource_arguments, container_disk_limit_arguments, container_cgroup, require_memory_limit, wait_until, stop_keeping_data, measure_storage, with_default_flags, refuse_flags and container_json_fields. A system the adapter starts (started_by: adapter) may name a recipe with an install verb only, and settings for it: asapbench system-bench install runs it, and so does system-bench run before the first arm on the system; the system file's options name what it installed with {install_directory}.

Settings reach the recipe as environment variables:
  ASAPBENCH_SYSTEM_NAME              the system file's name without extension
  ASAPBENCH_SYSTEM_FILE              the system file
  ASAPBENCH_MACHINE                  placement.machine
  ASAPBENCH_LISTEN_ADDRESS           placement.listen_address
  ASAPBENCH_PORT_<NAME>              placement.ports.<name>, such as ASAPBENCH_PORT_HTTP
  ASAPBENCH_COMPONENTS               placement.components, one per line, for a system of several processes the recipe places itself
  ASAPBENCH_STATE_DIRECTORY          placement.state_directory, default system-state/<system file name> in the current directory (on an SSH machine, in its login directory)
  ASAPBENCH_STATE_DIRECTORY_MARKER   the file that marks a state directory the benchmark made
  ASAPBENCH_DEPLOYMENT_RECORD        where up and restart write the record: <state directory>/deployment.json
  ASAPBENCH_INSTALL_DIRECTORY        install_directory, default system-install/<system file name> in the current directory (on an SSH machine, in its login directory)
  ASAPBENCH_VERSION_<KEY>            version.<key>, such as ASAPBENCH_VERSION_IMAGE
  ASAPBENCH_SERVER_FLAGS             flags, one per line; {plan_file} and {data_start_ms} in a flag are replaced as in a setting, and without a value the flag is left out
  ASAPBENCH_CORES                    resources.cores
  ASAPBENCH_MEMORY_NODE              resources.memory_node
  ASAPBENCH_MEMORY_LIMIT             resources.memory_limit
  ASAPBENCH_DISK_READ_LIMIT          resources.disk_read_limit, in bytes per second
  ASAPBENCH_DISK_WRITE_LIMIT         resources.disk_write_limit, in bytes per second
  ASAPBENCH_MOUNT_<NAME>             mounts.<name>; {table_files_directory} in it is --table-files-directory, or the comparison's table_files_directory in system-bench run, and without one the mount is left out
  ASAPBENCH_SETTING_<NAME>           settings.<name>, a setting of the recipe, such as ASAPBENCH_SETTING_DATABASE; {plan_file} in it is --plan-file, or in system-bench run the plan the arm's plan source made for the workload; {data_start_ms} in it is --data-start-ms, or in system-bench run the time, in milliseconds, at which the workload's data starts; without one the setting is left out
A setting the system file leaves out is not set.

The deployment record (JSON) the recipe writes: reach (how the benchmark talks to the system, by the adapter's option names without the system's prefix, such as url), cpu_and_memory ({\"cgroup\": {\"directory\": ...}} or {\"process\": {\"id\": ...}}), or for a system of several processes components (a list of name, machine and cgroup_directory), version (what the running system reports, with the keys of the system file's version), resources (cores, memory_node, memory_limit, disk_read_limit and disk_write_limit as applied, and what else describes the machine), state_directory. The benchmark adds system_file, recipe, machine, state_directory_marker, listening_sockets, listening_sockets_checked, and the restart (when the recipe has a restart verb) and stop command lines. Measuring commands given the system file read the record for reach, cpu_and_memory and the restart command.";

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
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub components: Vec<ComponentRecord>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ComponentRecord {
    pub name: String,
    pub machine: String,
    pub cgroup_directory: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Machine {
    Local,
    Ssh(String),
}

fn size_bytes(text: &str) -> Result<u64> {
    let lower = text.to_ascii_lowercase();
    let digits = lower.trim_end_matches(|c: char| !c.is_ascii_digit());
    let power = match &lower[digits.len()..] {
        "" | "b" => 0,
        "k" | "kb" | "kib" => 10,
        "m" | "mb" | "mib" => 20,
        "g" | "gb" | "gib" => 30,
        "t" | "tb" | "tib" => 40,
        _ => bail!("'{text}' is not a size such as 8g"),
    };
    digits
        .parse::<u64>()
        .ok()
        .and_then(|number| number.checked_mul(1 << power))
        .ok_or_else(|| anyhow!("'{text}' is not a size such as 8g"))
}

fn ssh_options() -> [String; 4] {
    let seconds = aqpbm_core::settings::settings().ssh_start_connect_timeout_seconds;
    [
        "-o".to_string(),
        "BatchMode=yes".to_string(),
        "-o".to_string(),
        format!("ConnectTimeout={seconds}"),
    ]
}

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
                    .args(ssh_options())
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

#[derive(Clone)]
pub struct StartedSystem {
    pub path: PathBuf,
    pub file: SystemFile,
    pub name: String,
    pub machine: Machine,
    pub state_directory: PathBuf,
    pub record_path: PathBuf,
    pub table_files_directory: Option<PathBuf>,
    pub plan_file: Option<PathBuf>,
    pub data_start_ms: Option<i64>,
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
        StartedSystem::with_recipe(path, file)
    }

    pub fn installed(path: &Path, file: SystemFile) -> Result<StartedSystem> {
        if file.recipe.is_none() {
            bail!(
                "system file {}: no recipe installs this system",
                path.display()
            );
        }
        StartedSystem::with_recipe(path, file)
    }

    fn with_recipe(path: &Path, file: SystemFile) -> Result<StartedSystem> {
        let placement = match file.started_by {
            StartedBy::Benchmark => file
                .placement
                .clone()
                .ok_or_else(|| anyhow!("system file {}: no placement", path.display()))?,
            _ => crate::system_file::Placement {
                machine: LOCAL_MACHINE.to_string(),
                listen_address: String::new(),
                ports: BTreeMap::new(),
                state_directory: None,
                components: Vec::new(),
            },
        };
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
            table_files_directory: None,
            plan_file: None,
            data_start_ms: None,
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
                "system file {}: the benchmark starts this system, and it is not running: no deployment record at {} on {}; start it with: asapbench system-bench start {}",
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
            (
                "ASAPBENCH_SERVER_FLAGS".to_string(),
                file.flags
                    .iter()
                    .filter_map(|flag| self.filled(flag))
                    .collect::<Vec<_>>()
                    .join("\n"),
            ),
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
            if !placement.components.is_empty() {
                environment.push((
                    "ASAPBENCH_COMPONENTS".to_string(),
                    placement.components.join("\n"),
                ));
            }
        }
        if let Some(directory) = &file.install_directory {
            environment.push((
                "ASAPBENCH_INSTALL_DIRECTORY".to_string(),
                directory.display().to_string(),
            ));
        }
        for (name, value) in &file.settings {
            let Some(value) = self.filled(value) else {
                continue;
            };
            environment.push((format!("ASAPBENCH_SETTING_{}", name.to_uppercase()), value));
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
            ("ASAPBENCH_DISK_READ_LIMIT", &file.resources.disk_read_limit),
            (
                "ASAPBENCH_DISK_WRITE_LIMIT",
                &file.resources.disk_write_limit,
            ),
        ] {
            if let Some(value) = value {
                environment.push((name.to_string(), value.clone()));
            }
        }
        for (name, directory) in &file.mounts {
            let Some(directory) = self.mount(directory) else {
                continue;
            };
            let directory = match self.machine {
                Machine::Local => std::path::absolute(&directory).unwrap_or(directory),
                Machine::Ssh(_) => directory,
            };
            environment.push((
                format!("ASAPBENCH_MOUNT_{}", name.to_uppercase()),
                directory.display().to_string(),
            ));
        }
        environment
    }

    fn mount(&self, directory: &Path) -> Option<PathBuf> {
        let text = directory.display().to_string();
        if !text.contains(TABLE_FILES_DIRECTORY_PLACEHOLDER) {
            return Some(directory.to_path_buf());
        }
        self.table_files_directory.as_ref().map(|table_files| {
            PathBuf::from(text.replace(
                TABLE_FILES_DIRECTORY_PLACEHOLDER,
                &table_files.display().to_string(),
            ))
        })
    }

    fn filled(&self, value: &str) -> Option<String> {
        let mut text = value.to_string();
        for (placeholder, given) in [
            (
                PLAN_FILE_PLACEHOLDER,
                self.plan_file
                    .as_ref()
                    .map(|plan| plan.display().to_string()),
            ),
            (
                DATA_START_PLACEHOLDER,
                self.data_start_ms.map(|ms| ms.to_string()),
            ),
        ] {
            if text.contains(placeholder) {
                text = text.replace(placeholder, &given?);
            }
        }
        Some(text)
    }

    fn left_out_because(&self, value: &str) -> Option<&'static str> {
        if value.contains(PLAN_FILE_PLACEHOLDER) && self.plan_file.is_none() {
            Some("no plan file was given")
        } else if value.contains(DATA_START_PLACEHOLDER) && self.data_start_ms.is_none() {
            Some("no data start was given")
        } else {
            None
        }
    }

    pub fn takes_plan_file(&self) -> bool {
        self.file.takes_plan_file()
    }

    fn defines_verb(&self, verb: &str) -> Result<bool> {
        let (_, text) = self.recipe_text()?;
        Ok(defines_verb(&text, verb))
    }

    fn recipe_text(&self) -> Result<(PathBuf, String)> {
        let recipe = self.recipe()?;
        let text = std::fs::read_to_string(&recipe)
            .with_context(|| format!("reading the recipe {}", recipe.display()))?;
        Ok((recipe, text))
    }

    pub fn recipe_script(&self) -> Result<(PathBuf, String)> {
        let (recipe, text) = self.recipe_text()?;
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
                    .args(ssh_options())
                    .arg("--")
                    .arg(destination)
                    .arg(line);
                command
            }
        };
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut command, 0);
        let mut child = command
            .stdin(Stdio::null())
            .stdout(std::io::stderr())
            .spawn()
            .with_context(|| format!("running the recipe {}", recipe.display()))?;
        started::recipe_running(child.id());
        let status = child.wait();
        started::recipe_running(0);
        let status = status.with_context(|| format!("running the recipe {}", recipe.display()))?;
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
        let program = std::env::current_exe().context("finding asapbench")?;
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
                "system file {}: the system is running, its deployment record {} exists on {}; stop it first: asapbench system-bench stop {}",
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
        for (name, directory) in &self.file.mounts {
            if self.mount(directory).is_none() {
                eprintln!(
                    "mounts.{name} ({}) is left out: no table files directory was given",
                    directory.display()
                );
            }
        }
        if self.plan_file.is_some() && !matches!(self.machine, Machine::Local) {
            bail!(
                "system file {}: the plan file is a path on this machine, and the system starts on {}; a plan reaches only a system on placement.machine local",
                self.path.display(),
                self.machine.name()
            );
        }
        for (name, value) in &self.file.settings {
            if let Some(reason) = self.left_out_because(value) {
                eprintln!("settings.{name} ({value}) is left out: {reason}");
            }
        }
        for flag in &self.file.flags {
            if let Some(reason) = self.left_out_because(flag) {
                eprintln!("the flag {flag} is left out: {reason}");
            }
        }
        self.run_recipe("install")?;
        started::add(self);
        match self
            .run_recipe("up")
            .and_then(|()| self.finish(None, sockets))
        {
            Ok(record) => Ok(record),
            Err(error) => Err(self.stop_after(error)),
        }
    }

    pub fn install(&self) -> Result<()> {
        self.run_recipe("install")
    }

    pub fn keep_running(&self) {
        started::remove(self);
    }

    pub fn restart(&self, sockets: SocketCheck) -> Result<DeploymentRecord> {
        let before = self.running_record()?;
        if !self.defines_verb("restart")? {
            bail!(
                "system file {}: its recipe has no restart verb; stop and start it instead",
                self.path.display()
            );
        }
        self.run_recipe("restart")?;
        self.finish(Some(&before), sockets)
            .map_err(|error| self.stop_after(error))
    }

    /// What each component wrote to and keeps on disk. Afterwards the system
    /// is stopped and its data kept. `None`: its recipe has no storage verb.
    pub fn measure_storage(&self) -> Result<Option<Vec<ComponentStorage>>> {
        if !self.defines_verb("storage")? {
            return Ok(None);
        }
        self.run_recipe("storage")?;
        let path = self.state_directory.join("storage.json");
        let text = self.machine.read_file(&path)?.ok_or_else(|| {
            anyhow!(
                "storage of the recipe wrote no {} on {}",
                path.display(),
                self.machine.name()
            )
        })?;
        serde_json::from_str(&text)
            .with_context(|| format!("parsing {}", path.display()))
            .map(Some)
    }

    pub fn stop(&self) -> Result<()> {
        self.run_recipe("down")?;
        self.machine.remove_file(&self.record_path)?;
        started::remove(self);
        Ok(())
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
        record.restart = if self.defines_verb("restart")? {
            self.command_line("restart", sockets)?
        } else {
            String::new()
        };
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

    fn cgroup_process_ids(machine: &Machine, directory: &Path) -> Result<BTreeSet<u32>> {
        let output = machine.output(&format!(
            "find {} -name cgroup.procs -exec cat {{}} +",
            shell_word(&directory.display().to_string())
        ))?;
        if !output.status.success() {
            bail!(
                "listing the processes of {} on {}: {}",
                directory.display(),
                machine.name(),
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Ok(String::from_utf8_lossy(&output.stdout)
            .split_whitespace()
            .filter_map(|id| id.parse().ok())
            .collect())
    }

    fn process_ids(&self, record: &DeploymentRecord) -> Result<Vec<(Machine, BTreeSet<u32>)>> {
        let mut machines: Vec<(Machine, BTreeSet<u32>)> = Vec::new();
        for component in &record.components {
            let machine = Machine::new(&component.machine);
            let ids = StartedSystem::cgroup_process_ids(&machine, &component.cgroup_directory)?;
            match machines.iter_mut().find(|(known, _)| *known == machine) {
                Some((_, known)) => known.extend(ids),
                None => machines.push((machine, ids)),
            }
        }
        let ids = match &record.cpu_and_memory {
            Some(CpuAndMemory::Cgroup { directory, .. }) => {
                StartedSystem::cgroup_process_ids(&self.machine, directory)?
            }
            Some(CpuAndMemory::Process { id }) => id.ids().into_iter().collect(),
            _ => BTreeSet::new(),
        };
        if !ids.is_empty() || machines.is_empty() {
            machines.insert(0, (self.machine.clone(), ids));
        }
        Ok(machines)
    }

    fn check_listening_sockets(&self, record: &DeploymentRecord) -> Result<Vec<String>> {
        let machines = self.process_ids(record)?;
        let ports: BTreeSet<String> = self
            .file
            .placement
            .iter()
            .flat_map(|placement| placement.ports.values())
            .map(|port| port.to_string())
            .collect();
        if machines.iter().all(|(_, ids)| ids.is_empty()) && ports.is_empty() {
            bail!(
                "no process of the system is known, so its listening sockets cannot be listed: the deployment record names no control group or process ids with processes in them; give --skip-listening-socket-check to start without the check"
            );
        }
        let mut sockets = Vec::new();
        for (machine, ids) in &machines {
            let output = machine.output("ss -H -l -n -t -u -p")?;
            if !output.status.success() {
                bail!(
                    "ss on {}: {}",
                    machine.name(),
                    String::from_utf8_lossy(&output.stderr).trim()
                );
            }
            let on_ports = if *machine == self.machine {
                &ports
            } else {
                &BTreeSet::new()
            };
            for (address, port) in
                listening_sockets(&String::from_utf8_lossy(&output.stdout), ids, on_ports)
            {
                sockets.push((machine.name().to_string(), address, port));
            }
        }
        if sockets.is_empty() {
            bail!(
                "ss shows no listening socket of the system's processes {:?} nor on its ports {ports:?}; ss shows the processes of another user only to root: run asapbench as the user the system runs as, or as root, or give --skip-listening-socket-check to start without the check",
                machines.iter().map(|(_, ids)| ids).collect::<Vec<_>>()
            );
        }
        let placement = self.file.placement.as_ref();
        let listen_address = placement
            .map(|placement| placement.listen_address.as_str())
            .unwrap_or_default();
        let mut allowed = vec![listen_address.to_string()];
        allowed.extend(self.file.component_addresses());
        let shown = |machine: &str, address: &str, port: &str| {
            if machine == self.machine.name() {
                format!("{address}:{port}")
            } else {
                format!("{machine} {address}:{port}")
            }
        };
        let refused: Vec<String> = sockets
            .iter()
            .filter(|(_, address, _)| {
                !allowed
                    .iter()
                    .any(|listen_address| address_allowed(address, listen_address))
            })
            .map(|(machine, address, port)| shown(machine, address, port))
            .collect();
        if !refused.is_empty() {
            bail!(
                "the system listens on {}, which is neither placement.listen_address {listen_address}, an address of placement.components, nor a loopback address",
                refused.join(", ")
            );
        }
        Ok(sockets
            .iter()
            .map(|(machine, address, port)| shown(machine, address, port))
            .collect())
    }

    fn check_cpu_and_memory(&self, record: &DeploymentRecord) -> Result<()> {
        if self.file.cpu_and_memory == Some(CpuAndMemory::NotMeasured) {
            return Ok(());
        }
        let advice = "write cpu_and_memory: not-measured in the system file to run without them";
        let readable = |source: CgroupSource, directory: &Path| {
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
        };
        match &record.cpu_and_memory {
            Some(CpuAndMemory::Cgroup {
                directory,
                ssh_destination,
            }) => readable(
                self.machine
                    .cgroup_source(directory, ssh_destination.as_deref()),
                directory,
            ),
            Some(CpuAndMemory::Process { .. }) => {
                let ids: BTreeSet<u32> = self
                    .process_ids(record)?
                    .into_iter()
                    .flat_map(|(_, ids)| ids)
                    .collect();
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
            None if !record.components.is_empty() => {
                for component in &record.components {
                    readable(
                        Machine::new(&component.machine)
                            .cgroup_source(&component.cgroup_directory, None),
                        &component.cgroup_directory,
                    )
                    .with_context(|| format!("component {}", component.name))?;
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
        for (key, limit) in [
            ("memory_limit", &resources.memory_limit),
            ("disk_read_limit", &resources.disk_read_limit),
            ("disk_write_limit", &resources.disk_write_limit),
        ] {
            let Some(limit) = limit else {
                continue;
            };
            let applied = applied(key).unwrap_or_default();
            if size_bytes(limit)? != size_bytes(&applied).unwrap_or(0) {
                bail!(
                    "resources.{key}: the system file says {limit}, the recipe applied '{applied}'"
                );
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

pub fn defines_verb(recipe: &str, verb: &str) -> bool {
    recipe.lines().any(|line| {
        let line = line.trim_start();
        match line.strip_prefix("function ") {
            Some(rest) => rest
                .trim_start()
                .strip_prefix(verb)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with([' ', '\t', '(', '{'])),
            None => line
                .strip_prefix(verb)
                .is_some_and(|rest| rest.trim_start().starts_with("()")),
        }
    })
}

pub fn listening_sockets(
    ss: &str,
    ids: &BTreeSet<u32>,
    ports: &BTreeSet<String>,
) -> Vec<(String, String)> {
    let mut sockets = Vec::new();
    for line in ss.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        let Some(local) = fields.get(4) else {
            continue;
        };
        let process = fields.get(6..).unwrap_or_default().join(" ");
        let owned = process.split("pid=").skip(1).any(|rest| {
            rest.split(|c: char| !c.is_ascii_digit())
                .next()
                .and_then(|id| id.parse::<u32>().ok())
                .is_some_and(|id| ids.contains(&id))
        });
        let Some((address, port)) = local.rsplit_once(':') else {
            continue;
        };
        if !owned && !ports.contains(port) {
            continue;
        }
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
    #[arg(
        long,
        help = "The directory that holds each table's source file, for example /data/clickbench: it replaces {table_files_directory} in the system file's mounts; without it such a mount is left out"
    )]
    pub table_files_directory: Option<PathBuf>,
    #[arg(
        long,
        help = "The plan the system starts with, for example a plan file of ASAPQuery-backend's control_plane: it replaces {plan_file} in the system file's settings and flags; without it such a setting or flag is left out"
    )]
    pub plan_file: Option<PathBuf>,
    #[arg(
        long,
        value_name = "MILLISECONDS",
        allow_hyphen_values = true,
        help = "The time, in milliseconds, at which the workload's data starts, for example for ASAPQuery-backend's data plane to answer the first window: it replaces {data_start_ms} in the system file's settings and flags; without it such a setting or flag is left out"
    )]
    pub data_start_ms: Option<i64>,
    #[arg(
        long,
        value_name = "FLAG",
        allow_hyphen_values = true,
        help = "Repeatable; one more flag after the system file's flags, for this start only, such as --server-flag=--stream-start-ms=0"
    )]
    pub server_flag: Vec<String>,
}

#[derive(clap::Parser, Debug)]
pub struct InstallArgs {
    #[arg(
        help = "The system file, YAML, with a recipe (started_by: benchmark, or started_by: adapter)"
    )]
    pub system_file: PathBuf,
}

#[derive(clap::Parser, Debug)]
pub struct StopArgs {
    #[arg(help = "The system file, YAML, with started_by: benchmark")]
    pub system_file: PathBuf,
}

pub fn start_cmd(args: StartArgs) -> Result<()> {
    stop_started_systems_when_interrupted();
    let mut system = StartedSystem::read(&args.system_file)?;
    system.table_files_directory = args
        .table_files_directory
        .map(std::path::absolute)
        .transpose()?;
    system.plan_file = args.plan_file.map(std::path::absolute).transpose()?;
    system.data_start_ms = args.data_start_ms;
    if let Some(flag) = args.server_flag.iter().find(|flag| flag.contains('\n')) {
        bail!("--server-flag {flag:?} holds a line break");
    }
    system.file.flags.extend(args.server_flag);
    let started = system.start(SocketCheck::from_skip_flag(
        args.skip_listening_socket_check,
    ));
    wait_when_interrupted();
    started?;
    system.keep_running();
    println!("{}", system.record_path.display());
    Ok(())
}

pub fn install_cmd(args: InstallArgs) -> Result<()> {
    let system = StartedSystem::installed(&args.system_file, SystemFile::read(&args.system_file)?)?;
    system.install()?;
    if let Some(directory) = &system.file.install_directory {
        println!("{}", directory.display());
    }
    Ok(())
}

pub fn stop_started_systems_when_interrupted() {
    started::stop_when_interrupted();
}

pub fn wait_when_interrupted() {
    started::wait_when_interrupted();
}

mod started {
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::sync::{Mutex, Once};

    use super::StartedSystem;

    static STARTED: Mutex<Vec<StartedSystem>> = Mutex::new(Vec::new());
    static RECIPE: AtomicU32 = AtomicU32::new(0);
    static INTERRUPTED: AtomicBool = AtomicBool::new(false);
    static INSTALL: Once = Once::new();

    pub(super) fn wait_when_interrupted() {
        while INTERRUPTED.load(Ordering::SeqCst) {
            std::thread::sleep(std::time::Duration::from_secs(1));
        }
    }

    pub(super) fn recipe_running(id: u32) {
        RECIPE.store(id, Ordering::SeqCst);
    }

    pub(super) fn add(system: &StartedSystem) {
        let mut started = STARTED
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !started.iter().any(|known| known.path == system.path) {
            started.push(system.clone());
        }
    }

    pub(super) fn remove(system: &StartedSystem) {
        STARTED
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .retain(|known| known.path != system.path);
    }

    fn stop_all(reason: &str) {
        let started = std::mem::take(
            &mut *STARTED
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        );
        for system in started.iter().rev() {
            eprintln!("{reason}: stopping {}", system.path.display());
            if let Err(error) = system
                .run_recipe("down")
                .and_then(|()| system.machine.remove_file(&system.record_path))
            {
                eprintln!("stopping {} failed: {error:#}", system.path.display());
            }
        }
    }

    pub(super) fn stop_when_interrupted() {
        INSTALL.call_once(|| {
            let previous_hook = std::panic::take_hook();
            std::panic::set_hook(Box::new(move |info| {
                stop_all("panicked");
                previous_hook(info);
            }));
            #[cfg(unix)]
            wait_for_signals();
        });
    }

    #[cfg(unix)]
    static WAKE: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

    #[cfg(unix)]
    extern "C" fn on_signal(signal: libc::c_int) {
        let byte = signal as u8;
        unsafe {
            libc::write(WAKE.load(Ordering::SeqCst), (&byte as *const u8).cast(), 1);
        }
    }

    #[cfg(unix)]
    fn wait_for_signals() {
        let mut ends = [0 as libc::c_int; 2];
        if unsafe { libc::pipe(ends.as_mut_ptr()) } != 0 {
            return;
        }
        for end in ends {
            unsafe {
                libc::fcntl(end, libc::F_SETFD, libc::FD_CLOEXEC);
            }
        }
        WAKE.store(ends[1], Ordering::SeqCst);
        std::thread::spawn(move || {
            let mut byte = 0u8;
            while unsafe { libc::read(ends[0], (&mut byte as *mut u8).cast(), 1) } != 1 {}
            let signal = libc::c_int::from(byte);
            INTERRUPTED.store(true, Ordering::SeqCst);
            let recipe = RECIPE.swap(0, Ordering::SeqCst);
            if recipe != 0 {
                unsafe {
                    libc::kill(-(recipe as libc::pid_t), libc::SIGTERM);
                }
            }
            stop_all("interrupted");
            unsafe {
                libc::signal(signal, libc::SIG_DFL);
                libc::raise(signal);
            }
            std::process::exit(128 + signal);
        });
        let handler = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
        for signal in [libc::SIGINT, libc::SIGTERM] {
            unsafe {
                libc::signal(signal, handler);
            }
        }
    }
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
            "systemd 2" | "cgroupfs 2" => "with control groups v2 (for recipes that run Docker containers)".into(),
            "none" => "not installed (for recipes that run Docker containers)".into(),
            other => format!("{other} (recipes that run Docker containers need control groups v2, as \"systemd 2\")"),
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
    fn memory_limits_are_compared_in_bytes() {
        for (text, bytes) in [
            ("8g", 8 << 30),
            ("8GiB", 8 << 30),
            ("512m", 512 << 20),
            ("8589934592", 8 << 30),
        ] {
            assert_eq!(size_bytes(text).unwrap(), bytes, "{text}");
        }
        for text in ["", "g", "8x", "max", "99999999999t"] {
            assert!(size_bytes(text).is_err(), "{text}");
        }
    }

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
        let sockets = listening_sockets(ss, &ids, &BTreeSet::new());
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
        assert_eq!(
            listening_sockets(ss, &BTreeSet::new(), &["35133".to_string()].into()),
            [("127.0.0.1".to_string(), "35133".to_string())]
        );
    }

    #[test]
    fn a_recipe_defines_a_verb_by_a_shell_function() {
        let recipe = "up() {\n  :\n}\nfunction down {\n  :\n}\n  restart () { :; }\n# install() is not here\n";
        assert!(defines_verb(recipe, "up"));
        assert!(defines_verb(recipe, "down"));
        assert!(defines_verb(recipe, "restart"));
        assert!(!defines_verb(recipe, "install"));
        assert!(!defines_verb("upgrade() { :; }", "up"));
    }

    #[test]
    fn core_lists_compare_as_sets() {
        assert_eq!(cpu_list("2,22").unwrap(), [2, 22].into());
        assert_eq!(cpu_list("0-2,8").unwrap(), cpu_list("0,1,2,8").unwrap());
        assert!(cpu_list("").unwrap().is_empty());
        assert!(cpu_list("a").is_err());
    }
}
