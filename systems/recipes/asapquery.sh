#!/usr/bin/env bash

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

sha256_of() {
  sha256sum "$1" | cut -d' ' -f1
}

recorded_sha256() {
  sed -n "s/^${1//-/_}_sha256 //p" "$build_dir/build.txt"
}

built() {
  local source=$build_dir/source binary
  local again="run: approxbench system-bench install $ASAPBENCH_SYSTEM_FILE"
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

cgroup_of() {
  echo "/sys/fs/cgroup/system.slice/docker-$(docker inspect -f '{{.Id}}' "$1").scope"
}

running_image_of() {
  local container=$1 pinned_image=$2 image_id
  image_id=$(docker inspect -f '{{.Image}}' "$container")
  if docker image inspect -f '{{range .RepoDigests}}{{println .}}{{end}}' "$image_id" | grep -q "@${pinned_image##*@}\$"; then
    echo "$pinned_image"
  else
    docker image inspect -f '{{index .RepoDigests 0}}' "$image_id"
  fi
}

published() {
  docker port "$1" "$2/tcp" | head -n 1
}

wait_answering() {
  local url=$1 container=$2
  for _ in $(seq 1 60); do
    curl -sf -o /dev/null --max-time 5 "$url" && return 0
    [ "$(docker inspect -f '{{.State.Running}}' "$container")" = true ] || break
    sleep 1
  done
  curl -sf -o /dev/null --max-time 5 "$url" || { echo "$container did not start" >&2; docker logs "$container" >&2; exit 1; }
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

up() {
  refuse_setting ASAPBENCH_MEMORY_LIMIT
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
    echo "backend: {type: prometheus, server: \"http://$store:8428\", health_endpoint: /health, forward_unsupported_queries: true}"
    echo "ingest: {type: http_remote_write, port: 9090}"
    echo "inference_config: /planned/inference_config.yaml"
    echo "streaming_config: /planned/streaming_config.yaml"
  } > "$data_dir/engine-config.yaml"

  pin=()
  [ -z "${ASAPBENCH_CORES:-}" ] || pin+=(--cpuset-cpus "$ASAPBENCH_CORES")
  [ -z "${ASAPBENCH_MEMORY_NODE:-}" ] || pin+=(--cpuset-mems "$ASAPBENCH_MEMORY_NODE")
  docker network create "$network" >/dev/null
  docker run -d --name "$store" --network "$network" -p "$ASAPBENCH_LISTEN_ADDRESS:$store_port:8428" \
    ${pin[@]+"${pin[@]}"} --user "$(id -u):$(id -g)" -v "$data_dir/raw-store:/storage" \
    "$raw_store_image" -storageDataPath=/storage -retentionPeriod=100y -loggerLevel=WARN \
    ${raw_store_flags[@]+"${raw_store_flags[@]}"} >/dev/null
  wait_answering "http://$ASAPBENCH_LISTEN_ADDRESS:$store_port/health" "$store"
  docker run -d --name "$engine" --network "$network" \
    -p "$ASAPBENCH_LISTEN_ADDRESS:$query_port:8088" -p "$ASAPBENCH_LISTEN_ADDRESS:$ingest_port:9090" \
    ${pin[@]+"${pin[@]}"} --user "$(id -u):$(id -g)" \
    -v "$build_dir/target/release/query_engine_rust:/usr/local/bin/query_engine_rust:ro" \
    -v "$data_dir/engine-config.yaml:/engine-config.yaml:ro" -v "$data_dir/planned:/planned:ro" \
    -v "$data_dir/output:/output" \
    "$image" /usr/local/bin/query_engine_rust --config-file /engine-config.yaml \
    ${server_flags[@]+"${server_flags[@]}"} >/dev/null
  wait_answering "http://$ASAPBENCH_LISTEN_ADDRESS:$query_port/api/v1/query?query=1" "$engine"
  write_deployment_record
}

write_deployment_record() {
  engine_group=$(cgroup_of "$engine")
  store_group=$(cgroup_of "$store")
  for group in "$engine_group" "$store_group"; do
    [ -d "$group" ] || { echo "no cgroup at $group (is docker on the systemd cgroup driver?)" >&2; exit 1; }
  done
  store_address=$(published "$store" 8428)
  reported=$(curl -sf "http://$store_address/metrics" | sed -n 's/^vm_app_version{version="\([^"]*\)".*/\1/p')
  cores=$(docker inspect -f '{{.HostConfig.CpusetCpus}}' "$engine")
  mems=$(docker inspect -f '{{.HostConfig.CpusetMems}}' "$engine")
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
    "raw_store_arguments": $(json_string "${ASAPBENCH_SETTING_RAW_STORE_FLAGS:-}")
  },
  "resources": {
    "cores": $(json_string "$cores"),
    "memory_node": $(json_string "$mems"),
    "thread_siblings": $(json_string "$(thread_siblings "$cores")"),
    "cpu_model": $(json_string "$(lscpu | sed -n 's/^Model name: *//p')"),
    "kernel": $(json_string "$(uname -r)")
  },
  "state_directory": $(json_string "$data_dir")
}
RECORD
}
