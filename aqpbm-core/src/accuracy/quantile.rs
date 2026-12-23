//! Quantile-algorithm ground truth comparators, one metric per algorithm, because
//! each sketch's correctness bound is defined differently in its paper.
//! [`RankErrorGT`] (KLL) reports rank error in units of `n`, range-based over
//! tie intervals. [`RelativeValueErrorGT`] (DDSketch) reports relative value
//! error against the exact order statistic each DDSketch implementation asks.

use std::collections::BTreeMap;

use aqpbm_datagen::{DataGenError, GeneratedTable};

use super::{f64_values, GroundTruth};
use crate::settings::settings;

fn probe_fractions(asked: &[f64]) -> Vec<f64> {
    if asked.is_empty() {
        settings().quantile_grid()
    } else {
        asked.to_vec()
    }
}

// ---------- KLL: rank error ----------

/// Rank-error comparator for KLL-style sketches.
#[derive(Debug, Default, Clone)]
pub struct RankErrorGT {
    pub column: usize,
    pub fractions: Vec<f64>,
}

impl GroundTruth for RankErrorGT {
    /// Every value the stream carried, sorted. Rank is over occurrences, so
    /// nothing is deduplicated.
    type Truth = Vec<f64>;
    /// One fraction of the grid.
    type Probe = f64;
    type Answer = f64;

    fn truth(&self, table: &GeneratedTable) -> Result<Vec<f64>, DataGenError> {
        let mut sorted = f64_values(table.column(self.column)?)?;
        sorted.sort_by(f64::total_cmp);
        Ok(sorted)
    }

    fn probes(&self, truth: &Vec<f64>) -> Vec<f64> {
        if truth.is_empty() {
            return Vec::new();
        }
        probe_fractions(&self.fractions)
    }

    fn score(&self, truth: &Vec<f64>, probes: &[f64], answers: &[f64]) -> BTreeMap<String, f64> {
        if truth.is_empty() || probes.is_empty() {
            return metrics_from([("items", 0.0), ("mean_rank_err", 0.0)]);
        }
        let nf = truth.len() as f64;
        let mut max_rank_err = 0.0_f64;
        let mut sum_rank_err = 0.0_f64;
        let mut per_probe = Vec::new();
        for (q, est) in probes.iter().zip(answers) {
            let err = rank_err(truth, *est, *q);
            sum_rank_err += err;
            if err > max_rank_err {
                max_rank_err = err;
            }
            if !self.fractions.is_empty() {
                per_probe.push((format!("rank_err_q{q}"), err));
            }
        }
        let mut metrics = metrics_from([
            ("items", nf),
            ("grid_points", probes.len() as f64),
            ("mean_rank_err", sum_rank_err / probes.len() as f64),
            ("max_rank_err", max_rank_err),
        ]);
        metrics.extend(per_probe);
        metrics
    }
}

// ---------- DDSketch: relative value error ----------

/// Relative-value-error comparator for DDSketch-style sketches.
///
/// Each probe's denominator is the exact quantile value at the zero-based rank
/// `ceil(q * n) - 1`; `q = 0` names the first item. Both DDSketch backends use
/// that convention. Exact zeroes have undefined relative error and are
/// excluded. A probe the sketch could not answer (`NaN`) is excluded too and
/// counted in `unanswered_points`. DDSketch's bound holds per quantile, so the
/// worst probe is reported as `max_relative_value_error` beside the mean.
#[derive(Debug, Default, Clone, Copy)]
pub struct RelativeValueErrorGT {
    pub column: usize,
}

impl GroundTruth for RelativeValueErrorGT {
    type Truth = Vec<f64>;
    type Probe = f64;
    type Answer = f64;

    fn truth(&self, table: &GeneratedTable) -> Result<Vec<f64>, DataGenError> {
        let mut sorted = f64_values(table.column(self.column)?)?;
        sorted.sort_by(f64::total_cmp);
        Ok(sorted)
    }

    fn probes(&self, truth: &Vec<f64>) -> Vec<f64> {
        if truth.is_empty() {
            return Vec::new();
        }
        settings().quantile_grid()
    }

    fn score(&self, truth: &Vec<f64>, probes: &[f64], answers: &[f64]) -> BTreeMap<String, f64> {
        if truth.is_empty() || probes.is_empty() {
            return metrics_from([
                ("items", 0.0),
                ("grid_points", 0.0),
                ("scored_points", 0.0),
                ("unanswered_points", 0.0),
            ]);
        }
        let mut sum = 0.0;
        let mut max = 0.0_f64;
        let mut scored = 0usize;
        let mut unanswered = 0usize;
        for (q, estimate) in probes.iter().zip(answers) {
            let exact = quantile_value(truth, *q);
            if exact == 0.0 {
                continue;
            }
            if estimate.is_nan() {
                unanswered += 1;
                continue;
            }
            let err = (estimate - exact).abs() / exact.abs();
            sum += err;
            max = max.max(err);
            scored += 1;
        }
        let mut metrics = metrics_from([
            ("items", truth.len() as f64),
            ("grid_points", probes.len() as f64),
            ("scored_points", scored as f64),
            ("unanswered_points", unanswered as f64),
        ]);
        if scored > 0 {
            metrics.insert("mean_relative_value_error".into(), sum / scored as f64);
            metrics.insert("max_relative_value_error".into(), max);
        }
        metrics
    }
}

#[derive(Debug, Default, Clone, Copy)]
pub struct ReferenceRankErrorGT {
    pub column: usize,
}

impl GroundTruth for ReferenceRankErrorGT {
    type Truth = Vec<f64>;
    type Probe = ();
    type Answer = (f64, f64);

    fn truth(&self, table: &GeneratedTable) -> Result<Vec<f64>, DataGenError> {
        let mut sorted = f64_values(table.column(self.column)?)?;
        sorted.sort_by(f64::total_cmp);
        Ok(sorted)
    }

    fn probes(&self, truth: &Vec<f64>) -> Vec<()> {
        if truth.is_empty() {
            Vec::new()
        } else {
            vec![()]
        }
    }

    fn score(
        &self,
        truth: &Vec<f64>,
        _probes: &[()],
        answers: &[(f64, f64)],
    ) -> BTreeMap<String, f64> {
        let Some(&(reference, estimate)) = answers.first() else {
            return BTreeMap::new();
        };
        metrics_from([
            ("items", truth.len() as f64),
            ("reference", reference),
            ("estimate", estimate),
            ("rank_error", rank_distance(truth, reference, estimate)),
        ])
    }
}

// ---------- helpers ----------

/// Rank error of one answer, in units of `n`. The returned value occupies the
/// rank interval `[lower, upper]` — every rank a tie run spans — so a row
/// inside it is not an error, and outside it the distance to the near edge.
pub(crate) fn rank_err(sorted: &[f64], est: f64, q: f64) -> f64 {
    let nf = sorted.len() as f64;
    if nf == 0.0 {
        return 0.0;
    }
    let target = q * nf;
    let lower = lower_bound(sorted, est) as f64;
    let upper = upper_bound(sorted, est) as f64;
    let raw = if target < lower {
        lower - target
    } else if target > upper {
        target - upper
    } else {
        0.0
    };
    raw / nf
}

pub fn rank_distance(sorted: &[f64], reference: f64, estimate: f64) -> f64 {
    let nf = sorted.len() as f64;
    if nf == 0.0 {
        return 0.0;
    }
    let below = |x: f64| lower_bound(sorted, x) as f64 / nf;
    let at_most = |x: f64| upper_bound(sorted, x) as f64 / nf;
    0.0f64
        .max(below(estimate) - at_most(reference))
        .max(below(reference) - at_most(estimate))
}

fn quantile_value(sorted: &[f64], q: f64) -> f64 {
    let rank = if q == 0.0 {
        1
    } else {
        (q * sorted.len() as f64).ceil() as usize
    };
    sorted[rank - 1]
}

/// Count of elements strictly less than `x` in a sorted slice.
pub(crate) fn lower_bound(sorted: &[f64], x: f64) -> usize {
    let mut lo = 0usize;
    let mut hi = sorted.len();
    while lo < hi {
        let mid = (lo + hi) / 2;
        if sorted[mid] < x {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    lo
}

/// Count of elements `<= x` in a sorted slice.
pub(crate) fn upper_bound(sorted: &[f64], x: f64) -> usize {
    let mut lo = 0usize;
    let mut hi = sorted.len();
    while lo < hi {
        let mid = (lo + hi) / 2;
        if sorted[mid] <= x {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    lo
}

/// Build the flat metric map a comparator's `score` returns.
fn metrics_from<const N: usize>(pairs: [(&str, f64); N]) -> BTreeMap<String, f64> {
    pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlapping_rank_intervals_are_no_distance_apart() {
        let sorted = [1.0, 2.0, 2.0, 3.0];
        assert_eq!(rank_distance(&sorted, 2.0, 2.0), 0.0);
        assert_eq!(rank_distance(&sorted, 1.5, 2.0), 0.0);
    }

    #[test]
    fn disjoint_rank_intervals_are_the_gap_between_them_apart() {
        let sorted = [1.0, 2.0, 3.0, 4.0];
        assert_eq!(rank_distance(&sorted, 1.0, 4.0), 0.5);
        assert_eq!(rank_distance(&sorted, 4.0, 1.0), 0.5);
    }

    #[test]
    fn the_reference_rank_error_reads_one_answer_pair() {
        let table = crate::accuracy::table_of(
            &["value"],
            vec![aqpbm_datagen::ColumnData::Float64(vec![4.0, 1.0, 3.0, 2.0])],
        );
        let gt = ReferenceRankErrorGT { column: 0 };
        let truth = gt.truth(&table).unwrap();
        let probes = gt.probes(&truth);
        let scores = gt.score(&truth, &probes, &[(1.0, 3.0)]);
        assert_eq!(scores["rank_error"], 0.25);
        assert_eq!(scores["items"], 4.0);
    }

    #[test]
    fn asked_fractions_are_scored_one_by_one() {
        let gt = RankErrorGT {
            column: 0,
            fractions: vec![0.5, 0.9],
        };
        let truth: Vec<f64> = (1..=10).map(f64::from).collect();
        let probes = gt.probes(&truth);
        assert_eq!(probes, vec![0.5, 0.9]);
        let scores = gt.score(&truth, &probes, &[5.0, 7.0]);
        assert_eq!(scores["grid_points"], 2.0);
        assert_eq!(scores["rank_err_q0.5"], 0.0);
        assert!((scores["rank_err_q0.9"] - 0.2).abs() < 1e-12);
        assert!((scores["max_rank_err"] - 0.2).abs() < 1e-12);
    }

    #[test]
    fn no_fractions_asks_the_grid_and_names_no_probe() {
        let gt = RankErrorGT::default();
        let truth = vec![1.0, 2.0];
        assert_eq!(gt.probes(&truth).len(), settings().quantile_grid_points);
        let scores = gt.score(&truth, &[0.5], &[1.0]);
        assert!(!scores.keys().any(|k| k.starts_with("rank_err_q")));
    }

    #[test]
    fn relative_value_error_averages_nonzero_exact_quantiles_only() {
        let gt = RelativeValueErrorGT { column: 0 };
        let truth = vec![0.0, 10.0, 20.0];
        let scores = gt.score(&truth, &[0.0, 0.5, 1.0], &[100.0, 11.0, 16.0]);

        assert_eq!(scores["items"], 3.0);
        assert_eq!(scores["grid_points"], 3.0);
        assert_eq!(scores["scored_points"], 2.0);
        assert!((scores["mean_relative_value_error"] - 0.15).abs() < f64::EPSILON);
        assert!((scores["max_relative_value_error"] - 0.2).abs() < f64::EPSILON);
        assert!(!scores.contains_key("mean_rank_err"));
    }

    /// One probe far off among accurate ones: the mean passes 1%, the max
    /// shows the per-quantile guarantee is broken.
    #[test]
    fn relative_value_error_reports_the_worst_quantile() {
        let gt = RelativeValueErrorGT { column: 0 };
        let truth: Vec<f64> = (1..=100).map(f64::from).collect();
        let probes: Vec<f64> = (1..=20).map(|i| i as f64 / 20.0).collect();
        let answers: Vec<f64> = probes
            .iter()
            .enumerate()
            .map(|(i, &q)| {
                let exact = quantile_value(&truth, q);
                exact * if i == 0 { 1.05 } else { 1.0 }
            })
            .collect();
        let scores = gt.score(&truth, &probes, &answers);
        assert!(scores["mean_relative_value_error"] < 0.01);
        assert!((scores["max_relative_value_error"] - 0.05).abs() < 1e-12);
    }

    /// A probe the sketch could not answer is counted, not averaged in.
    #[test]
    fn relative_value_error_skips_unanswered_probes() {
        let gt = RelativeValueErrorGT { column: 0 };
        let scores = gt.score(&vec![10.0, 20.0], &[0.0, 1.0], &[f64::NAN, 22.0]);
        assert_eq!(scores["scored_points"], 1.0);
        assert_eq!(scores["unanswered_points"], 1.0);
        assert!((scores["mean_relative_value_error"] - 0.1).abs() < 1e-12);
        assert!((scores["max_relative_value_error"] - 0.1).abs() < 1e-12);
    }

    #[test]
    fn relative_value_error_omits_the_mean_when_every_exact_quantile_is_zero() {
        let gt = RelativeValueErrorGT { column: 0 };
        let scores = gt.score(&vec![0.0; 3], &[0.0, 0.5, 1.0], &[0.0, 1.0, -1.0]);

        assert_eq!(scores["grid_points"], 3.0);
        assert_eq!(scores["scored_points"], 0.0);
        assert!(!scores.contains_key("mean_relative_value_error"));
    }

    #[test]
    fn relative_value_error_uses_ddsketchs_quantile_rank() {
        let gt = RelativeValueErrorGT { column: 0 };
        let scores = gt.score(&vec![10.0, 20.0, 40.0, 80.0], &[0.3], &[24.0]);

        // ceil(0.3 * 4) - 1 is 1, so the exact value is 20, not 10.
        assert!((scores["mean_relative_value_error"] - 0.2).abs() < f64::EPSILON);
    }

    #[test]
    fn relative_value_error_uses_the_first_item_at_zero_quantile() {
        let gt = RelativeValueErrorGT { column: 0 };
        let scores = gt.score(&vec![10.0, 20.0, 40.0], &[0.0], &[11.0]);

        assert!((scores["mean_relative_value_error"] - 0.1).abs() < f64::EPSILON);
    }

    #[test]
    fn relative_value_error_uses_the_last_item_at_one_quantile() {
        let gt = RelativeValueErrorGT { column: 0 };
        let scores = gt.score(&vec![10.0, 20.0, 40.0], &[1.0], &[44.0]);

        assert!((scores["mean_relative_value_error"] - 0.1).abs() < f64::EPSILON);
    }
}
