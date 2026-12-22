#!/usr/bin/env bash
# Download the official SQLLogicTest corpus from the gregrahn/sqllogictest
# GitHub mirror into tests/slt/corpus/.
#
# The corpus is NOT needed to run `cargo test`: the harness only discovers
# tests/slt/*.test by default.  To try the corpus afterwards:
#
#   SLT_CORPUS=1 cargo test --test sqllogictest
#
# Honest warning: most corpus scripts are not self-contained.  They assume a
# database that the mirror's own tooling created and populated (see the
# mirror's README / test generation scripts), so only scripts that CREATE and
# INSERT their own schema can pass against a fresh database.  The corpus run is
# therefore lenient by default; set SLT_CORPUS_STRICT=1 to make failures fatal.
set -euo pipefail

# Pinned mirror commit.  Override with SLT_COMMIT=... if you need another one.
COMMIT="${SLT_COMMIT:-c93ac416f05635ff5cc490009add936d9753d01d}"
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
DEST="$ROOT/tests/slt/corpus"
ARCHIVE="$(mktemp "${TMPDIR:-/tmp}/sqllogictest.XXXXXX.tar.gz")"
trap 'rm -f "$ARCHIVE"' EXIT

mkdir -p "$DEST"
URL="https://codeload.github.com/gregrahn/sqllogictest/tar.gz/$COMMIT"
echo "downloading $URL"
curl -fsSL "$URL" -o "$ARCHIVE"
tar -xzf "$ARCHIVE" --strip-components=1 -C "$DEST"

# Keep the downloaded tree out of git but keep this ignore file itself.
printf '# Downloaded corpus; see scripts/fetch-slt.sh.\n*\n!.gitignore\n' >"$DEST/.gitignore"

cat <<'EOF'
Corpus downloaded to tests/slt/corpus/.

Run the self-contained subset with:
  SLT_CORPUS=1 cargo test --test sqllogictest

The corpus is 1+ GB and many scripts need a database built by the mirror's
own tooling, so the corpus run is a lenient report by default.  Set
SLT_CORPUS_STRICT=1 if you want failures to fail the test, and
SLT_CORPUS_FILTER=<substring> to run only matching files.  Some scripts can
be very slow on unsupported queries, so consider wrapping the run in timeout.
EOF
