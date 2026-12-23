#!/usr/bin/env bash
# Regenerate the oracle-backed fixtures under fixtures/ with the pinned SQLite.
#
# Usage: scripts/make-fixture.sh
#        ORACLE=/path/to/sqlite3 scripts/make-fixture.sh
#
# The oracle is the CLI in `no rust/` (see scripts/fetch-sqlite.sh). All SQL is
# fixed and the WAL fixture pins SQLite's PRNG seed, so regenerating produces
# byte-identical files. See fixtures/README.md for what each file is for.
set -euo pipefail
cd "$(dirname "$0")/.."

ORACLE="${ORACLE:-no rust/sqlite3}"
if [[ ! -x "$ORACLE" ]]; then
  echo "error: oracle not found or not executable at '$ORACLE'" >&2
  echo "hint: run scripts/fetch-sqlite.sh, or set ORACLE=/path/to/sqlite3" >&2
  exit 1
fi
mkdir -p fixtures

# Runs PRAGMA integrity_check and fails unless the oracle answers "ok".
verify_ok() {
  local db="$1" out
  out=$("$ORACLE" "$db" "PRAGMA integrity_check;")
  if [[ "$out" != "ok" ]]; then
    echo "error: integrity_check failed for $db:" >&2
    printf '%s\n' "$out" >&2
    exit 1
  fi
  printf '  ok       %-32s %6s bytes\n' "$db" "$(stat -c %s "$db")"
}

# Runs integrity_check on a deliberately broken file and requires `want`.
verify_corrupt() {
  local db="$1" want="$2" out
  out=$("$ORACLE" "$db" "PRAGMA integrity_check;" 2>&1 || true)
  if [[ "$out" != *"$want"* ]]; then
    echo "error: expected '$want' from $db, got:" >&2
    printf '%s\n' "$out" >&2
    exit 1
  fi
  printf '  corrupt  %-32s %6s bytes (as expected)\n' "$db" "$(stat -c %s "$db")"
}

echo "oracle: $("$ORACLE" :memory: 'SELECT sqlite_version();')"

# --- sample.db: the hand-written demo database -------------------------------
rm -f fixtures/sample.db
"$ORACLE" fixtures/sample.db <<'SQL'
CREATE TABLE apples(id INTEGER PRIMARY KEY, name TEXT, color TEXT);
INSERT INTO apples VALUES (1, 'Granny Smith', 'green'), (2, 'Fuji', 'red');
SQL

# --- UTF-16 databases --------------------------------------------------------
# PRAGMA encoding must run before any schema object exists. Text and blobs are
# both stored so tests can check transcoding and the text/blob distinction.
for enc in UTF-16le UTF-16be; do
  case "$enc" in
    UTF-16le) db=fixtures/utf16le.db ;;
    UTF-16be) db=fixtures/utf16be.db ;;
  esac
  rm -f "$db"
  "$ORACLE" "$db" <<SQL
PRAGMA encoding='$enc';
CREATE TABLE t(id INTEGER PRIMARY KEY, txt TEXT, bin BLOB);
INSERT INTO t VALUES
  (1, 'héllo 😀', x'000102ff'),
  (2, '漢字', zeroblob(5)),
  (3, '', x'');
SQL
done

# --- auto-vacuum databases ---------------------------------------------------
# Both modes share one body: page size 1024, a table plus an index, then half
# the rows deleted so the freelist is non-empty. Deliberately tiny (a handful
# of pages) so the fixture stays cheap to store.
make_auto_vacuum_body() {
  local db="$1"
  rm -f "$db"
  "$ORACLE" "$db" <<'SQL'
PRAGMA page_size=1024;
PRAGMA auto_vacuum=2;
CREATE TABLE t(a INTEGER PRIMARY KEY, b TEXT);
CREATE INDEX t_b ON t(b);
WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<20)
  INSERT INTO t SELECT i, printf('row-%04d-', i) || hex(zeroblob(60)) FROM n;
DELETE FROM t WHERE a % 2 = 0;
SQL
}

make_auto_vacuum_body fixtures/auto-vacuum-incremental.db

# auto_vacuum=FULL reclaims every free page at commit, so a committed FULL
# database cannot retain a freelist. The body above is built in incremental
# mode (which keeps it) and the 4-byte incremental-vacuum flag at header offset
# 64 is cleared: both modes use the same pointer-map layout, so the result is a
# valid auto_vacuum=1 database with a freelist. A later write under FULL mode
# truncates it again, exactly like SQLite.
make_auto_vacuum_body fixtures/auto-vacuum-full.db
printf '\x00\x00\x00\x00' | dd of=fixtures/auto-vacuum-full.db bs=1 seek=64 conv=notrunc status=none

# --- WAL database with a committed WAL --------------------------------------
# The snapshot must be taken while the connection is still open: on clean exit
# SQLite checkpoints and removes the WAL. Copying db + wal (and not -shm) gives
# a committed WAL fixture that a reader has to recover. The PRNG seed pins the
# WAL salts, otherwise the WAL bytes differ on every run.
db=fixtures/wal.db
rm -f "$db" "$db-wal" "$db-shm" "$db.tmp" "$db.tmp-wal"
"$ORACLE" "$db" >/dev/null <<SQL
.testctrl prng_seed 1
PRAGMA page_size=1024;
CREATE TABLE t(a INTEGER PRIMARY KEY, b TEXT);
INSERT INTO t VALUES (1,'one'),(2,'two'),(3,'three');
PRAGMA journal_mode=WAL;
PRAGMA wal_autocheckpoint=0;
UPDATE t SET b = b || '-wal' WHERE a >= 2;
INSERT INTO t VALUES (4, 'four');
.shell cp "$db" "$db.tmp"
.shell cp "$db-wal" "$db.tmp-wal"
SQL
mv "$db.tmp" "$db"
mv "$db.tmp-wal" "$db-wal"
rm -f "$db-shm"

# --- ATTACH pair ------------------------------------------------------------
rm -f fixtures/attach-main.db fixtures/attach-aux.db
"$ORACLE" fixtures/attach-main.db \
  "CREATE TABLE m(id INTEGER PRIMARY KEY, v TEXT); INSERT INTO m VALUES (1,'main'),(2,'main2');"
"$ORACLE" fixtures/attach-aux.db \
  "CREATE TABLE a(id INTEGER PRIMARY KEY, v TEXT); INSERT INTO a VALUES (1,'aux'),(2,'aux2');"

# --- schema features --------------------------------------------------------
rm -f fixtures/without-rowid.db
"$ORACLE" fixtures/without-rowid.db <<'SQL'
CREATE TABLE wr(k TEXT PRIMARY KEY, n INTEGER, payload BLOB) WITHOUT ROWID;
CREATE INDEX wr_n ON wr(n);
INSERT INTO wr VALUES ('b', 2, x'beef'), ('a', 1, x'0102'), ('c', 3, NULL);
SQL

rm -f fixtures/index-desc-nocase.db
"$ORACLE" fixtures/index-desc-nocase.db <<'SQL'
CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT, note TEXT);
CREATE INDEX t_name ON t(name COLLATE NOCASE DESC, id DESC);
INSERT INTO t VALUES (1,'Beta','b'),(2,'alpha','a'),(3,'ALPHA','A'),(4,'beta','B');
SQL

rm -f fixtures/generated-strict.db
"$ORACLE" fixtures/generated-strict.db <<'SQL'
CREATE TABLE g(
  id INTEGER PRIMARY KEY,
  a INTEGER,
  b INTEGER GENERATED ALWAYS AS (a * 2) VIRTUAL,
  c TEXT GENERATED ALWAYS AS (a || '-x') STORED
) STRICT;
INSERT INTO g(id, a) VALUES (1, 10), (2, 21);
SQL

# --- intentionally corrupt files -------------------------------------------
# Built from one small valid database, then damaged in a fixed way. The base is
# removed afterwards so only the two corrupt fixtures remain.
corrupt_base=fixtures/.corrupt-base.db
rm -f "$corrupt_base" fixtures/corrupt-header.db fixtures/corrupt-truncated.db
"$ORACLE" "$corrupt_base" <<'SQL'
PRAGMA page_size=512;
CREATE TABLE t(a INTEGER PRIMARY KEY, b TEXT);
CREATE INDEX t_b ON t(b);
INSERT INTO t VALUES (1,'one'),(2,'two'),(3,'three'),(4,'four'),(5,'five');
SQL

cp "$corrupt_base" fixtures/corrupt-header.db
# Header offset 28 is "database size in pages" (big-endian): claim 255 pages.
printf '\x00\x00\x00\xff' | dd of=fixtures/corrupt-header.db bs=1 seek=28 conv=notrunc status=none

cp "$corrupt_base" fixtures/corrupt-truncated.db
truncate -s $(( $(stat -c %s "$corrupt_base") - 100 )) fixtures/corrupt-truncated.db
rm -f "$corrupt_base"

# --- verification -----------------------------------------------------------
echo
for db in \
  fixtures/sample.db \
  fixtures/utf16le.db \
  fixtures/utf16be.db \
  fixtures/auto-vacuum-incremental.db \
  fixtures/auto-vacuum-full.db \
  fixtures/attach-main.db \
  fixtures/attach-aux.db \
  fixtures/without-rowid.db \
  fixtures/index-desc-nocase.db \
  fixtures/generated-strict.db; do
  verify_ok "$db"
done

# The WAL fixture is verified on a copy: opening it checkpoints the WAL.
wal_work=$(mktemp -d)
trap 'rm -rf "$wal_work"' EXIT
cp fixtures/wal.db "$wal_work/w.db"
cp fixtures/wal.db-wal "$wal_work/w.db-wal"
[[ ! -e fixtures/wal.db-shm ]] || { echo "error: fixtures/wal.db-shm exists" >&2; exit 1; }
verify_ok "$wal_work/w.db"
count=$("$ORACLE" "$wal_work/w.db" "SELECT count(*) FROM t;")
value=$("$ORACLE" "$wal_work/w.db" "SELECT b FROM t WHERE a = 2;")
[[ "$count" == 4 && "$value" == "two-wal" ]] || {
  echo "error: WAL was not recovered (count=$count, b[2]=$value)" >&2
  exit 1
}
printf '  ok       %-32s %6s bytes (+ %s byte WAL)\n' \
  fixtures/wal.db "$(stat -c %s fixtures/wal.db)" "$(stat -c %s fixtures/wal.db-wal)"

# Sanity-check the non-corrupt properties the fixtures are meant to exercise.
[[ $("$ORACLE" fixtures/utf16le.db "PRAGMA encoding;") == "UTF-16le" ]]
[[ $("$ORACLE" fixtures/utf16be.db "PRAGMA encoding;") == "UTF-16be" ]]
[[ $("$ORACLE" fixtures/auto-vacuum-incremental.db "PRAGMA auto_vacuum;") == 2 ]]
[[ $("$ORACLE" fixtures/auto-vacuum-incremental.db "PRAGMA freelist_count;") -gt 0 ]]
[[ $("$ORACLE" fixtures/auto-vacuum-full.db "PRAGMA auto_vacuum;") == 1 ]]
[[ $("$ORACLE" fixtures/auto-vacuum-full.db "PRAGMA freelist_count;") -gt 0 ]]

verify_corrupt fixtures/corrupt-header.db "database disk image is malformed"
verify_corrupt fixtures/corrupt-truncated.db "*** in database main ***"

echo
echo "wrote fixtures/ (see fixtures/README.md)"
