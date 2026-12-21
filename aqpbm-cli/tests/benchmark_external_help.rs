use std::process::Command;

use system_bench::registry::{
    self, Measurement, OneShotQueries, PeriodicQueries, WriteThroughput, SYSTEMS,
};

fn help(arguments: &[&str]) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_approxbench"))
        .args(arguments)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{arguments:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).to_string()
}

fn every_system_flag_has_help<M: Measurement>(name: &'static str, missing: &mut Vec<String>) {
    for system in SYSTEMS {
        let Some(measurement) = M::of(system) else {
            continue;
        };
        let command = registry::with_system_options(clap::Command::new(name), measurement);
        for flag in command.get_arguments() {
            let text = flag
                .get_help()
                .or(flag.get_long_help())
                .map(ToString::to_string)
                .unwrap_or_default();
            if text.trim().is_empty() {
                missing.push(format!(
                    "{name} --system {}: --{} has no help",
                    system.name,
                    flag.get_long().unwrap_or(flag.get_id().as_str())
                ));
            }
        }
        let shown = help(&["system-bench", name, "--system", system.name, "--help"]);
        for flag in command.get_arguments().filter_map(|flag| flag.get_long()) {
            if !shown.contains(&format!("--{flag} ")) && !shown.contains(&format!("--{flag}\n")) {
                missing.push(format!(
                    "{name} --system {}: --{flag} is not in its help",
                    system.name
                ));
            }
        }
    }
}

#[test]
fn every_flag_of_periodic_queries_write_throughput_and_one_shot_queries_has_help() {
    let mut missing = Vec::new();
    every_system_flag_has_help::<PeriodicQueries>("periodic-queries", &mut missing);
    every_system_flag_has_help::<WriteThroughput>("write-throughput", &mut missing);
    every_system_flag_has_help::<OneShotQueries>("one-shot-queries", &mut missing);
    for name in ["periodic-queries", "write-throughput", "one-shot-queries"] {
        let command = <aqpbm_cli::cli::Cli as clap::CommandFactory>::command();
        let subcommand = command
            .find_subcommand("system-bench")
            .and_then(|group| group.find_subcommand(name))
            .unwrap();
        for flag in subcommand.get_arguments() {
            if flag.get_help().or(flag.get_long_help()).is_none() {
                missing.push(format!(
                    "{name}: --{} has no help",
                    flag.get_long().unwrap_or(flag.get_id().as_str())
                ));
            }
        }
    }
    assert!(missing.is_empty(), "{}", missing.join("\n"));
}

#[test]
fn help_shows_the_chosen_systems_options_only() {
    let clickhouse = help(&[
        "system-bench",
        "one-shot-queries",
        "--system",
        "clickhouse",
        "--help",
    ]);
    assert!(clickhouse.contains("--clickhouse-url"), "{clickhouse}");
    assert!(clickhouse.contains("--cpu-and-memory <"), "{clickhouse}");
    assert!(!clickhouse.contains("--duckdb-threads"), "{clickhouse}");
    let duckdb = help(&[
        "system-bench",
        "one-shot-queries",
        "--system",
        "duckdb",
        "--help",
    ]);
    assert!(duckdb.contains("--duckdb-threads"), "{duckdb}");
    assert!(!duckdb.contains("--clickhouse-url"), "{duckdb}");
    assert!(!duckdb.contains("--cpu-and-memory <"), "{duckdb}");
    let none = help(&["system-bench", "one-shot-queries", "--help"]);
    assert!(!none.contains("--duckdb-threads"), "{none}");
    assert!(
        none.contains("approxbench system-bench systems <name>"),
        "{none}"
    );
}

#[test]
fn systems_lists_each_system_with_its_measurements_and_one_systems_options() {
    let listed = help(&["system-bench", "systems"]);
    for system in SYSTEMS {
        let line = listed
            .lines()
            .find(|line| line.split_whitespace().next() == Some(system.name))
            .unwrap_or_else(|| panic!("{} is not listed: {listed}", system.name));
        assert!(
            line.ends_with(&registry::measurements(system).join(", ")),
            "{line}"
        );
    }
    let clickhouse = help(&["system-bench", "systems", "clickhouse"]);
    assert!(
        clickhouse.contains("clickhouse options for periodic-queries:")
            && clickhouse.contains("clickhouse options for one-shot-queries:")
            && clickhouse.contains("--clickhouse-restart-command")
            && !clickhouse.contains("--victoriametrics-url"),
        "{clickhouse}"
    );
}
