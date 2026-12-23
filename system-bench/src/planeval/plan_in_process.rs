use std::path::PathBuf;
use std::time::Instant;

use anyhow::{Context, Result};
use clap::Args;

use aqpbm_core::harness::engine::QueryLanguage;
use aqpbm_core::harness::protocol::Protocol;
use usecase_study::accuracy::AnswerAt;
use usecase_study::data::read_workload;
use usecase_study::output::{
    PlanevalCost, PlanevalOutput, PlanevalQuery, PlannedQuery, UnsupportedQuery,
    OUTPUT_SCHEMA_VERSION,
};
use usecase_study::score::{read_answers, score};

use crate::planeval::measured::EvaluationProtocol;
use crate::planeval::plan::{plan, summary, Arm};
use crate::planeval::run::Driver;
use crate::workload_series::WorkloadSeriesArgs;

#[derive(Args, Debug)]
pub struct PlanInProcessArgs {
    #[command(flatten)]
    pub data: WorkloadSeriesArgs,

    #[arg(
        long,
        help = "Accuracy target the plan is sized for; omitted plans the exact answer"
    )]
    pub max_error: Option<f64>,

    #[arg(long, default_value_t = 0.01)]
    pub failure_probability: f64,

    #[arg(long, help = "Plan for a deployment that keeps no raw samples")]
    pub no_raw: bool,

    #[arg(
        long,
        help = "Accept a plan whose output has no accuracy guarantee for the target"
    )]
    pub ignore_guarantees: bool,

    #[arg(long = "query", help = "Only these query ids; repeatable")]
    pub queries: Vec<String>,

    #[arg(
        long,
        help = "Also run the plan's query-time reference at every evaluation and count disagreements"
    )]
    pub check_reference: bool,

    #[arg(
        long,
        help = "Output of the exact run of the same spec; each answer is then also scored against the exact plan's answer"
    )]
    pub exact: Option<PathBuf>,

    #[arg(
        long,
        help = "Bytes the executor may hold while running one evaluation; omitted keeps the executor's default"
    )]
    pub executor_max_bytes: Option<usize>,

    #[arg(long)]
    pub output: PathBuf,

    #[arg(
        long,
        help = "Pin each evaluation to this core and check the core is idle before and after it; omitted: not pinned and not checked"
    )]
    pub core: Option<usize>,

    #[arg(
        long,
        default_value_t = 5,
        help = "Measured runs of each evaluation's query; odd, so the median is one of them"
    )]
    pub runs: u32,

    #[arg(
        long,
        default_value_t = 1,
        help = "Runs of each evaluation's query before the measured ones, discarded"
    )]
    pub warmup_runs: u32,

    #[arg(
        long,
        default_value_t = 0.10,
        help = "A core busier than this fraction before an evaluation refuses it, after one marks it"
    )]
    pub max_core_busy: f64,

    #[arg(
        long,
        help = "The machine's memory type recorded in the output, for example Registered-DDR4; omitted: read from the EDAC DIMM types, else unknown-memory"
    )]
    pub memory_type: Option<String>,
}

pub fn plan_in_process(args: PlanInProcessArgs) -> Result<()> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("starting the runtime the planner runs in")?
        .block_on(run(args))
}

async fn run(args: PlanInProcessArgs) -> Result<()> {
    let protocol = Protocol {
        warmup_runs: args.warmup_runs,
        measured_runs: args.runs,
        max_core_busy_fraction: args.max_core_busy,
    };
    protocol.check_run_count()?;
    let spec = read_workload(&args.data.workload)?;
    let arm = Arm {
        max_error: args.max_error,
        failure_probability: args.failure_probability,
        raw_data_retained: !args.no_raw,
        ignore_guarantees: args.ignore_guarantees,
    };
    let exact = args.exact.as_deref().map(read_answers).transpose()?;
    let (series, samples) = args.data.series(&spec)?;
    let machine = crate::this_machine(args.memory_type.as_deref())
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
        harness_version: Some(crate::HARNESS_VERSION.to_string()),
        machine,
        benchmark_settings: Some(
            aqpbm_core::settings::settings().values(aqpbm_core::settings::Area::System),
        ),
        samples,
        queries,
    };
    std::fs::write(&args.output, serde_json::to_string(&document)?)
        .with_context(|| format!("writing {}", args.output.display()))?;
    Ok(())
}
