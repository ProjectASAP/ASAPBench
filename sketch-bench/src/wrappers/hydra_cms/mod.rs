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

    fn built() -> HydraCms {
        build_hydra_cms(
            &ParamSet::of(&HydraCmsParams {
                rows: 3,
                cols: 64,
                cell_rows: 3,
                cell_cols: 256,
            }),
            2,
        )
        .expect("canonical dimensions build")
    }

    fn record(key: &str, value: i64) -> (String, i64) {
        (key.to_string(), value)
    }

    fn fed(sketch: &mut HydraCms, r: &(String, i64)) {
        update(
            &mut sketch.inner,
            &r.0,
            &asap_sketchlib::DataInput::I64(r.1),
            "hydra-count-min-sketch",
        );
    }

    /// The statistic is the frequency of a value *within* a subpopulation, and
    /// the coarse query must see every record whose first label matches, not
    /// only those whose full key does.
    #[test]
    fn a_coarse_query_covers_every_record_in_the_group() {
        let mut h = built();
        for r in [
            record("a;x", 10),
            record("a;y", 10),
            record("a;x", 20),
            record("b;x", 30),
        ] {
            fed(&mut h, &r);
        }
        // (a, 10) occurs twice, under two different second labels.
        assert_eq!(h.estimate_subpop_frequency(&[Some("a")], &10i64), 2.0);
        assert_eq!(h.estimate_subpop_frequency(&[Some("a")], &20i64), 1.0);
        assert_eq!(h.estimate_subpop_frequency(&[Some("b")], &30i64), 1.0);
        // The full key is its own subpopulation and is stored too.
        assert_eq!(
            h.estimate_subpop_frequency(&[Some("a"), Some("x")], &10i64),
            1.0
        );
    }

    /// A group that never occurred must estimate zero. This is the failure mode
    /// a grouped sketch has and an ungrouped one does not, so it is worth
    /// pinning even on a grid large enough to make collisions unlikely.
    #[test]
    fn an_absent_group_estimates_zero() {
        let mut h = built();
        fed(&mut h, &record("a;x", 10));
        assert_eq!(h.estimate_subpop_frequency(&[Some("zzz")], &10i64), 0.0);
    }

    /// Count-Min is linear and the grid is cell-wise, so folding two shards is
    /// exact, not approximate.
    #[test]
    fn merging_shards_is_exact() {
        let (mut left, mut right) = (built(), built());
        for _ in 0..3 {
            fed(&mut left, &record("a;x", 10));
        }
        for _ in 0..4 {
            fed(&mut right, &record("a;x", 10));
        }
        left.inner
            .merge(&right.inner)
            .expect("both operands built from one ParamSet, so shapes match");
        assert_eq!(left.estimate_subpop_frequency(&[Some("a")], &10i64), 7.0);
    }

    /// The grid's key columns are fixed at construction: a record of another
    /// width is refused, naming the variant and both widths.
    #[test]
    #[should_panic(
        expected = "hydra-count-min-sketch: record \"a;x;z\" has 3 label(s), the grid 2"
    )]
    fn a_record_of_another_width_is_refused() {
        fed(&mut built(), &record("a;x;z", 10));
    }

    /// A stream of mixed widths is refused at build, naming the variant and
    /// both widths, before any record is timed.
    #[test]
    fn a_stream_of_mixed_widths_is_a_build_error() {
        let params = ParamSet::of(&HydraCmsParams::canonical());
        let items = std::rc::Rc::new(vec![record("a;x", 1), record("a;x;z", 1)]);
        let Err(err) = insert_hydra_cms::<i64>(&params, items, 1) else {
            panic!("mixed widths must not build");
        };
        assert!(
            err.0.contains("hydra-count-min-sketch")
                && err.0.contains("3 label(s)")
                && err.0.contains("first 2"),
            "{}",
            err.0
        );
    }

    /// An empty label is a value in its own column: it doesn't shift the
    /// labels after it.
    #[test]
    fn an_empty_label_keeps_its_column() {
        let mut h = built();
        fed(&mut h, &record(";x", 10));
        assert_eq!(h.estimate_subpop_frequency(&[Some("")], &10i64), 1.0);
        assert_eq!(h.estimate_subpop_frequency(&[Some("x")], &10i64), 0.0);
    }

    #[test]
    fn zero_dimensions_are_refused_by_name() {
        let bad = ParamSet::of(&HydraCmsParams {
            rows: 3,
            cols: 0,
            cell_rows: 3,
            cell_cols: 256,
        });
        let Err(err) = build_hydra_cms(&bad, 2) else {
            panic!("a zero dimension must be refused, not built");
        };
        let err = err.to_string();
        assert!(err.contains("cols"), "error should name the field: {err}");
    }

    #[test]
    fn canonical_params_build() {
        assert!(build_hydra_cms(&ParamSet::of(&HydraCmsParams::canonical()), 2).is_ok());
    }
}
