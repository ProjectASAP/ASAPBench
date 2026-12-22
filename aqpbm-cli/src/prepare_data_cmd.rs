use std::path::PathBuf;

use anyhow::{bail, Context, Result};
use aqpbm_core::harness::engine::WorkloadSpec;
use aqpbm_core::harness::prepared_data::{prepared_root, PrepareOptions, PreparedSet};
use clap::Parser;
use serde_json::json;

#[derive(Parser, Debug)]
#[command(next_line_help = true)]
pub struct PrepareDataArgs {
    #[arg(long, help = "The workload spec whose data_files to prepare")]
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
    if spec.data_files.is_empty() {
        bail!("{} lists no data_files", args.workload.display());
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
    let set = PreparedSet::prepare(&spec.data_files, &args.data_root, &root, &options)?;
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
                "path": file.data_file.path,
                "region": file.data_file.region,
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
