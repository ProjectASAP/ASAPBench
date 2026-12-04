//! Per-value tail error of the executor's UnivMon state
//! (`asap_sketchlib::UnivMon`, updated as the executor's
//! `UnivMonAccumulator::insert_sample` does: one unit-weight update of the
//! sample's f64 bits per row) for its distinct count (relative error) and
//! frequency entropy (absolute error, bits). Its total (`estimate_l1`) is the
//! exact row count, so it is not measured.
//!
//! A point is (shape, distribution, distinct count `n`, panes `m`). A trial
//! makes a stream of `4 n` rows over exactly `n` keys: every key once, then
//! `3 n` more rows, each key drawn uniformly (`uniform`) or from Zipf(1.1)
//! over the `n` keys (`zipf1.1`). Each row goes to a uniformly random pane;
//! one state per non-empty pane is built and merged in pane order, as a
//! window chain merges its panes. The errors are against the stream's exact
//! distinct count and entropy. One JSON line per (point, statistic), as
//! `hll-tail-study` prints them, plus the shape and distribution.
//!
//! Usage: univmon-tail --shapes 256:5:1024:16,13500:1:1:19 --counts 1,10,100
//!        --panes 1,6 --trials 200 --deltas 0.02,0.05 [--seed 1] [--threads 32]

use asap_sketchlib::{DataInput, UnivMon};
use rand::{Rng, SeedableRng};
use rand_distr::{Distribution, Zipf};
use rand_xoshiro::Xoshiro256PlusPlus;
use rayon::prelude::*;

#[derive(Clone, Copy)]
struct Shape {
    heap_size: usize,
    rows: usize,
    cols: usize,
    layers: usize,
}

const DISTRIBUTIONS: [&str; 2] = ["uniform", "zipf1.1"];
const ROWS_PER_KEY: u64 = 4;

struct Job {
    shape: Shape,
    distribution: &'static str,
    n: u64,
    panes: usize,
    trials: u32,
    seed: u64,
    deltas: Vec<f64>,
}

fn mix(mut z: u64) -> u64 {
    z = z.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

fn error_at(sorted: &[f64], delta: f64) -> f64 {
    let allowed = (delta * sorted.len() as f64).floor() as usize;
    sorted[sorted.len() - 1 - allowed.min(sorted.len() - 1)]
}

/// One trial's (relative distinct-count error, absolute entropy error).
fn trial(job: &Job, trial: u32) -> (f64, f64) {
    let distribution_index = DISTRIBUTIONS
        .iter()
        .position(|d| *d == job.distribution)
        .unwrap();
    let key = mix(job.seed ^ mix(job.n ^ mix(u64::from(trial) ^ mix(distribution_index as u64))));
    let mut rng = Xoshiro256PlusPlus::seed_from_u64(key);
    let zipf = Zipf::new(job.n as f64, 1.1).unwrap();
    let mut counts = vec![1u64; job.n as usize];
    let mut rows: Vec<u64> = (0..job.n).collect();
    for _ in 0..(ROWS_PER_KEY - 1) * job.n {
        let k = match distribution_index {
            0 => rng.random_range(0..job.n),
            _ => zipf.sample(&mut rng) as u64 - 1,
        };
        counts[k as usize] += 1;
        rows.push(k);
    }
    let mut panes: Vec<Vec<u64>> = vec![Vec::new(); job.panes];
    for k in rows {
        panes[rng.random_range(0..job.panes)].push(k);
    }
    let s = job.shape;
    let mut merged: Option<UnivMon> = None;
    for pane in panes.iter().filter(|pane| !pane.is_empty()) {
        let mut state = UnivMon::new(s.heap_size, s.rows, s.cols, s.layers);
        for &k in pane {
            // The executor's sample identity: the value's f64 bits (key ids
            // are distinct non-zero samples).
            let value = (k + 1) as f64;
            state.update_weighted(&DataInput::U64(value.to_bits()), 1);
        }
        match merged.as_mut() {
            None => merged = Some(state),
            Some(acc) => acc.merge(&state),
        }
    }
    let state = merged.unwrap();
    let total = (ROWS_PER_KEY * job.n) as f64;
    let entropy = total.log2()
        - counts
            .iter()
            .map(|&c| c as f64 * (c as f64).log2())
            .sum::<f64>()
            / total;
    let cardinality_error = (state.estimate_cardinality() - job.n as f64).abs() / job.n as f64;
    let entropy_error = (state.estimate_entropy() - entropy).abs();
    (cardinality_error, entropy_error)
}

fn list<T: std::str::FromStr>(text: &str, flag: &str) -> Vec<T> {
    text.split(',')
        .filter(|s| !s.is_empty())
        .map(|s| {
            s.parse()
                .unwrap_or_else(|_| panic!("{flag}: cannot parse {s:?}"))
        })
        .collect()
}

fn main() {
    let mut shapes = Vec::new();
    let mut counts: Vec<u64> = vec![1, 10, 100, 1_000];
    let mut panes: Vec<usize> = vec![1];
    let mut deltas: Vec<f64> = vec![0.05];
    let (mut trials, mut seed, mut threads) = (200u32, 1u64, 0usize);
    let args: Vec<String> = std::env::args().skip(1).collect();
    for pair in args.chunks(2) {
        let [flag, value] = pair else {
            panic!("{} needs a value", pair[0])
        };
        match flag.as_str() {
            "--shapes" => {
                shapes = value
                    .split(',')
                    .map(|shape| {
                        let v: Vec<usize> = list(&shape.replace(':', ","), flag);
                        let [heap_size, rows, cols, layers] = v[..] else {
                            panic!("--shapes: heap:rows:cols:layers, not {shape}")
                        };
                        UnivMon::check_shape(heap_size, rows, cols, layers)
                            .unwrap_or_else(|e| panic!("{shape}: {e:?}"));
                        Shape {
                            heap_size,
                            rows,
                            cols,
                            layers,
                        }
                    })
                    .collect()
            }
            "--counts" => counts = list(value, flag),
            "--panes" => panes = list(value, flag),
            "--deltas" => deltas = list(value, flag),
            "--trials" => trials = value.parse().expect("--trials"),
            "--seed" => seed = value.parse().expect("--seed"),
            "--threads" => threads = value.parse().expect("--threads"),
            other => panic!("unknown flag {other}"),
        }
    }
    assert!(!shapes.is_empty(), "--shapes is required");
    rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .build_global()
        .unwrap();
    let mut jobs = Vec::new();
    for &shape in &shapes {
        for distribution in DISTRIBUTIONS {
            for &n in &counts {
                for &m in &panes {
                    let deltas = deltas.clone();
                    jobs.push(Job {
                        shape,
                        distribution,
                        n,
                        panes: m,
                        trials,
                        seed,
                        deltas,
                    });
                }
            }
        }
    }
    let stdout = std::sync::Mutex::new(std::io::stdout());
    jobs.par_iter().for_each(|job| {
        let (mut cardinality, mut entropy): (Vec<f64>, Vec<f64>) =
            (0..job.trials).map(|t| trial(job, t)).unzip();
        cardinality.sort_by(f64::total_cmp);
        entropy.sort_by(f64::total_cmp);
        let s = job.shape;
        let mut out = stdout.lock().unwrap();
        for (statistic, metric, errors) in [
            ("Cardinality", "relative", &cardinality),
            ("FrequencyEntropy", "absolute", &entropy),
        ] {
            let line = serde_json::json!({
                "shape": {"heap_size": s.heap_size, "sketch_rows": s.rows,
                          "sketch_cols": s.cols, "layers": s.layers},
                "statistic": statistic,
                "accuracy_metric": metric,
                "distribution": job.distribution,
                "n": job.n,
                "panes": job.panes,
                "trials": job.trials,
                "seed": job.seed,
                "deltas": job.deltas,
                "errors_at": job.deltas.iter().map(|&d| error_at(errors, d)).collect::<Vec<_>>(),
                "max_error": errors.last().unwrap(),
                "mean_error": errors.iter().sum::<f64>() / errors.len() as f64,
            });
            use std::io::Write;
            writeln!(out, "{line}").unwrap();
        }
        use std::io::Write;
        out.flush().unwrap();
    });
}
