#!/usr/bin/env bash
# Runs the full check suite inside the compose container:
#   cargo fmt --check
#   cargo clippy --all-targets -- -D warnings
#   cargo test
#
# Extra arguments are forwarded to `cargo test`, e.g.
#   scripts/compose-test.sh --test joins
#   scripts/compose-test.sh -- --nocapture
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
  cargo fmt --check
  cargo clippy --all-targets -- -D warnings
  cargo test "$@"
' bash "$@"
