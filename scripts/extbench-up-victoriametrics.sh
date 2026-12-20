#!/usr/bin/env bash
# Start (or stop) a single-node VictoriaMetrics server for
# `approxbench system-bench periodic-queries --system victoriametrics` on this host: a
# docker container pinned to given cores. The harness reads its cgroup and
# replaces its stream-aggregation config over SSH (`--server-ssh-host`,
# `--server-cgroup-directory`, `--victoriametrics-stream-aggregation-config`)
# and reloads the config for each arm.
#
#   scripts/extbench-up-victoriametrics.sh up   <data-dir> <cores> <numa-node> <http-port> [<name>]
#   scripts/extbench-up-victoriametrics.sh restart <data-dir> [<name>]
#   scripts/extbench-up-victoriametrics.sh down <data-dir> [<name>]
#
# Example: LISTEN_HOST=10.0.0.2 \
#   scripts/extbench-up-victoriametrics.sh up /data/run-1/victoriametrics 2,22 0 18428
#
# Environment:
#   LISTEN_HOST   address the server listens on (required): a
#                 private (10/8, 172.16/12, 192.168/16) or loopback address,
#                 never 0.0.0.0 or a public one: the server has no password
#   IMAGE         the image, pinned by digest (default: v1.154.1 below)
#
# Every start begins from an empty data dir. The script only deletes a data
# dir it created (it holds the marker file .extbench-data-dir). The
# container runs as the invoking user, with no CPU quota and no memory limit.
set -euo pipefail

marker=.extbench-data-dir
default_image=victoriametrics/victoria-metrics@sha256:c7884f32920dd45a9d86542a717227e63af03e060e53bbf8031e6e6fd0e1e05d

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

wait_healthy() {
  for _ in $(seq 1 60); do
    curl -sf "http://$1/health" >/dev/null && return 0; sleep 1
  done
  curl -sf "http://$1/health" >/dev/null || { echo "the server did not start" >&2; docker logs "$2" >&2; exit 1; }
}

cgroup_of() {
  echo "/sys/fs/cgroup/system.slice/docker-$(docker inspect -f '{{.Id}}' "$1").scope"
}

action=${1:?up|restart|down}; data_dir=${2:?data dir}

if [ "$action" = down ]; then
  name=${3:-extbench-victoriametrics}
  docker rm -f "$name" >/dev/null 2>&1 || true
  exit 0
fi
if [ "$action" = restart ]; then
  name=${3:-extbench-victoriametrics}
  [ -f "$data_dir/$marker" ] || { echo "refused: $data_dir was not made by this script" >&2; exit 1; }
  storage=$(docker inspect -f '{{range .Mounts}}{{if eq .Destination "/storage"}}{{.Source}}{{end}}{{end}}' "$name") \
    || { echo "no container $name; start it with: $0 up" >&2; exit 1; }
  [ -n "$storage" ] && [ "$(realpath "$storage")" = "$(realpath "$data_dir/storage")" ] \
    || { echo "refused: container $name keeps its data in ${storage:-no directory}, not $data_dir/storage" >&2; exit 1; }
  docker stop "$name" >/dev/null
  find "$data_dir/storage" -mindepth 1 -delete
  echo "[]" > "$data_dir/config/stream-aggregation.yaml"
  docker start "$name" >/dev/null
  wait_healthy "$(docker inspect -f '{{range .Args}}{{println .}}{{end}}' "$name" | sed -n 's/^-httpListenAddr=//p')" "$name"
  group=$(cgroup_of "$name")
  [ "$group" = "$(sed -n 's/^cgroup //p' "$data_dir/versions.txt")" ] && [ -d "$group" ] \
    || { echo "the server's cgroup is now $group, not the one in $data_dir/versions.txt" >&2; exit 1; }
  echo "cgroup $group"
  exit 0
fi
[ "$action" = up ] || { echo "unknown action $action" >&2; exit 2; }

cores=${3:?cores}; numa=${4:?numa node}; http_port=${5:?http port}
name=${6:-extbench-victoriametrics}
image=${IMAGE:-$default_image}
: "${LISTEN_HOST:?set LISTEN_HOST to a private address}"
private_address "$LISTEN_HOST" || { echo "refused: LISTEN_HOST $LISTEN_HOST is not a private address" >&2; exit 1; }
[[ "$image" == *@sha256:* ]] || { echo "refused: IMAGE must be pinned by digest" >&2; exit 1; }

if [ -e "$data_dir" ]; then
  [ -f "$data_dir/$marker" ] || { echo "refused: $data_dir exists and was not made by this script" >&2; exit 1; }
  docker rm -f "$name" >/dev/null 2>&1 || true
  rm -rf "$data_dir"
fi
mkdir -p "$data_dir/storage" "$data_dir/config"; touch "$data_dir/$marker"
# The config directory is bind-mounted (not the file), so the harness's
# temporary-file-and-rename replacement is seen by the server.
echo "[]" > "$data_dir/config/stream-aggregation.yaml"

docker rm -f "$name" >/dev/null 2>&1 || true
docker run -d --name "$name" --network host \
  --cpuset-cpus "$cores" --cpuset-mems "$numa" --user "$(id -u):$(id -g)" \
  -v "$data_dir/storage:/storage" -v "$data_dir/config:/config:ro" \
  "$image" \
  -httpListenAddr="$LISTEN_HOST:$http_port" -storageDataPath=/storage \
  -streamAggr.config=/config/stream-aggregation.yaml -streamAggr.keepInput=true \
  -search.latencyOffset=0 -search.disableCache=true -retentionPeriod=100y \
  -loggerLevel=WARN >/dev/null
wait_healthy "$LISTEN_HOST:$http_port" "$name"

group=$(cgroup_of "$name")
[ -d "$group" ] || { echo "no cgroup at $group (is docker on the systemd cgroup driver?)" >&2; exit 1; }

siblings() {
  for core in ${cores//,/ }; do
    printf '%s:%s ' "$core" "$(cat "/sys/devices/system/cpu/cpu$core/topology/thread_siblings_list")"
  done
}
{ echo "image $image"
  echo "image_id $(docker inspect -f '{{.Image}}' "$name")"
  echo "version $(curl -sf "http://$LISTEN_HOST:$http_port/metrics" | sed -n 's/^vm_app_version{version="\([^"]*\)".*/\1/p')"
  echo "cpuset $cores mems $numa"
  echo "thread_siblings $(siblings)"
  echo "cpu_model $(lscpu | sed -n 's/^Model name: *//p')"
  echo "cgroup $group"
  echo "stream_aggregation_config $(realpath "$data_dir")/config/stream-aggregation.yaml"
  echo "kernel $(uname -r)"; } > "$data_dir/versions.txt"
cat "$data_dir/versions.txt"
