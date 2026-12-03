#!/usr/bin/env bash
# Start (or stop) a single-node VictoriaMetrics server for
# `approxbench benchmark-external --engine victoriametrics` on this host: a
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
#   VMALERT_PORT  also run a vmalert listening on this port, for hand-written
#                 arms' recording rules (`--victoriametrics-vmalert-url`,
#                 `--victoriametrics-vmalert-rules-file`): it runs inside the
#                 server's container (`docker exec`), so its CPU and memory are
#                 in the cgroup the harness reads, for every arm alike
#   VMALERT_IMAGE the image vmalert's binary is copied from, pinned by digest
#                 (default: v1.154.1 below)
#
# vmalert evaluates against the server and writes back to it with
# -rule.evalDelay=0s (the server's -search.latencyOffset is 0),
# -group.maxStartDelay=1s (a group starts within 1 s of a reload, so the
# harness sets its phase) and -remoteWrite.flushInterval=100ms.
#
# Every start begins from an empty data dir. The script only deletes a data
# dir it created (it holds the marker file .extbench-data-dir). The
# container runs as the invoking user, with no CPU quota and no memory limit.
set -euo pipefail

marker=.extbench-data-dir
default_image=victoriametrics/victoria-metrics@sha256:c7884f32920dd45a9d86542a717227e63af03e060e53bbf8031e6e6fd0e1e05d
default_vmalert_image=victoriametrics/vmalert@sha256:aafb962b5a5713c71f0d697d629416f9cccf23aecb74f0ec5e829ddbf3f221f2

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

# Starts vmalert in container $1 (server at $2, vmalert at $3), when the
# data dir has its binary, and waits for it.
start_vmalert() {
  [ -x "$data_dir/vmalert/vmalert-prod" ] || return 0
  echo "groups: []" > "$data_dir/config/rules.yaml"
  docker exec -d --user "$(id -u):$(id -g)" "$1" /vmalert/vmalert-prod \
    -httpListenAddr="$3" -rule=/config/rules.yaml \
    -datasource.url="http://$2" -remoteWrite.url="http://$2" \
    -remoteWrite.flushInterval=100ms -rule.evalDelay=0s -group.maxStartDelay=1s \
    -loggerLevel=WARN
  for _ in $(seq 1 30); do
    curl -sf "http://$3/health" >/dev/null && return 0; sleep 1
  done
  echo "vmalert did not start" >&2; exit 1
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
  server=$(docker inspect -f '{{range .Args}}{{println .}}{{end}}' "$name" | sed -n 's/^-httpListenAddr=//p')
  wait_healthy "$server" "$name"
  vmalert_url=$(sed -n 's/^vmalert_url http:\/\///p' "$data_dir/versions.txt")
  [ -z "$vmalert_url" ] || start_vmalert "$name" "$server" "$vmalert_url"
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
vmalert_image=${VMALERT_IMAGE:-$default_vmalert_image}
[[ "$vmalert_image" == *@sha256:* ]] || { echo "refused: VMALERT_IMAGE must be pinned by digest" >&2; exit 1; }

if [ -e "$data_dir" ]; then
  [ -f "$data_dir/$marker" ] || { echo "refused: $data_dir exists and was not made by this script" >&2; exit 1; }
  docker rm -f "$name" >/dev/null 2>&1 || true
  rm -rf "$data_dir"
fi
mkdir -p "$data_dir/storage" "$data_dir/config"; touch "$data_dir/$marker"
# The config directory is bind-mounted (not the file), so the harness's
# temporary-file-and-rename replacement is seen by the server.
echo "[]" > "$data_dir/config/stream-aggregation.yaml"
mkdir -p "$data_dir/vmalert"
if [ -n "${VMALERT_PORT:-}" ]; then
  # vmalert's static binary, copied out of its pinned image.
  docker pull -q "$vmalert_image" >/dev/null
  copy=$(docker create "$vmalert_image")
  docker cp "$copy:/vmalert-prod" "$data_dir/vmalert/vmalert-prod" >/dev/null
  docker rm "$copy" >/dev/null
fi

docker rm -f "$name" >/dev/null 2>&1 || true
docker run -d --name "$name" --network host \
  --cpuset-cpus "$cores" --cpuset-mems "$numa" --user "$(id -u):$(id -g)" \
  -v "$data_dir/storage:/storage" -v "$data_dir/config:/config:ro" \
  -v "$data_dir/vmalert:/vmalert:ro" \
  "$image" \
  -httpListenAddr="$LISTEN_HOST:$http_port" -storageDataPath=/storage \
  -streamAggr.config=/config/stream-aggregation.yaml -streamAggr.keepInput=true \
  -search.latencyOffset=0 -search.disableCache=true -retentionPeriod=100y \
  -loggerLevel=WARN >/dev/null
wait_healthy "$LISTEN_HOST:$http_port" "$name"
[ -z "${VMALERT_PORT:-}" ] || start_vmalert "$name" "$LISTEN_HOST:$http_port" "$LISTEN_HOST:$VMALERT_PORT"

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
  if [ -n "${VMALERT_PORT:-}" ]; then
    echo "vmalert_image $vmalert_image"
    echo "vmalert_version $(curl -sf "http://$LISTEN_HOST:$VMALERT_PORT/metrics" | sed -n 's/^vm_app_version{version="\([^"]*\)".*/\1/p')"
    echo "vmalert_url http://$LISTEN_HOST:$VMALERT_PORT"
    echo "vmalert_rules_file $(realpath "$data_dir")/config/rules.yaml"
  fi
  echo "kernel $(uname -r)"; } > "$data_dir/versions.txt"
cat "$data_dir/versions.txt"
