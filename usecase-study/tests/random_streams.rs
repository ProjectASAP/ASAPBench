use std::path::Path;

use aqpbm_core::harness::data::metric_series as generate;
use aqpbm_core::harness::engine::WorkloadSpec;
use aqpbm_datagen::{series_stream_seed, DataDistribution, UniformParameter};
use rand::{Rng, SeedableRng};
use rand_xoshiro::Xoshiro256PlusPlus;

fn spec(baseline_seed: u64, mix_seed: u64) -> WorkloadSpec {
    let spec: WorkloadSpec = serde_json::from_value(serde_json::json!({
        "name": "t", "start_ms": 0, "duration_ms": 100000, "seed": 5,
        "metrics": [{"name": "m", "sample_interval_ms": 10, "series": [{
            "labels": {"k": "a"},
            "baseline": {"kind": "uniform", "lower_bound": 0.0, "upper_bound": 1.0, "seed": baseline_seed},
            "phases": [{"start_offset_ms": 0, "end_offset_ms": 100001, "ramp_ms": 0,
                "change": {"mix": {"share": 0.5, "distribution":
                    {"kind": "uniform", "lower_bound": 10.0, "upper_bound": 11.0, "seed": mix_seed}}}}]}]}],
        "queries": [{"id": "q", "texts": [{"language": "PromQl", "text": "m"}], "window_ms": 1000, "evaluation_interval_ms": 1000, "unit": "x"}]
    }))
    .unwrap();
    spec.check().unwrap();
    spec
}

fn values(spec: &WorkloadSpec) -> Vec<f64> {
    let series = generate(spec, Path::new(".")).unwrap();
    assert_eq!(series.len(), 1);
    series[0].points.iter().map(|&(_, v)| v).collect()
}

fn uniform_draws(lower_bound: f64, upper_bound: f64, seed: u64, count: usize) -> Vec<f64> {
    let sampler = DataDistribution::Uniform(UniformParameter {
        lower_bound,
        upper_bound,
        seed,
    })
    .sampler()
    .unwrap();
    let mut rng = Xoshiro256PlusPlus::seed_from_u64(series_stream_seed(seed, 0));
    (0..count).map(|_| sampler.sample(&mut rng)).collect()
}

#[test]
fn phase_choices_do_not_replay_a_baseline_stream_seeded_like_the_spec() {
    let drawn = values(&spec(5, 99));
    let mut stream = Xoshiro256PlusPlus::seed_from_u64(series_stream_seed(5, 0));
    let choices_from_the_baseline_stream: Vec<bool> = drawn
        .iter()
        .map(|_| stream.random::<f64>() >= 0.5)
        .collect();
    let baseline_picks: Vec<bool> = drawn.iter().map(|&v| v < 10.0).collect();
    assert_ne!(baseline_picks, choices_from_the_baseline_stream);
    let baseline: Vec<f64> = drawn.iter().copied().filter(|&v| v < 10.0).collect();
    assert_eq!(baseline, uniform_draws(0.0, 1.0, 5, baseline.len()));
    let at_least_half = baseline.iter().filter(|&&v| v >= 0.5).count() as f64;
    assert!((0.45..0.55).contains(&(at_least_half / baseline.len() as f64)));
}

#[test]
fn a_mix_distribution_with_the_baselines_seed_draws_its_own_values() {
    let drawn = values(&spec(13, 13));
    let baseline: Vec<f64> = drawn.iter().copied().filter(|&v| v < 10.0).collect();
    let mixed: Vec<f64> = drawn.iter().copied().filter(|&v| v >= 10.0).collect();
    assert_eq!(baseline, uniform_draws(0.0, 1.0, 13, baseline.len()));
    let replayed = uniform_draws(10.0, 11.0, 13, mixed.len());
    assert!(mixed.iter().zip(&replayed).all(|(a, b)| a != b));
}

fn two_mixes_with_one_seed() -> WorkloadSpec {
    let mix = |lower_bound: f64| {
        serde_json::json!({"start_offset_ms": 0, "end_offset_ms": 100001, "ramp_ms": 0,
            "change": {"mix": {"share": 0.3, "distribution":
                {"kind": "uniform", "lower_bound": lower_bound, "upper_bound": lower_bound + 1.0, "seed": 7}}}})
    };
    let spec: WorkloadSpec = serde_json::from_value(serde_json::json!({
        "name": "t", "start_ms": 0, "duration_ms": 100000, "seed": 5,
        "metrics": [{"name": "m", "sample_interval_ms": 10, "series": [{
            "count": 3,
            "labels": {"k": "s{i}"},
            "baseline": {"kind": "uniform", "lower_bound": 0.0, "upper_bound": 1.0, "seed": 1},
            "phases": [mix(10.0), mix(20.0)]}]}],
        "queries": [{"id": "q", "texts": [{"language": "PromQl", "text": "m"}], "window_ms": 1000, "evaluation_interval_ms": 1000, "unit": "x"}]
    }))
    .unwrap();
    spec.check().unwrap();
    spec
}

#[test]
fn two_mix_distributions_with_one_seed_do_not_replay_each_other_across_series() {
    let series = generate(&two_mixes_with_one_seed(), Path::new(".")).unwrap();
    assert_eq!(series.len(), 3);
    let offsets_from = |index: usize, lower_bound: f64| -> Vec<f64> {
        series[index]
            .points
            .iter()
            .map(|&(_, v)| v - lower_bound)
            .filter(|u| (0.0..1.0).contains(u))
            .collect()
    };
    let second_from_the_second_mix = offsets_from(1, 20.0);
    let third_from_the_first_mix = offsets_from(2, 10.0);
    assert!(second_from_the_second_mix.len() > 1000 && third_from_the_first_mix.len() > 1000);
    let replayed = second_from_the_second_mix
        .iter()
        .zip(&third_from_the_first_mix)
        .filter(|(a, b)| (*a - *b).abs() < 1e-9)
        .count();
    assert_eq!(replayed, 0);
}
