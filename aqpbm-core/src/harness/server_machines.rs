use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use serde::{Deserialize, Serialize};

use crate::harness::cgroup::{ssh_options, CgroupMemory, CgroupSource};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum HostAccess {
    Local,
    Ssh {
        ssh_program: String,
        destination: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerComponent {
    pub name: String,
    pub machine: String,
    pub cgroup: CgroupSource,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkInterface {
    pub machine: String,
    pub access: HostAccess,
    pub interface: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InterfaceCounters {
    pub received_bytes: u64,
    pub sent_bytes: u64,
}

impl InterfaceCounters {
    pub fn since(&self, earlier: &InterfaceCounters) -> InterfaceCounters {
        InterfaceCounters {
            received_bytes: self.received_bytes.saturating_sub(earlier.received_bytes),
            sent_bytes: self.sent_bytes.saturating_sub(earlier.sent_bytes),
        }
    }
}

pub fn interface_counters(proc_net_dev: &str, interface: &str) -> Option<InterfaceCounters> {
    proc_net_dev.lines().find_map(|line| {
        let (name, counters) = line.split_once(':')?;
        if name.trim() != interface {
            return None;
        }
        let fields: Vec<u64> = counters
            .split_whitespace()
            .map(|field| field.parse().ok())
            .collect::<Option<_>>()?;
        Some(InterfaceCounters {
            received_bytes: *fields.first()?,
            sent_bytes: *fields.get(8)?,
        })
    })
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum NetworkError {
    #[error("machine {machine} has no interface {interface} in /proc/net/dev")]
    NoInterface { machine: String, interface: String },
    #[error("reading /proc/net/dev on this host: {0}")]
    Local(String),
    #[error("reading /proc/net/dev over SSH on {host}: {message}")]
    Remote { host: String, message: String },
}

const END_OF_READING: &str = "end-of-reading";
const KEPT_ERROR_OUTPUT_BYTES: usize = 4096;

enum HostReader {
    Local,
    Ssh {
        destination: String,
        child: Child,
        stdin: ChildStdin,
        stdout: BufReader<ChildStdout>,
        error_output: Arc<Mutex<Vec<u8>>>,
        error_reader: Option<JoinHandle<()>>,
    },
    Failed(NetworkError),
}

impl HostReader {
    fn open(access: &HostAccess) -> Result<HostReader, NetworkError> {
        let HostAccess::Ssh {
            ssh_program,
            destination,
        } = access
        else {
            return Ok(HostReader::Local);
        };
        let mut child = Command::new(ssh_program)
            .args(ssh_options())
            .arg("--")
            .arg(destination)
            .arg(format!(
                "while read -r line; do cat /proc/net/dev || exit 1; echo {END_OF_READING}; done"
            ))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| NetworkError::Remote {
                host: destination.clone(),
                message: format!("cannot start {ssh_program}: {error}"),
            })?;
        let stdin = child.stdin.take().expect("stdin is piped");
        let stdout = BufReader::new(child.stdout.take().expect("stdout is piped"));
        let mut pipe = child.stderr.take().expect("stderr is piped");
        let error_output = Arc::new(Mutex::new(Vec::new()));
        let kept = Arc::clone(&error_output);
        let error_reader = std::thread::spawn(move || {
            let mut buffer = [0u8; 1024];
            while let Ok(read) = pipe.read(&mut buffer) {
                if read == 0 {
                    break;
                }
                let mut kept = kept.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                kept.extend_from_slice(&buffer[..read]);
                let excess = kept.len().saturating_sub(KEPT_ERROR_OUTPUT_BYTES);
                kept.drain(..excess);
            }
        });
        Ok(HostReader::Ssh {
            destination: destination.clone(),
            child,
            stdin,
            stdout,
            error_output,
            error_reader: Some(error_reader),
        })
    }

    fn read(&mut self) -> Result<String, NetworkError> {
        let exchanged = match self {
            HostReader::Local => {
                return std::fs::read_to_string("/proc/net/dev")
                    .map_err(|error| NetworkError::Local(error.to_string()))
            }
            HostReader::Failed(error) => return Err(error.clone()),
            HostReader::Ssh { stdin, stdout, .. } => exchange(stdin, stdout),
        };
        exchanged.map_err(|message| {
            let error = self.stop(message);
            *self = HostReader::Failed(error.clone());
            error
        })
    }

    fn stop(&mut self, message: String) -> NetworkError {
        let HostReader::Ssh {
            destination,
            child,
            error_output,
            error_reader,
            ..
        } = self
        else {
            return NetworkError::Local(message);
        };
        let _ = child.kill();
        let _ = child.wait();
        if let Some(reader) = error_reader.take() {
            let _ = reader.join();
        }
        let kept = error_output
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let error_text = String::from_utf8_lossy(&kept);
        NetworkError::Remote {
            host: destination.clone(),
            message: if error_text.trim().is_empty() {
                message
            } else {
                format!("{message}: {}", error_text.trim())
            },
        }
    }
}

fn exchange(stdin: &mut ChildStdin, stdout: &mut BufReader<ChildStdout>) -> Result<String, String> {
    stdin
        .write_all(b"\n")
        .and_then(|()| stdin.flush())
        .map_err(|error| error.to_string())?;
    let mut text = String::new();
    loop {
        let mut line = String::new();
        match stdout.read_line(&mut line) {
            Ok(0) => return Err("the connection closed".into()),
            Ok(_) if line.trim_end() == END_OF_READING => return Ok(text),
            Ok(_) => text.push_str(&line),
            Err(error) => return Err(error.to_string()),
        }
    }
}

impl Drop for HostReader {
    fn drop(&mut self) {
        if let HostReader::Ssh { child, .. } = self {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

pub type InterfaceReading = Result<InterfaceCounters, NetworkError>;

pub struct NetworkSampler {
    hosts: Vec<(HostAccess, HostReader)>,
    interfaces: Vec<(NetworkInterface, usize)>,
    first_error: Option<NetworkError>,
}

impl NetworkSampler {
    pub fn open(interfaces: Vec<NetworkInterface>) -> Result<NetworkSampler, NetworkError> {
        let mut sampler = NetworkSampler {
            hosts: Vec::new(),
            interfaces: Vec::new(),
            first_error: None,
        };
        for interface in interfaces {
            let host = match sampler
                .hosts
                .iter()
                .position(|(access, _)| *access == interface.access)
            {
                Some(host) => host,
                None => {
                    let reader = HostReader::open(&interface.access)?;
                    sampler.hosts.push((interface.access.clone(), reader));
                    sampler.hosts.len() - 1
                }
            };
            sampler.interfaces.push((interface, host));
        }
        if let Some(error) = sampler.read().into_iter().find_map(Result::err) {
            return Err(error);
        }
        Ok(sampler)
    }

    pub fn is_empty(&self) -> bool {
        self.interfaces.is_empty()
    }

    pub fn interfaces(&self) -> impl Iterator<Item = &NetworkInterface> {
        self.interfaces.iter().map(|(interface, _)| interface)
    }

    pub fn first_error(&self) -> Option<&NetworkError> {
        self.first_error.as_ref()
    }

    pub fn read(&mut self) -> Vec<InterfaceReading> {
        self.read_hosts(false)
    }

    pub fn read_reopening_failed_hosts(&mut self) -> Vec<InterfaceReading> {
        self.read_hosts(true)
    }

    fn read_hosts(&mut self, reopen: bool) -> Vec<InterfaceReading> {
        let texts: Vec<Result<String, NetworkError>> = self
            .hosts
            .iter_mut()
            .map(|(access, reader)| {
                if reopen && matches!(reader, HostReader::Failed(_)) {
                    *reader = HostReader::open(access)?;
                }
                reader.read()
            })
            .collect();
        let readings: Vec<InterfaceReading> = self
            .interfaces
            .iter()
            .map(|(interface, host)| {
                let text = texts[*host].as_ref().map_err(Clone::clone)?;
                interface_counters(text, &interface.interface).ok_or_else(|| {
                    NetworkError::NoInterface {
                        machine: interface.machine.clone(),
                        interface: interface.interface.clone(),
                    }
                })
            })
            .collect();
        if self.first_error.is_none() {
            self.first_error = readings.iter().find_map(|reading| reading.clone().err());
        }
        readings
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerCgroups {
    pub components: Vec<ServerComponent>,
}

impl ServerCgroups {
    pub fn memory_current_bytes(&self) -> Option<u64> {
        self.components
            .iter()
            .map(|component| component.cgroup.memory_current_bytes().ok())
            .sum()
    }

    pub fn cpu_ns(&self) -> Option<u64> {
        self.components
            .iter()
            .map(|component| component.cgroup.cpu().ok().map(|cpu| cpu.usage_ns))
            .sum()
    }

    pub fn memory(&self) -> Option<CgroupMemory> {
        let mut total = CgroupMemory::default();
        let mut peak = Some(0u64);
        for component in &self.components {
            let memory = component.cgroup.memory().ok()?;
            total.current_bytes += memory.current_bytes;
            total.anon_bytes += memory.anon_bytes;
            total.file_bytes += memory.file_bytes;
            peak = peak.zip(memory.lifetime_peak_bytes).map(|(a, b)| a + b);
        }
        total.lifetime_peak_bytes = peak;
        Some(total)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PROC_NET_DEV: &str = "Inter-|   Receive                                                |  Transmit
 face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed
    lo: 1000      10    0    0    0     0          0         0     2000      20    0    0    0     0       0          0
  eth1: 123456789 900 0 0 0 0 0 7 987654321 800 0 0 0 0 0 0
";

    #[test]
    fn counters_are_the_received_and_sent_bytes_of_the_named_interface() {
        assert_eq!(
            interface_counters(PROC_NET_DEV, "lo"),
            Some(InterfaceCounters {
                received_bytes: 1000,
                sent_bytes: 2000
            })
        );
        assert_eq!(
            interface_counters(PROC_NET_DEV, "eth1"),
            Some(InterfaceCounters {
                received_bytes: 123_456_789,
                sent_bytes: 987_654_321
            })
        );
        assert_eq!(interface_counters(PROC_NET_DEV, "eth"), None);
        assert_eq!(interface_counters(PROC_NET_DEV, "face |bytes"), None);
    }

    #[test]
    fn a_difference_never_goes_below_zero() {
        let before = InterfaceCounters {
            received_bytes: 10,
            sent_bytes: 50,
        };
        let after = InterfaceCounters {
            received_bytes: 25,
            sent_bytes: 40,
        };
        assert_eq!(
            after.since(&before),
            InterfaceCounters {
                received_bytes: 15,
                sent_bytes: 0
            }
        );
    }

    #[test]
    fn a_missing_interface_is_an_error_naming_its_machine() {
        let error = NetworkSampler::open(vec![NetworkInterface {
            machine: "local".into(),
            access: HostAccess::Local,
            interface: "no-such-interface-0".into(),
        }])
        .err()
        .expect("no such interface");
        let message = error.to_string();
        if cfg!(target_os = "linux") {
            assert!(
                message.contains("local") && message.contains("no-such-interface-0"),
                "{message}"
            );
        }
    }

    #[test]
    fn a_remote_host_is_read_through_one_long_lived_process() {
        let directory =
            std::env::temp_dir().join(format!("network-sampler-unit-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let program = directory.join("fake-ssh");
        let starts = directory.join("starts");
        std::fs::write(
            &program,
            format!(
                "#!/bin/sh\necho start >> '{}'\ncount=0\nwhile read -r line; do count=$((count + 1)); printf 'Inter-|\\n face |\\n  eth9: %s 1 0 0 0 0 0 0 %s 1 0 0 0 0 0 0\\n{END_OF_READING}\\n' $((count * 100)) $((count * 1000)); done\n",
                starts.display()
            ),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let mut sampler = NetworkSampler::open(vec![
            NetworkInterface {
                machine: "remote".into(),
                access: HostAccess::Ssh {
                    ssh_program: program.display().to_string(),
                    destination: "bench@10.0.0.9".into(),
                },
                interface: "eth9".into(),
            },
            NetworkInterface {
                machine: "remote".into(),
                access: HostAccess::Ssh {
                    ssh_program: program.display().to_string(),
                    destination: "bench@10.0.0.9".into(),
                },
                interface: "eth9".into(),
            },
        ])
        .unwrap();
        let read = |sampler: &mut NetworkSampler| {
            sampler
                .read()
                .into_iter()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
        };
        let second = read(&mut sampler);
        let third = read(&mut sampler);
        assert_eq!(second.len(), 2);
        assert_eq!(
            third[0].since(&second[0]),
            InterfaceCounters {
                received_bytes: 100,
                sent_bytes: 1000
            }
        );
        drop(sampler);
        assert_eq!(std::fs::read_to_string(&starts).unwrap().lines().count(), 1);
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn a_failing_host_keeps_its_first_error_and_leaves_the_others_read() {
        let directory =
            std::env::temp_dir().join(format!("network-sampler-failing-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let program = directory.join("fake-ssh");
        std::fs::write(
            &program,
            format!(
                "#!/bin/sh\ncase \"$*\" in *failing*) failing=1;; *) failing=0;; esac\ncount=0\nwhile read -r line; do count=$((count + 1)); if [ $failing = 1 ] && [ $count -ge 2 ]; then i=0; while [ $i -lt 2000 ]; do echo \"noise $i padding padding padding padding\" >&2; i=$((i + 1)); done; echo 'the remote gave up' >&2; exit 1; fi; printf 'Inter-|\\n face |\\n  eth9: %s 1 0 0 0 0 0 0 %s 1 0 0 0 0 0 0\\n{END_OF_READING}\\n' $((count * 100)) $((count * 1000)); done\n"
            ),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let interface = |machine: &str, destination: &str| NetworkInterface {
            machine: machine.into(),
            access: HostAccess::Ssh {
                ssh_program: program.display().to_string(),
                destination: destination.into(),
            },
            interface: "eth9".into(),
        };
        let mut sampler = NetworkSampler::open(vec![
            interface("healthy", "bench@healthy"),
            interface("failing", "bench@failing"),
        ])
        .unwrap();
        let second = sampler.read();
        assert!(second[0].is_ok());
        let error = second[1].clone().unwrap_err().to_string();
        assert!(error.contains("the remote gave up"), "{error}");
        let third = sampler.read();
        assert!(third[0].is_ok());
        assert_eq!(third[1].clone().unwrap_err().to_string(), error);
        assert_eq!(sampler.first_error().map(ToString::to_string), Some(error));
        let reopened = sampler.read_reopening_failed_hosts();
        assert!(reopened.iter().all(Result::is_ok), "{reopened:?}");
        let _ = std::fs::remove_dir_all(&directory);
    }
}
