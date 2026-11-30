//! Hydra wrappers — `asap_sketchlib::Hydra` (Manousis et al., VLDB 2022). Their
//! item is a **record**; insert fans out into every non-empty label subset, so
//! `d` labels cost `2^d - 1` cells and throughput is records per second.

use crate::params::*;

pub mod polars;
pub mod sketchlib;

pub(crate) use super::hydra_shared::{check_grid, label_columns, labels, new_hydra, query, update};

#[cfg(test)]
mod tests {
    use super::sketchlib::*;
    use super::*;
    use crate::params::ParamSet;

    use crate::params::SketchParams;

    fn built_hll() -> HydraHll {
        build_hydra_hll(&ParamSet::of(&HydraHllParams { rows: 3, cols: 64 }), 2)
            .expect("canonical dimensions build")
    }

    fn record(key: &str, value: i64) -> (String, i64) {
        (key.to_string(), value)
    }

    fn fed_hll(sketch: &mut HydraHll, r: &(String, i64)) {
        update(
            &mut sketch.inner,
            &r.0,
            &asap_sketchlib::DataInput::I64(r.1),
            "hydra-hyperloglog",
        );
    }

    #[test]
    fn canonical_params_build() {
        assert!(build_hydra_hll(&ParamSet::of(&HydraHllParams::canonical()), 2).is_ok());
    }

    /// The statistic is the *size* of the group, so repeats of one value must
    /// not raise it. This is the property that separates this row from the
    /// Count-Min one, which would answer 3 here.
    #[test]
    fn hll_counts_distinct_values_not_occurrences() {
        let mut h = built_hll();
        for _ in 0..3 {
            fed_hll(&mut h, &record("a;x", 10));
        }
        fed_hll(&mut h, &record("a;y", 20));
        // Two distinct values under label `a`, seen four times.
        let est = h.estimate_subpop_cardinality(&[Some("a")]);
        assert!(
            (est - 2.0).abs() < 0.5,
            "two distinct values under `a`, estimated {est}"
        );
    }

    #[test]
    fn hll_absent_group_estimates_zero() {
        let mut h = built_hll();
        fed_hll(&mut h, &record("a;x", 10));
        assert_eq!(h.estimate_subpop_cardinality(&[Some("zzz")]), 0.0);
    }

    /// A HyperLogLog is register-wise mergeable, so two shards fold without
    /// double counting the value they share.
    #[test]
    fn hll_merging_shards_does_not_double_count() {
        let (mut left, mut right) = (built_hll(), built_hll());
        fed_hll(&mut left, &record("a;x", 10));
        fed_hll(&mut left, &record("a;x", 20));
        fed_hll(&mut right, &record("a;x", 20));
        fed_hll(&mut right, &record("a;x", 30));
        left.inner
            .merge(&right.inner)
            .expect("both operands built from one ParamSet, so shapes match");
        let est = left.estimate_subpop_cardinality(&[Some("a")]);
        assert!(
            (est - 3.0).abs() < 0.5,
            "three distinct values across both shards, estimated {est}"
        );
    }

    #[test]
    fn zero_dimensions_are_refused_by_name() {
        let bad = ParamSet::of(&HydraHllParams { rows: 3, cols: 0 });
        let Err(err) = build_hydra_hll(&bad, 2) else {
            panic!("a zero dimension must be refused, not built");
        };
        let err = err.to_string();
        assert!(
            err.contains("hydra-hyperloglog"),
            "error should name the row: {err}"
        );
        assert!(err.contains("cols"), "error should name the field: {err}");
    }
}
