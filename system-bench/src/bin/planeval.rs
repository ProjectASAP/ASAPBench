use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{bail, Context, Result};
use clap::Parser;

use aqpbm_core::harness::data::workload_series;
use aqpbm_core::harness::engine::QueryLanguage;
use aqpbm_core::harness::protocol::Protocol;
use system_bench::planeval::measured::EvaluationProtocol;
use system_bench::planeval::plan::{plan, summary, Arm};
use system_bench::planeval::run::Driver;
use usecase_study::accuracy::AnswerAt;
use usecase_study::data::{read_workload, Series};
use usecase_study::output::{
    PlanevalCost, PlanevalOutput, PlanevalQuery, PlannedQuery, UnsupportedQuery,
    OUTPUT_SCHEMA_VERSION,
};
use usecase_study::score::{read_answers, score};

#[derive(Parser, Debug)]
#[command(
    name = "planeval",
    about = "Plan each query of a spec with ASAPPlanner and run the plan with its executor at every evaluation time"
)]
struct Args {
    #[arg(long)]
    workload: PathBuf,

    #[arg(
        long,
        help = "Accuracy target the plan is sized for; omitted plans the exact answer"
    )]
    max_error: Option<f64>,

    #[arg(long, default_value_t = 0.01)]
    failure_probability: f64,

    #[arg(long, help = "Plan for a deployment that keeps no raw samples")]
    no_raw: bool,

    #[arg(
        long,
        help = "Accept a plan whose output has no accuracy guarantee for the target"
    )]
    ignore_guarantees: bool,

    #[arg(long = "query", help = "Only these query ids; repeatable")]
    queries: Vec<String>,

    #[arg(
        long,
        help = "Also run the plan's query-time reference at every evaluation and count disagreements"
    )]
    check_reference: bool,

    #[arg(
        long,
        help = "Output of the exact run of the same spec; each answer is then also scored against the exact plan's answer"
    )]
    exact: Option<PathBuf>,

    #[arg(
        long,
        help = "Bytes the executor may hold while running one evaluation; omitted keeps the executor's default"
    )]
    executor_max_bytes: Option<usize>,

    #[arg(
        long,
        help = "Plan and run nothing: score the answers in this file (planeval's output layout, such as another system's answers) against --exact and the queries' declared truth, and write the file back with the scores"
    )]
    score_answers: Option<PathBuf>,

    #[arg(
        long,
        env = "ASAP_DATASETS",
        default_value = "datasets",
        help = "Directory that imported tables' dataset paths are relative to"
    )]
    data_root: PathBuf,
    #[arg(
        long,
        help = "Directory that approxbench prepare-data wrote the data files' time-ordered copies to; default $ASAPBENCH_PREPARED_ROOT, else <data-root>/.asapbench-prepared"
    )]
    prepared_root: Option<PathBuf>,
    #[arg(
        long,
        help = "The --block-samples approxbench prepare-data was given, so its copies are found rather than prepared again; default that command's default"
    )]
    block_samples: Option<usize>,

    #[arg(
        long,
        help = "Also write every generated series to this file: one JSON line per series with its labels, sample times (ms) and values"
    )]
    samples_output: Option<PathBuf>,

    #[arg(long)]
    output: PathBuf,

    #[arg(
        long,
        help = "Pin each evaluation to this core and check the core is idle before and after it; omitted: not pinned and not checked"
    )]
    core: Option<usize>,

    #[arg(
        long,
        default_value_t = 5,
        help = "Measured runs of each evaluation's query; odd, so the median is one of them"
    )]
    runs: u32,

    #[arg(
        long,
        default_value_t = 1,
        help = "Runs of each evaluation's query before the measured ones, discarded"
    )]
    warmup_runs: u32,

    #[arg(
        long,
        default_value_t = 0.10,
        help = "A core busier than this fraction before an evaluation refuses it, after one marks it"
    )]
    max_core_busy: f64,

    #[arg(
        long,
        help = "The machine's memory type recorded in the output, for example Registered-DDR4; omitted: read from the EDAC DIMM types, else unknown-memory"
    )]
    memory_type: Option<String>,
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

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let args = Args::parse();
    let protocol = Protocol {
        warmup_runs: args.warmup_runs,
        measured_runs: args.runs,
        max_core_busy_fraction: args.max_core_busy,
    };
    protocol.check_run_count()?;
    let spec = read_workload(&args.workload)?;
    let arm = Arm {
        max_error: args.max_error,
        failure_probability: args.failure_probability,
        raw_data_retained: !args.no_raw,
        ignore_guarantees: args.ignore_guarantees,
    };
    let exact = args.exact.as_deref().map(read_answers).transpose()?;
    let generated = Instant::now();
    let series = workload_series(
        &spec,
        &args.data_root,
        &aqpbm_core::harness::data::PreparedDataLocation {
            root: args.prepared_root.clone(),
            block_samples: args.block_samples,
        },
    )?;
    let samples: usize = series.iter().map(|s| s.points.len()).sum();
    eprintln!(
        "generated {} samples in {} series in {:.1} s",
        samples,
        series.len(),
        generated.elapsed().as_secs_f64()
    );
    if let Some(path) = &args.samples_output {
        write_samples(path, &series)?;
    }
    if let Some(path) = &args.score_answers {
        let Some(exact) = exact.as_ref() else {
            bail!("--score-answers needs --exact");
        };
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
            let scored = score(query, &series, &times, given, Some(exact))?;
            entry["answers"] = serde_json::to_value(scored.answers)?;
            entry["computed_truth"] = serde_json::to_value(scored.computed_truth)?;
        }
        std::fs::write(&args.output, serde_json::to_string(&document)?)
            .with_context(|| format!("writing {}", args.output.display()))?;
        return Ok(());
    }
    let machine = system_bench::this_machine(args.memory_type.as_deref())
        .inspect_err(|error| eprintln!("the output records no machine description: {error}"))
        .ok();
    let mut queries = Vec::new();
    for query in &spec.queries {
        if !args.queries.is_empty() && !args.queries.contains(&query.id) {
            continue;
        }
        let promql = query
            .text_in(QueryLanguage::PromQl)
            .unwrap_or_default()
            .to_string();
        let planned = match plan(&spec, query, &arm).await {
            Ok(planned) => planned,
            Err(reason) => {
                eprintln!("{}: unsupported: {reason}", query.id);
                queries.push(PlanevalQuery::Unsupported(UnsupportedQuery {
                    id: query.id.clone(),
                    promql,
                    unsupported: reason,
                }));
                continue;
            }
        };
        let plan_summary = summary(&planned, arm.max_error.map(|_| arm.failure_probability))?;
        eprintln!("{}: plan {}", query.id, plan_summary);
        let mut driver = Driver::new(planned.plan, args.check_reference)
            .with_context(|| format!("installing the plan of {}", query.id))?;
        if let Some(max_bytes) = args.executor_max_bytes {
            driver = driver.with_max_bytes(max_bytes);
        }
        driver = driver.with_protocol(EvaluationProtocol::new(protocol.clone(), args.core));
        let started = Instant::now();
        let mut answered: Vec<AnswerAt> = Vec::new();
        let mut costs: Vec<PlanevalCost> = Vec::new();
        let mut disagreements = 0usize;
        let mut views_refreshed = 0usize;
        let times = spec.evaluation_times(query);
        for &t in &times {
            let evaluation = driver
                .evaluate(&series, t)
                .with_context(|| format!("{} at {t}", query.id))?;
            views_refreshed += evaluation.views_refreshed;
            if let Some(reference) = &evaluation.reference_answers {
                if reference != &evaluation.answers {
                    disagreements += 1;
                }
            }
            let cost = &evaluation.cost;
            costs.push(PlanevalCost {
                time: t,
                refresh_seconds: cost.refresh_seconds,
                samples_ingested: cost.samples_ingested,
                query_seconds: cost.query_seconds,
                compile_seconds: cost.compile_seconds,
                raw_batch_seconds: cost.raw_batch_seconds,
                samples_read_at_query: cost.samples_read_at_query,
                raw_label_bytes_read_at_query: cost.raw_label_bytes_read_at_query,
                state_bytes: cost.state_bytes,
                refresh_job: Some(cost.refresh_job.clone()),
                query_job: Some(cost.query_job.clone()),
            });
            answered.extend(
                evaluation
                    .answers
                    .into_iter()
                    .map(|(labels, value)| (t, labels, value)),
            );
        }
        let elapsed = started.elapsed().as_secs_f64();
        let scored = score(query, &series, &times, &answered, exact.as_ref())?;
        eprintln!(
            "{}: {} evaluations in {:.1} s, {} view refreshes{}",
            query.id,
            times.len(),
            elapsed,
            views_refreshed,
            if args.check_reference {
                format!(", {disagreements} disagreements with the query-time reference")
            } else {
                String::new()
            }
        );
        queries.push(PlanevalQuery::Ran(PlannedQuery {
            id: query.id.clone(),
            promql,
            unit: query.unit.clone().unwrap_or_default(),
            threshold: query.threshold,
            plan: plan_summary,
            evaluations: times.len(),
            evaluation_seconds: elapsed,
            views_refreshed,
            reference_disagreements: args.check_reference.then_some(disagreements),
            answers: scored.answers,
            computed_truth: scored.computed_truth,
            costs,
        }));
    }
    let document = PlanevalOutput {
        schema_version: OUTPUT_SCHEMA_VERSION,
        use_case: spec.name.clone(),
        arm: arm.describe(),
        planner_rev: env!("ASAP_PLANNER_REV").to_string(),
        harness_version: Some(system_bench::HARNESS_VERSION.to_string()),
        machine,
        samples,
        queries,
    };
    std::fs::write(&args.output, serde_json::to_string(&document)?)
        .with_context(|| format!("writing {}", args.output.display()))?;
    Ok(())
}
