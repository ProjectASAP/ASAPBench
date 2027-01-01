//! What a plan command cost: its time, CPU and peak memory, measured once,
//! apart from the run of the system that executes the plan.

use std::io;
use std::process::{Command, ExitStatus};
use std::time::Instant;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlanningCost {
    pub wall_seconds: f64,
    /// User and system CPU of the command and the children it waited for.
    /// `None` outside Linux.
    pub cpu_seconds: Option<f64>,
    /// The most memory the command held in RAM at once; of several processes,
    /// the largest one's. `None` outside Linux.
    pub peak_memory_bytes: Option<u64>,
}

#[cfg(target_os = "linux")]
pub fn run_measured(command: &mut Command) -> io::Result<(ExitStatus, PlanningCost)> {
    use std::os::unix::process::ExitStatusExt;
    use std::time::Duration;

    const POLL: Duration = Duration::from_millis(2);
    /// How far apart two readings of one process's memory may be: the kernel
    /// counts pages per thread and adds them up late.
    const INEXACT_COUNT_BYTES: u64 = 16 << 20;

    let started = Instant::now();
    let pid = command.spawn()?.id();
    // The maximum in a program's resource usage starts at the peak of the
    // process that started it, so it is the program's own only when clearly
    // above that; else the peak sampled while it ran is used.
    let inherited = peak_resident_bytes("self").unwrap_or(0) + INEXACT_COUNT_BYTES;
    let mut sampled = None;
    loop {
        let mut status = 0;
        // SAFETY: an all-zero rusage is a valid value of a plain C struct.
        let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
        // SAFETY: both pointers are to live values of the types wait4 writes.
        let waited =
            unsafe { libc::wait4(pid as libc::pid_t, &mut status, libc::WNOHANG, &mut usage) };
        if waited < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        if waited > 0 {
            let seconds = |time: libc::timeval| time.tv_sec as f64 + time.tv_usec as f64 / 1e6;
            let reported = usage.ru_maxrss as u64 * 1024;
            return Ok((
                ExitStatus::from_raw(status),
                PlanningCost {
                    wall_seconds: started.elapsed().as_secs_f64(),
                    cpu_seconds: Some(seconds(usage.ru_utime) + seconds(usage.ru_stime)),
                    peak_memory_bytes: if reported > inherited {
                        Some(reported)
                    } else {
                        sampled
                    },
                },
            ));
        }
        sampled = peak_resident_bytes(&pid.to_string()).max(sampled);
        std::thread::sleep(POLL);
    }
}

#[cfg(target_os = "linux")]
fn peak_resident_bytes(process: &str) -> Option<u64> {
    let status = std::fs::read_to_string(format!("/proc/{process}/status")).ok()?;
    let line = status
        .lines()
        .find_map(|line| line.strip_prefix("VmHWM:"))?;
    let kilobytes: u64 = line.trim().strip_suffix("kB")?.trim().parse().ok()?;
    Some(kilobytes * 1024)
}

#[cfg(not(target_os = "linux"))]
pub fn run_measured(command: &mut Command) -> io::Result<(ExitStatus, PlanningCost)> {
    let started = Instant::now();
    let status = command.status()?;
    Ok((
        status,
        PlanningCost {
            wall_seconds: started.elapsed().as_secs_f64(),
            ..PlanningCost::default()
        },
    ))
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    fn shell(script: &str) -> (ExitStatus, PlanningCost) {
        run_measured(Command::new("sh").arg("-c").arg(script)).unwrap()
    }

    #[test]
    fn a_command_is_timed_and_its_exit_status_kept() {
        let (status, cost) = shell("sleep 0.2; exit 3");
        assert_eq!(status.code(), Some(3));
        assert!(
            (0.2..5.0).contains(&cost.wall_seconds),
            "{}",
            cost.wall_seconds
        );
        assert!(
            cost.cpu_seconds.unwrap() < 0.2,
            "sleeping takes no CPU time"
        );
    }

    #[test]
    fn peak_memory_is_the_commands_and_not_the_one_of_the_process_that_started_it() {
        let held = vec![1u8; 200 << 20];
        let (_, small) = shell("sleep 0.1");
        assert_eq!(
            held.iter().map(|byte| *byte as usize).sum::<usize>(),
            200 << 20
        );
        assert!(small.peak_memory_bytes.unwrap() < 50 << 20, "{small:?}");
        drop(held);
        let (_, large) =
            shell("head -c 400000000 /dev/zero | tail -c 399999999 | tail -c 1 >/dev/null");
        assert!(large.peak_memory_bytes.unwrap() > 350_000_000, "{large:?}");
    }
}
