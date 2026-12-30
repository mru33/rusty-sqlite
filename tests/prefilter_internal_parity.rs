//! Integration parity tests for the raw-record prefilter (`Filter::prefilter`
//! and `RecordPrefilter`) against the full vector `Filter` over a generated
//! corpus of records.
//!
//! The prefilter is only allowed to reject a row when the full filter is
//! definitely not `TRUE`: it must never reject a row the full filter keeps.
//! On rows whose stored values match the storage classes assumed by the
//! compiled kernels (integers in integer columns, text in text columns) the
//! prefilter agrees with the full filter exactly.

use rusty_sqlite::{
    exec::{
        batch::Batch,
        vector::{
            ColumnLayout,
            filter::Filter,
            prefilter::{RawPredicate, RawTerm, RecordPrefilter},
        },
    },
    sql::{
        ast::{BinaryOp, Expr, Statement},
        parser,
    },
    storage::{
        pager::TextEncoding,
        record::{Affinity, Collation, Value, encode, encode_with, raw_field},
    },
};

fn text(value: &str) -> Value {
    Value::Text(value.to_owned())
}

fn blob(value: &[u8]) -> Value {
    Value::Blob(value.to_vec())
}

/// A layout with direct stored columns covering every affinity relevant to
/// the prefilter:
/// - `v`: INTEGER (safe for integer comparisons, `BETWEEN` and `LIKE`)
/// - `s`: TEXT (safe for `LIKE`, not prefilterable for integer comparisons)
/// - `r`: REAL (not prefilterable for any term)
/// - `b`: BLOB (safe for integer comparisons, `BETWEEN` and `LIKE`)
/// - `n`: NUMERIC (safe for integer comparisons, `BETWEEN` and `LIKE`)
fn direct_layout() -> ColumnLayout {
    ColumnLayout {
        table: "t".to_owned(),
        columns: vec![
            "v".to_owned(),
            "s".to_owned(),
            "r".to_owned(),
            "b".to_owned(),
            "n".to_owned(),
        ],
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
        .unwrap_or_else(|error| panic!("failed to parse filter `{sql}`: {error:?}"));
    let Statement::Select(select) = statement else {
        panic!("expected SELECT for `{sql}`");
    };
    select
        .filter
        .unwrap_or_else(|| panic!("expected WHERE clause for `{sql}`"))
}

fn prefilter_for(sql: &str, layout: &ColumnLayout) -> Option<RecordPrefilter> {
    Filter::compile(&parse_filter(sql), layout).prefilter(layout)
}

fn filter_keeps(filter: &Filter, layout: &ColumnLayout, row: &[Value]) -> bool {
    let batch = Batch::from_rows(std::slice::from_ref(&row.to_vec()));
    let kept = filter
        .apply(&batch, layout)
        .unwrap_or_else(|error| panic!("Filter::apply failed on row {row:?}: {error:?}"));
    assert!(
        kept.len() <= 1,
        "one-row batch produced {} rows",
        kept.len()
    );
    kept.len() == 1
}

/// The safe subset exercised against the corpus: integer comparisons,
/// integer `BETWEEN`/`NOT BETWEEN`, ASCII `LIKE` prefix/exact matchers and
/// conjunctions of those terms.
fn safe_queries() -> Vec<&'static str> {
    vec![
        "v BETWEEN 10 AND 20",
        "v NOT BETWEEN 10 AND 20",
        "v > 5 AND v < 15",
        "v >= 5 AND v <= 15",
        "1 < v",
        "1 < v AND v < 15",
        "v = 7",
        "v <> 7",
        "v = 0",
        "v = 1",
        "v = -1",
        "v = 127",
        "v = -128",
        "v = 32767",
        "v = -32768",
        "v = 8388607",
        "v = -8388608",
        "v = 2147483647",
        "v = -2147483648",
        "v = 9223372036854775807",
        "s LIKE 'row 1%'",
        "s LIKE 'row 1%%'",
        "s LIKE 'Alpha%'",
        "s LIKE 'abc'",
        "s LIKE 'ABC'",
        "v = 7 AND s LIKE 'Alpha%'",
        "v BETWEEN 10 AND 20 AND s LIKE 'row 1%'",
        "v = 7 AND s LIKE 'alpha' AND v >= 0",
        "n = 7",
        "n BETWEEN 10 AND 20",
        "n LIKE 'row 1%'",
        "b = 7",
        "b BETWEEN 0 AND 100",
        "b LIKE 'abc'",
        "t.v = 7 AND t.s LIKE 'Alpha%'",
        "T.v = 7",
        "v = 7 AND TRUE",
        "TRUE",
        "(v = 7)",
    ]
}

/// Generated rows mixing all five storage classes, extra columns, missing
/// trailing fields, NULLs, embedded NULs, non-ASCII text and every integer
/// serial-width boundary.
fn parity_rows_a() -> Vec<Vec<Value>> {
    vec![
        vec![
            Value::Integer(7),
            text("Alpha"),
            Value::Real(1.5),
            blob(b"abc"),
            Value::Integer(7),
        ],
        vec![
            Value::Integer(10),
            text("alpha"),
            Value::Real(10.0),
            blob(b""),
            text("10"),
        ],
        vec![
            Value::Integer(20),
            text("AlphaBeta"),
            Value::Real(20.5),
            blob(b"\x00\x01"),
            Value::Null,
        ],
        vec![
            Value::Integer(21),
            text("Beta"),
            Value::Real(21.0),
            blob(b"row 1"),
            Value::Real(21.0),
        ],
        vec![
            Value::Integer(9),
            text("row 1"),
            Value::Real(9.0),
            blob(b"abc"),
            text("abc"),
        ],
        vec![
            Value::Integer(11),
            text("row 10"),
            Value::Real(11.0),
            blob(b"xyz"),
            Value::Integer(11),
        ],
        vec![
            Value::Integer(15),
            text("ROW 1!"),
            Value::Real(15.0),
            blob(b"abc"),
            Value::Null,
        ],
        vec![
            Value::Integer(6),
            text("row 2"),
            Value::Real(6.0),
            blob(b"123"),
            Value::Integer(6),
        ],
    ]
}

fn parity_rows_b() -> Vec<Vec<Value>> {
    vec![
        vec![
            Value::Integer(5),
            text("abc"),
            Value::Real(5.0),
            blob(b""),
            Value::Integer(5),
        ],
        vec![
            Value::Integer(14),
            text("ABC"),
            Value::Real(14.0),
            blob(b"abc"),
            Value::Integer(14),
        ],
        vec![
            Value::Integer(0),
            text("abc\0tail"),
            Value::Real(0.0),
            blob(b"\xff"),
            Value::Integer(0),
        ],
        vec![
            Value::Integer(-1),
            text(""),
            Value::Real(-1.0),
            blob(b""),
            Value::Integer(-1),
        ],
        vec![
            Value::Integer(127),
            text("é"),
            Value::Real(f64::MAX),
            blob("é".as_bytes()),
            text("é"),
        ],
        vec![
            Value::Integer(-128),
            text("row 1\0tail"),
            Value::Real(-0.5),
            blob(b""),
            Value::Integer(-128),
        ],
        vec![
            Value::Integer(32767),
            text("Abc"),
            Value::Real(32767.0),
            blob(b"abc"),
            Value::Integer(32767),
        ],
        vec![
            Value::Integer(-32768),
            text("ABcd"),
            Value::Real(-32768.0),
            blob(b""),
            Value::Integer(-32768),
        ],
        vec![
            Value::Integer(8_388_607),
            text("abc "),
            Value::Real(1e300),
            blob(b"abc"),
            Value::Integer(8_388_607),
        ],
    ]
}

fn parity_rows_c() -> Vec<Vec<Value>> {
    vec![
        vec![
            Value::Integer(-8_388_608),
            text(" row 1"),
            Value::Real(-1e300),
            blob(b""),
            Value::Integer(-8_388_608),
        ],
        vec![
            Value::Integer(i64::MAX),
            text("Alpha"),
            Value::Real(1.0),
            blob(b""),
            Value::Integer(i64::MAX),
        ],
        vec![
            Value::Integer(i64::MIN),
            text("Beta"),
            Value::Real(2.0),
            blob(b""),
            Value::Integer(i64::MIN),
        ],
        vec![
            Value::Null,
            text("Alpha"),
            Value::Real(3.0),
            blob(b""),
            Value::Null,
        ],
        vec![
            Value::Null,
            Value::Null,
            Value::Null,
            Value::Null,
            Value::Null,
        ],
        vec![
            Value::Integer(7),
            Value::Null,
            Value::Real(7.0),
            blob(b"abc"),
            Value::Integer(7),
        ],
        vec![
            Value::Integer(7),
            text("alpha"),
            Value::Null,
            Value::Null,
            Value::Integer(7),
        ],
        // Non-integer storage class in an INTEGER-affinity column.
        vec![
            text("7"),
            text("Alpha"),
            Value::Real(7.0),
            blob(b"7"),
            text("7"),
        ],
        vec![
            text("abc"),
            text("Alpha"),
            Value::Real(7.0),
            blob(b"abc"),
            blob(b"blob"),
        ],
        vec![
            Value::Real(7.0),
            text("Alpha"),
            Value::Real(7.0),
            blob(b"abc"),
            Value::Real(7.5),
        ],
    ]
}

fn parity_rows_d() -> Vec<Vec<Value>> {
    vec![
        vec![
            Value::Real(15.5),
            text("Alpha"),
            Value::Real(15.5),
            blob(b"abc"),
            Value::Real(15.5),
        ],
        vec![
            blob(&[7]),
            text("Alpha"),
            Value::Real(7.0),
            blob(b"abc"),
            blob(&[7]),
        ],
        vec![
            Value::Integer(10),
            text("row 1"),
            Value::Real(10.0),
            blob(b"abc"),
            Value::Integer(10),
        ],
        vec![
            Value::Integer(12),
            text("row 11"),
            Value::Real(12.0),
            blob(b"abc"),
            text("12"),
        ],
        vec![
            Value::Integer(19),
            text("row 1x"),
            Value::Real(19.0),
            blob(b"abc"),
            Value::Integer(19),
        ],
        vec![
            Value::Integer(20),
            text("row 1"),
            Value::Real(20.0),
            blob(b"abc"),
            Value::Integer(20),
        ],
        // Missing trailing fields (NULL on decode).
        vec![Value::Integer(13)],
        vec![Value::Integer(7), text("Alpha"), Value::Real(7.0)],
        vec![],
        // Extra trailing field beyond the layout width.
        vec![
            Value::Integer(7),
            text("Alpha"),
            Value::Real(7.0),
            blob(b""),
            Value::Integer(7),
            text("extra"),
        ],
    ]
}

fn parity_rows() -> Vec<Vec<Value>> {
    [
        parity_rows_a(),
        parity_rows_b(),
        parity_rows_c(),
        parity_rows_d(),
    ]
    .concat()
}

fn assert_no_false_negatives(
    sql: &str,
    layout: &ColumnLayout,
    rows: &[Vec<Value>],
    encoding: TextEncoding,
) {
    let filter = Filter::compile(&parse_filter(sql), layout);
    let prefilter = filter
        .prefilter(layout)
        .unwrap_or_else(|| panic!("expected a prefilter for safe predicate `{sql}`"));
    for (index, row) in rows.iter().enumerate() {
        let kept_by_filter = filter_keeps(&filter, layout, row);
        let payload = encode_with(row, encoding);
        let kept_by_prefilter = prefilter
            .matches(&payload, encoding)
            .unwrap_or_else(|error| {
                panic!("prefilter.matches failed for `{sql}` row {index}: {error:?}")
            });
        assert!(
            !kept_by_filter || kept_by_prefilter,
            "false negative for `{sql}` on row {index} {row:?}: full filter kept the row, prefilter rejected it"
        );
        if !kept_by_prefilter {
            assert!(
                !kept_by_filter,
                "prefilter rejected a kept row for `{sql}` on row {index} {row:?}"
            );
        }
    }
}

#[test]
fn safe_conjunctions_compile_to_expected_raw_predicates() {
    let layout = direct_layout();
    assert_between_and_range_predicates(&layout);
    assert_like_predicates(&layout);
    assert_conjunction_and_reversed_predicates(&layout);
    assert_not_between_and_true_predicates(&layout);
}

fn assert_between_and_range_predicates(layout: &ColumnLayout) {
    let between = prefilter_for("v BETWEEN 10 AND 20", layout).unwrap();
    assert_eq!(
        between,
        RecordPrefilter::compile(&[RawPredicate::BetweenInt {
            column: 0,
            low: 10,
            high: 20,
            not: false,
        }])
        .unwrap()
    );
    assert_eq!(between.term_count(), 1);
    assert_eq!(between.columns().collect::<Vec<_>>(), vec![0]);

    let range = prefilter_for("v > 5 AND v < 15", layout).unwrap();
    assert_eq!(
        range,
        RecordPrefilter::compile(&[
            RawPredicate::CompareInt {
                column: 0,
                op: BinaryOp::Gt,
                constant: 5,
                reversed: false,
            },
            RawPredicate::CompareInt {
                column: 0,
                op: BinaryOp::Lt,
                constant: 15,
                reversed: false,
            },
        ])
        .unwrap()
    );
    assert_eq!(range.term_count(), 2);
    assert_eq!(range.columns().collect::<Vec<_>>(), vec![0]);
}

fn assert_like_predicates(layout: &ColumnLayout) {
    let like_prefix = prefilter_for("s LIKE 'row 1%'", layout).unwrap();
    assert_eq!(
        like_prefix,
        RecordPrefilter::compile(&[RawPredicate::LikePrefix {
            column: 1,
            prefix: b"row 1".to_vec(),
        }])
        .unwrap()
    );
    assert_eq!(like_prefix.term_count(), 1);
    assert_eq!(like_prefix.columns().collect::<Vec<_>>(), vec![1]);

    let like_exact = prefilter_for("s LIKE 'abc'", layout).unwrap();
    assert_eq!(
        like_exact,
        RecordPrefilter::compile(&[RawPredicate::LikeExact {
            column: 1,
            literal: b"abc".to_vec(),
        }])
        .unwrap()
    );
    assert_eq!(like_exact.term_count(), 1);
}

fn assert_conjunction_and_reversed_predicates(layout: &ColumnLayout) {
    let conjunction = prefilter_for("v = 7 AND s LIKE 'Alpha%'", layout).unwrap();
    assert_eq!(
        conjunction,
        RecordPrefilter::compile(&[
            RawPredicate::CompareInt {
                column: 0,
                op: BinaryOp::Eq,
                constant: 7,
                reversed: false,
            },
            RawPredicate::LikePrefix {
                column: 1,
                prefix: b"Alpha".to_vec(),
            },
        ])
        .unwrap()
    );
    assert_eq!(conjunction.term_count(), 2);
    assert_eq!(conjunction.columns().collect::<Vec<_>>(), vec![0, 1]);
    assert!(conjunction.has_column(0));
    assert!(conjunction.has_column(1));
    assert!(!conjunction.has_column(2));

    let reversed = prefilter_for("1 < v", layout).unwrap();
    assert_eq!(
        reversed,
        RecordPrefilter::compile(&[RawPredicate::CompareInt {
            column: 0,
            op: BinaryOp::Lt,
            constant: 1,
            reversed: true,
        }])
        .unwrap()
    );
}

fn assert_not_between_and_true_predicates(layout: &ColumnLayout) {
    let not_between = prefilter_for("v NOT BETWEEN 10 AND 20", layout).unwrap();
    assert_eq!(
        not_between,
        RecordPrefilter::compile(&[RawPredicate::BetweenInt {
            column: 0,
            low: 10,
            high: 20,
            not: true,
        }])
        .unwrap()
    );

    assert_eq!(
        prefilter_for("v = 7 AND TRUE", layout).unwrap(),
        RecordPrefilter::compile(&[RawPredicate::CompareInt {
            column: 0,
            op: BinaryOp::Eq,
            constant: 7,
            reversed: false,
        }])
        .unwrap()
    );
    assert!(prefilter_for("TRUE", layout).unwrap().is_empty());
}

#[test]
fn unsafe_predicates_disable_prefilter() {
    let layout = direct_layout();
    let unsupported = [
        // Boolean structure.
        "v = 1 OR s LIKE 'row 1%'",
        "NOT (v = 1)",
        "v = 1 AND NOT (s LIKE 'abc%')",
        "v NOT LIKE 'abc%'",
        "v IN (1, 2)",
        "v NOT IN (1, 2)",
        "v IS NULL",
        "v IS NOT NULL",
        "v IS 7",
        "v IS NOT 7",
        "v = 1 AND s IS NOT NULL",
        "v = 1 AND (s LIKE 'abc' OR r > 1)",
        "FALSE",
        "v = 7 AND FALSE",
        "v = 7 AND NULL",
        // Non-integer constants, including float/string/blob literals.
        "v = 1.5",
        "v = 2.0",
        "v BETWEEN 1.0 AND 3.0",
        "v BETWEEN 1 AND 3.0",
        "v BETWEEN '1' AND '3'",
        "v = 1 AND v = 2.0",
        "v = '2'",
        "v = 1 AND v = '2'",
        "v = NULL",
        "v = x'02'",
        // Text equality and integer comparisons against TEXT-affinity columns.
        "s = 'abc'",
        "s = 'abc' AND v = 7",
        "s = 7",
        "s BETWEEN 10 AND 20",
        // Unsupported LIKE patterns/matchers.
        "s LIKE 'a_c'",
        "s LIKE '%a'",
        "s LIKE 'a%c'",
        "s LIKE 'é'",
        "s LIKE 'a\0b'",
        "s LIKE 'a%' ESCAPE '!'",
        "s LIKE 'a%' ESCAPE NULL",
        "s LIKE NULL",
        // General expressions and non-direct columns.
        "v + 1 > 2",
        "abs(v) > 1",
        "coalesce(v, 0) = 0",
        // Unknown table/column, merged-style qualifier and rowid pseudo-columns.
        "u.v = 1",
        "other.v = 1 AND s LIKE 'a%'",
        "t.missing = 1",
        "rowid = 1",
        "_rowid_ = 1",
        "oid = 1",
        "v = 1 AND rowid = 2",
        "v = 1 AND _rowid_ = 2",
        // Explicit COLLATE wrappers break direct-column/integer-literal terms.
        "v COLLATE NOCASE = 7",
        "v = 7 COLLATE NOCASE",
        "v COLLATE UNKNOWN_COLLATION = 7",
        "s COLLATE NOCASE LIKE 'abc'",
        "v = 7 COLLATE UNKNOWN_COLLATION",
    ];
    for sql in unsupported {
        assert!(
            prefilter_for(sql, &layout).is_none(),
            "expected Filter::prefilter to return None for `{sql}`"
        );
    }
}

#[test]
fn declared_affinities_and_layout_defaults_guard_prefilter() {
    let layout = direct_layout();

    // INTEGER, NUMERIC and BLOB affinities are safe for integer terms and LIKE.
    for column in ["v", "b", "n"] {
        for sql in [
            format!("{column} = 7"),
            format!("{column} BETWEEN 10 AND 20"),
            format!("{column} LIKE 'row 1%'"),
        ] {
            assert!(
                prefilter_for(&sql, &layout).is_some(),
                "expected prefilter for `{sql}`"
            );
        }
    }

    // TEXT affinity is safe for LIKE but not for integer comparisons/BETWEEN.
    assert!(prefilter_for("s LIKE 'row 1%'", &layout).is_some());
    assert!(prefilter_for("s = 7", &layout).is_none());
    assert!(prefilter_for("s BETWEEN 10 AND 20", &layout).is_none());

    // REAL affinity is not prefilterable for any term.
    for sql in [
        "r = 7",
        "r > 5",
        "r BETWEEN 10 AND 20",
        "r LIKE 'row 1%'",
        "v = 7 AND r = 7",
        "v = 7 AND r LIKE 'a%'",
    ] {
        assert!(
            prefilter_for(sql, &layout).is_none(),
            "REAL affinity must disable the prefilter: `{sql}`"
        );
    }

    // Missing affinities default to BLOB (safe for integer and LIKE terms),
    // and missing collations default to BINARY.
    let partial = ColumnLayout {
        table: "t".to_owned(),
        columns: vec!["v".to_owned(), "s".to_owned()],
        collations: vec![Collation::Binary],
        affinities: vec![Affinity::Integer],
        has_rowid: false,
    };
    assert!(prefilter_for("v = 7", &partial).is_some());
    assert!(prefilter_for("s = 7", &partial).is_some());
    assert!(prefilter_for("s LIKE 'abc'", &partial).is_some());

    // Declared custom/unknown collations do not affect integer terms or LIKE
    // (LIKE ignores column collation); text equality remains unprefilterable.
    let custom = ColumnLayout {
        table: "t".to_owned(),
        columns: vec!["v".to_owned(), "s".to_owned()],
        collations: vec![Collation::Custom(u32::MAX), Collation::Custom(4242)],
        affinities: vec![Affinity::Integer, Affinity::Text],
        has_rowid: false,
    };
    assert!(prefilter_for("v = 7", &custom).is_some());
    assert!(prefilter_for("s LIKE 'abc'", &custom).is_some());
    assert!(prefilter_for("s = 'abc'", &custom).is_none());
}

#[test]
fn prefilter_never_rejects_rows_kept_by_full_filter() {
    let layout = direct_layout();
    let rows = parity_rows();
    for sql in safe_queries() {
        assert_no_false_negatives(sql, &layout, &rows, TextEncoding::Utf8);
    }
}

fn exact_rows() -> Vec<Vec<Value>> {
    vec![
        vec![
            Value::Integer(7),
            text("Alpha"),
            Value::Real(1.5),
            blob(b"abc"),
            Value::Integer(7),
        ],
        vec![
            Value::Integer(10),
            text("alpha"),
            Value::Real(10.0),
            blob(b"abc"),
            Value::Integer(10),
        ],
        vec![
            Value::Integer(20),
            text("AlphaBeta"),
            Value::Real(20.5),
            blob(b"abc"),
            Value::Integer(20),
        ],
        vec![
            Value::Integer(21),
            text("Beta"),
            Value::Real(21.0),
            blob(b"abc"),
            Value::Integer(21),
        ],
        vec![
            Value::Integer(15),
            text("ROW 1"),
            Value::Real(15.0),
            blob(b"abc"),
            Value::Integer(15),
        ],
        vec![
            Value::Integer(5),
            text("abc"),
            Value::Real(5.0),
            blob(b"abc"),
            Value::Integer(5),
        ],
        vec![
            Value::Integer(14),
            text("ABC"),
            Value::Real(14.0),
            blob(b"abc"),
            Value::Integer(14),
        ],
        vec![
            Value::Integer(0),
            text("row 10"),
            Value::Real(0.0),
            blob(b"abc"),
            Value::Integer(0),
        ],
        vec![
            Value::Integer(-128),
            text("row 1!"),
            Value::Real(-128.0),
            blob(b"abc"),
            Value::Integer(-128),
        ],
        vec![
            Value::Integer(32767),
            text("abcd"),
            Value::Real(32767.0),
            blob(b"abc"),
            Value::Integer(32767),
        ],
    ]
}

#[test]
fn prefilter_agrees_exactly_on_well_typed_rows() {
    let layout = direct_layout();
    let rows = exact_rows();
    let queries = [
        "v = 7",
        "v <> 7",
        "v > 5",
        "v < 15",
        "v >= 5 AND v <= 15",
        "v BETWEEN 10 AND 20",
        "v NOT BETWEEN 10 AND 20",
        "v > 5 AND v < 15",
        "1 < v",
        "s LIKE 'row 1%'",
        "s LIKE 'Alpha%'",
        "s LIKE 'abc'",
        "s LIKE 'ABC'",
        "v = 7 AND s LIKE 'Alpha%'",
        "v BETWEEN 10 AND 20 AND s LIKE 'row 1%'",
    ];
    for sql in queries {
        let filter = Filter::compile(&parse_filter(sql), &layout);
        let prefilter = filter
            .prefilter(&layout)
            .unwrap_or_else(|| panic!("expected prefilter for `{sql}`"));
        for (index, row) in rows.iter().enumerate() {
            let kept_by_filter = filter_keeps(&filter, &layout, row);
            let kept_by_prefilter = prefilter
                .matches(&encode(row), TextEncoding::Utf8)
                .unwrap_or_else(|error| panic!("prefilter failed for `{sql}`: {error:?}"));
            assert_eq!(
                kept_by_prefilter, kept_by_filter,
                "exact parity mismatch for `{sql}` on row {index} {row:?}"
            );
        }
    }
}

#[test]
fn prefilter_conservatively_keeps_nulls_and_unsupported_storage_classes() {
    let layout = direct_layout();

    let integer_prefilter = prefilter_for("v BETWEEN 10 AND 20", &layout).unwrap();
    for value in [Value::Null, Value::Real(15.0), text("15"), blob(&[15])] {
        let row = vec![
            value.clone(),
            Value::Null,
            Value::Null,
            Value::Null,
            Value::Null,
        ];
        assert!(
            integer_prefilter
                .matches(&encode(&row), TextEncoding::Utf8)
                .unwrap(),
            "integer prefilter must conservatively keep {value:?}"
        );
    }
    // Missing trailing field is also kept.
    assert!(
        integer_prefilter
            .matches(&encode(&[]), TextEncoding::Utf8)
            .unwrap()
    );
    // Definite out-of-range integer is rejected.
    assert!(
        !integer_prefilter
            .matches(
                &encode(&[
                    Value::Integer(9),
                    Value::Null,
                    Value::Null,
                    Value::Null,
                    Value::Null
                ]),
                TextEncoding::Utf8,
            )
            .unwrap()
    );

    let like_prefilter = prefilter_for("s LIKE 'row 1%'", &layout).unwrap();
    for value in [
        Value::Null,
        Value::Integer(10),
        Value::Real(1.5),
        blob(b"row 1"),
    ] {
        let row = vec![
            Value::Null,
            value.clone(),
            Value::Null,
            Value::Null,
            Value::Null,
        ];
        assert!(
            like_prefilter
                .matches(&encode(&row), TextEncoding::Utf8)
                .unwrap(),
            "LIKE prefilter must conservatively keep {value:?}"
        );
    }
    // Definite ASCII text mismatch is rejected.
    assert!(
        !like_prefilter
            .matches(
                &encode(&[
                    Value::Null,
                    text("row 2"),
                    Value::Null,
                    Value::Null,
                    Value::Null
                ]),
                TextEncoding::Utf8,
            )
            .unwrap()
    );

    // Row whose integer column matches but text column definitively does not.
    let conjunction = prefilter_for("v = 7 AND s LIKE 'Alpha%'", &layout).unwrap();
    assert!(
        conjunction
            .matches(&encode(&exact_rows()[0]), TextEncoding::Utf8)
            .unwrap()
    );
    assert!(
        !conjunction
            .matches(
                &encode(&[
                    Value::Integer(7),
                    text("Beta"),
                    Value::Null,
                    Value::Null,
                    Value::Null
                ]),
                TextEncoding::Utf8,
            )
            .unwrap()
    );
}

#[test]
fn prefilter_and_filter_handle_empty_batches() {
    let layout = direct_layout();
    let empty_from_rows = Batch::from_rows(&[]);
    let empty_columns = Batch::from_columns(vec![Vec::new(); 5]);
    let empty_record = encode(&[]);

    for sql in safe_queries() {
        let filter = Filter::compile(&parse_filter(sql), &layout);
        let prefilter = filter
            .prefilter(&layout)
            .unwrap_or_else(|| panic!("expected prefilter for `{sql}`"));
        assert_eq!(
            filter.apply(&empty_from_rows, &layout).unwrap().len(),
            0,
            "empty from_rows batch for `{sql}`"
        );
        assert_eq!(
            filter.apply(&empty_columns, &layout).unwrap().len(),
            0,
            "empty from_columns batch for `{sql}`"
        );
        assert!(
            prefilter
                .matches(&empty_record, TextEncoding::Utf8)
                .unwrap(),
            "empty record must be kept (missing fields are conservative) for `{sql}`"
        );
    }

    let empty = RecordPrefilter::new();
    assert!(empty.is_empty());
    assert!(empty.matches(&empty_record, TextEncoding::Utf8).unwrap());
}

#[test]
fn rowid_aliases_and_default_columns_are_caller_responsibilities() {
    let layout = direct_layout();
    for sql in [
        "rowid = 1",
        "_rowid_ = 1",
        "oid = 1",
        "rowid = 1 AND v = 2",
        "v = 1 AND _rowid_ = 2",
    ] {
        assert!(
            prefilter_for(sql, &layout).is_none(),
            "rowid pseudo-column must not produce a prefilter: `{sql}`"
        );
    }

    // A layout can contain a rowid alias (`id`) or a default-filled column
    // (`d`), but `ColumnLayout` carries no alias/default metadata.
    // `Filter::prefilter` therefore still returns a prefilter for them; the
    // caller's precondition says not to use a prefilter for such columns.
    let managed = ColumnLayout {
        table: "t".to_owned(),
        columns: vec!["id".to_owned(), "d".to_owned(), "v".to_owned()],
        collations: vec![Collation::Binary; 3],
        affinities: vec![Affinity::Integer; 3],
        has_rowid: true,
    };
    for sql in ["rowid = 7", "_rowid_ = 7", "oid = 7"] {
        assert!(prefilter_for(sql, &managed).is_none());
    }

    let id_prefilter = prefilter_for("id = 7", &managed).unwrap();
    assert_eq!(
        id_prefilter,
        RecordPrefilter::compile(&[RawPredicate::CompareInt {
            column: 0,
            op: BinaryOp::Eq,
            constant: 7,
            reversed: false,
        }])
        .unwrap()
    );
    let default_prefilter = prefilter_for("d = 5", &managed).unwrap();
    assert_eq!(
        default_prefilter,
        RecordPrefilter::compile(&[RawPredicate::CompareInt {
            column: 1,
            op: BinaryOp::Eq,
            constant: 5,
            reversed: false,
        }])
        .unwrap()
    );

    // Why the caller precondition exists: the rowid alias `id` is not stored
    // in the record, so a record containing only the stored `v = 8` would be
    // inspected as column 0 and rejected by `id = 7`, even though id = 7.
    let alias_payload = encode(&[Value::Integer(8)]);
    assert!(
        !id_prefilter
            .matches(&alias_payload, TextEncoding::Utf8)
            .unwrap()
    );
    // Similarly, with the alias omitted, stored fields `d = 5, v = 8` put v
    // at physical field 1, so `d = 5` would inspect v = 8 and reject.
    let default_payload = encode(&[Value::Integer(5), Value::Integer(8)]);
    assert!(
        !default_prefilter
            .matches(&default_payload, TextEncoding::Utf8)
            .unwrap()
    );
    // A direct stored column at its true physical index works as expected.
    let direct_prefilter = prefilter_for("v = 7", &managed).unwrap();
    assert!(
        direct_prefilter
            .matches(
                &encode(&[Value::Null, Value::Null, Value::Integer(7),]),
                TextEncoding::Utf8,
            )
            .unwrap()
    );
}

#[test]
fn record_prefilter_raw_predicate_and_raw_term_contract() {
    let mut prefilter = RecordPrefilter::new();
    assert!(prefilter.is_empty());
    assert_eq!(prefilter.term_count(), 0);
    assert_eq!(prefilter.columns().count(), 0);
    assert!(!prefilter.has_column(0));

    assert!(prefilter.add_term(2, RawTerm::LikePrefix(b"row 1".to_vec())));
    assert!(prefilter.add_term(
        0,
        RawTerm::CompareInt {
            op: BinaryOp::Gt,
            reversed: false,
            constant: 5,
        }
    ));
    assert!(prefilter.add_term(
        0,
        RawTerm::BetweenInt {
            low: 10,
            high: 20,
            not: false,
        }
    ));
    assert!(prefilter.add_term(1, RawTerm::LikeExact(b"abc".to_vec())));
    assert!(!prefilter.is_empty());
    assert_eq!(prefilter.term_count(), 4);
    assert_eq!(prefilter.columns().collect::<Vec<_>>(), vec![0, 1, 2]);
    assert!(prefilter.has_column(0));
    assert!(prefilter.has_column(1));
    assert!(prefilter.has_column(2));
    assert!(!prefilter.has_column(3));

    // Invalid raw terms are rejected and leave the prefilter unchanged.
    assert!(!prefilter.add_term(0, RawTerm::LikePrefix(b"a%".to_vec())));
    assert!(!prefilter.add_term(0, RawTerm::LikePrefix(b"a_b".to_vec())));
    assert!(!prefilter.add_term(0, RawTerm::LikeExact(b"a\0b".to_vec())));
    assert!(!prefilter.add_term(0, RawTerm::LikePrefix("é".as_bytes().to_vec())));
    assert!(!prefilter.add_term(
        0,
        RawTerm::CompareInt {
            op: BinaryOp::Add,
            reversed: false,
            constant: 1,
        }
    ));
    assert_eq!(prefilter.term_count(), 4);

    // RawPredicate compilation rejects any unsupported term as a whole.
    assert!(
        RecordPrefilter::compile(&[
            RawPredicate::ConstantTrue,
            RawPredicate::LikeExact {
                column: 0,
                literal: b"bad_".to_vec(),
            },
        ])
        .is_none()
    );
    assert!(
        RecordPrefilter::compile(&[RawPredicate::CompareInt {
            column: 0,
            op: BinaryOp::And,
            constant: 1,
            reversed: false,
        }])
        .is_none()
    );

    // may_match evaluates borrowed raw fields against the compiled conjunction.
    let payload = encode(&[Value::Integer(15), text("abc"), text("row 12")]);
    let raw0 = raw_field(&payload, 0).unwrap().unwrap();
    let raw1 = raw_field(&payload, 1).unwrap().unwrap();
    let raw2 = raw_field(&payload, 2).unwrap().unwrap();
    assert!(prefilter.may_match(0, &raw0, TextEncoding::Utf8).unwrap());
    assert!(prefilter.may_match(1, &raw1, TextEncoding::Utf8).unwrap());
    assert!(prefilter.may_match(2, &raw2, TextEncoding::Utf8).unwrap());
    assert!(prefilter.may_match(9, &raw0, TextEncoding::Utf8).unwrap());

    let rejecting = encode(&[Value::Integer(4), text("abc"), text("row 12")]);
    let raw0 = raw_field(&rejecting, 0).unwrap().unwrap();
    assert!(!prefilter.may_match(0, &raw0, TextEncoding::Utf8).unwrap());
    assert!(!prefilter.matches(&rejecting, TextEncoding::Utf8).unwrap());
    assert!(prefilter.matches(&payload, TextEncoding::Utf8).unwrap());
}

#[test]
fn utf16_records_never_see_false_negatives() {
    let layout = direct_layout();
    let rows = vec![
        vec![
            Value::Integer(7),
            text("Alpha"),
            Value::Real(1.5),
            blob(b"abc"),
            Value::Integer(7),
        ],
        vec![
            Value::Integer(10),
            text("row 1"),
            Value::Real(10.0),
            blob(b"abc"),
            Value::Integer(10),
        ],
        vec![
            Value::Integer(12),
            text("Beta"),
            Value::Real(12.0),
            blob(b"abc"),
            Value::Integer(12),
        ],
    ];
    for encoding in [TextEncoding::Utf16Le, TextEncoding::Utf16Be] {
        for sql in [
            "s LIKE 'row 1%'",
            "s LIKE 'abc'",
            "v BETWEEN 10 AND 20",
            "v = 7 AND s LIKE 'Alpha%'",
        ] {
            assert_no_false_negatives(sql, &layout, &rows, encoding);
        }

        // UTF-16 LIKE fields are not inspected at all (even a definite
        // mismatch is kept), while the full filter still rejects it.
        let filter = Filter::compile(&parse_filter("s LIKE 'zzz%'"), &layout);
        let prefilter = filter.prefilter(&layout).unwrap();
        let row = vec![
            Value::Integer(1),
            text("Alpha"),
            Value::Real(1.0),
            blob(b""),
            Value::Integer(1),
        ];
        assert!(
            prefilter
                .matches(&encode_with(&row, encoding), encoding)
                .unwrap()
        );
        assert!(!filter_keeps(&filter, &layout, &row));
    }
}
