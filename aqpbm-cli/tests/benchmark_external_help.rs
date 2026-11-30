use aqpbm_cli::cli::Cli;
use clap::CommandFactory;
use system_bench::registry::{
    Measurement, OneShotQueries, PeriodicQueries, WriteThroughput, SYSTEMS,
};

fn registry_flags<M: Measurement>() -> Vec<String> {
    let mut flags = Vec::new();
    for system in SYSTEMS {
        if let Some(measurement) = M::of(system) {
            let declared = (measurement.options())(clap::Command::new(system.name));
            flags.extend(
                declared
                    .get_arguments()
                    .map(|flag| flag.get_id().to_string()),
            );
        }
    }
    flags
}

#[test]
fn every_flag_of_run_write_throughput_and_one_shot_queries_has_help() {
    let command = Cli::command();
    let benchmark_external = command
        .find_subcommand("benchmark-external")
        .expect("approxbench has benchmark-external");
    let mut missing = Vec::new();
    for (name, from_registry) in [
        ("run", registry_flags::<PeriodicQueries>()),
        ("write-throughput", registry_flags::<WriteThroughput>()),
        ("one-shot-queries", registry_flags::<OneShotQueries>()),
    ] {
        let subcommand = benchmark_external
            .find_subcommand(name)
            .unwrap_or_else(|| panic!("benchmark-external has {name}"));
        for id in &from_registry {
            if !subcommand
                .get_arguments()
                .any(|flag| flag.get_id().as_str() == id)
            {
                missing.push(format!("{name}: registry flag {id} is not in the command"));
            }
        }
        for flag in subcommand.get_arguments() {
            let help = flag
                .get_help()
                .or(flag.get_long_help())
                .map(ToString::to_string)
                .unwrap_or_default();
            if help.trim().is_empty() {
                missing.push(format!(
                    "{name}: --{} has no help",
                    flag.get_long().unwrap_or(flag.get_id().as_str())
                ));
            }
        }
    }
    assert!(missing.is_empty(), "{}", missing.join("\n"));
}
