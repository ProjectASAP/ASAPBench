#!/usr/bin/env bash
# run_profiles.sh — CPU-accuracy and memory-accuracy profiles
#
# Runs the four sketch families (hyperloglog, kll, count-min-sketch, count-sketch) from
# asap_sketchlib across two workloads (zipf, uniform), each at the three
# configs in the *_CONFIGS variables below. Each config is run twice: insert throughput,
# CPU and memory, then query accuracy (asapbench crosses operations with
# metrics, and insert has no accuracy). Emits one JSONL file per
# (algorithm, workload) in output/profiles/, plus a combined all.jsonl, and
# the parameters used in parameters.json.
#
# Usage:
#   scripts/studies/run_profiles.sh                              # asapbench from $ASAPBENCH, else PATH
#   scripts/studies/run_profiles.sh --asapbench <path>         # this asapbench
#   ALGORITHMS="hyperloglog kll" scripts/studies/run_profiles.sh  # subset of algorithms
#   SIZE=100000 RUNS=3 scripts/studies/run_profiles.sh            # other parameters
#
# Parameters, set as environment variables (default):
#   ALGORITHMS                 algorithms, space-separated (hyperloglog kll count-min-sketch count-sketch)
#   HYPERLOGLOG_CONFIGS        configurations, separated by | (lg_k=12|lg_k=14|lg_k=16)
#   KLL_CONFIGS                (k=50|k=200|k=800)
#   COUNT_MIN_SKETCH_CONFIGS   (rows=5 cols=512|rows=5 cols=2048|rows=5 cols=8192)
#   COUNT_SKETCH_CONFIGS       (rows=5 cols=512|rows=5 cols=2048|rows=5 cols=8192)
#   RUNS                       measured runs of each configuration (5)
#   WARMUP                     discarded runs before them (2)
#   CPU_WARMUP_SECONDS         seconds of CPU load before the first run (10)
#   PIN_CORE                   core the measuring thread is pinned to (2)
#   SIZE                       items per run (1000000)
#   CARDINALITY                distinct keys (100000)
#   ZIPF_S                     Zipf skew of the zipf workload (1.1)
#   SEED                       seed of the data (42)
#   OUT_DIR                    output directory (output/profiles)
# The defaults are this script's own values.
# Results made with other values cannot be compared with results made with the defaults.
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

asapbench=${ASAPBENCH:-asapbench}
if [[ "${1:-}" == "--asapbench" ]]; then
    asapbench=$2
    shift 2
fi
command -v "$asapbench" >/dev/null || { echo "no $asapbench on PATH; give --asapbench or set ASAPBENCH" >&2; exit 1; }
BINARY=$(command -v "$asapbench")
source "$(dirname "${BASH_SOURCE[0]}")/write_parameters.sh"

: "${ALGORITHMS:=hyperloglog kll count-min-sketch count-sketch}"
: "${HYPERLOGLOG_CONFIGS:=lg_k=12|lg_k=14|lg_k=16}"
: "${KLL_CONFIGS:=k=50|k=200|k=800}"
: "${COUNT_MIN_SKETCH_CONFIGS:=rows=5 cols=512|rows=5 cols=2048|rows=5 cols=8192}"
: "${COUNT_SKETCH_CONFIGS:=rows=5 cols=512|rows=5 cols=2048|rows=5 cols=8192}"
: "${RUNS:=5}"
: "${WARMUP:=2}"
: "${CPU_WARMUP_SECONDS:=10}"
: "${PIN_CORE:=2}"
: "${SIZE:=1000000}"
: "${CARDINALITY:=100000}"
: "${ZIPF_S:=1.1}"
: "${SEED:=42}"
: "${OUT_DIR:=output/profiles}"

# The variant and the configs each algorithm is profiled at.
grid() {
    case "$1" in
        hyperloglog)      echo "hyperloglog|$HYPERLOGLOG_CONFIGS" ;;
        kll)              echo "kll-percall|$KLL_CONFIGS" ;;
        count-min-sketch) echo "count-min-sketch-regularpath-vector2d|$COUNT_MIN_SKETCH_CONFIGS" ;;
        count-sketch)     echo "count-sketch-regularpath-vector2d|$COUNT_SKETCH_CONFIGS" ;;
        *) echo "unknown algorithm: $1" >&2; exit 1 ;;
    esac
}

mkdir -p "$OUT_DIR"
write_parameters ALGORITHMS HYPERLOGLOG_CONFIGS KLL_CONFIGS \
    COUNT_MIN_SKETCH_CONFIGS COUNT_SKETCH_CONFIGS RUNS WARMUP CPU_WARMUP_SECONDS PIN_CORE SIZE \
    CARDINALITY ZIPF_S SEED > "$OUT_DIR/parameters.json"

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
            --cpu-warmup-seconds "$CPU_WARMUP_SECONDS" \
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
