#!/usr/bin/env bash
# Verbs: install, up, down.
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
#                                for, e.g. 32GB (left out: all of this host's)
#   ASAPBENCH_CORES, ASAPBENCH_MEMORY_NODE   resources.cores, resources.memory_node
#   ASAPBENCH_MOUNT_TABLE_FILES  mounts.table_files: a directory mounted read-only at the same path,
#                                for files the server reads

image=${ASAPBENCH_VERSION_IMAGE:?version.image}
container=asapbench-$ASAPBENCH_SYSTEM_NAME
data_dir=$ASAPBENCH_STATE_DIRECTORY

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

up() {
  refuse_setting ASAPBENCH_MEMORY_LIMIT
  port=${ASAPBENCH_PORT_POSTGRESQL:?placement.ports.postgresql}
  database=${ASAPBENCH_SETTING_DATABASE:?settings.database}
  listen_address=$ASAPBENCH_LISTEN_ADDRESS
  user=$(id -un)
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
  nss=(-e LD_PRELOAD=libnss_wrapper.so -e "NSS_WRAPPER_PASSWD=$data_dir/passwd" -e NSS_WRAPPER_GROUP=/etc/group)
  as_user=(--user "$(id -u):$(id -g)" "${nss[@]}")
  pin=()
  [ -z "${ASAPBENCH_CORES:-}" ] || pin+=(--cpuset-cpus "$ASAPBENCH_CORES")
  [ -z "${ASAPBENCH_MEMORY_NODE:-}" ] || pin+=(--cpuset-mems "$ASAPBENCH_MEMORY_NODE")

  docker run --rm ${pin[@]+"${pin[@]}"} "${as_user[@]}" -v "$data_dir:$data_dir" \
    --entrypoint bash "$image" -c 'initdb -D "$1/pgdata" --auth=trust --encoding=UTF8 --locale=C.UTF-8 &&
      echo "host all all $2 trust" >> "$1/pgdata/pg_hba.conf" &&
      timescaledb-tune --yes --quiet --color=false --conf-path="$1/pgdata/postgresql.conf" ${3:+--memory="$3"}' \
    bash "$data_dir" "$network" "${ASAPBENCH_SETTING_TUNE_MEMORY:-}" > "$data_dir/initdb.log" 2>&1 \
    || { echo "initdb or timescaledb-tune failed" >&2; cat "$data_dir/initdb.log" >&2; exit 1; }

  docker run -d --name "$container" --network host \
    ${pin[@]+"${pin[@]}"} "${as_user[@]}" \
    --shm-size "$(($(awk '/^MemTotal:/ {print $2}' /proc/meminfo) / 2))k" \
    -v "$data_dir:$data_dir" ${mounts[@]+"${mounts[@]}"} \
    --entrypoint postgres "$image" -D "$data_dir/pgdata" -c listen_addresses="$listen_address" -c port="$port" \
    -c unix_socket_directories= -c shared_preload_libraries=timescaledb ${server_flags[@]+"${server_flags[@]}"} >/dev/null
  ready() { docker exec "$container" pg_isready -q -h "$listen_address" -p "$port" -U "$user"; }
  for _ in $(seq 1 60); do
    ready && break; sleep 1
  done
  ready || { echo "the server did not start" >&2; docker logs "$container" >&2; exit 1; }

  run_psql() {
    docker exec -i "${nss[@]}" "$container" psql -X -q -At -v ON_ERROR_STOP=1 -h "$listen_address" -p "$port" \
      -U "$user" "$@"
  }
  run_psql -d postgres -c "CREATE DATABASE \"$database\""
  run_psql -d "$database" -c "CREATE EXTENSION timescaledb" -c "CREATE EXTENSION timescaledb_toolkit"
  query() { run_psql -d "$database" -c "$1"; }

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
  "reach": {"connection": $(json_string "host=$listen_address port=$port user=$user dbname=$database")},
  "cpu_and_memory": {"cgroup": {"directory": $(json_string "$group")}},
  "version": {
    "image": $(json_string "$running_image"),
    "image_id": $(json_string "$image_id"),
    "reported": $(json_string "$(query "SELECT version()")"),
    "timescaledb": $(json_string "$(query "SELECT extversion FROM pg_extension WHERE extname = 'timescaledb'")"),
    "timescaledb_toolkit": $(json_string "$(query "SELECT extversion FROM pg_extension WHERE extname = 'timescaledb_toolkit'")")
  },
  "resources": {
    "cores": $(json_string "$cores"),
    "memory_node": $(json_string "$mems"),
    "settings": $(json_string "$(query "SELECT string_agg(name || '=' || current_setting(name), ' ' ORDER BY name)
      FROM pg_settings WHERE source = 'configuration file'")"),
    "trusted_network": $(json_string "$network"),
    "thread_siblings": $(json_string "$(thread_siblings "$cores")"),
    "cpu_model": $(json_string "$(lscpu | sed -n 's/^Model name: *//p')"),
    "kernel": $(json_string "$(uname -r)")
  },
  "state_directory": $(json_string "$data_dir")
}
EOF
}
