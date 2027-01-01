#!/usr/bin/env bash
# Recipe of a single-node VictoriaMetrics server for
# `asapbench system-bench start <system file>` (systems/victoriametrics.yaml):
# a docker container pinned to the system file's cores. The harness reads its cgroup and
# replaces its stream-aggregation config over SSH (`--server-ssh-host`,
# `--server-cgroup-directory`, `--victoriametrics-stream-aggregation-config`)
# and reloads the config for each arm.
#
# Verbs: install, up, restart, storage, down.
#
# Settings, from the system file:
#   ASAPBENCH_LISTEN_ADDRESS   placement.listen_address
#   ASAPBENCH_PORT_HTTP        placement.ports.http
#   ASAPBENCH_VERSION_IMAGE    version.image, pinned by digest
#   ASAPBENCH_CORES, ASAPBENCH_MEMORY_NODE   resources.cores, resources.memory_node
#   ASAPBENCH_MEMORY_LIMIT     resources.memory_limit, such as 8g (left out: none); swap is not allowed on top
#   ASAPBENCH_DISK_READ_LIMIT, ASAPBENCH_DISK_WRITE_LIMIT   resources.disk_read_limit, resources.disk_write_limit: bytes
#                                   per second on the disk that holds the data, such as 50m (left out: none)
#   ASAPBENCH_SERVER_FLAGS     flags, each -name=value; one the recipe passes itself with a default
#                              (-retentionPeriod=100y, -loggerLevel=WARN, -streamAggr.keepInput=true)
#                              is replaced, and one for an address, -storageDataPath or
#                              -streamAggr.config is refused
#   ASAPBENCH_SETTING_READY_TIMEOUT_SECONDS   settings.ready_timeout_seconds, default 60
#   ASAPBENCH_SETTING_STOP_TIMEOUT_SECONDS    settings.stop_timeout_seconds, of restart and storage, default 10
#
# restart comes back empty, for repeated periodic runs.
#
# Every start begins from an empty state directory. The recipe only deletes a state
# directory the benchmark made (it holds the marker file). The
# container runs as the invoking user, with no CPU quota.

image=${ASAPBENCH_VERSION_IMAGE:?version.image}
container=asapbench-$ASAPBENCH_SYSTEM_NAME
data_dir=$ASAPBENCH_STATE_DIRECTORY
ready_timeout=$(seconds_setting ready_timeout_seconds 60)
stop_timeout=$(seconds_setting stop_timeout_seconds 10)

healthy() {
  curl -sf "http://$1/health" >/dev/null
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
  require_container_directory "$container" /storage "$data_dir/storage"
  docker stop -t "$stop_timeout" "$container" >/dev/null
  find "$data_dir/storage" -mindepth 1 -delete
  echo "[]" > "$data_dir/config/stream-aggregation.yaml"
  docker start "$container" >/dev/null
  wait_until "$ready_timeout" "$container" healthy "$(listen_address_of "$container")"
  write_deployment_record
}

storage() {
  measure_storage server "$container" "$data_dir/storage"
}

up() {
  [[ "$image" == *@sha256:* ]] || { echo "refused: version.image must be pinned by digest" >&2; exit 1; }
  http_port=${ASAPBENCH_PORT_HTTP:?placement.ports.http}
  refuse_flags flags "*Addr* storageDataPath streamAggr.config" ${server_flags[@]+"${server_flags[@]}"}
  with_default_flags -streamAggr.keepInput=true -retentionPeriod=100y -loggerLevel=WARN \
    -- ${server_flags[@]+"${server_flags[@]}"}
  container_resource_arguments "${ASAPBENCH_CORES:-}" "${ASAPBENCH_MEMORY_NODE:-}" "${ASAPBENCH_MEMORY_LIMIT:-}"
  require_own_state_directory
  docker rm -f "$container" >/dev/null 2>&1 || true
  new_state_directory
  mkdir -p "$data_dir/storage" "$data_dir/config"
  container_disk_limit_arguments "$data_dir/storage"
  # The config directory is bind-mounted (not the file), so the harness's
  # temporary-file-and-rename replacement is seen by the server.
  echo "[]" > "$data_dir/config/stream-aggregation.yaml"
  save_recipe_settings ""

  user=$(container_user)
  docker run -d --name "$container" --network host \
    ${resource_arguments[@]+"${resource_arguments[@]}"} ${disk_limit_arguments[@]+"${disk_limit_arguments[@]}"} \
    --user "$user" \
    -v "$data_dir/storage:/storage" -v "$data_dir/config:/config:ro" \
    "$image" \
    -httpListenAddr="$ASAPBENCH_LISTEN_ADDRESS:$http_port" -storageDataPath=/storage \
    -streamAggr.config=/config/stream-aggregation.yaml "${flags[@]}" >/dev/null
  wait_until "$ready_timeout" "$container" healthy "$ASAPBENCH_LISTEN_ADDRESS:$http_port"
  write_deployment_record
}

write_deployment_record() {
  group=$(container_cgroup "$container")
  require_memory_limit "$group" "${ASAPBENCH_MEMORY_LIMIT:-}"
  address=$(listen_address_of "$container")
  reported=$(curl -sf "http://$address/metrics" | sed -n 's/^vm_app_version{version="\([^"]*\)".*/\1/p')
  cat > "$ASAPBENCH_DEPLOYMENT_RECORD" <<EOF
{
  "reach": {
    "url": $(json_string "http://$address"),
    "stream_aggregation_config": $(json_string "$data_dir/config/stream-aggregation.yaml")
  },
  "cpu_and_memory": {"cgroup": {"directory": $(json_string "$group")}},
  "version": {
    "image": $(json_string "$(running_image_of "$container" "$image")"),
    "image_id": $(json_string "$(docker inspect -f '{{.Image}}' "$container")"),
    "reported": $(json_string "$reported")
  },
  "resources": {
    $(container_json_fields "$container" "$group")
  },
  "state_directory": $(json_string "$data_dir")
}
EOF
}
