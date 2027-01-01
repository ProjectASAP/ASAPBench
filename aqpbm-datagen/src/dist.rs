//! The distribution axis: *how* a column's values are spread, plus the seed that
//! fixes it — so two columns are independent unless given the same one. Every
//! distribution draws an `f64`, so [`crate::column`]'s pipeline is written once.

use rand_distr::{Distribution as _, LogNormal, Normal, Pareto, Uniform, Zipf};
use rand_xoshiro::Xoshiro256PlusPlus;
use serde::{Deserialize, Serialize};

use crate::error::{bad, DataGenError};

/// Zipfian: rank `r` appears with probability `∝ r^-skewness`, over the ranks
/// `1..=population_size`.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ZipfParameter {
    pub skewness: f64,
    pub population_size: u64,
    pub seed: u64,
}

/// Flat over `[lower_bound, upper_bound)`.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UniformParameter {
    pub lower_bound: f64,
    pub upper_bound: f64,
    pub seed: u64,
}

/// Gaussian. Unbounded, which is why it has no domain (see [`DataDistribution::domain`]).
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NormalParameter {
    pub mean: f64,
    pub standard_deviation: f64,
    pub seed: u64,
}

/// Pareto: heavy-tailed, `P(X > x) = (scale / x)^alpha` for `x >= scale`.
/// Unbounded above, so like Normal it has no domain.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ParetoParameter {
    pub alpha: f64,
    pub scale: f64,
    pub seed: u64,
}

/// Log-normal: `median * e^(sigma * z)`, `z` standard normal. The usual shape
/// of latencies. Above 0 and unbounded, so like Normal it has no domain.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LogNormalParameter {
    /// Half of the values are below it.
    pub median: f64,
    /// The spread: 68% of the values are within a factor `e^sigma` of `median`.
    pub sigma: f64,
    pub seed: u64,
}

/// A column's distribution. Serialises internally tagged, so a spec file reads
/// `distribution: {kind: zipf, skewness: 1.1, population_size: 200, seed: 1}`.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DataDistribution {
    Zipf(ZipfParameter),
    Uniform(UniformParameter),
    Normal(NormalParameter),
    Pareto(ParetoParameter),
    LogNormal(LogNormalParameter),
}

/// The standard deviations from the mean that 1 in 1000 normal draws exceed.
const NORMAL_999_PERMILLE: f64 = 3.0902;

/// The half-open span a bounded distribution draws over: the lowest value it can
/// produce, and how many distinct integer positions the span holds. Both halves
/// are needed — the lower bound turns a draw into a 0-based rank for string
/// rendering, and the size is what a `cardinality` claim is checked against.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Domain {
    pub lower: f64,
    pub size: u64,
}

impl DataDistribution {
    /// A short tag for reports and error messages.
    pub fn tag(&self) -> &'static str {
        match self {
            DataDistribution::Zipf(_) => "zipf",
            DataDistribution::Uniform(_) => "uniform",
            DataDistribution::Normal(_) => "normal",
            DataDistribution::Pareto(_) => "pareto",
            DataDistribution::LogNormal(_) => "log_normal",
        }
    }

    /// The seed this column draws from.
    pub fn seed(&self) -> u64 {
        match self {
            DataDistribution::Zipf(p) => p.seed,
            DataDistribution::Uniform(p) => p.seed,
            DataDistribution::Normal(p) => p.seed,
            DataDistribution::Pareto(p) => p.seed,
            DataDistribution::LogNormal(p) => p.seed,
        }
    }

    pub fn set_seed(&mut self, seed: u64) {
        match self {
            DataDistribution::Zipf(p) => p.seed = seed,
            DataDistribution::Uniform(p) => p.seed = seed,
            DataDistribution::Normal(p) => p.seed = seed,
            DataDistribution::Pareto(p) => p.seed = seed,
            DataDistribution::LogNormal(p) => p.seed = seed,
        }
    }

    /// The bounded span, or `None` for Normal, Pareto and LogNormal — which are unbounded, so a
    /// `cardinality` over it would be a claim this crate cannot keep.
    pub fn domain(&self) -> Option<Domain> {
        match self {
            DataDistribution::Zipf(p) => Some(Domain {
                // Ranks run `1..=population_size`, so rank 1 is the 0th position.
                lower: 1.0,
                size: p.population_size,
            }),
            DataDistribution::Uniform(p) => Some(Domain {
                lower: p.lower_bound,
                size: (p.upper_bound - p.lower_bound) as u64,
            }),
            DataDistribution::Normal(_)
            | DataDistribution::Pareto(_)
            | DataDistribution::LogNormal(_) => None,
        }
    }

    /// The lowest and the highest draw. Where a distribution has no lowest or
    /// no highest draw, the value that 1 in 1000 draws goes past.
    pub fn usual_range(&self) -> (f64, f64) {
        match self {
            DataDistribution::Zipf(p) => (1.0, p.population_size as f64),
            DataDistribution::Uniform(p) => (p.lower_bound, p.upper_bound),
            DataDistribution::Normal(p) => {
                let spread = NORMAL_999_PERMILLE * p.standard_deviation;
                (p.mean - spread, p.mean + spread)
            }
            DataDistribution::Pareto(p) => (p.scale, p.scale * 1000f64.powf(1.0 / p.alpha)),
            DataDistribution::LogNormal(p) => {
                let factor = (NORMAL_999_PERMILLE * p.sigma).exp();
                (p.median / factor, p.median * factor)
            }
        }
    }

    /// Build the sampler, validating parameters eagerly so a bad description
    /// fails before any allocation.
    pub fn sampler(&self) -> Result<Sampler, DataGenError> {
        match self {
            DataDistribution::Zipf(p) => {
                if p.population_size == 0 {
                    return Err(bad("zipf: population_size must be > 0".into()));
                }
                Ok(Sampler::Zipf(
                    Zipf::new(p.population_size as f64, p.skewness)
                        .map_err(|e| bad(format!("zipf: {e}")))?,
                ))
            }
            DataDistribution::Uniform(p) => {
                // `is_finite` first, so a NaN bound is named rather than
                // slipping through a comparison that is false either way.
                if !p.lower_bound.is_finite()
                    || !p.upper_bound.is_finite()
                    || p.lower_bound >= p.upper_bound
                {
                    return Err(bad(format!(
                        "uniform: lower_bound {} must be finite and below upper_bound {}",
                        p.lower_bound, p.upper_bound
                    )));
                }
                Ok(Sampler::Uniform(
                    Uniform::new(p.lower_bound, p.upper_bound)
                        .map_err(|e| bad(format!("uniform: {e}")))?,
                ))
            }
            DataDistribution::Normal(p) => {
                if !p.standard_deviation.is_finite() || p.standard_deviation <= 0.0 {
                    return Err(bad(format!(
                        "normal: standard_deviation must be finite and > 0, got {}",
                        p.standard_deviation
                    )));
                }
                Ok(Sampler::Normal(
                    Normal::new(p.mean, p.standard_deviation)
                        .map_err(|e| bad(format!("normal: {e}")))?,
                ))
            }
            DataDistribution::Pareto(p) => {
                if !p.alpha.is_finite() || p.alpha <= 0.0 || !p.scale.is_finite() || p.scale <= 0.0
                {
                    return Err(bad(format!(
                        "pareto: alpha and scale must be finite and > 0, got alpha {} scale {}",
                        p.alpha, p.scale
                    )));
                }
                Ok(Sampler::Pareto(
                    Pareto::new(p.scale, p.alpha).map_err(|e| bad(format!("pareto: {e}")))?,
                ))
            }
            DataDistribution::LogNormal(p) => {
                if !p.median.is_finite()
                    || p.median <= 0.0
                    || !p.sigma.is_finite()
                    || p.sigma <= 0.0
                {
                    return Err(bad(format!(
                        "log_normal: median and sigma must be finite and > 0, got median {} sigma {}",
                        p.median, p.sigma
                    )));
                }
                Ok(Sampler::LogNormal(
                    LogNormal::new(p.median.ln(), p.sigma)
                        .map_err(|e| bad(format!("log_normal: {e}")))?,
                ))
            }
        }
    }
}

/// A prepared sampler. Built once via [`DataDistribution::sampler`], then drawn
/// from per value.
pub enum Sampler {
    Zipf(Zipf<f64>),
    Uniform(Uniform<f64>),
    Normal(Normal<f64>),
    Pareto(Pareto<f64>),
    LogNormal(LogNormal<f64>),
}

impl Sampler {
    #[inline]
    pub fn sample(&self, rng: &mut Xoshiro256PlusPlus) -> f64 {
        match self {
            Sampler::Zipf(d) => d.sample(rng),
            Sampler::Uniform(d) => d.sample(rng),
            Sampler::Normal(d) => d.sample(rng),
            Sampler::Pareto(d) => d.sample(rng),
            Sampler::LogNormal(d) => d.sample(rng),
        }
    }
}

#[cfg(test)]
mod tests {
    use rand::SeedableRng;

    use super::*;

    /// At most about 1 in 1000 draws is below the usual range, and as many
    /// above it; about half of the log-normal draws are below the median.
    #[test]
    fn few_draws_leave_the_usual_range() {
        let median = 50.0;
        for distribution in [
            r#"{"kind": "zipf", "skewness": 1.1, "population_size": 1000, "seed": 0}"#,
            r#"{"kind": "uniform", "lower_bound": -2.0, "upper_bound": 3.0, "seed": 0}"#,
            r#"{"kind": "normal", "mean": 5.0, "standard_deviation": 2.0, "seed": 0}"#,
            r#"{"kind": "pareto", "alpha": 2.0, "scale": 3.0, "seed": 0}"#,
            r#"{"kind": "log_normal", "median": 50.0, "sigma": 0.5, "seed": 0}"#,
        ] {
            let distribution: DataDistribution = serde_json::from_str(distribution).unwrap();
            let sampler = distribution.sampler().unwrap();
            let mut rng = Xoshiro256PlusPlus::seed_from_u64(1);
            let draws: Vec<f64> = (0..100_000).map(|_| sampler.sample(&mut rng)).collect();
            let (lowest, highest) = distribution.usual_range();
            let count = |test: &dyn Fn(f64) -> bool| draws.iter().filter(|d| test(**d)).count();
            let tag = distribution.tag();
            assert!(count(&|draw| draw < lowest) < 150, "{tag}");
            assert!(count(&|draw| draw > highest) < 150, "{tag}");
            if tag == "log_normal" {
                assert!((49_000..51_000).contains(&count(&|draw| draw < median)));
            }
        }
    }
}
