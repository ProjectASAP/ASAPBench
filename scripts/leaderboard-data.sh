#!/usr/bin/env bash
set -euo pipefail

usage() {
  cat <<'EOF'
Pack saved benchmark results into one archive, and show an archive as the system leaderboard
or as Grafana dashboards, without running any system again.

  scripts/leaderboard-data.sh pack <archive.tar.xz> [--one-shot <run-directory>]...
                                   [--use-cases <runs-directory>] [--spec <summary.json>]...
  scripts/leaderboard-data.sh web     <archive.tar.xz | data-directory> [<port>]
  scripts/leaderboard-data.sh grafana <archive.tar.xz | data-directory>

pack      --one-shot   a run directory of approxbench system-bench run after one-shot-report;
                       its reports, results/ and workloads/ are kept, a DuckDB database is not
          --use-cases  the runs/ directory scripts/use_cases/run_use_case_on_systems.py writes
                       under its --data, holding index.json
          --spec       an <arm>-summary.json of run_use_case_on_systems.py --spec, kept with
                       the leaderboard.json of its directory
web       unpacks the archive under target/leaderboard-data/, writes all.jsonl, catalog.json
          and sources.json into system-leaderboard/public/data/ from it and starts the
          leaderboard [port 5173]; needs python3 and node 20.19 or later. Results that must
          not be published are opened in the page itself (Open local results), not packed.
grafana   unpacks the archive under target/leaderboard-data/, writes leaderboard/records.json
          in it and starts tools/grafana/run.sh on it: the five use cases on systems and the
          one-shot query dashboards

An archive holds one directory:
  manifest.json                  when, from which ASAPBench commit, on which machine
  one-shot/<run>/                one-shot-summary.csv, one-shot-tables.csv, results/, workloads/,
                                 leaderboard.json
  on-systems/runs/               index.json and one directory per use-case run
  spec/<directory>/              <arm>-summary.json files and leaderboard.json
EOF
}

repo=$(cd "$(dirname "$0")/.." && pwd)
[ $# -ge 1 ] || { usage >&2; exit 2; }
case $1 in -h|--help) usage; exit 0 ;; esac
action=$1; shift

data_directory() {
  local source=$1
  if [ -d "$source" ]; then
    [ -f "$source/manifest.json" ] || { echo "$source has no manifest.json" >&2; exit 1; }
    realpath "$source"
    return
  fi
  [ -f "$source" ] || { echo "no archive or directory at $source" >&2; exit 1; }
  local name top target
  name=$(basename "$source"); name=${name%.tar.xz}
  target=$repo/target/leaderboard-data/$name
  if [ ! -f "$target/manifest.json" ]; then
    top=$(tar -tJf "$source" | head -1 | cut -d/ -f1)
    case $top in ''|.|..|/*) echo "$source does not hold one top directory" >&2; exit 1 ;; esac
    rm -rf "$target.unpacking"
    mkdir -p "$target.unpacking"
    tar -xJf "$source" -C "$target.unpacking" --no-same-owner
    [ -f "$target.unpacking/$top/manifest.json" ] || { echo "$source has no $top/manifest.json" >&2; exit 1; }
    rm -rf "$target"
    mv "$target.unpacking/$top" "$target"
    rmdir "$target.unpacking"
  fi
  echo "$target"
}

case $action in
  pack)
    [ $# -ge 1 ] || { usage >&2; exit 2; }
    archive=$(realpath -m "$1"); shift
    case $archive in *.tar.xz) ;; *) echo "the archive name ends in .tar.xz" >&2; exit 2 ;; esac
    one_shot=(); use_cases=""; spec=()
    while [ $# -gt 0 ]; do
      case $1 in
        --one-shot) one_shot+=("$(realpath "$2")"); shift 2 ;;
        --use-cases) use_cases=$(realpath "$2"); shift 2 ;;
        --spec) spec+=("$(realpath "$2")"); shift 2 ;;
        *) usage >&2; exit 2 ;;
      esac
    done
    [ ${#one_shot[@]} -gt 0 ] || [ -n "$use_cases" ] || [ ${#spec[@]} -gt 0 ] || { echo "nothing to pack" >&2; exit 2; }
    name=$(basename "$archive" .tar.xz)
    staging=$(mktemp -d)
    trap 'rm -rf "$staging"' EXIT
    mkdir -p "$staging/$name"
    for run in "${one_shot[@]}"; do
      [ -f "$run/one-shot-summary.csv" ] || { echo "$run has no one-shot-summary.csv; run one-shot-report first" >&2; exit 1; }
      target=$staging/$name/one-shot/$(basename "$run")
      mkdir -p "$target"
      for item in one-shot-summary.csv one-shot-summary.md one-shot-tables.csv results workloads leaderboard.json; do
        [ -e "$run/$item" ] && cp -a "$run/$item" "$target/"
      done
    done
    if [ -n "$use_cases" ]; then
      [ -f "$use_cases/index.json" ] || { echo "$use_cases has no index.json" >&2; exit 1; }
      mkdir -p "$staging/$name/on-systems"
      cp -a "$use_cases" "$staging/$name/on-systems/runs"
    fi
    for summary in ${spec[@]+"${spec[@]}"}; do
      case $summary in *-summary.json) ;; *) echo "$summary is not an <arm>-summary.json" >&2; exit 1 ;; esac
      [ -f "$summary" ] || { echo "no $summary" >&2; exit 1; }
      source_directory=$(dirname "$summary")
      target=$staging/$name/spec/$(basename "$source_directory")
      mkdir -p "$target"
      cp -a "$summary" "$target/"
      [ -f "$source_directory/leaderboard.json" ] && cp -a "$source_directory/leaderboard.json" "$target/"
    done
    python3 - "$staging/$name" "$repo" <<'PY'
import datetime, glob, json, os, subprocess, sys
root, repo = sys.argv[1:]
machines = set()
for path in glob.glob(os.path.join(root, "one-shot", "*", "results", "*", "*.one-shot.json")):
    with open(path) as file:
        machine = json.load(file).get("machine")
    if machine:
        machines.add(json.dumps(machine, sort_keys=True))
commit = subprocess.run(["git", "-C", repo, "rev-parse", "HEAD"], capture_output=True, text=True).stdout.strip()
manifest = {
    "packed_at": datetime.datetime.now(datetime.timezone.utc).isoformat(timespec="seconds"),
    "asapbench_commit": commit or None,
    "machines": [json.loads(m) for m in sorted(machines)],
    "one_shot_runs": sorted(os.listdir(os.path.join(root, "one-shot"))) if os.path.isdir(os.path.join(root, "one-shot")) else [],
    "use_case_runs": os.path.isdir(os.path.join(root, "on-systems", "runs")),
    "spec_directories": sorted(os.listdir(os.path.join(root, "spec"))) if os.path.isdir(os.path.join(root, "spec")) else [],
}
with open(os.path.join(root, "manifest.json"), "w") as file:
    json.dump(manifest, file, indent=2)
PY
    mkdir -p "$(dirname "$archive")"
    tar -C "$staging" -cJf "$archive" "$name"
    echo "$archive: $(du -h "$archive" | cut -f1)"
    ;;
  web)
    [ $# -ge 1 ] || { usage >&2; exit 2; }
    data=$(data_directory "$1"); port=${2:-5173}
    public=$repo/system-leaderboard/public/data
    python3 "$repo/scripts/system-leaderboard-data.py" --data "$data" --output "$public/all.jsonl"
    python3 - "$public/sources.json" "$(basename "$data")" <<'PY'
import json, sys
path, name = sys.argv[1:]
with open(path, "w") as file:
    json.dump({"title": "System Leaderboard",
               "sources": [{"name": name, "records": "all.jsonl", "catalog": "catalog.json"}]}, file, indent=1)
PY
    command -v npm >/dev/null || { echo "needs node 20.19 or later and npm" >&2; exit 1; }
    cd "$repo/system-leaderboard"
    [ -d node_modules ] || npm ci --no-audit --no-fund
    exec npx vite --host 127.0.0.1 --port "$port" --strictPort
    ;;
  grafana)
    [ $# -ge 1 ] || { usage >&2; exit 2; }
    data=$(data_directory "$1")
    python3 "$repo/scripts/system-leaderboard-data.py" --data "$data" --format json \
      --output "$data/leaderboard/records.json"
    GRAFANA_DATA_DIR=$data exec "$repo/tools/grafana/run.sh" --phase on-systems --one-shot
    ;;
  *)
    usage >&2; exit 2 ;;
esac
