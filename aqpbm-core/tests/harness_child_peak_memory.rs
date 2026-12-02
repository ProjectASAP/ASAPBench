#![cfg(target_os = "linux")]

use std::process::Command;

use aqpbm_core::harness::protocol::{ChildProcesses, PeakMemorySource};

fn own_peak_resident_bytes() -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let kilobytes: u64 = status
        .lines()
        .find_map(|line| line.strip_prefix("VmHWM:"))
        .and_then(|value| value.trim().strip_suffix("kB"))
        .and_then(|value| value.trim().parse().ok())
        .unwrap();
    kilobytes * 1024
}

#[test]
fn a_short_childs_peak_comes_from_wait4_and_a_run_with_no_reading_has_no_peak() {
    let harness_peak_bytes = own_peak_resident_bytes();
    assert!(harness_peak_bytes < 32 << 20, "{harness_peak_bytes}");
    let children = ChildProcesses::default();
    let output = children
        .output(Command::new("dd").args(["if=/dev/zero", "of=/dev/null", "bs=64M", "count=1"]))
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let usage = children.take();
    assert_eq!(
        usage.peak_memory_source,
        Some(PeakMemorySource::Wait4MaximumResidentSetSize),
        "{usage:?}"
    );
    let peak = usage.peak_memory_bytes.unwrap();
    assert!(
        (64 << 20..96 << 20).contains(&peak),
        "dd fills a 64 MiB buffer, the harness holds {harness_peak_bytes} bytes: {usage:?}"
    );
    assert!(
        usage
            .sampled_peak_memory_bytes
            .is_none_or(|sampled| sampled <= peak + peak / 20),
        "{usage:?}"
    );

    let output = children.output(&mut Command::new("true")).unwrap();
    assert!(output.status.success(), "{output:?}");
    let usage = children.take();
    assert_eq!(
        (
            usage.memory_samples,
            usage.sampled_peak_memory_bytes,
            usage.peak_memory_bytes,
            usage.peak_memory_source
        ),
        (0, None, None, Some(PeakMemorySource::NoReadingDuringRun)),
        "the harness holds {} bytes",
        own_peak_resident_bytes()
    );
}
