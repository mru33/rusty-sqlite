#!/usr/bin/env bash
# Fails if any third-party crate is declared as a dependency.
# The engine is standard-library only, on purpose.
set -euo pipefail
cd "$(dirname "$0")/.."

if awk '
  /^\[(dev-|build-)?dependencies\]/ { in_deps = 1; next }
  /^\[/ { in_deps = 0 }
  in_deps && NF && $0 !~ /^#/ { print; found = 1 }
  END { exit found ? 1 : 0 }
' Cargo.toml; then
  echo "ok: no dependencies"
else
  echo "error: third-party dependencies are not allowed" >&2
  exit 1
fi
