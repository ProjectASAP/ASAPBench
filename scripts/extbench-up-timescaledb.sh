#!/usr/bin/env bash
#   scripts/extbench-up-timescaledb.sh up   <data-dir> <cores> <numa-node> <port> [<name>]
#   scripts/extbench-up-timescaledb.sh down <data-dir> [<name>]
#
# Environment:
#   LISTEN_HOST     address the server listens on (required): a private (10/8, 172.16/12,
#                   192.168/16) or loopback address; clients on its network connect without a password
#                   (its interface's network, at most the private or loopback block it is in)
#   TRUSTED_NETWORK the network whose clients connect without a password instead, e.g. 10.0.0.0/24
#                   for a LISTEN_HOST on a /32 interface; it must lie inside 10/8, 172.16/12,
#                   192.168/16 or 127/8
#   IMAGE           the image, pinned by digest (default: PostgreSQL 17.12, TimescaleDB 2.32.1
#                   and timescaledb_toolkit 1.29.0 below)
#   DATABASE        the database created with both extensions (default: bench)
#   TUNE_MEMORY     the memory timescaledb-tune sizes the settings for, e.g. 32GB (default:
#                   all of this host's)
#   DATA_DIRECTORY  a directory mounted read-only at the same path, for files the server reads
set -euo pipefail

marker=.extbench-data-dir
default_image=timescale/timescaledb-ha@sha256:3143e29f69e0e68c25071dca76307fa66b5a98c0cc5f33d1f5c1f9b0b4e085d4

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

private_address() {
  private_block "$1" >/dev/null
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
  [ -n "$prefix" ] || { echo "refused: LISTEN_HOST $host is not an address of this host" >&2; return 1; }
  if [ -n "$trusted" ]; then
    address=${trusted%/*}; prefix=${trusted#*/}
    [[ "$trusted" == */* && "$prefix" =~ ^[0-9]+$ ]] && [ "$((10#$prefix))" -le 32 ] \
      && block=$(private_block "$address") && [ "$((10#$prefix))" -ge "$block" ] \
      || { echo "refused: TRUSTED_NETWORK $trusted is not a network inside 10/8, 172.16/12, 192.168/16 or 127/8" >&2; return 1; }
    network_of "$address" "$((10#$prefix))"
    return 0
  fi
  block=$(private_block "$host")
  network_of "$host" "$(( prefix > block ? prefix : block ))"
}

action=${1:?up|down}; data_dir=$(realpath -m "${2:?data dir}")

if [ "$action" = down ]; then
  name=${3:-extbench-timescaledb}
  docker rm -f "$name" >/dev/null 2>&1 || true
  exit 0
fi
[ "$action" = up ] || { echo "unknown action $action" >&2; exit 2; }

cores=${3:?cores}; numa=${4:?numa node}; port=${5:?port}
name=${6:-extbench-timescaledb}
image=${IMAGE:-$default_image}
database=${DATABASE:-bench}
user=$(id -un)
: "${LISTEN_HOST:?set LISTEN_HOST to a private address}"
private_address "$LISTEN_HOST" || { echo "refused: LISTEN_HOST $LISTEN_HOST is not a private address" >&2; exit 1; }
[[ "$image" == *@sha256:* ]] || { echo "refused: IMAGE must be pinned by digest" >&2; exit 1; }
mounts=()
if [ -n "${DATA_DIRECTORY:-}" ]; then
  data_directory=$(realpath "$DATA_DIRECTORY")
  case "$data_directory/" in
    "$data_dir"/*) echo "refused: DATA_DIRECTORY $data_directory is in the data dir $data_dir, which up deletes" >&2; exit 1 ;;
  esac
  mounts=(-v "$data_directory:$data_directory:ro")
fi
network=$(trusted_network "$LISTEN_HOST" "${TRUSTED_NETWORK:-}") || exit 1

if [ -e "$data_dir" ]; then
  [ -f "$data_dir/$marker" ] || { echo "refused: $data_dir exists and was not made by this script" >&2; exit 1; }
  docker rm -f "$name" >/dev/null 2>&1 || true
  rm -rf "$data_dir"
fi
mkdir -p "$data_dir"; touch "$data_dir/$marker"
printf '%s:x:%s:%s::%s:/bin/sh\n' "$user" "$(id -u)" "$(id -g)" "$data_dir" > "$data_dir/passwd"
nss=(-e LD_PRELOAD=libnss_wrapper.so -e "NSS_WRAPPER_PASSWD=$data_dir/passwd" -e NSS_WRAPPER_GROUP=/etc/group)
as_user=(--user "$(id -u):$(id -g)" "${nss[@]}")

docker run --rm --cpuset-cpus "$cores" --cpuset-mems "$numa" "${as_user[@]}" -v "$data_dir:$data_dir" \
  --entrypoint bash "$image" -c 'initdb -D "$1/pgdata" --auth=trust --encoding=UTF8 --locale=C.UTF-8 &&
    echo "host all all $2 trust" >> "$1/pgdata/pg_hba.conf" &&
    timescaledb-tune --yes --quiet --color=false --conf-path="$1/pgdata/postgresql.conf" ${3:+--memory="$3"}' \
  bash "$data_dir" "$network" "${TUNE_MEMORY:-}" > "$data_dir/initdb.log" 2>&1 \
  || { echo "initdb or timescaledb-tune failed" >&2; cat "$data_dir/initdb.log" >&2; exit 1; }

docker rm -f "$name" >/dev/null 2>&1 || true
docker run -d --name "$name" --network host \
  --cpuset-cpus "$cores" --cpuset-mems "$numa" "${as_user[@]}" \
  --shm-size "$(($(awk '/^MemTotal:/ {print $2}' /proc/meminfo) / 2))k" \
  -v "$data_dir:$data_dir" ${mounts[@]+"${mounts[@]}"} \
  --entrypoint postgres "$image" -D "$data_dir/pgdata" -c listen_addresses="$LISTEN_HOST" -c port="$port" \
  -c unix_socket_directories= -c shared_preload_libraries=timescaledb >/dev/null
ready() { docker exec "$name" pg_isready -q -h "$LISTEN_HOST" -p "$port" -U "$user"; }
for _ in $(seq 1 60); do
  ready && break; sleep 1
done
ready || { echo "the server did not start" >&2; docker logs "$name" >&2; exit 1; }

run_psql() {
  docker exec -i "${nss[@]}" "$name" psql -X -q -At -v ON_ERROR_STOP=1 -h "$LISTEN_HOST" -p "$port" \
    -U "$user" "$@"
}
run_psql -d postgres -c "CREATE DATABASE \"$database\""
run_psql -d "$database" -c "CREATE EXTENSION timescaledb" -c "CREATE EXTENSION timescaledb_toolkit"
query() { run_psql -d "$database" -c "$1"; }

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
  echo "version $(query "SELECT version()")"
  echo "timescaledb $(query "SELECT extversion FROM pg_extension WHERE extname = 'timescaledb'")"
  echo "timescaledb_toolkit $(query "SELECT extversion FROM pg_extension WHERE extname = 'timescaledb_toolkit'")"
  echo "settings $(query "SELECT string_agg(name || '=' || current_setting(name), ' ' ORDER BY name)
    FROM pg_settings WHERE source = 'configuration file'")"
  echo "connection host=$LISTEN_HOST port=$port user=$user dbname=$database"
  echo "cpuset $cores mems $numa"
  echo "thread_siblings $(siblings)"
  echo "cpu_model $(lscpu | sed -n 's/^Model name: *//p')"
  echo "cgroup $group"
  echo "kernel $(uname -r)"; } > "$data_dir/versions.txt"
cat "$data_dir/versions.txt"
