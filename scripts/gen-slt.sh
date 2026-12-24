#!/usr/bin/env bash
# Generate the expected results of a draft SLT script with the reference
# SQLite oracle, so checked-in suites under tests/slt/ are oracle-backed
# rather than hand-typed.
#
# Usage:
#   scripts/gen-slt.sh draft.test > tests/slt/generated.test
#
# The draft is a normal SLT file except that `query` records may omit their
# `----` expected block; whatever follows `----` is discarded and regenerated,
# so re-running is idempotent.  Supported records: comments, blank lines,
# `hash-threshold`, `skipif`/`onlyif`, `statement ok`, `statement error`, and
# `query <types> nosort [label]`.
#
# Queries are emitted value-major (one value per line), which the harness
# accepts for every sort mode; write the SQL with an explicit ORDER BY when
# the row order matters.  `rowsort`/`valuesort` are rejected: the generator
# does not reorder, it records the oracle's own output.
#
# The harness renders values according to the query's type string (`I`, `R`,
# `T`), so the draft's type string must match the query's actual result
# columns.  Format REAL values explicitly (for example with printf('%.3f',
# ...)) and avoid empty-string result rows, which would end the SLT record.
#
# The oracle lives in `no rust/sqlite3` (see scripts/fetch-sqlite.sh).  It is
# kept alive in one process for the whole draft, because connection-scoped
# state (savepoints, transactions, PRAGMAs such as foreign_keys or
# recursive_triggers, TEMP objects) does not survive across connections and
# the harness runs a whole script on one connection too.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
ORACLE="$ROOT/no rust/sqlite3"
DRAFT="${1:?usage: scripts/gen-slt.sh draft.test}"

if [[ ! -x "$ORACLE" ]]; then
    echo "error: oracle not found at '$ORACLE' (run scripts/fetch-sqlite.sh)" >&2
    exit 2
fi

DB="$(mktemp "${TMPDIR:-/tmp}/gen-slt.XXXXXX.db")"
ERRFILE="$(mktemp "${TMPDIR:-/tmp}/gen-slt.XXXXXX.err")"
rm -f "$DB"
cleanup() {
    [[ -n "${DB_FD:-}" ]] && printf '.quit\n' >&"$DB_FD" 2>/dev/null || true
    rm -f "$DB" "$DB-journal" "$DB-wal" "$DB-shm" "$ERRFILE"
}
trap cleanup EXIT

# One long-lived oracle connection.  Values are printed one per line with
# NULL spelled NULL, matching the harness' value rendering for integers and
# text (avoid REAL columns, whose rendering differs by precision).
coproc ORACLE_DB {
    stdbuf -o0 -e0 "$ORACLE" -batch -noheader -separator $'\n' -nullvalue NULL "$DB" 2>>"$ERRFILE"
}
DB_FD="${ORACLE_DB[1]}"
DB_READ="${ORACLE_DB[0]}"
SENTINEL="__GEN_SLT_END__"

# run SQL : feed SQL plus a sentinel to the oracle and print its values.
# Fails if the oracle wrote anything to stderr while running the SQL.
run() {
    local sql="$1" before after output="" line send
    # The CLI only executes a statement once it sees a semicolon, while SLT
    # records usually omit it; trim trailing space and add one if needed.
    send="${sql%"${sql##*[![:space:]]}"}"
    [[ "$send" == *';' ]] || send+=';'
    before=$(stat -c %s "$ERRFILE")
    printf '%s\n' "$send" >&"$DB_FD"
    printf "SELECT '%s';\n" "$SENTINEL" >&"$DB_FD"
    while IFS= read -t 60 -r line <&"$DB_READ"; do
        [[ "$line" == "$SENTINEL" ]] && break
        output+="$line"$'\n'
    done
    if [[ "${line:-}" != "$SENTINEL" ]]; then
        echo "error: oracle stopped responding to: ${sql%%$'\n'*}" >&2
        return 1
    fi
    after=$(stat -c %s "$ERRFILE")
    if ((after > before)); then
        tail -c +$((before + 1)) "$ERRFILE" | head -1 >&2
        return 1
    fi
    printf '%s' "${output%$'\n'}"
}

mapfile -t LINES <"$DRAFT"
count=${#LINES[@]}
index=0

while ((index < count)); do
    line="${LINES[index]}"
    case "$line" in
    statement*)
        printf '%s\n' "$line"
        ((index++)) || true
        sql=""
        while ((index < count)) && [[ -n "${LINES[index]}" ]]; do
            sql+="${LINES[index]}"$'\n'
            ((index++)) || true
        done
        if [[ -z "$sql" ]]; then
            echo "error: statement at line $index has no SQL" >&2
            exit 1
        fi
        printf '%s\n' "${sql%$'\n'}"
        if run "$sql" >/dev/null; then
            if [[ "$line" == statement\ error* ]]; then
                echo "warning: oracle accepted a 'statement error' record: ${sql%%$'\n'*}" >&2
            fi
        else
            if [[ "$line" != statement\ error* ]]; then
                echo "error: oracle rejected a 'statement ok' record: ${sql%%$'\n'*}" >&2
                exit 1
            fi
        fi
        echo
        ;;
    query*)
        read -r _ types mode label _ <<<"$line"
        if [[ "${mode:-}" == rowsort || "${mode:-}" == valuesort ]]; then
            echo "error: $line: the generator does not reorder; use nosort with ORDER BY" >&2
            exit 1
        fi
        printf '%s\n' "$line"
        ((index++)) || true
        sql=""
        seen_marker=0
        while ((index < count)) && [[ -n "${LINES[index]}" ]]; do
            if [[ "${LINES[index]}" == "----" ]]; then
                seen_marker=1
            elif ((seen_marker)); then
                : # discard the old expected block
            else
                sql+="${LINES[index]}"$'\n'
            fi
            ((index++)) || true
        done
        printf '%s\n' "${sql%$'\n'}"
        if ! output="$(run "$sql")"; then
            echo "error: oracle rejected query: ${sql%%$'\n'*}" >&2
            exit 1
        fi
        echo "----"
        if [[ -n "$output" ]]; then
            printf '%s\n' "$output"
        fi
        echo
        ;;
    '')
        echo
        ;;
    *)
        # Comments, hash-threshold, skipif/onlyif and anything else verbatim.
        printf '%s\n' "$line"
        ;;
    esac
    ((index++)) || true
done
