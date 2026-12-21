#!/usr/bin/env bash
# Recipe of a single-node VictoriaMetrics server for
# `approxbench system-bench start <system file>` (systems/victoriametrics.yaml):
# a docker container pinned to the system file's cores. The harness reads its cgroup and
# replaces its stream-aggregation config over SSH (`--server-ssh-host`,
# `--server-cgroup-directory`, `--victoriametrics-stream-aggregation-config`)
# and reloads the config for each arm.
#
# Verbs: install, up, restart, down.
#
# Settings, from the system file:
#   ASAPBENCH_LISTEN_ADDRESS   placement.listen_address
#   ASAPBENCH_PORT_HTTP        placement.ports.http
#   ASAPBENCH_VERSION_IMAGE    version.image, pinned by digest
#   ASAPBENCH_CORES, ASAPBENCH_MEMORY_NODE   resources.cores, resources.memory_node
#   ASAPBENCH_SERVER_FLAGS     flags
#
# Every start begins from an empty state directory. The recipe only deletes a state
# directory the benchmark made (it holds the marker file). The
# container runs as the invoking user, with no CPU quota and no memory limit.

image=${ASAPBENCH_VERSION_IMAGE:?version.image}
container=asapbench-$ASAPBENCH_SYSTEM_NAME
data_dir=$ASAPBENCH_STATE_DIRECTORY

wait_healthy() {
  for _ in $(seq 1 60); do
    curl -sf "http://$1/health" >/dev/null && return 0; sleep 1
  done
  curl -sf "http://$1/health" >/dev/null || { echo "the server did not start" >&2; docker logs "$2" >&2; exit 1; }
}

cgroup_of() {
  echo "/sys/fs/cgroup/system.slice/docker-$(docker inspect -f '{{.Id}}' "$1").scope"
}

listen_address_of() {
  docker inspect -f '{{range .Args}}{{println .}}{{end}}' "$1" | sed -n 's/^-httpListenAddr=//p'
}

install() {
  [[ "$image" == *@sha256:* ]] || { echo "refused: version.image must be pinned by digest" >&2; exit 1; }
  docker image inspect "$image" >/dev/null 2>&1 || docker pull "$image"
}

down() {
  docker rm -f "$container" >/dev/null 2>&1 || true
}

restart() {
  existing_state_directory
  storage=$(docker inspect -f '{{range .Mounts}}{{if eq .Destination "/storage"}}{{.Source}}{{end}}{{end}}' "$container") \
    || { echo "no container $container; start it with: approxbench system-bench start" >&2; exit 1; }
  [ -n "$storage" ] && [ "$(realpath "$storage")" = "$(realpath "$data_dir/storage")" ] \
    || { echo "refused: container $container keeps its data in ${storage:-no directory}, not $data_dir/storage" >&2; exit 1; }
  docker stop "$container" >/dev/null
  find "$data_dir/storage" -mindepth 1 -delete
  echo "[]" > "$data_dir/config/stream-aggregation.yaml"
  docker start "$container" >/dev/null
  wait_healthy "$(listen_address_of "$container")" "$container"
  write_deployment_record
}

up() {
  refuse_setting ASAPBENCH_MEMORY_LIMIT
  [[ "$image" == *@sha256:* ]] || { echo "refused: version.image must be pinned by digest" >&2; exit 1; }
  http_port=${ASAPBENCH_PORT_HTTP:?placement.ports.http}
  require_own_state_directory
  docker rm -f "$container" >/dev/null 2>&1 || true
  new_state_directory
  mkdir -p "$data_dir/storage" "$data_dir/config"
  # The config directory is bind-mounted (not the file), so the harness's
  # temporary-file-and-rename replacement is seen by the server.
  echo "[]" > "$data_dir/config/stream-aggregation.yaml"

  pin=()
  [ -z "${ASAPBENCH_CORES:-}" ] || pin+=(--cpuset-cpus "$ASAPBENCH_CORES")
  [ -z "${ASAPBENCH_MEMORY_NODE:-}" ] || pin+=(--cpuset-mems "$ASAPBENCH_MEMORY_NODE")
  docker run -d --name "$container" --network host \
    ${pin[@]+"${pin[@]}"} --user "$(id -u):$(id -g)" \
    -v "$data_dir/storage:/storage" -v "$data_dir/config:/config:ro" \
    "$image" \
    -httpListenAddr="$ASAPBENCH_LISTEN_ADDRESS:$http_port" -storageDataPath=/storage \
    -streamAggr.config=/config/stream-aggregation.yaml -streamAggr.keepInput=true \
    ${server_flags[@]+"${server_flags[@]}"} -retentionPeriod=100y \
    -loggerLevel=WARN >/dev/null
  wait_healthy "$ASAPBENCH_LISTEN_ADDRESS:$http_port" "$container"
  write_deployment_record
}

write_deployment_record() {
  group=$(cgroup_of "$container")
  [ -d "$group" ] || { echo "no cgroup at $group (is docker on the systemd cgroup driver?)" >&2; exit 1; }
  address=$(listen_address_of "$container")
  image_id=$(docker inspect -f '{{.Image}}' "$container")
  if docker image inspect -f '{{range .RepoDigests}}{{println .}}{{end}}' "$image_id" | grep -q "@${image##*@}\$"; then
    running_image=$image
  else
    running_image=$(docker image inspect -f '{{index .RepoDigests 0}}' "$image_id")
  fi
  reported=$(curl -sf "http://$address/metrics" | sed -n 's/^vm_app_version{version="\([^"]*\)".*/\1/p')
  cores=$(docker inspect -f '{{.HostConfig.CpusetCpus}}' "$container")
  mems=$(docker inspect -f '{{.HostConfig.CpusetMems}}' "$container")
  siblings=$(thread_siblings "$cores")
  cpu_model=$(lscpu | sed -n 's/^Model name: *//p')
  cat > "$ASAPBENCH_DEPLOYMENT_RECORD" <<EOF
{
  "reach": {
    "url": $(json_string "http://$address"),
    "stream_aggregation_config": $(json_string "$data_dir/config/stream-aggregation.yaml")
  },
  "cpu_and_memory": {"cgroup": {"directory": $(json_string "$group")}},
  "version": {
    "image": $(json_string "$running_image"),
    "image_id": $(json_string "$image_id"),
    "reported": $(json_string "$reported")
  },
  "resources": {
    "cores": $(json_string "$cores"),
    "memory_node": $(json_string "$mems"),
    "thread_siblings": $(json_string "$siblings"),
    "cpu_model": $(json_string "$cpu_model"),
    "kernel": $(json_string "$(uname -r)")
  },
  "state_directory": $(json_string "$data_dir")
}
EOF
}
