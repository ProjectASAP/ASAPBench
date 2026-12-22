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

thread_siblings() {
  local core
  for core in ${1//,/ }; do
    printf '%s:%s ' "$core" "$(cat "/sys/devices/system/cpu/cpu$core/topology/thread_siblings_list")"
  done
}
