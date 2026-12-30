#!/usr/bin/env bash
# Verbs: install (clones the repository at the commit and builds it into the install directory),
# up, restart, down. restart comes back empty, both the query engine and the raw store, for repeated
# periodic runs.
#
# Settings, from the system file:
#   ASAPBENCH_LISTEN_ADDRESS        placement.listen_address
#   ASAPBENCH_PORT_QUERY, ASAPBENCH_PORT_INGEST, ASAPBENCH_PORT_RAW_STORE
#                                   placement.ports.query, .ingest, .raw_store
#   ASAPBENCH_VERSION_REPOSITORY, ASAPBENCH_VERSION_COMMIT   version.repository, version.commit
#   ASAPBENCH_VERSION_BASE_IMAGE, ASAPBENCH_VERSION_RAW_STORE_IMAGE
#                                   version.base_image, version.raw_store_image, pinned by digest
#   ASAPBENCH_SETTING_PLANNER_OUTPUT   settings.planner_output: the directory asap-planner wrote
#   ASAPBENCH_SETTING_DATA_INGESTION_INTERVAL_MS   settings.data_ingestion_interval_ms
#   ASAPBENCH_SETTING_FORWARD_UNSUPPORTED_QUERIES  settings.forward_unsupported_queries, default true: the
#                                   raw store answers the queries the query engine cannot
#   ASAPBENCH_SETTING_FORWARD_TIMEOUT_SECONDS      settings.forward_timeout_seconds, of a forwarded query
#                                   (left out: the query engine's default)
#   ASAPBENCH_SETTING_RAW_STORE_FLAGS   settings.raw_store_flags: flags of the raw store separated by spaces;
#                                   -retentionPeriod (default 100y) and -loggerLevel (default WARN) replace the
#                                   recipe's, and those for an address or -storageDataPath are refused
#   ASAPBENCH_CORES, ASAPBENCH_MEMORY_NODE   resources.cores, resources.memory_node, of both containers
#   ASAPBENCH_SETTING_QUERY_ENGINE_CORES, ASAPBENCH_SETTING_RAW_STORE_CORES   settings.query_engine_cores,
#                                   settings.raw_store_cores, default resources.cores; with resources.cores
#                                   the two together must be those cores
#   ASAPBENCH_SETTING_QUERY_ENGINE_MEMORY_NODE, ASAPBENCH_SETTING_RAW_STORE_MEMORY_NODE
#                                   settings.query_engine_memory_node, settings.raw_store_memory_node, likewise
#   ASAPBENCH_SETTING_QUERY_ENGINE_MEMORY_LIMIT, ASAPBENCH_SETTING_RAW_STORE_MEMORY_LIMIT
#                                   settings.query_engine_memory_limit, settings.raw_store_memory_limit, such as
#                                   8g (left out: none); swap is not allowed on top
#   ASAPBENCH_SETTING_READY_TIMEOUT_SECONDS   settings.ready_timeout_seconds, of each container, default 60
#   ASAPBENCH_SETTING_STOP_TIMEOUT_SECONDS    settings.stop_timeout_seconds, of restart, default 10
#   ASAPBENCH_SERVER_FLAGS          flags: KEY=VALUE overrides of the query engine's configuration

repository=${ASAPBENCH_VERSION_REPOSITORY:?version.repository}
commit=${ASAPBENCH_VERSION_COMMIT:?version.commit}
image=${ASAPBENCH_VERSION_BASE_IMAGE:?version.base_image}
raw_store_image=${ASAPBENCH_VERSION_RAW_STORE_IMAGE:?version.raw_store_image}
build_dir=$ASAPBENCH_INSTALL_DIRECTORY
network=asapbench-$ASAPBENCH_SYSTEM_NAME
engine=asapbench-query-engine-$ASAPBENCH_SYSTEM_NAME
store=asapbench-raw-store-$ASAPBENCH_SYSTEM_NAME
data_dir=$ASAPBENCH_STATE_DIRECTORY
binaries=(asap-planner query_engine_rust)
planned_files=(inference_config.yaml streaming_config.yaml)
ready_timeout=$(seconds_setting ready_timeout_seconds 60)
stop_timeout=$(seconds_setting stop_timeout_seconds 10)
engine_cores=${ASAPBENCH_SETTING_QUERY_ENGINE_CORES:-${ASAPBENCH_CORES:-}}
store_cores=${ASAPBENCH_SETTING_RAW_STORE_CORES:-${ASAPBENCH_CORES:-}}
engine_memory_node=${ASAPBENCH_SETTING_QUERY_ENGINE_MEMORY_NODE:-${ASAPBENCH_MEMORY_NODE:-}}
store_memory_node=${ASAPBENCH_SETTING_RAW_STORE_MEMORY_NODE:-${ASAPBENCH_MEMORY_NODE:-}}
engine_memory_limit=${ASAPBENCH_SETTING_QUERY_ENGINE_MEMORY_LIMIT:-}
store_memory_limit=${ASAPBENCH_SETTING_RAW_STORE_MEMORY_LIMIT:-}

sha256_of() {
  sha256sum "$1" | cut -d' ' -f1
}

recorded_sha256() {
  sed -n "s/^${1//-/_}_sha256 //p" "$build_dir/build.txt"
}

built() {
  local source=$build_dir/source binary
  local again="run: asapbench system-bench install $ASAPBENCH_SYSTEM_FILE"
  [ -d "$source/.git" ] || { echo "no build in $build_dir; $again" >&2; return 1; }
  [ "$(git -C "$source" rev-parse HEAD)" = "$commit" ] || { echo "$source is not at $commit; $again" >&2; return 1; }
  [ -f "$build_dir/build.txt" ] && [ "$(sed -n 's/^commit //p' "$build_dir/build.txt")" = "$commit" ] \
    || { echo "$build_dir has no finished build of $commit; $again" >&2; return 1; }
  for binary in "${binaries[@]}"; do
    [ -x "$build_dir/target/release/$binary" ] || { echo "no $binary in $build_dir; $again" >&2; return 1; }
    [ "$(sha256_of "$build_dir/target/release/$binary")" = "$(recorded_sha256 "$binary")" ] \
      || { echo "$build_dir/target/release/$binary is not the $binary $build_dir/build.txt records; $again" >&2; return 1; }
  done
}

pinned() {
  local pinned_image
  for pinned_image in "$image" "$raw_store_image"; do
    [[ "$pinned_image" == *@sha256:* ]] || { echo "refused: $pinned_image must be pinned by digest" >&2; exit 1; }
  done
}

published() {
  docker port "$1" "$2/tcp" | head -n 1
}

store_answering() {
  curl -sf -o /dev/null --max-time 5 "http://$(published "$store" 8428)/health"
}

engine_answering() {
  local fail=-f
  [ "$(saved_recipe_setting forward_unsupported_queries)" = true ] || fail=-s
  curl -s "$fail" -o /dev/null --max-time 5 "http://$(published "$engine" 8088)/api/v1/query?query=1"
}

install() {
  pinned
  if ! built 2>/dev/null; then
    source=$build_dir/source
    mkdir -p "$build_dir"
    [ -d "$source/.git" ] || git clone --quiet "$repository" "$source"
    git -C "$source" fetch --quiet origin "$commit"
    git -C "$source" checkout --quiet --detach "$commit"
    [ -z "$(git -C "$source" status --porcelain)" ] || { echo "refused: $source has local changes" >&2; exit 1; }
    rm -f "$build_dir/build.txt"
    (cd "$source" && cargo build --release --locked --target-dir "$build_dir/target" -p asap_planner --bin asap-planner)
    (cd "$source" && cargo build --release --locked --target-dir "$build_dir/target" -p query_engine_rust --bin query_engine_rust)
    { echo "commit $commit"
      echo "rustc $(cd "$source" && rustc --version)"
      for binary in "${binaries[@]}"; do
        echo "${binary//-/_}_sha256 $(sha256_of "$build_dir/target/release/$binary")"
      done; } > "$build_dir/build.txt"
  fi
  cat "$build_dir/build.txt" >&2
  docker image inspect "$image" >/dev/null 2>&1 || docker pull "$image"
  docker image inspect "$raw_store_image" >/dev/null 2>&1 || docker pull "$raw_store_image"
}

down() {
  docker rm -f "$engine" "$store" >/dev/null 2>&1 || true
  docker network rm "$network" >/dev/null 2>&1 || true
}

restart() {
  existing_state_directory
  require_container_directory "$engine" /output "$data_dir/output"
  require_container_directory "$store" /storage "$data_dir/raw-store"
  docker stop -t "$stop_timeout" "$engine" >/dev/null
  docker stop -t "$stop_timeout" "$store" >/dev/null
  find "$data_dir/raw-store" "$data_dir/output" -mindepth 1 -delete
  docker start "$store" >/dev/null
  wait_until "$ready_timeout" "$store" store_answering
  docker start "$engine" >/dev/null
  wait_until "$ready_timeout" "$engine" engine_answering
  write_deployment_record
}

up() {
  [ -z "${ASAPBENCH_MEMORY_LIMIT:-}" ] \
    || { echo "refused: resources.memory_limit $ASAPBENCH_MEMORY_LIMIT: this system is two containers; give settings.query_engine_memory_limit and settings.raw_store_memory_limit" >&2; exit 1; }
  query_port=${ASAPBENCH_PORT_QUERY:?placement.ports.query}
  ingest_port=${ASAPBENCH_PORT_INGEST:?placement.ports.ingest}
  store_port=${ASAPBENCH_PORT_RAW_STORE:?placement.ports.raw_store}
  planned=$(realpath "${ASAPBENCH_SETTING_PLANNER_OUTPUT:?settings.planner_output: the directory asap-planner wrote}")
  interval=${ASAPBENCH_SETTING_DATA_INGESTION_INTERVAL_MS:?settings.data_ingestion_interval_ms}
  [[ "$interval" =~ ^[1-9][0-9]*$ ]] \
    || { echo "refused: settings.data_ingestion_interval_ms $interval is not a positive number of milliseconds" >&2; exit 1; }
  for file in "${planned_files[@]}"; do
    [ -f "$planned/$file" ] || { echo "no $file in $planned, the planner's output" >&2; exit 1; }
  done
  for flag in ${server_flags[@]+"${server_flags[@]}"}; do
    case $flag in
      output_dir=* | data_ingestion_interval_ms=* | http_server.* | ingest.* | backend.* | inference_config=* | streaming_config=*)
        echo "refused: flags: $flag sets what the recipe sets" >&2; exit 1 ;;
      *=*) ;;
      *) echo "refused: flags: $flag is not KEY=VALUE, an override of the query engine's configuration" >&2; exit 1 ;;
    esac
  done
  raw_store_flags=()
  read -r -a raw_store_flags <<<"${ASAPBENCH_SETTING_RAW_STORE_FLAGS:-}"
  refuse_flags settings.raw_store_flags "*Addr* storageDataPath" ${raw_store_flags[@]+"${raw_store_flags[@]}"}
  with_default_flags -retentionPeriod=100y -loggerLevel=WARN -- ${raw_store_flags[@]+"${raw_store_flags[@]}"}
  forward=$(true_or_false settings.forward_unsupported_queries "${ASAPBENCH_SETTING_FORWARD_UNSUPPORTED_QUERIES:-true}")
  forward_timeout=""
  [ -z "${ASAPBENCH_SETTING_FORWARD_TIMEOUT_SECONDS:-}" ] || forward_timeout=$(seconds_setting forward_timeout_seconds 30)
  container_resource_arguments "$store_cores" "$store_memory_node" "$store_memory_limit"
  store_resource_arguments=(${resource_arguments[@]+"${resource_arguments[@]}"})
  container_resource_arguments "$engine_cores" "$engine_memory_node" "$engine_memory_limit"
  pinned
  built

  require_own_state_directory
  down
  new_state_directory
  mkdir -p "$data_dir/raw-store" "$data_dir/output" "$data_dir/planned"
  for file in "${planned_files[@]}"; do
    cp "$planned/$file" "$data_dir/planned/$file"
  done
  {
    echo "output_dir: /output"
    echo "data_ingestion_interval_ms: $interval"
    echo "http_server: {port: 8088}"
    echo "backend: {type: prometheus, server: \"http://$store:8428\", health_endpoint: /health, forward_unsupported_queries: $forward${forward_timeout:+, fallback_timeout_secs: $forward_timeout}}"
    echo "ingest: {type: http_remote_write, port: 9090}"
    echo "inference_config: /planned/inference_config.yaml"
    echo "streaming_config: /planned/streaming_config.yaml"
  } > "$data_dir/engine-config.yaml"
  save_recipe_settings "forward_unsupported_queries=$forward" "forward_timeout_seconds=$forward_timeout" \
    "raw_store_flags=${flags[*]}"

  docker network create "$network" >/dev/null
  user=$(container_user)
  docker run -d --name "$store" --network "$network" -p "$ASAPBENCH_LISTEN_ADDRESS:$store_port:8428" \
    ${store_resource_arguments[@]+"${store_resource_arguments[@]}"} --user "$user" -v "$data_dir/raw-store:/storage" \
    "$raw_store_image" -storageDataPath=/storage "${flags[@]}" >/dev/null
  wait_until "$ready_timeout" "$store" store_answering
  docker run -d --name "$engine" --network "$network" \
    -p "$ASAPBENCH_LISTEN_ADDRESS:$query_port:8088" -p "$ASAPBENCH_LISTEN_ADDRESS:$ingest_port:9090" \
    ${resource_arguments[@]+"${resource_arguments[@]}"} --user "$user" \
    -v "$build_dir/target/release/query_engine_rust:/usr/local/bin/query_engine_rust:ro" \
    -v "$data_dir/engine-config.yaml:/engine-config.yaml:ro" -v "$data_dir/planned:/planned:ro" \
    -v "$data_dir/output:/output" \
    "$image" /usr/local/bin/query_engine_rust --config-file /engine-config.yaml \
    ${server_flags[@]+"${server_flags[@]}"} >/dev/null
  wait_until "$ready_timeout" "$engine" engine_answering
  write_deployment_record
}

write_deployment_record() {
  engine_group=$(container_cgroup "$engine")
  store_group=$(container_cgroup "$store")
  require_memory_limit "$engine_group" "$engine_memory_limit"
  require_memory_limit "$store_group" "$store_memory_limit"
  store_address=$(published "$store" 8428)
  reported=$(curl -sf "http://$store_address/metrics" | sed -n 's/^vm_app_version{version="\([^"]*\)".*/\1/p')
  engine_cores=$(docker inspect -f '{{.HostConfig.CpusetCpus}}' "$engine")
  store_cores=$(docker inspect -f '{{.HostConfig.CpusetCpus}}' "$store")
  engine_memory_node=$(docker inspect -f '{{.HostConfig.CpusetMems}}' "$engine")
  store_memory_node=$(docker inspect -f '{{.HostConfig.CpusetMems}}' "$store")
  cores=$(union_of_cores "$engine_cores" "$store_cores")
  cat > "$ASAPBENCH_DEPLOYMENT_RECORD" <<RECORD
{
  "reach": {
    "url": $(json_string "http://$(published "$engine" 8088)"),
    "ingest_url": $(json_string "http://$(published "$engine" 9090)"),
    "raw_store_url": $(json_string "http://$store_address")
  },
  "components": [
    {"name": "query_engine", "machine": $(json_string "$ASAPBENCH_MACHINE"), "cgroup_directory": $(json_string "$engine_group")},
    {"name": "raw_store", "machine": $(json_string "$ASAPBENCH_MACHINE"), "cgroup_directory": $(json_string "$store_group")}
  ],
  "version": {
    "repository": $(json_string "$(git -C "$build_dir/source" remote get-url origin)"),
    "commit": $(json_string "$(sed -n 's/^commit //p' "$build_dir/build.txt")"),
    "base_image": $(json_string "$(running_image_of "$engine" "$image")"),
    "raw_store_image": $(json_string "$(running_image_of "$store" "$raw_store_image")"),
    "raw_store_reported": $(json_string "$reported"),
    "asap_planner_sha256": $(json_string "$(sha256_of "$build_dir/target/release/asap-planner")"),
    "query_engine_rust_sha256": $(json_string "$(sha256_of "$build_dir/target/release/query_engine_rust")"),
    "inference_config_sha256": $(json_string "$(sha256_of "$data_dir/planned/inference_config.yaml")"),
    "streaming_config_sha256": $(json_string "$(sha256_of "$data_dir/planned/streaming_config.yaml")"),
    "data_ingestion_interval_ms": $(json_string "$(sed -n 's/^data_ingestion_interval_ms: //p' "$data_dir/engine-config.yaml")"),
    "query_engine_arguments": $(json_string "${ASAPBENCH_SERVER_FLAGS:-}"),
    "raw_store_arguments": $(json_string "$(saved_recipe_setting raw_store_flags)")
  },
  "resources": {
    "cores": $(json_string "$cores"),
    "memory_node": $(json_string "$(union_of_cores "$engine_memory_node" "$store_memory_node")"),
    "query_engine_cores": $(json_string "$engine_cores"),
    "query_engine_memory_node": $(json_string "$engine_memory_node"),
    "query_engine_memory_limit": $(json_string "$(cgroup_memory_limit "$engine_group")"),
    "raw_store_cores": $(json_string "$store_cores"),
    "raw_store_memory_node": $(json_string "$store_memory_node"),
    "raw_store_memory_limit": $(json_string "$(cgroup_memory_limit "$store_group")"),
    "thread_siblings": $(json_string "$(thread_siblings "$cores")"),
    $(machine_json_fields)
  },
  "state_directory": $(json_string "$data_dir")
}
RECORD
}
