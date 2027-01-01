//! CPU flame graphs of a server while it answers a scheduled run's requests.
//!
//! `perf record` samples the call stacks of each server component's control
//! group from the first request to the last. It needs Linux `perf`, a server
//! on this host, and `kernel.perf_event_paranoid` at most 0 (or root). A Rust
//! release build needs `perf` 6.0 or newer: older ones do not find the callers
//! in a program linked with lld.
//! Sampling costs CPU itself, so a profiled run's numbers are not for
//! comparison.

use std::collections::BTreeSet;
use std::fs::File;
use std::io::{BufReader, BufWriter};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use inferno::collapse::Collapse;

use crate::harness::cgroup::CgroupSource;
use crate::harness::schedule::CallGraph;
use crate::harness::server_machines::ServerComponent;

const CGROUP_ROOT: &str = "/sys/fs/cgroup";
const SAMPLES_PER_SECOND: &str = "99";

fn perf_call_graph(call_graph: CallGraph) -> &'static str {
    match call_graph {
        CallGraph::FramePointers => "fp",
        CallGraph::UnwindTables => "dwarf,16384",
    }
}

/// The running `perf record` of each component.
pub struct CpuProfiler {
    call_graph: CallGraph,
    recordings: Vec<Recording>,
}

struct Recording {
    component: String,
    cgroup: PathBuf,
    perf: Child,
    data: PathBuf,
}

impl CpuProfiler {
    /// Starts recording each component. Files are named
    /// `<base_name>.<component>.perf.data` in `directory`.
    pub fn start(
        components: &[ServerComponent],
        call_graph: CallGraph,
        directory: &Path,
        base_name: &str,
    ) -> Result<CpuProfiler, String> {
        let mut profiler = CpuProfiler {
            call_graph,
            recordings: Vec::new(),
        };
        for component in components {
            let CgroupSource::Local(cgroup) = &component.cgroup else {
                return Err(format!(
                    "flame graphs need a server on this host, and {} runs on {}",
                    component.name, component.machine
                ));
            };
            let group = cgroup
                .strip_prefix(CGROUP_ROOT)
                .map_err(|_| format!("{} is not under {CGROUP_ROOT}", cgroup.display()))?;
            let data = directory.join(format!("{base_name}.{}.perf.data", component.name));
            let log = File::create(data.with_extension("log"))
                .map_err(|error| format!("creating the log of perf: {error}"))?;
            let perf = Command::new("perf")
                .args([
                    "record",
                    "--all-cpus",
                    "--no-buildid-cache",
                    "--event",
                    "cpu-clock",
                ])
                .args(["--freq", SAMPLES_PER_SECOND, "--cgroup"])
                .arg(group)
                .args(["--call-graph", perf_call_graph(call_graph), "--output"])
                .arg(&data)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(log)
                .spawn()
                .map_err(|error| format!("flame graphs need perf: {error}"))?;
            profiler.recordings.push(Recording {
                component: component.name.clone(),
                cgroup: cgroup.clone(),
                perf,
                data,
            });
        }
        std::thread::sleep(Duration::from_millis(500));
        for recording in &mut profiler.recordings {
            let ended = recording
                .perf
                .try_wait()
                .map_err(|error| error.to_string())?;
            if let Some(status) = ended {
                return Err(perf_failure(&recording.data, &format!("record: {status}")));
            }
        }
        Ok(profiler)
    }

    /// Ends the recordings and writes `<base_name>.<component>.flame-graph.svg`
    /// and the stacks it draws, `<base_name>.<component>.stacks.txt`. Returns,
    /// per component, the SVG file's name or why it has none. Call it while the server runs: the names of its
    /// functions are read from its programs then.
    pub fn finish(mut self) -> Vec<Result<String, String>> {
        for recording in &self.recordings {
            interrupt(&recording.perf);
        }
        let call_graph = self.call_graph;
        self.recordings
            .iter_mut()
            .map(|recording| {
                recording
                    .perf
                    .wait()
                    .map_err(|error| error.to_string())
                    .and_then(|_| draw(recording, call_graph))
                    .map_err(|error| format!("{}: {error}", recording.component))
            })
            .collect()
    }
}

impl Drop for CpuProfiler {
    fn drop(&mut self) {
        for recording in &mut self.recordings {
            if matches!(recording.perf.try_wait(), Ok(None)) {
                interrupt(&recording.perf);
                let _ = recording.perf.wait();
            }
        }
    }
}

/// `perf record` writes its file out when interrupted.
fn interrupt(perf: &Child) {
    // SAFETY: the child has not been waited for, so its id is still its own.
    #[cfg(unix)]
    unsafe {
        libc::kill(perf.id() as libc::pid_t, libc::SIGINT);
    }
    #[cfg(not(unix))]
    let _ = perf;
}

fn perf_failure(data: &Path, what: &str) -> String {
    let log = std::fs::read_to_string(data.with_extension("log")).unwrap_or_default();
    format!("perf {what}: {}", log.trim())
}

/// Copies the programs and libraries a control group's processes run to
/// `directory`, under their own paths: `perf` cannot look into a container's
/// file system. One that cannot be read is left out, and its functions have no
/// names.
fn copy_programs(cgroup: &Path, directory: &Path) {
    let processes = std::fs::read_to_string(cgroup.join("cgroup.procs")).unwrap_or_default();
    for process in processes.lines() {
        let maps = std::fs::read_to_string(format!("/proc/{process}/maps")).unwrap_or_default();
        for program in mapped_programs(&maps) {
            let copy = directory.join(program.trim_start_matches('/'));
            if copy.exists() {
                continue;
            }
            if let Some(parent) = copy.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let _ = std::fs::copy(format!("/proc/{process}/root{program}"), copy);
        }
    }
}

/// The files with executable mappings in a process's `/proc/<id>/maps`.
fn mapped_programs(maps: &str) -> BTreeSet<&str> {
    maps.lines()
        .filter(|line| {
            line.split_whitespace()
                .nth(1)
                .is_some_and(|mode| mode.contains('x'))
        })
        .filter_map(|line| line.find('/').map(|at| &line[at..]))
        .collect()
}

fn draw(recording: &Recording, call_graph: CallGraph) -> Result<String, String> {
    let (data, component) = (&recording.data, &recording.component);
    let failed = |what: &str, error: &dyn std::fmt::Display| format!("{what}: {error}");
    let base = data.with_extension("").with_extension("");
    let named = |suffix: &str| {
        let mut name = base.clone().into_os_string();
        name.push(suffix);
        PathBuf::from(name)
    };
    let errors = File::options()
        .append(true)
        .open(data.with_extension("log"))
        .map_err(|error| failed("opening the log of perf", &error))?;
    let programs = named(".programs");
    copy_programs(&recording.cgroup, &programs);
    let mut script = Command::new("perf")
        .args(["script", "--no-inline", "--symfs"])
        .arg(&programs)
        .arg("--input")
        .arg(data)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(errors)
        .spawn()
        .map_err(|error| failed("perf script", &error))?;
    let stacks_path = named(".stacks.txt");
    let mut stacks = Vec::new();
    let output = script.stdout.take().ok_or("perf script has no output")?;
    let folded =
        inferno::collapse::perf::Folder::default().collapse(BufReader::new(output), &mut stacks);
    let status = script
        .wait()
        .map_err(|error| failed("perf script", &error))?;
    let _ = std::fs::remove_dir_all(&programs);
    if !status.success() {
        return Err(perf_failure(data, &format!("script: {status}")));
    }
    folded.map_err(|error| failed("no stacks were sampled", &error))?;
    let stacks = with_rust_names(&String::from_utf8_lossy(&stacks));
    std::fs::write(&stacks_path, &stacks)
        .map_err(|error| failed(&stacks_path.display().to_string(), &error))?;
    if call_graph == CallGraph::UnwindTables && share_without_callers(&stacks) > 0.5 {
        eprintln!(
            "{}: most samples show no callers. perf before 6.0 does not find them in a program linked with lld, as Rust's are: put a newer perf first in PATH",
            stacks_path.display()
        );
    }
    let graph_path = named(".flame-graph.svg");
    let mut options = inferno::flamegraph::Options::default();
    options.title = format!("CPU of {component} while requests were sent");
    options.count_name = "ns of CPU".into();
    let graph = File::create(&graph_path)
        .map_err(|error| failed(&graph_path.display().to_string(), &error))?;
    inferno::flamegraph::from_reader(&mut options, stacks.as_bytes(), BufWriter::new(graph))
        .map_err(|error| failed("drawing the flame graph", &error))?;
    Ok(graph_path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned())
}

/// Folded stacks (`thread;caller;function count` per line) with Rust's mangled
/// names made readable, which not every `perf` does.
fn with_rust_names(stacks: &str) -> String {
    let mut out = String::with_capacity(stacks.len());
    for line in stacks.lines() {
        let (frames, count) = line.rsplit_once(' ').unwrap_or((line, "0"));
        for (at, frame) in frames.split(';').enumerate() {
            if at > 0 {
                out.push(';');
            }
            match rustc_demangle::try_demangle(frame) {
                // `;` separates frames, and an array type has one.
                Ok(name) => out.push_str(&format!("{name:#}").replace(';', ",")),
                Err(_) => out.push_str(frame),
            }
        }
        out.push(' ');
        out.push_str(count);
        out.push('\n');
    }
    out
}

/// The share of the samples whose stack is the thread and one function.
fn share_without_callers(stacks: &str) -> f64 {
    let (mut without, mut all) = (0.0, 0.0);
    for line in stacks.lines() {
        let Some((frames, count)) = line.rsplit_once(' ') else {
            continue;
        };
        let count: f64 = count.parse().unwrap_or(0.0);
        all += count;
        if frames.matches(';').count() <= 1 {
            without += count;
        }
    }
    if all > 0.0 {
        without / all
    } else {
        0.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_graph_that_cannot_be_drawn_is_an_error_of_its_component_only() {
        let directory = std::env::temp_dir().join(format!("asapbench-perf-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let recording = |component: &str| Recording {
            component: component.into(),
            cgroup: directory.join("no-such-group"),
            perf: Command::new("true").spawn().unwrap(),
            data: directory.join(format!("w__a.{component}.perf.data")),
        };
        let profiler = CpuProfiler {
            call_graph: CallGraph::FramePointers,
            recordings: vec![recording("store"), recording("index")],
        };
        let graphs = profiler.finish();
        assert_eq!(graphs.len(), 2);
        assert!(graphs[0].as_ref().unwrap_err().starts_with("store: "));
        assert!(graphs[1].as_ref().unwrap_err().starts_with("index: "));
        std::fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn rust_names_are_readable_and_keep_one_frame_per_semicolon() {
        let stacks = "ingest;main;_RNvC6_123foo3bar 30\ningest;_ZN3foo3barE 10\n";
        let named = with_rust_names(stacks);
        assert_eq!(named, "ingest;main;123foo::bar 30\ningest;foo::bar 10\n");
        assert_eq!(share_without_callers(&named), 0.25);
        assert_eq!(share_without_callers(""), 0.0);
    }

    #[test]
    fn a_processs_programs_are_its_executable_mappings_of_files() {
        let maps = "\
00400000-00b1c000 r-xp 00000000 00:3f 1234   /usr/local/bin/server
00b1c000-00c00000 r--p 0071c000 00:3f 1234   /usr/local/bin/server
7f0000000000-7f0000001000 r-xp 00000000 08:04 9   /lib/libc.so.6
7f0000002000-7f0000003000 r--p 00000000 08:04 7   /data/part 1
7ffd00000000-7ffd00002000 r-xp 00000000 00:00 0   [vdso]
7f0000004000-7f0000005000 r-xp 00000000 00:00 0
";
        assert_eq!(
            mapped_programs(maps).into_iter().collect::<Vec<_>>(),
            ["/lib/libc.so.6", "/usr/local/bin/server"]
        );
    }
}
