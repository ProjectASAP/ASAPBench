use std::collections::BTreeMap;
use std::path::PathBuf;

use anyhow::{Context, Result};
use aqpbm_core::harness::engine::{Request, WorkloadSpec};
use aqpbm_core::harness::schedule::read_schedule;
use clap::Parser;
use serde_json::json;

#[derive(Parser, Debug)]
#[command(next_line_help = true)]
pub struct DescribeScheduleArgs {
    #[arg(
        long,
        help = "The workload spec whose schedule to describe, its filter applied"
    )]
    pub spec: PathBuf,
    #[arg(
        long,
        env = "ASAP_DATASETS",
        default_value = "datasets",
        help = "Directory that the schedule's paths are relative to"
    )]
    pub data_root: PathBuf,
    #[arg(
        long,
        help = "Write the description here: per query its requests' kinds, classes, evaluation times and range steps"
    )]
    pub out: PathBuf,
}

#[derive(Default)]
struct Described {
    kinds: BTreeMap<&'static str, u64>,
    classes: BTreeMap<String, u64>,
    evaluation_times_ms: Vec<i64>,
    ranges: BTreeMap<(u64, i64), u64>,
    instant_steps: BTreeMap<u64, u64>,
}

pub fn run(args: DescribeScheduleArgs) -> Result<()> {
    let text = std::fs::read_to_string(&args.spec)
        .with_context(|| format!("reading {}", args.spec.display()))?;
    let spec: WorkloadSpec =
        serde_json::from_str(&text).with_context(|| format!("parsing {}", args.spec.display()))?;
    let files = spec
        .schedule
        .as_ref()
        .with_context(|| format!("{} has no schedule", args.spec.display()))?;
    let requests = read_schedule(files, &args.data_root)?;
    let mut per_query: BTreeMap<String, (Described, serde_json::Value)> = BTreeMap::new();
    for request in &requests {
        let entry = per_query.entry(request.query.id.clone()).or_insert_with(|| {
            (
                Described::default(),
                json!({"kind": request.query.kind.name(), "texts": request.query.texts, "lookback_ms": request.query.lookback_ms}),
            )
        });
        let described = &mut entry.0;
        *described.kinds.entry(request.kind.name()).or_default() += 1;
        *described
            .classes
            .entry(request.class.clone().unwrap_or_default())
            .or_default() += 1;
        match &request.request {
            Request::Instant {
                time_ms, step_ms, ..
            } => {
                described.evaluation_times_ms.push(*time_ms);
                if let Some(step) = step_ms {
                    *described.instant_steps.entry(*step).or_default() += 1;
                }
            }
            Request::Range {
                start_ms,
                end_ms,
                step_ms,
                ..
            } => {
                described.evaluation_times_ms.push(*end_ms);
                *described
                    .ranges
                    .entry((*step_ms, end_ms - start_ms))
                    .or_default() += 1;
            }
            Request::Labels { end_ms, .. } | Request::LabelValues { end_ms, .. } => {
                described.evaluation_times_ms.push(*end_ms)
            }
        }
    }
    let queries: Vec<serde_json::Value> = per_query
        .into_iter()
        .map(|(id, (mut described, query))| {
            described.evaluation_times_ms.sort_unstable();
            json!({
                "id": id,
                "query": query,
                "requests": described.evaluation_times_ms.len(),
                "kinds": described.kinds,
                "classes": described.classes,
                "evaluation_times_ms": described.evaluation_times_ms,
                "ranges": described.ranges.iter().map(|((step, span), count)| json!({"step_ms": step, "span_ms": span, "requests": count})).collect::<Vec<_>>(),
                "instant_steps_ms": described.instant_steps.iter().map(|(step, count)| json!({"step_ms": step, "requests": count})).collect::<Vec<_>>(),
            })
        })
        .collect();
    let document = json!({
        "workload": spec.name,
        "schedule": files,
        "requests": requests.len(),
        "first_send_ms": requests.first().map(|r| r.send_ms),
        "last_send_ms": requests.last().map(|r| r.send_ms),
        "queries": queries,
    });
    std::fs::write(&args.out, serde_json::to_string(&document)?)
        .with_context(|| format!("writing {}", args.out.display()))?;
    println!(
        "{}",
        json!({"requests": requests.len(), "queries": document["queries"].as_array().map_or(0, Vec::len)})
    );
    Ok(())
}
