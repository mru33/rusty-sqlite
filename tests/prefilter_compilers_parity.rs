//! Parity checks for the shared raw-record prefilter compilation rules.
//!
//! The scalar scan compiler (`from.rs::compile_scan_prefilter`) and the vector
//! compiler (`Filter::prefilter`) both build their terms through the helpers in
//! `exec::vector::prefilter`. These tests pin the shared LIKE/affinity rules
//! through the public vector API and verify that scalar and vector query
//! execution agree for the same predicates.

use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

use rusty_sqlite::{
    exec::vector::{
        ColumnLayout,
        filter::Filter,
        prefilter::{RawPredicate, RecordPrefilter},
    },
    sql::{
        ast::{BinaryOp, Expr, Statement},
        parser,
    },
    storage::record::{Affinity, Collation},
};

const OURS: &str = env!("CARGO_BIN_EXE_rusty-sqlite");
const TEMP_ROOT: &str = "/tmp/opencode";

fn layout() -> ColumnLayout {
    ColumnLayout {
        table: "t".to_owned(),
        columns: ["v", "s", "r", "b", "n"]
            .iter()
            .map(|name| (*name).to_owned())
            .collect(),
        collations: vec![Collation::Binary; 5],
        affinities: vec![
            Affinity::Integer,
            Affinity::Text,
            Affinity::Real,
            Affinity::Blob,
            Affinity::Numeric,
        ],
        has_rowid: true,
    }
}

fn parse_filter(sql: &str) -> Expr {
    let statement = parser::parse_statement(&format!("SELECT * FROM t WHERE {sql}"))
        .unwrap_or_else(|error| panic!("failed to parse `{sql}`: {error:?}"));
    let Statement::Select(select) = statement else {
        panic!("expected SELECT for `{sql}`");
    };
    select
        .filter
        .unwrap_or_else(|| panic!("expected WHERE for `{sql}`"))
}

fn prefilter_for(sql: &str) -> Option<RecordPrefilter> {
    let layout = layout();
    Filter::compile(&parse_filter(sql), &layout).prefilter(&layout)
}

fn expected(predicates: &[RawPredicate]) -> Option<RecordPrefilter> {
    RecordPrefilter::compile(predicates)
}

#[test]
fn filter_prefilter_uses_shared_like_and_affinity_classification() {
    assert_eq!(
        prefilter_for("s LIKE 'abc'"),
        expected(&[RawPredicate::LikeExact {
            column: 1,
            literal: b"abc".to_vec(),
        }])
    );
    assert_eq!(
        prefilter_for("s LIKE 'abc%'"),
        expected(&[RawPredicate::LikePrefix {
            column: 1,
            prefix: b"abc".to_vec(),
        }])
    );
    assert_eq!(
        prefilter_for("s LIKE 'abc%%'"),
        expected(&[RawPredicate::LikePrefix {
            column: 1,
            prefix: b"abc".to_vec(),
        }])
    );
    // An all-wildcard pattern has an empty literal prefix.
    assert_eq!(
        prefilter_for("s LIKE '%'"),
        expected(&[RawPredicate::LikePrefix {
            column: 1,
            prefix: Vec::new(),
        }])
    );
    assert_eq!(
        prefilter_for("s LIKE '%%'"),
        expected(&[RawPredicate::LikePrefix {
            column: 1,
            prefix: Vec::new(),
        }])
    );
    assert_eq!(
        prefilter_for("s LIKE ''"),
        expected(&[RawPredicate::LikeExact {
            column: 1,
            literal: Vec::new(),
        }])
    );
    assert_eq!(
        prefilter_for("v = -1"),
        expected(&[RawPredicate::CompareInt {
            column: 0,
            op: BinaryOp::Eq,
            constant: -1,
            reversed: false,
        }])
    );
    assert_eq!(
        prefilter_for("7 < v"),
        expected(&[RawPredicate::CompareInt {
            column: 0,
            op: BinaryOp::Lt,
            constant: 7,
            reversed: true,
        }])
    );
    assert_eq!(
        prefilter_for("v BETWEEN 1 AND 2 AND s LIKE 'a%'"),
        expected(&[
            RawPredicate::BetweenInt {
                column: 0,
                low: 1,
                high: 2,
                not: false,
            },
            RawPredicate::LikePrefix {
                column: 1,
                prefix: b"a".to_vec(),
            },
        ])
    );

    for sql in [
        "s LIKE 'a_c'",
        "s LIKE '%a'",
        "s LIKE 'a%c'",
        "s LIKE 'é'",
        "s LIKE 'a\0b'",
        "s LIKE 'a%' ESCAPE '!'",
        "s LIKE 'a%' ESCAPE NULL",
        "s LIKE NULL",
        "s LIKE 42",
        "s = 7",
        "s BETWEEN 1 AND 2",
        "r LIKE 'a%'",
        "r = 7",
        "r BETWEEN 1 AND 2",
        "v = 7 AND s = 'abc'",
        "v = 7 AND s LIKE 'a_c'",
        "v = 7 AND s LIKE 'a%' ESCAPE '!'",
    ] {
        assert!(
            prefilter_for(sql).is_none(),
            "expected no prefilter for `{sql}`"
        );
    }
}

fn run_cli(db: &Path, sql: &str, vector: Option<&str>) -> Output {
    let mut command = Command::new(OURS);
    command.arg(db).arg(sql);
    match vector {
        Some(value) => {
            command.env("RUSTY_VECTOR", value);
        }
        None => {
            command.env_remove("RUSTY_VECTOR");
        }
    }
    command
        .output()
        .unwrap_or_else(|error| panic!("failed to run CLI: {error}"))
}

struct TempDb {
    dir: PathBuf,
    db: PathBuf,
}

impl Drop for TempDb {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn fixture(name: &str) -> TempDb {
    let dir = Path::new(TEMP_ROOT).join(format!(
        "rusty-sqlite-prefilter-compilers-parity-{name}-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("failed to create temp dir");
    let db = dir.join("fixture.db");
    let setup = "CREATE TABLE t(v INTEGER, s TEXT, r REAL, b BLOB, n NUMERIC);\
        INSERT INTO t VALUES \
        (1, 'abc', 1.0, x'01', 1), \
        (2, 'ABC', 2.0, x'02', 2), \
        (3, 'abc tail', 3.0, x'03', 3), \
        (4, 'zzz', 4.5, x'04', 4), \
        (5, NULL, NULL, NULL, NULL), \
        (NULL, 'row 1', 1.5, x'05', '1');";
    let output = run_cli(&db, setup, None);
    assert!(
        output.status.success(),
        "fixture setup failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    TempDb { dir, db }
}

#[test]
fn scalar_and_vector_prefilter_modes_agree_on_query_results() {
    let temp = fixture("modes");
    let queries = [
        "SELECT v, s FROM t WHERE v = 1 ORDER BY v;",
        "SELECT v, s FROM t WHERE v BETWEEN 1 AND 3 ORDER BY v;",
        "SELECT v, s FROM t WHERE v NOT BETWEEN 1 AND 3 ORDER BY v;",
        "SELECT v, s FROM t WHERE 2 < v ORDER BY v;",
        "SELECT v, s FROM t WHERE s LIKE 'abc%' ORDER BY v;",
        "SELECT v, s FROM t WHERE s LIKE 'abc' ORDER BY v;",
        "SELECT v, s FROM t WHERE s LIKE '%' ORDER BY v;",
        "SELECT v, s FROM t WHERE s = 1 ORDER BY v;",
        "SELECT v, s FROM t WHERE r = 1 ORDER BY v;",
        "SELECT v, s FROM t WHERE v = 1 AND s LIKE 'a%' ORDER BY v;",
        "SELECT v, s FROM t WHERE v = 1 OR s LIKE 'a%' ORDER BY v;",
        "SELECT v, s FROM t WHERE s LIKE 'a_c' ORDER BY v;",
        "SELECT v, s FROM t WHERE v = 1 AND s LIKE 'a%' ESCAPE '!' ORDER BY v;",
        "SELECT v, s FROM t WHERE v + 1 > 2 ORDER BY v;",
        "SELECT v, s FROM t WHERE rowid = 1 ORDER BY v;",
    ];
    for query in queries {
        let scalar = run_cli(&temp.db, query, Some("off"));
        let vector = run_cli(&temp.db, query, None);
        assert!(
            scalar.status.success(),
            "scalar mode failed for `{query}`: {}",
            String::from_utf8_lossy(&scalar.stderr)
        );
        assert!(
            vector.status.success(),
            "vector mode failed for `{query}`: {}",
            String::from_utf8_lossy(&vector.stderr)
        );
        assert_eq!(
            scalar.stdout, vector.stdout,
            "scalar/vector output mismatch for `{query}`"
        );
        assert_eq!(
            scalar.stderr, vector.stderr,
            "scalar/vector stderr mismatch for `{query}`"
        );
    }
}
