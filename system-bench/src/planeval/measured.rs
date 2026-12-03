use std::collections::BTreeMap;

use anyhow::{anyhow, Result};
use aqpbm_core::harness::engine::{EngineError, StepReport};
use aqpbm_core::harness::protocol::{
    EngineClock, JobMark, JobRecord, LoadProbe, NoIdleCheck, OsCpuClock, OsLoadProbe, Protocol,
};
use usecase_study::output::JobMeasurement;

static CALLING_THREAD: OsCpuClock = OsCpuClock;

const NET_SECONDS: &str = "net";

pub struct EvaluationProtocol {
    protocol: Protocol,
    core: Option<usize>,
    probe: Box<dyn LoadProbe>,
    last: Option<JobRecord>,
}

impl EvaluationProtocol {
    pub fn new(protocol: Protocol, core: Option<usize>) -> EvaluationProtocol {
        let probe: Box<dyn LoadProbe> = match core {
            Some(_) => Box::new(OsLoadProbe::default()),
            None => Box::new(NoIdleCheck),
        };
        EvaluationProtocol {
            protocol,
            core,
            probe,
            last: None,
        }
    }

    pub fn single_run() -> EvaluationProtocol {
        EvaluationProtocol::new(
            Protocol {
                warmup_runs: 0,
                measured_runs: 1,
                ..Protocol::default()
            },
            None,
        )
    }

    pub fn run<T>(
        &mut self,
        repeat: bool,
        job: &mut dyn FnMut() -> Result<(T, f64)>,
    ) -> Result<(T, f64, JobMeasurement)> {
        let protocol = if repeat {
            self.protocol.clone()
        } else {
            Protocol {
                warmup_runs: 0,
                measured_runs: 1,
                ..self.protocol.clone()
            }
        };
        let mut results: Vec<(T, f64)> = Vec::new();
        let Some(core) = self.core else {
            for _ in 0..protocol.warmup_runs + protocol.measured_runs {
                results.push(job()?);
            }
            let mut measured: Vec<(T, f64)> = results
                .into_iter()
                .skip(protocol.warmup_runs as usize)
                .collect();
            let runs = measured.len() as u32;
            let mut order: Vec<usize> = (0..measured.len()).collect();
            order.sort_by(|&a, &b| measured[a].1.total_cmp(&measured[b].1));
            let (value, seconds) = measured.swap_remove(order[order.len() / 2]);
            return Ok((
                value,
                seconds,
                JobMeasurement {
                    core: None,
                    runs,
                    busy_before: None,
                    busy_after: None,
                    marks: vec!["NotPinned".into(), "IdleNotChecked".into()],
                },
            ));
        };
        let clock = EngineClock::CallingThread(&CALLING_THREAD);
        let mut failure = None;
        let record = protocol.run_job_after(
            core,
            self.probe.as_mut(),
            self.last.as_ref(),
            &clock,
            &mut || match job() {
                Ok((value, seconds)) => {
                    results.push((value, seconds));
                    Ok(StepReport {
                        query_wall_ns: BTreeMap::from([(
                            NET_SECONDS.to_string(),
                            (seconds * 1e9) as u64,
                        )]),
                        ..StepReport::default()
                    })
                }
                Err(error) => {
                    let text = format!("{error:#}");
                    failure = Some(error);
                    Err(EngineError(text))
                }
            },
        );
        if let Some(error) = failure {
            return Err(error);
        }
        let record = record.map_err(|error| anyhow!("{error}"))?;
        let index = protocol.warmup_runs as usize + record.median_run;
        let (value, seconds) = results.swap_remove(index);
        let measurement = JobMeasurement {
            core: Some(core),
            runs: protocol.measured_runs,
            busy_before: Some(record.busy_before),
            busy_after: Some(record.busy_after),
            marks: record.marks.iter().map(mark_name).collect(),
        };
        self.last = Some(record);
        Ok((value, seconds, measurement))
    }
}

fn mark_name(mark: &JobMark) -> String {
    match mark {
        JobMark::BusyAfter { busy_fraction } => format!("BusyAfter {busy_fraction:.3}"),
        JobMark::NotPinned => "NotPinned".into(),
        JobMark::IdleNotChecked => "IdleNotChecked".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn allowed_core() -> usize {
        let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
        status
            .lines()
            .find_map(|line| line.strip_prefix("Cpus_allowed_list:"))
            .and_then(|list| aqpbm_core::harness::protocol::parse_cpu_list(list.trim()).ok())
            .and_then(|cores| cores.first().copied())
            .unwrap_or(0)
    }

    fn protocol(core: Option<usize>) -> EvaluationProtocol {
        EvaluationProtocol::new(
            Protocol {
                warmup_runs: 1,
                measured_runs: 3,
                max_core_busy_fraction: 1.0,
            },
            core,
        )
    }

    #[test]
    fn a_repeated_job_keeps_the_median_run_and_a_single_job_runs_once() {
        for core in [None, Some(allowed_core())] {
            let mut measuring = protocol(core);
            let mut calls = 0;
            let (value, seconds, measurement) = measuring
                .run(true, &mut || {
                    calls += 1;
                    Ok((calls, [9.0, 3.0, 1.0, 2.0][calls - 1]))
                })
                .unwrap();
            assert_eq!(calls, 4);
            if core.is_none() {
                assert_eq!((value, seconds), (4, 2.0));
                assert_eq!(measurement.marks, vec!["NotPinned", "IdleNotChecked"]);
            } else {
                assert!(measurement.busy_before.is_some() && measurement.busy_after.is_some());
            }
            assert_eq!(measurement.runs, 3);
            assert_eq!(measurement.core, core);
            let mut once = 0;
            let (_, _, single) = measuring
                .run(false, &mut || {
                    once += 1;
                    Ok(((), 0.5))
                })
                .unwrap();
            assert_eq!((once, single.runs), (1, 1));
        }
    }

    #[test]
    fn a_failing_job_returns_its_own_error() {
        let mut measuring = protocol(Some(allowed_core()));
        let error = measuring
            .run::<()>(true, &mut || Err(anyhow!("the plan broke")))
            .unwrap_err();
        assert!(format!("{error:#}").contains("the plan broke"));
    }
}
