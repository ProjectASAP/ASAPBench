//! Per-value tail error of the executor's HLL state: `HyperLogLogSparse`
//! (an exact hash set up to m/8 hashes, then the classic registers and
//! estimate), or with `--features dense` the classic registers alone.
//!
//! For every point (precision `lg_k`, distinct count `n`, panes `m`) it runs
//! `trials` independent trials. A trial makes `n` distinct items, puts each
//! in a uniformly random pane and, with probability 1/2, again in a second
//! random pane (the same item seen in several windows), builds one state per
//! non-empty pane, merges them in pane order into one state (as a window
//! chain merges its panes) and reads the distinct count the way the executor
//! does. Its error is `|estimate - n| / n`. A trial's items are the same at
//! every pane count and precision (common random numbers).
//!
//! One JSON line per point: the error not exceeded except in at most
//! `floor(delta * trials)` trials, for each requested `delta`, plus the
//! largest and mean error.
//!
//! Usage: hll-tail-study --lg-ks 12,13 --counts 1,10,100 --panes 1,6
//!        --trials 1000 --deltas 0.01,0.05 [--seed 1] [--threads 32]

use asap_sketchlib::DataInput;
use rand::{Rng, SeedableRng};
use rand_xoshiro::Xoshiro256PlusPlus;
use rayon::prelude::*;

/// The state a window keeps, as the executor builds, merges and reads it.
trait HllState: Sized {
    const STATE: &'static str;
    fn new() -> Self;
    fn update(&mut self, item: &DataInput);
    fn merge(&mut self, other: &Self);
    fn estimate(&self) -> f64;
}

macro_rules! states {
    ($($storage:ident = $precision:literal),* $(,)?) => {
        $(asap_sketchlib::impl_hll_registers!($storage, $precision, 1_usize << $precision);)*

        #[cfg(feature = "dense")]
        mod state {
            use super::*;
            use asap_sketchlib::sketches::hll::HyperLogLogImpl;
            use asap_sketchlib::Classic;
            $(impl HllState for HyperLogLogImpl<Classic, $storage> {
                const STATE: &'static str = "dense";
                fn new() -> Self { HyperLogLogImpl::<Classic, $storage>::new() }
                fn update(&mut self, item: &DataInput) { HyperLogLogImpl::<Classic, $storage>::update(self, item) }
                fn merge(&mut self, other: &Self) { HyperLogLogImpl::<Classic, $storage>::merge(self, other) }
                // The executor's readout: the library's integer estimate.
                fn estimate(&self) -> f64 { HyperLogLogImpl::<Classic, $storage>::estimate(self) as f64 }
            })*
            pub fn point(lg_k: u32, job: &super::Job) -> Option<super::PointResult> {
                match lg_k {
                    $($precision => Some(super::run_point::<HyperLogLogImpl<Classic, $storage>>(job)),)*
                    _ => None,
                }
            }
        }

        #[cfg(not(feature = "dense"))]
        mod state {
            use super::*;
            use asap_sketchlib::sketches::hll::HyperLogLogSparse;
            $(impl HllState for HyperLogLogSparse<$storage> {
                const STATE: &'static str = "sparse";
                fn new() -> Self { HyperLogLogSparse::<$storage>::new() }
                fn update(&mut self, item: &DataInput) { HyperLogLogSparse::<$storage>::update(self, item) }
                fn merge(&mut self, other: &Self) { HyperLogLogSparse::<$storage>::merge(self, other) }
                // The executor's readout (`HllRegisters::estimate`): the
                // library's estimate rounded down to an integer.
                fn estimate(&self) -> f64 { (HyperLogLogSparse::<$storage>::estimate(self) as usize) as f64 }
            })*
            pub fn point(lg_k: u32, job: &super::Job) -> Option<super::PointResult> {
                match lg_k {
                    $($precision => Some(super::run_point::<HyperLogLogSparse<$storage>>(job)),)*
                    _ => None,
                }
            }
        }
    };
}

states!(
    RegistersP4 = 4,
    RegistersP6 = 6,
    RegistersP8 = 8,
    RegistersP10 = 10,
    RegistersP12 = 12,
    RegistersP13 = 13,
    RegistersP14 = 14,
    RegistersP15 = 15,
    RegistersP16 = 16,
    RegistersP17 = 17,
    RegistersP18 = 18,
);

pub struct Job {
    lg_k: u32,
    n: u64,
    panes: usize,
    trials: u32,
    seed: u64,
    deltas: Vec<f64>,
}

pub struct PointResult {
    state: &'static str,
    errors_at: Vec<f64>,
    max_error: f64,
    mean_error: f64,
}

/// SplitMix64's finalizer: a bijection on u64, so distinct inputs give
/// distinct items.
fn mix(mut z: u64) -> u64 {
    z = z.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// The error not exceeded in more than `floor(delta * errors.len())` of the
/// sorted `errors`.
fn error_at(sorted: &[f64], delta: f64) -> f64 {
    let allowed = (delta * sorted.len() as f64).floor() as usize;
    sorted[sorted.len() - 1 - allowed.min(sorted.len() - 1)]
}

/// One trial's relative error.
fn trial<S: HllState>(job: &Job, trial: u32) -> f64 {
    // The items depend on (seed, n, trial) only, so the same stream is
    // measured whole and split into panes: for a state whose merge equals
    // the build of the union, every pane count reads the same estimate.
    let key = mix(job.seed ^ mix(job.n ^ mix(u64::from(trial))));
    let mut rng = Xoshiro256PlusPlus::seed_from_u64(mix(key ^ job.panes as u64));
    let mut panes: Vec<Vec<i64>> = vec![Vec::new(); job.panes];
    for i in 0..job.n {
        let item = mix(key.wrapping_add(i)) as i64;
        panes[rng.random_range(0..job.panes)].push(item);
        if rng.random_bool(0.5) {
            panes[rng.random_range(0..job.panes)].push(item);
        }
    }
    let mut merged: Option<S> = None;
    for pane in panes.iter().filter(|pane| !pane.is_empty()) {
        let mut state = S::new();
        for &item in pane {
            state.update(&DataInput::I64(item));
        }
        match merged.as_mut() {
            None => merged = Some(state),
            Some(acc) => acc.merge(&state),
        }
    }
    let estimate = merged.map_or(0.0, |state| state.estimate());
    (estimate - job.n as f64).abs() / job.n as f64
}

fn run_point<S: HllState>(job: &Job) -> PointResult {
    let mut errors: Vec<f64> = (0..job.trials).map(|t| trial::<S>(job, t)).collect();
    errors.sort_by(f64::total_cmp);
    PointResult {
        state: S::STATE,
        errors_at: job.deltas.iter().map(|&d| error_at(&errors, d)).collect(),
        max_error: *errors.last().unwrap(),
        mean_error: errors.iter().sum::<f64>() / errors.len() as f64,
    }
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
    let mut lg_ks: Vec<u32> = (12..=18).collect();
    let mut counts: Vec<u64> = vec![1, 10, 100, 1_000, 10_000, 100_000];
    let mut panes: Vec<usize> = vec![1];
    let mut deltas: Vec<f64> = vec![0.05];
    let (mut trials, mut seed, mut threads) = (1000u32, 1u64, 0usize);
    let args: Vec<String> = std::env::args().skip(1).collect();
    for pair in args.chunks(2) {
        let [flag, value] = pair else {
            panic!("{} needs a value", pair[0])
        };
        match flag.as_str() {
            "--lg-ks" => lg_ks = list(value, flag),
            "--counts" => counts = list(value, flag),
            "--panes" => panes = list(value, flag),
            "--deltas" => deltas = list(value, flag),
            "--trials" => trials = value.parse().expect("--trials"),
            "--seed" => seed = value.parse().expect("--seed"),
            "--threads" => threads = value.parse().expect("--threads"),
            other => panic!("unknown flag {other}"),
        }
    }
    assert!(trials > 0 && counts.iter().all(|&n| n > 0) && panes.iter().all(|&m| m > 0));
    rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .build_global()
        .unwrap();
    // Largest points first, so the long ones do not finish last.
    let mut jobs = Vec::new();
    for &lg_k in &lg_ks {
        for &n in &counts {
            for &m in &panes {
                let deltas = deltas.clone();
                jobs.push(Job {
                    lg_k,
                    n,
                    panes: m,
                    trials,
                    seed,
                    deltas,
                });
            }
        }
    }
    jobs.sort_by_key(|job| {
        std::cmp::Reverse(job.n * (1u64 << job.lg_k.min(18)) / 1024 + job.panes as u64)
    });
    let stdout = std::sync::Mutex::new(std::io::stdout());
    jobs.par_iter().for_each(|job| {
        let result = state::point(job.lg_k, job)
            .unwrap_or_else(|| panic!("lg_k {} is not built (4..=18 even, 12..=18)", job.lg_k));
        let line = serde_json::json!({
            "lg_k": job.lg_k,
            "n": job.n,
            "panes": job.panes,
            "trials": job.trials,
            "seed": job.seed,
            "state": result.state,
            "deltas": job.deltas,
            "errors_at": result.errors_at,
            "max_error": result.max_error,
            "mean_error": result.mean_error,
        });
        use std::io::Write;
        let mut out = stdout.lock().unwrap();
        writeln!(out, "{line}").unwrap();
        out.flush().unwrap();
    });
}
