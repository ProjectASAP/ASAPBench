//! CPU and memory of an external server that runs in its own cgroup v2
//! group, such as a docker container's
//! `/sys/fs/cgroup/system.slice/docker-<id>.scope`.
//!
//! The group's files are read either from a local directory or, when the
//! server runs on another host than the harness, over SSH with `cat` on the
//! server host. Only [`CGROUP_FILES`], the host's `/proc/stat`
//! ([`PROC_STAT`]) and the group directory's inode number (with `stat` over
//! SSH) are read.
//!
//! Example: `cpu.stat` with `usage_usec 2500` reads 2,500,000 ns; a group
//! whose `nr_throttled` grows during a step was throttled by a CPU quota,
//! and that step is not a sample.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::settings::settings;
use serde::{Deserialize, Serialize};

/// The group files the harness reads: CPU, current and peak memory, memory
/// breakdown, and the cores the group may run on.
pub const CGROUP_FILES: [&str; 5] = [
    "cpu.stat",
    "memory.current",
    "memory.peak",
    "memory.stat",
    "cpuset.cpus.effective",
];

/// The name under which [`CgroupSource::read`] reads the server host's
/// `/proc/stat`, so the harness can check the server's cores are idle
/// around a step.
pub const PROC_STAT: &str = "proc-stat";

/// Where a server's cgroup v2 files are read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CgroupSource {
    /// The group's directory on this host.
    Local(PathBuf),
    /// The group's directory on the server host, read over SSH. Reads to one
    /// host share one connection, so a read costs one round trip.
    Remote {
        /// The SSH client, normally `ssh`.
        ssh_program: String,
        /// The SSH destination, such as `bench@10.0.0.2`.
        host: String,
        /// The group's directory on that host, such as
        /// `/sys/fs/cgroup/system.slice/docker-<id>.scope`.
        cgroup_directory: PathBuf,
    },
}

impl CgroupSource {
    /// The current text of one of [`CGROUP_FILES`], or of the server
    /// host's `/proc/stat` for [`PROC_STAT`].
    pub fn read(&self, file: &str) -> Result<String, CgroupError> {
        if !CGROUP_FILES.contains(&file) && file != PROC_STAT {
            return Err(CgroupError::NotACgroupFile(file.into()));
        }
        if file == PROC_STAT {
            return self.read_path(Path::new("/proc/stat"));
        }
        self.read_path(&self.directory().join(file))
    }

    fn directory(&self) -> &Path {
        match self {
            CgroupSource::Local(dir) => dir,
            CgroupSource::Remote {
                cgroup_directory, ..
            } => cgroup_directory,
        }
    }

    fn read_path(&self, path: &Path) -> Result<String, CgroupError> {
        match self {
            CgroupSource::Local(_) => {
                std::fs::read_to_string(path).map_err(|error| local_read_error(path, error))
            }
            CgroupSource::Remote {
                ssh_program, host, ..
            } => ssh_read(ssh_program, host, path, "cat"),
        }
    }

    pub fn directory_inode(&self) -> Result<Option<u64>, CgroupError> {
        match self {
            CgroupSource::Local(directory) => local_inode(directory),
            CgroupSource::Remote {
                ssh_program,
                host,
                cgroup_directory,
            } => {
                let text = ssh_read(ssh_program, host, cgroup_directory, "stat -c %i")?;
                parse_number("the group directory's inode number", text.trim()).map(Some)
            }
        }
    }

    pub fn replace_file_on_server_host(&self, path: &Path, text: &str) -> Result<(), CgroupError> {
        match self {
            CgroupSource::Local(_) => replace_local_file(path, text),
            CgroupSource::Remote {
                ssh_program, host, ..
            } => ssh_replace(ssh_program, host, path, text),
        }
    }

    pub fn cpus_effective(&self) -> Result<String, CgroupError> {
        let mut missing = None;
        for group in self.directory().ancestors() {
            match self.read_path(&group.join("cpuset.cpus.effective")) {
                Err(error @ CgroupError::NotFound(_)) => {
                    missing.get_or_insert(error);
                }
                found => return found,
            }
        }
        Err(missing
            .unwrap_or_else(|| CgroupError::NotFound(self.directory().display().to_string())))
    }

    /// `cpu.stat` read once.
    pub fn cpu(&self) -> Result<CgroupCpu, CgroupError> {
        CgroupCpu::parse(&self.read("cpu.stat")?)
    }

    pub fn memory_current_bytes(&self) -> Result<u64, CgroupError> {
        parse_number("memory.current", self.read("memory.current")?.trim())
    }

    /// The memory files read once; `memory.peak` is absent before Linux 5.19.
    pub fn memory(&self) -> Result<CgroupMemory, CgroupError> {
        let current_bytes = self.memory_current_bytes()?;
        let lifetime_peak_bytes = match self.read("memory.peak") {
            Ok(text) => Some(parse_number("memory.peak", text.trim())?),
            Err(CgroupError::NotFound(_)) => None,
            Err(error) => return Err(error),
        };
        let stat = self.read("memory.stat")?;
        Ok(CgroupMemory {
            current_bytes,
            anon_bytes: stat_field("memory.stat", &stat, "anon")?,
            file_bytes: stat_field("memory.stat", &stat, "file")?,
            lifetime_peak_bytes,
        })
    }
}

/// The CPU counters of `cpu.stat`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CgroupCpu {
    /// `usage_usec` in ns: CPU of every thread and child of the group.
    pub usage_ns: u64,
    /// `nr_throttled`: periods a CPU quota stopped the group (0 without a
    /// `--cpus` quota; absent when the cpu controller is off, read as 0).
    pub nr_throttled: u64,
}

impl CgroupCpu {
    pub fn parse(cpu_stat: &str) -> Result<CgroupCpu, CgroupError> {
        let usage_usec = stat_field("cpu.stat", cpu_stat, "usage_usec")?;
        let nr_throttled = match stat_field("cpu.stat", cpu_stat, "nr_throttled") {
            Ok(value) => value,
            Err(CgroupError::MissingField { .. }) => 0,
            Err(error) => return Err(error),
        };
        Ok(CgroupCpu {
            usage_ns: usage_usec * 1_000,
            nr_throttled,
        })
    }
}

/// A group's memory, read at one moment.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CgroupMemory {
    /// `memory.current`: every page the group holds, page cache included.
    pub current_bytes: u64,
    /// `memory.stat` `anon`: heap and stacks, without page cache.
    pub anon_bytes: u64,
    /// `memory.stat` `file`: page cache.
    pub file_bytes: u64,
    /// `memory.peak`: the most `memory.current` has been since the group
    /// started. Before Linux 6.12 it cannot be reset, so it spans the
    /// container's whole life, every earlier arm included. `None` before 5.19.
    pub lifetime_peak_bytes: Option<u64>,
}

fn parse_number(file: &str, text: &str) -> Result<u64, CgroupError> {
    text.parse().map_err(|_| CgroupError::Parse {
        file: file.into(),
        message: format!("'{text}' is not a number"),
    })
}

/// The value of the `<field> <value>` line of a flat-keyed cgroup file.
fn stat_field(file: &str, text: &str, field: &str) -> Result<u64, CgroupError> {
    let value = text
        .lines()
        .find_map(|line| {
            let (key, value) = line.split_once(' ')?;
            (key == field).then_some(value)
        })
        .ok_or_else(|| CgroupError::MissingField {
            file: file.into(),
            field: field.into(),
        })?;
    parse_number(file, value.trim())
}

/// Options of every SSH read: never prompt for a password; share one
/// connection per host, kept open 60 s after the last read; give up on a
/// host that does not answer within 5 s, and on a connection that stops
/// answering within about 15 s. The control socket is in the user's own
/// `~/.ssh`, so no other local user can reach or pre-create it; `%C` (a
/// hash of the hosts, port and remote user) keeps the path under the
/// 104 bytes macOS allows for a socket.
pub(crate) fn ssh_options() -> Vec<String> {
    let settings = settings();
    [
        "BatchMode=yes".to_string(),
        "ControlMaster=auto".to_string(),
        "ControlPath=~/.ssh/aqpbm-%C".to_string(),
        format!("ControlPersist={}", settings.ssh_control_persist_seconds),
        format!("ConnectTimeout={}", settings.ssh_connect_timeout_seconds),
        format!(
            "ServerAliveInterval={}",
            settings.ssh_server_alive_interval_seconds
        ),
    ]
    .into_iter()
    .flat_map(|option| ["-o".to_string(), option])
    .collect()
}

/// The exit status of the remote command when the file does not exist.
const MISSING_FILE_EXIT_STATUS: i32 = 3;

/// The output of `<program> -- '<path>'` on `host` (`program` is `cat` for
/// a file's text, `stat -c %i` for its inode number):
/// `<ssh_program> <ssh_options> -- <host> "test -e '<path>' || exit 3; exec <program> -- '<path>'"`.
/// `--` keeps a host that starts with `-` from being read as an option.
/// Exit status 255 is SSH's own failure (no connection, refused key); 3 is
/// a missing file ([`CgroupError::NotFound`]), decided by the status, not by
/// the server's locale-dependent error text; any other failure is `program`'s.
fn ssh_read(
    ssh_program: &str,
    host: &str,
    path: &Path,
    program: &str,
) -> Result<String, CgroupError> {
    let shown = format!("{host}:{}", path.display());
    let quoted = shell_quoted(&path.to_string_lossy());
    let output = Command::new(ssh_program)
        .args(ssh_options())
        .arg("--")
        .arg(host)
        .arg(format!(
            "test -e {quoted} || exit {MISSING_FILE_EXIT_STATUS}; exec {program} -- {quoted}"
        ))
        .stdin(Stdio::null())
        .output()
        .map_err(|error| CgroupError::Remote {
            host: host.into(),
            message: format!("cannot start {ssh_program}: {error}"),
        })?;
    if output.status.success() {
        return String::from_utf8(output.stdout).map_err(|_| CgroupError::Parse {
            file: shown,
            message: "not UTF-8".into(),
        });
    }
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    match output.status.code() {
        Some(255) | None => Err(CgroupError::Remote {
            host: host.into(),
            message: stderr,
        }),
        // Such as `memory.peak` before Linux 5.19.
        Some(MISSING_FILE_EXIT_STATUS) => Err(CgroupError::NotFound(shown)),
        _ => Err(CgroupError::Read {
            file: shown,
            message: stderr,
        }),
    }
}

fn local_read_error(path: &Path, error: std::io::Error) -> CgroupError {
    if error.kind() == std::io::ErrorKind::NotFound {
        CgroupError::NotFound(path.display().to_string())
    } else {
        CgroupError::Read {
            file: path.display().to_string(),
            message: error.to_string(),
        }
    }
}

#[cfg(unix)]
fn local_inode(directory: &Path) -> Result<Option<u64>, CgroupError> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(directory)
        .map(|metadata| Some(metadata.ino()))
        .map_err(|error| local_read_error(directory, error))
}

#[cfg(not(unix))]
fn local_inode(_directory: &Path) -> Result<Option<u64>, CgroupError> {
    Ok(None)
}

fn temporary_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".tmp");
    PathBuf::from(name)
}

fn replace_local_file(path: &Path, text: &str) -> Result<(), CgroupError> {
    use std::io::Write;
    let temporary = temporary_path(path);
    let written = std::fs::remove_file(&temporary)
        .or_else(|error| match error.kind() {
            std::io::ErrorKind::NotFound => Ok(()),
            _ => Err(error),
        })
        .and_then(|()| {
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temporary)
        })
        .and_then(|mut file| file.write_all(text.as_bytes()))
        .and_then(|()| std::fs::rename(&temporary, path));
    written.map_err(|error| {
        let _ = std::fs::remove_file(&temporary);
        CgroupError::Write {
            file: path.display().to_string(),
            message: error.to_string(),
        }
    })
}

impl CgroupSource {
    pub fn drop_page_cache(&self, drop_caches: &Path) -> Result<(), CgroupError> {
        let CgroupSource::Remote {
            host, ssh_program, ..
        } = self
        else {
            unreachable!("a remote control group");
        };
        let file = shell_quoted(&drop_caches.to_string_lossy());
        let output = Command::new(ssh_program)
            .args(ssh_options())
            .arg("--")
            .arg(host)
            .arg(format!(
                "sync; if [ -w {file} ]; then echo 3 > {file}; else echo 3 | sudo -n tee {file} > /dev/null; fi"
            ))
            .stdin(Stdio::null())
            .output()
            .map_err(|error| CgroupError::Remote {
                host: host.clone(),
                message: format!("cannot start {ssh_program}: {error}"),
            })?;
        if output.status.success() {
            return Ok(());
        }
        Err(CgroupError::Remote {
            host: host.clone(),
            message: format!(
                "dropping the page cache needs root there: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ),
        })
    }
}

fn ssh_replace(ssh_program: &str, host: &str, path: &Path, text: &str) -> Result<(), CgroupError> {
    use std::io::Write;
    let quoted = shell_quoted(&path.to_string_lossy());
    let temporary = shell_quoted(&temporary_path(path).to_string_lossy());
    let length = text.len();
    let mut child = Command::new(ssh_program)
        .args(ssh_options())
        .arg("--")
        .arg(host)
        .arg(format!(
            "rm -f -- {temporary} && set -C && cat > {temporary} && \
             [ \"$(wc -c < {temporary})\" -eq {length} ] && exec mv -f -- {temporary} {quoted}; \
             status=$?; rm -f -- {temporary}; exit $status"
        ))
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| CgroupError::Remote {
            host: host.into(),
            message: format!("cannot start {ssh_program}: {error}"),
        })?;
    let written = child
        .stdin
        .take()
        .expect("stdin is piped")
        .write_all(text.as_bytes());
    let output = child
        .wait_with_output()
        .map_err(|error| CgroupError::Remote {
            host: host.into(),
            message: error.to_string(),
        })?;
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    match (output.status.code(), written) {
        (Some(0), Ok(())) => Ok(()),
        (Some(255) | None, _) => Err(CgroupError::Remote {
            host: host.into(),
            message: stderr,
        }),
        (_, written) => Err(CgroupError::Write {
            file: format!("{host}:{}", path.display()),
            message: match written {
                Err(error) if stderr.is_empty() => error.to_string(),
                _ => stderr,
            },
        }),
    }
}

/// `text` in single quotes for the server host's shell, each `'` as `'\''`.
pub(crate) fn shell_quoted(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

/// A cgroup file that cannot be read or parsed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CgroupError {
    #[error("cannot read {file}: {message}")]
    Read { file: String, message: String },
    #[error("{file} has no '{field}' line")]
    MissingField { file: String, field: String },
    #[error("cannot write {file}: {message}")]
    Write { file: String, message: String },
    #[error("cannot parse {file}: {message}")]
    Parse { file: String, message: String },
    #[error("SSH to {host}: {message}")]
    Remote { host: String, message: String },
    /// The file does not exist, such as `memory.peak` before Linux 5.19.
    #[error("{0} does not exist")]
    NotFound(String),
    #[error("{0} is not one of the cgroup files the harness reads")]
    NotACgroupFile(String),
}
