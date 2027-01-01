use std::collections::BTreeMap;
use std::ffi::OsString;
use std::net::IpAddr;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context, Result};
use aqpbm_core::harness::schedule::CallGraph;
use clap::{ArgMatches, Command, CommandFactory, FromArgMatches};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use system_bench::engines_external::server_cgroup::NOT_MEASURED;
use system_bench::registry::{
    self, with_system_options, Measurement, OneShotQueries, PeriodicQueries, WriteThroughput,
    SYSTEMS,
};

use crate::cli::Cli;
use crate::system_start::{DeploymentRecord, StartedSystem};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SystemFile {
    pub adapter: String,
    pub started_by: StartedBy,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub reach: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_and_memory: Option<CpuAndMemory>,
    /// How a profiler finds the callers of a function of this system, for
    /// `system-bench run --flame-graphs`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_graph: Option<CallGraph>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub options: BTreeMap<String, Value>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub version: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recipe: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub flags: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placement: Option<Placement>,
    #[serde(default, skip_serializing_if = "Resources::is_empty")]
    pub resources: Resources,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub mounts: BTreeMap<String, PathBuf>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub settings: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install_directory: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum StartedBy {
    Benchmark,
    SomeoneElse,
    Adapter,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Placement {
    #[serde(default = "local_machine")]
    pub machine: String,
    pub listen_address: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub ports: BTreeMap<String, u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_directory: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub components: Vec<String>,
}

pub const LOCAL_MACHINE: &str = "local";
pub const DEFAULT_INSTALL_ROOT: &str = "system-install";
pub const INSTALL_DIRECTORY_PLACEHOLDER: &str = "{install_directory}";

fn local_machine() -> String {
    LOCAL_MACHINE.to_string()
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Resources {
    #[serde(
        default,
        deserialize_with = "text_or_number",
        skip_serializing_if = "Option::is_none"
    )]
    pub cores: Option<String>,
    #[serde(
        default,
        deserialize_with = "text_or_number",
        skip_serializing_if = "Option::is_none"
    )]
    pub memory_node: Option<String>,
    #[serde(
        default,
        deserialize_with = "text_or_number",
        skip_serializing_if = "Option::is_none"
    )]
    pub memory_limit: Option<String>,
    /// Bytes per second the system may read from the disk that holds its
    /// data, such as 50m.
    #[serde(
        default,
        deserialize_with = "text_or_number",
        skip_serializing_if = "Option::is_none"
    )]
    pub disk_read_limit: Option<String>,
    /// The same for writes.
    #[serde(
        default,
        deserialize_with = "text_or_number",
        skip_serializing_if = "Option::is_none"
    )]
    pub disk_write_limit: Option<String>,
}

impl Resources {
    fn is_empty(&self) -> bool {
        self == &Resources::default()
    }
}

fn text_or_number<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    match Option::<Value>::deserialize(deserializer)? {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text)),
        Some(Value::Number(number)) => Ok(Some(number.to_string())),
        Some(other) => Err(serde::de::Error::custom(format!(
            "expected a string or a number, found {other}"
        ))),
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub enum CpuAndMemory {
    Cgroup {
        directory: PathBuf,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ssh_destination: Option<String>,
    },
    Process {
        id: ProcessIds,
    },
    ChildProcesses,
    NotMeasured,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ProcessIds {
    One(u32),
    Several(Vec<u32>),
}

impl ProcessIds {
    pub fn ids(&self) -> Vec<u32> {
        match self {
            ProcessIds::One(id) => vec![*id],
            ProcessIds::Several(ids) => ids.clone(),
        }
    }
}

pub fn is_system_file(system: &str) -> bool {
    system.ends_with(".yaml") || system.ends_with(".yml") || system.contains(['/', '\\'])
}

pub fn listen_address_allowed(address: &str) -> bool {
    match address.parse::<IpAddr>() {
        Ok(IpAddr::V4(address)) => address.is_loopback() || address.is_private(),
        Ok(IpAddr::V6(address)) => address.is_loopback(),
        Err(_) => false,
    }
}

fn setting_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

impl SystemFile {
    pub fn read(path: &Path) -> Result<SystemFile> {
        let text =
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let mut file =
            SystemFile::parse(&text).with_context(|| format!("system file {}", path.display()))?;
        if file.recipe.is_some() {
            let directory = file.install_directory.take().unwrap_or_else(|| {
                Path::new(DEFAULT_INSTALL_ROOT).join(
                    path.file_stem()
                        .map(|stem| stem.to_string_lossy().into_owned())
                        .unwrap_or_default(),
                )
            });
            let local = file
                .placement
                .as_ref()
                .is_none_or(|placement| placement.machine == LOCAL_MACHINE);
            file.install_directory = Some(if local {
                std::path::absolute(&directory)?
            } else {
                directory
            });
        }
        Ok(file)
    }

    pub fn parse(text: &str) -> Result<SystemFile> {
        let value: Value = serde_norway::from_str(text)?;
        let file: SystemFile = serde_json::from_value(value)?;
        if registry::SYSTEMS
            .iter()
            .all(|system| system.name != file.adapter)
        {
            bail!(
                "adapter '{}' is not a system; known systems: {}",
                file.adapter,
                SYSTEMS
                    .iter()
                    .map(|system| system.name)
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
        match (file.started_by, &file.cpu_and_memory) {
            (StartedBy::SomeoneElse, Some(CpuAndMemory::ChildProcesses)) => bail!(
                "cpu_and_memory: child-processes is for a system the adapter starts (started_by: adapter)"
            ),
            (StartedBy::SomeoneElse, _) if file.reach.is_empty() => {
                bail!("a system someone else started needs reach: how the benchmark talks to it")
            }
            _ => {}
        }
        if file.started_by == StartedBy::Benchmark {
            file.check_started_by_benchmark()?;
        } else {
            let started = [
                ("flags", !file.flags.is_empty()),
                ("placement", file.placement.is_some()),
                ("resources", !file.resources.is_empty()),
                ("mounts", !file.mounts.is_empty()),
                (
                    "settings",
                    !file.settings.is_empty()
                        && !(file.started_by == StartedBy::Adapter && file.recipe.is_some()),
                ),
            ];
            if let Some(field) = started
                .into_iter()
                .find_map(|(field, given)| given.then_some(field))
            {
                bail!("{field}: only a system the benchmark starts (started_by: benchmark) has it");
            }
            let installed = [
                ("version", !file.version.is_empty()),
                ("recipe", file.recipe.is_some()),
                ("install_directory", file.install_directory.is_some()),
            ];
            if let Some(field) = installed
                .into_iter()
                .filter(|_| file.started_by == StartedBy::SomeoneElse)
                .find_map(|(field, given)| given.then_some(field))
            {
                bail!("{field}: only a system the benchmark starts (started_by: benchmark) or one the adapter starts from what a recipe installs (started_by: adapter) has it");
            }
            if file.recipe.is_some() && file.version.is_empty() {
                bail!("a system a recipe installs needs version: what its install verb installs, such as {{release: v1.3.1}}");
            }
            if file.recipe.is_none() && file.install_directory.is_some() {
                bail!("install_directory: only a system a recipe installs has it");
            }
        }
        Ok(file)
    }

    fn check_started_by_benchmark(&self) -> Result<()> {
        if self.recipe.is_none() {
            bail!("a system the benchmark starts needs recipe: the shell file with its verbs install, up, restart and down");
        }
        if self.version.is_empty() {
            bail!("a system the benchmark starts needs version: what must be running, such as {{image: <image>@sha256:<digest>}}");
        }
        if !self.reach.is_empty() {
            bail!("reach: the deployment record of a system the benchmark starts says how to reach it");
        }
        if matches!(
            self.cpu_and_memory,
            Some(
                CpuAndMemory::Cgroup { .. }
                    | CpuAndMemory::Process { .. }
                    | CpuAndMemory::ChildProcesses
            )
        ) {
            bail!("cpu_and_memory: the deployment record of a system the benchmark starts says where its CPU and memory are read; the system file may only say not-measured");
        }
        let Some(placement) = &self.placement else {
            bail!("a system the benchmark starts needs placement: {{machine: local, listen_address: 127.0.0.1, ports: {{...}}}}");
        };
        if !listen_address_allowed(&placement.listen_address) {
            bail!(
                "placement.listen_address {}: refused, a system the benchmark starts listens on a loopback (127.0.0.0/8, ::1) or private (10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16) address, never on every interface or a public one",
                placement.listen_address
            );
        }
        if placement.machine.is_empty() {
            bail!("placement.machine: local or an SSH destination");
        }
        for (what, names) in [
            ("version", self.version.keys().collect::<Vec<_>>()),
            ("placement.ports", placement.ports.keys().collect()),
            ("mounts", self.mounts.keys().collect()),
            ("settings", self.settings.keys().collect()),
        ] {
            if let Some(name) = names.into_iter().find(|name| !setting_name(name)) {
                bail!("{what}.{name}: a name is lowercase letters, digits and '_', as it names an environment variable of the recipe");
            }
        }
        if let Some(flag) = self.flags.iter().find(|flag| flag.contains('\n')) {
            bail!("flags: {flag:?} holds a line break");
        }
        for component in &placement.components {
            if component.contains('\n') {
                bail!("placement.components: {component:?} holds a line break");
            }
            if let Some(address) = component
                .split_whitespace()
                .find(|word| word.parse::<IpAddr>().is_ok() && !listen_address_allowed(word))
            {
                bail!(
                    "placement.components: {component:?}: {address} is refused, every address a system the benchmark starts listens on is a loopback (127.0.0.0/8, ::1) or private (10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16) one"
                );
            }
        }
        Ok(())
    }

    pub fn takes_plan_file(&self) -> bool {
        self.uses_placeholder(crate::system_start::PLAN_FILE_PLACEHOLDER)
    }

    pub fn takes_data_start(&self) -> bool {
        self.uses_placeholder(crate::system_start::DATA_START_PLACEHOLDER)
    }

    fn uses_placeholder(&self, placeholder: &str) -> bool {
        self.settings
            .values()
            .chain(&self.flags)
            .any(|value| value.contains(placeholder))
    }

    pub fn component_addresses(&self) -> Vec<String> {
        self.placement
            .iter()
            .flat_map(|placement| &placement.components)
            .flat_map(|component| component.split_whitespace())
            .filter(|word| word.parse::<IpAddr>().is_ok())
            .map(String::from)
            .collect()
    }

    pub fn check_cpu_and_memory_written(&self) -> Result<()> {
        if self.started_by == StartedBy::SomeoneElse
            && self.cpu_and_memory.is_none()
            && !self.reach.contains_key("deployment")
        {
            bail!(
                "a system someone else started says where its CPU and memory are read: cpu_and_memory: {{cgroup: {{directory: ..., ssh_destination: ...}}}} or {{process: {{id: ...}}}}, or cpu_and_memory: not-measured"
            );
        }
        Ok(())
    }

    pub fn arguments<M: Measurement>(
        &self,
        measurement: &M,
        record: Option<&DeploymentRecord>,
    ) -> Result<Vec<String>> {
        let declared = (measurement.options())(Command::new("options"));
        let declares = |long: &str| {
            declared
                .get_arguments()
                .any(|option| option.get_long() == Some(long))
        };
        let check = |field: &str, long: &str| -> Result<()> {
            if declares(long) {
                Ok(())
            } else {
                bail!("{field}: system {} has no option --{long}", self.adapter)
            }
        };
        let reach_option = |key: &str| format!("{}-{}", self.adapter, key.replace('_', "-"));
        let restart_option = format!("{}-restart-command", self.adapter);
        let (reach, cpu_and_memory) = match (self.started_by, record) {
            (StartedBy::Benchmark, Some(record)) => (
                record
                    .reach
                    .iter()
                    .filter(|(key, _)| declares(&reach_option(key)))
                    .map(|(key, value)| (key.clone(), value.clone()))
                    .collect(),
                match self.cpu_and_memory {
                    Some(CpuAndMemory::NotMeasured) => Some(CpuAndMemory::NotMeasured),
                    _ => record.cpu_and_memory.clone(),
                },
            ),
            _ => (self.reach.clone(), self.cpu_and_memory.clone()),
        };
        let mut arguments = Vec::new();
        for (key, value) in &reach {
            let long = reach_option(key);
            check(&format!("reach.{key}"), &long)?;
            arguments.push(format!("--{long}={value}"));
        }
        let mut fields = vec![];
        match &cpu_and_memory {
            Some(CpuAndMemory::Cgroup {
                directory,
                ssh_destination,
            }) => {
                fields.push(("server-cgroup-directory", directory.display().to_string()));
                if let Some(destination) = ssh_destination {
                    fields.push(("server-ssh-host", destination.clone()));
                }
            }
            Some(CpuAndMemory::Process { id }) => {
                for id in id.ids() {
                    fields.push(("server-pid", id.to_string()));
                }
            }
            Some(CpuAndMemory::NotMeasured) => fields.push(("cpu-and-memory", NOT_MEASURED.into())),
            Some(CpuAndMemory::ChildProcesses) | None => {}
        }
        for (long, value) in fields {
            check("cpu_and_memory", long)?;
            arguments.push(format!("--{long}={value}"));
        }
        if let (None, Some(record)) = (&cpu_and_memory, record) {
            let mut machines = Vec::new();
            for component in &record.components {
                let long = format!(
                    "{}-{}-cgroup-directory",
                    self.adapter,
                    component.name.replace(['_', ' '], "-")
                );
                if declares(&long) {
                    arguments.push(format!("--{long}={}", component.cgroup_directory.display()));
                    if !machines.contains(&component.machine) {
                        machines.push(component.machine.clone());
                    }
                }
            }
            match machines.as_slice() {
                [] => {}
                [machine] if machine == LOCAL_MACHINE => {}
                [machine] => {
                    check("components", "server-ssh-host")?;
                    arguments.push(format!("--server-ssh-host={machine}"));
                }
                _ => bail!(
                    "components: system {} reads every component's control group on one machine, and the deployment record places them on {}",
                    self.adapter,
                    machines.join(", ")
                ),
            }
        }
        if let Some(record) = record.filter(|record| {
            self.started_by == StartedBy::Benchmark
                && !record.restart.is_empty()
                && declares(&restart_option)
        }) {
            arguments.push(format!("--{restart_option}={}", record.restart));
        }
        let version_option = format!("{}-version", self.adapter);
        if let Some(record) = record.filter(|record| {
            self.started_by == StartedBy::Benchmark
                && !record.version.is_empty()
                && declares(&version_option)
        }) {
            let version: Vec<String> = record
                .version
                .iter()
                .map(|(key, value)| format!("{key}={value}"))
                .collect();
            arguments.push(format!("--{version_option}={}", version.join(" ")));
        }
        let covered: Vec<String> = declared
            .get_arguments()
            .filter_map(|option| option.get_long())
            .filter(|long| {
                long.strip_prefix(&format!("{}-", self.adapter))
                    .is_some_and(|key| ["url", "connection", "deployment"].contains(&key))
                    || (self.started_by == StartedBy::Benchmark && *long == restart_option)
                    || [
                        "server-cgroup-directory",
                        "server-ssh-host",
                        "server-pid",
                        "cpu-and-memory",
                    ]
                    .contains(long)
            })
            .map(|long| long.replace('-', "_"))
            .collect();
        if let Some(key) = self.options.keys().find(|key| covered.contains(key)) {
            bail!("options.{key}: write it as the system file's reach or cpu_and_memory, or for a system the benchmark starts leave it to the deployment record");
        }
        let install_directory = self
            .install_directory
            .as_ref()
            .map(|directory| directory.display().to_string());
        arguments.extend(
            option_arguments(&self.adapter, &declared, &self.options, &|text| {
                match &install_directory {
                    Some(directory) => text.replace(INSTALL_DIRECTORY_PLACEHOLDER, directory),
                    None => text.to_string(),
                }
            })
            .context("options")?,
        );
        Ok(arguments)
    }
}

pub fn option_arguments(
    system: &str,
    declared: &Command,
    options: &BTreeMap<String, Value>,
    substitute: &dyn Fn(&str) -> String,
) -> Result<Vec<String>> {
    let known = || {
        declared
            .get_arguments()
            .filter_map(|option| option.get_long())
            .map(|long| long.replace('-', "_"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let mut arguments = Vec::new();
    for (key, value) in options {
        let long = key.replace('_', "-");
        let Some(option) = declared
            .get_arguments()
            .find(|option| option.get_long() == Some(long.as_str()))
        else {
            bail!("{system} has no option {key}; its options: {}", known());
        };
        let switch = !option.get_action().takes_values();
        let text = |value: &Value| match value {
            Value::String(text) => Ok(substitute(text)),
            Value::Number(number) => Ok(number.to_string()),
            Value::Bool(flag) => Ok(flag.to_string()),
            _ => Err(anyhow!(
                "option {key}: a value is a string, a number or true/false"
            )),
        };
        match (value, switch) {
            (Value::Bool(true), true) => arguments.push(format!("--{long}")),
            (Value::Bool(false), true) => {}
            (_, true) => bail!("option {key} is a switch: write true or false"),
            (Value::Array(values), false) => {
                for value in values {
                    arguments.push(format!("--{long}={}", text(value)?));
                }
            }
            (value, false) => arguments.push(format!("--{long}={}", text(value)?)),
        }
    }
    Ok(arguments)
}

pub fn expand_system<M: Measurement>(
    words: &mut Vec<OsString>,
    command: &str,
) -> Result<Option<&'static M>> {
    let Some((at, given)) = words.iter().enumerate().find_map(|(at, word)| {
        let word = word.to_str()?;
        if word == "--system" {
            Some((at, words.get(at + 1)?.to_str()?.to_string()))
        } else {
            word.strip_prefix("--system=")
                .map(|value| (at, value.to_string()))
        }
    }) else {
        return Ok(None);
    };
    let taken = if words[at] == "--system" { 2 } else { 1 };
    let unknown = |name: &str| {
        anyhow!(
            "unknown system '{name}' for {command}; known systems: {}",
            registry::names::<M>().join(", ")
        )
    };
    if !is_system_file(&given) {
        return registry::find::<M>(&given)
            .map(Some)
            .ok_or_else(|| unknown(&given));
    }
    let file = SystemFile::read(Path::new(&given))?;
    let measurement = registry::find::<M>(&file.adapter).ok_or_else(|| {
        anyhow!(
            "system file {given}: system {} does not run {command}; the systems that do: {}",
            file.adapter,
            registry::names::<M>().join(", ")
        )
    })?;
    let record = match file.started_by {
        StartedBy::Benchmark => {
            Some(StartedSystem::new(Path::new(&given), file.clone())?.running_record()?)
        }
        _ => None,
    };
    let arguments = file
        .check_cpu_and_memory_written()
        .and_then(|()| file.arguments(measurement, record.as_ref()))
        .with_context(|| format!("system file {given}"))?;
    let replacement = ["--system".to_string(), file.adapter.clone()]
        .into_iter()
        .chain(arguments)
        .map(OsString::from);
    words.splice(at..at + taken, replacement);
    Ok(Some(measurement))
}

fn chosen<M: Measurement>(command: Command, measurement: Option<&M>) -> Command {
    match measurement {
        Some(measurement) => with_system_options(command, measurement),
        None => command,
    }
}

pub fn parse_command_line(mut words: Vec<OsString>) -> Result<Cli> {
    let mut command = Cli::command();
    let mut first = 1;
    while let Some(word) = words.get(first).and_then(|word| word.to_str()) {
        match word {
            "--benchmark-setting" => first += 2,
            word if word.starts_with("--benchmark-setting=") => first += 1,
            _ => break,
        }
    }
    let path: Vec<Option<&str>> = (first..first + 2)
        .map(|at| words.get(at).and_then(|word| word.to_str()))
        .collect();
    if let [Some("system-bench"), Some(name)] = path[..] {
        let name = name.to_string();
        let assemble = |command: Command, add: &dyn Fn(Command) -> Command| -> Command {
            command.mut_subcommand("system-bench", |group| {
                group.mut_subcommand(name.as_str(), add)
            })
        };
        command = match name.as_str() {
            "periodic-queries" => {
                let measurement = expand_system::<PeriodicQueries>(&mut words, &name)?;
                assemble(command, &|sub| chosen(sub, measurement))
            }
            "one-shot-queries" => {
                let measurement = expand_system::<OneShotQueries>(&mut words, &name)?;
                assemble(command, &|sub| chosen(sub, measurement))
            }
            "write-throughput" => {
                let measurement = expand_system::<WriteThroughput>(&mut words, &name)?;
                assemble(command, &|sub| chosen(sub, measurement))
            }
            _ => command,
        };
    }
    let matches = command
        .try_get_matches_from_mut(words)
        .unwrap_or_else(|error| error.exit());
    Ok(Cli::from_arg_matches(&matches).unwrap_or_else(|error| error.format(&mut command).exit()))
}

pub fn parse_measurement<T: CommandFactory + FromArgMatches, M: Measurement>(
    words: &[String],
) -> Result<T> {
    let mut words: Vec<OsString> = words.iter().map(OsString::from).collect();
    let name = words
        .first()
        .and_then(|word| word.to_str())
        .unwrap_or_default()
        .to_string();
    let measurement = expand_system::<M>(&mut words, &name)?;
    let matches: ArgMatches = chosen(T::command(), measurement)
        .try_get_matches_from(words)
        .map_err(|error| anyhow!("{name}: {error}"))?;
    T::from_arg_matches(&matches).map_err(|error| anyhow!("{name}: {error}"))
}

#[derive(clap::Parser, Debug)]
pub struct SystemsArgs {
    #[arg(help = "A system's name: print the options it takes in each measurement it supports")]
    pub system: Option<String>,
}

pub fn systems_cmd(args: SystemsArgs) -> Result<()> {
    let Some(name) = args.system else {
        let width = SYSTEMS
            .iter()
            .map(|system| system.name.len())
            .max()
            .unwrap_or(0);
        for system in SYSTEMS {
            println!(
                "{:width$}  {}",
                system.name,
                registry::measurements(system).join(", ")
            );
        }
        return Ok(());
    };
    let Some(system) = SYSTEMS.iter().find(|system| system.name == name) else {
        bail!(
            "unknown system '{name}'; known systems: {}",
            SYSTEMS
                .iter()
                .map(|system| system.name)
                .collect::<Vec<_>>()
                .join(", ")
        );
    };
    let mut sections = Vec::new();
    if let Some(measurement) = &system.periodic_queries {
        sections.push(options_help(name.as_str(), "periodic-queries", measurement));
    }
    if let Some(measurement) = &system.one_shot_queries {
        sections.push(options_help(name.as_str(), "one-shot-queries", measurement));
    }
    if let Some(measurement) = &system.write_throughput {
        sections.push(options_help(name.as_str(), "write-throughput", measurement));
    }
    print!("{}", sections.join("\n"));
    Ok(())
}

fn options_help<M: Measurement>(system: &str, command: &str, measurement: &M) -> String {
    let mut options = with_system_options(Command::new("options"), measurement)
        .disable_help_flag(true)
        .max_term_width(96)
        .help_template(format!("{system} options for {command}:\n{{all-args}}"));
    if options.get_arguments().next().is_none() {
        return format!("{system} options for {command}: none\n");
    }
    options.render_help().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::benchmark_external_cmd::OneShotQueriesArgs;
    use crate::system_start::ComponentRecord;

    fn write(name: &str, text: &str) -> PathBuf {
        let directory = std::env::temp_dir().join(format!(
            "asapbench-system-file-{}-{name}",
            std::process::id()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("system.yaml");
        std::fs::write(&path, text).unwrap();
        path
    }

    fn words(path: &Path, after: &[&str]) -> Vec<String> {
        [
            "one-shot-queries",
            "--run-directory",
            "r",
            "--workload",
            "w",
            "--arm",
            "a",
            "--system",
            path.to_str().unwrap(),
        ]
        .iter()
        .chain(after)
        .map(|word| word.to_string())
        .collect()
    }

    const CLICKHOUSE: &str = "adapter: clickhouse\n\
        started_by: someone-else\n\
        reach: {url: \"http://127.0.0.1:8123\"}\n\
        cpu_and_memory: {cgroup: {directory: /sys/fs/cgroup/clickhouse.scope, ssh_destination: bench@10.0.0.2}}\n\
        options: {clickhouse_max_threads: 4, clickhouse_setting: [use_query_cache=0, max_memory_usage=1000]}\n";

    #[test]
    fn a_system_file_reads_every_cpu_and_memory_source() {
        let file = SystemFile::parse(CLICKHOUSE).unwrap();
        assert_eq!(file.started_by, StartedBy::SomeoneElse);
        assert_eq!(
            file.cpu_and_memory,
            Some(CpuAndMemory::Cgroup {
                directory: PathBuf::from("/sys/fs/cgroup/clickhouse.scope"),
                ssh_destination: Some("bench@10.0.0.2".into()),
            })
        );
        let file = |cpu_and_memory: &str| {
            SystemFile::parse(&format!(
                "adapter: asapquery-precompute-engine\nstarted_by: someone-else\nreach: {{url: \"http://127.0.0.1:8081\"}}\ncpu_and_memory: {cpu_and_memory}\n"
            ))
        };
        assert_eq!(
            file("{process: {id: 7}}").unwrap().cpu_and_memory,
            Some(CpuAndMemory::Process {
                id: ProcessIds::One(7)
            })
        );
        assert_eq!(
            file("{process: {id: [7, 8]}}").unwrap().cpu_and_memory,
            Some(CpuAndMemory::Process {
                id: ProcessIds::Several(vec![7, 8])
            })
        );
        assert_eq!(
            file("not-measured").unwrap().cpu_and_memory,
            Some(CpuAndMemory::NotMeasured)
        );
        let error = file("child-processes").unwrap_err().to_string();
        assert!(error.contains("started_by: adapter"), "{error}");
        let duckdb = SystemFile::parse(
            "adapter: duckdb\nstarted_by: adapter\ncpu_and_memory: child-processes\n",
        )
        .unwrap();
        assert_eq!(duckdb.cpu_and_memory, Some(CpuAndMemory::ChildProcesses));
        assert!(duckdb.check_cpu_and_memory_written().is_ok());
    }

    #[test]
    fn a_system_file_refuses_what_it_cannot_do() {
        let error = SystemFile::parse("adapter: sqlite\nstarted_by: adapter\n")
            .unwrap_err()
            .to_string();
        assert!(error.contains("known systems: fake, duckdb"), "{error}");
        let error = SystemFile::parse("adapter: clickhouse\nstarted_by: someone-else\n")
            .unwrap_err()
            .to_string();
        assert!(error.contains("reach"), "{error}");
        let unmeasured = SystemFile::parse(
            "adapter: clickhouse\nstarted_by: someone-else\nreach: {url: \"http://127.0.0.1:8123\"}\n",
        )
        .unwrap();
        let error = unmeasured
            .check_cpu_and_memory_written()
            .unwrap_err()
            .to_string();
        assert!(error.contains("cpu_and_memory: not-measured"), "{error}");
        let clickhouse = registry::find::<OneShotQueries>("clickhouse").unwrap();
        let mut file = SystemFile::parse(CLICKHOUSE).unwrap();
        file.options
            .insert("clickhouse_url".into(), Value::String("http://x".into()));
        let error = file.arguments(clickhouse, None).unwrap_err().to_string();
        assert!(error.contains("options.clickhouse_url"), "{error}");
        let mut file = SystemFile::parse(CLICKHOUSE).unwrap();
        file.cpu_and_memory = Some(CpuAndMemory::Process {
            id: ProcessIds::One(7),
        });
        let error = file.arguments(clickhouse, None).unwrap_err().to_string();
        assert!(error.contains("--server-pid"), "{error}");
    }

    const VICTORIAMETRICS: &str = "adapter: victoriametrics\n\
        started_by: benchmark\n\
        recipe: systems/recipes/victoriametrics.sh\n\
        version: {image: \"victoriametrics/victoria-metrics@sha256:c788\"}\n\
        flags: [-search.latencyOffset=0]\n\
        placement: {listen_address: 127.0.0.1, ports: {http: 18428}}\n\
        resources: {cores: 2, memory_node: 0}\n";

    #[test]
    fn a_system_the_benchmark_starts_states_how_and_where_and_listens_privately() {
        let file = SystemFile::parse(VICTORIAMETRICS).unwrap();
        assert_eq!(file.started_by, StartedBy::Benchmark);
        assert_eq!(file.resources.cores.as_deref(), Some("2"));
        let placement = file.placement.unwrap();
        assert_eq!(placement.machine, LOCAL_MACHINE);
        assert_eq!(placement.ports["http"], 18428);
        for (address, accepted) in [
            ("10.0.0.2", true),
            ("172.16.4.1", true),
            ("192.168.1.9", true),
            ("127.0.0.1", true),
            ("::1", true),
            ("0.0.0.0", false),
            ("::", false),
            ("8.8.8.8", false),
            ("172.32.0.1", false),
            ("10.0.0", false),
            ("10.0.0.256", false),
            ("localhost", false),
        ] {
            let text = VICTORIAMETRICS.replace("127.0.0.1", &format!("\"{address}\""));
            let parsed = SystemFile::parse(&text);
            assert_eq!(parsed.is_ok(), accepted, "{address}");
            if !accepted {
                let error = parsed.unwrap_err().to_string();
                assert!(error.contains("placement.listen_address"), "{error}");
            }
        }
        for (change, refusal) in [
            (
                "recipe: systems/recipes/victoriametrics.sh\n",
                "needs recipe",
            ),
            (
                "version: {image: \"victoriametrics/victoria-metrics@sha256:c788\"}\n",
                "needs version",
            ),
            (
                "placement: {listen_address: 127.0.0.1, ports: {http: 18428}}\n",
                "needs placement",
            ),
        ] {
            let error = SystemFile::parse(&VICTORIAMETRICS.replace(change, ""))
                .unwrap_err()
                .to_string();
            assert!(error.contains(refusal), "{error}");
        }
        for (extra, refusal) in [
            (
                "reach: {url: \"http://127.0.0.1:1\"}\n",
                "reach: the deployment record",
            ),
            (
                "cpu_and_memory: {cgroup: {directory: /sys/fs/cgroup/x}}\n",
                "may only say not-measured",
            ),
            ("mounts: {Table-Files: /data}\n", "mounts.Table-Files"),
        ] {
            let error = SystemFile::parse(&format!("{VICTORIAMETRICS}{extra}"))
                .unwrap_err()
                .to_string();
            assert!(error.contains(refusal), "{error}");
        }
        assert!(
            SystemFile::parse(&format!("{VICTORIAMETRICS}cpu_and_memory: not-measured\n")).is_ok()
        );
        let error = SystemFile::parse(&format!("{CLICKHOUSE}recipe: x.sh\n"))
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("recipe: only a system the benchmark starts"),
            "{error}"
        );
    }

    #[test]
    fn a_system_the_adapter_starts_may_name_what_a_recipe_installs() {
        let path = write(
            "installed",
            "adapter: duckdb\nstarted_by: adapter\nrecipe: systems/recipes/duckdb.sh\nversion: {release: v1.3.1}\noptions: {duckdb_program: \"{install_directory}/duckdb\"}\n",
        );
        let file = SystemFile::read(&path).unwrap();
        let directory = std::path::absolute("system-install/system").unwrap();
        assert_eq!(file.install_directory.as_deref(), Some(directory.as_path()));
        let duckdb = registry::find::<OneShotQueries>("duckdb").unwrap();
        assert_eq!(
            file.arguments(duckdb, None).unwrap(),
            [format!("--duckdb-program={}/duckdb", directory.display())]
        );
        for (text, refusal) in [
            (
                "adapter: duckdb\nstarted_by: adapter\nrecipe: systems/recipes/duckdb.sh\n",
                "needs version",
            ),
            (
                "adapter: duckdb\nstarted_by: adapter\ninstall_directory: /opt/duckdb\n",
                "install_directory: only a system a recipe installs",
            ),
            (
                "adapter: duckdb\nstarted_by: adapter\nsettings: {threads: \"2\"}\n",
                "settings: only a system the benchmark starts",
            ),
            (
                "adapter: clickhouse\nstarted_by: someone-else\nreach: {url: \"http://127.0.0.1:8123\"}\nversion: {release: v1}\n",
                "version: only a system the benchmark starts (started_by: benchmark) or one the adapter starts",
            ),
            (
                &format!("{VICTORIAMETRICS}settings: {{Task-Heap: 8g}}\n"),
                "settings.Task-Heap",
            ),
        ] {
            let error = SystemFile::parse(text).unwrap_err().to_string();
            assert!(error.contains(refusal), "{error}");
        }
    }

    #[test]
    fn a_system_the_benchmark_started_is_reached_through_its_deployment_record() {
        let directory = std::env::temp_dir().join(format!(
            "asapbench-system-file-{}-record",
            std::process::id()
        ));
        let state = directory.join("state");
        std::fs::create_dir_all(&state).unwrap();
        let path = directory.join("victoriametrics.yaml");
        std::fs::write(
            &path,
            VICTORIAMETRICS.replace(
                "ports: {http: 18428}",
                &format!(
                    "ports: {{http: 18428}}, state_directory: {}",
                    state.display()
                ),
            ),
        )
        .unwrap();
        let mut words: Vec<OsString> = ["periodic-queries", "--system", path.to_str().unwrap()]
            .iter()
            .map(OsString::from)
            .collect();
        let error = expand_system::<PeriodicQueries>(&mut words, "periodic-queries")
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains("asapbench system-bench start"), "{error}");
        std::fs::write(
            state.join("deployment.json"),
            r#"{"reach": {"url": "http://127.0.0.1:18428", "stream_aggregation_config": "/s/config/stream-aggregation.yaml", "other": "x"},
                "cpu_and_memory": {"cgroup": {"directory": "/sys/fs/cgroup/system.slice/docker-1.scope"}},
                "state_directory": "/s", "restart": "asapbench system-bench restart v.yaml"}"#,
        )
        .unwrap();
        expand_system::<PeriodicQueries>(&mut words, "periodic-queries").unwrap();
        assert_eq!(
            words[1..],
            [
                "--system",
                "victoriametrics",
                "--victoriametrics-stream-aggregation-config=/s/config/stream-aggregation.yaml",
                "--victoriametrics-url=http://127.0.0.1:18428",
                "--server-cgroup-directory=/sys/fs/cgroup/system.slice/docker-1.scope",
                "--victoriametrics-restart-command=asapbench system-bench restart v.yaml",
            ]
            .map(OsString::from)
        );
        std::fs::write(
            &path,
            format!(
                "{}cpu_and_memory: not-measured\n",
                std::fs::read_to_string(&path).unwrap()
            ),
        )
        .unwrap();
        let mut words: Vec<OsString> = ["periodic-queries", "--system", path.to_str().unwrap()]
            .iter()
            .map(OsString::from)
            .collect();
        expand_system::<PeriodicQueries>(&mut words, "periodic-queries").unwrap();
        assert!(words.contains(&OsString::from("--cpu-and-memory=not-measured")));
        assert!(!words.iter().any(|word| word
            .to_string_lossy()
            .starts_with("--server-cgroup-directory")));
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn the_components_of_a_deployment_record_become_the_adapters_cgroup_options() {
        let asapquery = registry::find::<PeriodicQueries>("asapquery").unwrap();
        let file = SystemFile::parse(
            "adapter: asapquery\nstarted_by: benchmark\nrecipe: r.sh\nversion: {commit: c}\n\
             placement: {listen_address: 127.0.0.1, ports: {query: 18088}}\n",
        )
        .unwrap();
        let component = |name: &str, machine: &str| ComponentRecord {
            name: name.to_string(),
            machine: machine.to_string(),
            cgroup_directory: PathBuf::from(format!("/sys/fs/cgroup/{name}")),
        };
        let mut record = DeploymentRecord {
            reach: BTreeMap::from([
                ("url".to_string(), "http://127.0.0.1:18088".to_string()),
                (
                    "raw_store_url".to_string(),
                    "http://127.0.0.1:18438".to_string(),
                ),
            ]),
            components: vec![
                component("query_engine", "bench@10.0.0.2"),
                component("raw_store", "bench@10.0.0.2"),
            ],
            ..DeploymentRecord::default()
        };
        assert_eq!(
            file.arguments(asapquery, Some(&record)).unwrap(),
            [
                "--asapquery-raw-store-url=http://127.0.0.1:18438",
                "--asapquery-url=http://127.0.0.1:18088",
                "--asapquery-query-engine-cgroup-directory=/sys/fs/cgroup/query_engine",
                "--asapquery-raw-store-cgroup-directory=/sys/fs/cgroup/raw_store",
                "--server-ssh-host=bench@10.0.0.2",
            ]
        );
        record.components[1].machine = LOCAL_MACHINE.to_string();
        let error = file
            .arguments(asapquery, Some(&record))
            .unwrap_err()
            .to_string();
        assert!(error.contains("on one machine"), "{error}");
    }

    #[test]
    fn a_system_file_becomes_the_flags_of_its_system() {
        let clickhouse = registry::find::<OneShotQueries>("clickhouse").unwrap();
        assert_eq!(
            SystemFile::parse(CLICKHOUSE)
                .unwrap()
                .arguments(clickhouse, None)
                .unwrap(),
            [
                "--clickhouse-url=http://127.0.0.1:8123",
                "--server-cgroup-directory=/sys/fs/cgroup/clickhouse.scope",
                "--server-ssh-host=bench@10.0.0.2",
                "--clickhouse-max-threads=4",
                "--clickhouse-setting=use_query_cache=0",
                "--clickhouse-setting=max_memory_usage=1000",
            ]
        );
        let path = write("expanded", CLICKHOUSE);
        let mut expanded: Vec<OsString> = words(&path, &[]).iter().map(OsString::from).collect();
        expand_system::<OneShotQueries>(&mut expanded, "one-shot-queries").unwrap();
        assert_eq!(
            expanded[7..9],
            [OsString::from("--system"), OsString::from("clickhouse")]
        );
        assert_eq!(expanded.len(), 9 + 6);
    }

    #[test]
    fn flags_after_a_system_file_override_it_and_flags_before_it_do_not() {
        let path = write("override", CLICKHOUSE);
        let args = parse_measurement::<OneShotQueriesArgs, OneShotQueries>(&words(
            &path,
            &[
                "--clickhouse-max-threads",
                "8",
                "--clickhouse-setting",
                "use_query_cache=1",
            ],
        ))
        .unwrap();
        let matches = &args.systems.matches;
        assert_eq!(args.system, "clickhouse");
        assert_eq!(matches.get_one::<u32>("clickhouse_max_threads"), Some(&8));
        assert_eq!(
            matches
                .get_many::<(String, String)>("clickhouse_settings")
                .unwrap()
                .map(|(name, value)| format!("{name}={value}"))
                .collect::<Vec<_>>(),
            [
                "use_query_cache=0",
                "max_memory_usage=1000",
                "use_query_cache=1"
            ]
        );
        let mut before = vec![
            "one-shot-queries".to_string(),
            "--clickhouse-max-threads".to_string(),
            "8".to_string(),
        ];
        before.extend(words(&path, &[]).into_iter().skip(1));
        let args = parse_measurement::<OneShotQueriesArgs, OneShotQueries>(&before).unwrap();
        assert_eq!(
            args.systems
                .matches
                .get_one::<u32>("clickhouse_max_threads"),
            Some(&4)
        );
    }

    #[test]
    fn only_the_chosen_systems_options_are_accepted() {
        let path = write("chosen", CLICKHOUSE);
        let error = parse_measurement::<OneShotQueriesArgs, OneShotQueries>(&words(
            &path,
            &["--duckdb-threads", "2"],
        ))
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("unexpected argument '--duckdb-threads'"),
            "{error}"
        );
        let by_name: Vec<String> = [
            "one-shot-queries",
            "--run-directory",
            "r",
            "--workload",
            "w",
            "--arm",
            "a",
            "--system",
            "duckdb",
            "--clickhouse-url",
            "http://127.0.0.1:8123",
        ]
        .iter()
        .map(|word| word.to_string())
        .collect();
        let error = parse_measurement::<OneShotQueriesArgs, OneShotQueries>(&by_name)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("unexpected argument '--clickhouse-url'"),
            "{error}"
        );
        let mut unknown = by_name[..8].to_vec();
        unknown.push("sqlite".into());
        let error = parse_measurement::<OneShotQueriesArgs, OneShotQueries>(&unknown)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("known systems: duckdb, clickhouse"),
            "{error}"
        );
    }
}
