use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::Args;
use usecase_study::data::read_workload;
use usecase_study::score::{read_answers, score};

use crate::workload_series::WorkloadSeriesArgs;

#[derive(Args, Debug)]
pub struct ScoreAnswersArgs {
    #[command(flatten)]
    pub data: WorkloadSeriesArgs,

    #[arg(
        long,
        help = "Answers to score, in plan-in-process's output layout, such as another system's answers"
    )]
    pub answers: PathBuf,

    #[arg(
        long,
        help = "Output of the exact run of the same workload; each answer is scored against the exact plan's answer"
    )]
    pub exact: PathBuf,

    #[arg(
        long,
        help = "The answers file written back with the scores against --exact and the queries' declared truth"
    )]
    pub output: PathBuf,
}

pub fn score_answers(args: ScoreAnswersArgs) -> Result<()> {
    let spec = read_workload(&args.data.workload)?;
    let exact = read_answers(&args.exact)?;
    let (series, _) = args.data.series(&spec)?;
    let path = &args.answers;
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let mut document: serde_json::Value =
        serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
    let answered = read_answers(path)?;
    for entry in document["queries"].as_array_mut().into_iter().flatten() {
        if entry.get("unsupported").is_some() {
            continue;
        }
        let Some(id) = entry["id"].as_str().map(str::to_string) else {
            continue;
        };
        let query = spec.query(&id).with_context(|| {
            format!(
                "{} answers query {id}, which the spec has not",
                path.display()
            )
        })?;
        let times = spec.evaluation_times(query);
        let given = answered.get(&id).map_or(&[][..], Vec::as_slice);
        let scored = score(query, &series, &times, given, Some(&exact))?;
        entry["answers"] = serde_json::to_value(scored.answers)?;
        entry["computed_truth"] = serde_json::to_value(scored.computed_truth)?;
    }
    std::fs::write(&args.output, serde_json::to_string(&document)?)
        .with_context(|| format!("writing {}", args.output.display()))
}
