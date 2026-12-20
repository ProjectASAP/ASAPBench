//! Construction parameters: the open variant axis ([`ParamSet`]) and one
//! vocabulary per sketch algorithm. One struct is one **algorithm** — a variant
//! needing a different knob is a different algorithm.

use aqpbm_core::DataGenError;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

/// Is `variant` the algorithm `algorithm`, or one of its variants?
/// A variant is the algorithm name, a `-`, then its own name — and that `-` is
/// what keeps `count-sketch` out of the `count-min-sketch` algorithm, and `topk-count-min-sketch` out too.
pub fn in_algorithm(variant: &str, algorithm: &str) -> bool {
    variant == algorithm
        || variant
            .strip_prefix(algorithm)
            .is_some_and(|rest| rest.starts_with('-'))
}

pub const RENAMED_VARIANTS: &[(&str, &str)] = &[
    ("cms", "count-min-sketch"),
    ("cms-heap", "count-min-sketch-heap"),
    ("count-min-space-saving", "count-min-sketch-space-saving"),
    ("count-min-fold", "count-min-sketch-fold"),
    ("count-min-hll", "count-min-sketch-hyperloglog"),
    ("countsketch", "count-sketch"),
    ("countsketch-heap", "count-sketch-heap"),
    ("hll", "hyperloglog"),
    ("dd", "ddsketch"),
    ("hydra-cms", "hydra-count-min-sketch"),
    ("hydra-cs", "hydra-count-sketch"),
    ("hydra-hll", "hydra-hyperloglog"),
    ("bloom", "bloom-filter"),
    ("elastic", "elastic-sketch"),
    ("coco", "cocosketch"),
    ("nitro", "nitrosketch"),
    (
        "cms-fastpath-fixedmatrix",
        "count-min-sketch-fastpath-fixedmatrix",
    ),
    (
        "cms-fastpath-vector2d",
        "count-min-sketch-fastpath-vector2d",
    ),
    (
        "cms-regularpath-vector2d",
        "count-min-sketch-regularpath-vector2d",
    ),
    (
        "cms-fastpath-fixedmatrix-32k-parallel",
        "count-min-sketch-fastpath-fixedmatrix-32k-parallel",
    ),
    (
        "cms-heap-fastpath-vector2d",
        "count-min-sketch-heap-fastpath-vector2d",
    ),
    (
        "cms-heap-topk-fastpath-vector2d",
        "count-min-sketch-heap-topk-fastpath-vector2d",
    ),
    (
        "cms-heap-regularpath-vector2d",
        "count-min-sketch-heap-regularpath-vector2d",
    ),
    (
        "cms-heap-topk-regularpath-vector2d",
        "count-min-sketch-heap-topk-regularpath-vector2d",
    ),
    (
        "count-min-space-saving-topk",
        "count-min-sketch-space-saving-topk",
    ),
    ("count-min-fold-topk", "count-min-sketch-fold-topk"),
    (
        "countsketch-fastpath-fixedmatrix",
        "count-sketch-fastpath-fixedmatrix",
    ),
    (
        "countsketch-fastpath-vector2d",
        "count-sketch-fastpath-vector2d",
    ),
    (
        "countsketch-regularpath-vector2d",
        "count-sketch-regularpath-vector2d",
    ),
    (
        "countsketch-fastpath-fixedmatrix-32k-parallel",
        "count-sketch-fastpath-fixedmatrix-32k-parallel",
    ),
    (
        "countsketch-heap-topk-fastpath-vector2d",
        "count-sketch-heap-topk-fastpath-vector2d",
    ),
    ("hll-hip", "hyperloglog-hip"),
    ("hll-fastpath-parallel", "hyperloglog-fastpath-parallel"),
    ("hll-ertl", "hyperloglog-ertl"),
    ("kll-cdf", "kll-cumulative-distribution"),
    ("hydra-kll-cdf", "hydra-kll-cumulative-distribution"),
    ("elastic-topk", "elastic-sketch-topk"),
    ("nitro-count-min", "nitrosketch-count-min-sketch"),
    ("nitro-count-sketch", "nitrosketch-count-sketch"),
];

pub fn current_variant_name(name: &str) -> &str {
    RENAMED_VARIANTS
        .iter()
        .find(|(old, _)| *old == name)
        .map_or(name, |(_, new)| new)
}

fn deserialize_variant<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<String, D::Error> {
    let name = String::deserialize(deserializer)?;
    Ok(current_variant_name(&name).to_string())
}

/// Construction parameters for one sketch algorithm. `deny_unknown_fields` on each
/// implementor turns a typo in `--config` into an error naming the offending key.
pub trait SketchParams: Serialize + DeserializeOwned + Clone + std::fmt::Debug {
    /// The algorithm this vocabulary names. Also the variant name of the
    /// algorithm's base row, the one declaring no variant.
    const ALGORITHM: &'static str;

    /// Does the variant named `variant` build from this vocabulary?
    /// The default accepts the algorithm's variants too, since a variant takes
    /// the same knobs. A params type whose name must match exactly overrides this.
    fn owns(variant: &str) -> bool {
        in_algorithm(variant, Self::ALGORITHM)
    }

    /// One representative, buildable config for the algorithm. Lives on the params
    /// type, not a table keyed by variant name, so it cannot drift from what it
    /// configures. Not a sweep — it is the single point acceptance tests build.
    fn canonical() -> Self;
}

/// Variant-tagged parameters, type-erased so the set of variants stays open.
/// Serialises as `{"algorithm": "...", "params": {...}}`, the shape of a record's
/// `sketch_config` field.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ParamSet {
    #[serde(rename = "algorithm", deserialize_with = "deserialize_variant")]
    pub variant: String,
    pub params: serde_json::Value,
}

impl ParamSet {
    /// Erase a typed params value, tagged with the algorithm's base variant.
    /// [`Self::of_variant`] is the version that names a variant.
    pub fn of<P: SketchParams>(p: &P) -> Self {
        Self::of_variant(P::ALGORITHM, p)
    }

    /// Erase a typed params value under a named variant, which must be one
    /// `P` owns. Panics otherwise: a caller naming a variant from another
    /// algorithm has a bug this cannot paper over.
    pub fn of_variant<P: SketchParams>(variant: &str, p: &P) -> Self {
        assert!(
            P::owns(variant),
            "variant '{variant}' does not build from the '{}' vocabulary",
            P::ALGORITHM
        );
        Self {
            variant: variant.to_string(),
            params: serde_json::to_value(p).expect("params -> JSON should not fail"),
        }
    }

    /// Recover the typed value. Fails if this set belongs to another algorithm, or
    /// if the JSON does not match `P` — which is how a misspelled `--config` key
    /// is reported, with serde naming it and listing the valid ones.
    pub fn parse<P: SketchParams>(&self) -> Result<P, DataGenError> {
        if !P::owns(&self.variant) {
            return Err(DataGenError::BadParam(format!(
                "params are for variant '{}', which is not in the '{}' algorithm",
                self.variant,
                P::ALGORITHM
            )));
        }
        serde_json::from_value(self.params.clone())
            .map_err(|e| DataGenError::BadParam(format!("{} params: {e}", self.variant)))
    }

    pub fn variant(&self) -> &str {
        &self.variant
    }

    /// The whole tagged object, for the record's `sketch_config` field.
    pub fn to_json_value(&self) -> serde_json::Value {
        serde_json::to_value(self).expect("ParamSet -> JSON should not fail")
    }

    /// The parameterless point for a variant — what `--config` defaults to. An
    /// impl needing parameters rejects it, naming the field it is missing.
    pub fn empty(variant: &str) -> Self {
        Self {
            variant: variant.to_string(),
            params: serde_json::Value::Object(serde_json::Map::new()),
        }
    }

    pub fn seed(&self) -> Option<u64> {
        self.params.get("seed").and_then(serde_json::Value::as_u64)
    }

    pub fn with_seed(&self, seed: u64) -> ParamSet {
        let mut params = self.params.clone();
        if let serde_json::Value::Object(map) = &mut params {
            map.insert("seed".to_string(), serde_json::Value::from(seed));
        }
        ParamSet {
            variant: self.variant.clone(),
            params,
        }
    }

    /// Parse one `--config` point: `'k1=v1 k2=v2'`, one value per key — a comma
    /// list is an error, since one invocation measures one point. Syntax only:
    /// no variant is named here, so membership is the caller's check.
    pub fn single(variant: &str, spec: &str) -> Result<ParamSet, DataGenError> {
        let axes = parse_axes(spec)?;
        let mut params = serde_json::Map::new();
        for (key, values) in axes {
            if values.len() > 1 {
                return Err(DataGenError::BadParam(format!(
                    "config key '{key}' lists {} values; --config takes one value \
                     per key (a single point). Invoke once per point to measure a series.",
                    values.len()
                )));
            }
            params.insert(key, typed(&values[0]));
        }
        Ok(ParamSet {
            variant: variant.to_string(),
            params: serde_json::Value::Object(params),
        })
    }
}

pub fn seeded_rows() -> Vec<String> {
    crate::registry::REGISTRY
        .iter()
        .filter(|row| row.takes_seed)
        .map(|row| format!("{}/{}", row.variant, row.library))
        .collect()
}

/// `"5"` → number, `"1.1"` → float, `"true"` → bool, else string.
fn typed(raw: &str) -> serde_json::Value {
    if let Ok(i) = raw.parse::<i64>() {
        return serde_json::Value::from(i);
    }
    if let Ok(f) = raw.parse::<f64>() {
        return serde_json::Value::from(f);
    }
    if let Ok(b) = raw.parse::<bool>() {
        return serde_json::Value::from(b);
    }
    serde_json::Value::from(raw)
}

/// Split `'k=v1,v2 k2=v3'` into its axes, keeping their order so the
/// expansion is deterministic.
fn parse_axes(spec: &str) -> Result<Vec<(String, Vec<String>)>, DataGenError> {
    let mut out = Vec::new();
    for tok in spec.split_whitespace() {
        let (key, vals) = tok
            .split_once('=')
            .ok_or_else(|| DataGenError::BadParam(format!("config token missing '=': {tok}")))?;
        let vals: Vec<String> = vals.split(',').map(|s| s.trim().to_string()).collect();
        if vals.is_empty() || vals.iter().any(|v| v.is_empty()) {
            return Err(DataGenError::BadParam(format!(
                "config key '{key}' has an empty value list"
            )));
        }
        out.push((key.trim().to_string(), vals));
    }
    if out.is_empty() {
        return Err(DataGenError::BadParam("config spec was empty".into()));
    }
    Ok(out)
}

#[cfg(test)]
mod param_set_tests {
    use super::*;

    /// Algorithms declared right here, so these tests exercise the open axis
    /// without `aqpbm-core` knowing any real algorithm. That the axis can be
    /// exercised this way *is* the property under test.
    #[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct FakeParams {
        rows: usize,
        cols: usize,
    }

    impl SketchParams for FakeParams {
        const ALGORITHM: &'static str = "fake";
        fn canonical() -> Self {
            FakeParams {
                rows: 5,
                cols: 2048,
            }
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct OtherParams {
        lg_k: u8,
    }

    impl SketchParams for OtherParams {
        const ALGORITHM: &'static str = "other";
        fn canonical() -> Self {
            OtherParams { lg_k: 14 }
        }
    }

    /// A float-valued axis, so the untyped hop is tested against the one
    /// scalar kind `typed` can silently round to the wrong thing.
    #[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct FloatParams {
        alpha: f64,
    }

    impl SketchParams for FloatParams {
        const ALGORITHM: &'static str = "float";
        fn canonical() -> Self {
            FloatParams { alpha: 0.01 }
        }
    }

    /// The rule that decides whether an algorithm builds from a given
    /// vocabulary. The `-` matters: without it `count-sketch` would answer to
    /// the `count-min-sketch` vocabulary and a `count-min-sketch` config would be accepted by a
    /// CountSketch row.
    #[test]
    fn an_algorithm_covers_its_variants_and_nothing_else() {
        assert!(in_algorithm("count-min-sketch", "count-min-sketch"));
        assert!(in_algorithm(
            "count-min-sketch-fastpath-vector2d",
            "count-min-sketch"
        ));
        assert!(!in_algorithm("count-sketch", "count-min-sketch"));
        assert!(!in_algorithm("topk-count-min-sketch", "count-min-sketch"));
        assert!(!in_algorithm("count-min-sketchx", "count-min-sketch"));
        assert!(!in_algorithm("count-min", "count-min-sketch"));
    }

    /// A variant keeps its own name in the record while parsing through the
    /// algorithm's vocabulary — the property that lets one params type serve every
    /// variant without the record losing which one ran.
    #[test]
    fn a_variant_parses_through_its_algorithm_vocabulary() {
        let p = ParamSet::of_variant("fake-fastpath", &FakeParams::canonical());
        assert_eq!(p.variant(), "fake-fastpath");
        assert_eq!(p.parse::<FakeParams>().unwrap(), FakeParams::canonical());
    }

    #[test]
    #[should_panic(expected = "does not build from")]
    fn naming_a_variant_from_another_algorithm_panics() {
        ParamSet::of_variant("other-hip", &FakeParams::canonical());
    }

    #[test]
    fn single_parses_one_point() {
        let p = ParamSet::single("fake", "rows=5 cols=2048").unwrap();
        assert_eq!(
            p.parse::<FakeParams>().unwrap(),
            FakeParams {
                rows: 5,
                cols: 2048
            }
        );
    }

    #[test]
    fn single_rejects_a_multi_value_axis() {
        // A comma list is a series, which is the caller's job, not this
        // parser's: one invocation, one point.
        let err = ParamSet::single("fake", "rows=3,5 cols=1024")
            .unwrap_err()
            .to_string();
        assert!(err.contains("rows"), "{err}");
    }

    #[test]
    fn single_defers_key_checking_to_parse() {
        // `single` knows no algorithm, so a misspelled key survives and is
        // caught by serde against the struct that defines the fields.
        let p = ParamSet::single("fake", "rows=5 colz=1024").unwrap();
        let err = p.parse::<FakeParams>().unwrap_err().to_string();
        assert!(err.contains("colz"), "{err}");
    }

    #[test]
    fn single_defers_type_checking_to_parse() {
        let p = ParamSet::single("other", "lg_k=huge").unwrap();
        assert!(p.parse::<OtherParams>().is_err());
    }

    #[test]
    fn single_floats_survive_the_untyped_hop() {
        let p = ParamSet::single("float", "alpha=0.01").unwrap();
        assert!((p.parse::<FloatParams>().unwrap().alpha - 0.01).abs() < 1e-12);
    }

    #[test]
    fn single_rejects_malformed_specs() {
        assert!(ParamSet::single("fake", "rows").is_err());
        assert!(ParamSet::single("fake", "rows=").is_err());
        assert!(ParamSet::single("fake", "").is_err());
    }

    #[test]
    fn empty_is_a_parameterless_point() {
        let p = ParamSet::empty("fake");
        assert_eq!(p.variant(), "fake");
        // A params struct with required fields rejects it, naming a field.
        assert!(p.parse::<FakeParams>().is_err());
    }

    #[test]
    fn serialises_to_the_documented_bytes() {
        // Pinned exactly, so a future representation change cannot silently
        // alter the record shape the way the enum -> Value move altered key
        // order. Asserting only field *values* would not have caught that.
        let p = ParamSet::of(&FakeParams {
            rows: 5,
            cols: 2048,
        });
        assert_eq!(
            serde_json::to_string(&p).unwrap(),
            r#"{"algorithm":"fake","params":{"cols":2048,"rows":5}}"#
        );
    }

    #[test]
    fn roundtrips_through_json() {
        let p = ParamSet::of(&OtherParams { lg_k: 14 });
        let back: ParamSet = serde_json::from_str(&serde_json::to_string(&p).unwrap()).unwrap();
        assert_eq!(p, back);
        assert_eq!(back.parse::<OtherParams>().unwrap().lg_k, 14);
    }

    #[test]
    fn parsing_as_the_wrong_algorithm_fails() {
        let p = ParamSet::of(&OtherParams { lg_k: 14 });
        let err = p.parse::<FakeParams>().unwrap_err().to_string();
        assert!(err.contains("other") && err.contains("fake"), "{err}");
    }

    #[test]
    fn unknown_keys_are_rejected_by_name() {
        // `deny_unknown_fields` is what names the offending key.
        let p = ParamSet {
            variant: "fake".into(),
            params: serde_json::json!({"rows": 5, "colz": 2048}),
        };
        let err = p.parse::<FakeParams>().unwrap_err().to_string();
        assert!(err.contains("colz"), "error should name the bad key: {err}");
    }
}

macro_rules! sketch_params {
    ($ty:ident, $algorithm:literal, $canonical:expr) => {
        impl SketchParams for $ty {
            const ALGORITHM: &'static str = $algorithm;
            fn canonical() -> Self {
                $canonical
            }
        }
    };
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HllParams {
    pub lg_k: u8,
}
// 14 and not some smaller default: it is the one precision every row in the
// algorithm can build at. `asap_sketchlib` puts the register count in a storage
// type and ships three of them, so its rows exist at 12, 14 and 16 only, and a
// canonical point outside that set would be one no `asap_sketchlib` row could take.
sketch_params!(HllParams, "hyperloglog", HllParams { lg_k: 14 });

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KllParams {
    pub k: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed: Option<u64>,
}
sketch_params!(KllParams, "kll", KllParams { k: 100, seed: None });

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DdParams {
    pub alpha: f64,
}
sketch_params!(DdParams, "ddsketch", DdParams { alpha: 0.01 });

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CmsParams {
    pub rows: usize,
    pub cols: usize,
}
impl SketchParams for CmsParams {
    const ALGORITHM: &'static str = "count-min-sketch";
    fn owns(variant: &str) -> bool {
        in_algorithm(variant, Self::ALGORITHM)
            && !in_algorithm(variant, "count-min-sketch-space-saving")
            && !in_algorithm(variant, "count-min-sketch-fold")
            && !in_algorithm(variant, "count-min-sketch-hyperloglog")
            && !in_algorithm(variant, "count-min-sketch-heap")
    }
    fn canonical() -> Self {
        CmsParams {
            rows: 3,
            cols: 1024,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CmsHeapParams {
    pub rows: usize,
    pub cols: usize,
    /// The heap's capacity. Absent means `topk_k`. A larger heap still
    /// answers its heaviest `topk_k`; fewer than `topk_k` is refused at build.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub heap: Option<usize>,
    /// The `k` a top-k query answers and is graded at. Absent means
    /// `TOPK_K` (`wrappers::cms_heap::sketchlib`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topk_k: Option<usize>,
}
sketch_params!(
    CmsHeapParams,
    "count-min-sketch-heap",
    CmsHeapParams {
        rows: 3,
        cols: 1024,
        heap: None,
        topk_k: None
    }
);

/// CountSketch + heap: CountSketch's knobs plus the heap's capacity, as
/// [`CmsHeapParams`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CsHeapParams {
    pub rows: usize,
    pub cols: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub heap: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topk_k: Option<usize>,
}
sketch_params!(
    CsHeapParams,
    "count-sketch-heap",
    CsHeapParams {
        rows: 3,
        cols: 1024,
        heap: None,
        topk_k: None
    }
);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CountSketchParams {
    pub rows: usize,
    pub cols: usize,
}
impl SketchParams for CountSketchParams {
    const ALGORITHM: &'static str = "count-sketch";
    /// Not `count-sketch-heap-*`: those take [`CsHeapParams`].
    fn owns(variant: &str) -> bool {
        in_algorithm(variant, Self::ALGORITHM)
            && !in_algorithm(variant, "count-sketch-heap")
            && !in_algorithm(variant, "count-sketch-space-saving")
            && !in_algorithm(variant, "count-sketch-fold")
            && !in_algorithm(variant, "count-sketch-l2-norm")
    }
    fn canonical() -> Self {
        CountSketchParams {
            rows: 3,
            cols: 1024,
        }
    }
}

// ---------- Hydra, one algorithm per cell type ----------
// The cell type is on the algorithm axis because each cell answers a different
// statistic under a different comparator, and each keeps `deny_unknown_fields`.

/// Hydra over Count-Min cells: `rows` / `cols` size the outer grid a
/// subpopulation key hashes into, `cell_rows` / `cell_cols` the counter array
/// inside each cell. Memory is their product, so the two pairs are not alike.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HydraCmsParams {
    pub rows: usize,
    pub cols: usize,
    pub cell_rows: usize,
    pub cell_cols: usize,
}
sketch_params!(
    HydraCmsParams,
    "hydra-count-min-sketch",
    HydraCmsParams {
        rows: 3,
        cols: 128,
        cell_rows: 3,
        cell_cols: 512
    }
);

/// Hydra over Count Sketch cells: `rows` / `cols` size the outer grid a
/// subpopulation key hashes into, `cell_rows` / `cell_cols` the counter array
/// inside each cell. Memory is their product, so the two pairs are not alike.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HydraCsParams {
    pub rows: usize,
    pub cols: usize,
    pub cell_rows: usize,
    pub cell_cols: usize,
}
sketch_params!(
    HydraCsParams,
    "hydra-count-sketch",
    HydraCsParams {
        rows: 3,
        cols: 128,
        cell_rows: 3,
        cell_cols: 512
    }
);

/// Hydra over HyperLogLog cells: the grid shape and nothing else. The library
/// fixes the cell at `HyperLogLogP14` — 2^14 one-byte registers — so a `lg_k`
/// here would be a knob the row reads and cannot act on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HydraHllParams {
    pub rows: usize,
    pub cols: usize,
}
sketch_params!(
    HydraHllParams,
    "hydra-hyperloglog",
    HydraHllParams { rows: 3, cols: 128 }
);

/// Hydra over UnivMon cells: the grid shape plus the four knobs one UnivMon
/// takes, `cell_`-prefixed for the reason the Count-Min row prefixes its own —
/// they size the structure inside a cell, and reading them as grid dimensions
/// would understate the footprint by the grid area.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HydraUnivmonParams {
    pub rows: usize,
    pub cols: usize,
    pub cell_heap_size: usize,
    pub cell_sketch_row: usize,
    pub cell_sketch_col: usize,
    pub cell_layer_size: usize,
}
sketch_params!(
    HydraUnivmonParams,
    "hydra-univmon",
    HydraUnivmonParams {
        rows: 2,
        cols: 8,
        cell_heap_size: 1000,
        cell_sketch_row: 5,
        cell_sketch_col: 2048,
        cell_layer_size: 8
    }
);

/// Hydra over KLL cells: the grid shape plus the cell's accuracy parameter.
///
/// `cell_k` is the KLL `k`, named with the `cell_` prefix the Count-Min row
/// uses for the same reason: it sizes the structure inside a cell, and reading
/// it as a grid dimension would understate the footprint by the grid area.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HydraKllParams {
    pub rows: usize,
    pub cols: usize,
    pub cell_k: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed: Option<u64>,
}
sketch_params!(
    HydraKllParams,
    "hydra-kll",
    HydraKllParams {
        rows: 3,
        cols: 128,
        cell_k: 200,
        seed: None
    }
);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UnivMonParams {
    pub heap_size: usize,
    pub sketch_row: usize,
    pub sketch_col: usize,
    pub layer_size: usize,
}
impl SketchParams for UnivMonParams {
    const ALGORITHM: &'static str = "univmon";
    fn owns(variant: &str) -> bool {
        in_algorithm(variant, Self::ALGORITHM)
            && !in_algorithm(variant, "univmon-two-tier")
            && !in_algorithm(variant, "univmon-q")
    }
    fn canonical() -> Self {
        UnivMonParams {
            heap_size: 1000,
            sketch_row: 5,
            sketch_col: 2048,
            layer_size: 8,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KmvParams {
    pub k: usize,
}
sketch_params!(KmvParams, "kmv", KmvParams { k: 1024 });

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BloomParams {
    pub rows: usize,
    pub cols: usize,
}
sketch_params!(
    BloomParams,
    "bloom-filter",
    BloomParams {
        rows: 7,
        cols: 65536
    }
);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpaceSavingParams {
    pub capacity: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topk_k: Option<usize>,
}
sketch_params!(
    SpaceSavingParams,
    "space-saving",
    SpaceSavingParams {
        capacity: 1024,
        topk_k: None
    }
);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CountMinSpaceSavingParams {
    pub rows: usize,
    pub cols: usize,
    pub capacity: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topk_k: Option<usize>,
}
sketch_params!(
    CountMinSpaceSavingParams,
    "count-min-sketch-space-saving",
    CountMinSpaceSavingParams {
        rows: 3,
        cols: 1024,
        capacity: 1024,
        topk_k: None
    }
);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CountSketchSpaceSavingParams {
    pub rows: usize,
    pub cols: usize,
    pub capacity: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topk_k: Option<usize>,
}
sketch_params!(
    CountSketchSpaceSavingParams,
    "count-sketch-space-saving",
    CountSketchSpaceSavingParams {
        rows: 3,
        cols: 1024,
        capacity: 1024,
        topk_k: None
    }
);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CountMinFoldParams {
    pub rows: usize,
    pub full_cols: usize,
    pub fold_level: u32,
    pub heap_size: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topk_k: Option<usize>,
}
sketch_params!(
    CountMinFoldParams,
    "count-min-sketch-fold",
    CountMinFoldParams {
        rows: 3,
        full_cols: 4096,
        fold_level: 2,
        heap_size: 32,
        topk_k: None
    }
);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CountSketchFoldParams {
    pub rows: usize,
    pub full_cols: usize,
    pub fold_level: u32,
    pub heap_size: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topk_k: Option<usize>,
}
sketch_params!(
    CountSketchFoldParams,
    "count-sketch-fold",
    CountSketchFoldParams {
        rows: 3,
        full_cols: 4096,
        fold_level: 2,
        heap_size: 32,
        topk_k: None
    }
);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ElasticParams {
    pub heavy_buckets: usize,
    pub light_rows: usize,
    pub light_cols: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topk_k: Option<usize>,
}
sketch_params!(
    ElasticParams,
    "elastic-sketch",
    ElasticParams {
        heavy_buckets: 1024,
        light_rows: 3,
        light_cols: 1024,
        topk_k: None
    }
);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CocoParams {
    pub rows: usize,
    pub cols: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed: Option<u64>,
}
sketch_params!(
    CocoParams,
    "cocosketch",
    CocoParams {
        rows: 2,
        cols: 1024,
        seed: None
    }
);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CountSketchL2NormParams {
    pub rows: usize,
    pub cols: usize,
}
sketch_params!(
    CountSketchL2NormParams,
    "count-sketch-l2-norm",
    CountSketchL2NormParams {
        rows: 3,
        cols: 1024
    }
);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CountMinHllParams {
    pub rows: usize,
    pub cols: usize,
    pub precision: u32,
}
sketch_params!(
    CountMinHllParams,
    "count-min-sketch-hyperloglog",
    CountMinHllParams {
        rows: 3,
        cols: 128,
        precision: 8
    }
);

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UniformSamplingParams {
    pub sample_rate: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed: Option<u64>,
}
sketch_params!(
    UniformSamplingParams,
    "uniform-sampling",
    UniformSamplingParams {
        sample_rate: 0.01,
        seed: None
    }
);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UnivMonTwoTierParams {
    pub heap_size: usize,
    pub elephant_layers: usize,
    pub elephant_rows: usize,
    pub elephant_cols: usize,
    pub mouse_rows: usize,
    pub mouse_cols: usize,
    pub layers: usize,
}
sketch_params!(
    UnivMonTwoTierParams,
    "univmon-two-tier",
    UnivMonTwoTierParams {
        heap_size: 1000,
        elephant_layers: 8,
        elephant_rows: 3,
        elephant_cols: 2048,
        mouse_rows: 3,
        mouse_cols: 512,
        layers: 16
    }
);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UnivMonQParams {
    pub layers: usize,
    pub top_layer_cols: usize,
    pub cols_halving_period: u8,
    pub rows: usize,
    pub counter_bits: u8,
    pub heap_size: usize,
    pub ordered_samples: usize,
    pub seed_index: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topk_k: Option<usize>,
}
sketch_params!(
    UnivMonQParams,
    "univmon-q",
    UnivMonQParams {
        layers: 10,
        top_layer_cols: 4096,
        cols_halving_period: 0,
        rows: 5,
        counter_bits: 32,
        heap_size: 1024,
        ordered_samples: 1024,
        seed_index: 5,
        topk_k: None
    }
);

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NitroParams {
    pub sample_rate: f64,
    pub rows: usize,
    pub cols: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed: Option<u64>,
}
sketch_params!(
    NitroParams,
    "nitrosketch",
    NitroParams {
        sample_rate: 0.1,
        rows: 3,
        cols: 1024,
        seed: None
    }
);

/// The exact accumulators have no knobs; an empty vocabulary still refuses a
/// stray `--config` key by name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExactParams {}
sketch_params!(ExactParams, "exact", ExactParams {});

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serialises_to_the_documented_bytes() {
        // Pinned exactly, so a representation change cannot silently alter the
        // record shape. Not a copy of core's same-named test: that one pins a
        // synthetic type, these are the bytes a real algorithm writes.
        let p = ParamSet::of(&CmsParams {
            rows: 5,
            cols: 2048,
        });
        assert_eq!(
            serde_json::to_string(&p).unwrap(),
            r#"{"algorithm":"count-min-sketch","params":{"cols":2048,"rows":5}}"#
        );
    }

    #[test]
    fn records_written_before_the_open_representation_still_parse() {
        // Declaration order, as the closed enum emitted it.
        for (json, variant) in [
            (
                r#"{"algorithm":"cms","params":{"rows":5,"cols":2048}}"#,
                "count-min-sketch",
            ),
            (r#"{"algorithm":"hll","params":{"lg_k":14}}"#, "hyperloglog"),
            (
                r#"{"algorithm":"countsketch","params":{"rows":3,"cols":4096}}"#,
                "count-sketch",
            ),
            (
                r#"{"algorithm":"univmon","params":{"layers":8,"max_stream":256}}"#,
                "univmon",
            ),
        ] {
            let p: ParamSet = serde_json::from_str(json).unwrap();
            assert_eq!(p.variant(), variant);
        }
        let cms: ParamSet =
            serde_json::from_str(r#"{"algorithm":"cms","params":{"rows":5,"cols":2048}}"#).unwrap();
        assert_eq!(
            cms.parse::<CmsParams>().unwrap(),
            CmsParams {
                rows: 5,
                cols: 2048
            }
        );
    }

    #[test]
    fn every_algorithm_ships_a_canonical_config_that_roundtrips() {
        // The canonical config is one buildable point per algorithm — the
        // item-type acceptance tests take it as a valid config per impl. It must
        // erase to a `ParamSet` of its own algorithm and parse back unchanged.
        fn check<P: SketchParams + PartialEq + std::fmt::Debug>() {
            let p = P::canonical();
            let set = ParamSet::of(&p);
            assert_eq!(set.variant(), P::ALGORITHM);
            assert_eq!(set.parse::<P>().unwrap(), p);
        }
        check::<HllParams>();
        check::<KllParams>();
        check::<DdParams>();
        check::<CmsParams>();
        check::<CountSketchParams>();
        check::<CmsHeapParams>();
        check::<CsHeapParams>();
        check::<HydraCmsParams>();
        check::<HydraCsParams>();
        check::<HydraHllParams>();
        check::<HydraKllParams>();
        check::<HydraUnivmonParams>();
        check::<UnivMonParams>();
        check::<KmvParams>();
        check::<BloomParams>();
        check::<ElasticParams>();
        check::<CocoParams>();
        check::<CountSketchL2NormParams>();
        check::<CountMinHllParams>();
        check::<UniformSamplingParams>();
        check::<UnivMonTwoTierParams>();
        check::<UnivMonQParams>();
        check::<NitroParams>();
        check::<SpaceSavingParams>();
        check::<CountMinSpaceSavingParams>();
        check::<CountSketchSpaceSavingParams>();
        check::<CountMinFoldParams>();
        check::<CountSketchFoldParams>();
    }

    /// Which variant names each vocabulary answers to. Pinned per algorithm
    /// rather than trusted to the prefix rule, because the failure it guards
    /// against is silent: a params type that accidentally owned a neighbouring
    /// algorithm's names would accept that algorithm's config and build at it.
    #[test]
    fn each_algorithm_owns_its_variants_and_no_neighbours() {
        assert!(CmsParams::owns("count-min-sketch"));
        assert!(CmsParams::owns("count-min-sketch-fastpath-vector2d"));
        assert!(CmsParams::owns("count-min-sketch-regularpath-vector2d"));
        assert!(!CmsParams::owns("count-sketch"));
        assert!(!CmsParams::owns("topk-cms"));
        assert!(!CmsParams::owns("hydra-count-min-sketch"));
        assert!(!CmsParams::owns("count-min-sketch-heap"));

        assert!(CountSketchParams::owns("count-sketch-fastpath-vector2d"));
        assert!(!CountSketchParams::owns("count-min-sketch"));
        assert!(UnivMonParams::owns("univmon-l2-norm"));
        assert!(!UnivMonParams::owns("univmon-two-tier-l2-norm"));
        assert!(!UnivMonParams::owns("univmon-q-quantile"));
        assert!(!CountSketchParams::owns(
            "count-sketch-heap-topk-fastpath-vector2d"
        ));
        assert!(CsHeapParams::owns(
            "count-sketch-heap-topk-fastpath-vector2d"
        ));
        assert!(!CsHeapParams::owns("count-sketch-fastpath-vector2d"));

        assert!(HllParams::owns("hyperloglog"));
        assert!(HllParams::owns("hyperloglog-hip"));
        assert!(!HllParams::owns("hydra-hyperloglog"));

        assert!(KllParams::owns("kll-percall"));
        assert!(KllParams::owns("kll-cumulative-distribution"));
        assert!(!KllParams::owns("hydra-kll"));

        assert!(DdParams::owns("ddsketch"));
        assert!(!DdParams::owns("kll"));

        // The three Hydra cell types take different knobs, so they are three
        // algorithms and none of them owns another's name.
        assert!(HydraCmsParams::owns("hydra-count-min-sketch"));
        assert!(!HydraCmsParams::owns("hydra-hyperloglog"));
        assert!(!HydraCmsParams::owns("hydra-count-sketch"));
        assert!(HydraCsParams::owns("hydra-count-sketch"));
        assert!(HydraUnivmonParams::owns("hydra-univmon"));
        assert!(HydraUnivmonParams::owns("hydra-univmon-entropy"));
        assert!(!HydraUnivmonParams::owns("univmon"));
        assert!(!UnivMonParams::owns("hydra-univmon"));
        assert!(!HydraHllParams::owns("hydra-kll"));

        assert!(UnivMonParams::owns("univmon-cardinality"));
        assert!(UnivMonParams::owns("univmon-l1-norm"));
        assert!(UnivMonParams::owns("univmon-l2-norm"));
        assert!(UnivMonParams::owns("univmon-entropy"));
        assert!(!UnivMonParams::owns("count-min-sketch"));
    }
}
