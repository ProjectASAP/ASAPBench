use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Instant;

use anyhow::{Context, Result};
use aqpbm_core::harness::data::workload_series;
use aqpbm_core::harness::engine::QueryLanguage;
use aqpbm_usecase::data::read_workload;
use aqpbm_usecase::output::{SystemevalOutput, OUTPUT_SCHEMA_VERSION};
use aqpbm_usecase::score::read_answers;
use clap::builder::PossibleValuesParser;
use clap::Parser;

use system_bench::prometheus_api::query::ask;
use system_bench::systemeval::query::Collected;
use system_bench::systemeval::servers::{Server, SERVERS};
use system_bench::systemeval::write::{Options, Writer};

#[derive(Parser, Debug)]
#[command(
    name = "systemeval",
    about = "Write a spec's samples to a time series system by Prometheus Remote Write in time order and, at each \
             evaluation time, make the samples written so far visible and ask the queries due then"
)]
struct Args {
    #[arg(long)]
    spec: PathBuf,

    #[arg(long, value_parser = PossibleValuesParser::new(SERVERS))]
    system: String,

    #[arg(long, help = "Base URL of the system, e.g. http://127.0.0.1:8428")]
    url: String,

    #[arg(
        long,
        default_value_t = 10_000,
        help = "Most samples in one Remote Write request"
    )]
    batch_samples: usize,

    #[arg(
        long,
        help = "Replay at this many times the data's own rate; omitted writes as fast as the system accepts"
    )]
    speed: Option<f64>,

    #[arg(
        long,
        default_value_t = 1000,
        help = "With --speed, the most data time one request spans, in ms"
    )]
    flush_ms: i64,

    #[arg(
        long,
        help = "Output of an exact run of the same spec; each answer is then also scored against it"
    )]
    exact: Option<PathBuf>,

    #[arg(long = "query", help = "Only these query ids; repeatable")]
    queries: Vec<String>,

    #[arg(
        long,
        env = "ASAP_DATASETS",
        default_value = "datasets",
        help = "Directory that imported tables' dataset paths are relative to"
    )]
    data_root: PathBuf,

    #[arg(long)]
    out: PathBuf,
}

fn main() -> Result<()> {
    let args = Args::parse();
    let server =
        Server::connect(&args.system, &args.url).expect("clap accepts only listed systems");
    let spec = read_workload(&args.spec)?;
    let generated = Instant::now();
    let series = workload_series(&spec, &args.data_root)?;
    eprintln!(
        "generated {} samples in {} series in {:.1} s",
        series.iter().map(|s| s.points.len()).sum::<usize>(),
        series.len(),
        generated.elapsed().as_secs_f64()
    );
    let exact = args.exact.as_deref().map(read_answers).transpose()?;
    let asked: Vec<_> = spec
        .queries
        .iter()
        .filter(|q| args.queries.is_empty() || args.queries.contains(&q.id))
        .collect();
    let mut due: BTreeMap<i64, Vec<usize>> = BTreeMap::new();
    for (i, query) in asked.iter().enumerate() {
        for t in spec.evaluation_times(query) {
            due.entry(t).or_default().push(i);
        }
    }
    let options = Options {
        batch_samples: args.batch_samples,
        speed: args.speed,
        flush_ms: args.flush_ms,
    };
    let start_ms = spec.data_start_ms().unwrap_or(0);
    let end_ms = spec.data_end_ms().unwrap_or(start_ms);
    let mut writer = Writer::new(&series, &server, start_ms, &options);
    let mut collected: Vec<Collected> = asked.iter().map(|_| Collected::default()).collect();
    let started = Instant::now();
    writer.start_clock();
    for (&t, queries) in &due {
        writer.write_through(t)?;
        writer.make_visible(t)?;
        for &i in queries {
            let promql = asked[i].text_in(QueryLanguage::PromQl).unwrap_or_default();
            collected[i].record(t, ask(server.agent(), server.base(), promql, t));
        }
    }
    writer.write_through(end_ms)?;
    writer.make_visible(end_ms)?;
    let run_seconds = started.elapsed().as_secs_f64();
    let write = writer.summary()?;
    eprintln!(
        "{}: {} samples at {:.0} samples/s, {} evaluation times, {:.1} s",
        server.name(),
        writer.samples(),
        write.samples_per_second,
        due.len(),
        run_seconds
    );
    let mut queries = Vec::new();
    for (query, collected) in asked.iter().zip(collected) {
        let out = collected
            .finish(query, &series, exact.as_ref())
            .with_context(|| format!("answers of {}", query.id))?;
        eprintln!(
            "{}: {} evaluations, {} failed",
            query.id, out.evaluations, out.failed_evaluations
        );
        queries.push(out);
    }
    let document = SystemevalOutput {
        schema_version: OUTPUT_SCHEMA_VERSION,
        use_case: spec.name.clone(),
        system: server.name().to_string(),
        samples: writer.samples(),
        run_seconds,
        write,
        queries,
    };
    std::fs::write(&args.out, serde_json::to_string(&document)?)
        .with_context(|| format!("writing {}", args.out.display()))?;
    Ok(())
}
