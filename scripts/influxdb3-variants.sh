#!/usr/bin/env bash
# Add the InfluxDB 3 variants to a benchmark-external run directory (one
# `scripts/plan-suite.sh` made, or any with workloads/): three variants with
# no plan files, which no engine runs unless `--variant` names them.
#
#   scripts/influxdb3-variants.sh <run-directory>
#
# Variants (plans/<variant>/variant.json):
#   influxdb3.native        every query in SQL at query time, exact
#   influxdb3.downsampled   processing-engine downsampled tables where exact, else as native
#   influxdb3.approximate   approx_percentile_cont for quantiles (substitutions), else as native
#
# Example: scripts/influxdb3-variants.sh /data/run-1, then
#   approxbench benchmark-external run --run-directory /data/run-1 --engine influxdb3 \
#     --variant influxdb3.native --influxdb3-url http://10.0.0.2:18181 ...
set -euo pipefail

run=${1:?run directory}
[ -d "$run/workloads" ] || { echo "$run has no workloads/" >&2; exit 1; }
for variant in native downsampled approximate; do
  dir="$run/plans/influxdb3.$variant"
  [ -e "$dir" ] && { echo "$dir exists; left as it is" >&2; continue; }
  mkdir -p "$dir"
  substitutions=false; [ "$variant" = approximate ] && substitutions=true
  printf '{"substitutions_allowed": %s, "plans": false, "run_by_default": false}\n' "$substitutions" \
    > "$dir/variant.json"
  echo "influxdb3.$variant"
done
