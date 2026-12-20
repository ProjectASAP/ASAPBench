//! The registry: one table naming every `(variant, library)` this crate exposes
//! and what each supports, written out entry by entry in
//! [`REGISTRY`](crate::registry::REGISTRY). [`check`](crate::registry::check) is what the frontend calls.

use crate::request::Requirement;
use crate::rows::{self, RowBinding};
use aqpbm_core::metrics::{is_measurable, Metric, MetricsMask, Operation, OperationMask};

pub use crate::request::{Capability, Dtype};

/// One registry entry: who a sketch is, and what it can be asked for.
pub struct SketchId {
    /// Entries sharing this answer the same question from the same knobs
    pub algorithm: &'static str,
    pub variant: &'static str,
    /// The implementing library, and only that.
    pub library: &'static str,
    pub description: &'static str,
    /// The statistic this sketch answers
    pub capability: Capability,
    /// The comparator `--comparator` selects this sketch by
    pub comparator: Option<&'static str>,
    /// The operations this sketch can be measured over
    pub operations: OperationMask,
    /// The metrics this sketch can carry. Everything but accuracy, which needs
    /// a comparator and so follows [`SketchId::capability`].
    pub metrics: MetricsMask,
    pub row: RowBinding,
    pub takes_seed: bool,
}

// ---------- the registry ----------

/// Every `(variant, library)` this crate exposes. Adding one is one entry here
/// plus the wrapper it names. Entries stay grouped by algorithm and contiguous,
/// because [`list`] breaks a group the moment `algorithm` differs from the row above.
pub const REGISTRY: &[SketchId] = &[
    // -------- CMS (frequency) --------
    SketchId {
        algorithm: "count-min-sketch",
        variant: "count-min-sketch",
        library: "sketch_oxide",
        description: "sketch_oxide::frequency::CountMinSketch",
        capability: Capability::Frequency,
        comparator: Some("frequency"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::MERGE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_cms_oxide,
        takes_seed: false,
    },
    SketchId {
        algorithm: "count-min-sketch",
        variant: "count-min-sketch",
        library: "datasketches",
        description: "datasketches::countmin::CountMinSketch",
        capability: Capability::Frequency,
        comparator: Some("frequency"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::MERGE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_cms_datasketches,
        takes_seed: false,
    },
    SketchId {
        algorithm: "count-min-sketch",
        variant: "count-min-sketch",
        library: "polars",
        description: "polars exact: group_by(v).agg(len)",
        capability: Capability::Frequency,
        comparator: Some("frequency"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::PREPARE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_cms_polars,
        takes_seed: false,
    },
    SketchId {
        algorithm: "count-min-sketch",
        variant: "count-min-sketch-fastpath-fixedmatrix",
        library: "asap_sketchlib",
        description: "asap CMS, FixedMatrix (shape baked at compile time), FastPath",
        capability: Capability::Frequency,
        comparator: Some("frequency"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::MERGE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_cms_fastpath_fixedmatrix_lib,
        takes_seed: false,
    },
    SketchId {
        algorithm: "count-min-sketch",
        variant: "count-min-sketch-fastpath-vector2d",
        library: "asap_sketchlib",
        description: "asap CMS, Vector2D, FastPath",
        capability: Capability::Frequency,
        comparator: Some("frequency"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::MERGE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_cms_fastpath_vector2d_lib,
        takes_seed: false,
    },
    SketchId {
        algorithm: "count-min-sketch",
        variant: "count-min-sketch-regularpath-vector2d",
        library: "asap_sketchlib",
        description: "asap CMS, Vector2D, RegularPath",
        capability: Capability::Frequency,
        comparator: Some("frequency"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::MERGE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_cms_regularpath_vector2d_lib,
        takes_seed: false,
    },
    // Parallel insert: no `ask`, so nothing scores it and no query is offered.
    SketchId {
        algorithm: "count-min-sketch",
        variant: "count-min-sketch-fastpath-fixedmatrix-32k-parallel",
        library: "asap_sketchlib",
        description: "asap CMS, FastPath, parallel insert on M5x32K",
        capability: Capability::None,
        comparator: None,
        operations: OperationMask::INSERT,
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY),
        row: rows::row_cms_fastpath_fixedmatrix_32k_parallel_lib,
        takes_seed: false,
    },
    // -------- CMS + heap (frequency, and top-k) --------
    // A separate algorithm from `count-min-sketch`: `CmsHeapParams` adds the heap's
    // capacity (`heap`) and the answered k (`topk_k`, default
    // wrappers::cms_heap::sketchlib::TOPK_K),
    // so it's a different knob set, and `CountMinSketchWithHeap` answers two different
    // questions (per-key frequency, and top-k), so it gets two rows per
    // backend instead of one. Only `Vector2D` x {FastPath, RegularPath}: no
    // `FixedMatrix` or parallel-insert variant yet (see the follow-up issue
    // linked from #95).
    SketchId {
        algorithm: "count-min-sketch-heap",
        variant: "count-min-sketch-heap-fastpath-vector2d",
        library: "asap_sketchlib",
        description: "asap CountMinSketchWithHeap, Vector2D, FastPath — per-key estimate() query",
        capability: Capability::Frequency,
        comparator: Some("frequency"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::MERGE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_cms_heap_fastpath_vector2d_lib,
        takes_seed: false,
    },
    SketchId {
        algorithm: "count-min-sketch-heap",
        variant: "count-min-sketch-heap-topk-fastpath-vector2d",
        library: "asap_sketchlib",
        description: "asap CountMinSketchWithHeap, Vector2D, FastPath — heap dump, top-k query. \
            Merge is heavier than plain CMS: it re-estimates every heap \
            candidate from both sides against the merged matrix.",
        capability: Capability::TopK,
        comparator: Some("topk"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::MERGE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_cms_heap_topk_fastpath_vector2d_lib,
        takes_seed: false,
    },
    SketchId {
        algorithm: "count-min-sketch-heap",
        variant: "count-min-sketch-heap-regularpath-vector2d",
        library: "asap_sketchlib",
        description: "asap CountMinSketchWithHeap, Vector2D, RegularPath — per-key estimate() query",
        capability: Capability::Frequency,
        comparator: Some("frequency"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::MERGE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_cms_heap_regularpath_vector2d_lib,
        takes_seed: false,
    },
    SketchId {
        algorithm: "count-min-sketch-heap",
        variant: "count-min-sketch-heap-topk-regularpath-vector2d",
        library: "asap_sketchlib",
        description: "asap CountMinSketchWithHeap, Vector2D, RegularPath — heap dump, top-k query. \
            Merge is heavier than plain CMS: it re-estimates every heap \
            candidate from both sides against the merged matrix.",
        capability: Capability::TopK,
        comparator: Some("topk"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::MERGE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_cms_heap_topk_regularpath_vector2d_lib,
        takes_seed: false,
    },
    // -------- CountSketch (frequency) --------
    // No `datasketches` entry: that library ships no CountSketch.
    SketchId {
        algorithm: "count-sketch",
        variant: "count-sketch",
        library: "sketch_oxide",
        description: "sketch_oxide::frequency::CountSketch",
        capability: Capability::Frequency,
        comparator: Some("frequency"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::MERGE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_countsketch_oxide,
        takes_seed: false,
    },
    SketchId {
        algorithm: "count-sketch",
        variant: "count-sketch",
        library: "polars",
        description: "polars exact: group_by(v).agg(len)",
        capability: Capability::Frequency,
        comparator: Some("frequency"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::PREPARE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_countsketch_polars,
        takes_seed: false,
    },
    SketchId {
        algorithm: "count-sketch",
        variant: "count-sketch-fastpath-fixedmatrix",
        library: "asap_sketchlib",
        description: "asap CountSketch, FixedMatrix (shape baked at compile time), FastPath",
        capability: Capability::Frequency,
        comparator: Some("frequency"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::MERGE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_countsketch_fastpath_fixedmatrix_lib,
        takes_seed: false,
    },
    SketchId {
        algorithm: "count-sketch",
        variant: "count-sketch-fastpath-vector2d",
        library: "asap_sketchlib",
        description: "asap CountSketch, Vector2D, FastPath",
        capability: Capability::Frequency,
        comparator: Some("frequency"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::MERGE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_countsketch_fastpath_vector2d_lib,
        takes_seed: false,
    },
    SketchId {
        algorithm: "count-sketch",
        variant: "count-sketch-regularpath-vector2d",
        library: "asap_sketchlib",
        description: "asap CountSketch, Vector2D, RegularPath",
        capability: Capability::Frequency,
        comparator: Some("frequency"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::MERGE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_countsketch_regularpath_vector2d_lib,
        takes_seed: false,
    },
    SketchId {
        algorithm: "count-sketch",
        variant: "count-sketch-fastpath-fixedmatrix-32k-parallel",
        library: "asap_sketchlib",
        description: "asap CountSketch, FastPath, parallel insert on M5x32K",
        capability: Capability::None,
        comparator: None,
        operations: OperationMask::INSERT,
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY),
        row: rows::row_countsketch_fastpath_fixedmatrix_32k_parallel_lib,
        takes_seed: false,
    },
    // -------- CountSketch + heap (top-k) --------
    SketchId {
        algorithm: "count-sketch-heap",
        variant: "count-sketch-heap-topk-fastpath-vector2d",
        library: "asap_sketchlib",
        description: "asap CountSketchWithHeap, Vector2D, FastPath — heap dump, top-k query",
        capability: Capability::TopK,
        comparator: Some("topk"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::MERGE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_countsketch_heap_topk_fastpath_vector2d_lib,
        takes_seed: false,
    },
    // -------- HLL (cardinality) --------
    // The three `asap_sketchlib` precisions are one entry: one variant at one library, with
    // `lg_k` the knob that moves between them.
    SketchId {
        algorithm: "hyperloglog",
        variant: "hyperloglog",
        library: "sketch_oxide",
        description: "sketch_oxide::cardinality::HyperLogLog (lg_k 4..=18)",
        capability: Capability::Cardinality,
        comparator: Some("cardinality"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::MERGE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_hll_oxide,
        takes_seed: false,
    },
    SketchId {
        algorithm: "hyperloglog",
        variant: "hyperloglog",
        library: "datasketches",
        description: "datasketches::hll::HllSketch (Hll8)",
        capability: Capability::Cardinality,
        comparator: Some("cardinality"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::MERGE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_hll_datasketches,
        takes_seed: false,
    },
    SketchId {
        algorithm: "hyperloglog",
        variant: "hyperloglog",
        library: "asap_sketchlib",
        description: "asap_sketchlib::HyperLogLog<Classic>: O(m) estimate, lg_k in {12,14,16}",
        capability: Capability::Cardinality,
        comparator: Some("cardinality"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::MERGE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_hll_lib,
        takes_seed: false,
    },
    SketchId {
        algorithm: "hyperloglog",
        variant: "hyperloglog",
        library: "polars",
        description: "polars exact: DataFrame.n_unique()",
        capability: Capability::Cardinality,
        comparator: Some("cardinality"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::PREPARE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_hll_polars,
        takes_seed: false,
    },
    // Its own variant, not an impl of `hyperloglog`: the estimate is maintained on the
    // insert path instead of scanned at query time. It also supplies no `merge`,
    // which is why its operations stop at query.
    SketchId {
        algorithm: "hyperloglog",
        variant: "hyperloglog-hip",
        library: "asap_sketchlib",
        description: "asap_sketchlib::HyperLogLogHip: O(1) estimate, lg_k in {12,14,16}",
        capability: Capability::Cardinality,
        comparator: Some("cardinality"),
        operations: OperationMask::INSERT.union(OperationMask::QUERY),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_hll_hip_lib,
        takes_seed: false,
    },
    SketchId {
        algorithm: "hyperloglog",
        variant: "hyperloglog-fastpath-parallel",
        library: "asap_sketchlib",
        description: "asap HLL Ertl, FastPath, parallel insert",
        capability: Capability::None,
        comparator: None,
        operations: OperationMask::INSERT,
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY),
        row: rows::row_hll_fastpath_parallel_lib,
        takes_seed: false,
    },
    // -------- KLL (quantile) --------
    // Two query paths x two libraries. The `cdf` entries supply a `prepare` and
    // the per-call ones do not, which is the whole point of the split. These are
    // also the only entries that build at f64 as well as i64.
    SketchId {
        algorithm: "kll",
        variant: "kll-percall",
        library: "sketch_oxide",
        description: "sketch_oxide KllSketch: quantile() per call",
        capability: Capability::Quantile,
        comparator: Some("rank-error"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::MERGE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_kll_percall_oxide,
        takes_seed: false,
    },
    SketchId {
        algorithm: "kll",
        variant: "kll-percall",
        library: "asap_sketchlib",
        description: "asap_sketchlib::Kll: quantile() per call, k in [8, 26602]",
        capability: Capability::Quantile,
        comparator: Some("rank-error"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::MERGE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_kll_percall_lib,
        takes_seed: true,
    },
    SketchId {
        algorithm: "kll",
        variant: "kll-cumulative-distribution",
        library: "sketch_oxide",
        description: "sketch_oxide KllSketch: cdf() built in prepare",
        capability: Capability::Quantile,
        comparator: Some("rank-error"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::MERGE)
            .union(OperationMask::PREPARE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_kll_cdf_oxide,
        takes_seed: false,
    },
    SketchId {
        algorithm: "kll",
        variant: "kll-cumulative-distribution",
        library: "asap_sketchlib",
        description: "asap_sketchlib::Kll: cdf() built in prepare, k in [8, 26602]",
        capability: Capability::Quantile,
        comparator: Some("rank-error"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::MERGE)
            .union(OperationMask::PREPARE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_kll_cdf_lib,
        takes_seed: true,
    },
    // The exact baseline is i64 only, unlike the four sketch entries above it.
    SketchId {
        algorithm: "kll",
        variant: "kll-cumulative-distribution",
        library: "polars",
        description: "polars exact: 101-point quantile grid, plus any --quantiles fraction off it",
        capability: Capability::Quantile,
        comparator: Some("rank-error"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::PREPARE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_kll_cdf_polars,
        takes_seed: false,
    },
    // -------- DDSketch (quantile) --------
    SketchId {
        algorithm: "ddsketch",
        variant: "ddsketch",
        library: "asap_sketchlib",
        description: "asap_sketchlib::DdSketch: relative-error buckets, alpha in (0, 1)",
        capability: Capability::Quantile,
        comparator: Some("relative-value-error"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::MERGE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_dd_lib,
        takes_seed: false,
    },
    SketchId {
        algorithm: "ddsketch",
        variant: "ddsketch",
        library: "sketch_oxide",
        description: "sketch_oxide::quantiles::DDSketch: relative-error buckets, alpha in (0, 1)",
        capability: Capability::Quantile,
        comparator: Some("relative-value-error"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::MERGE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_dd_oxide,
        takes_seed: false,
    },
    // -------- Hydra (per-subpopulation statistics over labelled records) --------
    // Three algorithms, not one: what sits in a cell decides which statistic the
    // grid answers, so each cell type gets its own params vocabulary and its own
    // comparator. See `wrappers/hydra/mod.rs`.
    SketchId {
        algorithm: "hydra-count-min-sketch",
        variant: "hydra-count-min-sketch",
        library: "asap_sketchlib",
        description: "asap_sketchlib::Hydra over Count-Min cells (subpopulation frequency)",
        capability: Capability::SubpopFrequency,
        comparator: Some("subpop-frequency"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::MERGE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_hydra_cms_lib,
        takes_seed: false,
    },
    SketchId {
        algorithm: "hydra-count-min-sketch",
        variant: "hydra-count-min-sketch",
        library: "polars",
        description: "polars exact: group_by(subset, v).agg(len) over every label subset",
        capability: Capability::SubpopFrequency,
        comparator: Some("subpop-frequency"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::PREPARE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_hydra_cms_polars,
        takes_seed: false,
    },
    SketchId {
        algorithm: "hydra-count-sketch",
        variant: "hydra-count-sketch",
        library: "asap_sketchlib",
        description: "asap_sketchlib::Hydra over Count Sketch cells (subpopulation frequency)",
        capability: Capability::SubpopFrequency,
        comparator: Some("subpop-frequency"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::MERGE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_hydra_cs_lib,
        takes_seed: false,
    },
    SketchId {
        algorithm: "hydra-count-sketch",
        variant: "hydra-count-sketch",
        library: "polars",
        description: "polars exact: group_by(subset, v).agg(len) over every label subset",
        capability: Capability::SubpopFrequency,
        comparator: Some("subpop-frequency"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::PREPARE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_hydra_cs_polars,
        takes_seed: false,
    },
    SketchId {
        algorithm: "hydra-hyperloglog",
        variant: "hydra-hyperloglog",
        library: "asap_sketchlib",
        description: "asap_sketchlib::Hydra over HyperLogLog cells (subpopulation cardinality)",
        capability: Capability::SubpopCardinality,
        comparator: Some("subpop-cardinality"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::MERGE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_hydra_hll_lib,
        takes_seed: false,
    },
    SketchId {
        algorithm: "hydra-hyperloglog",
        variant: "hydra-hyperloglog",
        library: "polars",
        description: "polars exact: group_by(subset).agg(v.n_unique()) over every label subset",
        capability: Capability::SubpopCardinality,
        comparator: Some("subpop-cardinality"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::PREPARE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_hydra_hll_polars,
        takes_seed: false,
    },
    SketchId {
        algorithm: "hydra-kll",
        variant: "hydra-kll",
        library: "asap_sketchlib",
        description: "asap_sketchlib::Hydra over KLL cells (subpopulation quantile)",
        capability: Capability::SubpopQuantile,
        comparator: Some("subpop-rank-error"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::MERGE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_hydra_kll_lib,
        takes_seed: true,
    },
    SketchId {
        algorithm: "hydra-kll",
        variant: "hydra-kll",
        library: "polars",
        description: "polars exact: sorted values per label subset, quantile by rank",
        capability: Capability::SubpopQuantile,
        comparator: Some("subpop-rank-error"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::PREPARE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_hydra_kll_polars,
        takes_seed: false,
    },
    SketchId {
        algorithm: "hydra-kll",
        variant: "hydra-kll-cumulative-distribution",
        library: "asap_sketchlib",
        description: "asap_sketchlib::Hydra over KLL cells: Cdf(x) per subpopulation",
        capability: Capability::SubpopCdf,
        comparator: Some("subpop-cdf-error"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::MERGE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_hydra_kll_cdf_lib,
        takes_seed: true,
    },
    SketchId {
        algorithm: "hydra-kll",
        variant: "hydra-kll-cumulative-distribution",
        library: "polars",
        description: "polars exact: sorted values per label subset, share at or below x",
        capability: Capability::SubpopCdf,
        comparator: Some("subpop-cdf-error"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::PREPARE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_hydra_kll_cdf_polars,
        takes_seed: false,
    },
    SketchId {
        algorithm: "hydra-univmon",
        variant: "hydra-univmon-cardinality",
        library: "asap_sketchlib",
        description: "asap_sketchlib::Hydra over UnivMon cells: estimate_cardinality per subpopulation",
        capability: Capability::SubpopCardinality,
        comparator: Some("subpop-cardinality"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::MERGE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_hydra_univmon_cardinality_lib,
        takes_seed: false,
    },
    SketchId {
        algorithm: "hydra-univmon",
        variant: "hydra-univmon-cardinality",
        library: "polars",
        description: "polars exact: group_by(subset).agg(v.n_unique()) over every label subset",
        capability: Capability::SubpopCardinality,
        comparator: Some("subpop-cardinality"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::PREPARE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_hydra_univmon_cardinality_polars,
        takes_seed: false,
    },
    SketchId {
        algorithm: "hydra-univmon",
        variant: "hydra-univmon-l1-norm",
        library: "asap_sketchlib",
        description: "asap_sketchlib::Hydra over UnivMon cells: estimate_l1 per subpopulation",
        capability: Capability::SubpopL1Norm,
        comparator: Some("subpop-l1-norm"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::MERGE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_hydra_univmon_l1_norm_lib,
        takes_seed: false,
    },
    SketchId {
        algorithm: "hydra-univmon",
        variant: "hydra-univmon-l1-norm",
        library: "polars",
        description: "polars exact: the L1 norm of each label subset's value-frequency vector",
        capability: Capability::SubpopL1Norm,
        comparator: Some("subpop-l1-norm"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::PREPARE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_hydra_univmon_l1_norm_polars,
        takes_seed: false,
    },
    SketchId {
        algorithm: "hydra-univmon",
        variant: "hydra-univmon-l2-norm",
        library: "asap_sketchlib",
        description: "asap_sketchlib::Hydra over UnivMon cells: estimate_l2 per subpopulation",
        capability: Capability::SubpopL2Norm,
        comparator: Some("subpop-l2-norm"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::MERGE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_hydra_univmon_l2_norm_lib,
        takes_seed: false,
    },
    SketchId {
        algorithm: "hydra-univmon",
        variant: "hydra-univmon-l2-norm",
        library: "polars",
        description: "polars exact: the L2 norm of each label subset's value-frequency vector",
        capability: Capability::SubpopL2Norm,
        comparator: Some("subpop-l2-norm"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::PREPARE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_hydra_univmon_l2_norm_polars,
        takes_seed: false,
    },
    SketchId {
        algorithm: "hydra-univmon",
        variant: "hydra-univmon-entropy",
        library: "asap_sketchlib",
        description: "asap_sketchlib::Hydra over UnivMon cells: estimate_entropy per subpopulation",
        capability: Capability::SubpopEntropy,
        comparator: Some("subpop-entropy"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::MERGE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_hydra_univmon_entropy_lib,
        takes_seed: false,
    },
    SketchId {
        algorithm: "hydra-univmon",
        variant: "hydra-univmon-entropy",
        library: "polars",
        description: "polars exact: the entropy of each label subset's value-frequency vector",
        capability: Capability::SubpopEntropy,
        comparator: Some("subpop-entropy"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::PREPARE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_hydra_univmon_entropy_polars,
        takes_seed: false,
    },
    SketchId {
        algorithm: "hydra-univmon",
        variant: "hydra-univmon-sum",
        library: "asap_sketchlib",
        description: "asap_sketchlib::Hydra over UnivMon cells, each value inserted with itself as count: estimate_l1 per subpopulation",
        capability: Capability::SubpopSum,
        comparator: Some("subpop-sum"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::MERGE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_hydra_univmon_sum_lib,
        takes_seed: false,
    },
    SketchId {
        algorithm: "hydra-univmon",
        variant: "hydra-univmon-sum",
        library: "polars",
        description: "polars exact: group_by(subset).agg(v.sum()) over every label subset",
        capability: Capability::SubpopSum,
        comparator: Some("subpop-sum"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::PREPARE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_hydra_univmon_sum_polars,
        takes_seed: false,
    },
    SketchId {
        algorithm: "univmon",
        variant: "univmon-cardinality",
        library: "asap_sketchlib",
        description: "asap_sketchlib::UnivMon: estimate_cardinality, the keys carrying a non-zero total",
        capability: Capability::KeyedCardinality,
        comparator: Some("keyed-cardinality"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::MERGE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_univmon_cardinality_lib,
        takes_seed: false,
    },
    SketchId {
        algorithm: "univmon",
        variant: "univmon-l1-norm",
        library: "asap_sketchlib",
        description: "asap_sketchlib::UnivMon: estimate_l1, the sum of the per-key totals",
        capability: Capability::KeyedL1Norm,
        comparator: Some("keyed-l1-norm"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::MERGE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_univmon_l1_norm_lib,
        takes_seed: false,
    },
    SketchId {
        algorithm: "univmon",
        variant: "univmon-l1-norm",
        library: "sketch_oxide",
        description: "sketch_oxide::universal::UnivMon: estimate_l1, summed on the insert path",
        capability: Capability::KeyedL1Norm,
        comparator: Some("keyed-l1-norm"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::MERGE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_univmon_l1_norm_oxide,
        takes_seed: false,
    },
    SketchId {
        algorithm: "univmon",
        variant: "univmon-l2-norm",
        library: "asap_sketchlib",
        description: "asap_sketchlib::UnivMon: estimate_l2, the root of the summed squared totals",
        capability: Capability::KeyedL2Norm,
        comparator: Some("keyed-l2-norm"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::MERGE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_univmon_l2_norm_lib,
        takes_seed: false,
    },
    SketchId {
        algorithm: "univmon",
        variant: "univmon-l2-norm",
        library: "sketch_oxide",
        description: "sketch_oxide::universal::UnivMon: estimate_l2, a Count Sketch self product",
        capability: Capability::KeyedL2Norm,
        comparator: Some("keyed-l2-norm"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::MERGE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_univmon_l2_norm_oxide,
        takes_seed: false,
    },
    SketchId {
        algorithm: "univmon",
        variant: "univmon-entropy",
        library: "asap_sketchlib",
        description: "asap_sketchlib::UnivMon: estimate_entropy, Shannon entropy of the key shares",
        capability: Capability::KeyedEntropy,
        comparator: Some("keyed-entropy"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::MERGE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_univmon_entropy_lib,
        takes_seed: false,
    },
    SketchId {
        algorithm: "univmon",
        variant: "univmon-entropy",
        library: "sketch_oxide",
        description: "sketch_oxide::universal::UnivMon: estimate_entropy, over its sampled layers",
        capability: Capability::KeyedEntropy,
        comparator: Some("keyed-entropy"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::MERGE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_univmon_entropy_oxide,
        takes_seed: false,
    },
    SketchId {
        algorithm: "univmon",
        variant: "univmon-topk",
        library: "asap_sketchlib",
        description:
            "asap_sketchlib::UnivMon: layer-0 heap, top-k over a one-column stream (weight 1)",
        capability: Capability::TopK,
        comparator: Some("topk"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::MERGE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_univmon_topk_lib,
        takes_seed: false,
    },
    SketchId {
        algorithm: "hyperloglog",
        variant: "hyperloglog-ertl",
        library: "asap_sketchlib",
        description: "asap HyperLogLog<Ertl>, single-threaded, lg_k 12/14/16",
        capability: Capability::Cardinality,
        comparator: Some("cardinality"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::MERGE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_hll_ertl_lib,
        takes_seed: false,
    },
    SketchId {
        algorithm: "kmv",
        variant: "kmv",
        library: "asap_sketchlib",
        description: "asap Kmv (k minimum values)",
        capability: Capability::Cardinality,
        comparator: Some("cardinality"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::MERGE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_kmv_lib,
        takes_seed: false,
    },
    SketchId {
        algorithm: "bloom-filter",
        variant: "bloom-filter",
        library: "asap_sketchlib",
        description: "asap Bloom, partitioned, RegularPath",
        capability: Capability::Membership,
        comparator: Some("membership"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::MERGE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_bloom_lib,
        takes_seed: false,
    },
    SketchId {
        algorithm: "space-saving",
        variant: "space-saving",
        library: "asap_sketchlib",
        description: "asap SpaceSaving, per-key estimate",
        capability: Capability::Frequency,
        comparator: Some("frequency"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::MERGE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_space_saving_lib,
        takes_seed: false,
    },
    SketchId {
        algorithm: "space-saving",
        variant: "space-saving-topk",
        library: "asap_sketchlib",
        description: "asap SpaceSaving, top-k",
        capability: Capability::TopK,
        comparator: Some("topk"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::MERGE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_space_saving_topk_lib,
        takes_seed: false,
    },
    SketchId {
        algorithm: "count-min-sketch-space-saving",
        variant: "count-min-sketch-space-saving",
        library: "asap_sketchlib",
        description: "asap CountMinSketchWithSpaceSaving, Vector2D, RegularPath, per-key estimate",
        capability: Capability::Frequency,
        comparator: Some("frequency"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::MERGE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_count_min_space_saving_lib,
        takes_seed: false,
    },
    SketchId {
        algorithm: "count-min-sketch-space-saving",
        variant: "count-min-sketch-space-saving-topk",
        library: "asap_sketchlib",
        description: "asap CountMinSketchWithSpaceSaving, Vector2D, RegularPath, top-k",
        capability: Capability::TopK,
        comparator: Some("topk"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::MERGE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_count_min_space_saving_topk_lib,
        takes_seed: false,
    },
    SketchId {
        algorithm: "count-sketch-space-saving",
        variant: "count-sketch-space-saving",
        library: "asap_sketchlib",
        description: "asap CountSketchWithSpaceSaving, Vector2D, RegularPath, per-key estimate",
        capability: Capability::Frequency,
        comparator: Some("frequency"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::MERGE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_count_sketch_space_saving_lib,
        takes_seed: false,
    },
    SketchId {
        algorithm: "count-sketch-space-saving",
        variant: "count-sketch-space-saving-topk",
        library: "asap_sketchlib",
        description: "asap CountSketchWithSpaceSaving, Vector2D, RegularPath, top-k",
        capability: Capability::TopK,
        comparator: Some("topk"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::MERGE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_count_sketch_space_saving_topk_lib,
        takes_seed: false,
    },
    SketchId {
        algorithm: "count-min-sketch-fold",
        variant: "count-min-sketch-fold",
        library: "asap_sketchlib",
        description: "asap CountMinSketchFold, per-key estimate",
        capability: Capability::Frequency,
        comparator: Some("frequency"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::MERGE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_count_min_fold_lib,
        takes_seed: false,
    },
    SketchId {
        algorithm: "count-min-sketch-fold",
        variant: "count-min-sketch-fold-topk",
        library: "asap_sketchlib",
        description: "asap CountMinSketchFold, heap top-k",
        capability: Capability::TopK,
        comparator: Some("topk"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::MERGE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_count_min_fold_topk_lib,
        takes_seed: false,
    },
    SketchId {
        algorithm: "count-sketch-fold",
        variant: "count-sketch-fold",
        library: "asap_sketchlib",
        description: "asap CountSketchFold, per-key estimate",
        capability: Capability::Frequency,
        comparator: Some("frequency"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::MERGE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_count_sketch_fold_lib,
        takes_seed: false,
    },
    SketchId {
        algorithm: "count-sketch-fold",
        variant: "count-sketch-fold-topk",
        library: "asap_sketchlib",
        description: "asap CountSketchFold, heap top-k",
        capability: Capability::TopK,
        comparator: Some("topk"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::MERGE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_count_sketch_fold_topk_lib,
        takes_seed: false,
    },
    SketchId {
        algorithm: "count-sketch-l2-norm",
        variant: "count-sketch-l2-norm",
        library: "asap_sketchlib",
        description: "asap CountSketchWithL2Norm, L2 norm over (key, weight)",
        capability: Capability::KeyedL2Norm,
        comparator: Some("keyed-l2-norm"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::MERGE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_count_sketch_l2_norm_lib,
        takes_seed: false,
    },
    SketchId {
        algorithm: "count-min-sketch-hyperloglog",
        variant: "count-min-sketch-hyperloglog",
        library: "asap_sketchlib",
        description: "asap CountMinHll keyed by every label subset, distinct values per group",
        capability: Capability::SubpopCardinality,
        comparator: Some("subpop-cardinality"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::MERGE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_count_min_hll_lib,
        takes_seed: false,
    },
    SketchId {
        algorithm: "elastic-sketch",
        variant: "elastic-sketch",
        library: "asap_sketchlib",
        description: "asap ElasticSketch, per-key estimate (string keys)",
        capability: Capability::Frequency,
        comparator: Some("frequency"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::MERGE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_elastic_lib,
        takes_seed: false,
    },
    SketchId {
        algorithm: "elastic-sketch",
        variant: "elastic-sketch-topk",
        library: "asap_sketchlib",
        description: "asap ElasticSketch, top-k (string keys)",
        capability: Capability::TopK,
        comparator: Some("topk"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::MERGE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_elastic_topk_lib,
        takes_seed: false,
    },
    SketchId {
        algorithm: "cocosketch",
        variant: "cocosketch",
        library: "asap_sketchlib",
        description: "asap CocoSketch, full-key estimate (string keys)",
        capability: Capability::Frequency,
        comparator: Some("frequency"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::MERGE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_coco_lib,
        takes_seed: true,
    },
    SketchId {
        algorithm: "kll",
        variant: "kll-dynamic",
        library: "asap_sketchlib",
        description: "asap KllDynamic, seeded from `seed`",
        capability: Capability::Quantile,
        comparator: Some("rank-error"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::MERGE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_kll_dynamic_lib,
        takes_seed: true,
    },
    SketchId {
        algorithm: "uniform-sampling",
        variant: "uniform-sampling",
        library: "asap_sketchlib",
        description: "asap UniformSampling, quantile read off the sorted sample",
        capability: Capability::Quantile,
        comparator: Some("rank-error"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::MERGE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_uniform_sampling_lib,
        takes_seed: true,
    },
    SketchId {
        algorithm: "univmon-two-tier",
        variant: "univmon-two-tier-cardinality",
        library: "asap_sketchlib",
        description: "asap UnivMonTwoTier, cardinality over (key, weight)",
        capability: Capability::KeyedCardinality,
        comparator: Some("keyed-cardinality"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::MERGE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_univmon_two_tier_cardinality_lib,
        takes_seed: false,
    },
    SketchId {
        algorithm: "univmon-two-tier",
        variant: "univmon-two-tier-l1-norm",
        library: "asap_sketchlib",
        description: "asap UnivMonTwoTier, L1 norm over (key, weight)",
        capability: Capability::KeyedL1Norm,
        comparator: Some("keyed-l1-norm"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::MERGE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_univmon_two_tier_l1_norm_lib,
        takes_seed: false,
    },
    SketchId {
        algorithm: "univmon-two-tier",
        variant: "univmon-two-tier-l2-norm",
        library: "asap_sketchlib",
        description: "asap UnivMonTwoTier, L2 norm over (key, weight)",
        capability: Capability::KeyedL2Norm,
        comparator: Some("keyed-l2-norm"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::MERGE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_univmon_two_tier_l2_norm_lib,
        takes_seed: false,
    },
    SketchId {
        algorithm: "univmon-two-tier",
        variant: "univmon-two-tier-entropy",
        library: "asap_sketchlib",
        description: "asap UnivMonTwoTier, entropy over (key, weight)",
        capability: Capability::KeyedEntropy,
        comparator: Some("keyed-entropy"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::MERGE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_univmon_two_tier_entropy_lib,
        takes_seed: false,
    },
    SketchId {
        algorithm: "univmon-q",
        variant: "univmon-q-quantile",
        library: "asap_sketchlib",
        description: "asap UnivMonQ, quantile",
        capability: Capability::Quantile,
        comparator: Some("rank-error"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::MERGE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_univmon_q_quantile_lib,
        takes_seed: false,
    },
    SketchId {
        algorithm: "univmon-q",
        variant: "univmon-q-cardinality",
        library: "asap_sketchlib",
        description: "asap UnivMonQ, cardinality",
        capability: Capability::Cardinality,
        comparator: Some("cardinality"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::MERGE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_univmon_q_cardinality_lib,
        takes_seed: false,
    },
    SketchId {
        algorithm: "univmon-q",
        variant: "univmon-q-frequency",
        library: "asap_sketchlib",
        description: "asap UnivMonQ, per-value frequency",
        capability: Capability::Frequency,
        comparator: Some("frequency"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::MERGE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_univmon_q_frequency_lib,
        takes_seed: false,
    },
    SketchId {
        algorithm: "univmon-q",
        variant: "univmon-q-topk",
        library: "asap_sketchlib",
        description: "asap UnivMonQ, heavy hitters as top-k",
        capability: Capability::TopK,
        comparator: Some("topk"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::MERGE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_univmon_q_topk_lib,
        takes_seed: false,
    },
    SketchId {
        algorithm: "nitrosketch",
        variant: "nitrosketch-count-min-sketch",
        library: "asap_sketchlib",
        description: "asap NitroBatch over Count-Min FastPath, one batch per stream (i64)",
        capability: Capability::Frequency,
        comparator: Some("frequency"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::MERGE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_nitro_count_min_lib,
        takes_seed: true,
    },
    SketchId {
        algorithm: "nitrosketch",
        variant: "nitrosketch-count-sketch",
        library: "asap_sketchlib",
        description: "asap NitroBatch over Count Sketch FastPath, one batch per stream (i64)",
        capability: Capability::Frequency,
        comparator: Some("frequency"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::MERGE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_nitro_count_sketch_lib,
        takes_seed: true,
    },
    // -------- exact multi-subpopulation accumulators (as ASAPQuery's) --------
    // Grouped input: every column before the value is a label. `exact-sum`
    // also serves count (fed 1 per sample). Min and max are separate rows, as
    // ASAPQuery's MinMax sub-types, so neither can answer for the other.
    SketchId {
        algorithm: "exact",
        variant: "exact-sum",
        library: "exact",
        description: "per-group sum (count: sum of 1s)",
        capability: Capability::SumOrCount,
        comparator: Some("sum-or-count"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::MERGE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_exact_sum,
        takes_seed: false,
    },
    SketchId {
        algorithm: "exact",
        variant: "exact-min",
        library: "exact",
        description: "per-group min (ASAPQuery MinMax, sub_type min)",
        capability: Capability::Min,
        comparator: Some("min"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::MERGE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_exact_min,
        takes_seed: false,
    },
    SketchId {
        algorithm: "exact",
        variant: "exact-max",
        library: "exact",
        description: "per-group max (ASAPQuery MinMax, sub_type max)",
        capability: Capability::Max,
        comparator: Some("max"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::MERGE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_exact_max,
        takes_seed: false,
    },
    SketchId {
        algorithm: "exact",
        variant: "exact-increase",
        library: "exact",
        description:
            "per-group counter increase, ASAPQuery IncreaseAccumulator (resets, timestamps)",
        capability: Capability::RateOrIncrease,
        comparator: Some("rate-or-increase"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::MERGE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_exact_increase,
        takes_seed: false,
    },
    SketchId {
        algorithm: "exact",
        variant: "exact-delta-set",
        library: "exact",
        description: "key set per window, ASAPQuery DeltaSetAggregator (no churn: added only)",
        capability: Capability::KeySet,
        comparator: Some("key-set"),
        operations: OperationMask::INSERT
            .union(OperationMask::QUERY)
            .union(OperationMask::MERGE),
        metrics: MetricsMask::THROUGHPUT
            .union(MetricsMask::LATENCY)
            .union(MetricsMask::CPU)
            .union(MetricsMask::MEMORY)
            .union(MetricsMask::ACCURACY),
        row: rows::row_exact_delta_set,
        takes_seed: false,
    },
];

// ---------- what the frontend asks ----------

pub fn find(variant: &str, library: &str) -> Option<&'static SketchId> {
    REGISTRY
        .iter()
        .find(|r| r.variant == variant && r.library == library)
}

/// One line per entry, grouped by algorithm with a blank line between groups and
/// declaration order inside one. The variant column is sized to the longest
/// name present; the first line is the header, so a caller prints what it gets.
pub fn list() -> Vec<String> {
    let algo_w = REGISTRY
        .iter()
        .map(|r| r.variant.len())
        .max()
        .unwrap_or(0)
        .max("# variant".len());
    let impl_w = REGISTRY.iter().map(|r| r.library.len()).max().unwrap_or(0);
    let mut out = Vec::with_capacity(REGISTRY.len() + 8);
    out.push(format!(
        "{:algo_w$}  {:impl_w$}  description",
        "# variant", "library"
    ));
    let mut current: Option<&str> = None;
    for r in REGISTRY {
        if current != Some(r.algorithm) {
            out.push(String::new());
            current = Some(r.algorithm);
        }
        out.push(format!(
            "{:algo_w$}  {:impl_w$}  {}",
            r.variant, r.library, r.description
        ));
    }
    out
}

pub fn variant_exists(variant: &str) -> bool {
    REGISTRY.iter().any(|r| r.variant == variant)
}

/// The algorithm a variant belongs to, for the record's `algorithm` field. `None`
/// if the variant is unknown, which the frontend has already ruled out by the
/// time it asks.
pub fn algorithm_of(variant: &str) -> Option<&'static str> {
    REGISTRY
        .iter()
        .find(|r| r.variant == variant)
        .map(|r| r.algorithm)
}

// ---------- can this request run? ----------

/// Can this request run? Every check is answerable from the request, the
/// measurements it intends to take, and [`REGISTRY`] alone, so a refusal lands
/// before a single item is generated. Construction parameters are *not*
/// checked — a wrapper owns those bounds.
///
/// `want` is the caller's whole list, checked up front: a request is refused
/// as a unit rather than part-way through measuring it.
pub fn check(req: &Requirement, want: &[(Operation, Metric)]) -> Result<(), ResolveError> {
    let entry = find(&req.variant, &req.library).ok_or_else(|| {
        // Told apart, because they send a reader to different places: a bad
        // variant means look at the list, a bad library means look at the
        // variant's entry in it.
        if variant_exists(&req.variant) {
            ResolveError::UnknownLibrary {
                variant: req.variant.clone(),
                library: req.library.clone(),
            }
        } else {
            ResolveError::UnknownVariant(req.variant.clone())
        }
    })?;

    // Every measurement asked for has to clear two independent bars: the
    // framework has to measure it at all, and this entry has to have it. The
    // framework's bar is checked first, because it holds of every sketch and so
    // is not this entry's fault.
    for (operation, metric) in want {
        if !is_measurable(*operation, *metric) {
            return Err(ResolveError::NothingMeasuresIt {
                operation: operation.name(),
                metric: metric.name(),
            });
        }
    }

    // The two axes the entry declares against, folded back out of the list.
    let wants_metric = want
        .iter()
        .fold(MetricsMask::empty(), |m, (_, metric)| m | metric.bit());
    let wants_operation = want
        .iter()
        .fold(OperationMask::empty(), |m, (operation, _)| {
            m | operation.bit()
        });

    // Metrics before operations, deliberately. A sketch nothing scores lacks
    // accuracy *and* query, so checking operations first would always answer
    // "no query" and never name the capability that is the actual reason.
    for (bit, metric) in [
        (MetricsMask::ACCURACY, "accuracy"),
        (MetricsMask::THROUGHPUT, "throughput"),
        (MetricsMask::LATENCY, "latency"),
    ] {
        if wants_metric.contains(bit) && !entry.metrics.contains(bit) {
            return Err(ResolveError::MetricUnsupported {
                variant: req.variant.clone(),
                library: req.library.clone(),
                metric,
                capability: entry.capability.name(),
            });
        }
    }

    for (bit, operation) in [
        (OperationMask::INSERT, "insert"),
        (OperationMask::QUERY, "query"),
        (OperationMask::MERGE, "merge"),
        (OperationMask::PREPARE, "prepare"),
    ] {
        if wants_operation.contains(bit) && !entry.operations.contains(bit) {
            return Err(ResolveError::OperationUnsupported {
                variant: req.variant.clone(),
                library: req.library.clone(),
                operation,
                admits: operations_of(entry),
            });
        }
    }

    // A named comparator has to be the one this entry is scored by. Omitted
    // takes the entry's own, so `None` asks nothing.
    if let Some(name) = req.comparator.as_deref() {
        if entry.comparator != Some(name) {
            return Err(ResolveError::UnknownComparator {
                variant: req.variant.clone(),
                library: req.library.clone(),
                name: name.to_string(),
                admits: comparators_of(entry),
            });
        }
    }

    // An empty mask on either axis names no measurements. Legal, and not this
    // function's business: the caller gets no records because it asked for
    // none, not because anything failed.
    Ok(())
}

/// The operations an entry admits, for an error message.
fn operations_of(entry: &SketchId) -> String {
    let names: Vec<&str> = [
        (OperationMask::INSERT, "insert"),
        (OperationMask::QUERY, "query"),
        (OperationMask::MERGE, "merge"),
        (OperationMask::PREPARE, "prepare"),
    ]
    .into_iter()
    .filter(|(b, _)| entry.operations.contains(*b))
    .map(|(_, n)| n)
    .collect();
    names.join(", ")
}

/// The comparator names an entry admits, for an error message.
fn comparators_of(entry: &SketchId) -> String {
    entry.comparator.unwrap_or("none").to_string()
}

/// Which comparators an entry admits. `None` for an unknown entry, so a
/// frontend can tell "no such sketch" from "that sketch is scored by nothing".
pub fn comparators(variant: &str, library: &str) -> Option<Vec<&'static str>> {
    find(variant, library).map(|entry| entry.comparator.into_iter().collect())
}

/// Why a request cannot run. Every variant names the sketch and what about the
/// request it could not honour, because the whole value of answering here is
/// that the answer arrives before a dataset is generated.
#[derive(Debug)]
pub enum ResolveError {
    UnknownVariant(String),
    UnknownLibrary {
        variant: String,
        library: String,
    },
    /// An operation this entry does not have — no merge, or no prepare.
    OperationUnsupported {
        variant: String,
        library: String,
        operation: &'static str,
        admits: String,
    },
    /// A metric this entry cannot carry — accuracy on a sketch nothing scores.
    MetricUnsupported {
        variant: String,
        library: String,
        metric: &'static str,
        capability: &'static str,
    },
    /// A measurement no sketch could supply, because the framework measures nothing
    /// there. Distinct from the two above: this is not about the sketch.
    NothingMeasuresIt {
        operation: &'static str,
        metric: &'static str,
    },
    UnknownComparator {
        variant: String,
        library: String,
        name: String,
        admits: String,
    },
}

impl std::fmt::Display for ResolveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ResolveError::UnknownVariant(a) => write!(f, "unknown sketch variant: {a}"),
            ResolveError::UnknownLibrary { variant, library } => {
                write!(f, "no library '{library}' for variant '{variant}'")
            }
            ResolveError::OperationUnsupported {
                variant,
                library,
                operation,
                admits,
            } => {
                write!(
                    f,
                    "{variant}/{library} has no {operation}; it can be measured over {admits}"
                )
            }
            ResolveError::MetricUnsupported {
                variant,
                library,
                metric,
                capability,
            } if *metric == "accuracy" => {
                write!(
                    f,
                    "{variant}/{library} answers no statistic (capability {capability}), \
                     so nothing can score its {metric}"
                )
            }
            ResolveError::MetricUnsupported {
                variant,
                library,
                metric,
                ..
            } => {
                write!(f, "{variant}/{library} does not measure {metric}")
            }
            ResolveError::NothingMeasuresIt { operation, metric } => {
                write!(
                    f,
                    "nothing measures the {metric} of {operation}, for any sketch"
                )
            }
            ResolveError::UnknownComparator {
                variant,
                library,
                name,
                admits,
            } => {
                write!(
                    f,
                    "{variant}/{library} has no comparator '{name}'; it admits {admits}"
                )
            }
        }
    }
}

impl std::error::Error for ResolveError {}

#[cfg(test)]
mod tests {
    use super::*;

    /// Accuracy is declared exactly where a comparator can score it.
    #[test]
    fn accuracy_is_declared_exactly_where_a_comparator_can_score_it() {
        for e in REGISTRY {
            assert_eq!(
                e.metrics.contains(MetricsMask::ACCURACY),
                e.capability.scores(),
                "{}/{}",
                e.variant,
                e.library
            );
        }
    }

    /// A comparator and a query go together with the capability, for the same
    /// reason: a sketch nothing scores is asked nothing.
    #[test]
    fn a_comparator_and_a_query_follow_the_capability() {
        for e in REGISTRY {
            assert_eq!(
                e.comparator.is_some(),
                e.capability.scores(),
                "{}/{} comparator",
                e.variant,
                e.library
            );
            assert_eq!(
                e.operations.contains(OperationMask::QUERY),
                e.capability.scores(),
                "{}/{} query",
                e.variant,
                e.library
            );
        }
    }

    /// Insert holds of everything, and throughput and the footprint metrics hold
    /// of everything. Nothing in the table is measured over nothing. Latency is
    /// not in the floor: a row that ingests the whole stream in one call has no
    /// per-item region to time, and says so by not claiming the metric.
    #[test]
    fn every_entry_is_at_least_a_timed_insert() {
        for e in REGISTRY {
            assert!(e.operations.contains(OperationMask::INSERT));
            assert!(e.metrics.contains(
                MetricsMask::THROUGHPUT
                    .union(MetricsMask::CPU)
                    .union(MetricsMask::MEMORY)
            ));
        }
    }

    /// Every declared comparator is one `aqpbm-core` actually ships, spelled the
    /// way `--comparator` takes it.
    #[test]
    fn every_declared_comparator_is_one_core_ships() {
        const KNOWN: &[&str] = &[
            "cardinality",
            "membership",
            "frequency",
            "rank-error",
            "relative-value-error",
            "topk",
            "subpop-cardinality",
            "subpop-frequency",
            "subpop-rank-error",
            "subpop-cdf-error",
            "subpop-l1-norm",
            "subpop-l2-norm",
            "subpop-entropy",
            "subpop-sum",
            "keyed-cardinality",
            "keyed-l1-norm",
            "keyed-l2-norm",
            "keyed-entropy",
            "sum-or-count",
            "min",
            "max",
            "rate-or-increase",
            "key-set",
        ];
        for e in REGISTRY {
            if let Some(name) = e.comparator {
                assert!(KNOWN.contains(&name), "{}/{}: {name}", e.variant, e.library);
            }
        }
    }
}
