#!/usr/bin/env bash
# Regenerate the planner-written plan fixtures under
# system-bench/tests/fixtures/plans/ with ASAPPlanner's `asap_planner --plan-file`:
# the named fixtures (pretty-printed, listed below) and every public plan already
# committed (`public/<workload>.<engine>.<variant>.plan.json`, compact), each from
# its workload under tests/fixtures/workloads/<set>/<workload>.json.
#
#   ASAP_PLANNER=<asap_planner binary> scripts/regenerate-plan-fixtures.sh
#
# A public plan the planner no longer selects is reported and its old file kept,
# so the run fails loudly (exit 1) instead of silently dropping a fixture.
# Afterwards, update fixtures/plans/REV with the planner revision.
set -euo pipefail

: "${ASAP_PLANNER:?set ASAP_PLANNER to the asap_planner binary}"
repo=$(cd "$(dirname "$0")/.." && pwd)
caps="$repo/system-bench/capabilities"
fixtures="$repo/system-bench/tests/fixtures"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
failed=0

# plan <workload file> <capability file or ""> <output> <pretty|compact>
plan() {
  local workload=$1 cap=$2 out=$3 format=$4
  local args=(--workload "$workload" --run-until stage3 --plan-file "$tmp/plan.json")
  [ -n "$cap" ] && args+=(--deployment-capabilities "$cap")
  rm -f "$tmp/plan.json"
  if ! "$ASAP_PLANNER" "${args[@]}" > "$tmp/log" 2>&1 || [ ! -s "$tmp/plan.json" ]; then
    echo "no plan: $out: $(grep -v '^[[:space:]]*$' "$tmp/log" | tail -n 1)" >&2
    failed=1
    return
  fi
  if [ "$format" = compact ]; then
    python3 -c 'import json,sys; json.dump(json.load(open(sys.argv[1])), open(sys.argv[2], "w"), separators=(",", ":"))' \
      "$tmp/plan.json" "$out"
  else
    cp "$tmp/plan.json" "$out"
  fi
  echo "plan: ${out#"$fixtures"/}"
}

workload_file() {
  local found
  found=$(compgen -G "$fixtures/workloads/*/$1.json" | head -n 1) || true
  [ -n "$found" ] || { echo "no workload $1 under $fixtures/workloads" >&2; exit 1; }
  echo "$found"
}

# Named fixtures: <name> <workload> <capability file, or default>.
while read -r name workload cap; do
  [ -n "$name" ] || continue
  # A capability file of the engines (capabilities/) or of the tests
  # (tests/fixtures/capabilities/, for a shape the engine files no longer give).
  cap_file=""
  if [ "$cap" != default ]; then
    cap_file="$caps/$cap.json"
    [ -e "$cap_file" ] || cap_file="$fixtures/capabilities/$cap.json"
  fi
  plan "$(workload_file "$workload")" "$cap_file" "$fixtures/plans/$name.plan.json" pretty
done <<'EOF'
sum_over_time_1h_stored_sum sum_over_time__1h__1hz__60s default.no-time-range-cover
sum_over_time_1h_cover sum_over_time__1h__1hz__60s default
sum_rate_1h_counter_cover sum_rate__1h_1hz_60s clickhouse.with-substitutes
rate_5m_stored rate__5m__1hz__60s default
rate_and_increase_5m_stored rate_and_increase__5m__1hz__60s default
rate_5m_query_time rate__5m__1hz__60s clickhouse.equivalent-only
max_5m_label_filter series_1000__max_label_filter__5m__10hz__300s clickhouse.equivalent-only.no-window-chains
count_distinct_5m count_distinct__5m__1hz__60s clickhouse.equivalent-only
joint_5m joint__5m__1hz__60s clickhouse.equivalent-only.no-window-chains
probe_sum_10s probe_sum_10s clickhouse.equivalent-only
probe_count_10s probe_count_10s clickhouse.equivalent-only
EOF

# Public plans: every committed one.
for file in "$fixtures"/plans/public/*.plan.json; do
  stem=$(basename "$file" .plan.json)
  for engine in clickhouse victoriametrics; do
    case "$stem" in
      *".$engine."*)
        workload=${stem%%".$engine."*}
        variant=$engine.${stem#*".$engine."}
        cap_file="$caps/$variant.json"
        [ -e "$cap_file" ] || cap_file="$fixtures/capabilities/$variant.json"
        plan "$(workload_file "$workload")" "$cap_file" "$file" compact
        ;;
    esac
  done
done

exit "$failed"
