//! Differential tests for the shell-extension functions (base64/base85,
//! SHA-1/SHA-3, decimal, IEEE 754, regexp, zipfile/sqlar and shell helpers).
//!
//! Every deterministic case runs in the reference `sqlite3` CLI and in this
//! engine and compares the observable result (or error message).

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use rusty_sqlite::{
    exec::executor,
    storage::{pager::Pager, record::Value},
};

const SQLITE3: &str = "no rust/sqlite3";

fn oracle_available() -> bool {
    Path::new(SQLITE3).exists()
}

fn error_text(stderr: &str) -> String {
    let Some(line) = stderr.lines().find(|line| !line.trim().is_empty()) else {
        return String::new();
    };
    let line = line.trim();
    for marker in ["argument: ", "near line 1: "] {
        if let Some(position) = line.find(marker) {
            return line[position + marker.len()..].trim().to_owned();
        }
    }
    line.trim_start_matches("error: ").trim().to_owned()
}

fn oracle_sql(db: &Path, sql: &str) -> Result<String, String> {
    let output = Command::new(SQLITE3)
        .arg(db)
        .arg(sql)
        .output()
        .expect("failed to run the reference sqlite3");
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout)
            .trim_end()
            .to_owned())
    } else {
        Err(error_text(&String::from_utf8_lossy(&output.stderr)))
    }
}

fn render(result: &executor::QueryResult) -> String {
    result
        .rows
        .iter()
        .map(|row| {
            row.iter()
                .map(Value::to_cli_string)
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn ours_sql(db: &Path, sql: &str) -> Result<String, String> {
    let mut pager = Pager::open_or_create(db).map_err(|error| error.to_string())?;
    let results = executor::execute_all(&mut pager, sql)
        .map_err(|error| error.to_string().trim().to_owned())?;
    Ok(results
        .iter()
        .map(render)
        .filter(|rendered| !rendered.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
        .trim_end()
        .to_owned())
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-shell-functions-{}-{name}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn check_queries(name: &str, queries: &[&str]) {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = temp_dir(name);
    let mut failures = Vec::new();
    for (index, query) in queries.iter().enumerate() {
        let oracle_db = dir.join(format!("oracle-{index}.db"));
        let ours_db = dir.join(format!("ours-{index}.db"));
        let expected = oracle_sql(&oracle_db, query);
        let actual = ours_sql(&ours_db, query);
        match (actual, expected) {
            (Ok(actual), Ok(expected)) if actual == expected => {}
            (Err(actual), Err(expected)) if actual == expected => {}
            (actual, expected) => failures.push(format!(
                "query: {query}\n  ours:   {actual:?}\n  sqlite: {expected:?}"
            )),
        }
    }
    let _ = fs::remove_dir_all(&dir);
    assert!(
        failures.is_empty(),
        "differential mismatches for {name}:\n{}",
        failures.join("\n\n")
    );
}

const BASE_AND_HASH_QUERIES: &[&str] = &[
    // base64
    "SELECT base64(x'6869'), typeof(base64(x'6869'));",
    "SELECT hex(base64(base64(x'6869')));",
    "SELECT hex(base64('aGk='));",
    "SELECT hex(base64(' aG\\nk= '));",
    "SELECT hex(base64('aGk'));",
    "SELECT hex(base64('aGk*'));",
    "SELECT base64(''), typeof(base64(''));",
    "SELECT base64(x''), typeof(base64(x''));",
    "SELECT hex(base64(x'000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f202122232425262728292a2b2c2d2e2f303132333435363738393a3b3c3d3e3f40414243444546474849'));",
    // base85
    "SELECT base85(x'6869');",
    "SELECT hex(base85(x'6869'));",
    "SELECT hex(base85(base85(x'6869')));",
    "SELECT hex(base85('BM1@E'));",
    "SELECT base85(x''), base85(x'00'), base85(x'0000'), base85(x'000000'), base85(x'00000000');",
    "SELECT hex(base85('!!!!'));",
    "SELECT hex(base85('zzzzz'));",
    "SELECT hex(base85('ab cd ef'));",
    "SELECT is_base85(''), is_base85('   '), is_base85('!'), is_base85('z'), is_base85('{'), is_base85(char(65,0,33));",
    "SELECT is_base85(NULL);",
    "SELECT is_base85('a' || char(11) || 'b');",
    // sha1 / sha1b / sha3
    "SELECT sha1('abc'), sha1(NULL), hex(sha1b('abc')), typeof(sha1b('abc')), length(sha1b('abc'));",
    "SELECT sha1(x'616263'), sha1(123), sha1(1.5), sha1(char(65,0,66));",
    "SELECT hex(sha3('abc')), hex(sha3('abc',224)), hex(sha3('abc',256)), hex(sha3('abc',384)), hex(sha3('abc',512));",
    "SELECT hex(sha3(123)), hex(sha3(1.5)), hex(sha3(x'616263')), hex(sha3(NULL));",
    "SELECT hex(sha3('abc','256')), hex(sha3('abc',256.9));",
    "SELECT hex(sha3(char(65,0,66)));",
    // sha3_agg
    "SELECT hex(sha3_agg(x)) FROM (SELECT 'a' AS x UNION ALL SELECT 2 UNION ALL SELECT NULL);",
    "SELECT hex(sha3_agg(x,512)) FROM (SELECT 'a' AS x UNION ALL SELECT 2);",
    "SELECT hex(sha3_agg(x,123)) FROM (SELECT 'a' AS x UNION ALL SELECT 2);",
    "SELECT quote(sha3_agg(x)) FROM (SELECT x FROM (SELECT 1 AS x) WHERE 0);",
    "SELECT hex(sha3_agg(x)) FROM (SELECT NULL AS x);",
    "SELECT hex(sha3_agg(x)) FROM (SELECT 100.015625 AS x);",
    "SELECT hex(sha3_agg(x)) FROM (SELECT x'010203' AS x);",
    // sha3_query / sha1_query
    "SELECT hex(sha3_query('SELECT 1'));",
    "SELECT hex(sha3_query('SELECT 1; SELECT 2;'));",
    "SELECT hex(sha3_query(''));",
    "SELECT quote(sha3_query(NULL));",
    "SELECT sha1_query('SELECT 1');",
    "SELECT sha1_query('SELECT 1; SELECT 2');",
    "SELECT sha1_query('');",
    "SELECT quote(sha1_query(NULL));",
    "CREATE TABLE t(a); SELECT hex(sha3_query('PRAGMA table_info(t)'));",
    "SELECT hex(sha3_query('SELECT abs(''x'')'));",
];

const ERROR_QUERIES: &[&str] = &[
    "SELECT base64(NULL);",
    "SELECT base64(123);",
    "SELECT base85(NULL);",
    "SELECT base85(1.5);",
    "SELECT is_base85(x'41');",
    "SELECT sha3('abc',123);",
    "SELECT sha3(NULL,123);",
    "SELECT hex(sha3_query('bad'));",
    "SELECT hex(sha3_query('SELECT * FROM nosuch'));",
    "SELECT hex(sha3_query('SELECT 1; bad'));",
    "SELECT hex(sha3_query('INSERT INTO t VALUES(1)'));",
    "SELECT quote(sha1_query('bad'));",
    "SELECT hex(sha3_query('SELECT sha3_query(''SELECT 1'')'));",
    "SELECT sha1_query('SELECT sha1_query(''SELECT 1'')');",
    "SELECT regexp('*','x');",
    "SELECT regexp('(','x');",
    "SELECT regexp('[a','x');",
    "SELECT regexp('a{2,1}','aa');",
    "SELECT regexp('\\q','x');",
    "SELECT match('a','a');",
    "SELECT optimize(1);",
    "SELECT tryeval('FAIL','SELECT bad);');",
    "SELECT zipfile_cds(1);",
    "SELECT zipfile(NULL,x'00');",
    "SELECT zipfile('a',420,0,x'00',1);",
    "SELECT zipfile('a/',420,0,x'00',0);",
    "SELECT name FROM zipfile('nope.zip');",
    "SELECT name FROM zipfile(NULL);",
    "SELECT * FROM zipfile(x'');",
    "SELECT * FROM zipfile(x'0000');",
    "SELECT * FROM zipfile('');",
    "SELECT sqlar_uncompress(x'0102',5);",
    "SELECT edit('foo','false');",
    "SELECT edit(NULL,'cat');",
];

const IEEE_AND_DECIMAL_QUERIES: &[&str] = &[
    // ieee754
    "SELECT ieee754(-0.0), ieee754(0.0), ieee754(2.0), ieee754(45.25), ieee754(2,0), ieee754(181,-2);",
    "SELECT ieee754_mantissa(45.25), ieee754_exponent(45.25), ieee754_mantissa(x'0000000000000000'), ieee754_exponent(x'8000000000000000');",
    "SELECT ieee754(x'3ff0000000000000'), ieee754(x'0000000000000001');",
    "SELECT ieee754(1, 10000), ieee754(-1, 0), ieee754(9007199254740993, 0);",
    "SELECT ieee754_from_blob(x'3ff0000000000000'), hex(ieee754_to_blob(1.0)), hex(ieee754_to_blob(0.0)), hex(ieee754_to_blob(-0.0));",
    "SELECT ieee754_from_blob(x'7ff0000000000000'), ieee754_from_blob(x'7ff8000000000000');",
    "SELECT ieee754_from_int(4607182418800017408), ieee754_to_int(1.0), quote(ieee754_to_int(1)), quote(ieee754_from_int(1.5));",
    "SELECT ieee754_from_int(9218868437227405312), ieee754_from_int(9221120237041090560);",
    "SELECT ieee754_to_int(0.0), ieee754_to_int(1e-320);",
    "SELECT ieee754_inc(0.0,1), ieee754_inc(1.0,1), ieee754_inc(1.0,-1), ieee754_inc(0.0,0);",
    "SELECT ieee754(0, 10001), quote(ieee754(-9223372036854775808, 0));",
    "SELECT quote(ieee754_to_blob('1.0')), quote(ieee754_from_blob('1')), quote(ieee754_from_int(1.5));",
    // decimal
    "SELECT decimal(1.5), decimal(45.25), decimal('00123.4500');",
    "SELECT decimal_exp(1.5), decimal_exp(45.25), decimal_exp(0.0), decimal_exp(1.23456, 3);",
    "SELECT decimal(1.23456,3), decimal(1.23556,3), decimal(999,2), decimal(0.001234,2);",
    "SELECT decimal(''), decimal('.'), decimal('abc'), decimal('-0.00'), decimal('1e3'), decimal('1.23e2'), decimal('1.23e-2');",
    "SELECT decimal(0.0), decimal(-0.0), decimal(1e-300);",
    "SELECT decimal(x'3ff0000000000000'), decimal(x'7ff8000000000000'), quote(decimal(x'0102'));",
    "SELECT decimal(45.25,1), decimal(45.25,2), decimal(45.25,0), decimal(45.25,-1);",
    "SELECT decimal_exp(45.25,1), decimal_exp(45.25,2), decimal_exp(45.25,0), decimal_exp(45.25,-1);",
    "SELECT decimal_exp(0), decimal_exp(0.00123,2), decimal_exp(1000,2);",
    "SELECT decimal_add('1.2','3.45'), decimal_sub('1.2','3.45'), decimal_mul('1.2','3.45'), decimal_cmp('1.2','1.20'), decimal_cmp('1.2','1.3'), decimal_cmp('1.3','1.2');",
    "SELECT decimal_add('-1.2','3.45'), decimal_sub('-1.2','-3.45'), decimal_mul('-1.2','3.45');",
    "SELECT decimal_add('0','0'), decimal_add('999','1'), decimal_sub('1','1'), decimal_sub('0','1');",
    "SELECT decimal_mul('0.1','0.2'), decimal_mul('123456789','987654321');",
    "SELECT decimal_cmp('abc','0'), decimal_cmp('-1','1'), decimal_cmp('-2','-1'), decimal_cmp('2','10');",
    "SELECT decimal_pow2(0), decimal_pow2(10), decimal_pow2(-10), decimal_pow2(31), decimal_pow2(20001), decimal_pow2(-20001);",
    "SELECT decimal_pow2('3'), decimal_pow2(3.0), decimal_pow2(NULL);",
    "SELECT decimal_sum(x) FROM (SELECT '0.1' AS x UNION ALL SELECT '0.2');",
    "SELECT decimal_sum(x) FROM (SELECT '0.1' AS x UNION ALL SELECT '-0.1');",
    "SELECT quote(decimal_sum(x)) FROM (SELECT x FROM (SELECT '1' AS x) WHERE 0);",
    "SELECT quote(decimal_sum(x)) FROM (SELECT NULL AS x UNION ALL SELECT NULL);",
    "SELECT decimal_sum(x) FROM (SELECT 1 AS x UNION ALL SELECT 2.5 UNION ALL SELECT x'3ff0000000000000');",
    "SELECT decimal(NULL), decimal_add(NULL,1), decimal_mul('x','2'), decimal_cmp(NULL,1);",
];

const STRING_AND_HELPER_QUERIES: &[&str] = &[
    // strtod / dtostr / strdup / lsmode / dualrep / expire
    "SELECT strtod(''), strtod('abc'), strtod('  12.5xyz'), strtod('0x10'), strtod('0x1p2'), strtod('inf'), strtod('-Infinity');",
    "SELECT strtod('1e'), strtod('1e+'), strtod('.5'), strtod('1.'), strtod('  -0x1.8p1x'), strtod('1e999'), strtod('-1e999'), strtod('0x'), strtod('nan(1)');",
    "SELECT quote(strtod('nan')), quote(strtod('NaN')), quote(strtod('inf')), quote(strtod('-inf')), quote(strtod(NULL)), typeof(strtod('1'));",
    "SELECT dtostr(0.0), dtostr(-0.0), dtostr(123.456,1), dtostr(123.456,0), dtostr(123.456,-5), dtostr(1e308,2);",
    "SELECT dtostr('12.5abc'), dtostr(x'3132'), dtostr('inf'), dtostr('-inf'), dtostr(NULL);",
    "SELECT dtostr(1.23456789,1), dtostr(1.23456789,2), dtostr(999.99,2), dtostr(0.000123,2), dtostr(-0.0,2), dtostr(1.0,1);",
    "SELECT dtostr('1e400'), dtostr('-1e400'), dtostr('abc'), dtostr(x'3132');",
    "SELECT quote(strdup(NULL)), typeof(strdup(123)), strdup(123), typeof(strdup(x'4142')), hex(strdup(x'4142'));",
    "SELECT length(strdup(char(65,0,66))), hex(strdup(char(65,0,66)));",
    "SELECT quote(strdup('')), quote(strdup(1.0)), quote(strdup(1e100));",
    "SELECT lsmode(420), lsmode(493), lsmode(16877), lsmode(41471), lsmode(0), lsmode(-1), lsmode(4294967295);",
    "SELECT dualrep(NULL), dualrep(1), dualrep(1.0), dualrep('x'), hex(dualrep(x'41'));",
    "SELECT quote(expire(1)), quote(expire('x')), quote(expire(NULL)), quote(expire(1,2));",
    "SELECT usleep(0), usleep(-1), usleep('5abc');",
    // capable
    "SELECT capable('unix'), capable('apndvfs'), capable('memdb'), capable('unix-excl'), capable('unix-dotfile'), capable('unix-none'), capable('unix-namedsem');",
    "SELECT capable('generate_series'), capable('dbstat'), capable('abs'), capable('ABS'), capable('nope'), capable(NULL);",
    "SELECT capable('vtab'), capable('fkey'), capable('load_ext'), capable('unsafe'), capable('unsafe-testing');",
    "SELECT capable('sqlite_dbpage'), capable('tables_used'), capable('json_each');",
    // shell_add_schema / shell_module_schema
    "SELECT shell_add_schema('CREATE TABLE t1(x)','aux','t1');",
    "SELECT shell_add_schema('CREATE TABLE t1(x)',NULL,'t1');",
    "SELECT shell_add_schema('CREATE TABLE t1(x)','temp','t1');",
    "SELECT shell_add_schema('CREATE TABLE t1(x)','my aux','t1');",
    "SELECT shell_add_schema('CREATE TABLE t1(x)','select','t1');",
    "SELECT shell_add_schema('CREATE TABLE t1(x)','virtual','t1');",
    "SELECT shell_add_schema('CREATE UNIQUE INDEX i ON t(x)','aux','i');",
    "SELECT shell_add_schema('CREATE VIEW v AS SELECT 1','aux','v');",
    "SELECT shell_add_schema('SELECT 1','aux','t');",
    "SELECT shell_add_schema(NULL,'aux','t');",
    "SELECT shell_add_schema('CREATE TABLE t1(x); SELECT 2','aux','t1');",
    "CREATE TABLE t(a,b); SELECT shell_module_schema('t');",
    "CREATE TABLE t(a,b); SELECT shell_module_schema('T');",
    "CREATE TABLE t(a,b); SELECT shell_add_schema('CREATE VIEW v AS SELECT 1','main','t');",
    "SELECT quote(shell_module_schema('nope'));",
    // shell_format_schema
    "SELECT shell_format_schema('CREATE TABLE t(a,b)',0);",
    "SELECT shell_format_schema('CREATE TABLE  t ( a , b )',1);",
    "SELECT shell_format_schema('CREATE VIEW v AS SELECT 1',1);",
    "SELECT shell_format_schema('CREATE TRIGGER tr AFTER INSERT ON t BEGIN SELECT 1; END',1);",
    "SELECT shell_format_schema('  CREATE TABLE t(a)',1);",
    "SELECT shell_format_schema('CREATE TABLE t(a, b, c, d, e, f, g, h, i, j, k, l, m, n, o, p, q, r, s, t, u, v, w, x, y, z)',1);",
    "SELECT shell_format_schema('CREATE INDEX i ON t(a,b) WHERE a=1 AND b=2 AND c=3',1);",
    "SELECT shell_format_schema('',1);",
    "SELECT shell_format_schema(NULL,1);",
    // shell_complete_sql
    "SELECT shell_complete_sql('SELECT 1');",
    "SELECT shell_complete_sql('SELECT 1',1);",
    "SELECT shell_complete_sql('SELECT (1',1);",
    "SELECT shell_complete_sql('SELECT ''abc',1);",
    "SELECT shell_complete_sql('SELECT \"abc',1);",
    "SELECT shell_complete_sql('SELECT [abc',1);",
    "SELECT shell_complete_sql('SELECT /* abc',1);",
    "SELECT shell_complete_sql('SELECT -- abc',1);",
    "SELECT shell_complete_sql('CREATE TRIGGER x BEGIN SELECT 1;',1);",
    "SELECT shell_complete_sql('SELECT 1; SELECT 2',8);",
    "SELECT shell_complete_sql('SELECT 1; SELECT 2',9);",
    "SELECT shell_complete_sql('SELECT 1; SELECT 2',0);",
    "SELECT shell_complete_sql('SELECT 1; SELECT 2',1);",
    "SELECT shell_complete_sql('SELECT 1; SELECT 2',2);",
    "SELECT shell_complete_sql('SELECT 1; SELECT 2',3);",
    "SELECT quote(shell_complete_sql(NULL));",
    "SELECT shell_complete_sql('',1);",
    // regexp / regexpi
    "SELECT regexp('^a','abc'), regexp('^a$','a'), regexp('a{2,3}','xaaay'), regexp('a{2,3}','xa'), regexp('(ab)+','xabab'), regexp('[a-z]+','123x'), regexp('[^a-z]','abc'), regexp('a|b','zzb'), regexpi('ABC','xxabc');",
    "SELECT regexp(NULL,'x'), regexp('a',NULL), regexp(123,'123'), regexp('a',123);",
    "SELECT regexp('a{2,4}','aa'), regexp('a{2,4}','aaaaa'), regexp('a{2,}','aaaaa'), regexp('a{0,2}','b');",
    "SELECT regexp('(a|b)+c','xxabbac'), regexp('(ab)?c','c'), regexp('(ab)?c','abc');",
    "SELECT regexp('[a-zA-Z0-9_]+','!!abc123!!'), regexp('[^0-9]+','123abc');",
    "SELECT regexp('\\w+','!!_),'), regexp('\\d+','a1b'), regexp('\\s+','a b'), regexp('\\D+','1a'), regexp('\\W+','a!'), regexp('\\S+','  a');",
    "SELECT regexp('\\bword\\b','a word b'), regexp('\\bword\\b','sword');",
    "SELECT regexp('a\\.b','axb'), regexp('a\\.b','a.b');",
    "SELECT regexp('\\u0041','A'), regexp('\\x41','A');",
    "SELECT regexp('a\\-b','a-b'), regexp('a\\-b','axb');",
    "SELECT regexp('a+$','baaa'), regexp('^a+','aaab'), regexp('^$',''), regexp('^$','a');",
    "SELECT regexp('', 'abc'), regexp('a',''), regexp('','');",
    "SELECT regexp('a*','bbb'), regexp('.*',''), regexp('.+','a');",
    "SELECT regexp('a|b|c','zzc');",
    // tryeval
    "SELECT tryeval('SELECT 1+1');",
    "SELECT tryeval('SELECT NULL UNION ALL SELECT 98');",
    "SELECT tryeval('SELECT 1 WHERE 0','SELECT 7');",
    "SELECT tryeval('SELECT 1','FAIL','SELECT 2');",
    "SELECT tryeval('FAIL','SELECT 1');",
    "SELECT tryeval('SELECT 1; SELECT 2');",
    "SELECT tryeval('SELECT 1; bad');",
    "SELECT quote(tryeval('SELECT NULL'));",
    "SELECT quote(tryeval());",
    // arrow operators and functions
    "SELECT '{\"a\":1}' -> '$.a', '{\"a\":1}' ->> '$.a', \"->\"('{\"a\":1}','$.a'), \"->>\"('{\"a\":1}','$.a');",
    // sqlar / zipfile exact cases
    "SELECT sqlar_compress('abc');",
    "SELECT hex(sqlar_compress(zeroblob(100)));",
    "SELECT hex(sqlar_compress(zeroblob(1000)));",
    "SELECT hex(zipfile('a.txt',420,0,zeroblob(100),8));",
    "SELECT typeof(sqlar_compress('abc'));",
    "SELECT hex(sqlar_compress(x'01020304'));",
    "SELECT hex(sqlar_compress(x'68656c6c6f'));",
    "SELECT hex(sqlar_uncompress(x'789C6360A03D000000640001',100));",
    "SELECT hex(sqlar_uncompress(x'0102',0));",
    "SELECT hex(sqlar_uncompress(x'0102',2));",
    "SELECT quote(sqlar_uncompress(x'0102',-1));",
    "SELECT hex(zipfile('a.txt',420,0,x'6869',0));",
    "SELECT hex(zipfile('a.txt',420,0,x'6869',8));",
    "SELECT hex(zipfile('dir',NULL));",
    "SELECT hex(zipfile('a.txt',420,0,x'6869',0)) FROM (SELECT 1 UNION ALL SELECT 2);",
    "SELECT quote(zipfile('a.txt',420,0,x'6869',0)) FROM (SELECT 1 WHERE 0);",
    "SELECT hex(zipfile('a.txt','-rw-r--r--',0,x'6869',0));",
    "SELECT name, mode, mtime, sz, hex(rawdata), hex(data), method FROM zipfile((SELECT zipfile('a.txt',420,1500000000,x'6869',0)));",
    "SELECT name, mode, mtime, sz, hex(data), method FROM zipfile((SELECT zipfile('a.txt',420,1500000000,zeroblob(100),8)));",
    "SELECT name, mode, mtime, sz, hex(data), method FROM zipfile((SELECT zipfile('dir',NULL,1500000000)));",
    "SELECT name, mode, mtime, sz, hex(data), method FROM zipfile((SELECT zipfile('empty.txt',420,1500000000,x'',0)));",
    "SELECT name, sz FROM zipfile((SELECT zipfile('a.txt',420,1500000000,x'6869',0) UNION ALL SELECT zipfile('b.txt',420,1500000000,x'6279',0)));",
    "SELECT 'zipfile' IN (SELECT name FROM pragma_module_list);",
    "SELECT name FROM pragma_module_list WHERE name='zipfile';",
    // file I/O
    "SELECT length(readfile('src/cli/testdata/dynamic.zlib'));",
    "SELECT substr(hex(readfile('src/cli/testdata/dynamic.zlib')),1,8);",
    "SELECT quote(readfile('/nonexistent/xyz'));",
    "SELECT quote(readfile(NULL));",
    "SELECT quote(readfile(''));",
    "SELECT quote(realpath('.'));",
    "SELECT quote(realpath('src/cli/testdata'));",
    "SELECT quote(realpath('no/such/path'));",
    "SELECT quote(realpath('/nonexistent/xyz'));",
    "SELECT quote(realpath('/tmp/./x/../y'));",
    "SELECT quote(realpath('/tmp/nonexistent/../x'));",
    "SELECT quote(realpath('/tmp/../tmp'));",
    "SELECT quote(realpath(''));",
    "SELECT quote(realpath(NULL));",
    "SELECT quote(realpath(123));",
    // diskused special cases
    "SELECT diskused(NULL);",
    "SELECT diskused('main');",
    "SELECT diskused('MAIN');",
    "SELECT diskused('temp');",
    "SELECT diskused('TEMP');",
    "SELECT diskused('nope');",
    "SELECT diskused('');",
    "SELECT diskused(1);",
];

#[test]
fn base64_and_hash_functions_match_reference() {
    check_queries("hashes", BASE_AND_HASH_QUERIES);
}

#[test]
fn ieee754_and_decimal_functions_match_reference() {
    check_queries("decimal", IEEE_AND_DECIMAL_QUERIES);
}

#[test]
fn shell_helper_functions_match_reference() {
    rusty_sqlite::set_host_functions_enabled(true);
    check_queries("helpers", STRING_AND_HELPER_QUERIES);
}

#[test]
fn shell_function_errors_match_reference() {
    rusty_sqlite::set_host_functions_enabled(true);
    check_queries("errors", ERROR_QUERIES);
}

#[test]
fn edit_function_matches_reference() {
    rusty_sqlite::set_host_functions_enabled(true);
    check_queries(
        "edit",
        &[
            "SELECT edit('foo','sed -i s/foo/bar/');",
            "SELECT typeof(edit(x'666f6f','sed -i s/foo/bar/')), hex(edit(x'666f6f','sed -i s/foo/bar/'));",
            "SELECT edit('foo','true');",
            "SELECT edit('a' || char(13) || char(10) || 'b','sed -i s/a/c/');",
        ],
    );
}

fn run_binary(binary: &str, db: &str, sql: &str) -> (bool, String, String) {
    let output = Command::new(binary)
        .arg(db)
        .arg(sql)
        .output()
        .expect("failed to run sqlite binary");
    (
        output.status.success(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

#[test]
fn prompt_functions_match_reference_in_memory() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let ours_binary = env!("CARGO_BIN_EXE_rusty-sqlite");
    let queries = [
        "SELECT shell_prompt_test('/A-/v /f-> ');",
        "SELECT shell_prompt_test('/A-/v /f-> ','','/tmp/foo.db');",
        "SELECT shell_prompt_test('/A-/v /f-> ',NULL,'/tmp/foo.db');",
        "SELECT hex(shell_prompt_test(NULL));",
        "SELECT hex(shell_prompt_test(NULL,'x'));",
        "SELECT hex(shell_prompt_test('/B/C-> ','SELECT 1'));",
        "SELECT hex(shell_prompt_test('/e[1mX/e[0m'));",
        "SELECT hex(shell_prompt_test('/e[1mX/e[0m','',NULL,1));",
        "SELECT hex(shell_prompt_test('/e[1mX/e[0m','',NULL,2));",
        "SELECT shell_prompt_test('/xT/xF');",
        "SELECT shell_prompt_test('/mT/mF');",
        "SELECT shell_prompt_test('/q');",
        "SELECT shell_prompt_test('abc');",
        "SELECT shell_prompt_test(NULL);",
    ];
    for query in queries {
        let (oracle_ok, oracle_out, oracle_err) = run_binary(SQLITE3, ":memory:", query);
        let (ours_ok, ours_out, ours_err) = run_binary(ours_binary, ":memory:", query);
        assert_eq!(oracle_ok, ours_ok, "exit status differs for {query}");
        assert_eq!(oracle_out, ours_out, "stdout differs for {query}");
        if !oracle_ok {
            assert_eq!(
                error_text(&oracle_err),
                error_text(&ours_err),
                "stderr differs for {query}"
            );
        }
    }
}

#[test]
fn shell_putsnl_matches_reference() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let ours_binary = env!("CARGO_BIN_EXE_rusty-sqlite");
    for query in [
        "SELECT shell_putsnl('hello');",
        "SELECT shell_putsnl(NULL);",
        "SELECT typeof(shell_putsnl(123)), shell_putsnl(123);",
        "SELECT hex(shell_putsnl(char(65,0,66)));",
    ] {
        let (oracle_ok, oracle_out, _) = run_binary(SQLITE3, ":memory:", query);
        let (ours_ok, ours_out, _) = run_binary(ours_binary, ":memory:", query);
        assert_eq!(oracle_ok, ours_ok, "exit status differs for {query}");
        assert_eq!(oracle_out, ours_out, "stdout differs for {query}");
    }
}

#[test]
fn stmtrand_sequences_match_reference() {
    check_queries(
        "stmtrand",
        &[
            "SELECT stmtrand();",
            "SELECT stmtrand(123);",
            "SELECT stmtrand(123), stmtrand(123);",
            "SELECT stmtrand(123), stmtrand(456);",
            "WITH RECURSIVE c(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM c WHERE x<5) SELECT x, stmtrand(123) FROM c;",
            "WITH RECURSIVE c(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM c WHERE x<5) SELECT x, stmtrand(123), stmtrand(123) FROM c;",
            "SELECT stmtrand(123); SELECT stmtrand(123);",
            "SELECT stmtrand(123), stmtrand(123); SELECT stmtrand(123);",
        ],
    );
}

#[test]
fn shell_temp_filename_has_the_reference_shape() {
    let dir = temp_dir("temp-filename");
    let db = dir.join("db.sqlite");
    let first = ours_sql(&db, "SELECT shell_temp_filename('sql');").unwrap();
    let second = ours_sql(&db, "SELECT shell_temp_filename('sql');").unwrap();
    let empty_suffix = ours_sql(&db, "SELECT shell_temp_filename(NULL);").unwrap();
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_owned());
    let prefix = format!("{home}/temp-");
    for value in [&first, &second, &empty_suffix] {
        assert!(value.starts_with(&prefix), "unexpected prefix: {value}");
    }
    assert_ne!(first, second);
    let random_part = first
        .strip_prefix(&prefix)
        .unwrap()
        .strip_suffix(".sql")
        .unwrap();
    assert_eq!(random_part.len(), 31);
    assert!(
        random_part
            .bytes()
            .all(|byte: u8| byte.is_ascii_digit() || byte.is_ascii_lowercase())
    );
    assert!(empty_suffix.ends_with('.'));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn sqlar_compress_round_trips_through_the_oracle() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = temp_dir("sqlar-roundtrip");
    let oracle_db = dir.join("oracle.db");
    let ours_db = dir.join("ours.db");
    let oracle_compressed =
        oracle_sql(&oracle_db, "SELECT hex(sqlar_compress(zeroblob(100)));").unwrap();
    let our_compressed = ours_sql(&ours_db, "SELECT hex(sqlar_compress(zeroblob(100)));").unwrap();
    assert!(our_compressed.len() < 200, "data did not compress");
    let zeros = "00".repeat(100);
    assert_eq!(
        ours_sql(
            &ours_db,
            &format!("SELECT hex(sqlar_uncompress(X'{oracle_compressed}',100));")
        )
        .unwrap(),
        zeros
    );
    assert_eq!(
        oracle_sql(
            &oracle_db,
            &format!("SELECT hex(sqlar_uncompress(X'{our_compressed}',100));")
        )
        .unwrap(),
        zeros
    );
    // The compressed blob can also be expanded with a larger size bound.
    assert_eq!(
        ours_sql(
            &ours_db,
            &format!("SELECT hex(sqlar_uncompress(X'{oracle_compressed}',200));")
        )
        .unwrap(),
        zeros
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn writefile_and_readfile_match_reference() {
    rusty_sqlite::set_host_functions_enabled(true);
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = temp_dir("writefile");
    let oracle_db = dir.join("oracle.db");
    let ours_db = dir.join("ours.db");
    let file = dir.join("out.txt");
    let nested = dir.join("nested/deeper/out.bin");
    let link = dir.join("link");
    let quoted_file = file.display().to_string().replace('\'', "''");
    let quoted_nested = nested.display().to_string().replace('\'', "''");
    let quoted_link = link.display().to_string().replace('\'', "''");
    let statements: Vec<String> = vec![
        format!("SELECT writefile('{quoted_file}','abc');"),
        format!("SELECT hex(readfile('{quoted_file}'));"),
        format!("SELECT writefile('{quoted_file}','abcdef',420);"),
        format!("SELECT hex(readfile('{quoted_file}'));"),
        format!("SELECT writefile('{quoted_nested}',x'0001ff');"),
        format!("SELECT hex(readfile('{quoted_nested}'));"),
        format!("SELECT quote(writefile('{quoted_link}','{quoted_file}',41471));"),
        format!("SELECT hex(readfile('{quoted_link}'));"),
        format!("SELECT quote(writefile('{quoted_file}/bad','x'));"),
        "SELECT quote(writefile(NULL,'x'));".to_owned(),
    ];
    for statement in &statements {
        // Restore the starting tree for each engine by using distinct paths is
        // unnecessary here: every statement overwrites the same files.
        let expected = oracle_sql(&oracle_db, statement);
        let actual = ours_sql(&ours_db, statement);
        match (actual, expected) {
            (Ok(actual), Ok(expected)) if actual == expected => {}
            (Err(actual), Err(expected)) if actual == expected => {}
            (actual, expected) => panic!(
                "writefile mismatch for {statement}\n  ours: {actual:?}\n  sqlite: {expected:?}"
            ),
        }
    }
    assert_eq!(fs::read(&file).unwrap(), b"abcdef");
    assert_eq!(fs::read(&nested).unwrap(), [0, 1, 0xff]);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn zipfile_virtual_table_reads_a_file() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = temp_dir("zipfile-vtab");
    let oracle_db = dir.join("oracle.db");
    let ours_db = dir.join("ours.db");
    let archive_path = dir.join("archive.zip");
    let hex = oracle_sql(
        &oracle_db,
        "SELECT hex(zipfile('a.txt',420,1500000000,x'6869',0));",
    )
    .unwrap();
    let bytes: Vec<u8> = (0..hex.len())
        .step_by(2)
        .map(|index| u8::from_str_radix(&hex[index..index + 2], 16).unwrap())
        .collect();
    fs::write(&archive_path, bytes).unwrap();
    let path = archive_path.display().to_string().replace('\'', "''");
    let script = format!(
        "CREATE VIRTUAL TABLE z USING zipfile('{path}');         SELECT name, mode, mtime, sz, hex(rawdata), hex(data), method FROM z;         DROP TABLE z;"
    );
    let expected = oracle_sql(&oracle_db, &script).unwrap();
    let actual = ours_sql(&ours_db, &script).unwrap();
    assert_eq!(actual, expected);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn diskused_report_matches_reference_on_a_non_database_file() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = temp_dir("diskused");
    let source = dir.join("source.db");
    let create = "CREATE TABLE t(a INTEGER PRIMARY KEY, b TEXT);\
         INSERT INTO t VALUES(1,'hello'),(2,'world');\
         CREATE INDEX t_b ON t(b);\
         CREATE TABLE u(x, y); \
         INSERT INTO u VALUES(1,2.5);";
    oracle_sql(&source, create).unwrap();
    let ours_db = dir.join("ours.db");
    fs::copy(&source, &ours_db).unwrap();
    for query in [
        "SELECT diskused('main');",
        "SELECT length(diskused('main'));",
        "SELECT substr(diskused('main'),1,200);",
    ] {
        let expected = oracle_sql(&source, query).unwrap();
        let actual = ours_sql(&ours_db, query).unwrap();
        assert_eq!(actual, expected, "diskused differs for {query}");
    }
    let _ = fs::remove_dir_all(&dir);
}
