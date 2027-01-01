case $ASAPBENCH_STATE_DIRECTORY in
  /*) ;;
  *) ASAPBENCH_STATE_DIRECTORY=$PWD/$ASAPBENCH_STATE_DIRECTORY ;;
esac
case $ASAPBENCH_DEPLOYMENT_RECORD in
  /*) ;;
  *) ASAPBENCH_DEPLOYMENT_RECORD=$PWD/$ASAPBENCH_DEPLOYMENT_RECORD ;;
esac

server_flags=()
while IFS= read -r flag; do
  [ -z "$flag" ] || server_flags+=("$flag")
done <<<"${ASAPBENCH_SERVER_FLAGS:-}"

json_string() {
  local text=$1
  text=${text//\\/\\\\}
  text=${text//\"/\\\"}
  text=${text//$'\n'/\\n}
  text=${text//$'\r'/\\r}
  text=${text//$'\t'/\\t}
  printf '"%s"' "$text"
}

refuse_setting() {
  [ -z "${!1:-}" ] || { echo "refused: this recipe cannot apply $1=${!1}" >&2; return 1; }
}

require_own_state_directory() {
  [ ! -e "$ASAPBENCH_STATE_DIRECTORY" ] || [ -f "$ASAPBENCH_STATE_DIRECTORY/$ASAPBENCH_STATE_DIRECTORY_MARKER" ] \
    || { echo "refused: $ASAPBENCH_STATE_DIRECTORY exists and was not made by the benchmark" >&2; return 1; }
}

new_state_directory() {
  require_own_state_directory
  rm -rf "$ASAPBENCH_STATE_DIRECTORY"
  mkdir -p "$ASAPBENCH_STATE_DIRECTORY"
  touch "$ASAPBENCH_STATE_DIRECTORY/$ASAPBENCH_STATE_DIRECTORY_MARKER"
}

existing_state_directory() {
  [ -f "$ASAPBENCH_STATE_DIRECTORY/$ASAPBENCH_STATE_DIRECTORY_MARKER" ] \
    || { echo "refused: $ASAPBENCH_STATE_DIRECTORY was not made by up" >&2; return 1; }
}

refuse() {
  echo "refused: $1" >&2
  return 1
}

cpu_numbers() {
  local part
  for part in ${1//,/ }; do
    [[ "$part" =~ ^[0-9]+(-[0-9]+)?$ ]] || { refuse "'$1' is not a list such as 2,22 or 0-3"; return 1; }
    seq "${part%-*}" "${part#*-}"
  done | sort -n -u
}

thread_siblings() {
  local core
  for core in $(cpu_numbers "$1"); do
    printf '%s:%s ' "$core" "$(cat "/sys/devices/system/cpu/cpu$core/topology/thread_siblings_list")"
  done
}

union_of_cores() {
  local list all=""
  for list in "$@"; do
    [ -n "$list" ] || return 0
    all+="${all:+,}$list"
  done
  cpu_numbers "$all" | paste -sd, -
}

seconds_setting() {
  local name value
  name=ASAPBENCH_SETTING_$(printf '%s' "$1" | tr '[:lower:]' '[:upper:]')
  value=${!name:-$2}
  [[ "$value" =~ ^[1-9][0-9]*$ ]] || { refuse "settings.$1 $value is not a positive number of seconds"; return 1; }
  echo "$value"
}

true_or_false() {
  case $2 in
    true | false) echo "$2" ;;
    *) refuse "$1 $2 is not true or false" ;;
  esac
}

# size_bytes <what> <size>: nothing for no size.
size_bytes() {
  local text=$2 number power
  [ -n "$text" ] || return 0
  [[ "$text" =~ ^([1-9][0-9]*)([bB]|([kKmMgGtT])([iI]?[bB])?)?$ ]] \
    || { refuse "$1 $text is not a size such as 8g (b, k, m, g or t, in powers of 1024)"; return 1; }
  number=${BASH_REMATCH[1]}
  case ${BASH_REMATCH[3]:-} in
    k | K) power=10 ;;
    m | M) power=20 ;;
    g | G) power=30 ;;
    t | T) power=40 ;;
    *) power=0 ;;
  esac
  echo "$((number << power))"
}

memory_bytes() {
  local text=$1 bytes
  bytes=$(size_bytes "memory limit" "$text") || return 1
  [ -n "$bytes" ] || return 0
  [ "$((bytes % 65536))" = 0 ] || { refuse "memory limit $text is not a multiple of 64k, so the kernel would round it"; return 1; }
  echo "$bytes"
}

container_resource_arguments() {
  local bytes
  resource_arguments=()
  bytes=$(memory_bytes "$3") || return 1
  [ -z "$1" ] || resource_arguments+=(--cpuset-cpus "$1")
  [ -z "$2" ] || resource_arguments+=(--cpuset-mems "$2")
  [ -z "$bytes" ] || resource_arguments+=(--memory "$bytes" --memory-swap "$bytes")
}

# The docker arguments for resources.disk_read_limit and disk_write_limit, on the disk that holds a container's data
# directory, into disk_limit_arguments.
container_disk_limit_arguments() {
  local directory=$1 read_bytes write_bytes disk device
  disk_limit_arguments=()
  read_bytes=$(size_bytes "disk read limit" "${ASAPBENCH_DISK_READ_LIMIT:-}") || return 1
  write_bytes=$(size_bytes "disk write limit" "${ASAPBENCH_DISK_WRITE_LIMIT:-}") || return 1
  [ -n "$read_bytes$write_bytes" ] || return 0
  disk=$(disk_of "$directory") || return 1
  device=$(realpath "/dev/block/${disk:-none}")
  [ -b "$device" ] || { refuse "a disk limit needs a block device under $directory, and there is none"; return 1; }
  [ -z "$read_bytes" ] || disk_limit_arguments+=(--device-read-bps "$device:$read_bytes")
  [ -z "$write_bytes" ] || disk_limit_arguments+=(--device-write-bps "$device:$write_bytes")
}

# The limit a control group has in bytes per second (rbps, wbps), from its io.max; nothing for no limit.
cgroup_disk_limit() {
  [ -f "$1/io.max" ] || return 0
  awk -v limit="$2" '{ for (i = 2; i <= NF; i++) { split($i, pair, "="); if (pair[1] == limit && pair[2] != "max") print pair[2] } }' "$1/io.max"
}

container_user() {
  local options
  options=$(docker info --format '{{.SecurityOptions}}') || return 1
  case $options in
    *name=rootless*) echo 0:0 ;;
    *) echo "$(id -u):$(id -g)" ;;
  esac
}

container_cgroup() {
  local id group
  [ -f /sys/fs/cgroup/cgroup.controllers ] \
    || { echo "this machine does not mount control groups v2 at /sys/fs/cgroup; the benchmark reads CPU and memory only from control groups v2" >&2; return 1; }
  id=$(docker inspect -f '{{.State.Pid}}' "$1") || return 1
  [ "${id:-0}" -gt 0 ] 2>/dev/null || { echo "container $1 has no running process" >&2; return 1; }
  group=$(sed -n 's/^0:://p' "/proc/$id/cgroup") || return 1
  case $group in
    /?*) ;;
    *) echo "/proc/$id/cgroup names no control group of container $1" >&2; return 1 ;;
  esac
  [[ "$group" != /..* ]] && [ -d "/sys/fs/cgroup$group" ] \
    || { echo "the control group $group of container $1 is not under /sys/fs/cgroup" >&2; return 1; }
  echo "/sys/fs/cgroup$group"
}

cgroup_memory_limit() {
  local limit=max
  [ ! -f "$1/memory.max" ] || limit=$(cat "$1/memory.max")
  [ "$limit" = max ] || echo "$limit"
}

require_memory_limit() {
  local group=$1 asked=$2 bytes applied swap
  bytes=$(memory_bytes "$asked") || return 1
  applied=$(cgroup_memory_limit "$group")
  [ "$applied" = "$bytes" ] \
    || { echo "the memory limit ${asked:-(none)} is not in effect: $group has ${applied:-none}" >&2; return 1; }
  [ -n "$bytes" ] || return 0
  if [ -f "$group/memory.swap.max" ]; then
    swap=$(cat "$group/memory.swap.max")
    [ "$swap" = 0 ] || { echo "the memory limit $asked does not hold: $group may also use $swap bytes of swap" >&2; return 1; }
  elif [ "$(wc -l < /proc/swaps)" -gt 1 ]; then
    echo "the memory limit $asked does not hold: this machine swaps and $group has no swap limit" >&2
    return 1
  fi
}

running_image_of() {
  local container=$1 pinned_image=$2 image_id
  image_id=$(docker inspect -f '{{.Image}}' "$container") || return 1
  if docker image inspect -f '{{range .RepoDigests}}{{println .}}{{end}}' "$image_id" | grep -q "@${pinned_image##*@}\$"; then
    echo "$pinned_image"
  else
    docker image inspect -f '{{index .RepoDigests 0}}' "$image_id"
  fi
}

container_running() {
  [ "$(docker inspect -f '{{.State.Running}}' "$1" 2>/dev/null)" = true ]
}

wait_until() {
  local tries=$1 container=$2 try
  shift 2
  for ((try = 0; try < tries; try++)); do
    "$@" && return 0
    [ -z "$container" ] || container_running "$container" || break
    sleep 1
  done
  "$@" && return 0
  echo "${container:-the server} did not start within $tries seconds" >&2
  [ -z "$container" ] || docker logs "$container" >&2
  return 1
}

require_container_directory() {
  local container=$1 destination=$2 expected=$3 mounts mounted source found=""
  mounts=$(docker inspect -f '{{range .Mounts}}{{.Destination}}|{{.Source}}{{println}}{{end}}' "$container") \
    || { echo "no container $container; start it with: asapbench system-bench start $ASAPBENCH_SYSTEM_FILE" >&2; return 1; }
  while IFS='|' read -r mounted source; do
    [ "$mounted" != "$destination" ] || found=$source
  done <<<"$mounts"
  [ -n "$found" ] && [ "$(realpath "$found")" = "$(realpath "$expected")" ] \
    || { refuse "container $container keeps $destination in ${found:-no directory}, not $expected"; return 1; }
}

stop_keeping_data() {
  local container=$1 seconds=$2
  docker stop -t "$seconds" "$container" >/dev/null || return 1
  [ "$(docker inspect -f '{{.State.ExitCode}}' "$container")" != 137 ] \
    || { echo "$container did not stop within $seconds seconds and was killed, so its data may be incomplete; raise settings.stop_timeout_seconds, or stop and start it" >&2; return 1; }
}

# The whole disk that holds a directory, as major:minor; nothing when no block device does (tmpfs, overlay).
disk_of() {
  local device
  device=$(findmnt -no MAJ:MIN -T "$1") || return 1
  device=${device//[[:space:]]/}
  [ -e "/sys/dev/block/$device" ] || return 0
  if [ -f "/sys/dev/block/$device/partition" ]; then
    cat "/sys/dev/block/$device/../dev"
  else
    echo "$device"
  fi
}

# A control group's byte counter (rbytes, wbytes) of a disk, from its io.stat. A disk the group never used has no
# line there.
disk_bytes() {
  local group=$1 disk=$2 counter=$3
  [ -n "$disk" ] && [ -f "$group/io.stat" ] || { echo null; return 0; }
  awk -v disk="$disk" -v counter="$counter" '
    $1 == disk { for (i = 2; i <= NF; i++) { split($i, pair, "="); if (pair[1] == counter) bytes = pair[2] } }
    END { printf "%.0f\n", bytes }' "$group/io.stat"
}

# Writes what a directory's files still hold in memory pages to disk. Not `sync -f`: on a shared machine that also waits
# for everything others are writing to the same file system. A running server may delete files meanwhile.
write_out_files() {
  find "$1" -type f -exec sync {} + 2>/dev/null || true
}

# The verb storage of a recipe: measure_storage <component> <container> <data directory> [...]. Each component's disk
# bytes since its container started, with the data it still held in memory pages written out first; then, after a clean
# stop, the size of its data directory on disk.
measure_storage() {
  local names=() containers=() directories=() read_bytes=() written_bytes=() at group disk separator=""
  while [ "$#" -gt 0 ]; do
    names+=("$1") containers+=("$2") directories+=("$3")
    shift 3
  done
  for at in "${!names[@]}"; do
    group=$(container_cgroup "${containers[$at]}") || return 1
    disk=$(disk_of "${directories[$at]}") || return 1
    write_out_files "${directories[$at]}"
    read_bytes+=("$(disk_bytes "$group" "$disk" rbytes)")
    written_bytes+=("$(disk_bytes "$group" "$disk" wbytes)")
  done
  for at in "${!names[@]}"; do
    stop_keeping_data "${containers[$at]}" "$stop_timeout" || return 1
  done
  {
    printf '['
    for at in "${!names[@]}"; do
      write_out_files "${directories[$at]}"
      printf '%s{"component": %s, "disk_read_bytes": %s, "disk_written_bytes": %s, "stored_bytes": %s}' "$separator" \
        "$(json_string "${names[$at]}")" "${read_bytes[$at]}" "${written_bytes[$at]}" \
        "$(du -s --block-size=1 "${directories[$at]}" | cut -f1)"
      separator=", "
    done
    printf ']\n'
  } > "$ASAPBENCH_STATE_DIRECTORY/storage.json"
}

flag_name() {
  local name=${1#-}
  name=${name#-}
  printf '%s' "${name%%=*}"
}

with_default_flags() {
  local defaults=() flag given replaced
  while [ "$1" != -- ]; do
    defaults+=("$1")
    shift
  done
  shift
  flags=()
  for flag in ${defaults[@]+"${defaults[@]}"}; do
    replaced=false
    for given in "$@"; do
      [ "$(flag_name "$given")" != "$(flag_name "$flag")" ] || replaced=true
    done
    [ "$replaced" = true ] || flags+=("$flag")
  done
  [ "$#" = 0 ] || flags+=("$@")
}

refuse_flags() {
  local where=$1 flag name pattern patterns
  read -r -a patterns <<<"$2"
  shift 2
  for flag in "$@"; do
    name=$(flag_name "$flag")
    for pattern in "${patterns[@]}"; do
      case $name in
        $pattern) refuse "$where: $flag sets what the recipe sets"; return 1 ;;
      esac
    done
  done
}

save_recipe_settings() {
  local setting
  for setting in "$@"; do
    [[ "$setting" != *$'\n'* ]] || { refuse "settings.${setting%%=*} holds a line break"; return 1; }
  done
  printf '%s\n' "$@" > "$ASAPBENCH_STATE_DIRECTORY/recipe-settings.txt"
}

saved_recipe_setting() {
  [ -f "$ASAPBENCH_STATE_DIRECTORY/recipe-settings.txt" ] \
    || { echo "$ASAPBENCH_STATE_DIRECTORY holds no recipe-settings.txt, so an older recipe started the system; stop and start it" >&2; return 1; }
  sed -n "s/^$1=//p" "$ASAPBENCH_STATE_DIRECTORY/recipe-settings.txt"
}

saved_recipe_settings_json() {
  local setting separator=""
  [ -f "$ASAPBENCH_STATE_DIRECTORY/recipe-settings.txt" ] || { printf '{}'; return 0; }
  printf '{'
  while IFS= read -r setting; do
    [ -n "$setting" ] || continue
    printf '%s%s: %s' "$separator" "$(json_string "${setting%%=*}")" "$(json_string "${setting#*=}")"
    separator=", "
  done < "$ASAPBENCH_STATE_DIRECTORY/recipe-settings.txt"
  printf '}'
}

machine_json_fields() {
  printf '"cpu_model": %s,\n    "kernel": %s,\n    "ready_timeout_seconds": %s,\n    "stop_timeout_seconds": %s,\n    "recipe_settings": %s' \
    "$(json_string "$(lscpu | sed -n 's/^Model name: *//p')")" "$(json_string "$(uname -r)")" \
    "$(json_string "$ready_timeout")" "$(json_string "$stop_timeout")" "$(saved_recipe_settings_json)"
}

container_json_fields() {
  local container=$1 group=$2 cores mems
  cores=$(docker inspect -f '{{.HostConfig.CpusetCpus}}' "$container")
  mems=$(docker inspect -f '{{.HostConfig.CpusetMems}}' "$container")
  printf '"cores": %s,\n    "memory_node": %s,\n    "memory_limit": %s,\n    "disk_read_limit": %s,\n    "disk_write_limit": %s,\n    "thread_siblings": %s,\n    "server_arguments": %s,\n    ' \
    "$(json_string "$cores")" "$(json_string "$mems")" "$(json_string "$(cgroup_memory_limit "$group")")" \
    "$(json_string "$(cgroup_disk_limit "$group" rbps)")" "$(json_string "$(cgroup_disk_limit "$group" wbps)")" \
    "$(json_string "$(thread_siblings "$cores")")" "$(docker inspect -f '{{json .Args}}' "$container")"
  machine_json_fields
}
