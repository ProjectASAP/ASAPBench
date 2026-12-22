#!/usr/bin/env bash
# Start (or stop) an InfluxDB 3 Core server for
# `approxbench benchmark-external run --engine influxdb3` on this host: a
# docker container pinned to given cores. The harness reads its cgroup over
# SSH (`--server-ssh-host`, `--server-cgroup-directory`).
#
#   scripts/extbench-up-influxdb3.sh up   <data-dir> <cores> <numa-node> <http-port> [<name>]
#   scripts/extbench-up-influxdb3.sh down <data-dir> [<name>]
#
# Example: LISTEN_HOST=10.0.0.2 scripts/extbench-up-influxdb3.sh up /data/run-1/influxdb3 2,22 0 18181
#
# Environment:
#   LISTEN_HOST   address the server listens on (required): a private
#                 (10/8, 172.16/12, 192.168/16) or loopback address, never
#                 0.0.0.0 or a public one: the server runs without auth
#   IMAGE         the image, pinned by digest (default: InfluxDB 3 Core
#                 3.12.3 below)
#   MEMORY_LIMIT  a docker --memory limit, e.g. 32g (default: none)
#
# Every start begins from an empty data dir. The script only deletes a data
# dir it created (it holds the marker file .extbench-data-dir). The
# container runs as the invoking user, with no CPU quota. The server keeps
# its default settings (WAL flush every 1 s, Parquet files of 10 min, file
# cache, query memory pool), with a local file object store, and the
# processing engine's plugin directory holding the adapter's downsampling
# plugin. Telemetry upload is off.
set -euo pipefail

marker=.extbench-data-dir
# influxdb:3.12.3-core, InfluxDB 3 Core 3.12.3 (revision 51f4ac865b).
default_image=influxdb@sha256:f8cd424eff20b584ce41b1ee72959261c4d1b700d2a97c0d21ff1b173b9b1b81
plugin_source=$(cd "$(dirname "$0")/.." && pwd)/system-bench/src/engines_external/influxdb3_downsample.py
plugin_file=sketch_bench_downsample.py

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

if [ "${1:-}" = check-listen-host ]; then
  private_address "${2:?address}" || { echo "refused: ${2} is not a private address" >&2; exit 1; }
  exit 0
fi

action=${1:?up|down}; data_dir=$(realpath -m "${2:?data dir}")

if [ "$action" = down ]; then
  name=${3:-extbench-influxdb3}
  docker rm -f "$name" >/dev/null 2>&1 || true
  exit 0
fi
[ "$action" = up ] || { echo "unknown action $action" >&2; exit 2; }

cores=${3:?cores}; numa=${4:?numa node}; http_port=${5:?http port}
name=${6:-extbench-influxdb3}
image=${IMAGE:-$default_image}
: "${LISTEN_HOST:?set LISTEN_HOST to a private address}"
private_address "$LISTEN_HOST" || { echo "refused: LISTEN_HOST $LISTEN_HOST is not a private address" >&2; exit 1; }
[[ "$image" == *@sha256:* ]] || { echo "refused: IMAGE must be pinned by digest" >&2; exit 1; }
[ -f "$plugin_source" ] || { echo "no plugin at $plugin_source" >&2; exit 1; }

if [ -e "$data_dir" ]; then
  [ -f "$data_dir/$marker" ] || { echo "refused: $data_dir exists and was not made by this script" >&2; exit 1; }
  docker rm -f "$name" >/dev/null 2>&1 || true
  rm -rf "$data_dir"
fi
mkdir -p "$data_dir/data" "$data_dir/plugins"; touch "$data_dir/$marker"
cp "$plugin_source" "$data_dir/plugins/$plugin_file"

memory=(); [ -n "${MEMORY_LIMIT:-}" ] && memory=(--memory "$MEMORY_LIMIT")
docker rm -f "$name" >/dev/null 2>&1 || true
docker run -d --name "$name" --network host \
  --cpuset-cpus "$cores" --cpuset-mems "$numa" "${memory[@]}" --user "$(id -u):$(id -g)" \
  -v "$data_dir/data:/var/lib/influxdb3/data" -v "$data_dir/plugins:/var/lib/influxdb3/plugins" \
  -e HOME=/tmp \
  --entrypoint influxdb3 "$image" serve \
  --node-id extbench --object-store file --data-dir /var/lib/influxdb3/data \
  --plugin-dir /var/lib/influxdb3/plugins --http-bind "$LISTEN_HOST:$http_port" \
  --without-auth --disable-telemetry-upload --log-filter warn >/dev/null
for _ in $(seq 1 90); do
  curl -sf "http://$LISTEN_HOST:$http_port/health" >/dev/null && break; sleep 1
done
curl -sf "http://$LISTEN_HOST:$http_port/health" >/dev/null || { echo "the server did not start" >&2; docker logs "$name" >&2; exit 1; }

id=$(docker inspect -f '{{.Id}}' "$name")
group="/sys/fs/cgroup/system.slice/docker-$id.scope"
[ -d "$group" ] || { echo "no cgroup at $group (is docker on the systemd cgroup driver?)" >&2; exit 1; }

siblings() {
  for core in ${cores//,/ }; do
    printf '%s:%s ' "$core" "$(cat "/sys/devices/system/cpu/cpu$core/topology/thread_siblings_list")"
  done
}
{ echo "image $image"
  echo "image_id $(docker inspect -f '{{.Image}}' "$name")"
  echo "version $(curl -sf "http://$LISTEN_HOST:$http_port/ping")"
  echo "plugin_sha256 $(sha256sum "$data_dir/plugins/$plugin_file" | cut -d' ' -f1)"
  echo "memory_limit ${MEMORY_LIMIT:-none}"
  echo "cpuset $cores mems $numa"
  echo "thread_siblings $(siblings)"
  echo "cpu_model $(lscpu | sed -n 's/^Model name: *//p')"
  echo "cgroup $group"
  echo "kernel $(uname -r)"; } > "$data_dir/versions.txt"
cat "$data_dir/versions.txt"
