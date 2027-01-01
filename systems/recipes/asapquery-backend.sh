#!/usr/bin/env bash
# Verbs: install (clones the repository at the commit and builds it into the install directory),
# up, restart, storage, down.
#
# Settings, from the system file:
#   ASAPBENCH_LISTEN_ADDRESS        placement.listen_address
#   ASAPBENCH_PORT_HTTP             placement.ports.http
#   ASAPBENCH_VERSION_REPOSITORY    version.repository
#   ASAPBENCH_VERSION_COMMIT        version.commit
#   ASAPBENCH_VERSION_BASE_IMAGE    version.base_image: the image the data plane runs in, pinned by
#                                   digest; its glibc must be at least the build host's
#   ASAPBENCH_SETTING_PLAN_FILE     settings.plan_file: the plan the data plane runs
#   ASAPBENCH_SETTING_PLANNER_COMMAND   settings.planner_command: the planner program, with its subcommand if any
#   ASAPBENCH_SETTING_SERVER_PROGRAM    settings.server_program: the data plane program, with its subcommand if any:
#                                   with one (asapdb serve), the server is configured through --set and --data-dir
#   ASAPBENCH_CORES, ASAPBENCH_MEMORY_NODE   resources.cores, resources.memory_node
#   ASAPBENCH_MEMORY_LIMIT          resources.memory_limit, such as 8g (left out: none); swap is not allowed on top
#   ASAPBENCH_DISK_READ_LIMIT, ASAPBENCH_DISK_WRITE_LIMIT   resources.disk_read_limit, resources.disk_write_limit: bytes
#                                   per second on the disk that holds the data, such as 50m (left out: none)
#   ASAPBENCH_SETTING_NO_FORWARD    settings.no_forward, default true: the data plane answers every query
#                                   itself or refuses it; false needs one of the next two
#   ASAPBENCH_SETTING_PROMETHEUS_URL   settings.prometheus_url: the server that answers forwarded queries
#   ASAPBENCH_SETTING_RAW_STORE_URL    settings.raw_store_url: a VictoriaMetrics server that also gets every
#                                   sample written to the data plane
#   ASAPBENCH_SETTING_READY_TIMEOUT_SECONDS   settings.ready_timeout_seconds, default 60
#   ASAPBENCH_SETTING_STOP_TIMEOUT_SECONDS    settings.stop_timeout_seconds, of restart and storage, default 10
#   ASAPBENCH_SERVER_FLAGS          flags: more data_plane arguments
#   ASAPBENCH_SETTING_STOP_TIMEOUT_SECONDS    settings.stop_timeout_seconds, of restart, default 10
#   ASAPBENCH_SERVER_FLAGS          flags: more data_plane arguments, but not those that set what the recipe sets
#
# restart comes back empty, for repeated periodic runs; it does not empty the server queries are
# forwarded to.

repository=${ASAPBENCH_VERSION_REPOSITORY:?version.repository}
commit=${ASAPBENCH_VERSION_COMMIT:?version.commit}
image=${ASAPBENCH_VERSION_BASE_IMAGE:?version.base_image}
build_dir=$ASAPBENCH_INSTALL_DIRECTORY
container=asapbench-$ASAPBENCH_SYSTEM_NAME
data_dir=$ASAPBENCH_STATE_DIRECTORY
planner_command=${ASAPBENCH_SETTING_PLANNER_COMMAND:?settings.planner_command}
planner=${planner_command%% *}
server_command=${ASAPBENCH_SETTING_SERVER_PROGRAM:?settings.server_program}
server=${server_command%% *}
programs=("$planner")
[ "$server" = "$planner" ] || programs+=("$server")
ready_timeout=$(seconds_setting ready_timeout_seconds 60)
stop_timeout=$(seconds_setting stop_timeout_seconds 10)

built() {
  local source=$build_dir/source
  [ -d "$source/.git" ] || { echo "no build in $build_dir; run: asapbench system-bench install $ASAPBENCH_SYSTEM_FILE" >&2; return 1; }
  [ "$(git -C "$source" rev-parse HEAD)" = "$commit" ] \
    || { echo "$source is not at $commit; run: asapbench system-bench install $ASAPBENCH_SYSTEM_FILE" >&2; return 1; }
  [ -f "$build_dir/build.txt" ] && [ "$(sed -n 's/^commit //p' "$build_dir/build.txt")" = "$commit" ] \
    || { echo "$build_dir has no finished build of $commit; run: asapbench system-bench install $ASAPBENCH_SYSTEM_FILE" >&2; return 1; }
  for binary in "${programs[@]}"; do
    [ -x "$build_dir/target/release/$binary" ] || { echo "no $binary in $build_dir; run: asapbench system-bench install $ASAPBENCH_SYSTEM_FILE" >&2; return 1; }
    [ "$(sha256sum "$build_dir/target/release/$binary" | cut -d' ' -f1)" = "$(sed -n "s/^${binary}_sha256 //p" "$build_dir/build.txt")" ] \
      || { echo "$build_dir/target/release/$binary is not the $binary $build_dir/build.txt records; run: asapbench system-bench install $ASAPBENCH_SYSTEM_FILE" >&2; return 1; }
  done
}

answering() {
  curl -sf "http://$1/-/ready" >/dev/null
}

listen_address_of() {
  docker inspect -f '{{range .Args}}{{println .}}{{end}}' "$1" | sed -n '/^--listen$/{n;p;}'
}

install() {
  [[ "$image" == *@sha256:* ]] || { echo "refused: version.base_image must be pinned by digest" >&2; exit 1; }
  if ! built 2>/dev/null; then
    source=$build_dir/source
    mkdir -p "$build_dir"
    [ -d "$source/.git" ] || git clone --quiet "$repository" "$source"
    git -C "$source" fetch --quiet origin "$commit"
    git -C "$source" checkout --quiet --detach "$commit"
    [ -z "$(git -C "$source" status --porcelain)" ] || { echo "refused: $source has local changes" >&2; exit 1; }
    rm -f "$build_dir/build.txt"
    (cd "$source" && cargo build --release --locked --target-dir "$build_dir/target" \
      "${programs[@]/#/-p}")
    { echo "commit $commit"
      echo "rustc $(cd "$source" && rustc --version)"
      for binary in "${programs[@]}"; do
        echo "${binary}_sha256 $(sha256sum "$build_dir/target/release/$binary" | cut -d' ' -f1)"
      done; } > "$build_dir/build.txt"
  fi
  cat "$build_dir/build.txt" >&2
  docker image inspect "$image" >/dev/null 2>&1 || docker pull "$image"
}

down() {
  docker rm -f "$container" >/dev/null 2>&1 || true
}

# The server's arguments, into server_arguments: where queries that the plan does not answer go, and where the
# views are kept.
set_server_arguments() {
  local prometheus_url=$1 raw_store_url=$2
  if [ "$server_command" != "$server" ]; then
    # shellcheck disable=SC2206
    server_arguments=(${server_command#* } --data-dir /views)
    [ -z "$prometheus_url" ] || server_arguments+=(--set "existing_database={type: prometheus, url: $(json_string "$prometheus_url"), ingest_through: existing_database}")
    [ -z "$raw_store_url" ] || server_arguments+=(--set "existing_database={type: victoriametrics, url: $(json_string "$raw_store_url"), ingest_through: asapdb}")
  elif [ -n "$prometheus_url" ]; then
    server_arguments=(--view-dir /views --prometheus-url "$prometheus_url")
  elif [ -n "$raw_store_url" ]; then
    server_arguments=(--view-dir /views --raw-store-url "$raw_store_url")
  else
    server_arguments=(--view-dir /views --no-forward)
  fi
}

# A server with subcommands also takes its settings from --config and --set: refuse there what the recipe sets, and so
# what the deployment record says.
refuse_server_settings() {
  local flag setting key next_is_setting=false
  for flag in "$@"; do
    if [ "$next_is_setting" = true ]; then
      setting=$flag next_is_setting=false
    elif [ "$flag" = --set ]; then
      next_is_setting=true
      continue
    elif [[ "$flag" == --set=* ]]; then
      setting=${flag#--set=}
    else
      refuse_flags flags config "$flag" || return 1
      continue
    fi
    key=${setting%%=*}
    case ${key//[[:space:]]/} in
      existing_database | existing_database.* | listen | listen.* | storage | storage.data_dir | storage.data_dir.*)
        refuse "flags: --set $setting sets what the recipe sets"
        return 1 ;;
    esac
  done
}

restart() {
  existing_state_directory
  require_container_directory "$container" /views "$data_dir/views"
  docker stop -t "$stop_timeout" "$container" >/dev/null
  find "$data_dir/views" -mindepth 1 -delete
  docker start "$container" >/dev/null
  wait_until "$ready_timeout" "$container" answering "$(listen_address_of "$container")"
  write_deployment_record
}

storage() {
  measure_storage server "$container" "$data_dir/views"
}

up() {
  http_port=${ASAPBENCH_PORT_HTTP:?placement.ports.http}
  plan=$(realpath "${ASAPBENCH_SETTING_PLAN_FILE:?settings.plan_file: the plan the data plane runs}")
  [[ "$image" == *@sha256:* ]] || { echo "refused: version.base_image must be pinned by digest" >&2; exit 1; }
  refuse_flags flags "plan listen view-dir data-dir workload no-forward prometheus-url raw-store-url" ${server_flags[@]+"${server_flags[@]}"}
  [ "$server_command" = "$server" ] || refuse_server_settings ${server_flags[@]+"${server_flags[@]}"}
  no_forward=$(true_or_false settings.no_forward "${ASAPBENCH_SETTING_NO_FORWARD:-true}")
  prometheus_url=${ASAPBENCH_SETTING_PROMETHEUS_URL:-}
  raw_store_url=${ASAPBENCH_SETTING_RAW_STORE_URL:-}
  if [ "$no_forward" = true ]; then
    [ -z "$prometheus_url$raw_store_url" ] \
      || { echo "refused: settings.prometheus_url and settings.raw_store_url need settings.no_forward: \"false\"" >&2; exit 1; }
  elif { [ -z "$prometheus_url" ] && [ -z "$raw_store_url" ]; } \
    || { [ -n "$prometheus_url" ] && [ -n "$raw_store_url" ]; }; then
    echo "refused: settings.no_forward: \"false\" needs one of settings.prometheus_url and settings.raw_store_url, where queries are forwarded to" >&2
    exit 1
  fi
  set_server_arguments "$prometheus_url" "$raw_store_url"
  container_resource_arguments "${ASAPBENCH_CORES:-}" "${ASAPBENCH_MEMORY_NODE:-}" "${ASAPBENCH_MEMORY_LIMIT:-}"
  built
  binary=$build_dir/target/release/$server

  require_own_state_directory
  docker rm -f "$container" >/dev/null 2>&1 || true
  new_state_directory
  mkdir -p "$data_dir/views"
  container_disk_limit_arguments "$data_dir/views"
  cp "$plan" "$data_dir/plan.json"
  save_recipe_settings "no_forward=$no_forward" "prometheus_url=$prometheus_url" "raw_store_url=$raw_store_url"

  user=$(container_user)
  docker run -d --name "$container" --network host \
    ${resource_arguments[@]+"${resource_arguments[@]}"} ${disk_limit_arguments[@]+"${disk_limit_arguments[@]}"} \
    --user "$user" \
    -v "$binary:/usr/local/bin/$server:ro" -v "$data_dir/plan.json:/plan.json:ro" \
    -v "$data_dir/views:/views" \
    "$image" "/usr/local/bin/$server" "${server_arguments[@]}" --plan /plan.json \
    --listen "$ASAPBENCH_LISTEN_ADDRESS:$http_port" ${server_flags[@]+"${server_flags[@]}"} >/dev/null
  wait_until "$ready_timeout" "$container" answering "$ASAPBENCH_LISTEN_ADDRESS:$http_port"
  write_deployment_record
}

write_deployment_record() {
  group=$(container_cgroup "$container")
  require_memory_limit "$group" "${ASAPBENCH_MEMORY_LIMIT:-}"
  address=$(listen_address_of "$container")
  cat > "$ASAPBENCH_DEPLOYMENT_RECORD" <<EOF
{
  "reach": {"url": $(json_string "http://$address")},
  "cpu_and_memory": {"cgroup": {"directory": $(json_string "$group")}},
  "version": {
    "repository": $(json_string "$(git -C "$build_dir/source" config --get remote.origin.url)"),
    "commit": $(json_string "$(sed -n 's/^commit //p' "$build_dir/build.txt")"),
    "base_image": $(json_string "$(running_image_of "$container" "$image")"),
    "data_plane_sha256": $(json_string "$(sha256sum "$build_dir/target/release/$server" | cut -d' ' -f1)"),
    "plan_sha256": $(json_string "$(sha256sum "$data_dir/plan.json" | cut -d' ' -f1)"),
    "data_plane_arguments": $(json_string "${ASAPBENCH_SERVER_FLAGS:-}")
  },
  "resources": {
    $(container_json_fields "$container" "$group")
  },
  "state_directory": $(json_string "$data_dir")
}
EOF
}
