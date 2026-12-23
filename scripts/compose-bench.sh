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

# Reuse the existing image; only build when it is missing.
if ! docker image inspect rusty-sqlite:dev >/dev/null 2>&1; then
  docker compose build
fi

exec docker compose run --rm rusty bash -c '
  set -euo pipefail
  export PATH=/usr/local/cargo/bin:$PATH
  if [ ! -x "no rust/sqlite3" ]; then
    echo "no rust/sqlite3 is missing; fetching the reference SQLite first..." >&2
    scripts/fetch-sqlite.sh
  fi
  scripts/bench.sh "$@"
' bash "$@"
