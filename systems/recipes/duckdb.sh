#!/usr/bin/env bash
# Verbs: install (puts the DuckDB command line in the install directory, as duckdb).
#
# Settings, from the system file:
#   ASAPBENCH_VERSION_RELEASE                 version.release, such as v1.3.1
#   ASAPBENCH_VERSION_LINUX_AMD64_SHA256      version.linux_amd64_sha256, of duckdb_cli-linux-amd64.gz
#   ASAPBENCH_VERSION_LINUX_ARM64_SHA256      version.linux_arm64_sha256, of duckdb_cli-linux-arm64.gz
#   ASAPBENCH_VERSION_OSX_UNIVERSAL_SHA256    version.osx_universal_sha256, of duckdb_cli-osx-universal.gz

install() {
  version=${ASAPBENCH_VERSION_RELEASE:?version.release}
  case "$(uname -s) $(uname -m)" in
    "Linux x86_64")
      asset=duckdb_cli-linux-amd64.gz
      sha256=${ASAPBENCH_VERSION_LINUX_AMD64_SHA256:?version.linux_amd64_sha256} ;;
    "Linux aarch64" | "Linux arm64")
      asset=duckdb_cli-linux-arm64.gz
      sha256=${ASAPBENCH_VERSION_LINUX_ARM64_SHA256:?version.linux_arm64_sha256} ;;
    "Darwin x86_64" | "Darwin arm64")
      asset=duckdb_cli-osx-universal.gz
      sha256=${ASAPBENCH_VERSION_OSX_UNIVERSAL_SHA256:?version.osx_universal_sha256} ;;
    *) echo "no DuckDB $version command line for $(uname -s) $(uname -m)" >&2; exit 1 ;;
  esac

  install_dir=$ASAPBENCH_INSTALL_DIRECTORY
  target=$install_dir/duckdb
  if [ -e "$target" ]; then
    installed=$("$target" --version 2>/dev/null | cut -d' ' -f1 || true)
    [ "$installed" = "$version" ] || { echo "refused: $target exists and is not DuckDB $version" >&2; exit 1; }
    echo "$target is DuckDB $version" >&2
    return 0
  fi
  mkdir -p "$install_dir"
  download=$(mktemp "$install_dir/.duckdb-download.XXXXXX")
  trap 'rm -f "$download" "$download.binary"' EXIT
  curl -fsSL --retry 3 -o "$download" "https://github.com/duckdb/duckdb/releases/download/$version/$asset"
  if command -v sha256sum >/dev/null; then
    actual=$(sha256sum "$download" | cut -d' ' -f1)
  else
    actual=$(shasum -a 256 "$download" | cut -d' ' -f1)
  fi
  [ "$actual" = "$sha256" ] || { echo "$asset sha256 $actual != $sha256" >&2; exit 1; }
  gzip -dc "$download" > "$download.binary"
  chmod +x "$download.binary"
  mv "$download.binary" "$target"
  echo "$target is DuckDB $("$target" --version)" >&2
}
