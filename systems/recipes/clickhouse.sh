#!/usr/bin/env bash
# Recipe of one measured ClickHouse server for
# `asapbench system-bench start <system file>` (systems/clickhouse.yaml): a
# docker container pinned to the system file's cores. The harness reads its
# cgroup over SSH (`--server-ssh-host`, `--server-cgroup-directory`).
#
# Verbs: install, up, restart, down. restart keeps the loaded data and only restarts the server, for cold
# one-shot runs.
#
# Settings, from the system file:
#   ASAPBENCH_LISTEN_ADDRESS          placement.listen_address
#   ASAPBENCH_PORT_HTTP               placement.ports.http
#   ASAPBENCH_VERSION_BINARY_URL      version.binary_url: the release asset that holds
#                                     usr/bin/clickhouse, or the binary itself
#   ASAPBENCH_VERSION_BINARY_SHA256   version.binary_sha256: the binary's sha256; a mismatch refuses
#   ASAPBENCH_VERSION_BASE_IMAGE      version.base_image: the image the binary runs in, pinned by digest
#   ASAPBENCH_CORES, ASAPBENCH_MEMORY_NODE   resources.cores, resources.memory_node
#   ASAPBENCH_MOUNT_TABLE_FILES       mounts.table_files: mounted read-only at the same path and made
#                                     the server's user_files_path, so file() reads the table files
#   ASAPBENCH_MEMORY_LIMIT            resources.memory_limit, such as 8g (left out: none); swap is not allowed on top
#   ASAPBENCH_SERVER_FLAGS            flags: more `--key=value` overrides; --logger.level (default warning),
#                                     --display_name and --user_files_path replace the recipe's, and
#                                     --listen_host, --path and the ports the recipe sets are refused
#   ASAPBENCH_SETTING_READY_TIMEOUT_SECONDS   settings.ready_timeout_seconds, default 60
#   ASAPBENCH_SETTING_STOP_TIMEOUT_SECONDS    settings.stop_timeout_seconds, default 120: a restart whose
#                                     server does not stop by itself in this time fails
#
# The harness reads the group from outside the container, so its reads are
# never charged to the server's group.
#
# Every start begins from an empty state directory. The recipe only deletes a
# state directory the benchmark made (it holds the marker file). The
# container runs as the invoking user, with no CPU quota (--cpus unset).
# ClickHouse runs on its embedded configuration: without a main config file
# it reads no config.d, so the few settings changed here are `--key=value` overrides. The embedded configuration also defines the
# native, MySQL, PostgreSQL and interserver ports (a port of 0 binds a random
# one), so they get the four ports after the HTTP port, on the listen address too.

binary_url=${ASAPBENCH_VERSION_BINARY_URL:?version.binary_url}
binary_sha256=${ASAPBENCH_VERSION_BINARY_SHA256:?version.binary_sha256}
base_image=${ASAPBENCH_VERSION_BASE_IMAGE:?version.base_image}
binary=$ASAPBENCH_INSTALL_DIRECTORY/clickhouse
container=asapbench-$ASAPBENCH_SYSTEM_NAME
data_dir=$ASAPBENCH_STATE_DIRECTORY
ready_timeout=$(seconds_setting ready_timeout_seconds 60)
stop_timeout=$(seconds_setting stop_timeout_seconds 120)

install() {
  [[ "$base_image" == *@sha256:* ]] || { echo "refused: version.base_image must be pinned by digest" >&2; exit 1; }
  if [ ! -f "$binary" ] || [ "$(sha256sum "$binary" | cut -d' ' -f1)" != "$binary_sha256" ] \
    || [ "$(cat "$binary.url" 2>/dev/null)" != "$binary_url" ]; then
    mkdir -p "$ASAPBENCH_INSTALL_DIRECTORY"
    download=$(mktemp -d "$ASAPBENCH_INSTALL_DIRECTORY/.download.XXXXXX")
    trap 'rm -rf "$download"' EXIT
    curl -fsSL --retry 3 -o "$download/asset" "$binary_url"
    case "$binary_url" in
      *.tgz | *.tar.gz)
        tar -xzf "$download/asset" -C "$download"
        found=$(find "$download" -path '*/usr/bin/clickhouse' -type f | head -n 1)
        [ -n "$found" ] || { echo "$binary_url holds no usr/bin/clickhouse" >&2; exit 1; } ;;
      *) found=$download/asset ;;
    esac
    actual=$(sha256sum "$found" | cut -d' ' -f1)
    [ "$actual" = "$binary_sha256" ] || { echo "binary sha256 $actual != $binary_sha256" >&2; exit 1; }
    chmod +x "$found"
    mv "$found" "$binary"
    echo "$binary_url" > "$binary.url"
  fi
  docker image inspect "$base_image" >/dev/null 2>&1 || docker pull "$base_image"
}

down() {
  docker rm -f "$container" >/dev/null 2>&1 || true
}

answering() {
  curl -sf "$url/ping" >/dev/null
}

query() {
  curl -sf "$url/" --data-binary "$1"
}

restart() {
  existing_state_directory
  require_container_directory "$container" /var/lib/clickhouse "$data_dir/db"
  stop_keeping_data "$container" "$stop_timeout"
  docker start "$container" >/dev/null
  url=$(saved_recipe_setting url)
  wait_until "$ready_timeout" "$container" answering
  write_deployment_record
}

up() {
  [[ "$base_image" == *@sha256:* ]] || { echo "refused: version.base_image must be pinned by digest" >&2; exit 1; }
  http_port=${ASAPBENCH_PORT_HTTP:?placement.ports.http}
  refuse_flags flags "listen_host listen_host[[]* path http_port tcp_port mysql_port postgresql_port interserver_http_port" \
    ${server_flags[@]+"${server_flags[@]}"}
  container_resource_arguments "${ASAPBENCH_CORES:-}" "${ASAPBENCH_MEMORY_NODE:-}" "${ASAPBENCH_MEMORY_LIMIT:-}"
  binary=$(realpath "$binary")
  actual=$(sha256sum "$binary" | cut -d' ' -f1)
  [ "$actual" = "$binary_sha256" ] || { echo "binary sha256 $actual != $binary_sha256" >&2; exit 1; }
  require_own_state_directory
  docker rm -f "$container" >/dev/null 2>&1 || true
  new_state_directory
  mkdir -p "$data_dir/db"
  url=http://$ASAPBENCH_LISTEN_ADDRESS:$http_port
  save_recipe_settings "url=$url"

  mounts=(); table_files=()
  if [ -n "${ASAPBENCH_MOUNT_TABLE_FILES:-}" ]; then
    table_files_directory=$(realpath "$ASAPBENCH_MOUNT_TABLE_FILES")
    mounts=(-v "$table_files_directory:$table_files_directory:ro")
    table_files=(--user_files_path="$table_files_directory/")
  fi
  with_default_flags --logger.level=warning --display_name="$container" ${table_files[@]+"${table_files[@]}"} \
    -- ${server_flags[@]+"${server_flags[@]}"}
  user=$(container_user)
  docker run -d --name "$container" --network host \
    ${resource_arguments[@]+"${resource_arguments[@]}"} --user "$user" \
    -v "$binary:/usr/bin/clickhouse:ro" -v "$data_dir/db:/var/lib/clickhouse" \
    ${mounts[@]+"${mounts[@]}"} -w /var/lib/clickhouse \
    "$base_image" /usr/bin/clickhouse server -- --path=/var/lib/clickhouse/ \
    --http_port="$http_port" --tcp_port=$((http_port + 1)) --mysql_port=$((http_port + 2)) \
    --postgresql_port=$((http_port + 3)) --interserver_http_port=$((http_port + 4)) \
    --listen_host="$ASAPBENCH_LISTEN_ADDRESS" "${flags[@]}" >/dev/null
  wait_until "$ready_timeout" "$container" answering
  write_deployment_record
}

write_deployment_record() {
  group=$(container_cgroup "$container")
  require_memory_limit "$group" "${ASAPBENCH_MEMORY_LIMIT:-}"
  cat > "$ASAPBENCH_DEPLOYMENT_RECORD" <<EOF
{
  "reach": {"url": $(json_string "$url")},
  "cpu_and_memory": {"cgroup": {"directory": $(json_string "$group")}},
  "version": {
    "binary_url": $(json_string "$(cat "$ASAPBENCH_INSTALL_DIRECTORY/clickhouse.url" 2>/dev/null)"),
    "binary_sha256": $(json_string "$(sha256sum "$binary" | cut -d' ' -f1)"),
    "base_image": $(json_string "$(running_image_of "$container" "$base_image")"),
    "reported": $(json_string "$(query "SELECT version()")"),
    "git_hash": $(json_string "$(query "SELECT value FROM system.build_options WHERE name = 'VERSION_GITHASH'")")
  },
  "resources": {
    $(container_json_fields "$container" "$group")
  },
  "state_directory": $(json_string "$data_dir")
}
EOF
}
