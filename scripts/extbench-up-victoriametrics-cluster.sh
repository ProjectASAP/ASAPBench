#!/usr/bin/env bash
set -euo pipefail

usage() {
  cat <<'EOF'
  scripts/extbench-up-victoriametrics-cluster.sh up   <layout-file> <state-dir>
  scripts/extbench-up-victoriametrics-cluster.sh down <state-dir>
  scripts/extbench-up-victoriametrics-cluster.sh check-listen-host <address>

Starts a VictoriaMetrics v1.154.1 cluster for
`approxbench system-bench periodic-queries --system victoriametrics --victoriametrics-deployment <state-dir>/deployment.json`:
vmstorage, vminsert and vmselect processes on the machines the layout file names, on this host or over SSH,
each in a `systemd-run --user --scope` unit of its own so its control group can be read. `down` stops exactly
the units `up` started (listed in <state-dir>/started.txt). The state dir has the same absolute path on every
machine; the script only deletes a state dir it created (it holds the marker file .extbench-data-dir).

Layout file, one item per line, fields separated by spaces, `#` starts a comment:
  machine <name> <local | SSH destination> <network interface | ->
  storage <name> <machine> <address> <http port> <vminsert port> <vmselect port> <routing group | ->
  insert  <name> <machine> <address> <http port> <routing groups, comma-separated | ->
  select  <name> <machine> <address> <http port> <routing groups it reads, comma-separated | *> <scopes | ->
  flag    <storage | insert | select> <-name or -name=value>
An insert with routing groups writes to the storage nodes of those groups and receives their data; one with
`-` writes to every storage node and receives the data of every other group. A select reads the storage nodes
of its groups (`*`: every one) and answers the scopes it lists (`-`: every scope no other select lists).
A flag line gives every component of that kind one more command-line flag, such as the query limits a
single-node server is started with (`flag select -search.maxPointsPerTimeseries=1000000`). The flags the
script sets itself and every flag that names an address are refused.

Example:
  machine a local eth1
  machine b bench@10.0.0.2 eth1
  storage storage-east b 10.0.0.2 8482 8400 8401 east
  storage storage-west a 10.0.0.1 8482 8400 8401 west
  insert insert-east a 10.0.0.1 8480 east
  insert insert-west a 10.0.0.1 8490 west
  select select-east a 10.0.0.1 8481 east east
  select select-west a 10.0.0.1 8491 west west
  select select-all a 10.0.0.1 8501 * -

Every address must be a private (10/8, 172.16/12, 192.168/16) or loopback address, never 0.0.0.0 or a public
one: the components have no password. Every port each component opens is bound to its address.

Environment:
  SSH       the SSH client (default: ssh)
  TENANT    the tenant written to the deployment file (default: 0)
EOF
}

version=v1.154.1
asset=victoria-metrics-linux-amd64-$version-cluster.tar.gz
asset_sha256=590b16248260b7b703e042e020cfe62bdeff76f77c8b7fd69c603cb66ae0d8d2
binaries="vminsert-prod vmselect-prod vmstorage-prod"
binary_sha256() {
  case $1 in
    vminsert-prod) echo 0fdb7130fdca1dca0fc15116d5699c7dce5512d1ed3f46c5721a5e0fb91d5f49 ;;
    vmselect-prod) echo 34bd1fff295d53a4affb18b4c0ee630d32d2fd795db8358b6786f56f10b5854b ;;
    vmstorage-prod) echo 847c691ac79a630e568c2069af8ef838c693e29a14d2085dfac91f5fac1ad212 ;;
  esac
}
marker=.extbench-data-dir
ssh_program=${SSH:-ssh}
ssh_options=(-o BatchMode=yes -o ConnectTimeout=10)

private_address() {
  local a b c d
  IFS=. read -r a b c d <<<"$1" || return 1
  [ -n "$d" ] || return 1
  for octet in "$a" "$b" "$c" "$d"; do
    [[ "$octet" =~ ^[0-9]+$ ]] && [ "$octet" -le 255 ] || return 1
  done
  [ "$a" = 10 ] && return 0
  [ "$a" = 127 ] && return 0
  [ "$a" = 172 ] && [ "$b" -ge 16 ] && [ "$b" -le 31 ] && return 0
  [ "$a" = 192 ] && [ "$b" = 168 ] && return 0
  return 1
}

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
    "$ssh_program" "${ssh_options[@]}" -- "$access" "$*" < /dev/null
  fi
}

action=${1:-help}

if [ "$action" = help ] || [ "$action" = --help ]; then
  usage
  exit
fi

if [ "$action" = check-listen-host ]; then
  private_address "${2:?address}"
  exit
fi

if [ "$action" = down ]; then
  state_dir=$(realpath -m "${2:?state dir}")
  [ -f "$state_dir/$marker" ] || { echo "refused: $state_dir was not made by this script" >&2; exit 1; }
  [ -f "$state_dir/started.txt" ] || { echo "nothing was started from $state_dir" >&2; exit 0; }
  status=0
  while read -r access unit; do
    [ -n "$unit" ] || continue
    if on "$access" "systemctl --user stop $(printf %q "$unit.scope") 2>/dev/null; case \$(systemctl --user is-active $(printf %q "$unit.scope") 2>/dev/null) in inactive|failed|unknown) exit 0;; *) exit 1;; esac"; then
      echo "stopped $unit on $access"
    else
      echo "could not stop $unit on $access" >&2; status=1
    fi
  done < "$state_dir/started.txt"
  [ "$status" = 0 ] && rm -f "$state_dir/started.txt"
  exit "$status"
fi

[ "$action" = up ] || { echo "unknown action $action" >&2; exit 2; }
layout=${2:?layout file}; state_dir=$(realpath -m "${3:?state dir}")
[ -f "$layout" ] || { echo "no layout file $layout" >&2; exit 1; }

declare -A machine_access machine_interface component_machine component_address component_kind
machines=(); storages=(); inserts=(); selects=()
declare -A storage_ports storage_group insert_port insert_groups select_port select_groups select_scopes
storage_flags=(); insert_flags=(); select_flags=()
script_flags=" storageDataPath retentionPeriod loggerLevel httpListenAddr vminsertAddr vmselectAddr storageNode cacheDataPath search.latencyOffset search.disableCache "
line_number=0
while IFS= read -r line || [ -n "$line" ]; do
  line_number=$((line_number + 1))
  line=${line%%#*}
  read -r -a f <<<"$line" || true
  [ "${#f[@]}" -gt 0 ] || continue
  where="$layout:$line_number"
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
      private_address "${f[3]}" || { echo "refused: $where: ${f[3]} is not a private or loopback address" >&2; exit 1; }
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
      [ "${#f[@]}" = 3 ] || { echo "$where: flag <storage | insert | select> <-name or -name=value>" >&2; exit 1; }
      flag=${f[2]}; flag_name=${flag#-}; flag_name=${flag_name%%=*}
      [[ "$flag" =~ ^-[A-Za-z][A-Za-z0-9._-]*(=.*)?$ ]] || { echo "$where: $flag is not -name or -name=value" >&2; exit 1; }
      [[ "$script_flags" != *" $flag_name "* ]] || { echo "refused: $where: the script sets -$flag_name itself" >&2; exit 1; }
      [[ "$flag_name" != *Addr* ]] || { echo "refused: $where: -$flag_name names an address; addresses come from the component lines" >&2; exit 1; }
      case "${f[1]}" in
        storage) storage_flags+=("$flag") ;;
        insert) insert_flags+=("$flag") ;;
        select) select_flags+=("$flag") ;;
        *) echo "$where: flag ${f[1]}: storage, insert or select" >&2; exit 1 ;;
      esac ;;
    *) echo "$where: unknown item ${f[0]}" >&2; exit 1 ;;
  esac
done < "$layout"
[ "${#storages[@]}" -gt 0 ] && [ "${#inserts[@]}" -gt 0 ] && [ "${#selects[@]}" -gt 0 ] \
  || { echo "the layout needs at least one storage, one insert and one select" >&2; exit 1; }
for name in "${!component_machine[@]}"; do
  [ -n "${machine_access[${component_machine[$name]}]:-}" ] \
    || { echo "component $name is on machine ${component_machine[$name]}, which the layout does not name" >&2; exit 1; }
done
tenant=${TENANT:-0}
[[ "$tenant" =~ ^[0-9]+$ ]] || { echo "TENANT must be a number" >&2; exit 1; }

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

for machine in "${used_machines[@]}"; do
  if [ "$(on "${machine_access[$machine]}" "loginctl show-user \"\$(id -un)\" -p Linger --value 2>/dev/null || true")" != yes ]; then
    echo "warning: machine $machine does not keep this user's services after the last login session ends (Linger is not yes), so its components stop then: keep a login session open on it while the cluster runs, or enable lingering (loginctl enable-linger)" >&2
  fi
done

if [ -e "$state_dir" ] && [ ! -f "$state_dir/$marker" ]; then
  echo "refused: $state_dir exists and was not made by this script" >&2; exit 1
fi
[ ! -s "$state_dir/started.txt" ] || { echo "refused: $state_dir still lists started units; run down first" >&2; exit 1; }
q=$(printf %q "$state_dir")
for machine in "${used_machines[@]}"; do
  on "${machine_access[$machine]}" "if [ -e $q ]; then [ -f $q/$marker ] || { echo 'refused: $state_dir exists on $machine and was not made by this script' >&2; exit 1; }; [ ! -s $q/started.txt ] || { echo 'refused: $state_dir on $machine still lists started units; run down first' >&2; exit 1; }; fi"
done
for machine in "${used_machines[@]}"; do
  on "${machine_access[$machine]}" "rm -rf $q; mkdir -p $q/bin $q/data $q/logs && touch $q/$marker"
done
[ -f "$state_dir/$marker" ] || { mkdir -p "$state_dir"; touch "$state_dir/$marker"; }

download_dir=$state_dir/download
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

for machine in "${used_machines[@]}"; do
  access=${machine_access[$machine]}
  for binary in $binaries; do
    target=$(printf %q "$state_dir/bin/$binary")
    if [ "$access" = local ]; then
      cp "$download_dir/$binary" "$state_dir/bin/$binary"
    else
      "$ssh_program" "${ssh_options[@]}" -- "$access" "cat > $target" < "$download_dir/$binary"
    fi
    actual=$(on "$access" "chmod +x $target && sha256sum $target" | cut -d' ' -f1)
    [ "$actual" = "$(binary_sha256 "$binary")" ] || { echo "$binary on $machine: sha256 $actual != $(binary_sha256 "$binary")" >&2; exit 1; }
  done
done

run_id=$(date +%s)-$$
started=$state_dir/started.txt
: > "$started"
declare -A component_cgroup
start_component() {
  local name=$1 binary=$2; shift 2
  local machine=${component_machine[$name]} access unit command
  access=${machine_access[$machine]}
  unit=extbench-victoriametrics-$name-$run_id
  command="cd $(printf %q "$state_dir") || exit 1; nohup systemd-run --user --scope --quiet --collect --unit=$(printf %q "$unit")"
  command+=" -- $(printf %q "$state_dir/bin/$binary")"
  for flag in "$@"; do command+=" $(printf %q "$flag")"; done
  command+=" > $(printf %q "$state_dir/logs/$name.log") 2>&1 < /dev/null &"
  echo "$access $unit" >> "$started"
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
  for _ in $(seq 1 60); do
    curl -sf "$url/health" >/dev/null && return 0
    sleep 1
  done
  echo "$name at $url did not answer /health (see $state_dir/logs/$name.log on ${component_machine[$name]})" >&2
  return 1
}

stop_on_failure() {
  echo "starting the cluster failed; stopping what was started" >&2
  "$0" down "$state_dir" >&2 || true
}
trap stop_on_failure ERR

for name in "${storages[@]}"; do
  read -r -a ports <<<"${storage_ports[$name]}"
  address=${component_address[$name]}
  start_component "$name" vmstorage-prod \
    "-storageDataPath=$state_dir/data/$name" -retentionPeriod=100y -loggerLevel=WARN \
    "-httpListenAddr=$address:${ports[0]}" "-vminsertAddr=$address:${ports[1]}" "-vmselectAddr=$address:${ports[2]}" \
    ${storage_flags[@]+"${storage_flags[@]}"}
done
for name in "${storages[@]}"; do
  read -r -a ports <<<"${storage_ports[$name]}"
  wait_healthy "$name" "http://${component_address[$name]}:${ports[0]}"
done
for name in "${inserts[@]}"; do
  start_component "$name" vminsert-prod -loggerLevel=WARN \
    "-httpListenAddr=${component_address[$name]}:${insert_port[$name]}" \
    "-storageNode=$(storage_nodes_for "${insert_groups[$name]}" 1)" ${insert_flags[@]+"${insert_flags[@]}"}
done
for name in "${selects[@]}"; do
  groups=${select_groups[$name]}; [ "$groups" = "*" ] && groups=-
  start_component "$name" vmselect-prod -loggerLevel=WARN -search.latencyOffset=0 -search.disableCache=true \
    "-cacheDataPath=$state_dir/data/$name-cache" \
    "-httpListenAddr=${component_address[$name]}:${select_port[$name]}" \
    "-storageNode=$(storage_nodes_for "$groups" 2)" ${select_flags[@]+"${select_flags[@]}"}
done
for name in "${inserts[@]}"; do wait_healthy "$name" "http://${component_address[$name]}:${insert_port[$name]}"; done
for name in "${selects[@]}"; do wait_healthy "$name" "http://${component_address[$name]}:${select_port[$name]}"; done
trap - ERR

json_list() {
  local value=$1 out="" item
  [ "$value" = - ] || [ "$value" = "*" ] && { echo "[]"; return; }
  IFS=, read -r -a items <<<"$value"
  for item in "${items[@]}"; do out+="${out:+, }\"$item\""; done
  echo "[$out]"
}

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
} > "$state_dir/deployment.json"

{ echo "version $version"
  echo "asset $asset"
  echo "asset_sha256 $asset_sha256"
  for name in "${storages[@]}" "${inserts[@]}" "${selects[@]}"; do
    echo "component $name ${component_kind[$name]} ${component_machine[$name]} ${component_cgroup[$name]}"
  done
  echo "deployment $state_dir/deployment.json"; } > "$state_dir/versions.txt"
cat "$state_dir/versions.txt"
