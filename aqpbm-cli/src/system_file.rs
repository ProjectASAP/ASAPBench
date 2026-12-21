use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context, Result};
use clap::{ArgMatches, Command, CommandFactory, FromArgMatches};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use system_bench::engines_external::server_cgroup::NOT_MEASURED;
use system_bench::registry::{
    self, with_system_options, Measurement, OneShotQueries, PeriodicQueries, WriteThroughput,
    SYSTEMS,
};

use crate::cli::Cli;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SystemFile {
    pub adapter: String,
    pub started_by: StartedBy,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub reach: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_and_memory: Option<CpuAndMemory>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub options: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum StartedBy {
    SomeoneElse,
    Adapter,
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
    fn ids(&self) -> Vec<u32> {
        match self {
            ProcessIds::One(id) => vec![*id],
            ProcessIds::Several(ids) => ids.clone(),
        }
    }
}

pub fn is_system_file(system: &str) -> bool {
    system.ends_with(".yaml") || system.ends_with(".yml") || system.contains(['/', '\\'])
}

impl SystemFile {
    pub fn read(path: &Path) -> Result<SystemFile> {
        let text =
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        SystemFile::parse(&text).with_context(|| format!("system file {}", path.display()))
    }

    pub fn parse(text: &str) -> Result<SystemFile> {
        let value: Value = serde_norway::from_str(text)?;
        if value.get("started_by").and_then(Value::as_str) == Some("benchmark") {
            bail!(
                "started_by: benchmark: the benchmark does not start systems yet; start it yourself and write started_by: someone-else with its reach and cpu_and_memory"
            );
        }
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
        Ok(file)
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

    pub fn arguments<M: Measurement>(&self, measurement: &M) -> Result<Vec<String>> {
        let declared = (measurement.options())(Command::new("options"));
        let check = |field: &str, long: &str| -> Result<()> {
            if declared
                .get_arguments()
                .any(|option| option.get_long() == Some(long))
            {
                Ok(())
            } else {
                bail!("{field}: system {} has no option --{long}", self.adapter)
            }
        };
        let mut arguments = Vec::new();
        for (key, value) in &self.reach {
            let long = format!("{}-{}", self.adapter, key.replace('_', "-"));
            check(&format!("reach.{key}"), &long)?;
            arguments.push(format!("--{long}={value}"));
        }
        let mut fields = vec![];
        match &self.cpu_and_memory {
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
        let covered: Vec<String> = declared
            .get_arguments()
            .filter_map(|option| option.get_long())
            .filter(|long| {
                long.strip_prefix(&format!("{}-", self.adapter))
                    .is_some_and(|key| ["url", "connection", "deployment"].contains(&key))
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
            bail!("options.{key}: write it as the system file's reach or cpu_and_memory");
        }
        arguments.extend(
            option_arguments(&self.adapter, &declared, &self.options, &|text| {
                text.to_string()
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
    let arguments = file
        .check_cpu_and_memory_written()
        .and_then(|()| file.arguments(measurement))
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
    let path: Vec<Option<&str>> = (1..3)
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

    fn write(name: &str, text: &str) -> PathBuf {
        let directory = std::env::temp_dir().join(format!(
            "approxbench-system-file-{}-{name}",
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
        let error = SystemFile::parse("adapter: clickhouse\nstarted_by: benchmark\nrecipe: x.sh\n")
            .unwrap_err()
            .to_string();
        assert!(error.contains("started_by: benchmark"), "{error}");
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
        let error = file.arguments(clickhouse).unwrap_err().to_string();
        assert!(error.contains("options.clickhouse_url"), "{error}");
        let mut file = SystemFile::parse(CLICKHOUSE).unwrap();
        file.cpu_and_memory = Some(CpuAndMemory::Process {
            id: ProcessIds::One(7),
        });
        let error = file.arguments(clickhouse).unwrap_err().to_string();
        assert!(error.contains("--server-pid"), "{error}");
    }

    #[test]
    fn a_system_file_becomes_the_flags_of_its_system() {
        let clickhouse = registry::find::<OneShotQueries>("clickhouse").unwrap();
        assert_eq!(
            SystemFile::parse(CLICKHOUSE)
                .unwrap()
                .arguments(clickhouse)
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
