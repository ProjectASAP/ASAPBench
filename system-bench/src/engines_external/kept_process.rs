use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;

use aqpbm_core::harness::engine::EngineError;
use aqpbm_core::settings::settings;

pub struct KeptProcess {
    name: String,
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    stderr: Arc<Mutex<Vec<u8>>>,
    stderr_reader: Option<JoinHandle<()>>,
}

pub struct ProcessEnded {
    pub status: Option<ExitStatus>,
    pub stderr: String,
}

impl ProcessEnded {
    pub fn describe(&self, name: &str) -> String {
        let status = self.status.map_or_else(
            || "an unknown status".to_string(),
            |status| status.to_string(),
        );
        format!("{name} exited with {status}: {}", self.stderr.trim())
    }
}

impl KeptProcess {
    pub fn start(name: &str, command: &mut Command) -> Result<KeptProcess, EngineError> {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| EngineError(format!("starting {name}: {error}")))?;
        let stdin = child.stdin.take();
        let stdout = BufReader::new(child.stdout.take().expect("stdout is piped"));
        let mut stderr_pipe = child.stderr.take().expect("stderr is piped");
        let stderr = Arc::new(Mutex::new(Vec::new()));
        let stderr_reader = {
            let stderr = Arc::clone(&stderr);
            std::thread::spawn(move || {
                let mut buffer = [0u8; 8192];
                while let Ok(read) = stderr_pipe.read(&mut buffer) {
                    if read == 0 {
                        break;
                    }
                    let mut kept = stderr.lock().unwrap_or_else(PoisonError::into_inner);
                    kept.extend_from_slice(&buffer[..read]);
                    if kept.len() > settings().kept_error_output_bytes {
                        let excess = kept.len() - settings().kept_error_output_bytes;
                        kept.drain(..excess);
                    }
                }
            })
        };
        Ok(KeptProcess {
            name: name.to_string(),
            child,
            stdin,
            stdout,
            stderr,
            stderr_reader: Some(stderr_reader),
        })
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    pub fn send(&mut self, text: &str) -> Result<(), EngineError> {
        let name = &self.name;
        let stdin = self
            .stdin
            .as_mut()
            .ok_or_else(|| EngineError(format!("{name}'s input is closed")))?;
        stdin
            .write_all(text.as_bytes())
            .and_then(|()| stdin.flush())
            .map_err(|error| EngineError(format!("writing to {name}: {error}")))
    }

    pub fn lines_until(
        &mut self,
        last: impl Fn(&str) -> bool,
    ) -> Result<Vec<String>, ProcessEnded> {
        let mut lines = Vec::new();
        loop {
            let mut line = String::new();
            match self.stdout.read_line(&mut line) {
                Ok(0) | Err(_) => return Err(self.end()),
                Ok(_) => {
                    let line = line.trim_end_matches(['\n', '\r']).to_string();
                    if last(&line) {
                        lines.push(line);
                        return Ok(lines);
                    }
                    lines.push(line);
                }
            }
        }
    }

    pub fn end(&mut self) -> ProcessEnded {
        drop(self.stdin.take());
        let status = match self.child.try_wait() {
            Ok(Some(status)) => Some(status),
            _ => {
                let waited = std::time::Instant::now();
                loop {
                    match self.child.try_wait() {
                        Ok(Some(status)) => break Some(status),
                        Ok(None)
                            if waited.elapsed()
                                < std::time::Duration::from_secs(
                                    settings().session_stop_timeout_seconds,
                                ) =>
                        {
                            std::thread::sleep(std::time::Duration::from_millis(10));
                        }
                        _ => {
                            let _ = self.child.kill();
                            break self.child.wait().ok();
                        }
                    }
                }
            }
        };
        if let Some(reader) = self.stderr_reader.take() {
            let _ = reader.join();
        }
        let stderr =
            String::from_utf8_lossy(&self.stderr.lock().unwrap_or_else(PoisonError::into_inner))
                .to_string();
        ProcessEnded { status, stderr }
    }
}

impl Drop for KeptProcess {
    fn drop(&mut self) {
        if self.stderr_reader.is_some() {
            self.end();
        }
    }
}
