#!/usr/bin/env bash
# One-command local quality gate for rusty-sqlite: fmt, clippy, tests and the
# optional SLT corpus.
#
# This is a build-quality and regression gate, NOT a 100% name-surface parity
# check. `scripts/parity.sh` reports name-surface coverage (98.7% currently);
# six SQLite compile options are intentionally absent because their underlying
# subsystems do not exist (see README.md). Do not require 100% name parity here.
#
# Usage:
#   scripts/gate.sh [options] [-- <cargo test args>]
#
# Options:
#   --full         run every test target (default: lib tests + bundled SLT)
#   --slt          run the official SLT corpus (it also runs by default when
#                  tests/slt/corpus is already downloaded)
#   --slt-strict   make official SLT corpus failures fatal
#   --no-slt       skip the official SLT corpus even if it is downloaded
#   --no-fmt       skip cargo fmt --check
#   --no-clippy    skip cargo clippy
#   --no-test      skip cargo test
#   -h, --help     show this help
#
# Anything unrecognised (or everything after `--`) is forwarded to cargo test,
# e.g. `scripts/gate.sh --test joins` or `scripts/gate.sh -- --nocapture`.
#
# Environment:
#   CARGO_BUILD_JOBS   defaults to 2 (this checkout is often built beside
#                      other agents' work)
#   SLT_CORPUS_FILTER  forwarded to the SLT harness when set
#
# Works from WSL and, through it, from PowerShell:
#   wsl -d Ubuntu -- bash -lc 'cd /path/to/rusty-sqllite && scripts/gate.sh'
set -euo pipefail
cd "$(dirname "$0")/.."

export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-2}"
CARGO="${CARGO:-cargo}"

FULL=0
RUN_SLT=auto   # auto | yes | no
SLT_STRICT=0
DO_FMT=1
DO_CLIPPY=1
DO_TEST=1
TEST_ARGS=()

usage() {
  sed -n '2,/^set -euo/{/^#/s/^# \{0,1\}//p}' "$0"
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --full) FULL=1; shift ;;
    --slt) RUN_SLT=yes; shift ;;
    --slt-strict) RUN_SLT=yes; SLT_STRICT=1; shift ;;
    --no-slt) RUN_SLT=no; shift ;;
    --no-fmt) DO_FMT=0; shift ;;
    --no-clippy) DO_CLIPPY=0; shift ;;
    --no-test) DO_TEST=0; shift ;;
    -h | --help) usage; exit 0 ;;
    --) shift; TEST_ARGS+=("$@"); break ;;
    *) TEST_ARGS+=("$1"); shift ;;
  esac
done

step() { printf '\n== %s ==\n' "$*"; }

if ((DO_FMT)); then
  step "fmt: $CARGO fmt --all -- --check"
  "$CARGO" fmt --all -- --check
fi

if ((DO_CLIPPY)); then
  step "clippy: $CARGO clippy --all-targets -- -D warnings"
  "$CARGO" clippy --all-targets -- -D warnings
fi

if ((DO_TEST)); then
  TARGETS=(--lib --test sqllogictest)
  ((FULL)) && TARGETS=(--all-targets)

  CORPUS_DIR="tests/slt/corpus"
  if [[ "$RUN_SLT" != no && -d "$CORPUS_DIR" ]]; then
    export SLT_CORPUS=1
    ((SLT_STRICT)) && export SLT_CORPUS_STRICT=1
  elif [[ "$RUN_SLT" == yes ]]; then
    echo "note: $CORPUS_DIR is missing; run scripts/fetch-slt.sh first" >&2
  fi

  step "test: $CARGO test ${TARGETS[*]} ${TEST_ARGS[*]:-}"
  "$CARGO" test "${TARGETS[@]}" ${TEST_ARGS[@]+"${TEST_ARGS[@]}"}
fi

step "gate passed"
