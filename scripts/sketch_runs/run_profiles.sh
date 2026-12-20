#!/usr/bin/env bash
# run_profiles.sh — CPU-accuracy and memory-accuracy profiles
#
# Runs the four sketch families (hyperloglog, kll, count-min-sketch, count-sketch) from
# asap_sketchlib across two workloads (zipf, uniform), each at the three
# configs in grid() below. Each config is run twice: insert throughput,
# CPU and memory, then query accuracy (approxbench crosses operations with
# metrics, and insert has no accuracy). Emits one JSONL file per
# (algorithm, workload) in output/profiles/, plus a combined all.jsonl.
#
# Usage:
#   scripts/sketch_runs/run_profiles.sh                          # approxbench from $APPROXBENCH, else PATH
#   scripts/sketch_runs/run_profiles.sh --approxbench <path>     # this approxbench
#   ALGORITHMS="hyperloglog kll" scripts/sketch_runs/run_profiles.sh  # subset of algorithms
#
# ── Key JSONL fields for analysis ──────────────────────────────
# Identity:
#   .sketch                            algorithm name
#   .impl                              impl name
#   .sketch_config.params              config (lg_k / k / rows+cols / …)
#   .workload.synthetic.description    the generated data (distribution in column_spec)
#
# Memory (for memory-accuracy curve):
#   .bench.memory_bytes                sketch's own declared footprint (bytes)
#                                      ← most reliable; tied directly to params
#   .bench.heap_allocated_kb           jemalloc in-use at run-end (KB)
#                                      ← actual heap; includes allocator overhead
#   .bench.rss_peak_kb                 process RSS HWM (KB)
#                                      ← noisy across configs (process-wide HWM
#                                         only grows); use heap_allocated_kb instead
#
# CPU (for cpu-accuracy curve):
#   .bench.cpu_time_ms.user_ms.mean    CPU user time (ms, mean over runs)
#   .bench.cpu_time_ms.user_ms.ci95    [lo, hi] 95% CI — only under
#                                      `--repeat-experiment N`, N >= 2. This script
#                                      does not pass it, so expect it absent.
#   .bench.cpu_time_ms.sys_ms.mean     CPU sys time (ms)
#   .bench.wall_time_ms.mean           wall clock time (ms)
#
# Accuracy:
#   HLL:           .bench.accuracy.relative_error
#   KLL:           .bench.accuracy.mean_rank_err, .bench.accuracy.max_rank_err
#   CMS/CS (freq): .bench.accuracy.are_top10 / are_top100  (per-top-k error;
#                  are_all == the legacy relative_error_mean, dominated by
#                  count-1 keys — compare against the `null` impl, which is 1.0)
#                  .bench.accuracy.relative_error_p99
#                  .bench.accuracy.l1_err
#
# Notes:
# - The heavy-hitter regime for count-min-sketch/count-sketch under zipf is read off
#   the are_top1/10/100/1000 prefixes, not selected up front: the
#   `--accuracy-min-count` threshold this script used to pass was
#   removed because its empty-result fallback silently substituted a
#   different population under the same metric name.
# ───────────────────────────────────────────────────────────────

set -euo pipefail

approxbench=${APPROXBENCH:-approxbench}
if [[ "${1:-}" == "--approxbench" ]]; then
    approxbench=$2
    shift 2
fi
command -v "$approxbench" >/dev/null || { echo "no $approxbench on PATH; give --approxbench or set APPROXBENCH" >&2; exit 1; }
BINARY=$(command -v "$approxbench")
ALGORITHMS_DEFAULT="hyperloglog kll count-min-sketch count-sketch"

# The variant and the three configs each algorithm is profiled at.
grid() {
    case "$1" in
        hyperloglog)      echo "hyperloglog|lg_k=12|lg_k=14|lg_k=16" ;;
        kll)              echo "kll-percall|k=50|k=200|k=800" ;;
        count-min-sketch) echo "count-min-sketch-regularpath-vector2d|rows=5 cols=512|rows=5 cols=2048|rows=5 cols=8192" ;;
        count-sketch)     echo "count-sketch-regularpath-vector2d|rows=5 cols=512|rows=5 cols=2048|rows=5 cols=8192" ;;
        *) echo "unknown algorithm: $1" >&2; exit 1 ;;
    esac
}
ALGORITHMS="${ALGORITHMS:-$ALGORITHMS_DEFAULT}"

# ── Tune these ──────────────────────────────────────────────────
RUNS=5
WARMUP=2
PIN_CORE="${PIN_CORE:-2}"
SIZE=1000000
CARDINALITY=100000
ZIPF_S=1.1
SEED=42
# ────────────────────────────────────────────────────────────────

OUT_DIR=output/profiles
mkdir -p "$OUT_DIR"

# Truncate existing output files so reruns don't append duplicates
# (the CLI opens with O_APPEND; clean slate on each script run).
for ALGORITHM in $ALGORITHMS; do
    rm -f "$OUT_DIR/${ALGORITHM}_zipf.jsonl" \
          "$OUT_DIR/${ALGORITHM}_uniform.jsonl"
done
rm -f "$OUT_DIR/all.jsonl"

# ── Benchmark driver ─────────────────────────────────────────────
bench() {
    local algorithm=$1; shift
    local label=$1; shift
    local entry variant config
    entry=$(grid "$algorithm")
    variant="${entry%%|*}"
    IFS='|' read -r -a configs <<< "${entry#*|}"
    for config in "${configs[@]}"; do
        echo ""
        echo "─── $algorithm / $label / $config ───────────────────────────────────"
        "$BINARY" sketch-bench run \
            --variant  "$variant" --library asap_sketchlib --config "$config" \
            --runs      "$RUNS" \
            --warmup-runs "$WARMUP" \
            --core      "$PIN_CORE" \
            --operations insert --metrics throughput,cpu,memory \
            --output    "$OUT_DIR/${algorithm}_${label}.jsonl" \
            "$@"
        "$BINARY" sketch-bench run \
            --variant  "$variant" --library asap_sketchlib --config "$config" \
            --operations query --metrics accuracy \
            --output    "$OUT_DIR/${algorithm}_${label}.jsonl" \
            "$@"
    done
}

for ALGORITHM in $ALGORITHMS; do
    # Zipf workload — skewed, so the are_topN prefixes separate
    bench "$ALGORITHM" zipf \
        --dataset zipf \
        --size "$SIZE" \
        --cardinality "$CARDINALITY" \
        --zipf-s "$ZIPF_S" \
        --dtype i64 \
        --seed "$SEED"

    # Uniform workload — all keys have similar counts
    bench "$ALGORITHM" uniform \
        --dataset uniform \
        --size "$SIZE" \
        --cardinality "$CARDINALITY" \
        --dtype i64 \
        --seed "$SEED"
done

# ── Combine ──────────────────────────────────────────────────────
cat "$OUT_DIR"/*_zipf.jsonl \
    "$OUT_DIR"/*_uniform.jsonl \
    2>/dev/null \
    > "$OUT_DIR/all.jsonl"

echo ""
echo "═══════════════════════════════════════════════════════════"
echo "Done. Output in $OUT_DIR/"
echo ""
echo "  Per-run files:"
for F in "$OUT_DIR"/*.jsonl; do
    [[ "$F" == *all.jsonl ]] && continue
    printf "    %-40s  %d records\n" "$(basename "$F")" "$(wc -l < "$F")"
done
echo ""
printf "  %-40s  %d records\n" "all.jsonl (combined)" "$(wc -l < "$OUT_DIR/all.jsonl")"
echo ""
echo "  Quick peek (first hyperloglog/zipf record):"
head -1 "$OUT_DIR/hyperloglog_zipf.jsonl" 2>/dev/null \
    | python3 -m json.tool 2>/dev/null | head -40 || true
