#!/usr/bin/env bash
# Start (or stop) a QuestDB server for
# `approxbench benchmark-external run --engine questdb` on this host: a docker
# container pinned to given cores. The harness reads its cgroup over SSH
# (`--server-ssh-host`, `--server-cgroup-directory`).
#
#   scripts/extbench-up-questdb.sh up   <data-dir> <cores> <numa-nodes> <http-port> [<name>]
#   scripts/extbench-up-questdb.sh down <data-dir> [<name>]
#
# Example: LISTEN_HOST=10.0.0.2 scripts/extbench-up-questdb.sh up /data/run-1/questdb 2,4,6,8 0 19000
#
# Environment:
#   LISTEN_HOST          address the server listens on (required): a private
#                        (10/8, 172.16/12, 192.168/16) or loopback address,
#                        never 0.0.0.0 or a public one: the server has no password
#   IMAGE                the image, pinned by digest (default: 10.2.0 below)
#   QUESTDB_PARALLEL_SQL off (default): each query runs on one thread (parallel
#                        filter, GROUP BY, window join and Parquet read off), as
#                        ClickHouse runs with max_threads=1; on: QuestDB's defaults
#   MEMORY_LIMIT         a docker memory limit such as 32g (default: none)
#
# The server listens on HTTP <http-port> (SQL `/exec`, ILP `/write`), and
# its PostgreSQL wire, ILP TCP and health ports are <http-port>+1, +2 and
# +3 on LISTEN_HOST too. Queries may run 10 minutes (QuestDB's default is 1).
#
# Every start begins from an empty data dir. The script only deletes a data
# dir it created (it holds the marker file .extbench-data-dir). The
# container runs as the invoking user, with no CPU quota.
set -euo pipefail

marker=.extbench-data-dir
# questdb/questdb:10.2.0 (released 2026-11-10), multi-arch index digest.
default_image=questdb/questdb@sha256:bbf5b3cb0dfb08ad667a008dbcc48794bf942d18d1ad832cb6ecb7ff87314694

# Exit 0 when $1 is a private or loopback IPv4 address.
private_address() {
  local a b c d
  IFS=. read -r a b c d <<<"$1" || return 1
  for octet in "$a" "$b" "$c" "$d"; do
    [[ "$octet" =~ ^[0-9]+$ ]] && [ "$octet" -le 255 ] || return 1
  done
  [ "$a" = 10 ] && return 0
  [ "$a" = 127 ] && return 0
  [ "$a" = 172 ] && [ "$b" -ge 16 ] && [ "$b" -le 31 ] && return 0
  [ "$a" = 192 ] && [ "$b" = 168 ] && return 0
  return 1
}

# "2,4-6" as "2 4 5 6".
expand_cores() {
  local part
  for part in ${1//,/ }; do
    if [[ "$part" == *-* ]]; then seq "${part%-*}" "${part#*-}"; else echo "$part"; fi
  done | tr '\n' ' '
}

action=${1:?up|down}; data_dir=$(realpath -m "${2:?data dir}")

if [ "$action" = down ]; then
  name=${3:-extbench-questdb}
  docker rm -f "$name" >/dev/null 2>&1 || true
  exit 0
fi
[ "$action" = up ] || { echo "unknown action $action" >&2; exit 2; }

cores=${3:?cores}; numa=${4:?numa nodes}; http_port=${5:?http port}
name=${6:-extbench-questdb}
image=${IMAGE:-$default_image}
parallel=${QUESTDB_PARALLEL_SQL:-off}
: "${LISTEN_HOST:?set LISTEN_HOST to a private address}"
private_address "$LISTEN_HOST" || { echo "refused: LISTEN_HOST $LISTEN_HOST is not a private address" >&2; exit 1; }
[[ "$image" == *@sha256:* ]] || { echo "refused: IMAGE must be pinned by digest" >&2; exit 1; }
case "$parallel" in
  off) sql_parallel=false ;;
  on) sql_parallel=true ;;
  *) echo "QUESTDB_PARALLEL_SQL is on or off, not $parallel" >&2; exit 2 ;;
esac

if [ -e "$data_dir" ]; then
  [ -f "$data_dir/$marker" ] || { echo "refused: $data_dir exists and was not made by this script" >&2; exit 1; }
  docker rm -f "$name" >/dev/null 2>&1 || true
  rm -rf "$data_dir"
fi
mkdir -p "$data_dir/root"; touch "$data_dir/$marker"

memory=()
[ -n "${MEMORY_LIMIT:-}" ] && memory=(--memory "$MEMORY_LIMIT" --memory-swap "$MEMORY_LIMIT")
docker rm -f "$name" >/dev/null 2>&1 || true
docker run -d --name "$name" --network host \
  --cpuset-cpus "$cores" --cpuset-mems "$numa" --user "$(id -u):$(id -g)" "${memory[@]}" \
  -v "$data_dir/root:/var/lib/questdb" \
  -e QDB_HTTP_BIND_TO="$LISTEN_HOST:$http_port" \
  -e QDB_PG_NET_BIND_TO="$LISTEN_HOST:$((http_port + 1))" \
  -e QDB_LINE_TCP_NET_BIND_TO="$LISTEN_HOST:$((http_port + 2))" \
  -e QDB_HTTP_MIN_NET_BIND_TO="$LISTEN_HOST:$((http_port + 3))" \
  -e QDB_LINE_UDP_ENABLED=false \
  -e QDB_TELEMETRY_ENABLED=false \
  -e QDB_QUERY_TIMEOUT=10m \
  -e QDB_CAIRO_SQL_PARALLEL_FILTER_ENABLED=$sql_parallel \
  -e QDB_CAIRO_SQL_PARALLEL_GROUPBY_ENABLED=$sql_parallel \
  -e QDB_CAIRO_SQL_PARALLEL_WINDOW_JOIN_ENABLED=$sql_parallel \
  -e QDB_CAIRO_SQL_PARALLEL_READ_PARQUET_ENABLED=$sql_parallel \
  "$image" >/dev/null

exec_sql() { curl -sf -G "http://$LISTEN_HOST:$http_port/exec" --data-urlencode "query=$1"; }
for _ in $(seq 1 60); do
  exec_sql "SELECT 1" >/dev/null 2>&1 && break; sleep 1
done
exec_sql "SELECT 1" >/dev/null || { echo "the server did not start" >&2; docker logs "$name" >&2; exit 1; }

group="/sys/fs/cgroup/system.slice/docker-$(docker inspect -f '{{.Id}}' "$name").scope"
[ -d "$group" ] || { echo "no cgroup at $group (is docker on the systemd cgroup driver?)" >&2; exit 1; }

siblings() {
  for core in $(expand_cores "$cores"); do
    printf '%s:%s ' "$core" "$(cat "/sys/devices/system/cpu/cpu$core/topology/thread_siblings_list")"
  done
}
{ echo "image $image"
  echo "image_id $(docker inspect -f '{{.Image}}' "$name")"
  echo "version $(exec_sql "SELECT build()" | sed -n 's/.*"dataset":\[\["\([^"]*\)"\]\].*/\1/p')"
  echo "parallel_sql $parallel"
  echo "memory_limit ${MEMORY_LIMIT:-none}"
  echo "cpuset $cores mems $numa"
  echo "thread_siblings $(siblings)"
  echo "cpu_model $(lscpu | sed -n 's/^Model name: *//p')"
  echo "cgroup $group"
  echo "kernel $(uname -r)"; } > "$data_dir/versions.txt"
cat "$data_dir/versions.txt"
