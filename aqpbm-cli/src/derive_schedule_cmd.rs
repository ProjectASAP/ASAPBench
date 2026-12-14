use std::io::Write;
use std::path::PathBuf;

use anyhow::{Context, Result};
use aqpbm_core::harness::schedule::{read_requests, read_schedule, ScheduleFiles, ScheduledQuery};
use aqpbm_core::harness::schedule_yaml::{
    derive_query_schedule, NonRepetitiveFile, NonRepetitiveItem, Regularity,
};
use clap::Parser;
use serde_json::json;

#[derive(clap::ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegularityChoice {
    Exact,
    Tolerant,
}

#[derive(Parser, Debug)]
#[command(next_line_help = true)]
pub struct DeriveScheduleArgs {
    #[arg(long, help = "The schedule's queries file, one query per line")]
    pub queries: PathBuf,
    #[arg(long, help = "The schedule's requests file, one request per line")]
    pub requests: PathBuf,
    #[arg(
        long,
        env = "ASAP_DATASETS",
        default_value = "datasets",
        help = "Directory that --non-repetitive-file is relative to"
    )]
    pub data_root: PathBuf,
    #[arg(long, help = "Write the query schedule here, as YAML")]
    pub out: PathBuf,
    #[arg(
        long,
        help = "The name the query schedule carries; default the file name of --out without its extension"
    )]
    pub name: Option<String>,
    #[arg(
        long,
        help = "Write the requests that repeat no fixed period to this file, relative to --data-root, one per line, and name it in the query schedule; omitted lists them in the query schedule itself"
    )]
    pub non_repetitive_file: Option<String>,
    #[arg(
        long,
        value_enum,
        default_value_t = RegularityChoice::Exact,
        help = "exact: a query's requests become one repeating rule only when they expand back to exactly the same requests; tolerant: also when most gaps between them are near their median gap, which changes the requests"
    )]
    pub regular: RegularityChoice,
    #[arg(
        long,
        default_value_t = 0.9,
        help = "With --regular tolerant: the least share of a query's gaps near the median gap"
    )]
    pub regular_share: f64,
    #[arg(
        long,
        default_value_t = 1000,
        help = "With --regular tolerant: how far, in ms, a gap may be from the median gap and still count as near it"
    )]
    pub regular_tolerance_ms: i64,
}

fn read_query_lines(path: &PathBuf) -> Result<Vec<ScheduledQuery>> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    text.lines()
        .enumerate()
        .filter(|(_, line)| !line.trim().is_empty())
        .map(|(number, line)| {
            serde_json::from_str(line)
                .with_context(|| format!("{} line {}", path.display(), number + 1))
        })
        .collect()
}

pub fn run(args: DeriveScheduleArgs) -> Result<()> {
    let queries = read_query_lines(&args.queries)?;
    let entries = read_requests(&args.requests)?;
    let name = args.name.clone().unwrap_or_else(|| {
        args.out
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_default()
    });
    let regularity = match args.regular {
        RegularityChoice::Exact => Regularity::Exact,
        RegularityChoice::Tolerant => Regularity::Tolerant {
            share: args.regular_share,
            tolerance_ms: args.regular_tolerance_ms,
        },
    };
    let derived =
        derive_query_schedule(&name, queries, &entries, regularity).map_err(anyhow::Error::msg)?;
    let mut schedule = derived.schedule;
    let non_repetitive_requests = derived.non_repetitive.len();
    match &args.non_repetitive_file {
        Some(file) => {
            let path = args.data_root.join(file);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let mut out = std::io::BufWriter::new(
                std::fs::File::create(&path)
                    .with_context(|| format!("creating {}", path.display()))?,
            );
            for request in &derived.non_repetitive {
                serde_json::to_writer(&mut out, request)?;
                out.write_all(b"\n")?;
            }
            out.flush()?;
            schedule.non_repetitive = vec![NonRepetitiveItem::FromFile(NonRepetitiveFile {
                from_file: file.clone(),
            })];
        }
        None => {
            schedule.non_repetitive = derived
                .non_repetitive
                .into_iter()
                .map(NonRepetitiveItem::Request)
                .collect();
        }
    }
    std::fs::write(&args.out, serde_norway::to_string(&schedule)?)
        .with_context(|| format!("writing {}", args.out.display()))?;
    let original = read_schedule(
        &ScheduleFiles {
            queries: Some(args.queries.display().to_string()),
            requests: Some(args.requests.display().to_string()),
            query_schedule: None,
            filter: Default::default(),
        },
        std::path::Path::new(""),
    )?;
    let expanded = read_schedule(
        &ScheduleFiles {
            queries: None,
            requests: None,
            query_schedule: Some(std::path::absolute(&args.out)?.display().to_string()),
            filter: Default::default(),
        },
        &args.data_root,
    )?;
    let same = |a: &aqpbm_core::harness::schedule::ScheduledRequest,
                b: &aqpbm_core::harness::schedule::ScheduledRequest| {
        a.index == b.index
            && a.send_ms == b.send_ms
            && a.kind == b.kind
            && a.class == b.class
            && a.query.id == b.query.id
            && a.request == b.request
    };
    let differing = original
        .iter()
        .zip(&expanded)
        .filter(|(a, b)| !same(a, b))
        .count()
        + original.len().abs_diff(expanded.len());
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "repetitive_queries": derived.repetitive_queries,
            "repetitive_requests": expanded.len().saturating_sub(non_repetitive_requests),
            "non_repetitive_requests": non_repetitive_requests,
            "requests_before": original.len(),
            "requests_after": expanded.len(),
            "identical": differing == 0,
            "differing_requests": differing,
        }))?
    );
    Ok(())
}
