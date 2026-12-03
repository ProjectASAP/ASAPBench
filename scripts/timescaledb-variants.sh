#!/usr/bin/env bash
# Add the TimescaleDB variants to a benchmark-external run directory, for
# `approxbench benchmark-external run --engine postgresql --variant <name>`.
#
#   scripts/timescaledb-variants.sh <run-directory>
#
# Each variant runs every workload query's PromQL text (no plan file, "plans": false) and
# runs only when named with --variant ("run_by_default": false), so the other engines'
# runs over the same directory skip it. What each variant computes is in the module docs
# of system-bench/src/engines_external/timescaledb_server.rs:
#   timescaledb.hypertable                       exact, at query time over the raw hypertable
#   timescaledb.continuous-aggregate             exact, one continuous aggregate per query
#   timescaledb.uddsketch                        quantiles by uddsketch at query time
#   timescaledb.tdigest                          quantiles by tdigest at query time
#   timescaledb.continuous-aggregate.uddsketch   quantiles by uddsketch per bucket
#   timescaledb.continuous-aggregate.tdigest     quantiles by tdigest per bucket
#
# Example: scripts/timescaledb-variants.sh /data/run-1
set -euo pipefail

run=${1:?run directory}
[ -d "$run/workloads" ] || { echo "$run has no workloads/" >&2; exit 1; }
for line in \
  "timescaledb.hypertable false" \
  "timescaledb.continuous-aggregate false" \
  "timescaledb.uddsketch true" \
  "timescaledb.tdigest true" \
  "timescaledb.continuous-aggregate.uddsketch true" \
  "timescaledb.continuous-aggregate.tdigest true"; do
  read -r variant substitutions <<<"$line"
  [ -e "$run/plans/$variant" ] && { echo "$run/plans/$variant exists" >&2; exit 1; }
  mkdir -p "$run/plans/$variant"
  printf '{"substitutions_allowed": %s, "plans": false, "run_by_default": false}\n' "$substitutions" \
    > "$run/plans/$variant/variant.json"
done
