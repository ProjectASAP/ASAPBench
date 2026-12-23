use std::path::PathBuf;

use anyhow::{bail, Context, Result};
use aqpbm_core::harness::engine::WorkloadSpec;
use aqpbm_core::harness::prepared_data::{
    has_generated_series, prepared_root, PrepareOptions, PreparedSet,
};
use clap::Parser;
use serde_json::json;

#[derive(Parser, Debug)]
#[command(next_line_help = true)]
pub struct PrepareDataArgs {
    #[arg(
        long,
        help = "The workload spec whose data to prepare: its data_files, and with a schedule also the series it generates (data and metrics)"
    )]
    pub workload: PathBuf,
    #[arg(
        long,
        env = "ASAP_DATASETS",
        default_value = "datasets",
        help = "Directory that the data files' paths are relative to"
    )]
    pub data_root: PathBuf,
    #[arg(
        long,
        help = "Directory that holds prepared data, one subdirectory per data file; default $ASAPBENCH_PREPARED_ROOT, else <data-root>/.asapbench-prepared"
    )]
    pub prepared_root: Option<PathBuf>,
    #[arg(
        long,
        help = "Directory that holds the generated series of a workload with a schedule, as time-ordered blocks; a run reads them from <run directory>/prepared-data. Needed when such a workload has data or metrics"
    )]
    pub generated_directory: Option<PathBuf>,
    #[arg(long, default_value_t = PrepareOptions::default().block_samples, help = "Samples per time-ordered block")]
    pub block_samples: usize,
    #[arg(
        long,
        default_value_t = PrepareOptions::default().sort_buffer_samples,
        help = "Samples one data file sorts in memory before it spills a sorted run to disk (24 bytes each)"
    )]
    pub sort_buffer_samples: usize,
    #[arg(long, default_value_t = PrepareOptions::default().parallel_files, help = "Data files prepared at once")]
    pub parallel_files: usize,
    #[arg(
        long,
        help = "Write the metric facts of the prepared data to this file: per metric its series, samples and sample rate"
    )]
    pub facts_output: Option<PathBuf>,
    #[arg(
        long,
        requires = "facts_through_ms",
        help = "Count the metric facts only over samples after this time (Unix ms); default the whole span"
    )]
    pub facts_after_ms: Option<i64>,
    #[arg(
        long,
        requires = "facts_after_ms",
        help = "Count the metric facts only over samples at or before this time (Unix ms)"
    )]
    pub facts_through_ms: Option<i64>,
}

pub fn run(args: PrepareDataArgs) -> Result<()> {
    let text = std::fs::read_to_string(&args.workload)
        .with_context(|| format!("reading {}", args.workload.display()))?;
    let spec: WorkloadSpec = serde_json::from_str(&text)
        .with_context(|| format!("parsing {}", args.workload.display()))?;
    let generates = spec.schedule.is_some() && has_generated_series(&spec);
    if spec.data_files.is_empty() && !generates {
        bail!(
            "{} has nothing to prepare: it lists no data_files, and generated series are prepared only for a workload with a schedule",
            args.workload.display()
        );
    }
    let options = PrepareOptions {
        block_samples: args.block_samples,
        sort_buffer_samples: args.sort_buffer_samples,
        parallel_files: args.parallel_files,
    };
    let root = args
        .prepared_root
        .clone()
        .unwrap_or_else(|| prepared_root(&args.data_root));
    let set = if generates {
        let Some(generated) = &args.generated_directory else {
            bail!(
                "{} has a schedule and generates series: say where to keep them with --generated-directory",
                args.workload.display()
            );
        };
        PreparedSet::prepare_scheduled(&spec, &args.data_root, &root, generated, &options)?
    } else {
        PreparedSet::prepare(&spec.data_files, &args.data_root, &root, &options)?
    };
    let window = args.facts_after_ms.zip(args.facts_through_ms);
    if let Some(path) = &args.facts_output {
        let facts = set.metric_facts(window)?;
        std::fs::write(path, serde_json::to_string_pretty(&facts)?)
            .with_context(|| format!("writing {}", path.display()))?;
    }
    let files: Vec<_> = set
        .files
        .iter()
        .map(|file| {
            json!({
                "path": file.path,
                "region": file.region,
                "prepared": file.directory,
                "sha256": file.manifest.source.sha256,
                "lines": file.manifest.lines,
                "series": file.manifest.series,
                "samples": file.manifest.samples,
                "null_values": file.manifest.null_values,
                "empty_labels": file.manifest.empty_labels,
                "first_ms": file.manifest.first_ms,
                "last_ms": file.manifest.last_ms,
                "blocks": file.manifest.blocks.len(),
            })
        })
        .collect();
    println!(
        "{}",
        serde_json::to_string_pretty(
            &json!({"files": files, "span_ms": set.span_ms(), "samples": set.samples()})
        )?
    );
    Ok(())
}
