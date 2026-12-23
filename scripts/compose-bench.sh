#!/usr/bin/env bash
# Runs scripts/bench.sh (rusty-sqlite vs. the reference sqlite3 CLI) inside the
# compose container. Extra arguments are forwarded to scripts/bench.sh.
set -euo pipefail
cd "$(dirname "$0")/.."

# The target/ named volume inherits ownership from this directory the first
# time it is created, so make sure it exists (and is host-owned) beforehand.
mkdir -p target

# Match the container user to the host user so bind-mounted files stay writable.
HOST_UID="${HOST_UID:-$(id -u)}"
HOST_GID="${HOST_GID:-$(id -g)}"
export HOST_UID HOST_GID

exec docker compose run --rm rusty bash -lc '
  set -euo pipefail
  if [ ! -x "no rust/sqlite3" ]; then
    echo "no rust/sqlite3 is missing; fetching the reference SQLite first..." >&2
    scripts/fetch-sqlite.sh
  fi
  scripts/bench.sh "$@"
' bash "$@"
