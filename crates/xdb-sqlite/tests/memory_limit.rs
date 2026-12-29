//! Statements that need more memory than their connection may use end with an error, and early: not
//! after the memory was taken.

use std::sync::Arc;

use xdb_core::{BudgetMeter, LimitKind, Meter, ResourceLimitError, ResourceLimits, SqlValue};
use xdb_sqlite::{ConnectionOptions, SqliteConnection, SqliteError};

const MIB: u64 = 1024 * 1024;
const LIMIT: u64 = 8 * MIB;
/// A text of 1.5 MB.
const LARGE: &str = "hex(zeroblob(750000))";

/// A connection with `t` (400 rows), `one` (a large text) and the empty table `wide`.
fn connect() -> (SqliteConnection, Arc<BudgetMeter>) {
    let meter = Arc::new(BudgetMeter::new(ResourceLimits {
        max_memory_bytes: Some(LIMIT),
        max_steps: Some(100_000_000),
        max_page_reads: None,
    }));
    let options = ConnectionOptions {
        meter: Some(Arc::clone(&meter) as Arc<dyn Meter>),
        ..ConnectionOptions::default()
    };
    let mut conn = SqliteConnection::open_in_memory(options).unwrap();
    for sql in [
        "CREATE TABLE t(id INTEGER PRIMARY KEY, v TEXT)",
        "WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM n WHERE x < 400)
         INSERT INTO t SELECT x, 'value ' || x FROM n",
        "CREATE TABLE one(id INTEGER PRIMARY KEY, x TEXT)",
        &format!("INSERT INTO one VALUES (1, {LARGE})"),
        &format!(
            "CREATE TABLE wide(id INTEGER PRIMARY KEY, {})",
            list(30, |i| format!("c{i}"))
        ),
    ] {
        conn.execute(sql).unwrap();
    }
    (conn, meter)
}

fn list(n: usize, item: impl Fn(usize) -> String) -> String {
    (0..n).map(item).collect::<Vec<_>>().join(", ")
}

/// Run `sql`, which has to end at the limit, and return the error and the steps it took.
fn stopped(sql: &str) -> (ResourceLimitError, u64) {
    let (mut conn, meter) = connect();
    // Its pages may stay in memory.
    conn.execute("SELECT max(x) FROM one").unwrap();
    let before = meter.usage();
    let error = match conn.execute(sql) {
        Err(SqliteError::ResourceLimit(error)) => error,
        Err(other) => panic!("{sql}\n  {other}"),
        Ok(_) => panic!("{sql}\n  did not reach the limit"),
    };
    assert_eq!(error.kind, LimitKind::Memory, "{sql}\n  {error}");
    let after = meter.usage();
    assert!(
        after.memory_bytes < before.memory_bytes + MIB,
        "{sql}\n  still counts {} bytes, {} before",
        after.memory_bytes,
        before.memory_bytes
    );
    (error, after.steps - before.steps)
}

/// 64 million combinations of rows. The limit has room for the numbers of less than a million.
#[test]
fn joins_stop_while_they_grow() {
    for sql in [
        "SELECT count(*) FROM t a, t b, t c",
        "SELECT a.v, b.v, c.v FROM t a, t b, t c",
        "SELECT count(*) FROM t a JOIN t b ON a.id <> b.id JOIN t c ON b.id <> c.id",
        "SELECT count(*) FROM t a LEFT JOIN t b ON a.id <> b.id LEFT JOIN t c ON b.id <> c.id",
        "SELECT a.id, count(*) FROM t a, t b, t c GROUP BY a.id",
        "SELECT a.id FROM t a, t b, t c ORDER BY b.v, c.v, a.v",
        "SELECT * FROM (SELECT a.id x, b.id y FROM t a, t b, t c) WHERE x + y > 0",
        "WITH q AS (SELECT a.id FROM t a, t b, t c) SELECT max(id) FROM q",
        "SELECT (SELECT count(*) FROM t b, t c, t d WHERE b.id <> a.id) FROM t a",
        "INSERT INTO one(x) SELECT a.v FROM t a, t b, t c",
        "UPDATE one SET x = b.v FROM t a, t b, t c",
        "DELETE FROM one WHERE id IN (SELECT a.id + b.id + c.id FROM t a, t b, t c)",
    ] {
        let (error, steps) = stopped(sql);
        assert!(error.used < LIMIT + MIB, "{sql}\n  {error}");
        assert!(steps < 10_000_000, "{sql}\n  {steps} steps");
    }
}

/// 30 copies or variants of a large text, of which there is only room for five.
#[test]
fn rows_with_large_values_stop_while_they_grow() {
    let columns = list(30, |_| "x".to_string());
    let computed = list(30, |i| format!("x || {i}"));
    let texts = list(30, |_| LARGE.to_string());
    let set = list(29, |i| format!("c{} = c0", i + 1));
    let set_computed = list(29, |i| format!("c{} = c0 || {i}", i + 1));
    let nested = |f: &str| (0..30).fold("x".to_string(), |e, _| f.replace('?', &e));
    for sql in [
        format!("SELECT {columns} FROM one"),
        format!("SELECT {computed} FROM one"),
        format!("SELECT DISTINCT {computed} FROM one"),
        format!("SELECT {columns}, count(*) FROM one GROUP BY x"),
        format!("SELECT count(*) FROM one GROUP BY {computed}"),
        format!("SELECT count(*) OVER (PARTITION BY {computed}) FROM one"),
        format!(
            "SELECT {} FROM one",
            list(30, |i| format!("max(x || {i}) OVER ()"))
        ),
        format!("SELECT {} FROM one", list(30, |i| format!("max(x || {i})"))),
        format!("SELECT {columns} FROM one JOIN t ON t.id = one.id"),
        format!("SELECT length(max({computed})) FROM one"),
        format!(
            "SELECT length(printf('{}', {columns})) FROM one",
            "%s".repeat(30)
        ),
        format!("SELECT ({computed}) < ({computed}) FROM one"),
        format!("SELECT ({computed}) IN (SELECT {columns} FROM one) FROM one"),
        format!("SELECT length({}) FROM one", nested("max(x, ?)")),
        format!("SELECT {} FROM one", nested("(x || 1) = (?)")),
        format!("SELECT * FROM (VALUES ({texts}))"),
        format!("INSERT INTO wide VALUES (1, {texts})"),
        format!("INSERT INTO wide VALUES (1, {texts}), (2, {texts})"),
        format!("INSERT INTO wide SELECT 1, {columns} FROM one"),
        format!("INSERT INTO wide(id, c0) VALUES (1, {LARGE}); UPDATE wide SET {set}"),
        format!("INSERT INTO wide(id, c0) VALUES (1, {LARGE}); UPDATE wide SET {set} WHERE id = 1"),
        format!("INSERT INTO wide(id, c0) VALUES (1, {LARGE}); UPDATE wide SET {set_computed}"),
        format!(
            "INSERT INTO wide(id, c0) VALUES (1, {LARGE});
             UPDATE wide SET {set_computed} FROM t WHERE t.id = wide.id"
        ),
        format!(
            "INSERT INTO wide(id, c0) VALUES (1, {LARGE});
             INSERT INTO wide(id) VALUES (1) ON CONFLICT DO UPDATE SET {set_computed}"
        ),
        format!("UPDATE one SET id = 1 RETURNING {columns}"),
        format!(
            "CREATE TABLE d(a, {}); INSERT INTO d(a) VALUES (1)",
            list(30, |i| format!("d{i} DEFAULT ({LARGE})"))
        ),
        format!(
            "CREATE TABLE g(a, {}); INSERT INTO g(a) VALUES ({LARGE}); SELECT * FROM g",
            list(30, |i| format!("g{i} AS (a || {i})"))
        ),
        format!(
            "CREATE TABLE i(a); CREATE INDEX ia ON i({}); INSERT INTO i VALUES ({LARGE})",
            list(30, |i| format!("a || {i}"))
        ),
    ] {
        let (error, _) = stopped(&sql);
        assert!(error.used < LIMIT + 4 * MIB, "{:.150}\n  {error}", sql);
    }
}

/// Each of these results is small enough, but not all of them at the same time.
#[test]
fn results_kept_side_by_side_count_together() {
    let rows = "(SELECT id, zeroblob(8000) b FROM t)";
    let from = |join: &str| {
        (0..10)
            .map(|i| format!("{rows} q{i}"))
            .collect::<Vec<_>>()
            .join(join)
    };
    let same = (1..10)
        .map(|i| format!("q0.id = q{i}.id"))
        .collect::<Vec<_>>()
        .join(" AND ");
    let windows = |n| {
        list(n, |i| {
            format!("max(v || printf('%.*c', 8000, '{i}')) OVER (PARTITION BY id)")
        })
    };
    for sql in [
        format!(
            "SELECT count(*), max(q9.b) FROM {} WHERE {same}",
            from(", ")
        ),
        format!("SELECT count(*) FROM {}", from(" NATURAL FULL JOIN ")),
        format!("SELECT {} FROM t", windows(10)),
    ] {
        let (error, _) = stopped(&sql);
        assert!(error.used < LIMIT + 4 * MIB, "{:.150}\n  {error}", sql);
    }
}

/// One value may take most of the memory, and rows with some large values are fine, too.
#[test]
fn large_values_can_be_used_within_the_limit() {
    let (mut conn, meter) = connect();
    let mut one = |sql: &str| match conn.execute(sql) {
        Ok(result) => match result.rows.first().and_then(|row| row.last()) {
            Some(SqlValue::Int(i)) => *i,
            other => panic!("{sql}\n  {other:?}"),
        },
        Err(e) => panic!("{sql}\n  {e}"),
    };
    let big = "(SELECT zeroblob(5000000) b)";
    for (sql, expected) in [
        (format!("SELECT length(b) FROM {big}"), 5_000_000),
        (
            format!("SELECT length(substr(b, 1000001, 65536)) FROM {big}"),
            65_536,
        ),
        (
            format!("SELECT b = zeroblob(10) OR length(b) > 10 FROM {big}"),
            1,
        ),
        (
            format!("SELECT CASE b WHEN 1 THEN 1 WHEN 2 THEN 2 ELSE 3 END FROM {big}"),
            3,
        ),
        (
            "SELECT x, x || 1, length(x || 2) FROM one".to_string(),
            1_500_001,
        ),
        (
            "SELECT length(replace(x, '1', '2')) FROM one".to_string(),
            1_500_000,
        ),
        (
            "SELECT max(length(x)) OVER () FROM one".to_string(),
            1_500_000,
        ),
        (
            "SELECT count(*) FROM one a JOIN one b USING (x)".to_string(),
            1,
        ),
        ("SELECT count(*) FROM t a, t b".to_string(), 160_000),
        // The memory is free again after each of them.
        (
            list(20, |i| format!("(SELECT length(x || {i}) FROM one)"))
                .replacen('(', "SELECT (", 1),
            1_500_002,
        ),
    ] {
        assert_eq!(one(&sql), expected, "{sql}");
    }
    assert!(!meter.usage().exhausted);
}
