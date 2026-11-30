use std::path::Path;

use anyhow::{Context, Result};
use aqpbm_core::harness::engine::WorkloadSpec;

pub use aqpbm_core::accuracy::declared_truth::Series;

pub type Slice<'a> = (&'a Series, &'a [(i64, f64)]);

pub fn read_workload(path: &Path) -> Result<WorkloadSpec> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let workload: WorkloadSpec =
        serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
    workload
        .check()
        .map_err(anyhow::Error::msg)
        .with_context(|| format!("checking {}", path.display()))?;
    Ok(workload)
}

pub fn between(series: &[Series], start_exclusive: i64, end_inclusive: i64) -> Vec<Slice<'_>> {
    series
        .iter()
        .map(|s| (s, s.between(start_exclusive, end_inclusive)))
        .filter(|(_, points)| !points.is_empty())
        .collect()
}

pub fn up_to(series: &[Series], end_inclusive: i64) -> Vec<Slice<'_>> {
    series
        .iter()
        .map(|s| (s, s.up_to(end_inclusive)))
        .filter(|(_, points)| !points.is_empty())
        .collect()
}
