#!/usr/bin/env bash
# Verbs: install, up, restart, down. restart keeps the loaded data and only restarts the server, for cold
# one-shot runs.
#
# Settings, from the system file:
#   ASAPBENCH_LISTEN_ADDRESS     placement.listen_address: clients on its network connect without a
#                                password (its interface's network, at most the private or loopback
#                                block it is in)
#   ASAPBENCH_PORT_POSTGRESQL    placement.ports.postgresql
#   ASAPBENCH_SETTING_TRUSTED_NETWORK   settings.trusted_network: the network whose clients connect
#                                without a password instead, e.g. 10.0.0.0/24 for a listen address on a
#                                /32 interface; it must lie inside 10/8, 172.16/12, 192.168/16 or 127/8
#   ASAPBENCH_VERSION_IMAGE      version.image, pinned by digest
#   ASAPBENCH_SETTING_DATABASE   settings.database: the database created with both extensions
#   ASAPBENCH_SETTING_TUNE_MEMORY   settings.tune_memory: the memory timescaledb-tune sizes the settings
#                                for, e.g. 32GB (left out: resources.memory_limit, or without one all of
#                                this host's)
#   ASAPBENCH_SETTING_SHM_SIZE   settings.shm_size: the size of /dev/shm, e.g. 16g, default half of
#                                resources.memory_limit, or without one half of this host's memory
#   ASAPBENCH_SETTING_ENCODING, ASAPBENCH_SETTING_LOCALE   settings.encoding, default UTF8, and
#                                settings.locale, default C.UTF-8, of initdb
#   ASAPBENCH_CORES, ASAPBENCH_MEMORY_NODE   resources.cores, resources.memory_node
#   ASAPBENCH_MOUNT_TABLE_FILES  mounts.table_files: a directory mounted read-only at the same path,
#                                for files the server reads
#   ASAPBENCH_MEMORY_LIMIT       resources.memory_limit, such as 32g (left out: none); swap is not allowed on top
#   ASAPBENCH_SERVER_FLAGS       flags: more postgres arguments, one per line, such as -c and then
#                                max_parallel_workers_per_gather=8, or --max_parallel_workers_per_gather=8;
#                                those for addresses, the port and the data directory are refused
#   ASAPBENCH_SETTING_READY_TIMEOUT_SECONDS   settings.ready_timeout_seconds, default 60
#   ASAPBENCH_SETTING_STOP_TIMEOUT_SECONDS    settings.stop_timeout_seconds, default 120: a restart whose
#                                server does not stop by itself in this time fails

image=${ASAPBENCH_VERSION_IMAGE:?version.image}
container=asapbench-$ASAPBENCH_SYSTEM_NAME
data_dir=$ASAPBENCH_STATE_DIRECTORY
ready_timeout=$(seconds_setting ready_timeout_seconds 60)
stop_timeout=$(seconds_setting stop_timeout_seconds 120)

private_block() {
  local a b c d
  IFS=. read -r a b c d <<<"$1" || return 1
  for octet in "$a" "$b" "$c" "$d"; do
    [[ "$octet" =~ ^[0-9]+$ ]] && [ "$((10#$octet))" -le 255 ] || return 1
  done
  a=$((10#$a)); b=$((10#$b))
  [ "$a" = 10 ] && { echo 8; return 0; }
  [ "$a" = 127 ] && { echo 8; return 0; }
  [ "$a" = 172 ] && [ "$b" -ge 16 ] && [ "$b" -le 31 ] && { echo 12; return 0; }
  [ "$a" = 192 ] && [ "$b" = 168 ] && { echo 16; return 0; }
  return 1
}

network_of() {
  local a b c d address
  IFS=. read -r a b c d <<<"$1"
  address=$(( (10#$a << 24 | 10#$b << 16 | 10#$c << 8 | 10#$d) & (0xFFFFFFFF << (32 - $2)) ))
  echo "$((address >> 24 & 255)).$((address >> 16 & 255)).$((address >> 8 & 255)).$((address & 255))/$2"
}

trusted_network() {
  local host=$1 trusted=$2 prefix block address
  prefix=$(ip -o -4 addr show | awk -v host="$host" '{split($4, cidr, "/"); if (cidr[1] == host) {print cidr[2]; exit}}')
  [ -n "$prefix" ] || { echo "refused: placement.listen_address $host is not an address of this host" >&2; return 1; }
  if [ -n "$trusted" ]; then
    address=${trusted%/*}; prefix=${trusted#*/}
    [[ "$trusted" == */* && "$prefix" =~ ^[0-9]+$ ]] && [ "$((10#$prefix))" -le 32 ] \
      && block=$(private_block "$address") && [ "$((10#$prefix))" -ge "$block" ] \
      || { echo "refused: settings.trusted_network $trusted is not a network inside 10/8, 172.16/12, 192.168/16 or 127/8" >&2; return 1; }
    network_of "$address" "$((10#$prefix))"
    return 0
  fi
  block=$(private_block "$host")
  network_of "$host" "$(( prefix > block ? prefix : block ))"
}

install() {
  [[ "$image" == *@sha256:* ]] || { echo "refused: version.image must be pinned by digest" >&2; exit 1; }
  docker image inspect "$image" >/dev/null 2>&1 || docker pull "$image"
}

down() {
  docker rm -f "$container" >/dev/null 2>&1 || true
}

use_server() {
  nss=(-e LD_PRELOAD=libnss_wrapper.so -e "NSS_WRAPPER_PASSWD=$data_dir/passwd" -e NSS_WRAPPER_GROUP=/etc/group)
  user=$(id -un)
}

ready() {
  docker exec "$container" pg_isready -q -h "$listen_address" -p "$port" -U "$user"
}

run_psql() {
  docker exec -i "${nss[@]}" "$container" psql -X -q -At -v ON_ERROR_STOP=1 -h "$listen_address" -p "$port" \
    -U "$user" "$@"
}

query() {
  run_psql -d "$database" -c "$1"
}

restart() {
  existing_state_directory
  require_container_directory "$container" "$data_dir" "$data_dir"
  listen_address=$(saved_recipe_setting listen_address)
  port=$(saved_recipe_setting port)
  database=$(saved_recipe_setting database)
  use_server
  stop_keeping_data "$container" "$stop_timeout"
  docker start "$container" >/dev/null
  wait_until "$ready_timeout" "$container" ready
  write_deployment_record
}

up() {
  port=${ASAPBENCH_PORT_POSTGRESQL:?placement.ports.postgresql}
  database=${ASAPBENCH_SETTING_DATABASE:?settings.database}
  listen_address=$ASAPBENCH_LISTEN_ADDRESS
  for flag in ${server_flags[@]+"${server_flags[@]}"}; do
    case $flag in
      -D* | -h* | -i | -k* | -p* | *listen[_-]addresses=* | *unix[_-]socket[_-]directories=* | port=* | -cport=* | --port=* | *data[_-]directory=*)
        echo "refused: flags: $flag sets what the recipe sets" >&2; exit 1 ;;
    esac
  done
  limit=$(memory_bytes "${ASAPBENCH_MEMORY_LIMIT:-}")
  container_resource_arguments "${ASAPBENCH_CORES:-}" "${ASAPBENCH_MEMORY_NODE:-}" "${ASAPBENCH_MEMORY_LIMIT:-}"
  if [ -n "$limit" ]; then
    shm_size=$((limit / 2))
    tune_memory=$((limit >> 20))MB
  else
    shm_size=$(($(awk '/^MemTotal:/ {print $2}' /proc/meminfo) / 2))k
    tune_memory=""
  fi
  shm_size=${ASAPBENCH_SETTING_SHM_SIZE:-$shm_size}
  tune_memory=${ASAPBENCH_SETTING_TUNE_MEMORY:-$tune_memory}
  encoding=${ASAPBENCH_SETTING_ENCODING:-UTF8}
  locale=${ASAPBENCH_SETTING_LOCALE:-C.UTF-8}
  use_server
  [[ "$image" == *@sha256:* ]] || { echo "refused: version.image must be pinned by digest" >&2; exit 1; }
  mounts=()
  if [ -n "${ASAPBENCH_MOUNT_TABLE_FILES:-}" ]; then
    data_directory=$(realpath "$ASAPBENCH_MOUNT_TABLE_FILES")
    case "$data_directory/" in
      "$data_dir"/*) echo "refused: mounts.table_files $data_directory is in the state directory $data_dir, which up deletes" >&2; exit 1 ;;
    esac
    mounts=(-v "$data_directory:$data_directory:ro")
  fi
  network=$(trusted_network "$listen_address" "${ASAPBENCH_SETTING_TRUSTED_NETWORK:-}") || exit 1

  require_own_state_directory
  docker rm -f "$container" >/dev/null 2>&1 || true
  new_state_directory
  printf '%s:x:%s:%s::%s:/bin/sh\n' "$user" "$(id -u)" "$(id -g)" "$data_dir" > "$data_dir/passwd"
  save_recipe_settings "listen_address=$listen_address" "port=$port" "database=$database" "trusted_network=$network" \
    "encoding=$encoding" "locale=$locale" "tune_memory=$tune_memory" \
    "flags=${server_flags[*]+"${server_flags[*]}"}"
  as_user=(--user "$(id -u):$(id -g)" "${nss[@]}")

  docker run --rm ${resource_arguments[@]+"${resource_arguments[@]}"} "${as_user[@]}" -v "$data_dir:$data_dir" \
    --entrypoint bash "$image" -c 'initdb -D "$1/pgdata" --auth=trust --encoding="$4" --locale="$5" &&
      echo "host all all $2 trust" >> "$1/pgdata/pg_hba.conf" &&
      timescaledb-tune --yes --quiet --color=false --conf-path="$1/pgdata/postgresql.conf" ${3:+--memory="$3"}' \
    bash "$data_dir" "$network" "$tune_memory" "$encoding" "$locale" > "$data_dir/initdb.log" 2>&1 \
    || { echo "initdb or timescaledb-tune failed" >&2; cat "$data_dir/initdb.log" >&2; exit 1; }

  docker run -d --name "$container" --network host \
    ${resource_arguments[@]+"${resource_arguments[@]}"} "${as_user[@]}" --stop-signal SIGINT \
    --shm-size "$shm_size" \
    -v "$data_dir:$data_dir" ${mounts[@]+"${mounts[@]}"} \
    --entrypoint postgres "$image" -D "$data_dir/pgdata" -c listen_addresses="$listen_address" -c port="$port" \
    -c unix_socket_directories= -c shared_preload_libraries=timescaledb ${server_flags[@]+"${server_flags[@]}"} >/dev/null
  wait_until "$ready_timeout" "$container" ready
  run_psql -d postgres -c "CREATE DATABASE \"$database\""
  run_psql -d "$database" -c "CREATE EXTENSION timescaledb" -c "CREATE EXTENSION timescaledb_toolkit"
  write_deployment_record
}

write_deployment_record() {
  group=$(container_cgroup "$container")
  require_memory_limit "$group" "${ASAPBENCH_MEMORY_LIMIT:-}"
  cat > "$ASAPBENCH_DEPLOYMENT_RECORD" <<EOF
{
  "reach": {"connection": $(json_string "host=$listen_address port=$port user=$user dbname=$database")},
  "cpu_and_memory": {"cgroup": {"directory": $(json_string "$group")}},
  "version": {
    "image": $(json_string "$(running_image_of "$container" "$image")"),
    "image_id": $(json_string "$(docker inspect -f '{{.Image}}' "$container")"),
    "reported": $(json_string "$(query "SELECT version()")"),
    "timescaledb": $(json_string "$(query "SELECT extversion FROM pg_extension WHERE extname = 'timescaledb'")"),
    "timescaledb_toolkit": $(json_string "$(query "SELECT extversion FROM pg_extension WHERE extname = 'timescaledb_toolkit'")")
  },
  "resources": {
    "settings": $(json_string "$(query "SELECT string_agg(name || '=' || current_setting(name), ' ' ORDER BY name)
      FROM pg_settings WHERE source = 'configuration file'")"),
    "trusted_network": $(json_string "$(saved_recipe_setting trusted_network)"),
    "shm_size": $(json_string "$(docker inspect -f '{{.HostConfig.ShmSize}}' "$container")"),
    $(container_json_fields "$container" "$group")
  },
  "state_directory": $(json_string "$data_dir")
}
EOF
}
