#!/usr/bin/env bash
# Run asapbench's slim throughput path on the canonical four
# algorithms (kll/count-min-sketch/count-sketch/hyperloglog):
#
#   kll-cumulative-distribution
#   hyperloglog
#   count-min-sketch-fastpath-fixedmatrix
#   count-sketch-fastpath-fixedmatrix
#
# Wraps the run in CPU pin / governor logic — single core, performance
# governor and an optional no-turbo lock. asapbench warms the core up
# before the first run, so schedutil has it at max frequency.
#
# Usage:
#   scripts/studies/run_throughput_fast.sh                           # all four
#   scripts/studies/run_throughput_fast.sh kll count-min-sketch      # subset
#   PIN_CORE=2 LOCK_FREQUENCY=1 scripts/studies/run_throughput_fast.sh
#
# Env knobs:
#   PIN_CORE         core to taskset to              (default 2)
#   LOCK_FREQUENCY   1 = `cpupower -g performance`   (default 0)
#   DISABLE_TURBO    1 = echo 1 > intel_pstate/no_turbo (default 0)
#   WARMUP_SECONDS   seconds of CPU load on the core before the first run, the
#                    --cpu-warmup-seconds of sketch-bench run  (default 12)
#   RUNS             measured trials per algorithm      (default 10)
#   WARMUP_RUNS      discarded trials per algorithm     (default 2)
#   SIZE             items per trial                 (default 1000000)
#   CARDINALITY      distinct keys                   (default 100000)
#   KLL_CONFIG               (default k=200)
#   HYPERLOGLOG_CONFIG       (default lg_k=14)
#   COUNT_MIN_SKETCH_CONFIG  (default rows=5 cols=2048)
#   COUNT_SKETCH_CONFIG      (default rows=5 cols=2048)
#
# The records go to stdout; the parameters used are printed to stderr as JSON.
# docs/archive/PGO.md reports a run with these RUNS, WARMUP_RUNS, PIN_CORE and
# configurations; it warmed the core up with 2 seconds of a loop of this script.
# Results made with other values cannot be compared with results made with the defaults.

set -euo pipefail

asapbench=${ASAPBENCH:-asapbench}
if [[ "${1:-}" == "--asapbench" ]]; then
    asapbench=$2
    shift 2
fi
command -v "$asapbench" >/dev/null || { echo "no $asapbench on PATH; give --asapbench or set ASAPBENCH" >&2; exit 1; }

source "$(dirname "${BASH_SOURCE[0]}")/write_parameters.sh"

: "${PIN_CORE:=2}"
: "${LOCK_FREQUENCY:=0}"
: "${DISABLE_TURBO:=0}"
: "${WARMUP_SECONDS:=12}"
: "${RUNS:=10}"
: "${WARMUP_RUNS:=2}"
: "${SIZE:=1000000}"
: "${CARDINALITY:=100000}"
: "${KLL_CONFIG:=k=200}"
: "${HYPERLOGLOG_CONFIG:=lg_k=14}"
: "${COUNT_MIN_SKETCH_CONFIG:=rows=5 cols=2048}"
: "${COUNT_SKETCH_CONFIG:=rows=5 cols=2048}"
write_parameters PIN_CORE LOCK_FREQUENCY DISABLE_TURBO WARMUP_SECONDS RUNS WARMUP_RUNS \
    SIZE CARDINALITY KLL_CONFIG HYPERLOGLOG_CONFIG COUNT_MIN_SKETCH_CONFIG COUNT_SKETCH_CONFIG >&2

ALGORITHMS=("$@")
if [[ ${#ALGORITHMS[@]} -eq 0 ]]; then
    ALGORITHMS=(kll count-min-sketch count-sketch hyperloglog)
fi

# Canonical (variant, impl, --config) tuples, keyed by the short algorithm name
# the caller types. The variant the binary is given carries the structural
# detail; the impl is the library.
config_for() {
    case "$1" in
        kll)              echo "kll-cumulative-distribution|asap_sketchlib|$KLL_CONFIG" ;;
        hyperloglog)      echo "hyperloglog|asap_sketchlib|$HYPERLOGLOG_CONFIG" ;;
        count-min-sketch) echo "count-min-sketch-fastpath-fixedmatrix|asap_sketchlib|$COUNT_MIN_SKETCH_CONFIG" ;;
        count-sketch)     echo "count-sketch-fastpath-fixedmatrix|asap_sketchlib|$COUNT_SKETCH_CONFIG" ;;
        *) echo "unknown algorithm: $1" >&2; exit 1 ;;
    esac
}

# Use the plain release binary. The PGO machinery is archived under
# docs/archive/PGO.md; with
# asap_sketchlib 0.2.2 the inline hint inside the hash dispatch
# delivers the same FixedMatrix specialization without PGO.
BIN_PATH="$(command -v "$asapbench")"

# --- environment lock-down ---
restore=()
cleanup() {
    for cmd in "${restore[@]}"; do
        eval "$cmd" || true
    done
}
trap cleanup EXIT

if [[ "${DISABLE_TURBO}" == "1" ]]; then
    if [[ -w /sys/devices/system/cpu/intel_pstate/no_turbo ]]; then
        prev=$(cat /sys/devices/system/cpu/intel_pstate/no_turbo)
        echo 1 | sudo tee /sys/devices/system/cpu/intel_pstate/no_turbo >/dev/null
        restore+=("echo $prev | sudo tee /sys/devices/system/cpu/intel_pstate/no_turbo >/dev/null")
    else
        echo "warn: cannot toggle intel_pstate/no_turbo" >&2
    fi
fi

if [[ "${LOCK_FREQUENCY}" == "1" ]]; then
    prev_gov=$(cat /sys/devices/system/cpu/cpu${PIN_CORE}/cpufreq/scaling_governor 2>/dev/null || echo "")
    if [[ -n "${prev_gov}" ]]; then
        sudo cpupower -c "${PIN_CORE}" frequency-set -g performance >/dev/null
        restore+=("sudo cpupower -c ${PIN_CORE} frequency-set -g ${prev_gov} >/dev/null")
    fi
fi

sibling_file="/sys/devices/system/cpu/cpu${PIN_CORE}/topology/thread_siblings_list"
if [[ -r "${sibling_file}" ]]; then
    echo "# core=${PIN_CORE} smt_siblings=$(cat ${sibling_file})" >&2
fi

INPUT_FLAG=(--dataset uniform --size "${SIZE}" --cardinality "${CARDINALITY}" --dtype i64)

run_one() {
    local algorithm="$1"
    local cfg
    cfg=$(config_for "${algorithm}")
    local variant="${cfg%%|*}"
    local rest="${cfg#*|}"
    local impl="${rest%%|*}"
    local params="${rest#*|}"

    echo "# === ${variant} / ${impl} / ${params} ===" >&2
    taskset -c "${PIN_CORE}" "${BIN_PATH}" sketch-bench run \
        --core "${PIN_CORE}" \
        --variant "${variant}" \
        --library "${impl}" \
        --operations insert \
        --metrics throughput \
        --config "${params}" \
        --runs "${RUNS}" \
        --warmup-runs "${WARMUP_RUNS}" \
        --cpu-warmup-seconds "${WARMUP_SECONDS}" \
        "${INPUT_FLAG[@]}"
}

for algo in "${ALGORITHMS[@]}"; do
    run_one "${algo}"
done
