#!/usr/bin/env bash
# Verbs: install, up, restart, down. restart keeps the loaded data and only restarts the services, for
# cold one-shot runs; it waits until as many segments are available as before it.
#
# Settings, from the system file:
#   ASAPBENCH_LISTEN_ADDRESS     placement.listen_address, the address the router is published on
#   ASAPBENCH_PORT_ROUTER        placement.ports.router
#   ASAPBENCH_VERSION_IMAGE      version.image, pinned by digest
#   ASAPBENCH_CORES, ASAPBENCH_MEMORY_NODE   resources.cores, resources.memory_node
#   ASAPBENCH_MEMORY_LIMIT       resources.memory_limit, such as 64g (left out: none); swap is not allowed on top
#   ASAPBENCH_MOUNT_TABLE_FILES  mounts.table_files: a directory mounted read-only at the same path,
#                                for files ingestion reads
#   ASAPBENCH_SERVER_FLAGS       flags, each <service>:<property>=<value>, a line of that service's
#                                runtime.properties, such as broker:druid.broker.http.numConnections=50;
#                                the services are common (every service), coordinator-overlord, broker,
#                                router, historical and middleManager. A flag wins over a setting below
#                                for the same property
#   ASAPBENCH_SETTING_PROFILE    settings.profile, default conf/druid/single-server/medium: a directory of the
#                                image with a jvm.config and a runtime.properties for each service
#   ASAPBENCH_SETTING_TASK_HEAP, ASAPBENCH_SETTING_TASK_DIRECT_MEMORY   settings.task_heap, default 8g, and
#                                settings.task_direct_memory, default 5g: of each ingestion task
#   ASAPBENCH_SETTING_<SERVICE>_HEAP, ASAPBENCH_SETTING_<SERVICE>_DIRECT_MEMORY   settings.broker_heap,
#                                settings.broker_direct_memory and so on, for coordinator_overlord, broker,
#                                router, historical and middle_manager; default: the profile's, but 21g of
#                                direct memory for historical with the medium profile
#   ASAPBENCH_SETTING_HISTORICAL_PROCESSING_BUFFER_SIZE   settings.historical_processing_buffer_size, default
#                                1000MiB with the medium profile, else the profile's
#   ASAPBENCH_SETTING_HISTORICAL_USE_CACHE, ASAPBENCH_SETTING_HISTORICAL_POPULATE_CACHE
#                                settings.historical_use_cache, settings.historical_populate_cache, default false
#   ASAPBENCH_SETTING_HISTORICAL_MAX_MERGING_DICTIONARY_SIZE
#                                settings.historical_max_merging_dictionary_size, default 5000000000
#   ASAPBENCH_SETTING_READY_TIMEOUT_SECONDS   settings.ready_timeout_seconds, default 300
#   ASAPBENCH_SETTING_STOP_TIMEOUT_SECONDS    settings.stop_timeout_seconds, default 120: a restart whose
#                                services do not stop by themselves in this time fails

image=${ASAPBENCH_VERSION_IMAGE:?version.image}
container=asapbench-$ASAPBENCH_SYSTEM_NAME
data_dir=$ASAPBENCH_STATE_DIRECTORY
services=(coordinator-overlord broker router historical middleManager)
ready_timeout=$(seconds_setting ready_timeout_seconds 300)
stop_timeout=$(seconds_setting stop_timeout_seconds 120)

setting_prefix() {
  case $1 in
    coordinator-overlord) echo ASAPBENCH_SETTING_COORDINATOR_OVERLORD ;;
    broker) echo ASAPBENCH_SETTING_BROKER ;;
    router) echo ASAPBENCH_SETTING_ROUTER ;;
    historical) echo ASAPBENCH_SETTING_HISTORICAL ;;
    middleManager) echo ASAPBENCH_SETTING_MIDDLE_MANAGER ;;
  esac
}

require_jvm_size() {
  [[ "$2" =~ ^[1-9][0-9]*[kmgKMG]$ ]] || { echo "refused: $1 $2 is not a JVM size such as 8g" >&2; return 1; }
}

property_of() {
  KEY=$2 awk '{
    line = $0
    sub(/^[ \t]+/, "", line)
    if (index(line, ENVIRON["KEY"]) != 1) next
    line = substr(line, length(ENVIRON["KEY"]) + 1)
    if (line !~ /^[ \t]*[=:]/) next
    sub(/^[ \t]*[=:][ \t]*/, "", line)
    value = line
  } END { print value }' "$1"
}

jvm_option_of() {
  tr -s '[:space:]' '\n' < "$1" | sed -n "s/^$2//p" | tail -n 1
}

set_jvm_option() {
  local file=$1 value=$2 option pattern=""
  shift 2
  for option in "$@"; do pattern+="${pattern:+|}$option"; done
  { grep -vE -- "^[[:space:]]*($pattern)" "$file" || true; } > "$file.new"
  for option in "$@"; do echo "$option$value" >> "$file.new"; done
  mv "$file.new" "$file"
}

task_java_options() {
  local array=$1 heap=$2 direct=$3 option='"(-Xms|-Xmx|-XX:MaxDirectMemorySize=)[^"]*"[[:space:]]*,?'
  array=${array#*[}
  array=${array%]*}
  while [[ "$array" =~ $option ]]; do
    array=${array/"${BASH_REMATCH[0]}"/}
  done
  array=$(printf '%s' "$array" | sed 's/^[[:space:],]*//; s/[[:space:],]*$//')
  printf '["-Xms%s","-Xmx%s","-XX:MaxDirectMemorySize=%s"%s]' "$heap" "$heap" "$direct" "${array:+,$array}"
}

properties_of() {
  if [ "$1" = common ]; then
    echo "$configuration/_common/common.runtime.properties"
  else
    echo "$configuration/$1/runtime.properties"
  fi
}

install() {
  [[ "$image" == *@sha256:* ]] || { echo "refused: version.image must be pinned by digest" >&2; exit 1; }
  docker image inspect "$image" >/dev/null 2>&1 || docker pull "$image"
}

down() {
  docker rm -f "$container" >/dev/null 2>&1 || true
}

check_flags() {
  local flag
  for flag in ${server_flags[@]+"${server_flags[@]}"}; do
    [[ "$flag" =~ ^([A-Za-z-]+):([A-Za-z][A-Za-z0-9._-]*)=(.*)$ ]] \
      || { echo "refused: flags: $flag is not <service>:<property>=<value>, such as broker:druid.broker.http.numConnections=50" >&2; return 1; }
    case " common ${services[*]} " in
      *" ${BASH_REMATCH[1]} "*) ;;
      *) echo "refused: flags: $flag: ${BASH_REMATCH[1]} is not one of common ${services[*]}" >&2; return 1 ;;
    esac
    case ${BASH_REMATCH[2]} in
      druid.host | druid.bindOnHost | druid.service | druid.plaintextPort | druid.tlsPort | druid.enablePlaintextPort | druid.enableTlsPort)
        echo "refused: flags: $flag sets what the recipe or the profile sets" >&2; return 1 ;;
    esac
  done
}

configure() {
  local service file prefix value flag array
  for service in "${services[@]}"; do
    for file in jvm.config runtime.properties; do
      [ -f "$configuration/$service/$file" ] \
        || { echo "refused: settings.profile $profile has no $service/$file in the image" >&2; return 1; }
    done
    prefix=$(setting_prefix "$service")
    value=${prefix}_HEAP
    [ -z "${!value:-}" ] || set_jvm_option "$configuration/$service/jvm.config" "${!value}" -Xms -Xmx
    value=${prefix}_DIRECT_MEMORY
    value=${!value:-}
    [ "$service" != historical ] || value=${value:-$historical_direct_memory}
    [ -z "$value" ] || set_jvm_option "$configuration/$service/jvm.config" "$value" -XX:MaxDirectMemorySize=
  done
  [ -f "$(properties_of common)" ] \
    || { echo "refused: settings.profile $profile has no _common/common.runtime.properties in the image" >&2; return 1; }
  for service in common "${services[@]}"; do
    echo >> "$(properties_of "$service")"
  done
  {
    echo "druid.historical.cache.useCache=$use_cache"
    echo "druid.historical.cache.populateCache=$populate_cache"
    [ -z "$processing_buffer_size" ] || echo "druid.processing.buffer.sizeBytes=$processing_buffer_size"
    echo "druid.query.groupBy.maxMergingDictionarySize=$max_merging_dictionary_size"
  } >> "$(properties_of historical)"
  for flag in ${server_flags[@]+"${server_flags[@]}"}; do
    printf '%s\n' "${flag#*:}" >> "$(properties_of "${flag%%:*}")"
  done
  array=$(property_of "$(properties_of middleManager)" druid.indexer.runner.javaOptsArray)
  printf 'druid.indexer.runner.javaOptsArray=%s\n' "$(task_java_options "$array" "$task_heap" "$task_direct_memory")" \
    >> "$(properties_of middleManager)"
}

ready() {
  curl -sf -o /dev/null --max-time 5 -H 'Content-Type: application/json' "$url/druid/v2/sql/" \
    -d '{"query": "SELECT 1"}' &&
    workers=$(curl -sf --max-time 5 "$url/druid/indexer/v1/workers") && [ "$workers" != "[]" ]
}

available_segments() {
  curl -sf --max-time 30 -H 'Content-Type: application/json' "$url/druid/v2/sql/" \
    -d '{"query": "SELECT COUNT(*) AS available FROM sys.segments WHERE is_published = 1 AND is_overshadowed = 0 AND is_available = 1"}' \
    | sed -n 's/.*"available":\([0-9]*\).*/\1/p'
}

ready_with_segments() {
  local available
  ready && available=$(available_segments) && [ "${available:-0}" -ge "$1" ]
}

restart() {
  existing_state_directory
  require_container_directory "$container" /opt/druid/var "$data_dir/var"
  url=$(saved_recipe_setting url)
  profile=$(saved_recipe_setting profile)
  configuration=$data_dir/$profile
  segments=$(available_segments)
  [ -n "$segments" ] || { echo "the running system does not say how many segments it serves" >&2; exit 1; }
  stop_keeping_data "$container" "$stop_timeout"
  docker start "$container" >/dev/null
  wait_until "$ready_timeout" "$container" ready_with_segments "$segments"
  write_deployment_record
}

up() {
  port=${ASAPBENCH_PORT_ROUTER:?placement.ports.router}
  [[ "$image" == *@sha256:* ]] || { echo "refused: version.image must be pinned by digest" >&2; exit 1; }
  medium=conf/druid/single-server/medium
  profile=${ASAPBENCH_SETTING_PROFILE:-$medium}
  [[ "$profile" =~ ^conf/druid/[A-Za-z0-9_./-]+$ && "$profile" != *..* ]] \
    || { echo "refused: settings.profile $profile is not a directory such as $medium" >&2; exit 1; }
  configuration=$data_dir/$profile
  task_heap=${ASAPBENCH_SETTING_TASK_HEAP:-8g}
  task_direct_memory=${ASAPBENCH_SETTING_TASK_DIRECT_MEMORY:-5g}
  require_jvm_size settings.task_heap "$task_heap"
  require_jvm_size settings.task_direct_memory "$task_direct_memory"
  historical_direct_memory=""; processing_buffer_size=""
  [ "$profile" != "$medium" ] || { historical_direct_memory=21g; processing_buffer_size=1000MiB; }
  processing_buffer_size=${ASAPBENCH_SETTING_HISTORICAL_PROCESSING_BUFFER_SIZE:-$processing_buffer_size}
  [[ -z "$processing_buffer_size" || "$processing_buffer_size" =~ ^[1-9][0-9]*([kKmMgG]([iI]?[bB])?)?$ ]] \
    || { echo "refused: settings.historical_processing_buffer_size $processing_buffer_size is not a size such as 1000MiB" >&2; exit 1; }
  use_cache=$(true_or_false settings.historical_use_cache "${ASAPBENCH_SETTING_HISTORICAL_USE_CACHE:-false}")
  populate_cache=$(true_or_false settings.historical_populate_cache "${ASAPBENCH_SETTING_HISTORICAL_POPULATE_CACHE:-false}")
  max_merging_dictionary_size=${ASAPBENCH_SETTING_HISTORICAL_MAX_MERGING_DICTIONARY_SIZE:-5000000000}
  [[ "$max_merging_dictionary_size" =~ ^[0-9]+$ ]] \
    || { echo "refused: settings.historical_max_merging_dictionary_size $max_merging_dictionary_size is not a number of bytes" >&2; exit 1; }
  for service in "${services[@]}"; do
    for what in HEAP DIRECT_MEMORY; do
      name=$(setting_prefix "$service")_$what
      [ -z "${!name:-}" ] || require_jvm_size "$name" "${!name}"
    done
  done
  check_flags
  container_resource_arguments "${ASAPBENCH_CORES:-}" "${ASAPBENCH_MEMORY_NODE:-}" "${ASAPBENCH_MEMORY_LIMIT:-}"
  mounts=()
  if [ -n "${ASAPBENCH_MOUNT_TABLE_FILES:-}" ]; then
    data_directory=$(realpath "$ASAPBENCH_MOUNT_TABLE_FILES")
    mounts=(-v "$data_directory:$data_directory:ro")
  fi

  require_own_state_directory
  docker rm -f "$container" >/dev/null 2>&1 || true
  new_state_directory
  mkdir -p "$data_dir/var/tmp"

  docker run --rm --user "$(id -u):$(id -g)" -v "$data_dir:/out" --entrypoint cp "$image" \
    -R /opt/druid/bin /opt/druid/conf /etc/passwd /etc/group /out/
  printf '%s:x:%s:%s::/opt/druid:/bin/sh\n' "$(id -un)" "$(id -u)" "$(id -g)" >> "$data_dir/passwd"
  printf '%s:x:%s:\n' "$(id -gn)" "$(id -g)" >> "$data_dir/group"
  configure
  url=http://$ASAPBENCH_LISTEN_ADDRESS:$port
  save_recipe_settings "url=$url" "profile=$profile" "flags=${server_flags[*]+"${server_flags[*]}"}"

  docker run -d --name "$container" -p "$ASAPBENCH_LISTEN_ADDRESS:$port:8888" \
    ${resource_arguments[@]+"${resource_arguments[@]}"} --user "$(id -u):$(id -g)" \
    -v "$data_dir/bin:/opt/druid/bin:ro" -v "$data_dir/conf:/opt/druid/conf:ro" -v "$data_dir/var:/opt/druid/var" \
    -v "$data_dir/passwd:/etc/passwd:ro" -v "$data_dir/group:/etc/group:ro" -e DRUID_LOG_DIR=/opt/druid/var/log \
    ${mounts[@]+"${mounts[@]}"} \
    --entrypoint bash "$image" -c '
      services=()
      stop() {
        trap "" TERM
        kill -TERM "${services[@]}" 2>/dev/null
        wait "${services[@]}"
        kill -TERM "$zookeeper" 2>/dev/null
        wait "$zookeeper"
        exit 0
      }
      trap stop TERM
      bin/run-zk conf &
      zookeeper=$!
      for service in coordinator-overlord broker router historical middleManager; do
        bin/run-druid "$service" "$0" &
        services+=("$!")
      done
      wait -n' "$profile" >/dev/null
  wait_until "$ready_timeout" "$container" ready
  write_deployment_record
}

service_memory_json() {
  local service separator=""
  printf '{'
  for service in "${services[@]}"; do
    printf '%s%s: {"heap": %s, "direct_memory": %s}' "$separator" "$(json_string "$service")" \
      "$(json_string "$(jvm_option_of "$configuration/$service/jvm.config" -Xmx)")" \
      "$(json_string "$(jvm_option_of "$configuration/$service/jvm.config" -XX:MaxDirectMemorySize=)")"
    separator=", "
  done
  printf '}'
}

write_deployment_record() {
  group=$(container_cgroup "$container")
  require_memory_limit "$group" "${ASAPBENCH_MEMORY_LIMIT:-}"
  historical=$(properties_of historical)
  task_options=$(property_of "$(properties_of middleManager)" druid.indexer.runner.javaOptsArray | tr '",' '\n\n')
  cat > "$ASAPBENCH_DEPLOYMENT_RECORD" <<EOF
{
  "reach": {"url": $(json_string "$url")},
  "cpu_and_memory": {"cgroup": {"directory": $(json_string "$group")}},
  "version": {
    "image": $(json_string "$(running_image_of "$container" "$image")"),
    "image_id": $(json_string "$(docker inspect -f '{{.Image}}' "$container")"),
    "reported": $(json_string "$(curl -sf "$url/status" | sed -n 's/.*"version":"\([^"]*\)".*/\1/p')"),
    "profile": $(json_string "$profile")
  },
  "resources": {
    "task_heap": $(json_string "$(sed -n 's/^-Xmx//p' <<<"$task_options" | tail -n 1)"),
    "task_direct_memory": $(json_string "$(sed -n 's/^-XX:MaxDirectMemorySize=//p' <<<"$task_options" | tail -n 1)"),
    "service_memory": $(service_memory_json),
    "historical_processing_buffer_size": $(json_string "$(property_of "$historical" druid.processing.buffer.sizeBytes)"),
    "historical_use_cache": $(json_string "$(property_of "$historical" druid.historical.cache.useCache)"),
    "historical_populate_cache": $(json_string "$(property_of "$historical" druid.historical.cache.populateCache)"),
    "historical_max_merging_dictionary_size": $(json_string "$(property_of "$historical" druid.query.groupBy.maxMergingDictionarySize)"),
    $(container_json_fields "$container" "$group")
  },
  "state_directory": $(json_string "$data_dir")
}
EOF
}
