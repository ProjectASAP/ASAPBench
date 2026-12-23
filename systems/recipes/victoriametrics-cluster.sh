#!/usr/bin/env bash
# Starts a VictoriaMetrics cluster for
# `asapbench system-bench periodic-queries --system systems/victoriametrics-cluster.yaml`:
# vmstorage, vminsert and vmselect processes on the machines placement.components names, on this
# host or over SSH, each in a `systemd-run --user --scope` unit of its own so its control group can be
# read. `down` stops exactly the units `up` started (listed in <state directory>/started.txt). The
# state directory has the same absolute path on every machine; the recipe only deletes a state
# directory the benchmark made (it holds the marker file). The deployment record's reach.deployment is
# <state directory>/cluster.json, the file `--victoriametrics-deployment` reads.
#
# Verbs: install (downloads the release into the install directory), up, restart, down. restart comes back
# empty, for repeated periodic runs: it stops the units, deletes the data on every machine and starts units
# of the same names, so every control group keeps its path; it refuses a system file whose components, flags
# or settings changed since up.
#
# placement.components, one item per line, fields separated by spaces:
#   machine <name> <local | SSH destination> <network interface | ->
#   storage <name> <machine> <address> <http port> <vminsert port> <vmselect port> <routing group | ->
#   insert  <name> <machine> <address> <http port> <routing groups, comma-separated | ->
#   select  <name> <machine> <address> <http port> <routing groups it reads, comma-separated | *> <scopes | ->
# flags, one per line:
#   <storage | insert | select> <-name or -name=value>
# An insert with routing groups writes to the storage nodes of those groups and receives their data; one with
# `-` writes to every storage node and receives the data of every other group. A select reads the storage nodes
# of its groups (`*`: every one) and answers the scopes it lists (`-`: every scope no other select lists).
# A flag gives every component of that kind one more command-line flag, such as the query limits a
# single-node server is started with (`select -search.maxPointsPerTimeseries=1000000`). A flag the recipe
# passes with a default is replaced: -loggerLevel=WARN of every kind, -retentionPeriod=100y of storage,
# -search.latencyOffset=0 and -search.disableCache=true of select. The other flags the recipe sets itself
# and every flag that names an address are refused.
#
# Example:
#   machine a local eth1
#   machine b bench@10.0.0.2 eth1
#   storage storage-east b 10.0.0.2 8482 8400 8401 east
#   storage storage-west a 10.0.0.1 8482 8400 8401 west
#   insert insert-east a 10.0.0.1 8480 east
#   insert insert-west a 10.0.0.1 8490 west
#   select select-east a 10.0.0.1 8481 east east
#   select select-west a 10.0.0.1 8491 west west
#   select select-all a 10.0.0.1 8501 * -
#
# Every address must be a private (10/8, 172.16/12, 192.168/16) or loopback address, never 0.0.0.0 or a public
# one: the components have no password. Every port each component opens is bound to its address.
#
# Settings, from the system file:
#   ASAPBENCH_COMPONENTS             placement.components
#   ASAPBENCH_SERVER_FLAGS           flags
#   ASAPBENCH_VERSION_RELEASE        version.release, such as v1.154.1
#   ASAPBENCH_VERSION_ASSET_SHA256   version.asset_sha256, of victoria-metrics-linux-amd64-<release>-cluster.tar.gz
#   ASAPBENCH_VERSION_VMINSERT_SHA256, ASAPBENCH_VERSION_VMSELECT_SHA256, ASAPBENCH_VERSION_VMSTORAGE_SHA256
#                                    version.vminsert_sha256, ...: of each binary in it
#   ASAPBENCH_SETTING_TENANT         settings.tenant: the tenant written to cluster.json
#   ASAPBENCH_SETTING_STORAGE_CORES, ASAPBENCH_SETTING_INSERT_CORES, ASAPBENCH_SETTING_SELECT_CORES
#                                    settings.storage_cores, ...: the cores of each component of that kind
#                                    (left out: every core), set with taskset, as a user's systemd often may
#                                    not set them
#   ASAPBENCH_SETTING_STORAGE_MEMORY_NODE, ASAPBENCH_SETTING_INSERT_MEMORY_NODE, ASAPBENCH_SETTING_SELECT_MEMORY_NODE
#                                    settings.storage_memory_node, ...: likewise, set with numactl --membind
#   ASAPBENCH_SETTING_STORAGE_MEMORY_LIMIT, ASAPBENCH_SETTING_INSERT_MEMORY_LIMIT, ASAPBENCH_SETTING_SELECT_MEMORY_LIMIT
#                                    settings.storage_memory_limit, ...: of each component of that kind, such as
#                                    8g (left out: none); swap is not allowed on top
#   ASAPBENCH_SETTING_READY_TIMEOUT_SECONDS   settings.ready_timeout_seconds, of each component, default 60
#   ASAPBENCH_SETTING_STOP_TIMEOUT_SECONDS    settings.stop_timeout_seconds: how long a stopped component has
#                                    before it is killed (left out: systemd's default, 90 unless configured)

version=${ASAPBENCH_VERSION_RELEASE:?version.release}
asset=victoria-metrics-linux-amd64-$version-cluster.tar.gz
asset_sha256=${ASAPBENCH_VERSION_ASSET_SHA256:?version.asset_sha256}
binaries="vminsert-prod vmselect-prod vmstorage-prod"
binary_sha256() {
  case $1 in
    vminsert-prod) echo "${ASAPBENCH_VERSION_VMINSERT_SHA256:?version.vminsert_sha256}" ;;
    vmselect-prod) echo "${ASAPBENCH_VERSION_VMSELECT_SHA256:?version.vmselect_sha256}" ;;
    vmstorage-prod) echo "${ASAPBENCH_VERSION_VMSTORAGE_SHA256:?version.vmstorage_sha256}" ;;
  esac
}
marker=$ASAPBENCH_STATE_DIRECTORY_MARKER
state_dir=$ASAPBENCH_STATE_DIRECTORY
download_dir=$ASAPBENCH_INSTALL_DIRECTORY
ssh_options=(-o BatchMode=yes -o ConnectTimeout=10)
ready_timeout=$(seconds_setting ready_timeout_seconds 60)
stop_timeout=""
[ -z "${ASAPBENCH_SETTING_STOP_TIMEOUT_SECONDS:-}" ] || stop_timeout=$(seconds_setting stop_timeout_seconds 90)

port_number() {
  [[ "$1" =~ ^[0-9]+$ ]] && [ "$1" -ge 1 ] && [ "$1" -le 65535 ]
}

sha256_of() {
  if command -v sha256sum >/dev/null; then sha256sum "$1" | cut -d' ' -f1; else shasum -a 256 "$1" | cut -d' ' -f1; fi
}

on() {
  local access=$1; shift
  if [ "$access" = local ]; then
    bash -c "$*" < /dev/null
  else
    ssh "${ssh_options[@]}" -- "$access" "$*" < /dev/null
  fi
}

install() {
  mkdir -p "$download_dir"
  if [ ! -f "$download_dir/$asset" ] || [ "$(sha256_of "$download_dir/$asset")" != "$asset_sha256" ]; then
    curl -fsSL --retry 3 -o "$download_dir/$asset.part" \
      "https://github.com/VictoriaMetrics/VictoriaMetrics/releases/download/$version/$asset"
    actual=$(sha256_of "$download_dir/$asset.part")
    [ "$actual" = "$asset_sha256" ] || { rm -f "$download_dir/$asset.part"; echo "$asset sha256 $actual != $asset_sha256" >&2; exit 1; }
    mv "$download_dir/$asset.part" "$download_dir/$asset"
  fi
  tar -xzf "$download_dir/$asset" -C "$download_dir" vminsert-prod vmselect-prod vmstorage-prod
  for binary in $binaries; do
    actual=$(sha256_of "$download_dir/$binary")
    [ "$actual" = "$(binary_sha256 "$binary")" ] || { echo "$binary sha256 $actual != $(binary_sha256 "$binary")" >&2; exit 1; }
  done
}

down() {
  if [ ! -f "$state_dir/$marker" ]; then
    [ ! -e "$state_dir/started.txt" ] || { echo "refused: $state_dir was not made by the benchmark" >&2; exit 1; }
    return 0
  fi
  [ -f "$state_dir/started.txt" ] || { echo "nothing was started from $state_dir" >&2; return 0; }
  stop_units || return 1
  rm -f "$state_dir/started.txt"
}

stop_units() {
  local status=0 access unit
  while read -r access unit; do
    [ -n "$unit" ] || continue
    if on "$access" "systemctl --user stop $(printf %q "$unit.scope") 2>/dev/null; case \$(systemctl --user is-active $(printf %q "$unit.scope") 2>/dev/null) in inactive|failed|unknown) exit 0;; *) exit 1;; esac"; then
      echo "stopped $unit on $access" >&2
    else
      echo "could not stop $unit on $access" >&2; status=1
    fi
  done < "$state_dir/started.txt"
  return "$status"
}

kind_setting() {
  local name
  name=ASAPBENCH_SETTING_$(printf '%s_%s' "$1" "$2" | tr '[:lower:]' '[:upper:]')
  printf '%s' "${!name:-}"
}

inputs() {
  local kind what flag
  printf '%s\n' "${ASAPBENCH_COMPONENTS:-}" "tenant $tenant"
  for flag in ${server_flags[@]+"${server_flags[@]}"}; do printf 'flag %s\n' "$flag"; done
  for kind in storage insert select; do
    for what in cores memory_node memory_limit; do printf '%s\n' "${kind}_$what $(kind_setting "$kind" "$what")"; done
  done
  printf '%s\n' "stop_timeout_seconds $stop_timeout"
}

read_components() {
  local resource name value kind
  for resource in cores memory_node memory_limit; do
    name=ASAPBENCH_$(printf '%s' "$resource" | tr '[:lower:]' '[:upper:]')
    [ -z "${!name:-}" ] \
      || { echo "refused: resources.$resource ${!name}: this system is several components; give settings.storage_$resource, settings.insert_$resource and settings.select_$resource" >&2; exit 1; }
    for kind in storage insert select; do
      value=$(kind_setting "$kind" "$resource")
      if [ "$resource" = memory_limit ]; then memory_bytes "$value"; else cpu_numbers "$value"; fi >/dev/null \
        || { echo "refused: settings.${kind}_$resource $value" >&2; exit 1; }
    done
  done
  tenant=${ASAPBENCH_SETTING_TENANT:?settings.tenant}
  [[ "$tenant" =~ ^[0-9]+$ ]] || { echo "settings.tenant must be a number" >&2; exit 1; }
  declare -gA machine_access machine_interface component_machine component_address component_kind
  machines=(); storages=(); inserts=(); selects=()
  declare -gA storage_ports storage_group insert_port insert_groups select_port select_groups select_scopes
  storage_flags=(); insert_flags=(); select_flags=()
  script_flags=" storageDataPath httpListenAddr vminsertAddr vmselectAddr storageNode cacheDataPath "
  line_number=0
  while IFS= read -r line || [ -n "$line" ]; do
    line_number=$((line_number + 1))
    read -r -a f <<<"$line" || true
    [ "${#f[@]}" -gt 0 ] || continue
    where="placement.components and flags, line $line_number"
    case "${f[0]}" in
      machine)
        [ "${#f[@]}" = 4 ] || { echo "$where: machine <name> <local | SSH destination> <interface | ->" >&2; exit 1; }
        machine_access[${f[1]}]=${f[2]}; machine_interface[${f[1]}]=${f[3]}; machines+=("${f[1]}") ;;
      storage|insert|select)
        case "${f[0]}" in
          storage) [ "${#f[@]}" = 8 ] || { echo "$where: storage <name> <machine> <address> <http port> <vminsert port> <vmselect port> <routing group | ->" >&2; exit 1; } ;;
          insert) [ "${#f[@]}" = 6 ] || { echo "$where: insert <name> <machine> <address> <http port> <routing groups | ->" >&2; exit 1; } ;;
          select) [ "${#f[@]}" = 7 ] || { echo "$where: select <name> <machine> <address> <http port> <routing groups | *> <scopes | ->" >&2; exit 1; } ;;
        esac
        name=${f[1]}
        [[ "$name" =~ ^[A-Za-z0-9_.-]+$ ]] || { echo "$where: component name $name: letters, digits, '.', '-' and '_'" >&2; exit 1; }
        [ -z "${component_kind[$name]:-}" ] || { echo "$where: two components are named $name" >&2; exit 1; }
        component_kind[$name]=${f[0]}; component_machine[$name]=${f[2]}; component_address[$name]=${f[3]}
        case "${f[0]}" in
          storage)
            for port in "${f[4]}" "${f[5]}" "${f[6]}"; do port_number "$port" || { echo "$where: $port is not a port" >&2; exit 1; }; done
            storage_ports[$name]="${f[4]} ${f[5]} ${f[6]}"; storage_group[$name]=${f[7]}; storages+=("$name") ;;
          insert)
            port_number "${f[4]}" || { echo "$where: ${f[4]} is not a port" >&2; exit 1; }
            insert_port[$name]=${f[4]}; insert_groups[$name]=${f[5]}; inserts+=("$name") ;;
          select)
            port_number "${f[4]}" || { echo "$where: ${f[4]} is not a port" >&2; exit 1; }
            select_port[$name]=${f[4]}; select_groups[$name]=${f[5]}; select_scopes[$name]=${f[6]}; selects+=("$name") ;;
        esac ;;
      flag)
        [ "${#f[@]}" = 3 ] || { echo "$where: <storage | insert | select> <-name or -name=value>" >&2; exit 1; }
        flag=${f[2]}; flag_name=${flag#-}; flag_name=${flag_name%%=*}
        [[ "$flag" =~ ^-[A-Za-z][A-Za-z0-9._-]*(=.*)?$ ]] || { echo "$where: $flag is not -name or -name=value" >&2; exit 1; }
        [[ "$script_flags" != *" $flag_name "* ]] || { echo "refused: $where: the recipe sets -$flag_name itself" >&2; exit 1; }
        [[ "$flag_name" != *Addr* ]] || { echo "refused: $where: -$flag_name names an address; addresses come from placement.components" >&2; exit 1; }
        case "${f[1]}" in
          storage) storage_flags+=("$flag") ;;
          insert) insert_flags+=("$flag") ;;
          select) select_flags+=("$flag") ;;
          *) echo "$where: flag ${f[1]}: storage, insert or select" >&2; exit 1 ;;
        esac ;;
      *) echo "$where: unknown item ${f[0]}" >&2; exit 1 ;;
    esac
  done < <(printf '%s\n' "${ASAPBENCH_COMPONENTS:-}"; for flag in ${server_flags[@]+"${server_flags[@]}"}; do printf 'flag %s\n' "$flag"; done)
  [ "${#storages[@]}" -gt 0 ] && [ "${#inserts[@]}" -gt 0 ] && [ "${#selects[@]}" -gt 0 ] \
    || { echo "placement.components needs at least one storage, one insert and one select" >&2; exit 1; }
  for name in "${!component_machine[@]}"; do
    [ -n "${machine_access[${component_machine[$name]}]:-}" ] \
      || { echo "component $name is on machine ${component_machine[$name]}, which placement.components does not name" >&2; exit 1; }
  done

  for name in "${inserts[@]}"; do storage_nodes_for "${insert_groups[$name]}" 1 >/dev/null; done
  for name in "${selects[@]}"; do
    groups=${select_groups[$name]}; [ "$groups" = "*" ] && groups=-
    storage_nodes_for "$groups" 2 >/dev/null
  done

  used_machines=()
  for machine in "${machines[@]}"; do
    for name in "${!component_machine[@]}"; do
      if [ "${component_machine[$name]}" = "$machine" ]; then used_machines+=("$machine"); break; fi
    done
  done

}

in_groups() {
  local group=$1 groups=$2
  [ "$groups" = "*" ] && return 0
  [[ ",$groups," == *",$group,"* ]]
}

storage_nodes_for() {
  local groups=$1 port_index=$2 nodes=() name ports
  for name in "${storages[@]}"; do
    if [ "$groups" = - ] || in_groups "${storage_group[$name]}" "$groups"; then
      read -r -a ports <<<"${storage_ports[$name]}"
      nodes+=("${component_address[$name]}:${ports[$port_index]}")
    fi
  done
  [ "${#nodes[@]}" -gt 0 ] || { echo "routing groups $groups have no storage node" >&2; exit 1; }
  (IFS=,; echo "${nodes[*]}")
}

json_list() {
  local value=$1 out="" item
  [ "$value" = - ] || [ "$value" = "*" ] && { echo "[]"; return; }
  IFS=, read -r -a items <<<"$value"
  for item in "${items[@]}"; do out+="${out:+, }\"$item\""; done
  echo "[$out]"
}

component_resources() {
  local name=$1 group access read_back cores memory_node limit swap swaps
  local kind=${component_kind[$name]}
  group=$(printf %q "${component_cgroup[$name]}")
  access=${machine_access[${component_machine[$name]}]}
  read_back=$(on "$access" "id=\$(head -n 1 $group/cgroup.procs) && [ -n \"\$id\" ] \
    && echo \"cores \$(sed -n 's/^Cpus_allowed_list:[[:space:]]*//p' /proc/\$id/status)\" \
    && echo \"memory_node \$(sed -n '1s/^[^ ]* \\([^ ]*\\).*/\\1/p' /proc/\$id/numa_maps 2>/dev/null)\" \
    && echo \"memory_limit \$(cat $group/memory.max 2>/dev/null || echo max)\" \
    && echo \"swap \$(cat $group/memory.swap.max 2>/dev/null || echo none)\" \
    && echo \"swaps \$(wc -l < /proc/swaps)\"") \
    || { echo "$name: its processes and limits cannot be read from $group on ${component_machine[$name]}" >&2; return 1; }
  cores=$(sed -n 's/^cores //p' <<<"$read_back")
  memory_node=$(sed -n 's/^memory_node //p' <<<"$read_back")
  limit=$(sed -n 's/^memory_limit //p' <<<"$read_back")
  swap=$(sed -n 's/^swap //p' <<<"$read_back")
  swaps=$(sed -n 's/^swaps *//p' <<<"$read_back")
  if [ -z "$(kind_setting "$kind" cores)" ]; then
    cores=""
  elif [ "$(cpu_numbers "$cores")" != "$(cpu_numbers "$(kind_setting "$kind" cores)")" ]; then
    echo "$name: settings.${kind}_cores $(kind_setting "$kind" cores) is not in effect: it runs on $cores" >&2
    return 1
  fi
  if [ -z "$(kind_setting "$kind" memory_node)" ]; then
    memory_node=""
  elif [[ "$memory_node" != bind* ]] \
    || [ "$(cpu_numbers "${memory_node##*:}")" != "$(cpu_numbers "$(kind_setting "$kind" memory_node)")" ]; then
    echo "$name: settings.${kind}_memory_node $(kind_setting "$kind" memory_node) is not in effect: its memory policy is ${memory_node:-unknown}" >&2
    return 1
  else
    memory_node=${memory_node##*:}
  fi
  [ "$limit" != max ] || limit=""
  if [ "$limit" != "$(memory_bytes "$(kind_setting "$kind" memory_limit)")" ]; then
    echo "$name: settings.${kind}_memory_limit $(kind_setting "$kind" memory_limit) is not in effect: $group has ${limit:-none}" >&2
    return 1
  fi
  if [ -n "$limit" ] && [ "$swap" != 0 ] && { [ "$swap" != none ] || [ "$swaps" -gt 1 ]; }; then
    echo "$name: settings.${kind}_memory_limit does not hold: swap may be used on top" >&2
    return 1
  fi
  printf '%s: {"cores": %s, "memory_node": %s, "memory_limit": %s}' "$(json_string "$name")" \
    "$(json_string "$cores")" "$(json_string "$memory_node")" "$(json_string "$limit")"
}

start_component() {
  local name=$1 binary=$2 flag cores memory_node limit
  shift 2
  local machine=${component_machine[$name]} kind=${component_kind[$name]} access unit command
  access=${machine_access[$machine]}
  unit=asapbench-$ASAPBENCH_SYSTEM_NAME-$name-$run_id
  cores=$(kind_setting "$kind" cores)
  memory_node=$(kind_setting "$kind" memory_node)
  limit=$(memory_bytes "$(kind_setting "$kind" memory_limit)")
  command="cd $(printf %q "$state_dir") || exit 1; nohup systemd-run --user --scope --quiet --collect --unit=$(printf %q "$unit")"
  [ -z "$limit" ] || command+=" -p MemoryMax=$limit -p MemorySwapMax=0"
  [ -z "$stop_timeout" ] || command+=" -p TimeoutStopSec=$stop_timeout"
  command+=" --"
  [ -z "$cores" ] || command+=" taskset -c $cores"
  [ -z "$memory_node" ] || command+=" numactl --membind=$memory_node"
  command+=" $(printf %q "$state_dir/bin/$binary")"
  for flag in "$@"; do command+=" $(printf %q "$flag")"; done
  command+=" > $(printf %q "$state_dir/logs/$name.log") 2>&1 < /dev/null &"
  grep -qxF -- "$access $unit" "$started" || echo "$access $unit" >> "$started"
  on "$access" "$command"
  local group=""
  for _ in $(seq 1 50); do
    group=$(on "$access" "systemctl --user show -p ControlGroup --value $(printf %q "$unit.scope") 2>/dev/null" || true)
    [ -n "$group" ] && break
    sleep 0.2
  done
  [ -n "$group" ] || { echo "$name did not start on $machine (see $state_dir/logs/$name.log there)" >&2; return 1; }
  component_cgroup[$name]=/sys/fs/cgroup$group
}

wait_healthy() {
  local name=$1 url=$2
  wait_until "$ready_timeout" "" curl -sf -o /dev/null "$url/health" && return 0
  echo "$name at $url did not answer /health (see $state_dir/logs/$name.log on ${component_machine[$name]})" >&2
  return 1
}

restart() {
  existing_state_directory
  read_components
  started=$state_dir/started.txt
  [ -s "$started" ] || { echo "nothing was started from $state_dir; start it with: asapbench system-bench start $ASAPBENCH_SYSTEM_FILE" >&2; exit 1; }
  run_id=$(cat "$state_dir/run-id.txt")
  [ "$(inputs)" = "$(cat "$state_dir/inputs.txt")" ] \
    || { echo "refused: the components, flags or settings of the system file changed since the start; stop and start it" >&2; exit 1; }
  q=$(printf %q "$state_dir")
  for machine in "${used_machines[@]}"; do
    on "${machine_access[$machine]}" "[ -f $q/$marker ] && [ -d $q/data ]" \
      || { echo "refused: $state_dir on $machine was not made by up" >&2; exit 1; }
  done
  stop_units
  while read -r access unit; do
    on "$access" "for try in \$(seq 1 50); do [ \"\$(systemctl --user show -p LoadState --value $(printf %q "$unit.scope") 2>/dev/null)\" = loaded ] || exit 0; systemctl --user reset-failed $(printf %q "$unit.scope") 2>/dev/null; sleep 0.2; done; exit 1" \
      || { echo "$unit on $access is stopped but systemd still holds it" >&2; exit 1; }
  done < "$started"
  for machine in "${used_machines[@]}"; do
    on "${machine_access[$machine]}" "[ -f $q/$marker ] && find $q/data -mindepth 1 -delete"
  done
  start_components
  write_deployment_record
}

up() {
  read_components
  for machine in "${used_machines[@]}"; do
    on "${machine_access[$machine]}" "[ -f /sys/fs/cgroup/cgroup.controllers ]" \
      || { echo "machine $machine does not mount control groups v2 at /sys/fs/cgroup; the benchmark reads CPU and memory only from control groups v2" >&2; exit 1; }
    for name in "${!component_machine[@]}"; do
      [ "${component_machine[$name]}" = "$machine" ] || continue
      if [ -n "$(kind_setting "${component_kind[$name]}" cores)" ]; then
        on "${machine_access[$machine]}" "command -v taskset >/dev/null" \
          || { echo "refused: settings.${component_kind[$name]}_cores: machine $machine has no taskset (util-linux)" >&2; exit 1; }
      fi
      if [ -n "$(kind_setting "${component_kind[$name]}" memory_node)" ]; then
        on "${machine_access[$machine]}" "command -v numactl >/dev/null" \
          || { echo "refused: settings.${component_kind[$name]}_memory_node: machine $machine has no numactl" >&2; exit 1; }
      fi
    done
    if [ "$(on "${machine_access[$machine]}" "loginctl show-user \"\$(id -un)\" -p Linger --value 2>/dev/null || true")" != yes ]; then
      echo "warning: machine $machine does not keep this user's services after the last login session ends (Linger is not yes), so its components stop then: keep a login session open on it while the cluster runs, or enable lingering (loginctl enable-linger)" >&2
    fi
  done

  require_own_state_directory
  [ ! -s "$state_dir/started.txt" ] || { echo "refused: $state_dir still lists started units; run down first" >&2; exit 1; }
  q=$(printf %q "$state_dir")
  for machine in "${used_machines[@]}"; do
    on "${machine_access[$machine]}" "if [ -e $q ]; then [ -f $q/$marker ] || { echo 'refused: $state_dir exists on $machine and was not made by the benchmark' >&2; exit 1; }; [ ! -s $q/started.txt ] || { echo 'refused: $state_dir on $machine still lists started units; run down first' >&2; exit 1; }; fi"
  done
  for machine in "${used_machines[@]}"; do
    on "${machine_access[$machine]}" "rm -rf $q; mkdir -p $q/bin $q/data $q/logs && touch $q/$marker"
  done
  [ -f "$state_dir/$marker" ] || new_state_directory

  for machine in "${used_machines[@]}"; do
    access=${machine_access[$machine]}
    for binary in $binaries; do
      target=$(printf %q "$state_dir/bin/$binary")
      if [ "$access" = local ]; then
        cp "$download_dir/$binary" "$state_dir/bin/$binary"
      else
        ssh "${ssh_options[@]}" -- "$access" "cat > $target" < "$download_dir/$binary"
      fi
      actual=$(on "$access" "chmod +x $target && sha256sum $target" | cut -d' ' -f1)
      [ "$actual" = "$(binary_sha256 "$binary")" ] || { echo "$binary on $machine: sha256 $actual != $(binary_sha256 "$binary")" >&2; exit 1; }
    done
  done

  run_id=$(date +%s)-$$
  started=$state_dir/started.txt
  : > "$started"
  echo "$run_id" > "$state_dir/run-id.txt"
  inputs > "$state_dir/inputs.txt"
  save_recipe_settings "tenant=$tenant" "flags=${server_flags[*]+"${server_flags[*]}"}"
  start_components
  write_deployment_record
}

start_components() {
  declare -gA component_cgroup=()
  for name in "${storages[@]}"; do
    read -r -a ports <<<"${storage_ports[$name]}"
    address=${component_address[$name]}
    with_default_flags -retentionPeriod=100y -loggerLevel=WARN -- ${storage_flags[@]+"${storage_flags[@]}"}
    start_component "$name" vmstorage-prod "-storageDataPath=$state_dir/data/$name" \
      "-httpListenAddr=$address:${ports[0]}" "-vminsertAddr=$address:${ports[1]}" "-vmselectAddr=$address:${ports[2]}" \
      "${flags[@]}"
  done
  for name in "${storages[@]}"; do
    read -r -a ports <<<"${storage_ports[$name]}"
    wait_healthy "$name" "http://${component_address[$name]}:${ports[0]}"
  done
  for name in "${inserts[@]}"; do
    with_default_flags -loggerLevel=WARN -- ${insert_flags[@]+"${insert_flags[@]}"}
    start_component "$name" vminsert-prod \
      "-httpListenAddr=${component_address[$name]}:${insert_port[$name]}" \
      "-storageNode=$(storage_nodes_for "${insert_groups[$name]}" 1)" "${flags[@]}"
  done
  for name in "${selects[@]}"; do
    groups=${select_groups[$name]}; [ "$groups" = "*" ] && groups=-
    with_default_flags -loggerLevel=WARN -search.latencyOffset=0 -search.disableCache=true \
      -- ${select_flags[@]+"${select_flags[@]}"}
    start_component "$name" vmselect-prod \
      "-cacheDataPath=$state_dir/data/$name-cache" \
      "-httpListenAddr=${component_address[$name]}:${select_port[$name]}" \
      "-storageNode=$(storage_nodes_for "$groups" 2)" "${flags[@]}"
  done
  for name in "${inserts[@]}"; do wait_healthy "$name" "http://${component_address[$name]}:${insert_port[$name]}"; done
  for name in "${selects[@]}"; do wait_healthy "$name" "http://${component_address[$name]}:${select_port[$name]}"; done
}

write_deployment_record() {
  component_limits=""
  for name in "${storages[@]}" "${inserts[@]}" "${selects[@]}"; do
    limits=$(component_resources "$name")
    component_limits+="${component_limits:+, }$limits"
  done

  {
    echo "{"
    echo "  \"tenant\": $tenant,"
    echo "  \"storage_nodes\": ["
    separator=""
    for name in "${storages[@]}"; do
      read -r -a ports <<<"${storage_ports[$name]}"
      group=""
      [ "${storage_group[$name]}" = - ] || group=", \"routing_group\": \"${storage_group[$name]}\""
      printf '%s    {"name": "%s", "url": "http://%s:%s"%s}' "$separator" "$name" "${component_address[$name]}" "${ports[0]}" "$group"
      separator=$',\n'
    done
    printf '\n  ],\n  "insert_entry_points": [\n'
    separator=""
    for name in "${inserts[@]}"; do
      printf '%s    {"name": "%s", "url": "http://%s:%s", "routing_groups": %s}' "$separator" "$name" \
        "${component_address[$name]}" "${insert_port[$name]}" "$(json_list "${insert_groups[$name]}")"
      separator=$',\n'
    done
    printf '\n  ],\n  "select_entry_points": [\n'
    separator=""
    for name in "${selects[@]}"; do
      printf '%s    {"name": "%s", "url": "http://%s:%s", "scopes": %s}' "$separator" "$name" \
        "${component_address[$name]}" "${select_port[$name]}" "$(json_list "${select_scopes[$name]}")"
      separator=$',\n'
    done
    printf '\n  ],\n  "machines": [\n'
    separator=""
    for machine in "${machines[@]}"; do
      access=${machine_access[$machine]}
      fields="\"name\": \"$machine\""
      [ "$access" = local ] || fields+=", \"ssh_destination\": \"$access\""
      [ "${machine_interface[$machine]}" = - ] || fields+=", \"network_interface\": \"${machine_interface[$machine]}\""
      groups=""
      for name in "${storages[@]}" "${inserts[@]}" "${selects[@]}"; do
        [ "${component_machine[$name]}" = "$machine" ] || continue
        groups+="${groups:+, }\"$name\": \"${component_cgroup[$name]}\""
      done
      printf '%s    {%s, "cgroup_directories": {%s}}' "$separator" "$fields" "$groups"
      separator=$',\n'
    done
    printf '\n  ]\n}\n'
  } > "$state_dir/cluster.json"

  components=""
  releases=""
  for name in "${storages[@]}" "${inserts[@]}" "${selects[@]}"; do
    components+="${components:+,
    }{\"name\": $(json_string "$name"), \"machine\": $(json_string "${machine_access[${component_machine[$name]}]}"), \"cgroup_directory\": $(json_string "${component_cgroup[$name]}")}"
    case ${component_kind[$name]} in
      storage) read -r -a ports <<<"${storage_ports[$name]}"; port=${ports[0]} ;;
      insert) port=${insert_port[$name]} ;;
      select) port=${select_port[$name]} ;;
    esac
    reported=$(curl -sf "http://${component_address[$name]}:$port/metrics" | sed -n 's/^vm_app_version{.*version="[^"]*-tags-\(v[0-9.]*\)-.*/\1/p' | head -n 1)
    releases+="$reported"$'\n'
  done
  release=$(printf '%s' "$releases" | sort -u | paste -sd, -)
  cat > "$ASAPBENCH_DEPLOYMENT_RECORD" <<EOF
{
  "reach": {"deployment": $(json_string "$state_dir/cluster.json")},
  "components": [
    $components
  ],
  "version": {
    "release": $(json_string "$release"),
    "asset_sha256": $(json_string "$(sha256_of "$download_dir/$asset")"),
    "vminsert_sha256": $(json_string "$(binary_sha256 vminsert-prod)"),
    "vmselect_sha256": $(json_string "$(binary_sha256 vmselect-prod)"),
    "vmstorage_sha256": $(json_string "$(binary_sha256 vmstorage-prod)")
  },
  "resources": {
    "components": {$component_limits},
    $(machine_json_fields)
  },
  "state_directory": $(json_string "$state_dir")
}
EOF
}
