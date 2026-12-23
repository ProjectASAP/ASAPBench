#!/usr/bin/env bash
# export_atomic_costs.sh — measure ASAPQuery's optimizer grid and emit its
# atomic-cost table (ASAPQuery#524, sketch-bench#30).
#
# Loops exactly the param grid ASAPQuery's asap-planner-rs/src/optimizer/
# constants.rs sweeps (CMS_DEPTHS x CMS_WIDTHS, HLL_PRECISIONS, KLL_KS), two
# `sketch-bench run` invocations per grid point (cost, then accuracy — see `point`
# below for why they can't be one), against the specific (algorithm, impl)
# pair each ASAPQuery accumulator actually deploys — not just any "asap_sketchlib" row
# for the algorithm:
#   - count-min-sketch-fastpath-vector2d: asap_sketchlib's `CountMinSketch` is a type alias
#     for `CountMin<Vector2D<f64>, FastPath>` (message_pack_format/portable/
#     countminsketch.rs), which is what count_min_sketch_accumulator.rs wraps.
#   - hyperloglog: hll_accumulator.rs builds `HllSketch::new(HllVariant::Regular, _)`,
#     matching the "asap_sketchlib" row's `HyperLogLog<Classic>` (not `hyperloglog-hip`).
#   - kll-percall: datasketches_kll_accumulator.rs calls `.quantile()` per
#     query, matching "kll-percall" (not "kll-cumulative-distribution", which builds a CDF in
#     `prepare`).
# Hydra (subpopulation) families and CMS-with-heap are out of scope: greedy's
# cost functions don't consume per-param subpopulation costs yet (#525), and
# CountMinSketchWithHeap's memory is an analytic bound in ASAPQuery, not a
# sketch-bench lookup (#524) — sketch-bench has no wrapper for it at all.
#
# Usage:
#   scripts/studies/export_atomic_costs.sh                              # asapbench from $ASAPBENCH, else PATH
#   scripts/studies/export_atomic_costs.sh --asapbench <path>         # this asapbench
#   RUNS=10 KLL_KS="200 500 800" scripts/studies/export_atomic_costs.sh  # other parameters
#
# Parameters, set as environment variables (default):
#   CMS_DEPTHS           rows of the Count-Min configurations, space-separated (3 5)
#   CMS_WIDTHS           their columns (512 1024 2048)
#   HLL_PRECISIONS       lg_k of the HyperLogLog configurations (12 14)
#   KLL_KS               k of the KLL configurations (200 500)
#   RUNS                 measured runs of each cost run (5)
#   WARMUP               discarded runs before them (3)
#   CPU_WARMUP_SECONDS   seconds of CPU load before the first run (10)
#   SIZE                 items per run (1000000)
#   CARDINALITY          distinct keys (100000)
#   SEED                 seed of the data (42)
#   MERGE_SHARDS         sketches merged into one (16)
#   OUT_DIR              output directory (out)
# The default configurations are the grid of ASAPQuery's constants.rs.
# Results made with other values cannot be compared with results made with the defaults.
#
# Output: out/atomic_costs.json (the flat AtomicCostTable ASAPQuery loads),
# plus out/atomic_costs_grid.jsonl (the flattened MergedRecord rows, kept for
# provenance / re-deriving the table without re-running the benchmark) and
# out/atomic_costs_raw.jsonl (the un-flattened Records `flatten` folds into
# it — see below for why there are two passes per grid point), and
# out/atomic_costs_parameters.json (the parameters used).

set -euo pipefail

asapbench=${ASAPBENCH:-asapbench}
if [[ "${1:-}" == "--asapbench" ]]; then
    asapbench=$2
    shift 2
fi
command -v "$asapbench" >/dev/null || { echo "no $asapbench on PATH; give --asapbench or set ASAPBENCH" >&2; exit 1; }
BINARY=$(command -v "$asapbench")

source "$(dirname "${BASH_SOURCE[0]}")/write_parameters.sh"

: "${RUNS:=5}"
: "${WARMUP:=3}"
: "${CPU_WARMUP_SECONDS:=10}"
: "${SIZE:=1000000}"
: "${CARDINALITY:=100000}"
: "${SEED:=42}"
# > MIN_MERGE_SHARDS(2): several folds dilute per-call timer overhead/noise,
# which single-fold runs are dominated by at this operation's sub-ms scale.
: "${MERGE_SHARDS:=16}"

# Mirrors ASAPQuery's asap-planner-rs/src/optimizer/constants.rs grid — kept
# under these names so a diff against that file is a direct name-for-name
# comparison instead of a guess at which literal means what.
: "${CMS_DEPTHS:=3 5}"
: "${CMS_WIDTHS:=512 1024 2048}"
: "${HLL_PRECISIONS:=12 14}"
: "${KLL_KS:=200 500}"
: "${OUT_DIR:=out}"

RAW_JSONL="$OUT_DIR/atomic_costs_raw.jsonl"
GRID_JSONL="$OUT_DIR/atomic_costs_grid.jsonl"
TABLE_JSON="$OUT_DIR/atomic_costs.json"
mkdir -p "$OUT_DIR"
rm -f "$RAW_JSONL" "$GRID_JSONL"
write_parameters CMS_DEPTHS CMS_WIDTHS HLL_PRECISIONS \
    KLL_KS RUNS WARMUP CPU_WARMUP_SECONDS SIZE CARDINALITY SEED MERGE_SHARDS \
    > "$OUT_DIR/atomic_costs_parameters.json"

# Two invocations, not one: `--metrics` is crossed with every named
# `--operations`, and accuracy only applies to `query` — asking for it
# alongside insert/merge throughput in one invocation is refused by name
# ("nothing measures the accuracy of insert"), unconditionally, regardless of
# comparator. Both write raw (non-`--flat`) records to the same file; `flatten`
# below folds the two passes of one grid point back into one row.
#
# Cost first, accuracy second — order matters. `BenchReport::from_runs` sets
# every square's own wall_time_ms/cpu_time_ms, not just the metric asked for,
# and `flatten_record` keeps the first value of each shared field. Cost must
# be first, since query_cpu_secs pairs those timings with query's throughput
# samples (`atomic_costs.rs`); the accuracy pass's single-sample timing would
# skip the row ("query rate/elapsed/cpu_time sample counts disagree").
# Accuracy scores one run (`aqpbm_core::runs_for`), and warm-ups don't change
# it, so that pass runs once with none.
point() {
    local algorithm=$1 config=$2 comparator=$3
    echo "  $algorithm ($config)" >&2
    local data=(--dataset uniform --size "$SIZE" --cardinality "$CARDINALITY"
        --dtype i64 --seed "$SEED" --output "$RAW_JSONL")
    "$BINARY" sketch-bench run \
        --variant "$algorithm" \
        --library asap_sketchlib \
        --config "$config" \
        --operations insert,query,merge \
        --metrics throughput,cpu,memory \
        --merge-shards "$MERGE_SHARDS" \
        --runs "$RUNS" \
        --warmup-runs "$WARMUP" \
        --cpu-warmup-seconds "$CPU_WARMUP_SECONDS" \
        "${data[@]}"
    "$BINARY" sketch-bench run \
        --variant "$algorithm" \
        --library asap_sketchlib \
        --config "$config" \
        --operations query \
        --metrics accuracy \
        --comparator "$comparator" \
        --runs 1 \
        --warmup-runs 0 \
        "${data[@]}"
}

echo "==> count-min-sketch-fastpath-vector2d (CMS_DEPTHS x CMS_WIDTHS)" >&2
for depth in $CMS_DEPTHS; do
    for width in $CMS_WIDTHS; do
        point count-min-sketch-fastpath-vector2d "rows=$depth cols=$width" frequency
    done
done

echo "==> hyperloglog (HLL_PRECISIONS)" >&2
for lg_k in $HLL_PRECISIONS; do
    point hyperloglog "lg_k=$lg_k" cardinality
done

echo "==> kll-percall (KLL_KS)" >&2
for k in $KLL_KS; do
    point kll-percall "k=$k" rank-error
done

echo "==> Flattening cost + accuracy passes into one row per grid point..." >&2
"$BINARY" sketch-bench flatten "$RAW_JSONL" --output "$GRID_JSONL"

echo "==> Reducing to atomic-cost table..." >&2
# Each row names its accuracy: the metric the saturation study records for
# the variant (scripts/studies/study_saturation.py SKETCHES). A skipped row is a
# failed measurement; fail rather than publish a short table.
summary=$("$BINARY" sketch-bench atomic-costs "$GRID_JSONL" --output "$TABLE_JSON" \
    --accuracy-metric count-min-sketch-fastpath-vector2d=are_top100 \
    --accuracy-metric hyperloglog=relative_error \
    --accuracy-metric kll-percall=mean_rank_err \
    2>&1 | tee /dev/stderr | tail -n 1)
if [[ "$summary" != *", 0 skipped" ]]; then
    echo "ERROR: atomic-costs skipped rows; see the reasons above." >&2
    exit 1
fi

echo "" >&2
echo "Done. $TABLE_JSON" >&2
