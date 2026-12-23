#!/usr/bin/env bash
# Verbs: install (clones PilotDB at the commit into the install directory and installs it in a
# virtual environment there, venv/bin/python).
#
# Settings, from the system file:
#   ASAPBENCH_VERSION_REPOSITORY   version.repository
#   ASAPBENCH_VERSION_COMMIT       version.commit
#   ASAPBENCH_SETTING_REQUIREMENTS   settings.requirements: the Python packages, each <package>==<version>,
#                                  separated by spaces, installed without their dependencies; default the list
#                                  in install. Another list makes the virtual environment anew
# The virtual environment is made from python3, 3.11 or later.

install() {
  read -r -d '' -a requirements <<<"${ASAPBENCH_SETTING_REQUIREMENTS:-
    blinker==1.9.0 click==8.5.1 duckdb==1.3.1 Flask==3.1.3 itsdangerous==2.2.0 Jinja2==3.1.6
    MarkupSafe==3.0.4 numpy==2.5.5 pandas==3.1.1 psycopg2-binary==2.9.13 pyodbc==5.5.0
    python-dateutil==4.0.0 PyYAML==6.0.4 scipy==1.18.1 sqlglot==26.30.0 tzdata==2026.6 Werkzeug==3.1.9}" || true
  for requirement in "${requirements[@]}"; do
    [[ "$requirement" =~ ^[A-Za-z0-9][A-Za-z0-9._-]*(\[[A-Za-z0-9,._-]+\])?==[A-Za-z0-9.+!_-]+$ ]] \
      || { echo "refused: settings.requirements: $requirement is not <package>==<version>" >&2; exit 1; }
  done
  commit=${ASAPBENCH_VERSION_COMMIT:?version.commit}
  repository=${ASAPBENCH_VERSION_REPOSITORY:?version.repository}
  mkdir -p "$ASAPBENCH_INSTALL_DIRECTORY"
  install_dir=$(CDPATH= cd "$ASAPBENCH_INSTALL_DIRECTORY" && pwd -P)
  source=$install_dir/PilotDB
  environment=$install_dir/venv
  installed="$commit ${requirements[*]}"
  if [ "$(cat "$install_dir/installed.txt" 2>/dev/null)" = "$installed" ] \
    && [ "$(git -C "$source" rev-parse HEAD 2>/dev/null)" = "$commit" ] \
    && [ -z "$(git -C "$source" status --porcelain)" ] \
    && "$environment/bin/python" -I -c "import pilotdb.execute" 2>/dev/null; then
    echo "PILOTDB_PYTHON=$environment/bin/python" >&2
    return 0
  fi
  if [ -f "$install_dir/installed.txt" ] && [ "$(cat "$install_dir/installed.txt")" != "$installed" ]; then
    rm -rf "$environment"
  fi
  rm -f "$install_dir/installed.txt"
  [ -d "$source/.git" ] || git clone --quiet "$repository" "$source"
  git -C "$source" fetch --quiet origin "$commit"
  git -C "$source" checkout --quiet --detach "$commit"
  [ -z "$(git -C "$source" status --porcelain)" ] || { echo "refused: $source has local changes" >&2; exit 1; }
  [ -x "$environment/bin/python" ] || python3 -m venv "$environment"
  "$environment/bin/python" -m pip install --quiet --no-deps "${requirements[@]}"
  "$environment/bin/python" -m pip install --quiet --no-deps --editable "$source"
  "$environment/bin/python" -I -c "import pilotdb.execute" \
    || { echo "PilotDB does not import; its pyodbc needs unixODBC's libodbc.so.2 (Debian and Ubuntu: libodbc2)" >&2; exit 1; }
  echo "$installed" > "$install_dir/installed.txt"
  echo "PILOTDB_PYTHON=$environment/bin/python" >&2
}
