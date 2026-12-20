use std::process::Command;

fn insert_record(variant: &str, library: &str, config: &str) -> serde_json::Value {
    let out = Command::new(env!("CARGO_BIN_EXE_approxbench"))
        .args([
            "sketch-bench",
            "run",
            "--variant",
            variant,
            "--library",
            library,
        ])
        .args(["--config", config])
        .args(["--operations", "insert", "--metrics", "throughput,memory"])
        .args(["--runs", "3", "--warmup-runs", "1"])
        .args([
            "--dataset",
            "zipf",
            "--zipf-s",
            "1.1",
            "--cardinality",
            "10000",
        ])
        .args(["--dtype", "i64", "--size", "100000", "--seed", "7"])
        .args(["--cpu-warmup-seconds", "0"])
        .output()
        .expect("approxbench runs");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).expect("utf-8");
    let last = stdout.lines().last().expect("one record");
    serde_json::from_str(last).expect("a JSON record")
}

#[cfg(feature = "heap-track")]
#[test]
fn a_sketch_built_before_the_clock_starts_is_in_the_measured_heap() {
    let record = insert_record("hyperloglog", "asap_sketchlib", "lg_k=14");
    let bench = &record["bench"];
    let declared = bench["memory_bytes"].as_u64().expect("memory_bytes");
    let measured = bench["heap_bytes_peak"].as_u64().expect("heap_bytes_peak");
    assert!(
        measured >= declared && measured < declared + 1024,
        "declared {declared}, measured {measured}"
    );
}

#[cfg(feature = "heap-track")]
#[test]
fn a_row_that_allocates_while_it_inserts_is_in_the_measured_heap_once() {
    let record = insert_record("hyperloglog", "polars", "lg_k=14");
    let bench = &record["bench"];
    let declared = bench["memory_bytes"].as_u64().expect("memory_bytes");
    let measured = bench["heap_bytes_peak"].as_u64().expect("heap_bytes_peak");
    assert!(
        measured >= declared && measured < declared + 1024,
        "declared {declared}, measured {measured}"
    );
}
