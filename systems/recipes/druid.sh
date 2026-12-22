#!/usr/bin/env bash
# Verbs: install, up, down.
#
# Settings, from the system file:
#   ASAPBENCH_LISTEN_ADDRESS     placement.listen_address, the address the router is published on
#   ASAPBENCH_PORT_ROUTER        placement.ports.router
#   ASAPBENCH_VERSION_IMAGE      version.image, pinned by digest
#   ASAPBENCH_SETTING_TASK_HEAP  settings.task_heap: the heap of each ingestion task, e.g. 8g
#   ASAPBENCH_CORES, ASAPBENCH_MEMORY_NODE   resources.cores, resources.memory_node
#   ASAPBENCH_MOUNT_TABLE_FILES  mounts.table_files: a directory mounted read-only at the same path,
#                                for files ingestion reads

image=${ASAPBENCH_VERSION_IMAGE:?version.image}
container=asapbench-$ASAPBENCH_SYSTEM_NAME
data_dir=$ASAPBENCH_STATE_DIRECTORY
profile=conf/druid/single-server/medium

install() {
  [[ "$image" == *@sha256:* ]] || { echo "refused: version.image must be pinned by digest" >&2; exit 1; }
  docker image inspect "$image" >/dev/null 2>&1 || docker pull "$image"
}

down() {
  docker rm -f "$container" >/dev/null 2>&1 || true
}

up() {
  refuse_setting ASAPBENCH_MEMORY_LIMIT
  port=${ASAPBENCH_PORT_ROUTER:?placement.ports.router}
  task_heap=${ASAPBENCH_SETTING_TASK_HEAP:?settings.task_heap}
  [[ "$image" == *@sha256:* ]] || { echo "refused: version.image must be pinned by digest" >&2; exit 1; }
  [[ "$task_heap" =~ ^[0-9]+[kmgKMG]$ ]] || { echo "refused: settings.task_heap $task_heap is not a JVM size such as 8g" >&2; exit 1; }
  mounts=()
  if [ -n "${ASAPBENCH_MOUNT_TABLE_FILES:-}" ]; then
    data_directory=$(realpath "$ASAPBENCH_MOUNT_TABLE_FILES")
    mounts=(-v "$data_directory:$data_directory:ro")
  fi

  require_own_state_directory
  docker rm -f "$container" >/dev/null 2>&1 || true
  new_state_directory
  mkdir -p "$data_dir/var/tmp"

  pin=()
  [ -z "${ASAPBENCH_CORES:-}" ] || pin+=(--cpuset-cpus "$ASAPBENCH_CORES")
  [ -z "${ASAPBENCH_MEMORY_NODE:-}" ] || pin+=(--cpuset-mems "$ASAPBENCH_MEMORY_NODE")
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

  docker run -d --name "$container" -p "$ASAPBENCH_LISTEN_ADDRESS:$port:8888" \
    ${pin[@]+"${pin[@]}"} --user "$(id -u):$(id -g)" \
    -v "$data_dir/bin:/opt/druid/bin:ro" -v "$data_dir/conf:/opt/druid/conf:ro" -v "$data_dir/var:/opt/druid/var" \
    -v "$data_dir/passwd:/etc/passwd:ro" -v "$data_dir/group:/etc/group:ro" -e DRUID_LOG_DIR=/opt/druid/var/log \
    ${mounts[@]+"${mounts[@]}"} \
    --entrypoint bash "$image" -c '
      bin/run-zk conf &
      for service in coordinator-overlord broker router historical middleManager; do
        bin/run-druid "$service" "$0" &
      done
      wait -n' "$profile" >/dev/null
  url=http://$ASAPBENCH_LISTEN_ADDRESS:$port
  ready() {
    curl -sf -o /dev/null --max-time 5 -H 'Content-Type: application/json' "$url/druid/v2/sql/" \
      -d '{"query": "SELECT 1"}' &&
      workers=$(curl -sf --max-time 5 "$url/druid/indexer/v1/workers") && [ "$workers" != "[]" ]
  }
  for _ in $(seq 1 300); do
    ready && break
    [ "$(docker inspect -f '{{.State.Running}}' "$container")" = true ] || break
    sleep 1
  done
  ready || { echo "Druid did not start" >&2; docker logs "$container" >&2; exit 1; }

  group="/sys/fs/cgroup/system.slice/docker-$(docker inspect -f '{{.Id}}' "$container").scope"
  [ -d "$group" ] || { echo "no cgroup at $group (is docker on the systemd cgroup driver?)" >&2; exit 1; }
  image_id=$(docker inspect -f '{{.Image}}' "$container")
  if docker image inspect -f '{{range .RepoDigests}}{{println .}}{{end}}' "$image_id" | grep -q "@${image##*@}\$"; then
    running_image=$image
  else
    running_image=$(docker image inspect -f '{{index .RepoDigests 0}}' "$image_id")
  fi
  cores=$(docker inspect -f '{{.HostConfig.CpusetCpus}}' "$container")
  mems=$(docker inspect -f '{{.HostConfig.CpusetMems}}' "$container")
  cat > "$ASAPBENCH_DEPLOYMENT_RECORD" <<EOF
{
  "reach": {"url": $(json_string "$url")},
  "cpu_and_memory": {"cgroup": {"directory": $(json_string "$group")}},
  "version": {
    "image": $(json_string "$running_image"),
    "image_id": $(json_string "$image_id"),
    "reported": $(json_string "$(curl -sf "$url/status" | sed -n 's/.*"version":"\([^"]*\)".*/\1/p')"),
    "profile": $(json_string "$profile")
  },
  "resources": {
    "cores": $(json_string "$cores"),
    "memory_node": $(json_string "$mems"),
    "task_heap": $(json_string "$task_heap"),
    "thread_siblings": $(json_string "$(thread_siblings "$cores")"),
    "cpu_model": $(json_string "$(lscpu | sed -n 's/^Model name: *//p')"),
    "kernel": $(json_string "$(uname -r)")
  },
  "state_directory": $(json_string "$data_dir")
}
EOF
}
