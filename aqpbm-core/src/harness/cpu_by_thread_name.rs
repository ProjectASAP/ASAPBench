use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};

use crate::harness::cgroup::{shell_quoted, ssh_options, CgroupError, CgroupSource};

pub const OTHER_THREADS: &str = "other";

const MISSING_PROCESS_LIST_EXIT_STATUS: i32 = 3;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ThreadGroup {
    pub name: String,
    pub prefixes: Vec<String>,
}

impl ThreadGroup {
    pub fn parse(text: &str) -> Result<ThreadGroup, String> {
        let malformed = || format!("'{text}' is not GROUP=PREFIX[,PREFIX...]");
        let (name, prefixes) = text.split_once('=').ok_or_else(malformed)?;
        let name = name.trim().to_string();
        let prefixes: Vec<String> = prefixes
            .split(',')
            .map(str::trim)
            .filter(|prefix| !prefix.is_empty())
            .map(String::from)
            .collect();
        if name.is_empty() || prefixes.is_empty() {
            return Err(malformed());
        }
        if name == OTHER_THREADS {
            return Err(format!(
                "group '{OTHER_THREADS}' holds the CPU of every thread no group names; give the group another name"
            ));
        }
        Ok(ThreadGroup { name, prefixes })
    }

    pub fn parse_all(texts: &[String]) -> Result<Vec<ThreadGroup>, String> {
        let groups: Vec<ThreadGroup> = texts
            .iter()
            .map(|text| ThreadGroup::parse(text))
            .collect::<Result<_, _>>()?;
        let mut names = BTreeSet::new();
        if let Some(twice) = groups.iter().find(|group| !names.insert(&group.name)) {
            return Err(format!("group '{}' is given twice", twice.name));
        }
        Ok(groups)
    }

    fn holds(&self, thread_name: &str) -> bool {
        self.prefixes
            .iter()
            .any(|prefix| thread_name.starts_with(prefix.as_str()))
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProcessThreads {
    pub cpu_ticks: u64,
    pub threads: BTreeMap<u32, (String, u64)>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ThreadCpuReading {
    pub clock_ticks_per_second: u64,
    pub processes: BTreeMap<u32, ProcessThreads>,
}

impl ThreadCpuReading {
    pub fn parse(text: &str) -> Result<ThreadCpuReading, CgroupError> {
        let parse_error = |message: String| CgroupError::Parse {
            file: "/proc/<pid>/task/<tid>/stat".into(),
            message,
        };
        let mut reading = ThreadCpuReading::default();
        for line in text.lines().filter(|line| !line.is_empty()) {
            let (kind, rest) = line
                .split_once(' ')
                .ok_or_else(|| parse_error(format!("unexpected line '{line}'")))?;
            match kind {
                "ticks" => {
                    reading.clock_ticks_per_second = rest
                        .trim()
                        .parse()
                        .map_err(|_| parse_error(format!("clock ticks '{rest}'")))?
                }
                "process" | "thread" => {
                    let (pid, stat) = rest
                        .split_once(' ')
                        .ok_or_else(|| parse_error(format!("unexpected line '{line}'")))?;
                    let pid: u32 = pid
                        .parse()
                        .map_err(|_| parse_error(format!("process id '{pid}'")))?;
                    let (id, name, ticks) = stat_cpu_ticks(stat).map_err(parse_error)?;
                    let process = reading.processes.entry(pid).or_default();
                    if kind == "process" {
                        process.cpu_ticks = ticks;
                    } else {
                        process.threads.insert(id, (name, ticks));
                    }
                }
                _ => return Err(parse_error(format!("unexpected line '{line}'"))),
            }
        }
        if reading.clock_ticks_per_second == 0 {
            return Err(parse_error("no clock ticks per second".into()));
        }
        Ok(reading)
    }
}

fn stat_cpu_ticks(stat: &str) -> Result<(u32, String, u64), String> {
    let (open, close) = stat
        .find('(')
        .zip(stat.rfind(')'))
        .filter(|(open, close)| open < close)
        .ok_or_else(|| format!("no command name in '{stat}'"))?;
    let id = stat[..open]
        .trim()
        .parse()
        .map_err(|_| format!("no id in '{stat}'"))?;
    let fields: Vec<&str> = stat[close + 1..].split_whitespace().collect();
    let field = |at: usize| -> Result<u64, String> {
        fields
            .get(at)
            .and_then(|value| value.parse().ok())
            .ok_or_else(|| format!("no utime and stime in '{stat}'"))
    };
    Ok((
        id,
        stat[open + 1..close].to_string(),
        field(11)? + field(12)?,
    ))
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ThreadGroupCpu {
    pub group: String,
    pub cpu_ns: u64,
    pub thread_names: BTreeSet<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CpuByThreadName {
    pub process_cpu_ns: u64,
    pub groups: Vec<ThreadGroupCpu>,
}

impl CpuByThreadName {
    pub fn between(
        groups: &[ThreadGroup],
        start: &ThreadCpuReading,
        end: &ThreadCpuReading,
    ) -> CpuByThreadName {
        let mut ticks = vec![0u64; groups.len() + 1];
        let mut names = vec![BTreeSet::new(); groups.len() + 1];
        let mut process_ticks = 0u64;
        for (pid, process) in &end.processes {
            let earlier = start.processes.get(pid);
            process_ticks += process
                .cpu_ticks
                .saturating_sub(earlier.map_or(0, |earlier| earlier.cpu_ticks));
            for (tid, (name, thread_ticks)) in &process.threads {
                let before = earlier
                    .and_then(|earlier| earlier.threads.get(tid))
                    .map_or(0, |(_, ticks)| *ticks);
                let at = groups
                    .iter()
                    .position(|group| group.holds(name))
                    .unwrap_or(groups.len());
                ticks[at] += thread_ticks.saturating_sub(before);
                names[at].insert(name.clone());
            }
        }
        let named: u64 = ticks[..groups.len()].iter().sum();
        ticks[groups.len()] = process_ticks.saturating_sub(named);
        let per_tick_ns = 1_000_000_000 / end.clock_ticks_per_second.max(1);
        let groups: Vec<ThreadGroupCpu> = groups
            .iter()
            .map(|group| group.name.as_str())
            .chain([OTHER_THREADS])
            .zip(ticks.into_iter().zip(names))
            .map(|(group, (ticks, thread_names))| ThreadGroupCpu {
                group: group.to_string(),
                cpu_ns: ticks * per_tick_ns,
                thread_names,
            })
            .collect();
        CpuByThreadName {
            process_cpu_ns: groups.iter().map(|group| group.cpu_ns).sum(),
            groups,
        }
    }

    pub fn add(&mut self, other: &CpuByThreadName) {
        self.process_cpu_ns += other.process_cpu_ns;
        for group in &other.groups {
            match self
                .groups
                .iter_mut()
                .find(|existing| existing.group == group.group)
            {
                Some(existing) => {
                    existing.cpu_ns += group.cpu_ns;
                    existing
                        .thread_names
                        .extend(group.thread_names.iter().cloned());
                }
                None => self.groups.push(group.clone()),
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerThreads {
    pub source: CgroupSource,
    pub proc_root: PathBuf,
    pub groups: Vec<ThreadGroup>,
}

impl ServerThreads {
    pub fn read(&self) -> Result<ThreadCpuReading, CgroupError> {
        let (directory, ssh) = match &self.source {
            CgroupSource::Local(directory) => (directory, None),
            CgroupSource::Remote {
                ssh_program,
                host,
                cgroup_directory,
            } => (cgroup_directory, Some((ssh_program, host))),
        };
        let process_list = directory.join("cgroup.procs");
        let script = reading_script(&self.proc_root, &process_list);
        let mut command = match ssh {
            None => {
                let mut command = Command::new("sh");
                command.arg("-c").arg(script);
                command
            }
            Some((ssh_program, host)) => {
                let mut command = Command::new(ssh_program);
                command.args(ssh_options()).arg("--").arg(host).arg(script);
                command
            }
        };
        let shown = match ssh {
            None => process_list.display().to_string(),
            Some((_, host)) => format!("{host}:{}", process_list.display()),
        };
        let output = command
            .stdin(Stdio::null())
            .output()
            .map_err(|error| CgroupError::Read {
                file: shown.clone(),
                message: error.to_string(),
            })?;
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        match (output.status.code(), ssh) {
            (Some(0), _) => ThreadCpuReading::parse(&String::from_utf8_lossy(&output.stdout)),
            (Some(MISSING_PROCESS_LIST_EXIT_STATUS), _) => Err(CgroupError::NotFound(shown)),
            (Some(255) | None, Some((_, host))) => Err(CgroupError::Remote {
                host: host.clone(),
                message: stderr,
            }),
            _ => Err(CgroupError::Read {
                file: shown,
                message: stderr,
            }),
        }
    }

    pub fn between(&self, start: &ThreadCpuReading, end: &ThreadCpuReading) -> CpuByThreadName {
        CpuByThreadName::between(&self.groups, start, end)
    }
}

fn reading_script(proc_root: &Path, process_list: &Path) -> String {
    let list = shell_quoted(&process_list.to_string_lossy());
    let root = shell_quoted(&proc_root.to_string_lossy());
    format!(
        "test -e {list} || exit {MISSING_PROCESS_LIST_EXIT_STATUS}; cd -- {root} || exit 1; \
         printf 'ticks %s\\n' \"$(getconf CLK_TCK)\"; \
         while read -r pid; do \
         stat=$(cat -- \"$pid/stat\" 2>/dev/null) || continue; \
         printf 'process %s %s\\n' \"$pid\" \"$stat\"; \
         for task in \"$pid\"/task/*/stat; do \
         if stat=$(cat -- \"$task\" 2>/dev/null); then printf 'thread %s %s\\n' \"$pid\" \"$stat\"; fi; \
         done; done < {list}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stat(id: u32, name: &str, utime: u64, stime: u64) -> String {
        format!("{id} ({name}) S 1 1 1 0 -1 4194560 0 0 0 0 {utime} {stime} 0 0 20 0 1 0 1 0 0")
    }

    type Threads<'a> = &'a [(u32, &'a str, u64)];

    fn reading(processes: &[(u32, u64, Threads)]) -> ThreadCpuReading {
        ThreadCpuReading {
            clock_ticks_per_second: 100,
            processes: processes
                .iter()
                .map(|(pid, ticks, threads)| {
                    (
                        *pid,
                        ProcessThreads {
                            cpu_ticks: *ticks,
                            threads: threads
                                .iter()
                                .map(|(tid, name, ticks)| (*tid, (name.to_string(), *ticks)))
                                .collect(),
                        },
                    )
                })
                .collect(),
        }
    }

    fn groups() -> Vec<ThreadGroup> {
        ThreadGroup::parse_all(&[
            "ingest=ingest".to_string(),
            "precompute=precompute".to_string(),
            "query=query-".to_string(),
        ])
        .unwrap()
    }

    #[test]
    fn a_group_is_a_name_and_prefixes() {
        assert_eq!(
            ThreadGroup::parse("query=query-, http ").unwrap(),
            ThreadGroup {
                name: "query".into(),
                prefixes: vec!["query-".into(), "http".into()],
            }
        );
        for text in ["query", "=query-", "query=", "query= , "] {
            assert!(ThreadGroup::parse(text).is_err(), "{text}");
        }
        assert!(ThreadGroup::parse("other=x").unwrap_err().contains("other"));
        let twice = ThreadGroup::parse_all(&["a=x".into(), "a=y".into()]).unwrap_err();
        assert!(twice.contains("'a'"), "{twice}");
    }

    #[test]
    fn a_stat_line_gives_the_thread_name_and_user_plus_system_ticks() {
        let text = format!(
            "ticks 100\nprocess 7 {}\nthread 7 {}\nthread 7 {}\n",
            stat(7, "data_plane", 30, 12),
            stat(7, "data_plane", 1, 1),
            stat(9, "query) (0", 20, 3),
        );
        let reading = ThreadCpuReading::parse(&text).unwrap();
        assert_eq!(reading.clock_ticks_per_second, 100);
        let process = &reading.processes[&7];
        assert_eq!(process.cpu_ticks, 42);
        assert_eq!(process.threads[&7], ("data_plane".to_string(), 2));
        assert_eq!(process.threads[&9], ("query) (0".to_string(), 23));
        assert!(ThreadCpuReading::parse("process 7 7 (x) S\n").is_err());
        assert!(ThreadCpuReading::parse("").is_err());
    }

    #[test]
    fn groups_and_other_sum_to_the_process_total() {
        let start = reading(&[(
            7,
            100,
            &[
                (7, "data_plane", 5),
                (8, "ingest-0", 10),
                (9, "precompute-1", 20),
                (10, "query-0", 30),
                (11, "tokio-runtime-w", 15),
            ],
        )]);
        let end = reading(&[
            (
                7,
                260,
                &[
                    (7, "data_plane", 5),
                    (8, "ingest-0", 40),
                    (9, "precompute-1", 80),
                    (10, "query-0", 40),
                    (11, "tokio-runtime-w", 25),
                    (12, "query-1", 7),
                ],
            ),
            (20, 3, &[(20, "helper", 3)]),
        ]);
        let split = CpuByThreadName::between(&groups(), &start, &end);
        let by_group: Vec<(&str, u64)> = split
            .groups
            .iter()
            .map(|group| (group.group.as_str(), group.cpu_ns))
            .collect();
        assert_eq!(
            by_group,
            vec![
                ("ingest", 300_000_000),
                ("precompute", 600_000_000),
                ("query", 170_000_000),
                ("other", 560_000_000),
            ]
        );
        assert_eq!(split.process_cpu_ns, 1_630_000_000);
        assert_eq!(
            split.groups.iter().map(|group| group.cpu_ns).sum::<u64>(),
            split.process_cpu_ns
        );
        assert_eq!(
            split.groups[2].thread_names,
            BTreeSet::from(["query-0".to_string(), "query-1".to_string()])
        );
        assert_eq!(
            split.groups[3].thread_names,
            BTreeSet::from([
                "data_plane".to_string(),
                "helper".to_string(),
                "tokio-runtime-w".to_string()
            ])
        );
        let mut twice = split.clone();
        twice.add(&split);
        assert_eq!(twice.process_cpu_ns, 2 * split.process_cpu_ns);
        assert_eq!(twice.groups[1].cpu_ns, 1_200_000_000);
    }
}
