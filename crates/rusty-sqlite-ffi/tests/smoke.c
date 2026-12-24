/*
** smoke.c - links against the rusty-sqlite FFI crate and exercises the
** core surface: open/close, prepare/step/finalize, bind_* and column_*.
**
** Build and run from the repository root (see README.md):
**   gcc crates/rusty-sqlite-ffi/tests/smoke.c \
**       -I crates/rusty-sqlite-ffi/include \
**       -L crates/rusty-sqlite-ffi/target/debug \
**       -lrusty_sqlite_ffi -o /tmp/rusty_smoke
**   LD_LIBRARY_PATH=crates/rusty-sqlite-ffi/target/debug /tmp/rusty_smoke
*/
#include <stdio.h>
#include <string.h>

#include "rusty_sqlite3.h"

static int failures = 0;

static void check(int rc, int expected, const char *what, sqlite3 *db) {
    if (rc != expected) {
        fprintf(stderr, "FAIL %s: rc=%d expected=%d (%s)\n", what, rc, expected,
                db ? sqlite3_errmsg(db) : "no db");
        failures++;
    }
}

static int exec_one(sqlite3 *db, const char *sql) {
    sqlite3_stmt *stmt = NULL;
    int rc = sqlite3_prepare_v2(db, sql, -1, &stmt, NULL);
    if (rc != SQLITE_OK) {
        return rc;
    }
    if (stmt != NULL) {
        rc = sqlite3_step(stmt);
        if (rc == SQLITE_ROW) {
            rc = SQLITE_OK;
        } else if (rc == SQLITE_DONE) {
            rc = SQLITE_OK;
        }
    }
    sqlite3_finalize(stmt);
    return rc;
}

int main(void) {
    sqlite3 *db = NULL;
    sqlite3_stmt *stmt = NULL;
    const char *tail = NULL;

    int rc = sqlite3_open(":memory:", &db);
    check(rc, SQLITE_OK, "sqlite3_open", db);
    if (rc != SQLITE_OK) {
        return 1;
    }

    check(exec_one(db, "CREATE TABLE t(a INTEGER, b TEXT)"), SQLITE_OK,
          "CREATE TABLE", db);

    /* Multi-statement input: only the first statement is prepared and
    ** pzTail points at the rest. */
    rc = sqlite3_prepare_v2(db, "INSERT INTO t VALUES (?, ?); SELECT 1", -1,
                           &stmt, &tail);
    check(rc, SQLITE_OK, "prepare INSERT", db);
    if (rc == SQLITE_OK && stmt != NULL) {
        check(sqlite3_bind_parameter_count(stmt), 2, "parameter count", db);
        check(sqlite3_bind_int(stmt, 1, 42), SQLITE_OK, "bind_int", db);
        check(sqlite3_bind_text(stmt, 2, "answer", -1, SQLITE_TRANSIENT),
              SQLITE_OK, "bind_text", db);
        check(sqlite3_step(stmt), SQLITE_DONE, "step INSERT", db);
        check(sqlite3_reset(stmt), SQLITE_OK, "reset", db);
        check(sqlite3_bind_int(stmt, 1, 7), SQLITE_OK, "bind_int 2", db);
        check(sqlite3_bind_text(stmt, 2, "seven", -1, SQLITE_TRANSIENT),
              SQLITE_OK, "bind_text 2", db);
        check(sqlite3_step(stmt), SQLITE_DONE, "step INSERT 2", db);
    }
    check(sqlite3_finalize(stmt), SQLITE_OK, "finalize INSERT", db);
    if (tail != NULL) {
        while (*tail == ' ' || *tail == '\t' || *tail == '\n') {
            tail++;
        }
    }
    if (tail == NULL || strncmp(tail, "SELECT", 6) != 0) {
        fprintf(stderr, "FAIL pzTail: got '%s'\n", tail ? tail : "(null)");
        failures++;
    }

    rc = sqlite3_prepare_v2(db, "SELECT a, b FROM t ORDER BY a", -1, &stmt, NULL);
    check(rc, SQLITE_OK, "prepare SELECT", db);
    int rows = 0;
    while ((rc = sqlite3_step(stmt)) == SQLITE_ROW) {
        int a = sqlite3_column_int(stmt, 0);
        const unsigned char *b = sqlite3_column_text(stmt, 1);
        printf("row %d: a=%d b=%s\n", rows, a, b ? (const char *)b : "(null)");
        rows++;
    }
    check(rc, SQLITE_DONE, "step SELECT done", db);
    check(rows, 2, "SELECT row count", db);
    check(sqlite3_column_count(stmt), 2, "column_count", db);
    check(sqlite3_finalize(stmt), SQLITE_OK, "finalize SELECT", db);

    /* Honest failures: binding an out-of-range index is SQLITE_RANGE. */
    rc = sqlite3_prepare_v2(db, "SELECT ?", -1, &stmt, NULL);
    check(rc, SQLITE_OK, "prepare param", db);
    check(sqlite3_bind_int(stmt, 2, 1), SQLITE_RANGE, "bind out of range", db);
    sqlite3_finalize(stmt);

    /* Invalid SQL reports an error, not success. */
    rc = sqlite3_prepare_v2(db, "SELEC 1", -1, &stmt, NULL);
    if (rc == SQLITE_OK) {
        fprintf(stderr, "FAIL invalid SQL accepted\n");
        failures++;
        sqlite3_finalize(stmt);
    }

    check(sqlite3_close(db), SQLITE_OK, "close", NULL);

    if (failures != 0) {
        fprintf(stderr, "%d check(s) failed\n", failures);
        return 1;
    }
    printf("smoke: all checks passed\n");
    return 0;
}
