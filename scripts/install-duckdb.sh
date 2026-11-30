#!/usr/bin/env bash
#   scripts/install-duckdb.sh <install-dir>
set -euo pipefail

version=v1.3.1
case "$(uname -s) $(uname -m)" in
  "Linux x86_64")
    asset=duckdb_cli-linux-amd64.gz
    sha256=aa61ab7e300759d7af30e19b9367d7df6297fbdb2f674c140ee80dcad08a3123 ;;
  "Linux aarch64" | "Linux arm64")
    asset=duckdb_cli-linux-arm64.gz
    sha256=b454f1561389adf302af2f5ddea9bc4917ca540d2c356b17061f8c987320999d ;;
  "Darwin x86_64" | "Darwin arm64")
    asset=duckdb_cli-osx-universal.gz
    sha256=3bab425d30f1b704a8f637eeee968405ecfeae56f7fc2e3a3bd46b6cd3f29ae1 ;;
  *) echo "no DuckDB $version command line for $(uname -s) $(uname -m)" >&2; exit 1 ;;
esac

install_dir=${1:?install dir}
target=$install_dir/duckdb
if [ -e "$target" ]; then
  installed=$("$target" --version 2>/dev/null | cut -d' ' -f1 || true)
  [ "$installed" = "$version" ] || { echo "refused: $target exists and is not DuckDB $version" >&2; exit 1; }
  echo "$target is DuckDB $version"
  exit 0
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
echo "$target is DuckDB $("$target" --version)"
