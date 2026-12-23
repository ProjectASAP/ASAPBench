use std::process::Command;
use std::time::{Duration, Instant};

use aqpbm_core::harness::engine::EngineError;

pub(crate) fn restart_and_wait(
    engine: &str,
    command: Option<&str>,
    ready_timeout: Duration,
    mut ready: impl FnMut() -> bool,
) -> Result<(), EngineError> {
    let Some(command) = command else {
        return Err(EngineError(format!(
            "a cold run restarts the {engine} server; give its restart command"
        )));
    };
    let status = Command::new("sh")
        .arg("-c")
        .arg(command)
        .stdout(std::io::stderr())
        .status()
        .map_err(|error| EngineError(format!("restart command: {error}")))?;
    if !status.success() {
        return Err(EngineError(format!("restart command exited with {status}")));
    }
    let start = Instant::now();
    loop {
        if ready() {
            return Ok(());
        }
        if start.elapsed() > ready_timeout {
            return Err(EngineError(format!(
                "{engine} did not answer within {ready_timeout:?} of its restart"
            )));
        }
        std::thread::sleep(aqpbm_core::settings::milliseconds(
            aqpbm_core::settings::settings().ready_poll_interval_ms,
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RUN_THE_RESTART_COMMAND: &str = "SYSTEM_BENCH_TEST_RUN_THE_RESTART_COMMAND";

    #[test]
    fn the_restart_commands_output_goes_to_stderr() {
        if std::env::var_os(RUN_THE_RESTART_COMMAND).is_some() {
            restart_and_wait(
                "test",
                Some("echo 'cgroup /sys/fs/cgroup/test.scope'"),
                Duration::from_secs(1),
                || true,
            )
            .unwrap();
            return;
        }
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "engines_external::restart_command::tests::the_restart_commands_output_goes_to_stderr",
                "--exact",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(RUN_THE_RESTART_COMMAND, "1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stdout}{stderr}");
        assert!(stdout.contains("1 passed"), "{stdout}");
        assert!(
            !stdout.contains("cgroup /sys/fs/cgroup/test.scope"),
            "{stdout}"
        );
        assert!(
            stderr.contains("cgroup /sys/fs/cgroup/test.scope"),
            "{stderr}"
        );
    }
}
