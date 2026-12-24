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
#
# Reproducibility: the mirror commit below is pinned, so the same script always
# downloads the same tree.  The commit that produced tests/slt/corpus/ is
# recorded in tests/slt/corpus/.commit and a re-run is a no-op unless
# SLT_FORCE=1 is set.  Override the pin with SLT_COMMIT=... if you need another.
set -euo pipefail

COMMIT="${SLT_COMMIT:-c93ac416f05635ff5cc490009add936d9753d01d}"
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
DEST="$ROOT/tests/slt/corpus"
STAMP="$DEST/.commit"

notes() {
    cat <<'EOF'
Corpus location: tests/slt/corpus/ (gitignored; see tests/slt/corpus/.gitignore).

Run the self-contained subset with:
  SLT_CORPUS=1 cargo test --test sqllogictest
Run it strictly (failures fail the test) with:
  SLT_CORPUS=1 SLT_CORPUS_STRICT=1 cargo test --test sqllogictest

The corpus is 1+ GB and many scripts need a database built by the mirror's
own tooling, so the corpus run is a lenient report by default unless
SLT_CORPUS_STRICT=1 is set.  Use SLT_CORPUS_FILTER=<substring> to run only
matching files and SLT_CORPUS_DONE=<file> to resume a long run.  Some scripts
can be very slow on unsupported queries, so consider wrapping the run in
timeout.
EOF
}

if [ -f "$STAMP" ] && [ "$(cat "$STAMP")" = "$COMMIT" ] && [ "${SLT_FORCE:-0}" != "1" ]; then
    echo "tests/slt/corpus/ is already at commit $COMMIT (set SLT_FORCE=1 to refetch)."
    notes
    exit 0
fi

for tool in curl tar; do
    command -v "$tool" >/dev/null 2>&1 || {
        echo "error: $tool is required to fetch the corpus" >&2
        exit 1
    }
done

mkdir -p "$DEST"
ARCHIVE="$(mktemp "${TMPDIR:-/tmp}/sqllogictest.XXXXXX.tar.gz")"
trap 'rm -f "$ARCHIVE"' EXIT

URL="https://codeload.github.com/gregrahn/sqllogictest/tar.gz/$COMMIT"
echo "downloading $URL"
curl -fsSL --retry 3 --retry-delay 2 "$URL" -o "$ARCHIVE"
tar -xzf "$ARCHIVE" --strip-components=1 -C "$DEST"

if [ -z "$(find "$DEST" -name '*.test' -print -quit)" ]; then
    echo "error: the downloaded archive contained no .test files" >&2
    exit 1
fi

# Keep the downloaded tree out of git but keep this ignore file itself.
printf '# Downloaded corpus; see scripts/fetch-slt.sh.\n*\n!.gitignore\n' >"$DEST/.gitignore"
# Remember the pinned commit so re-running is idempotent.
printf '%s\n' "$COMMIT" >"$STAMP"

notes
