#!/usr/bin/env bash
#   scripts/extbench-up-asapquery-backend.sh build <build-dir>
#   scripts/extbench-up-asapquery-backend.sh plan  <build-dir> <planner-workload> <plan-file>
#   scripts/extbench-up-asapquery-backend.sh up    <build-dir> <data-dir> <cores> <numa-node> <http-port> <plan-file> [<name>]
#   scripts/extbench-up-asapquery-backend.sh restart <data-dir> [<name>]
#   scripts/extbench-up-asapquery-backend.sh down  <data-dir> [<name>]
#
# Environment:
#   LISTEN_HOST           address the server listens on (required for up): a private
#                         (10/8, 172.16/12, 192.168/16) or loopback address
#   BASE_IMAGE            the image the data plane runs in, pinned by digest (default:
#                         Ubuntu 26.04 below); its glibc must be at least the build host's
#   DATA_PLANE_ARGUMENTS  more data_plane arguments, space-separated
#   CARGO                 the cargo that builds (default: cargo)
set -euo pipefail

marker=.extbench-data-dir
commit=8263b22b6880f03f7c14fc08a182c27b7f617f34
repository=https://github.com/ProjectASAP/ASAPQuery-backend
default_image=ubuntu@sha256:d66b366dac61b575bee2aef07e9c26e8070096fbe84a3d4d3eb0da069b5d76db

private_address() {
  local a b c d
  IFS=. read -r a b c d <<<"$1" || return 1
  for octet in "$a" "$b" "$c" "$d"; do
    [[ "$octet" =~ ^[0-9]+$ ]] && [ "$octet" -le 255 ] || return 1
  done
  [ "$a" = 10 ] && return 0
  [ "$a" = 127 ] && return 0
  [ "$a" = 172 ] && [ "$b" -ge 16 ] && [ "$b" -le 31 ] && return 0
  [ "$a" = 192 ] && [ "$b" = 168 ] && return 0
  return 1
}

built() {
  local source=$1/source
  [ -d "$source/.git" ] || { echo "no build in $1; run: $0 build $1" >&2; exit 1; }
  [ "$(git -C "$source" rev-parse HEAD)" = "$commit" ] \
    || { echo "$source is not at $commit; run: $0 build $1" >&2; exit 1; }
  [ -f "$1/build.txt" ] && [ "$(sed -n 's/^commit //p' "$1/build.txt")" = "$commit" ] \
    || { echo "$1 has no finished build of $commit; run: $0 build $1" >&2; exit 1; }
  for binary in control_plane data_plane; do
    [ -x "$1/target/release/$binary" ] || { echo "no $binary in $1; run: $0 build $1" >&2; exit 1; }
    [ "$(sha256sum "$1/target/release/$binary" | cut -d' ' -f1)" = "$(sed -n "s/^${binary}_sha256 //p" "$1/build.txt")" ] \
      || { echo "$1/target/release/$binary is not the $binary $1/build.txt records; run: $0 build $1" >&2; exit 1; }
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

action=${1:?build|plan|up|restart|down}

case "$action" in
  build)
    build_dir=$(realpath -m "${2:?build dir}")
    source=$build_dir/source
    mkdir -p "$build_dir"
    [ -d "$source/.git" ] || git clone --quiet "$repository" "$source"
    git -C "$source" fetch --quiet origin "$commit"
    git -C "$source" checkout --quiet --detach "$commit"
    [ -z "$(git -C "$source" status --porcelain)" ] || { echo "refused: $source has local changes" >&2; exit 1; }
    rm -f "$build_dir/build.txt"
    (cd "$source" && "${CARGO:-cargo}" build --release --locked --target-dir "$build_dir/target" \
      -p control_plane -p data_plane)
    { echo "commit $commit"
      echo "rustc $(cd "$source" && rustc --version)"
      for binary in control_plane data_plane; do
        echo "${binary}_sha256 $(sha256sum "$build_dir/target/release/$binary" | cut -d' ' -f1)"
      done; } > "$build_dir/build.txt"
    cat "$build_dir/build.txt"
    exit 0
    ;;
  plan)
    build_dir=$(realpath -m "${2:?build dir}"); workload=${3:?planner workload}; plan=${4:?plan file}
    built "$build_dir"
    "$build_dir/target/release/control_plane" --workload "$workload" --out "$plan"
    exit 0
    ;;
  restart)
    data_dir=$(realpath -m "${2:?data dir}")
    name=${3:-extbench-asapquery-backend}
    [ -f "$data_dir/$marker" ] || { echo "refused: $data_dir was not made by this script" >&2; exit 1; }
    views=$(docker inspect -f '{{range .Mounts}}{{if eq .Destination "/views"}}{{.Source}}{{end}}{{end}}' "$name") \
      || { echo "no container $name; start it with: $0 up" >&2; exit 1; }
    [ "$views" = "$data_dir/views" ] \
      || { echo "refused: container $name keeps its views in ${views:-no directory}, not $data_dir/views" >&2; exit 1; }
    docker stop "$name" >/dev/null
    find "$data_dir/views" -mindepth 1 -delete
    docker start "$name" >/dev/null
    wait_ready "$(docker inspect -f '{{range .Args}}{{println .}}{{end}}' "$name" | sed -n '/^--listen$/{n;p;}')" "$name"
    group=$(cgroup_of "$name")
    [ "$group" = "$(sed -n 's/^cgroup //p' "$data_dir/versions.txt")" ] && [ -d "$group" ] \
      || { echo "the server's cgroup is now $group, not the one in $data_dir/versions.txt" >&2; exit 1; }
    echo "cgroup $group"
    exit 0
    ;;
  down)
    data_dir=${2:?data dir}
    name=${3:-extbench-asapquery-backend}
    docker rm -f "$name" >/dev/null 2>&1 || true
    exit 0
    ;;
  up) ;;
  *) echo "unknown action $action" >&2; exit 2 ;;
esac

build_dir=$(realpath -m "${2:?build dir}"); data_dir=$(realpath -m "${3:?data dir}")
cores=${4:?cores}; numa=${5:?numa node}; http_port=${6:?http port}; plan=$(realpath "${7:?plan file}")
name=${8:-extbench-asapquery-backend}
image=${BASE_IMAGE:-$default_image}
: "${LISTEN_HOST:?set LISTEN_HOST to a private address}"
private_address "$LISTEN_HOST" || { echo "refused: LISTEN_HOST $LISTEN_HOST is not a private address" >&2; exit 1; }
[[ "$image" == *@sha256:* ]] || { echo "refused: BASE_IMAGE must be pinned by digest" >&2; exit 1; }
built "$build_dir"
binary=$build_dir/target/release/data_plane
read -r -a extra <<<"${DATA_PLANE_ARGUMENTS:-}"

if [ -e "$data_dir" ]; then
  [ -f "$data_dir/$marker" ] || { echo "refused: $data_dir exists and was not made by this script" >&2; exit 1; }
  docker rm -f "$name" >/dev/null 2>&1 || true
  rm -rf "$data_dir"
fi
mkdir -p "$data_dir/views"; touch "$data_dir/$marker"
cp "$plan" "$data_dir/plan.json"

docker rm -f "$name" >/dev/null 2>&1 || true
docker run -d --name "$name" --network host \
  --cpuset-cpus "$cores" --cpuset-mems "$numa" --user "$(id -u):$(id -g)" \
  -v "$binary:/usr/local/bin/data_plane:ro" -v "$data_dir/plan.json:/plan.json:ro" \
  -v "$data_dir/views:/views" \
  "$image" /usr/local/bin/data_plane --plan /plan.json --no-forward \
  --listen "$LISTEN_HOST:$http_port" --view-dir /views ${extra[@]+"${extra[@]}"} >/dev/null
wait_ready "$LISTEN_HOST:$http_port" "$name"

group=$(cgroup_of "$name")
[ -d "$group" ] || { echo "no cgroup at $group (is docker on the systemd cgroup driver?)" >&2; exit 1; }

siblings() {
  for core in ${cores//,/ }; do
    printf '%s:%s ' "$core" "$(cat "/sys/devices/system/cpu/cpu$core/topology/thread_siblings_list")"
  done
}
{ echo "commit $commit"
  echo "data_plane_sha256 $(sha256sum "$binary" | cut -d' ' -f1)"
  echo "plan_sha256 $(sha256sum "$data_dir/plan.json" | cut -d' ' -f1)"
  echo "base_image $image"
  echo "data_plane_arguments ${DATA_PLANE_ARGUMENTS:-}"
  echo "cpuset $cores mems $numa"
  echo "thread_siblings $(siblings)"
  echo "cpu_model $(lscpu | sed -n 's/^Model name: *//p')"
  echo "cgroup $group"
  echo "kernel $(uname -r)"; } > "$data_dir/versions.txt"
cat "$data_dir/versions.txt"
