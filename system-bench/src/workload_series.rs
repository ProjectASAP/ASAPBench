use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{Context, Result};
use aqpbm_core::harness::data::{workload_series, PreparedDataLocation};
use aqpbm_core::harness::engine::WorkloadSpec;
use clap::Args;
use usecase_study::data::Series;

#[derive(Args, Debug)]
pub struct WorkloadSeriesArgs {
    #[arg(long)]
    pub workload: PathBuf,

    #[arg(
        long,
        env = "ASAP_DATASETS",
        default_value = "datasets",
        help = "Directory that imported tables' dataset paths are relative to"
    )]
    pub data_root: PathBuf,
    #[arg(
        long,
        help = "Directory that asapbench system-bench prepare-data wrote the data files' time-ordered copies to; default $ASAPBENCH_PREPARED_ROOT, else <data-root>/.asapbench-prepared"
    )]
    pub prepared_root: Option<PathBuf>,
    #[arg(
        long,
        help = "The --block-samples asapbench system-bench prepare-data was given, so its copies are found rather than prepared again; default that command's default"
    )]
    pub block_samples: Option<usize>,

    #[arg(
        long,
        help = "Also write every generated series to this file: one JSON line per series with its labels, sample times (ms) and values"
    )]
    pub samples_output: Option<PathBuf>,
}

impl WorkloadSeriesArgs {
    pub fn series(&self, spec: &WorkloadSpec) -> Result<(Vec<Series>, usize)> {
        let generated = Instant::now();
        let series = workload_series(
            spec,
            &self.data_root,
            &PreparedDataLocation {
                generated: None,
                root: self.prepared_root.clone(),
                block_samples: self.block_samples,
            },
        )?;
        let samples: usize = series.iter().map(|s| s.points.len()).sum();
        eprintln!(
            "generated {} samples in {} series in {:.1} s",
            samples,
            series.len(),
            generated.elapsed().as_secs_f64()
        );
        if let Some(path) = &self.samples_output {
            write_samples(path, &series)?;
        }
        Ok((series, samples))
    }
}

fn write_samples(path: &Path, series: &[Series]) -> Result<()> {
    let file =
        std::fs::File::create(path).with_context(|| format!("creating {}", path.display()))?;
    let mut out = std::io::BufWriter::new(file);
    for s in series {
        let (times, values): (Vec<i64>, Vec<f64>) = s.points.iter().copied().unzip();
        serde_json::to_writer(
            &mut out,
            &serde_json::json!({"labels": s.labels, "times": times, "values": values}),
        )?;
        out.write_all(b"\n")?;
    }
    out.flush()
        .with_context(|| format!("writing {}", path.display()))
}
