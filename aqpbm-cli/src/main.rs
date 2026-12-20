//! `approxbench`, the approximate query processing benchmark suite.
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
use aqpbm_cli::cli::{Cli, Cmd, SketchBenchCmd, SystemBenchCmd};
use aqpbm_cli::{
    atomic_costs_cmd, benchmark_external_cmd, derive_schedule_cmd, describe_schedule_cmd,
    flatten_cmd, prepare_data_cmd, sketchbench,
};
use clap::Parser;

fn main() -> Result<()> {
    let cli = Cli::parse();
    #[cfg(feature = "heap-track")]
    if let Cmd::SketchBench(SketchBenchCmd::Run(args)) = &cli.command {
        if args.workers <= 1 {
            aqpbm_core::metrics::heap_track::enable();
        }
    }
    match cli.command {
        Cmd::SketchBench(command) => match command {
            SketchBenchCmd::Run(args) => sketchbench::run_sketchbench(args),
            SketchBenchCmd::List => sketchbench::list_impls(),
            SketchBenchCmd::AtomicCosts(args) => atomic_costs_cmd::run(args),
            SketchBenchCmd::Flatten(args) => flatten_cmd::run(args),
        },
        Cmd::SystemBench(command) => match command {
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
        },
    }
}
