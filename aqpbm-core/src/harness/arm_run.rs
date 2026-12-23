//! One arm of one workload, run under the protocol: install, ingest every
//! refresh chunk, evaluate at every time, and record the costs the harness
//! measured.

use std::path::Path;

use crate::harness::cgroup::{CgroupCpu, CgroupMemory, CgroupSource};
use crate::harness::cpu_by_thread_name::{
    CpuByThreadName, ServerThreads, ThreadCpuReading, ThreadGroup,
};
use crate::harness::data::{workload_sample_chunks, DataError, PreparedDataLocation};
use crate::harness::engine::{
    Answers, ArmSpec, CpuAccounting, EngineError, EngineUnderTest, InstalledArm, MeasuredUsage,
    WorkloadSpec,
};
use crate::harness::protocol::{
    job_over_runs, processes_memory, CoreLoad, EngineClock, JobRecord, LoadProbe,
    MeasurementClocks, Protocol, ProtocolError,
};
use crate::harness::records::ArmResult;

/// When to ingest and when to evaluate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArmSchedule {
    /// Ingest in chunks `(end - refresh_ms, end]`.
    pub refresh_ms: u64,
    /// Evaluate at these times, ascending; each after the chunk that ends there.
    pub evaluate_at_ms: Vec<i64>,
}

impl ArmSchedule {
    /// The schedule every engine run uses for `workload`: refresh every evaluation
    /// interval, and evaluate at every multiple of the interval
    /// (`t mod interval = 0`) from the data start plus the longest window
    /// through the data end; with `each_query_from_own_window`, from the data
    /// start plus the shortest window, each query asked only from the data
    /// start plus its own window ([`WorkloadSpec::queries_due_at`]).
    /// The data start must be a multiple of the interval, so each evaluation
    /// time is a chunk end.
    /// Example: windows 30 s and 20 s, every 10 s, data from 0 ms for
    /// 120 s: refresh 10 s, evaluations at 30,000, 40,000, ..., 120,000 ms;
    /// with `each_query_from_own_window`, at 20,000, 30,000, ..., 120,000 ms,
    /// the 30 s query asked from 30,000 ms.
    pub fn for_workload(workload: &WorkloadSpec) -> Result<ArmSchedule, ScheduleError> {
        let first = workload.queries.first().ok_or(ScheduleError::NoQueries {
            workload: workload.name.clone(),
        })?;
        let interval_ms = first.evaluation_interval_ms;
        if interval_ms == 0 {
            return Err(ScheduleError::ZeroInterval {
                query: first.id.clone(),
            });
        }
        if let Some(other) = workload
            .queries
            .iter()
            .find(|query| query.evaluation_interval_ms != interval_ms)
        {
            return Err(ScheduleError::MixedEvaluationIntervals {
                workload: workload.name.clone(),
                first_ms: interval_ms,
                other_ms: other.evaluation_interval_ms,
                other_query: other.id.clone(),
            });
        }
        let longest_window_ms = workload
            .queries
            .iter()
            .map(|q| q.window_ms)
            .max()
            .unwrap_or(0);
        let first_window_ms = if workload.each_query_from_own_window {
            workload
                .queries
                .iter()
                .map(|q| q.window_ms)
                .min()
                .unwrap_or(0)
        } else {
            longest_window_ms
        };
        let start_ms = workload.data_start_ms().ok_or(ScheduleError::NoData {
            workload: workload.name.clone(),
        })?;
        let end_ms = workload.data_end_ms().unwrap_or(start_ms);
        let interval = interval_ms as i64;
        // Chunks end at `start + k * refresh`; with an unaligned start an
        // evaluation would run after a chunk holding later samples.
        if start_ms.rem_euclid(interval) != 0 {
            return Err(ScheduleError::UnalignedStart {
                workload: workload.name.clone(),
                start_ms,
                interval_ms,
            });
        }
        let on_or_after = |earliest_ms: i64| {
            earliest_ms.div_euclid(interval) * interval
                + if earliest_ms.rem_euclid(interval) == 0 {
                    0
                } else {
                    interval
                }
        };
        if on_or_after(start_ms + longest_window_ms as i64) > end_ms {
            return Err(ScheduleError::NoEvaluationTime {
                workload: workload.name.clone(),
                longest_window_ms,
                data_ms: (end_ms - start_ms) as u64,
            });
        }
        let first_ms = on_or_after(start_ms + first_window_ms as i64);
        let evaluate_at_ms: Vec<i64> = (0..)
            .map(|k| first_ms + k * interval)
            .take_while(|&at_ms| at_ms <= end_ms)
            .collect();
        Ok(ArmSchedule {
            refresh_ms: interval_ms,
            evaluate_at_ms,
        })
    }
}

/// A workload no schedule fits.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ScheduleError {
    #[error("workload {workload} has no queries")]
    NoQueries { workload: String },
    #[error("workload {workload} has no data")]
    NoData { workload: String },
    #[error("query {query} has an evaluation interval of 0 ms")]
    ZeroInterval { query: String },
    /// Every query of a workload is evaluated at every evaluation time, so
    /// one interval per workload; split the workload instead.
    #[error("workload {workload}: query {other_query} runs every {other_ms} ms but the first query every {first_ms} ms; one interval per workload")]
    MixedEvaluationIntervals {
        workload: String,
        first_ms: u64,
        other_ms: u64,
        other_query: String,
    },
    /// The data must start on a multiple of the evaluation interval, so
    /// every evaluation time is a chunk end.
    #[error("workload {workload}: data starts at {start_ms} ms, not a multiple of the evaluation interval {interval_ms} ms")]
    UnalignedStart {
        workload: String,
        start_ms: i64,
        interval_ms: u64,
    },
    #[error("workload {workload}: the longest window ({longest_window_ms} ms) leaves no evaluation time inside {data_ms} ms of data")]
    NoEvaluationTime {
        workload: String,
        longest_window_ms: u64,
        data_ms: u64,
    },
}

/// Runs `arm` of `workload` on `engine` pinned to `core`. Each measured run
/// installs the arm afresh, so ingest stays a first ingest; the answers come
/// from the last measured run.
///
/// The engine is measured on the clock its [`EngineUnderTest::cpu_accounting`]
/// names: `clocks.calling_thread` for `CallingThread`, and for
/// `Processes(pids)` a clock over the server pids under `clocks.process_cpu_files` that
/// `run_arm` builds itself, never the harness process.
///
/// Every run gets its own install up front (an engine that holds one
/// install at a time runs the arm once per run, one install after
/// another), and each step (one refresh chunk, or one evaluation) is one
/// protocol job whose k-th call goes to install k. Example: warm-up 1 and
/// 5 runs install 6 arms; the job of chunk 3 ingests chunk 3 into each of
/// them in turn and records the 5 measured calls. An evaluation time runs
/// after the chunk that ends at or after it.
///
/// Memory: all `warmup_runs + measured_runs` installs are held at once, so a
/// run needs that many times the memory of one arm (6× with the default
/// protocol). Installing them one after another instead would make a
/// protocol job span whole runs rather than one step, so the idle check and
/// the median would no longer be per step. Because consecutive calls go to
/// different installs, each call starts with the previous install's data in
/// the caches, not its own: steps are measured with cold caches, as a
/// refresh that runs after other work.
///
/// Answers: each call's answers are moved out of the timed call and freed
/// after the job, so freeing them is never charged to a step; the last
/// run's answers are kept.
///
/// Idle checks: consecutive jobs share a sample, the after-sample of one job
/// is the before-sample of the next, so each step costs one sampling interval
/// of the probe (100 ms with the OS probe).
#[allow(clippy::too_many_arguments)]
pub fn run_arm(
    engine: &dyn EngineUnderTest,
    workload: &WorkloadSpec,
    data_root: &Path,
    prepared: &PreparedDataLocation,
    arm: &ArmSpec,
    schedule: &ArmSchedule,
    protocol: &Protocol,
    core: impl Into<Option<usize>>,
    probe: &mut dyn LoadProbe,
    clocks: &MeasurementClocks,
) -> Result<ArmResult, ArmRunError> {
    let core = core.into();
    protocol.check_run_count()?;
    let data_ms = workload.data_duration_ms();
    if data_ms == 0 {
        return Err(ArmRunError::NoData {
            workload: workload.name.clone(),
        });
    }
    let clock = clocks.clock_for(&engine.cpu_accounting())?;
    let server_cgroup = match engine.cpu_accounting() {
        CpuAccounting::Cgroup(source) => Some(ServerGroup::new(
            source,
            engine.cpu_by_thread_name(),
            &clocks.process_cpu_files.proc_root,
        )),
        _ => None,
    };
    let mut server_before = server_cgroup
        .as_ref()
        .map(ServerBaseline::read)
        .transpose()?;
    let server_pids = match engine.cpu_accounting() {
        CpuAccounting::Processes(pids) => Some(pids),
        _ => None,
    };
    let read_process_memory = || {
        server_pids
            .as_ref()
            .map(|pids| processes_memory(&clocks.process_cpu_files.proc_root, pids))
            .transpose()
    };
    let process_memory_before = read_process_memory()?;
    let Steps {
        mut installs,
        ingest,
        evaluate,
        answers,
        ingested_samples,
        server_cpu_ns_of_earlier_installs,
        server_threads_of_earlier_installs,
        server_reading_at_last_install,
    } = if engine.holds_one_install_at_a_time() {
        steps_one_install_at_a_time(
            engine,
            workload,
            data_root,
            prepared,
            arm,
            schedule,
            protocol,
            core,
            probe,
            &clock,
            server_cgroup.as_ref().zip(server_before.as_mut()),
        )?
    } else {
        steps_on_every_install_at_once(
            engine,
            workload,
            data_root,
            prepared,
            arm,
            schedule,
            protocol,
            core,
            probe,
            &clock,
            server_cgroup.as_ref().zip(server_before.as_mut()),
        )?
    };

    let last = installs.last_mut().expect("at least one measured run");
    let footprint = last.footprint()?;
    let server_after = server_cgroup
        .as_ref()
        .map(|server| {
            let cpu = server.source.cpu()?;
            let reading = GroupReading {
                directory_inode: None,
                cpu,
                threads: server.read_threads()?,
            };
            Ok::<_, ProtocolError>((reading, server.source.memory()?))
        })
        .transpose()?;
    let reading_at_last_install = server_before.as_ref().map(|before| {
        server_reading_at_last_install
            .clone()
            .unwrap_or_else(|| before.reading.clone())
    });
    let server_cpu_ns_whole_arm = reading_at_last_install
        .as_ref()
        .zip(server_after.as_ref())
        .map(|(started, (after, _))| {
            server_cpu_ns_of_earlier_installs
                + after.cpu.usage_ns.saturating_sub(started.cpu.usage_ns)
        });
    let server_cpu_by_thread_name_whole_arm = server_cgroup
        .as_ref()
        .zip(reading_at_last_install.as_ref().zip(server_after.as_ref()))
        .and_then(|(server, (started, (after, _)))| {
            let mut whole_arm = server_threads_of_earlier_installs.unwrap_or_default();
            whole_arm.add(&server.threads_between(started, after)?);
            Some(whole_arm)
        });
    let process_memory_after = read_process_memory()?;
    let data_seconds = data_ms as f64 / 1_000.0;
    let usage = MeasuredUsage {
        ingest_cpu_ns_per_second: median_cpu_ns(&ingest, &clock) / data_seconds,
        query_cpu_ns_per_second: median_cpu_ns(&evaluate, &clock) / data_seconds,
        held_bytes: footprint.view_bytes + footprint.raw_retained_bytes,
    };
    Ok(ArmResult {
        engine: engine.description().id,
        workload: workload.name.clone(),
        arm: arm.name.clone(),
        plan: last.plan_summary(),
        predicted: last.predicted(),
        measured_engine_cost_per_second: last.price(&usage),
        node_profiles: last.node_profiles(),
        ingest,
        evaluate,
        answers,
        footprint,
        ingested_samples,
        server_memory_before: server_before.map(|before| before.memory),
        server_memory_after: server_after.map(|(_, memory)| memory),
        server_process_memory_before: process_memory_before,
        server_process_memory_after: process_memory_after,
        server_cpu_ns_whole_arm,
        server_cpu_by_thread_name_whole_arm,
        cpu_and_memory_over_time: None,
        cpu_source: clock.cpu_source(),
        installs_held: installs.len() as u32,
    })
}

#[derive(Debug, Clone)]
struct ServerGroup {
    source: CgroupSource,
    threads: Option<ServerThreads>,
}

impl ServerGroup {
    fn new(source: CgroupSource, groups: Vec<ThreadGroup>, proc_root: &Path) -> ServerGroup {
        let threads = (!groups.is_empty()).then(|| ServerThreads {
            source: source.clone(),
            proc_root: proc_root.to_path_buf(),
            groups,
        });
        ServerGroup { source, threads }
    }

    fn read_threads(&self) -> Result<Option<ThreadCpuReading>, ProtocolError> {
        Ok(self.threads.as_ref().map(ServerThreads::read).transpose()?)
    }

    fn threads_between(&self, start: &GroupReading, end: &GroupReading) -> Option<CpuByThreadName> {
        Some(
            self.threads
                .as_ref()?
                .between(start.threads.as_ref()?, end.threads.as_ref()?),
        )
    }
}

#[derive(Debug, Clone)]
struct GroupReading {
    directory_inode: Option<u64>,
    cpu: CgroupCpu,
    threads: Option<ThreadCpuReading>,
}

impl GroupReading {
    fn read(server: &ServerGroup) -> Result<GroupReading, ProtocolError> {
        Ok(GroupReading {
            directory_inode: server.source.directory_inode()?,
            cpu: server.source.cpu()?,
            threads: server.read_threads()?,
        })
    }

    fn group_recreated_since(&self, earlier: &GroupReading) -> bool {
        self.directory_inode != earlier.directory_inode
            || self.cpu.usage_ns < earlier.cpu.usage_ns
            || self.cpu.nr_throttled < earlier.cpu.nr_throttled
    }
}

#[derive(Debug, Clone)]
struct ServerBaseline {
    reading: GroupReading,
    memory: CgroupMemory,
}

impl ServerBaseline {
    fn read(server: &ServerGroup) -> Result<ServerBaseline, ProtocolError> {
        let reading = GroupReading::read(server)?;
        Ok(ServerBaseline {
            reading,
            memory: server.source.memory()?,
        })
    }
}

fn take_baseline_again_if_recreated(
    server: &ServerGroup,
    before_install: &GroupReading,
    clock: &EngineClock,
    baseline: &mut ServerBaseline,
) -> Result<(GroupReading, bool), ProtocolError> {
    let after_install = GroupReading::read(server)?;
    let recreated = after_install.group_recreated_since(before_install);
    if recreated {
        *baseline = ServerBaseline {
            reading: after_install.clone(),
            memory: server.source.memory()?,
        };
        if let EngineClock::Cgroup(clock) = clock {
            clock.take_baseline_again()?;
        }
    }
    Ok((after_install, recreated))
}

struct Steps {
    installs: Vec<Box<dyn InstalledArm>>,
    ingest: Vec<JobRecord>,
    evaluate: Vec<JobRecord>,
    answers: Vec<(i64, Answers)>,
    ingested_samples: u64,
    server_cpu_ns_of_earlier_installs: u64,
    server_threads_of_earlier_installs: Option<CpuByThreadName>,
    server_reading_at_last_install: Option<GroupReading>,
}

#[allow(clippy::too_many_arguments)]
fn steps_on_every_install_at_once(
    engine: &dyn EngineUnderTest,
    workload: &WorkloadSpec,
    data_root: &Path,
    prepared: &PreparedDataLocation,
    arm: &ArmSpec,
    schedule: &ArmSchedule,
    protocol: &Protocol,
    core: Option<usize>,
    probe: &mut dyn LoadProbe,
    clock: &EngineClock,
    server: Option<(&ServerGroup, &mut ServerBaseline)>,
) -> Result<Steps, ArmRunError> {
    let runs = (protocol.warmup_runs + protocol.measured_runs) as usize;
    let mut installs: Vec<Box<dyn InstalledArm>> = (0..runs)
        .map(|_| engine.install(workload, arm))
        .collect::<Result<_, _>>()?;
    if let Some((server, baseline)) = server {
        let before_installs = baseline.reading.clone();
        take_baseline_again_if_recreated(server, &before_installs, clock, baseline)?;
    }

    let mut ingest = Vec::new();
    let mut ingested_samples: u64 = 0;
    let mut evaluate = Vec::new();
    let mut answers = Vec::new();
    // The after-sample of the last job, the before-sample of the next.
    let mut load: Option<CoreLoad> = None;
    let mut pending_evaluations = schedule.evaluate_at_ms.iter().copied().peekable();
    let mut evaluate_at = |at_ms: i64,
                           installs: &mut Vec<Box<dyn InstalledArm>>,
                           probe: &mut dyn LoadProbe,
                           load: &mut Option<CoreLoad>|
     -> Result<(), ArmRunError> {
        // Every call's answers, reserved up front so the timed calls only
        // move into it; freed after the job, outside every timed window.
        let mut answers_per_call: Vec<Answers> = Vec::with_capacity(runs);
        let job = protocol.run_next_job(core, probe, *load, clock, &mut || {
            let (step_answers, report) = installs[answers_per_call.len()].evaluate(at_ms)?;
            answers_per_call.push(step_answers);
            Ok(report)
        })?;
        *load = Some(job.load_after());
        evaluate.push(job);
        let last_answers = answers_per_call.pop().expect("at least one measured run");
        drop(answers_per_call);
        answers.push((at_ms, last_answers));
        Ok(())
    };
    for chunk in workload_sample_chunks(workload, data_root, prepared, schedule.refresh_ms)? {
        let chunk = chunk?;
        ingested_samples += chunk.samples.len() as u64;
        let mut call = 0;
        let job = protocol.run_next_job(core, probe, load, clock, &mut || {
            let install = &mut installs[call];
            let report = install
                .ingest(&chunk)
                .and_then(|report| install.flush().map(|_| report));
            call += 1;
            report
        })?;
        load = Some(job.load_after());
        ingest.push(job);
        while let Some(at_ms) = pending_evaluations.next_if(|&at_ms| at_ms <= chunk.end_ms) {
            evaluate_at(at_ms, &mut installs, probe, &mut load)?;
        }
    }
    for at_ms in pending_evaluations {
        evaluate_at(at_ms, &mut installs, probe, &mut load)?;
    }
    Ok(Steps {
        installs,
        ingest,
        evaluate,
        answers,
        ingested_samples,
        server_cpu_ns_of_earlier_installs: 0,
        server_threads_of_earlier_installs: None,
        server_reading_at_last_install: None,
    })
}

#[allow(clippy::too_many_arguments)]
fn steps_one_install_at_a_time(
    engine: &dyn EngineUnderTest,
    workload: &WorkloadSpec,
    data_root: &Path,
    prepared: &PreparedDataLocation,
    arm: &ArmSpec,
    schedule: &ArmSchedule,
    protocol: &Protocol,
    core: Option<usize>,
    probe: &mut dyn LoadProbe,
    clock: &EngineClock,
    mut server: Option<(&ServerGroup, &mut ServerBaseline)>,
) -> Result<Steps, ArmRunError> {
    let one_call = Protocol {
        warmup_runs: 0,
        measured_runs: 1,
        ..protocol.clone()
    };
    let mut measured_ingest: Vec<Vec<JobRecord>> = Vec::new();
    let mut measured_evaluate: Vec<Vec<JobRecord>> = Vec::new();
    let mut last: Option<Box<dyn InstalledArm>> = None;
    let mut answers = Vec::new();
    let mut ingested_samples = 0;
    let mut server_cpu_ns_of_earlier_installs = 0;
    let mut server_threads_of_earlier_installs: Option<CpuByThreadName> = None;
    let mut server_reading_at_last_install = server
        .as_ref()
        .map(|(_, baseline)| baseline.reading.clone());
    let mut reading_before_install = server
        .as_ref()
        .map(|(_, baseline)| baseline.reading.clone());
    for run in 0..protocol.warmup_runs + protocol.measured_runs {
        if let Some(previous) = last.take() {
            reading_before_install = server
                .as_ref()
                .map(|(server, _)| GroupReading::read(server))
                .transpose()?;
            if let (Some((server, _)), Some(started), Some(ended)) = (
                server.as_ref(),
                server_reading_at_last_install.as_ref(),
                reading_before_install.as_ref(),
            ) {
                server_cpu_ns_of_earlier_installs +=
                    ended.cpu.usage_ns.saturating_sub(started.cpu.usage_ns);
                if let Some(between) = server.threads_between(started, ended) {
                    server_threads_of_earlier_installs
                        .get_or_insert_with(CpuByThreadName::default)
                        .add(&between);
                }
            }
            drop(previous);
        }
        let mut install = engine.install(workload, arm)?;
        if let (Some((server, baseline)), Some(before_install)) =
            (server.as_mut(), reading_before_install.as_ref())
        {
            let (after_install, recreated) =
                take_baseline_again_if_recreated(server, before_install, clock, baseline)?;
            if run > 0 || recreated {
                server_reading_at_last_install = Some(after_install);
            }
        }
        answers.clear();
        ingested_samples = 0;
        let mut ingest = Vec::new();
        let mut evaluate = Vec::new();
        let mut load: Option<CoreLoad> = None;
        let mut pending_evaluations = schedule.evaluate_at_ms.iter().copied().peekable();
        let mut evaluate_at = |at_ms: i64,
                               install: &mut Box<dyn InstalledArm>,
                               probe: &mut dyn LoadProbe,
                               load: &mut Option<CoreLoad>|
         -> Result<(), ArmRunError> {
            let mut step_answers = None;
            let job = one_call.run_next_job(core, probe, *load, clock, &mut || {
                let (call_answers, report) = install.evaluate(at_ms)?;
                step_answers = Some(call_answers);
                Ok(report)
            })?;
            *load = Some(job.load_after());
            evaluate.push(job);
            answers.push((at_ms, step_answers.expect("one measured call")));
            Ok(())
        };
        for chunk in workload_sample_chunks(workload, data_root, prepared, schedule.refresh_ms)? {
            let chunk = chunk?;
            ingested_samples += chunk.samples.len() as u64;
            let job = one_call.run_next_job(core, probe, load, clock, &mut || {
                install
                    .ingest(&chunk)
                    .and_then(|report| install.flush().map(|_| report))
            })?;
            load = Some(job.load_after());
            ingest.push(job);
            while let Some(at_ms) = pending_evaluations.next_if(|&at_ms| at_ms <= chunk.end_ms) {
                evaluate_at(at_ms, &mut install, probe, &mut load)?;
            }
        }
        for at_ms in pending_evaluations {
            evaluate_at(at_ms, &mut install, probe, &mut load)?;
        }
        if run >= protocol.warmup_runs {
            measured_ingest.push(ingest);
            measured_evaluate.push(evaluate);
        }
        last = Some(install);
    }
    let over_runs = |runs: Vec<Vec<JobRecord>>| -> Vec<JobRecord> {
        let steps = runs.iter().map(Vec::len).min().unwrap_or(0);
        (0..steps)
            .map(|step| {
                let calls: Vec<&JobRecord> = runs.iter().map(|jobs| &jobs[step]).collect();
                job_over_runs(&calls, clock)
            })
            .collect()
    };
    Ok(Steps {
        installs: last.into_iter().collect(),
        ingest: over_runs(measured_ingest),
        evaluate: over_runs(measured_evaluate),
        answers,
        ingested_samples,
        server_cpu_ns_of_earlier_installs,
        server_threads_of_earlier_installs,
        server_reading_at_last_install,
    })
}

/// The summed median CPU of `jobs`, on the clock the medians were taken on.
fn median_cpu_ns(jobs: &[JobRecord], clock: &EngineClock) -> f64 {
    jobs.iter()
        .map(|job| clock.engine_cpu_ns(&job.median) as f64)
        .sum()
}

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum ArmRunError {
    #[error(transparent)]
    Engine(#[from] EngineError),
    #[error(transparent)]
    Protocol(#[from] ProtocolError),
    #[error(transparent)]
    Data(#[from] DataError),
    /// A workload whose data last 0 ms: its costs per second of data would be
    /// infinite.
    #[error("workload {workload} has no data (duration 0 ms), so its cost per second of data is undefined")]
    NoData { workload: String },
}
