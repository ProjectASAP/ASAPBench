#!/usr/bin/env bash
# Verbs: install (clones the repository at the commit and builds it into the install directory),
# up, restart, down.
#
# Settings, from the system file:
#   ASAPBENCH_LISTEN_ADDRESS        placement.listen_address
#   ASAPBENCH_PORT_HTTP             placement.ports.http
#   ASAPBENCH_VERSION_REPOSITORY    version.repository
#   ASAPBENCH_VERSION_COMMIT        version.commit
#   ASAPBENCH_VERSION_BASE_IMAGE    version.base_image: the image the data plane runs in, pinned by
#                                   digest; its glibc must be at least the build host's
#   ASAPBENCH_SETTING_PLAN_FILE     settings.plan_file: the plan the data plane runs
#   ASAPBENCH_CORES, ASAPBENCH_MEMORY_NODE   resources.cores, resources.memory_node
#   ASAPBENCH_SERVER_FLAGS          flags: more data_plane arguments

repository=${ASAPBENCH_VERSION_REPOSITORY:?version.repository}
commit=${ASAPBENCH_VERSION_COMMIT:?version.commit}
image=${ASAPBENCH_VERSION_BASE_IMAGE:?version.base_image}
build_dir=$ASAPBENCH_INSTALL_DIRECTORY
container=asapbench-$ASAPBENCH_SYSTEM_NAME
data_dir=$ASAPBENCH_STATE_DIRECTORY

built() {
  local source=$build_dir/source
  [ -d "$source/.git" ] || { echo "no build in $build_dir; run: approxbench system-bench install $ASAPBENCH_SYSTEM_FILE" >&2; return 1; }
  [ "$(git -C "$source" rev-parse HEAD)" = "$commit" ] \
    || { echo "$source is not at $commit; run: approxbench system-bench install $ASAPBENCH_SYSTEM_FILE" >&2; return 1; }
  [ -f "$build_dir/build.txt" ] && [ "$(sed -n 's/^commit //p' "$build_dir/build.txt")" = "$commit" ] \
    || { echo "$build_dir has no finished build of $commit; run: approxbench system-bench install $ASAPBENCH_SYSTEM_FILE" >&2; return 1; }
  for binary in control_plane data_plane; do
    [ -x "$build_dir/target/release/$binary" ] || { echo "no $binary in $build_dir; run: approxbench system-bench install $ASAPBENCH_SYSTEM_FILE" >&2; return 1; }
    [ "$(sha256sum "$build_dir/target/release/$binary" | cut -d' ' -f1)" = "$(sed -n "s/^${binary}_sha256 //p" "$build_dir/build.txt")" ] \
      || { echo "$build_dir/target/release/$binary is not the $binary $build_dir/build.txt records; run: approxbench system-bench install $ASAPBENCH_SYSTEM_FILE" >&2; return 1; }
  done
}

cgroup_of() {
  echo "/sys/fs/cgroup/system.slice/docker-$(docker inspect -f '{{.Id}}' "$1").scope"
}

wait_ready() {
  for _ in $(seq 1 60); do
    curl -sf "http://$1/-/ready" >/dev/null && return 0; sleep 1
  done
  curl -sf "http://$1/-/ready" >/dev/null || { echo "the server did not start" >&2; docker logs "$2" >&2; exit 1; }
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
      -p control_plane -p data_plane)
    { echo "commit $commit"
      echo "rustc $(cd "$source" && rustc --version)"
      for binary in control_plane data_plane; do
        echo "${binary}_sha256 $(sha256sum "$build_dir/target/release/$binary" | cut -d' ' -f1)"
      done; } > "$build_dir/build.txt"
  fi
  cat "$build_dir/build.txt" >&2
  docker image inspect "$image" >/dev/null 2>&1 || docker pull "$image"
}

down() {
  docker rm -f "$container" >/dev/null 2>&1 || true
}

restart() {
  existing_state_directory
  views=$(docker inspect -f '{{range .Mounts}}{{if eq .Destination "/views"}}{{.Source}}{{end}}{{end}}' "$container") \
    || { echo "no container $container; start it with: approxbench system-bench start" >&2; exit 1; }
  [ "$views" = "$data_dir/views" ] \
    || { echo "refused: container $container keeps its views in ${views:-no directory}, not $data_dir/views" >&2; exit 1; }
  docker stop "$container" >/dev/null
  find "$data_dir/views" -mindepth 1 -delete
  docker start "$container" >/dev/null
  wait_ready "$(docker inspect -f '{{range .Args}}{{println .}}{{end}}' "$container" | sed -n '/^--listen$/{n;p;}')" "$container"
  write_deployment_record
}

up() {
  refuse_setting ASAPBENCH_MEMORY_LIMIT
  http_port=${ASAPBENCH_PORT_HTTP:?placement.ports.http}
  plan=$(realpath "${ASAPBENCH_SETTING_PLAN_FILE:?settings.plan_file: the plan the data plane runs}")
  [[ "$image" == *@sha256:* ]] || { echo "refused: version.base_image must be pinned by digest" >&2; exit 1; }
  built
  binary=$build_dir/target/release/data_plane

  require_own_state_directory
  docker rm -f "$container" >/dev/null 2>&1 || true
  new_state_directory
  mkdir -p "$data_dir/views"
  cp "$plan" "$data_dir/plan.json"

  pin=()
  [ -z "${ASAPBENCH_CORES:-}" ] || pin+=(--cpuset-cpus "$ASAPBENCH_CORES")
  [ -z "${ASAPBENCH_MEMORY_NODE:-}" ] || pin+=(--cpuset-mems "$ASAPBENCH_MEMORY_NODE")
  docker run -d --name "$container" --network host \
    ${pin[@]+"${pin[@]}"} --user "$(id -u):$(id -g)" \
    -v "$binary:/usr/local/bin/data_plane:ro" -v "$data_dir/plan.json:/plan.json:ro" \
    -v "$data_dir/views:/views" \
    "$image" /usr/local/bin/data_plane --plan /plan.json --no-forward \
    --listen "$ASAPBENCH_LISTEN_ADDRESS:$http_port" --view-dir /views ${server_flags[@]+"${server_flags[@]}"} >/dev/null
  wait_ready "$ASAPBENCH_LISTEN_ADDRESS:$http_port" "$container"
  write_deployment_record
}

write_deployment_record() {
  group=$(cgroup_of "$container")
  [ -d "$group" ] || { echo "no cgroup at $group (is docker on the systemd cgroup driver?)" >&2; exit 1; }
  address=$(docker inspect -f '{{range .Args}}{{println .}}{{end}}' "$container" | sed -n '/^--listen$/{n;p;}')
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
  "reach": {"url": $(json_string "http://$address")},
  "cpu_and_memory": {"cgroup": {"directory": $(json_string "$group")}},
  "version": {
    "repository": $(json_string "$(git -C "$build_dir/source" remote get-url origin)"),
    "commit": $(json_string "$(sed -n 's/^commit //p' "$build_dir/build.txt")"),
    "base_image": $(json_string "$running_image"),
    "data_plane_sha256": $(json_string "$(sha256sum "$build_dir/target/release/data_plane" | cut -d' ' -f1)"),
    "plan_sha256": $(json_string "$(sha256sum "$data_dir/plan.json" | cut -d' ' -f1)"),
    "data_plane_arguments": $(json_string "${ASAPBENCH_SERVER_FLAGS:-}")
  },
  "resources": {
    "cores": $(json_string "$cores"),
    "memory_node": $(json_string "$mems"),
    "thread_siblings": $(json_string "$(thread_siblings "$cores")"),
    "cpu_model": $(json_string "$(lscpu | sed -n 's/^Model name: *//p')"),
    "kernel": $(json_string "$(uname -r)")
  },
  "state_directory": $(json_string "$data_dir")
}
EOF
}
