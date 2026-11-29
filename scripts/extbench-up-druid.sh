#!/usr/bin/env bash
#   scripts/extbench-up-druid.sh up   <data-dir> <cores> <numa-node> <router-port> [<name>]
#   scripts/extbench-up-druid.sh down <data-dir> [<name>]
#
# Environment:
#   LISTEN_HOST     address the router is published on (required): a private (10/8,
#                   172.16/12, 192.168/16) or loopback address
#   IMAGE           the image, pinned by digest (default: Druid 37.0.0 below)
#   TASK_HEAP       the heap of each ingestion task, e.g. 8g (default: 8g)
#   DATA_DIRECTORY  a directory mounted read-only at the same path, for files ingestion reads
set -euo pipefail

marker=.extbench-data-dir
default_image=apache/druid@sha256:0116fb802786649fc3635d6d4ab5be4da8abee3edafbe95c7f358a564d4c82e8
profile=conf/druid/single-server/medium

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

action=${1:?up|down}; data_dir=$(realpath -m "${2:?data dir}")

if [ "$action" = down ]; then
  name=${3:-extbench-druid}
  docker rm -f "$name" >/dev/null 2>&1 || true
  exit 0
fi
[ "$action" = up ] || { echo "unknown action $action" >&2; exit 2; }

cores=${3:?cores}; numa=${4:?numa node}; port=${5:?router port}
name=${6:-extbench-druid}
image=${IMAGE:-$default_image}
task_heap=${TASK_HEAP:-8g}
: "${LISTEN_HOST:?set LISTEN_HOST to a private address}"
private_address "$LISTEN_HOST" || { echo "refused: LISTEN_HOST $LISTEN_HOST is not a private address" >&2; exit 1; }
[[ "$image" == *@sha256:* ]] || { echo "refused: IMAGE must be pinned by digest" >&2; exit 1; }
[[ "$task_heap" =~ ^[0-9]+[kmgKMG]$ ]] || { echo "refused: TASK_HEAP $task_heap is not a JVM size such as 8g" >&2; exit 1; }
mounts=()
if [ -n "${DATA_DIRECTORY:-}" ]; then
  data_directory=$(realpath "$DATA_DIRECTORY")
  mounts=(-v "$data_directory:$data_directory:ro")
fi

if [ -e "$data_dir" ]; then
  [ -f "$data_dir/$marker" ] || { echo "refused: $data_dir exists and was not made by this script" >&2; exit 1; }
  docker rm -f "$name" >/dev/null 2>&1 || true
  rm -rf "$data_dir"
fi
mkdir -p "$data_dir/var/tmp"; touch "$data_dir/$marker"

docker run --rm --user "$(id -u):$(id -g)" -v "$data_dir:/out" --entrypoint cp "$image" \
  -R /opt/druid/bin /opt/druid/conf /etc/passwd /etc/group /out/
printf '%s:x:%s:%s::/opt/druid:/bin/sh\n' "$(id -un)" "$(id -u)" "$(id -g)" >> "$data_dir/passwd"
printf '%s:x:%s:\n' "$(id -gn)" "$(id -g)" >> "$data_dir/group"
edit() {
  local file=$data_dir/$profile/$1 from=$2 to=$3
  grep -qF -- "$from" "$file" || { echo "no $from in $file" >&2; exit 1; }
  sed -i "s|$from|$to|" "$file"
}
edit middleManager/runtime.properties '"-Xms1g","-Xmx1g","-XX:MaxDirectMemorySize=1g"' \
  "\"-Xms$task_heap\",\"-Xmx$task_heap\",\"-XX:MaxDirectMemorySize=5g\""
edit historical/runtime.properties druid.historical.cache.useCache=true druid.historical.cache.useCache=false
edit historical/runtime.properties druid.historical.cache.populateCache=true druid.historical.cache.populateCache=false
edit historical/runtime.properties druid.processing.buffer.sizeBytes=500MiB druid.processing.buffer.sizeBytes=1000MiB
edit historical/jvm.config -XX:MaxDirectMemorySize=13g -XX:MaxDirectMemorySize=21g
echo druid.query.groupBy.maxMergingDictionarySize=5000000000 >> "$data_dir/$profile/historical/runtime.properties"

docker rm -f "$name" >/dev/null 2>&1 || true
docker run -d --name "$name" -p "$LISTEN_HOST:$port:8888" \
  --cpuset-cpus "$cores" --cpuset-mems "$numa" --user "$(id -u):$(id -g)" \
  -v "$data_dir/bin:/opt/druid/bin:ro" -v "$data_dir/conf:/opt/druid/conf:ro" -v "$data_dir/var:/opt/druid/var" \
  -v "$data_dir/passwd:/etc/passwd:ro" -v "$data_dir/group:/etc/group:ro" -e DRUID_LOG_DIR=/opt/druid/var/log \
  ${mounts[@]+"${mounts[@]}"} \
  --entrypoint bash "$image" -c '
    bin/run-zk conf &
    for service in coordinator-overlord broker router historical middleManager; do
      bin/run-druid "$service" "$0" &
    done
    wait -n' "$profile" >/dev/null
url=http://$LISTEN_HOST:$port
ready() {
  curl -sf -o /dev/null --max-time 5 -H 'Content-Type: application/json' "$url/druid/v2/sql/" \
    -d '{"query": "SELECT 1"}' &&
    workers=$(curl -sf --max-time 5 "$url/druid/indexer/v1/workers") && [ "$workers" != "[]" ]
}
for _ in $(seq 1 300); do
  ready && break
  [ "$(docker inspect -f '{{.State.Running}}' "$name")" = true ] || break
  sleep 1
done
ready || { echo "Druid did not start" >&2; docker logs "$name" >&2; exit 1; }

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
  echo "version $(curl -sf "$url/status" | sed -n 's/.*"version":"\([^"]*\)".*/\1/p')"
  echo "profile $profile"
  echo "task_heap $task_heap"
  echo "url $url"
  echo "cpuset $cores mems $numa"
  echo "thread_siblings $(siblings)"
  echo "cpu_model $(lscpu | sed -n 's/^Model name: *//p')"
  echo "cgroup $group"
  echo "kernel $(uname -r)"; } > "$data_dir/versions.txt"
cat "$data_dir/versions.txt"
