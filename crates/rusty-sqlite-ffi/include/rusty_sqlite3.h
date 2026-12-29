/*
** rusty_sqlite3.h - SQLite-compatible C interface for rusty-sqlite.
**
** Declares the subset implemented by crates/rusty-sqlite-ffi. It is
** source-compatible with the usual sqlite3.h
** for these symbols, so existing C code can include it instead of the real
** header. Two functions are variadic in SQLite and fixed-arity here:
** sqlite3_config reads only the option id, and sqlite3_db_config reads one
** value argument plus an optional int* result (see the crate README).
*/
#ifndef RUSTY_SQLITE3_H
#define RUSTY_SQLITE3_H

#ifdef __cplusplus
extern "C" {
#endif

typedef struct sqlite3 sqlite3;
typedef struct sqlite3_stmt sqlite3_stmt;
typedef struct sqlite3_value sqlite3_value;
typedef struct sqlite3_context sqlite3_context;
typedef struct sqlite3_backup sqlite3_backup;
typedef struct sqlite3_blob sqlite3_blob;
typedef struct sqlite3_mutex sqlite3_mutex;
typedef struct sqlite3_vfs sqlite3_vfs;
typedef struct sqlite3_file sqlite3_file;
typedef struct sqlite3_module sqlite3_module;
typedef struct sqlite3_vtab sqlite3_vtab;
typedef struct sqlite3_index_info sqlite3_index_info;
typedef struct sqlite3_snapshot sqlite3_snapshot;
typedef struct sqlite3_rtree_geometry sqlite3_rtree_geometry;
typedef struct sqlite3_rtree_query_info sqlite3_rtree_query_info;
typedef void (*sqlite3_destructor_type)(void *);

typedef long long sqlite3_int64;
typedef unsigned long long sqlite3_uint64;

#define SQLITE_STATIC ((sqlite3_destructor_type)0)
#define SQLITE_TRANSIENT ((sqlite3_destructor_type)-1)

/* Result codes */
#define SQLITE_OK 0
#define SQLITE_ERROR 1
#define SQLITE_INTERNAL 2
#define SQLITE_PERM 3
#define SQLITE_ABORT 4
#define SQLITE_BUSY 5
#define SQLITE_LOCKED 6
#define SQLITE_NOMEM 7
#define SQLITE_READONLY 8
#define SQLITE_INTERRUPT 9
#define SQLITE_IOERR 10
#define SQLITE_CORRUPT 11
#define SQLITE_NOTFOUND 12
#define SQLITE_FULL 13
#define SQLITE_CANTOPEN 14
#define SQLITE_PROTOCOL 15
#define SQLITE_EMPTY 16
#define SQLITE_SCHEMA 17
#define SQLITE_TOOBIG 18
#define SQLITE_CONSTRAINT 19
#define SQLITE_MISMATCH 20
#define SQLITE_MISUSE 21
#define SQLITE_NOLFS 22
#define SQLITE_AUTH 23
#define SQLITE_FORMAT 24
#define SQLITE_RANGE 25
#define SQLITE_NOTADB 26
#define SQLITE_ROW 100
#define SQLITE_DONE 101

/* Extended result codes */
#define SQLITE_CONSTRAINT_CHECK (SQLITE_CONSTRAINT | (1 << 8))
#define SQLITE_CONSTRAINT_FOREIGNKEY (SQLITE_CONSTRAINT | (3 << 8))
#define SQLITE_CONSTRAINT_NOTNULL (SQLITE_CONSTRAINT | (5 << 8))
#define SQLITE_CONSTRAINT_PRIMARYKEY (SQLITE_CONSTRAINT | (6 << 8))
#define SQLITE_CONSTRAINT_UNIQUE (SQLITE_CONSTRAINT | (8 << 8))

/* Operation codes passed to the update and pre-update hooks (also used by
** the authorizer) */
/* Column storage classes (also sqlite3_value types) */
#define SQLITE_INTEGER 1
#define SQLITE_FLOAT 2
#define SQLITE_TEXT 3
#define SQLITE_BLOB 4
#define SQLITE_NULL 5

/* Text encodings for the *_text64 and create_function interfaces */
#define SQLITE_UTF8 1
#define SQLITE_UTF16LE 2
#define SQLITE_UTF16BE 3
#define SQLITE_UTF16 4
#define SQLITE_ANY 5

/* sqlite3_create_function_v2 flags */
#define SQLITE_DETERMINISTIC 0x000000800
#define SQLITE_DIRECTONLY 0x000080000
#define SQLITE_INNOCUOUS 0x000200000
#define SQLITE_RESULT_SUBTYPE 0x001000000

/* sqlite3_open_v2 flags */
#define SQLITE_OPEN_READONLY 0x00000001
#define SQLITE_OPEN_READWRITE 0x00000002
#define SQLITE_OPEN_CREATE 0x00000004
#define SQLITE_OPEN_DELETEONCLOSE 0x00000008
#define SQLITE_OPEN_URI 0x00000040
#define SQLITE_OPEN_MEMORY 0x00000080

/* sqlite3_serialize / sqlite3_deserialize flags */
#define SQLITE_SERIALIZE_NOCOPY 0x00000001
#define SQLITE_DESERIALIZE_FREEONCLOSE 0x00000001
#define SQLITE_DESERIALIZE_RESIZEABLE 0x00000002
#define SQLITE_DESERIALIZE_READONLY 0x00000004

/* sqlite3_limit categories */
#define SQLITE_LIMIT_LENGTH 0
#define SQLITE_LIMIT_SQL_LENGTH 1
#define SQLITE_LIMIT_COLUMN 2
#define SQLITE_LIMIT_EXPR_DEPTH 3
#define SQLITE_LIMIT_COMPOUND_SELECT 4
#define SQLITE_LIMIT_VDBE_OP 5
#define SQLITE_LIMIT_FUNCTION_ARG 6
#define SQLITE_LIMIT_ATTACHED 7
#define SQLITE_LIMIT_LIKE_PATTERN_LENGTH 8
#define SQLITE_LIMIT_VARIABLE_NUMBER 9
#define SQLITE_LIMIT_TRIGGER_DEPTH 10
#define SQLITE_LIMIT_WORKER_THREADS 11
#define SQLITE_LIMIT_PARSER_DEPTH 12
#define SQLITE_LIMIT_SCHEMA 13
#define SQLITE_LIMIT_TRIGGER_STEPS 14
#define SQLITE_LIMIT_CTES 15

/* sqlite3_db_config options */
#define SQLITE_DBCONFIG_MAINDBNAME 1000
#define SQLITE_DBCONFIG_LOOKASIDE 1001
#define SQLITE_DBCONFIG_ENABLE_FKEY 1002
#define SQLITE_DBCONFIG_ENABLE_TRIGGER 1003
#define SQLITE_DBCONFIG_ENABLE_FTS3_TOKENIZER 1004
#define SQLITE_DBCONFIG_ENABLE_LOAD_EXTENSION 1005
#define SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE 1006
#define SQLITE_DBCONFIG_ENABLE_QPSG 1007
#define SQLITE_DBCONFIG_TRIGGER_EQP 1008
#define SQLITE_DBCONFIG_RESET_DATABASE 1009
#define SQLITE_DBCONFIG_DEFENSIVE 1010
#define SQLITE_DBCONFIG_WRITABLE_SCHEMA 1011
#define SQLITE_DBCONFIG_LEGACY_ALTER_TABLE 1012
#define SQLITE_DBCONFIG_DQS_DML 1013
#define SQLITE_DBCONFIG_DQS_DDL 1014
#define SQLITE_DBCONFIG_ENABLE_VIEW 1015
#define SQLITE_DBCONFIG_LEGACY_FILE_FORMAT 1016
#define SQLITE_DBCONFIG_TRUSTED_SCHEMA 1017
#define SQLITE_DBCONFIG_STMT_SCANSTATUS 1018
#define SQLITE_DBCONFIG_REVERSE_SCANORDER 1019
#define SQLITE_DBCONFIG_ENABLE_ATTACH_CREATE 1020
#define SQLITE_DBCONFIG_ENABLE_ATTACH_WRITE 1021
#define SQLITE_DBCONFIG_ENABLE_COMMENTS 1022
#define SQLITE_DBCONFIG_FP_DIGITS 1023
#define SQLITE_DBCONFIG_VDBE_TRACE 1024

/* sqlite3_config thread modes and options */
#define SQLITE_CONFIG_SINGLETHREAD 1
#define SQLITE_CONFIG_MULTITHREAD 2
#define SQLITE_CONFIG_SERIALIZED 3
#define SQLITE_CONFIG_LOG 16

/* sqlite3_mutex_alloc ids */
#define SQLITE_MUTEX_FAST 0
#define SQLITE_MUTEX_RECURSIVE 1
#define SQLITE_MUTEX_STATIC_MAIN 2

int sqlite3_open(const char *filename, sqlite3 **ppDb);
int sqlite3_open_v2(const char *filename, sqlite3 **ppDb, int flags,
                   const char *zVfs);
int sqlite3_close(sqlite3 *db);

const char *sqlite3_errmsg(sqlite3 *db);
const char *sqlite3_errstr(int rc);
int sqlite3_errcode(sqlite3 *db);
int sqlite3_extended_errcode(sqlite3 *db);

int sqlite3_exec(sqlite3 *db, const char *sql,
                 int (*callback)(void *, int, char **, char **), void *arg,
                 char **errmsg);

int sqlite3_changes(sqlite3 *db);
sqlite3_int64 sqlite3_changes64(sqlite3 *db);
int sqlite3_total_changes(sqlite3 *db);
sqlite3_int64 sqlite3_total_changes64(sqlite3 *db);
sqlite3_int64 sqlite3_last_insert_rowid(sqlite3 *db);
void sqlite3_set_last_insert_rowid(sqlite3 *db, sqlite3_int64 rowid);
int sqlite3_busy_timeout(sqlite3 *db, int milliseconds);

int sqlite3_prepare_v2(sqlite3 *db, const char *zSql, int nByte,
                      sqlite3_stmt **ppStmt, const char **pzTail);
int sqlite3_step(sqlite3_stmt *stmt);
int sqlite3_finalize(sqlite3_stmt *stmt);
int sqlite3_reset(sqlite3_stmt *stmt);

const char *sqlite3_sql(sqlite3_stmt *stmt);
char *sqlite3_expanded_sql(sqlite3_stmt *stmt);
void sqlite3_free(void *pointer);

int sqlite3_column_count(sqlite3_stmt *stmt);
int sqlite3_data_count(sqlite3_stmt *stmt);
const char *sqlite3_column_name(sqlite3_stmt *stmt, int N);
const char *sqlite3_column_decltype(sqlite3_stmt *stmt, int N);
const char *sqlite3_column_database_name(sqlite3_stmt *stmt, int N);
const char *sqlite3_column_table_name(sqlite3_stmt *stmt, int N);
const char *sqlite3_column_origin_name(sqlite3_stmt *stmt, int N);
int sqlite3_column_type(sqlite3_stmt *stmt, int iCol);
const unsigned char *sqlite3_column_text(sqlite3_stmt *stmt, int iCol);
const void *sqlite3_column_blob(sqlite3_stmt *stmt, int iCol);
int sqlite3_column_bytes(sqlite3_stmt *stmt, int iCol);
int sqlite3_column_int(sqlite3_stmt *stmt, int iCol);
sqlite3_int64 sqlite3_column_int64(sqlite3_stmt *stmt, int iCol);
double sqlite3_column_double(sqlite3_stmt *stmt, int iCol);
sqlite3_value *sqlite3_column_value(sqlite3_stmt *stmt, int iCol);

int sqlite3_bind_null(sqlite3_stmt *stmt, int index);
int sqlite3_bind_int(sqlite3_stmt *stmt, int index, int value);
int sqlite3_bind_int64(sqlite3_stmt *stmt, int index, sqlite3_int64 value);
int sqlite3_bind_double(sqlite3_stmt *stmt, int index, double value);
int sqlite3_bind_text(sqlite3_stmt *stmt, int index, const char *value,
                     int n, sqlite3_destructor_type destructor);
int sqlite3_bind_text64(sqlite3_stmt *stmt, int index, const char *value,
                       sqlite3_uint64 n, sqlite3_destructor_type destructor,
                       unsigned char encoding);
int sqlite3_bind_blob(sqlite3_stmt *stmt, int index, const void *value,
                     int n, sqlite3_destructor_type destructor);
int sqlite3_bind_blob64(sqlite3_stmt *stmt, int index, const void *value,
                       sqlite3_uint64 n, sqlite3_destructor_type destructor);
int sqlite3_bind_zeroblob(sqlite3_stmt *stmt, int index, int n);
int sqlite3_bind_zeroblob64(sqlite3_stmt *stmt, int index,
                           sqlite3_uint64 n);
int sqlite3_bind_value(sqlite3_stmt *stmt, int index,
                      const sqlite3_value *value);
int sqlite3_bind_parameter_count(sqlite3_stmt *stmt);
int sqlite3_bind_parameter_index(sqlite3_stmt *stmt, const char *zName);
const char *sqlite3_bind_parameter_name(sqlite3_stmt *stmt, int index);
int sqlite3_clear_bindings(sqlite3_stmt *stmt);

int sqlite3_create_function_v2(
    sqlite3 *db, const char *zFunctionName, int nArg, int eTextRep, void *pApp,
    void (*xFunc)(sqlite3_context *, int, sqlite3_value **),
    void (*xStep)(sqlite3_context *, int, sqlite3_value **),
    void (*xFinal)(sqlite3_context *),
    void (*xDestroy)(void *));
int sqlite3_create_function(
    sqlite3 *db, const char *zFunctionName, int nArg, int eTextRep, void *pApp,
    void (*xFunc)(sqlite3_context *, int, sqlite3_value **),
    void (*xStep)(sqlite3_context *, int, sqlite3_value **),
    void (*xFinal)(sqlite3_context *));
int sqlite3_create_collation_v2(
    sqlite3 *db, const char *zName, int eTextRep, void *pArg,
    int (*xCompare)(void *, int, const void *, int, const void *),
    void (*xDestroy)(void *));
int sqlite3_create_collation(
    sqlite3 *db, const char *zName, int eTextRep, void *pArg,
    int (*xCompare)(void *, int, const void *, int, const void *));
int sqlite3_create_window_function(
    sqlite3 *db, const char *zFunctionName, int nArg, int eTextRep, void *pApp,
    void (*xStep)(sqlite3_context *, int, sqlite3_value **),
    void (*xFinal)(sqlite3_context *),
    void (*xValue)(sqlite3_context *),
    void (*xInverse)(sqlite3_context *, int, sqlite3_value **),
    void (*xDestroy)(void *));
int sqlite3_overload_function(sqlite3 *db, const char *zFuncName, int nArg);
int sqlite3_collation_needed(
    sqlite3 *db, void *pArg,
    void (*xNeeded)(void *, sqlite3 *, int eTextRep, const char *));
int sqlite3_collation_needed16(
    sqlite3 *db, void *pArg,
    void (*xNeeded)(void *, sqlite3 *, int eTextRep, const void *));

/* Authorizer */
typedef int (*sqlite3_xauth)(void *, int, const char *, const char *,
                              const char *, const char *);
#define SQLITE_DENY 1
#define SQLITE_IGNORE 2
#define SQLITE_CREATE_INDEX 1
#define SQLITE_CREATE_TABLE 2
#define SQLITE_CREATE_TEMP_INDEX 3
#define SQLITE_CREATE_TEMP_TABLE 4
#define SQLITE_CREATE_TEMP_TRIGGER 5
#define SQLITE_CREATE_TEMP_VIEW 6
#define SQLITE_CREATE_TRIGGER 7
#define SQLITE_CREATE_VIEW 8
#define SQLITE_DELETE 9
#define SQLITE_DROP_INDEX 10
#define SQLITE_DROP_TABLE 11
#define SQLITE_DROP_TEMP_INDEX 12
#define SQLITE_DROP_TEMP_TABLE 13
#define SQLITE_DROP_TEMP_TRIGGER 14
#define SQLITE_DROP_TEMP_VIEW 15
#define SQLITE_DROP_TRIGGER 16
#define SQLITE_DROP_VIEW 17
#define SQLITE_INSERT 18
#define SQLITE_PRAGMA 19
#define SQLITE_READ 20
#define SQLITE_SELECT 21
#define SQLITE_TRANSACTION 22
#define SQLITE_UPDATE 23
#define SQLITE_ATTACH 24
#define SQLITE_DETACH 25
#define SQLITE_ALTER_TABLE 26
#define SQLITE_REINDEX 27
#define SQLITE_ANALYZE 28
#define SQLITE_CREATE_VTABLE 29
#define SQLITE_DROP_VTABLE 30
#define SQLITE_FUNCTION 31
#define SQLITE_SAVEPOINT 32
#define SQLITE_RECURSIVE 33
int sqlite3_set_authorizer(sqlite3 *db, sqlite3_xauth xAuth, void *pArg);

int sqlite3_value_type(sqlite3_value *value);
int sqlite3_value_numeric_type(sqlite3_value *value);
int sqlite3_value_int(sqlite3_value *value);
sqlite3_int64 sqlite3_value_int64(sqlite3_value *value);
double sqlite3_value_double(sqlite3_value *value);
const unsigned char *sqlite3_value_text(sqlite3_value *value);
const void *sqlite3_value_blob(sqlite3_value *value);
int sqlite3_value_bytes(sqlite3_value *value);
void *sqlite3_value_pointer(sqlite3_value *value, const char *type_name);
unsigned int sqlite3_value_subtype(sqlite3_value *value);
sqlite3_value *sqlite3_value_dup(const sqlite3_value *value);
void sqlite3_value_free(sqlite3_value *value);

void sqlite3_result_null(sqlite3_context *ctx);
void sqlite3_result_int(sqlite3_context *ctx, int value);
void sqlite3_result_int64(sqlite3_context *ctx, sqlite3_int64 value);
void sqlite3_result_double(sqlite3_context *ctx, double value);
void sqlite3_result_text(sqlite3_context *ctx, const char *value, int n,
                        sqlite3_destructor_type destructor);
void sqlite3_result_text64(sqlite3_context *ctx, const char *value,
                          sqlite3_uint64 n, sqlite3_destructor_type destructor,
                          unsigned char encoding);
void sqlite3_result_blob(sqlite3_context *ctx, const void *value, int n,
                        sqlite3_destructor_type destructor);
void sqlite3_result_blob64(sqlite3_context *ctx, const void *value,
                          sqlite3_uint64 n, sqlite3_destructor_type destructor);
void sqlite3_result_zeroblob(sqlite3_context *ctx, int n);
void sqlite3_result_zeroblob64(sqlite3_context *ctx, sqlite3_uint64 n);
void sqlite3_result_value(sqlite3_context *ctx, sqlite3_value *value);
void sqlite3_result_error(sqlite3_context *ctx, const char *message, int n);
void sqlite3_result_error_code(sqlite3_context *ctx, int code);
void sqlite3_result_error_nomem(sqlite3_context *ctx);
void sqlite3_result_error_toobig(sqlite3_context *ctx);
void sqlite3_result_subtype(sqlite3_context *ctx, unsigned int subtype);
void sqlite3_result_pointer(sqlite3_context *ctx, void *pointer,
                           const char *type_name,
                           sqlite3_destructor_type destructor);
void *sqlite3_aggregate_context(sqlite3_context *ctx, int nBytes);
void *sqlite3_user_data(sqlite3_context *ctx);
sqlite3 *sqlite3_context_db_handle(sqlite3_context *ctx);
void *sqlite3_get_auxdata(sqlite3_context *ctx, int N);
void sqlite3_set_auxdata(sqlite3_context *ctx, int N, void *pAux,
                         void (*xDelete)(void *));
const char *sqlite3_normalized_sql(sqlite3_stmt *stmt);

/* Memory */
void *sqlite3_malloc(int n);
void *sqlite3_malloc64(sqlite3_uint64 n);
void *sqlite3_realloc(void *pointer, int n);
void *sqlite3_realloc64(void *pointer, sqlite3_uint64 n);
sqlite3_uint64 sqlite3_msize(void *pointer);

/* Backup */
sqlite3_backup *sqlite3_backup_init(sqlite3 *pDest, const char *zDestName,
                                   sqlite3 *pSource,
                                   const char *zSourceName);
int sqlite3_backup_step(sqlite3_backup *backup, int nPage);
int sqlite3_backup_finish(sqlite3_backup *backup);
int sqlite3_backup_remaining(sqlite3_backup *backup);
int sqlite3_backup_pagecount(sqlite3_backup *backup);

/* Incremental blob I/O */
int sqlite3_blob_open(sqlite3 *db, const char *zDb, const char *zTable,
                     const char *zColumn, sqlite3_int64 iRow, int flags,
                     sqlite3_blob **ppBlob);
int sqlite3_blob_read(sqlite3_blob *blob, void *z, int n, int iOffset);
int sqlite3_blob_write(sqlite3_blob *blob, const void *z, int n, int iOffset);
int sqlite3_blob_bytes(sqlite3_blob *blob);
int sqlite3_blob_close(sqlite3_blob *blob);
int sqlite3_blob_reopen(sqlite3_blob *blob, sqlite3_int64 rowid);

/* Serialize / deserialize */
unsigned char *sqlite3_serialize(sqlite3 *db, const char *zSchema,
                                sqlite3_int64 *piSize, unsigned int mFlags);
int sqlite3_deserialize(sqlite3 *db, const char *zSchema,
                       unsigned char *pData, sqlite3_int64 szDb,
                       sqlite3_int64 szBuf, unsigned int mFlags);

/* Configuration and limits */
int sqlite3_db_config(sqlite3 *db, int op, ...);
int sqlite3_limit(sqlite3 *db, int id, int newVal);
void sqlite3_interrupt(sqlite3 *db);
int sqlite3_busy_handler(sqlite3 *db, int (*callback)(void *), void *arg);
void sqlite3_progress_handler(sqlite3 *db, int n, int (*callback)(void *),
                              void *arg);
int sqlite3_extended_result_codes(sqlite3 *db, int onoff);
int sqlite3_db_readonly(sqlite3 *db, const char *zDbName);
const char *sqlite3_db_filename(sqlite3 *db, const char *zDbName);
int sqlite3_system_errno(sqlite3 *db);
int sqlite3_error_offset(sqlite3 *db);
int sqlite3_db_cacheflush(sqlite3 *db);
int sqlite3_setlk_timeout(sqlite3 *db, int ms, int flags);
int sqlite3_file_control(sqlite3 *db, const char *zDbName, int op, void *pArg);
int sqlite3_db_status(sqlite3 *db, int op, int *pCur, int *pHiwtr, int resetFlg);
int sqlite3_db_status64(sqlite3 *db, int op, sqlite3_int64 *pCur,
                       sqlite3_int64 *pHiwtr, int resetFlg);
int sqlite3_autovacuum_pages(
    sqlite3 *db,
    unsigned int (*xCallback)(void *, const char *, unsigned int,
                              unsigned int, unsigned int),
    void *pArg, void (*xDestructor)(void *));

#define SQLITE_DBSTATUS_LOOKASIDE_USED 0
#define SQLITE_DBSTATUS_CACHE_USED 1
#define SQLITE_DBSTATUS_SCHEMA_USED 2
#define SQLITE_DBSTATUS_STMT_USED 3
#define SQLITE_DBSTATUS_LOOKASIDE_HIT 4
#define SQLITE_DBSTATUS_LOOKASIDE_MISS_SIZE 5
#define SQLITE_DBSTATUS_LOOKASIDE_MISS_FULL 6
#define SQLITE_DBSTATUS_CACHE_HIT 7
#define SQLITE_DBSTATUS_CACHE_MISS 8
#define SQLITE_DBSTATUS_CACHE_WRITE 9
#define SQLITE_DBSTATUS_DEFERRED_FKS 10
#define SQLITE_DBSTATUS_CACHE_USED_SHARED 11
#define SQLITE_DBSTATUS_CACHE_SPILL 12
#define SQLITE_DBSTATUS_TEMPBUF_SPILL 13
#define SQLITE_DBSTATUS_MAX 13

#define SQLITE_FCNTL_LOCKSTATE 1
#define SQLITE_FCNTL_LAST_ERRNO 4
#define SQLITE_FCNTL_SIZE_HINT 5
#define SQLITE_FCNTL_FILE_POINTER 7
#define SQLITE_FCNTL_SYNC_OMITTED 8
#define SQLITE_FCNTL_PERSIST_WAL 10
#define SQLITE_FCNTL_OVERWRITE 11
#define SQLITE_FCNTL_VFSNAME 12
#define SQLITE_FCNTL_TEMPFILENAME 16
#define SQLITE_FCNTL_TEMPNAME SQLITE_FCNTL_TEMPFILENAME
#define SQLITE_FCNTL_MMAP_SIZE 18
#define SQLITE_FCNTL_SYNC 21
#define SQLITE_FCNTL_WAL_BLOCK 24
#define SQLITE_FCNTL_WAL_BLOCK_SIZE SQLITE_FCNTL_WAL_BLOCK

#define SQLITE_LOCK_NONE 0
#define SQLITE_LOCK_SHARED 1
#define SQLITE_LOCK_RESERVED 2
#define SQLITE_LOCK_PENDING 3
#define SQLITE_LOCK_EXCLUSIVE 4

/* UTF-16 and pointer bindings / columns / values / results */
int sqlite3_bind_text16(sqlite3_stmt *stmt, int index, const void *value,
                       int n, sqlite3_destructor_type destructor);
int sqlite3_bind_pointer(sqlite3_stmt *stmt, int index, void *pointer,
                        const char *type_name,
                        sqlite3_destructor_type destructor);
const void *sqlite3_column_text16(sqlite3_stmt *stmt, int iCol);
const void *sqlite3_column_name16(sqlite3_stmt *stmt, int N);
int sqlite3_column_bytes16(sqlite3_stmt *stmt, int iCol);
const void *sqlite3_value_text16(sqlite3_value *value);
const void *sqlite3_value_text16le(sqlite3_value *value);
const void *sqlite3_value_text16be(sqlite3_value *value);
int sqlite3_value_bytes16(sqlite3_value *value);
void sqlite3_result_text16(sqlite3_context *ctx, const void *value, int n,
                          sqlite3_destructor_type destructor);
void sqlite3_result_text16le(sqlite3_context *ctx, const void *value, int n,
                            sqlite3_destructor_type destructor);
void sqlite3_result_text16be(sqlite3_context *ctx, const void *value, int n,
                            sqlite3_destructor_type destructor);

/* Hooks and WAL */
void *sqlite3_update_hook(
    sqlite3 *db,
    void (*xUpdate)(void *, int, const char *, const char *, sqlite3_int64),
    void *arg);
void *sqlite3_commit_hook(sqlite3 *db, int (*xCommit)(void *), void *arg);
void *sqlite3_rollback_hook(sqlite3 *db, void (*xRollback)(void *), void *arg);
void *sqlite3_wal_hook(
    sqlite3 *db, int (*xWal)(void *, sqlite3 *, const char *, int), void *arg);
void *sqlite3_preupdate_hook(
    sqlite3 *db,
    void (*xPreupdate)(void *, sqlite3 *, int, const char *, const char *,
                      sqlite3_int64, sqlite3_int64),
    void *arg);
int sqlite3_preupdate_old(sqlite3 *db, int index, sqlite3_value **value);
int sqlite3_preupdate_new(sqlite3 *db, int index, sqlite3_value **value);
int sqlite3_preupdate_count(sqlite3 *db);
int sqlite3_preupdate_depth(sqlite3 *db);
int sqlite3_preupdate_blobwrite(sqlite3 *db);
int sqlite3_trace_v2(sqlite3 *db, unsigned int mask,
                    int (*xTrace)(unsigned int, void *, void *, void *),
                    void *arg);
#define SQLITE_TRACE_STMT 0x01
#define SQLITE_TRACE_PROFILE 0x02
#define SQLITE_TRACE_ROW 0x04
#define SQLITE_TRACE_CLOSE 0x08
#define SQLITE_CHECKPOINT_PASSIVE 0
#define SQLITE_CHECKPOINT_FULL 1
#define SQLITE_CHECKPOINT_RESTART 2
#define SQLITE_CHECKPOINT_TRUNCATE 3
#define SQLITE_CHECKPOINT_NOOP 4
int sqlite3_wal_autocheckpoint(sqlite3 *db, int n);
int sqlite3_wal_checkpoint(sqlite3 *db, const char *zDb);
int sqlite3_wal_checkpoint_v2(sqlite3 *db, const char *zDb, int eMode,
                             int *pnLog, int *pnCkpt);

/* Threading and process-wide initialisation */
int sqlite3_threadsafe(void);
int sqlite3_config(int op, ...);
int sqlite3_initialize(void);
int sqlite3_shutdown(void);
int sqlite3_os_init(void);
int sqlite3_os_end(void);
sqlite3_mutex *sqlite3_mutex_alloc(int id);
void sqlite3_mutex_free(sqlite3_mutex *mutex);
void sqlite3_mutex_enter(sqlite3_mutex *mutex);
int sqlite3_mutex_try(sqlite3_mutex *mutex);
void sqlite3_mutex_leave(sqlite3_mutex *mutex);
int sqlite3_mutex_held(const sqlite3_mutex *mutex);
int sqlite3_mutex_notheld(const sqlite3_mutex *mutex);
sqlite3_mutex *sqlite3_db_mutex(sqlite3 *db);

/* Library identity */
const char *sqlite3_libversion(void);
int sqlite3_libversion_number(void);
const char *sqlite3_sourceid(void);
int sqlite3_compileoption_used(const char *name);
const char *sqlite3_compileoption_get(int n);

/* ------------------------------------------------------------------ */
/* Additional entry points                                             */
/*                                                                     */
/* The printf-style entry points are variadic in SQLite. This library   */
/* exports fixed-arity shims that read eight machine-word arguments,    */
/* so integer, pointer and string conversions work while doubles and    */
/* va_list forms do not. Declare them variadic for source compatibility */
/* with ordinary integer/string call sites.                             */
/* ------------------------------------------------------------------ */

typedef struct sqlite3_str sqlite3_str;
typedef const char *sqlite3_filename;

/* Filename objects */
sqlite3_filename sqlite3_create_filename(const char *zDatabase,
                                        const char *zJournal,
                                        const char *zWal, int nParam,
                                        const char **azParam);
void sqlite3_free_filename(sqlite3_filename z);
const char *sqlite3_filename_database(sqlite3_filename z);
const char *sqlite3_filename_journal(sqlite3_filename z);
const char *sqlite3_filename_wal(sqlite3_filename z);

/* Connection and statement lifecycle */
int sqlite3_close_v2(sqlite3 *db);
sqlite3_stmt *sqlite3_next_stmt(sqlite3 *db, sqlite3_stmt *stmt);
const char *sqlite3_db_name(sqlite3 *db, int n);
sqlite3 *sqlite3_db_handle(sqlite3_stmt *stmt);
int sqlite3_stmt_busy(sqlite3_stmt *stmt);
int sqlite3_stmt_readonly(sqlite3_stmt *stmt);
int sqlite3_stmt_isexplain(sqlite3_stmt *stmt);
int sqlite3_stmt_explain(sqlite3_stmt *stmt, int mode);
int sqlite3_stmt_status(sqlite3_stmt *stmt, int op, int resetFlag);
int sqlite3_stmt_scanstatus(sqlite3_stmt *stmt, int index, int op, void *out);
int sqlite3_stmt_scanstatus_v2(sqlite3_stmt *stmt, int index, int op,
                               int flags, void *out);
void sqlite3_stmt_scanstatus_reset(sqlite3_stmt *stmt);

#define SQLITE_SCANSTAT_NLOOP 0
#define SQLITE_SCANSTAT_NVISIT 1
#define SQLITE_SCANSTAT_EST 2
#define SQLITE_SCANSTAT_NAME 3
#define SQLITE_SCANSTAT_EXPLAIN 4
#define SQLITE_SCANSTAT_SELECTID 5
#define SQLITE_SCANSTAT_PARENTID 6
#define SQLITE_SCANSTAT_NCYCLE 7
#define SQLITE_SCANSTAT_COMPLEX 0x0001
int sqlite3_transfer_bindings(sqlite3_stmt *from, sqlite3_stmt *to);

#define SQLITE_STMTSTATUS_FULLSCAN_STEP 1
#define SQLITE_STMTSTATUS_SORT 2
#define SQLITE_STMTSTATUS_AUTOINDEX 3
#define SQLITE_STMTSTATUS_VM_STEP 4
#define SQLITE_STMTSTATUS_REPREPARE 5
#define SQLITE_STMTSTATUS_RUNS 6
#define SQLITE_STMTSTATUS_FILTER_MISS 7
#define SQLITE_STMTSTATUS_FILTER_HIT 8
#define SQLITE_STMTSTATUS_MEMUSED 9

/* Encoding, prepare variants and 16-bit accessors */
int sqlite3_open16(const void *filename, sqlite3 **ppDb);
const void *sqlite3_errmsg16(sqlite3 *db);
int sqlite3_prepare(sqlite3 *db, const char *zSql, int nByte,
                    sqlite3_stmt **ppStmt, const char **pzTail);
int sqlite3_prepare_v3(sqlite3 *db, const char *zSql, int nByte,
                      unsigned int prepFlags, sqlite3_stmt **ppStmt,
                      const char **pzTail);
int sqlite3_prepare16(sqlite3 *db, const void *zSql, int nByte,
                      sqlite3_stmt **ppStmt, const void **pzTail);
int sqlite3_prepare16_v2(sqlite3 *db, const void *zSql, int nByte,
                        sqlite3_stmt **ppStmt, const void **pzTail);
int sqlite3_prepare16_v3(sqlite3 *db, const void *zSql, int nByte,
                        unsigned int prepFlags, sqlite3_stmt **ppStmt,
                        const void **pzTail);
const void *sqlite3_column_database_name16(sqlite3_stmt *stmt, int N);
const void *sqlite3_column_decltype16(sqlite3_stmt *stmt, int N);
const void *sqlite3_column_table_name16(sqlite3_stmt *stmt, int N);
const void *sqlite3_column_origin_name16(sqlite3_stmt *stmt, int N);
int sqlite3_create_function16(
    sqlite3 *db, const void *zFunctionName, int nArg, int eTextRep, void *pApp,
    void (*xFunc)(sqlite3_context *, int, sqlite3_value **),
    void (*xStep)(sqlite3_context *, int, sqlite3_value **),
    void (*xFinal)(sqlite3_context *));
int sqlite3_create_collation16(
    sqlite3 *db, const void *zName, int eTextRep, void *pArg,
    int (*xCompare)(void *, int, const void *, int, const void *));
void sqlite3_result_error16(sqlite3_context *ctx, const void *z, int n);
void sqlite3_result_str(sqlite3_context *ctx, sqlite3_str *str, int flags);
int sqlite3_value_encoding(sqlite3_value *value);
int sqlite3_value_frombind(sqlite3_value *value);
int sqlite3_value_nochange(sqlite3_value *value);

#define SQLITE_COPY 0
#define SQLITE_XFER 1
#define SQLITE_FINISH 2

/* String builder and printf */
char *sqlite3_mprintf(const char *zFormat, ...);
char *sqlite3_vmprintf(const char *zFormat, ...);
int sqlite3_snprintf(int n, char *zBuf, const char *zFormat, ...);
int sqlite3_vsnprintf(int n, char *zBuf, const char *zFormat, ...);
sqlite3_str *sqlite3_str_new(sqlite3 *db);
char *sqlite3_str_finish(sqlite3_str *str);
void sqlite3_str_free(sqlite3_str *str);
void sqlite3_str_append(sqlite3_str *str, const char *z, int n);
void sqlite3_str_appendall(sqlite3_str *str, const char *z);
void sqlite3_str_appendchar(sqlite3_str *str, int n, char c);
void sqlite3_str_appendf(sqlite3_str *str, const char *zFormat, ...);
void sqlite3_str_vappendf(sqlite3_str *str, const char *zFormat, ...);
int sqlite3_str_length(sqlite3_str *str);
const char *sqlite3_str_value(sqlite3_str *str);
int sqlite3_str_errcode(sqlite3_str *str);
void sqlite3_str_reset(sqlite3_str *str);
void sqlite3_str_truncate(sqlite3_str *str, int n);
int sqlite3_strglob(const char *zGlobPattern, const char *zString);
int sqlite3_strlike(const char *zPattern, const char *zString, unsigned int cEsc);
int sqlite3_stricmp(const char *a, const char *b);
int sqlite3_strnicmp(const char *a, const char *b, int n);

/* Lexical utilities and introspection */
int sqlite3_complete(const char *sql);
int sqlite3_complete16(const void *sql);
sqlite3_int64 sqlite3_incomplete(const char *sql);
#define SQLITE_EMPTY 16
int sqlite3_keyword_count(void);
int sqlite3_keyword_name(int n, const char **pzName);
int sqlite3_keyword_check(const char *zText, int n);
int sqlite3_sleep(int milliseconds);
void sqlite3_randomness(int n, void *pBuffer);
extern const char sqlite3_version[];
int sqlite3_get_table(sqlite3 *db, const char *zSql, char ***pazResult,
                      int *pnRow, int *pnColumn, char **pzErrmsg);
void sqlite3_free_table(char **azResult);
int sqlite3_table_column_metadata(
    sqlite3 *db, const char *zDbName, const char *zTableName,
    const char *zColumnName, const char **pzDataType, const char **pzCollSeq,
    int *pNotNull, int *pPrimaryKey, int *pAutoinc);

/* URI filename parameters */
const char *sqlite3_uri_parameter(sqlite3_filename z, const char *zParam);
int sqlite3_uri_boolean(sqlite3_filename z, const char *zParam, int bDefault);
sqlite3_int64 sqlite3_uri_int64(sqlite3_filename z, const char *zParam,
                               sqlite3_int64 nDefault);
const char *sqlite3_uri_key(sqlite3_filename z, int n);

/* Heap accounting */
int sqlite3_status(int op, int *pCurrent, int *pHighwater, int resetFlag);
int sqlite3_status64(int op, sqlite3_int64 *pCurrent,
                     sqlite3_int64 *pHighwater, int resetFlag);
sqlite3_int64 sqlite3_memory_used(void);
sqlite3_int64 sqlite3_memory_highwater(int resetFlag);
int sqlite3_release_memory(int n);
sqlite3_int64 sqlite3_hard_heap_limit64(sqlite3_int64 n);
sqlite3_int64 sqlite3_soft_heap_limit64(sqlite3_int64 n);

#define SQLITE_STATUS_MEMORY_USED 0
#define SQLITE_STATUS_PAGECACHE_USED 1
#define SQLITE_STATUS_PAGECACHE_OVERFLOW 2
#define SQLITE_STATUS_MALLOC_SIZE 5
#define SQLITE_STATUS_PARSER_STACK 6
#define SQLITE_STATUS_PAGECACHE_SIZE 7
#define SQLITE_STATUS_SCRATCH_SIZE 8
#define SQLITE_STATUS_MALLOC_COUNT 9

/* Connection state and diagnostics */
int sqlite3_get_autocommit(sqlite3 *db);
int sqlite3_txn_state(sqlite3 *db, const char *zSchema);
int sqlite3_is_interrupted(sqlite3 *db);
void *sqlite3_get_clientdata(sqlite3 *db, const char *zName);
int sqlite3_set_clientdata(sqlite3 *db, const char *zName, void *pData,
                           void (*xDestructor)(void *));
int sqlite3_set_errmsg(sqlite3 *db, int errcode, const char *zErrMsg);
void sqlite3_log(int iErrCode, const char *zFormat, ...);

#define SQLITE_TXN_NONE 0
#define SQLITE_TXN_READ 1
#define SQLITE_TXN_WRITE 2

/* Session extension */
typedef struct sqlite3_session sqlite3_session;
typedef struct sqlite3_changeset_iter sqlite3_changeset_iter;
#define SQLITE_SESSION_OBJCONFIG_SIZE 1
#define SQLITE_SESSION_OBJCONFIG_ROWID 2
#define SQLITE_SESSION_CONFIG_STRMSIZE 1
#define SQLITE_CHANGESETSTART_INVERT 0x0002
#define SQLITE_CHANGESETAPPLY_NOSAVEPOINT 0x0001
#define SQLITE_CHANGESETAPPLY_INVERT 0x0002
#define SQLITE_CHANGESETAPPLY_IGNORENOOP 0x0004
#define SQLITE_CHANGESETAPPLY_FKNOACTION 0x0008
#define SQLITE_CHANGESETAPPLY_NOUPDATELOOP 0x0010
#define SQLITE_CHANGESET_DATA 1
#define SQLITE_CHANGESET_NOTFOUND 2
#define SQLITE_CHANGESET_CONFLICT 3
#define SQLITE_CHANGESET_CONSTRAINT 4
#define SQLITE_CHANGESET_FOREIGN_KEY 5
#define SQLITE_CHANGESET_OMIT 0
#define SQLITE_CHANGESET_REPLACE 1
#define SQLITE_CHANGESET_ABORT 2
int sqlite3session_create(sqlite3 *db, const char *zDb,
                           sqlite3_session **ppSession);
void sqlite3session_delete(sqlite3_session *pSession);
int sqlite3session_object_config(sqlite3_session *pSession, int op, void *pArg);
int sqlite3session_enable(sqlite3_session *pSession, int bEnable);
int sqlite3session_indirect(sqlite3_session *pSession, int bIndirect);
int sqlite3session_attach(sqlite3_session *pSession, const char *zTab);
void sqlite3session_table_filter(sqlite3_session *pSession,
                                  int (*xFilter)(void *, const char *),
                                  void *pCtx);
int sqlite3session_changeset(sqlite3_session *pSession, int *pnChangeset,
                              void **ppChangeset);
int sqlite3session_patchset(sqlite3_session *pSession, int *pnPatchset,
                             void **ppPatchset);
int sqlite3session_isempty(sqlite3_session *pSession);
sqlite3_int64 sqlite3session_changeset_size(sqlite3_session *pSession);
sqlite3_int64 sqlite3session_memory_used(sqlite3_session *pSession);
int sqlite3session_diff(sqlite3_session *pSession, const char *zFromDb,
                         const char *zTab, const char *zFrom,
                         char **pzErrMsg);
int sqlite3session_config(int op, void *pArg);
int sqlite3changeset_start(sqlite3_changeset_iter **pp, int nChangeset,
                            void *pChangeset);
int sqlite3changeset_start_v2(sqlite3_changeset_iter **pp, int nChangeset,
                               void *pChangeset, int flags);
int sqlite3changeset_next(sqlite3_changeset_iter *pIter);
int sqlite3changeset_op(sqlite3_changeset_iter *pIter, const char **pzTab,
                         int *pnCol, int *pOp, int *pbIndirect);
int sqlite3changeset_pk(sqlite3_changeset_iter *pIter, unsigned char **pabPK,
                         int *pnCol);
int sqlite3changeset_old(sqlite3_changeset_iter *pIter, int iVal,
                          sqlite3_value **ppValue);
int sqlite3changeset_new(sqlite3_changeset_iter *pIter, int iVal,
                          sqlite3_value **ppValue);
int sqlite3changeset_conflict(sqlite3_changeset_iter *pIter, int iVal,
                               sqlite3_value **ppValue);
int sqlite3changeset_fk_conflicts(sqlite3_changeset_iter *pIter, int *pnOut);
int sqlite3changeset_finalize(sqlite3_changeset_iter *pIter);
int sqlite3changeset_apply(
    sqlite3 *db, int nChangeset, void *pChangeset,
    int (*xFilter)(void *, const char *),
    int (*xConflict)(void *, int, sqlite3_changeset_iter *), void *pCtx);
int sqlite3changeset_apply_v2(
    sqlite3 *db, int nChangeset, void *pChangeset,
    int (*xFilter)(void *, const char *),
    int (*xConflict)(void *, int, sqlite3_changeset_iter *), void *pCtx,
    void **ppRebase, int *pnRebase, int flags);
int sqlite3changeset_apply_v3(
    sqlite3 *db, int nChangeset, void *pChangeset,
    int (*xFilter)(void *, sqlite3_changeset_iter *),
    int (*xConflict)(void *, int, sqlite3_changeset_iter *), void *pCtx,
    void **ppRebase, int *pnRebase, int flags);
int sqlite3changeset_invert(int nIn, void *pIn, int *pnOut, void **ppOut);

/* Extension loading and auto-extensions */
int sqlite3_auto_extension(void (*xEntryPoint)(void));
int sqlite3_cancel_auto_extension(void (*xEntryPoint)(void));
void sqlite3_reset_auto_extension(void);
int sqlite3_load_extension(sqlite3 *db, const char *zFile, const char *zProc,
                          char **pzErrMsg);
int sqlite3_enable_load_extension(sqlite3 *db, int onoff);

/* Virtual table interface (compatibility symbols; no vtab dispatch) */
int sqlite3_create_module(sqlite3 *db, const char *zName,
                          const sqlite3_module *p, void *pClientData);
int sqlite3_create_module_v2(sqlite3 *db, const char *zName,
                             const sqlite3_module *p, void *pClientData,
                             void (*xDestroy)(void *));
int sqlite3_drop_modules(sqlite3 *db, const char **azKeep);
int sqlite3_declare_vtab(sqlite3 *db, const char *zSQL);
int sqlite3_vtab_on_conflict(sqlite3 *db);
int sqlite3_vtab_nochange(sqlite3_context *ctx);
int sqlite3_vtab_distinct(sqlite3_index_info *info);
int sqlite3_vtab_in(sqlite3_index_info *info, int iCons, int bHandle);
int sqlite3_vtab_in_first(sqlite3_value *pVal, sqlite3_value **ppOut);
int sqlite3_vtab_in_next(sqlite3_value *pVal, sqlite3_value **ppOut);
int sqlite3_vtab_rhs_value(sqlite3_index_info *info, int iCons,
                          sqlite3_value **ppVal);
int sqlite3_vtab_config(sqlite3 *db, int op, ...);
const char *sqlite3_vtab_collation(sqlite3_index_info *info, int iCons);

/* VFS registration (compatibility symbols; the engine has no VFS layer) */
sqlite3_vfs *sqlite3_vfs_find(const char *zVfsName);
int sqlite3_vfs_register(sqlite3_vfs *pVfs, int makeDflt);
int sqlite3_vfs_unregister(sqlite3_vfs *pVfs);
sqlite3_file *sqlite3_database_file_object(const char *zFile);

/* Snapshot hooks (compatibility symbols; unavailable without WAL snapshots) */
int sqlite3_snapshot_get(sqlite3 *db, const char *zSchema,
                        sqlite3_snapshot **ppSnapshot);
int sqlite3_snapshot_open(sqlite3 *db, const char *zSchema,
                         sqlite3_snapshot *pSnapshot);
void sqlite3_snapshot_free(sqlite3_snapshot *pSnapshot);
int sqlite3_snapshot_cmp(sqlite3_snapshot *p1, sqlite3_snapshot *p2);
int sqlite3_snapshot_recover(sqlite3 *db, const char *zDb);

/* Unlock notification (compatibility symbol) */
int sqlite3_unlock_notify(sqlite3 *pBlocked,
                         void (*xNotify)(void **apArg, int nArg),
                         void *pNotifyArg);

/* R-tree geometry callbacks (compatibility symbols) */
int sqlite3_rtree_geometry_callback(
    sqlite3 *db, const char *zGeom,
    int (*xGeom)(sqlite3_rtree_geometry *, int, double *, int *),
    void *pContext);
int sqlite3_rtree_query_callback(
    sqlite3 *db, const char *zQueryFunc,
    int (*xQueryFunc)(sqlite3_rtree_query_info *), void *pContext,
    void (*xDestructor)(void *));

/* CARRAY binding (compatibility symbols; ENABLE_CARRAY is not built) */
#define SQLITE_CARRAY_INT32 0
#define SQLITE_CARRAY_INT64 1
#define SQLITE_CARRAY_DOUBLE 2
#define SQLITE_CARRAY_TEXT 3
#define SQLITE_CARRAY_BLOB 4
int sqlite3_carray_bind(sqlite3_stmt *pStmt, int i, void *aData, int nData,
                       int mFlags, void (*xDel)(void *));
int sqlite3_carray_bind_v2(sqlite3_stmt *pStmt, int i, void *aData, int nData,
                          int mFlags, void (*xDel)(void *), void *pDel);

/* Platform-specific / proprietary compatibility symbols */
void sqlite3_activate_cerod(const char *zPassPhrase);
int sqlite3_win32_set_directory(unsigned long type, void *zValue);
int sqlite3_win32_set_directory8(unsigned long type, const char *zValue);
int sqlite3_win32_set_directory16(unsigned long type, const void *zValue);

/* Deprecated interfaces, kept for source compatibility */
int sqlite3_expired(sqlite3_stmt *stmt);
int sqlite3_aggregate_count(sqlite3_context *ctx);
int sqlite3_global_recover(void);
void sqlite3_thread_cleanup(void);
int sqlite3_memory_alarm(void (*xCallback)(void *, sqlite3_int64, int),
                        void *pArg, sqlite3_int64 iThreshold);
void sqlite3_soft_heap_limit(int n);
int sqlite3_enable_shared_cache(int enable);
int sqlite3_db_release_memory(sqlite3 *db);
void *sqlite3_profile(sqlite3 *db,
                      void (*xProfile)(void *, const char *, sqlite3_uint64),
                      void *pArg);
void *sqlite3_trace(sqlite3 *db,
                    void (*xTrace)(void *, const char *), void *pArg);
int sqlite3_test_control(int op, ...);

#ifdef __cplusplus
}
#endif

#endif /* RUSTY_SQLITE3_H */
