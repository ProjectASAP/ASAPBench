use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::harness::cgroup::CgroupSource;
use crate::harness::engine::CpuAccounting;
use crate::harness::one_shot::OneShotCpuAccounting;
use crate::harness::protocol::{
    nearest_rank, ChildProcesses, CpuClock, ProcessCpuFiles, ProcessesCpuClock, SessionProcess,
};
use crate::settings::additional_percentiles;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CpuAndMemoryOverTime {
    pub interval_ms: u64,
    pub source: String,
    pub started_unix_ms: i64,
    pub samples: Vec<CpuAndMemorySample>,
    pub summary: CpuAndMemoryOverTimeSummary,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CpuAndMemorySample {
    pub unix_ms: i64,
    pub interval_ms: f64,
    pub cpu_seconds: Option<f64>,
    pub cores: Option<f64>,
    pub memory_bytes: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CpuAndMemoryOverTimeSummary {
    pub samples: usize,
    pub seconds_with_cpu: f64,
    pub cpu_seconds: Option<f64>,
    pub mean_cores: Option<f64>,
    pub median_cores: Option<f64>,
    pub p95_cores: Option<f64>,
    pub p99_cores: Option<f64>,
    pub peak_cores: Option<f64>,
    pub median_memory_bytes: Option<u64>,
    pub p95_memory_bytes: Option<u64>,
    pub p99_memory_bytes: Option<u64>,
    pub peak_memory_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub cores_additional: BTreeMap<String, f64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub memory_bytes_additional: BTreeMap<String, u64>,
}

pub fn summarize(samples: &[CpuAndMemorySample]) -> CpuAndMemoryOverTimeSummary {
    let with_cpu: Vec<&CpuAndMemorySample> =
        samples.iter().filter(|s| s.cpu_seconds.is_some()).collect();
    let seconds_with_cpu: f64 = with_cpu.iter().map(|s| s.interval_ms / 1000.0).sum();
    let cpu_seconds =
        (!with_cpu.is_empty()).then(|| with_cpu.iter().filter_map(|s| s.cpu_seconds).sum::<f64>());
    let mut cores: Vec<f64> = samples.iter().filter_map(|s| s.cores).collect();
    cores.sort_by(f64::total_cmp);
    let mut memory: Vec<u64> = samples.iter().filter_map(|s| s.memory_bytes).collect();
    memory.sort_unstable();
    CpuAndMemoryOverTimeSummary {
        samples: samples.len(),
        seconds_with_cpu,
        cpu_seconds,
        mean_cores: cpu_seconds
            .filter(|_| seconds_with_cpu > 0.0)
            .map(|cpu| cpu / seconds_with_cpu),
        median_cores: nearest_rank(&cores, 0.5),
        p95_cores: nearest_rank(&cores, 0.95),
        p99_cores: nearest_rank(&cores, 0.99),
        peak_cores: cores.last().copied(),
        median_memory_bytes: nearest_rank(&memory, 0.5),
        p95_memory_bytes: nearest_rank(&memory, 0.95),
        p99_memory_bytes: nearest_rank(&memory, 0.99),
        peak_memory_bytes: memory.last().copied(),
        cores_additional: additional_percentiles(|fraction| nearest_rank(&cores, fraction)),
        memory_bytes_additional: additional_percentiles(|fraction| nearest_rank(&memory, fraction)),
    }
}

#[derive(Debug, Clone)]
pub enum SampledSource {
    Cgroups(Vec<CgroupSource>),
    Processes {
        pids: Vec<u32>,
        files: ProcessCpuFiles,
    },
    ChildProcesses(ChildProcesses),
    SessionProcess(SessionProcess),
}

impl SampledSource {
    pub fn of_accounting(accounting: &CpuAccounting, files: &ProcessCpuFiles) -> Option<Self> {
        match accounting {
            CpuAccounting::Cgroup(source) => Some(SampledSource::Cgroups(vec![source.clone()])),
            CpuAccounting::Processes(pids) => Some(SampledSource::Processes {
                pids: pids.clone(),
                files: files.clone(),
            }),
            CpuAccounting::CallingThread | CpuAccounting::NotMeasured => None,
        }
    }

    pub fn of_one_shot(accounting: &OneShotCpuAccounting) -> Self {
        match accounting {
            OneShotCpuAccounting::Cgroup(source) => SampledSource::Cgroups(vec![source.clone()]),
            OneShotCpuAccounting::ChildProcesses(children) => {
                SampledSource::ChildProcesses(children.clone())
            }
            OneShotCpuAccounting::SessionProcess(session) => {
                SampledSource::SessionProcess(session.clone())
            }
        }
    }

    pub fn describe(&self) -> String {
        match self {
            SampledSource::Cgroups(groups) => {
                let named: Vec<String> = groups
                    .iter()
                    .map(|group| match group {
                        CgroupSource::Local(directory) => {
                            format!("cgroup {}", directory.display())
                        }
                        CgroupSource::Remote {
                            host,
                            cgroup_directory,
                            ..
                        } => format!("cgroup {host}:{} over SSH", cgroup_directory.display()),
                    })
                    .collect();
                format!(
                    "{}: CPU from cpu.stat usage_usec, memory from memory.current{}",
                    named.join(", "),
                    if groups.len() > 1 {
                        ", each summed over the groups"
                    } else {
                        ""
                    }
                )
            }
            SampledSource::Processes { pids, .. } => format!(
                "processes {}: CPU as the run's totals read it (their own cgroup's cpu.stat, else their threads' schedstat), memory the resident set size (VmRSS) summed over each process and its descendants",
                pids.iter()
                    .map(u32::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            SampledSource::ChildProcesses(_) => "the processes the adapter started: CPU of the finished ones from wait4 plus the running ones' and their descendants' schedstat, never below the previous reading; memory the resident set size (VmRSS) of the running ones and their descendants".into(),
            SampledSource::SessionProcess(_) => "the engine's process: CPU from the schedstat of it and its descendants, memory their resident set size (VmRSS)".into(),
        }
    }

    fn reader(self) -> Box<dyn FnMut() -> Reading + Send> {
        let proc_root = PathBuf::from("/proc");
        match self {
            SampledSource::Cgroups(groups) => Box::new(move || Reading {
                cpu_ns: groups
                    .iter()
                    .map(|group| group.cpu().ok().map(|cpu| cpu.usage_ns))
                    .sum(),
                memory_bytes: groups
                    .iter()
                    .map(|group| group.memory_current_bytes().ok())
                    .sum(),
            }),
            SampledSource::Processes { pids, files } => {
                let clock = ProcessesCpuClock::new(pids.clone(), files.clone()).ok();
                let proc_root = files.proc_root;
                Box::new(move || Reading {
                    cpu_ns: clock.as_ref().and_then(|clock| {
                        let ns = clock.process_cpu_ns();
                        clock.take_read_error().is_none().then_some(ns)
                    }),
                    memory_bytes: resident_bytes(&proc_root, &pids),
                })
            }
            SampledSource::ChildProcesses(children) => {
                let mut last_cpu_ns = 0;
                Box::new(move || {
                    let (running, finished_cpu_ns) = children.running();
                    let cpu_ns =
                        (finished_cpu_ns + tree_cpu_ns(&proc_root, &running)).max(last_cpu_ns);
                    last_cpu_ns = cpu_ns;
                    Reading {
                        cpu_ns: Some(cpu_ns),
                        memory_bytes: if running.is_empty() {
                            Some(0)
                        } else {
                            resident_bytes(&proc_root, &running)
                        },
                    }
                })
            }
            SampledSource::SessionProcess(session) => Box::new(move || match session.pid() {
                Some(pid) => Reading {
                    cpu_ns: Some(tree_cpu_ns(&proc_root, &[pid])),
                    memory_bytes: resident_bytes(&proc_root, &[pid]),
                },
                None => Reading {
                    cpu_ns: None,
                    memory_bytes: None,
                },
            }),
        }
    }
}

struct Reading {
    cpu_ns: Option<u64>,
    memory_bytes: Option<u64>,
}

fn process_tree(proc_root: &Path, pids: &[u32]) -> Vec<u32> {
    let mut pending = pids.to_vec();
    let mut seen = std::collections::BTreeSet::new();
    while let Some(pid) = pending.pop() {
        if !seen.insert(pid) {
            continue;
        }
        let Ok(tasks) = std::fs::read_dir(proc_root.join(pid.to_string()).join("task")) else {
            continue;
        };
        for task in tasks.flatten() {
            if let Ok(children) = std::fs::read_to_string(task.path().join("children")) {
                pending.extend(
                    children
                        .split_whitespace()
                        .filter_map(|child| child.parse::<u32>().ok()),
                );
            }
        }
    }
    seen.into_iter().collect()
}

fn tree_cpu_ns(proc_root: &Path, pids: &[u32]) -> u64 {
    let mut total = 0;
    for pid in process_tree(proc_root, pids) {
        let Ok(tasks) = std::fs::read_dir(proc_root.join(pid.to_string()).join("task")) else {
            continue;
        };
        for task in tasks.flatten() {
            total += std::fs::read_to_string(task.path().join("schedstat"))
                .ok()
                .and_then(|text| text.split_whitespace().next()?.parse::<u64>().ok())
                .unwrap_or(0);
        }
    }
    total
}

fn resident_bytes(proc_root: &Path, pids: &[u32]) -> Option<u64> {
    let mut total = None;
    for pid in process_tree(proc_root, pids) {
        let Ok(status) = std::fs::read_to_string(proc_root.join(pid.to_string()).join("status"))
        else {
            continue;
        };
        let kilobytes = status
            .lines()
            .find_map(|line| line.strip_prefix("VmRSS:"))
            .and_then(|value| value.trim().strip_suffix("kB"))
            .and_then(|value| value.trim().parse::<u64>().ok());
        if let Some(kilobytes) = kilobytes {
            total = Some(total.unwrap_or(0) + kilobytes * 1024);
        }
    }
    total
}

fn unix_ms(at: SystemTime) -> i64 {
    at.duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as i64)
}

type StopSignal = Arc<(Mutex<bool>, Condvar)>;

pub struct CpuAndMemorySampler {
    interval: Duration,
    source: String,
    started_unix_ms: i64,
    stop: StopSignal,
    thread: Option<JoinHandle<Vec<CpuAndMemorySample>>>,
}

impl CpuAndMemorySampler {
    pub fn start(interval: Duration, source: SampledSource) -> CpuAndMemorySampler {
        let description = source.describe();
        let mut read = source.reader();
        let stop: StopSignal = Arc::new((Mutex::new(false), Condvar::new()));
        let first = read();
        let started = Instant::now();
        let started_unix_ms = unix_ms(SystemTime::now());
        let thread = {
            let stop = Arc::clone(&stop);
            std::thread::Builder::new()
                .name("cpu-and-memory-sampler".into())
                .spawn(move || sample_until_stopped(interval, read, first, started, &stop))
                .ok()
        };
        CpuAndMemorySampler {
            interval,
            source: description,
            started_unix_ms,
            stop,
            thread,
        }
    }

    pub fn finish(mut self) -> CpuAndMemoryOverTime {
        self.signal_stop();
        let samples = self
            .thread
            .take()
            .and_then(|thread| thread.join().ok())
            .unwrap_or_default();
        CpuAndMemoryOverTime {
            interval_ms: self.interval.as_millis() as u64,
            source: self.source.clone(),
            started_unix_ms: self.started_unix_ms,
            summary: summarize(&samples),
            samples,
        }
    }

    fn signal_stop(&self) {
        let (stopped, wake) = &*self.stop;
        *stopped.lock().unwrap_or_else(PoisonError::into_inner) = true;
        wake.notify_all();
    }
}

impl Drop for CpuAndMemorySampler {
    fn drop(&mut self) {
        self.signal_stop();
    }
}

fn sample_until_stopped(
    interval: Duration,
    mut read: Box<dyn FnMut() -> Reading + Send>,
    first: Reading,
    started: Instant,
    stop: &(Mutex<bool>, Condvar),
) -> Vec<CpuAndMemorySample> {
    let (stopped, wake) = stop;
    let mut samples = Vec::new();
    let mut previous_cpu_ns = first.cpu_ns;
    let mut previous_at = started;
    let mut next = started + interval;
    loop {
        let mut guard = stopped.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            if *guard {
                return samples;
            }
            let now = Instant::now();
            if now >= next {
                break;
            }
            guard = wake
                .wait_timeout(guard, next - now)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        drop(guard);
        let reading = read();
        let at = Instant::now();
        let seconds = at.duration_since(previous_at).as_secs_f64();
        let cpu_seconds = match (previous_cpu_ns, reading.cpu_ns) {
            (Some(before), Some(after)) if after >= before => Some((after - before) as f64 / 1e9),
            _ => None,
        };
        samples.push(CpuAndMemorySample {
            unix_ms: unix_ms(SystemTime::now()),
            interval_ms: seconds * 1000.0,
            cpu_seconds,
            cores: cpu_seconds
                .filter(|_| seconds > 0.0)
                .map(|cpu| cpu / seconds),
            memory_bytes: reading.memory_bytes,
        });
        previous_cpu_ns = reading.cpu_ns;
        previous_at = at;
        next = (next + interval).max(Instant::now());
    }
}

pub const OVER_TIME_CSV_HEADER: &str = "system,arm,workload,measurement,source,interval_ms,samples,seconds_with_cpu,cpu_seconds,mean_cores,median_cores,p95_cores,p99_cores,peak_cores,median_memory_bytes,p95_memory_bytes,p99_memory_bytes,peak_memory_bytes";

pub const OVER_TIME_CSV: &str = "cpu-and-memory-over-time.csv";

#[derive(Debug, Clone, PartialEq)]
pub struct OverTimeRow {
    pub system: String,
    pub arm: String,
    pub workload: String,
    pub measurement: Option<usize>,
    pub over_time: CpuAndMemoryOverTime,
}

pub fn over_time_csv(rows: &[OverTimeRow]) -> String {
    let mut writer = csv::Writer::from_writer(Vec::new());
    let header: Vec<&str> = OVER_TIME_CSV_HEADER.split(',').collect();
    writer.write_record(&header).expect("writing CSV to memory");
    let number = |value: Option<f64>| value.map_or_else(String::new, |value| value.to_string());
    let bytes = |value: Option<u64>| value.map_or_else(String::new, |value| value.to_string());
    for row in rows {
        let summary = &row.over_time.summary;
        writer
            .write_record([
                row.system.clone(),
                row.arm.clone(),
                row.workload.clone(),
                row.measurement
                    .map_or_else(String::new, |measurement| measurement.to_string()),
                row.over_time.source.clone(),
                row.over_time.interval_ms.to_string(),
                summary.samples.to_string(),
                summary.seconds_with_cpu.to_string(),
                number(summary.cpu_seconds),
                number(summary.mean_cores),
                number(summary.median_cores),
                number(summary.p95_cores),
                number(summary.p99_cores),
                number(summary.peak_cores),
                bytes(summary.median_memory_bytes),
                bytes(summary.p95_memory_bytes),
                bytes(summary.p99_memory_bytes),
                bytes(summary.peak_memory_bytes),
            ])
            .expect("writing CSV to memory");
    }
    String::from_utf8(writer.into_inner().expect("writing CSV to memory"))
        .expect("CSV of UTF-8 fields")
}

pub fn write_over_time_csv(
    directory: &Path,
    rows: &[OverTimeRow],
) -> std::io::Result<Option<PathBuf>> {
    if rows.is_empty() {
        return Ok(None);
    }
    let path = directory.join(OVER_TIME_CSV);
    std::fs::write(&path, over_time_csv(rows))?;
    Ok(Some(path))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let directory = std::env::temp_dir().join(format!(
            "aqpbm-cpu-and-memory-over-time-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        directory
    }

    fn write_group(directory: &Path, usage_usec: u64, memory_bytes: u64) {
        for (name, text) in [
            (
                "cpu.stat",
                format!("usage_usec {usage_usec}\nnr_throttled 0\n"),
            ),
            ("memory.current", format!("{memory_bytes}\n")),
        ] {
            let written = directory.join(format!("{name}.written"));
            std::fs::write(&written, text).unwrap();
            std::fs::rename(&written, directory.join(name)).unwrap();
        }
    }

    fn sample(
        interval_ms: f64,
        cpu_seconds: Option<f64>,
        memory_bytes: Option<u64>,
    ) -> CpuAndMemorySample {
        CpuAndMemorySample {
            unix_ms: 0,
            interval_ms,
            cpu_seconds,
            cores: cpu_seconds.map(|cpu| cpu / (interval_ms / 1000.0)),
            memory_bytes,
        }
    }

    #[test]
    fn the_summary_is_cpu_seconds_over_sampled_seconds_and_nearest_rank_percentiles() {
        let samples = vec![
            sample(1000.0, Some(0.5), Some(100)),
            sample(1000.0, Some(2.0), Some(300)),
            sample(1000.0, None, Some(200)),
            sample(2000.0, Some(1.0), None),
        ];
        let summary = summarize(&samples);
        assert_eq!(summary.samples, 4);
        assert_eq!(summary.seconds_with_cpu, 4.0);
        assert_eq!(summary.cpu_seconds, Some(3.5));
        assert_eq!(summary.mean_cores, Some(3.5 / 4.0));
        assert_eq!(summary.median_cores, Some(0.5));
        assert_eq!(summary.peak_cores, Some(2.0));
        assert_eq!(summary.p99_cores, Some(2.0));
        assert_eq!(summary.median_memory_bytes, Some(200));
        assert_eq!(summary.peak_memory_bytes, Some(300));
        assert_eq!(summarize(&[]), CpuAndMemoryOverTimeSummary::default());
    }

    #[test]
    fn a_cgroup_is_sampled_each_interval_and_a_restarted_counter_gives_no_cpu() {
        let directory = scratch("cgroup");
        write_group(&directory, 1_000_000, 4096);
        let sampler = CpuAndMemorySampler::start(
            Duration::from_millis(200),
            SampledSource::Cgroups(vec![CgroupSource::Local(directory.clone())]),
        );
        std::thread::sleep(Duration::from_millis(100));
        write_group(&directory, 1_030_000, 8192);
        std::thread::sleep(Duration::from_millis(200));
        write_group(&directory, 10, 2048);
        std::thread::sleep(Duration::from_millis(200));
        let over_time = sampler.finish();
        assert_eq!(over_time.interval_ms, 200);
        assert!(
            over_time.source.starts_with("cgroup "),
            "{}",
            over_time.source
        );
        let samples = &over_time.samples;
        assert!(samples.len() >= 2, "{samples:?}");
        assert_eq!(samples[0].cpu_seconds, Some(0.03));
        assert_eq!(samples[0].memory_bytes, Some(8192));
        let cores = samples[0].cores.unwrap();
        assert!((cores - 0.03 / (samples[0].interval_ms / 1000.0)).abs() < 1e-9);
        assert_eq!(samples[1].cpu_seconds, None);
        assert_eq!(samples[1].memory_bytes, Some(2048));
        assert_eq!(over_time.summary, summarize(samples));
        assert!(samples
            .windows(2)
            .all(|pair| pair[0].unix_ms <= pair[1].unix_ms));
    }

    #[test]
    fn an_unreadable_group_gives_samples_without_values() {
        let directory = scratch("missing").join("no-such-group");
        let over_time = {
            let sampler = CpuAndMemorySampler::start(
                Duration::from_millis(10),
                SampledSource::Cgroups(vec![CgroupSource::Local(directory)]),
            );
            std::thread::sleep(Duration::from_millis(35));
            sampler.finish()
        };
        assert!(!over_time.samples.is_empty());
        assert!(over_time
            .samples
            .iter()
            .all(|s| s.cpu_seconds.is_none() && s.memory_bytes.is_none()));
        assert_eq!(over_time.summary.cpu_seconds, None);
    }

    #[test]
    fn the_series_round_trips_through_json_and_lists_one_row_per_series() {
        let samples = vec![sample(1000.0, Some(1.5), Some(1 << 20))];
        let over_time = CpuAndMemoryOverTime {
            interval_ms: 1000,
            source: "cgroup /sys/fs/cgroup/a, b".into(),
            started_unix_ms: 1_700_000_000_000,
            summary: summarize(&samples),
            samples,
        };
        let json = serde_json::to_value(&over_time).unwrap();
        assert_eq!(json["samples"][0]["cores"], 1.5);
        assert_eq!(json["summary"]["peak_memory_bytes"], 1 << 20);
        let back: CpuAndMemoryOverTime = serde_json::from_value(json).unwrap();
        assert_eq!(back, over_time);
        let csv = over_time_csv(&[OverTimeRow {
            system: "victoriametrics".into(),
            arm: "exact".into(),
            workload: "w".into(),
            measurement: None,
            over_time,
        }]);
        let lines: Vec<&str> = csv.lines().collect();
        assert_eq!(lines[0], OVER_TIME_CSV_HEADER);
        assert_eq!(
            lines[1],
            "victoriametrics,exact,w,,\"cgroup /sys/fs/cgroup/a, b\",1000,1,1,1.5,1.5,1.5,1.5,1.5,1.5,1048576,1048576,1048576,1048576"
        );
        let directory = scratch("csv");
        assert_eq!(write_over_time_csv(&directory, &[]).unwrap(), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_process_is_sampled_from_proc() {
        let mut child = std::process::Command::new("sh")
            .args(["-c", "i=0; while [ $i -lt 2000000 ]; do i=$((i+1)); done"])
            .spawn()
            .unwrap();
        let sampler = CpuAndMemorySampler::start(
            Duration::from_millis(50),
            SampledSource::Processes {
                pids: vec![child.id()],
                files: ProcessCpuFiles::os(),
            },
        );
        std::thread::sleep(Duration::from_millis(220));
        let over_time = sampler.finish();
        let _ = child.kill();
        let _ = child.wait();
        assert!(over_time.samples.len() >= 3, "{over_time:?}");
        let first = &over_time.samples[0];
        assert!(
            first.memory_bytes.is_some_and(|bytes| bytes > 0),
            "{first:?}"
        );
        assert!(over_time
            .summary
            .peak_cores
            .is_some_and(|cores| cores > 0.0));
    }
}
