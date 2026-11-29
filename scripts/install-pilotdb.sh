#!/usr/bin/env bash
#   scripts/install-pilotdb.sh <install-dir>
#
# Environment:
#   PYTHON  the Python the virtual environment is made from, 3.11 or later (default: python3)
set -euo pipefail

commit=d1210ce13bbacba7ee77faae4a9be07371ed208a
repository=https://github.com/uiuc-kang-lab/PilotDB
requirements=(
  blinker==1.9.0 click==8.5.1 duckdb==1.3.1 Flask==3.1.3 itsdangerous==2.2.0 Jinja2==3.1.6
  MarkupSafe==3.0.4 numpy==2.5.5 pandas==3.1.1 psycopg2-binary==2.9.13 pyodbc==5.5.0
  python-dateutil==4.0.0 PyYAML==6.0.4 scipy==1.18.1 sqlglot==26.30.0 tzdata==2026.6 Werkzeug==3.1.9
)

install_dir=$(realpath -m "${1:?install dir}")
source=$install_dir/PilotDB
environment=$install_dir/venv
mkdir -p "$install_dir"
[ -d "$source/.git" ] || git clone --quiet "$repository" "$source"
git -C "$source" fetch --quiet origin "$commit"
git -C "$source" checkout --quiet --detach "$commit"
[ -z "$(git -C "$source" status --porcelain)" ] || { echo "refused: $source has local changes" >&2; exit 1; }
[ -x "$environment/bin/python" ] || "${PYTHON:-python3}" -m venv "$environment"
"$environment/bin/python" -m pip install --quiet --no-deps "${requirements[@]}"
"$environment/bin/python" -m pip install --quiet --no-deps --editable "$source"
"$environment/bin/python" -I -c "import pilotdb.execute" \
  || { echo "PilotDB does not import; its pyodbc needs unixODBC's libodbc.so.2 (Debian and Ubuntu: libodbc2)" >&2; exit 1; }
echo "PILOTDB_PYTHON=$environment/bin/python"
