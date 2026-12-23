//! `asapbench`, the approximate query processing benchmark suite.
//!
//! `sketch-bench run` measures one row of the sketch bundle, and `sketch-bench
//! list` enumerates that bundle's `(variant, library)` pairs.

// Global allocator selection across the `heap-jemalloc` / `heap-track` feature
// pair: bare jemalloc, `TrackingAllocator` wrapping jemalloc or System, or the
// implicit System allocator. The static is what `#[global_allocator]` needs.
#[cfg(all(feature = "heap-jemalloc", not(feature = "heap-track")))]
#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

#[cfg(all(feature = "heap-jemalloc", feature = "heap-track"))]
#[global_allocator]
static GLOBAL: aqpbm_core::metrics::heap_track::TrackingAllocator<tikv_jemallocator::Jemalloc> =
    aqpbm_core::metrics::heap_track::TrackingAllocator(tikv_jemallocator::Jemalloc);

#[cfg(all(feature = "heap-track", not(feature = "heap-jemalloc")))]
#[global_allocator]
static GLOBAL: aqpbm_core::metrics::heap_track::TrackingAllocator<std::alloc::System> =
    aqpbm_core::metrics::heap_track::TrackingAllocator(std::alloc::System);

use anyhow::Result;
use aqpbm_cli::cli::{Cmd, SketchBenchCmd, SystemBenchCmd};
#[cfg(feature = "sketch-bench")]
use aqpbm_cli::sketchbench;
use aqpbm_cli::{
    atomic_costs_cmd, benchmark_external_cmd, derive_schedule_cmd, describe_schedule_cmd,
    flatten_cmd, prepare_data_cmd, run_cmd, system_file, system_start,
};

fn main() -> Result<()> {
    let cli = system_file::parse_command_line(std::env::args_os().collect())?;
    #[cfg(feature = "heap-track")]
    if let Cmd::SketchBench(SketchBenchCmd::Run(args)) = &cli.command {
        if args.workers <= 1 {
            aqpbm_core::metrics::heap_track::enable();
        }
    }
    let chosen = cli.benchmark_settings.iter().cloned().collect();
    aqpbm_core::settings::choose(&chosen).map_err(anyhow::Error::msg)?;
    match cli.command {
        Cmd::BenchmarkSettings => {
            aqpbm_cli::cli::print_benchmark_settings();
            Ok(())
        }
        Cmd::SketchBench(command) => match command {
            #[cfg(feature = "sketch-bench")]
            SketchBenchCmd::Run(args) => sketchbench::run_sketchbench(args),
            #[cfg(feature = "sketch-bench")]
            SketchBenchCmd::List => sketchbench::list_impls(),
            #[cfg(not(feature = "sketch-bench"))]
            SketchBenchCmd::Run(_) | SketchBenchCmd::List => anyhow::bail!(
                "this asapbench was built without the sketch libraries; build it with them: cargo build --release -p aqpbm-cli"
            ),
            SketchBenchCmd::AtomicCosts(args) => atomic_costs_cmd::run(args),
            SketchBenchCmd::Flatten(args) => flatten_cmd::run(args),
        },
        Cmd::SystemBench(command) => match command {
            SystemBenchCmd::Run(args) => run_cmd::run(*args),
            SystemBenchCmd::PeriodicQueries(args) => {
                benchmark_external_cmd::periodic_queries_cmd(*args)
            }
            SystemBenchCmd::PeriodicReport(args) => {
                benchmark_external_cmd::periodic_report_cmd(args)
            }
            SystemBenchCmd::OneShotQueries(args) => {
                benchmark_external_cmd::one_shot_queries_cmd(*args)
            }
            SystemBenchCmd::OneShotReport(args) => {
                benchmark_external_cmd::one_shot_report_cmd(args)
            }
            SystemBenchCmd::WriteThroughput(args) => {
                benchmark_external_cmd::write_throughput_cmd(*args)
            }
            SystemBenchCmd::CompareScheduled(args) => {
                benchmark_external_cmd::compare_scheduled_cmd(args)
            }
            SystemBenchCmd::PrepareData(args) => prepare_data_cmd::run(args),
            SystemBenchCmd::DescribeSchedule(args) => describe_schedule_cmd::run(args),
            SystemBenchCmd::DeriveSchedule(args) => derive_schedule_cmd::run(args),
            #[cfg(feature = "planeval")]
            SystemBenchCmd::PlanInProcess(args) => {
                system_bench::planeval::plan_in_process::plan_in_process(*args)
            }
            #[cfg(not(feature = "planeval"))]
            SystemBenchCmd::PlanInProcess(_) => anyhow::bail!(
                "this asapbench was built without ASAPPlanner; build it with the planeval feature: cargo build --release -p aqpbm-cli --features planeval"
            ),
            SystemBenchCmd::ScoreAnswers(args) => system_bench::score_answers::score_answers(args),
            SystemBenchCmd::Systems(args) => system_file::systems_cmd(args),
            SystemBenchCmd::Start(args) => system_start::start_cmd(args),
            SystemBenchCmd::Install(args) => system_start::install_cmd(args),
            SystemBenchCmd::Restart(args) => system_start::restart_cmd(args),
            SystemBenchCmd::Stop(args) => system_start::stop_cmd(args),
            SystemBenchCmd::Check(args) => system_start::check_cmd(args),
        },
    }
}
