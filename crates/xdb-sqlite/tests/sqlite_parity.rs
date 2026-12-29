//! Behaviour shared with SQLite: row lookup, aggregates, JSON numbers, error text and counters.
//!
//! The expected results in the tables below were produced by official SQLite 3.54.1, so a change
//! that breaks one of them is a compatibility change, not a formatting one.

use std::sync::Arc;

use xdb_core::{BudgetMeter, Meter, ResourceLimits, SqlValue};
use xdb_sqlite::{ConnectionOptions, SqliteConnection};

fn render_value(v: &SqlValue) -> String {
    match v {
        SqlValue::Null => "NULL".to_string(),
        SqlValue::Int(i) => i.to_string(),
        SqlValue::Real(r) => format!("{r:?}"),
        SqlValue::Text(t) => format!("'{}'", String::from_utf8_lossy(t)),
        SqlValue::Blob(b) => format!("x{b:02x?}"),
    }
}

/// `a,b; a,b`, sorted unless the statement has an `ORDER BY`, or `error: message`.
fn run(conn: &mut SqliteConnection, sql: &str) -> String {
    match conn.execute(sql) {
        Err(e) => format!("error: {e}"),
        Ok(res) => {
            let mut rows: Vec<String> = res
                .rows
                .iter()
                .map(|r| r.iter().map(render_value).collect::<Vec<_>>().join(","))
                .collect();
            if !sql.to_ascii_lowercase().contains("order by") {
                rows.sort();
            }
            rows.join("; ")
        }
    }
}

/// Run each case on a fresh database, followed by `probe` to show the state it left behind.
fn check(setup: &[&str], cases: &[(&str, &str)], probe: Option<&str>) {
    let mut wrong = Vec::new();
    for (sql, expected) in cases {
        let mut conn = SqliteConnection::open_in_memory(ConnectionOptions::default()).unwrap();
        for s in setup {
            conn.execute(s).unwrap();
        }
        let mut got = run(&mut conn, sql);
        if let Some(p) = probe {
            if !got.is_empty() {
                got.push(' ');
            }
            got.push_str("-> ");
            got.push_str(&run(&mut conn, p));
        }
        if got != *expected {
            wrong.push(format!("{sql}\n  expected {expected}\n  got      {got}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Every access path (rowid, index, WITHOUT ROWID key, OR, IN, correlated subquery, join order).
#[test]
fn lookups_joins_and_subqueries_match_sqlite() {
    let setup = [
        r#"CREATE TABLE u(id INTEGER PRIMARY KEY, name TEXT COLLATE NOCASE, age INT, city TEXT)"#,
        r#"CREATE INDEX u_name ON u(name)"#,
        r#"CREATE INDEX u_city_age ON u(city, age)"#,
        r#"INSERT INTO u VALUES(1,'Ann',30,'Oslo'),(2,'bob',25,'Rome'),(3,'Cat',NULL,'Oslo'),(4,'dan',41,NULL),(5,'ann',30,'Rome')"#,
        r#"CREATE TABLE p(id INTEGER PRIMARY KEY, uid INT, tag, n REAL)"#,
        r#"CREATE INDEX p_uid ON p(uid)"#,
        r#"CREATE INDEX p_tag ON p(tag)"#,
        r#"INSERT INTO p VALUES(10,1,'a',1.5),(11,1,2,2.0),(12,2,'2',NULL),(13,NULL,2.0,4.0),(14,5,'A',5.0),(15,99,NULL,6.0)"#,
        r#"CREATE TABLE k(a TEXT, b INT, v, PRIMARY KEY(a, b)) WITHOUT ROWID"#,
        r#"INSERT INTO k VALUES('x',1,'x1'),('x',2,'x2'),('y',1,'y1'),('z',3,NULL)"#,
    ];
    let cases = [
        (
            r#"SELECT id FROM u WHERE EXISTS (SELECT 1 FROM p WHERE p.uid = u.id)"#,
            r#"1; 2; 5"#,
        ),
        (
            r#"SELECT id FROM u WHERE NOT EXISTS (SELECT 1 FROM p WHERE p.uid = u.id AND p.n > 1.7)"#,
            r#"2; 3; 4"#,
        ),
        (
            r#"SELECT id, (SELECT count(*) FROM p WHERE p.uid = u.id), (SELECT max(n) FROM p WHERE uid = u.id) FROM u"#,
            r#"1,2,2.0; 2,1,NULL; 3,0,NULL; 4,0,NULL; 5,1,5.0"#,
        ),
        (r#"SELECT id FROM u WHERE id = '3'"#, r#"3"#),
        (r#"SELECT id FROM u WHERE id = 3.5"#, r#""#),
        (r#"SELECT id FROM u WHERE id = NULL"#, r#""#),
        (
            r#"SELECT id FROM u WHERE id IN (5, '1', 2.0, NULL, 'x')"#,
            r#"1; 2; 5"#,
        ),
        (r#"SELECT id FROM u WHERE id NOT IN (1, 2)"#, r#"3; 4; 5"#),
        (
            r#"SELECT id FROM u WHERE id > 1.5 AND id <= '4'"#,
            r#"2; 3; 4"#,
        ),
        (r#"SELECT id FROM u WHERE id BETWEEN 4 AND 2"#, r#""#),
        (r#"SELECT id FROM u WHERE name = 'ANN'"#, r#"1; 5"#),
        (
            r#"SELECT id FROM u WHERE name = 'ANN' COLLATE BINARY"#,
            r#""#,
        ),
        (
            r#"SELECT id FROM u WHERE name IN ('BOB', 'cat')"#,
            r#"2; 3"#,
        ),
        (
            r#"SELECT id FROM u WHERE name >= 'b' AND name < 'D'"#,
            r#"2; 3"#,
        ),
        (
            r#"SELECT id FROM u WHERE city = 'Oslo' AND age > 20"#,
            r#"1"#,
        ),
        (
            r#"SELECT id FROM u WHERE city = 'Oslo' AND age IS NULL"#,
            r#"3"#,
        ),
        (r#"SELECT id FROM u WHERE city IS NULL"#, r#"4"#),
        (
            r#"SELECT id FROM u WHERE id = 1 OR name = 'BOB' OR city = 'Rome'"#,
            r#"1; 2; 5"#,
        ),
        (r#"SELECT id FROM u WHERE id = 1 OR age = 41"#, r#"1; 4"#),
        (r#"SELECT id FROM p WHERE tag = 2"#, r#"11; 13"#),
        (r#"SELECT id FROM p WHERE tag = '2'"#, r#"12"#),
        (r#"SELECT id FROM p WHERE tag > 1"#, r#"10; 11; 12; 13; 14"#),
        (r#"SELECT id FROM p WHERE uid = '1'"#, r#"10; 11"#),
        (
            r#"SELECT id FROM p WHERE uid IN (SELECT id FROM u WHERE city = 'Rome')"#,
            r#"12; 14"#,
        ),
        (
            r#"SELECT id FROM p WHERE uid NOT IN (SELECT id FROM u)"#,
            r#"15"#,
        ),
        (r#"SELECT v FROM k WHERE a = 'x' AND b = 2"#, r#"'x2'"#),
        (r#"SELECT v FROM k WHERE a = 'x' AND b > 1"#, r#"'x2'"#),
        (r#"SELECT v FROM k WHERE b = 1"#, r#"'x1'; 'y1'"#),
        (r#"SELECT v FROM k WHERE (a, b) = ('y', 1)"#, r#"'y1'"#),
        (r#"SELECT v FROM k WHERE a IN ('z', 'y')"#, r#"'y1'; NULL"#),
        (
            r#"SELECT u.id, p.id FROM u JOIN p ON p.uid = u.id"#,
            r#"1,10; 1,11; 2,12; 5,14"#,
        ),
        (
            r#"SELECT u.id, p.id FROM u LEFT JOIN p ON p.uid = u.id AND p.n > 1.9"#,
            r#"1,11; 2,NULL; 3,NULL; 4,NULL; 5,14"#,
        ),
        (
            r#"SELECT u.id, p.id FROM u LEFT JOIN p ON p.uid = u.id WHERE p.id IS NULL"#,
            r#"3,NULL; 4,NULL"#,
        ),
        (
            r#"SELECT u.id, p.id FROM u LEFT JOIN p ON p.uid = u.id WHERE p.n > 1.9"#,
            r#"1,11; 5,14"#,
        ),
        (
            r#"SELECT u.id, p.id FROM u LEFT JOIN p ON p.uid = u.id WHERE coalesce(p.n, 9) > 5"#,
            r#"2,12; 3,NULL; 4,NULL"#,
        ),
        (
            r#"SELECT p.id, u.id FROM u RIGHT JOIN p ON p.uid = u.id"#,
            r#"10,1; 11,1; 12,2; 13,NULL; 14,5; 15,NULL"#,
        ),
        (
            r#"SELECT u.id, p.id FROM u FULL JOIN p ON p.uid = u.id"#,
            r#"1,10; 1,11; 2,12; 3,NULL; 4,NULL; 5,14; NULL,13; NULL,15"#,
        ),
        (
            r#"SELECT u.id, p.id, k.v FROM u, p, k WHERE p.uid = u.id AND k.b = u.id AND k.a = 'x'"#,
            r#"1,10,'x1'; 1,11,'x1'; 2,12,'x2'"#,
        ),
        (
            r#"SELECT a.id, b.id FROM u a JOIN u b ON a.name = b.name AND a.id < b.id"#,
            r#"1,5"#,
        ),
        (
            r#"SELECT a.id, b.id FROM u a JOIN u b ON a.age IS b.age WHERE a.id <> b.id"#,
            r#"1,5; 5,1"#,
        ),
        (
            r#"SELECT count(*) FROM u JOIN p ON u.id = p.uid OR u.name = p.tag"#,
            r#"4"#,
        ),
        (
            r#"SELECT id, n FROM p ORDER BY n DESC LIMIT 2"#,
            r#"15,6.0; 14,5.0"#,
        ),
        (
            r#"SELECT id FROM p ORDER BY id LIMIT 2 OFFSET 3"#,
            r#"13; 14"#,
        ),
        (
            r#"SELECT u.id, p.id FROM u JOIN p ON p.uid = u.id ORDER BY p.id DESC LIMIT 2"#,
            r#"5,14; 2,12"#,
        ),
        (
            r#"SELECT DISTINCT city FROM u ORDER BY city LIMIT 2"#,
            r#"NULL; 'Oslo'"#,
        ),
        (
            r#"SELECT (SELECT p.id FROM p WHERE p.uid = u.id ORDER BY p.n DESC) FROM u ORDER BY id"#,
            r#"11; 12; NULL; NULL; 14"#,
        ),
        (
            r#"SELECT id FROM u LEFT JOIN (SELECT uid, sum(n) s FROM p GROUP BY uid) q ON q.uid = u.id WHERE q.s > 3"#,
            r#"1; 5"#,
        ),
        (
            r#"SELECT u.id FROM u WHERE missing = 1"#,
            r#"error: no such column: missing"#,
        ),
    ];
    check(&setup, &cases, None);
}

/// `WHERE ... ORDER BY ... LIMIT` over a rowid range, an index range and one key of an index.
#[test]
fn ordered_limits_match_sqlite() {
    let setup = [
        r#"CREATE TABLE m(id INTEGER PRIMARY KEY, room TEXT, at INT, who TEXT COLLATE NOCASE)"#,
        r#"CREATE INDEX m_room_at ON m(room, at)"#,
        r#"CREATE INDEX m_at ON m(at DESC)"#,
        r#"CREATE INDEX m_who ON m(who)"#,
        r#"INSERT INTO m VALUES(1,'x',50,'Al'),(2,'y',NULL,'bo'),(3,'x',30,'AL'),(4,'x',NULL,'cy'),(5,'y',10,NULL),(6,'x',40,'Bo'),(7,'x',20,'al'),(9,'y',60,'dee')"#,
    ];
    let cases = [
        (
            r#"SELECT id FROM m WHERE id > 3 ORDER BY id LIMIT 2"#,
            r#"4; 5"#,
        ),
        (
            r#"SELECT id FROM m WHERE id < 8 ORDER BY id DESC LIMIT 3"#,
            r#"7; 6; 5"#,
        ),
        (
            r#"SELECT id FROM m WHERE id <= 7.5 ORDER BY id DESC LIMIT 1"#,
            r#"7"#,
        ),
        (
            r#"SELECT id FROM m WHERE id BETWEEN 2 AND 6 ORDER BY id DESC LIMIT 2 OFFSET 1"#,
            r#"5; 4"#,
        ),
        (
            r#"SELECT id FROM m WHERE who LIKE '%o' ORDER BY id DESC LIMIT 1"#,
            r#"6"#,
        ),
        (
            r#"SELECT id, at FROM m WHERE at > 20 ORDER BY at LIMIT 2"#,
            r#"3,30; 6,40"#,
        ),
        (
            r#"SELECT id, at FROM m WHERE at > 20 ORDER BY at DESC LIMIT 2"#,
            r#"9,60; 1,50"#,
        ),
        (
            r#"SELECT id, at FROM m WHERE at <= 40 ORDER BY at LIMIT 10"#,
            r#"5,10; 7,20; 3,30; 6,40"#,
        ),
        (
            r#"SELECT id, at FROM m WHERE at < 40 ORDER BY at DESC LIMIT 10"#,
            r#"3,30; 7,20; 5,10"#,
        ),
        (
            r#"SELECT id, at FROM m WHERE room = 'x' ORDER BY at LIMIT 3"#,
            r#"4,NULL; 7,20; 3,30"#,
        ),
        (
            r#"SELECT id, at FROM m WHERE room = 'x' ORDER BY at DESC LIMIT 5"#,
            r#"1,50; 6,40; 3,30; 7,20; 4,NULL"#,
        ),
        (
            r#"SELECT id, at FROM m WHERE room = 'x' ORDER BY at DESC NULLS FIRST LIMIT 2"#,
            r#"4,NULL; 1,50"#,
        ),
        (
            r#"SELECT id FROM m WHERE at = 30 ORDER BY id DESC LIMIT 3"#,
            r#"3"#,
        ),
        (
            r#"SELECT id FROM m WHERE who = 'AL' ORDER BY id DESC LIMIT 2"#,
            r#"7; 3"#,
        ),
        (
            r#"SELECT id FROM m WHERE who = 'AL' ORDER BY id LIMIT 2"#,
            r#"1; 3"#,
        ),
        (
            r#"SELECT id, who FROM m WHERE who > 'al' ORDER BY who, id LIMIT 2"#,
            r#"2,'bo'; 6,'Bo'"#,
        ),
        (
            r#"SELECT who FROM m WHERE who >= 'b' ORDER BY who COLLATE BINARY LIMIT 2"#,
            r#"'Bo'; 'bo'"#,
        ),
        (
            r#"SELECT id AS k FROM m WHERE id > 2 ORDER BY k DESC LIMIT 2"#,
            r#"9; 7"#,
        ),
        (
            r#"SELECT at, id FROM m WHERE id > 2 AND at > 0 ORDER BY 1 LIMIT 2"#,
            r#"10,5; 20,7"#,
        ),
        (
            r#"SELECT -id AS id FROM m WHERE m.id > 2 ORDER BY id LIMIT 2"#,
            r#"-9; -7"#,
        ),
        (
            r#"SELECT id FROM m WHERE id > 3 ORDER BY id LIMIT 0"#,
            r#""#,
        ),
        (
            r#"SELECT id FROM m WHERE id > 100 ORDER BY id DESC LIMIT 2"#,
            r#""#,
        ),
        (
            r#"SELECT (SELECT id FROM m WHERE id < 5 ORDER BY id DESC), EXISTS (SELECT 1 FROM m WHERE at > 55)"#,
            r#"4,1"#,
        ),
    ];
    check(&setup, &cases, None);
}

/// Each queued row goes through every recursive term before the next one, and a reader that stops early ends an endless recursion.
#[test]
fn recursive_rows_come_in_sqlite_order() {
    let setup = [
        r#"CREATE TABLE e(id INTEGER PRIMARY KEY, p INT, n TEXT COLLATE NOCASE)"#,
        r#"CREATE INDEX ep ON e(p)"#,
        r#"INSERT INTO e VALUES(1,NULL,'r'),(2,3,'a'),(3,1,'b'),(4,1,'c'),(5,4,'d'),(6,3,'e'),(7,4,'f'),(8,2,'g'),(9,5,'h'),(10,2,'i'),(11,3,'j')"#,
        r#"CREATE VIEW naturals AS WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM c) SELECT i FROM c"#,
    ];
    let cases = [
        (
            r#"WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i*2 FROM c WHERE i<20 UNION ALL SELECT i*2+1 FROM c WHERE i<20 LIMIT 12) SELECT i FROM c"#,
            r#"1; 10; 11; 12; 2; 3; 4; 5; 6; 7; 8; 9"#,
        ),
        (
            r#"WITH RECURSIVE c(i) AS (SELECT 1 UNION SELECT i*2%11 FROM c UNION SELECT (i*3+1)%11 FROM c) SELECT group_concat(i) FROM c"#,
            r#"'1,2,4,7,8,3,0,5,6,10,9'"#,
        ),
        (
            r#"WITH RECURSIVE c(i,n) AS (SELECT id,n FROM e WHERE p IS NULL UNION ALL SELECT e.id,e.n FROM e JOIN c ON e.p=c.i) SELECT group_concat(i) FROM c"#,
            r#"'1,3,4,2,6,11,5,7,8,10,9'"#,
        ),
        (
            r#"WITH RECURSIVE c(i,n) AS (SELECT id,n FROM e WHERE p IS NULL UNION ALL SELECT e.id,e.n FROM c JOIN e ON e.p=c.i LIMIT 6) SELECT i FROM c"#,
            r#"1; 11; 2; 3; 4; 6"#,
        ),
        (
            r#"WITH RECURSIVE c(i,d) AS (SELECT id,0 FROM e WHERE id<4 UNION ALL SELECT e.id,d+1 FROM c LEFT JOIN e ON e.p=c.i WHERE d<2) SELECT group_concat(coalesce(i,'-')||d) FROM c"#,
            r#"'10,20,30,31,41,81,101,21,61,111,22,62,112,52,72,-2,-2,82,102,-2,-2'"#,
        ),
        (
            r#"WITH RECURSIVE c(i,d) AS (SELECT 1,0 UNION ALL SELECT e.id,d+1 FROM e JOIN c ON e.p=c.i UNION ALL SELECT i+100,9 FROM c WHERE d=1) SELECT group_concat(i) FROM c"#,
            r#"'1,3,4,2,6,11,103,5,7,104,8,10,9'"#,
        ),
        (
            r#"WITH RECURSIVE c(i,d) AS (SELECT 1,0 UNION ALL SELECT e.id,d+1 FROM e JOIN c ON e.p=c.i ORDER BY 2 DESC) SELECT group_concat(i) FROM c"#,
            r#"'1,3,2,8,10,6,11,4,5,9,7'"#,
        ),
        (
            r#"WITH RECURSIVE c(t,d) AS (SELECT 'a',0 UNION SELECT n,1 FROM e JOIN c ON e.id<4 AND d=0 UNION SELECT upper(t),d FROM c) SELECT t,d FROM c"#,
            r#"'a',0; 'a',1; 'b',1; 'r',1"#,
        ),
        (
            r#"WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM c) SELECT i FROM c LIMIT 3"#,
            r#"1; 2; 3"#,
        ),
        (
            r#"WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM c) SELECT i*2 FROM c WHERE i%3=0 LIMIT 2 OFFSET 1"#,
            r#"12; 18"#,
        ),
        (
            r#"WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM c) SELECT EXISTS(SELECT 1 FROM c WHERE i>50)"#,
            r#"1"#,
        ),
        (
            r#"WITH RECURSIVE c(i) AS (SELECT 5 UNION ALL SELECT i+1 FROM c ORDER BY 1 DESC) SELECT i FROM (SELECT i FROM c) LIMIT 3"#,
            r#"5; 6; 7"#,
        ),
        (
            r#"WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM c) SELECT 7"#,
            r#"7"#,
        ),
        (r#"SELECT i FROM naturals LIMIT 2"#, r#"1; 2"#),
        (
            r#"WITH RECURSIVE c(i) AS (VALUES(1),(2),(3) UNION ALL SELECT i+3 FROM c LIMIT 2) SELECT i FROM c"#,
            r#"1; 2"#,
        ),
        (
            r#"WITH RECURSIVE c(i) AS (VALUES(1),(2),(3) UNION ALL SELECT i+3 FROM c LIMIT 3 OFFSET 2) SELECT i FROM c"#,
            r#"3; 4; 5"#,
        ),
        (
            r#"WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM c LIMIT 150000) SELECT count(*), max(i) FROM c"#,
            r#"150000,150000"#,
        ),
    ];
    check(&setup, &cases, None);
}

/// `ORDER BY` of a compound: aliases first, then expressions, `SELECT` by `SELECT`.
#[test]
fn compound_order_by_uses_the_leftmost_select_that_matches() {
    let setup = [
        r#"CREATE TABLE x(a INT, b INT, c TEXT)"#,
        r#"INSERT INTO x VALUES(1,9,'q'),(2,8,'p'),(3,7,'o')"#,
        r#"CREATE TABLE y(b INT, a INT, z TEXT)"#,
        r#"INSERT INTO y VALUES(5,6,'r'),(4,1,'s')"#,
    ];
    let cases = [
        (
            r#"SELECT 1,a FROM x UNION ALL SELECT y.b AS a,a AS q FROM y ORDER BY b"#,
            r#"1,1; 1,2; 1,3; 4,1; 5,6"#,
        ),
        (
            r#"SELECT a AS b,b AS a FROM x UNION ALL SELECT a,b FROM y ORDER BY a"#,
            r#"1,4; 6,5; 3,7; 2,8; 1,9"#,
        ),
        (
            r#"SELECT 1,a FROM x UNION ALL SELECT a+1,b FROM y ORDER BY a+1"#,
            r#"1,1; 1,2; 1,3; 2,4; 7,5"#,
        ),
        (
            r#"SELECT 1,x.a FROM x UNION ALL SELECT a,2 FROM y ORDER BY a"#,
            r#"1,1; 1,2; 6,2; 1,2; 1,3"#,
        ),
        (
            r#"SELECT a,b FROM x UNION ALL SELECT y.b,y.a FROM y ORDER BY y.a"#,
            r#"4,1; 5,6; 3,7; 2,8; 1,9"#,
        ),
        (
            r#"SELECT a,b FROM x UNION ALL SELECT a,b FROM y ORDER BY a+1"#,
            r#"error: 1st ORDER BY term does not match any column in the result set"#,
        ),
        (
            r#"SELECT b,count(*) FROM x GROUP BY b UNION ALL SELECT a,b FROM y ORDER BY count(*) DESC,1"#,
            r#"6,5; 1,4; 7,1; 8,1; 9,1"#,
        ),
        (
            r#"SELECT * FROM x UNION ALL SELECT b,a,z FROM y ORDER BY z DESC"#,
            r#"4,1,'s'; 5,6,'r'; 1,9,'q'; 2,8,'p'; 3,7,'o'"#,
        ),
        (
            r#"SELECT a,b FROM x UNION ALL SELECT a,b FROM y ORDER BY nope"#,
            r#"error: 1st ORDER BY term does not match any column in the result set"#,
        ),
    ];
    check(&setup, &cases, None);
}

/// A real column wins over a result alias of the same name.
#[test]
fn where_can_use_result_aliases_like_sqlite() {
    let setup = [
        r#"CREATE TABLE u(id INTEGER PRIMARY KEY, name TEXT COLLATE NOCASE, age INT, city TEXT)"#,
        r#"CREATE INDEX u_name ON u(name)"#,
        r#"CREATE INDEX u_city_age ON u(city, age)"#,
        r#"INSERT INTO u VALUES(1,'Ann',30,'Oslo'),(2,'bob',25,'Rome'),(3,'Cat',NULL,'Oslo'),(4,'dan',41,NULL),(5,'ann',30,'Rome')"#,
        r#"CREATE TABLE p(id INTEGER PRIMARY KEY, uid INT, tag, n REAL)"#,
        r#"CREATE INDEX p_uid ON p(uid)"#,
        r#"CREATE INDEX p_tag ON p(tag)"#,
        r#"INSERT INTO p VALUES(10,1,'a',1.5),(11,1,2,2.0),(12,2,'2',NULL),(13,NULL,2.0,4.0),(14,5,'A',5.0),(15,99,NULL,6.0)"#,
        r#"CREATE TABLE k(a TEXT, b INT, v, PRIMARY KEY(a, b)) WITHOUT ROWID"#,
        r#"INSERT INTO k VALUES('x',1,'x1'),('x',2,'x2'),('y',1,'y1'),('z',3,NULL)"#,
    ];
    let cases = [
        (
            r#"SELECT id, age * 2 AS twice FROM u WHERE twice > 55"#,
            r#"1,60; 4,82; 5,60"#,
        ),
        (
            r#"SELECT id, age + 1 AS age FROM u WHERE age = 30"#,
            r#"1,31; 5,31"#,
        ),
        (r#"SELECT id AS x FROM u WHERE x = 2"#, r#"2"#),
        (
            r#"SELECT id, upper(city) c FROM u WHERE c = 'ROME'"#,
            r#"2,'ROME'; 5,'ROME'"#,
        ),
        (
            r#"SELECT sum(age) AS n FROM u WHERE n > 1 GROUP BY city"#,
            r#"error: misuse of aggregate: sum()"#,
        ),
        (
            r#"SELECT id, (SELECT count(*) FROM p WHERE uid = u.id) AS posts FROM u WHERE posts > 1"#,
            r#"1,2"#,
        ),
    ];
    check(&setup, &cases, None);
}

/// Which row supplies the bare columns of an aggregate query.
#[test]
fn min_max_and_group_rows_match_sqlite() {
    let setup = [
        r#"CREATE TABLE u(id INTEGER PRIMARY KEY, name TEXT COLLATE NOCASE, age INT, city TEXT)"#,
        r#"CREATE INDEX u_name ON u(name)"#,
        r#"CREATE INDEX u_city_age ON u(city, age)"#,
        r#"INSERT INTO u VALUES(1,'Ann',30,'Oslo'),(2,'bob',25,'Rome'),(3,'Cat',NULL,'Oslo'),(4,'dan',41,NULL),(5,'ann',30,'Rome')"#,
        r#"CREATE TABLE p(id INTEGER PRIMARY KEY, uid INT, tag, n REAL)"#,
        r#"CREATE INDEX p_uid ON p(uid)"#,
        r#"CREATE INDEX p_tag ON p(tag)"#,
        r#"INSERT INTO p VALUES(10,1,'a',1.5),(11,1,2,2.0),(12,2,'2',NULL),(13,NULL,2.0,4.0),(14,5,'A',5.0),(15,99,NULL,6.0)"#,
        r#"CREATE TABLE k(a TEXT, b INT, v, PRIMARY KEY(a, b)) WITHOUT ROWID"#,
        r#"INSERT INTO k VALUES('x',1,'x1'),('x',2,'x2'),('y',1,'y1'),('z',3,NULL)"#,
        r#"CREATE TABLE g(a, b, c)"#,
        r#"INSERT INTO g VALUES(1,NULL,'n'),(1.0,5,'five'),(1,3,'three'),(2,7,'seven'),(2,7,'again')"#,
    ];
    let cases = [
        (r#"SELECT max(id), min(id) FROM u"#, r#"5,1"#),
        (r#"SELECT max(id) FROM u WHERE id < 3"#, r#"2"#),
        (r#"SELECT min(name) FROM u"#, r#"'Ann'"#),
        (r#"SELECT max(age), id FROM u"#, r#"41,4"#),
        (r#"SELECT min(age), id FROM u"#, r#"25,2"#),
        (r#"SELECT max(id) FROM p WHERE 0"#, r#"NULL"#),
        (r#"SELECT max(uid), min(uid) FROM p"#, r#"99,1"#),
        (r#"SELECT max(n) FROM p"#, r#"6.0"#),
        (r#"SELECT max(a), max(b) FROM k"#, r#"'z',3"#),
        (
            r#"SELECT a, c, max(b) FROM g GROUP BY a"#,
            r#"1.0,'five',5; 2,'seven',7"#,
        ),
        (
            r#"SELECT a, c, min(b) FROM g GROUP BY a"#,
            r#"1,'three',3; 2,'seven',7"#,
        ),
        (
            r#"SELECT a, c FROM g GROUP BY a HAVING max(b) > 1"#,
            r#"1.0,'five'; 2,'seven'"#,
        ),
        (r#"SELECT c, min(b), max(b) FROM g"#, r#"'seven',3,7"#),
        (
            r#"SELECT a, c FROM g GROUP BY a ORDER BY max(b) DESC"#,
            r#"2,'seven'; 1.0,'five'"#,
        ),
        (
            r#"SELECT a + 1, c, max(b) FROM g GROUP BY a + 1"#,
            r#"2,'five',5; 3,'seven',7"#,
        ),
        (
            r#"SELECT a + 1 AS k, max(b) FROM g GROUP BY k"#,
            r#"2,5; 3,7"#,
        ),
        (
            r#"SELECT c, count(*) FROM g GROUP BY a"#,
            r#"'n',3; 'seven',2"#,
        ),
    ];
    check(&setup, &cases, None);
}

/// Numbers in ORDER BY and GROUP BY.
#[test]
fn result_positions_match_sqlite() {
    let setup = [
        r#"CREATE TABLE u(id INTEGER PRIMARY KEY, name TEXT COLLATE NOCASE, age INT, city TEXT)"#,
        r#"CREATE INDEX u_name ON u(name)"#,
        r#"CREATE INDEX u_city_age ON u(city, age)"#,
        r#"INSERT INTO u VALUES(1,'Ann',30,'Oslo'),(2,'bob',25,'Rome'),(3,'Cat',NULL,'Oslo'),(4,'dan',41,NULL),(5,'ann',30,'Rome')"#,
        r#"CREATE TABLE p(id INTEGER PRIMARY KEY, uid INT, tag, n REAL)"#,
        r#"CREATE INDEX p_uid ON p(uid)"#,
        r#"CREATE INDEX p_tag ON p(tag)"#,
        r#"INSERT INTO p VALUES(10,1,'a',1.5),(11,1,2,2.0),(12,2,'2',NULL),(13,NULL,2.0,4.0),(14,5,'A',5.0),(15,99,NULL,6.0)"#,
        r#"CREATE TABLE k(a TEXT, b INT, v, PRIMARY KEY(a, b)) WITHOUT ROWID"#,
        r#"INSERT INTO k VALUES('x',1,'x1'),('x',2,'x2'),('y',1,'y1'),('z',3,NULL)"#,
    ];
    let cases = [
        (
            r#"SELECT name, id FROM u ORDER BY 2 DESC LIMIT 2"#,
            r#"'ann',5; 'dan',4"#,
        ),
        (
            r#"SELECT name, id FROM u ORDER BY +2 DESC LIMIT 2"#,
            r#"'ann',5; 'dan',4"#,
        ),
        (
            r#"SELECT id FROM u ORDER BY 2"#,
            r#"error: 1st ORDER BY term out of range - should be between 1 and 1"#,
        ),
        (
            r#"SELECT id FROM u ORDER BY -1"#,
            r#"error: 1st ORDER BY term out of range - should be between 1 and 1"#,
        ),
        (
            r#"SELECT id FROM u ORDER BY 0x2"#,
            r#"error: 1st ORDER BY term out of range - should be between 1 and 1"#,
        ),
        (r#"SELECT count(*) FROM u ORDER BY 5000000000"#, r#"5"#),
        (r#"SELECT count(*) FROM u GROUP BY 5000000000"#, r#"5"#),
        (
            r#"SELECT id FROM u GROUP BY 3"#,
            r#"error: 1st GROUP BY term out of range - should be between 1 and 1"#,
        ),
        (
            r#"SELECT 1 UNION SELECT 2 ORDER BY 5000000000"#,
            r#"error: 1st ORDER BY term does not match any column in the result set"#,
        ),
    ];
    check(&setup, &cases, None);
}

/// Editing one key must not reformat the numbers in the others.
#[test]
fn json_numbers_keep_their_text() {
    let setup = [];
    let cases = [
        (
            r#"SELECT json('{"id":12345678901234567890,"p":1.50,"e":1E5,"z":-0.0}')"#,
            r#"'{"id":12345678901234567890,"p":1.50,"e":1E5,"z":-0.0}'"#,
        ),
        (
            r#"SELECT json_set('{"id":12345678901234567890,"p":1.50}', '$.x', 1)"#,
            r#"'{"id":12345678901234567890,"p":1.50,"x":1}'"#,
        ),
        (
            r#"SELECT json_remove('[1.10,-0,2]', '$[2]')"#,
            r#"'[1.10,-0]'"#,
        ),
        (
            r#"SELECT json_extract('[1.50,1e2,-0,12345678901234567890]', '$[0]', '$[1]')"#,
            r#"'[1.50,1e2]'"#,
        ),
        (
            r#"SELECT json_extract('[1.50]', '$[0]'), typeof(json_extract('[-0]', '$[0]')), json_type('[12345678901234567890]', '$[0]')"#,
            r#"1.5,'integer','integer'"#,
        ),
        (
            r#"SELECT '[1.50,{"a":2.0}]' -> '$[1]', '[1.50]' ->> 0"#,
            r#"'{"a":2.0}',1.5"#,
        ),
        (
            r#"SELECT json('[Infinity,-Infinity]')"#,
            r#"'[9e999,-9e999]'"#,
        ),
        (
            r#"SELECT value, type, atom FROM json_each('[1.50,2,3.0]') ORDER BY key"#,
            r#"1.5,'real',1.5; 2,'integer',2; 3.0,'real',3.0"#,
        ),
        (
            r#"SELECT json_valid('[1]', NULL)"#,
            r#"error: FLAGS parameter to json_valid() must be between 1 and 15"#,
        ),
    ];
    check(&setup, &cases, None);
}

/// `UPDATE`/`DELETE` find their rows through the same planner as `SELECT`.
#[test]
fn indexed_update_and_delete_match_sqlite() {
    let setup = [
        r#"CREATE TABLE u(id INTEGER PRIMARY KEY, name TEXT COLLATE NOCASE, age INT, city TEXT)"#,
        r#"CREATE INDEX u_name ON u(name)"#,
        r#"CREATE INDEX u_city_age ON u(city, age)"#,
        r#"INSERT INTO u VALUES(1,'Ann',30,'Oslo'),(2,'bob',25,'Rome'),(3,'Cat',NULL,'Oslo'),(4,'dan',41,NULL),(5,'ann',30,'Rome')"#,
        r#"CREATE TABLE p(id INTEGER PRIMARY KEY, uid INT, tag, n REAL)"#,
        r#"CREATE INDEX p_uid ON p(uid)"#,
        r#"CREATE INDEX p_tag ON p(tag)"#,
        r#"INSERT INTO p VALUES(10,1,'a',1.5),(11,1,2,2.0),(12,2,'2',NULL),(13,NULL,2.0,4.0),(14,5,'A',5.0),(15,99,NULL,6.0)"#,
        r#"CREATE TABLE k(a TEXT, b INT, v, PRIMARY KEY(a, b)) WITHOUT ROWID"#,
        r#"INSERT INTO k VALUES('x',1,'x1'),('x',2,'x2'),('y',1,'y1'),('z',3,NULL)"#,
        r#"CREATE TRIGGER k_ins AFTER INSERT ON k BEGIN UPDATE u SET age = new.b WHERE id = new.b; DELETE FROM p WHERE uid = new.b OR tag = new.v; END"#,
    ];
    let cases = [
        (
            r#"UPDATE u SET age = 0 WHERE id IN (1, 5, 9)"#,
            r#"-> 'k','x',1,'x1',NULL; 'k','x',2,'x2',NULL; 'k','y',1,'y1',NULL; 'k','z',3,NULL,NULL; 'p',10,1,'a',1.5; 'p',11,1,2,2.0; 'p',12,2,'2',NULL; 'p',13,NULL,2.0,4.0; 'p',14,5,'A',5.0; 'p',15,99,NULL,6.0; 'u',1,'Ann',0,'Oslo'; 'u',2,'bob',25,'Rome'; 'u',3,'Cat',NULL,'Oslo'; 'u',4,'dan',41,NULL; 'u',5,'ann',0,'Rome'"#,
        ),
        (
            r#"UPDATE u SET age = 0 WHERE name = 'ANN'"#,
            r#"-> 'k','x',1,'x1',NULL; 'k','x',2,'x2',NULL; 'k','y',1,'y1',NULL; 'k','z',3,NULL,NULL; 'p',10,1,'a',1.5; 'p',11,1,2,2.0; 'p',12,2,'2',NULL; 'p',13,NULL,2.0,4.0; 'p',14,5,'A',5.0; 'p',15,99,NULL,6.0; 'u',1,'Ann',0,'Oslo'; 'u',2,'bob',25,'Rome'; 'u',3,'Cat',NULL,'Oslo'; 'u',4,'dan',41,NULL; 'u',5,'ann',0,'Rome'"#,
        ),
        (
            r#"UPDATE u SET id = id + 1 WHERE id >= 4"#,
            r#"error: UNIQUE constraint failed: u.id -> 'k','x',1,'x1',NULL; 'k','x',2,'x2',NULL; 'k','y',1,'y1',NULL; 'k','z',3,NULL,NULL; 'p',10,1,'a',1.5; 'p',11,1,2,2.0; 'p',12,2,'2',NULL; 'p',13,NULL,2.0,4.0; 'p',14,5,'A',5.0; 'p',15,99,NULL,6.0; 'u',1,'Ann',30,'Oslo'; 'u',2,'bob',25,'Rome'; 'u',3,'Cat',NULL,'Oslo'; 'u',4,'dan',41,NULL; 'u',5,'ann',30,'Rome'"#,
        ),
        (
            r#"UPDATE u SET city = 'Rome' WHERE city = 'Oslo'"#,
            r#"-> 'k','x',1,'x1',NULL; 'k','x',2,'x2',NULL; 'k','y',1,'y1',NULL; 'k','z',3,NULL,NULL; 'p',10,1,'a',1.5; 'p',11,1,2,2.0; 'p',12,2,'2',NULL; 'p',13,NULL,2.0,4.0; 'p',14,5,'A',5.0; 'p',15,99,NULL,6.0; 'u',1,'Ann',30,'Rome'; 'u',2,'bob',25,'Rome'; 'u',3,'Cat',NULL,'Rome'; 'u',4,'dan',41,NULL; 'u',5,'ann',30,'Rome'"#,
        ),
        (
            r#"UPDATE u SET age = 1 WHERE id = 2 OR city = 'Oslo' OR name = 'dan'"#,
            r#"-> 'k','x',1,'x1',NULL; 'k','x',2,'x2',NULL; 'k','y',1,'y1',NULL; 'k','z',3,NULL,NULL; 'p',10,1,'a',1.5; 'p',11,1,2,2.0; 'p',12,2,'2',NULL; 'p',13,NULL,2.0,4.0; 'p',14,5,'A',5.0; 'p',15,99,NULL,6.0; 'u',1,'Ann',1,'Oslo'; 'u',2,'bob',1,'Rome'; 'u',3,'Cat',1,'Oslo'; 'u',4,'dan',1,NULL; 'u',5,'ann',30,'Rome'"#,
        ),
        (
            r#"UPDATE p SET n = 0 WHERE uid IN (SELECT id FROM u WHERE city = 'Rome')"#,
            r#"-> 'k','x',1,'x1',NULL; 'k','x',2,'x2',NULL; 'k','y',1,'y1',NULL; 'k','z',3,NULL,NULL; 'p',10,1,'a',1.5; 'p',11,1,2,2.0; 'p',12,2,'2',0.0; 'p',13,NULL,2.0,4.0; 'p',14,5,'A',0.0; 'p',15,99,NULL,6.0; 'u',1,'Ann',30,'Oslo'; 'u',2,'bob',25,'Rome'; 'u',3,'Cat',NULL,'Oslo'; 'u',4,'dan',41,NULL; 'u',5,'ann',30,'Rome'"#,
        ),
        (
            r#"UPDATE p SET uid = (SELECT id FROM u WHERE u.id > p.uid ORDER BY id LIMIT 1) WHERE uid < 5"#,
            r#"-> 'k','x',1,'x1',NULL; 'k','x',2,'x2',NULL; 'k','y',1,'y1',NULL; 'k','z',3,NULL,NULL; 'p',10,2,'a',1.5; 'p',11,2,2,2.0; 'p',12,3,'2',NULL; 'p',13,NULL,2.0,4.0; 'p',14,5,'A',5.0; 'p',15,99,NULL,6.0; 'u',1,'Ann',30,'Oslo'; 'u',2,'bob',25,'Rome'; 'u',3,'Cat',NULL,'Oslo'; 'u',4,'dan',41,NULL; 'u',5,'ann',30,'Rome'"#,
        ),
        (
            r#"WITH q(i) AS (SELECT 1 UNION ALL SELECT 2) UPDATE p SET n = -1 WHERE uid IN (SELECT i FROM q)"#,
            r#"-> 'k','x',1,'x1',NULL; 'k','x',2,'x2',NULL; 'k','y',1,'y1',NULL; 'k','z',3,NULL,NULL; 'p',10,1,'a',-1.0; 'p',11,1,2,-1.0; 'p',12,2,'2',-1.0; 'p',13,NULL,2.0,4.0; 'p',14,5,'A',5.0; 'p',15,99,NULL,6.0; 'u',1,'Ann',30,'Oslo'; 'u',2,'bob',25,'Rome'; 'u',3,'Cat',NULL,'Oslo'; 'u',4,'dan',41,NULL; 'u',5,'ann',30,'Rome'"#,
        ),
        (
            r#"UPDATE k SET v = 'new' WHERE a = 'x' AND b = 2"#,
            r#"-> 'k','x',1,'x1',NULL; 'k','x',2,'new',NULL; 'k','y',1,'y1',NULL; 'k','z',3,NULL,NULL; 'p',10,1,'a',1.5; 'p',11,1,2,2.0; 'p',12,2,'2',NULL; 'p',13,NULL,2.0,4.0; 'p',14,5,'A',5.0; 'p',15,99,NULL,6.0; 'u',1,'Ann',30,'Oslo'; 'u',2,'bob',25,'Rome'; 'u',3,'Cat',NULL,'Oslo'; 'u',4,'dan',41,NULL; 'u',5,'ann',30,'Rome'"#,
        ),
        (
            r#"UPDATE k SET b = b + 1 WHERE a = 'x'"#,
            r#"error: UNIQUE constraint failed: k.a, k.b -> 'k','x',1,'x1',NULL; 'k','x',2,'x2',NULL; 'k','y',1,'y1',NULL; 'k','z',3,NULL,NULL; 'p',10,1,'a',1.5; 'p',11,1,2,2.0; 'p',12,2,'2',NULL; 'p',13,NULL,2.0,4.0; 'p',14,5,'A',5.0; 'p',15,99,NULL,6.0; 'u',1,'Ann',30,'Oslo'; 'u',2,'bob',25,'Rome'; 'u',3,'Cat',NULL,'Oslo'; 'u',4,'dan',41,NULL; 'u',5,'ann',30,'Rome'"#,
        ),
        (
            r#"UPDATE k SET a = 'w' WHERE a > 'x'"#,
            r#"-> 'k','w',1,'y1',NULL; 'k','w',3,NULL,NULL; 'k','x',1,'x1',NULL; 'k','x',2,'x2',NULL; 'p',10,1,'a',1.5; 'p',11,1,2,2.0; 'p',12,2,'2',NULL; 'p',13,NULL,2.0,4.0; 'p',14,5,'A',5.0; 'p',15,99,NULL,6.0; 'u',1,'Ann',30,'Oslo'; 'u',2,'bob',25,'Rome'; 'u',3,'Cat',NULL,'Oslo'; 'u',4,'dan',41,NULL; 'u',5,'ann',30,'Rome'"#,
        ),
        (
            r#"DELETE FROM k WHERE a = 'x'"#,
            r#"-> 'k','y',1,'y1',NULL; 'k','z',3,NULL,NULL; 'p',10,1,'a',1.5; 'p',11,1,2,2.0; 'p',12,2,'2',NULL; 'p',13,NULL,2.0,4.0; 'p',14,5,'A',5.0; 'p',15,99,NULL,6.0; 'u',1,'Ann',30,'Oslo'; 'u',2,'bob',25,'Rome'; 'u',3,'Cat',NULL,'Oslo'; 'u',4,'dan',41,NULL; 'u',5,'ann',30,'Rome'"#,
        ),
        (
            r#"DELETE FROM k WHERE b = 1"#,
            r#"-> 'k','x',2,'x2',NULL; 'k','z',3,NULL,NULL; 'p',10,1,'a',1.5; 'p',11,1,2,2.0; 'p',12,2,'2',NULL; 'p',13,NULL,2.0,4.0; 'p',14,5,'A',5.0; 'p',15,99,NULL,6.0; 'u',1,'Ann',30,'Oslo'; 'u',2,'bob',25,'Rome'; 'u',3,'Cat',NULL,'Oslo'; 'u',4,'dan',41,NULL; 'u',5,'ann',30,'Rome'"#,
        ),
        (
            r#"DELETE FROM u WHERE id IN (SELECT uid FROM p WHERE n > 1)"#,
            r#"-> 'k','x',1,'x1',NULL; 'k','x',2,'x2',NULL; 'k','y',1,'y1',NULL; 'k','z',3,NULL,NULL; 'p',10,1,'a',1.5; 'p',11,1,2,2.0; 'p',12,2,'2',NULL; 'p',13,NULL,2.0,4.0; 'p',14,5,'A',5.0; 'p',15,99,NULL,6.0; 'u',2,'bob',25,'Rome'; 'u',3,'Cat',NULL,'Oslo'; 'u',4,'dan',41,NULL"#,
        ),
        (
            r#"DELETE FROM u WHERE NOT EXISTS (SELECT 1 FROM p WHERE p.uid = u.id)"#,
            r#"-> 'k','x',1,'x1',NULL; 'k','x',2,'x2',NULL; 'k','y',1,'y1',NULL; 'k','z',3,NULL,NULL; 'p',10,1,'a',1.5; 'p',11,1,2,2.0; 'p',12,2,'2',NULL; 'p',13,NULL,2.0,4.0; 'p',14,5,'A',5.0; 'p',15,99,NULL,6.0; 'u',1,'Ann',30,'Oslo'; 'u',2,'bob',25,'Rome'; 'u',5,'ann',30,'Rome'"#,
        ),
        (
            r#"DELETE FROM p WHERE tag = 2"#,
            r#"-> 'k','x',1,'x1',NULL; 'k','x',2,'x2',NULL; 'k','y',1,'y1',NULL; 'k','z',3,NULL,NULL; 'p',10,1,'a',1.5; 'p',12,2,'2',NULL; 'p',14,5,'A',5.0; 'p',15,99,NULL,6.0; 'u',1,'Ann',30,'Oslo'; 'u',2,'bob',25,'Rome'; 'u',3,'Cat',NULL,'Oslo'; 'u',4,'dan',41,NULL; 'u',5,'ann',30,'Rome'"#,
        ),
        (
            r#"DELETE FROM p WHERE uid = NULL"#,
            r#"-> 'k','x',1,'x1',NULL; 'k','x',2,'x2',NULL; 'k','y',1,'y1',NULL; 'k','z',3,NULL,NULL; 'p',10,1,'a',1.5; 'p',11,1,2,2.0; 'p',12,2,'2',NULL; 'p',13,NULL,2.0,4.0; 'p',14,5,'A',5.0; 'p',15,99,NULL,6.0; 'u',1,'Ann',30,'Oslo'; 'u',2,'bob',25,'Rome'; 'u',3,'Cat',NULL,'Oslo'; 'u',4,'dan',41,NULL; 'u',5,'ann',30,'Rome'"#,
        ),
        (
            r#"DELETE FROM p WHERE n > 1.9 AND n < 5"#,
            r#"-> 'k','x',1,'x1',NULL; 'k','x',2,'x2',NULL; 'k','y',1,'y1',NULL; 'k','z',3,NULL,NULL; 'p',10,1,'a',1.5; 'p',12,2,'2',NULL; 'p',14,5,'A',5.0; 'p',15,99,NULL,6.0; 'u',1,'Ann',30,'Oslo'; 'u',2,'bob',25,'Rome'; 'u',3,'Cat',NULL,'Oslo'; 'u',4,'dan',41,NULL; 'u',5,'ann',30,'Rome'"#,
        ),
        (
            r#"INSERT INTO k VALUES('x', 5, 'A')"#,
            r#"-> 'k','x',1,'x1',NULL; 'k','x',2,'x2',NULL; 'k','x',5,'A',NULL; 'k','y',1,'y1',NULL; 'k','z',3,NULL,NULL; 'p',10,1,'a',1.5; 'p',11,1,2,2.0; 'p',12,2,'2',NULL; 'p',13,NULL,2.0,4.0; 'p',15,99,NULL,6.0; 'u',1,'Ann',30,'Oslo'; 'u',2,'bob',25,'Rome'; 'u',3,'Cat',NULL,'Oslo'; 'u',4,'dan',41,NULL; 'u',5,'ann',5,'Rome'"#,
        ),
        (
            r#"INSERT INTO k VALUES('n', 2, 2)"#,
            r#"-> 'k','n',2,2,NULL; 'k','x',1,'x1',NULL; 'k','x',2,'x2',NULL; 'k','y',1,'y1',NULL; 'k','z',3,NULL,NULL; 'p',10,1,'a',1.5; 'p',14,5,'A',5.0; 'p',15,99,NULL,6.0; 'u',1,'Ann',30,'Oslo'; 'u',2,'bob',2,'Rome'; 'u',3,'Cat',NULL,'Oslo'; 'u',4,'dan',41,NULL; 'u',5,'ann',30,'Rome'"#,
        ),
        (
            r#"UPDATE u SET age = 1 WHERE nope = 2"#,
            r#"error: no such column: nope -> 'k','x',1,'x1',NULL; 'k','x',2,'x2',NULL; 'k','y',1,'y1',NULL; 'k','z',3,NULL,NULL; 'p',10,1,'a',1.5; 'p',11,1,2,2.0; 'p',12,2,'2',NULL; 'p',13,NULL,2.0,4.0; 'p',14,5,'A',5.0; 'p',15,99,NULL,6.0; 'u',1,'Ann',30,'Oslo'; 'u',2,'bob',25,'Rome'; 'u',3,'Cat',NULL,'Oslo'; 'u',4,'dan',41,NULL; 'u',5,'ann',30,'Rome'"#,
        ),
        (
            r#"DELETE FROM u WHERE id = 77 AND nope = 2"#,
            r#"error: no such column: nope -> 'k','x',1,'x1',NULL; 'k','x',2,'x2',NULL; 'k','y',1,'y1',NULL; 'k','z',3,NULL,NULL; 'p',10,1,'a',1.5; 'p',11,1,2,2.0; 'p',12,2,'2',NULL; 'p',13,NULL,2.0,4.0; 'p',14,5,'A',5.0; 'p',15,99,NULL,6.0; 'u',1,'Ann',30,'Oslo'; 'u',2,'bob',25,'Rome'; 'u',3,'Cat',NULL,'Oslo'; 'u',4,'dan',41,NULL; 'u',5,'ann',30,'Rome'"#,
        ),
    ];
    check(
        &setup,
        &cases,
        Some(
            r#"SELECT 'u', id, name, age, city FROM u UNION ALL SELECT 'p', id, uid, tag, n FROM p UNION ALL SELECT 'k', a, b, v, NULL FROM k"#,
        ),
    );
}

/// Conditions on a derived table are applied inside it, which must not change any result.
#[test]
fn filters_reach_into_views_subqueries_and_ctes() {
    let setup = [
        r#"CREATE TABLE u(id INTEGER PRIMARY KEY, name TEXT COLLATE NOCASE, age INT, city TEXT)"#,
        r#"CREATE INDEX u_name ON u(name)"#,
        r#"CREATE INDEX u_city_age ON u(city, age)"#,
        r#"INSERT INTO u VALUES(1,'Ann',30,'Oslo'),(2,'bob',25,'Rome'),(3,'Cat',NULL,'Oslo'),(4,'dan',41,NULL),(5,'ann',30,'Rome')"#,
        r#"CREATE TABLE p(id INTEGER PRIMARY KEY, uid INT, tag, n REAL)"#,
        r#"CREATE INDEX p_uid ON p(uid)"#,
        r#"CREATE INDEX p_tag ON p(tag)"#,
        r#"INSERT INTO p VALUES(10,1,'a',1.5),(11,1,2,2.0),(12,2,'2',NULL),(13,NULL,2.0,4.0),(14,5,'A',5.0),(15,99,NULL,6.0)"#,
        r#"CREATE TABLE k(a TEXT, b INT, v, PRIMARY KEY(a, b)) WITHOUT ROWID"#,
        r#"INSERT INTO k VALUES('x',1,'x1'),('x',2,'x2'),('y',1,'y1'),('z',3,NULL)"#,
        r#"CREATE VIEW plain AS SELECT id AS k, name AS who, city, age + 1 AS next FROM u"#,
        r#"CREATE VIEW named(a, b, c) AS SELECT u.id, p.id, p.n FROM u LEFT JOIN p ON p.uid = u.id"#,
        r#"CREATE VIEW per_user AS SELECT uid, count(*) AS c, sum(n) AS total FROM p GROUP BY uid"#,
        r#"CREATE VIEW per_name AS SELECT name, count(*) AS c FROM u GROUP BY name"#,
        r#"CREATE VIEW top3 AS SELECT id, name FROM u ORDER BY id DESC LIMIT 3"#,
        r#"CREATE VIEW ranked AS SELECT id, city, row_number() OVER (PARTITION BY city ORDER BY id) AS r FROM u"#,
    ];
    let cases = [
        (
            r#"SELECT * FROM plain WHERE k = 3"#,
            r#"3,'Cat','Oslo',NULL"#,
        ),
        (r#"SELECT who FROM plain WHERE k = '3'"#, r#"'Cat'"#),
        (r#"SELECT k FROM plain WHERE who = 'ANN'"#, r#"1; 5"#),
        (r#"SELECT k FROM plain WHERE next = 31"#, r#"1; 5"#),
        (
            r#"SELECT k FROM plain WHERE city = 'Oslo' AND next IS NULL"#,
            r#"3"#,
        ),
        (
            r#"SELECT x.k FROM plain x WHERE x.k > 1 AND x.who < 'c'"#,
            r#"2; 5"#,
        ),
        (
            r#"SELECT plain.k FROM plain WHERE plain.k IN (1, 4, 9)"#,
            r#"1; 4"#,
        ),
        (
            r#"SELECT * FROM named WHERE a = 1"#,
            r#"1,10,1.5; 1,11,2.0"#,
        ),
        (
            r#"SELECT * FROM named WHERE b IS NULL"#,
            r#"3,NULL,NULL; 4,NULL,NULL"#,
        ),
        (
            r#"SELECT * FROM named WHERE a = 3 AND b IS NULL"#,
            r#"3,NULL,NULL"#,
        ),
        (r#"SELECT * FROM named WHERE c > 2"#, r#"5,14,5.0"#),
        (r#"SELECT * FROM per_user WHERE uid = 1"#, r#"1,2,3.5"#),
        (r#"SELECT * FROM per_user WHERE uid = 1 AND c > 2"#, r#""#),
        (
            r#"SELECT * FROM per_user WHERE c = 1"#,
            r#"2,1,NULL; 5,1,5.0; 99,1,6.0; NULL,1,4.0"#,
        ),
        (
            r#"SELECT * FROM per_user WHERE uid IS NULL"#,
            r#"NULL,1,4.0"#,
        ),
        (r#"SELECT c FROM per_name WHERE name = 'ann'"#, r#"2"#),
        (
            r#"SELECT c FROM per_name WHERE name = 'ann' COLLATE BINARY OR name = 'Ann' COLLATE BINARY"#,
            r#"2"#,
        ),
        (r#"SELECT id FROM top3 WHERE id < 5"#, r#"3; 4"#),
        (r#"SELECT id FROM top3 WHERE name = 'ann'"#, r#"5"#),
        (r#"SELECT id FROM ranked WHERE r = 2"#, r#"3; 5"#),
        (r#"SELECT id, r FROM ranked WHERE id = 5"#, r#"5,2"#),
        (
            r#"SELECT k FROM plain WHERE nope = 1"#,
            r#"error: no such column: nope"#,
        ),
        (
            r#"SELECT * FROM (SELECT DISTINCT city FROM u) WHERE city > 'P'"#,
            r#"'Rome'"#,
        ),
        (
            r#"SELECT * FROM (SELECT id, name AS id2 FROM u) WHERE id = 2"#,
            r#"2,'bob'"#,
        ),
        (
            r#"SELECT * FROM (SELECT name AS id, id AS name FROM u) WHERE id = 'bob'"#,
            r#"'bob',2"#,
        ),
        (
            r#"SELECT * FROM (SELECT name AS id, id AS name FROM u) WHERE name = 2"#,
            r#"'bob',2"#,
        ),
        (
            r#"SELECT * FROM (SELECT * FROM u JOIN p ON p.uid = u.id) WHERE tag = 'a'"#,
            r#"1,'Ann',30,'Oslo',10,1,'a',1.5"#,
        ),
        (
            r#"SELECT id FROM (SELECT id FROM u UNION ALL SELECT uid FROM p) WHERE id = 1"#,
            r#"1; 1; 1"#,
        ),
        (
            r#"SELECT id FROM (SELECT id FROM u EXCEPT SELECT uid FROM p) WHERE id > 3"#,
            r#"4"#,
        ),
        (
            r#"WITH c AS (SELECT id, city FROM u) SELECT id FROM c WHERE city = 'Rome'"#,
            r#"2; 5"#,
        ),
        (
            r#"WITH c(i, t) AS (SELECT id, city FROM u) SELECT t FROM c WHERE i = 4"#,
            r#"NULL"#,
        ),
        (
            r#"WITH c AS (SELECT id, city FROM u) SELECT (SELECT count(*) FROM c), id FROM c WHERE id = 2"#,
            r#"5,2"#,
        ),
        (
            r#"WITH c AS (SELECT id, city FROM u) SELECT x.id, y.id FROM c x JOIN c y ON y.city = x.city WHERE x.id = 1"#,
            r#"1,1; 1,3"#,
        ),
        (
            r#"WITH c AS MATERIALIZED (SELECT id FROM u) SELECT * FROM c WHERE id = 5"#,
            r#"5"#,
        ),
        (
            r#"WITH c AS (SELECT count(*) AS n FROM u) SELECT n FROM c WHERE n > 10"#,
            r#""#,
        ),
        (
            r#"SELECT u.id, v.total FROM u JOIN per_user v ON v.uid = u.id WHERE u.id = 1"#,
            r#"1,3.5"#,
        ),
        (
            r#"SELECT u.id, v.total FROM u LEFT JOIN per_user v ON v.uid = u.id WHERE u.id IN (1, 3)"#,
            r#"1,3.5; 3,NULL"#,
        ),
        (
            r#"SELECT u.id, v.total FROM u LEFT JOIN per_user v ON v.uid = u.id WHERE u.id = 3"#,
            r#"3,NULL"#,
        ),
        (
            r#"SELECT u.id, v.c FROM u LEFT JOIN per_user v ON v.uid = u.id AND v.c = 1"#,
            r#"1,NULL; 2,1; 3,NULL; 4,NULL; 5,1"#,
        ),
        (
            r#"SELECT u.id, v.c FROM u LEFT JOIN per_user v ON v.uid = u.id WHERE v.c = 1"#,
            r#"2,1; 5,1"#,
        ),
        (
            r#"SELECT u.id, v.c FROM u LEFT JOIN per_user v ON v.uid = u.id WHERE v.c IS NULL"#,
            r#"3,NULL; 4,NULL"#,
        ),
        (
            r#"SELECT u.id, v.c FROM u LEFT JOIN per_user v ON v.uid = u.id WHERE v.c IS NOT 2"#,
            r#"2,1; 3,NULL; 4,NULL; 5,1"#,
        ),
        (
            r#"SELECT id, (SELECT v.total FROM per_user v WHERE v.uid = u.id) FROM u"#,
            r#"1,3.5; 2,NULL; 3,NULL; 4,NULL; 5,5.0"#,
        ),
        (
            r#"SELECT id FROM u WHERE EXISTS (SELECT 1 FROM plain v WHERE v.who = u.name AND v.k <> u.id)"#,
            r#"1; 5"#,
        ),
        (
            r#"SELECT id FROM p WHERE EXISTS (SELECT 1 FROM plain v WHERE v.k = p.tag)"#,
            r#"11; 12; 13"#,
        ),
        (r#"SELECT k FROM plain ORDER BY k DESC LIMIT 2"#, r#"5; 4"#),
        (
            r#"SELECT who AS k FROM plain ORDER BY k DESC, plain.k LIMIT 2"#,
            r#"'dan'; 'Cat'"#,
        ),
        (
            r#"SELECT * FROM (SELECT name AS id, id AS name FROM u) ORDER BY name LIMIT 2"#,
            r#"'Ann',1; 'bob',2"#,
        ),
        (
            r#"SELECT k FROM plain WHERE city = 'Rome' ORDER BY k LIMIT 1 OFFSET 1"#,
            r#"5"#,
        ),
        (
            r#"WITH c AS (SELECT * FROM u WHERE age > 26) SELECT name FROM c ORDER BY id LIMIT 2"#,
            r#"'Ann'; 'dan'"#,
        ),
        (
            r#"SELECT next FROM plain ORDER BY next LIMIT 3"#,
            r#"NULL; 26; 31"#,
        ),
    ];
    check(&setup, &cases, None);
}

/// An equality between expressions over one table each is used like one between columns.
#[test]
fn joins_on_computed_keys_match_sqlite() {
    let setup = [
        r#"CREATE TABLE u(id INTEGER PRIMARY KEY, name TEXT COLLATE NOCASE, age INT, city TEXT)"#,
        r#"CREATE INDEX u_name ON u(name)"#,
        r#"CREATE INDEX u_city_age ON u(city, age)"#,
        r#"INSERT INTO u VALUES(1,'Ann',30,'Oslo'),(2,'bob',25,'Rome'),(3,'Cat',NULL,'Oslo'),(4,'dan',41,NULL),(5,'ann',30,'Rome')"#,
        r#"CREATE TABLE p(id INTEGER PRIMARY KEY, uid INT, tag, n REAL)"#,
        r#"CREATE INDEX p_uid ON p(uid)"#,
        r#"CREATE INDEX p_tag ON p(tag)"#,
        r#"INSERT INTO p VALUES(10,1,'a',1.5),(11,1,2,2.0),(12,2,'2',NULL),(13,NULL,2.0,4.0),(14,5,'A',5.0),(15,99,NULL,6.0)"#,
        r#"CREATE TABLE k(a TEXT, b INT, v, PRIMARY KEY(a, b)) WITHOUT ROWID"#,
        r#"INSERT INTO k VALUES('x',1,'x1'),('x',2,'x2'),('y',1,'y1'),('z',3,NULL)"#,
        r#"CREATE TABLE m(a INT, b TEXT, c)"#,
        r#"INSERT INTO m VALUES(1,'2','1'),(2,'3',2),(3,'x',3.0),(4,NULL,'4.0'),(5,'ANN',x'35'),(6,'1',NULL),(7,'06','7 ')"#,
    ];
    let cases = [
        (
            r#"SELECT a.id, b.id FROM u a JOIN u b ON b.id = a.id + 1"#,
            r#"1,2; 2,3; 3,4; 4,5"#,
        ),
        (
            r#"SELECT a.id, b.id FROM u a JOIN u b ON a.id + 1 = b.id WHERE a.age = b.age"#,
            r#""#,
        ),
        (
            r#"SELECT a.id, b.id FROM u a LEFT JOIN u b ON b.id = a.id + 1"#,
            r#"1,2; 2,3; 3,4; 4,5; 5,NULL"#,
        ),
        (
            r#"SELECT a.id, b.id FROM u a LEFT JOIN u b ON b.id = a.age - 27"#,
            r#"1,3; 2,NULL; 3,NULL; 4,NULL; 5,3"#,
        ),
        (
            r#"SELECT x.a, y.a FROM m x JOIN m y ON x.a = y.b + 0"#,
            r#"1,6; 2,1; 3,2; 6,7"#,
        ),
        (
            r#"SELECT x.a, y.a FROM m x JOIN m y ON x.a = CAST(y.b AS INT)"#,
            r#"1,6; 2,1; 3,2; 6,7"#,
        ),
        (
            r#"SELECT x.a, y.a FROM m x JOIN m y ON x.b = CAST(y.a AS TEXT)"#,
            r#"1,2; 2,3; 6,1"#,
        ),
        (
            r#"SELECT x.a, y.a FROM m x JOIN m y ON x.c = y.a || ''"#,
            r#"1,1"#,
        ),
        (
            r#"SELECT x.a, y.a FROM m x JOIN m y ON x.c = +y.a"#,
            r#"2,2; 3,3"#,
        ),
        (r#"SELECT x.a, y.a FROM m x JOIN m y ON +x.b = +y.a"#, r#""#),
        (
            r#"SELECT u.id, m.a FROM u JOIN m ON lower(m.b) = lower(u.name)"#,
            r#"1,5; 5,5"#,
        ),
        (r#"SELECT u.id, m.a FROM u JOIN m ON m.b = u.name"#, r#""#),
        (
            r#"SELECT u.id, m.a FROM u JOIN m ON m.b COLLATE NOCASE = u.name || ''"#,
            r#"1,5; 5,5"#,
        ),
        (
            r#"SELECT u.id, m.a FROM u JOIN m ON m.b = u.name COLLATE BINARY"#,
            r#""#,
        ),
        (
            r#"SELECT x.a, y.a, z.a FROM m x LEFT JOIN m y ON y.a = x.a * 2 LEFT JOIN m z ON z.a = coalesce(y.a, 3)"#,
            r#"1,2,2; 2,4,4; 3,6,6; 4,NULL,3; 5,NULL,3; 6,NULL,3; 7,NULL,3"#,
        ),
        (
            r#"SELECT x.a, y.a, z.a FROM m x LEFT JOIN m y ON y.a = x.a * 2 JOIN m z ON coalesce(y.a, 1) = z.a"#,
            r#"1,2,2; 2,4,4; 3,6,6; 4,NULL,1; 5,NULL,1; 6,NULL,1; 7,NULL,1"#,
        ),
        (
            r#"SELECT x.a, y.a FROM m x LEFT JOIN m y ON y.a = x.a + 5 WHERE coalesce(y.a, 0) = 0"#,
            r#"3,NULL; 4,NULL; 5,NULL; 6,NULL; 7,NULL"#,
        ),
        (
            r#"SELECT x.a, y.a, z.a FROM m x, m y, m z WHERE y.a = x.a + 1 AND z.a = x.a + y.a"#,
            r#"1,2,3; 2,3,5; 3,4,7"#,
        ),
        (
            r#"SELECT u.id, (SELECT count(*) FROM m x JOIN m y ON y.a = x.a + u.id) FROM u"#,
            r#"1,6; 2,5; 3,4; 4,3; 5,2"#,
        ),
    ];
    check(&setup, &cases, None);
}

/// `*` gives its columns names that `ORDER BY` sees first, so a name in two tables is not ambiguous.
#[test]
fn order_by_can_name_a_star_column() {
    let setup = [
        r#"CREATE TABLE u(id INTEGER PRIMARY KEY, name TEXT COLLATE NOCASE, age INT, city TEXT)"#,
        r#"CREATE INDEX u_name ON u(name)"#,
        r#"CREATE INDEX u_city_age ON u(city, age)"#,
        r#"INSERT INTO u VALUES(1,'Ann',30,'Oslo'),(2,'bob',25,'Rome'),(3,'Cat',NULL,'Oslo'),(4,'dan',41,NULL),(5,'ann',30,'Rome')"#,
        r#"CREATE TABLE p(id INTEGER PRIMARY KEY, uid INT, tag, n REAL)"#,
        r#"CREATE INDEX p_uid ON p(uid)"#,
        r#"CREATE INDEX p_tag ON p(tag)"#,
        r#"INSERT INTO p VALUES(10,1,'a',1.5),(11,1,2,2.0),(12,2,'2',NULL),(13,NULL,2.0,4.0),(14,5,'A',5.0),(15,99,NULL,6.0)"#,
        r#"CREATE TABLE k(a TEXT, b INT, v, PRIMARY KEY(a, b)) WITHOUT ROWID"#,
        r#"INSERT INTO k VALUES('x',1,'x1'),('x',2,'x2'),('y',1,'y1'),('z',3,NULL)"#,
    ];
    let cases = [
        (
            r#"SELECT * FROM u JOIN p ON p.uid = u.id ORDER BY id, n"#,
            r#"1,'Ann',30,'Oslo',10,1,'a',1.5; 1,'Ann',30,'Oslo',11,1,2,2.0; 2,'bob',25,'Rome',12,2,'2',NULL; 5,'ann',30,'Rome',14,5,'A',5.0"#,
        ),
        (
            r#"SELECT * FROM u JOIN p ON p.uid = u.id ORDER BY id DESC, n LIMIT 2"#,
            r#"5,'ann',30,'Rome',14,5,'A',5.0; 2,'bob',25,'Rome',12,2,'2',NULL"#,
        ),
        (
            r#"SELECT p.*, u.* FROM u JOIN p ON p.uid = u.id ORDER BY id DESC"#,
            r#"14,5,'A',5.0,5,'ann',30,'Rome'; 12,2,'2',NULL,2,'bob',25,'Rome'; 11,1,2,2.0,1,'Ann',30,'Oslo'; 10,1,'a',1.5,1,'Ann',30,'Oslo'"#,
        ),
        (
            r#"SELECT p.n, u.* FROM u JOIN p ON p.uid = u.id ORDER BY id DESC, 1"#,
            r#"5.0,5,'ann',30,'Rome'; NULL,2,'bob',25,'Rome'; 1.5,1,'Ann',30,'Oslo'; 2.0,1,'Ann',30,'Oslo'"#,
        ),
        (
            r#"SELECT * FROM u a JOIN u b ON b.id = a.id + 1 ORDER BY name, a.id"#,
            r#"1,'Ann',30,'Oslo',2,'bob',25,'Rome'; 2,'bob',25,'Rome',3,'Cat',NULL,'Oslo'; 3,'Cat',NULL,'Oslo',4,'dan',41,NULL; 4,'dan',41,NULL,5,'ann',30,'Rome'"#,
        ),
        (
            r#"SELECT a.id, b.name, b.id AS id FROM u a JOIN u b ON b.id = a.id + 1 ORDER BY id DESC"#,
            r#"4,'ann',5; 3,'dan',4; 2,'Cat',3; 1,'bob',2"#,
        ),
        (
            r#"SELECT * FROM u a JOIN u b ON b.id > 99 ORDER BY id"#,
            r#""#,
        ),
        (
            r#"SELECT u.name FROM u JOIN p ON p.uid = u.id ORDER BY id"#,
            r#"error: ambiguous column name: id"#,
        ),
    ];
    check(&setup, &cases, None);
}

/// A compound `SELECT` gives each column one affinity, which decides how it compares.
#[test]
fn compound_columns_compare_like_sqlite() {
    let setup = [
        r#"CREATE TABLE t(u, i INT, r REAL, x TEXT, n NUMERIC, nc TEXT COLLATE NOCASE)"#,
        r#"CREATE INDEX t_i ON t(i)"#,
        r#"CREATE INDEX t_x ON t(x)"#,
        r#"INSERT INTO t VALUES(6,6,6.5,'6','6','A'),('6',7,7.5,'7','zz','b'),(NULL,1,1.5,'a',1.5,'a')"#,
        r#"CREATE TABLE s(i INT, x TEXT)"#,
        r#"INSERT INTO s VALUES(6,'b'),(8,'6'),(NULL,NULL)"#,
        r#"CREATE VIEW ints AS SELECT i AS a, x AS b FROM t UNION ALL SELECT i, x FROM s"#,
        r#"CREATE VIEW once AS SELECT i AS a, x AS b FROM t UNION SELECT i, x FROM s"#,
        r#"CREATE VIEW mixed AS SELECT i AS a FROM t UNION ALL SELECT x FROM s"#,
        r#"CREATE VIEW names AS SELECT nc AS a, i AS k FROM t UNION ALL SELECT nc, i FROM t WHERE i > 6"#,
        r#"CREATE VIEW minus AS SELECT i AS a, x AS b FROM t EXCEPT SELECT i, x FROM s"#,
    ];
    let cases = [
        (r#"SELECT * FROM ints WHERE a = '6'"#, r#"6,'6'; 6,'b'"#),
        (r#"SELECT * FROM ints WHERE a > '6'"#, r#"7,'7'; 8,'6'"#),
        (r#"SELECT * FROM ints WHERE b = 6"#, r#"6,'6'; 8,'6'"#),
        (
            r#"SELECT * FROM ints WHERE a IN ('6', 8)"#,
            r#"6,'6'; 6,'b'; 8,'6'"#,
        ),
        (r#"SELECT * FROM ints WHERE a = 6 AND b = 'b'"#, r#"6,'b'"#),
        (r#"SELECT * FROM ints WHERE a IS NULL"#, r#"NULL,NULL"#),
        (r#"SELECT a + 1 FROM ints WHERE a + 1 = 7"#, r#"7; 7"#),
        (r#"SELECT * FROM ints WHERE lower(b) = 'b'"#, r#"6,'b'"#),
        (r#"SELECT * FROM once WHERE a = '6'"#, r#"6,'6'; 6,'b'"#),
        (
            r#"SELECT * FROM once WHERE b >= 6"#,
            r#"1,'a'; 6,'6'; 6,'b'; 7,'7'; 8,'6'"#,
        ),
        (r#"SELECT * FROM once WHERE b LIKE '6%'"#, r#"6,'6'; 8,'6'"#),
        (r#"SELECT * FROM minus WHERE a = '7'"#, r#"7,'7'"#),
        (r#"SELECT * FROM minus WHERE a < 7"#, r#"1,'a'; 6,'6'"#),
        (r#"SELECT * FROM names WHERE a = 'a'"#, r#"'A',6; 'a',1"#),
        (
            r#"SELECT k FROM names WHERE a = 'B' AND k = '7'"#,
            r#"7; 7"#,
        ),
        (
            r#"SELECT a, a = '6', a = 6 FROM mixed ORDER BY 1, 2, 3"#,
            r#"NULL,NULL,NULL; 1,0,0; 6,0,1; 7,0,0; '6',1,0; 'b',0,0"#,
        ),
        (
            r#"SELECT s.i, v.b FROM s JOIN ints v ON v.a = s.i WHERE s.i = 6"#,
            r#"6,'6'; 6,'b'"#,
        ),
        (
            r#"SELECT s.i, v.b FROM s LEFT JOIN ints v ON v.a = s.x"#,
            r#"6,NULL; 8,'6'; 8,'b'; NULL,NULL"#,
        ),
        (
            r#"SELECT i FROM s WHERE EXISTS (SELECT 1 FROM ints v WHERE v.b = s.i)"#,
            r#"6"#,
        ),
        (
            r#"SELECT i, (SELECT count(*) FROM ints v WHERE v.a = s.i) FROM s"#,
            r#"6,2; 8,1; NULL,0"#,
        ),
        (
            r#"SELECT a = '6' FROM (SELECT 6 AS a UNION ALL SELECT i FROM s) ORDER BY 1"#,
            r#"NULL; 0; 1; 1"#,
        ),
        (
            r#"SELECT a = '6' FROM (SELECT CAST('6' AS INT) AS a UNION ALL SELECT i FROM s) ORDER BY 1"#,
            r#"NULL; 0; 1; 1"#,
        ),
        (
            r#"SELECT a = '6' FROM (SELECT (SELECT i FROM t WHERE i = 6) AS a)"#,
            r#"1"#,
        ),
        (
            r#"SELECT a = 6 FROM (SELECT x AS a FROM t UNION ALL SELECT 'q' UNION ALL SELECT NULL) ORDER BY 1"#,
            r#"NULL; 0; 0; 0; 1"#,
        ),
        (
            r#"SELECT a = 6 FROM (SELECT x AS a FROM t UNION ALL SELECT 5) ORDER BY 1"#,
            r#"0; 0; 0; 0"#,
        ),
        (
            r#"SELECT '6' IN (SELECT i FROM t UNION SELECT i FROM s)"#,
            r#"1"#,
        ),
        (r#"SELECT '6' IN (SELECT i FROM t UNION SELECT 5)"#, r#"0"#),
        (r#"SELECT '6' IN (SELECT 5 UNION SELECT i FROM t)"#, r#"1"#),
        (
            r#"SELECT 6 = (SELECT x FROM t WHERE x = '6' UNION SELECT x FROM s WHERE x = '6')"#,
            r#"1"#,
        ),
        (
            r#"SELECT 6 = (SELECT 9 WHERE 0 UNION ALL SELECT x FROM t WHERE x = '6')"#,
            r#"1"#,
        ),
        (
            r#"WITH RECURSIVE c(a) AS (SELECT i FROM s UNION ALL SELECT a + 1 FROM c WHERE a < '8') SELECT a, a = '7' FROM c ORDER BY 1"#,
            r#"NULL,NULL; 6,0; 7,1; 8,0; 8,0"#,
        ),
        (
            r#"WITH RECURSIVE c(a, k) AS (SELECT i, 0 FROM s UNION ALL SELECT a || '', k + 1 FROM c WHERE k < 1) SELECT a, a = '6', a = 6 FROM c ORDER BY 1, 2"#,
            r#"NULL,NULL,NULL; NULL,NULL,NULL; 6,0,1; 8,0,0; '6',1,0; '8',0,0"#,
        ),
        (
            r#"WITH RECURSIVE c(a, k) AS (SELECT x, 0 FROM s UNION ALL SELECT a, k + 1 FROM c WHERE k < 1) SELECT a, a = 6 FROM c ORDER BY 1, 2"#,
            r#"NULL,NULL; NULL,NULL; '6',1; '6',1; 'b',0; 'b',0"#,
        ),
    ];
    check(&setup, &cases, None);
}

/// Conditions on one table, most of which are compiled before the scan.
#[test]
fn row_conditions_match_sqlite() {
    let setup = [
        r#"CREATE TABLE v(id INTEGER PRIMARY KEY, a INT, r REAL, t TEXT, u, nc TEXT COLLATE NOCASE, rt TEXT COLLATE RTRIM)"#,
        r#"INSERT INTO v(a, r, t, u, nc, rt) VALUES(NULL, NULL, NULL, NULL, NULL, NULL)"#,
        r#"INSERT INTO v(a, r, t, u, nc, rt) VALUES(0, 0, 0, 0, 0, 0)"#,
        r#"INSERT INTO v(a, r, t, u, nc, rt) VALUES(-1, -1, -1, -1, -1, -1)"#,
        r#"INSERT INTO v(a, r, t, u, nc, rt) VALUES(6, 6, 6, 6, 6, 6)"#,
        r#"INSERT INTO v(a, r, t, u, nc, rt) VALUES(6.0, 6.0, 6.0, 6.0, 6.0, 6.0)"#,
        r#"INSERT INTO v(a, r, t, u, nc, rt) VALUES(6.5, 6.5, 6.5, 6.5, 6.5, 6.5)"#,
        r#"INSERT INTO v(a, r, t, u, nc, rt) VALUES(9007199254740993, 9007199254740993, 9007199254740993, 9007199254740993, 9007199254740993, 9007199254740993)"#,
        r#"INSERT INTO v(a, r, t, u, nc, rt) VALUES('6', '6', '6', '6', '6', '6')"#,
        r#"INSERT INTO v(a, r, t, u, nc, rt) VALUES('6.0', '6.0', '6.0', '6.0', '6.0', '6.0')"#,
        r#"INSERT INTO v(a, r, t, u, nc, rt) VALUES(' 6', ' 6', ' 6', ' 6', ' 6', ' 6')"#,
        r#"INSERT INTO v(a, r, t, u, nc, rt) VALUES('abc', 'abc', 'abc', 'abc', 'abc', 'abc')"#,
        r#"INSERT INTO v(a, r, t, u, nc, rt) VALUES('ABC', 'ABC', 'ABC', 'ABC', 'ABC', 'ABC')"#,
        r#"INSERT INTO v(a, r, t, u, nc, rt) VALUES('abc ', 'abc ', 'abc ', 'abc ', 'abc ', 'abc ')"#,
        r#"INSERT INTO v(a, r, t, u, nc, rt) VALUES('', '', '', '', '', '')"#,
        r#"INSERT INTO v(a, r, t, u, nc, rt) VALUES('a%c', 'a%c', 'a%c', 'a%c', 'a%c', 'a%c')"#,
        r#"INSERT INTO v(a, r, t, u, nc, rt) VALUES('héé', 'héé', 'héé', 'héé', 'héé', 'héé')"#,
        r#"INSERT INTO v(a, r, t, u, nc, rt) VALUES(x'36', x'36', x'36', x'36', x'36', x'36')"#,
        r#"INSERT INTO v(a, r, t, u, nc, rt) VALUES(x'616263', x'616263', x'616263', x'616263', x'616263', x'616263')"#,
    ];
    let cases = [
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE a = '6' ORDER BY id)"#,
            r#"'4 5 8 9 10',5"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE a <> 6 ORDER BY id)"#,
            r#"'2 3 6 7 11 12 13 14 15 16 17 18',12"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE a < 'abc' ORDER BY id)"#,
            r#"'2 3 4 5 6 7 8 9 10 12 14 15',12"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE 6.5 >= a ORDER BY id)"#,
            r#"'2 3 4 5 6 8 9 10',8"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE a > x'36' ORDER BY id)"#,
            r#"'18',1"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE a = NULL ORDER BY id)"#,
            r#"NULL,0"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE a BETWEEN '6' AND 'abc' ORDER BY id)"#,
            r#"'4 5 6 7 8 9 10 11 12 14 15',11"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE a NOT BETWEEN 6 AND NULL ORDER BY id)"#,
            r#"'2 3',2"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE a IN ('6', 'abc', 6.5) ORDER BY id)"#,
            r#"'4 5 6 8 9 10 11',7"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE a NOT IN (0, 'ABC', NULL) ORDER BY id)"#,
            r#"NULL,0"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE a IN (1, 2, 3, 4, 5, 6, 7, 8, 9, 10) ORDER BY id)"#,
            r#"'4 5 8 9 10',5"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE a NOT IN ('a', 'b', 'c', 'd', 'abc', 'f', 'g', 'h', '6', 'j') ORDER BY id)"#,
            r#"'2 3 6 7 12 13 14 15 16 17 18',11"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE a LIKE 'a%' ORDER BY id)"#,
            r#"'11 12 13 15 18',5"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE a NOT LIKE '%_é' ORDER BY id)"#,
            r#"'2 3 4 5 6 7 8 9 10 11 12 13 14 15 17 18',16"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE a GLOB '[a-c6]*' ORDER BY id)"#,
            r#"'4 5 6 8 9 10 11 13 15 17 18',11"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE a LIKE 'a\%c' ESCAPE '\' ORDER BY id)"#,
            r#"'15',1"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE a IS NOT NULL AND a <> 6 ORDER BY id)"#,
            r#"'2 3 6 7 11 12 13 14 15 16 17 18',12"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE a = 6 OR a = 'abc' OR a IS NULL ORDER BY id)"#,
            r#"'1 4 5 8 9 10 11',7"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE (a > 1 OR a LIKE 'a%') AND length(a) < 4 ORDER BY id)"#,
            r#"'4 5 6 8 9 10 11 12 14 15 16 17 18',13"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE coalesce(a, 6) = 6 ORDER BY id)"#,
            r#"'1 4 5 8 9 10',6"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE r = '6' ORDER BY id)"#,
            r#"'4 5 8 9 10',5"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE r <> 6 ORDER BY id)"#,
            r#"'2 3 6 7 11 12 13 14 15 16 17 18',12"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE r < 'abc' ORDER BY id)"#,
            r#"'2 3 4 5 6 7 8 9 10 12 14 15',12"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE 6.5 >= r ORDER BY id)"#,
            r#"'2 3 4 5 6 8 9 10',8"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE r > x'36' ORDER BY id)"#,
            r#"'18',1"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE r = NULL ORDER BY id)"#,
            r#"NULL,0"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE r BETWEEN '6' AND 'abc' ORDER BY id)"#,
            r#"'4 5 6 7 8 9 10 11 12 14 15',11"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE r NOT BETWEEN 6 AND NULL ORDER BY id)"#,
            r#"'2 3',2"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE r IN ('6', 'abc', 6.5) ORDER BY id)"#,
            r#"'4 5 6 8 9 10 11',7"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE r NOT IN (0, 'ABC', NULL) ORDER BY id)"#,
            r#"NULL,0"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE r IN (1, 2, 3, 4, 5, 6, 7, 8, 9, 10) ORDER BY id)"#,
            r#"'4 5 8 9 10',5"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE r NOT IN ('a', 'b', 'c', 'd', 'abc', 'f', 'g', 'h', '6', 'j') ORDER BY id)"#,
            r#"'2 3 6 7 12 13 14 15 16 17 18',11"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE r LIKE 'a%' ORDER BY id)"#,
            r#"'11 12 13 15 18',5"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE r NOT LIKE '%_é' ORDER BY id)"#,
            r#"'2 3 4 5 6 7 8 9 10 11 12 13 14 15 17 18',16"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE r GLOB '[a-c6]*' ORDER BY id)"#,
            r#"'4 5 6 8 9 10 11 13 15 17 18',11"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE r LIKE 'a\%c' ESCAPE '\' ORDER BY id)"#,
            r#"'15',1"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE r IS NOT NULL AND r <> 6 ORDER BY id)"#,
            r#"'2 3 6 7 11 12 13 14 15 16 17 18',12"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE r = 6 OR r = 'abc' OR r IS NULL ORDER BY id)"#,
            r#"'1 4 5 8 9 10 11',7"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE (r > 1 OR r LIKE 'a%') AND length(r) < 4 ORDER BY id)"#,
            r#"'4 5 6 8 9 10 11 12 14 15 16 17 18',13"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE coalesce(r, 6) = 6 ORDER BY id)"#,
            r#"'1 4 5 8 9 10',6"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE t = '6' ORDER BY id)"#,
            r#"'4 8',2"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE t <> 6 ORDER BY id)"#,
            r#"'2 3 5 6 7 9 10 11 12 13 14 15 16 17 18',15"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE t < 'abc' ORDER BY id)"#,
            r#"'2 3 4 5 6 7 8 9 10 12 14 15',12"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE 6.5 >= t ORDER BY id)"#,
            r#"'2 3 4 5 6 8 9 10 14',9"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE t > x'36' ORDER BY id)"#,
            r#"'18',1"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE t = NULL ORDER BY id)"#,
            r#"NULL,0"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE t BETWEEN '6' AND 'abc' ORDER BY id)"#,
            r#"'4 5 6 7 8 9 11 12 15',9"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE t NOT BETWEEN 6 AND NULL ORDER BY id)"#,
            r#"'2 3 10 14',4"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE t IN ('6', 'abc', 6.5) ORDER BY id)"#,
            r#"'4 6 8 11',4"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE t NOT IN (0, 'ABC', NULL) ORDER BY id)"#,
            r#"NULL,0"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE t IN (1, 2, 3, 4, 5, 6, 7, 8, 9, 10) ORDER BY id)"#,
            r#"'4 8',2"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE t NOT IN ('a', 'b', 'c', 'd', 'abc', 'f', 'g', 'h', '6', 'j') ORDER BY id)"#,
            r#"'2 3 5 6 7 9 10 12 13 14 15 16 17 18',14"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE t LIKE 'a%' ORDER BY id)"#,
            r#"'11 12 13 15 18',5"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE t NOT LIKE '%_é' ORDER BY id)"#,
            r#"'2 3 4 5 6 7 8 9 10 11 12 13 14 15 17 18',16"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE t GLOB '[a-c6]*' ORDER BY id)"#,
            r#"'4 5 6 8 9 11 13 15 17 18',10"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE t LIKE 'a\%c' ESCAPE '\' ORDER BY id)"#,
            r#"'15',1"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE t IS NOT NULL AND t <> 6 ORDER BY id)"#,
            r#"'2 3 5 6 7 9 10 11 12 13 14 15 16 17 18',15"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE t = 6 OR t = 'abc' OR t IS NULL ORDER BY id)"#,
            r#"'1 4 8 11',4"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE (t > 1 OR t LIKE 'a%') AND length(t) < 4 ORDER BY id)"#,
            r#"'4 5 6 8 9 11 12 15 16 17 18',11"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE coalesce(t, 6) = 6 ORDER BY id)"#,
            r#"'1',1"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE u = '6' ORDER BY id)"#,
            r#"'8',1"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE u <> 6 ORDER BY id)"#,
            r#"'2 3 6 7 8 9 10 11 12 13 14 15 16 17 18',15"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE u < 'abc' ORDER BY id)"#,
            r#"'2 3 4 5 6 7 8 9 10 12 14 15',12"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE 6.5 >= u ORDER BY id)"#,
            r#"'2 3 4 5 6',5"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE u > x'36' ORDER BY id)"#,
            r#"'18',1"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE u = NULL ORDER BY id)"#,
            r#"NULL,0"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE u BETWEEN '6' AND 'abc' ORDER BY id)"#,
            r#"'8 9 11 12 15',5"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE u NOT BETWEEN 6 AND NULL ORDER BY id)"#,
            r#"'2 3',2"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE u IN ('6', 'abc', 6.5) ORDER BY id)"#,
            r#"'6 8 11',3"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE u NOT IN (0, 'ABC', NULL) ORDER BY id)"#,
            r#"NULL,0"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE u IN (1, 2, 3, 4, 5, 6, 7, 8, 9, 10) ORDER BY id)"#,
            r#"'4 5',2"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE u NOT IN ('a', 'b', 'c', 'd', 'abc', 'f', 'g', 'h', '6', 'j') ORDER BY id)"#,
            r#"'2 3 4 5 6 7 9 10 12 13 14 15 16 17 18',15"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE u LIKE 'a%' ORDER BY id)"#,
            r#"'11 12 13 15 18',5"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE u NOT LIKE '%_é' ORDER BY id)"#,
            r#"'2 3 4 5 6 7 8 9 10 11 12 13 14 15 17 18',16"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE u GLOB '[a-c6]*' ORDER BY id)"#,
            r#"'4 5 6 8 9 11 13 15 17 18',10"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE u LIKE 'a\%c' ESCAPE '\' ORDER BY id)"#,
            r#"'15',1"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE u IS NOT NULL AND u <> 6 ORDER BY id)"#,
            r#"'2 3 6 7 8 9 10 11 12 13 14 15 16 17 18',15"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE u = 6 OR u = 'abc' OR u IS NULL ORDER BY id)"#,
            r#"'1 4 5 11',4"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE (u > 1 OR u LIKE 'a%') AND length(u) < 4 ORDER BY id)"#,
            r#"'4 5 6 8 9 10 11 12 14 15 16 17 18',13"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE coalesce(u, 6) = 6 ORDER BY id)"#,
            r#"'1 4 5',3"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE nc = '6' ORDER BY id)"#,
            r#"'4 8',2"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE nc <> 6 ORDER BY id)"#,
            r#"'2 3 5 6 7 9 10 11 12 13 14 15 16 17 18',15"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE nc < 'abc' ORDER BY id)"#,
            r#"'2 3 4 5 6 7 8 9 10 14 15',11"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE 6.5 >= nc ORDER BY id)"#,
            r#"'2 3 4 5 6 8 9 10 14',9"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE nc > x'36' ORDER BY id)"#,
            r#"'18',1"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE nc = NULL ORDER BY id)"#,
            r#"NULL,0"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE nc BETWEEN '6' AND 'abc' ORDER BY id)"#,
            r#"'4 5 6 7 8 9 11 12 15',9"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE nc NOT BETWEEN 6 AND NULL ORDER BY id)"#,
            r#"'2 3 10 14',4"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE nc IN ('6', 'abc', 6.5) ORDER BY id)"#,
            r#"'4 6 8 11 12',5"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE nc NOT IN (0, 'ABC', NULL) ORDER BY id)"#,
            r#"NULL,0"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE nc IN (1, 2, 3, 4, 5, 6, 7, 8, 9, 10) ORDER BY id)"#,
            r#"'4 8',2"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE nc NOT IN ('a', 'b', 'c', 'd', 'abc', 'f', 'g', 'h', '6', 'j') ORDER BY id)"#,
            r#"'2 3 5 6 7 9 10 13 14 15 16 17 18',13"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE nc LIKE 'a%' ORDER BY id)"#,
            r#"'11 12 13 15 18',5"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE nc NOT LIKE '%_é' ORDER BY id)"#,
            r#"'2 3 4 5 6 7 8 9 10 11 12 13 14 15 17 18',16"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE nc GLOB '[a-c6]*' ORDER BY id)"#,
            r#"'4 5 6 8 9 11 13 15 17 18',10"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE nc LIKE 'a\%c' ESCAPE '\' ORDER BY id)"#,
            r#"'15',1"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE nc IS NOT NULL AND nc <> 6 ORDER BY id)"#,
            r#"'2 3 5 6 7 9 10 11 12 13 14 15 16 17 18',15"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE nc = 6 OR nc = 'abc' OR nc IS NULL ORDER BY id)"#,
            r#"'1 4 8 11 12',5"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE (nc > 1 OR nc LIKE 'a%') AND length(nc) < 4 ORDER BY id)"#,
            r#"'4 5 6 8 9 11 12 15 16 17 18',11"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE coalesce(nc, 6) = 6 ORDER BY id)"#,
            r#"'1',1"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE rt = '6' ORDER BY id)"#,
            r#"'4 8',2"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE rt <> 6 ORDER BY id)"#,
            r#"'2 3 5 6 7 9 10 11 12 13 14 15 16 17 18',15"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE rt < 'abc' ORDER BY id)"#,
            r#"'2 3 4 5 6 7 8 9 10 12 14 15',12"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE 6.5 >= rt ORDER BY id)"#,
            r#"'2 3 4 5 6 8 9 10 14',9"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE rt > x'36' ORDER BY id)"#,
            r#"'18',1"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE rt = NULL ORDER BY id)"#,
            r#"NULL,0"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE rt BETWEEN '6' AND 'abc' ORDER BY id)"#,
            r#"'4 5 6 7 8 9 11 12 13 15',10"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE rt NOT BETWEEN 6 AND NULL ORDER BY id)"#,
            r#"'2 3 10 14',4"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE rt IN ('6', 'abc', 6.5) ORDER BY id)"#,
            r#"'4 6 8 11 13',5"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE rt NOT IN (0, 'ABC', NULL) ORDER BY id)"#,
            r#"NULL,0"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE rt IN (1, 2, 3, 4, 5, 6, 7, 8, 9, 10) ORDER BY id)"#,
            r#"'4 8',2"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE rt NOT IN ('a', 'b', 'c', 'd', 'abc', 'f', 'g', 'h', '6', 'j') ORDER BY id)"#,
            r#"'2 3 5 6 7 9 10 12 14 15 16 17 18',13"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE rt LIKE 'a%' ORDER BY id)"#,
            r#"'11 12 13 15 18',5"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE rt NOT LIKE '%_é' ORDER BY id)"#,
            r#"'2 3 4 5 6 7 8 9 10 11 12 13 14 15 17 18',16"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE rt GLOB '[a-c6]*' ORDER BY id)"#,
            r#"'4 5 6 8 9 11 13 15 17 18',10"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE rt LIKE 'a\%c' ESCAPE '\' ORDER BY id)"#,
            r#"'15',1"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE rt IS NOT NULL AND rt <> 6 ORDER BY id)"#,
            r#"'2 3 5 6 7 9 10 11 12 13 14 15 16 17 18',15"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE rt = 6 OR rt = 'abc' OR rt IS NULL ORDER BY id)"#,
            r#"'1 4 8 11 13',5"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE (rt > 1 OR rt LIKE 'a%') AND length(rt) < 4 ORDER BY id)"#,
            r#"'4 5 6 8 9 11 12 15 16 17 18',11"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE coalesce(rt, 6) = 6 ORDER BY id)"#,
            r#"'1',1"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE a ORDER BY id)"#,
            r#"'3 4 5 6 7 8 9 10 17',9"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE NOT a ORDER BY id)"#,
            r#"'2 11 12 13 14 15 16 18',8"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE lower(t) LIKE 'a%' AND a IS NULL ORDER BY id)"#,
            r#"NULL,0"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE CASE WHEN a > 1 THEN r END ORDER BY id)"#,
            r#"'4 5 6 7 8 9 10 17',8"#,
        ),
        (
            r#"SELECT group_concat(id, ' '), count(*) FROM (SELECT id FROM v WHERE nc COLLATE BINARY = 'abc' ORDER BY id)"#,
            r#"'11',1"#,
        ),
        (r#"SELECT count(*) FROM v WHERE a = '6'"#, r#"5"#),
        (
            r#"SELECT count(*) FROM v WHERE a NOT BETWEEN 6 AND NULL"#,
            r#"2"#,
        ),
        (r#"SELECT count(*) FROM v WHERE a GLOB '[a-c6]*'"#, r#"11"#),
        (r#"SELECT count(*) FROM v WHERE r <> 6"#, r#"12"#),
        (
            r#"SELECT count(*) FROM v WHERE r IN ('6', 'abc', 6.5)"#,
            r#"7"#,
        ),
        (
            r#"SELECT count(*) FROM v WHERE r LIKE 'a\%c' ESCAPE '\'"#,
            r#"1"#,
        ),
        (r#"SELECT count(*) FROM v WHERE t < 'abc'"#, r#"12"#),
        (
            r#"SELECT count(*) FROM v WHERE t NOT IN (0, 'ABC', NULL)"#,
            r#"0"#,
        ),
        (
            r#"SELECT count(*) FROM v WHERE t IS NOT NULL AND t <> 6"#,
            r#"15"#,
        ),
        (r#"SELECT count(*) FROM v WHERE 6.5 >= u"#, r#"5"#),
        (
            r#"SELECT count(*) FROM v WHERE u IN (1, 2, 3, 4, 5, 6, 7, 8, 9, 10)"#,
            r#"2"#,
        ),
        (
            r#"SELECT count(*) FROM v WHERE u = 6 OR u = 'abc' OR u IS NULL"#,
            r#"4"#,
        ),
        (r#"SELECT count(*) FROM v WHERE nc > x'36'"#, r#"1"#),
        (
            r#"SELECT count(*) FROM v WHERE nc NOT IN ('a', 'b', 'c', 'd', 'abc', 'f', 'g', 'h', '6', 'j')"#,
            r#"13"#,
        ),
        (
            r#"SELECT count(*) FROM v WHERE (nc > 1 OR nc LIKE 'a%') AND length(nc) < 4"#,
            r#"11"#,
        ),
        (r#"SELECT count(*) FROM v WHERE rt = NULL"#, r#"0"#),
        (r#"SELECT count(*) FROM v WHERE rt LIKE 'a%'"#, r#"5"#),
        (
            r#"SELECT count(*) FROM v WHERE coalesce(rt, 6) = 6"#,
            r#"1"#,
        ),
    ];
    check(&setup, &cases, None);
}

/// Subqueries that run once for every row of the query around them, which are prepared after a few rows.
#[test]
fn correlated_subqueries_match_sqlite() {
    let setup = [
        r#"CREATE TABLE o(id INTEGER PRIMARY KEY, a, t TEXT, n INT, nc TEXT COLLATE NOCASE)"#,
        r#"INSERT INTO o(a, t, n, nc) VALUES(1,'1',1,'A'),('1','a',NULL,'b'),(2.0,'2',2,'a'),(NULL,NULL,3,NULL),('A','A',4,'B'),(3,'3.0',5,'c'),(x'31','b',6,'A'),(2,'2',2,'x')"#,
        r#"CREATE TABLE i(id INTEGER PRIMARY KEY, k INT, s TEXT, v, w REAL, g AS (k * 10))"#,
        r#"CREATE INDEX i_k ON i(k)"#,
        r#"CREATE INDEX i_s ON i(s, k)"#,
        r#"INSERT INTO i(k, s, v, w) VALUES(1,'1',10,1),(1,'a','x',2.5),(2,'2',20,3),(2,'A',NULL,4),(3,'b',30,NULL),(NULL,NULL,40,5),(5,'3.0',50,6),(2,'2',5,7)"#,
        r#"CREATE TABLE p(k TEXT, j INT, v, PRIMARY KEY(k, j)) WITHOUT ROWID"#,
        r#"INSERT INTO p VALUES('1',1,'p1'),('1',2,'p2'),('a',1,'pa'),('A',4,'pA'),('2',2,'p22')"#,
        r#"CREATE VIEW iv AS SELECT k, v FROM i"#,
    ];
    let cases = [
        (
            r#"SELECT id, (SELECT count(*) FROM i WHERE i.k = o.a) FROM o ORDER BY id"#,
            r#"1,2; 2,2; 3,3; 4,0; 5,0; 6,1; 7,0; 8,3"#,
        ),
        (
            r#"SELECT id, (SELECT count(v) FROM i WHERE k = n) FROM o ORDER BY id"#,
            r#"1,2; 2,0; 3,2; 4,1; 5,0; 6,1; 7,0; 8,2"#,
        ),
        (
            r#"SELECT id, (SELECT sum(w) FROM i WHERE i.k = o.n AND i.v > 5) FROM o ORDER BY id"#,
            r#"1,3.5; 2,NULL; 3,3.0; 4,NULL; 5,NULL; 6,6.0; 7,NULL; 8,3.0"#,
        ),
        (
            r#"SELECT id, (SELECT avg(i.v + o.n) FROM i WHERE i.k <= o.n) FROM o ORDER BY id"#,
            r#"1,6.0; 2,NULL; 3,10.75; 4,16.0; 5,17.0; 6,24.166666666666668; 7,25.166666666666668; 8,10.75"#,
        ),
        (
            r#"SELECT id, (SELECT max(s) FROM i WHERE i.s = o.t) FROM o ORDER BY id"#,
            r#"1,'1'; 2,'a'; 3,'2'; 4,NULL; 5,'A'; 6,'3.0'; 7,'b'; 8,'2'"#,
        ),
        (
            r#"SELECT id, (SELECT min(s) FROM i WHERE i.s = o.nc) FROM o ORDER BY id"#,
            r#"1,'A'; 2,'b'; 3,'a'; 4,NULL; 5,NULL; 6,NULL; 7,'A'; 8,NULL"#,
        ),
        (
            r#"SELECT id, (SELECT min(s) FROM i WHERE o.nc = i.s) FROM o ORDER BY id"#,
            r#"1,'A'; 2,'b'; 3,'A'; 4,NULL; 5,'b'; 6,NULL; 7,'A'; 8,NULL"#,
        ),
        (
            r#"SELECT id, (SELECT total(g) FROM i WHERE i.k = o.n) FROM o ORDER BY id"#,
            r#"1,20.0; 2,0.0; 3,60.0; 4,30.0; 5,0.0; 6,50.0; 7,0.0; 8,60.0"#,
        ),
        (
            r#"SELECT id, (SELECT v FROM i WHERE i.id = o.id) FROM o ORDER BY id"#,
            r#"1,10; 2,'x'; 3,20; 4,NULL; 5,30; 6,40; 7,50; 8,5"#,
        ),
        (
            r#"SELECT id, (SELECT v FROM i WHERE i.id = o.t) FROM o ORDER BY id"#,
            r#"1,10; 2,NULL; 3,'x'; 4,NULL; 5,NULL; 6,20; 7,NULL; 8,'x'"#,
        ),
        (
            r#"SELECT id, (SELECT s || o.t FROM i WHERE id = o.a) FROM o ORDER BY id"#,
            r#"1,'11'; 2,'1a'; 3,'a2'; 4,NULL; 5,NULL; 6,'23.0'; 7,NULL; 8,'a2'"#,
        ),
        (
            r#"SELECT id, (SELECT w FROM i WHERE i.id = o.n LIMIT 1) FROM o ORDER BY id"#,
            r#"1,1.0; 2,NULL; 3,2.5; 4,3.0; 5,4.0; 6,NULL; 7,5.0; 8,2.5"#,
        ),
        (
            r#"SELECT id, (SELECT v FROM p WHERE p.k = o.t AND p.j = o.n) FROM o ORDER BY id"#,
            r#"1,'p1'; 2,NULL; 3,'p22'; 4,NULL; 5,'pA'; 6,NULL; 7,NULL; 8,'p22'"#,
        ),
        (
            r#"SELECT id, (SELECT count(*) FROM p WHERE p.k = o.t) FROM o ORDER BY id"#,
            r#"1,2; 2,1; 3,1; 4,0; 5,1; 6,0; 7,0; 8,1"#,
        ),
        (
            r#"SELECT id, (SELECT max(v) FROM iv WHERE iv.k = o.n) FROM o ORDER BY id"#,
            r#"1,'x'; 2,NULL; 3,20; 4,30; 5,NULL; 6,50; 7,NULL; 8,20"#,
        ),
        (
            r#"SELECT id, EXISTS (SELECT * FROM i WHERE i.k = o.a AND i.v > 5) FROM o ORDER BY id"#,
            r#"1,1; 2,1; 3,1; 4,0; 5,0; 6,1; 7,0; 8,1"#,
        ),
        (
            r#"SELECT id, NOT EXISTS (SELECT 1 FROM i WHERE i.k = o.n) FROM o ORDER BY id"#,
            r#"1,0; 2,1; 3,0; 4,0; 5,1; 6,0; 7,1; 8,0"#,
        ),
        (
            r#"SELECT id, EXISTS (SELECT i.v, i.w FROM i WHERE i.k IS o.n AND i.s LIKE '%2%') FROM o ORDER BY id"#,
            r#"1,0; 2,0; 3,1; 4,0; 5,0; 6,0; 7,0; 8,1"#,
        ),
        (
            r#"SELECT id, EXISTS (SELECT 1 FROM i WHERE i.k = o.n + 1) FROM o ORDER BY id"#,
            r#"1,1; 2,0; 3,1; 4,0; 5,1; 6,0; 7,0; 8,1"#,
        ),
        (
            r#"SELECT id, EXISTS (SELECT count(*) FROM i WHERE i.k = o.n) FROM o ORDER BY id"#,
            r#"1,1; 2,1; 3,1; 4,1; 5,1; 6,1; 7,1; 8,1"#,
        ),
        (
            r#"SELECT id, EXISTS (SELECT 1 FROM i WHERE i.k = o.n OR i.s = o.t) FROM o ORDER BY id"#,
            r#"1,1; 2,1; 3,1; 4,1; 5,1; 6,1; 7,1; 8,1"#,
        ),
        (
            r#"SELECT id, EXISTS (SELECT 1 FROM i WHERE i.k BETWEEN o.n AND 3 AND i.w IS NOT NULL) FROM o ORDER BY id"#,
            r#"1,1; 2,0; 3,1; 4,0; 5,0; 6,0; 7,0; 8,1"#,
        ),
        (
            r#"SELECT id, EXISTS (SELECT 1 FROM i WHERE i.k IN (o.n, 5)) FROM o ORDER BY id"#,
            r#"1,1; 2,1; 3,1; 4,1; 5,1; 6,1; 7,1; 8,1"#,
        ),
        (
            r#"SELECT id, (SELECT count(*) FROM i WHERE i.k = o.n AND EXISTS (SELECT 1 FROM p WHERE p.j = i.k AND p.k = o.t)) FROM o ORDER BY id"#,
            r#"1,2; 2,0; 3,3; 4,0; 5,0; 6,0; 7,0; 8,3"#,
        ),
        (
            r#"SELECT id, (SELECT count(*) FROM i WHERE s = nc COLLATE NOCASE) FROM o ORDER BY id"#,
            r#"1,2; 2,1; 3,2; 4,0; 5,1; 6,0; 7,2; 8,0"#,
        ),
        (
            r#"SELECT id, (SELECT sum(v) FILTER (WHERE v > 10) FROM i WHERE i.k = o.n) FROM o ORDER BY id"#,
            r#"1,0.0; 2,NULL; 3,20; 4,30; 5,NULL; 6,50; 7,NULL; 8,20"#,
        ),
        (
            r#"SELECT id, (SELECT count(DISTINCT v) FROM i WHERE i.k = o.n) FROM o ORDER BY id"#,
            r#"1,2; 2,0; 3,2; 4,1; 5,0; 6,1; 7,0; 8,2"#,
        ),
        (
            r#"SELECT id FROM o WHERE EXISTS (SELECT * FROM i WHERE i.k = o.a AND i.v > 5) ORDER BY id"#,
            r#"1; 2; 3; 6; 8"#,
        ),
        (
            r#"SELECT id FROM o WHERE NOT EXISTS (SELECT 1 FROM i WHERE i.k = o.n) ORDER BY id"#,
            r#"2; 5; 7"#,
        ),
        (
            r#"SELECT id FROM o WHERE EXISTS (SELECT i.v, i.w FROM i WHERE i.k IS o.n AND i.s LIKE '%2%') ORDER BY id"#,
            r#"3; 8"#,
        ),
        (
            r#"SELECT id FROM o WHERE EXISTS (SELECT 1 FROM i WHERE i.k = o.n + 1) ORDER BY id"#,
            r#"1; 3; 5; 8"#,
        ),
        (
            r#"SELECT id FROM o WHERE EXISTS (SELECT count(*) FROM i WHERE i.k = o.n) ORDER BY id"#,
            r#"1; 2; 3; 4; 5; 6; 7; 8"#,
        ),
        (
            r#"SELECT id FROM o WHERE EXISTS (SELECT 1 FROM i WHERE i.k = o.n OR i.s = o.t) ORDER BY id"#,
            r#"1; 2; 3; 4; 5; 6; 7; 8"#,
        ),
        (
            r#"SELECT id FROM o WHERE EXISTS (SELECT 1 FROM i WHERE i.k BETWEEN o.n AND 3 AND i.w IS NOT NULL) ORDER BY id"#,
            r#"1; 3; 8"#,
        ),
        (
            r#"SELECT id FROM o WHERE EXISTS (SELECT 1 FROM i WHERE i.k IN (o.n, 5)) ORDER BY id"#,
            r#"1; 2; 3; 4; 5; 6; 7; 8"#,
        ),
        (
            r#"SELECT id FROM o WHERE o.n = (SELECT k FROM i WHERE i.id = o.id) ORDER BY id"#,
            r#"1; 3; 8"#,
        ),
        (
            r#"SELECT id FROM o WHERE o.t = (SELECT k FROM i WHERE i.id = o.id) ORDER BY id"#,
            r#"1; 3; 8"#,
        ),
        (
            r#"SELECT id FROM o WHERE o.a >= (SELECT max(k) FROM i WHERE i.k = o.n) ORDER BY id"#,
            r#"1; 3; 8"#,
        ),
        (
            r#"SELECT id FROM o WHERE '2' = (SELECT s FROM i WHERE i.id = o.n + 1) ORDER BY id"#,
            r#"3; 8"#,
        ),
        (
            r#"SELECT o.id, q.id FROM o JOIN o q ON q.id = o.id + 1 AND EXISTS (SELECT 1 FROM i WHERE i.k = q.n AND i.id > o.id) ORDER BY 1"#,
            r#"2,3; 3,4; 5,6; 7,8"#,
        ),
        (
            r#"SELECT o.id, (SELECT count(*) FROM i WHERE i.k = q.n) FROM o LEFT JOIN o q ON q.id = o.n ORDER BY 1"#,
            r#"1,2; 2,0; 3,0; 4,3; 5,1; 6,0; 7,1; 8,0"#,
        ),
        (
            r#"SELECT n, count(*), (SELECT count(*) FROM i WHERE i.k = o.n) FROM o GROUP BY n ORDER BY 1"#,
            r#"NULL,1,0; 1,1,2; 2,2,3; 3,1,1; 4,1,0; 5,1,1; 6,1,0"#,
        ),
        (
            r#"SELECT id FROM o ORDER BY (SELECT count(*) FROM i WHERE i.k = o.n) DESC, id"#,
            r#"3; 8; 1; 4; 6; 2; 5; 7"#,
        ),
    ];
    check(&setup, &cases, None);
}

/// `x IS TRUE` holds for any true value, not only for 1.
#[test]
fn is_true_tests_for_truth() {
    let setup = [
        r#"CREATE TABLE t(id INTEGER PRIMARY KEY, f, g INT, h TEXT COLLATE NOCASE)"#,
        r#"INSERT INTO t(f, g, h) VALUES(1,1,'1'),(0,0,'0'),(5,5,'5'),(NULL,NULL,NULL),(-1,-1,'abc'),(0.0,2,'ABC'),(2.5,NULL,'2x'),('',3,''),('1',4,'true')"#,
        r#"CREATE TABLE i AS SELECT * FROM t"#,
        r#"CREATE INDEX i_f ON i(f)"#,
        r#"CREATE INDEX i_g ON i(g)"#,
        r#"CREATE TABLE named(true INT, x INT)"#,
        r#"INSERT INTO named VALUES(5,5),(1,5),(NULL,NULL)"#,
        r#"CREATE TABLE checked(a CHECK(a IS TRUE), b AS (a IS NOT FALSE))"#,
    ];
    let cases = [
        (
            r#"SELECT id, f IS TRUE, g IS TRUE, h IS TRUE FROM t ORDER BY id"#,
            r#"1,1,1,1; 2,0,0,0; 3,1,1,1; 4,0,0,0; 5,1,1,0; 6,0,1,0; 7,1,0,1; 8,0,1,0; 9,1,1,0"#,
        ),
        (
            r#"SELECT id FROM i WHERE g IS TRUE ORDER BY id"#,
            r#"1; 3; 5; 6; 8; 9"#,
        ),
        (
            r#"SELECT count(*) FROM i WHERE f IS TRUE AND id > 2"#,
            r#"4"#,
        ),
        (
            r#"SELECT a.id, b.id FROM t a LEFT JOIN i b ON b.id = a.g AND b.f IS TRUE ORDER BY 1"#,
            r#"1,1; 2,NULL; 3,5; 4,NULL; 5,NULL; 6,NULL; 7,NULL; 8,3; 9,NULL"#,
        ),
        (
            r#"SELECT x IS TRUE FROM named ORDER BY rowid"#,
            r#"1; 0; 1"#,
        ),
        (
            r#"SELECT id, f IS FALSE, g IS FALSE, h IS FALSE FROM t ORDER BY id"#,
            r#"1,0,0,0; 2,1,1,1; 3,0,0,0; 4,0,0,0; 5,0,0,1; 6,1,0,1; 7,0,0,0; 8,1,0,1; 9,0,0,1"#,
        ),
        (r#"SELECT id FROM i WHERE g IS FALSE ORDER BY id"#, r#"2"#),
        (
            r#"SELECT count(*) FROM i WHERE f IS FALSE AND id > 2"#,
            r#"2"#,
        ),
        (
            r#"SELECT a.id, b.id FROM t a LEFT JOIN i b ON b.id = a.g AND b.f IS FALSE ORDER BY 1"#,
            r#"1,NULL; 2,NULL; 3,NULL; 4,NULL; 5,NULL; 6,2; 7,NULL; 8,NULL; 9,NULL"#,
        ),
        (
            r#"SELECT x IS FALSE FROM named ORDER BY rowid"#,
            r#"0; 0; 0"#,
        ),
        (
            r#"SELECT id, f IS NOT TRUE, g IS NOT TRUE, h IS NOT TRUE FROM t ORDER BY id"#,
            r#"1,0,0,0; 2,1,1,1; 3,0,0,0; 4,1,1,1; 5,0,0,1; 6,1,0,1; 7,0,1,0; 8,1,0,1; 9,0,0,1"#,
        ),
        (
            r#"SELECT id FROM i WHERE g IS NOT TRUE ORDER BY id"#,
            r#"2; 4; 7"#,
        ),
        (
            r#"SELECT count(*) FROM i WHERE f IS NOT TRUE AND id > 2"#,
            r#"3"#,
        ),
        (
            r#"SELECT a.id, b.id FROM t a LEFT JOIN i b ON b.id = a.g AND b.f IS NOT TRUE ORDER BY 1"#,
            r#"1,NULL; 2,NULL; 3,NULL; 4,NULL; 5,NULL; 6,2; 7,NULL; 8,NULL; 9,4"#,
        ),
        (
            r#"SELECT x IS NOT TRUE FROM named ORDER BY rowid"#,
            r#"0; 1; 0"#,
        ),
        (
            r#"SELECT id, f IS NOT FALSE, g IS NOT FALSE, h IS NOT FALSE FROM t ORDER BY id"#,
            r#"1,1,1,1; 2,0,0,0; 3,1,1,1; 4,1,1,1; 5,1,1,0; 6,0,1,0; 7,1,1,1; 8,0,1,0; 9,1,1,0"#,
        ),
        (
            r#"SELECT id FROM i WHERE g IS NOT FALSE ORDER BY id"#,
            r#"1; 3; 4; 5; 6; 7; 8; 9"#,
        ),
        (
            r#"SELECT count(*) FROM i WHERE f IS NOT FALSE AND id > 2"#,
            r#"5"#,
        ),
        (
            r#"SELECT a.id, b.id FROM t a LEFT JOIN i b ON b.id = a.g AND b.f IS NOT FALSE ORDER BY 1"#,
            r#"1,1; 2,NULL; 3,5; 4,NULL; 5,NULL; 6,NULL; 7,NULL; 8,3; 9,4"#,
        ),
        (
            r#"SELECT x IS NOT FALSE FROM named ORDER BY rowid"#,
            r#"1; 1; 1"#,
        ),
        (
            r#"SELECT id, f = TRUE, TRUE IS f, f IS (TRUE), f IS +TRUE, f IS likely(TRUE) FROM t ORDER BY id"#,
            r#"1,1,1,1,1,1; 2,0,0,0,0,0; 3,0,0,1,0,0; 4,NULL,0,0,0,0; 5,0,0,1,0,0; 6,0,0,0,0,0; 7,0,0,1,0,0; 8,0,0,0,0,0; 9,0,0,1,0,0"#,
        ),
        (
            r#"SELECT id, f IS NOT DISTINCT FROM TRUE, f IS DISTINCT FROM FALSE FROM t ORDER BY id"#,
            r#"1,1,1; 2,0,0; 3,1,1; 4,0,1; 5,1,1; 6,0,0; 7,1,1; 8,0,0; 9,1,1"#,
        ),
        (
            r#"SELECT sum(g) FILTER (WHERE f IS TRUE), sum(CASE WHEN f IS TRUE THEN 1 ELSE 10 END) FROM t"#,
            r#"9,45"#,
        ),
        (r#"INSERT INTO checked(a) VALUES(5)"#, r#""#),
        (
            r#"INSERT INTO checked(a) VALUES(0)"#,
            r#"error: CHECK constraint failed: a IS TRUE"#,
        ),
        (r#"SELECT * FROM checked"#, r#""#),
    ];
    check(&setup, &cases, None);
}

/// Expressions evaluated for each row of a table, a join or a group.
#[test]
fn expressions_over_rows_match_sqlite() {
    let setup = [
        r#"CREATE TABLE t(id INTEGER PRIMARY KEY, a INT, b TEXT COLLATE NOCASE, c REAL, d)"#,
        r#"INSERT INTO t(a, b, c, d) VALUES(1,'abc',1.5,NULL),(2,'ABC',2,'x'),(NULL,'12',-0.5,3),(4,NULL,1e18,'2.0'),(-5,'a%c',NULL,x'6162'),(9223372036854775807,'',0,'')"#,
        r#"CREATE TABLE u(k INTEGER PRIMARY KEY, a TEXT, e)"#,
        r#"INSERT INTO u(a, e) VALUES('1',1),('2','abc'),(NULL,2.0)"#,
    ];
    let cases = [
        (
            r#"SELECT id, a + c, a * 2 - 1, a / 2, a % 3, -c, ~a, +b, a || b, a << 2, a & 6 FROM t WHERE id < 4 ORDER BY id"#,
            r#"1,2.5,1,0,1,-1.5,-2,'abc','1abc',4,0; 2,4.0,3,1,2,-2.0,-3,'ABC','2ABC',8,2; 3,NULL,NULL,NULL,NULL,0.5,NULL,'12',NULL,NULL,NULL"#,
        ),
        (
            r#"SELECT id, a + 1, typeof(a + 1), typeof(a * c), typeof(d + 0) FROM t WHERE id <> 6 ORDER BY id"#,
            r#"1,2,'integer','real','null'; 2,3,'integer','real','integer'; 3,NULL,'null','null','integer'; 4,5,'integer','real','real'; 5,-4,'integer','null','integer'"#,
        ),
        (
            r#"SELECT id, typeof(a + 1), typeof(-a), typeof(a * 2) FROM t WHERE id = 6"#,
            r#"6,'real','integer','real'"#,
        ),
        (
            r#"SELECT id, CAST(b AS INTEGER), CAST(d AS NUMERIC), CAST(a AS BLOB) IS NULL FROM t ORDER BY id"#,
            r#"1,0,NULL,0; 2,0,0,0; 3,12,3,1; 4,NULL,2,0; 5,0,0,0; 6,0,0,0"#,
        ),
        (
            r#"SELECT id, b = 'ABC', b < 'b', a = '1', d = 3, d > 'a', c BETWEEN a AND 5, a NOT BETWEEN 1 AND c FROM t ORDER BY id"#,
            r#"1,1,1,1,NULL,NULL,1,0; 2,1,1,0,0,1,1,0; 3,0,1,NULL,1,0,NULL,NULL; 4,NULL,NULL,0,0,0,0,0; 5,0,1,0,0,1,NULL,1; 6,0,1,0,0,0,0,1"#,
        ),
        (
            r#"SELECT id, a > 1 AND c > 1, a > 1 OR c > 1, NOT a, a IS NULL, b IS NOT NULL FROM t ORDER BY id"#,
            r#"1,0,1,0,0,1; 2,1,1,0,0,1; 3,0,NULL,NULL,1,1; 4,1,1,0,0,0; 5,0,NULL,0,0,1; 6,0,1,0,0,1"#,
        ),
        (
            r#"SELECT id, CASE WHEN a > 2 THEN 'big' WHEN a THEN b END, CASE b WHEN 'abc' THEN 1 WHEN d THEN 2 ELSE a END FROM t ORDER BY id"#,
            r#"1,'abc',1; 2,'ABC',1; 3,NULL,NULL; 4,'big',4; 5,'a%c',-5; 6,'big',2"#,
        ),
        (
            r#"SELECT id, coalesce(a, c, 'none'), quote(ifnull(b, d)), nullif(b, 'ABC'), iif(a > 1, b, a), iif(a, 1) FROM t ORDER BY id"#,
            r#"1,1,''abc'',NULL,1,1; 2,2,''ABC'',NULL,'ABC',1; 3,-0.5,''12'','12',NULL,NULL; 4,4,''2.0'',NULL,NULL,1; 5,-5,''a%c'','a%c',-5,1; 6,9223372036854775807,'''','','',1"#,
        ),
        (
            r#"SELECT id, length(b), upper(b), quote(lower(d)), substr(b, 2), substr(b, -2, 1), instr(b, 'c'), replace(b, 'a', a), trim(b, 'a') FROM t ORDER BY id"#,
            r#"1,3,'ABC','NULL','bc','b',3,'1bc','bc'; 2,3,'ABC',''x'','BC','B',0,'ABC','ABC'; 3,2,'12',''3'','2','1',0,NULL,'12'; 4,NULL,NULL,''2.0'',NULL,NULL,NULL,NULL,NULL; 5,3,'A%C',''ab'','%c','%',3,'-5%c','%c'; 6,0,'','''','','',0,'',''"#,
        ),
        (
            r#"SELECT id, min(b, 'B'), max(b COLLATE BINARY, 'B'), abs(a), typeof(d), hex(d) FROM t ORDER BY id"#,
            r#"1,'abc','abc',1,'null',''; 2,'ABC','B',2,'text','78'; 3,'12','B',NULL,'integer','33'; 4,NULL,NULL,4,'text','322E30'; 5,'a%c','a%c',5,'blob','6162'; 6,'','B',9223372036854775807,'text',''"#,
        ),
        (
            r#"SELECT id, b LIKE 'AB%', b GLOB 'a*', b LIKE 'a!%%' ESCAPE '!', b NOT LIKE '%c' FROM t ORDER BY id"#,
            r#"1,1,1,0,0; 2,1,0,0,0; 3,0,0,0,1; 4,NULL,NULL,NULL,NULL; 5,0,1,1,0; 6,0,0,0,1"#,
        ),
        (
            r#"SELECT json_array(json(json_array(a, b)), iif(a > 1, json('[1]'), '[1]'), coalesce(NULL, json('{}'))) FROM t WHERE id < 4 ORDER BY id"#,
            r#"'[[1,"abc"],"[1]",{}]'; '[[2,"ABC"],[1],{}]'; '[[null,"12"],"[1]",{}]'"#,
        ),
        (
            r#"SELECT sum(a * 2.0), total(length(b)), group_concat(b || '-' || id, ','), max(abs(a)), count(nullif(a, 2)) FROM t WHERE id < 6"#,
            r#"4.0,11.0,'abc-1,ABC-2,12-3,a%c-5',5,3"#,
        ),
        (
            r#"SELECT sum(id * 10) FILTER (WHERE a > 1 OR b = 'abc') FROM t"#,
            r#"130"#,
        ),
        (
            r#"SELECT length(b) + 0, count(*), min(id) FROM t GROUP BY length(b), a > 1 ORDER BY 1, 3"#,
            r#"NULL,1,4; 0,1,6; 2,1,3; 3,2,1; 3,1,2"#,
        ),
        (
            r#"SELECT t.id, u.k FROM t LEFT JOIN u ON u.e = t.a OR lower(t.b) = u.e ORDER BY 1, 2"#,
            r#"1,1; 1,2; 2,2; 2,3; 3,NULL; 4,NULL; 5,NULL; 6,NULL"#,
        ),
        (
            r#"SELECT id, (SELECT group_concat(k * t.id + 1) FROM u WHERE e <> t.id + 1) FROM t ORDER BY id"#,
            r#"1,'2,3'; 2,'3,5,7'; 3,'4,7,10'; 4,'5,9,13'; 5,'6,11,16'; 6,'7,13,19'"#,
        ),
        (
            r#"SELECT id, a IN (SELECT e FROM u) OR EXISTS (SELECT 1 FROM u WHERE u.a = t.id) FROM t ORDER BY id"#,
            r#"1,1; 2,1; 3,NULL; 4,0; 5,0; 6,0"#,
        ),
        (
            r#"SELECT typeof(a - 9223372036854775807), typeof(abs(a)) FROM t WHERE id = 5"#,
            r#"'real','integer'"#,
        ),
        (
            r#"SELECT id FROM t ORDER BY a OR nope"#,
            r#"error: no such column: nope"#,
        ),
        (
            r#"SELECT id FROM t ORDER BY CASE WHEN id THEN 1 ELSE nofn(a) END"#,
            r#"error: no such function: nofn"#,
        ),
        (
            r#"SELECT count(*) FROM t GROUP BY coalesce(id, nope)"#,
            r#"error: no such column: nope"#,
        ),
        (
            r#"SELECT count(*) FROM t GROUP BY a HAVING count(*) OR nope"#,
            r#"error: no such column: nope"#,
        ),
        (
            r#"SELECT count(*) FROM t WHERE id OR likelihood(a, 2)"#,
            r#"error: second argument to likelihood() must be a constant between 0.0 and 1.0"#,
        ),
    ];
    check(&setup, &cases, None);
}

/// UPDATE writes only the index entries that change; the pages stay in order.
#[test]
fn updates_keep_every_index_right() {
    let setup = [
        r#"PRAGMA page_size=512"#,
        r#"PRAGMA foreign_keys=ON"#,
        r#"CREATE TABLE t(id INTEGER PRIMARY KEY, slug TEXT UNIQUE, a INT, b, note TEXT COLLATE NOCASE)"#,
        r#"CREATE INDEX t_a ON t(a)"#,
        r#"CREATE INDEX t_ab ON t(a DESC, b)"#,
        r#"CREATE INDEX t_len ON t(length(note))"#,
        r#"CREATE INDEX t_hot ON t(b) WHERE a > 100"#,
        r#"CREATE UNIQUE INDEX t_note ON t(note, a)"#,
        r#"INSERT INTO t WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM c WHERE i<300) SELECT i, 's'||i, i%50, i*7%90, 'note '||i FROM c"#,
        r#"CREATE TABLE tree(id INTEGER PRIMARY KEY, code TEXT UNIQUE, parent TEXT REFERENCES tree(code) ON UPDATE CASCADE)"#,
        r#"INSERT INTO tree VALUES(1,'a',NULL),(2,'b','a'),(3,'c','c'),(4,'d','b')"#,
        r#"CREATE TABLE log(msg)"#,
        r#"CREATE TRIGGER tree_u AFTER UPDATE ON tree BEGIN INSERT INTO log VALUES(old.code||'>'||new.code||':'||ifnull(new.parent,'-')); END"#,
    ];
    let cases = [
        (r#"UPDATE t SET a = a + 1"#, r#""#),
        (
            r#"SELECT count(*), sum(a), sum(length(note)), sum(b), (SELECT count(*) FROM t WHERE a > 100), (SELECT group_concat(id) FROM (SELECT id FROM t WHERE length(note) = 9 ORDER BY id)) FROM t"#,
            r#"300,7350,2292,13200,0,NULL"#,
        ),
        (r#"PRAGMA integrity_check"#, r#"'ok'"#),
        (r#"UPDATE t SET a = a * 1000 WHERE id % 3 = 0"#, r#""#),
        (
            r#"SELECT count(*), sum(a), sum(length(note)), sum(b), (SELECT count(*) FROM t WHERE a > 100), (SELECT group_concat(id) FROM (SELECT id FROM t WHERE length(note) = 9 ORDER BY id)) FROM t"#,
            r#"300,7350,2292,13200,0,NULL"#,
        ),
        (r#"PRAGMA integrity_check"#, r#"'ok'"#),
        (
            r#"UPDATE t SET note = note || substr('....................', 1, id % 20)"#,
            r#""#,
        ),
        (
            r#"SELECT count(*), sum(a), sum(length(note)), sum(b), (SELECT count(*) FROM t WHERE a > 100), (SELECT group_concat(id) FROM (SELECT id FROM t WHERE length(note) = 9 ORDER BY id)) FROM t"#,
            r#"300,7350,2292,13200,0,NULL"#,
        ),
        (r#"PRAGMA integrity_check"#, r#"'ok'"#),
        (
            r#"UPDATE t SET note = upper(note), b = b || 'x' WHERE id BETWEEN 40 AND 90"#,
            r#""#,
        ),
        (
            r#"SELECT count(*), sum(a), sum(length(note)), sum(b), (SELECT count(*) FROM t WHERE a > 100), (SELECT group_concat(id) FROM (SELECT id FROM t WHERE length(note) = 9 ORDER BY id)) FROM t"#,
            r#"300,7350,2292,13200,0,NULL"#,
        ),
        (r#"PRAGMA integrity_check"#, r#"'ok'"#),
        (
            r#"UPDATE t SET note = 'n' || id, a = 7 WHERE id % 2"#,
            r#""#,
        ),
        (
            r#"SELECT count(*), sum(a), sum(length(note)), sum(b), (SELECT count(*) FROM t WHERE a > 100), (SELECT group_concat(id) FROM (SELECT id FROM t WHERE length(note) = 9 ORDER BY id)) FROM t"#,
            r#"300,7350,2292,13200,0,NULL"#,
        ),
        (r#"PRAGMA integrity_check"#, r#"'ok'"#),
        (
            r#"UPDATE t SET slug = 's2' WHERE id = 1"#,
            r#"error: UNIQUE constraint failed: t.slug"#,
        ),
        (
            r#"SELECT count(*), sum(a), sum(length(note)), sum(b), (SELECT count(*) FROM t WHERE a > 100), (SELECT group_concat(id) FROM (SELECT id FROM t WHERE length(note) = 9 ORDER BY id)) FROM t"#,
            r#"300,7350,2292,13200,0,NULL"#,
        ),
        (r#"PRAGMA integrity_check"#, r#"'ok'"#),
        (
            r#"UPDATE OR IGNORE t SET slug = 's' || (id + 1) WHERE id IN (5, 300)"#,
            r#""#,
        ),
        (
            r#"SELECT count(*), sum(a), sum(length(note)), sum(b), (SELECT count(*) FROM t WHERE a > 100), (SELECT group_concat(id) FROM (SELECT id FROM t WHERE length(note) = 9 ORDER BY id)) FROM t"#,
            r#"300,7350,2292,13200,0,NULL"#,
        ),
        (r#"PRAGMA integrity_check"#, r#"'ok'"#),
        (r#"UPDATE OR REPLACE t SET slug = 's9' WHERE id = 8"#, r#""#),
        (
            r#"SELECT count(*), sum(a), sum(length(note)), sum(b), (SELECT count(*) FROM t WHERE a > 100), (SELECT group_concat(id) FROM (SELECT id FROM t WHERE length(note) = 9 ORDER BY id)) FROM t"#,
            r#"300,7350,2292,13200,0,NULL"#,
        ),
        (r#"PRAGMA integrity_check"#, r#"'ok'"#),
        (
            r#"UPDATE t SET slug = lower(slug), b = NULL WHERE a = 7"#,
            r#""#,
        ),
        (
            r#"SELECT count(*), sum(a), sum(length(note)), sum(b), (SELECT count(*) FROM t WHERE a > 100), (SELECT group_concat(id) FROM (SELECT id FROM t WHERE length(note) = 9 ORDER BY id)) FROM t"#,
            r#"300,7350,2292,13200,0,NULL"#,
        ),
        (r#"PRAGMA integrity_check"#, r#"'ok'"#),
        (
            r#"UPDATE t SET b = (SELECT count(*) FROM t AS x WHERE x.a = t.a) WHERE id < 30"#,
            r#""#,
        ),
        (
            r#"SELECT count(*), sum(a), sum(length(note)), sum(b), (SELECT count(*) FROM t WHERE a > 100), (SELECT group_concat(id) FROM (SELECT id FROM t WHERE length(note) = 9 ORDER BY id)) FROM t"#,
            r#"300,7350,2292,13200,0,NULL"#,
        ),
        (r#"PRAGMA integrity_check"#, r#"'ok'"#),
        (r#"DELETE FROM t WHERE id % 4 = 1"#, r#""#),
        (
            r#"SELECT count(*), sum(a), sum(length(note)), sum(b), (SELECT count(*) FROM t WHERE a > 100), (SELECT group_concat(id) FROM (SELECT id FROM t WHERE length(note) = 9 ORDER BY id)) FROM t"#,
            r#"300,7350,2292,13200,0,NULL"#,
        ),
        (r#"PRAGMA integrity_check"#, r#"'ok'"#),
        (
            r#"INSERT INTO t(slug, a, b, note) WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM c WHERE i<300) SELECT 'z'||i, i, i, 'again '||i FROM c WHERE i < 120"#,
            r#""#,
        ),
        (
            r#"SELECT count(*), sum(a), sum(length(note)), sum(b), (SELECT count(*) FROM t WHERE a > 100), (SELECT group_concat(id) FROM (SELECT id FROM t WHERE length(note) = 9 ORDER BY id)) FROM t"#,
            r#"300,7350,2292,13200,0,NULL"#,
        ),
        (r#"PRAGMA integrity_check"#, r#"'ok'"#),
        (
            r#"SELECT id, a FROM t INDEXED BY t_a WHERE a BETWEEN 5 AND 9 ORDER BY id"#,
            r#"5,5; 6,6; 7,7; 8,8; 9,9; 55,5; 56,6; 57,7; 58,8; 59,9; 105,5; 106,6; 107,7; 108,8; 109,9; 155,5; 156,6; 157,7; 158,8; 159,9; 205,5; 206,6; 207,7; 208,8; 209,9; 255,5; 256,6; 257,7; 258,8; 259,9"#,
        ),
        (
            r#"SELECT id, b FROM t INDEXED BY t_hot WHERE a > 100 AND b > 50 ORDER BY id"#,
            r#""#,
        ),
        (
            r#"SELECT id FROM t INDEXED BY t_ab WHERE a = 7 ORDER BY id LIMIT 20"#,
            r#"7; 57; 107; 157; 207; 257"#,
        ),
        (r#"UPDATE tree SET code = 'x' WHERE id = 1"#, r#""#),
        (
            r#"UPDATE tree SET code = 'k', parent = 'k' WHERE id = 3"#,
            r#""#,
        ),
        (
            r#"UPDATE tree SET parent = 'zz' WHERE id = 4"#,
            r#"error: FOREIGN KEY constraint failed"#,
        ),
        (r#"UPDATE tree SET code = 'x' WHERE id = 2"#, r#""#),
        (r#"UPDATE tree SET code = upper(code)"#, r#""#),
        (
            r#"SELECT * FROM tree"#,
            r#"1,'a',NULL; 2,'b','a'; 3,'c','c'; 4,'d','b'"#,
        ),
        (r#"SELECT msg FROM log ORDER BY msg"#, r#""#),
        (r#"PRAGMA integrity_check"#, r#"'ok'"#),
    ];
    check(&setup, &cases, None);
}

/// Conditions of subqueries that compare columns with the row of an enclosing query.
#[test]
fn conditions_on_the_outer_row_match_sqlite() {
    let setup = [
        r#"CREATE TABLE o(id INTEGER PRIMARY KEY, a INT, b TEXT COLLATE NOCASE, c)"#,
        r#"INSERT INTO o VALUES(1,1,'x',1),(2,2,'Y','2'),(3,NULL,'z',3.0),(4,2,NULL,x'31')"#,
        r#"CREATE TABLE i(k INT, a, b TEXT)"#,
        r#"INSERT INTO i VALUES(1,1,'X'),(2,'2','y'),(3,3,'z'),(NULL,2,'Y'),(2,2.0,NULL),(1,NULL,'x')"#,
    ];
    let cases = [
        (
            r#"SELECT id, (SELECT count(*) FROM i WHERE i.k = o.a) FROM o ORDER BY id"#,
            r#"1,2; 2,2; 3,0; 4,2"#,
        ),
        (
            r#"SELECT id, (SELECT count(*) FROM i WHERE o.a = i.a) FROM o ORDER BY id"#,
            r#"1,1; 2,3; 3,0; 4,3"#,
        ),
        (
            r#"SELECT id, (SELECT count(*) FROM i WHERE i.b = o.b) FROM o ORDER BY id"#,
            r#"1,1; 2,1; 3,1; 4,0"#,
        ),
        (
            r#"SELECT id, (SELECT count(*) FROM i WHERE o.b = i.b) FROM o ORDER BY id"#,
            r#"1,2; 2,2; 3,1; 4,0"#,
        ),
        (
            r#"SELECT id, (SELECT count(*) FROM i WHERE i.a = o.c), (SELECT count(*) FROM i WHERE i.b >= o.c) FROM o ORDER BY id"#,
            r#"1,1,5; 2,1,5; 3,1,5; 4,0,0"#,
        ),
        (
            r#"SELECT id, (SELECT count(*) FROM i WHERE a = o.a AND k < o.id) FROM o ORDER BY id"#,
            r#"1,0; 2,0; 3,0; 4,2"#,
        ),
        (
            r#"SELECT id, (SELECT count(*) FROM i WHERE k = id OR b = o.b COLLATE BINARY) FROM o ORDER BY id"#,
            r#"1,2; 2,3; 3,1; 4,0"#,
        ),
        (
            r#"SELECT id, (SELECT count(*) FROM i JOIN o AS p ON p.a = i.k WHERE p.b = o.b AND i.a <> o.id) FROM o ORDER BY id"#,
            r#"1,0; 2,0; 3,0; 4,0"#,
        ),
        (
            r#"SELECT id, (SELECT count(*) FROM i WHERE k IN (SELECT a FROM o AS q WHERE q.id = o.id)) FROM o ORDER BY id"#,
            r#"1,2; 2,2; 3,0; 4,2"#,
        ),
        (
            r#"SELECT id, (SELECT count(*) FROM i WHERE k = o.a AND a IN (SELECT id FROM o)) FROM o ORDER BY id"#,
            r#"1,1; 2,2; 3,0; 4,2"#,
        ),
        (
            r#"SELECT id, (SELECT (SELECT count(*) FROM i WHERE i.k = p.a AND i.a = o.id) FROM o AS p WHERE p.id = o.a) FROM o ORDER BY id"#,
            r#"1,1; 2,2; 3,NULL; 4,0"#,
        ),
        (
            r#"SELECT a AS z, (SELECT count(*) FROM i WHERE k = z) FROM o ORDER BY id"#,
            r#"error: no such column: z"#,
        ),
        (
            r#"UPDATE o SET a = (SELECT count(*) FROM i WHERE i.k = o.a) WHERE id < 4"#,
            r#""#,
        ),
        (
            r#"SELECT * FROM o WHERE id < 4 ORDER BY id"#,
            r#"1,1,'x',1; 2,2,'Y','2'; 3,NULL,'z',3.0"#,
        ),
        (
            r#"UPDATE o SET a = 5 WHERE EXISTS (SELECT 1 FROM i WHERE i.b = o.b AND i.k = nope)"#,
            r#"error: no such column: nope"#,
        ),
        (
            r#"DELETE FROM o WHERE (SELECT count(*) FROM i WHERE i.b = o.b) = 1"#,
            r#""#,
        ),
        (r#"SELECT id FROM o ORDER BY id"#, r#"1; 2; 3; 4"#),
    ];
    check(&setup, &cases, None);
}

/// Queries that an index can answer without the table.
#[test]
fn rows_read_from_an_index_match_sqlite() {
    let setup = [
        r#"CREATE TABLE t(id INTEGER PRIMARY KEY, a INT, r REAL, x TEXT COLLATE NOCASE, u, big TEXT)"#,
        r#"CREATE INDEX t_a ON t(a, r)"#,
        r#"CREATE INDEX t_r ON t(r DESC)"#,
        r#"CREATE INDEX t_x ON t(x, u)"#,
        r#"CREATE INDEX t_bin ON t(x COLLATE BINARY, a)"#,
        r#"CREATE INDEX t_u ON t(u, x)"#,
        r#"CREATE INDEX t_big ON t(big, a)"#,
        r#"INSERT INTO t(a, r, x, u, big) VALUES(1,1,'a',2,'s'),(1,2.5,'A',2.0,'s'),(2,3,'b','2',NULL),(2,-0.0,'B',x'32','s'),(NULL,NULL,NULL,NULL,'t'),(3,123456789.5,'a','x',NULL),(1,7,'c',2,'t'),(5,5,'a',NULL,'s')"#,
        r#"INSERT INTO t(a, r, x, u, big) SELECT 9, a, 'long', u, replace(hex(zeroblob(3000)), '00', 'pad') || a FROM t WHERE a < 3"#,
        r#"ALTER TABLE t ADD COLUMN e REAL DEFAULT 4"#,
        r#"CREATE INDEX t_e ON t(e, a)"#,
        r#"UPDATE t SET e = 6 WHERE a = 1"#,
        r#"DELETE FROM t WHERE id = 3"#,
    ];
    let cases = [
        (
            r#"SELECT id, a, r, typeof(r) FROM t WHERE a = 1 ORDER BY 1"#,
            r#"1,1,1.0,'real'; 2,1,2.5,'real'; 7,1,7.0,'real'"#,
        ),
        (r#"SELECT count(*), sum(r) FROM t WHERE a = 2"#, r#"1,0.0"#),
        (
            r#"SELECT r, typeof(r), id FROM t WHERE r BETWEEN 1 AND 7 ORDER BY 1, 3"#,
            r#"1.0,'real',1; 1.0,'real',9; 1.0,'real',10; 1.0,'real',11; 2.0,'real',12; 2.0,'real',13; 2.5,'real',2; 5.0,'real',8; 7.0,'real',7"#,
        ),
        (
            r#"SELECT x, quote(u), typeof(u) FROM t WHERE x = 'A' ORDER BY id"#,
            r#"'a','2','integer'; 'A','2.0','real'; 'a',''x'','text'; 'a','NULL','null'"#,
        ),
        (
            r#"SELECT x, a FROM t WHERE x = 'a' COLLATE BINARY ORDER BY id"#,
            r#"'a',1; 'a',3; 'a',5"#,
        ),
        (
            r#"SELECT quote(u), typeof(u), x FROM t WHERE u = 2 ORDER BY id"#,
            r#"'2','integer','a'; '2.0','real','A'; '2','integer','c'; '2','integer','long'; '2.0','real','long'; '2','integer','long'"#,
        ),
        (
            r#"SELECT quote(u), typeof(u) FROM t WHERE u IN (2, '2', x'32') ORDER BY id"#,
            r#"'2','integer'; '2.0','real'; 'X'32'','blob'; '2','integer'; '2','integer'; '2.0','real'; '2','integer'; 'X'32'','blob'; ''2'','text'"#,
        ),
        (
            r#"SELECT e, typeof(e), a FROM t WHERE e = 4 ORDER BY id"#,
            r#"4.0,'real',2; 4.0,'real',NULL; 4.0,'real',3; 4.0,'real',5; 4.0,'real',9; 4.0,'real',9; 4.0,'real',9; 4.0,'real',9; 4.0,'real',9"#,
        ),
        (
            r#"SELECT e, count(*) FROM t WHERE e IN (4, 6) GROUP BY e"#,
            r#"4.0,9; 6.0,3"#,
        ),
        (
            r#"SELECT a, length(big) FROM t WHERE big > 'pad' AND big < 'pae' ORDER BY id"#,
            r#"9,9001; 9,9001; 9,9001; 9,9001; 9,9001"#,
        ),
        (
            r#"SELECT count(*), max(length(big)) FROM t WHERE big = (SELECT max(big) FROM t WHERE big < 'q')"#,
            r#"2,9001"#,
        ),
        (
            r#"SELECT x FROM t WHERE x = 'a' ORDER BY x, u"#,
            r#"'a'; 'a'; 'A'; 'a'"#,
        ),
        (
            r#"SELECT quote(u), x FROM t WHERE u IS NOT NULL ORDER BY u, x, id"#,
            r#"'2','a'; '2.0','A'; '2','c'; '2','long'; '2.0','long'; '2','long'; ''2'','long'; ''x'','a'; 'X'32'','B'; 'X'32'','long'"#,
        ),
        (
            r#"SELECT rowid, r FROM t WHERE r > 2 ORDER BY r DESC"#,
            r#"6,123456789.5; 7,7.0; 8,5.0; 2,2.5"#,
        ),
        (
            r#"SELECT p.id, count(q.r) FROM t p LEFT JOIN t q ON q.a = p.a GROUP BY p.id ORDER BY 1"#,
            r#"1,3; 2,3; 4,1; 5,0; 6,1; 7,3; 8,1; 9,5; 10,5; 11,5; 12,5; 13,5"#,
        ),
        (
            r#"SELECT id, (SELECT sum(r) FROM t q WHERE q.a = t.a), (SELECT count(*) FROM t q WHERE q.x = t.x) FROM t ORDER BY id"#,
            r#"1,10.5,4; 2,10.5,4; 4,0.0,1; 5,NULL,0; 6,123456789.5,4; 7,10.5,1; 8,5.0,4; 9,7.0,5; 10,7.0,5; 11,7.0,5; 12,7.0,5; 13,7.0,5"#,
        ),
        (
            r#"SELECT id, (SELECT typeof(q.u) || q.id FROM t q WHERE q.id = t.a) FROM t ORDER BY id"#,
            r#"1,'integer1'; 2,'integer1'; 4,'real2'; 5,NULL; 6,NULL; 7,'integer1'; 8,'null5'; 9,'integer9'; 10,'integer9'; 11,'integer9'; 12,'integer9'; 13,'integer9'"#,
        ),
    ];
    check(&setup, &cases, None);
}

/// Error text, and `changes()`, `total_changes()` and `last_insert_rowid()` after each statement.
#[test]
fn constraint_errors_and_counters_match_sqlite() {
    let setup = [
        r#"PRAGMA foreign_keys = ON"#,
        r#"CREATE TABLE par(a INTEGER PRIMARY KEY)"#,
        r#"CREATE TABLE chi(id INTEGER PRIMARY KEY, x UNIQUE, y REFERENCES par, z NOT NULL DEFAULT 1, UNIQUE(y, z))"#,
        r#"CREATE UNIQUE INDEX chi_expr ON chi(lower(x))"#,
        r#"CREATE TABLE st(a INT NOT NULL, b INT) STRICT"#,
        r#"CREATE TABLE sg(a INT NOT NULL, b INT, v ANY AS (a)) STRICT"#,
        r#"INSERT INTO par VALUES(1),(2),(3)"#,
        r#"INSERT INTO chi VALUES(1,'one',1,1),(2,'two',2,1)"#,
    ];
    let cases = [
        (
            r#"INSERT INTO chi VALUES(3,'one',3,1)"#,
            r#"error: UNIQUE constraint failed: index 'chi_expr' -> 0,5,2"#,
        ),
        (
            r#"INSERT INTO chi VALUES(1,'new',3,1)"#,
            r#"error: UNIQUE constraint failed: chi.id -> 0,5,2"#,
        ),
        (
            r#"INSERT INTO chi VALUES(3,'new',1,1)"#,
            r#"error: UNIQUE constraint failed: chi.y, chi.z -> 0,5,2"#,
        ),
        (
            r#"INSERT INTO chi VALUES(3,'ONE',3,1)"#,
            r#"error: UNIQUE constraint failed: index 'chi_expr' -> 0,5,2"#,
        ),
        (
            r#"INSERT INTO chi VALUES(3,'new',3,NULL)"#,
            r#"error: NOT NULL constraint failed: chi.z -> 0,5,2"#,
        ),
        (
            r#"INSERT INTO chi VALUES(3,'a',3,1),(4,'one',3,2)"#,
            r#"error: UNIQUE constraint failed: index 'chi_expr' -> 0,5,3"#,
        ),
        (
            r#"INSERT INTO chi VALUES(3,'a',9,1)"#,
            r#"error: FOREIGN KEY constraint failed -> 0,5,2"#,
        ),
        (
            r#"INSERT INTO chi VALUES(3,'a',3,1),(4,'b',9,2)"#,
            r#"error: FOREIGN KEY constraint failed -> 0,5,4"#,
        ),
        (
            r#"INSERT INTO chi SELECT 7,'a',9,1"#,
            r#"error: FOREIGN KEY constraint failed -> 0,5,7"#,
        ),
        (
            r#"INSERT OR IGNORE INTO chi VALUES(3,'one',3,1)"#,
            r#"-> 0,5,2"#,
        ),
        (
            r#"INSERT OR REPLACE INTO chi VALUES(3,'one',3,1)"#,
            r#"-> 1,6,3"#,
        ),
        (
            r#"INSERT INTO chi VALUES(1,2)"#,
            r#"error: table chi has 4 columns but 2 values were supplied -> 2,5,2"#,
        ),
        (
            r#"INSERT INTO chi(id,x) VALUES(1,2,3)"#,
            r#"error: 3 values for 2 columns -> 2,5,2"#,
        ),
        (
            r#"INSERT INTO chi(nope) VALUES(1)"#,
            r#"error: table chi has no column named nope -> 2,5,2"#,
        ),
        (
            r#"INSERT INTO nope VALUES(1)"#,
            r#"error: no such table: nope -> 2,5,2"#,
        ),
        (
            r#"UPDATE chi SET z = NULL"#,
            r#"error: NOT NULL constraint failed: chi.z -> 0,5,2"#,
        ),
        (
            r#"UPDATE chi SET nope = 1"#,
            r#"error: no such column: nope -> 2,5,2"#,
        ),
        (
            r#"UPDATE chi SET x = 'same'"#,
            r#"error: UNIQUE constraint failed: index 'chi_expr' -> 0,5,2"#,
        ),
        (
            r#"DELETE FROM par"#,
            r#"error: FOREIGN KEY constraint failed -> 0,5,2"#,
        ),
        (r#"DELETE FROM par WHERE a = 3"#, r#"-> 1,6,2"#),
        (
            r#"INSERT INTO st VALUES(NULL,'text')"#,
            r#"error: NOT NULL constraint failed: st.a -> 0,5,2"#,
        ),
        (
            r#"INSERT INTO sg VALUES(NULL,'text')"#,
            r#"error: cannot store TEXT value in INT column sg.b -> 0,5,2"#,
        ),
        (
            r#"INSERT INTO st VALUES(1,'text')"#,
            r#"error: cannot store TEXT value in INT column st.b -> 0,5,2"#,
        ),
        (
            r#"INSERT INTO chi(x) VALUES('new') ON CONFLICT(nope) DO NOTHING"#,
            r#"error: no such column: nope -> 2,5,2"#,
        ),
        (
            r#"INSERT INTO chi(id,x,y) VALUES(9,'one',3) ON CONFLICT(x) DO UPDATE SET z = 5"#,
            r#"-> 1,6,2"#,
        ),
    ];
    check(
        &setup,
        &cases,
        Some(r#"SELECT changes(), total_changes(), last_insert_rowid()"#),
    );
}

/// `ORDER BY ... LIMIT` over joins and tables, where only the first rows need to be read.
#[test]
fn first_rows_of_a_join_match_sqlite() {
    let setup = [
        r#"CREATE TABLE u(id INTEGER PRIMARY KEY, name TEXT COLLATE NOCASE, grp INT)"#,
        r#"CREATE INDEX u_grp ON u(grp)"#,
        r#"CREATE TABLE p(id INTEGER PRIMARY KEY, uid INT, st TEXT, at INT, n REAL)"#,
        r#"CREATE INDEX p_st_at ON p(st, at DESC)"#,
        r#"CREATE INDEX p_uid_at ON p(uid, at)"#,
        r#"CREATE INDEX p_at ON p(at)"#,
        r#"CREATE TABLE tg(pid INT, tag TEXT, PRIMARY KEY(pid, tag)) WITHOUT ROWID"#,
        r#"CREATE INDEX tg_tag ON tg(tag)"#,
        r#"WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM c WHERE i < 90) INSERT INTO u SELECT i, CASE i % 3 WHEN 0 THEN 'n' ELSE 'N' END || (i * 7 % 50), nullif(i % 6, 0) FROM c"#,
        r#"WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM c WHERE i < 700) INSERT INTO p SELECT i, nullif(i * 13 % 100, 0), CASE i % 4 WHEN 0 THEN 'draft' WHEN 1 THEN NULL ELSE 'live' END, nullif(i * 37 % 211, 5), i / 8.0 FROM c"#,
        r#"INSERT INTO tg SELECT id, 't' || (id % 9) FROM p UNION SELECT id, 't' || (id % 4) FROM p WHERE id % 5 > 0"#,
    ];
    let cases = [
        (
            r#"SELECT p.id, p.at, u.name FROM p JOIN u ON u.id = p.uid WHERE p.st = 'live' ORDER BY p.at DESC, p.id LIMIT 7"#,
            r#"479,210,'n39'; 690,210,'N40'; 114,209,'N24'; 171,208,'N11'; 382,208,'n12'; 439,207,'N49'; 650,207,'N0'"#,
        ),
        (
            r#"SELECT p.id, p.at, u.name FROM u JOIN p ON u.id = p.uid WHERE p.st = 'live' ORDER BY p.at DESC, u.id DESC, p.id LIMIT 7 OFFSET 5"#,
            r#"650,207,'N0'; 439,207,'N49'; 74,206,'N34'; 342,205,'N22'; 131,205,'n21'; 399,204,'n9'; 610,204,'n10'"#,
        ),
        (
            r#"SELECT p.id, p.at, u.name, (SELECT count(*) FROM tg WHERE tg.pid = p.id) AS n FROM p LEFT JOIN u ON u.id = p.uid WHERE p.st = 'live' ORDER BY p.at, n DESC, p.id LIMIT 9"#,
            r#"559,NULL,'N19',2; 211,0,'N1',2; 422,0,'N2',2; 154,1,'N14',2; 519,2,'N29',2; 251,3,'n41',2; 462,3,'n42',2; 194,4,'N4',2; 502,6,'N32',2"#,
        ),
        (
            r#"SELECT p.id, u.id FROM p LEFT JOIN u ON u.id = p.uid WHERE u.id IS NULL ORDER BY p.at, p.id LIMIT 6"#,
            r#"23,NULL; 46,NULL; 200,NULL; 69,NULL; 223,NULL; 92,NULL"#,
        ),
        (
            r#"SELECT p.id, p.at FROM p JOIN u ON u.id = p.uid WHERE u.grp = 2 ORDER BY p.at DESC, p.id LIMIT 8"#,
            r#"536,209; 650,207; 74,206; 188,204; 302,202; 416,200; 222,196; 336,194"#,
        ),
        (
            r#"SELECT p.id, p.at FROM p JOIN u ON u.id = p.uid WHERE u.id = 17 ORDER BY p.at DESC LIMIT 4"#,
            r#"609,167; 409,152; 209,137; 9,122"#,
        ),
        (
            r#"SELECT p.id, tg.tag FROM p JOIN tg ON tg.pid = p.id WHERE tg.tag = 't3' ORDER BY p.id DESC LIMIT 5"#,
            r#"699,'t3'; 696,'t3'; 691,'t3'; 687,'t3'; 683,'t3'"#,
        ),
        (
            r#"SELECT p.id, tg.tag FROM p JOIN tg ON tg.pid = p.id ORDER BY p.id, tg.tag DESC LIMIT 9 OFFSET 2"#,
            r#"3,'t3'; 4,'t4'; 4,'t0'; 5,'t5'; 6,'t6'; 6,'t2'; 7,'t7'; 7,'t3'; 8,'t8'"#,
        ),
        (
            r#"SELECT u.id, u.name, p.id FROM u JOIN p ON p.uid = u.id AND p.n > 40 ORDER BY u.id DESC, p.n LIMIT 6"#,
            r#"90,'n30',330; 90,'n30',430; 90,'n30',530; 90,'n30',630; 89,'N23',353; 89,'N23',453"#,
        ),
        (
            r#"SELECT p.id, u.name FROM p JOIN u ON u.id = p.uid ORDER BY p.at DESC NULLS FIRST, p.id LIMIT 5"#,
            r#"137,'n17'; 348,'n18'; 559,'N19'; 57,'N37'; 268,'n38'"#,
        ),
        (
            r#"SELECT p.id AS x, u.name FROM p JOIN u ON u.id = p.uid ORDER BY x DESC LIMIT 5"#,
            r#"699,'n9'; 698,'N18'; 697,'N27'; 696,'n36'; 695,'N45'"#,
        ),
        (
            r#"SELECT p.id, u.name FROM p JOIN u ON u.id = p.uid WHERE EXISTS (SELECT 1 FROM tg WHERE tg.pid = p.id AND tag = 't8') ORDER BY 1 LIMIT 5"#,
            r#"8,'N28'; 17,'n47'; 26,'N16'; 35,'N35'; 44,'n4'"#,
        ),
        (
            r#"SELECT p.id, u.id FROM p JOIN u ON u.id = p.uid WHERE u.name = 'n7' ORDER BY p.id LIMIT 3"#,
            r#"27,51; 77,1; 127,51"#,
        ),
        (
            r#"SELECT p.id, u.id FROM p JOIN u ON u.id = p.uid WHERE p.at > 100 AND u.grp IS NULL ORDER BY p.at, p.id LIMIT 6"#,
            r#"362,6; 248,24; 134,42; 20,60; 596,48; 482,66"#,
        ),
        (
            r#"SELECT a.id, b.id FROM p a JOIN p b ON b.at = a.at AND b.id <> a.id WHERE a.st = 'draft' ORDER BY a.at DESC, a.id, b.id LIMIT 8"#,
            r#"268,57; 268,479; 268,690; 536,114; 536,325; 228,17; 228,439; 228,650"#,
        ),
        (
            r#"SELECT p.id, u.name FROM p JOIN u ON u.id = p.uid WHERE p.st = 'live' ORDER BY p.at DESC LIMIT 0"#,
            r#""#,
        ),
        (
            r#"SELECT id, at FROM p WHERE st = 'live' ORDER BY at DESC, id DESC LIMIT 6"#,
            r#"690,210; 479,210; 114,209; 382,208; 171,208; 650,207"#,
        ),
        (
            r#"SELECT id, at FROM p ORDER BY at, n DESC LIMIT 9 OFFSET 3"#,
            r#"633,0; 422,0; 211,0; 576,1; 365,1; 154,1; 519,2; 308,2; 97,2"#,
        ),
        (
            r#"SELECT id, at FROM p WHERE n > 60 ORDER BY at DESC, id LIMIT 6"#,
            r#"690,210; 536,209; 593,208; 650,207; 496,206; 553,205"#,
        ),
        (
            r#"SELECT id, at FROM p WHERE n < 2 ORDER BY at, id LIMIT 20"#,
            r#"6,11; 12,22; 1,37; 7,48; 13,59; 2,74; 8,85; 14,96; 3,111; 9,122; 15,133; 4,148; 10,159; 5,185; 11,196"#,
        ),
        (
            r#"SELECT id FROM p WHERE id IN (9, 3, 500, 3, 77) ORDER BY id DESC, n LIMIT 3"#,
            r#"500; 77; 9"#,
        ),
        (
            r#"SELECT id, at, count(*) OVER () FROM p WHERE st = 'live' ORDER BY at DESC, id LIMIT 2"#,
            r#"479,210,350; 690,210,350"#,
        ),
        (
            r#"SELECT id, at FROM p ORDER BY at, count(*) OVER (ORDER BY id), id LIMIT 3"#,
            r#"137,NULL; 348,NULL; 559,NULL"#,
        ),
    ];
    check(&setup, &cases, None);
}

/// The `ON` of an inner join is part of `WHERE`.
#[test]
fn on_may_mention_tables_joined_later() {
    let setup = [
        r#"CREATE TABLE u(id INTEGER PRIMARY KEY, name TEXT COLLATE NOCASE, age INT, city TEXT)"#,
        r#"CREATE INDEX u_name ON u(name)"#,
        r#"CREATE INDEX u_city_age ON u(city, age)"#,
        r#"INSERT INTO u VALUES(1,'Ann',30,'Oslo'),(2,'bob',25,'Rome'),(3,'Cat',NULL,'Oslo'),(4,'dan',41,NULL),(5,'ann',30,'Rome')"#,
        r#"CREATE TABLE p(id INTEGER PRIMARY KEY, uid INT, tag, n REAL)"#,
        r#"CREATE INDEX p_uid ON p(uid)"#,
        r#"CREATE INDEX p_tag ON p(tag)"#,
        r#"INSERT INTO p VALUES(10,1,'a',1.5),(11,1,2,2.0),(12,2,'2',NULL),(13,NULL,2.0,4.0),(14,5,'A',5.0),(15,99,NULL,6.0)"#,
        r#"CREATE TABLE k(a TEXT, b INT, v, PRIMARY KEY(a, b)) WITHOUT ROWID"#,
        r#"INSERT INTO k VALUES('x',1,'x1'),('x',2,'x2'),('y',1,'y1'),('z',3,NULL)"#,
    ];
    let cases = [
        (
            r#"SELECT u.id, p.id, k.v FROM u JOIN p ON p.uid = u.id AND p.id = k.b + 10 JOIN k ON k.a = 'x' ORDER BY 1, 2"#,
            r#"1,11,'x1'; 2,12,'x2'"#,
        ),
        (
            r#"SELECT u.id, p.id, k.v FROM u JOIN p ON p.uid = u.id AND k.b = 1 LEFT JOIN k ON k.b = u.id ORDER BY 1, 2, 3"#,
            r#"1,10,'x1'; 1,10,'y1'; 1,11,'x1'; 1,11,'y1'"#,
        ),
        (
            r#"SELECT u.id, p.id FROM u JOIN p ON EXISTS (SELECT 1 FROM k WHERE k.b = q.id) AND p.uid = u.id JOIN u q ON q.id = u.id + 1 ORDER BY 1, 2"#,
            r#"1,10; 1,11; 2,12"#,
        ),
        (
            r#"SELECT u.id, p.id, q.id FROM u JOIN p ON p.uid = u.id AND (SELECT count(*) FROM k WHERE k.b = q.id) = 1 LEFT JOIN u q ON q.id = u.id + 1 ORDER BY 1, 2"#,
            r#"1,10,2; 1,11,2; 2,12,3"#,
        ),
        (
            r#"SELECT u.id, (SELECT count(*) FROM p JOIN k ON k.b = id2 JOIN (SELECT 1 AS id2) ON 1 WHERE p.uid = u.id) FROM u ORDER BY 1"#,
            r#"1,4; 2,2; 3,0; 4,0; 5,2"#,
        ),
        (
            r#"SELECT * FROM u JOIN p ON nope = 1 JOIN k"#,
            r#"error: no such column: nope"#,
        ),
    ];
    check(&setup, &cases, None);
}

/// Equality with the first columns of an index and a range on the next one, read or only counted.
#[test]
fn index_ranges_after_equal_keys_match_sqlite() {
    let setup = [
        r#"CREATE TABLE p(id INTEGER PRIMARY KEY, st TEXT COLLATE NOCASE, n INT, r REAL, u)"#,
        r#"CREATE INDEX p_st_n ON p(st, n)"#,
        r#"CREATE INDEX p_n_r ON p(n, r DESC)"#,
        r#"CREATE INDEX p_u ON p(u, st COLLATE BINARY, n)"#,
        r#"CREATE INDEX p_some ON p(r) WHERE n > 3"#,
        r#"CREATE TABLE w(a INT, b TEXT, c REAL, d, PRIMARY KEY(a, b)) WITHOUT ROWID"#,
        r#"CREATE INDEX w_c ON w(c, d)"#,
        r#"CREATE INDEX w_b ON w(b, c DESC)"#,
        r#"CREATE INDEX w_twice ON w(d, d DESC, a)"#,
        r#"WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM c WHERE i < 900) INSERT INTO p SELECT i, CASE i % 5 WHEN 0 THEN 'new' WHEN 1 THEN 'New' WHEN 2 THEN NULL ELSE 'old' END, nullif(i * 7 % 23, 4), i % 11 / 2.0, CASE i % 4 WHEN 0 THEN i % 3 WHEN 1 THEN 't' || (i % 3) WHEN 2 THEN NULL ELSE x'61' END FROM c"#,
        r#"INSERT INTO w SELECT id % 40, 'b' || (id % 27), r, n FROM p WHERE id < 300 GROUP BY id % 40, id % 27"#,
    ];
    let cases = [
        (r#"SELECT count(*) FROM p WHERE st = 'NEW'"#, r#"360"#),
        (
            r#"SELECT count(*) FROM p WHERE st = 'new' AND n < 9"#,
            r#"125"#,
        ),
        (
            r#"SELECT count(*) FROM p WHERE st = 'new' AND n BETWEEN 3 AND 9"#,
            r#"94"#,
        ),
        (
            r#"SELECT count(*) FROM p WHERE st = 'new' AND n > 3 AND n <= 3.5"#,
            r#"0"#,
        ),
        (
            r#"SELECT count(*) FROM p WHERE st = 'new' AND n > 22"#,
            r#"0"#,
        ),
        (r#"SELECT count(*) FROM p WHERE n = 5 AND r > 1"#, r#"30"#),
        (
            r#"SELECT count(*) FROM p WHERE n = 5 AND r >= 1.5 AND r < 4"#,
            r#"19"#,
        ),
        (r#"SELECT count(*) FROM p WHERE n = 5 AND r < NULL"#, r#"0"#),
        (r#"SELECT count(*) FROM p WHERE n < 6"#, r#"195"#),
        (r#"SELECT count(*) FROM p WHERE n >= '6'"#, r#"666"#),
        (r#"SELECT count(*) FROM p WHERE n < 'x'"#, r#"861"#),
        (r#"SELECT count(*) FROM p WHERE 7 >= n AND n > 2"#, r#"157"#),
        (r#"SELECT count(*) FROM p WHERE u = 1"#, r#"75"#),
        (r#"SELECT count(*) FROM p WHERE u > 1"#, r#"525"#),
        (r#"SELECT count(*) FROM p WHERE u < x'61'"#, r#"450"#),
        (
            r#"SELECT count(*) FROM p WHERE u = 't1' AND st = 'new'"#,
            r#"30"#,
        ),
        (
            r#"SELECT count(*) FROM p WHERE u = 't1' AND st = 'new' COLLATE BINARY AND n > 4"#,
            r#"12"#,
        ),
        (r#"SELECT count(*) FROM p WHERE r > 2 AND n > 3"#, r#"387"#),
        (
            r#"SELECT count(*) FROM p WHERE st = 'new' AND n < 9 AND r > 2"#,
            r#"67"#,
        ),
        (
            r#"SELECT count(*) FROM p WHERE st = 'new' AND st = 'old'"#,
            r#"0"#,
        ),
        (r#"SELECT count(*) FROM w WHERE d = 5 AND a = 3"#, r#"0"#),
        (r#"SELECT count(*) FROM w WHERE d = 5 AND d IS 6"#, r#"0"#),
        (r#"SELECT count(*) FROM w WHERE d = 5 AND d > 6"#, r#"0"#),
        (
            r#"SELECT id, n FROM p WHERE st = 'new' AND n < 3 ORDER BY id LIMIT 12"#,
            r#"10,1; 20,2; 46,0; 56,1; 66,2; 115,0; 125,1; 135,2; 161,0; 171,1; 181,2; 230,0"#,
        ),
        (
            r#"SELECT id, n, st FROM p WHERE st = 'new' AND n > 8 ORDER BY n DESC, id LIMIT 6"#,
            r#"36,22,'New'; 105,22,'new'; 151,22,'New'; 220,22,'new'; 266,22,'New'; 335,22,'new'"#,
        ),
        (
            r#"SELECT id, r FROM p WHERE n = 5 AND r < 3 ORDER BY r, id LIMIT 6 OFFSET 3"#,
            r#"188,0.5; 441,0.5; 694,0.5; 211,1.0; 464,1.0; 717,1.0"#,
        ),
        (
            r#"SELECT min(r), max(r), count(r) FROM p WHERE n = 5 AND r > 0.5"#,
            r#"1.0,5.0,33"#,
        ),
        (
            r#"SELECT p.id, q.id FROM p JOIN p q ON q.st = p.st AND q.n > 21 WHERE p.id < 5 ORDER BY 1, 2"#,
            r#"1,36; 1,105; 1,151; 1,220; 1,266; 1,335; 1,381; 1,450; 1,496; 1,565; 1,611; 1,680; 1,726; 1,795; 1,841; 3,13; 3,59; 3,128; 3,174; 3,243; 3,289; 3,358; 3,404; 3,473; 3,519; 3,588; 3,634; 3,703; 3,749; 3,818; 3,864; 4,13; 4,59; 4,128; 4,174; 4,243; 4,289; 4,358; 4,404; 4,473; 4,519; 4,588; 4,634; 4,703; 4,749; 4,818; 4,864"#,
        ),
        (
            r#"SELECT id, (SELECT count(*) FROM p q WHERE q.st = p.st AND q.n < 4) FROM p WHERE id < 8 ORDER BY id"#,
            r#"1,63; 2,0; 3,63; 4,63; 5,63; 6,63; 7,0"#,
        ),
        (
            r#"SELECT a, b, c, typeof(c) FROM w WHERE c = 2 ORDER BY a, b"#,
            r#"1,'b0',2.0,'real'; 2,'b13',2.0,'real'; 4,'b4',2.0,'real'; 5,'b17',2.0,'real'; 6,'b3',2.0,'real'; 8,'b21',2.0,'real'; 9,'b7',2.0,'real'; 10,'b20',2.0,'real'; 12,'b11',2.0,'real'; 13,'b24',2.0,'real'; 15,'b15',2.0,'real'; 16,'b1',2.0,'real'; 17,'b14',2.0,'real'; 19,'b5',2.0,'real'; 20,'b18',2.0,'real'; 23,'b22',2.0,'real'; 24,'b8',2.0,'real'; 26,'b26',2.0,'real'; 27,'b12',2.0,'real'; 28,'b25',2.0,'real'; 30,'b16',2.0,'real'; 31,'b2',2.0,'real'; 34,'b6',2.0,'real'; 35,'b19',2.0,'real'; 37,'b10',2.0,'real'; 38,'b23',2.0,'real'; 39,'b9',2.0,'real'"#,
        ),
        (
            r#"SELECT a, b FROM w WHERE b = 'b3' ORDER BY a"#,
            r#"3,'b3'; 4,'b3'; 5,'b3'; 6,'b3'; 17,'b3'; 18,'b3'; 19,'b3'; 30,'b3'; 31,'b3'; 32,'b3'; 33,'b3'"#,
        ),
        (
            r#"SELECT a, c FROM w WHERE b = 'b3' AND c > 1 ORDER BY a"#,
            r#"3,1.5; 4,3.5; 6,2.0; 18,3.0; 19,5.0; 30,4.0; 32,2.5; 33,4.5"#,
        ),
        (
            r#"SELECT a, d FROM w WHERE b = 'b3' AND c BETWEEN 1 AND 3 ORDER BY a"#,
            r#"3,21; 6,20; 17,8; 18,0; 32,10"#,
        ),
        (r#"SELECT count(*) FROM w WHERE b = 'b3' AND c < 3"#, r#"6"#),
        (
            r#"SELECT count(*), max(d) FROM w WHERE c = 2 AND d > 5"#,
            r#"20,22"#,
        ),
        (
            r#"SELECT count(*) FROM w WHERE a = 3 AND b >= 'b2'"#,
            r#"2"#,
        ),
        (
            r#"UPDATE p SET n = 30, r = r + 1 WHERE st = 'new' AND n > 15"#,
            r#""#,
        ),
        (
            r#"SELECT count(*), sum(r) FROM p WHERE n = 30"#,
            r#"0,NULL"#,
        ),
        (
            r#"UPDATE p SET n = n + 1 WHERE st = 'new' AND n >= 5 AND n < 12"#,
            r#""#,
        ),
        (
            r#"SELECT count(*), sum(n) FROM p WHERE st = 'new' AND n < 13"#,
            r#"187,1152"#,
        ),
        (r#"DELETE FROM p WHERE st = 'old' AND n > 2"#, r#""#),
        (
            r#"SELECT count(*), sum(id) FROM p WHERE st = 'old'"#,
            r#"360,162360"#,
        ),
        (r#"DELETE FROM w WHERE b = 'b3' AND c > 1"#, r#""#),
        (r#"SELECT count(*), sum(a) FROM w"#, r#"299,5650"#),
        (r#"PRAGMA integrity_check"#, r#"'ok'"#),
    ];
    check(&setup, &cases, None);
}

/// `LIKE` and `GLOB` patterns and expressions without columns, which are worked out once per query.
#[test]
fn patterns_and_constant_expressions_match_sqlite() {
    let setup = [
        r#"CREATE TABLE t(id INTEGER PRIMARY KEY, x, y TEXT)"#,
        r#"INSERT INTO t(x, y) VALUES('abc','%'),('ABC','a%'),('a%c','_b_'),('a_c','a\%c'),('',''),(NULL,NULL),(12.5,'1%'),(120,'%2%'),(x'616263','ab'),('Äbc','ä%'),('xabcabcx','%abc%x'),('a[b','a[[]b'),('ab' || char(10) || 'c','a%c'),('aXbXc','a%b%c')"#,
    ];
    let cases = [
        (
            r#"SELECT id FROM t WHERE x LIKE 'abc' ORDER BY id"#,
            r#"1; 2; 9"#,
        ),
        (
            r#"SELECT id FROM t WHERE x LIKE 'a%' ORDER BY id"#,
            r#"1; 2; 3; 4; 9; 12; 13; 14"#,
        ),
        (
            r#"SELECT id FROM t WHERE x LIKE '%c' ORDER BY id"#,
            r#"1; 2; 3; 4; 9; 10; 13; 14"#,
        ),
        (
            r#"SELECT id FROM t WHERE x LIKE '%B%' ORDER BY id"#,
            r#"1; 2; 9; 10; 11; 12; 13; 14"#,
        ),
        (
            r#"SELECT id FROM t WHERE x LIKE '%' ORDER BY id"#,
            r#"1; 2; 3; 4; 5; 7; 8; 9; 10; 11; 12; 13; 14"#,
        ),
        (
            r#"SELECT id FROM t WHERE x NOT LIKE '%b%' ORDER BY id"#,
            r#"3; 4; 5; 7; 8"#,
        ),
        (
            r#"SELECT id FROM t WHERE x LIKE '_b_' ORDER BY id"#,
            r#"1; 2; 9; 10"#,
        ),
        (
            r#"SELECT id FROM t WHERE x LIKE '%_b%c' ORDER BY id"#,
            r#"1; 2; 9; 10; 13; 14"#,
        ),
        (r#"SELECT id FROM t WHERE x LIKE '' ORDER BY id"#, r#"5"#),
        (
            r#"SELECT id FROM t WHERE x LIKE 'a\%c' ESCAPE '\' ORDER BY id"#,
            r#"3"#,
        ),
        (
            r#"SELECT id FROM t WHERE x LIKE '%\_%' ESCAPE '\' ORDER BY id"#,
            r#"4"#,
        ),
        (
            r#"SELECT id FROM t WHERE x LIKE 'ab' ESCAPE 'xy'"#,
            r#"error: ESCAPE expression must be a single character"#,
        ),
        (r#"SELECT id FROM t WHERE x LIKE NULL"#, r#""#),
        (
            r#"SELECT id FROM t WHERE x LIKE '1%' ORDER BY id"#,
            r#"7; 8"#,
        ),
        (
            r#"SELECT id FROM t WHERE x LIKE '%abc%x' ORDER BY id"#,
            r#"11"#,
        ),
        (r#"SELECT id FROM t WHERE x LIKE 'ä%' ORDER BY id"#, r#""#),
        (
            r#"SELECT id FROM t WHERE x LIKE '_bc' ORDER BY id"#,
            r#"1; 2; 9; 10"#,
        ),
        (
            r#"SELECT id FROM t WHERE x GLOB 'a*' ORDER BY id"#,
            r#"1; 3; 4; 9; 12; 13; 14"#,
        ),
        (
            r#"SELECT id FROM t WHERE x GLOB '*[bB]*' ORDER BY id"#,
            r#"1; 2; 9; 10; 11; 12; 13; 14"#,
        ),
        (
            r#"SELECT id FROM t WHERE x GLOB 'a[[]b' ORDER BY id"#,
            r#"12"#,
        ),
        (
            r#"SELECT id FROM t WHERE x GLOB '?b[a-c]' ORDER BY id"#,
            r#"1; 9; 10"#,
        ),
        (
            r#"SELECT id FROM t WHERE x NOT GLOB '*c' ORDER BY id"#,
            r#"2; 5; 7; 8; 11; 12"#,
        ),
        (
            r#"SELECT id FROM t WHERE x GLOB '*a*c*' ORDER BY id"#,
            r#"1; 3; 4; 9; 11; 13; 14"#,
        ),
        (
            r#"SELECT id, x LIKE y, y LIKE x, x GLOB y FROM t ORDER BY id"#,
            r#"1,1,0,0; 2,1,0,0; 3,0,0,0; 4,0,0,0; 5,1,1,1; 6,NULL,NULL,NULL; 7,1,0,0; 8,1,0,0; 9,0,0,0; 10,0,0,0; 11,1,0,0; 12,0,0,1; 13,1,0,0; 14,1,0,0"#,
        ),
        (
            r#"SELECT id, x LIKE 'a' || '%', x LIKE lower('ABC') FROM t ORDER BY id"#,
            r#"1,1,1; 2,1,1; 3,1,0; 4,1,0; 5,0,0; 6,NULL,NULL; 7,0,0; 8,0,0; 9,1,1; 10,0,0; 11,0,0; 12,1,0; 13,1,0; 14,1,0"#,
        ),
        (
            r#"SELECT id FROM t WHERE id > 2 + 3 * 2 - 1 ORDER BY id"#,
            r#"8; 9; 10; 11; 12; 13; 14"#,
        ),
        (
            r#"SELECT id FROM t WHERE id = abs(-4) OR id = length('abc') ORDER BY id"#,
            r#"3; 4"#,
        ),
        (
            r#"SELECT id FROM t WHERE x = lower('A') || upper('bc') || '' ORDER BY id"#,
            r#""#,
        ),
        (
            r#"SELECT id FROM t WHERE x = 'AB' || 'C' ORDER BY id"#,
            r#"2"#,
        ),
        (
            r#"SELECT id, coalesce(NULL, 2) + id, round(2.5) || y FROM t WHERE id < 4 ORDER BY id"#,
            r#"1,3,'3.0%'; 2,4,'3.0a%'; 3,5,'3.0_b_'"#,
        ),
        (
            r#"SELECT id FROM t WHERE id < 3 AND abs(-9223372036854775807 - 1) > 0"#,
            r#"error: integer overflow"#,
        ),
        (
            r#"SELECT count(*) FROM t WHERE id / 0 IS NULL AND 1 / 0 IS NULL"#,
            r#"14"#,
        ),
        (
            r#"SELECT id, CASE WHEN id > 100 THEN abs(-9223372036854775807 - 1) ELSE id END FROM t WHERE id < 3 ORDER BY id"#,
            r#"1,1; 2,2"#,
        ),
        (
            r#"SELECT id FROM t WHERE x COLLATE NOCASE = 'a' || 'BC' ORDER BY id"#,
            r#"1; 2"#,
        ),
    ];
    check(&setup, &cases, None);
}

/// `LIMIT 0` only asks for the columns: names are checked, but nothing is computed.
#[test]
fn limit_zero_runs_nothing() {
    let setup = [
        r#"CREATE TABLE t(a INT, b TEXT)"#,
        r#"INSERT INTO t VALUES(1,'x'),(2,'y')"#,
    ];
    let cases = [
        (r#"SELECT a, b FROM t LIMIT 0"#, r#""#),
        (r#"SELECT json('x') LIMIT 0"#, r#""#),
        (r#"SELECT a FROM t LIMIT 0 OFFSET 'x'"#, r#""#),
        (
            r#"SELECT a FROM t UNION SELECT json(b) FROM t LIMIT 0"#,
            r#""#,
        ),
        (r#"SELECT sum(a) FROM t WHERE json(b) LIMIT 0"#, r#""#),
        (r#"SELECT a FROM t GROUP BY json(b) LIMIT 0"#, r#""#),
        (
            r#"SELECT row_number() OVER () FROM t WHERE json(b) LIMIT 0"#,
            r#""#,
        ),
        (
            r#"SELECT count(*), quote(max(a)) FROM (SELECT a FROM t WHERE json(b) LIMIT 0)"#,
            r#"0,'NULL'"#,
        ),
        (
            r#"SELECT a, (SELECT json(b) LIMIT 0), EXISTS (SELECT json(t.b) LIMIT 0) FROM t ORDER BY a"#,
            r#"1,NULL,0; 2,NULL,0"#,
        ),
        (
            r#"WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM c) SELECT i FROM c LIMIT 0"#,
            r#""#,
        ),
        (
            r#"SELECT nope FROM t LIMIT 0"#,
            r#"error: no such column: nope"#,
        ),
        (
            r#"SELECT a FROM nope LIMIT 0"#,
            r#"error: no such table: nope"#,
        ),
        (
            r#"SELECT a FROM t ORDER BY nope LIMIT 0"#,
            r#"error: no such column: nope"#,
        ),
        (
            r#"SELECT a FROM t LIMIT 0 OFFSET nope"#,
            r#"error: no such column: nope"#,
        ),
        (
            r#"SELECT a FROM t UNION SELECT a, b FROM t LIMIT 0"#,
            r#"error: SELECTs to the left and right of UNION do not have the same number of result columns"#,
        ),
        (
            r#"SELECT sum(a, b) FROM t LIMIT 0"#,
            r#"error: wrong number of arguments to function sum()"#,
        ),
        (
            r#"SELECT a FROM t LIMIT NULL"#,
            r#"error: datatype mismatch"#,
        ),
        (r#"SELECT a FROM t LIMIT -1"#, r#"1; 2"#),
        (
            r#"SELECT json(b) FROM t LIMIT 1"#,
            r#"error: malformed JSON"#,
        ),
        (r#"INSERT INTO t SELECT a, json(b) FROM t LIMIT 0"#, r#""#),
        (r#"SELECT count(*) FROM t"#, r#"2"#),
    ];
    check(&setup, &cases, None);
}

/// `OFFSET` with and without an index that has the order.
#[test]
fn offsets_match_sqlite() {
    let setup = [
        r#"CREATE TABLE p(id INTEGER PRIMARY KEY, st TEXT, at INT, n INT, v AS (n * 2))"#,
        r#"CREATE INDEX p_st_at ON p(st, at)"#,
        r#"CREATE INDEX p_at ON p(at)"#,
        r#"CREATE TABLE w(a INT, b INT, PRIMARY KEY(a, b)) WITHOUT ROWID"#,
        r#"WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM c WHERE i < 500) INSERT INTO p SELECT i, CASE i % 3 WHEN 0 THEN 'live' WHEN 1 THEN 'old' END, nullif(i * 37 % 501, 7), i % 10 FROM c"#,
        r#"INSERT INTO w SELECT n, id FROM p"#,
        r#"DELETE FROM p WHERE id BETWEEN 100 AND 140"#,
    ];
    let cases = [
        (
            r#"SELECT id, n FROM p ORDER BY id LIMIT 4 OFFSET 200"#,
            r#"242,2; 243,3; 244,4; 245,5"#,
        ),
        (
            r#"SELECT id, n FROM p ORDER BY id DESC LIMIT 4 OFFSET 200"#,
            r#"300,0; 299,9; 298,8; 297,7"#,
        ),
        (
            r#"SELECT rowid, * FROM p ORDER BY rowid LIMIT 2 OFFSET 98"#,
            r#"99,99,'live',156,9,18; 141,141,'live',207,1,2"#,
        ),
        (
            r#"SELECT id, v FROM p ORDER BY id LIMIT 3 OFFSET 300"#,
            r#"342,4; 343,6; 344,8"#,
        ),
        (
            r#"SELECT count(*) FROM (SELECT id FROM p LIMIT 30 OFFSET 440)"#,
            r#"19"#,
        ),
        (
            r#"SELECT id FROM p ORDER BY id LIMIT 5 OFFSET 457"#,
            r#"499; 500"#,
        ),
        (r#"SELECT id FROM p ORDER BY id LIMIT 5 OFFSET 459"#, r#""#),
        (
            r#"SELECT id FROM p ORDER BY id LIMIT 5 OFFSET 10000"#,
            r#""#,
        ),
        (
            r#"SELECT id FROM p ORDER BY id LIMIT -1 OFFSET 455"#,
            r#"497; 498; 499; 500"#,
        ),
        (
            r#"SELECT id FROM p ORDER BY id LIMIT 3 OFFSET -5"#,
            r#"1; 2; 3"#,
        ),
        (
            r#"SELECT id, at FROM p ORDER BY at LIMIT 4 OFFSET 100"#,
            r#"179,110; 3,111; 328,112; 152,113"#,
        ),
        (
            r#"SELECT id, at FROM p ORDER BY at DESC LIMIT 4 OFFSET 455"#,
            r#"474,3; 149,2; 325,1; 271,NULL"#,
        ),
        (
            r#"SELECT id, at FROM p ORDER BY at DESC NULLS FIRST LIMIT 4 OFFSET 1"#,
            r#"176,500; 352,499; 27,498; 203,497"#,
        ),
        (
            r#"SELECT id, at FROM p WHERE st = 'live' ORDER BY at DESC LIMIT 4 OFFSET 60"#,
            r#"306,300; 333,297; 360,294; 387,291"#,
        ),
        (
            r#"SELECT id, at FROM p WHERE st = 'live' AND at > 100 ORDER BY at LIMIT 4 OFFSET 60"#,
            r#"360,294; 333,297; 306,300; 279,303"#,
        ),
        (
            r#"SELECT id, at FROM p WHERE st = 'live' AND n > 3 ORDER BY at LIMIT 4 OFFSET 30"#,
            r#"18,165; 465,171; 438,174; 384,180"#,
        ),
        (
            r#"SELECT id FROM p WHERE n = 3 ORDER BY id LIMIT 4 OFFSET 20"#,
            r#"243; 253; 263; 273"#,
        ),
        (
            r#"SELECT id FROM p WHERE id > 50 ORDER BY id DESC LIMIT 4 OFFSET 200"#,
            r#"300; 299; 298; 297"#,
        ),
        (
            r#"SELECT id, n FROM p ORDER BY n, id DESC LIMIT 4 OFFSET 200"#,
            r#"324,4; 314,4; 304,4; 294,4"#,
        ),
        (
            r#"SELECT id, at FROM p ORDER BY at, id LIMIT 4 OFFSET 200"#,
            r#"33,219; 358,220; 182,221; 6,222"#,
        ),
        (
            r#"SELECT id FROM p WHERE st = 'nope' ORDER BY at LIMIT 4 OFFSET 1"#,
            r#""#,
        ),
        (
            r#"SELECT a, b FROM w ORDER BY a, b LIMIT 3 OFFSET 200"#,
            r#"4,4; 4,14; 4,24"#,
        ),
        (
            r#"SELECT b FROM w ORDER BY b LIMIT 3 OFFSET 200"#,
            r#"201; 202; 203"#,
        ),
        (
            r#"SELECT * FROM (SELECT id, at FROM p ORDER BY at LIMIT 10 OFFSET 40) ORDER BY id LIMIT 3 OFFSET 2"#,
            r#"69,48; 96,45; 191,53"#,
        ),
        (
            r#"SELECT id, (SELECT q.id FROM p q WHERE q.id > p.id ORDER BY q.id LIMIT 1 OFFSET 2) FROM p ORDER BY id LIMIT 4 OFFSET 455"#,
            r#"497,500; 498,NULL; 499,NULL; 500,NULL"#,
        ),
        (
            r#"SELECT p.id, w.a FROM p JOIN w ON w.b = p.id ORDER BY p.at DESC, p.id LIMIT 4 OFFSET 50"#,
            r#"337,7; 12,2; 188,8; 364,4"#,
        ),
        (
            r#"SELECT id FROM p ORDER BY id LIMIT 2 OFFSET 'x'"#,
            r#"error: datatype mismatch"#,
        ),
        (
            r#"SELECT id FROM p NOT INDEXED ORDER BY at LIMIT 3 OFFSET 40"#,
            r#"96; 421; 245"#,
        ),
        (
            r#"SELECT id FROM p INDEXED BY p_at ORDER BY at LIMIT 3 OFFSET 40"#,
            r#"96; 421; 245"#,
        ),
    ];
    check(&setup, &cases, None);
}

/// Several terms, with an index that has their order and without.
#[test]
fn orders_by_several_terms_match_sqlite() {
    let setup = [
        r#"CREATE TABLE t(id INTEGER PRIMARY KEY, a, b TEXT COLLATE NOCASE, c INT)"#,
        r#"CREATE INDEX t_a_id ON t(a, id)"#,
        r#"CREATE INDEX t_ba ON t(b, a DESC)"#,
        r#"CREATE INDEX t_c ON t(c)"#,
        r#"CREATE INDEX t_ca ON t(c, a, id DESC)"#,
        r#"WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 600) INSERT INTO t SELECT i, CASE WHEN i % 11 = 0 THEN NULL ELSE i * 31 % 40 END, substr('aAbBcC', 1 + i * 13 % 6, 1) || (i % 4), i * 37 % 7 FROM n"#,
        r#"DELETE FROM t WHERE id BETWEEN 200 AND 260"#,
    ];
    let cases = [
        (
            r#"SELECT id, a FROM t ORDER BY a, id LIMIT 4 OFFSET 200"#,
            r#"172,12; 292,12; 332,12; 372,12"#,
        ),
        (
            r#"SELECT id, a FROM t ORDER BY a DESC, id DESC LIMIT 4 OFFSET 200"#,
            r#"353,23; 313,23; 273,23; 193,23"#,
        ),
        (
            r#"SELECT id, a FROM t ORDER BY a DESC, id LIMIT 4 OFFSET 200"#,
            r#"313,23; 353,23; 393,23; 433,23"#,
        ),
        (
            r#"SELECT id, a FROM t ORDER BY a, rowid, b LIMIT 3 OFFSET 45"#,
            r#"561,NULL; 572,NULL; 583,NULL"#,
        ),
        (
            r#"SELECT id, a FROM t ORDER BY a NULLS LAST, id LIMIT 3 OFFSET 490"#,
            r#"11,NULL; 22,NULL; 33,NULL"#,
        ),
        (
            r#"SELECT id, b, a FROM t ORDER BY b, a DESC, id LIMIT 4 OFFSET 100"#,
            r#"450,'a2',30; 570,'a2',30; 6,'a2',26; 126,'a2',26"#,
        ),
        (
            r#"SELECT id, b, a FROM t ORDER BY b DESC, a, id DESC LIMIT 4 OFFSET 100"#,
            r#"137,'C1',7; 17,'C1',7; 581,'C1',11; 461,'C1',11"#,
        ),
        (
            r#"SELECT id, b, a FROM t ORDER BY b DESC, a, id LIMIT 4 OFFSET 100"#,
            r#"377,'C1',7; 497,'C1',7; 101,'C1',11; 461,'C1',11"#,
        ),
        (
            r#"SELECT id, b, a FROM t ORDER BY b COLLATE BINARY, a DESC, id LIMIT 4 OFFSET 100"#,
            r#"441,'B1',31; 117,'B1',27; 357,'B1',27; 477,'B1',27"#,
        ),
        (
            r#"SELECT id, c, a FROM t ORDER BY c, a, id DESC LIMIT 4 OFFSET 300"#,
            r#"285,3,35; 5,3,35; 516,3,36; 467,3,37"#,
        ),
        (
            r#"SELECT id, c, a FROM t ORDER BY c, a, id LIMIT 4 OFFSET 300"#,
            r#"285,3,35; 565,3,35; 516,3,36; 467,3,37"#,
        ),
        (
            r#"SELECT id AS n, c AS a FROM t ORDER BY a, n LIMIT 4 OFFSET 300"#,
            r#"558,3; 565,3; 572,3; 579,3"#,
        ),
        (
            r#"SELECT id FROM t WHERE c = 3 ORDER BY a, id DESC LIMIT 4 OFFSET 50"#,
            r#"313; 544; 446; 166"#,
        ),
        (
            r#"SELECT id FROM t WHERE c = 3 ORDER BY a DESC, id LIMIT 4 OFFSET 50"#,
            r#"159; 439; 488; 537"#,
        ),
        (
            r#"SELECT id, a FROM t WHERE c > 3 ORDER BY a, id LIMIT 4 OFFSET 100"#,
            r#"185,15; 265,15; 345,15; 465,15"#,
        ),
        (
            r#"SELECT id, a FROM t WHERE b = 'A1' ORDER BY a DESC, id LIMIT 4 OFFSET 20"#,
            r#"553,23; 109,19; 349,19; 469,19"#,
        ),
        (
            r#"SELECT id, a FROM t WHERE a > 30 ORDER BY a, id LIMIT 4 OFFSET 70"#,
            r#"516,36; 556,36; 596,36; 27,37"#,
        ),
        (
            r#"SELECT id, a FROM t WHERE length(b) = 2 AND c < 2 ORDER BY a, id LIMIT 3 OFFSET 140"#,
            r#"476,36; 67,37; 147,37"#,
        ),
        (
            r#"SELECT id, a FROM t NOT INDEXED ORDER BY a, id LIMIT 4 OFFSET 200"#,
            r#"172,12; 292,12; 332,12; 372,12"#,
        ),
        (
            r#"SELECT id, a FROM t INDEXED BY t_c ORDER BY a, id LIMIT 4 OFFSET 200"#,
            r#"172,12; 292,12; 332,12; 372,12"#,
        ),
        (
            r#"SELECT count(*), sum(id) FROM (SELECT id FROM t ORDER BY a, id LIMIT -1 OFFSET 530)"#,
            r#"9,3601"#,
        ),
        (r#"SELECT id FROM t ORDER BY a, id LIMIT 0 OFFSET 5"#, r#""#),
        (
            r#"SELECT id, a FROM t ORDER BY a, id LIMIT 3 OFFSET 0"#,
            r#"11,NULL; 22,NULL; 33,NULL"#,
        ),
        (
            r#"SELECT id, a, sum(id) OVER (ORDER BY id) FROM t ORDER BY a, id LIMIT 2 OFFSET 200"#,
            r#"172,12,14878; 292,12,28748"#,
        ),
    ];
    check(&setup, &cases, None);
}

/// Plans say which index gives the first rows without sorting.
#[test]
fn plans_for_first_rows_match_sqlite() {
    let mut conn = SqliteConnection::open_in_memory(ConnectionOptions::default()).unwrap();
    for sql in [
        "CREATE TABLE t(id INTEGER PRIMARY KEY, a, b TEXT, c)",
        "CREATE INDEX t_a ON t(a)",
        "CREATE INDEX t_bc ON t(b, c DESC)",
    ] {
        conn.execute(sql).unwrap();
    }
    for (sql, expected) in [
        (
            "SELECT * FROM t ORDER BY a LIMIT 5",
            "SCAN t USING INDEX t_a",
        ),
        (
            "SELECT * FROM t ORDER BY a DESC LIMIT 5 OFFSET 2",
            "SCAN t USING INDEX t_a",
        ),
        (
            "SELECT * FROM t ORDER BY a, id LIMIT 5",
            "SCAN t USING INDEX t_a",
        ),
        (
            "SELECT * FROM t ORDER BY a DESC, id DESC LIMIT 5",
            "SCAN t USING INDEX t_a",
        ),
        (
            "SELECT id, a FROM t ORDER BY a, id LIMIT 5",
            "SCAN t USING COVERING INDEX t_a",
        ),
        (
            "SELECT * FROM t ORDER BY b, c DESC LIMIT 5",
            "SCAN t USING INDEX t_bc",
        ),
        (
            "SELECT * FROM t ORDER BY b DESC, c, id DESC LIMIT 5",
            "SCAN t USING INDEX t_bc",
        ),
        (
            "SELECT * FROM t WHERE a = 1 ORDER BY id LIMIT 5",
            "SEARCH t USING INDEX t_a (a=?)",
        ),
        (
            "SELECT * FROM t NOT INDEXED ORDER BY a, id LIMIT 5",
            "SCAN t; USE TEMP B-TREE FOR ORDER BY",
        ),
        (
            "SELECT * FROM t ORDER BY c LIMIT 5",
            "SCAN t; USE TEMP B-TREE FOR ORDER BY",
        ),
        ("SELECT * FROM t ORDER BY id DESC LIMIT 5", "SCAN t"),
    ] {
        let plan = conn.query(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
        let steps: Vec<&str> = plan.rows.iter().map(|r| r[3].as_str().unwrap()).collect();
        assert_eq!(steps.join("; "), expected, "{sql}");
    }
}

/// The SQL text that is stored after `ALTER TABLE` and for `CREATE TABLE … AS`.
#[test]
fn altered_schemas_match_sqlite() {
    let setup = [
        r#"CREATE TABLE a(id INTEGER PRIMARY KEY, x INT CHECK(x > 0 AND a.x < 100), "y" TEXT)"#,
        r#"CREATE TABLE b(id INTEGER PRIMARY KEY, a_id REFERENCES a(id), z, FOREIGN KEY(z) REFERENCES "a"("x"))"#,
        r#"CREATE INDEX a_x ON a(x, "y" DESC) WHERE a.x > 5"#,
        r#"CREATE VIEW v AS SELECT a.x, "a"."y", b.z FROM a JOIN b ON b.a_id = a.id"#,
        r#"CREATE VIEW w AS SELECT "x"FROM"a""#,
        r#"CREATE TRIGGER g AFTER INSERT ON a BEGIN UPDATE a SET x = new.x + 1 WHERE id = new.id; INSERT INTO b(a_id) SELECT id FROM a WHERE a.x = 3; END"#,
        r#"CREATE TABLE gen(p, q AS (p + 1))"#,
        r#"CREATE TABLE full(p, q AS (p + 1))"#,
        r#"INSERT INTO full VALUES (1)"#,
        r#"ALTER TABLE a RENAME TO c"#,
        r#"ALTER TABLE c RENAME COLUMN x TO x2"#,
        r#"ALTER TABLE c RENAME y TO "y 2""#,
        r#"ALTER TABLE c RENAME COLUMN id TO "key""#,
        r#"ALTER TABLE b RENAME TO "b b""#,
        r#"ALTER TABLE c ADD COLUMN n1 NOT NULL"#,
        r#"ALTER TABLE c ADD COLUMN n2 INT NOT NULL DEFAULT NULL"#,
        r#"ALTER TABLE c ADD COLUMN n3 AS (x2 + 1) STORED"#,
        r#"ALTER TABLE c ADD COLUMN n4 DEFAULT CURRENT_TIMESTAMP"#,
        r#"ALTER TABLE gen ADD COLUMN r NOT NULL"#,
        r#"ALTER TABLE gen ADD COLUMN s DEFAULT (random() * 0 + 5)"#,
        r#"ALTER TABLE full ADD COLUMN r NOT NULL DEFAULT 7"#,
        r#"INSERT INTO c("key", x2, n1, n2) VALUES (1, 9, 'n', 2)"#,
        r#"INSERT INTO gen(p, r) VALUES (1, 2)"#,
        r#"CREATE TABLE s1 AS SELECT p, r AS "my col", q AS "select" FROM full"#,
        r#"CREATE TABLE "s 2" AS SELECT CAST(p AS TEXT) AS t, CAST(p AS REAL) AS r, CAST(p AS INT) AS i, CAST(p AS NUMERIC) AS n, p AS a_longer_name, p AS p, p AS P, p AS "q""q" FROM full"#,
        r#"CREATE TABLE s3 AS SELECT 1 AS a23456789012345678901234567890123"#,
    ];
    let cases = [
        (
            r#"SELECT type, name, tbl_name, sql FROM sqlite_schema WHERE type <> 'view' ORDER BY type, name"#,
            r#"'index','a_x','c','CREATE INDEX a_x ON "c"(x2, "y 2" DESC) WHERE "c".x2 > 5'; 'table','b b','b b','CREATE TABLE "b b"(id INTEGER PRIMARY KEY, a_id REFERENCES "c"("key"), z, FOREIGN KEY(z) REFERENCES "c"("x2"))'; 'table','c','c','CREATE TABLE "c"("key" INTEGER PRIMARY KEY, x2 INT CHECK(x2 > 0 AND "c".x2 < 100), "y 2" TEXT, n1 NOT NULL, n2 INT NOT NULL DEFAULT NULL, n3 AS (x2 + 1) STORED, n4 DEFAULT CURRENT_TIMESTAMP)'; 'table','full','full','CREATE TABLE full(p, q AS (p + 1), r NOT NULL DEFAULT 7)'; 'table','gen','gen','CREATE TABLE gen(p, q AS (p + 1), r NOT NULL, s DEFAULT (random() * 0 + 5))'; 'table','s 2','s 2','CREATE TABLE "s 2"(
  t TEXT,
  r REAL,
  i INT,
  n NUM,
  a_longer_name,
  p,
  "P:1",
  "q""q"
)'; 'table','s1','s1','CREATE TABLE s1(p,"my col","select")'; 'table','s3','s3','CREATE TABLE s3(a23456789012345678901234567890123)'; 'trigger','g','c','CREATE TRIGGER g AFTER INSERT ON "c" BEGIN UPDATE "c" SET x2 = new.x2 + 1 WHERE "key" = new."key"; INSERT INTO "b b"(a_id) SELECT "key" FROM "c" WHERE "c".x2 = 3; END'"#,
        ),
        (
            r#"SELECT name, sql FROM sqlite_schema WHERE type = 'view' ORDER BY name"#,
            r#"'v','CREATE VIEW v AS SELECT "c".x2, "c"."y 2", "b b".z FROM "c" JOIN "b b" ON "b b".a_id = "c"."key"'; 'w','CREATE VIEW w AS SELECT "x2"FROM"c"'"#,
        ),
        (
            r#"SELECT "key", x2, n1, n2, n3, n4 IS NOT NULL FROM c"#,
            r#"1,10,'n',2,11,1"#,
        ),
        (r#"SELECT * FROM gen"#, r#"1,2,2,5"#),
        (r#"SELECT * FROM full"#, r#"1,2,7"#),
        (r#"SELECT * FROM s1"#, r#"1,7,2"#),
        (r#"SELECT * FROM "s 2""#, r#"'1',1.0,1,1,1,1,1,1"#),
        (r#"SELECT * FROM v"#, r#""#),
        (r#"SELECT a_id FROM "b b""#, r#""#),
    ];
    check(&setup, &cases, None);
}

/// Groups and aggregates over rows that are not collected first.
#[test]
fn groups_and_aggregates_match_sqlite() {
    let setup = [
        r#"CREATE TABLE t(id INTEGER PRIMARY KEY, a INT, b TEXT, c, k TEXT COLLATE NOCASE, e TEXT COLLATE RTRIM, f REAL, g INT)"#,
        r#"CREATE TABLE u(id INTEGER PRIMARY KEY, a INT)"#,
        r#"CREATE TABLE none(id INTEGER PRIMARY KEY, a INT, b TEXT, g INT)"#,
        r#"INSERT INTO t VALUES (1, 3, 'ab', 1, 'x', 'p', 0.5, 1), (2, NULL, 'AB', 1.0, 'X', 'p  ', 7.25, 1), (3, 5, 'cd', '1', 'y', 'q', NULL, 2), (4, 3, NULL, x'31', NULL, NULL, -2, 2), (5, 3, 'ab', NULL, 'Y', ' p', 9, 3), (6, 8, 'a', 'Ab', 'x', 'q ', 9, 3), (7, 1, 'Cd', 'aB', 'z', '', 0, 3), (8, 5, 'cd', 1, 'Z', 'p', 0.5, 2)"#,
        r#"INSERT INTO u VALUES (1, 10), (2, NULL), (3, 5), (4, 2)"#,
    ];
    let cases = [
        (
            r#"SELECT count(*), count(b), count(DISTINCT b), count(DISTINCT k), count(DISTINCT c) FROM t"#,
            r#"8,7,5,3,5"#,
        ),
        (
            r#"SELECT sum(a), total(a), avg(a), sum(DISTINCT a), sum(a) FILTER (WHERE g > 1), avg(a) FILTER (WHERE g > 1) FROM t"#,
            r#"28,28.0,4.0,17,25,4.166666666666667"#,
        ),
        (
            r#"SELECT min(k), max(k), min(e), hex(max(DISTINCT c)), min(a) FILTER (WHERE 0) FROM t"#,
            r#"'x','z','','31',NULL"#,
        ),
        (r#"SELECT sum(a), sum(b) FROM none"#, r#"NULL,NULL"#),
        (r#"SELECT count(*), max(a), id FROM none"#, r#"0,NULL,NULL"#),
        (r#"SELECT g, count(*) FROM none GROUP BY g"#, r#""#),
        (r#"SELECT max(f), id, b FROM t"#, r#"9.0,5,'ab'"#),
        (r#"SELECT min(f), id, b FROM t"#, r#"-2.0,4,NULL"#),
        (
            r#"SELECT g, max(f), id FROM t GROUP BY g ORDER BY g"#,
            r#"1,7.25,2; 2,0.5,8; 3,9.0,5"#,
        ),
        (
            r#"SELECT g, min(f), id, count(*) FROM t WHERE id > 4 GROUP BY g ORDER BY g"#,
            r#"2,0.5,8,1; 3,0.0,7,3"#,
        ),
        (
            r#"SELECT k, count(*) FROM t GROUP BY k ORDER BY min(id)"#,
            r#"'x',3; 'y',2; NULL,1; 'z',2"#,
        ),
        (
            r#"SELECT e, count(*) FROM t GROUP BY e ORDER BY min(id)"#,
            r#"'p',3; 'q',2; NULL,1; ' p',1; '',1"#,
        ),
        (
            r#"SELECT b, count(*) FROM t GROUP BY b COLLATE NOCASE ORDER BY min(id)"#,
            r#"'ab',3; 'cd',3; NULL,1; 'a',1"#,
        ),
        (
            r#"SELECT hex(c), typeof(c), count(*) FROM t GROUP BY c ORDER BY min(id)"#,
            r#"'31','integer',3; '31','text',1; '31','blob',1; '','null',1; '4162','text',1; '6142','text',1"#,
        ),
        (
            r#"SELECT substr(b, 1, 1) AS s, g % 2, count(*), sum(a) FROM t GROUP BY s, 2 ORDER BY min(id)"#,
            r#"'a',1,3,14; 'A',1,1,NULL; 'c',0,2,10; NULL,0,1,3; 'C',1,1,1"#,
        ),
        (
            r#"SELECT upper(b) AS s, count(*) FROM t GROUP BY 1 COLLATE BINARY HAVING count(*) > 1 ORDER BY s"#,
            r#"'AB',3; 'CD',3"#,
        ),
        (
            r#"SELECT coalesce(a, f) AS v, max(id), g FROM t GROUP BY v, g HAVING max(id) > 3 ORDER BY max(id)"#,
            r#"3,4,2; 3,5,3; 8,6,3; 1,7,3; 5,8,2"#,
        ),
        (
            r#"SELECT g, group_concat(DISTINCT k), group_concat(b, g), json_group_array(DISTINCT a) FROM t GROUP BY g ORDER BY g"#,
            r#"1,'x','ab1AB','[3,null]'; 2,'y,Z','cd2cd','[5,3]'; 3,'Y,x,z','ab3a3Cd','[3,8,1]'"#,
        ),
        (
            r#"SELECT g + 1, sum(a) + sum(f), sum(a) * 2, sum(a) FROM t GROUP BY g + 1 ORDER BY 1"#,
            r#"2,10.75,6,3; 3,11.5,26,13; 4,30.0,24,12"#,
        ),
        (
            r#"SELECT rowid % 2, count(*), max(rowid) FROM t GROUP BY 1 ORDER BY 1"#,
            r#"0,4,8; 1,4,7"#,
        ),
        (
            r#"SELECT u.id, (SELECT count(*) FROM t WHERE t.g = u.id), (SELECT sum(t.a + u.id) FROM t WHERE t.g < u.id), (SELECT max(b) FROM t WHERE t.g = u.id GROUP BY k ORDER BY 1 LIMIT 1) FROM u ORDER BY u.id"#,
            r#"1,2,NULL,'ab'; 2,3,5,NULL; 3,3,28,'Cd'; 4,0,56,NULL"#,
        ),
        (
            r#"SELECT u.id, sum(t.a), sum(u.a), count(DISTINCT t.k) FROM u LEFT JOIN t ON t.g = u.id GROUP BY u.id ORDER BY u.id"#,
            r#"1,3,20,1; 2,13,NULL,2; 3,12,15,3; 4,NULL,2,0"#,
        ),
        (
            r#"SELECT g, n FROM (SELECT g, count(*) AS n FROM t GROUP BY g) WHERE n > 2 ORDER BY g"#,
            r#"2,3; 3,3"#,
        ),
        (
            r#"SELECT count(*) = count(DISTINCT r) FROM (SELECT random() AS r, count(*) FROM t GROUP BY r)"#,
            r#"1"#,
        ),
        (
            r#"SELECT sum(9223372036854775807) FROM t"#,
            r#"error: integer overflow"#,
        ),
        (
            r#"SELECT sum(DISTINCT a, b) FROM t"#,
            r#"error: wrong number of arguments to function sum()"#,
        ),
        (
            r#"SELECT count(DISTINCT *) FROM t"#,
            r#"error: near "*": syntax error"#,
        ),
        (
            r#"SELECT sum(nope) FROM none"#,
            r#"error: no such column: nope"#,
        ),
        (
            r#"SELECT count(*) FROM none GROUP BY nope"#,
            r#"error: no such column: nope"#,
        ),
        (
            r#"SELECT count(*) FROM t GROUP BY 3"#,
            r#"error: 1st GROUP BY term out of range - should be between 1 and 1"#,
        ),
        (
            r#"SELECT count(*) AS n FROM t GROUP BY n"#,
            r#"error: aggregate functions are not allowed in the GROUP BY clause"#,
        ),
        (
            r#"SELECT DISTINCT count(*) FROM t GROUP BY g ORDER BY 1"#,
            r#"2; 3"#,
        ),
    ];
    check(&setup, &cases, None);
}

/// Result names in the aggregates and windows of `HAVING` and `ORDER BY`, and which functions are refused where.
#[test]
fn aliases_in_aggregates_match_sqlite() {
    let setup = [
        r#"CREATE TABLE t(x INT,b TEXT,g INT)"#,
        r#"INSERT INTO t VALUES(1,'a',1),(2,'A',1),(2,'b',2),(5,NULL,2)"#,
    ];
    let cases = [
        (
            r#"SELECT g, x * 2 AS y FROM t GROUP BY g HAVING sum(y) > 6"#,
            r#"2,4"#,
        ),
        (
            r#"SELECT g, x * 2 AS y FROM t GROUP BY g HAVING count(*) FILTER (WHERE y > 3) > 1"#,
            r#"2,4"#,
        ),
        (
            r#"SELECT g, x * 2 AS y FROM t GROUP BY g ORDER BY max(y) DESC"#,
            r#"2,10; 1,4"#,
        ),
        (
            r#"SELECT g, x * 2 AS y, sum(x * 2) FROM t GROUP BY g ORDER BY sum(y) DESC, g"#,
            r#"2,4,14; 1,2,6"#,
        ),
        (
            r#"SELECT g AS x, sum(x) FROM t GROUP BY g HAVING sum(x) > 3 ORDER BY sum(x)"#,
            r#"2,7"#,
        ),
        (
            r#"SELECT g, x AS y FROM t GROUP BY g HAVING group_concat(y ORDER BY y DESC) <> '' ORDER BY g"#,
            r#"1,1; 2,2"#,
        ),
        (
            r#"SELECT count(*), x + 0 AS y FROM t WHERE x = 1 HAVING sum(y) > 0"#,
            r#"1,1"#,
        ),
        (
            r#"SELECT g, sum(x) AS y FROM t GROUP BY g HAVING sum(y) > 1"#,
            r#"error: misuse of aliased aggregate y"#,
        ),
        (
            r#"SELECT g, rank() OVER () AS y FROM t GROUP BY g ORDER BY sum(y)"#,
            r#"error: misuse of aliased window function y"#,
        ),
        (
            r#"SELECT g, x * 2 AS y FROM t GROUP BY g HAVING sum(t.y) > 6"#,
            r#"error: no such column: t.y"#,
        ),
        (
            r#"SELECT g, b || '!' AS y FROM t WHERE y <> 'a!' GROUP BY g HAVING count(DISTINCT y) > 0 ORDER BY min(y)"#,
            r#"1,'A!'; 2,'b!'"#,
        ),
        (
            r#"SELECT 1 FROM t GROUP BY count(*)"#,
            r#"error: aggregate functions are not allowed in the GROUP BY clause"#,
        ),
        (
            r#"SELECT 1 FROM t GROUP BY 1+max(x)"#,
            r#"error: aggregate functions are not allowed in the GROUP BY clause"#,
        ),
        (
            r#"SELECT 1 FROM t GROUP BY row_number() OVER ()"#,
            r#"error: misuse of window function row_number()"#,
        ),
        (
            r#"SELECT row_number() OVER () FROM t GROUP BY 1"#,
            r#"error: misuse of window function row_number()"#,
        ),
        (
            r#"SELECT x FROM t WHERE sum(x)>1"#,
            r#"error: misuse of aggregate function sum()"#,
        ),
        (
            r#"SELECT x FROM t WHERE row_number() OVER ()>1"#,
            r#"error: misuse of window function row_number()"#,
        ),
        (
            r#"SELECT x FROM t WHERE sum(x) OVER ()>1"#,
            r#"error: misuse of window function sum()"#,
        ),
        (
            r#"SELECT sum(row_number() OVER ()) FROM t"#,
            r#"error: misuse of window function row_number()"#,
        ),
        (
            r#"SELECT sum(sum(x)) FROM t"#,
            r#"error: misuse of aggregate function sum()"#,
        ),
        (
            r#"SELECT sum(x) FILTER (WHERE max(x)>1) FROM t"#,
            r#"error: misuse of aggregate function max()"#,
        ),
        (
            r#"SELECT sum(x) FILTER (WHERE rank() OVER ()>1) FROM t"#,
            r#"error: misuse of window function rank()"#,
        ),
        (
            r#"SELECT group_concat(x ORDER BY sum(x)) FROM t"#,
            r#"error: misuse of aggregate function sum()"#,
        ),
        (
            r#"SELECT g,sum(x) FROM t GROUP BY g HAVING row_number() OVER ()>1"#,
            r#"error: misuse of window function row_number()"#,
        ),
        (
            r#"SELECT x FROM t LIMIT sum(1)"#,
            r#"error: misuse of aggregate function sum()"#,
        ),
        (
            r#"SELECT * FROM t a JOIN t b ON sum(a.x)=1"#,
            r#"error: misuse of aggregate function sum()"#,
        ),
        (
            r#"SELECT * FROM t a JOIN t b ON rank() OVER ()=1"#,
            r#"error: misuse of window function rank()"#,
        ),
        (
            r#"SELECT x FROM t ORDER BY count(*)"#,
            r#"error: misuse of aggregate: count()"#,
        ),
        (
            r#"SELECT x FROM t ORDER BY 1+sum(x)"#,
            r#"error: misuse of aggregate: sum()"#,
        ),
        (
            r#"SELECT rank() OVER () AS c FROM t GROUP BY c"#,
            r#"error: misuse of aliased window function c"#,
        ),
        (
            r#"SELECT rank() OVER () AS c FROM t WHERE c>1"#,
            r#"error: misuse of aliased window function c"#,
        ),
        (
            r#"UPDATE t SET x=sum(x)"#,
            r#"error: misuse of aggregate function sum()"#,
        ),
        (
            r#"UPDATE t SET x=1 WHERE sum(x)>1"#,
            r#"error: misuse of aggregate function sum()"#,
        ),
        (
            r#"UPDATE t SET x=rank() OVER ()"#,
            r#"error: misuse of window function rank()"#,
        ),
        (
            r#"DELETE FROM t WHERE count(*)>1"#,
            r#"error: misuse of aggregate function count()"#,
        ),
        (
            r#"INSERT INTO t(x) VALUES(rank() OVER ())"#,
            r#"error: misuse of window function rank()"#,
        ),
        (r#"SELECT sum(x) OVER (ORDER BY sum(x)) FROM t"#, r#"1"#),
        (
            r#"SELECT sum(x) OVER (ORDER BY rank() OVER ()) FROM t"#,
            r#"error: misuse of window function rank()"#,
        ),
        (
            r#"SELECT sum(rank() OVER ()) OVER () FROM t"#,
            r#"error: misuse of window function rank()"#,
        ),
        (
            r#"SELECT x+1 AS y,sum(g) OVER (ORDER BY y) FROM t"#,
            r#"error: no such column: y"#,
        ),
        (
            r#"SELECT x+1 AS y FROM t ORDER BY sum(y) OVER (ORDER BY y DESC)"#,
            r#"6; 3; 3; 2"#,
        ),
        (
            r#"SELECT x+1 AS y FROM t ORDER BY row_number() OVER (ORDER BY y DESC)"#,
            r#"6; 3; 3; 2"#,
        ),
        (
            r#"SELECT g,x+1 AS y FROM t GROUP BY g HAVING EXISTS(SELECT 1 FROM t s WHERE s.x=y)"#,
            r#"1,2"#,
        ),
        (
            r#"SELECT x+1 AS y,g FROM t ORDER BY rank() OVER (PARTITION BY g ORDER BY y),y"#,
            r#"2,1; 3,2; 3,1; 6,2"#,
        ),
        (
            r#"SELECT x+1 AS y,g FROM t ORDER BY sum(g) FILTER (WHERE y>2) OVER (ORDER BY g),y"#,
            r#"2,1; 3,1; 3,2; 6,2"#,
        ),
        (r#"SELECT sum(1)"#, r#"1"#),
        (
            r#"SELECT (SELECT 1 WHERE sum(1)>0)"#,
            r#"error: misuse of aggregate function sum()"#,
        ),
    ];
    check(&setup, &cases, None);
}

/// Functions in `CHECK` constraints, generated columns and indexes are checked when they are defined.
#[test]
fn functions_in_schemas_match_sqlite() {
    let setup = [
        r#"CREATE TABLE t(x INT, b TEXT, g INT)"#,
        r#"CREATE TABLE d6(a, b AS (strftime('%Y', a)))"#,
    ];
    let cases = [
        (
            r#"CREATE TABLE a1(a CHECK(sum(a)>1))"#,
            r#"error: misuse of aggregate function sum() -> 2"#,
        ),
        (
            r#"CREATE TABLE a2(a CHECK(rank() OVER ()>1))"#,
            r#"error: misuse of window function rank() -> 2"#,
        ),
        (
            r#"CREATE TABLE a3(a CHECK(max(a)>1))"#,
            r#"error: misuse of aggregate function max() -> 2"#,
        ),
        (r#"CREATE TABLE a4(a CHECK(max(a,1)>1))"#, r#"-> 3"#),
        (
            r#"CREATE TABLE a5(a, b AS (sum(a)))"#,
            r#"error: misuse of aggregate function sum() -> 2"#,
        ),
        (
            r#"CREATE TABLE a6(a, b AS (rank() OVER ()))"#,
            r#"error: misuse of window function rank() -> 2"#,
        ),
        (
            r#"CREATE TABLE a7(a CHECK(nope(a)))"#,
            r#"error: no such function: nope -> 2"#,
        ),
        (
            r#"CREATE TABLE a8(a CHECK(lower(a,1)))"#,
            r#"error: wrong number of arguments to function lower() -> 2"#,
        ),
        (
            r#"CREATE TABLE a9(a, b AS (nope(a)))"#,
            r#"error: no such function: nope -> 2"#,
        ),
        (
            r#"CREATE TABLE b1(a CHECK((SELECT 1)))"#,
            r#"error: subqueries prohibited in CHECK constraints -> 2"#,
        ),
        (
            r#"CREATE TABLE b2(a CHECK(zz>1))"#,
            r#"error: no such column: zz -> 2"#,
        ),
        (r#"CREATE TABLE b3(a CHECK(random()>1))"#, r#"-> 3"#),
        (
            r#"CREATE TABLE b4(a, b AS (random()))"#,
            r#"error: non-deterministic functions prohibited in generated columns -> 2"#,
        ),
        (
            r#"CREATE TABLE b5(a CHECK(?1>1))"#,
            r#"error: parameters prohibited in CHECK constraints -> 2"#,
        ),
        (
            r#"CREATE INDEX i1 ON t(nope(x))"#,
            r#"error: no such function: nope -> 2"#,
        ),
        (
            r#"CREATE INDEX i2 ON t(x) WHERE sum(x)>1"#,
            r#"error: misuse of aggregate function sum() -> 2"#,
        ),
        (
            r#"CREATE INDEX i3 ON t(x) WHERE nope(x)"#,
            r#"error: no such function: nope -> 2"#,
        ),
        (
            r#"CREATE INDEX i4 ON t(rank() OVER ())"#,
            r#"error: misuse of window function rank() -> 2"#,
        ),
        (
            r#"ALTER TABLE t ADD COLUMN c CHECK(sum(c)>1)"#,
            r#"error: error in table t after add column: misuse of aggregate function sum() -> 2"#,
        ),
        (
            r#"ALTER TABLE t ADD COLUMN c2 CHECK(zz>1)"#,
            r#"error: error in table t after add column: no such column: zz -> 2"#,
        ),
        (r#"ALTER TABLE t ADD COLUMN c4 AS (nope(x))"#, r#"-> 2"#),
        (
            r#"ALTER TABLE t ADD COLUMN c5 AS (random())"#,
            r#"error: error in table t after add column: non-deterministic functions prohibited in generated columns -> 2"#,
        ),
        (
            r#"ALTER TABLE t ADD COLUMN c7 AS (max(x))"#,
            r#"error: error in table t after add column: misuse of aggregate function max() -> 2"#,
        ),
        (
            r#"CREATE TABLE d1(a CHECK(count(*)>1))"#,
            r#"error: misuse of aggregate function count() -> 2"#,
        ),
        (r#"CREATE TABLE d3(a, b AS (date('now')))"#, r#"-> 3"#),
        (
            r#"CREATE TABLE d4(a, b AS (current_date))"#,
            r#"error: non-deterministic functions prohibited in generated columns -> 2"#,
        ),
        (
            r#"CREATE TABLE d5(a, b DEFAULT current_date, c CHECK(date('now')>c))"#,
            r#"-> 3"#,
        ),
        (
            r#"CREATE TABLE d7(a, b AS (sqlite_version()))"#,
            r#"error: non-deterministic functions prohibited in generated columns -> 2"#,
        ),
        (r#"CREATE TABLE d8(a, b DEFAULT (nope(1)))"#, r#"-> 3"#),
        (r#"CREATE TABLE d9(a, b DEFAULT (random()))"#, r#"-> 3"#),
        (
            r#"CREATE INDEX j1 ON d6(random())"#,
            r#"error: non-deterministic functions prohibited in index expressions -> 2"#,
        ),
        (r#"CREATE INDEX j2 ON d6(date(a))"#, r#"-> 3"#),
        (
            r#"CREATE INDEX j3 ON d6(sum(a))"#,
            r#"error: misuse of aggregate function sum() -> 2"#,
        ),
        (
            r#"CREATE INDEX j4 ON d6(a) WHERE random()>1"#,
            r#"error: non-deterministic functions prohibited in partial index WHERE clauses -> 2"#,
        ),
        (
            r#"CREATE INDEX j5 ON d6(lower(a,1))"#,
            r#"error: wrong number of arguments to function lower() -> 2"#,
        ),
        (
            r#"CREATE INDEX j6 ON d6(current_time)"#,
            r#"error: non-deterministic functions prohibited in index expressions -> 2"#,
        ),
        (
            r#"CREATE TABLE e1(a CHECK(rank()))"#,
            r#"error: misuse of window function rank() -> 2"#,
        ),
        (r#"CREATE TABLE e2(a CHECK(json_valid(a)))"#, r#"-> 3"#),
        (
            r#"CREATE TABLE e3(a CHECK(iif(a,1,2)), b CHECK(likely(b)), c AS (coalesce(a,b)), d AS (printf('%d',a)), e AS (a->>'$.x'), f AS (a LIKE 'x%'), g AS (a GLOB 'x*'))"#,
            r#"-> 3"#,
        ),
        (r#"CREATE TABLE e5(a CHECK(a MATCH 'x'))"#, r#"-> 3"#),
    ];
    check(
        &setup,
        &cases,
        Some(r#"SELECT count(*) FROM sqlite_schema"#),
    );
}

/// `DISTINCT` and set operations over rows that are not collected first.
#[test]
fn distinct_rows_match_sqlite() {
    let setup = [
        r#"CREATE TABLE t(id INTEGER PRIMARY KEY, a INT, b TEXT COLLATE NOCASE, c REAL, d)"#,
        r#"INSERT INTO t VALUES (1,1,'x',1.5,1),(2,1,'X',1.5,1.0),(3,NULL,'y',2,'1'),(4,NULL,NULL,2,x'31'),(5,2,'Y',NULL,NULL),(6,2,'z',0.0,-0.0)"#,
    ];
    let cases = [
        (r#"SELECT DISTINCT a FROM t"#, r#"1; 2; NULL"#),
        (r#"SELECT DISTINCT b FROM t"#, r#"'x'; 'y'; 'z'; NULL"#),
        (
            r#"SELECT DISTINCT b COLLATE BINARY FROM t"#,
            r#"'X'; 'Y'; 'x'; 'y'; 'z'; NULL"#,
        ),
        (
            r#"SELECT DISTINCT b||'' FROM t"#,
            r#"'X'; 'Y'; 'x'; 'y'; 'z'; NULL"#,
        ),
        (
            r#"SELECT DISTINCT quote(d) FROM t"#,
            r#"''1''; '0.0'; '1'; '1.0'; 'NULL'; 'X'31''"#,
        ),
        (
            r#"SELECT DISTINCT typeof(d), a FROM t"#,
            r#"'blob',NULL; 'integer',1; 'null',2; 'real',1; 'real',2; 'text',NULL"#,
        ),
        (
            r#"SELECT DISTINCT a, b FROM t ORDER BY b DESC, a"#,
            r#"2,'z'; NULL,'y'; 2,'Y'; 1,'x'; NULL,NULL"#,
        ),
        (
            r#"SELECT DISTINCT a FROM t ORDER BY id DESC"#,
            r#"2; NULL; 1"#,
        ),
        (
            r#"SELECT DISTINCT a FROM t ORDER BY c DESC, a"#,
            r#"NULL; 1; 2"#,
        ),
        (
            r#"SELECT DISTINCT a+1 AS k FROM t ORDER BY k"#,
            r#"NULL; 2; 3"#,
        ),
        (
            r#"SELECT DISTINCT a+1 AS k, b FROM t ORDER BY k+1, lower(b), id"#,
            r#"NULL,NULL; NULL,'y'; 2,'x'; 3,'Y'; 3,'z'"#,
        ),
        (r#"SELECT DISTINCT a FROM t LIMIT 2"#, r#"1; NULL"#),
        (r#"SELECT DISTINCT a FROM t LIMIT 1 OFFSET 1"#, r#"NULL"#),
        (r#"SELECT DISTINCT a FROM t LIMIT 0"#, r#""#),
        (r#"SELECT DISTINCT a FROM t LIMIT -1 OFFSET 2"#, r#"2"#),
        (
            r#"SELECT DISTINCT a FROM t LIMIT 'x'"#,
            r#"error: datatype mismatch"#,
        ),
        (
            r#"SELECT DISTINCT rowid/3, a FROM t WHERE id>1"#,
            r#"0,1; 1,2; 1,NULL; 2,2"#,
        ),
        (r#"SELECT DISTINCT 1 FROM t"#, r#"1"#),
        (r#"SELECT DISTINCT 1, NULL FROM t WHERE 0"#, r#""#),
        (
            r#"SELECT DISTINCT nope FROM t"#,
            r#"error: no such column: nope"#,
        ),
        (
            r#"SELECT DISTINCT a, nope+1 FROM t WHERE 0"#,
            r#"error: no such column: nope"#,
        ),
        (
            r#"SELECT DISTINCT t.id, t.a, t.b, t.c FROM t ORDER BY c, id"#,
            r#"5,2,'Y',NULL; 6,2,'z',0.0; 1,1,'x',1.5; 2,1,'X',1.5; 3,NULL,'y',2.0; 4,NULL,NULL,2.0"#,
        ),
        (r#"SELECT count(*) FROM (SELECT DISTINCT a FROM t)"#, r#"3"#),
        (
            r#"SELECT x.id, (SELECT group_concat(k) FROM (SELECT DISTINCT y.a+x.id AS k FROM t y)) FROM t x"#,
            r#"1,'2,3'; 2,'3,4'; 3,'4,5'; 4,'5,6'; 5,'6,7'; 6,'7,8'"#,
        ),
        (
            r#"SELECT id FROM t WHERE a IN (SELECT DISTINCT a FROM t WHERE c>1)"#,
            r#"1; 2"#,
        ),
        (
            r#"SELECT id, EXISTS(SELECT DISTINCT a FROM t y WHERE y.a=x.a AND y.id<>x.id) FROM t x"#,
            r#"1,1; 2,1; 3,0; 4,0; 5,1; 6,1"#,
        ),
        (r#"SELECT DISTINCT count(*) FROM t GROUP BY a"#, r#"2"#),
        (r#"SELECT DISTINCT sum(a) FROM t"#, r#"6"#),
        (
            r#"SELECT DISTINCT row_number() OVER () FROM t"#,
            r#"1; 2; 3; 4; 5; 6"#,
        ),
        (
            r#"SELECT DISTINCT (SELECT max(id) FROM t y WHERE y.a IS x.a) FROM t x"#,
            r#"2; 4; 6"#,
        ),
        (
            r#"SELECT DISTINCT json_array(a) FROM t"#,
            r#"'[1]'; '[2]'; '[null]'"#,
        ),
        (
            r#"SELECT json_group_array(j) FROM (SELECT DISTINCT json_array(a) AS j FROM t)"#,
            r#"'["[1]","[null]","[2]"]'"#,
        ),
        (
            r#"SELECT DISTINCT CASE WHEN a THEN b END FROM t ORDER BY 1"#,
            r#"NULL; 'X'; 'Y'; 'x'; 'z'"#,
        ),
        (
            r#"SELECT DISTINCT a AS b, b AS a FROM t ORDER BY a, b"#,
            r#"NULL,NULL; 1,'x'; NULL,'y'; 2,'Y'; 2,'z'"#,
        ),
        (
            r#"SELECT DISTINCT a FROM t ORDER BY sum(a)"#,
            r#"error: misuse of aggregate: sum()"#,
        ),
        (
            r#"SELECT DISTINCT a, b, c FROM t WHERE a = 1"#,
            r#"1,'x',1.5"#,
        ),
        (
            r#"SELECT quote(d) FROM (SELECT DISTINCT d FROM t)"#,
            r#"''1''; '0.0'; '1'; 'NULL'; 'X'31''"#,
        ),
        (
            r#"SELECT DISTINCT CASE WHEN id > 1 THEN json(b) ELSE 0 END FROM t LIMIT 1"#,
            r#"0"#,
        ),
        (
            r#"SELECT count(*) FROM (SELECT a FROM t UNION SELECT c FROM t)"#,
            r#"5"#,
        ),
        (
            r#"SELECT b FROM t INTERSECT SELECT 'X' ORDER BY 1"#,
            r#"'x'"#,
        ),
        (
            r#"SELECT a, b FROM t EXCEPT SELECT 1, 'X' ORDER BY 1, 2"#,
            r#"NULL,NULL; NULL,'y'; 2,'Y'; 2,'z'"#,
        ),
        (
            r#"SELECT count(*) FROM (SELECT DISTINCT random() % 2 AS r FROM t) WHERE r NOT IN (-1, 0, 1)"#,
            r#"0"#,
        ),
        (
            r#"SELECT x.id, y.id FROM t x JOIN t y ON y.id + 1 = x.id * 2 ORDER BY 1, 2"#,
            r#"1,1; 2,3; 3,5"#,
        ),
        (
            r#"SELECT x.id, y.id FROM t x LEFT JOIN t y ON lower(y.b) = lower(x.b) AND y.id > x.id ORDER BY 1, 2"#,
            r#"1,2; 2,NULL; 3,5; 4,NULL; 5,NULL; 6,NULL"#,
        ),
    ];
    check(&setup, &cases, None);
}

/// Correlated subqueries that look up a range, or the first row by an order.
#[test]
fn correlated_lookups_match_sqlite() {
    let setup = [
        r#"CREATE TABLE t(id INTEGER PRIMARY KEY, k INT, at, n TEXT COLLATE NOCASE)"#,
        r#"CREATE INDEX t_at ON t(k, at DESC)"#,
        r#"CREATE INDEX t_n ON t(n, at)"#,
        r#"CREATE TABLE o(id INTEGER PRIMARY KEY, k, at, n)"#,
        r#"INSERT INTO t VALUES (1, 1, 10, 'a'), (2, 1, 20, 'B'), (3, 2, 5, 'b'), (4, 1, NULL, 'c'), (5, 2, 'x', NULL), (6, 1, 30, 'A'), (7, 2, 7.5, 'd'), (8, NULL, 3, 'a'), (9, 3, NULL, 'e'), (12, 1, 20.5, 'C')"#,
        r#"INSERT INTO o VALUES (1, NULL, NULL, NULL), (2, 1, 20, 'a'), (3, '1', 20.0, 'B'), (4, 2, '6', 'b'), (5, 2.0, 6, 'D'), (6, 3, 1, 'e'), (7, 1, -5, 'zz'), (8, 1, x'00', 'c'), (9, 2.5, 1, 'a')"#,
    ];
    let cases = [
        (
            r#"SELECT id, (SELECT id FROM t WHERE t.k = o.k ORDER BY at DESC LIMIT 1) FROM o ORDER BY id"#,
            r#"1,NULL; 2,6; 3,6; 4,5; 5,5; 6,9; 7,6; 8,6; 9,NULL"#,
        ),
        (
            r#"SELECT id, (SELECT id FROM t WHERE t.k = o.k ORDER BY at LIMIT 1) FROM o ORDER BY id"#,
            r#"1,NULL; 2,4; 3,4; 4,3; 5,3; 6,9; 7,4; 8,4; 9,NULL"#,
        ),
        (
            r#"SELECT id, (SELECT id FROM t WHERE t.k = o.k ORDER BY at) FROM o ORDER BY id"#,
            r#"1,NULL; 2,4; 3,4; 4,3; 5,3; 6,9; 7,4; 8,4; 9,NULL"#,
        ),
        (
            r#"SELECT id, (SELECT n FROM t WHERE t.k = o.k ORDER BY t.id DESC LIMIT 1) FROM o ORDER BY id"#,
            r#"1,NULL; 2,'C'; 3,'C'; 4,'d'; 5,'d'; 6,'e'; 7,'C'; 8,'C'; 9,NULL"#,
        ),
        (
            r#"SELECT id, (SELECT id FROM t WHERE t.k = o.k ORDER BY at DESC NULLS FIRST LIMIT 1) FROM o ORDER BY id"#,
            r#"1,NULL; 2,4; 3,4; 4,5; 5,5; 6,9; 7,4; 8,4; 9,NULL"#,
        ),
        (
            r#"SELECT id, (SELECT id FROM t WHERE t.k = o.k ORDER BY at NULLS LAST LIMIT 1) FROM o ORDER BY id"#,
            r#"1,NULL; 2,1; 3,1; 4,3; 5,3; 6,9; 7,1; 8,1; 9,NULL"#,
        ),
        (
            r#"SELECT id, (SELECT id FROM t WHERE t.k = o.k ORDER BY n DESC, t.id LIMIT 1) FROM o ORDER BY id"#,
            r#"1,NULL; 2,4; 3,4; 4,7; 5,7; 6,9; 7,4; 8,4; 9,NULL"#,
        ),
        (
            r#"SELECT id, (SELECT id FROM t WHERE t.k = o.k ORDER BY n COLLATE BINARY, t.id LIMIT 1) FROM o ORDER BY id"#,
            r#"1,NULL; 2,6; 3,6; 4,5; 5,5; 6,9; 7,6; 8,6; 9,NULL"#,
        ),
        (
            r#"SELECT id, (SELECT n AS at FROM t WHERE t.k = o.k ORDER BY at DESC, t.id LIMIT 1) FROM o ORDER BY id"#,
            r#"1,NULL; 2,'c'; 3,'c'; 4,'d'; 5,'d'; 6,'e'; 7,'c'; 8,'c'; 9,NULL"#,
        ),
        (
            r#"SELECT id, (SELECT id FROM t WHERE t.k = o.k ORDER BY 1 DESC LIMIT 1) FROM o ORDER BY id"#,
            r#"1,NULL; 2,12; 3,12; 4,7; 5,7; 6,9; 7,12; 8,12; 9,NULL"#,
        ),
        (
            r#"SELECT id, (SELECT id FROM t WHERE t.k = o.k ORDER BY at DESC LIMIT 1 OFFSET 1) FROM o ORDER BY id"#,
            r#"1,NULL; 2,12; 3,12; 4,7; 5,7; 6,NULL; 7,12; 8,12; 9,NULL"#,
        ),
        (
            r#"SELECT id, (SELECT id FROM t WHERE t.k = o.k ORDER BY at DESC LIMIT 0) FROM o ORDER BY id"#,
            r#"1,NULL; 2,NULL; 3,NULL; 4,NULL; 5,NULL; 6,NULL; 7,NULL; 8,NULL; 9,NULL"#,
        ),
        (
            r#"SELECT id, (SELECT id FROM t WHERE t.k = o.k AND t.at < o.at ORDER BY t.at DESC LIMIT 1) FROM o ORDER BY id"#,
            r#"1,NULL; 2,1; 3,1; 4,7; 5,3; 6,NULL; 7,NULL; 8,6; 9,NULL"#,
        ),
        (
            r#"SELECT id, (SELECT id FROM t WHERE t.k = o.k AND t.at > o.at ORDER BY t.at LIMIT 1) FROM o ORDER BY id"#,
            r#"1,NULL; 2,12; 3,12; 4,5; 5,7; 6,NULL; 7,1; 8,NULL; 9,NULL"#,
        ),
        (
            r#"SELECT id, (SELECT id FROM t WHERE t.k = o.k AND t.at >= o.at AND t.at <= o.at + 10 ORDER BY t.at DESC, t.id) FROM o ORDER BY id"#,
            r#"1,NULL; 2,6; 3,6; 4,NULL; 5,7; 6,NULL; 7,NULL; 8,NULL; 9,NULL"#,
        ),
        (
            r#"SELECT id, (SELECT count(*) FROM t WHERE t.k = o.k AND t.at > o.at) FROM o ORDER BY id"#,
            r#"1,0; 2,2; 3,2; 4,1; 5,2; 6,0; 7,4; 8,0; 9,0"#,
        ),
        (
            r#"SELECT id, (SELECT max(at) FROM t WHERE t.k = o.k AND t.at < o.at) FROM o ORDER BY id"#,
            r#"1,NULL; 2,10; 3,10; 4,7.5; 5,5; 6,NULL; 7,NULL; 8,30; 9,NULL"#,
        ),
        (
            r#"SELECT id, (SELECT min(at) FROM t WHERE t.k = o.k) FROM o ORDER BY id"#,
            r#"1,NULL; 2,10; 3,10; 4,5; 5,5; 6,NULL; 7,10; 8,10; 9,NULL"#,
        ),
        (
            r#"SELECT id, (SELECT max(at) FROM t WHERE t.k = o.k) FROM o ORDER BY id"#,
            r#"1,NULL; 2,30; 3,30; 4,'x'; 5,'x'; 6,NULL; 7,30; 8,30; 9,NULL"#,
        ),
        (
            r#"SELECT id, (SELECT sum(id) FROM t WHERE t.k = o.k AND at BETWEEN o.at - 15 AND o.at) FROM o ORDER BY id"#,
            r#"1,NULL; 2,3; 3,3; 4,10; 5,3; 6,NULL; 7,NULL; 8,21; 9,NULL"#,
        ),
        (
            r#"SELECT id, (SELECT max(t.id) FROM t WHERE t.id < o.id) FROM o ORDER BY id"#,
            r#"1,NULL; 2,1; 3,2; 4,3; 5,4; 6,5; 7,6; 8,7; 9,8"#,
        ),
        (
            r#"SELECT id, (SELECT n FROM t WHERE t.id < o.id ORDER BY t.id DESC LIMIT 1) FROM o ORDER BY id"#,
            r#"1,NULL; 2,'a'; 3,'B'; 4,'b'; 5,'c'; 6,NULL; 7,'A'; 8,'d'; 9,'a'"#,
        ),
        (
            r#"SELECT id, (SELECT n FROM t WHERE t.id > o.id ORDER BY t.id LIMIT 1) FROM o ORDER BY id"#,
            r#"1,'B'; 2,'b'; 3,'c'; 4,NULL; 5,'A'; 6,'d'; 7,'a'; 8,'e'; 9,'C'"#,
        ),
        (
            r#"SELECT id, (SELECT count(*) FROM t WHERE t.id > o.at) FROM o ORDER BY id"#,
            r#"1,0; 2,0; 3,0; 4,4; 5,4; 6,9; 7,10; 8,0; 9,9"#,
        ),
        (
            r#"SELECT id, (SELECT count(*) FROM t WHERE t.id BETWEEN o.id - 1.5 AND o.id + 1) FROM o ORDER BY id"#,
            r#"1,2; 2,3; 3,3; 4,3; 5,3; 6,3; 7,3; 8,3; 9,2"#,
        ),
        (
            r#"SELECT id, (SELECT group_concat(id) FROM t WHERE t.id = o.id + 1) FROM o ORDER BY id"#,
            r#"1,'2'; 2,'3'; 3,'4'; 4,'5'; 5,'6'; 6,'7'; 7,'8'; 8,'9'; 9,NULL"#,
        ),
        (
            r#"SELECT id, (SELECT n FROM t WHERE t.id = o.id * 2 - 1) FROM o ORDER BY id"#,
            r#"1,'a'; 2,'b'; 3,NULL; 4,'d'; 5,'e'; 6,NULL; 7,NULL; 8,NULL; 9,NULL"#,
        ),
        (
            r#"SELECT id, (SELECT count(*) FROM t WHERE t.n = lower(o.n)) FROM o ORDER BY id"#,
            r#"1,0; 2,3; 3,2; 4,2; 5,1; 6,1; 7,0; 8,2; 9,3"#,
        ),
        (
            r#"SELECT id, (SELECT count(*) FROM t WHERE t.n > o.n) FROM o ORDER BY id"#,
            r#"1,0; 2,6; 3,4; 4,4; 5,1; 6,0; 7,0; 8,2; 9,6"#,
        ),
        (
            r#"SELECT id, (SELECT max(at) FROM t WHERE t.n = o.n COLLATE BINARY) FROM o ORDER BY id"#,
            r#"1,NULL; 2,10; 3,20; 4,5; 5,NULL; 6,NULL; 7,NULL; 8,NULL; 9,10"#,
        ),
        (
            r#"SELECT id, (SELECT max(n) FROM t WHERE t.k = o.k) FROM o ORDER BY id"#,
            r#"1,NULL; 2,'C'; 3,'C'; 4,'d'; 5,'d'; 6,'e'; 7,'C'; 8,'C'; 9,NULL"#,
        ),
        (
            r#"SELECT id, (SELECT min(n) FROM t WHERE t.n > o.n) FROM o ORDER BY id"#,
            r#"1,NULL; 2,'b'; 3,'c'; 4,'c'; 5,'e'; 6,NULL; 7,NULL; 8,'d'; 9,'b'"#,
        ),
        (
            r#"SELECT id, (SELECT count(*) FROM t WHERE t.k = o.k AND t.at > NULL) FROM o ORDER BY id"#,
            r#"1,0; 2,0; 3,0; 4,0; 5,0; 6,0; 7,0; 8,0; 9,0"#,
        ),
        (
            r#"SELECT id, (SELECT count(*) FROM t WHERE t.k = o.k AND t.at > 6) FROM o ORDER BY id"#,
            r#"1,0; 2,4; 3,4; 4,2; 5,2; 6,0; 7,4; 8,4; 9,0"#,
        ),
        (
            r#"SELECT id, (SELECT id FROM t WHERE t.k = o.k AND (t.at > o.at OR t.at IS NULL) ORDER BY t.at LIMIT 1) FROM o ORDER BY id"#,
            r#"1,NULL; 2,4; 3,4; 4,5; 5,7; 6,9; 7,4; 8,4; 9,NULL"#,
        ),
        (
            r#"SELECT id FROM o WHERE EXISTS (SELECT 1 FROM t WHERE t.k = o.k AND t.at > o.at) ORDER BY id"#,
            r#"2; 3; 4; 5; 7"#,
        ),
        (
            r#"SELECT id FROM o WHERE NOT EXISTS (SELECT 1 FROM t WHERE t.at < o.at AND t.n = o.n) ORDER BY id"#,
            r#"1; 5; 6; 7; 9"#,
        ),
        (
            r#"SELECT id, at - (SELECT max(at) FROM t p WHERE p.k = t.k AND p.at < t.at) FROM t ORDER BY id"#,
            r#"1,NULL; 2,10; 3,NULL; 4,NULL; 5,-7.5; 6,9.5; 7,2.5; 8,NULL; 9,NULL; 12,0.5"#,
        ),
        (
            r#"SELECT id FROM t WHERE at = (SELECT max(at) FROM t p WHERE p.k = t.k) ORDER BY id"#,
            r#"5; 6"#,
        ),
        (
            r#"SELECT id FROM t WHERE id = (SELECT id FROM t p WHERE p.k = t.k ORDER BY at DESC, id LIMIT 1) ORDER BY id"#,
            r#"5; 6; 9"#,
        ),
    ];
    check(&setup, &cases, None);
}

/// What `json_array()` and its like insert as JSON, because it was the unchanged result of a JSON function.
#[test]
fn results_stay_json() {
    let setup = [
        r#"CREATE TABLE t(id INTEGER PRIMARY KEY, x TEXT, g INT)"#,
        r#"INSERT INTO t VALUES (1,'[1]',1),(2,'[2]',1),(3,NULL,2)"#,
    ];
    let cases = [
        (
            r#"SELECT json_array(nullif(json('[1]'), 2), nullif('[1]', json('[2]')), nullif(json('[1]'), json('[1]')))"#,
            r#"'[[1],"[1]",null]'"#,
        ),
        (
            r#"SELECT json_array(+json('[1]'), json('[1]') COLLATE NOCASE, -json('1'), json('[1]') || '')"#,
            r#"'[[1],[1],-1,"[1]"]'"#,
        ),
        (
            r#"SELECT json_array(likely(json('[1]')), unlikely(json('[1]')), likelihood(json('[1]'), 0.5), likely('[1]'))"#,
            r#"'[[1],[1],[1],"[1]"]'"#,
        ),
        (
            r#"SELECT json_array(CAST(json('[1]') AS TEXT), CAST(json('[1]') AS VARCHAR(3)), CAST(json('1') AS INT), CAST('[1]' AS TEXT))"#,
            r#"'[[1],[1],1,"[1]"]'"#,
        ),
        (
            r#"SELECT json_array(max(json('[1]'), json('[2]')), max(json('[1]'), '[2]'), min('[1]', json('[2]')), max(1, json('[1]')), min(1, json('[1]')))"#,
            r#"'[[2],"[2]","[1]",[1],1]'"#,
        ),
        (
            r#"SELECT json_array(max('[1]', json('[1]')), max(json('[1]'), '[1]'), min('[1]', json('[1]')), max(json('[1]'), json(NULL)))"#,
            r#"'["[1]",[1],[1],null]'"#,
        ),
        (
            r#"SELECT json_array(coalesce(NULL, json('[1]')), ifnull(json('[1]'), 2), iif(0, 1, json('[1]')), CASE 1 WHEN 1 THEN json('[1]') END)"#,
            r#"'[[1],[1],[1],[1]]'"#,
        ),
        (
            r#"SELECT json_array(nullif(json(x), 'y'), +json(x), likely(json(x)), CAST(json(x) AS TEXT), max(json(x), '')) FROM t ORDER BY id"#,
            r#"'[[1],[1],[1],[1],[1]]'; '[[2],[2],[2],[2],[2]]'; '[null,null,null,null,null]'"#,
        ),
        (
            r#"SELECT json_array(max(json(x)), min(json(x)), max(x), max(+json(x)), max(json(x)) FILTER (WHERE id < 2)) FROM t"#,
            r#"'[[2],[1],"[2]",[2],[1]]'"#,
        ),
        (
            r#"SELECT json_array(max(json(x) ORDER BY id), max(DISTINCT json(x)), coalesce(max(json(x)), 'none')) FROM t"#,
            r#"'[[2],[2],[2]]'"#,
        ),
        (
            r#"SELECT g, json_object('m', max(json(x)), 'n', count(*)) FROM t GROUP BY g ORDER BY g"#,
            r#"1,'{"m":[2],"n":2}'; 2,'{"m":null,"n":1}'"#,
        ),
        (
            r#"SELECT g FROM t GROUP BY g HAVING json_array(max(json(x))) = '[[2]]'"#,
            r#"1"#,
        ),
        (
            r#"SELECT json_array(max(json(x)) OVER (ORDER BY id), first_value(json(x)) OVER (ORDER BY id)) FROM t ORDER BY id"#,
            r#"'["[1]","[1]"]'; '["[2]","[1]"]'; '["[2]","[1]"]'"#,
        ),
        (
            r#"SELECT json_array(json_group_array(id), json_group_object(id, g), group_concat(json(x))) FROM t"#,
            r#"'[[1,2,3],{"1":1,"2":1,"3":2},"[1],[2]"]'"#,
        ),
        (
            r#"SELECT json_array((SELECT json(x) FROM t WHERE id = 1), (SELECT json_group_array(id) FROM t))"#,
            r#"'["[1]","[1,2,3]"]'"#,
        ),
        (
            r#"SELECT json_array(m) FROM (SELECT max(json(x)) AS m FROM t)"#,
            r#"'["[2]"]'"#,
        ),
    ];
    check(&setup, &cases, None);
}

/// Correlated subqueries with several aggregates, or an expression around them.
#[test]
fn correlated_aggregates_match_sqlite() {
    let setup = [
        r#"CREATE TABLE t(id INTEGER PRIMARY KEY, k INT, a INT, n TEXT COLLATE NOCASE, j TEXT)"#,
        r#"CREATE INDEX t_k ON t(k, a)"#,
        r#"CREATE TABLE o(id INTEGER PRIMARY KEY, k INT, v INT)"#,
        r#"INSERT INTO t VALUES (1,1,5,'a','[1]'),(2,1,3,'B','{"q":2}'),(3,1,3,'b','3'),(4,2,NULL,'A',NULL),(5,2,7,NULL,'[4]'),(6,2,7,'c','[5]'),(7,4,1,'x','"s"'),(8,1,9,'A','[1]'),(9,NULL,2,'z','[9]')"#,
        r#"INSERT INTO o VALUES (1,1,4),(2,2,7),(3,3,1),(4,4,0),(5,1,8),(6,NULL,2),(7,2,NULL),(8,1,3)"#,
    ];
    let cases = [
        (
            r#"SELECT id, (SELECT coalesce(max(a), 0) FROM t WHERE t.k = o.k) FROM o ORDER BY id"#,
            r#"1,9; 2,7; 3,0; 4,1; 5,9; 6,0; 7,7; 8,9"#,
        ),
        (
            r#"SELECT id, (SELECT coalesce(max(a), o.v) FROM t WHERE t.k = o.k) FROM o ORDER BY id"#,
            r#"1,9; 2,7; 3,1; 4,1; 5,9; 6,2; 7,7; 8,9"#,
        ),
        (
            r#"SELECT id, (SELECT sum(a) / count(*) FROM t WHERE t.k = o.k) FROM o ORDER BY id"#,
            r#"1,5; 2,4; 3,NULL; 4,1; 5,5; 6,NULL; 7,4; 8,5"#,
        ),
        (
            r#"SELECT id, (SELECT sum(a) + total(a) - count(a) FROM t WHERE t.k = o.k) FROM o ORDER BY id"#,
            r#"1,36.0; 2,26.0; 3,NULL; 4,1.0; 5,36.0; 6,NULL; 7,26.0; 8,36.0"#,
        ),
        (
            r#"SELECT id, (SELECT min(a) || '-' || max(a) FROM t WHERE t.k = o.k) FROM o ORDER BY id"#,
            r#"1,'3-9'; 2,'7-7'; 3,NULL; 4,'1-1'; 5,'3-9'; 6,NULL; 7,'7-7'; 8,'3-9'"#,
        ),
        (
            r#"SELECT id, (SELECT count(DISTINCT a) FROM t WHERE t.k = o.k) FROM o ORDER BY id"#,
            r#"1,3; 2,1; 3,0; 4,1; 5,3; 6,0; 7,1; 8,3"#,
        ),
        (
            r#"SELECT id, (SELECT count(DISTINCT n) FROM t WHERE t.k = o.k) FROM o ORDER BY id"#,
            r#"1,2; 2,2; 3,0; 4,1; 5,2; 6,0; 7,2; 8,2"#,
        ),
        (
            r#"SELECT id, (SELECT count(DISTINCT n COLLATE BINARY) FROM t WHERE t.k = o.k) FROM o ORDER BY id"#,
            r#"1,4; 2,2; 3,0; 4,1; 5,4; 6,0; 7,2; 8,4"#,
        ),
        (
            r#"SELECT id, (SELECT sum(DISTINCT a) FROM t WHERE t.k = o.k) FROM o ORDER BY id"#,
            r#"1,17; 2,7; 3,NULL; 4,1; 5,17; 6,NULL; 7,7; 8,17"#,
        ),
        (
            r#"SELECT id, (SELECT group_concat(DISTINCT n) FROM t WHERE t.k = o.k) FROM o ORDER BY id"#,
            r#"1,'B,a'; 2,'A,c'; 3,NULL; 4,'x'; 5,'B,a'; 6,NULL; 7,'A,c'; 8,'B,a'"#,
        ),
        (
            r#"SELECT id, (SELECT group_concat(id, '/') FROM t WHERE t.k = o.k) FROM o ORDER BY id"#,
            r#"1,'2/3/1/8'; 2,'4/5/6'; 3,NULL; 4,'7'; 5,'2/3/1/8'; 6,NULL; 7,'4/5/6'; 8,'2/3/1/8'"#,
        ),
        (
            r#"SELECT id, (SELECT string_agg(id, o.id) FROM t WHERE t.k = o.k) FROM o ORDER BY id"#,
            r#"1,'2131118'; 2,'42526'; 3,NULL; 4,'7'; 5,'2535158'; 6,NULL; 7,'47576'; 8,'2838188'"#,
        ),
        (
            r#"SELECT id, (SELECT count(*) FILTER (WHERE a > 3) FROM t WHERE t.k = o.k) FROM o ORDER BY id"#,
            r#"1,2; 2,2; 3,0; 4,0; 5,2; 6,0; 7,2; 8,2"#,
        ),
        (
            r#"SELECT id, (SELECT sum(a) FILTER (WHERE a > o.v) FROM t WHERE t.k = o.k) FROM o ORDER BY id"#,
            r#"1,14; 2,NULL; 3,NULL; 4,1; 5,9; 6,NULL; 7,NULL; 8,14"#,
        ),
        (
            r#"SELECT id, (SELECT count(DISTINCT a) FILTER (WHERE n = 'B') FROM t WHERE t.k = o.k) FROM o ORDER BY id"#,
            r#"1,1; 2,0; 3,0; 4,0; 5,1; 6,0; 7,0; 8,1"#,
        ),
        (
            r#"SELECT id, (SELECT json_group_array(a) FROM t WHERE t.k = o.k) FROM o ORDER BY id"#,
            r#"1,'[3,3,5,9]'; 2,'[null,7,7]'; 3,'[]'; 4,'[1]'; 5,'[3,3,5,9]'; 6,'[]'; 7,'[null,7,7]'; 8,'[3,3,5,9]'"#,
        ),
        (
            r#"SELECT id, (SELECT json_group_array(DISTINCT a) FROM t WHERE t.k = o.k) FROM o ORDER BY id"#,
            r#"1,'[3,5,9]'; 2,'[null,7]'; 3,'[]'; 4,'[1]'; 5,'[3,5,9]'; 6,'[]'; 7,'[null,7]'; 8,'[3,5,9]'"#,
        ),
        (
            r#"SELECT id, (SELECT json_group_array(json(j)) FROM t WHERE t.k = o.k) FROM o ORDER BY id"#,
            r#"1,'[{"q":2},3,[1],[1]]'; 2,'[null,[4],[5]]'; 3,'[]'; 4,'["s"]'; 5,'[{"q":2},3,[1],[1]]'; 6,'[]'; 7,'[null,[4],[5]]'; 8,'[{"q":2},3,[1],[1]]'"#,
        ),
        (
            r#"SELECT id, (SELECT json_group_array(json_object('id', id, 'n', n)) FROM t WHERE t.k = o.k) FROM o ORDER BY id"#,
            r#"1,'[{"id":2,"n":"B"},{"id":3,"n":"b"},{"id":1,"n":"a"},{"id":8,"n":"A"}]'; 2,'[{"id":4,"n":"A"},{"id":5,"n":null},{"id":6,"n":"c"}]'; 3,'[]'; 4,'[{"id":7,"n":"x"}]'; 5,'[{"id":2,"n":"B"},{"id":3,"n":"b"},{"id":1,"n":"a"},{"id":8,"n":"A"}]'; 6,'[]'; 7,'[{"id":4,"n":"A"},{"id":5,"n":null},{"id":6,"n":"c"}]'; 8,'[{"id":2,"n":"B"},{"id":3,"n":"b"},{"id":1,"n":"a"},{"id":8,"n":"A"}]'"#,
        ),
        (
            r#"SELECT id, (SELECT json_group_object(id, json(j)) FROM t WHERE t.k = o.k) FROM o ORDER BY id"#,
            r#"1,'{"2":{"q":2},"3":3,"1":[1],"8":[1]}'; 2,'{"4":null,"5":[4],"6":[5]}'; 3,'{}'; 4,'{"7":"s"}'; 5,'{"2":{"q":2},"3":3,"1":[1],"8":[1]}'; 6,'{}'; 7,'{"4":null,"5":[4],"6":[5]}'; 8,'{"2":{"q":2},"3":3,"1":[1],"8":[1]}'"#,
        ),
        (
            r#"SELECT id, (SELECT json_array(max(json(j)), count(*), json_group_array(id)) FROM t WHERE t.k = o.k) FROM o ORDER BY id"#,
            r#"1,'[{"q":2},4,[2,3,1,8]]'; 2,'[[5],3,[4,5,6]]'; 3,'[null,0,[]]'; 4,'["s",1,[7]]'; 5,'[{"q":2},4,[2,3,1,8]]'; 6,'[null,0,[]]'; 7,'[[5],3,[4,5,6]]'; 8,'[{"q":2},4,[2,3,1,8]]'"#,
        ),
        (
            r#"SELECT id, (SELECT json_object('n', count(*), 'max', max(a), 'v', o.v) FROM t WHERE t.k = o.k) FROM o ORDER BY id"#,
            r#"1,'{"n":4,"max":9,"v":4}'; 2,'{"n":3,"max":7,"v":7}'; 3,'{"n":0,"max":null,"v":1}'; 4,'{"n":1,"max":1,"v":0}'; 5,'{"n":4,"max":9,"v":8}'; 6,'{"n":0,"max":null,"v":2}'; 7,'{"n":3,"max":7,"v":null}'; 8,'{"n":4,"max":9,"v":3}'"#,
        ),
        (
            r#"SELECT id, (SELECT CASE WHEN count(*) > 2 THEN 'many' ELSE o.id END FROM t WHERE t.k = o.k) FROM o ORDER BY id"#,
            r#"1,'many'; 2,'many'; 3,3; 4,4; 5,'many'; 6,6; 7,'many'; 8,'many'"#,
        ),
        (
            r#"SELECT id, (SELECT max(n) = 'C' FROM t WHERE t.k = o.k) FROM o ORDER BY id"#,
            r#"1,0; 2,0; 3,NULL; 4,0; 5,0; 6,NULL; 7,0; 8,0"#,
        ),
        (
            r#"SELECT id, (SELECT max(n COLLATE BINARY) = 'c' FROM t WHERE t.k = o.k) FROM o ORDER BY id"#,
            r#"1,0; 2,1; 3,NULL; 4,0; 5,0; 6,NULL; 7,1; 8,0"#,
        ),
        (
            r#"SELECT id, (SELECT round(avg(a), 1) FROM t WHERE t.k = o.k) FROM o ORDER BY id"#,
            r#"1,5.0; 2,7.0; 3,NULL; 4,1.0; 5,5.0; 6,NULL; 7,7.0; 8,5.0"#,
        ),
        (
            r#"SELECT id, (SELECT typeof(sum(a)) FROM t WHERE t.k = o.k) FROM o ORDER BY id"#,
            r#"1,'integer'; 2,'integer'; 3,'null'; 4,'integer'; 5,'integer'; 6,'null'; 7,'integer'; 8,'integer'"#,
        ),
        (
            r#"SELECT id, (SELECT median(a) FROM t WHERE t.k = o.k) FROM o ORDER BY id"#,
            r#"1,4.0; 2,7.0; 3,NULL; 4,1.0; 5,4.0; 6,NULL; 7,7.0; 8,4.0"#,
        ),
        (
            r#"SELECT id, (SELECT max(a) IS NULL FROM t WHERE t.k = o.k) FROM o ORDER BY id"#,
            r#"1,0; 2,0; 3,1; 4,0; 5,0; 6,1; 7,0; 8,0"#,
        ),
        (
            r#"SELECT id, (SELECT max(max(a), 4) FROM t WHERE t.k = o.k) FROM o ORDER BY id"#,
            r#"1,9; 2,7; 3,NULL; 4,4; 5,9; 6,NULL; 7,7; 8,9"#,
        ),
        (
            r#"SELECT id, (SELECT nullif(count(*), 0) FROM t WHERE t.k = o.k) FROM o ORDER BY id"#,
            r#"1,4; 2,3; 3,NULL; 4,1; 5,4; 6,NULL; 7,3; 8,4"#,
        ),
        (
            r#"SELECT id, (SELECT sum(a + o.v) FROM t WHERE t.k = o.k) FROM o ORDER BY id"#,
            r#"1,36; 2,28; 3,NULL; 4,1; 5,52; 6,NULL; 7,NULL; 8,32"#,
        ),
        (
            r#"SELECT id, (SELECT sum(a) + a FROM t WHERE t.k = o.k) FROM o ORDER BY id"#,
            r#"1,23; 2,NULL; 3,NULL; 4,2; 5,23; 6,NULL; 7,NULL; 8,23"#,
        ),
        (
            r#"SELECT id, (SELECT count(*) + o.v FROM t WHERE t.k = o.k) FROM o ORDER BY id"#,
            r#"1,8; 2,10; 3,1; 4,1; 5,12; 6,2; 7,NULL; 8,7"#,
        ),
        (
            r#"SELECT id, (SELECT group_concat(id ORDER BY a DESC, id) FROM t WHERE t.k = o.k) FROM o ORDER BY id"#,
            r#"1,'8,1,2,3'; 2,'5,6,4'; 3,NULL; 4,'7'; 5,'8,1,2,3'; 6,NULL; 7,'5,6,4'; 8,'8,1,2,3'"#,
        ),
        (
            r#"SELECT id, (SELECT coalesce(sum(a), 0) FROM t WHERE t.k = o.k AND t.a >= o.v) FROM o ORDER BY id"#,
            r#"1,14; 2,14; 3,0; 4,1; 5,9; 6,0; 7,0; 8,20"#,
        ),
        (
            r#"SELECT id, (SELECT coalesce(max(id), 0) FROM t WHERE t.id < o.id) FROM o ORDER BY id"#,
            r#"1,0; 2,1; 3,2; 4,3; 5,4; 6,5; 7,6; 8,7"#,
        ),
        (
            r#"SELECT id, (SELECT count(*) || ':' || count(a) FROM t WHERE t.n = o.k OR t.id = o.id) FROM o ORDER BY id"#,
            r#"1,'1:1'; 2,'1:1'; 3,'1:1'; 4,'1:0'; 5,'1:1'; 6,'1:1'; 7,'1:1'; 8,'1:1'"#,
        ),
        (
            r#"SELECT id, (SELECT coalesce(max(a), -1) FROM t WHERE t.k = o.k AND 0) FROM o ORDER BY id"#,
            r#"1,-1; 2,-1; 3,-1; 4,-1; 5,-1; 6,-1; 7,-1; 8,-1"#,
        ),
        (
            r#"SELECT id FROM o WHERE (SELECT coalesce(max(a), 0) FROM t WHERE t.k = o.k) > v ORDER BY id"#,
            r#"1; 4; 5; 8"#,
        ),
        (
            r#"SELECT id FROM o ORDER BY (SELECT count(*) * 10 + coalesce(min(a), 0) FROM t WHERE t.k = o.k), id"#,
            r#"3; 6; 4; 2; 7; 1; 5; 8"#,
        ),
        (
            r#"SELECT id, json_array((SELECT json_group_array(id) FROM t WHERE t.k = o.k)) FROM o ORDER BY id"#,
            r#"1,'["[2,3,1,8]"]'; 2,'["[4,5,6]"]'; 3,'["[]"]'; 4,'["[7]"]'; 5,'["[2,3,1,8]"]'; 6,'["[]"]'; 7,'["[4,5,6]"]'; 8,'["[2,3,1,8]"]'"#,
        ),
        (
            r#"SELECT id, (SELECT coalesce(max(a), 0) FROM t WHERE t.k = o.k LIMIT 0) FROM o ORDER BY id"#,
            r#"1,NULL; 2,NULL; 3,NULL; 4,NULL; 5,NULL; 6,NULL; 7,NULL; 8,NULL"#,
        ),
        (
            r#"SELECT id, (SELECT max(a) + nope FROM t WHERE t.k = o.k) FROM o"#,
            r#"error: no such column: nope"#,
        ),
        (
            r#"SELECT id, (SELECT count(DISTINCT a, n) FROM t WHERE t.k = o.k) FROM o"#,
            r#"error: wrong number of arguments to function count()"#,
        ),
        (
            r#"SELECT id, (SELECT sum(max(a)) FROM t WHERE t.k = o.k) FROM o"#,
            r#"error: misuse of aggregate function max()"#,
        ),
    ];
    check(&setup, &cases, None);
}

/// Correlated subqueries on joins, whose tables are looked up one after the other.
#[test]
fn correlated_joins_match_sqlite() {
    let setup = [
        r#"CREATE TABLE u(id INTEGER PRIMARY KEY, name TEXT, k INT)"#,
        r#"CREATE TABLE p(id INTEGER PRIMARY KEY, uid INT, title TEXT COLLATE NOCASE, at INT)"#,
        r#"CREATE INDEX p_uid ON p(uid)"#,
        r#"CREATE TABLE pt(pid INT, tid INT, PRIMARY KEY(pid, tid))"#,
        r#"CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT)"#,
        r#"CREATE TABLE l(id INTEGER PRIMARY KEY, pid INT, kind INT)"#,
        r#"CREATE INDEX l_pid ON l(pid)"#,
        r#"CREATE INDEX l_kind ON l(kind)"#,
        r#"INSERT INTO u VALUES (1,'ann',1),(2,'bob',2),(3,'cy',NULL),(4,'di',1),(5,'ed',3),(6,'flo',9)"#,
        r#"INSERT INTO p VALUES (1,1,'one',50),(2,1,'Two',20),(3,2,'three',20),(4,1,'two',20),(5,4,'five',NULL),(6,5,'six',70),(7,5,'seven',10),(8,NULL,'none',5)"#,
        r#"INSERT INTO t VALUES (1,'red'),(2,'blue'),(3,'green'),(4,'unused')"#,
        r#"INSERT INTO pt VALUES (1,1),(1,3),(2,2),(3,1),(4,1),(4,2),(6,3),(7,9),(8,1)"#,
        r#"INSERT INTO l VALUES (1,4,1),(2,1,2),(3,1,1),(4,3,1),(5,6,2),(6,6,1),(7,2,2),(8,1,1),(9,5,NULL)"#,
    ];
    let cases = [
        (
            r#"SELECT id, (SELECT count(*) FROM p JOIN l ON l.pid = p.id WHERE p.uid = u.id) FROM u ORDER BY id"#,
            r#"1,5; 2,1; 3,0; 4,1; 5,2; 6,0"#,
        ),
        (
            r#"SELECT id, (SELECT count(DISTINCT p.id) FROM p JOIN l ON l.pid = p.id WHERE p.uid = u.id) FROM u ORDER BY id"#,
            r#"1,3; 2,1; 3,0; 4,1; 5,1; 6,0"#,
        ),
        (
            r#"SELECT id, (SELECT sum(l.id) FROM p JOIN l ON l.pid = p.id WHERE p.uid = u.id) FROM u ORDER BY id"#,
            r#"1,21; 2,4; 3,NULL; 4,9; 5,11; 6,NULL"#,
        ),
        (
            r#"SELECT id, (SELECT group_concat(l.id) FROM p JOIN l ON l.pid = p.id WHERE p.uid = u.id) FROM u ORDER BY id"#,
            r#"1,'2,3,8,7,1'; 2,'4'; 3,NULL; 4,'9'; 5,'5,6'; 6,NULL"#,
        ),
        (
            r#"SELECT id, (SELECT group_concat(p.title || l.kind, '/') FROM p JOIN l ON l.pid = p.id WHERE p.uid = u.id) FROM u ORDER BY id"#,
            r#"1,'one2/one1/one1/Two2/two1'; 2,'three1'; 3,NULL; 4,NULL; 5,'six2/six1'; 6,NULL"#,
        ),
        (
            r#"SELECT id, (SELECT json_group_array(json_array(p.id, l.kind)) FROM p JOIN l ON l.pid = p.id WHERE p.uid = u.id) FROM u ORDER BY id"#,
            r#"1,'[[1,2],[1,1],[1,1],[2,2],[4,1]]'; 2,'[[3,1]]'; 3,'[]'; 4,'[[5,null]]'; 5,'[[6,2],[6,1]]'; 6,'[]'"#,
        ),
        (
            r#"SELECT id, (SELECT max(l.id) - min(p.id) FROM p JOIN l ON l.pid = p.id WHERE p.uid = u.id) FROM u ORDER BY id"#,
            r#"1,7; 2,1; 3,NULL; 4,4; 5,0; 6,NULL"#,
        ),
        (
            r#"SELECT id, (SELECT coalesce(sum(l.kind), 0) || ':' || count(l.kind) FROM p JOIN l ON l.pid = p.id WHERE p.uid = u.id) FROM u ORDER BY id"#,
            r#"1,'7:5'; 2,'1:1'; 3,'0:0'; 4,'0:0'; 5,'3:2'; 6,'0:0'"#,
        ),
        (
            r#"SELECT id, (SELECT count(*) FILTER (WHERE l.kind = 1) FROM p JOIN l ON l.pid = p.id WHERE p.uid = u.id) FROM u ORDER BY id"#,
            r#"1,3; 2,1; 3,0; 4,0; 5,1; 6,0"#,
        ),
        (
            r#"SELECT id, (SELECT group_concat(t.name) FROM p JOIN pt ON pt.pid = p.id JOIN t ON t.id = pt.tid WHERE p.uid = u.id) FROM u ORDER BY id"#,
            r#"1,'red,green,blue,red,blue'; 2,'red'; 3,NULL; 4,NULL; 5,'green'; 6,NULL"#,
        ),
        (
            r#"SELECT id, (SELECT count(DISTINCT t.id) FROM p JOIN pt ON pt.pid = p.id JOIN t ON t.id = pt.tid WHERE p.uid = u.id) FROM u ORDER BY id"#,
            r#"1,3; 2,1; 3,0; 4,0; 5,1; 6,0"#,
        ),
        (
            r#"SELECT id, (SELECT group_concat(DISTINCT t.name) FROM p JOIN pt ON pt.pid = p.id JOIN t ON t.id = pt.tid WHERE p.uid = u.id AND t.id < 3) FROM u ORDER BY id"#,
            r#"1,'red,blue'; 2,'red'; 3,NULL; 4,NULL; 5,NULL; 6,NULL"#,
        ),
        (
            r#"SELECT id, (SELECT sum(l.id * p.id) FROM l JOIN p ON p.id = l.pid WHERE p.uid = u.id) FROM u ORDER BY id"#,
            r#"1,31; 2,12; 3,NULL; 4,45; 5,66; 6,NULL"#,
        ),
        (
            r#"SELECT id, (SELECT max(p.id || '.' || l.id) FROM l, p WHERE p.id = l.pid AND p.uid = u.id) FROM u ORDER BY id"#,
            r#"1,'4.1'; 2,'3.4'; 3,NULL; 4,'5.9'; 5,'6.6'; 6,NULL"#,
        ),
        (
            r#"SELECT id, (SELECT group_concat(p.id || '.' || coalesce(l.id, '-')) FROM p LEFT JOIN l ON l.pid = p.id AND l.kind = 1 WHERE p.uid = u.id) FROM u ORDER BY id"#,
            r#"1,'1.3,1.8,2.-,4.1'; 2,'3.4'; 3,NULL; 4,'5.-'; 5,'6.6,7.-'; 6,NULL"#,
        ),
        (
            r#"SELECT id, (SELECT count(*) || '/' || count(l.id) FROM p LEFT JOIN l ON l.pid = p.id WHERE p.uid = u.id AND l.id IS NULL) FROM u ORDER BY id"#,
            r#"1,'0/0'; 2,'0/0'; 3,'0/0'; 4,'0/0'; 5,'1/0'; 6,'0/0'"#,
        ),
        (
            r#"SELECT id, (SELECT count(l.id) FROM p LEFT JOIN l ON l.pid = p.id WHERE p.uid = u.id AND l.kind > 0) FROM u ORDER BY id"#,
            r#"1,5; 2,1; 3,0; 4,0; 5,2; 6,0"#,
        ),
        (
            r#"SELECT id, (SELECT group_concat(p.id || coalesce(t.name, '?')) FROM p LEFT JOIN pt ON pt.pid = p.id LEFT JOIN t ON t.id = pt.tid WHERE p.uid = u.id) FROM u ORDER BY id"#,
            r#"1,'1red,1green,2blue,4red,4blue'; 2,'3red'; 3,NULL; 4,'5?'; 5,'6green,7?'; 6,NULL"#,
        ),
        (
            r#"SELECT id, (SELECT sum(l.id) FROM p JOIN l ON l.pid = p.id AND l.kind = u.k WHERE p.uid = u.id) FROM u ORDER BY id"#,
            r#"1,12; 2,NULL; 3,NULL; 4,NULL; 5,NULL; 6,NULL"#,
        ),
        (
            r#"SELECT id, (SELECT count(*) FROM p JOIN l ON l.pid = p.id WHERE p.uid = u.id AND l.id > u.id AND p.at > 10) FROM u ORDER BY id"#,
            r#"1,4; 2,1; 3,0; 4,0; 5,1; 6,0"#,
        ),
        (
            r#"SELECT id, (SELECT count(*) FROM p JOIN l ON l.pid = p.id WHERE p.uid = u.id AND 0) FROM u ORDER BY id"#,
            r#"1,0; 2,0; 3,0; 4,0; 5,0; 6,0"#,
        ),
        (
            r#"SELECT id, (SELECT sum(p.rowid * l.rowid) FROM p JOIN l ON l.pid = p.id WHERE p.uid = u.id) FROM u ORDER BY id"#,
            r#"1,31; 2,12; 3,NULL; 4,45; 5,66; 6,NULL"#,
        ),
        (
            r#"SELECT id, (SELECT count(*) FROM p JOIN l ON l.pid = p.id WHERE p.uid = u.id AND (l.kind = 1 OR p.at = 20)) FROM u ORDER BY id"#,
            r#"1,4; 2,1; 3,0; 4,0; 5,1; 6,0"#,
        ),
        (
            r#"SELECT id, (SELECT l.id FROM p JOIN l ON l.pid = p.id WHERE p.uid = u.id ORDER BY l.id DESC LIMIT 1) FROM u ORDER BY id"#,
            r#"1,8; 2,4; 3,NULL; 4,9; 5,6; 6,NULL"#,
        ),
        (
            r#"SELECT id, (SELECT p.title FROM p JOIN l ON l.pid = p.id WHERE p.uid = u.id ORDER BY p.at, l.id DESC LIMIT 1) FROM u ORDER BY id"#,
            r#"1,'Two'; 2,'three'; 3,NULL; 4,'five'; 5,'six'; 6,NULL"#,
        ),
        (
            r#"SELECT id, (SELECT p.title FROM p JOIN l ON l.pid = p.id WHERE p.uid = u.id ORDER BY p.title DESC, l.id LIMIT 1) FROM u ORDER BY id"#,
            r#"1,'two'; 2,'three'; 3,NULL; 4,'five'; 5,'six'; 6,NULL"#,
        ),
        (
            r#"SELECT id, (SELECT p.at FROM p JOIN l ON l.pid = p.id WHERE p.uid = u.id ORDER BY p.at NULLS LAST LIMIT 1) FROM u ORDER BY id"#,
            r#"1,20; 2,20; 3,NULL; 4,NULL; 5,70; 6,NULL"#,
        ),
        (
            r#"SELECT id, (SELECT l.id FROM p JOIN l ON l.pid = p.id WHERE p.uid = u.id AND l.kind = 1 ORDER BY 1) FROM u ORDER BY id"#,
            r#"1,1; 2,4; 3,NULL; 4,NULL; 5,6; 6,NULL"#,
        ),
        (
            r#"SELECT id, (SELECT name FROM p JOIN l ON l.pid = p.id JOIN t ON t.id = l.kind WHERE p.uid = u.id ORDER BY t.id DESC, p.id, l.id LIMIT 1) FROM u ORDER BY id"#,
            r#"1,'blue'; 2,'red'; 3,NULL; 4,NULL; 5,'blue'; 6,NULL"#,
        ),
        (
            r#"SELECT id, (SELECT name FROM t JOIN pt ON pt.tid = t.id WHERE pt.pid = u.id AND t.id = 1) FROM u ORDER BY id"#,
            r#"1,'red'; 2,NULL; 3,'red'; 4,'red'; 5,NULL; 6,NULL"#,
        ),
        (
            r#"SELECT id, (SELECT kind FROM p JOIN l ON l.pid = p.id WHERE p.uid = u.id AND l.id = 5) FROM u ORDER BY id"#,
            r#"1,NULL; 2,NULL; 3,NULL; 4,NULL; 5,2; 6,NULL"#,
        ),
        (
            r#"SELECT id, (SELECT sum(kind) FROM p JOIN l ON p.id = pid WHERE uid = u.id) FROM u ORDER BY id"#,
            r#"1,7; 2,1; 3,NULL; 4,NULL; 5,3; 6,NULL"#,
        ),
        (
            r#"SELECT id, (SELECT count(*) FROM p AS u2 JOIN l ON l.pid = u2.id WHERE u2.uid = u.id) FROM u ORDER BY id"#,
            r#"1,5; 2,1; 3,0; 4,1; 5,2; 6,0"#,
        ),
        (
            r#"SELECT id, (SELECT (SELECT count(*) FROM p JOIN l ON l.pid = p.id WHERE p.uid = x.uid) FROM p AS x WHERE x.id = u.id) FROM u ORDER BY id"#,
            r#"1,5; 2,5; 3,1; 4,5; 5,1; 6,2"#,
        ),
        (
            r#"SELECT id, (SELECT nope FROM p JOIN l ON l.pid = p.id WHERE p.uid = u.id) FROM u ORDER BY id"#,
            r#"error: no such column: nope"#,
        ),
        (
            r#"SELECT id, (SELECT id FROM p JOIN l ON l.pid = p.id WHERE p.uid = u.id) FROM u ORDER BY id"#,
            r#"error: ambiguous column name: id"#,
        ),
        (
            r#"SELECT id, (SELECT count(*) FROM p JOIN l ON l.pid = p.id WHERE p.uid = u.id AND json(p.title) IS NULL) FROM u ORDER BY id"#,
            r#"error: malformed JSON"#,
        ),
        (
            r#"SELECT id FROM u WHERE EXISTS (SELECT 1 FROM p JOIN l ON l.pid = p.id WHERE p.uid = u.id AND l.kind = 2) ORDER BY id"#,
            r#"1; 5"#,
        ),
        (
            r#"SELECT id FROM u WHERE NOT EXISTS (SELECT * FROM p JOIN l ON l.pid = p.id WHERE p.uid = u.id) ORDER BY id"#,
            r#"3; 6"#,
        ),
        (
            r#"SELECT id FROM u WHERE EXISTS (SELECT max(l.id) FROM p JOIN l ON l.pid = p.id WHERE p.uid = u.id) ORDER BY id"#,
            r#"1; 2; 3; 4; 5; 6"#,
        ),
        (
            r#"SELECT id FROM u ORDER BY (SELECT count(*) FROM p JOIN l ON l.pid = p.id WHERE p.uid = u.id) DESC, id"#,
            r#"1; 5; 2; 4; 3; 6"#,
        ),
        (
            r#"SELECT id FROM u WHERE (SELECT count(*) FROM p LEFT JOIN l ON l.pid = p.id WHERE p.uid = u.id) > 1 ORDER BY id"#,
            r#"1; 5"#,
        ),
    ];
    check(&setup, &cases, None);
}

/// A range of the rowid narrows an index lookup further, as each entry ends with the rowid.
#[test]
fn rowid_ranges_after_index_keys_match_sqlite() {
    let setup = [
        r#"CREATE TABLE m(id INTEGER PRIMARY KEY, room INT, who TEXT COLLATE NOCASE, n INT)"#,
        r#"CREATE INDEX m_room ON m(room)"#,
        r#"CREATE INDEX m_who ON m(who DESC, room)"#,
        r#"CREATE UNIQUE INDEX m_n ON m(n)"#,
        r#"CREATE TABLE h(a TEXT, b INT)"#,
        r#"CREATE INDEX h_a ON h(a)"#,
        r#"INSERT INTO m WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM c WHERE i < 60) SELECT i, i % 3, substr('aAbB', i % 4 + 1, 1), i * 2 FROM c"#,
        r#"INSERT INTO m VALUES (-5, 1, 'a', NULL), (9223372036854775807, 1, 'a', NULL), (-9223372036854775808, 1, 'A', NULL)"#,
        r#"INSERT INTO h SELECT CASE WHEN id % 4 THEN 'x' ELSE 'y' END, n FROM m WHERE id BETWEEN 1 AND 40"#,
        r#"CREATE TABLE r(room INT, seen)"#,
        r#"INSERT INTO r VALUES (1, 50), (2, 40.5), (0, '55'), (1, NULL), (2, 'zz'), (NULL, 3), (1, 9223372036854775807)"#,
    ];
    let cases = [
        (
            r#"SELECT id, n FROM m WHERE room = 1 AND id > 50 ORDER BY id"#,
            r#"52,104; 55,110; 58,116; 9223372036854775807,NULL"#,
        ),
        (
            r#"SELECT count(*) FROM m WHERE room = 1 AND id > 50"#,
            r#"4"#,
        ),
        (
            r#"SELECT id, n FROM m WHERE room = 1 AND id >= 49 AND id < 55 ORDER BY id"#,
            r#"49,98; 52,104"#,
        ),
        (
            r#"SELECT count(*) FROM m WHERE room = 1 AND id >= 49 AND id < 55"#,
            r#"2"#,
        ),
        (
            r#"SELECT id, n FROM m WHERE room = 1 AND id > 48.5 ORDER BY id"#,
            r#"49,98; 52,104; 55,110; 58,116; 9223372036854775807,NULL"#,
        ),
        (
            r#"SELECT count(*) FROM m WHERE room = 1 AND id > 48.5"#,
            r#"5"#,
        ),
        (
            r#"SELECT id, n FROM m WHERE room = 1 AND id < 7 ORDER BY id"#,
            r#"-9223372036854775808,NULL; -5,NULL; 1,2; 4,8"#,
        ),
        (
            r#"SELECT count(*) FROM m WHERE room = 1 AND id < 7"#,
            r#"4"#,
        ),
        (
            r#"SELECT id, n FROM m WHERE room = 1 AND id > '52' ORDER BY id"#,
            r#"55,110; 58,116; 9223372036854775807,NULL"#,
        ),
        (
            r#"SELECT count(*) FROM m WHERE room = 1 AND id > '52'"#,
            r#"3"#,
        ),
        (
            r#"SELECT id, n FROM m WHERE room = 1 AND id > 'zz' ORDER BY id"#,
            r#""#,
        ),
        (
            r#"SELECT count(*) FROM m WHERE room = 1 AND id > 'zz'"#,
            r#"0"#,
        ),
        (
            r#"SELECT id, n FROM m WHERE room = 1 AND id < 'zz' AND id > 56 ORDER BY id"#,
            r#"58,116; 9223372036854775807,NULL"#,
        ),
        (
            r#"SELECT count(*) FROM m WHERE room = 1 AND id < 'zz' AND id > 56"#,
            r#"2"#,
        ),
        (
            r#"SELECT id, n FROM m WHERE room = 1 AND id > NULL ORDER BY id"#,
            r#""#,
        ),
        (
            r#"SELECT count(*) FROM m WHERE room = 1 AND id > NULL"#,
            r#"0"#,
        ),
        (
            r#"SELECT id, n FROM m WHERE room = 1 AND id BETWEEN 10 AND 20 ORDER BY id"#,
            r#"10,20; 13,26; 16,32; 19,38"#,
        ),
        (
            r#"SELECT count(*) FROM m WHERE room = 1 AND id BETWEEN 10 AND 20"#,
            r#"4"#,
        ),
        (
            r#"SELECT id, n FROM m WHERE room = 1 AND 10 >= id ORDER BY id"#,
            r#"-9223372036854775808,NULL; -5,NULL; 1,2; 4,8; 7,14; 10,20"#,
        ),
        (
            r#"SELECT count(*) FROM m WHERE room = 1 AND 10 >= id"#,
            r#"6"#,
        ),
        (
            r#"SELECT id, n FROM m WHERE room = 1 AND id > 9223372036854775806 ORDER BY id"#,
            r#"9223372036854775807,NULL"#,
        ),
        (
            r#"SELECT count(*) FROM m WHERE room = 1 AND id > 9223372036854775806"#,
            r#"1"#,
        ),
        (
            r#"SELECT id, n FROM m WHERE room = 1 AND id >= -9223372036854775808 AND id < 0 ORDER BY id"#,
            r#"-9223372036854775808,NULL; -5,NULL"#,
        ),
        (
            r#"SELECT count(*) FROM m WHERE room = 1 AND id >= -9223372036854775808 AND id < 0"#,
            r#"2"#,
        ),
        (
            r#"SELECT id, n FROM m WHERE room = 1 AND id > 1e30 ORDER BY id"#,
            r#""#,
        ),
        (
            r#"SELECT count(*) FROM m WHERE room = 1 AND id > 1e30"#,
            r#"0"#,
        ),
        (
            r#"SELECT id, n FROM m WHERE room = 1 AND id < -1e30 ORDER BY id"#,
            r#""#,
        ),
        (
            r#"SELECT count(*) FROM m WHERE room = 1 AND id < -1e30"#,
            r#"0"#,
        ),
        (
            r#"SELECT id, n FROM m WHERE room = 1 AND id > 20 AND id < 10 ORDER BY id"#,
            r#""#,
        ),
        (
            r#"SELECT count(*) FROM m WHERE room = 1 AND id > 20 AND id < 10"#,
            r#"0"#,
        ),
        (
            r#"SELECT id, n FROM m WHERE room = 1 AND id > 30 AND n < 80 ORDER BY id"#,
            r#"31,62; 34,68; 37,74"#,
        ),
        (
            r#"SELECT count(*) FROM m WHERE room = 1 AND id > 30 AND n < 80"#,
            r#"3"#,
        ),
        (
            r#"SELECT id FROM m WHERE room = 1 AND id < 40 ORDER BY id DESC LIMIT 4"#,
            r#"37; 34; 31; 28"#,
        ),
        (
            r#"SELECT id FROM m WHERE room = 1 AND id < 40 ORDER BY id DESC LIMIT 4 OFFSET 3"#,
            r#"28; 25; 22; 19"#,
        ),
        (
            r#"SELECT id FROM m WHERE who = 'A' AND room = 1 AND rowid > 20 ORDER BY id"#,
            r#"25; 28; 37; 40; 49; 52; 9223372036854775807"#,
        ),
        (
            r#"SELECT id FROM m WHERE who = 'A' AND id > 40 ORDER BY id"#,
            r#"41; 44; 45; 48; 49; 52; 53; 56; 57; 60; 9223372036854775807"#,
        ),
        (r#"SELECT id FROM m WHERE n = 40 AND id > 20"#, r#""#),
        (r#"SELECT id FROM m WHERE n = 40 AND id >= 20"#, r#"20"#),
        (
            r#"SELECT max(id), min(id) FROM m WHERE room = 2 AND id < 33"#,
            r#"32,2"#,
        ),
        (
            r#"SELECT rowid, b FROM h WHERE a = 'y' AND rowid > 20 ORDER BY rowid"#,
            r#"24,48; 28,56; 32,64; 36,72; 40,80"#,
        ),
        (
            r#"SELECT rowid FROM h WHERE a = 'y' AND oid <= 12 ORDER BY _rowid_ DESC"#,
            r#"12; 8; 4"#,
        ),
        (
            r#"SELECT count(*) FROM h WHERE a = 'x' AND rowid > 37"#,
            r#"2"#,
        ),
        (
            r#"SELECT r.rowid, (SELECT count(*) FROM m WHERE m.room = r.room AND m.id > r.seen) FROM r ORDER BY 1"#,
            r#"1,4; 2,7; 3,2; 4,0; 5,0; 6,0; 7,0"#,
        ),
        (
            r#"SELECT r.rowid, (SELECT id FROM m WHERE m.room = r.room AND m.id < r.seen ORDER BY id DESC LIMIT 1) FROM r ORDER BY 1"#,
            r#"1,49; 2,38; 3,54; 4,NULL; 5,59; 6,NULL; 7,58"#,
        ),
        (
            r#"SELECT r.rowid, (SELECT max(id) FROM m WHERE m.room = r.room AND m.id < r.seen) FROM r ORDER BY 1"#,
            r#"1,49; 2,38; 3,54; 4,NULL; 5,59; 6,NULL; 7,58"#,
        ),
        (
            r#"SELECT r.rowid FROM r WHERE EXISTS (SELECT 1 FROM m WHERE m.room = r.room AND m.id > r.seen) ORDER BY 1"#,
            r#"1; 2; 3"#,
        ),
        (
            r#"SELECT r.rowid, m.id FROM r JOIN m ON m.room = r.room AND m.id > r.seen ORDER BY 1, 2"#,
            r#"1,52; 1,55; 1,58; 1,9223372036854775807; 2,41; 2,44; 2,47; 2,50; 2,53; 2,56; 2,59; 3,57; 3,60"#,
        ),
        (
            r#"SELECT r.rowid, m.id FROM r LEFT JOIN m ON m.room = r.room AND m.id > r.seen ORDER BY 1, 2"#,
            r#"1,52; 1,55; 1,58; 1,9223372036854775807; 2,41; 2,44; 2,47; 2,50; 2,53; 2,56; 2,59; 3,57; 3,60; 4,NULL; 5,NULL; 6,NULL; 7,NULL"#,
        ),
        (
            r#"SELECT id FROM m WHERE (room = 1 AND id > 55) OR (room = 2 AND id < 6 AND id > 0) ORDER BY id"#,
            r#"2; 5; 58; 9223372036854775807"#,
        ),
        (
            r#"DELETE FROM m WHERE room = 1 AND id > 50 AND id < 100"#,
            r#""#,
        ),
        (
            r#"UPDATE m SET n = n + 1000 WHERE room = 2 AND id <= 8"#,
            r#""#,
        ),
        (
            r#"SELECT id, n FROM m WHERE id > 45 OR n > 900 ORDER BY id"#,
            r#"46,92; 47,94; 48,96; 49,98; 50,100; 51,102; 52,104; 53,106; 54,108; 55,110; 56,112; 57,114; 58,116; 59,118; 60,120; 9223372036854775807,NULL"#,
        ),
    ];
    check(&setup, &cases, None);
}

/// Bounds on the rowid that are fractions, out of range, text or blobs.
#[test]
fn rowid_bounds_that_are_no_integers_match_sqlite() {
    let setup = [
        r#"CREATE TABLE n(id INTEGER PRIMARY KEY, x)"#,
        r#"INSERT INTO n VALUES (-9223372036854775808, 'min'), (-2, 'a'), (-1, 'b'), (0, 'c'), (1, 'd'), (2, 'e'), (3, 'f'), (9223372036854775807, 'max')"#,
        r#"CREATE TABLE b(v)"#,
        r#"INSERT INTO b VALUES (1.5), (-1.5), (2.0), ('2'), ('2.5'), ('x'), (x'32'), (NULL), (1e300), (-1e300), (9223372036854775807), (9223372036854775808.0), (-9223372036854775808.0), (-0.0)"#,
    ];
    let cases = [
        (
            r#"SELECT id FROM n WHERE id < 1.5 ORDER BY id"#,
            r#"-9223372036854775808; -2; -1; 0; 1"#,
        ),
        (
            r#"SELECT id FROM n WHERE id <= 1.5 ORDER BY id"#,
            r#"-9223372036854775808; -2; -1; 0; 1"#,
        ),
        (
            r#"SELECT id FROM n WHERE id > 1.5 ORDER BY id"#,
            r#"2; 3; 9223372036854775807"#,
        ),
        (
            r#"SELECT id FROM n WHERE id >= 1.5 ORDER BY id"#,
            r#"2; 3; 9223372036854775807"#,
        ),
        (
            r#"SELECT id FROM n WHERE id < -1.5 ORDER BY id"#,
            r#"-9223372036854775808; -2"#,
        ),
        (
            r#"SELECT id FROM n WHERE id <= -1.5 ORDER BY id"#,
            r#"-9223372036854775808; -2"#,
        ),
        (
            r#"SELECT id FROM n WHERE id > -1.5 ORDER BY id"#,
            r#"-1; 0; 1; 2; 3; 9223372036854775807"#,
        ),
        (
            r#"SELECT id FROM n WHERE id >= -1.5 ORDER BY id"#,
            r#"-1; 0; 1; 2; 3; 9223372036854775807"#,
        ),
        (
            r#"SELECT id FROM n WHERE id < 2.0 ORDER BY id"#,
            r#"-9223372036854775808; -2; -1; 0; 1"#,
        ),
        (
            r#"SELECT id FROM n WHERE id <= 2.0 ORDER BY id"#,
            r#"-9223372036854775808; -2; -1; 0; 1; 2"#,
        ),
        (
            r#"SELECT id FROM n WHERE id > 2.0 ORDER BY id"#,
            r#"3; 9223372036854775807"#,
        ),
        (
            r#"SELECT id FROM n WHERE id >= 2.0 ORDER BY id"#,
            r#"2; 3; 9223372036854775807"#,
        ),
        (
            r#"SELECT id FROM n WHERE id < '2.5' ORDER BY id"#,
            r#"-9223372036854775808; -2; -1; 0; 1; 2"#,
        ),
        (
            r#"SELECT id FROM n WHERE id <= '2.5' ORDER BY id"#,
            r#"-9223372036854775808; -2; -1; 0; 1; 2"#,
        ),
        (
            r#"SELECT id FROM n WHERE id > '2.5' ORDER BY id"#,
            r#"3; 9223372036854775807"#,
        ),
        (
            r#"SELECT id FROM n WHERE id >= '2.5' ORDER BY id"#,
            r#"3; 9223372036854775807"#,
        ),
        (
            r#"SELECT id FROM n WHERE id < ' 2 ' ORDER BY id"#,
            r#"-9223372036854775808; -2; -1; 0; 1"#,
        ),
        (
            r#"SELECT id FROM n WHERE id <= ' 2 ' ORDER BY id"#,
            r#"-9223372036854775808; -2; -1; 0; 1; 2"#,
        ),
        (
            r#"SELECT id FROM n WHERE id > ' 2 ' ORDER BY id"#,
            r#"3; 9223372036854775807"#,
        ),
        (
            r#"SELECT id FROM n WHERE id >= ' 2 ' ORDER BY id"#,
            r#"2; 3; 9223372036854775807"#,
        ),
        (
            r#"SELECT id FROM n WHERE id < 'x' ORDER BY id"#,
            r#"-9223372036854775808; -2; -1; 0; 1; 2; 3; 9223372036854775807"#,
        ),
        (
            r#"SELECT id FROM n WHERE id <= 'x' ORDER BY id"#,
            r#"-9223372036854775808; -2; -1; 0; 1; 2; 3; 9223372036854775807"#,
        ),
        (r#"SELECT id FROM n WHERE id > 'x' ORDER BY id"#, r#""#),
        (r#"SELECT id FROM n WHERE id >= 'x' ORDER BY id"#, r#""#),
        (
            r#"SELECT id FROM n WHERE id < x'32' ORDER BY id"#,
            r#"-9223372036854775808; -2; -1; 0; 1; 2; 3; 9223372036854775807"#,
        ),
        (
            r#"SELECT id FROM n WHERE id <= x'32' ORDER BY id"#,
            r#"-9223372036854775808; -2; -1; 0; 1; 2; 3; 9223372036854775807"#,
        ),
        (r#"SELECT id FROM n WHERE id > x'32' ORDER BY id"#, r#""#),
        (r#"SELECT id FROM n WHERE id >= x'32' ORDER BY id"#, r#""#),
        (r#"SELECT id FROM n WHERE id < NULL ORDER BY id"#, r#""#),
        (r#"SELECT id FROM n WHERE id <= NULL ORDER BY id"#, r#""#),
        (r#"SELECT id FROM n WHERE id > NULL ORDER BY id"#, r#""#),
        (r#"SELECT id FROM n WHERE id >= NULL ORDER BY id"#, r#""#),
        (
            r#"SELECT id FROM n WHERE id < 1e300 ORDER BY id"#,
            r#"-9223372036854775808; -2; -1; 0; 1; 2; 3; 9223372036854775807"#,
        ),
        (
            r#"SELECT id FROM n WHERE id <= 1e300 ORDER BY id"#,
            r#"-9223372036854775808; -2; -1; 0; 1; 2; 3; 9223372036854775807"#,
        ),
        (r#"SELECT id FROM n WHERE id > 1e300 ORDER BY id"#, r#""#),
        (r#"SELECT id FROM n WHERE id >= 1e300 ORDER BY id"#, r#""#),
        (r#"SELECT id FROM n WHERE id < -1e300 ORDER BY id"#, r#""#),
        (r#"SELECT id FROM n WHERE id <= -1e300 ORDER BY id"#, r#""#),
        (
            r#"SELECT id FROM n WHERE id > -1e300 ORDER BY id"#,
            r#"-9223372036854775808; -2; -1; 0; 1; 2; 3; 9223372036854775807"#,
        ),
        (
            r#"SELECT id FROM n WHERE id >= -1e300 ORDER BY id"#,
            r#"-9223372036854775808; -2; -1; 0; 1; 2; 3; 9223372036854775807"#,
        ),
        (
            r#"SELECT id FROM n WHERE id < 9223372036854775808.0 ORDER BY id"#,
            r#"-9223372036854775808; -2; -1; 0; 1; 2; 3; 9223372036854775807"#,
        ),
        (
            r#"SELECT id FROM n WHERE id <= 9223372036854775808.0 ORDER BY id"#,
            r#"-9223372036854775808; -2; -1; 0; 1; 2; 3; 9223372036854775807"#,
        ),
        (
            r#"SELECT id FROM n WHERE id > 9223372036854775808.0 ORDER BY id"#,
            r#""#,
        ),
        (
            r#"SELECT id FROM n WHERE id >= 9223372036854775808.0 ORDER BY id"#,
            r#""#,
        ),
        (
            r#"SELECT id FROM n WHERE id < -9223372036854775808.0 ORDER BY id"#,
            r#""#,
        ),
        (
            r#"SELECT id FROM n WHERE id <= -9223372036854775808.0 ORDER BY id"#,
            r#"-9223372036854775808"#,
        ),
        (
            r#"SELECT id FROM n WHERE id > -9223372036854775808.0 ORDER BY id"#,
            r#"-2; -1; 0; 1; 2; 3; 9223372036854775807"#,
        ),
        (
            r#"SELECT id FROM n WHERE id >= -9223372036854775808.0 ORDER BY id"#,
            r#"-9223372036854775808; -2; -1; 0; 1; 2; 3; 9223372036854775807"#,
        ),
        (
            r#"SELECT id FROM n WHERE id < 9223372036854775807 ORDER BY id"#,
            r#"-9223372036854775808; -2; -1; 0; 1; 2; 3"#,
        ),
        (
            r#"SELECT id FROM n WHERE id <= 9223372036854775807 ORDER BY id"#,
            r#"-9223372036854775808; -2; -1; 0; 1; 2; 3; 9223372036854775807"#,
        ),
        (
            r#"SELECT id FROM n WHERE id > 9223372036854775807 ORDER BY id"#,
            r#""#,
        ),
        (
            r#"SELECT id FROM n WHERE id >= 9223372036854775807 ORDER BY id"#,
            r#"9223372036854775807"#,
        ),
        (
            r#"SELECT id FROM n WHERE id < -0.0 ORDER BY id"#,
            r#"-9223372036854775808; -2; -1"#,
        ),
        (
            r#"SELECT id FROM n WHERE id <= -0.0 ORDER BY id"#,
            r#"-9223372036854775808; -2; -1; 0"#,
        ),
        (
            r#"SELECT id FROM n WHERE id > -0.0 ORDER BY id"#,
            r#"1; 2; 3; 9223372036854775807"#,
        ),
        (
            r#"SELECT id FROM n WHERE id >= -0.0 ORDER BY id"#,
            r#"0; 1; 2; 3; 9223372036854775807"#,
        ),
        (
            r#"SELECT b.rowid, (SELECT count(*) FROM n WHERE n.id < b.v) FROM b ORDER BY 1"#,
            r#"1,5; 2,2; 3,5; 4,5; 5,6; 6,8; 7,8; 8,0; 9,8; 10,0; 11,7; 12,8; 13,0; 14,3"#,
        ),
        (
            r#"SELECT b.rowid, (SELECT n.x FROM n WHERE n.id < b.v ORDER BY n.id DESC LIMIT 1) FROM b ORDER BY 1"#,
            r#"1,'d'; 2,'a'; 3,'d'; 4,'d'; 5,'e'; 6,'max'; 7,'max'; 8,NULL; 9,'max'; 10,NULL; 11,'f'; 12,'max'; 13,NULL; 14,'b'"#,
        ),
        (
            r#"SELECT b.rowid, (SELECT count(*) FROM n WHERE n.id <= b.v) FROM b ORDER BY 1"#,
            r#"1,5; 2,2; 3,6; 4,6; 5,6; 6,8; 7,8; 8,0; 9,8; 10,0; 11,8; 12,8; 13,1; 14,4"#,
        ),
        (
            r#"SELECT b.rowid, (SELECT n.x FROM n WHERE n.id <= b.v ORDER BY n.id DESC LIMIT 1) FROM b ORDER BY 1"#,
            r#"1,'d'; 2,'a'; 3,'e'; 4,'e'; 5,'e'; 6,'max'; 7,'max'; 8,NULL; 9,'max'; 10,NULL; 11,'max'; 12,'max'; 13,'min'; 14,'c'"#,
        ),
        (
            r#"SELECT b.rowid, (SELECT count(*) FROM n WHERE n.id > b.v) FROM b ORDER BY 1"#,
            r#"1,3; 2,6; 3,2; 4,2; 5,2; 6,0; 7,0; 8,0; 9,0; 10,8; 11,0; 12,0; 13,7; 14,4"#,
        ),
        (
            r#"SELECT b.rowid, (SELECT n.x FROM n WHERE n.id > b.v ORDER BY n.id DESC LIMIT 1) FROM b ORDER BY 1"#,
            r#"1,'max'; 2,'max'; 3,'max'; 4,'max'; 5,'max'; 6,NULL; 7,NULL; 8,NULL; 9,NULL; 10,'max'; 11,NULL; 12,NULL; 13,'max'; 14,'max'"#,
        ),
        (
            r#"SELECT b.rowid, (SELECT count(*) FROM n WHERE n.id >= b.v) FROM b ORDER BY 1"#,
            r#"1,3; 2,6; 3,3; 4,3; 5,2; 6,0; 7,0; 8,0; 9,0; 10,8; 11,1; 12,0; 13,8; 14,5"#,
        ),
        (
            r#"SELECT b.rowid, (SELECT n.x FROM n WHERE n.id >= b.v ORDER BY n.id DESC LIMIT 1) FROM b ORDER BY 1"#,
            r#"1,'max'; 2,'max'; 3,'max'; 4,'max'; 5,'max'; 6,NULL; 7,NULL; 8,NULL; 9,NULL; 10,'max'; 11,'max'; 12,NULL; 13,'max'; 14,'max'"#,
        ),
        (
            r#"SELECT b.rowid, (SELECT count(*) FROM n WHERE n.id = b.v) FROM b ORDER BY 1"#,
            r#"1,0; 2,0; 3,1; 4,1; 5,0; 6,0; 7,0; 8,0; 9,0; 10,0; 11,1; 12,0; 13,1; 14,1"#,
        ),
        (
            r#"SELECT b.rowid, (SELECT n.x FROM n WHERE n.id = b.v ORDER BY n.id DESC LIMIT 1) FROM b ORDER BY 1"#,
            r#"1,NULL; 2,NULL; 3,'e'; 4,'e'; 5,NULL; 6,NULL; 7,NULL; 8,NULL; 9,NULL; 10,NULL; 11,'max'; 12,NULL; 13,'min'; 14,'c'"#,
        ),
        (
            r#"SELECT count(*), min(id), max(x) FROM n WHERE id BETWEEN -1.5 AND 2.5"#,
            r#"4,-1,'e'"#,
        ),
        (
            r#"SELECT id FROM n WHERE id > 0.5 AND id < 2.5 ORDER BY id DESC"#,
            r#"2; 1"#,
        ),
        (
            r#"SELECT id FROM n WHERE id > -1.5 ORDER BY id LIMIT 2 OFFSET 1"#,
            r#"0; 1"#,
        ),
        (
            r#"UPDATE n SET x = 'new' WHERE id > 1.5 AND id < 1e10"#,
            r#""#,
        ),
        (r#"DELETE FROM n WHERE id < -1.5"#, r#""#),
        (
            r#"SELECT id, x FROM n ORDER BY id"#,
            r#"-9223372036854775808,'min'; -2,'a'; -1,'b'; 0,'c'; 1,'d'; 2,'e'; 3,'f'; 9223372036854775807,'max'"#,
        ),
    ];
    check(&setup, &cases, None);
}

/// Only the part of a document that a path leads to is built, but all of it is checked.
#[test]
fn json_paths_match_sqlite() {
    let setup = [
        r#"CREATE TABLE d(id INTEGER PRIMARY KEY, j TEXT)"#,
        r#"INSERT INTO d VALUES (1, '{"a":1,"b":[10,20,{"c":"x"}],"a":2,"é":{"k q":[]},"n":1.50}'), (2, ' [ 1 , [2, [3]], {"a" : {"b":null}} , -0.5e1 ] '), (3, '{"a":1,"b":[1,2,}'), (4, '{"a":1} x'), (5, '{"a":{"b":{"c":[true,false,null,"t"]}},"big":4294967296.5}'), (6, '{a:1,''b'':[1,2,],/* c */ c:+1,}'), (7, NULL), (8, '12'), (9, '"s"'), (10, ''), (11, '{"\u0061":5,"a\"b":6,"":7}'), (12, '[[[[]]]]'), (13, '{"a":01}'), (14, '{"a" 1}'), (15, '["a" "b"]'), (16, '{"b":tru}')"#,
    ];
    let cases = [
        (
            r#"SELECT json_extract(j, '$.a') FROM d WHERE id = 1"#,
            r#"1"#,
        ),
        (r#"SELECT j ->> '$.b[1]' FROM d WHERE id = 1"#, r#"20"#),
        (r#"SELECT json_valid(j) FROM d WHERE id = 1"#, r#"1"#),
        (r#"SELECT json_valid(j, 2) FROM d WHERE id = 1"#, r#"1"#),
        (
            r#"SELECT json_type(j, '$[1]') FROM d WHERE id = 1"#,
            r#"NULL"#,
        ),
        (
            r#"SELECT json_extract(j, '$.a') FROM d WHERE id = 2"#,
            r#"NULL"#,
        ),
        (r#"SELECT j ->> '$.b[1]' FROM d WHERE id = 2"#, r#"NULL"#),
        (r#"SELECT json_valid(j) FROM d WHERE id = 2"#, r#"1"#),
        (r#"SELECT json_valid(j, 2) FROM d WHERE id = 2"#, r#"1"#),
        (
            r#"SELECT json_type(j, '$[1]') FROM d WHERE id = 2"#,
            r#"'array'"#,
        ),
        (
            r#"SELECT json_extract(j, '$.a') FROM d WHERE id = 3"#,
            r#"error: malformed JSON"#,
        ),
        (
            r#"SELECT j ->> '$.b[1]' FROM d WHERE id = 3"#,
            r#"error: malformed JSON"#,
        ),
        (r#"SELECT json_valid(j) FROM d WHERE id = 3"#, r#"0"#),
        (r#"SELECT json_valid(j, 2) FROM d WHERE id = 3"#, r#"0"#),
        (
            r#"SELECT json_type(j, '$[1]') FROM d WHERE id = 3"#,
            r#"error: malformed JSON"#,
        ),
        (
            r#"SELECT json_extract(j, '$.a') FROM d WHERE id = 4"#,
            r#"error: malformed JSON"#,
        ),
        (
            r#"SELECT j ->> '$.b[1]' FROM d WHERE id = 4"#,
            r#"error: malformed JSON"#,
        ),
        (r#"SELECT json_valid(j) FROM d WHERE id = 4"#, r#"0"#),
        (r#"SELECT json_valid(j, 2) FROM d WHERE id = 4"#, r#"0"#),
        (
            r#"SELECT json_type(j, '$[1]') FROM d WHERE id = 4"#,
            r#"error: malformed JSON"#,
        ),
        (
            r#"SELECT json_extract(j, '$.a') FROM d WHERE id = 5"#,
            r#"'{"b":{"c":[true,false,null,"t"]}}'"#,
        ),
        (r#"SELECT j ->> '$.b[1]' FROM d WHERE id = 5"#, r#"NULL"#),
        (r#"SELECT json_valid(j) FROM d WHERE id = 5"#, r#"1"#),
        (r#"SELECT json_valid(j, 2) FROM d WHERE id = 5"#, r#"1"#),
        (
            r#"SELECT json_type(j, '$[1]') FROM d WHERE id = 5"#,
            r#"NULL"#,
        ),
        (
            r#"SELECT json_extract(j, '$.a') FROM d WHERE id = 6"#,
            r#"1"#,
        ),
        (r#"SELECT j ->> '$.b[1]' FROM d WHERE id = 6"#, r#"2"#),
        (r#"SELECT json_valid(j) FROM d WHERE id = 6"#, r#"0"#),
        (r#"SELECT json_valid(j, 2) FROM d WHERE id = 6"#, r#"1"#),
        (
            r#"SELECT json_type(j, '$[1]') FROM d WHERE id = 6"#,
            r#"NULL"#,
        ),
        (
            r#"SELECT json_extract(j, '$.a') FROM d WHERE id = 7"#,
            r#"NULL"#,
        ),
        (r#"SELECT j ->> '$.b[1]' FROM d WHERE id = 7"#, r#"NULL"#),
        (r#"SELECT json_valid(j) FROM d WHERE id = 7"#, r#"NULL"#),
        (r#"SELECT json_valid(j, 2) FROM d WHERE id = 7"#, r#"NULL"#),
        (
            r#"SELECT json_type(j, '$[1]') FROM d WHERE id = 7"#,
            r#"NULL"#,
        ),
        (
            r#"SELECT json_extract(j, '$.a') FROM d WHERE id = 8"#,
            r#"NULL"#,
        ),
        (r#"SELECT j ->> '$.b[1]' FROM d WHERE id = 8"#, r#"NULL"#),
        (r#"SELECT json_valid(j) FROM d WHERE id = 8"#, r#"1"#),
        (r#"SELECT json_valid(j, 2) FROM d WHERE id = 8"#, r#"1"#),
        (
            r#"SELECT json_type(j, '$[1]') FROM d WHERE id = 8"#,
            r#"NULL"#,
        ),
        (
            r#"SELECT json_extract(j, '$.a') FROM d WHERE id = 9"#,
            r#"NULL"#,
        ),
        (r#"SELECT j ->> '$.b[1]' FROM d WHERE id = 9"#, r#"NULL"#),
        (r#"SELECT json_valid(j) FROM d WHERE id = 9"#, r#"1"#),
        (r#"SELECT json_valid(j, 2) FROM d WHERE id = 9"#, r#"1"#),
        (
            r#"SELECT json_type(j, '$[1]') FROM d WHERE id = 9"#,
            r#"NULL"#,
        ),
        (
            r#"SELECT json_extract(j, '$.a') FROM d WHERE id = 10"#,
            r#"error: malformed JSON"#,
        ),
        (
            r#"SELECT j ->> '$.b[1]' FROM d WHERE id = 10"#,
            r#"error: malformed JSON"#,
        ),
        (r#"SELECT json_valid(j) FROM d WHERE id = 10"#, r#"0"#),
        (r#"SELECT json_valid(j, 2) FROM d WHERE id = 10"#, r#"0"#),
        (
            r#"SELECT json_type(j, '$[1]') FROM d WHERE id = 10"#,
            r#"error: malformed JSON"#,
        ),
        (
            r#"SELECT json_extract(j, '$.a') FROM d WHERE id = 11"#,
            r#"5"#,
        ),
        (r#"SELECT j ->> '$.b[1]' FROM d WHERE id = 11"#, r#"NULL"#),
        (r#"SELECT json_valid(j) FROM d WHERE id = 11"#, r#"1"#),
        (r#"SELECT json_valid(j, 2) FROM d WHERE id = 11"#, r#"1"#),
        (
            r#"SELECT json_type(j, '$[1]') FROM d WHERE id = 11"#,
            r#"NULL"#,
        ),
        (
            r#"SELECT json_extract(j, '$.a') FROM d WHERE id = 12"#,
            r#"NULL"#,
        ),
        (r#"SELECT j ->> '$.b[1]' FROM d WHERE id = 12"#, r#"NULL"#),
        (r#"SELECT json_valid(j) FROM d WHERE id = 12"#, r#"1"#),
        (r#"SELECT json_valid(j, 2) FROM d WHERE id = 12"#, r#"1"#),
        (
            r#"SELECT json_type(j, '$[1]') FROM d WHERE id = 12"#,
            r#"NULL"#,
        ),
        (
            r#"SELECT json_extract(j, '$.a') FROM d WHERE id = 13"#,
            r#"error: malformed JSON"#,
        ),
        (
            r#"SELECT j ->> '$.b[1]' FROM d WHERE id = 13"#,
            r#"error: malformed JSON"#,
        ),
        (r#"SELECT json_valid(j) FROM d WHERE id = 13"#, r#"0"#),
        (r#"SELECT json_valid(j, 2) FROM d WHERE id = 13"#, r#"0"#),
        (
            r#"SELECT json_type(j, '$[1]') FROM d WHERE id = 13"#,
            r#"error: malformed JSON"#,
        ),
        (
            r#"SELECT json_extract(j, '$.a') FROM d WHERE id = 14"#,
            r#"error: malformed JSON"#,
        ),
        (
            r#"SELECT j ->> '$.b[1]' FROM d WHERE id = 14"#,
            r#"error: malformed JSON"#,
        ),
        (r#"SELECT json_valid(j) FROM d WHERE id = 14"#, r#"0"#),
        (r#"SELECT json_valid(j, 2) FROM d WHERE id = 14"#, r#"0"#),
        (
            r#"SELECT json_type(j, '$[1]') FROM d WHERE id = 14"#,
            r#"error: malformed JSON"#,
        ),
        (
            r#"SELECT json_extract(j, '$.a') FROM d WHERE id = 15"#,
            r#"error: malformed JSON"#,
        ),
        (
            r#"SELECT j ->> '$.b[1]' FROM d WHERE id = 15"#,
            r#"error: malformed JSON"#,
        ),
        (r#"SELECT json_valid(j) FROM d WHERE id = 15"#, r#"0"#),
        (r#"SELECT json_valid(j, 2) FROM d WHERE id = 15"#, r#"0"#),
        (
            r#"SELECT json_type(j, '$[1]') FROM d WHERE id = 15"#,
            r#"error: malformed JSON"#,
        ),
        (
            r#"SELECT json_extract(j, '$.a') FROM d WHERE id = 16"#,
            r#"error: malformed JSON"#,
        ),
        (
            r#"SELECT j ->> '$.b[1]' FROM d WHERE id = 16"#,
            r#"error: malformed JSON"#,
        ),
        (r#"SELECT json_valid(j) FROM d WHERE id = 16"#, r#"0"#),
        (r#"SELECT json_valid(j, 2) FROM d WHERE id = 16"#, r#"0"#),
        (
            r#"SELECT json_type(j, '$[1]') FROM d WHERE id = 16"#,
            r#"error: malformed JSON"#,
        ),
        (
            r#"SELECT id, json_extract(j, '$'), typeof(j ->> '$'), json_type(j, '$'), json_array_length(j, '$') FROM d WHERE id IN (1, 2, 5, 6, 7, 8, 9, 12) ORDER BY id"#,
            r#"1,'{"a":1,"b":[10,20,{"c":"x"}],"a":2,"é":{"k q":[]},"n":1.50}','text','object',0; 2,'[1,[2,[3]],{"a":{"b":null}},-0.5e1]','text','array',4; 5,'{"a":{"b":{"c":[true,false,null,"t"]}},"big":4294967296.5}','text','object',0; 6,'{"a":1,"b":[1,2],"c":1}','text','object',0; 7,NULL,'null',NULL,NULL; 8,12,'integer','integer',0; 9,'s','text','text',0; 12,'[[[[]]]]','text','array',1"#,
        ),
        (
            r#"SELECT id, j -> '$', json_extract(j, '$', '$.a') FROM d WHERE id IN (1, 2, 5, 6, 7, 8, 9, 11, 12) AND id <> 11 ORDER BY id"#,
            r#"1,'{"a":1,"b":[10,20,{"c":"x"}],"a":2,"é":{"k q":[]},"n":1.50}','[{"a":1,"b":[10,20,{"c":"x"}],"a":2,"é":{"k q":[]},"n":1.50},1]'; 2,'[1,[2,[3]],{"a":{"b":null}},-0.5e1]','[[1,[2,[3]],{"a":{"b":null}},-0.5e1],null]'; 5,'{"a":{"b":{"c":[true,false,null,"t"]}},"big":4294967296.5}','[{"a":{"b":{"c":[true,false,null,"t"]}},"big":4294967296.5},{"b":{"c":[true,false,null,"t"]}}]'; 6,'{"a":1,"b":[1,2],"c":1}','[{"a":1,"b":[1,2],"c":1},1]'; 7,NULL,NULL; 8,'12','[12,null]'; 9,'"s"','["s",null]'; 12,'[[[[]]]]','[[[[[]]]],null]'"#,
        ),
        (
            r#"SELECT id, json_extract(j, '$.a'), typeof(j ->> '$.a'), json_type(j, '$.a'), json_array_length(j, '$.a') FROM d WHERE id IN (1, 2, 5, 6, 7, 8, 9, 11, 12) ORDER BY id"#,
            r#"1,1,'integer','integer',0; 2,NULL,'null',NULL,NULL; 5,'{"b":{"c":[true,false,null,"t"]}}','text','object',0; 6,1,'integer','integer',0; 7,NULL,'null',NULL,NULL; 8,NULL,'null',NULL,NULL; 9,NULL,'null',NULL,NULL; 11,5,'integer','integer',0; 12,NULL,'null',NULL,NULL"#,
        ),
        (
            r#"SELECT id, j -> '$.a', json_extract(j, '$.a', '$.a') FROM d WHERE id IN (1, 2, 5, 6, 7, 8, 9, 11, 12) AND id <> 11 ORDER BY id"#,
            r#"1,'1','[1,1]'; 2,NULL,'[null,null]'; 5,'{"b":{"c":[true,false,null,"t"]}}','[{"b":{"c":[true,false,null,"t"]}},{"b":{"c":[true,false,null,"t"]}}]'; 6,'1','[1,1]'; 7,NULL,NULL; 8,NULL,'[null,null]'; 9,NULL,'[null,null]'; 12,NULL,'[null,null]'"#,
        ),
        (
            r#"SELECT id, json_extract(j, '$.b'), typeof(j ->> '$.b'), json_type(j, '$.b'), json_array_length(j, '$.b') FROM d WHERE id IN (1, 2, 5, 6, 7, 8, 9, 11, 12) ORDER BY id"#,
            r#"1,'[10,20,{"c":"x"}]','text','array',3; 2,NULL,'null',NULL,NULL; 5,NULL,'null',NULL,NULL; 6,'[1,2]','text','array',2; 7,NULL,'null',NULL,NULL; 8,NULL,'null',NULL,NULL; 9,NULL,'null',NULL,NULL; 11,NULL,'null',NULL,NULL; 12,NULL,'null',NULL,NULL"#,
        ),
        (
            r#"SELECT id, j -> '$.b', json_extract(j, '$.b', '$.a') FROM d WHERE id IN (1, 2, 5, 6, 7, 8, 9, 11, 12) AND id <> 11 ORDER BY id"#,
            r#"1,'[10,20,{"c":"x"}]','[[10,20,{"c":"x"}],1]'; 2,NULL,'[null,null]'; 5,NULL,'[null,{"b":{"c":[true,false,null,"t"]}}]'; 6,'[1,2]','[[1,2],1]'; 7,NULL,NULL; 8,NULL,'[null,null]'; 9,NULL,'[null,null]'; 12,NULL,'[null,null]'"#,
        ),
        (
            r#"SELECT id, json_extract(j, '$.b[2].c'), typeof(j ->> '$.b[2].c'), json_type(j, '$.b[2].c'), json_array_length(j, '$.b[2].c') FROM d WHERE id IN (1, 2, 5, 6, 7, 8, 9, 11, 12) ORDER BY id"#,
            r#"1,'x','text','text',0; 2,NULL,'null',NULL,NULL; 5,NULL,'null',NULL,NULL; 6,NULL,'null',NULL,NULL; 7,NULL,'null',NULL,NULL; 8,NULL,'null',NULL,NULL; 9,NULL,'null',NULL,NULL; 11,NULL,'null',NULL,NULL; 12,NULL,'null',NULL,NULL"#,
        ),
        (
            r#"SELECT id, j -> '$.b[2].c', json_extract(j, '$.b[2].c', '$.a') FROM d WHERE id IN (1, 2, 5, 6, 7, 8, 9, 11, 12) AND id <> 11 ORDER BY id"#,
            r#"1,'"x"','["x",1]'; 2,NULL,'[null,null]'; 5,NULL,'[null,{"b":{"c":[true,false,null,"t"]}}]'; 6,NULL,'[null,1]'; 7,NULL,NULL; 8,NULL,'[null,null]'; 9,NULL,'[null,null]'; 12,NULL,'[null,null]'"#,
        ),
        (
            r#"SELECT id, json_extract(j, '$.b[1]'), typeof(j ->> '$.b[1]'), json_type(j, '$.b[1]'), json_array_length(j, '$.b[1]') FROM d WHERE id IN (1, 2, 5, 6, 7, 8, 9, 11, 12) ORDER BY id"#,
            r#"1,20,'integer','integer',0; 2,NULL,'null',NULL,NULL; 5,NULL,'null',NULL,NULL; 6,2,'integer','integer',0; 7,NULL,'null',NULL,NULL; 8,NULL,'null',NULL,NULL; 9,NULL,'null',NULL,NULL; 11,NULL,'null',NULL,NULL; 12,NULL,'null',NULL,NULL"#,
        ),
        (
            r#"SELECT id, j -> '$.b[1]', json_extract(j, '$.b[1]', '$.a') FROM d WHERE id IN (1, 2, 5, 6, 7, 8, 9, 11, 12) AND id <> 11 ORDER BY id"#,
            r#"1,'20','[20,1]'; 2,NULL,'[null,null]'; 5,NULL,'[null,{"b":{"c":[true,false,null,"t"]}}]'; 6,'2','[2,1]'; 7,NULL,NULL; 8,NULL,'[null,null]'; 9,NULL,'[null,null]'; 12,NULL,'[null,null]'"#,
        ),
        (
            r#"SELECT id, json_extract(j, '$[1][1][0]'), typeof(j ->> '$[1][1][0]'), json_type(j, '$[1][1][0]'), json_array_length(j, '$[1][1][0]') FROM d WHERE id IN (1, 2, 5, 6, 7, 8, 9, 11, 12) ORDER BY id"#,
            r#"1,NULL,'null',NULL,NULL; 2,3,'integer','integer',0; 5,NULL,'null',NULL,NULL; 6,NULL,'null',NULL,NULL; 7,NULL,'null',NULL,NULL; 8,NULL,'null',NULL,NULL; 9,NULL,'null',NULL,NULL; 11,NULL,'null',NULL,NULL; 12,NULL,'null',NULL,NULL"#,
        ),
        (
            r#"SELECT id, j -> '$[1][1][0]', json_extract(j, '$[1][1][0]', '$.a') FROM d WHERE id IN (1, 2, 5, 6, 7, 8, 9, 11, 12) AND id <> 11 ORDER BY id"#,
            r#"1,NULL,'[null,1]'; 2,'3','[3,null]'; 5,NULL,'[null,{"b":{"c":[true,false,null,"t"]}}]'; 6,NULL,'[null,1]'; 7,NULL,NULL; 8,NULL,'[null,null]'; 9,NULL,'[null,null]'; 12,NULL,'[null,null]'"#,
        ),
        (
            r#"SELECT id, json_extract(j, '$[2].a.b'), typeof(j ->> '$[2].a.b'), json_type(j, '$[2].a.b'), json_array_length(j, '$[2].a.b') FROM d WHERE id IN (1, 2, 5, 6, 7, 8, 9, 11, 12) ORDER BY id"#,
            r#"1,NULL,'null',NULL,NULL; 2,NULL,'null','null',0; 5,NULL,'null',NULL,NULL; 6,NULL,'null',NULL,NULL; 7,NULL,'null',NULL,NULL; 8,NULL,'null',NULL,NULL; 9,NULL,'null',NULL,NULL; 11,NULL,'null',NULL,NULL; 12,NULL,'null',NULL,NULL"#,
        ),
        (
            r#"SELECT id, j -> '$[2].a.b', json_extract(j, '$[2].a.b', '$.a') FROM d WHERE id IN (1, 2, 5, 6, 7, 8, 9, 11, 12) AND id <> 11 ORDER BY id"#,
            r#"1,NULL,'[null,1]'; 2,'null','[null,null]'; 5,NULL,'[null,{"b":{"c":[true,false,null,"t"]}}]'; 6,NULL,'[null,1]'; 7,NULL,NULL; 8,NULL,'[null,null]'; 9,NULL,'[null,null]'; 12,NULL,'[null,null]'"#,
        ),
        (
            r#"SELECT id, json_extract(j, '$[2].a.b.c'), typeof(j ->> '$[2].a.b.c'), json_type(j, '$[2].a.b.c'), json_array_length(j, '$[2].a.b.c') FROM d WHERE id IN (1, 2, 5, 6, 7, 8, 9, 11, 12) ORDER BY id"#,
            r#"1,NULL,'null',NULL,NULL; 2,NULL,'null',NULL,NULL; 5,NULL,'null',NULL,NULL; 6,NULL,'null',NULL,NULL; 7,NULL,'null',NULL,NULL; 8,NULL,'null',NULL,NULL; 9,NULL,'null',NULL,NULL; 11,NULL,'null',NULL,NULL; 12,NULL,'null',NULL,NULL"#,
        ),
        (
            r#"SELECT id, j -> '$[2].a.b.c', json_extract(j, '$[2].a.b.c', '$.a') FROM d WHERE id IN (1, 2, 5, 6, 7, 8, 9, 11, 12) AND id <> 11 ORDER BY id"#,
            r#"1,NULL,'[null,1]'; 2,NULL,'[null,null]'; 5,NULL,'[null,{"b":{"c":[true,false,null,"t"]}}]'; 6,NULL,'[null,1]'; 7,NULL,NULL; 8,NULL,'[null,null]'; 9,NULL,'[null,null]'; 12,NULL,'[null,null]'"#,
        ),
        (
            r#"SELECT id, json_extract(j, '$.a.b.c[3]'), typeof(j ->> '$.a.b.c[3]'), json_type(j, '$.a.b.c[3]'), json_array_length(j, '$.a.b.c[3]') FROM d WHERE id IN (1, 2, 5, 6, 7, 8, 9, 11, 12) ORDER BY id"#,
            r#"1,NULL,'null',NULL,NULL; 2,NULL,'null',NULL,NULL; 5,'t','text','text',0; 6,NULL,'null',NULL,NULL; 7,NULL,'null',NULL,NULL; 8,NULL,'null',NULL,NULL; 9,NULL,'null',NULL,NULL; 11,NULL,'null',NULL,NULL; 12,NULL,'null',NULL,NULL"#,
        ),
        (
            r#"SELECT id, j -> '$.a.b.c[3]', json_extract(j, '$.a.b.c[3]', '$.a') FROM d WHERE id IN (1, 2, 5, 6, 7, 8, 9, 11, 12) AND id <> 11 ORDER BY id"#,
            r#"1,NULL,'[null,1]'; 2,NULL,'[null,null]'; 5,'"t"','["t",{"b":{"c":[true,false,null,"t"]}}]'; 6,NULL,'[null,1]'; 7,NULL,NULL; 8,NULL,'[null,null]'; 9,NULL,'[null,null]'; 12,NULL,'[null,null]'"#,
        ),
        (
            r#"SELECT id, json_extract(j, '$.é."k q"'), typeof(j ->> '$.é."k q"'), json_type(j, '$.é."k q"'), json_array_length(j, '$.é."k q"') FROM d WHERE id IN (1, 2, 5, 6, 7, 8, 9, 11, 12) ORDER BY id"#,
            r#"1,'[]','text','array',0; 2,NULL,'null',NULL,NULL; 5,NULL,'null',NULL,NULL; 6,NULL,'null',NULL,NULL; 7,NULL,'null',NULL,NULL; 8,NULL,'null',NULL,NULL; 9,NULL,'null',NULL,NULL; 11,NULL,'null',NULL,NULL; 12,NULL,'null',NULL,NULL"#,
        ),
        (
            r#"SELECT id, j -> '$.é."k q"', json_extract(j, '$.é."k q"', '$.a') FROM d WHERE id IN (1, 2, 5, 6, 7, 8, 9, 11, 12) AND id <> 11 ORDER BY id"#,
            r#"1,'[]','[[],1]'; 2,NULL,'[null,null]'; 5,NULL,'[null,{"b":{"c":[true,false,null,"t"]}}]'; 6,NULL,'[null,1]'; 7,NULL,NULL; 8,NULL,'[null,null]'; 9,NULL,'[null,null]'; 12,NULL,'[null,null]'"#,
        ),
        (
            r#"SELECT id, json_extract(j, '$."a\"b"'), typeof(j ->> '$."a\"b"'), json_type(j, '$."a\"b"'), json_array_length(j, '$."a\"b"') FROM d WHERE id IN (1, 2, 5, 6, 7, 8, 9, 11, 12) ORDER BY id"#,
            r#"1,NULL,'null',NULL,NULL; 2,NULL,'null',NULL,NULL; 5,NULL,'null',NULL,NULL; 6,NULL,'null',NULL,NULL; 7,NULL,'null',NULL,NULL; 8,NULL,'null',NULL,NULL; 9,NULL,'null',NULL,NULL; 11,6,'integer','integer',0; 12,NULL,'null',NULL,NULL"#,
        ),
        (
            r#"SELECT id, j -> '$."a\"b"', json_extract(j, '$."a\"b"', '$.a') FROM d WHERE id IN (1, 2, 5, 6, 7, 8, 9, 11, 12) AND id <> 11 ORDER BY id"#,
            r#"1,NULL,'[null,1]'; 2,NULL,'[null,null]'; 5,NULL,'[null,{"b":{"c":[true,false,null,"t"]}}]'; 6,NULL,'[null,1]'; 7,NULL,NULL; 8,NULL,'[null,null]'; 9,NULL,'[null,null]'; 12,NULL,'[null,null]'"#,
        ),
        (
            r#"SELECT id, json_extract(j, '$.""'), typeof(j ->> '$.""'), json_type(j, '$.""'), json_array_length(j, '$.""') FROM d WHERE id IN (1, 2, 5, 6, 7, 8, 9, 11, 12) ORDER BY id"#,
            r#"1,NULL,'null',NULL,NULL; 2,NULL,'null',NULL,NULL; 5,NULL,'null',NULL,NULL; 6,NULL,'null',NULL,NULL; 7,NULL,'null',NULL,NULL; 8,NULL,'null',NULL,NULL; 9,NULL,'null',NULL,NULL; 11,7,'integer','integer',0; 12,NULL,'null',NULL,NULL"#,
        ),
        (
            r#"SELECT id, j -> '$.""', json_extract(j, '$.""', '$.a') FROM d WHERE id IN (1, 2, 5, 6, 7, 8, 9, 11, 12) AND id <> 11 ORDER BY id"#,
            r#"1,NULL,'[null,1]'; 2,NULL,'[null,null]'; 5,NULL,'[null,{"b":{"c":[true,false,null,"t"]}}]'; 6,NULL,'[null,1]'; 7,NULL,NULL; 8,NULL,'[null,null]'; 9,NULL,'[null,null]'; 12,NULL,'[null,null]'"#,
        ),
        (
            r#"SELECT id, json_extract(j, '$[#-1]'), typeof(j ->> '$[#-1]'), json_type(j, '$[#-1]'), json_array_length(j, '$[#-1]') FROM d WHERE id IN (1, 2, 5, 6, 7, 8, 9, 11, 12) ORDER BY id"#,
            r#"1,NULL,'null',NULL,NULL; 2,-5.0,'real','real',0; 5,NULL,'null',NULL,NULL; 6,NULL,'null',NULL,NULL; 7,NULL,'null',NULL,NULL; 8,NULL,'null',NULL,NULL; 9,NULL,'null',NULL,NULL; 11,NULL,'null',NULL,NULL; 12,'[[[]]]','text','array',1"#,
        ),
        (
            r#"SELECT id, j -> '$[#-1]', json_extract(j, '$[#-1]', '$.a') FROM d WHERE id IN (1, 2, 5, 6, 7, 8, 9, 11, 12) AND id <> 11 ORDER BY id"#,
            r#"1,NULL,'[null,1]'; 2,'-0.5e1','[-0.5e1,null]'; 5,NULL,'[null,{"b":{"c":[true,false,null,"t"]}}]'; 6,NULL,'[null,1]'; 7,NULL,NULL; 8,NULL,'[null,null]'; 9,NULL,'[null,null]'; 12,'[[[]]]','[[[[]]],null]'"#,
        ),
        (
            r#"SELECT id, json_extract(j, '$.b[#-2]'), typeof(j ->> '$.b[#-2]'), json_type(j, '$.b[#-2]'), json_array_length(j, '$.b[#-2]') FROM d WHERE id IN (1, 2, 5, 6, 7, 8, 9, 11, 12) ORDER BY id"#,
            r#"1,20,'integer','integer',0; 2,NULL,'null',NULL,NULL; 5,NULL,'null',NULL,NULL; 6,1,'integer','integer',0; 7,NULL,'null',NULL,NULL; 8,NULL,'null',NULL,NULL; 9,NULL,'null',NULL,NULL; 11,NULL,'null',NULL,NULL; 12,NULL,'null',NULL,NULL"#,
        ),
        (
            r#"SELECT id, j -> '$.b[#-2]', json_extract(j, '$.b[#-2]', '$.a') FROM d WHERE id IN (1, 2, 5, 6, 7, 8, 9, 11, 12) AND id <> 11 ORDER BY id"#,
            r#"1,'20','[20,1]'; 2,NULL,'[null,null]'; 5,NULL,'[null,{"b":{"c":[true,false,null,"t"]}}]'; 6,'1','[1,1]'; 7,NULL,NULL; 8,NULL,'[null,null]'; 9,NULL,'[null,null]'; 12,NULL,'[null,null]'"#,
        ),
        (
            r#"SELECT id, json_extract(j, '$[#]'), typeof(j ->> '$[#]'), json_type(j, '$[#]'), json_array_length(j, '$[#]') FROM d WHERE id IN (1, 2, 5, 6, 7, 8, 9, 11, 12) ORDER BY id"#,
            r#"1,NULL,'null',NULL,NULL; 2,NULL,'null',NULL,NULL; 5,NULL,'null',NULL,NULL; 6,NULL,'null',NULL,NULL; 7,NULL,'null',NULL,NULL; 8,NULL,'null',NULL,NULL; 9,NULL,'null',NULL,NULL; 11,NULL,'null',NULL,NULL; 12,NULL,'null',NULL,NULL"#,
        ),
        (
            r#"SELECT id, j -> '$[#]', json_extract(j, '$[#]', '$.a') FROM d WHERE id IN (1, 2, 5, 6, 7, 8, 9, 11, 12) AND id <> 11 ORDER BY id"#,
            r#"1,NULL,'[null,1]'; 2,NULL,'[null,null]'; 5,NULL,'[null,{"b":{"c":[true,false,null,"t"]}}]'; 6,NULL,'[null,1]'; 7,NULL,NULL; 8,NULL,'[null,null]'; 9,NULL,'[null,null]'; 12,NULL,'[null,null]'"#,
        ),
        (
            r#"SELECT id, json_extract(j, '$[9]'), typeof(j ->> '$[9]'), json_type(j, '$[9]'), json_array_length(j, '$[9]') FROM d WHERE id IN (1, 2, 5, 6, 7, 8, 9, 11, 12) ORDER BY id"#,
            r#"1,NULL,'null',NULL,NULL; 2,NULL,'null',NULL,NULL; 5,NULL,'null',NULL,NULL; 6,NULL,'null',NULL,NULL; 7,NULL,'null',NULL,NULL; 8,NULL,'null',NULL,NULL; 9,NULL,'null',NULL,NULL; 11,NULL,'null',NULL,NULL; 12,NULL,'null',NULL,NULL"#,
        ),
        (
            r#"SELECT id, j -> '$[9]', json_extract(j, '$[9]', '$.a') FROM d WHERE id IN (1, 2, 5, 6, 7, 8, 9, 11, 12) AND id <> 11 ORDER BY id"#,
            r#"1,NULL,'[null,1]'; 2,NULL,'[null,null]'; 5,NULL,'[null,{"b":{"c":[true,false,null,"t"]}}]'; 6,NULL,'[null,1]'; 7,NULL,NULL; 8,NULL,'[null,null]'; 9,NULL,'[null,null]'; 12,NULL,'[null,null]'"#,
        ),
        (
            r#"SELECT id, json_extract(j, '$.big'), typeof(j ->> '$.big'), json_type(j, '$.big'), json_array_length(j, '$.big') FROM d WHERE id IN (1, 2, 5, 6, 7, 8, 9, 11, 12) ORDER BY id"#,
            r#"1,NULL,'null',NULL,NULL; 2,NULL,'null',NULL,NULL; 5,4294967296.5,'real','real',0; 6,NULL,'null',NULL,NULL; 7,NULL,'null',NULL,NULL; 8,NULL,'null',NULL,NULL; 9,NULL,'null',NULL,NULL; 11,NULL,'null',NULL,NULL; 12,NULL,'null',NULL,NULL"#,
        ),
        (
            r#"SELECT id, j -> '$.big', json_extract(j, '$.big', '$.a') FROM d WHERE id IN (1, 2, 5, 6, 7, 8, 9, 11, 12) AND id <> 11 ORDER BY id"#,
            r#"1,NULL,'[null,1]'; 2,NULL,'[null,null]'; 5,'4294967296.5','[4294967296.5,{"b":{"c":[true,false,null,"t"]}}]'; 6,NULL,'[null,1]'; 7,NULL,NULL; 8,NULL,'[null,null]'; 9,NULL,'[null,null]'; 12,NULL,'[null,null]'"#,
        ),
        (
            r#"SELECT id, json_extract(j, '$.n'), typeof(j ->> '$.n'), json_type(j, '$.n'), json_array_length(j, '$.n') FROM d WHERE id IN (1, 2, 5, 6, 7, 8, 9, 11, 12) ORDER BY id"#,
            r#"1,1.5,'real','real',0; 2,NULL,'null',NULL,NULL; 5,NULL,'null',NULL,NULL; 6,NULL,'null',NULL,NULL; 7,NULL,'null',NULL,NULL; 8,NULL,'null',NULL,NULL; 9,NULL,'null',NULL,NULL; 11,NULL,'null',NULL,NULL; 12,NULL,'null',NULL,NULL"#,
        ),
        (
            r#"SELECT id, j -> '$.n', json_extract(j, '$.n', '$.a') FROM d WHERE id IN (1, 2, 5, 6, 7, 8, 9, 11, 12) AND id <> 11 ORDER BY id"#,
            r#"1,'1.50','[1.50,1]'; 2,NULL,'[null,null]'; 5,NULL,'[null,{"b":{"c":[true,false,null,"t"]}}]'; 6,NULL,'[null,1]'; 7,NULL,NULL; 8,NULL,'[null,null]'; 9,NULL,'[null,null]'; 12,NULL,'[null,null]'"#,
        ),
        (
            r#"SELECT id, json_extract(j, '$[0][0][0][0]'), typeof(j ->> '$[0][0][0][0]'), json_type(j, '$[0][0][0][0]'), json_array_length(j, '$[0][0][0][0]') FROM d WHERE id IN (1, 2, 5, 6, 7, 8, 9, 11, 12) ORDER BY id"#,
            r#"1,NULL,'null',NULL,NULL; 2,NULL,'null',NULL,NULL; 5,NULL,'null',NULL,NULL; 6,NULL,'null',NULL,NULL; 7,NULL,'null',NULL,NULL; 8,NULL,'null',NULL,NULL; 9,NULL,'null',NULL,NULL; 11,NULL,'null',NULL,NULL; 12,NULL,'null',NULL,NULL"#,
        ),
        (
            r#"SELECT id, j -> '$[0][0][0][0]', json_extract(j, '$[0][0][0][0]', '$.a') FROM d WHERE id IN (1, 2, 5, 6, 7, 8, 9, 11, 12) AND id <> 11 ORDER BY id"#,
            r#"1,NULL,'[null,1]'; 2,NULL,'[null,null]'; 5,NULL,'[null,{"b":{"c":[true,false,null,"t"]}}]'; 6,NULL,'[null,1]'; 7,NULL,NULL; 8,NULL,'[null,null]'; 9,NULL,'[null,null]'; 12,NULL,'[null,null]'"#,
        ),
        (
            r#"SELECT json_extract(j, 'a') FROM d WHERE id = 1"#,
            r#"error: bad JSON path: 'a'"#,
        ),
        (
            r#"SELECT json_extract(j, '$a') FROM d WHERE id = 1"#,
            r#"error: bad JSON path: '$a'"#,
        ),
        (
            r#"SELECT json_extract(j, '$.') FROM d WHERE id = 1"#,
            r#"error: bad JSON path: '$.'"#,
        ),
        (
            r#"SELECT json_extract(j, '$[') FROM d WHERE id = 1"#,
            r#"NULL"#,
        ),
        (
            r#"SELECT json_extract(j, '$[x]') FROM d WHERE id = 1"#,
            r#"NULL"#,
        ),
        (
            r#"SELECT json_extract(j, '$..a') FROM d WHERE id = 1"#,
            r#"error: bad JSON path: '$..a'"#,
        ),
        (
            r#"SELECT json_extract(j, '$.a[') FROM d WHERE id = 1"#,
            r#"NULL"#,
        ),
        (
            r#"SELECT json_extract(j, '$.b[1') FROM d WHERE id = 1"#,
            r#"error: bad JSON path: '$.b[1'"#,
        ),
        (
            r#"SELECT json_extract(j, '$.b[1]x') FROM d WHERE id = 1"#,
            r#"error: bad JSON path: '$.b[1]x'"#,
        ),
        (
            r#"SELECT json_extract(j, '$.a.') FROM d WHERE id = 1"#,
            r#"error: bad JSON path: '$.a.'"#,
        ),
        (
            r#"SELECT json_extract(j, '$.zz[') FROM d WHERE id = 1"#,
            r#"NULL"#,
        ),
        (
            r#"SELECT json_extract(j, '$[#-]') FROM d WHERE id = 1"#,
            r#"NULL"#,
        ),
        (
            r#"SELECT json_extract(j, '$.b[#-]') FROM d WHERE id = 1"#,
            r#"error: bad JSON path: '$.b[#-]'"#,
        ),
        (
            r#"SELECT id, j -> 'a', j ->> 'a' FROM d WHERE id IN (1, 2, 5, 6, 7, 8, 9, 12) ORDER BY id"#,
            r#"1,'1',1; 2,NULL,NULL; 5,'{"b":{"c":[true,false,null,"t"]}}','{"b":{"c":[true,false,null,"t"]}}'; 6,'1',1; 7,NULL,NULL; 8,NULL,NULL; 9,NULL,NULL; 12,NULL,NULL"#,
        ),
        (
            r#"SELECT id, j -> 'b', j ->> 'b' FROM d WHERE id IN (1, 2, 5, 6, 7, 8, 9, 12) ORDER BY id"#,
            r#"1,'[10,20,{"c":"x"}]','[10,20,{"c":"x"}]'; 2,NULL,NULL; 5,NULL,NULL; 6,'[1,2]','[1,2]'; 7,NULL,NULL; 8,NULL,NULL; 9,NULL,NULL; 12,NULL,NULL"#,
        ),
        (
            r#"SELECT id, j -> 'k q', j ->> 'k q' FROM d WHERE id IN (1, 2, 5, 6, 7, 8, 9, 12) ORDER BY id"#,
            r#"1,NULL,NULL; 2,NULL,NULL; 5,NULL,NULL; 6,NULL,NULL; 7,NULL,NULL; 8,NULL,NULL; 9,NULL,NULL; 12,NULL,NULL"#,
        ),
        (
            r#"SELECT id, j -> 1, j ->> 1 FROM d WHERE id IN (1, 2, 5, 6, 7, 8, 9, 12) ORDER BY id"#,
            r#"1,NULL,NULL; 2,'[2,[3]]','[2,[3]]'; 5,NULL,NULL; 6,NULL,NULL; 7,NULL,NULL; 8,NULL,NULL; 9,NULL,NULL; 12,NULL,NULL"#,
        ),
        (
            r#"SELECT id, j -> 0, j ->> 0 FROM d WHERE id IN (1, 2, 5, 6, 7, 8, 9, 12) ORDER BY id"#,
            r#"1,NULL,NULL; 2,'1',1; 5,NULL,NULL; 6,NULL,NULL; 7,NULL,NULL; 8,NULL,NULL; 9,NULL,NULL; 12,'[[[]]]','[[[]]]'"#,
        ),
        (
            r#"SELECT id, j -> -1, j ->> -1 FROM d WHERE id IN (1, 2, 5, 6, 7, 8, 9, 12) ORDER BY id"#,
            r#"1,NULL,NULL; 2,'-0.5e1',-5.0; 5,NULL,NULL; 6,NULL,NULL; 7,NULL,NULL; 8,NULL,NULL; 9,NULL,NULL; 12,'[[[]]]','[[[]]]'"#,
        ),
        (
            r#"SELECT id, j -> '[1]', j ->> '[1]' FROM d WHERE id IN (1, 2, 5, 6, 7, 8, 9, 12) ORDER BY id"#,
            r#"1,NULL,NULL; 2,'[2,[3]]','[2,[3]]'; 5,NULL,NULL; 6,NULL,NULL; 7,NULL,NULL; 8,NULL,NULL; 9,NULL,NULL; 12,NULL,NULL"#,
        ),
        (
            r#"SELECT id, j -> '$.b[0]', j ->> '$.b[0]' FROM d WHERE id IN (1, 2, 5, 6, 7, 8, 9, 12) ORDER BY id"#,
            r#"1,'10',10; 2,NULL,NULL; 5,NULL,NULL; 6,'1',1; 7,NULL,NULL; 8,NULL,NULL; 9,NULL,NULL; 12,NULL,NULL"#,
        ),
        (
            r#"SELECT id, j -> 1.5, j ->> 1.5 FROM d WHERE id IN (1, 2, 5, 6, 7, 8, 9, 12) ORDER BY id"#,
            r#"1,NULL,NULL; 2,NULL,NULL; 5,NULL,NULL; 6,NULL,NULL; 7,NULL,NULL; 8,NULL,NULL; 9,NULL,NULL; 12,NULL,NULL"#,
        ),
        (
            r#"SELECT id, j -> '$x', j ->> '$x' FROM d WHERE id IN (1, 2, 5, 6, 7, 8, 9, 12) ORDER BY id"#,
            r#"error: bad JSON path: '$x'"#,
        ),
        (
            r#"SELECT json_extract(j, NULL) FROM d WHERE id = 3"#,
            r#"error: malformed JSON"#,
        ),
        (
            r#"SELECT json_extract(j, NULL) FROM d WHERE id = 1"#,
            r#"NULL"#,
        ),
        (
            r#"SELECT substr('héllo', 2), substr('héllo', 2, 2), substr('héllo', -3, 2), substr('héllo', NULL), substr('héllo', 1, NULL), substr(NULL, 1), substring(12345, 2, 3)"#,
            r#"'éllo','él','ll',NULL,NULL,NULL,'234'"#,
        ),
        (
            r#"SELECT instr('hello', 'l'), instr('hello', 'z'), instr('hello', ''), instr('aab', 'ab'), instr('héé', 'é'), instr(x'0102', x'02'), instr(12345, 34), instr(NULL, 'a'), instr('a', NULL), instr('aaab', 'aab'), instr('abcabd', 'abd')"#,
            r#"3,0,1,2,2,2,3,NULL,NULL,2,4"#,
        ),
        (
            r#"SELECT id, instr(j, '"b"'), substr(j, 2, 3), replace(j, 'a', 'zz') FROM d WHERE id < 7 ORDER BY id"#,
            r#"1,8,'"a"','{"zz":1,"b":[10,20,{"c":"x"}],"zz":2,"é":{"k q":[]},"n":1.50}'; 2,26,'[ 1',' [ 1 , [2, [3]], {"zz" : {"b":null}} , -0.5e1 ] '; 3,8,'"a"','{"zz":1,"b":[1,2,}'; 4,0,'"a"','{"zz":1} x'; 5,7,'"a"','{"zz":{"b":{"c":[true,fzzlse,null,"t"]}},"big":4294967296.5}'; 6,0,'a:1','{zz:1,'b':[1,2,],/* c */ c:+1,}'"#,
        ),
        (
            r#"SELECT id FROM d WHERE json_valid(j) AND json_extract(j, '$.a') = 1 ORDER BY id"#,
            r#"1"#,
        ),
    ];
    check(&setup, &cases, None);
}

/// Strings are kept as they are spelled, and JSON5 strings are rewritten as JSON.
#[test]
fn json_strings_match_sqlite() {
    let setup = [
        r#"CREATE TABLE s(id INTEGER PRIMARY KEY, j TEXT)"#,
        r#"INSERT INTO s VALUES (1, '"caf\u00e9"')"#,
        r#"INSERT INTO s VALUES (2, '{"\u0061":"\ud83d\ude00","b":["\/","/"]}')"#,
        r#"INSERT INTO s VALUES (3, '"tab	here"')"#,
        r#"INSERT INTO s VALUES (4, '"line
break"')"#,
        r#"INSERT INTO s VALUES (5, '""')"#,
        r#"INSERT INTO s VALUES (6, '"\q"')"#,
        r#"INSERT INTO s VALUES (7, '"\u12"')"#,
        r#"INSERT INTO s VALUES (8, '"\u12g4"')"#,
        r#"INSERT INTO s VALUES (9, '''it"s''')"#,
        r#"INSERT INTO s VALUES (10, '''\''''')"#,
        r#"INSERT INTO s VALUES (11, '"\''"')"#,
        r#"INSERT INTO s VALUES (12, '"\v\0"')"#,
        r#"INSERT INTO s VALUES (13, '"\01"')"#,
        r#"INSERT INTO s VALUES (14, '"\x41"')"#,
        r#"INSERT INTO s VALUES (15, '"\x4"')"#,
        r#"INSERT INTO s VALUES (16, '"a\
b"')"#,
        r#"INSERT INTO s VALUES (17, '"a\' || char(13, 10) || 'b"')"#,
        r#"INSERT INTO s VALUES (18, '"a\ b"')"#,
        r#"INSERT INTO s VALUES (19, '{a\u0062:1}')"#,
        r#"INSERT INTO s VALUES (20, '{$x_1:1,é:2}')"#,
        r#"INSERT INTO s VALUES (21, '{1a:1}')"#,
        r#"INSERT INTO s VALUES (22, '{"a":1}')"#,
        r#"INSERT INTO s VALUES (23, ' [1]　')"#,
        r#"INSERT INTO s VALUES (24, '﻿[1]')"#,
        r#"INSERT INTO s VALUES (25, '// x [1]')"#,
        r#"INSERT INTO s VALUES (26, '[1.,.5,+2,1.e2,-.5,+1.5E3]')"#,
        r#"INSERT INTO s VALUES (27, '[1e]')"#,
        r#"INSERT INTO s VALUES (28, '-')"#,
        r#"INSERT INTO s VALUES (29, '{"a":-}')"#,
        r#"INSERT INTO s VALUES (30, '01')"#,
        r#"INSERT INTO s VALUES (31, '-01')"#,
        r#"INSERT INTO s VALUES (32, '[-Infinity,NaN,0x1F]')"#,
        r#"INSERT INTO s VALUES (33, '"\ud800x"')"#,
        r#"INSERT INTO s VALUES (34, '{"a\"b":1}')"#,
        r#"INSERT INTO s VALUES (35, '[1]')"#,
    ];
    let cases = [
        (
            r#"SELECT id, json_valid(j), json_valid(j, 2) FROM s ORDER BY id"#,
            r#"1,1,1; 2,1,1; 3,0,1; 4,0,1; 5,0,1; 6,0,0; 7,0,0; 8,0,0; 9,0,1; 10,0,1; 11,0,1; 12,0,1; 13,0,0; 14,0,1; 15,0,0; 16,0,1; 17,0,1; 18,0,1; 19,0,1; 20,0,1; 21,0,0; 22,1,1; 23,0,1; 24,0,1; 25,0,1; 26,0,1; 27,0,0; 28,0,0; 29,0,0; 30,0,0; 31,0,0; 32,0,1; 33,1,1; 34,1,1; 35,0,1"#,
        ),
        (r#"SELECT json(j) FROM s WHERE id = 1"#, r#"'"caf\u00e9"'"#),
        (
            r#"SELECT json(j) FROM s WHERE id = 2"#,
            r#"'{"\u0061":"\ud83d\ude00","b":["\/","/"]}'"#,
        ),
        (r#"SELECT json(j) FROM s WHERE id = 3"#, r#"'"tab\there"'"#),
        (
            r#"SELECT json(j) FROM s WHERE id = 4"#,
            r#"'"line\nbreak"'"#,
        ),
        (
            r#"SELECT json(j) FROM s WHERE id = 5"#,
            r#"'"\u0001\u001f"'"#,
        ),
        (
            r#"SELECT json(j) FROM s WHERE id = 6"#,
            r#"error: malformed JSON"#,
        ),
        (
            r#"SELECT json(j) FROM s WHERE id = 7"#,
            r#"error: malformed JSON"#,
        ),
        (
            r#"SELECT json(j) FROM s WHERE id = 8"#,
            r#"error: malformed JSON"#,
        ),
        (r#"SELECT json(j) FROM s WHERE id = 9"#, r#"'"it\"s"'"#),
        (r#"SELECT json(j) FROM s WHERE id = 10"#, r#"'"'"'"#),
        (r#"SELECT json(j) FROM s WHERE id = 11"#, r#"'"'"'"#),
        (
            r#"SELECT json(j) FROM s WHERE id = 12"#,
            r#"'"\u000b\u0000"'"#,
        ),
        (
            r#"SELECT json(j) FROM s WHERE id = 13"#,
            r#"error: malformed JSON"#,
        ),
        (r#"SELECT json(j) FROM s WHERE id = 14"#, r#"'"\u0041"'"#),
        (
            r#"SELECT json(j) FROM s WHERE id = 15"#,
            r#"error: malformed JSON"#,
        ),
        (r#"SELECT json(j) FROM s WHERE id = 16"#, r#"'"ab"'"#),
        (r#"SELECT json(j) FROM s WHERE id = 17"#, r#"'"ab"'"#),
        (r#"SELECT json(j) FROM s WHERE id = 18"#, r#"'"ab"'"#),
        (
            r#"SELECT json(j) FROM s WHERE id = 19"#,
            r#"'{"a\u0062":1}'"#,
        ),
        (
            r#"SELECT json(j) FROM s WHERE id = 20"#,
            r#"'{"$x_1":1,"é":2}'"#,
        ),
        (
            r#"SELECT json(j) FROM s WHERE id = 21"#,
            r#"error: malformed JSON"#,
        ),
        (r#"SELECT json(j) FROM s WHERE id = 22"#, r#"'{"a":1}'"#),
        (r#"SELECT json(j) FROM s WHERE id = 23"#, r#"'[1]'"#),
        (r#"SELECT json(j) FROM s WHERE id = 24"#, r#"'[1]'"#),
        (r#"SELECT json(j) FROM s WHERE id = 25"#, r#"'[1]'"#),
        (
            r#"SELECT json(j) FROM s WHERE id = 26"#,
            r#"'[1.0,0.5,2,1.0e2,-0.5,1.5E3]'"#,
        ),
        (
            r#"SELECT json(j) FROM s WHERE id = 27"#,
            r#"error: malformed JSON"#,
        ),
        (
            r#"SELECT json(j) FROM s WHERE id = 28"#,
            r#"error: malformed JSON"#,
        ),
        (
            r#"SELECT json(j) FROM s WHERE id = 29"#,
            r#"error: malformed JSON"#,
        ),
        (
            r#"SELECT json(j) FROM s WHERE id = 30"#,
            r#"error: malformed JSON"#,
        ),
        (
            r#"SELECT json(j) FROM s WHERE id = 31"#,
            r#"error: malformed JSON"#,
        ),
        (
            r#"SELECT json(j) FROM s WHERE id = 32"#,
            r#"'[-9e999,null,31]'"#,
        ),
        (r#"SELECT json(j) FROM s WHERE id = 33"#, r#"'"\ud800x"'"#),
        (r#"SELECT json(j) FROM s WHERE id = 34"#, r#"'{"a\"b":1}'"#),
        (r#"SELECT json(j) FROM s WHERE id = 35"#, r#"'[1]'"#),
        (
            r#"SELECT id, json_extract(j, '$') FROM s WHERE json_valid(j, 2) AND id <> 33 ORDER BY id"#,
            r#"1,'café'; 2,'{"\u0061":"\ud83d\ude00","b":["\/","/"]}'; 3,'tab	here'; 4,'line
break'; 5,''; 9,'it"s'; 10,'''; 11,'''; 12,' '; 14,'A'; 16,'ab'; 17,'ab'; 18,'ab'; 19,'{"a\u0062":1}'; 20,'{"$x_1":1,"é":2}'; 22,'{"a":1}'; 23,'[1]'; 24,'[1]'; 25,'[1]'; 26,'[1.0,0.5,2,1.0e2,-0.5,1.5E3]'; 32,'[-9e999,null,31]'; 34,'{"a\"b":1}'; 35,'[1]'"#,
        ),
        (
            r#"SELECT id, json_extract(j, '$', '$.a') FROM s WHERE json_valid(j, 2) AND id <> 33 ORDER BY id"#,
            r#"1,'["caf\u00e9",null]'; 2,'[{"\u0061":"\ud83d\ude00","b":["\/","/"]},"\ud83d\ude00"]'; 3,'["tab\there",null]'; 4,'["line\nbreak",null]'; 5,'["\u0001\u001f",null]'; 9,'["it\"s",null]'; 10,'["'",null]'; 11,'["'",null]'; 12,'["\u000b\u0000",null]'; 14,'["\u0041",null]'; 16,'["ab",null]'; 17,'["ab",null]'; 18,'["ab",null]'; 19,'[{"a\u0062":1},null]'; 20,'[{"$x_1":1,"é":2},null]'; 22,'[{"a":1},1]'; 23,'[[1],null]'; 24,'[[1],null]'; 25,'[[1],null]'; 26,'[[1.0,0.5,2,1.0e2,-0.5,1.5E3],null]'; 32,'[[-9e999,null,31],null]'; 34,'[{"a\"b":1},null]'; 35,'[[1],null]'"#,
        ),
        (
            r#"SELECT id, j -> '$.b' FROM s WHERE json_valid(j, 2) AND id <> 33 ORDER BY id"#,
            r#"1,NULL; 2,'["\/","/"]'; 3,NULL; 4,NULL; 5,NULL; 9,NULL; 10,NULL; 11,NULL; 12,NULL; 14,NULL; 16,NULL; 17,NULL; 18,NULL; 19,NULL; 20,NULL; 22,NULL; 23,NULL; 24,NULL; 25,NULL; 26,NULL; 32,NULL; 34,NULL; 35,NULL"#,
        ),
        (
            r#"SELECT id, j ->> '$.a' FROM s WHERE json_valid(j, 2) AND id <> 33 ORDER BY id"#,
            r#"1,NULL; 2,'😀'; 3,NULL; 4,NULL; 5,NULL; 9,NULL; 10,NULL; 11,NULL; 12,NULL; 14,NULL; 16,NULL; 17,NULL; 18,NULL; 19,NULL; 20,NULL; 22,1; 23,NULL; 24,NULL; 25,NULL; 26,NULL; 32,NULL; 34,NULL; 35,NULL"#,
        ),
        (
            r#"SELECT id, json_type(j), json_array_length(j) FROM s WHERE json_valid(j, 2) AND id <> 33 ORDER BY id"#,
            r#"1,'text',0; 2,'object',0; 3,'text',0; 4,'text',0; 5,'text',0; 9,'text',0; 10,'text',0; 11,'text',0; 12,'text',0; 14,'text',0; 16,'text',0; 17,'text',0; 18,'text',0; 19,'object',0; 20,'object',0; 22,'object',0; 23,'array',1; 24,'array',1; 25,'array',1; 26,'array',6; 32,'array',3; 34,'object',0; 35,'array',1"#,
        ),
        (
            r#"SELECT id, json_set(j, '$."\u0061"', '\u0041') FROM s WHERE json_valid(j, 2) AND id <> 33 ORDER BY id"#,
            r#"1,'"caf\u00e9"'; 2,'{"\u0061":"\\u0041","b":["\/","/"]}'; 3,'"tab\there"'; 4,'"line\nbreak"'; 5,'"\u0001\u001f"'; 9,'"it\"s"'; 10,'"'"'; 11,'"'"'; 12,'"\u000b\u0000"'; 14,'"\u0041"'; 16,'"ab"'; 17,'"ab"'; 18,'"ab"'; 19,'{"a\u0062":1,"\u0061":"\\u0041"}'; 20,'{"$x_1":1,"é":2,"\u0061":"\\u0041"}'; 22,'{"a":"\\u0041"}'; 23,'[1]'; 24,'[1]'; 25,'[1]'; 26,'[1.0,0.5,2,1.0e2,-0.5,1.5E3]'; 32,'[-9e999,null,31]'; 34,'{"a\"b":1,"\u0061":"\\u0041"}'; 35,'[1]'"#,
        ),
        (
            r#"SELECT id, json_insert(j, '$[#]', 'x	y') FROM s WHERE json_valid(j, 2) AND id <> 33 ORDER BY id"#,
            r#"1,'"caf\u00e9"'; 2,'{"\u0061":"\ud83d\ude00","b":["\/","/"]}'; 3,'"tab\there"'; 4,'"line\nbreak"'; 5,'"\u0001\u001f"'; 9,'"it\"s"'; 10,'"'"'; 11,'"'"'; 12,'"\u000b\u0000"'; 14,'"\u0041"'; 16,'"ab"'; 17,'"ab"'; 18,'"ab"'; 19,'{"a\u0062":1}'; 20,'{"$x_1":1,"é":2}'; 22,'{"a":1}'; 23,'[1,"x\ty"]'; 24,'[1,"x\ty"]'; 25,'[1,"x\ty"]'; 26,'[1.0,0.5,2,1.0e2,-0.5,1.5E3,"x\ty"]'; 32,'[-9e999,null,31,"x\ty"]'; 34,'{"a\"b":1}'; 35,'[1,"x\ty"]'"#,
        ),
        (
            r#"SELECT id, json_remove(j, '$.b') FROM s WHERE json_valid(j, 2) AND id <> 33 ORDER BY id"#,
            r#"1,'"caf\u00e9"'; 2,'{"\u0061":"\ud83d\ude00"}'; 3,'"tab\there"'; 4,'"line\nbreak"'; 5,'"\u0001\u001f"'; 9,'"it\"s"'; 10,'"'"'; 11,'"'"'; 12,'"\u000b\u0000"'; 14,'"\u0041"'; 16,'"ab"'; 17,'"ab"'; 18,'"ab"'; 19,'{"a\u0062":1}'; 20,'{"$x_1":1,"é":2}'; 22,'{"a":1}'; 23,'[1]'; 24,'[1]'; 25,'[1]'; 26,'[1.0,0.5,2,1.0e2,-0.5,1.5E3]'; 32,'[-9e999,null,31]'; 34,'{"a\"b":1}'; 35,'[1]'"#,
        ),
        (
            r#"SELECT id, json_patch(j, '{"z":"\u0041"}') FROM s WHERE json_valid(j, 2) AND id <> 33 ORDER BY id"#,
            r#"1,'{"z":"\u0041"}'; 2,'{"\u0061":"\ud83d\ude00","b":["\/","/"],"z":"\u0041"}'; 3,'{"z":"\u0041"}'; 4,'{"z":"\u0041"}'; 5,'{"z":"\u0041"}'; 9,'{"z":"\u0041"}'; 10,'{"z":"\u0041"}'; 11,'{"z":"\u0041"}'; 12,'{"z":"\u0041"}'; 14,'{"z":"\u0041"}'; 16,'{"z":"\u0041"}'; 17,'{"z":"\u0041"}'; 18,'{"z":"\u0041"}'; 19,'{"a\u0062":1,"z":"\u0041"}'; 20,'{"$x_1":1,"é":2,"z":"\u0041"}'; 22,'{"a":1,"z":"\u0041"}'; 23,'{"z":"\u0041"}'; 24,'{"z":"\u0041"}'; 25,'{"z":"\u0041"}'; 26,'{"z":"\u0041"}'; 32,'{"z":"\u0041"}'; 34,'{"a\"b":1,"z":"\u0041"}'; 35,'{"z":"\u0041"}'"#,
        ),
        (
            r#"SELECT id, json_pretty(j) FROM s WHERE json_valid(j, 2) AND id <> 33 ORDER BY id"#,
            r#"1,'"caf\u00e9"'; 2,'{
    "\u0061": "\ud83d\ude00",
    "b": [
        "\/",
        "/"
    ]
}'; 3,'"tab\there"'; 4,'"line\nbreak"'; 5,'"\u0001\u001f"'; 9,'"it\"s"'; 10,'"'"'; 11,'"'"'; 12,'"\u000b\u0000"'; 14,'"\u0041"'; 16,'"ab"'; 17,'"ab"'; 18,'"ab"'; 19,'{
    "a\u0062": 1
}'; 20,'{
    "$x_1": 1,
    "é": 2
}'; 22,'{
    "a": 1
}'; 23,'[
    1
]'; 24,'[
    1
]'; 25,'[
    1
]'; 26,'[
    1.0,
    0.5,
    2,
    1.0e2,
    -0.5,
    1.5E3
]'; 32,'[
    -9e999,
    null,
    31
]'; 34,'{
    "a\"b": 1
}'; 35,'[
    1
]'"#,
        ),
        (
            r#"SELECT id, json_quote(json(j)) FROM s WHERE json_valid(j, 2) AND id <> 33 ORDER BY id"#,
            r#"1,'"caf\u00e9"'; 2,'{"\u0061":"\ud83d\ude00","b":["\/","/"]}'; 3,'"tab\there"'; 4,'"line\nbreak"'; 5,'"\u0001\u001f"'; 9,'"it\"s"'; 10,'"'"'; 11,'"'"'; 12,'"\u000b\u0000"'; 14,'"\u0041"'; 16,'"ab"'; 17,'"ab"'; 18,'"ab"'; 19,'{"a\u0062":1}'; 20,'{"$x_1":1,"é":2}'; 22,'{"a":1}'; 23,'[1]'; 24,'[1]'; 25,'[1]'; 26,'[1.0,0.5,2,1.0e2,-0.5,1.5E3]'; 32,'[-9e999,null,31]'; 34,'{"a\"b":1}'; 35,'[1]'"#,
        ),
        (
            r#"SELECT id, json_array(j, json(j)) FROM s WHERE json_valid(j, 2) AND id <> 33 ORDER BY id"#,
            r#"1,'["\"caf\\u00e9\"","caf\u00e9"]'; 2,'["{\"\\u0061\":\"\\ud83d\\ude00\",\"b\":[\"\\/\",\"/\"]}",{"\u0061":"\ud83d\ude00","b":["\/","/"]}]'; 3,'["\"tab\there\"","tab\there"]'; 4,'["\"line\nbreak\"","line\nbreak"]'; 5,'["\"\u0001\u001f\"","\u0001\u001f"]'; 9,'["'it\"s'","it\"s"]'; 10,'["'\\''","'"]'; 11,'["\"\\'\"","'"]'; 12,'["\"\\v\\0\"","\u000b\u0000"]'; 14,'["\"\\x41\"","\u0041"]'; 16,'["\"a\\\nb\"","ab"]'; 17,'["\"a\\\r\nb\"","ab"]'; 18,'["\"a\\ b\"","ab"]'; 19,'["{a\\u0062:1}",{"a\u0062":1}]'; 20,'["{$x_1:1,é:2}",{"$x_1":1,"é":2}]'; 22,'["{\"a\":1}",{"a":1}]'; 23,'[" [1]　",[1]]'; 24,'["﻿[1]",[1]]'; 25,'["// x [1]",[1]]'; 26,'["[1.,.5,+2,1.e2,-.5,+1.5E3]",[1.0,0.5,2,1.0e2,-0.5,1.5E3]]'; 32,'["[-Infinity,NaN,0x1F]",[-9e999,null,31]]'; 34,'["{\"a\\\"b\":1}",{"a\"b":1}]'; 35,'["[\u000b1\f]",[1]]'"#,
        ),
        (
            r#"SELECT id, json_object('k\', json(j)) FROM s WHERE json_valid(j, 2) AND id <> 33 ORDER BY id"#,
            r#"1,'{"k\\":"caf\u00e9"}'; 2,'{"k\\":{"\u0061":"\ud83d\ude00","b":["\/","/"]}}'; 3,'{"k\\":"tab\there"}'; 4,'{"k\\":"line\nbreak"}'; 5,'{"k\\":"\u0001\u001f"}'; 9,'{"k\\":"it\"s"}'; 10,'{"k\\":"'"}'; 11,'{"k\\":"'"}'; 12,'{"k\\":"\u000b\u0000"}'; 14,'{"k\\":"\u0041"}'; 16,'{"k\\":"ab"}'; 17,'{"k\\":"ab"}'; 18,'{"k\\":"ab"}'; 19,'{"k\\":{"a\u0062":1}}'; 20,'{"k\\":{"$x_1":1,"é":2}}'; 22,'{"k\\":{"a":1}}'; 23,'{"k\\":[1]}'; 24,'{"k\\":[1]}'; 25,'{"k\\":[1]}'; 26,'{"k\\":[1.0,0.5,2,1.0e2,-0.5,1.5E3]}'; 32,'{"k\\":[-9e999,null,31]}'; 34,'{"k\\":{"a\"b":1}}'; 35,'{"k\\":[1]}'"#,
        ),
        (
            r#"SELECT id, json_error_position(j) FROM s WHERE id IN (6, 7, 8, 13, 21, 27, 28, 29, 30, 31) ORDER BY id"#,
            r#"6,3; 7,3; 8,3; 13,3; 21,2; 27,3; 28,1; 29,6; 30,2; 31,2"#,
        ),
        (r#"SELECT '[,]' -> NULL"#, r#"error: malformed JSON"#),
        (r#"SELECT '[1]' -> NULL"#, r#"NULL"#),
        (r#"SELECT '[1]' -> ''"#, r#"error: bad JSON path: ''"#),
        (r#"SELECT '{"":1}' -> ''"#, r#"error: bad JSON path: ''"#),
        (r#"SELECT '{"a b":1,"c":2}' -> 'a b'"#, r#"'1'"#),
        (
            r#"SELECT json_set('{}', '$."\u0061"', 1), json_set('{}', '$.a"b', 1)"#,
            r#"'{"\u0061":1}','{"a\"b":1}'"#,
        ),
        (
            r#"SELECT json_set('{}', '$.a[0].b[#]', 1), json_set('{}', '$.a[1]', 1), json_set('[]', '$[0].x', 1)"#,
            r#"'{"a":[{"b":[1]}]}','{}','[{"x":1}]'"#,
        ),
        (
            r#"SELECT json_set('{"a":1}', '$.b[2]x', 1)"#,
            r#"'{"a":1}'"#,
        ),
        (
            r#"SELECT json_set('{"a":1}', '$.b[0]x', 1)"#,
            r#"error: bad JSON path: '$.b[0]x'"#,
        ),
        (r#"SELECT json_set('{"a":1}', '$.a.b.', 1)"#, r#"'{"a":1}'"#),
        (
            r#"SELECT json_replace('[1,2,3]', '$[#-1]', 9, '$[5]', 1, '$[0]', json('[1]'), '$[0][0]', 7)"#,
            r#"'[[7],2,9]'"#,
        ),
        (
            r#"SELECT json_remove('[1,2,3]', '$[#-1]', '$[0]'), json_remove('{"a":1}', '$', 'bad')"#,
            r#"'[2]',NULL"#,
        ),
        (
            r#"SELECT json_remove('{"a":1}', 'bad')"#,
            r#"error: bad JSON path: 'bad'"#,
        ),
        (
            r#"SELECT json_extract('{"a":1}', 'it''s')"#,
            r#"error: bad JSON path: 'it''s'"#,
        ),
    ];
    check(&setup, &cases, None);
}

/// What json_each() gives for objects and arrays is JSON.
#[test]
fn json_each_values_match_sqlite() {
    let setup = [
        r#"CREATE TABLE t(id INTEGER PRIMARY KEY, j TEXT, k TEXT)"#,
        r#"INSERT INTO t VALUES (1, '[{"a":1},[2],"[3]",4,null,"x"]', 'p'), (2, '{"a":{"b":[1]},"c":"{}","d e":1,"\u0066":2,"0":3,"é":4}', 'q'), (3, NULL, 'r'), (4, '[]', 'p'), (5, '7', 'q'), (6, '{"a":[1,{"b c":[[2]]}],"d":{}}', 's')"#,
    ];
    let cases = [
        (
            r#"SELECT json_group_array(value) FROM json_each((SELECT j FROM t WHERE id = 1))"#,
            r#"'[{"a":1},[2],"[3]",4,null,"x"]'"#,
        ),
        (
            r#"SELECT json_group_array(value) FROM json_each((SELECT j FROM t WHERE id = 1)) WHERE type <> 'object'"#,
            r#"'[[2],"[3]",4,null,"x"]'"#,
        ),
        (
            r#"SELECT id, json_group_array(value) FROM t, json_each(j) GROUP BY id ORDER BY id"#,
            r#"error: ambiguous column name: id"#,
        ),
        (
            r#"SELECT id, json_group_object(key, value) FROM t JOIN json_each(t.j) GROUP BY id ORDER BY id"#,
            r#"error: ambiguous column name: id"#,
        ),
        (
            r#"SELECT json_array(value, atom), json_object('v', value), json_set('{}', '$.v', value), json_quote(value) FROM json_each((SELECT j FROM t WHERE id = 1))"#,
            r#"'["[3]","[3]"]','{"v":"[3]"}','{"v":"[3]"}','"[3]"'; '["x","x"]','{"v":"x"}','{"v":"x"}','"x"'; '[4,4]','{"v":4}','{"v":4}','4'; '[[2],null]','{"v":[2]}','{"v":[2]}','[2]'; '[null,null]','{"v":null}','{"v":null}','null'; '[{"a":1},null]','{"v":{"a":1}}','{"v":{"a":1}}','{"a":1}'"#,
        ),
        (
            r#"SELECT id, (SELECT json_group_array(value) FROM json_each(t.j) WHERE key > 0) FROM t WHERE id IN (1, 3, 4) ORDER BY id"#,
            r#"1,'[[2],"[3]",4,null,"x"]'; 3,'[]'; 4,'[]'"#,
        ),
        (
            r#"SELECT json_group_array(value ORDER BY key DESC) FROM json_each((SELECT j FROM t WHERE id = 1))"#,
            r#"'["x",null,4,"[3]",[2],{"a":1}]'"#,
        ),
        (
            r#"SELECT json_group_array(coalesce(value, 0)), json_group_array(+value), json_group_array(value || '') FROM json_each((SELECT j FROM t WHERE id = 1))"#,
            r#"'[{"a":1},[2],"[3]",4,0,"x"]','[{"a":1},[2],"[3]",4,null,"x"]','["{\"a\":1}","[2]","[3]","4",null,"x"]'"#,
        ),
        (
            r#"SELECT json_group_array(CASE WHEN key < 2 THEN value ELSE key END) FILTER (WHERE key < 3) FROM json_each((SELECT j FROM t WHERE id = 1))"#,
            r#"'[{"a":1},[2],2]'"#,
        ),
        (
            r#"SELECT json_array(max(value)) FROM json_each('[[1],[2]]')"#,
            r#"'[[2]]'"#,
        ),
        (
            r#"SELECT id, key, json_array(value) FROM t LEFT JOIN json_each(t.j) ON type = 'array' ORDER BY id, key"#,
            r#"error: ambiguous column name: id"#,
        ),
        (
            r#"SELECT json_array(a.value, b.value) FROM json_each('[[1],2]') a, json_each('[{},"[]"]') b ORDER BY a.key, b.key"#,
            r#"'[[1],{}]'; '[[1],"[]"]'; '[2,{}]'; '[2,"[]"]'"#,
        ),
        (
            r#"SELECT id, key, value, type, atom, fullkey, path FROM t, json_each(t.j) ORDER BY id, fullkey"#,
            r#"error: ambiguous column name: id"#,
        ),
        (
            r#"SELECT key, value, type, atom, fullkey, path FROM t, json_tree(t.j) WHERE id = 6"#,
            r#"error: ambiguous column name: id"#,
        ),
        (
            r#"SELECT id, fullkey FROM t, json_tree(t.j) WHERE id < 6 ORDER BY id, fullkey"#,
            r#"error: ambiguous column name: id"#,
        ),
        (r#"SELECT count(*) FROM t, json_each(t.j)"#, r#"15"#),
        (
            r#"SELECT id, sum(value), count(atom) FROM t, json_each(t.j) GROUP BY id ORDER BY id"#,
            r#"error: ambiguous column name: id"#,
        ),
        (
            r#"SELECT id FROM t, json_each(t.j) e WHERE e.value = 'x'"#,
            r#"error: ambiguous column name: id"#,
        ),
        (
            r#"SELECT id FROM t WHERE EXISTS (SELECT 1 FROM json_each(t.j) WHERE value = 4) ORDER BY id"#,
            r#"1; 2"#,
        ),
        (
            r#"SELECT id FROM t WHERE 'x' IN (SELECT value FROM json_each(t.j))"#,
            r#"1"#,
        ),
        (
            r#"SELECT k, e.key, f.value FROM t, json_each(t.j) e, json_each(CASE WHEN e.type = 'array' THEN e.value ELSE '[]' END) f ORDER BY id, e.key, f.key"#,
            r#"error: ambiguous column name: id"#,
        ),
        (
            r#"SELECT key, value, fullkey, path FROM json_each('{"a":[5,{"b":2}]}', '$.a')"#,
            r#"0,5,'$.a[0]','$.a'; 1,'{"b":2}','$.a[1]','$.a'"#,
        ),
        (
            r#"SELECT key, value, fullkey, path FROM json_each('{"a":[5,{"b":2}]}', '$.a[#-1].b')"#,
            r#"NULL,2,'$.a[#-1].b','$.a[#-1].b'"#,
        ),
        (
            r#"SELECT value, fullkey FROM json_tree('{"a":[5,{"b":2}]}', '$.a')"#,
            r#"'[5,{"b":2}]','$.a'; '{"b":2}','$.a[1]'; 2,'$.a[1].b'; 5,'$.a[0]'"#,
        ),
        (r#"SELECT count(*) FROM json_each('[1]', '$.a')"#, r#"0"#),
        (r#"SELECT count(*) FROM json_each('[1]', NULL)"#, r#"0"#),
        (
            r#"SELECT count(*) FROM json_each('[1]', 'a')"#,
            r#"error: bad JSON path: 'a'"#,
        ),
        (
            r#"SELECT count(*) FROM json_each('[1', '$')"#,
            r#"error: malformed JSON"#,
        ),
        (
            r#"SELECT count(*) FROM json_each('[1,', '$[0]')"#,
            r#"error: malformed JSON"#,
        ),
        (
            r#"SELECT value FROM t, json_each(t.j) WHERE id = 1 ORDER BY type, key"#,
            r#"error: ambiguous column name: id"#,
        ),
        (
            r#"SELECT * FROM (SELECT key, value FROM json_each('[1,[2]]'))"#,
            r#"0,1; 1,'[2]'"#,
        ),
    ];
    check(&setup, &cases, None);
}

/// `x IN (SELECT ...)` that depends on the row of the enclosing query.
#[test]
fn correlated_in_matches_sqlite() {
    let setup = [
        r#"CREATE TABLE o(id INTEGER PRIMARY KEY, a TEXT, b INT, c TEXT COLLATE NOCASE)"#,
        r#"INSERT INTO o VALUES (1,'1',1,'A'),(2,'b',2,'b'),(3,NULL,3,'B '),(4,'2.0',NULL,'x'),(5,'b ',2,''),(6,'3',3,NULL),(7,'a',7,'1'),(8,'2',1,'a')"#,
        r#"CREATE TABLE i(id INTEGER PRIMARY KEY, k INT, v TEXT, w NUMERIC, r TEXT COLLATE RTRIM)"#,
        r#"INSERT INTO i VALUES (1,1,'1',1,'b'),(2,1,'b','b','b '),(3,2,'b',2,'b '),(4,2,NULL,NULL,'x'),(5,3,'3',3,'3'),(6,3,'3.0',3.5,'a'),(7,1,'a',1,'1'),(8,NULL,'2',2,NULL),(9,2,'a','a','a ')"#,
        r#"CREATE INDEX ik ON i(k)"#,
        r#"CREATE TABLE j(id INTEGER PRIMARY KEY, i INT, n INT)"#,
        r#"INSERT INTO j VALUES (1,1,1),(2,2,2),(3,3,2),(4,5,3),(5,7,NULL),(6,9,1)"#,
        r#"CREATE INDEX ji ON j(i)"#,
    ];
    let cases = [
        (
            r#"SELECT id, a IN (SELECT v FROM i WHERE k=o.b), a NOT IN (SELECT v FROM i WHERE k=o.b) FROM o ORDER BY id"#,
            r#"1,1,0; 2,1,0; 3,NULL,NULL; 4,0,1; 5,NULL,NULL; 6,1,0; 7,0,1; 8,0,1"#,
        ),
        (
            r#"SELECT id, b IN (SELECT v FROM i WHERE k=o.b), b NOT IN (SELECT v FROM i WHERE k=o.b) FROM o ORDER BY id"#,
            r#"1,1,0; 2,NULL,NULL; 3,1,0; 4,0,1; 5,NULL,NULL; 6,1,0; 7,0,1; 8,1,0"#,
        ),
        (
            r#"SELECT id, a IN (SELECT w FROM i WHERE k=o.b), a NOT IN (SELECT w FROM i WHERE k=o.b) FROM o ORDER BY id"#,
            r#"1,1,0; 2,NULL,NULL; 3,NULL,NULL; 4,0,1; 5,NULL,NULL; 6,1,0; 7,0,1; 8,0,1"#,
        ),
        (
            r#"SELECT id, b IN (SELECT w FROM i WHERE k<=o.b), b NOT IN (SELECT w FROM i WHERE k<=o.b) FROM o ORDER BY id"#,
            r#"1,1,0; 2,1,0; 3,1,0; 4,0,1; 5,1,0; 6,1,0; 7,NULL,NULL; 8,1,0"#,
        ),
        (
            r#"SELECT id, c IN (SELECT v FROM i WHERE k=o.b), c NOT IN (SELECT v FROM i WHERE k=o.b) FROM o ORDER BY id"#,
            r#"1,1,0; 2,1,0; 3,0,1; 4,0,1; 5,NULL,NULL; 6,NULL,NULL; 7,0,1; 8,1,0"#,
        ),
        (
            r#"SELECT id, a IN (SELECT r FROM i WHERE k=o.b), a NOT IN (SELECT r FROM i WHERE k=o.b) FROM o ORDER BY id"#,
            r#"1,1,0; 2,0,1; 3,NULL,NULL; 4,0,1; 5,1,0; 6,1,0; 7,0,1; 8,0,1"#,
        ),
        (
            r#"SELECT id, a IN (SELECT DISTINCT r FROM i WHERE k=o.b), a NOT IN (SELECT DISTINCT r FROM i WHERE k=o.b) FROM o ORDER BY id"#,
            r#"1,1,0; 2,0,1; 3,NULL,NULL; 4,0,1; 5,1,0; 6,1,0; 7,0,1; 8,0,1"#,
        ),
        (
            r#"SELECT id, a IN (SELECT DISTINCT v FROM i WHERE k=o.b), a NOT IN (SELECT DISTINCT v FROM i WHERE k=o.b) FROM o ORDER BY id"#,
            r#"1,1,0; 2,1,0; 3,NULL,NULL; 4,0,1; 5,NULL,NULL; 6,1,0; 7,0,1; 8,0,1"#,
        ),
        (
            r#"SELECT id, NULL IN (SELECT v FROM i WHERE k=o.b), NULL NOT IN (SELECT v FROM i WHERE k=o.b) FROM o ORDER BY id"#,
            r#"1,NULL,NULL; 2,NULL,NULL; 3,NULL,NULL; 4,0,1; 5,NULL,NULL; 6,NULL,NULL; 7,0,1; 8,NULL,NULL"#,
        ),
        (
            r#"SELECT id, a IN (SELECT v FROM i WHERE k=o.b AND w>1), a NOT IN (SELECT v FROM i WHERE k=o.b AND w>1) FROM o ORDER BY id"#,
            r#"1,0,1; 2,1,0; 3,NULL,NULL; 4,0,1; 5,0,1; 6,1,0; 7,0,1; 8,0,1"#,
        ),
        (
            r#"SELECT id, (a,b) IN (SELECT v,w FROM i WHERE k=o.b), (a,b) NOT IN (SELECT v,w FROM i WHERE k=o.b) FROM o ORDER BY id"#,
            r#"1,1,0; 2,1,0; 3,NULL,NULL; 4,0,1; 5,NULL,NULL; 6,1,0; 7,0,1; 8,0,1"#,
        ),
        (
            r#"SELECT id, (b,a) IN (SELECT k,v FROM i WHERE k=o.b OR w=o.b), (b,a) NOT IN (SELECT k,v FROM i WHERE k=o.b OR w=o.b) FROM o ORDER BY id"#,
            r#"1,1,0; 2,1,0; 3,NULL,NULL; 4,0,1; 5,NULL,NULL; 6,1,0; 7,0,1; 8,0,1"#,
        ),
        (
            r#"SELECT id, b IN (SELECT count(*) FROM i WHERE k=o.b), b NOT IN (SELECT count(*) FROM i WHERE k=o.b) FROM o ORDER BY id"#,
            r#"1,0,1; 2,0,1; 3,0,1; 4,NULL,NULL; 5,0,1; 6,0,1; 7,0,1; 8,0,1"#,
        ),
        (
            r#"SELECT id, a IN (SELECT max(v) FROM i WHERE k=o.b), a NOT IN (SELECT max(v) FROM i WHERE k=o.b) FROM o ORDER BY id"#,
            r#"1,0,1; 2,1,0; 3,NULL,NULL; 4,NULL,NULL; 5,0,1; 6,0,1; 7,NULL,NULL; 8,0,1"#,
        ),
        (
            r#"SELECT id, b IN (SELECT o.id FROM i WHERE k=o.b), b NOT IN (SELECT o.id FROM i WHERE k=o.b) FROM o ORDER BY id"#,
            r#"1,1,0; 2,1,0; 3,1,0; 4,0,1; 5,0,1; 6,0,1; 7,0,1; 8,0,1"#,
        ),
        (
            r#"SELECT id, b IN (SELECT j.n FROM i JOIN j ON j.i=i.id WHERE i.k=o.b), b NOT IN (SELECT j.n FROM i JOIN j ON j.i=i.id WHERE i.k=o.b) FROM o ORDER BY id"#,
            r#"1,1,0; 2,1,0; 3,1,0; 4,0,1; 5,1,0; 6,1,0; 7,0,1; 8,1,0"#,
        ),
        (
            r#"SELECT id, b IN (SELECT j.n FROM i LEFT JOIN j ON j.i=i.id WHERE i.k=o.b), b NOT IN (SELECT j.n FROM i LEFT JOIN j ON j.i=i.id WHERE i.k=o.b) FROM o ORDER BY id"#,
            r#"1,1,0; 2,1,0; 3,1,0; 4,0,1; 5,1,0; 6,1,0; 7,0,1; 8,1,0"#,
        ),
        (
            r#"SELECT id, a IN (SELECT v FROM i WHERE o.b=2), a NOT IN (SELECT v FROM i WHERE o.b=2) FROM o ORDER BY id"#,
            r#"1,0,1; 2,1,0; 3,0,1; 4,0,1; 5,NULL,NULL; 6,0,1; 7,0,1; 8,0,1"#,
        ),
        (
            r#"SELECT id, a IN (SELECT v FROM i WHERE o.b>1 AND k=o.b), a NOT IN (SELECT v FROM i WHERE o.b>1 AND k=o.b) FROM o ORDER BY id"#,
            r#"1,0,1; 2,1,0; 3,NULL,NULL; 4,0,1; 5,NULL,NULL; 6,1,0; 7,0,1; 8,0,1"#,
        ),
        (
            r#"SELECT id, b IN (SELECT k FROM i WHERE (o.b,o.id) IS (2,5)), b NOT IN (SELECT k FROM i WHERE (o.b,o.id) IS (2,5)) FROM o ORDER BY id"#,
            r#"1,0,1; 2,0,1; 3,0,1; 4,0,1; 5,1,0; 6,0,1; 7,0,1; 8,0,1"#,
        ),
        (
            r#"SELECT id, b IN (SELECT k FROM i WHERE (k,o.rowid) IS (2,5)), b NOT IN (SELECT k FROM i WHERE (k,o.rowid) IS (2,5)) FROM o ORDER BY id"#,
            r#"1,0,1; 2,0,1; 3,0,1; 4,0,1; 5,1,0; 6,0,1; 7,0,1; 8,0,1"#,
        ),
        (
            r#"SELECT id, a IN (SELECT v FROM i WHERE k=o.b ORDER BY id DESC LIMIT 1), a NOT IN (SELECT v FROM i WHERE k=o.b ORDER BY id DESC LIMIT 1) FROM o ORDER BY id"#,
            r#"1,0,1; 2,0,1; 3,NULL,NULL; 4,0,1; 5,0,1; 6,0,1; 7,0,1; 8,0,1"#,
        ),
        (
            r#"SELECT id, a COLLATE NOCASE IN (SELECT upper(v) FROM i WHERE k=o.b), a COLLATE NOCASE NOT IN (SELECT upper(v) FROM i WHERE k=o.b) FROM o ORDER BY id"#,
            r#"1,1,0; 2,1,0; 3,NULL,NULL; 4,0,1; 5,NULL,NULL; 6,1,0; 7,0,1; 8,0,1"#,
        ),
        (
            r#"SELECT id, a IN (SELECT v||'' FROM i WHERE k=o.b), a NOT IN (SELECT v||'' FROM i WHERE k=o.b) FROM o ORDER BY id"#,
            r#"1,1,0; 2,1,0; 3,NULL,NULL; 4,0,1; 5,NULL,NULL; 6,1,0; 7,0,1; 8,0,1"#,
        ),
        (
            r#"SELECT id FROM o WHERE a IN (SELECT v FROM i WHERE k=o.b) ORDER BY id"#,
            r#"1; 2; 6"#,
        ),
        (
            r#"SELECT id FROM o WHERE a NOT IN (SELECT v FROM i WHERE k=o.b) ORDER BY id"#,
            r#"4; 7; 8"#,
        ),
        (
            r#"SELECT id FROM o WHERE EXISTS (SELECT 1 FROM i WHERE o.b=2 AND v='a') ORDER BY id"#,
            r#"2; 5"#,
        ),
        (
            r#"SELECT id, (SELECT count(*) FROM i WHERE o.b=2) FROM o ORDER BY id"#,
            r#"1,0; 2,9; 3,0; 4,0; 5,9; 6,0; 7,0; 8,0"#,
        ),
    ];
    check(&setup, &cases, None);
}

/// `ORDER BY` with `LIMIT` sorts before it computes the result columns.
#[test]
fn first_rows_in_order_match_sqlite() {
    let setup = [
        r#"CREATE TABLE t(id INTEGER PRIMARY KEY, g INT, s TEXT, n NUMERIC, r TEXT COLLATE NOCASE)"#,
        r#"INSERT INTO t WITH RECURSIVE k(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM k WHERE i<40) SELECT i, i%7, char(97+i*5%26)||(i%3), CASE WHEN i%9=0 THEN NULL WHEN i%4=0 THEN i/4.0 ELSE i*11%17 END, CASE i%4 WHEN 0 THEN 'B' WHEN 1 THEN 'b' WHEN 2 THEN 'a' ELSE 'A' END FROM k"#,
        r#"CREATE TABLE c(id INTEGER PRIMARY KEY, t INT, v TEXT)"#,
        r#"INSERT INTO c WITH RECURSIVE k(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM k WHERE i<90) SELECT i, i*i%41, 'v'||i%10 FROM k"#,
        r#"CREATE INDEX ct ON c(t)"#,
        r#"CREATE TABLE e(id INTEGER PRIMARY KEY, g INT, s TEXT)"#,
    ];
    let cases = [
        (
            r#"SELECT id, n, upper(s) FROM t ORDER BY n DESC, id LIMIT 7"#,
            r#"3,16,'P0'; 37,16,'D1'; 6,15,'E0'; 23,15,'L2'; 26,14,'A2'; 29,13,'P2'; 15,12,'X0'"#,
        ),
        (
            r#"SELECT id, n FROM t ORDER BY n, id LIMIT 6 OFFSET 3"#,
            r#"36,NULL; 17,0; 34,0; 4,1; 14,1; 31,1"#,
        ),
        (
            r#"SELECT id, n FROM t ORDER BY n DESC NULLS FIRST, id DESC LIMIT 6"#,
            r#"36,NULL; 27,NULL; 18,NULL; 9,NULL; 37,16; 3,16"#,
        ),
        (
            r#"SELECT id, n FROM t ORDER BY n NULLS LAST, id LIMIT 5 OFFSET 33"#,
            r#"23,15; 3,16; 37,16; 9,NULL; 18,NULL"#,
        ),
        (
            r#"SELECT id, r FROM t ORDER BY r, id LIMIT 15"#,
            r#"2,'a'; 3,'A'; 6,'a'; 7,'A'; 10,'a'; 11,'A'; 14,'a'; 15,'A'; 18,'a'; 19,'A'; 22,'a'; 23,'A'; 26,'a'; 27,'A'; 30,'a'"#,
        ),
        (
            r#"SELECT id, r AS x FROM t ORDER BY x COLLATE BINARY, id LIMIT 15"#,
            r#"3,'A'; 7,'A'; 11,'A'; 15,'A'; 19,'A'; 23,'A'; 27,'A'; 31,'A'; 35,'A'; 39,'A'; 4,'B'; 8,'B'; 12,'B'; 16,'B'; 20,'B'"#,
        ),
        (
            r#"SELECT id, -n AS n FROM t ORDER BY n, id LIMIT 8"#,
            r#"9,NULL; 18,NULL; 27,NULL; 36,NULL; 3,-16; 37,-16; 6,-15; 23,-15"#,
        ),
        (
            r#"SELECT id, -n AS n FROM t ORDER BY n+0, id LIMIT 8"#,
            r#"9,NULL; 18,NULL; 27,NULL; 36,NULL; 17,0; 34,0; 4,-1; 14,-1"#,
        ),
        (
            r#"SELECT id, -n AS m FROM t ORDER BY m+0, id LIMIT 8"#,
            r#"9,NULL; 18,NULL; 27,NULL; 36,NULL; 3,-16; 37,-16; 6,-15; 23,-15"#,
        ),
        (
            r#"SELECT id, s FROM t ORDER BY substr(s, 2), s, id LIMIT 9"#,
            r#"21,'b0'; 6,'e0'; 27,'f0'; 12,'i0'; 33,'j0'; 18,'m0'; 39,'n0'; 3,'p0'; 24,'q0'"#,
        ),
        (
            r#"SELECT id, (SELECT count(*) FROM c WHERE c.t = t.id) AS k FROM t ORDER BY k DESC, id LIMIT 5"#,
            r#"1,5; 4,5; 8,5; 9,5; 16,5"#,
        ),
        (
            r#"SELECT id, (SELECT count(*) FROM c WHERE c.t = t.id) FROM t ORDER BY 2 DESC, 1 DESC LIMIT 5"#,
            r#"36,5; 25,5; 23,5; 16,5; 9,5"#,
        ),
        (
            r#"SELECT id, (SELECT group_concat(v) FROM c WHERE c.t = t.id) FROM t WHERE g > 1 ORDER BY g, s, id LIMIT 6"#,
            r#"16,'0,0,0,0,0'; 37,'0,0,0,0'; 2,'0,0,0,0'; 23,'0,0,0,0,0'; 9,'0,0,0,0,0'; 30,NULL"#,
        ),
        (
            r#"SELECT id FROM t ORDER BY (SELECT max(id) FROM c WHERE c.t = t.id) DESC, id LIMIT 5"#,
            r#"23; 8; 36; 25; 16"#,
        ),
        (
            r#"SELECT t.id, c.id, c.v || t.s FROM t JOIN c ON c.t = t.id ORDER BY c.v, t.n, c.id LIMIT 10"#,
            r#"9,3,'0t0'; 36,6,'0y0'; 18,10,'0m0'; 18,31,'0m0'; 36,35,'0y0'; 9,38,'0t0'; 9,44,'0t0'; 36,47,'0y0'; 18,51,'0m0'; 18,72,'0m0'"#,
        ),
        (
            r#"SELECT t.*, c.v FROM t LEFT JOIN c ON c.t = t.id ORDER BY c.v, t.id DESC, c.id LIMIT 4 OFFSET 2"#,
            r#"34,6,'o1',0,'a',NULL; 30,2,'u0',7,'a',NULL; 29,1,'p2',13,'b',NULL; 28,0,'k1',7,'B',NULL"#,
        ),
        (
            r#"SELECT g, count(*) AS k, sum(n) FROM t GROUP BY g ORDER BY sum(n) DESC, g LIMIT 3"#,
            r#"2,6,47; 1,6,42; 5,6,42"#,
        ),
        (
            r#"SELECT g, upper(max(s)) AS m FROM t GROUP BY g ORDER BY m DESC, g LIMIT 3 OFFSET 1"#,
            r#"3,'Z1'; 1,'Y0'; 6,'W2'"#,
        ),
        (
            r#"SELECT id, row_number() OVER (ORDER BY id DESC) AS rn FROM t ORDER BY g, rn LIMIT 6"#,
            r#"35,6; 28,13; 21,20; 14,27; 7,34; 36,5"#,
        ),
        (
            r#"SELECT DISTINCT g, r FROM t ORDER BY r DESC, g LIMIT 5"#,
            r#"0,'b'; 1,'b'; 2,'b'; 3,'b'; 4,'B'"#,
        ),
        (
            r#"SELECT t.id, (SELECT v FROM c WHERE c.t <> t.id ORDER BY c.t, length(v) + t.id, c.id DESC LIMIT 1) FROM t ORDER BY t.id LIMIT 5"#,
            r#"1,'0'; 2,'0'; 3,'0'; 4,'0'; 5,'0'"#,
        ),
        (
            r#"SELECT group_concat(id) FROM (SELECT id FROM t ORDER BY s, id LIMIT 8)"#,
            r#"'26,21,16,37,11,6,32,27'"#,
        ),
        (
            r#"SELECT id FROM t WHERE id IN (SELECT id FROM t ORDER BY n DESC, id LIMIT 4) ORDER BY id"#,
            r#"3; 6; 23; 37"#,
        ),
        (
            r#"SELECT id, s FROM t ORDER BY 3 LIMIT 2"#,
            r#"error: 1st ORDER BY term out of range - should be between 1 and 2"#,
        ),
        (
            r#"SELECT id, s FROM t ORDER BY nope LIMIT 2"#,
            r#"error: no such column: nope"#,
        ),
        (
            r#"SELECT id, s FROM t ORDER BY s COLLATE nope LIMIT 2"#,
            r#"error: no such collation sequence: nope"#,
        ),
        (r#"SELECT id FROM t ORDER BY n LIMIT 0"#, r#""#),
        (
            r#"SELECT id, s FROM t ORDER BY s, id LIMIT -1 OFFSET 36"#,
            r#"36,'y0'; 10,'y1'; 31,'z1'; 5,'z2'"#,
        ),
        (
            r#"SELECT e.g FROM e JOIN t ON t.id = e.id ORDER BY g"#,
            r#"error: ambiguous column name: g"#,
        ),
        (
            r#"SELECT e.s AS g FROM e JOIN t ON t.id = e.id ORDER BY g"#,
            r#""#,
        ),
        (
            r#"SELECT e.s AS g FROM e JOIN t ON t.id = e.id ORDER BY lower(g)"#,
            r#"error: ambiguous column name: g"#,
        ),
        (
            r#"SELECT e.s AS g FROM e JOIN t ON t.id = e.id ORDER BY nope"#,
            r#"error: no such column: nope"#,
        ),
    ];
    check(&setup, &cases, None);
}

/// `json_each` over a column of another table, joined and in correlated subqueries.
#[test]
fn json_each_joins_match_sqlite() {
    let setup = [
        r#"CREATE TABLE u(id INTEGER PRIMARY KEY, k TEXT, n INT, doc TEXT)"#,
        r#"INSERT INTO u VALUES (1,'2',2,'{"t":[2,"b","2"],"o":{"x":1}}'),(2,'b',5,'{"t":["b",[1,2],null]}'),(3,NULL,1,'{"t":[]}'),(4,'x',3,'{"t":[3,{"q":4},1.5]}'),(5,'2',7,NULL),(6,'a',0,'[7,8]'),(7,'b',2,'{"t":["a","b","b"]}')"#,
        r#"CREATE TABLE g(id INTEGER PRIMARY KEY, name TEXT, v INT)"#,
        r#"INSERT INTO g VALUES (1,'b',1),(2,'2',2),(3,'a',3),(4,'zz',4)"#,
    ];
    let cases = [
        (
            r#"SELECT u.id, j.value FROM u, json_each(u.doc, '$.t') j WHERE j.value = 'b' ORDER BY 1, j.key"#,
            r#"1,'b'; 2,'b'; 7,'b'; 7,'b'"#,
        ),
        (
            r#"SELECT u.id, j.key FROM u JOIN json_each(u.doc, '$.t') j ON j.value = u.k ORDER BY 1, 2"#,
            r#"1,2; 2,0; 7,1; 7,2"#,
        ),
        (
            r#"SELECT u.id, j.key FROM u JOIN json_each(u.doc, '$.t') j ON j.value = u.n ORDER BY 1, 2"#,
            r#"1,0; 1,2; 4,0"#,
        ),
        (
            r#"SELECT u.id, j.key FROM u LEFT JOIN json_each(u.doc, '$.t') j ON j.value = u.n ORDER BY 1, 2"#,
            r#"1,0; 1,2; 2,NULL; 3,NULL; 4,0; 5,NULL; 6,NULL; 7,NULL"#,
        ),
        (
            r#"SELECT u.id, j.value FROM u LEFT JOIN json_each(u.doc, '$.t') j WHERE j.value IS NULL ORDER BY 1"#,
            r#"2,NULL; 3,NULL; 5,NULL; 6,NULL"#,
        ),
        (
            r#"SELECT u.id, g.id FROM u, json_each(u.doc, '$.t') j JOIN g ON g.name = j.value WHERE u.id > 1 ORDER BY 1, 2, j.key"#,
            r#"2,1; 7,1; 7,1; 7,3"#,
        ),
        (
            r#"SELECT u.id, g.id FROM u, json_each(u.doc, '$.t') j LEFT JOIN g ON g.name = j.value WHERE u.id < 5 ORDER BY 1, j.key"#,
            r#"1,NULL; 1,1; 1,2; 2,1; 2,NULL; 2,NULL; 4,NULL; 4,NULL; 4,NULL"#,
        ),
        (
            r#"SELECT u.id, g.id FROM u, json_each(u.doc, '$.t') j RIGHT JOIN g ON g.name = j.value WHERE g.id > 1 ORDER BY 2, 1, j.key"#,
            r#"1,2; 7,3; NULL,4"#,
        ),
        (
            r#"SELECT u.id, i.value FROM u, json_each(u.doc) j, json_each(CASE WHEN j.type IN ('array', 'object') THEN j.value END) i WHERE u.id <> 4 ORDER BY 1, j.key, i.key"#,
            r#"1,1; 1,2; 1,'b'; 1,'2'; 2,'b'; 2,'[1,2]'; 2,NULL; 7,'a'; 7,'b'; 7,'b'"#,
        ),
        (
            r#"SELECT u.id, j.value FROM u, json_each(u.doc, '$.t') j LIMIT 4"#,
            r#"1,'2'; 1,'b'; 1,2; 2,'b'"#,
        ),
        (
            r#"SELECT u.id, j.value FROM u, json_each(u.doc, '$.t') j LIMIT 3 OFFSET 5"#,
            r#"2,NULL; 4,'{"q":4}'; 4,3"#,
        ),
        (
            r#"SELECT u.id, j.value FROM u, json_each(u.doc, '$.o') j LIMIT 5"#,
            r#"1,1"#,
        ),
        (
            r#"SELECT id FROM u WHERE EXISTS (SELECT 1 FROM json_each(u.doc, '$.t') WHERE value = 'b') ORDER BY id"#,
            r#"1; 2; 7"#,
        ),
        (
            r#"SELECT id FROM u WHERE EXISTS (SELECT 1 FROM json_each(u.doc, '$.t') WHERE value = u.k) ORDER BY id"#,
            r#"1; 2; 7"#,
        ),
        (
            r#"SELECT id FROM u WHERE NOT EXISTS (SELECT 1 FROM json_each(u.doc, '$.t')) ORDER BY id"#,
            r#"3; 5; 6"#,
        ),
        (
            r#"SELECT id FROM u WHERE 'b' IN (SELECT value FROM json_each(u.doc, '$.t')) ORDER BY id"#,
            r#"1; 2; 7"#,
        ),
        (
            r#"SELECT id, u.k IN (SELECT value FROM json_each(u.doc, '$.t')), n NOT IN (SELECT value FROM json_each(u.doc, '$.t')) FROM u ORDER BY id"#,
            r#"1,1,0; 2,1,NULL; 3,0,1; 4,0,0; 5,0,1; 6,0,1; 7,1,1"#,
        ),
        (
            r#"SELECT id, (SELECT json_group_array(value) FROM json_each(u.doc, '$.t')) FROM u ORDER BY id"#,
            r#"1,'[2,"b","2"]'; 2,'["b",[1,2],null]'; 3,'[]'; 4,'[3,{"q":4},1.5]'; 5,'[]'; 6,'[]'; 7,'["a","b","b"]'"#,
        ),
        (
            r#"SELECT id, (SELECT group_concat(value, '|') FROM json_each(u.doc, '$.t') WHERE type <> 'null') FROM u ORDER BY id"#,
            r#"1,'2|b|2'; 2,'b|[1,2]'; 3,NULL; 4,'3|{"q":4}|1.5'; 5,NULL; 6,NULL; 7,'a|b|b'"#,
        ),
        (
            r#"SELECT id, (SELECT count(*) FROM json_tree(u.doc) WHERE atom IS NOT NULL) FROM u ORDER BY id"#,
            r#"1,4; 2,3; 3,0; 4,3; 5,0; 6,2; 7,3"#,
        ),
        (
            r#"SELECT id, (SELECT value FROM json_each(u.doc, '$.t') WHERE key = 1) FROM u ORDER BY id"#,
            r#"1,'b'; 2,'[1,2]'; 3,NULL; 4,'{"q":4}'; 5,NULL; 6,NULL; 7,'b'"#,
        ),
        (
            r#"SELECT id, (SELECT fullkey FROM json_tree(u.doc) WHERE value = 'b' LIMIT 1) FROM u ORDER BY id"#,
            r#"1,'$.t[1]'; 2,'$.t[0]'; 3,NULL; 4,NULL; 5,NULL; 6,NULL; 7,'$.t[1]'"#,
        ),
        (
            r#"SELECT id FROM u WHERE EXISTS (SELECT 1 FROM json_each(u.k)) ORDER BY id"#,
            r#"error: malformed JSON"#,
        ),
        (
            r#"SELECT id, (SELECT count(*) FROM json_each(u.doc, 't')) FROM u ORDER BY id"#,
            r#"error: bad JSON path: 't'"#,
        ),
    ];
    check(&setup, &cases, None);
}

/// A name without a table after `USING` and `NATURAL` joins, where equal values are not identical.
#[test]
fn names_shared_by_using_match_sqlite() {
    let setup = [
        r#"CREATE TABLE a(k INT, p TEXT, doc TEXT)"#,
        r#"CREATE TABLE b(k TEXT, q INT)"#,
        r#"CREATE TABLE d(k, q INT)"#,
        r#"CREATE TABLE n(k TEXT COLLATE NOCASE, r INT)"#,
        r#"INSERT INTO a VALUES (1,'one','[1,2]'),(2,'two','[]'),('x','ex','[3]'),(NULL,'none',NULL),(7,'seven','[7]')"#,
        r#"INSERT INTO b VALUES ('1',10),('2',20),('X',30),(NULL,40),('9',50)"#,
        r#"INSERT INTO d VALUES (1,100),('1',101),(9,102),('x',103),(8,104)"#,
        r#"INSERT INTO n VALUES ('X',1),('x',2),('1',3),('zz',4)"#,
    ];
    let cases = [
        (
            r#"SELECT k, typeof(k), p, q FROM a JOIN b USING (k) ORDER BY q"#,
            r#"1,'integer','one',10; 2,'integer','two',20"#,
        ),
        (
            r#"SELECT k, typeof(k), p, q FROM a LEFT JOIN b USING (k) ORDER BY p"#,
            r#"'x','text','ex',NULL; NULL,'null','none',NULL; 1,'integer','one',10; 7,'integer','seven',NULL; 2,'integer','two',20"#,
        ),
        (
            r#"SELECT k, typeof(k), p, q FROM a RIGHT JOIN b USING (k) ORDER BY q"#,
            r#"'1','text','one',10; '2','text','two',20; 'X','text',NULL,30; NULL,'null',NULL,40; '9','text',NULL,50"#,
        ),
        (
            r#"SELECT k, typeof(k), p, q FROM a FULL JOIN b USING (k) ORDER BY q, p"#,
            r#"'x','text','ex',NULL; NULL,'null','none',NULL; 7,'integer','seven',NULL; 1,'integer','one',10; 2,'integer','two',20; 'X','text',NULL,30; NULL,'null',NULL,40; '9','text',NULL,50"#,
        ),
        (
            r#"SELECT k, typeof(k), a.k, b.k FROM a NATURAL RIGHT JOIN b ORDER BY q"#,
            r#"'1','text',1,'1'; '2','text',2,'2'; 'X','text',NULL,'X'; NULL,'null',NULL,NULL; '9','text',NULL,'9'"#,
        ),
        (
            r#"SELECT * FROM a RIGHT JOIN b USING (k) ORDER BY q"#,
            r#"'1','one','[1,2]',10; '2','two','[]',20; 'X',NULL,NULL,30; NULL,NULL,NULL,40; '9',NULL,NULL,50"#,
        ),
        (
            r#"SELECT * FROM a FULL JOIN n USING (k) ORDER BY r, p"#,
            r#"NULL,'none',NULL,NULL; 7,'seven','[7]',NULL; 2,'two','[]',NULL; 'X',NULL,NULL,1; 'x','ex','[3]',2; 1,'one','[1,2]',3; 'zz',NULL,NULL,4"#,
        ),
        (
            r#"SELECT k, r FROM a RIGHT JOIN n USING (k) ORDER BY r"#,
            r#"'X',1; 'x',2; '1',3; 'zz',4"#,
        ),
        (
            r#"SELECT p, q FROM a JOIN b USING (k) WHERE k = 1"#,
            r#"'one',10"#,
        ),
        (
            r#"SELECT p, q FROM a JOIN b USING (k) WHERE k = '1'"#,
            r#"'one',10"#,
        ),
        (
            r#"SELECT p, q FROM a NATURAL JOIN b WHERE typeof(k) = 'integer' ORDER BY q"#,
            r#"'one',10; 'two',20"#,
        ),
        (
            r#"SELECT p, q FROM a RIGHT JOIN b USING (k) WHERE typeof(k) = 'text' ORDER BY q"#,
            r#"'one',10; 'two',20; NULL,30; NULL,50"#,
        ),
        (
            r#"SELECT p, q FROM a RIGHT JOIN b USING (k) WHERE k = '9'"#,
            r#"NULL,50"#,
        ),
        (
            r#"SELECT p, q FROM a RIGHT JOIN b USING (k) WHERE k IS NULL"#,
            r#"NULL,40"#,
        ),
        (
            r#"SELECT p, r FROM n JOIN a USING (k) WHERE k = 'X' ORDER BY r"#,
            r#"'ex',1; 'ex',2"#,
        ),
        (
            r#"SELECT p, r FROM a JOIN n USING (k) WHERE k = 'X' ORDER BY r"#,
            r#""#,
        ),
        (
            r#"SELECT k, typeof(k), b.q, d.q FROM a RIGHT JOIN b USING (k) JOIN d USING (k) ORDER BY 3, 4"#,
            r#"'1','text',10,100; '1','text',10,101; '9','text',50,102"#,
        ),
        (
            r#"SELECT k, typeof(k), b.q, d.q FROM a RIGHT JOIN b USING (k) RIGHT JOIN d USING (k) ORDER BY 4, 3"#,
            r#"1,'integer',10,100; '1','text',10,101; 9,'integer',50,102; 'x','text',NULL,103; 8,'integer',NULL,104"#,
        ),
        (
            r#"SELECT k, typeof(k), b.q, d.q FROM a RIGHT JOIN b USING (k) FULL JOIN d USING (k) ORDER BY 3, 4"#,
            r#"'x','text',NULL,103; 8,'integer',NULL,104; '1','text',10,100; '1','text',10,101; '2','text',20,NULL; 'X','text',30,NULL; NULL,'null',40,NULL; '9','text',50,102"#,
        ),
        (
            r#"SELECT k, typeof(k), b.q, d.q FROM a FULL JOIN b USING (k) LEFT JOIN d USING (k) ORDER BY 3, 4, k"#,
            r#"NULL,'null',NULL,NULL; 7,'integer',NULL,NULL; 'x','text',NULL,103; 1,'integer',10,100; 1,'integer',10,101; 2,'integer',20,NULL; 'X','text',30,NULL; NULL,'null',40,NULL; '9','text',50,102"#,
        ),
        (
            r#"SELECT k, typeof(k), b.q, d.q FROM a FULL JOIN b USING (k) RIGHT JOIN d USING (k) ORDER BY 4, 3"#,
            r#"1,'integer',10,100; '1','text',10,101; 9,'integer',50,102; 'x','text',NULL,103; 8,'integer',NULL,104"#,
        ),
        (
            r#"SELECT p, j.value, q FROM a, json_each(a.doc) j JOIN b USING (k) WHERE k = '1' ORDER BY 2"#,
            r#"'one',1,10; 'one',2,10"#,
        ),
        (
            r#"SELECT p, j.value, q FROM a, json_each(a.doc) j NATURAL JOIN b WHERE k = 1 ORDER BY 2"#,
            r#"'one',1,10; 'one',2,10"#,
        ),
        (
            r#"SELECT k, typeof(k), j.value, q FROM a, json_each(a.doc) j RIGHT JOIN b USING (k) ORDER BY 4, 3"#,
            r#"'1','text',1,10; '1','text',2,10; '2','text',NULL,20; 'X','text',NULL,30; NULL,'null',NULL,40; '9','text',NULL,50"#,
        ),
        (
            r#"SELECT p, j.value, q FROM a, json_each(a.doc) j RIGHT JOIN b USING (k) WHERE k = '9'"#,
            r#"NULL,NULL,50"#,
        ),
        (
            r#"SELECT p FROM a, json_each(a.doc) j JOIN b USING (k) JOIN d USING (k) WHERE q = 100"#,
            r#"error: ambiguous column name: q"#,
        ),
        (
            r#"SELECT p FROM a JOIN json_each(a.doc) j ON j.nope = 1"#,
            r#"error: no such column: j.nope"#,
        ),
        (
            r#"SELECT p FROM a, json_each(a.doc) j WHERE id = 99 AND nope = 1"#,
            r#"error: no such column: nope"#,
        ),
    ];
    check(&setup, &cases, None);
}

/// Comparisons of row values, which are spelled out so that indexes can be used.
#[test]
fn row_value_comparisons_match_sqlite() {
    let setup = [
        r#"CREATE TABLE m(id INTEGER PRIMARY KEY, room INT, ts INT, body TEXT COLLATE NOCASE, x)"#,
        r#"INSERT INTO m VALUES (1,1,10,'a',1),(2,1,10,'B',NULL),(3,2,10,'c','1'),(4,1,20,'A',1.0),(5,2,20,'b',2),(6,1,30,NULL,NULL),(7,1,NULL,'d',3),(8,2,30,'D',x'31')"#,
        r#"CREATE INDEX mt ON m(ts, id)"#,
        r#"CREATE INDEX mr ON m(room, ts, id)"#,
        r#"CREATE TABLE p(a INT, b TEXT, v TEXT, PRIMARY KEY (a, b)) WITHOUT ROWID"#,
        r#"INSERT INTO p VALUES (1,'x','one'),(1,'y','two'),(2,'x','three')"#,
        r#"CREATE VIEW early AS SELECT id, ts FROM m WHERE (ts, id) < (20, 5)"#,
        r#"CREATE TABLE log(n)"#,
        r#"CREATE TRIGGER tr AFTER UPDATE ON p WHEN (new.a, new.b) = (1, 'y') BEGIN INSERT INTO log SELECT id FROM m WHERE (room, ts) = (new.a, 20); END"#,
        r#"CREATE TABLE ch(a, b, CHECK ((a, b) < (3, 3)))"#,
        r#"ALTER TABLE m RENAME COLUMN ts TO made"#,
    ];
    let cases = [
        (
            r#"SELECT id, made FROM m WHERE (made, id) < (20, 5) ORDER BY made DESC, id DESC LIMIT 2"#,
            r#"4,20; 3,10"#,
        ),
        (
            r#"SELECT id, made FROM m WHERE (made, id) > (10, 2) ORDER BY made, id LIMIT 3"#,
            r#"3,10; 4,20; 5,20"#,
        ),
        (
            r#"SELECT id FROM m WHERE (made, id) <= (20, 4) ORDER BY id"#,
            r#"1; 2; 3; 4"#,
        ),
        (
            r#"SELECT id FROM m WHERE (made, id) >= (20, 5) ORDER BY id"#,
            r#"5; 6; 8"#,
        ),
        (
            r#"SELECT id FROM m WHERE room = 1 AND (made, id) < (30, 6) ORDER BY made DESC, id DESC"#,
            r#"4; 2; 1"#,
        ),
        (
            r#"SELECT id FROM m WHERE (room, made, id) > (1, 20, 4) ORDER BY id"#,
            r#"3; 5; 6; 8"#,
        ),
        (
            r#"SELECT id FROM m WHERE (made, id) BETWEEN (10, 2) AND (20, 4) ORDER BY id"#,
            r#"2; 3; 4"#,
        ),
        (
            r#"SELECT id FROM m WHERE (made, id) NOT BETWEEN (10, 2) AND (20, 4) ORDER BY id"#,
            r#"1; 5; 6; 8"#,
        ),
        (
            r#"SELECT id FROM m WHERE (body, room) = ('A', 1) ORDER BY id"#,
            r#"1; 4"#,
        ),
        (
            r#"SELECT id FROM m WHERE (body, x) IS (NULL, NULL)"#,
            r#"6"#,
        ),
        (
            r#"SELECT id FROM m WHERE (room, x) IS (true, 1) ORDER BY id"#,
            r#"1; 4"#,
        ),
        (r#"SELECT id FROM m WHERE (x, room) = ('1', 2)"#, r#"3"#),
        (
            r#"SELECT id FROM m WHERE NOT (made, id) < (20, 5) ORDER BY id"#,
            r#"5; 6; 8"#,
        ),
        (
            r#"SELECT id, (made, x) < (20, 1), (made, x) = (20, 1), (x, 1) IS (NULL, 1), (x, made) > (1, NULL) FROM m ORDER BY id"#,
            r#"1,1,0,0,NULL; 2,1,0,1,NULL; 3,1,0,0,1; 4,0,1,0,NULL; 5,0,0,0,1; 6,0,0,1,NULL; 7,NULL,0,0,1; 8,0,0,0,1"#,
        ),
        (
            r#"SELECT (1, NULL) = (2, 3), (NULL, 1) = (NULL, 2), (1, NULL) < (2, 3), (1, NULL) < (1, 3), (NULL, 1) < (1, 2), (2, NULL) < (1, 1)"#,
            r#"0,0,1,NULL,NULL,0"#,
        ),
        (
            r#"SELECT (1, 2, 3) < (1, 2, 4), (1, 2, 3) <= (1, 2, 3), (1, 2, NULL) >= (1, 1, 5), (1, NULL, 3) > (1, 2, 1)"#,
            r#"1,1,1,NULL"#,
        ),
        (
            r#"SELECT m.id, p.v FROM m JOIN p ON (p.a, p.b) = (m.room, 'x') WHERE m.id < 4 ORDER BY 1"#,
            r#"1,'one'; 2,'one'; 3,'three'"#,
        ),
        (
            r#"SELECT m.id, p.v FROM m LEFT JOIN p ON (p.a, p.b) = (m.room, lower(m.body) || '') ORDER BY 1"#,
            r#"1,NULL; 2,NULL; 3,NULL; 4,NULL; 5,NULL; 6,NULL; 7,NULL; 8,NULL"#,
        ),
        (
            r#"SELECT v FROM p WHERE EXISTS (SELECT 1 FROM m WHERE (m.room, m.made) = (p.a, 30)) ORDER BY v"#,
            r#"'one'; 'three'; 'two'"#,
        ),
        (
            r#"SELECT id, made FROM early ORDER BY id"#,
            r#"1,10; 2,10; 3,10; 4,20"#,
        ),
        (
            r#"SELECT room, count(*) FROM m GROUP BY room HAVING (count(*), room) > (3, 1)"#,
            r#"1,5; 2,3"#,
        ),
        (
            r#"SELECT id FROM m WHERE (room, made) = (1, 2, 3)"#,
            r#"error: row value misused"#,
        ),
        (
            r#"SELECT id FROM m WHERE (room, made) = 1"#,
            r#"error: row value misused"#,
        ),
        (
            r#"SELECT id FROM m WHERE (room, nope) < (1, 2)"#,
            r#"error: no such column: nope"#,
        ),
        (
            r#"SELECT id FROM m WHERE (room, count(*)) = (1, 2)"#,
            r#"error: misuse of aggregate function count()"#,
        ),
        (
            r#"SELECT id FROM m WHERE (room, (made, id)) = (1, 2)"#,
            r#"error: row value misused"#,
        ),
        (r#"UPDATE p SET v = 'new' WHERE (a, b) = (1, 'y')"#, r#""#),
        (
            r#"SELECT * FROM p ORDER BY a, b"#,
            r#"1,'x','one'; 1,'y','two'; 2,'x','three'"#,
        ),
        (r#"SELECT n FROM log ORDER BY n"#, r#""#),
        (r#"DELETE FROM p WHERE (a, b) > (1, 'x')"#, r#""#),
        (
            r#"SELECT * FROM p ORDER BY a, b"#,
            r#"1,'x','one'; 1,'y','two'; 2,'x','three'"#,
        ),
        (r#"INSERT INTO ch VALUES (3, 2)"#, r#""#),
        (
            r#"INSERT INTO ch VALUES (3, 3)"#,
            r#"error: CHECK constraint failed: (a, b) < (3, 3)"#,
        ),
        (r#"INSERT INTO ch VALUES (3, NULL)"#, r#""#),
        (r#"SELECT * FROM ch"#, r#""#),
        (
            r#"SELECT sql FROM sqlite_schema WHERE name IN ('early', 'tr') ORDER BY name"#,
            r#"'CREATE VIEW early AS SELECT id, made FROM m WHERE (made, id) < (20, 5)'; 'CREATE TRIGGER tr AFTER UPDATE ON p WHEN (new.a, new.b) = (1, 'y') BEGIN INSERT INTO log SELECT id FROM m WHERE (room, made) = (new.a, 20); END'"#,
        ),
    ];
    check(&setup, &cases, None);
}

/// `(a, b) IN (SELECT ...)`, looked up in an index if the table has enough rows.
#[test]
fn row_values_in_subqueries_match_sqlite() {
    let setup = [
        r#"CREATE TABLE p(a INT, b TEXT COLLATE NOCASE, v INT, PRIMARY KEY (a, b)) WITHOUT ROWID"#,
        r#"INSERT INTO p WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM c WHERE i < 200) SELECT i / 10, 'k' || (i % 10), i FROM c"#,
        r#"CREATE TABLE m(id INTEGER PRIMARY KEY, room INT, ts REAL, x)"#,
        r#"INSERT INTO m WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM c WHERE i < 200) SELECT i, i % 7, i / 4, CASE WHEN i % 5 THEN i END FROM c"#,
        r#"CREATE INDEX mr ON m(room, ts)"#,
        r#"CREATE TABLE w(a, b, c)"#,
        r#"INSERT INTO w VALUES (1,'K2',5),('3','k4',6),(5,'k6',NULL),(NULL,'k1',1),(7,NULL,2),(1,'k2',3),(99,'k1',4),(2.0,'k3',8),(4,5,9)"#,
    ];
    let cases = [
        (
            r#"SELECT v FROM p WHERE (a, b) IN (VALUES (1, 'K2'), (3, 'k4'), (1, 'k2'), (50, 'k1'))"#,
            r#"12; 34"#,
        ),
        (
            r#"SELECT v FROM p WHERE (a, b) IN (SELECT a, b FROM w) ORDER BY v"#,
            r#"12; 23; 34; 56"#,
        ),
        (
            r#"SELECT v FROM p WHERE (b, a) IN (SELECT b, a FROM w) ORDER BY v"#,
            r#"12; 23; 34; 56"#,
        ),
        (
            r#"SELECT v FROM p WHERE (a, b) IN (SELECT a, b FROM w WHERE c > 5) ORDER BY v"#,
            r#"23; 34"#,
        ),
        (
            r#"SELECT count(*) FROM p WHERE (a, b) NOT IN (SELECT a, b FROM w)"#,
            r#"167"#,
        ),
        (
            r#"SELECT count(*) FROM p WHERE (a, b) NOT IN (SELECT a, b FROM w WHERE a + b IS NOT NULL AND c <> 1)"#,
            r#"197"#,
        ),
        (
            r#"SELECT count(*) FROM p WHERE ((a, b) IN (SELECT a, b FROM w)) IS NULL"#,
            r#"29"#,
        ),
        (
            r#"SELECT v FROM p WHERE (a, v) IN (SELECT a, c FROM w)"#,
            r#""#,
        ),
        (
            r#"SELECT v FROM p WHERE (a, lower(b)) IN (SELECT a, lower(b) FROM w) ORDER BY v"#,
            r#"12; 23; 34; 56"#,
        ),
        (
            r#"SELECT v FROM p WHERE (a, b) IN (SELECT a, b FROM w WHERE a IS NULL)"#,
            r#""#,
        ),
        (
            r#"SELECT v FROM p WHERE (a, b) IN (SELECT a, b COLLATE BINARY FROM w) ORDER BY v"#,
            r#"12; 23; 34; 56"#,
        ),
        (
            r#"SELECT id FROM m WHERE (room, ts) IN (VALUES (3, 10), ('4', 2.0), (5, '11')) ORDER BY id"#,
            r#"11; 47"#,
        ),
        (
            r#"SELECT id FROM m WHERE (id, room) IN (VALUES (10, 3), (11, 3), (12, 5), (10, 3)) ORDER BY id"#,
            r#"10; 12"#,
        ),
        (
            r#"SELECT id FROM m WHERE (id, x) IN (SELECT c, c FROM w) ORDER BY id"#,
            r#"1; 2; 3; 4; 6; 8; 9"#,
        ),
        (
            r#"SELECT id FROM m WHERE (room, x) IN (VALUES (1, 1), (1, 8), (2, 9), (3, NULL)) ORDER BY id"#,
            r#"1; 8; 9"#,
        ),
        (
            r#"SELECT id FROM m WHERE (room, id) IN (VALUES (1, 1), (1, 9)) OR (room, ts) IN (VALUES (2, 4), (2, 6)) ORDER BY id"#,
            r#"1; 16"#,
        ),
        (
            r#"SELECT m.id, p.v FROM m JOIN p ON (p.a, p.b) IN (VALUES (1, 'k1'), (2, 'k2')) WHERE m.id < 3 ORDER BY 1, 2"#,
            r#"1,11; 1,22; 2,11; 2,22"#,
        ),
        (
            r#"SELECT v FROM p WHERE (a, b) IN (SELECT a FROM w)"#,
            r#"error: sub-select returns 1 columns - expected 2"#,
        ),
        (
            r#"SELECT v FROM p WHERE (a, b) IN (VALUES (1, 'k1', 2))"#,
            r#"error: sub-select returns 3 columns - expected 2"#,
        ),
        (
            r#"UPDATE m SET x = -1 WHERE (room, ts) IN (VALUES (1, 2), (3, 6))"#,
            r#""#,
        ),
        (r#"SELECT id FROM m WHERE x = -1 ORDER BY id"#, r#""#),
        (
            r#"DELETE FROM p WHERE (a, b) IN (SELECT a, b FROM w)"#,
            r#""#,
        ),
        (r#"SELECT count(*), sum(v) FROM p"#, r#"200,20100"#),
    ];
    check(&setup, &cases, None);
}

/// Joins that know several columns of an index of the inner table look up whole keys.
#[test]
fn joins_on_several_key_columns_match_sqlite() {
    let setup = [
        r#"CREATE TABLE room(id INTEGER PRIMARY KEY, name TEXT)"#,
        r#"CREATE TABLE member(room INT, usr INT, role TEXT, PRIMARY KEY(room, usr))"#,
        r#"CREATE TABLE react(msg INT, usr INT, emoji TEXT, PRIMARY KEY(msg, usr, emoji)) WITHOUT ROWID"#,
        r#"CREATE TABLE msg(id INTEGER PRIMARY KEY, room INT, usr INT, body TEXT)"#,
        r#"CREATE TABLE tag(a TEXT, b TEXT COLLATE NOCASE, c REAL, v INT)"#,
        r#"CREATE TABLE pick(a, b, c, w INT)"#,
        r#"INSERT INTO room WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM c WHERE i < 12) SELECT i, 'room ' || i FROM c"#,
        r#"INSERT INTO member WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM c WHERE i < 600) SELECT i % 20 + 1, i / 20, 'r' || (i % 3) FROM c"#,
        r#"INSERT INTO msg WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM c WHERE i < 40) SELECT i, i % 15 + 1, i % 9 + 1, 'm' || i FROM c"#,
        r#"INSERT INTO react WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM c WHERE i < 500) SELECT i % 50 + 1, i % 10 + 1, 'e' || (i / 50) FROM c"#,
        r#"INSERT INTO tag WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM c WHERE i < 400) SELECT i % 25, CASE i % 3 WHEN 0 THEN 'K' ELSE 'k' END || (i % 7), i % 5, i FROM c"#,
        r#"INSERT INTO tag VALUES (NULL, 'k1', 1, 901), ('3', NULL, 1, 902)"#,
        r#"INSERT INTO pick VALUES (3, 'K3', 3, 1), ('3', 'k3', 3.0, 2), (4, 'k4', '4', 3), (NULL, 'k1', 1, 4), (3, NULL, 1, 5), (3, 'k3', 3, 6), (x'33', 'k3', 3, 7)"#,
        r#"CREATE INDEX tag_abc ON tag(a, b, c)"#,
        r#"CREATE INDEX tag_ba ON tag(b DESC, a)"#,
    ];
    let cases = [
        (
            r#"SELECT r.id, m.role FROM room r JOIN member m ON m.room = r.id AND m.usr = 7 ORDER BY 1"#,
            r#"1,'r2'; 2,'r0'; 3,'r1'; 4,'r2'; 5,'r0'; 6,'r1'; 7,'r2'; 8,'r0'; 9,'r1'; 10,'r2'; 11,'r0'; 12,'r1'"#,
        ),
        (
            r#"SELECT r.id, m.role FROM room r LEFT JOIN member m ON m.room = r.id AND m.usr = 30 ORDER BY 1"#,
            r#"1,'r0'; 2,NULL; 3,NULL; 4,NULL; 5,NULL; 6,NULL; 7,NULL; 8,NULL; 9,NULL; 10,NULL; 11,NULL; 12,NULL"#,
        ),
        (
            r#"SELECT r.id, m.role FROM room r LEFT JOIN member m ON m.room = r.id AND m.usr = '7' ORDER BY 1"#,
            r#"1,'r2'; 2,'r0'; 3,'r1'; 4,'r2'; 5,'r0'; 6,'r1'; 7,'r2'; 8,'r0'; 9,'r1'; 10,'r2'; 11,'r0'; 12,'r1'"#,
        ),
        (
            r#"SELECT r.id, m.role FROM room r JOIN member m ON m.room = r.id AND m.usr = NULL"#,
            r#""#,
        ),
        (
            r#"SELECT g.id, m.role FROM msg g JOIN member m ON m.room = g.room AND m.usr = g.usr ORDER BY 1"#,
            r#"1,'r2'; 2,'r2'; 3,'r2'; 4,'r2'; 5,'r2'; 6,'r2'; 7,'r2'; 8,'r2'; 9,'r2'; 10,'r2'; 11,'r2'; 12,'r2'; 13,'r2'; 14,'r2'; 15,'r2'; 16,'r2'; 17,'r2'; 18,'r2'; 19,'r2'; 20,'r2'; 21,'r2'; 22,'r2'; 23,'r2'; 24,'r2'; 25,'r2'; 26,'r2'; 27,'r2'; 28,'r2'; 29,'r2'; 30,'r2'; 31,'r2'; 32,'r2'; 33,'r2'; 34,'r2'; 35,'r2'; 36,'r2'; 37,'r2'; 38,'r2'; 39,'r2'; 40,'r2'"#,
        ),
        (
            r#"SELECT g.id, m.role FROM msg g LEFT JOIN member m ON m.usr = g.usr AND m.room = g.room WHERE g.id < 12 ORDER BY 1"#,
            r#"1,'r2'; 2,'r2'; 3,'r2'; 4,'r2'; 5,'r2'; 6,'r2'; 7,'r2'; 8,'r2'; 9,'r2'; 10,'r2'; 11,'r2'"#,
        ),
        (
            r#"SELECT g.id, m.role FROM msg g, member m WHERE m.room = g.room AND g.usr = m.usr AND g.id % 4 = 0 ORDER BY 1"#,
            r#"4,'r2'; 8,'r2'; 12,'r2'; 16,'r2'; 20,'r2'; 24,'r2'; 28,'r2'; 32,'r2'; 36,'r2'; 40,'r2'"#,
        ),
        (
            r#"SELECT count(*), min(g.id), max(role) FROM msg g JOIN member USING (room, usr)"#,
            r#"40,1,'r2'"#,
        ),
        (
            r#"SELECT count(*), sum(g.id) FROM msg g NATURAL JOIN member"#,
            r#"40,820"#,
        ),
        (
            r#"SELECT g.id, x.emoji FROM msg g JOIN react x ON x.msg = g.id AND x.usr = g.usr ORDER BY 1, 2"#,
            r#""#,
        ),
        (
            r#"SELECT g.id, x.emoji FROM msg g LEFT JOIN react x ON x.msg = g.id AND x.usr = 5 WHERE g.id < 9 ORDER BY 1, 2"#,
            r#"1,NULL; 2,NULL; 3,NULL; 4,NULL; 5,'e0'; 5,'e1'; 5,'e2'; 5,'e3'; 5,'e4'; 5,'e5'; 5,'e6'; 5,'e7'; 5,'e8'; 5,'e9'; 6,NULL; 7,NULL; 8,NULL"#,
        ),
        (
            r#"SELECT g.id, x.emoji FROM msg g JOIN react x ON x.msg = g.id AND x.usr = g.id AND x.emoji = 'e3' ORDER BY 1, 2"#,
            r#"1,'e3'; 2,'e3'; 3,'e3'; 4,'e3'; 5,'e3'; 6,'e3'; 7,'e3'; 8,'e3'; 9,'e3'; 10,'e3'"#,
        ),
        (
            r#"SELECT p.w, t.v FROM pick p JOIN tag t ON t.a = p.a AND t.b = p.b ORDER BY 1, 2"#,
            r#"2,3; 2,178; 2,353"#,
        ),
        (
            r#"SELECT p.w, t.v FROM pick p JOIN tag t ON t.a = p.a AND t.b = p.b AND t.c = p.c ORDER BY 1, 2"#,
            r#"2,3; 2,178; 2,353"#,
        ),
        (
            r#"SELECT p.w, t.v FROM pick p LEFT JOIN tag t ON t.a = p.a AND t.b = p.b AND t.c = 3 ORDER BY 1, 2"#,
            r#"1,NULL; 2,3; 2,178; 2,353; 3,NULL; 4,NULL; 5,NULL; 6,NULL; 7,NULL"#,
        ),
        (
            r#"SELECT p.w, t.v FROM pick p JOIN tag t ON p.a = t.a AND p.b = t.b ORDER BY 1, 2"#,
            r#"2,178; 2,353"#,
        ),
        (
            r#"SELECT p.w, t.v FROM pick p JOIN tag t ON t.a = p.a AND t.b = p.b COLLATE BINARY ORDER BY 1, 2"#,
            r#"2,178; 2,353"#,
        ),
        (
            r#"SELECT p.w, t.v FROM pick p LEFT JOIN tag t ON t.a IS p.a AND t.b = p.b ORDER BY 1, 2"#,
            r#"1,NULL; 2,3; 2,178; 2,353; 3,NULL; 4,901; 5,NULL; 6,NULL; 7,NULL"#,
        ),
        (
            r#"SELECT p.w, t.v FROM pick p JOIN tag t NOT INDEXED ON t.a = p.a AND t.b = p.b ORDER BY 1, 2"#,
            r#"2,3; 2,178; 2,353"#,
        ),
        (
            r#"SELECT p.w, count(t.v) FROM pick p LEFT JOIN tag t ON t.b = p.b AND t.a = p.a + 1 GROUP BY p.w ORDER BY 1"#,
            r#"1,2; 2,2; 3,2; 4,0; 5,0; 6,2; 7,2"#,
        ),
        (
            r#"SELECT r.id, g.id, m.role FROM room r JOIN msg g ON g.room = r.id JOIN member m ON m.room = r.id AND m.usr = g.usr WHERE r.id < 5 ORDER BY 1, 2"#,
            r#"1,15,'r2'; 1,30,'r2'; 2,1,'r2'; 2,16,'r2'; 2,31,'r2'; 3,2,'r2'; 3,17,'r2'; 3,32,'r2'; 4,3,'r2'; 4,18,'r2'; 4,33,'r2'"#,
        ),
        (
            r#"SELECT r.id, g.id, m.role FROM room r LEFT JOIN msg g ON g.room = r.id AND g.usr = 3 LEFT JOIN member m ON m.room = g.room AND m.usr = g.usr ORDER BY 1, 2"#,
            r#"1,NULL,NULL; 2,NULL,NULL; 3,2,'r2'; 4,NULL,NULL; 5,NULL,NULL; 6,20,'r2'; 7,NULL,NULL; 8,NULL,NULL; 9,38,'r2'; 10,NULL,NULL; 11,NULL,NULL; 12,11,'r2'"#,
        ),
    ];
    check(&setup, &cases, None);
}

/// `UPDATE` and `DELETE` keep the result of a subquery that is the same for every row, and look up the others.
#[test]
fn writes_with_subqueries_match_sqlite() {
    let setup = [
        r#"CREATE TABLE room(id INTEGER PRIMARY KEY, last INT, n INT)"#,
        r#"CREATE TABLE msg(id INTEGER PRIMARY KEY, room INT, usr INT, body TEXT)"#,
        r#"CREATE TABLE usr(id INTEGER PRIMARY KEY, name TEXT COLLATE NOCASE, old INT)"#,
        r#"CREATE TABLE tag(msg INT, name TEXT, PRIMARY KEY(msg, name)) WITHOUT ROWID"#,
        r#"CREATE TABLE log(n INTEGER PRIMARY KEY, w TEXT)"#,
        r#"INSERT INTO room WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM c WHERE i < 9) SELECT i, 0, 0 FROM c"#,
        r#"INSERT INTO usr WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM c WHERE i < 12) SELECT i, 'u' || i, i % 4 = 0 FROM c"#,
        r#"INSERT INTO msg WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM c WHERE i < 150) SELECT i, i % 8 + 1, i % 15 + 1, 'm' || (i % 40) FROM c"#,
        r#"INSERT INTO tag WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM c WHERE i < 90) SELECT i * 2, 't' || (i % 9) FROM c"#,
        r#"CREATE INDEX msg_room ON msg(room)"#,
        r#"CREATE VIEW v AS SELECT id, last, n FROM room"#,
        r#"CREATE TRIGGER vu INSTEAD OF UPDATE ON v BEGIN INSERT INTO log(w) VALUES (old.id || ':' || coalesce(new.last, 'none') || ':' || new.n); END"#,
        r#"CREATE TRIGGER vd INSTEAD OF DELETE ON v BEGIN INSERT INTO log(w) VALUES ('d' || old.id); END"#,
    ];
    let cases = [
        (
            r#"UPDATE room SET last = (SELECT max(id) FROM msg WHERE room = room.id)"#,
            r#""#,
        ),
        (
            r#"SELECT * FROM room"#,
            r#"1,0,0; 2,0,0; 3,0,0; 4,0,0; 5,0,0; 6,0,0; 7,0,0; 8,0,0; 9,0,0"#,
        ),
        (
            r#"UPDATE room SET last = (SELECT max(id) FROM msg m WHERE m.room = room.id), n = (SELECT count(*) FROM msg m WHERE m.room = room.id)"#,
            r#""#,
        ),
        (
            r#"SELECT * FROM room"#,
            r#"1,0,0; 2,0,0; 3,0,0; 4,0,0; 5,0,0; 6,0,0; 7,0,0; 8,0,0; 9,0,0"#,
        ),
        (
            r#"UPDATE room SET (last, n) = (SELECT min(id), count(*) FROM msg m WHERE m.room = room.id AND m.id > 20)"#,
            r#""#,
        ),
        (
            r#"SELECT * FROM room"#,
            r#"1,0,0; 2,0,0; 3,0,0; 4,0,0; 5,0,0; 6,0,0; 7,0,0; 8,0,0; 9,0,0"#,
        ),
        (
            r#"UPDATE room SET (last, n) = (SELECT max(id), count(*) FROM msg) WHERE id > 4 RETURNING id, last, n"#,
            r#"5,150,150; 6,150,150; 7,150,150; 8,150,150; 9,150,150"#,
        ),
        (
            r#"UPDATE msg SET body = (SELECT name FROM usr WHERE usr.id = msg.usr) WHERE id IN (SELECT msg FROM tag WHERE name = 't3')"#,
            r#""#,
        ),
        (
            r#"SELECT id, body FROM msg WHERE id % 18 = 6 ORDER BY id"#,
            r#"6,'m6'; 24,'m24'; 42,'m2'; 60,'m20'; 78,'m38'; 96,'m16'; 114,'m34'; 132,'m12'; 150,'m30'"#,
        ),
        (
            r#"UPDATE msg SET body = body || '!' WHERE EXISTS (SELECT 1 FROM tag WHERE tag.msg = msg.id AND tag.name = 't5') RETURNING id, body"#,
            r#"10,'m10!'; 100,'m20!'; 118,'m38!'; 136,'m16!'; 28,'m28!'; 46,'m6!'; 64,'m24!'; 82,'m2!'"#,
        ),
        (
            r#"UPDATE msg SET body = 'x' WHERE usr = (SELECT id FROM usr WHERE name = 'U7')"#,
            r#""#,
        ),
        (r#"SELECT count(*) FROM msg WHERE body = 'x'"#, r#"0"#),
        (
            r#"WITH q(k) AS (SELECT id FROM usr WHERE old) UPDATE msg SET body = 'old' WHERE usr IN (SELECT k FROM q)"#,
            r#""#,
        ),
        (
            r#"SELECT count(*), sum(id) FROM msg WHERE body = 'old'"#,
            r#"0,NULL"#,
        ),
        (
            r#"UPDATE room SET n = x.c FROM (SELECT room, count(*) AS c FROM msg GROUP BY room) x WHERE x.room = room.id AND room.id IN (SELECT room FROM msg WHERE id < 5)"#,
            r#""#,
        ),
        (
            r#"SELECT id, n FROM room"#,
            r#"1,0; 2,0; 3,0; 4,0; 5,0; 6,0; 7,0; 8,0; 9,0"#,
        ),
        (
            r#"UPDATE v SET last = (SELECT max(id) FROM msg WHERE msg.room = v.id), n = (SELECT count(*) FROM usr) WHERE id IN (SELECT room FROM msg WHERE id < 40)"#,
            r#""#,
        ),
        (
            r#"DELETE FROM v WHERE NOT EXISTS (SELECT 1 FROM msg WHERE msg.room = v.id)"#,
            r#""#,
        ),
        (r#"SELECT w FROM log ORDER BY n"#, r#""#),
        (
            r#"DELETE FROM msg WHERE usr NOT IN (SELECT id FROM usr)"#,
            r#""#,
        ),
        (r#"SELECT count(*), sum(id) FROM msg"#, r#"150,11325"#),
        (
            r#"DELETE FROM msg WHERE room = 3 AND id NOT IN (SELECT id FROM msg WHERE room = 3 ORDER BY id DESC LIMIT 4) RETURNING id"#,
            r#"2; 10; 18; 26; 34; 42; 50; 58; 66; 74; 82; 90; 98; 106; 114"#,
        ),
        (
            r#"DELETE FROM msg WHERE id NOT IN (SELECT min(id) FROM msg GROUP BY room, usr)"#,
            r#""#,
        ),
        (r#"SELECT count(*), sum(id) FROM msg"#, r#"150,11325"#),
        (
            r#"DELETE FROM tag WHERE NOT EXISTS (SELECT 1 FROM msg WHERE msg.id = tag.msg)"#,
            r#""#,
        ),
        (r#"SELECT count(*), sum(msg) FROM tag"#, r#"90,8190"#),
        (
            r#"DELETE FROM usr WHERE id NOT IN (SELECT usr FROM msg UNION SELECT NULL)"#,
            r#""#,
        ),
        (r#"SELECT count(*) FROM usr"#, r#"12"#),
        (r#"SELECT total_changes()"#, r#"261"#),
    ];
    check(&setup, &cases, None);
}

/// `SET (a, b) = ...`, also if there is no row to change.
#[test]
fn assignments_to_several_columns_match_sqlite() {
    let setup = [
        r#"CREATE TABLE t(id INTEGER PRIMARY KEY, a INT, b TEXT, c)"#,
        r#"CREATE TABLE u(id INTEGER PRIMARY KEY, a, b)"#,
        r#"CREATE VIEW v AS SELECT id, a, b FROM t"#,
        r#"CREATE TRIGGER vu INSTEAD OF UPDATE ON v BEGIN UPDATE t SET (a, b) = (new.b, new.a) WHERE id = old.id; END"#,
        r#"INSERT INTO u VALUES (1, 'x', 5), (2, 7, NULL)"#,
    ];
    let cases = [
        (r#"UPDATE t SET (a, b) = (1, 2)"#, r#""#),
        (
            r#"UPDATE t SET (a, b) = (SELECT a, b FROM u WHERE u.id = t.id)"#,
            r#""#,
        ),
        (
            r#"UPDATE t SET (a, b) = (SELECT 1)"#,
            r#"error: 2 columns assigned 1 values"#,
        ),
        (
            r#"UPDATE t SET (a, b) = (SELECT 1, 2, 3) WHERE id = 1"#,
            r#"error: 2 columns assigned 3 values"#,
        ),
        (
            r#"UPDATE t SET (a, b) = (1, 2, 3)"#,
            r#"error: 2 columns assigned 3 values"#,
        ),
        (
            r#"UPDATE t SET (a, b) = 1"#,
            r#"error: 2 columns assigned 1 values"#,
        ),
        (
            r#"UPDATE t SET a = (1, 2) WHERE id = 1"#,
            r#"error: row value misused"#,
        ),
        (
            r#"UPDATE t SET (a, b) = (SELECT * FROM u)"#,
            r#"error: 2 columns assigned 3 values"#,
        ),
        (
            r#"UPDATE t SET (a, b) = (SELECT nope, 1 FROM u)"#,
            r#"error: no such column: nope"#,
        ),
        (
            r#"UPDATE t SET (a, b) = (nope, 1) WHERE id = 5"#,
            r#"error: no such column: nope"#,
        ),
        (r#"UPDATE v SET (a, b) = (SELECT 1, 2)"#, r#""#),
        (
            r#"INSERT INTO t VALUES (1, 0, 'one', 1), (2, 0, 'two', 2), (3, 0, 'three', 3)"#,
            r#""#,
        ),
        (r#"UPDATE t SET (a, b) = (5, 6) WHERE id = 1"#, r#""#),
        (r#"UPDATE t SET (a, b) = (5, 6) WHERE id = 9"#, r#""#),
        (r#"UPDATE t SET (a, b) = (5, 6) WHERE c = 9"#, r#""#),
        (r#"SELECT * FROM t"#, r#""#),
        (
            r#"UPDATE t SET (a, b) = (SELECT a, b FROM u WHERE u.id = t.id), c = 'done'"#,
            r#""#,
        ),
        (r#"SELECT * FROM t"#, r#""#),
        (
            r#"UPDATE t SET (c, a) = (SELECT 1)"#,
            r#"error: 2 columns assigned 1 values"#,
        ),
        (
            r#"UPDATE t SET (c, a) = (SELECT 1, 2, 3)"#,
            r#"error: 2 columns assigned 3 values"#,
        ),
        (
            r#"UPDATE t SET a = (SELECT 1, 2)"#,
            r#"error: sub-select returns 2 columns - expected 1"#,
        ),
        (
            r#"UPDATE t SET (c, a) = (SELECT 'k', id FROM u ORDER BY id DESC) WHERE id > 1 RETURNING *"#,
            r#""#,
        ),
        (
            r#"UPDATE v SET (a, b) = (SELECT 'left', 'right') WHERE id = 3"#,
            r#""#,
        ),
        (
            r#"UPDATE v SET (a, b) = (SELECT 1, 2) WHERE id = 30"#,
            r#""#,
        ),
        (r#"SELECT * FROM t"#, r#""#),
    ];
    check(&setup, &cases, None);
}

/// What foreign keys check and change, with and without an index on the columns that refer.
#[test]
fn foreign_keys_match_sqlite() {
    let setup = [
        r#"PRAGMA foreign_keys = ON"#,
        r#"CREATE TABLE p(id INTEGER PRIMARY KEY, code TEXT UNIQUE COLLATE NOCASE, x INT, y INT, UNIQUE(x, y))"#,
        r#"CREATE TABLE ci(id INTEGER PRIMARY KEY, p INT REFERENCES p(id) ON DELETE CASCADE ON UPDATE CASCADE, w)"#,
        r#"CREATE INDEX ci_p ON ci(p)"#,
        r#"CREATE TABLE cn(id INTEGER PRIMARY KEY, code TEXT REFERENCES p(code) ON DELETE SET NULL ON UPDATE CASCADE, w)"#,
        r#"CREATE TABLE c2(id INTEGER PRIMARY KEY, x INT, y INT, FOREIGN KEY(x, y) REFERENCES p(x, y) ON DELETE RESTRICT)"#,
        r#"CREATE TABLE g(id INTEGER PRIMARY KEY, c INT REFERENCES ci(id) ON DELETE CASCADE, note TEXT)"#,
        r#"CREATE TABLE cv(id INTEGER PRIMARY KEY, a INT, h AS (a) VIRTUAL, FOREIGN KEY(a) REFERENCES p(id) DEFERRABLE INITIALLY DEFERRED)"#,
        r#"INSERT INTO p VALUES (1, 'a', 1, 1), (2, 'b', 1, 2), (3, 'c', 2, 1), (4, 'd', 2, NULL), (5, NULL, 3, 3)"#,
        r#"INSERT INTO ci SELECT id + 10, id, 'w' || id FROM p"#,
        r#"INSERT INTO ci SELECT id + 20, id, 'v' || id FROM p WHERE id < 4"#,
        r#"INSERT INTO cn VALUES (1, 'A', 1), (2, 'b', 2), (3, 'C', 3), (4, NULL, 4)"#,
        r#"INSERT INTO c2 VALUES (1, 1, 1), (2, 2, NULL), (3, NULL, 9)"#,
        r#"INSERT INTO g SELECT id, id, 'g' FROM ci"#,
    ];
    let cases = [
        (
            r#"INSERT INTO ci VALUES (90, 99, 0)"#,
            r#"error: FOREIGN KEY constraint failed"#,
        ),
        (
            r#"INSERT INTO cn VALUES (90, 'zz', 0)"#,
            r#"error: FOREIGN KEY constraint failed"#,
        ),
        (
            r#"INSERT INTO c2 VALUES (90, 1, 9)"#,
            r#"error: FOREIGN KEY constraint failed"#,
        ),
        (r#"INSERT INTO c2 VALUES (90, 9, NULL)"#, r#""#),
        (r#"UPDATE ci SET w = w || '!' WHERE p = 1"#, r#""#),
        (
            r#"UPDATE ci SET p = 99 WHERE id = 11"#,
            r#"error: FOREIGN KEY constraint failed"#,
        ),
        (r#"UPDATE ci SET p = 2 WHERE id = 11"#, r#""#),
        (
            r#"DELETE FROM p WHERE id = 1"#,
            r#"error: FOREIGN KEY constraint failed"#,
        ),
        (r#"DELETE FROM p WHERE id = 2"#, r#""#),
        (
            r#"SELECT * FROM ci"#,
            r#"11,1,'w1'; 12,2,'w2'; 13,3,'w3'; 14,4,'w4'; 15,5,'w5'; 21,1,'v1'; 22,2,'v2'; 23,3,'v3'"#,
        ),
        (
            r#"SELECT * FROM cn"#,
            r#"1,'A',1; 2,'b',2; 3,'C',3; 4,NULL,4"#,
        ),
        (
            r#"SELECT * FROM g"#,
            r#"11,11,'g'; 12,12,'g'; 13,13,'g'; 14,14,'g'; 15,15,'g'; 21,21,'g'; 22,22,'g'; 23,23,'g'"#,
        ),
        (r#"UPDATE p SET id = id + 100 WHERE id = 3"#, r#""#),
        (
            r#"SELECT * FROM ci"#,
            r#"11,1,'w1'; 12,2,'w2'; 13,3,'w3'; 14,4,'w4'; 15,5,'w5'; 21,1,'v1'; 22,2,'v2'; 23,3,'v3'"#,
        ),
        (r#"UPDATE p SET code = 'CC' WHERE id = 103"#, r#""#),
        (
            r#"SELECT * FROM cn"#,
            r#"1,'A',1; 2,'b',2; 3,'C',3; 4,NULL,4"#,
        ),
        (
            r#"UPDATE p SET x = 7 WHERE id = 1"#,
            r#"error: FOREIGN KEY constraint failed"#,
        ),
        (r#"UPDATE p SET x = 7 WHERE id = 103"#, r#""#),
        (r#"UPDATE p SET x = x, y = y"#, r#""#),
        (r#"BEGIN"#, r#""#),
        (
            r#"INSERT INTO cv(id, a) VALUES (1, 50), (2, 51)"#,
            r#"error: FOREIGN KEY constraint failed"#,
        ),
        (r#"PRAGMA foreign_key_check"#, r#""#),
        (
            r#"COMMIT"#,
            r#"error: cannot commit - no transaction is active"#,
        ),
        (r#"INSERT INTO p(id) VALUES (50)"#, r#""#),
        (r#"DELETE FROM cv WHERE id = 2"#, r#""#),
        (
            r#"COMMIT"#,
            r#"error: cannot commit - no transaction is active"#,
        ),
        (r#"PRAGMA foreign_key_check(cv)"#, r#""#),
        (r#"INSERT OR REPLACE INTO p VALUES (103, 'n', 8, 8)"#, r#""#),
        (
            r#"SELECT * FROM ci"#,
            r#"11,1,'w1'; 12,2,'w2'; 13,3,'w3'; 14,4,'w4'; 15,5,'w5'; 21,1,'v1'; 22,2,'v2'; 23,3,'v3'"#,
        ),
        (
            r#"SELECT * FROM cn"#,
            r#"1,'A',1; 2,'b',2; 3,'C',3; 4,NULL,4"#,
        ),
        (
            r#"SELECT * FROM g"#,
            r#"11,11,'g'; 12,12,'g'; 13,13,'g'; 14,14,'g'; 15,15,'g'; 21,21,'g'; 22,22,'g'; 23,23,'g'"#,
        ),
        (
            r#"SELECT * FROM p"#,
            r#"1,'a',1,1; 2,'b',1,2; 3,'c',2,1; 4,'d',2,NULL; 5,NULL,3,3"#,
        ),
        (r#"PRAGMA foreign_keys = OFF"#, r#""#),
        (
            r#"DELETE FROM p WHERE id < 100"#,
            r#"error: FOREIGN KEY constraint failed"#,
        ),
        (r#"PRAGMA foreign_keys = ON"#, r#""#),
        (r#"PRAGMA foreign_key_check"#, r#""#),
        (r#"PRAGMA integrity_check"#, r#"'ok'"#),
    ];
    check(&setup, &cases, None);
}

/// Foreign keys between rows of one table, which one statement may add, replace or delete.
#[test]
fn foreign_keys_to_the_same_table_match_sqlite() {
    let setup = [
        r#"PRAGMA foreign_keys = ON"#,
        r#"CREATE TABLE t(id INT PRIMARY KEY, k INT UNIQUE, p INT REFERENCES t(id))"#,
        r#"CREATE TABLE c(id INT PRIMARY KEY, k INT UNIQUE, p INT REFERENCES c(id) ON DELETE CASCADE)"#,
        r#"CREATE TABLE d(id INTEGER PRIMARY KEY, p INT REFERENCES d(id) DEFERRABLE INITIALLY DEFERRED)"#,
        r#"INSERT INTO t VALUES (1, 1, 2), (2, 2, 3), (3, 3, 1), (4, 4, 4), (6, 6, 2)"#,
        r#"INSERT INTO c SELECT * FROM t"#,
    ];
    let cases = [
        (r#"INSERT INTO d VALUES (1, 2), (2, 3), (3, 1)"#, r#""#),
        (
            r#"INSERT INTO d VALUES (4, 5), (5, 6)"#,
            r#"error: FOREIGN KEY constraint failed"#,
        ),
        (r#"SELECT * FROM d"#, r#""#),
        (
            r#"UPDATE OR REPLACE t SET k = 0"#,
            r#"error: FOREIGN KEY constraint failed"#,
        ),
        (
            r#"UPDATE OR REPLACE t SET k = k + 1"#,
            r#"error: FOREIGN KEY constraint failed"#,
        ),
        (
            r#"UPDATE OR REPLACE t SET k = 2 WHERE id = 3"#,
            r#"error: FOREIGN KEY constraint failed"#,
        ),
        (
            r#"UPDATE OR REPLACE t SET k = 1 WHERE id = 4"#,
            r#"error: FOREIGN KEY constraint failed"#,
        ),
        (
            r#"UPDATE OR REPLACE t SET k = 1, p = 4 WHERE id = 3"#,
            r#""#,
        ),
        (r#"SELECT * FROM t"#, r#"1,1,2; 2,2,3; 3,3,1; 4,4,4; 6,6,2"#),
        (
            r#"UPDATE OR REPLACE t SET k = 6, p = 4 WHERE id = 4"#,
            r#""#,
        ),
        (r#"SELECT * FROM t"#, r#"1,1,2; 2,2,3; 3,3,1; 4,4,4; 6,6,2"#),
        (
            r#"UPDATE t SET id = 9 WHERE id = 4"#,
            r#"error: FOREIGN KEY constraint failed"#,
        ),
        (
            r#"DELETE FROM t WHERE id = 1"#,
            r#"error: FOREIGN KEY constraint failed"#,
        ),
        (
            r#"DELETE FROM t WHERE id IN (1, 2, 3)"#,
            r#"error: FOREIGN KEY constraint failed"#,
        ),
        (r#"SELECT * FROM t"#, r#"1,1,2; 2,2,3; 3,3,1; 4,4,4; 6,6,2"#),
        (r#"UPDATE OR REPLACE c SET k = 2 WHERE id = 3"#, r#""#),
        (r#"SELECT * FROM c"#, r#"1,1,2; 2,2,3; 3,3,1; 4,4,4; 6,6,2"#),
        (
            r#"INSERT INTO c VALUES (5, 5, 4), (7, 7, 5), (8, 8, 8)"#,
            r#""#,
        ),
        (r#"UPDATE OR REPLACE c SET k = k + 1 WHERE id > 4"#, r#""#),
        (r#"SELECT * FROM c"#, r#"1,1,2; 2,2,3; 3,3,1; 4,4,4; 6,6,2"#),
        (r#"DELETE FROM c WHERE id = 4"#, r#""#),
        (r#"SELECT * FROM c"#, r#"1,1,2; 2,2,3; 3,3,1; 4,4,4; 6,6,2"#),
        (r#"PRAGMA foreign_key_check"#, r#""#),
        (r#"PRAGMA integrity_check"#, r#"'ok'"#),
    ];
    check(&setup, &cases, None);
}

/// Rows that triggers add to a table while rows of it move, which must not overwrite each other.
#[test]
fn triggers_that_insert_into_the_same_table_match_sqlite() {
    let setup = [
        r#"CREATE TABLE t(id INTEGER PRIMARY KEY, k INT, w TEXT)"#,
        r#"CREATE INDEX t_k ON t(k)"#,
        r#"CREATE TABLE a(id INTEGER PRIMARY KEY AUTOINCREMENT, k INT UNIQUE, w TEXT)"#,
        r#"CREATE TABLE log(n INTEGER PRIMARY KEY, w TEXT)"#,
        r#"CREATE TRIGGER t_u AFTER UPDATE ON t WHEN new.k < 100 BEGIN INSERT INTO t(k, w) VALUES (old.k + 100, 'copy of ' || old.id); END"#,
        r#"CREATE TRIGGER a_i AFTER INSERT ON a BEGIN INSERT INTO log(w) VALUES ('+' || new.id); END"#,
        r#"CREATE TRIGGER a_u BEFORE UPDATE ON a BEGIN INSERT INTO log(w) VALUES (old.id || '>' || new.w); INSERT INTO a(k, w) SELECT old.k + 1000, 'more' WHERE old.k < 1000; END"#,
        r#"CREATE TABLE v(id INTEGER PRIMARY KEY, k UNIQUE, a)"#,
        r#"CREATE TRIGGER v_u AFTER UPDATE ON v BEGIN INSERT INTO v(k, a) VALUES (NULL, 't' || old.id); END"#,
        r#"CREATE TABLE q(id INTEGER PRIMARY KEY, k INT UNIQUE, a)"#,
        r#"CREATE TABLE n(id INTEGER PRIMARY KEY AUTOINCREMENT, k INT UNIQUE, seen INT)"#,
        r#"CREATE TRIGGER q_u BEFORE UPDATE ON q BEGIN INSERT INTO q(k, a) VALUES (NULL, 't' || old.id); END"#,
        r#"INSERT INTO v VALUES (0, 0, 0), (1, 1, 1), (2, 2, 2), (3, 3, 3)"#,
        r#"INSERT INTO q SELECT * FROM v"#,
        r#"INSERT INTO t VALUES (1, 1, 'one'), (2, 2, 'two'), (3, 3, 'three')"#,
        r#"INSERT INTO a(k, w) VALUES (1, 'x'), (2, 'y')"#,
    ];
    let cases = [
        (
            r#"UPDATE t SET id = id + 10"#,
            r#"error: UNIQUE constraint failed: t.id"#,
        ),
        (r#"SELECT * FROM t"#, r#"1,1,'one'; 2,2,'two'; 3,3,'three'"#),
        (r#"SELECT k FROM t ORDER BY k"#, r#"1; 2; 3"#),
        (r#"PRAGMA integrity_check"#, r#"'ok'"#),
        (
            r#"INSERT INTO t VALUES (13, 5, 'upsert'), (40, 6, 'new') ON CONFLICT(id) DO UPDATE SET id = 50, w = excluded.w"#,
            r#""#,
        ),
        (r#"SELECT * FROM t"#, r#"1,1,'one'; 2,2,'two'; 3,3,'three'"#),
        (r#"INSERT INTO t(k) VALUES (200)"#, r#""#),
        (r#"UPDATE t SET id = 1000 - id WHERE k < 100"#, r#""#),
        (r#"SELECT * FROM t"#, r#"1,1,'one'; 2,2,'two'; 3,3,'three'"#),
        (r#"UPDATE OR REPLACE t SET id = 990 WHERE k = 2"#, r#""#),
        (r#"SELECT * FROM t"#, r#"1,1,'one'; 2,2,'two'; 3,3,'three'"#),
        (r#"PRAGMA integrity_check"#, r#"'ok'"#),
        (
            r#"INSERT INTO a(k, w) VALUES (1, 'z'), (3, 'z') ON CONFLICT(k) DO UPDATE SET w = 'again'"#,
            r#""#,
        ),
        (r#"SELECT * FROM a"#, r#"1,1,'x'; 2,2,'y'"#),
        (r#"SELECT * FROM log"#, r#"1,'+1'; 2,'+2'"#),
        (r#"REPLACE INTO a(k, w) VALUES (2, 'r'), (4, 'r')"#, r#""#),
        (r#"SELECT * FROM a"#, r#"1,1,'x'; 2,2,'y'"#),
        (r#"SELECT * FROM log"#, r#"1,'+1'; 2,'+2'"#),
        (r#"SELECT * FROM sqlite_sequence"#, r#"'a',2"#),
        (r#"UPDATE OR IGNORE v SET id = id + 4"#, r#""#),
        (r#"SELECT * FROM v"#, r#"0,0,0; 1,1,1; 2,2,2; 3,3,3"#),
        (
            r#"INSERT INTO n(k, seen) VALUES (1, 0), (2, 0), (1, 0) ON CONFLICT(k) DO UPDATE SET seen = (SELECT seq FROM sqlite_sequence WHERE name = 'n')"#,
            r#""#,
        ),
        (
            r#"INSERT INTO n(k) VALUES (1), (3), (1), (2), (4) ON CONFLICT(k) DO UPDATE SET seen = (SELECT seq FROM sqlite_sequence WHERE name = 'n') WHERE k = 1"#,
            r#""#,
        ),
        (r#"SELECT * FROM n"#, r#""#),
        (r#"INSERT OR IGNORE INTO n(k) VALUES (1), (5), (2)"#, r#""#),
        (r#"SELECT * FROM n"#, r#""#),
        (r#"SELECT * FROM sqlite_sequence"#, r#"'a',2"#),
        (
            r#"UPDATE v SET id = id + 10 WHERE id > 5 AND k NOTNULL"#,
            r#""#,
        ),
        (r#"SELECT * FROM v"#, r#"0,0,0; 1,1,1; 2,2,2; 3,3,3"#),
        (
            r#"UPDATE OR REPLACE v SET id = id + 3 WHERE k NOTNULL"#,
            r#""#,
        ),
        (r#"SELECT * FROM v"#, r#"0,0,0; 1,1,1; 2,2,2; 3,3,3"#),
        (r#"UPDATE OR IGNORE q SET id = id + 4"#, r#""#),
        (r#"SELECT * FROM q"#, r#"0,0,0; 1,1,1; 2,2,2; 3,3,3"#),
        (
            r#"UPDATE OR REPLACE q SET id = id + 5 WHERE k NOTNULL"#,
            r#""#,
        ),
        (r#"SELECT * FROM q"#, r#"0,0,0; 1,1,1; 2,2,2; 3,3,3"#),
        (
            r#"INSERT INTO q(id, k) VALUES (2, 90), (3, 90), (30, 0), (31, 1) ON CONFLICT DO UPDATE SET id = excluded.id + 60"#,
            r#"error: UNIQUE constraint failed: q.id"#,
        ),
        (r#"SELECT * FROM q"#, r#"0,0,0; 1,1,1; 2,2,2; 3,3,3"#),
        (r#"PRAGMA integrity_check"#, r#"'ok'"#),
    ];
    check(&setup, &cases, None);
}

/// Which `OR ...` applies to the statements of triggers, also of those that other triggers and foreign keys cause.
#[test]
fn conflict_handling_in_triggers_matches_sqlite() {
    let setup = [
        r#"PRAGMA recursive_triggers = ON"#,
        r#"PRAGMA foreign_keys = ON"#,
        r#"CREATE TABLE s(id INTEGER PRIMARY KEY, k INT UNIQUE)"#,
        r#"CREATE TABLE m(id INTEGER PRIMARY KEY, k INT UNIQUE, w)"#,
        r#"CREATE TABLE f(id INTEGER PRIMARY KEY, m INT REFERENCES m(id) ON DELETE CASCADE ON UPDATE CASCADE)"#,
        r#"CREATE TRIGGER m_i AFTER INSERT ON m BEGIN INSERT INTO s(k) VALUES (new.w); END"#,
        r#"CREATE TRIGGER m_d AFTER DELETE ON m BEGIN INSERT INTO s(k) VALUES (old.w); END"#,
        r#"CREATE TRIGGER m_u AFTER UPDATE ON m BEGIN INSERT OR IGNORE INTO s(k) VALUES (new.w); DELETE FROM f WHERE m = 77; END"#,
        r#"CREATE TRIGGER f_d AFTER DELETE ON f BEGIN INSERT INTO s(k) VALUES (old.id); END"#,
        r#"CREATE TABLE x(id INTEGER PRIMARY KEY)"#,
        r#"CREATE TABLE y(id INTEGER PRIMARY KEY)"#,
        r#"CREATE TABLE z(k INT UNIQUE, w)"#,
        r#"CREATE TRIGGER x_i AFTER INSERT ON x BEGIN DELETE FROM y WHERE id = new.id; END"#,
        r#"CREATE TRIGGER x_u AFTER UPDATE ON x BEGIN DELETE FROM y WHERE id = new.id; END"#,
        r#"CREATE TRIGGER y_d AFTER DELETE ON y BEGIN INSERT INTO z VALUES (1, 'plain'); END"#,
        r#"CREATE TRIGGER y_d2 AFTER DELETE ON y WHEN old.id > 5 BEGIN INSERT OR REPLACE INTO z VALUES (1, 'replaced'); END"#,
        r#"INSERT INTO y VALUES (1), (2), (3), (4)"#,
        r#"INSERT INTO z VALUES (1, 'first')"#,
        r#"INSERT INTO m VALUES (1, 1, 10), (2, 2, 20), (3, 3, 30)"#,
        r#"INSERT INTO f VALUES (100, 1), (101, 2), (102, 3)"#,
    ];
    let cases = [
        (
            r#"INSERT INTO m VALUES (4, 4, 10)"#,
            r#"error: UNIQUE constraint failed: s.k"#,
        ),
        (r#"INSERT OR IGNORE INTO m VALUES (4, 4, 10)"#, r#""#),
        (r#"SELECT * FROM m"#, r#"1,1,10; 2,2,20; 3,3,30"#),
        (r#"SELECT * FROM s"#, r#"1,10; 2,20; 3,30"#),
        (r#"INSERT OR REPLACE INTO m VALUES (5, 5, 20)"#, r#""#),
        (r#"SELECT * FROM s"#, r#"1,10; 2,20; 3,30"#),
        (
            r#"DELETE FROM m WHERE id = 1"#,
            r#"error: UNIQUE constraint failed: s.k"#,
        ),
        (r#"INSERT OR REPLACE INTO m VALUES (6, 1, 60)"#, r#""#),
        (r#"SELECT * FROM m"#, r#"1,1,10; 2,2,20; 3,3,30"#),
        (r#"SELECT * FROM s"#, r#"1,10; 2,20; 3,30"#),
        (r#"UPDATE OR IGNORE m SET k = 3 WHERE id = 2"#, r#""#),
        (r#"UPDATE OR REPLACE m SET k = 3 WHERE id = 2"#, r#""#),
        (r#"SELECT * FROM m"#, r#"1,1,10; 2,2,20; 3,3,30"#),
        (r#"SELECT * FROM f"#, r#"100,1; 101,2; 102,3"#),
        (r#"SELECT * FROM s"#, r#"1,10; 2,20; 3,30"#),
        (
            r#"UPDATE OR FAIL m SET w = 30"#,
            r#"error: UNIQUE constraint failed: s.k"#,
        ),
        (r#"SELECT * FROM m"#, r#"1,1,10; 2,2,20; 3,3,30"#),
        (r#"SELECT * FROM s"#, r#"1,10; 2,20; 3,30"#),
        (
            r#"INSERT INTO x VALUES (1)"#,
            r#"error: UNIQUE constraint failed: z.k"#,
        ),
        (
            r#"INSERT OR IGNORE INTO x VALUES (1)"#,
            r#"error: UNIQUE constraint failed: z.k"#,
        ),
        (
            r#"INSERT OR REPLACE INTO x VALUES (2)"#,
            r#"error: UNIQUE constraint failed: z.k"#,
        ),
        (r#"INSERT INTO x VALUES (9)"#, r#""#),
        (r#"UPDATE OR REPLACE x SET id = 3"#, r#""#),
        (r#"UPDATE OR IGNORE x SET id = 4"#, r#""#),
        (r#"SELECT * FROM x"#, r#""#),
        (r#"SELECT * FROM y"#, r#"1; 2; 3; 4"#),
        (r#"SELECT * FROM z"#, r#"1,'first'"#),
        (r#"PRAGMA integrity_check"#, r#"'ok'"#),
    ];
    check(&setup, &cases, None);
}

/// Subqueries of `SET` and `RETURNING` that do not depend on the row, while the statement or a trigger changes what they read.
#[test]
fn subqueries_run_once_or_per_row_like_sqlite() {
    let setup = [
        r#"CREATE TABLE t(id INTEGER PRIMARY KEY, a INT, b INT)"#,
        r#"CREATE TABLE u(id INTEGER PRIMARY KEY, n INT)"#,
        r#"CREATE INDEX u_n ON u(n)"#,
        r#"CREATE TRIGGER t_u AFTER UPDATE OF a ON t BEGIN INSERT INTO u(n) VALUES (new.a); END"#,
        r#"INSERT INTO t VALUES (1, 1, 1), (2, 2, 2), (3, 3, 3)"#,
        r#"INSERT INTO u VALUES (1, 1), (2, 5)"#,
    ];
    let cases = [
        (r#"UPDATE t SET a = (SELECT count(*) FROM u)"#, r#""#),
        (r#"SELECT * FROM t"#, r#"1,1,1; 2,2,2; 3,3,3"#),
        (
            r#"UPDATE t SET a = (SELECT count(*) FROM u WHERE n > t.b)"#,
            r#""#,
        ),
        (r#"SELECT * FROM t"#, r#"1,1,1; 2,2,2; 3,3,3"#),
        (
            r#"UPDATE t SET a = a + (SELECT max(n) FROM u) RETURNING id, a, (SELECT count(*) FROM u)"#,
            r#"1,6,2; 2,7,2; 3,8,2"#,
        ),
        (
            r#"UPDATE t SET a = id + 40, b = (id + 39 IN (SELECT n FROM u))"#,
            r#""#,
        ),
        (r#"SELECT * FROM t"#, r#"1,1,1; 2,2,2; 3,3,3"#),
        (r#"SELECT * FROM u"#, r#"1,1; 2,5"#),
        (
            r#"UPDATE t SET b = b + 1 RETURNING id, (SELECT sum(b) FROM t)"#,
            r#"1,7; 2,8; 3,9"#,
        ),
        (
            r#"UPDATE t SET b = b + 1 RETURNING id, (SELECT max(n) FROM u), (SELECT count(*) FROM u WHERE u.id = t.id)"#,
            r#"1,5,1; 2,5,1; 3,5,0"#,
        ),
        (
            r#"INSERT INTO t VALUES (4, 4, 4), (5, 5, 5) RETURNING id, (SELECT count(*) FROM t), EXISTS (SELECT 1 FROM u WHERE n = t.a)"#,
            r#"4,4,0; 5,5,1"#,
        ),
        (
            r#"INSERT INTO t VALUES (4, 0, 0), (6, 6, 6) ON CONFLICT DO UPDATE SET b = (SELECT count(*) FROM u) RETURNING *, (SELECT sum(b) FROM t)"#,
            r#"4,0,0,6; 6,6,6,12"#,
        ),
        (
            r#"DELETE FROM t WHERE id > 2 RETURNING id, (SELECT count(*) FROM t), (SELECT count(*) FROM u)"#,
            r#"3,2,2"#,
        ),
        (r#"SELECT * FROM t"#, r#"1,1,1; 2,2,2; 3,3,3"#),
        (r#"SELECT count(*) FROM u"#, r#"2"#),
    ];
    check(&setup, &cases, None);
}

/// `LIKE` and `GLOB` patterns that start with fixed text, over indexes of every kind.
#[test]
fn prefix_patterns_match_sqlite() {
    let setup = [
        r#"CREATE TABLE a(id INTEGER PRIMARY KEY, n TEXT, k INT)"#,
        r#"INSERT INTO a(n, k) VALUES ('ab', 0), ('AB', 1), ('abc', 2), ('Abd', 0), ('aB', 1), ('a', 2), ('A', 0), ('b', 1), ('ba', 2), ('a%c', 0), ('a[x', 1), ('a\d', 2), ('z', 0), ('Z9', 1), ('{', 2), ('@home', 0), ('`x', 1), ('12', 2), ('1.5', 0), ('', 1), (' a', 2), ('é', 0), ('éa', 1), ('É', 2), ('�', 0), ('￿', 1), ('￾1', 2), ('퟿', 0), ('😀', 1), (NULL, 2), (x'6162', 0), (x'ff', 1), ('ab ', 2), ('abC', 0)"#,
        r#"CREATE INDEX a1 ON a(n COLLATE NOCASE)"#,
        r#"CREATE INDEX a2 ON a(n)"#,
        r#"CREATE TABLE b(id INTEGER PRIMARY KEY, n TEXT COLLATE NOCASE, k INT)"#,
        r#"INSERT INTO b(n, k) VALUES ('ab', 0), ('AB', 1), ('abc', 2), ('Abd', 0), ('aB', 1), ('a', 2), ('A', 0), ('b', 1), ('ba', 2), ('a%c', 0), ('a[x', 1), ('a\d', 2), ('z', 0), ('Z9', 1), ('{', 2), ('@home', 0), ('`x', 1), ('12', 2), ('1.5', 0), ('', 1), (' a', 2), ('é', 0), ('éa', 1), ('É', 2), ('�', 0), ('￿', 1), ('￾1', 2), ('퟿', 0), ('😀', 1), (NULL, 2), (x'6162', 0), (x'ff', 1), ('ab ', 2), ('abC', 0)"#,
        r#"CREATE INDEX b1 ON b(n DESC)"#,
        r#"CREATE TABLE c(id INTEGER PRIMARY KEY, n TEXT COLLATE RTRIM, k INT)"#,
        r#"INSERT INTO c(n, k) VALUES ('ab', 0), ('AB', 1), ('abc', 2), ('Abd', 0), ('aB', 1), ('a', 2), ('A', 0), ('b', 1), ('ba', 2), ('a%c', 0), ('a[x', 1), ('a\d', 2), ('z', 0), ('Z9', 1), ('{', 2), ('@home', 0), ('`x', 1), ('12', 2), ('1.5', 0), ('', 1), (' a', 2), ('é', 0), ('éa', 1), ('É', 2), ('�', 0), ('￿', 1), ('￾1', 2), ('퟿', 0), ('😀', 1), (NULL, 2), (x'6162', 0), (x'ff', 1), ('ab ', 2), ('abC', 0)"#,
        r#"CREATE INDEX c1 ON c(k, n COLLATE NOCASE)"#,
        r#"CREATE INDEX c2 ON c(n)"#,
        r#"CREATE TABLE d(id INTEGER PRIMARY KEY, n , k INT)"#,
        r#"INSERT INTO d(n, k) VALUES ('ab', 0), ('AB', 1), ('abc', 2), ('Abd', 0), ('aB', 1), ('a', 2), ('A', 0), ('b', 1), ('ba', 2), ('a%c', 0), ('a[x', 1), ('a\d', 2), ('z', 0), ('Z9', 1), ('{', 2), ('@home', 0), ('`x', 1), ('12', 2), ('1.5', 0), ('', 1), (' a', 2), ('é', 0), ('éa', 1), ('É', 2), ('�', 0), ('￿', 1), ('￾1', 2), ('퟿', 0), ('😀', 1), (NULL, 2), (x'6162', 0), (x'ff', 1), ('ab ', 2), ('abC', 0)"#,
        r#"CREATE INDEX d1 ON d(n COLLATE NOCASE)"#,
        r#"CREATE TABLE e(n TEXT COLLATE NOCASE PRIMARY KEY, k INT) WITHOUT ROWID"#,
        r#"INSERT OR IGNORE INTO e SELECT CAST(n AS TEXT), k FROM a WHERE n IS NOT NULL"#,
    ];
    let cases = [
        (
            r#"SELECT id FROM a WHERE n LIKE 'ab%' ORDER BY id"#,
            r#"1; 2; 3; 4; 5; 31; 33; 34"#,
        ),
        (
            r#"SELECT id FROM a WHERE n LIKE 'AB%' ORDER BY id"#,
            r#"1; 2; 3; 4; 5; 31; 33; 34"#,
        ),
        (
            r#"SELECT id FROM a WHERE n LIKE 'a%b' ORDER BY id"#,
            r#"1; 2; 5; 31"#,
        ),
        (
            r#"SELECT id FROM a WHERE n LIKE 'ab_' ORDER BY id"#,
            r#"3; 4; 33; 34"#,
        ),
        (
            r#"SELECT id FROM a WHERE n LIKE 'ab' ORDER BY id"#,
            r#"1; 2; 5; 31"#,
        ),
        (
            r#"SELECT id FROM a WHERE n LIKE 'a[%' ORDER BY id"#,
            r#"11"#,
        ),
        (
            r#"SELECT id FROM a WHERE n LIKE 'z%' ORDER BY id"#,
            r#"13; 14"#,
        ),
        (r#"SELECT id FROM a WHERE n LIKE '{%' ORDER BY id"#, r#"15"#),
        (r#"SELECT id FROM a WHERE n LIKE '@%' ORDER BY id"#, r#"16"#),
        (
            r#"SELECT id FROM a WHERE n LIKE '1%' ORDER BY id"#,
            r#"18; 19"#,
        ),
        (
            r#"SELECT id FROM a WHERE n LIKE '%' ORDER BY id"#,
            r#"1; 2; 3; 4; 5; 6; 7; 8; 9; 10; 11; 12; 13; 14; 15; 16; 17; 18; 19; 20; 21; 22; 23; 24; 25; 26; 27; 28; 29; 31; 32; 33; 34"#,
        ),
        (r#"SELECT id FROM a WHERE n LIKE '' ORDER BY id"#, r#"20"#),
        (
            r#"SELECT id FROM a WHERE n LIKE 'a\%%' ESCAPE '\' ORDER BY id"#,
            r#"10"#,
        ),
        (
            r#"SELECT id FROM a WHERE n LIKE 'aa%%' ESCAPE 'a' ORDER BY id"#,
            r#"1; 2; 3; 4; 5; 6; 7; 10; 11; 12; 31; 33; 34"#,
        ),
        (
            r#"SELECT id FROM a WHERE n LIKE 'é%' ORDER BY id"#,
            r#"22; 23"#,
        ),
        (r#"SELECT id FROM a WHERE n LIKE 'É%' ORDER BY id"#, r#"24"#),
        (
            r#"SELECT id FROM a WHERE n LIKE '�%' ORDER BY id"#,
            r#"25; 32"#,
        ),
        (r#"SELECT id FROM a WHERE n LIKE '￿%' ORDER BY id"#, r#"26"#),
        (r#"SELECT id FROM a WHERE n LIKE '퟿%' ORDER BY id"#, r#"28"#),
        (
            r#"SELECT id FROM a WHERE n LIKE 'ab' || '%' ORDER BY id"#,
            r#"1; 2; 3; 4; 5; 31; 33; 34"#,
        ),
        (
            r#"SELECT id FROM a WHERE n NOT LIKE 'a%' ORDER BY id"#,
            r#"8; 9; 13; 14; 15; 16; 17; 18; 19; 20; 21; 22; 23; 24; 25; 26; 27; 28; 29; 32"#,
        ),
        (
            r#"SELECT id FROM a WHERE n GLOB 'ab*' ORDER BY id"#,
            r#"1; 3; 31; 33; 34"#,
        ),
        (r#"SELECT id FROM a WHERE n GLOB 'AB*' ORDER BY id"#, r#"2"#),
        (
            r#"SELECT id FROM a WHERE n GLOB 'a[bB]*' ORDER BY id"#,
            r#"1; 3; 5; 31; 33; 34"#,
        ),
        (
            r#"SELECT id FROM a WHERE n GLOB 'a?*' ORDER BY id"#,
            r#"1; 3; 5; 10; 11; 12; 31; 33; 34"#,
        ),
        (r#"SELECT id FROM a WHERE n GLOB '￿*' ORDER BY id"#, r#"26"#),
        (
            r#"SELECT id FROM a WHERE n LIKE 'a%' AND n LIKE '%b' ORDER BY id"#,
            r#"1; 2; 5; 31"#,
        ),
        (
            r#"SELECT id FROM a WHERE n LIKE 'a%' AND k = 1 ORDER BY id"#,
            r#"2; 5; 11"#,
        ),
        (
            r#"SELECT id FROM a WHERE n LIKE 'a%' AND n > 'ab' ORDER BY id"#,
            r#"3; 31; 33; 34"#,
        ),
        (r#"SELECT id FROM a WHERE n LIKE NULL ORDER BY id"#, r#""#),
        (
            r#"SELECT id FROM a WHERE n LIKE 'a%' OR n LIKE 'b%' ORDER BY id"#,
            r#"1; 2; 3; 4; 5; 6; 7; 8; 9; 10; 11; 12; 31; 33; 34"#,
        ),
        (
            r#"SELECT id FROM b WHERE n LIKE 'ab%' ORDER BY id"#,
            r#"1; 2; 3; 4; 5; 31; 33; 34"#,
        ),
        (
            r#"SELECT id FROM b WHERE n LIKE 'AB%' ORDER BY id"#,
            r#"1; 2; 3; 4; 5; 31; 33; 34"#,
        ),
        (
            r#"SELECT id FROM b WHERE n LIKE 'a%b' ORDER BY id"#,
            r#"1; 2; 5; 31"#,
        ),
        (
            r#"SELECT id FROM b WHERE n LIKE 'ab_' ORDER BY id"#,
            r#"3; 4; 33; 34"#,
        ),
        (
            r#"SELECT id FROM b WHERE n LIKE 'ab' ORDER BY id"#,
            r#"1; 2; 5; 31"#,
        ),
        (
            r#"SELECT id FROM b WHERE n LIKE 'a[%' ORDER BY id"#,
            r#"11"#,
        ),
        (
            r#"SELECT id FROM b WHERE n LIKE 'z%' ORDER BY id"#,
            r#"13; 14"#,
        ),
        (r#"SELECT id FROM b WHERE n LIKE '{%' ORDER BY id"#, r#"15"#),
        (r#"SELECT id FROM b WHERE n LIKE '@%' ORDER BY id"#, r#"16"#),
        (
            r#"SELECT id FROM b WHERE n LIKE '1%' ORDER BY id"#,
            r#"18; 19"#,
        ),
        (
            r#"SELECT id FROM b WHERE n LIKE '%' ORDER BY id"#,
            r#"1; 2; 3; 4; 5; 6; 7; 8; 9; 10; 11; 12; 13; 14; 15; 16; 17; 18; 19; 20; 21; 22; 23; 24; 25; 26; 27; 28; 29; 31; 32; 33; 34"#,
        ),
        (r#"SELECT id FROM b WHERE n LIKE '' ORDER BY id"#, r#"20"#),
        (
            r#"SELECT id FROM b WHERE n LIKE 'a\%%' ESCAPE '\' ORDER BY id"#,
            r#"10"#,
        ),
        (
            r#"SELECT id FROM b WHERE n LIKE 'aa%%' ESCAPE 'a' ORDER BY id"#,
            r#"1; 2; 3; 4; 5; 6; 7; 10; 11; 12; 31; 33; 34"#,
        ),
        (
            r#"SELECT id FROM b WHERE n LIKE 'é%' ORDER BY id"#,
            r#"22; 23"#,
        ),
        (r#"SELECT id FROM b WHERE n LIKE 'É%' ORDER BY id"#, r#"24"#),
        (
            r#"SELECT id FROM b WHERE n LIKE '�%' ORDER BY id"#,
            r#"25; 32"#,
        ),
        (r#"SELECT id FROM b WHERE n LIKE '￿%' ORDER BY id"#, r#"26"#),
        (r#"SELECT id FROM b WHERE n LIKE '퟿%' ORDER BY id"#, r#"28"#),
        (
            r#"SELECT id FROM b WHERE n LIKE 'ab' || '%' ORDER BY id"#,
            r#"1; 2; 3; 4; 5; 31; 33; 34"#,
        ),
        (
            r#"SELECT id FROM b WHERE n NOT LIKE 'a%' ORDER BY id"#,
            r#"8; 9; 13; 14; 15; 16; 17; 18; 19; 20; 21; 22; 23; 24; 25; 26; 27; 28; 29; 32"#,
        ),
        (
            r#"SELECT id FROM b WHERE n GLOB 'ab*' ORDER BY id"#,
            r#"1; 3; 31; 33; 34"#,
        ),
        (r#"SELECT id FROM b WHERE n GLOB 'AB*' ORDER BY id"#, r#"2"#),
        (
            r#"SELECT id FROM b WHERE n GLOB 'a[bB]*' ORDER BY id"#,
            r#"1; 3; 5; 31; 33; 34"#,
        ),
        (
            r#"SELECT id FROM b WHERE n GLOB 'a?*' ORDER BY id"#,
            r#"1; 3; 5; 10; 11; 12; 31; 33; 34"#,
        ),
        (r#"SELECT id FROM b WHERE n GLOB '￿*' ORDER BY id"#, r#"26"#),
        (
            r#"SELECT id FROM b WHERE n LIKE 'a%' AND n LIKE '%b' ORDER BY id"#,
            r#"1; 2; 5; 31"#,
        ),
        (
            r#"SELECT id FROM b WHERE n LIKE 'a%' AND k = 1 ORDER BY id"#,
            r#"2; 5; 11"#,
        ),
        (
            r#"SELECT id FROM b WHERE n LIKE 'a%' AND n > 'ab' ORDER BY id"#,
            r#"3; 4; 31; 33; 34"#,
        ),
        (r#"SELECT id FROM b WHERE n LIKE NULL ORDER BY id"#, r#""#),
        (
            r#"SELECT id FROM b WHERE n LIKE 'a%' OR n LIKE 'b%' ORDER BY id"#,
            r#"1; 2; 3; 4; 5; 6; 7; 8; 9; 10; 11; 12; 31; 33; 34"#,
        ),
        (
            r#"SELECT id FROM c WHERE n LIKE 'ab%' ORDER BY id"#,
            r#"1; 2; 3; 4; 5; 31; 33; 34"#,
        ),
        (
            r#"SELECT id FROM c WHERE n LIKE 'AB%' ORDER BY id"#,
            r#"1; 2; 3; 4; 5; 31; 33; 34"#,
        ),
        (
            r#"SELECT id FROM c WHERE n LIKE 'a%b' ORDER BY id"#,
            r#"1; 2; 5; 31"#,
        ),
        (
            r#"SELECT id FROM c WHERE n LIKE 'ab_' ORDER BY id"#,
            r#"3; 4; 33; 34"#,
        ),
        (
            r#"SELECT id FROM c WHERE n LIKE 'ab' ORDER BY id"#,
            r#"1; 2; 5; 31"#,
        ),
        (
            r#"SELECT id FROM c WHERE n LIKE 'a[%' ORDER BY id"#,
            r#"11"#,
        ),
        (
            r#"SELECT id FROM c WHERE n LIKE 'z%' ORDER BY id"#,
            r#"13; 14"#,
        ),
        (r#"SELECT id FROM c WHERE n LIKE '{%' ORDER BY id"#, r#"15"#),
        (r#"SELECT id FROM c WHERE n LIKE '@%' ORDER BY id"#, r#"16"#),
        (
            r#"SELECT id FROM c WHERE n LIKE '1%' ORDER BY id"#,
            r#"18; 19"#,
        ),
        (
            r#"SELECT id FROM c WHERE n LIKE '%' ORDER BY id"#,
            r#"1; 2; 3; 4; 5; 6; 7; 8; 9; 10; 11; 12; 13; 14; 15; 16; 17; 18; 19; 20; 21; 22; 23; 24; 25; 26; 27; 28; 29; 31; 32; 33; 34"#,
        ),
        (r#"SELECT id FROM c WHERE n LIKE '' ORDER BY id"#, r#"20"#),
        (
            r#"SELECT id FROM c WHERE n LIKE 'a\%%' ESCAPE '\' ORDER BY id"#,
            r#"10"#,
        ),
        (
            r#"SELECT id FROM c WHERE n LIKE 'aa%%' ESCAPE 'a' ORDER BY id"#,
            r#"1; 2; 3; 4; 5; 6; 7; 10; 11; 12; 31; 33; 34"#,
        ),
        (
            r#"SELECT id FROM c WHERE n LIKE 'é%' ORDER BY id"#,
            r#"22; 23"#,
        ),
        (r#"SELECT id FROM c WHERE n LIKE 'É%' ORDER BY id"#, r#"24"#),
        (
            r#"SELECT id FROM c WHERE n LIKE '�%' ORDER BY id"#,
            r#"25; 32"#,
        ),
        (r#"SELECT id FROM c WHERE n LIKE '￿%' ORDER BY id"#, r#"26"#),
        (r#"SELECT id FROM c WHERE n LIKE '퟿%' ORDER BY id"#, r#"28"#),
        (
            r#"SELECT id FROM c WHERE n LIKE 'ab' || '%' ORDER BY id"#,
            r#"1; 2; 3; 4; 5; 31; 33; 34"#,
        ),
        (
            r#"SELECT id FROM c WHERE n NOT LIKE 'a%' ORDER BY id"#,
            r#"8; 9; 13; 14; 15; 16; 17; 18; 19; 20; 21; 22; 23; 24; 25; 26; 27; 28; 29; 32"#,
        ),
        (
            r#"SELECT id FROM c WHERE n GLOB 'ab*' ORDER BY id"#,
            r#"1; 3; 31; 33; 34"#,
        ),
        (r#"SELECT id FROM c WHERE n GLOB 'AB*' ORDER BY id"#, r#"2"#),
        (
            r#"SELECT id FROM c WHERE n GLOB 'a[bB]*' ORDER BY id"#,
            r#"1; 3; 5; 31; 33; 34"#,
        ),
        (
            r#"SELECT id FROM c WHERE n GLOB 'a?*' ORDER BY id"#,
            r#"1; 3; 5; 10; 11; 12; 31; 33; 34"#,
        ),
        (r#"SELECT id FROM c WHERE n GLOB '￿*' ORDER BY id"#, r#"26"#),
        (
            r#"SELECT id FROM c WHERE n LIKE 'a%' AND n LIKE '%b' ORDER BY id"#,
            r#"1; 2; 5; 31"#,
        ),
        (
            r#"SELECT id FROM c WHERE n LIKE 'a%' AND k = 1 ORDER BY id"#,
            r#"2; 5; 11"#,
        ),
        (
            r#"SELECT id FROM c WHERE n LIKE 'a%' AND n > 'ab' ORDER BY id"#,
            r#"3; 31; 34"#,
        ),
        (r#"SELECT id FROM c WHERE n LIKE NULL ORDER BY id"#, r#""#),
        (
            r#"SELECT id FROM c WHERE n LIKE 'a%' OR n LIKE 'b%' ORDER BY id"#,
            r#"1; 2; 3; 4; 5; 6; 7; 8; 9; 10; 11; 12; 31; 33; 34"#,
        ),
        (
            r#"SELECT id FROM d WHERE n LIKE 'ab%' ORDER BY id"#,
            r#"1; 2; 3; 4; 5; 31; 33; 34"#,
        ),
        (
            r#"SELECT id FROM d WHERE n LIKE 'AB%' ORDER BY id"#,
            r#"1; 2; 3; 4; 5; 31; 33; 34"#,
        ),
        (
            r#"SELECT id FROM d WHERE n LIKE 'a%b' ORDER BY id"#,
            r#"1; 2; 5; 31"#,
        ),
        (
            r#"SELECT id FROM d WHERE n LIKE 'ab_' ORDER BY id"#,
            r#"3; 4; 33; 34"#,
        ),
        (
            r#"SELECT id FROM d WHERE n LIKE 'ab' ORDER BY id"#,
            r#"1; 2; 5; 31"#,
        ),
        (
            r#"SELECT id FROM d WHERE n LIKE 'a[%' ORDER BY id"#,
            r#"11"#,
        ),
        (
            r#"SELECT id FROM d WHERE n LIKE 'z%' ORDER BY id"#,
            r#"13; 14"#,
        ),
        (r#"SELECT id FROM d WHERE n LIKE '{%' ORDER BY id"#, r#"15"#),
        (r#"SELECT id FROM d WHERE n LIKE '@%' ORDER BY id"#, r#"16"#),
        (
            r#"SELECT id FROM d WHERE n LIKE '1%' ORDER BY id"#,
            r#"18; 19"#,
        ),
        (
            r#"SELECT id FROM d WHERE n LIKE '%' ORDER BY id"#,
            r#"1; 2; 3; 4; 5; 6; 7; 8; 9; 10; 11; 12; 13; 14; 15; 16; 17; 18; 19; 20; 21; 22; 23; 24; 25; 26; 27; 28; 29; 31; 32; 33; 34"#,
        ),
        (r#"SELECT id FROM d WHERE n LIKE '' ORDER BY id"#, r#"20"#),
        (
            r#"SELECT id FROM d WHERE n LIKE 'a\%%' ESCAPE '\' ORDER BY id"#,
            r#"10"#,
        ),
        (
            r#"SELECT id FROM d WHERE n LIKE 'aa%%' ESCAPE 'a' ORDER BY id"#,
            r#"1; 2; 3; 4; 5; 6; 7; 10; 11; 12; 31; 33; 34"#,
        ),
        (
            r#"SELECT id FROM d WHERE n LIKE 'é%' ORDER BY id"#,
            r#"22; 23"#,
        ),
        (r#"SELECT id FROM d WHERE n LIKE 'É%' ORDER BY id"#, r#"24"#),
        (
            r#"SELECT id FROM d WHERE n LIKE '�%' ORDER BY id"#,
            r#"25; 32"#,
        ),
        (r#"SELECT id FROM d WHERE n LIKE '￿%' ORDER BY id"#, r#"26"#),
        (r#"SELECT id FROM d WHERE n LIKE '퟿%' ORDER BY id"#, r#"28"#),
        (
            r#"SELECT id FROM d WHERE n LIKE 'ab' || '%' ORDER BY id"#,
            r#"1; 2; 3; 4; 5; 31; 33; 34"#,
        ),
        (
            r#"SELECT id FROM d WHERE n NOT LIKE 'a%' ORDER BY id"#,
            r#"8; 9; 13; 14; 15; 16; 17; 18; 19; 20; 21; 22; 23; 24; 25; 26; 27; 28; 29; 32"#,
        ),
        (
            r#"SELECT id FROM d WHERE n GLOB 'ab*' ORDER BY id"#,
            r#"1; 3; 31; 33; 34"#,
        ),
        (r#"SELECT id FROM d WHERE n GLOB 'AB*' ORDER BY id"#, r#"2"#),
        (
            r#"SELECT id FROM d WHERE n GLOB 'a[bB]*' ORDER BY id"#,
            r#"1; 3; 5; 31; 33; 34"#,
        ),
        (
            r#"SELECT id FROM d WHERE n GLOB 'a?*' ORDER BY id"#,
            r#"1; 3; 5; 10; 11; 12; 31; 33; 34"#,
        ),
        (r#"SELECT id FROM d WHERE n GLOB '￿*' ORDER BY id"#, r#"26"#),
        (
            r#"SELECT id FROM d WHERE n LIKE 'a%' AND n LIKE '%b' ORDER BY id"#,
            r#"1; 2; 5; 31"#,
        ),
        (
            r#"SELECT id FROM d WHERE n LIKE 'a%' AND k = 1 ORDER BY id"#,
            r#"2; 5; 11"#,
        ),
        (
            r#"SELECT id FROM d WHERE n LIKE 'a%' AND n > 'ab' ORDER BY id"#,
            r#"3; 31; 33; 34"#,
        ),
        (r#"SELECT id FROM d WHERE n LIKE NULL ORDER BY id"#, r#""#),
        (
            r#"SELECT id FROM d WHERE n LIKE 'a%' OR n LIKE 'b%' ORDER BY id"#,
            r#"1; 2; 3; 4; 5; 6; 7; 8; 9; 10; 11; 12; 31; 33; 34"#,
        ),
        (
            r#"SELECT n FROM e WHERE n LIKE 'ab%' ORDER BY n"#,
            r#"'ab'; 'ab '; 'abc'; 'Abd'"#,
        ),
        (
            r#"SELECT n FROM e WHERE n LIKE 'AB%' ORDER BY n"#,
            r#"'ab'; 'ab '; 'abc'; 'Abd'"#,
        ),
        (
            r#"SELECT n FROM e WHERE n LIKE 'a%b' ORDER BY n"#,
            r#"'ab'"#,
        ),
        (
            r#"SELECT n FROM e WHERE n LIKE 'ab_' ORDER BY n"#,
            r#"'ab '; 'abc'; 'Abd'"#,
        ),
        (r#"SELECT n FROM e WHERE n LIKE 'ab' ORDER BY n"#, r#"'ab'"#),
        (
            r#"SELECT n FROM e WHERE n LIKE 'a[%' ORDER BY n"#,
            r#"'a[x'"#,
        ),
        (
            r#"SELECT n FROM e WHERE n LIKE 'z%' ORDER BY n"#,
            r#"'z'; 'Z9'"#,
        ),
        (r#"SELECT n FROM e WHERE n LIKE '{%' ORDER BY n"#, r#"'{'"#),
        (
            r#"SELECT n FROM e WHERE n LIKE '@%' ORDER BY n"#,
            r#"'@home'"#,
        ),
        (
            r#"SELECT n FROM e WHERE n LIKE '1%' ORDER BY n"#,
            r#"'1.5'; '12'"#,
        ),
        (
            r#"SELECT n FROM e WHERE n LIKE '%' ORDER BY n"#,
            r#"''; ' a'; '1.5'; '12'; '@home'; '`x'; 'a'; 'a%c'; 'a[x'; 'a\d'; 'ab'; 'ab '; 'abc'; 'Abd'; 'b'; 'ba'; 'z'; 'Z9'; '{'; 'É'; 'é'; 'éa'; '퟿'; '�'; '￾1'; '￿'; '😀'; '�'"#,
        ),
        (r#"SELECT n FROM e WHERE n LIKE '' ORDER BY n"#, r#"''"#),
        (
            r#"SELECT n FROM e WHERE n LIKE 'a\%%' ESCAPE '\' ORDER BY n"#,
            r#"'a%c'"#,
        ),
        (
            r#"SELECT n FROM e WHERE n LIKE 'aa%%' ESCAPE 'a' ORDER BY n"#,
            r#"'a'; 'a%c'; 'a[x'; 'a\d'; 'ab'; 'ab '; 'abc'; 'Abd'"#,
        ),
        (
            r#"SELECT n FROM e WHERE n LIKE 'é%' ORDER BY n"#,
            r#"'é'; 'éa'"#,
        ),
        (r#"SELECT n FROM e WHERE n LIKE 'É%' ORDER BY n"#, r#"'É'"#),
        (r#"UPDATE a SET k = k + 10 WHERE n LIKE 'ab%'"#, r#""#),
        (r#"SELECT id, k FROM a WHERE k > 9"#, r#""#),
        (r#"DELETE FROM b WHERE n LIKE 'a%'"#, r#""#),
        (
            r#"SELECT id FROM b"#,
            r#"1; 10; 11; 12; 13; 14; 15; 16; 17; 18; 19; 2; 20; 21; 22; 23; 24; 25; 26; 27; 28; 29; 3; 30; 31; 32; 33; 34; 4; 5; 6; 7; 8; 9"#,
        ),
        (
            r#"SELECT a.id, c.id FROM a LEFT JOIN c ON c.n LIKE 'ab%' AND c.k = a.k ORDER BY 1, 2"#,
            r#"1,1; 1,4; 1,31; 1,34; 2,2; 2,5; 3,3; 3,33; 4,1; 4,4; 4,31; 4,34; 5,2; 5,5; 6,3; 6,33; 7,1; 7,4; 7,31; 7,34; 8,2; 8,5; 9,3; 9,33; 10,1; 10,4; 10,31; 10,34; 11,2; 11,5; 12,3; 12,33; 13,1; 13,4; 13,31; 13,34; 14,2; 14,5; 15,3; 15,33; 16,1; 16,4; 16,31; 16,34; 17,2; 17,5; 18,3; 18,33; 19,1; 19,4; 19,31; 19,34; 20,2; 20,5; 21,3; 21,33; 22,1; 22,4; 22,31; 22,34; 23,2; 23,5; 24,3; 24,33; 25,1; 25,4; 25,31; 25,34; 26,2; 26,5; 27,3; 27,33; 28,1; 28,4; 28,31; 28,34; 29,2; 29,5; 30,3; 30,33; 31,1; 31,4; 31,31; 31,34; 32,2; 32,5; 33,3; 33,33; 34,1; 34,4; 34,31; 34,34"#,
        ),
        (r#"PRAGMA case_sensitive_like = ON"#, r#""#),
        (
            r#"SELECT id FROM a WHERE n LIKE 'ab%' ORDER BY id"#,
            r#"1; 2; 3; 4; 5; 31; 33; 34"#,
        ),
        (
            r#"SELECT id FROM a WHERE n LIKE 'AB%' ORDER BY id"#,
            r#"1; 2; 3; 4; 5; 31; 33; 34"#,
        ),
        (
            r#"SELECT id FROM a WHERE n LIKE 'a%b' ORDER BY id"#,
            r#"1; 2; 5; 31"#,
        ),
        (
            r#"SELECT id FROM a WHERE n LIKE 'ab_' ORDER BY id"#,
            r#"3; 4; 33; 34"#,
        ),
        (
            r#"SELECT id FROM c WHERE n LIKE 'ab%' ORDER BY id"#,
            r#"1; 2; 3; 4; 5; 31; 33; 34"#,
        ),
        (
            r#"SELECT id FROM c WHERE n LIKE 'AB%' ORDER BY id"#,
            r#"1; 2; 3; 4; 5; 31; 33; 34"#,
        ),
        (
            r#"SELECT id FROM c WHERE n LIKE 'a%b' ORDER BY id"#,
            r#"1; 2; 5; 31"#,
        ),
        (
            r#"SELECT id FROM c WHERE n LIKE 'ab_' ORDER BY id"#,
            r#"3; 4; 33; 34"#,
        ),
        (r#"PRAGMA case_sensitive_like = OFF"#, r#""#),
    ];
    check(&setup, &cases, None);
}

/// `ORDER BY` takes the first result column of a name, and that may be one of the `*`.
#[test]
fn order_by_a_name_after_a_star_matches_sqlite() {
    let setup = [
        r#"CREATE TABLE q(id INTEGER PRIMARY KEY, a INT, b INT)"#,
        r#"INSERT INTO q VALUES (1, 5, 9), (2, 4, 7), (3, 3, 8), (4, 2, 1), (5, 1, 2)"#,
        r#"CREATE INDEX q_a ON q(a)"#,
        r#"CREATE TABLE r(x INT, y INT)"#,
        r#"INSERT INTO r VALUES (1, 3), (2, 2), (3, 1)"#,
    ];
    let cases = [
        (
            r#"SELECT *, id b FROM q ORDER BY b LIMIT 2"#,
            r#"4,2,1,4; 5,1,2,5"#,
        ),
        (
            r#"SELECT *, id b FROM q ORDER BY b DESC LIMIT 2"#,
            r#"1,5,9,1; 3,3,8,3"#,
        ),
        (
            r#"SELECT *, id b FROM q ORDER BY b, a LIMIT 3 OFFSET 1"#,
            r#"5,1,2,5; 2,4,7,2; 3,3,8,3"#,
        ),
        (
            r#"SELECT *, id b FROM q ORDER BY b"#,
            r#"4,2,1,4; 5,1,2,5; 2,4,7,2; 3,3,8,3; 1,5,9,1"#,
        ),
        (
            r#"SELECT *, a b FROM q ORDER BY b LIMIT 2"#,
            r#"4,2,1,2; 5,1,2,1"#,
        ),
        (
            r#"SELECT *, a b FROM q ORDER BY b DESC LIMIT 2"#,
            r#"1,5,9,5; 3,3,8,3"#,
        ),
        (
            r#"SELECT *, a b FROM q ORDER BY b, a LIMIT 3 OFFSET 1"#,
            r#"5,1,2,1; 2,4,7,4; 3,3,8,3"#,
        ),
        (
            r#"SELECT *, a b FROM q ORDER BY b"#,
            r#"4,2,1,2; 5,1,2,1; 2,4,7,4; 3,3,8,3; 1,5,9,5"#,
        ),
        (
            r#"SELECT q.*, id b FROM q WHERE a > 0 ORDER BY b LIMIT 2"#,
            r#"4,2,1,4; 5,1,2,5"#,
        ),
        (
            r#"SELECT q.*, id b FROM q WHERE a > 0 ORDER BY b DESC LIMIT 2"#,
            r#"1,5,9,1; 3,3,8,3"#,
        ),
        (
            r#"SELECT q.*, id b FROM q WHERE a > 0 ORDER BY b, a LIMIT 3 OFFSET 1"#,
            r#"5,1,2,5; 2,4,7,2; 3,3,8,3"#,
        ),
        (
            r#"SELECT q.*, id b FROM q WHERE a > 0 ORDER BY b"#,
            r#"4,2,1,4; 5,1,2,5; 2,4,7,2; 3,3,8,3; 1,5,9,1"#,
        ),
        (
            r#"SELECT id b, * FROM q ORDER BY b LIMIT 2"#,
            r#"1,1,5,9; 2,2,4,7"#,
        ),
        (
            r#"SELECT id b, * FROM q ORDER BY b DESC LIMIT 2"#,
            r#"5,5,1,2; 4,4,2,1"#,
        ),
        (
            r#"SELECT id b, * FROM q ORDER BY b, a LIMIT 3 OFFSET 1"#,
            r#"2,2,4,7; 3,3,3,8; 4,4,2,1"#,
        ),
        (
            r#"SELECT id b, * FROM q ORDER BY b"#,
            r#"1,1,5,9; 2,2,4,7; 3,3,3,8; 4,4,2,1; 5,5,1,2"#,
        ),
        (
            r#"SELECT *, -b AS b FROM q ORDER BY b LIMIT 2"#,
            r#"4,2,1,-1; 5,1,2,-2"#,
        ),
        (
            r#"SELECT *, -b AS b FROM q ORDER BY b DESC LIMIT 2"#,
            r#"1,5,9,-9; 3,3,8,-8"#,
        ),
        (
            r#"SELECT *, -b AS b FROM q ORDER BY b, a LIMIT 3 OFFSET 1"#,
            r#"5,1,2,-2; 2,4,7,-7; 3,3,8,-8"#,
        ),
        (
            r#"SELECT *, -b AS b FROM q ORDER BY b"#,
            r#"4,2,1,-1; 5,1,2,-2; 2,4,7,-7; 3,3,8,-8; 1,5,9,-9"#,
        ),
        (
            r#"SELECT *, a AS other FROM q ORDER BY other LIMIT 2"#,
            r#"5,1,2,1; 4,2,1,2"#,
        ),
        (
            r#"SELECT *, a AS other FROM q ORDER BY other DESC LIMIT 2 OFFSET 1"#,
            r#"2,4,7,4; 3,3,8,3"#,
        ),
        (
            r#"SELECT *, id AS b FROM q WHERE a IN (1, 2, 3) ORDER BY b LIMIT 2"#,
            r#"4,2,1,4; 5,1,2,5"#,
        ),
        (
            r#"SELECT *, id AS b FROM q WHERE a IN (1, 2, 3) ORDER BY b DESC LIMIT 2"#,
            r#"3,3,8,3; 5,1,2,5"#,
        ),
        (
            r#"SELECT *, id AS b FROM q WHERE a IN (1, 2, 3) ORDER BY b, a LIMIT 3 OFFSET 1"#,
            r#"5,1,2,5; 3,3,8,3"#,
        ),
        (
            r#"SELECT *, id AS b FROM q WHERE a IN (1, 2, 3) ORDER BY b"#,
            r#"4,2,1,4; 5,1,2,5; 3,3,8,3"#,
        ),
        (
            r#"SELECT DISTINCT *, id b FROM q ORDER BY b LIMIT 2"#,
            r#"4,2,1,4; 5,1,2,5"#,
        ),
        (
            r#"SELECT DISTINCT *, id b FROM q ORDER BY b DESC LIMIT 2"#,
            r#"1,5,9,1; 3,3,8,3"#,
        ),
        (
            r#"SELECT DISTINCT *, id b FROM q ORDER BY b, a LIMIT 3 OFFSET 1"#,
            r#"5,1,2,5; 2,4,7,2; 3,3,8,3"#,
        ),
        (
            r#"SELECT DISTINCT *, id b FROM q ORDER BY b"#,
            r#"4,2,1,4; 5,1,2,5; 2,4,7,2; 3,3,8,3; 1,5,9,1"#,
        ),
        (
            r#"SELECT r.*, q.id AS y FROM r JOIN q ON q.id = r.x ORDER BY y LIMIT 2"#,
            r#"3,1,3; 2,2,2"#,
        ),
        (
            r#"SELECT r.*, q.a AS z FROM r JOIN q ON q.id = r.x ORDER BY z LIMIT 2"#,
            r#"3,1,3; 2,2,4"#,
        ),
        (
            r#"SELECT r.*, q.a AS b FROM r JOIN q ON q.id = r.x ORDER BY b LIMIT 2"#,
            r#"3,1,3; 2,2,4"#,
        ),
        (
            r#"SELECT *, id AS b FROM (SELECT * FROM q) ORDER BY b LIMIT 2"#,
            r#"4,2,1,4; 5,1,2,5"#,
        ),
        (
            r#"WITH w AS (SELECT * FROM q) SELECT *, id AS b FROM w ORDER BY b LIMIT 2"#,
            r#"4,2,1,4; 5,1,2,5"#,
        ),
        (
            r#"SELECT r.x, (SELECT q.b FROM q WHERE q.a > r.x ORDER BY b LIMIT 1) FROM r"#,
            r#"1,1; 2,7; 3,7"#,
        ),
    ];
    check(&setup, &cases, None);
}

/// `ORDER BY ... LIMIT` where an index finds many of the rows, but in another order.
#[test]
fn first_rows_of_a_wide_lookup_match_sqlite() {
    let setup = [
        r#"CREATE TABLE w(id INTEGER PRIMARY KEY, n TEXT COLLATE NOCASE, k INT, ts INT)"#,
        r#"WITH RECURSIVE s(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM s WHERE i < 600) INSERT INTO w SELECT i, char(97 + i * 7 % 26) || i, i % 3, i * 37 % 601 FROM s"#,
        r#"CREATE INDEX w_n ON w(n)"#,
        r#"CREATE INDEX w_k ON w(k)"#,
        r#"CREATE INDEX w_ts ON w(ts)"#,
        r#"CREATE INDEX w_kn ON w(k, n)"#,
    ];
    let cases = [
        (
            r#"SELECT id, ts FROM w WHERE n >= 'a' ORDER BY id LIMIT 3"#,
            r#"1,37; 2,74; 3,111"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE n >= 'a' ORDER BY id LIMIT 5 OFFSET 7"#,
            r#"8,296; 9,333; 10,370; 11,407; 12,444"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE n >= 'a' ORDER BY id DESC LIMIT 3"#,
            r#"600,564; 599,527; 598,490"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE n >= 'a' ORDER BY id DESC LIMIT 5 OFFSET 7"#,
            r#"593,305; 592,268; 591,231; 590,194; 589,157"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE n >= 'a' ORDER BY ts LIMIT 3"#,
            r#"65,1; 130,2; 195,3"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE n >= 'a' ORDER BY ts LIMIT 5 OFFSET 7"#,
            r#"520,8; 585,9; 49,10; 114,11; 179,12"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE n >= 'a' ORDER BY ts DESC LIMIT 3"#,
            r#"536,600; 471,599; 406,598"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE n >= 'a' ORDER BY ts DESC LIMIT 5 OFFSET 7"#,
            r#"81,593; 16,592; 552,591; 487,590; 422,589"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE n >= 'a' ORDER BY ts DESC, id LIMIT 3"#,
            r#"536,600; 471,599; 406,598"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE n >= 'a' ORDER BY ts DESC, id LIMIT 5 OFFSET 7"#,
            r#"81,593; 16,592; 552,591; 487,590; 422,589"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE n >= 'a' ORDER BY ts, n DESC LIMIT 3"#,
            r#"65,1; 130,2; 195,3"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE n >= 'a' ORDER BY ts, n DESC LIMIT 5 OFFSET 7"#,
            r#"520,8; 585,9; 49,10; 114,11; 179,12"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE n >= 'a' ORDER BY n, id LIMIT 3"#,
            r#"104,242; 130,2; 156,363"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE n >= 'a' ORDER BY n, id LIMIT 5 OFFSET 7"#,
            r#"260,4; 286,365; 312,125; 338,486; 364,246"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE n >= 'a' ORDER BY k, id LIMIT 3"#,
            r#"3,111; 6,222; 9,333"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE n >= 'a' ORDER BY k, id LIMIT 5 OFFSET 7"#,
            r#"24,287; 27,398; 30,509; 33,19; 36,130"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE n > 'b' AND n < 'n' ORDER BY id LIMIT 3"#,
            r#"1,37; 4,148; 5,185"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE n > 'b' AND n < 'n' ORDER BY id LIMIT 5 OFFSET 7"#,
            r#"16,592; 19,102; 20,139; 23,250; 24,287"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE n > 'b' AND n < 'n' ORDER BY id DESC LIMIT 3"#,
            r#"599,527; 596,416; 595,379"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE n > 'b' AND n < 'n' ORDER BY id DESC LIMIT 5 OFFSET 7"#,
            r#"584,573; 581,462; 580,425; 577,314; 576,277"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE n > 'b' AND n < 'n' ORDER BY ts LIMIT 3"#,
            r#"49,10; 179,12; 309,14"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE n > 'b' AND n < 'n' ORDER BY ts LIMIT 5 OFFSET 7"#,
            r#"358,24; 488,26; 82,29; 212,31; 342,33"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE n > 'b' AND n < 'n' ORDER BY ts DESC LIMIT 3"#,
            r#"536,600; 406,598; 276,596"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE n > 'b' AND n < 'n' ORDER BY ts DESC LIMIT 5 OFFSET 7"#,
            r#"227,586; 97,584; 503,581; 373,579; 243,577"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE n > 'b' AND n < 'n' ORDER BY ts DESC, id LIMIT 3"#,
            r#"536,600; 406,598; 276,596"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE n > 'b' AND n < 'n' ORDER BY ts DESC, id LIMIT 5 OFFSET 7"#,
            r#"227,586; 97,584; 503,581; 373,579; 243,577"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE n > 'b' AND n < 'n' ORDER BY ts, n DESC LIMIT 3"#,
            r#"49,10; 179,12; 309,14"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE n > 'b' AND n < 'n' ORDER BY ts, n DESC LIMIT 5 OFFSET 7"#,
            r#"358,24; 488,26; 82,29; 212,31; 342,33"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE n > 'b' AND n < 'n' ORDER BY n, id LIMIT 3"#,
            r#"119,196; 145,557; 15,555"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE n > 'b' AND n < 'n' ORDER BY n, id LIMIT 5 OFFSET 7"#,
            r#"275,559; 301,319; 327,79; 353,440; 379,200"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE n > 'b' AND n < 'n' ORDER BY k, id LIMIT 3"#,
            r#"9,333; 12,444; 15,555"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE n > 'b' AND n < 'n' ORDER BY k, id LIMIT 5 OFFSET 7"#,
            r#"45,463; 57,306; 60,417; 72,260; 75,371"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE n LIKE 'a%' ORDER BY id LIMIT 3"#,
            r#"26,361; 52,121; 78,482"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE n LIKE 'a%' ORDER BY id LIMIT 5 OFFSET 7"#,
            r#"208,484; 234,244; 260,4; 286,365; 312,125"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE n LIKE 'a%' ORDER BY id DESC LIMIT 3"#,
            r#"598,490; 572,129; 546,369"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE n LIKE 'a%' ORDER BY id DESC LIMIT 5 OFFSET 7"#,
            r#"416,367; 390,6; 364,246; 338,486; 312,125"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE n LIKE 'a%' ORDER BY ts LIMIT 3"#,
            r#"130,2; 260,4; 390,6"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE n LIKE 'a%' ORDER BY ts LIMIT 5 OFFSET 7"#,
            r#"442,127; 572,129; 104,242; 234,244; 364,246"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE n LIKE 'a%' ORDER BY ts DESC LIMIT 3"#,
            r#"598,490; 468,488; 338,486"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE n LIKE 'a%' ORDER BY ts DESC LIMIT 5 OFFSET 7"#,
            r#"286,365; 156,363; 26,361; 494,248; 364,246"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE n LIKE 'a%' ORDER BY ts DESC, id LIMIT 3"#,
            r#"598,490; 468,488; 338,486"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE n LIKE 'a%' ORDER BY ts DESC, id LIMIT 5 OFFSET 7"#,
            r#"286,365; 156,363; 26,361; 494,248; 364,246"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE n LIKE 'a%' ORDER BY ts, n DESC LIMIT 3"#,
            r#"130,2; 260,4; 390,6"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE n LIKE 'a%' ORDER BY ts, n DESC LIMIT 5 OFFSET 7"#,
            r#"442,127; 572,129; 104,242; 234,244; 364,246"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE n LIKE 'a%' ORDER BY n, id LIMIT 3"#,
            r#"104,242; 130,2; 156,363"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE n LIKE 'a%' ORDER BY n, id LIMIT 5 OFFSET 7"#,
            r#"260,4; 286,365; 312,125; 338,486; 364,246"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE n LIKE 'a%' ORDER BY k, id LIMIT 3"#,
            r#"78,482; 156,363; 234,244"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE n LIKE 'a%' ORDER BY k, id LIMIT 5 OFFSET 7"#,
            r#"52,121; 130,2; 208,484; 286,365; 364,246"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE k = 1 ORDER BY id LIMIT 3"#,
            r#"1,37; 4,148; 7,259"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE k = 1 ORDER BY id LIMIT 5 OFFSET 7"#,
            r#"22,213; 25,324; 28,435; 31,546; 34,56"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE k = 1 ORDER BY id DESC LIMIT 3"#,
            r#"598,490; 595,379; 592,268"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE k = 1 ORDER BY id DESC LIMIT 5 OFFSET 7"#,
            r#"577,314; 574,203; 571,92; 568,582; 565,471"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE k = 1 ORDER BY ts LIMIT 3"#,
            r#"130,2; 325,5; 520,8"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE k = 1 ORDER BY ts LIMIT 5 OFFSET 7"#,
            r#"358,24; 553,27; 82,29; 277,32; 472,35"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE k = 1 ORDER BY ts DESC LIMIT 3"#,
            r#"406,598; 211,595; 16,592"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE k = 1 ORDER BY ts DESC LIMIT 5 OFFSET 7"#,
            r#"373,579; 178,576; 454,571; 259,568; 64,565"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE k = 1 ORDER BY ts DESC, id LIMIT 3"#,
            r#"406,598; 211,595; 16,592"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE k = 1 ORDER BY ts DESC, id LIMIT 5 OFFSET 7"#,
            r#"373,579; 178,576; 454,571; 259,568; 64,565"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE k = 1 ORDER BY ts, n DESC LIMIT 3"#,
            r#"130,2; 325,5; 520,8"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE k = 1 ORDER BY ts, n DESC LIMIT 5 OFFSET 7"#,
            r#"358,24; 553,27; 82,29; 277,32; 472,35"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE k = 1 ORDER BY n, id LIMIT 3"#,
            r#"130,2; 208,484; 286,365"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE k = 1 ORDER BY n, id LIMIT 5 OFFSET 7"#,
            r#"598,490; 145,557; 223,438; 301,319; 379,200"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE k = 1 ORDER BY k, id LIMIT 3"#,
            r#"1,37; 4,148; 7,259"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE k = 1 ORDER BY k, id LIMIT 5 OFFSET 7"#,
            r#"22,213; 25,324; 28,435; 31,546; 34,56"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE k = 1 AND n >= 'c' ORDER BY id LIMIT 3"#,
            r#"1,37; 4,148; 7,259"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE k = 1 AND n >= 'c' ORDER BY id LIMIT 5 OFFSET 7"#,
            r#"22,213; 25,324; 28,435; 31,546; 34,56"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE k = 1 AND n >= 'c' ORDER BY id DESC LIMIT 3"#,
            r#"595,379; 592,268; 589,157"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE k = 1 AND n >= 'c' ORDER BY id DESC LIMIT 5 OFFSET 7"#,
            r#"574,203; 571,92; 568,582; 565,471; 562,360"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE k = 1 AND n >= 'c' ORDER BY ts LIMIT 3"#,
            r#"325,5; 49,10; 244,13"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE k = 1 AND n >= 'c' ORDER BY ts LIMIT 5 OFFSET 7"#,
            r#"82,29; 277,32; 472,35; 1,37; 196,40"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE k = 1 AND n >= 'c' ORDER BY ts DESC LIMIT 3"#,
            r#"406,598; 211,595; 16,592"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE k = 1 AND n >= 'c' ORDER BY ts DESC LIMIT 5 OFFSET 7"#,
            r#"373,579; 178,576; 454,571; 259,568; 64,565"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE k = 1 AND n >= 'c' ORDER BY ts DESC, id LIMIT 3"#,
            r#"406,598; 211,595; 16,592"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE k = 1 AND n >= 'c' ORDER BY ts DESC, id LIMIT 5 OFFSET 7"#,
            r#"373,579; 178,576; 454,571; 259,568; 64,565"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE k = 1 AND n >= 'c' ORDER BY ts, n DESC LIMIT 3"#,
            r#"325,5; 49,10; 244,13"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE k = 1 AND n >= 'c' ORDER BY ts, n DESC LIMIT 5 OFFSET 7"#,
            r#"82,29; 277,32; 472,35; 1,37; 196,40"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE k = 1 AND n >= 'c' ORDER BY n, id LIMIT 3"#,
            r#"160,511; 238,392; 316,273"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE k = 1 AND n >= 'c' ORDER BY n, id LIMIT 5 OFFSET 7"#,
            r#"82,29; 175,465; 19,102; 253,346; 331,227"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE k = 1 AND n >= 'c' ORDER BY k, id LIMIT 3"#,
            r#"1,37; 4,148; 7,259"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE k = 1 AND n >= 'c' ORDER BY k, id LIMIT 5 OFFSET 7"#,
            r#"22,213; 25,324; 28,435; 31,546; 34,56"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE k > 0 ORDER BY id LIMIT 3"#,
            r#"1,37; 2,74; 4,148"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE k > 0 ORDER BY id LIMIT 5 OFFSET 7"#,
            r#"11,407; 13,481; 14,518; 16,592; 17,28"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE k > 0 ORDER BY id DESC LIMIT 3"#,
            r#"599,527; 598,490; 596,416"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE k > 0 ORDER BY id DESC LIMIT 5 OFFSET 7"#,
            r#"589,157; 587,83; 586,46; 584,573; 583,536"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE k > 0 ORDER BY ts LIMIT 3"#,
            r#"65,1; 130,2; 260,4"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE k > 0 ORDER BY ts LIMIT 5 OFFSET 7"#,
            r#"179,12; 244,13; 374,15; 439,16; 569,18"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE k > 0 ORDER BY ts DESC LIMIT 3"#,
            r#"536,600; 406,598; 341,597"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE k > 0 ORDER BY ts DESC LIMIT 5 OFFSET 7"#,
            r#"422,589; 292,587; 227,586; 97,584; 32,583"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE k > 0 ORDER BY ts DESC, id LIMIT 3"#,
            r#"536,600; 406,598; 341,597"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE k > 0 ORDER BY ts DESC, id LIMIT 5 OFFSET 7"#,
            r#"422,589; 292,587; 227,586; 97,584; 32,583"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE k > 0 ORDER BY ts, n DESC LIMIT 3"#,
            r#"65,1; 130,2; 260,4"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE k > 0 ORDER BY ts, n DESC LIMIT 5 OFFSET 7"#,
            r#"179,12; 244,13; 374,15; 439,16; 569,18"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE k > 0 ORDER BY n, id LIMIT 3"#,
            r#"104,242; 130,2; 182,123"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE k > 0 ORDER BY n, id LIMIT 5 OFFSET 7"#,
            r#"338,486; 364,246; 416,367; 442,127; 494,248"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE k > 0 ORDER BY k, id LIMIT 3"#,
            r#"1,37; 4,148; 7,259"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE k > 0 ORDER BY k, id LIMIT 5 OFFSET 7"#,
            r#"22,213; 25,324; 28,435; 31,546; 34,56"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE n < 'c' ORDER BY id LIMIT 3"#,
            r#"15,555; 26,361; 41,315"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE n < 'c' ORDER BY id LIMIT 5 OFFSET 7"#,
            r#"104,242; 119,196; 130,2; 145,557; 156,363"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE n < 'c' ORDER BY id DESC LIMIT 3"#,
            r#"598,490; 587,83; 572,129"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE n < 'c' ORDER BY id DESC LIMIT 5 OFFSET 7"#,
            r#"509,202; 494,248; 483,442; 468,488; 457,81"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE n < 'c' ORDER BY ts LIMIT 3"#,
            r#"130,2; 260,4; 390,6"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE n < 'c' ORDER BY ts LIMIT 5 OFFSET 7"#,
            r#"457,81; 587,83; 52,121; 182,123; 312,125"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE n < 'c' ORDER BY ts DESC LIMIT 3"#,
            r#"535,563; 405,561; 275,559"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE n < 'c' ORDER BY ts DESC LIMIT 5 OFFSET 7"#,
            r#"338,486; 208,484; 78,482; 483,442; 353,440"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE n < 'c' ORDER BY ts DESC, id LIMIT 3"#,
            r#"535,563; 405,561; 275,559"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE n < 'c' ORDER BY ts DESC, id LIMIT 5 OFFSET 7"#,
            r#"338,486; 208,484; 78,482; 483,442; 353,440"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE n < 'c' ORDER BY ts, n DESC LIMIT 3"#,
            r#"130,2; 260,4; 390,6"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE n < 'c' ORDER BY ts, n DESC LIMIT 5 OFFSET 7"#,
            r#"457,81; 587,83; 52,121; 182,123; 312,125"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE n < 'c' ORDER BY n, id LIMIT 3"#,
            r#"104,242; 130,2; 156,363"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE n < 'c' ORDER BY n, id LIMIT 5 OFFSET 7"#,
            r#"260,4; 286,365; 312,125; 338,486; 364,246"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE n < 'c' ORDER BY k, id LIMIT 3"#,
            r#"15,555; 78,482; 93,436"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE n < 'c' ORDER BY k, id LIMIT 5 OFFSET 7"#,
            r#"312,125; 327,79; 390,6; 405,561; 468,488"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE n >= 'x' ORDER BY id LIMIT 3"#,
            r#"7,259; 11,407; 22,213"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE n >= 'x' ORDER BY id LIMIT 5 OFFSET 7"#,
            r#"63,528; 74,334; 85,140; 89,288; 100,94"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE n >= 'x' ORDER BY id DESC LIMIT 3"#,
            r#"594,342; 583,536; 579,388"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE n >= 'x' ORDER BY id DESC LIMIT 5 OFFSET 7"#,
            r#"531,415; 527,267; 516,461; 505,54; 501,507"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE n >= 'x' ORDER BY ts LIMIT 3"#,
            r#"33,19; 163,21; 293,23"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE n >= 'x' ORDER BY ts LIMIT 5 OFFSET 7"#,
            r#"375,52; 505,54; 100,94; 230,96; 360,98"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE n >= 'x' ORDER BY ts DESC LIMIT 3"#,
            r#"568,582; 438,580; 308,578"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE n >= 'x' ORDER BY ts DESC LIMIT 5 OFFSET 7"#,
            r#"323,532; 193,530; 63,528; 501,507; 371,505"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE n >= 'x' ORDER BY ts DESC, id LIMIT 3"#,
            r#"568,582; 438,580; 308,578"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE n >= 'x' ORDER BY ts DESC, id LIMIT 5 OFFSET 7"#,
            r#"323,532; 193,530; 63,528; 501,507; 371,505"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE n >= 'x' ORDER BY ts, n DESC LIMIT 3"#,
            r#"33,19; 163,21; 293,23"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE n >= 'x' ORDER BY ts, n DESC LIMIT 5 OFFSET 7"#,
            r#"375,52; 505,54; 100,94; 230,96; 360,98"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE n >= 'x' ORDER BY n, id LIMIT 3"#,
            r#"111,501; 137,261; 163,21"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE n >= 'x' ORDER BY n, id LIMIT 5 OFFSET 7"#,
            r#"293,23; 319,384; 33,19; 345,144; 371,505"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE n >= 'x' ORDER BY k, id LIMIT 3"#,
            r#"33,19; 48,574; 63,528"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE n >= 'x' ORDER BY k, id LIMIT 5 OFFSET 7"#,
            r#"204,336; 219,290; 267,263; 282,217; 297,171"#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE k = 9 ORDER BY id LIMIT 3"#,
            r#""#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE k = 9 ORDER BY id LIMIT 5 OFFSET 7"#,
            r#""#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE k = 9 ORDER BY id DESC LIMIT 3"#,
            r#""#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE k = 9 ORDER BY id DESC LIMIT 5 OFFSET 7"#,
            r#""#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE k = 9 ORDER BY ts LIMIT 3"#,
            r#""#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE k = 9 ORDER BY ts LIMIT 5 OFFSET 7"#,
            r#""#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE k = 9 ORDER BY ts DESC LIMIT 3"#,
            r#""#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE k = 9 ORDER BY ts DESC LIMIT 5 OFFSET 7"#,
            r#""#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE k = 9 ORDER BY ts DESC, id LIMIT 3"#,
            r#""#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE k = 9 ORDER BY ts DESC, id LIMIT 5 OFFSET 7"#,
            r#""#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE k = 9 ORDER BY ts, n DESC LIMIT 3"#,
            r#""#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE k = 9 ORDER BY ts, n DESC LIMIT 5 OFFSET 7"#,
            r#""#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE k = 9 ORDER BY n, id LIMIT 3"#,
            r#""#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE k = 9 ORDER BY n, id LIMIT 5 OFFSET 7"#,
            r#""#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE k = 9 ORDER BY k, id LIMIT 3"#,
            r#""#,
        ),
        (
            r#"SELECT id, ts FROM w WHERE k = 9 ORDER BY k, id LIMIT 5 OFFSET 7"#,
            r#""#,
        ),
    ];
    check(&setup, &cases, None);
}

/// `DISTINCT`, `count(DISTINCT ...)` and `GROUP BY` over columns with an index.
#[test]
fn different_values_of_indexed_columns_match_sqlite() {
    let setup = [
        r#"CREATE TABLE t(id INTEGER PRIMARY KEY, a, b TEXT COLLATE NOCASE, c INT, d INT)"#,
        r#"WITH RECURSIVE s(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM s WHERE i < 419) INSERT INTO t(a, b, c, d) SELECT CASE i % 12 WHEN 0 THEN 'a' WHEN 1 THEN 'A' WHEN 2 THEN 'b' WHEN 3 THEN 'a ' WHEN 4 THEN 1 WHEN 5 THEN 1.0 WHEN 6 THEN '1' WHEN 7 THEN NULL WHEN 8 THEN x'61' WHEN 9 THEN 2.5 WHEN 10 THEN 'B' WHEN 11 THEN -3 END, CASE i % 5 WHEN 0 THEN 'x' WHEN 1 THEN 'X' WHEN 2 THEN 'y' WHEN 3 THEN NULL ELSE 'x ' END, i % 4, i / 2 FROM s"#,
        r#"CREATE INDEX t_a ON t(a)"#,
        r#"CREATE INDEX t_b ON t(b DESC)"#,
        r#"CREATE INDEX t_c ON t(c, a)"#,
        r#"CREATE INDEX t_c2 ON t(c)"#,
        r#"CREATE INDEX t_d ON t(d)"#,
    ];
    let cases = [
        (
            r#"SELECT DISTINCT a FROM t ORDER BY a, typeof(a)"#,
            r#"NULL; -3; 1; 2.5; '1'; 'A'; 'B'; 'a'; 'a '; 'b'; x[61]"#,
        ),
        (
            r#"SELECT count(*) FROM (SELECT DISTINCT a FROM t)"#,
            r#"11"#,
        ),
        (
            r#"SELECT count(DISTINCT a), count(*), count(a) FROM t"#,
            r#"10,420,385"#,
        ),
        (r#"SELECT count(DISTINCT a COLLATE NOCASE) FROM t"#, r#"8"#),
        (
            r#"SELECT a, count(*) FROM t GROUP BY a ORDER BY a, 2"#,
            r#"NULL,35; -3,35; 1,70; 2.5,35; '1',35; 'A',35; 'B',35; 'a',35; 'a ',35; 'b',35; x[61],35"#,
        ),
        (
            r#"SELECT a, count(a), count(DISTINCT a) FROM t GROUP BY 1 ORDER BY 1, 2"#,
            r#"NULL,0,0; -3,35,1; 1,70,1; 2.5,35,1; '1',35,1; 'A',35,1; 'B',35,1; 'a',35,1; 'a ',35,1; 'b',35,1; x[61],35,1"#,
        ),
        (
            r#"SELECT a, count(*) FROM t GROUP BY a HAVING count(*) > 34 ORDER BY count(*) DESC, a"#,
            r#"1,70; NULL,35; -3,35; 2.5,35; '1',35; 'A',35; 'B',35; 'a',35; 'a ',35; 'b',35; x[61],35"#,
        ),
        (
            r#"SELECT count(*) FROM t GROUP BY a COLLATE NOCASE ORDER BY 1"#,
            r#"35; 35; 35; 35; 35; 35; 70; 70; 70"#,
        ),
        (
            r#"SELECT min(a), max(a), count(*) FROM t"#,
            r#"-3,x[61],420"#,
        ),
        (
            r#"SELECT sum(DISTINCT a), total(DISTINCT a) FROM t"#,
            r#"1.5,1.5"#,
        ),
        (
            r#"SELECT count(*) FROM (SELECT DISTINCT a FROM t NOT INDEXED)"#,
            r#"11"#,
        ),
        (
            r#"SELECT count(*) FILTER (WHERE a > 1), count(DISTINCT a) FROM t"#,
            r#"280,10"#,
        ),
        (
            r#"SELECT DISTINCT a FROM t WHERE d > 100 ORDER BY a, typeof(a)"#,
            r#"NULL; -3; 1; 2.5; '1'; 'A'; 'B'; 'a'; 'a '; 'b'; x[61]"#,
        ),
        (r#"SELECT count(*) FROM (SELECT DISTINCT b FROM t)"#, r#"4"#),
        (
            r#"SELECT count(DISTINCT b), count(*), count(b) FROM t"#,
            r#"3,420,336"#,
        ),
        (r#"SELECT count(DISTINCT b COLLATE NOCASE) FROM t"#, r#"3"#),
        (
            r#"SELECT b, count(*) FROM t GROUP BY b ORDER BY b, 2"#,
            r#"NULL,84; 'x',168; 'x ',84; 'y',84"#,
        ),
        (
            r#"SELECT b, count(b), count(DISTINCT b) FROM t GROUP BY 1 ORDER BY 1, 2"#,
            r#"NULL,0,0; 'x',168,1; 'x ',84,1; 'y',84,1"#,
        ),
        (
            r#"SELECT b, count(*) FROM t GROUP BY b HAVING count(*) > 34 ORDER BY count(*) DESC, b"#,
            r#"'x',168; NULL,84; 'x ',84; 'y',84"#,
        ),
        (
            r#"SELECT count(*) FROM t GROUP BY b COLLATE NOCASE ORDER BY 1"#,
            r#"84; 84; 84; 168"#,
        ),
        (
            r#"SELECT min(b), max(b), count(*) FROM t"#,
            r#"'x','y',420"#,
        ),
        (
            r#"SELECT sum(DISTINCT b), total(DISTINCT b) FROM t"#,
            r#"0.0,0.0"#,
        ),
        (
            r#"SELECT count(*) FROM (SELECT DISTINCT b FROM t NOT INDEXED)"#,
            r#"4"#,
        ),
        (
            r#"SELECT count(*) FILTER (WHERE b > 1), count(DISTINCT b) FROM t"#,
            r#"336,3"#,
        ),
        (
            r#"SELECT DISTINCT b FROM t WHERE d > 100 ORDER BY b, typeof(b)"#,
            r#"NULL; 'x'; 'x '; 'y'"#,
        ),
        (
            r#"SELECT DISTINCT c FROM t ORDER BY c, typeof(c)"#,
            r#"0; 1; 2; 3"#,
        ),
        (r#"SELECT count(*) FROM (SELECT DISTINCT c FROM t)"#, r#"4"#),
        (
            r#"SELECT count(DISTINCT c), count(*), count(c) FROM t"#,
            r#"4,420,420"#,
        ),
        (r#"SELECT count(DISTINCT c COLLATE NOCASE) FROM t"#, r#"4"#),
        (
            r#"SELECT c, count(*) FROM t GROUP BY c ORDER BY c, 2"#,
            r#"0,105; 1,105; 2,105; 3,105"#,
        ),
        (
            r#"SELECT c, count(c), count(DISTINCT c) FROM t GROUP BY 1 ORDER BY 1, 2"#,
            r#"0,105,1; 1,105,1; 2,105,1; 3,105,1"#,
        ),
        (
            r#"SELECT c, count(*) FROM t GROUP BY c HAVING count(*) > 34 ORDER BY count(*) DESC, c"#,
            r#"0,105; 1,105; 2,105; 3,105"#,
        ),
        (
            r#"SELECT count(*) FROM t GROUP BY c COLLATE NOCASE ORDER BY 1"#,
            r#"105; 105; 105; 105"#,
        ),
        (r#"SELECT min(c), max(c), count(*) FROM t"#, r#"0,3,420"#),
        (
            r#"SELECT sum(DISTINCT c), total(DISTINCT c) FROM t"#,
            r#"6,6.0"#,
        ),
        (
            r#"SELECT count(*) FROM (SELECT DISTINCT c FROM t NOT INDEXED)"#,
            r#"4"#,
        ),
        (
            r#"SELECT count(*) FILTER (WHERE c > 1), count(DISTINCT c) FROM t"#,
            r#"210,4"#,
        ),
        (
            r#"SELECT DISTINCT c FROM t WHERE d > 100 ORDER BY c, typeof(c)"#,
            r#"0; 1; 2; 3"#,
        ),
        (
            r#"SELECT count(DISTINCT d), count(DISTINCT id) FROM t"#,
            r#"210,420"#,
        ),
        (
            r#"SELECT d, count(*) FROM t GROUP BY d ORDER BY 2 DESC, 1 LIMIT 5"#,
            r#"0,2; 1,2; 2,2; 3,2; 4,2"#,
        ),
        (
            r#"SELECT count(*) FROM (SELECT DISTINCT d FROM t)"#,
            r#"210"#,
        ),
        (r#"DELETE FROM t WHERE c = 1"#, r#""#),
        (
            r#"SELECT c, count(*) FROM t GROUP BY c ORDER BY c"#,
            r#"0,105; 1,105; 2,105; 3,105"#,
        ),
        (r#"SELECT count(DISTINCT c) FROM t"#, r#"4"#),
        (r#"DELETE FROM t"#, r#""#),
        (r#"SELECT DISTINCT c FROM t"#, r#"0; 1; 2; 3"#),
        (
            r#"SELECT count(DISTINCT c), count(*), max(c) FROM t"#,
            r#"4,420,3"#,
        ),
        (
            r#"SELECT c, count(*) FROM t GROUP BY c"#,
            r#"0,105; 1,105; 2,105; 3,105"#,
        ),
    ];
    check(&setup, &cases, None);
}

/// `NEW.x` and `OLD.x` are compared as they are, without the type of their column, except for the rowid.
#[test]
fn comparisons_with_new_and_old_match_sqlite() {
    let setup = [
        r#"CREATE TABLE t(id INTEGER PRIMARY KEY, s TEXT, n INT, u, r REAL)"#,
        r#"CREATE VIEW v AS SELECT * FROM t"#,
        r#"CREATE TABLE o(s TEXT, n INT, u, k TEXT COLLATE NOCASE, hit)"#,
        r#"CREATE INDEX o_s ON o(s)"#,
        r#"CREATE UNIQUE INDEX o_k ON o(k)"#,
        r#"CREATE INDEX o_u ON o(u, n)"#,
        r#"INSERT INTO o VALUES ('5', 5, 5, '5', 0), ('05', 5, '5', '05', 0), ('5.0', 6, 5.0, '5.0', 0), (NULL, NULL, NULL, NULL, 0)"#,
        r#"CREATE TABLE l(x)"#,
    ];
    let cases = [
        (
            r#"CREATE TRIGGER g AFTER INSERT ON t BEGIN UPDATE o SET hit = 1 WHERE s = new.s; END; INSERT INTO t VALUES (5, '5', 5, 5, 5)"#,
            r#"-> '1,0,0,0',NULL"#,
        ),
        (
            r#"CREATE TRIGGER g AFTER INSERT ON t BEGIN UPDATE o SET hit = 1 WHERE s = new.n; END; INSERT INTO t VALUES (5, '5', 5, 5, 5)"#,
            r#"-> '1,0,0,0',NULL"#,
        ),
        (
            r#"CREATE TRIGGER g AFTER INSERT ON t BEGIN UPDATE o SET hit = 1 WHERE s = new.u; END; INSERT INTO t VALUES (5, '5', 5, 5, 5)"#,
            r#"-> '1,0,0,0',NULL"#,
        ),
        (
            r#"CREATE TRIGGER g AFTER INSERT ON t BEGIN UPDATE o SET hit = 1 WHERE s = new.id; END; INSERT INTO t VALUES (5, '5', 5, 5, 5)"#,
            r#"-> '1,1,1,0',NULL"#,
        ),
        (
            r#"CREATE TRIGGER g AFTER INSERT ON t BEGIN UPDATE o SET hit = 1 WHERE s = new.r; END; INSERT INTO t VALUES (5, '5', 5, 5, 5)"#,
            r#"-> '0,0,1,0',NULL"#,
        ),
        (
            r#"CREATE TRIGGER g AFTER INSERT ON t BEGIN UPDATE o SET hit = 1 WHERE s = new.rowid; END; INSERT INTO t VALUES (5, '5', 5, 5, 5)"#,
            r#"-> '1,1,1,0',NULL"#,
        ),
        (
            r#"CREATE TRIGGER g AFTER INSERT ON t BEGIN UPDATE o SET hit = 1 WHERE n = new.s; END; INSERT INTO t VALUES (5, '5', 5, 5, 5)"#,
            r#"-> '1,1,0,0',NULL"#,
        ),
        (
            r#"CREATE TRIGGER g AFTER INSERT ON t BEGIN UPDATE o SET hit = 1 WHERE n = new.n; END; INSERT INTO t VALUES (5, '5', 5, 5, 5)"#,
            r#"-> '1,1,0,0',NULL"#,
        ),
        (
            r#"CREATE TRIGGER g AFTER INSERT ON t BEGIN UPDATE o SET hit = 1 WHERE n = new.u; END; INSERT INTO t VALUES (5, '5', 5, 5, 5)"#,
            r#"-> '1,1,0,0',NULL"#,
        ),
        (
            r#"CREATE TRIGGER g AFTER INSERT ON t BEGIN UPDATE o SET hit = 1 WHERE n = new.id; END; INSERT INTO t VALUES (5, '5', 5, 5, 5)"#,
            r#"-> '1,1,0,0',NULL"#,
        ),
        (
            r#"CREATE TRIGGER g AFTER INSERT ON t BEGIN UPDATE o SET hit = 1 WHERE n = new.r; END; INSERT INTO t VALUES (5, '5', 5, 5, 5)"#,
            r#"-> '1,1,0,0',NULL"#,
        ),
        (
            r#"CREATE TRIGGER g AFTER INSERT ON t BEGIN UPDATE o SET hit = 1 WHERE n = new.rowid; END; INSERT INTO t VALUES (5, '5', 5, 5, 5)"#,
            r#"-> '1,1,0,0',NULL"#,
        ),
        (
            r#"CREATE TRIGGER g AFTER INSERT ON t BEGIN UPDATE o SET hit = 1 WHERE u = new.s; END; INSERT INTO t VALUES (5, '5', 5, 5, 5)"#,
            r#"-> '0,1,0,0',NULL"#,
        ),
        (
            r#"CREATE TRIGGER g AFTER INSERT ON t BEGIN UPDATE o SET hit = 1 WHERE u = new.n; END; INSERT INTO t VALUES (5, '5', 5, 5, 5)"#,
            r#"-> '1,0,1,0',NULL"#,
        ),
        (
            r#"CREATE TRIGGER g AFTER INSERT ON t BEGIN UPDATE o SET hit = 1 WHERE u = new.u; END; INSERT INTO t VALUES (5, '5', 5, 5, 5)"#,
            r#"-> '1,0,1,0',NULL"#,
        ),
        (
            r#"CREATE TRIGGER g AFTER INSERT ON t BEGIN UPDATE o SET hit = 1 WHERE u = new.id; END; INSERT INTO t VALUES (5, '5', 5, 5, 5)"#,
            r#"-> '1,1,1,0',NULL"#,
        ),
        (
            r#"CREATE TRIGGER g AFTER INSERT ON t BEGIN UPDATE o SET hit = 1 WHERE u = new.r; END; INSERT INTO t VALUES (5, '5', 5, 5, 5)"#,
            r#"-> '1,0,1,0',NULL"#,
        ),
        (
            r#"CREATE TRIGGER g AFTER INSERT ON t BEGIN UPDATE o SET hit = 1 WHERE u = new.rowid; END; INSERT INTO t VALUES (5, '5', 5, 5, 5)"#,
            r#"-> '1,1,1,0',NULL"#,
        ),
        (
            r#"CREATE TRIGGER g AFTER INSERT ON t BEGIN UPDATE o SET hit = 1 WHERE k = new.s; END; INSERT INTO t VALUES (5, '5', 5, 5, 5)"#,
            r#"-> '1,0,0,0',NULL"#,
        ),
        (
            r#"CREATE TRIGGER g AFTER INSERT ON t BEGIN UPDATE o SET hit = 1 WHERE k = new.n; END; INSERT INTO t VALUES (5, '5', 5, 5, 5)"#,
            r#"-> '1,0,0,0',NULL"#,
        ),
        (
            r#"CREATE TRIGGER g AFTER INSERT ON t BEGIN UPDATE o SET hit = 1 WHERE k = new.u; END; INSERT INTO t VALUES (5, '5', 5, 5, 5)"#,
            r#"-> '1,0,0,0',NULL"#,
        ),
        (
            r#"CREATE TRIGGER g AFTER INSERT ON t BEGIN UPDATE o SET hit = 1 WHERE k = new.id; END; INSERT INTO t VALUES (5, '5', 5, 5, 5)"#,
            r#"-> '1,1,1,0',NULL"#,
        ),
        (
            r#"CREATE TRIGGER g AFTER INSERT ON t BEGIN UPDATE o SET hit = 1 WHERE k = new.r; END; INSERT INTO t VALUES (5, '5', 5, 5, 5)"#,
            r#"-> '0,0,1,0',NULL"#,
        ),
        (
            r#"CREATE TRIGGER g AFTER INSERT ON t BEGIN UPDATE o SET hit = 1 WHERE k = new.rowid; END; INSERT INTO t VALUES (5, '5', 5, 5, 5)"#,
            r#"-> '1,1,1,0',NULL"#,
        ),
        (
            r#"CREATE TRIGGER g AFTER INSERT ON t WHEN new.s = 5 BEGIN INSERT INTO l VALUES ('when'); END; INSERT INTO t VALUES (5, '5', 5, 5, 5)"#,
            r#"-> '0,0,0,0',NULL"#,
        ),
        (
            r#"CREATE TRIGGER g AFTER INSERT ON t WHEN new.n = '5' BEGIN INSERT INTO l VALUES ('when'); END; INSERT INTO t VALUES (5, '5', 5, 5, 5)"#,
            r#"-> '0,0,0,0',NULL"#,
        ),
        (
            r#"CREATE TRIGGER g AFTER INSERT ON t WHEN new.id = '5' BEGIN INSERT INTO l VALUES ('when'); END; INSERT INTO t VALUES (5, '5', 5, 5, 5)"#,
            r#"-> '0,0,0,0','when'"#,
        ),
        (
            r#"CREATE TRIGGER g AFTER INSERT ON t WHEN new.rowid = '5' BEGIN INSERT INTO l VALUES ('when'); END; INSERT INTO t VALUES (5, '5', 5, 5, 5)"#,
            r#"-> '0,0,0,0','when'"#,
        ),
        (
            r#"CREATE TRIGGER g AFTER INSERT ON t WHEN new.s = new.n BEGIN INSERT INTO l VALUES ('when'); END; INSERT INTO t VALUES (5, '5', 5, 5, 5)"#,
            r#"-> '0,0,0,0',NULL"#,
        ),
        (
            r#"CREATE TRIGGER g AFTER INSERT ON t WHEN new.s IN (5, 6) BEGIN INSERT INTO l VALUES ('when'); END; INSERT INTO t VALUES (5, '5', 5, 5, 5)"#,
            r#"-> '0,0,0,0',NULL"#,
        ),
        (
            r#"CREATE TRIGGER g AFTER INSERT ON t WHEN new.n BETWEEN '1' AND '9' BEGIN INSERT INTO l VALUES ('when'); END; INSERT INTO t VALUES (5, '5', 5, 5, 5)"#,
            r#"-> '0,0,0,0',NULL"#,
        ),
        (
            r#"CREATE TRIGGER g AFTER INSERT ON t WHEN new.s = 'x' OR new.r = '5.0' BEGIN INSERT INTO l VALUES ('when'); END; INSERT INTO t VALUES (5, '5', 5, 5, 5)"#,
            r#"-> '0,0,0,0',NULL"#,
        ),
        (
            r#"CREATE TRIGGER g AFTER INSERT ON t BEGIN INSERT INTO l SELECT o.rowid FROM o WHERE o.s = new.n; END; INSERT INTO t VALUES (5, '5', 5, 5, 5)"#,
            r#"-> '0,0,0,0','1'"#,
        ),
        (
            r#"CREATE TRIGGER g AFTER INSERT ON t BEGIN INSERT INTO l SELECT new.s = 5; END; INSERT INTO t VALUES (5, '5', 5, 5, 5)"#,
            r#"-> '0,0,0,0','0'"#,
        ),
        (
            r#"CREATE TRIGGER g AFTER INSERT ON t BEGIN DELETE FROM o WHERE new.n = s; END; INSERT INTO t VALUES (5, '5', 5, 5, 5)"#,
            r#"-> '0,0,0',NULL"#,
        ),
        (
            r#"CREATE TRIGGER g AFTER INSERT ON t BEGIN DELETE FROM o WHERE new.s = k; END; INSERT INTO t VALUES (5, '5', 5, 5, 5)"#,
            r#"-> '0,0,0',NULL"#,
        ),
        (
            r#"CREATE TRIGGER g AFTER INSERT ON t BEGIN UPDATE o SET hit = 1 WHERE s = new.s AND n = new.n; END; INSERT INTO t VALUES (5, '5', 5, 5, 5)"#,
            r#"-> '1,0,0,0',NULL"#,
        ),
        (
            r#"CREATE TRIGGER g INSTEAD OF INSERT ON v WHEN new.s = 5 BEGIN INSERT INTO l VALUES ('when'); END; INSERT INTO v VALUES (5, '5', 5, 5, 5)"#,
            r#"-> '0,0,0,0',NULL"#,
        ),
        (
            r#"CREATE TRIGGER g INSTEAD OF INSERT ON v BEGIN UPDATE o SET hit = 1 WHERE s = new.n; END; INSERT INTO v VALUES (5, '5', 5, 5, 5)"#,
            r#"-> '1,0,0,0',NULL"#,
        ),
    ];
    check(
        &setup,
        &cases,
        Some(r#"SELECT (SELECT group_concat(hit) FROM o), (SELECT group_concat(x) FROM l)"#),
    );
}

/// An unknown name is an error before any row changes, also where evaluating the rows would not reach it.
#[test]
fn wrong_names_in_writes_are_reported_like_sqlite() {
    let setup = [
        r#"CREATE TABLE t(id INTEGER PRIMARY KEY, a INT, c INT)"#,
        r#"CREATE TABLE u(id TEXT PRIMARY KEY, a INT, c INT)"#,
        r#"INSERT INTO t VALUES (1, 1, 1), (2, 2, 2)"#,
        r#"INSERT INTO u VALUES ('1', 1, 1), ('2', 2, 2)"#,
        r#"CREATE INDEX t_a ON t(a)"#,
    ];
    let cases = [
        (
            r#"DELETE FROM t WHERE a = 1 OR nosuch = 2"#,
            r#"error: no such column: nosuch -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE t SET c = 5 WHERE a = 1 AND nosuch = 2"#,
            r#"error: no such column: nosuch -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"DELETE FROM t WHERE a = 99 AND nosuch = 2"#,
            r#"error: no such column: nosuch -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE t SET c = 5 WHERE id = '1' OR nosuch"#,
            r#"error: no such column: nosuch -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"DELETE FROM t WHERE id = '99' AND nosuch"#,
            r#"error: no such column: nosuch -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE t SET c = 5 WHERE coalesce(a, nosuch)"#,
            r#"error: no such column: nosuch -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"DELETE FROM t WHERE a IN (1, nosuch)"#,
            r#"error: no such column: nosuch -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE t SET c = CASE WHEN a = 1 THEN 1 ELSE nosuch END WHERE id = '1'"#,
            r#"error: no such column: nosuch -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE t SET c = coalesce(1, nosuch) WHERE id = '99'"#,
            r#"error: no such column: nosuch -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE t SET c = nosuch WHERE a = 1"#,
            r#"error: no such column: nosuch -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE t SET c = CASE WHEN a = 1 THEN 1 ELSE nosuch END WHERE c = 1"#,
            r#"error: no such column: nosuch -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE t SET c = 5 WHERE a = 1 OR nosuch(1) = 2"#,
            r#"error: no such function: nosuch -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"DELETE FROM t WHERE a = 1 AND nosuch(1) = 2"#,
            r#"error: no such function: nosuch -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE t SET c = 5 WHERE a = 99 AND nosuch(1) = 2"#,
            r#"error: no such function: nosuch -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"DELETE FROM t WHERE id = '1' OR nosuch(1)"#,
            r#"error: no such function: nosuch -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE t SET c = 5 WHERE id = '99' AND nosuch(1)"#,
            r#"error: no such function: nosuch -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"DELETE FROM t WHERE coalesce(a, nosuch(1))"#,
            r#"error: no such function: nosuch -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE t SET c = 5 WHERE a IN (1, nosuch(1))"#,
            r#"error: no such function: nosuch -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE t SET c = nosuch(1) WHERE id = '1'"#,
            r#"error: no such function: nosuch -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE t SET c = CASE WHEN a = 1 THEN 1 ELSE nosuch(1) END WHERE id = '99'"#,
            r#"error: no such function: nosuch -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE t SET c = coalesce(1, nosuch(1)) WHERE a = 1"#,
            r#"error: no such function: nosuch -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE t SET c = nosuch(1) WHERE c = 1"#,
            r#"error: no such function: nosuch -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"DELETE FROM t WHERE a = 1 OR abs(1, 2) = 2"#,
            r#"error: wrong number of arguments to function abs() -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE t SET c = 5 WHERE a = 1 AND abs(1, 2) = 2"#,
            r#"error: wrong number of arguments to function abs() -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"DELETE FROM t WHERE a = 99 AND abs(1, 2) = 2"#,
            r#"error: wrong number of arguments to function abs() -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE t SET c = 5 WHERE id = '1' OR abs(1, 2)"#,
            r#"error: wrong number of arguments to function abs() -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"DELETE FROM t WHERE id = '99' AND abs(1, 2)"#,
            r#"error: wrong number of arguments to function abs() -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE t SET c = 5 WHERE coalesce(a, abs(1, 2))"#,
            r#"error: wrong number of arguments to function abs() -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"DELETE FROM t WHERE a IN (1, abs(1, 2))"#,
            r#"error: wrong number of arguments to function abs() -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE t SET c = coalesce(1, abs(1, 2)) WHERE id = '1'"#,
            r#"error: wrong number of arguments to function abs() -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE t SET c = abs(1, 2) WHERE id = '99'"#,
            r#"error: wrong number of arguments to function abs() -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE t SET c = CASE WHEN a = 1 THEN 1 ELSE abs(1, 2) END WHERE a = 1"#,
            r#"error: wrong number of arguments to function abs() -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE t SET c = coalesce(1, abs(1, 2)) WHERE c = 1"#,
            r#"error: wrong number of arguments to function abs() -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE t SET c = 5 WHERE a = 1 OR zz.a = 2"#,
            r#"error: no such column: zz.a -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"DELETE FROM t WHERE a = 1 AND zz.a = 2"#,
            r#"error: no such column: zz.a -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE t SET c = 5 WHERE a = 99 AND zz.a = 2"#,
            r#"error: no such column: zz.a -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"DELETE FROM t WHERE id = '1' OR zz.a"#,
            r#"error: no such column: zz.a -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE t SET c = 5 WHERE id = '99' AND zz.a"#,
            r#"error: no such column: zz.a -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"DELETE FROM t WHERE coalesce(a, zz.a)"#,
            r#"error: no such column: zz.a -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE t SET c = 5 WHERE a IN (1, zz.a)"#,
            r#"error: no such column: zz.a -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE t SET c = CASE WHEN a = 1 THEN 1 ELSE zz.a END WHERE id = '1'"#,
            r#"error: no such column: zz.a -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE t SET c = coalesce(1, zz.a) WHERE id = '99'"#,
            r#"error: no such column: zz.a -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE t SET c = zz.a WHERE a = 1"#,
            r#"error: no such column: zz.a -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE t SET c = CASE WHEN a = 1 THEN 1 ELSE zz.a END WHERE c = 1"#,
            r#"error: no such column: zz.a -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"DELETE FROM t WHERE a = 1 OR (SELECT nosuch) = 2"#,
            r#"error: no such column: nosuch -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE t SET c = 5 WHERE a = 1 AND (SELECT nosuch) = 2"#,
            r#"error: no such column: nosuch -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"DELETE FROM t WHERE a = 99 AND (SELECT nosuch) = 2"#,
            r#"error: no such column: nosuch -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE t SET c = 5 WHERE id = '1' OR (SELECT nosuch)"#,
            r#"error: no such column: nosuch -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"DELETE FROM t WHERE id = '99' AND (SELECT nosuch)"#,
            r#"error: no such column: nosuch -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE t SET c = 5 WHERE coalesce(a, (SELECT nosuch))"#,
            r#"error: no such column: nosuch -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"DELETE FROM t WHERE a IN (1, (SELECT nosuch))"#,
            r#"error: no such column: nosuch -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE t SET c = (SELECT nosuch) WHERE id = '1'"#,
            r#"error: no such column: nosuch -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE t SET c = CASE WHEN a = 1 THEN 1 ELSE (SELECT nosuch) END WHERE id = '99'"#,
            r#"error: no such column: nosuch -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE t SET c = coalesce(1, (SELECT nosuch)) WHERE a = 1"#,
            r#"error: no such column: nosuch -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE t SET c = (SELECT nosuch) WHERE c = 1"#,
            r#"error: no such column: nosuch -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE t SET c = 5 WHERE a = 1 OR (SELECT 1, 2) = 2"#,
            r#"error: row value misused -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE t SET c = 5 WHERE a = 99 AND (SELECT 1, 2) = 2"#,
            r#"error: row value misused -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"DELETE FROM t WHERE id = '1' OR (SELECT 1, 2)"#,
            r#"error: sub-select returns 2 columns - expected 1 -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE t SET c = 5 WHERE id = '99' AND (SELECT 1, 2)"#,
            r#"error: sub-select returns 2 columns - expected 1 -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"DELETE FROM t WHERE coalesce(a, (SELECT 1, 2))"#,
            r#"error: sub-select returns 2 columns - expected 1 -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE t SET c = 5 WHERE a IN (1, (SELECT 1, 2))"#,
            r#"error: sub-select returns 2 columns - expected 1 -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE t SET c = coalesce(1, (SELECT 1, 2)) WHERE id = '1'"#,
            r#"error: sub-select returns 2 columns - expected 1 -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE t SET c = (SELECT 1, 2) WHERE id = '99'"#,
            r#"error: sub-select returns 2 columns - expected 1 -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE t SET c = CASE WHEN a = 1 THEN 1 ELSE (SELECT 1, 2) END WHERE a = 1"#,
            r#"error: sub-select returns 2 columns - expected 1 -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE t SET c = coalesce(1, (SELECT 1, 2)) WHERE c = 1"#,
            r#"error: sub-select returns 2 columns - expected 1 -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"DELETE FROM u WHERE a = 1 OR nosuch = 2"#,
            r#"error: no such column: nosuch -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE u SET c = 5 WHERE a = 1 AND nosuch = 2"#,
            r#"error: no such column: nosuch -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"DELETE FROM u WHERE a = 99 AND nosuch = 2"#,
            r#"error: no such column: nosuch -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE u SET c = 5 WHERE id = '1' OR nosuch"#,
            r#"error: no such column: nosuch -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"DELETE FROM u WHERE id = '99' AND nosuch"#,
            r#"error: no such column: nosuch -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE u SET c = 5 WHERE coalesce(a, nosuch)"#,
            r#"error: no such column: nosuch -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"DELETE FROM u WHERE a IN (1, nosuch)"#,
            r#"error: no such column: nosuch -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE u SET c = CASE WHEN a = 1 THEN 1 ELSE nosuch END WHERE id = '1'"#,
            r#"error: no such column: nosuch -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE u SET c = coalesce(1, nosuch) WHERE id = '99'"#,
            r#"error: no such column: nosuch -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE u SET c = nosuch WHERE a = 1"#,
            r#"error: no such column: nosuch -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE u SET c = CASE WHEN a = 1 THEN 1 ELSE nosuch END WHERE c = 1"#,
            r#"error: no such column: nosuch -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE u SET c = 5 WHERE a = 1 OR nosuch(1) = 2"#,
            r#"error: no such function: nosuch -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"DELETE FROM u WHERE a = 1 AND nosuch(1) = 2"#,
            r#"error: no such function: nosuch -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE u SET c = 5 WHERE a = 99 AND nosuch(1) = 2"#,
            r#"error: no such function: nosuch -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"DELETE FROM u WHERE id = '1' OR nosuch(1)"#,
            r#"error: no such function: nosuch -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE u SET c = 5 WHERE id = '99' AND nosuch(1)"#,
            r#"error: no such function: nosuch -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"DELETE FROM u WHERE coalesce(a, nosuch(1))"#,
            r#"error: no such function: nosuch -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE u SET c = 5 WHERE a IN (1, nosuch(1))"#,
            r#"error: no such function: nosuch -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE u SET c = nosuch(1) WHERE id = '1'"#,
            r#"error: no such function: nosuch -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE u SET c = CASE WHEN a = 1 THEN 1 ELSE nosuch(1) END WHERE id = '99'"#,
            r#"error: no such function: nosuch -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE u SET c = coalesce(1, nosuch(1)) WHERE a = 1"#,
            r#"error: no such function: nosuch -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE u SET c = nosuch(1) WHERE c = 1"#,
            r#"error: no such function: nosuch -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"DELETE FROM u WHERE a = 1 OR abs(1, 2) = 2"#,
            r#"error: wrong number of arguments to function abs() -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE u SET c = 5 WHERE a = 1 AND abs(1, 2) = 2"#,
            r#"error: wrong number of arguments to function abs() -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"DELETE FROM u WHERE a = 99 AND abs(1, 2) = 2"#,
            r#"error: wrong number of arguments to function abs() -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE u SET c = 5 WHERE id = '1' OR abs(1, 2)"#,
            r#"error: wrong number of arguments to function abs() -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"DELETE FROM u WHERE id = '99' AND abs(1, 2)"#,
            r#"error: wrong number of arguments to function abs() -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE u SET c = 5 WHERE coalesce(a, abs(1, 2))"#,
            r#"error: wrong number of arguments to function abs() -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"DELETE FROM u WHERE a IN (1, abs(1, 2))"#,
            r#"error: wrong number of arguments to function abs() -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE u SET c = coalesce(1, abs(1, 2)) WHERE id = '1'"#,
            r#"error: wrong number of arguments to function abs() -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE u SET c = abs(1, 2) WHERE id = '99'"#,
            r#"error: wrong number of arguments to function abs() -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE u SET c = CASE WHEN a = 1 THEN 1 ELSE abs(1, 2) END WHERE a = 1"#,
            r#"error: wrong number of arguments to function abs() -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE u SET c = coalesce(1, abs(1, 2)) WHERE c = 1"#,
            r#"error: wrong number of arguments to function abs() -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE u SET c = 5 WHERE a = 1 OR zz.a = 2"#,
            r#"error: no such column: zz.a -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"DELETE FROM u WHERE a = 1 AND zz.a = 2"#,
            r#"error: no such column: zz.a -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE u SET c = 5 WHERE a = 99 AND zz.a = 2"#,
            r#"error: no such column: zz.a -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"DELETE FROM u WHERE id = '1' OR zz.a"#,
            r#"error: no such column: zz.a -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE u SET c = 5 WHERE id = '99' AND zz.a"#,
            r#"error: no such column: zz.a -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"DELETE FROM u WHERE coalesce(a, zz.a)"#,
            r#"error: no such column: zz.a -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE u SET c = 5 WHERE a IN (1, zz.a)"#,
            r#"error: no such column: zz.a -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE u SET c = CASE WHEN a = 1 THEN 1 ELSE zz.a END WHERE id = '1'"#,
            r#"error: no such column: zz.a -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE u SET c = coalesce(1, zz.a) WHERE id = '99'"#,
            r#"error: no such column: zz.a -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE u SET c = zz.a WHERE a = 1"#,
            r#"error: no such column: zz.a -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE u SET c = CASE WHEN a = 1 THEN 1 ELSE zz.a END WHERE c = 1"#,
            r#"error: no such column: zz.a -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"DELETE FROM u WHERE a = 1 OR (SELECT nosuch) = 2"#,
            r#"error: no such column: nosuch -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE u SET c = 5 WHERE a = 1 AND (SELECT nosuch) = 2"#,
            r#"error: no such column: nosuch -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"DELETE FROM u WHERE a = 99 AND (SELECT nosuch) = 2"#,
            r#"error: no such column: nosuch -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE u SET c = 5 WHERE id = '1' OR (SELECT nosuch)"#,
            r#"error: no such column: nosuch -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"DELETE FROM u WHERE id = '99' AND (SELECT nosuch)"#,
            r#"error: no such column: nosuch -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE u SET c = 5 WHERE coalesce(a, (SELECT nosuch))"#,
            r#"error: no such column: nosuch -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"DELETE FROM u WHERE a IN (1, (SELECT nosuch))"#,
            r#"error: no such column: nosuch -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE u SET c = (SELECT nosuch) WHERE id = '1'"#,
            r#"error: no such column: nosuch -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE u SET c = CASE WHEN a = 1 THEN 1 ELSE (SELECT nosuch) END WHERE id = '99'"#,
            r#"error: no such column: nosuch -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE u SET c = coalesce(1, (SELECT nosuch)) WHERE a = 1"#,
            r#"error: no such column: nosuch -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE u SET c = (SELECT nosuch) WHERE c = 1"#,
            r#"error: no such column: nosuch -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE u SET c = 5 WHERE a = 1 OR (SELECT 1, 2) = 2"#,
            r#"error: row value misused -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE u SET c = 5 WHERE a = 99 AND (SELECT 1, 2) = 2"#,
            r#"error: row value misused -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"DELETE FROM u WHERE id = '1' OR (SELECT 1, 2)"#,
            r#"error: sub-select returns 2 columns - expected 1 -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE u SET c = 5 WHERE id = '99' AND (SELECT 1, 2)"#,
            r#"error: sub-select returns 2 columns - expected 1 -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"DELETE FROM u WHERE coalesce(a, (SELECT 1, 2))"#,
            r#"error: sub-select returns 2 columns - expected 1 -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE u SET c = 5 WHERE a IN (1, (SELECT 1, 2))"#,
            r#"error: sub-select returns 2 columns - expected 1 -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE u SET c = coalesce(1, (SELECT 1, 2)) WHERE id = '1'"#,
            r#"error: sub-select returns 2 columns - expected 1 -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE u SET c = (SELECT 1, 2) WHERE id = '99'"#,
            r#"error: sub-select returns 2 columns - expected 1 -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE u SET c = CASE WHEN a = 1 THEN 1 ELSE (SELECT 1, 2) END WHERE a = 1"#,
            r#"error: sub-select returns 2 columns - expected 1 -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE u SET c = coalesce(1, (SELECT 1, 2)) WHERE c = 1"#,
            r#"error: sub-select returns 2 columns - expected 1 -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE t SET c = CASE WHEN a = 1 THEN 1 ELSE count(*) END"#,
            r#"error: misuse of aggregate function count() -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE t SET c = coalesce(c, 0) + 1 WHERE id = 1; UPDATE t SET c = coalesce(c, 0) + 1 WHERE id = 1"#,
            r#"-> '1:3,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE t SET (a, c) = (1, coalesce(1, nosuch)) WHERE id = 2"#,
            r#"error: no such column: nosuch -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE t AS z SET c = 5 WHERE z.a = 1 OR t.a = 2"#,
            r#"error: no such column: t.a -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"UPDATE t SET c = 5 WHERE main.t.a = 1 OR main.t.nosuch = 2"#,
            r#"error: no such column: main.t.nosuch -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"WITH w AS (SELECT 1 AS k) UPDATE t SET c = 5 WHERE a = 1 OR a IN (SELECT nosuch FROM w)"#,
            r#"error: no such column: nosuch -> '1:1,2:2','1:1,2:2'"#,
        ),
        (
            r#"WITH w AS (SELECT 1 AS k) UPDATE t SET c = 5 WHERE a = 2 OR a IN (SELECT k FROM w)"#,
            r#"-> '1:5,2:5','1:1,2:2'"#,
        ),
    ];
    check(
        &setup,
        &cases,
        Some(
            r#"SELECT (SELECT group_concat(id || ':' || c) FROM t), (SELECT group_concat(id || ':' || c) FROM u)"#,
        ),
    );
}

/// `UPDATE` and `DELETE` that look up their rows in an index, also from triggers.
#[test]
fn writes_by_key_match_sqlite() {
    let setup = [
        r#"CREATE TABLE k(id INTEGER PRIMARY KEY, a TEXT UNIQUE, b TEXT COLLATE NOCASE, n INT, r REAL, x, hit INT DEFAULT 0)"#,
        r#"INSERT INTO k(a, b, n, r, x) VALUES ('a', 'a', 1, 1, 'a'), ('A', 'A', 1, 2.5, 'A'), ('a ', 'a ', 2, 2.5, 1), ('1', '1', 3, 9007199254740993, '1'), ('01', '01', 1, 0, 1.0), (NULL, NULL, NULL, NULL, NULL), ('9007199254740993', 'b', 9007199254740993, 9007199254740992.0, x'61'), ('1.0', 'B', '01', '1', 2.5)"#,
        r#"CREATE INDEX k_b ON k(b)"#,
        r#"CREATE INDEX k_nr ON k(n DESC, r)"#,
        r#"CREATE INDEX k_r ON k(r)"#,
        r#"CREATE INDEX k_x ON k(x)"#,
        r#"CREATE UNIQUE INDEX k_ab ON k(a, b)"#,
    ];
    let cases = [
        (
            r#"DELETE FROM k WHERE 'a' = a"#,
            r#"-> 2,'A','A',1,0; 3,'a ','a ',2,0; 4,'1','1',3,0; 5,'01','01',1,0; 6,NULL,NULL,NULL,0; 7,'9007199254740993','b',9007199254740993,0; 8,'1.0','B',1,0"#,
        ),
        (
            r#"UPDATE k SET hit = hit + 1 WHERE a = 'A'"#,
            r#"-> 1,'a','a',1,0; 2,'A','A',1,1; 3,'a ','a ',2,0; 4,'1','1',3,0; 5,'01','01',1,0; 6,NULL,NULL,NULL,0; 7,'9007199254740993','b',9007199254740993,0; 8,'1.0','B',1,0"#,
        ),
        (
            r#"UPDATE k SET hit = hit + 1 WHERE a = 'a '"#,
            r#"-> 1,'a','a',1,0; 2,'A','A',1,0; 3,'a ','a ',2,1; 4,'1','1',3,0; 5,'01','01',1,0; 6,NULL,NULL,NULL,0; 7,'9007199254740993','b',9007199254740993,0; 8,'1.0','B',1,0"#,
        ),
        (
            r#"DELETE FROM k WHERE 1 = a"#,
            r#"-> 1,'a','a',1,0; 2,'A','A',1,0; 3,'a ','a ',2,0; 5,'01','01',1,0; 6,NULL,NULL,NULL,0; 7,'9007199254740993','b',9007199254740993,0; 8,'1.0','B',1,0"#,
        ),
        (
            r#"UPDATE k SET hit = hit + 1 WHERE a = 1.0"#,
            r#"-> 1,'a','a',1,0; 2,'A','A',1,0; 3,'a ','a ',2,0; 4,'1','1',3,0; 5,'01','01',1,0; 6,NULL,NULL,NULL,0; 7,'9007199254740993','b',9007199254740993,0; 8,'1.0','B',1,1"#,
        ),
        (
            r#"UPDATE k SET hit = hit + 1 WHERE a = '1'"#,
            r#"-> 1,'a','a',1,0; 2,'A','A',1,0; 3,'a ','a ',2,0; 4,'1','1',3,1; 5,'01','01',1,0; 6,NULL,NULL,NULL,0; 7,'9007199254740993','b',9007199254740993,0; 8,'1.0','B',1,0"#,
        ),
        (
            r#"DELETE FROM k WHERE '01' = a"#,
            r#"-> 1,'a','a',1,0; 2,'A','A',1,0; 3,'a ','a ',2,0; 4,'1','1',3,0; 6,NULL,NULL,NULL,0; 7,'9007199254740993','b',9007199254740993,0; 8,'1.0','B',1,0"#,
        ),
        (
            r#"UPDATE k SET hit = hit + 1 WHERE a = 2.5"#,
            r#"-> 1,'a','a',1,0; 2,'A','A',1,0; 3,'a ','a ',2,0; 4,'1','1',3,0; 5,'01','01',1,0; 6,NULL,NULL,NULL,0; 7,'9007199254740993','b',9007199254740993,0; 8,'1.0','B',1,0"#,
        ),
        (
            r#"UPDATE k SET hit = hit + 1 WHERE a = NULL"#,
            r#"-> 1,'a','a',1,0; 2,'A','A',1,0; 3,'a ','a ',2,0; 4,'1','1',3,0; 5,'01','01',1,0; 6,NULL,NULL,NULL,0; 7,'9007199254740993','b',9007199254740993,0; 8,'1.0','B',1,0"#,
        ),
        (
            r#"DELETE FROM k WHERE x'61' = a"#,
            r#"-> 1,'a','a',1,0; 2,'A','A',1,0; 3,'a ','a ',2,0; 4,'1','1',3,0; 5,'01','01',1,0; 6,NULL,NULL,NULL,0; 7,'9007199254740993','b',9007199254740993,0; 8,'1.0','B',1,0"#,
        ),
        (
            r#"UPDATE k SET hit = hit + 1 WHERE a = 9007199254740993"#,
            r#"-> 1,'a','a',1,0; 2,'A','A',1,0; 3,'a ','a ',2,0; 4,'1','1',3,0; 5,'01','01',1,0; 6,NULL,NULL,NULL,0; 7,'9007199254740993','b',9007199254740993,1; 8,'1.0','B',1,0"#,
        ),
        (
            r#"UPDATE k SET hit = hit + 1 WHERE a = '9007199254740993'"#,
            r#"-> 1,'a','a',1,0; 2,'A','A',1,0; 3,'a ','a ',2,0; 4,'1','1',3,0; 5,'01','01',1,0; 6,NULL,NULL,NULL,0; 7,'9007199254740993','b',9007199254740993,1; 8,'1.0','B',1,0"#,
        ),
        (
            r#"DELETE FROM k WHERE 'a' = b"#,
            r#"-> 3,'a ','a ',2,0; 4,'1','1',3,0; 5,'01','01',1,0; 6,NULL,NULL,NULL,0; 7,'9007199254740993','b',9007199254740993,0; 8,'1.0','B',1,0"#,
        ),
        (
            r#"UPDATE k SET hit = hit + 1 WHERE b = 'A'"#,
            r#"-> 1,'a','a',1,1; 2,'A','A',1,1; 3,'a ','a ',2,0; 4,'1','1',3,0; 5,'01','01',1,0; 6,NULL,NULL,NULL,0; 7,'9007199254740993','b',9007199254740993,0; 8,'1.0','B',1,0"#,
        ),
        (
            r#"UPDATE k SET hit = hit + 1 WHERE b = 'a '"#,
            r#"-> 1,'a','a',1,0; 2,'A','A',1,0; 3,'a ','a ',2,1; 4,'1','1',3,0; 5,'01','01',1,0; 6,NULL,NULL,NULL,0; 7,'9007199254740993','b',9007199254740993,0; 8,'1.0','B',1,0"#,
        ),
        (
            r#"DELETE FROM k WHERE 1 = b"#,
            r#"-> 1,'a','a',1,0; 2,'A','A',1,0; 3,'a ','a ',2,0; 5,'01','01',1,0; 6,NULL,NULL,NULL,0; 7,'9007199254740993','b',9007199254740993,0; 8,'1.0','B',1,0"#,
        ),
        (
            r#"UPDATE k SET hit = hit + 1 WHERE b = 1.0"#,
            r#"-> 1,'a','a',1,0; 2,'A','A',1,0; 3,'a ','a ',2,0; 4,'1','1',3,0; 5,'01','01',1,0; 6,NULL,NULL,NULL,0; 7,'9007199254740993','b',9007199254740993,0; 8,'1.0','B',1,0"#,
        ),
        (
            r#"UPDATE k SET hit = hit + 1 WHERE b = '1'"#,
            r#"-> 1,'a','a',1,0; 2,'A','A',1,0; 3,'a ','a ',2,0; 4,'1','1',3,1; 5,'01','01',1,0; 6,NULL,NULL,NULL,0; 7,'9007199254740993','b',9007199254740993,0; 8,'1.0','B',1,0"#,
        ),
        (
            r#"DELETE FROM k WHERE '01' = b"#,
            r#"-> 1,'a','a',1,0; 2,'A','A',1,0; 3,'a ','a ',2,0; 4,'1','1',3,0; 6,NULL,NULL,NULL,0; 7,'9007199254740993','b',9007199254740993,0; 8,'1.0','B',1,0"#,
        ),
        (
            r#"UPDATE k SET hit = hit + 1 WHERE b = 2.5"#,
            r#"-> 1,'a','a',1,0; 2,'A','A',1,0; 3,'a ','a ',2,0; 4,'1','1',3,0; 5,'01','01',1,0; 6,NULL,NULL,NULL,0; 7,'9007199254740993','b',9007199254740993,0; 8,'1.0','B',1,0"#,
        ),
        (
            r#"UPDATE k SET hit = hit + 1 WHERE b = NULL"#,
            r#"-> 1,'a','a',1,0; 2,'A','A',1,0; 3,'a ','a ',2,0; 4,'1','1',3,0; 5,'01','01',1,0; 6,NULL,NULL,NULL,0; 7,'9007199254740993','b',9007199254740993,0; 8,'1.0','B',1,0"#,
        ),
        (
            r#"DELETE FROM k WHERE x'61' = b"#,
            r#"-> 1,'a','a',1,0; 2,'A','A',1,0; 3,'a ','a ',2,0; 4,'1','1',3,0; 5,'01','01',1,0; 6,NULL,NULL,NULL,0; 7,'9007199254740993','b',9007199254740993,0; 8,'1.0','B',1,0"#,
        ),
        (
            r#"UPDATE k SET hit = hit + 1 WHERE b = 9007199254740993"#,
            r#"-> 1,'a','a',1,0; 2,'A','A',1,0; 3,'a ','a ',2,0; 4,'1','1',3,0; 5,'01','01',1,0; 6,NULL,NULL,NULL,0; 7,'9007199254740993','b',9007199254740993,0; 8,'1.0','B',1,0"#,
        ),
        (
            r#"UPDATE k SET hit = hit + 1 WHERE b = '9007199254740993'"#,
            r#"-> 1,'a','a',1,0; 2,'A','A',1,0; 3,'a ','a ',2,0; 4,'1','1',3,0; 5,'01','01',1,0; 6,NULL,NULL,NULL,0; 7,'9007199254740993','b',9007199254740993,0; 8,'1.0','B',1,0"#,
        ),
        (
            r#"DELETE FROM k WHERE 'a' = n"#,
            r#"-> 1,'a','a',1,0; 2,'A','A',1,0; 3,'a ','a ',2,0; 4,'1','1',3,0; 5,'01','01',1,0; 6,NULL,NULL,NULL,0; 7,'9007199254740993','b',9007199254740993,0; 8,'1.0','B',1,0"#,
        ),
        (
            r#"UPDATE k SET hit = hit + 1 WHERE n = 'A'"#,
            r#"-> 1,'a','a',1,0; 2,'A','A',1,0; 3,'a ','a ',2,0; 4,'1','1',3,0; 5,'01','01',1,0; 6,NULL,NULL,NULL,0; 7,'9007199254740993','b',9007199254740993,0; 8,'1.0','B',1,0"#,
        ),
        (
            r#"UPDATE k SET hit = hit + 1 WHERE n = 'a '"#,
            r#"-> 1,'a','a',1,0; 2,'A','A',1,0; 3,'a ','a ',2,0; 4,'1','1',3,0; 5,'01','01',1,0; 6,NULL,NULL,NULL,0; 7,'9007199254740993','b',9007199254740993,0; 8,'1.0','B',1,0"#,
        ),
        (
            r#"DELETE FROM k WHERE 1 = n"#,
            r#"-> 3,'a ','a ',2,0; 4,'1','1',3,0; 6,NULL,NULL,NULL,0; 7,'9007199254740993','b',9007199254740993,0"#,
        ),
        (
            r#"UPDATE k SET hit = hit + 1 WHERE n = 1.0"#,
            r#"-> 1,'a','a',1,1; 2,'A','A',1,1; 3,'a ','a ',2,0; 4,'1','1',3,0; 5,'01','01',1,1; 6,NULL,NULL,NULL,0; 7,'9007199254740993','b',9007199254740993,0; 8,'1.0','B',1,1"#,
        ),
        (
            r#"UPDATE k SET hit = hit + 1 WHERE n = '1'"#,
            r#"-> 1,'a','a',1,1; 2,'A','A',1,1; 3,'a ','a ',2,0; 4,'1','1',3,0; 5,'01','01',1,1; 6,NULL,NULL,NULL,0; 7,'9007199254740993','b',9007199254740993,0; 8,'1.0','B',1,1"#,
        ),
        (
            r#"DELETE FROM k WHERE '01' = n"#,
            r#"-> 3,'a ','a ',2,0; 4,'1','1',3,0; 6,NULL,NULL,NULL,0; 7,'9007199254740993','b',9007199254740993,0"#,
        ),
        (
            r#"UPDATE k SET hit = hit + 1 WHERE n = 2.5"#,
            r#"-> 1,'a','a',1,0; 2,'A','A',1,0; 3,'a ','a ',2,0; 4,'1','1',3,0; 5,'01','01',1,0; 6,NULL,NULL,NULL,0; 7,'9007199254740993','b',9007199254740993,0; 8,'1.0','B',1,0"#,
        ),
        (
            r#"UPDATE k SET hit = hit + 1 WHERE n = NULL"#,
            r#"-> 1,'a','a',1,0; 2,'A','A',1,0; 3,'a ','a ',2,0; 4,'1','1',3,0; 5,'01','01',1,0; 6,NULL,NULL,NULL,0; 7,'9007199254740993','b',9007199254740993,0; 8,'1.0','B',1,0"#,
        ),
        (
            r#"DELETE FROM k WHERE x'61' = n"#,
            r#"-> 1,'a','a',1,0; 2,'A','A',1,0; 3,'a ','a ',2,0; 4,'1','1',3,0; 5,'01','01',1,0; 6,NULL,NULL,NULL,0; 7,'9007199254740993','b',9007199254740993,0; 8,'1.0','B',1,0"#,
        ),
        (
            r#"UPDATE k SET hit = hit + 1 WHERE n = 9007199254740993"#,
            r#"-> 1,'a','a',1,0; 2,'A','A',1,0; 3,'a ','a ',2,0; 4,'1','1',3,0; 5,'01','01',1,0; 6,NULL,NULL,NULL,0; 7,'9007199254740993','b',9007199254740993,1; 8,'1.0','B',1,0"#,
        ),
        (
            r#"UPDATE k SET hit = hit + 1 WHERE n = '9007199254740993'"#,
            r#"-> 1,'a','a',1,0; 2,'A','A',1,0; 3,'a ','a ',2,0; 4,'1','1',3,0; 5,'01','01',1,0; 6,NULL,NULL,NULL,0; 7,'9007199254740993','b',9007199254740993,1; 8,'1.0','B',1,0"#,
        ),
        (
            r#"DELETE FROM k WHERE 'a' = r"#,
            r#"-> 1,'a','a',1,0; 2,'A','A',1,0; 3,'a ','a ',2,0; 4,'1','1',3,0; 5,'01','01',1,0; 6,NULL,NULL,NULL,0; 7,'9007199254740993','b',9007199254740993,0; 8,'1.0','B',1,0"#,
        ),
        (
            r#"UPDATE k SET hit = hit + 1 WHERE r = 'A'"#,
            r#"-> 1,'a','a',1,0; 2,'A','A',1,0; 3,'a ','a ',2,0; 4,'1','1',3,0; 5,'01','01',1,0; 6,NULL,NULL,NULL,0; 7,'9007199254740993','b',9007199254740993,0; 8,'1.0','B',1,0"#,
        ),
        (
            r#"UPDATE k SET hit = hit + 1 WHERE r = 'a '"#,
            r#"-> 1,'a','a',1,0; 2,'A','A',1,0; 3,'a ','a ',2,0; 4,'1','1',3,0; 5,'01','01',1,0; 6,NULL,NULL,NULL,0; 7,'9007199254740993','b',9007199254740993,0; 8,'1.0','B',1,0"#,
        ),
        (
            r#"DELETE FROM k WHERE 1 = r"#,
            r#"-> 2,'A','A',1,0; 3,'a ','a ',2,0; 4,'1','1',3,0; 5,'01','01',1,0; 6,NULL,NULL,NULL,0; 7,'9007199254740993','b',9007199254740993,0"#,
        ),
        (
            r#"UPDATE k SET hit = hit + 1 WHERE r = 1.0"#,
            r#"-> 1,'a','a',1,1; 2,'A','A',1,0; 3,'a ','a ',2,0; 4,'1','1',3,0; 5,'01','01',1,0; 6,NULL,NULL,NULL,0; 7,'9007199254740993','b',9007199254740993,0; 8,'1.0','B',1,1"#,
        ),
        (
            r#"UPDATE k SET hit = hit + 1 WHERE r = '1'"#,
            r#"-> 1,'a','a',1,1; 2,'A','A',1,0; 3,'a ','a ',2,0; 4,'1','1',3,0; 5,'01','01',1,0; 6,NULL,NULL,NULL,0; 7,'9007199254740993','b',9007199254740993,0; 8,'1.0','B',1,1"#,
        ),
        (
            r#"DELETE FROM k WHERE '01' = r"#,
            r#"-> 2,'A','A',1,0; 3,'a ','a ',2,0; 4,'1','1',3,0; 5,'01','01',1,0; 6,NULL,NULL,NULL,0; 7,'9007199254740993','b',9007199254740993,0"#,
        ),
        (
            r#"UPDATE k SET hit = hit + 1 WHERE r = 2.5"#,
            r#"-> 1,'a','a',1,0; 2,'A','A',1,1; 3,'a ','a ',2,1; 4,'1','1',3,0; 5,'01','01',1,0; 6,NULL,NULL,NULL,0; 7,'9007199254740993','b',9007199254740993,0; 8,'1.0','B',1,0"#,
        ),
        (
            r#"UPDATE k SET hit = hit + 1 WHERE r = NULL"#,
            r#"-> 1,'a','a',1,0; 2,'A','A',1,0; 3,'a ','a ',2,0; 4,'1','1',3,0; 5,'01','01',1,0; 6,NULL,NULL,NULL,0; 7,'9007199254740993','b',9007199254740993,0; 8,'1.0','B',1,0"#,
        ),
        (
            r#"DELETE FROM k WHERE x'61' = r"#,
            r#"-> 1,'a','a',1,0; 2,'A','A',1,0; 3,'a ','a ',2,0; 4,'1','1',3,0; 5,'01','01',1,0; 6,NULL,NULL,NULL,0; 7,'9007199254740993','b',9007199254740993,0; 8,'1.0','B',1,0"#,
        ),
        (
            r#"UPDATE k SET hit = hit + 1 WHERE r = 9007199254740993"#,
            r#"-> 1,'a','a',1,0; 2,'A','A',1,0; 3,'a ','a ',2,0; 4,'1','1',3,0; 5,'01','01',1,0; 6,NULL,NULL,NULL,0; 7,'9007199254740993','b',9007199254740993,0; 8,'1.0','B',1,0"#,
        ),
        (
            r#"UPDATE k SET hit = hit + 1 WHERE r = '9007199254740993'"#,
            r#"-> 1,'a','a',1,0; 2,'A','A',1,0; 3,'a ','a ',2,0; 4,'1','1',3,0; 5,'01','01',1,0; 6,NULL,NULL,NULL,0; 7,'9007199254740993','b',9007199254740993,0; 8,'1.0','B',1,0"#,
        ),
        (
            r#"DELETE FROM k WHERE 'a' = x"#,
            r#"-> 2,'A','A',1,0; 3,'a ','a ',2,0; 4,'1','1',3,0; 5,'01','01',1,0; 6,NULL,NULL,NULL,0; 7,'9007199254740993','b',9007199254740993,0; 8,'1.0','B',1,0"#,
        ),
        (
            r#"UPDATE k SET hit = hit + 1 WHERE x = 'A'"#,
            r#"-> 1,'a','a',1,0; 2,'A','A',1,1; 3,'a ','a ',2,0; 4,'1','1',3,0; 5,'01','01',1,0; 6,NULL,NULL,NULL,0; 7,'9007199254740993','b',9007199254740993,0; 8,'1.0','B',1,0"#,
        ),
        (
            r#"UPDATE k SET hit = hit + 1 WHERE x = 'a '"#,
            r#"-> 1,'a','a',1,0; 2,'A','A',1,0; 3,'a ','a ',2,0; 4,'1','1',3,0; 5,'01','01',1,0; 6,NULL,NULL,NULL,0; 7,'9007199254740993','b',9007199254740993,0; 8,'1.0','B',1,0"#,
        ),
        (
            r#"DELETE FROM k WHERE 1 = x"#,
            r#"-> 1,'a','a',1,0; 2,'A','A',1,0; 4,'1','1',3,0; 6,NULL,NULL,NULL,0; 7,'9007199254740993','b',9007199254740993,0; 8,'1.0','B',1,0"#,
        ),
        (
            r#"UPDATE k SET hit = hit + 1 WHERE x = 1.0"#,
            r#"-> 1,'a','a',1,0; 2,'A','A',1,0; 3,'a ','a ',2,1; 4,'1','1',3,0; 5,'01','01',1,1; 6,NULL,NULL,NULL,0; 7,'9007199254740993','b',9007199254740993,0; 8,'1.0','B',1,0"#,
        ),
        (
            r#"UPDATE k SET hit = hit + 1 WHERE x = '1'"#,
            r#"-> 1,'a','a',1,0; 2,'A','A',1,0; 3,'a ','a ',2,0; 4,'1','1',3,1; 5,'01','01',1,0; 6,NULL,NULL,NULL,0; 7,'9007199254740993','b',9007199254740993,0; 8,'1.0','B',1,0"#,
        ),
        (
            r#"DELETE FROM k WHERE '01' = x"#,
            r#"-> 1,'a','a',1,0; 2,'A','A',1,0; 3,'a ','a ',2,0; 4,'1','1',3,0; 5,'01','01',1,0; 6,NULL,NULL,NULL,0; 7,'9007199254740993','b',9007199254740993,0; 8,'1.0','B',1,0"#,
        ),
        (
            r#"UPDATE k SET hit = hit + 1 WHERE x = 2.5"#,
            r#"-> 1,'a','a',1,0; 2,'A','A',1,0; 3,'a ','a ',2,0; 4,'1','1',3,0; 5,'01','01',1,0; 6,NULL,NULL,NULL,0; 7,'9007199254740993','b',9007199254740993,0; 8,'1.0','B',1,1"#,
        ),
        (
            r#"UPDATE k SET hit = hit + 1 WHERE x = NULL"#,
            r#"-> 1,'a','a',1,0; 2,'A','A',1,0; 3,'a ','a ',2,0; 4,'1','1',3,0; 5,'01','01',1,0; 6,NULL,NULL,NULL,0; 7,'9007199254740993','b',9007199254740993,0; 8,'1.0','B',1,0"#,
        ),
        (
            r#"DELETE FROM k WHERE x'61' = x"#,
            r#"-> 1,'a','a',1,0; 2,'A','A',1,0; 3,'a ','a ',2,0; 4,'1','1',3,0; 5,'01','01',1,0; 6,NULL,NULL,NULL,0; 8,'1.0','B',1,0"#,
        ),
        (
            r#"UPDATE k SET hit = hit + 1 WHERE x = 9007199254740993"#,
            r#"-> 1,'a','a',1,0; 2,'A','A',1,0; 3,'a ','a ',2,0; 4,'1','1',3,0; 5,'01','01',1,0; 6,NULL,NULL,NULL,0; 7,'9007199254740993','b',9007199254740993,0; 8,'1.0','B',1,0"#,
        ),
        (
            r#"UPDATE k SET hit = hit + 1 WHERE x = '9007199254740993'"#,
            r#"-> 1,'a','a',1,0; 2,'A','A',1,0; 3,'a ','a ',2,0; 4,'1','1',3,0; 5,'01','01',1,0; 6,NULL,NULL,NULL,0; 7,'9007199254740993','b',9007199254740993,0; 8,'1.0','B',1,0"#,
        ),
        (
            r#"UPDATE k SET hit = 1 WHERE a = 'a' AND b = 'A'"#,
            r#"-> 1,'a','a',1,1; 2,'A','A',1,0; 3,'a ','a ',2,0; 4,'1','1',3,0; 5,'01','01',1,0; 6,NULL,NULL,NULL,0; 7,'9007199254740993','b',9007199254740993,0; 8,'1.0','B',1,0"#,
        ),
        (
            r#"UPDATE k SET hit = 1 WHERE n = 1 AND r = 2.5"#,
            r#"-> 1,'a','a',1,0; 2,'A','A',1,1; 3,'a ','a ',2,0; 4,'1','1',3,0; 5,'01','01',1,0; 6,NULL,NULL,NULL,0; 7,'9007199254740993','b',9007199254740993,0; 8,'1.0','B',1,0"#,
        ),
        (
            r#"UPDATE k SET hit = 1 WHERE r = 2.5 AND n = '1' AND x IS NOT NULL"#,
            r#"-> 1,'a','a',1,0; 2,'A','A',1,1; 3,'a ','a ',2,0; 4,'1','1',3,0; 5,'01','01',1,0; 6,NULL,NULL,NULL,0; 7,'9007199254740993','b',9007199254740993,0; 8,'1.0','B',1,0"#,
        ),
        (
            r#"DELETE FROM k WHERE n = 1 AND n = 2"#,
            r#"-> 1,'a','a',1,0; 2,'A','A',1,0; 3,'a ','a ',2,0; 4,'1','1',3,0; 5,'01','01',1,0; 6,NULL,NULL,NULL,0; 7,'9007199254740993','b',9007199254740993,0; 8,'1.0','B',1,0"#,
        ),
        (
            r#"UPDATE k SET hit = 1 WHERE a = 'a' COLLATE NOCASE"#,
            r#"-> 1,'a','a',1,1; 2,'A','A',1,1; 3,'a ','a ',2,0; 4,'1','1',3,0; 5,'01','01',1,0; 6,NULL,NULL,NULL,0; 7,'9007199254740993','b',9007199254740993,0; 8,'1.0','B',1,0"#,
        ),
        (
            r#"UPDATE k AS z SET hit = 1 WHERE z.a = 'a'"#,
            r#"-> 1,'a','a',1,1; 2,'A','A',1,0; 3,'a ','a ',2,0; 4,'1','1',3,0; 5,'01','01',1,0; 6,NULL,NULL,NULL,0; 7,'9007199254740993','b',9007199254740993,0; 8,'1.0','B',1,0"#,
        ),
        (
            r#"UPDATE k SET a = 'zz', b = 'new' WHERE a = 'a'"#,
            r#"-> 1,'zz','new',1,0; 2,'A','A',1,0; 3,'a ','a ',2,0; 4,'1','1',3,0; 5,'01','01',1,0; 6,NULL,NULL,NULL,0; 7,'9007199254740993','b',9007199254740993,0; 8,'1.0','B',1,0"#,
        ),
        (
            r#"UPDATE k SET n = n + 1 WHERE n = 1"#,
            r#"-> 1,'a','a',2,0; 2,'A','A',2,0; 3,'a ','a ',2,0; 4,'1','1',3,0; 5,'01','01',2,0; 6,NULL,NULL,NULL,0; 7,'9007199254740993','b',9007199254740993,0; 8,'1.0','B',2,0"#,
        ),
        (
            r#"DELETE FROM k WHERE b = 'a' RETURNING id"#,
            r#"1; 2 -> 3,'a ','a ',2,0; 4,'1','1',3,0; 5,'01','01',1,0; 6,NULL,NULL,NULL,0; 7,'9007199254740993','b',9007199254740993,0; 8,'1.0','B',1,0"#,
        ),
        (
            r#"UPDATE k SET hit = 1 WHERE a = 1 AND b = 1 AND id > 3"#,
            r#"-> 1,'a','a',1,0; 2,'A','A',1,0; 3,'a ','a ',2,0; 4,'1','1',3,1; 5,'01','01',1,0; 6,NULL,NULL,NULL,0; 7,'9007199254740993','b',9007199254740993,0; 8,'1.0','B',1,0"#,
        ),
        (
            r#"CREATE TRIGGER g AFTER UPDATE ON k BEGIN UPDATE k SET hit = hit + 10 WHERE id = new.id; END; UPDATE k SET hit = hit + 1 WHERE n = 1"#,
            r#"-> 1,'a','a',1,11; 2,'A','A',1,11; 3,'a ','a ',2,0; 4,'1','1',3,0; 5,'01','01',1,11; 6,NULL,NULL,NULL,0; 7,'9007199254740993','b',9007199254740993,0; 8,'1.0','B',1,11"#,
        ),
        (
            r#"CREATE TRIGGER g AFTER UPDATE ON k BEGIN UPDATE k SET hit = hit + new.id WHERE a = new.a; END; UPDATE k SET hit = hit + 1 WHERE n = 1"#,
            r#"-> 1,'a','a',1,2; 2,'A','A',1,3; 3,'a ','a ',2,0; 4,'1','1',3,0; 5,'01','01',1,6; 6,NULL,NULL,NULL,0; 7,'9007199254740993','b',9007199254740993,0; 8,'1.0','B',1,9"#,
        ),
        (
            r#"CREATE TRIGGER g AFTER UPDATE ON k BEGIN UPDATE k SET hit = hit + 1 WHERE n = new.n; END; UPDATE k SET hit = hit + 1 WHERE n = 1"#,
            r#"-> 1,'a','a',1,5; 2,'A','A',1,5; 3,'a ','a ',2,0; 4,'1','1',3,0; 5,'01','01',1,5; 6,NULL,NULL,NULL,0; 7,'9007199254740993','b',9007199254740993,0; 8,'1.0','B',1,5"#,
        ),
        (
            r#"CREATE TRIGGER g AFTER UPDATE ON k BEGIN UPDATE k SET hit = hit + 1 WHERE id = new.n AND hit < 5; END; UPDATE k SET hit = hit + 1 WHERE n = 1"#,
            r#"-> 1,'a','a',1,5; 2,'A','A',1,1; 3,'a ','a ',2,0; 4,'1','1',3,0; 5,'01','01',1,1; 6,NULL,NULL,NULL,0; 7,'9007199254740993','b',9007199254740993,0; 8,'1.0','B',1,1"#,
        ),
        (
            r#"CREATE TRIGGER g AFTER UPDATE ON k BEGIN DELETE FROM k WHERE id = old.id + 1; END; UPDATE k SET hit = hit + 1 WHERE n = 1"#,
            r#"-> 1,'a','a',1,1; 3,'a ','a ',2,0; 4,'1','1',3,0; 5,'01','01',1,1; 7,'9007199254740993','b',9007199254740993,0; 8,'1.0','B',1,1"#,
        ),
        (
            r#"CREATE TRIGGER g AFTER UPDATE ON k BEGIN DELETE FROM k WHERE id = new.n; END; UPDATE k SET hit = hit + 1 WHERE n = 1"#,
            r#"-> 2,'A','A',1,1; 3,'a ','a ',2,0; 4,'1','1',3,0; 5,'01','01',1,1; 6,NULL,NULL,NULL,0; 7,'9007199254740993','b',9007199254740993,0; 8,'1.0','B',1,1"#,
        ),
        (
            r#"CREATE TRIGGER g AFTER UPDATE ON k BEGIN UPDATE k SET a = a || 'x' WHERE id = 3; END; UPDATE k SET hit = hit + 1 WHERE n = 1"#,
            r#"-> 1,'a','a',1,1; 2,'A','A',1,1; 3,'a xxxx','a ',2,0; 4,'1','1',3,0; 5,'01','01',1,1; 6,NULL,NULL,NULL,0; 7,'9007199254740993','b',9007199254740993,0; 8,'1.0','B',1,1"#,
        ),
        (
            r#"CREATE TRIGGER g AFTER DELETE ON k BEGIN UPDATE k SET hit = 7 WHERE n = old.n; END; DELETE FROM k WHERE id IN (2, 4)"#,
            r#"-> 1,'a','a',1,7; 3,'a ','a ',2,0; 5,'01','01',1,7; 6,NULL,NULL,NULL,0; 7,'9007199254740993','b',9007199254740993,0; 8,'1.0','B',1,7"#,
        ),
        (
            r#"CREATE TRIGGER g AFTER DELETE ON k BEGIN DELETE FROM k WHERE r = old.r; END; DELETE FROM k WHERE id IN (2, 4)"#,
            r#"-> 1,'a','a',1,0; 5,'01','01',1,0; 6,NULL,NULL,NULL,0; 8,'1.0','B',1,0"#,
        ),
        (
            r#"CREATE TRIGGER g AFTER DELETE ON k BEGIN UPDATE k SET id = id + 100 WHERE id = old.n; END; DELETE FROM k WHERE id IN (2, 4)"#,
            r#"-> 101,'a','a',1,0; 103,'a ','a ',2,0; 5,'01','01',1,0; 6,NULL,NULL,NULL,0; 7,'9007199254740993','b',9007199254740993,0; 8,'1.0','B',1,0"#,
        ),
        (
            r#"CREATE TRIGGER g AFTER DELETE ON k BEGIN UPDATE k SET hit = nosuch(1) WHERE id = old.id; END; DELETE FROM k WHERE id IN (2, 4)"#,
            r#"error: no such function: nosuch -> 1,'a','a',1,0; 2,'A','A',1,0; 3,'a ','a ',2,0; 4,'1','1',3,0; 5,'01','01',1,0; 6,NULL,NULL,NULL,0; 7,'9007199254740993','b',9007199254740993,0; 8,'1.0','B',1,0"#,
        ),
        (
            r#"CREATE TRIGGER g AFTER DELETE ON k BEGIN UPDATE OR REPLACE k SET a = old.a WHERE id = 5; END; DELETE FROM k WHERE id IN (2, 4)"#,
            r#"-> 1,'a','a',1,0; 3,'a ','a ',2,0; 5,'1','01',1,0; 6,NULL,NULL,NULL,0; 7,'9007199254740993','b',9007199254740993,0; 8,'1.0','B',1,0"#,
        ),
    ];
    check(&setup, &cases, Some(r#"SELECT id, a, b, n, hit FROM k"#));
}

/// Which row `DO UPDATE` changes if a new one collides with several, and subqueries that run once for all rows.
#[test]
fn upserts_choose_rows_like_sqlite() {
    let setup = [
        r#"CREATE TABLE w(id INT PRIMARY KEY, a, b, c) WITHOUT ROWID"#,
        r#"CREATE UNIQUE INDEX w_a ON w(a)"#,
        r#"CREATE UNIQUE INDEX w_b ON w(b)"#,
        r#"CREATE TABLE x(a UNIQUE, b UNIQUE, c, id INT PRIMARY KEY) WITHOUT ROWID"#,
        r#"CREATE TABLE r(id INTEGER PRIMARY KEY, a UNIQUE, b, c)"#,
        r#"CREATE UNIQUE INDEX r_b ON r(b)"#,
        r#"CREATE TABLE l(x)"#,
        r#"INSERT INTO w(id, a, b, c) VALUES (1, 1, 1, 0), (2, 2, 2, 0), (3, 3, 3, 0)"#,
        r#"INSERT INTO x(id, a, b, c) VALUES (1, 1, 1, 0), (2, 2, 2, 0), (3, 3, 3, 0)"#,
        r#"INSERT INTO r(id, a, b, c) VALUES (1, 1, 1, 0), (2, 2, 2, 0), (3, 3, 3, 0)"#,
    ];
    let cases = [
        (
            r#"INSERT INTO w(id, a, b, c) VALUES (1, 2, 3, 0) ON CONFLICT DO UPDATE SET c = c + 1"#,
            r#"-> '1:1:0 2:2:0 3:3:1','1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0'"#,
        ),
        (
            r#"INSERT INTO w(id, a, b, c) VALUES (9, 1, 2, 0) ON CONFLICT DO UPDATE SET c = c + 1"#,
            r#"-> '1:1:0 2:2:1 3:3:0','1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0'"#,
        ),
        (
            r#"INSERT INTO w(id, a, b, c) VALUES (1, 9, 9, 0), (2, 1, 9, 0), (3, 3, 1, 0) ON CONFLICT DO UPDATE SET c = c + 1"#,
            r#"-> '1:1:3 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0'"#,
        ),
        (
            r#"INSERT INTO w(id, a, b, c) VALUES (1, 2, 3, 0) ON CONFLICT(a) DO UPDATE SET c = c + 1 ON CONFLICT(id) DO UPDATE SET c = c + 10"#,
            r#"-> '1:1:0 2:2:1 3:3:0','1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0'"#,
        ),
        (
            r#"INSERT INTO w(id, a, b, c) VALUES (9, 1, 2, 0) ON CONFLICT(a) DO UPDATE SET c = c + 1 ON CONFLICT(id) DO UPDATE SET c = c + 10"#,
            r#"-> '1:1:1 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0'"#,
        ),
        (
            r#"INSERT INTO w(id, a, b, c) VALUES (1, 9, 9, 0), (2, 1, 9, 0), (3, 3, 1, 0) ON CONFLICT(a) DO UPDATE SET c = c + 1 ON CONFLICT(id) DO UPDATE SET c = c + 10"#,
            r#"-> '1:1:11 2:2:0 3:3:1','1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0'"#,
        ),
        (
            r#"INSERT INTO w(id, a, b, c) VALUES (1, 2, 3, 0) ON CONFLICT(id) DO UPDATE SET c = c + 1 ON CONFLICT DO UPDATE SET c = c + 10"#,
            r#"-> '1:1:1 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0'"#,
        ),
        (
            r#"INSERT INTO w(id, a, b, c) VALUES (9, 1, 2, 0) ON CONFLICT(id) DO UPDATE SET c = c + 1 ON CONFLICT DO UPDATE SET c = c + 10"#,
            r#"-> '1:1:0 2:2:10 3:3:0','1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0'"#,
        ),
        (
            r#"INSERT INTO w(id, a, b, c) VALUES (1, 9, 9, 0), (2, 1, 9, 0), (3, 3, 1, 0) ON CONFLICT(id) DO UPDATE SET c = c + 1 ON CONFLICT DO UPDATE SET c = c + 10"#,
            r#"-> '1:1:1 2:2:1 3:3:1','1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0'"#,
        ),
        (
            r#"INSERT INTO w(id, a, b, c) VALUES (1, 2, 3, 0) ON CONFLICT(c) DO NOTHING"#,
            r#"error: ON CONFLICT clause does not match any PRIMARY KEY or UNIQUE constraint -> '1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0'"#,
        ),
        (
            r#"INSERT INTO w(id, a, b, c) VALUES (9, 1, 2, 0) ON CONFLICT(c) DO NOTHING"#,
            r#"error: ON CONFLICT clause does not match any PRIMARY KEY or UNIQUE constraint -> '1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0'"#,
        ),
        (
            r#"INSERT INTO w(id, a, b, c) VALUES (1, 9, 9, 0), (2, 1, 9, 0), (3, 3, 1, 0) ON CONFLICT(c) DO NOTHING"#,
            r#"error: ON CONFLICT clause does not match any PRIMARY KEY or UNIQUE constraint -> '1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0'"#,
        ),
        (
            r#"INSERT INTO w(id, a, b, c) VALUES (1, 2, 3, 0) ON CONFLICT(id) DO NOTHING ON CONFLICT(c) DO NOTHING"#,
            r#"error: 2nd ON CONFLICT clause does not match any PRIMARY KEY or UNIQUE constraint -> '1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0'"#,
        ),
        (
            r#"INSERT INTO w(id, a, b, c) VALUES (9, 1, 2, 0) ON CONFLICT(id) DO NOTHING ON CONFLICT(c) DO NOTHING"#,
            r#"error: 2nd ON CONFLICT clause does not match any PRIMARY KEY or UNIQUE constraint -> '1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0'"#,
        ),
        (
            r#"INSERT INTO w(id, a, b, c) VALUES (1, 9, 9, 0), (2, 1, 9, 0), (3, 3, 1, 0) ON CONFLICT(id) DO NOTHING ON CONFLICT(c) DO NOTHING"#,
            r#"error: 2nd ON CONFLICT clause does not match any PRIMARY KEY or UNIQUE constraint -> '1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0'"#,
        ),
        (
            r#"INSERT INTO w(id, a, b, c) VALUES (1, 2, 3, 0)"#,
            r#"error: UNIQUE constraint failed: w.b -> '1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0'"#,
        ),
        (
            r#"INSERT INTO w(id, a, b, c) VALUES (9, 1, 2, 0)"#,
            r#"error: UNIQUE constraint failed: w.b -> '1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0'"#,
        ),
        (
            r#"INSERT INTO w(id, a, b, c) VALUES (1, 9, 9, 0), (2, 1, 9, 0), (3, 3, 1, 0)"#,
            r#"error: UNIQUE constraint failed: w.id -> '1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0'"#,
        ),
        (
            r#"INSERT INTO x(id, a, b, c) VALUES (1, 2, 3, 0) ON CONFLICT DO UPDATE SET c = c + 1"#,
            r#"-> '1:1:0 2:2:0 3:3:0','1:1:1 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0'"#,
        ),
        (
            r#"INSERT INTO x(id, a, b, c) VALUES (9, 1, 2, 0) ON CONFLICT DO UPDATE SET c = c + 1"#,
            r#"-> '1:1:0 2:2:0 3:3:0','1:1:0 2:2:1 3:3:0','1:1:0 2:2:0 3:3:0'"#,
        ),
        (
            r#"INSERT INTO x(id, a, b, c) VALUES (1, 9, 9, 0), (2, 1, 9, 0), (3, 3, 1, 0) ON CONFLICT DO UPDATE SET c = c + 1"#,
            r#"-> '1:1:0 2:2:0 3:3:0','1:1:1 2:2:1 3:3:1','1:1:0 2:2:0 3:3:0'"#,
        ),
        (
            r#"INSERT INTO x(id, a, b, c) VALUES (1, 2, 3, 0) ON CONFLICT(a) DO UPDATE SET c = c + 1 ON CONFLICT(id) DO UPDATE SET c = c + 10"#,
            r#"-> '1:1:0 2:2:0 3:3:0','1:1:0 2:2:1 3:3:0','1:1:0 2:2:0 3:3:0'"#,
        ),
        (
            r#"INSERT INTO x(id, a, b, c) VALUES (9, 1, 2, 0) ON CONFLICT(a) DO UPDATE SET c = c + 1 ON CONFLICT(id) DO UPDATE SET c = c + 10"#,
            r#"-> '1:1:0 2:2:0 3:3:0','1:1:1 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0'"#,
        ),
        (
            r#"INSERT INTO x(id, a, b, c) VALUES (1, 9, 9, 0), (2, 1, 9, 0), (3, 3, 1, 0) ON CONFLICT(a) DO UPDATE SET c = c + 1 ON CONFLICT(id) DO UPDATE SET c = c + 10"#,
            r#"-> '1:1:0 2:2:0 3:3:0','1:1:11 2:2:0 3:3:1','1:1:0 2:2:0 3:3:0'"#,
        ),
        (
            r#"INSERT INTO x(id, a, b, c) VALUES (1, 2, 3, 0) ON CONFLICT(id) DO UPDATE SET c = c + 1 ON CONFLICT DO UPDATE SET c = c + 10"#,
            r#"-> '1:1:0 2:2:0 3:3:0','1:1:1 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0'"#,
        ),
        (
            r#"INSERT INTO x(id, a, b, c) VALUES (9, 1, 2, 0) ON CONFLICT(id) DO UPDATE SET c = c + 1 ON CONFLICT DO UPDATE SET c = c + 10"#,
            r#"-> '1:1:0 2:2:0 3:3:0','1:1:0 2:2:10 3:3:0','1:1:0 2:2:0 3:3:0'"#,
        ),
        (
            r#"INSERT INTO x(id, a, b, c) VALUES (1, 9, 9, 0), (2, 1, 9, 0), (3, 3, 1, 0) ON CONFLICT(id) DO UPDATE SET c = c + 1 ON CONFLICT DO UPDATE SET c = c + 10"#,
            r#"-> '1:1:0 2:2:0 3:3:0','1:1:1 2:2:1 3:3:1','1:1:0 2:2:0 3:3:0'"#,
        ),
        (
            r#"INSERT INTO x(id, a, b, c) VALUES (1, 2, 3, 0) ON CONFLICT(c) DO NOTHING"#,
            r#"error: ON CONFLICT clause does not match any PRIMARY KEY or UNIQUE constraint -> '1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0'"#,
        ),
        (
            r#"INSERT INTO x(id, a, b, c) VALUES (9, 1, 2, 0) ON CONFLICT(c) DO NOTHING"#,
            r#"error: ON CONFLICT clause does not match any PRIMARY KEY or UNIQUE constraint -> '1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0'"#,
        ),
        (
            r#"INSERT INTO x(id, a, b, c) VALUES (1, 9, 9, 0), (2, 1, 9, 0), (3, 3, 1, 0) ON CONFLICT(c) DO NOTHING"#,
            r#"error: ON CONFLICT clause does not match any PRIMARY KEY or UNIQUE constraint -> '1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0'"#,
        ),
        (
            r#"INSERT INTO x(id, a, b, c) VALUES (1, 2, 3, 0) ON CONFLICT(id) DO NOTHING ON CONFLICT(c) DO NOTHING"#,
            r#"error: 2nd ON CONFLICT clause does not match any PRIMARY KEY or UNIQUE constraint -> '1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0'"#,
        ),
        (
            r#"INSERT INTO x(id, a, b, c) VALUES (9, 1, 2, 0) ON CONFLICT(id) DO NOTHING ON CONFLICT(c) DO NOTHING"#,
            r#"error: 2nd ON CONFLICT clause does not match any PRIMARY KEY or UNIQUE constraint -> '1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0'"#,
        ),
        (
            r#"INSERT INTO x(id, a, b, c) VALUES (1, 9, 9, 0), (2, 1, 9, 0), (3, 3, 1, 0) ON CONFLICT(id) DO NOTHING ON CONFLICT(c) DO NOTHING"#,
            r#"error: 2nd ON CONFLICT clause does not match any PRIMARY KEY or UNIQUE constraint -> '1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0'"#,
        ),
        (
            r#"INSERT INTO x(id, a, b, c) VALUES (1, 2, 3, 0)"#,
            r#"error: UNIQUE constraint failed: x.id -> '1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0'"#,
        ),
        (
            r#"INSERT INTO x(id, a, b, c) VALUES (9, 1, 2, 0)"#,
            r#"error: UNIQUE constraint failed: x.b -> '1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0'"#,
        ),
        (
            r#"INSERT INTO x(id, a, b, c) VALUES (1, 9, 9, 0), (2, 1, 9, 0), (3, 3, 1, 0)"#,
            r#"error: UNIQUE constraint failed: x.id -> '1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0'"#,
        ),
        (
            r#"INSERT INTO r(id, a, b, c) VALUES (1, 2, 3, 0) ON CONFLICT DO UPDATE SET c = c + 1"#,
            r#"-> '1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0','1:1:1 2:2:0 3:3:0'"#,
        ),
        (
            r#"INSERT INTO r(id, a, b, c) VALUES (9, 1, 2, 0) ON CONFLICT DO UPDATE SET c = c + 1"#,
            r#"-> '1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0','1:1:0 2:2:1 3:3:0'"#,
        ),
        (
            r#"INSERT INTO r(id, a, b, c) VALUES (1, 9, 9, 0), (2, 1, 9, 0), (3, 3, 1, 0) ON CONFLICT DO UPDATE SET c = c + 1"#,
            r#"-> '1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0','1:1:1 2:2:1 3:3:1'"#,
        ),
        (
            r#"INSERT INTO r(id, a, b, c) VALUES (1, 2, 3, 0) ON CONFLICT(a) DO UPDATE SET c = c + 1 ON CONFLICT(id) DO UPDATE SET c = c + 10"#,
            r#"-> '1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0','1:1:0 2:2:1 3:3:0'"#,
        ),
        (
            r#"INSERT INTO r(id, a, b, c) VALUES (9, 1, 2, 0) ON CONFLICT(a) DO UPDATE SET c = c + 1 ON CONFLICT(id) DO UPDATE SET c = c + 10"#,
            r#"-> '1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0','1:1:1 2:2:0 3:3:0'"#,
        ),
        (
            r#"INSERT INTO r(id, a, b, c) VALUES (1, 9, 9, 0), (2, 1, 9, 0), (3, 3, 1, 0) ON CONFLICT(a) DO UPDATE SET c = c + 1 ON CONFLICT(id) DO UPDATE SET c = c + 10"#,
            r#"-> '1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0','1:1:11 2:2:0 3:3:1'"#,
        ),
        (
            r#"INSERT INTO r(id, a, b, c) VALUES (1, 2, 3, 0) ON CONFLICT(id) DO UPDATE SET c = c + 1 ON CONFLICT DO UPDATE SET c = c + 10"#,
            r#"-> '1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0','1:1:1 2:2:0 3:3:0'"#,
        ),
        (
            r#"INSERT INTO r(id, a, b, c) VALUES (9, 1, 2, 0) ON CONFLICT(id) DO UPDATE SET c = c + 1 ON CONFLICT DO UPDATE SET c = c + 10"#,
            r#"-> '1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0','1:1:0 2:2:10 3:3:0'"#,
        ),
        (
            r#"INSERT INTO r(id, a, b, c) VALUES (1, 9, 9, 0), (2, 1, 9, 0), (3, 3, 1, 0) ON CONFLICT(id) DO UPDATE SET c = c + 1 ON CONFLICT DO UPDATE SET c = c + 10"#,
            r#"-> '1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0','1:1:1 2:2:1 3:3:1'"#,
        ),
        (
            r#"INSERT INTO r(id, a, b, c) VALUES (1, 2, 3, 0) ON CONFLICT(c) DO NOTHING"#,
            r#"error: ON CONFLICT clause does not match any PRIMARY KEY or UNIQUE constraint -> '1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0'"#,
        ),
        (
            r#"INSERT INTO r(id, a, b, c) VALUES (9, 1, 2, 0) ON CONFLICT(c) DO NOTHING"#,
            r#"error: ON CONFLICT clause does not match any PRIMARY KEY or UNIQUE constraint -> '1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0'"#,
        ),
        (
            r#"INSERT INTO r(id, a, b, c) VALUES (1, 9, 9, 0), (2, 1, 9, 0), (3, 3, 1, 0) ON CONFLICT(c) DO NOTHING"#,
            r#"error: ON CONFLICT clause does not match any PRIMARY KEY or UNIQUE constraint -> '1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0'"#,
        ),
        (
            r#"INSERT INTO r(id, a, b, c) VALUES (1, 2, 3, 0) ON CONFLICT(id) DO NOTHING ON CONFLICT(c) DO NOTHING"#,
            r#"error: 2nd ON CONFLICT clause does not match any PRIMARY KEY or UNIQUE constraint -> '1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0'"#,
        ),
        (
            r#"INSERT INTO r(id, a, b, c) VALUES (9, 1, 2, 0) ON CONFLICT(id) DO NOTHING ON CONFLICT(c) DO NOTHING"#,
            r#"error: 2nd ON CONFLICT clause does not match any PRIMARY KEY or UNIQUE constraint -> '1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0'"#,
        ),
        (
            r#"INSERT INTO r(id, a, b, c) VALUES (1, 9, 9, 0), (2, 1, 9, 0), (3, 3, 1, 0) ON CONFLICT(id) DO NOTHING ON CONFLICT(c) DO NOTHING"#,
            r#"error: 2nd ON CONFLICT clause does not match any PRIMARY KEY or UNIQUE constraint -> '1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0'"#,
        ),
        (
            r#"INSERT INTO r(id, a, b, c) VALUES (1, 2, 3, 0)"#,
            r#"error: UNIQUE constraint failed: r.id -> '1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0'"#,
        ),
        (
            r#"INSERT INTO r(id, a, b, c) VALUES (9, 1, 2, 0)"#,
            r#"error: UNIQUE constraint failed: r.b -> '1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0'"#,
        ),
        (
            r#"INSERT INTO r(id, a, b, c) VALUES (1, 9, 9, 0), (2, 1, 9, 0), (3, 3, 1, 0)"#,
            r#"error: UNIQUE constraint failed: r.id -> '1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0'"#,
        ),
        (
            r#"CREATE TRIGGER g AFTER UPDATE ON w BEGIN INSERT INTO l VALUES (new.id); END; INSERT INTO w(id, a, b, c) VALUES (1, 11, 11, 0), (2, 12, 12, 0), (3, 13, 13, 0) ON CONFLICT(id) DO UPDATE SET c = (SELECT count(*) FROM l)"#,
            r#"-> '1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0'"#,
        ),
        (
            r#"INSERT INTO x(id, a, b, c) VALUES (1, 11, 11, 0), (2, 12, 12, 0), (3, 13, 13, 0) ON CONFLICT(id) DO UPDATE SET c = (SELECT count(*) FROM l)"#,
            r#"-> '1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0'"#,
        ),
        (
            r#"CREATE TRIGGER g AFTER UPDATE ON w BEGIN INSERT INTO l VALUES (new.id); END; INSERT INTO w(id, a, b, c) VALUES (1, 11, 11, 0), (2, 12, 12, 0), (3, 13, 13, 0) ON CONFLICT(id) DO UPDATE SET c = (SELECT sum(c) FROM w)"#,
            r#"-> '1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0'"#,
        ),
        (
            r#"INSERT INTO x(id, a, b, c) VALUES (1, 11, 11, 0), (2, 12, 12, 0), (3, 13, 13, 0) ON CONFLICT(id) DO UPDATE SET c = (SELECT sum(c) FROM w)"#,
            r#"-> '1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0'"#,
        ),
        (
            r#"CREATE TRIGGER g AFTER UPDATE ON w BEGIN INSERT INTO l VALUES (new.id); END; INSERT INTO w(id, a, b, c) VALUES (1, 11, 11, 0), (2, 12, 12, 0), (3, 13, 13, 0) ON CONFLICT(id) DO UPDATE SET c = (SELECT sum(c) + excluded.a FROM w)"#,
            r#"-> '1:1:11 2:2:23 3:3:47','1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0'"#,
        ),
        (
            r#"INSERT INTO x(id, a, b, c) VALUES (1, 11, 11, 0), (2, 12, 12, 0), (3, 13, 13, 0) ON CONFLICT(id) DO UPDATE SET c = (SELECT sum(c) + excluded.a FROM w)"#,
            r#"-> '1:1:0 2:2:0 3:3:0','1:1:11 2:2:12 3:3:13','1:1:0 2:2:0 3:3:0'"#,
        ),
        (
            r#"CREATE TRIGGER g AFTER UPDATE ON w BEGIN INSERT INTO l VALUES (new.id); END; INSERT INTO w(id, a, b, c) VALUES (1, 11, 11, 0), (2, 12, 12, 0), (3, 13, 13, 0) ON CONFLICT(id) DO UPDATE SET c = (SELECT count(*) FROM l) WHERE excluded.a > 11"#,
            r#"-> '1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0'"#,
        ),
        (
            r#"INSERT INTO x(id, a, b, c) VALUES (1, 11, 11, 0), (2, 12, 12, 0), (3, 13, 13, 0) ON CONFLICT(id) DO UPDATE SET c = (SELECT count(*) FROM l) WHERE excluded.a > 11"#,
            r#"-> '1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0'"#,
        ),
        (
            r#"CREATE TRIGGER g AFTER UPDATE ON w BEGIN INSERT INTO l VALUES (new.id); END; INSERT INTO w(id, a, b, c) VALUES (1, 11, 11, 0), (2, 12, 12, 0), (3, 13, 13, 0) ON CONFLICT(id) DO UPDATE SET a = excluded.a, c = CASE WHEN (SELECT count(*) FROM l) > 0 THEN 5 ELSE 6 END"#,
            r#"-> '1:11:6 2:12:6 3:13:6','1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0'"#,
        ),
        (
            r#"INSERT INTO x(id, a, b, c) VALUES (1, 11, 11, 0), (2, 12, 12, 0), (3, 13, 13, 0) ON CONFLICT(id) DO UPDATE SET a = excluded.a, c = CASE WHEN (SELECT count(*) FROM l) > 0 THEN 5 ELSE 6 END"#,
            r#"-> '1:1:0 2:2:0 3:3:0','1:11:6 2:12:6 3:13:6','1:1:0 2:2:0 3:3:0'"#,
        ),
        (
            r#"CREATE TRIGGER g AFTER UPDATE ON w BEGIN INSERT INTO l VALUES (new.id); END; INSERT INTO w(id, a, b, c) VALUES (1, 11, 11, 0), (2, 12, 12, 0), (3, 13, 13, 0) ON CONFLICT(id) DO UPDATE SET c = c + EXISTS (SELECT 1 FROM l)"#,
            r#"-> '1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0'"#,
        ),
        (
            r#"INSERT INTO x(id, a, b, c) VALUES (1, 11, 11, 0), (2, 12, 12, 0), (3, 13, 13, 0) ON CONFLICT(id) DO UPDATE SET c = c + EXISTS (SELECT 1 FROM l)"#,
            r#"-> '1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0'"#,
        ),
        (
            r#"CREATE TRIGGER g AFTER UPDATE ON w BEGIN INSERT INTO l VALUES (new.id); END; INSERT INTO w(id, a, b, c) VALUES (1, 11, 11, 0), (2, 12, 12, 0), (3, 13, 13, 0) ON CONFLICT(id) DO UPDATE SET c = 10 IN (SELECT c FROM w)"#,
            r#"-> '1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0'"#,
        ),
        (
            r#"INSERT INTO x(id, a, b, c) VALUES (1, 11, 11, 0), (2, 12, 12, 0), (3, 13, 13, 0) ON CONFLICT(id) DO UPDATE SET c = 10 IN (SELECT c FROM w)"#,
            r#"-> '1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0','1:1:0 2:2:0 3:3:0'"#,
        ),
    ];
    check(
        &setup,
        &cases,
        Some(
            r#"SELECT (SELECT group_concat(id || ':' || a || ':' || c, ' ') FROM w), (SELECT group_concat(id || ':' || a || ':' || c, ' ') FROM x), (SELECT group_concat(id || ':' || a || ':' || c, ' ') FROM r)"#,
        ),
    );
}

/// Rows of a table `WITHOUT ROWID` that keep their key while they grow, shrink or move to overflow pages.
#[test]
fn rows_without_rowid_are_overwritten_like_sqlite() {
    let setup = [
        r#"PRAGMA page_size = 512"#,
        r#"CREATE TABLE w(k TEXT COLLATE NOCASE, n INT, v, u UNIQUE, hit INT, PRIMARY KEY(k, n)) WITHOUT ROWID"#,
        r#"CREATE INDEX w_v ON w(v)"#,
        r#"CREATE INDEX w_p ON w(hit) WHERE v IS NOT NULL"#,
        r#"INSERT INTO w VALUES ('a', 1, 'va', 'ua', 0), ('b', 2, 'vb', 'ub', 0), ('b', 3, substr(hex(zeroblob(400)), 1, 90), 'ub3', 0), ('c', 3, substr(hex(zeroblob(400)), 1, 700), 'uc', 0), ('e', 5, NULL, NULL, 0)"#,
    ];
    let cases = [
        (
            r#"UPDATE w SET v = 'b' WHERE k = 'b'"#,
            r#"-> 'a',1,2,0,1,2,0,4; 'b',2,1,1,1,2,0,4; 'b',3,1,1,1,3,0,4; 'c',3,700,1,1,2,0,4; 'e',5,NULL,NULL,NULL,NULL,0,4"#,
        ),
        (
            r#"UPDATE w SET v = 'b' WHERE k = 'B' AND n = 2"#,
            r#"-> 'a',1,2,0,1,2,0,4; 'b',2,1,1,1,2,0,4; 'b',3,90,1,1,3,0,4; 'c',3,700,1,1,2,0,4; 'e',5,NULL,NULL,NULL,NULL,0,4"#,
        ),
        (
            r#"UPDATE w SET v = 'b' WHERE n = '2' AND k = 'b'"#,
            r#"-> 'a',1,2,0,1,2,0,4; 'b',2,1,1,1,2,0,4; 'b',3,90,1,1,3,0,4; 'c',3,700,1,1,2,0,4; 'e',5,NULL,NULL,NULL,NULL,0,4"#,
        ),
        (
            r#"UPDATE w SET v = 'b' WHERE k = 'c' AND n = 3 AND v IS NOT NULL"#,
            r#"-> 'a',1,2,0,1,2,0,4; 'b',2,2,0,1,2,0,4; 'b',3,90,1,1,3,0,4; 'c',3,1,1,1,2,0,4; 'e',5,NULL,NULL,NULL,NULL,0,4"#,
        ),
        (
            r#"UPDATE w SET v = 'b' WHERE 'd' = k AND n = 9"#,
            r#"-> 'a',1,2,0,1,2,0,4; 'b',2,2,0,1,2,0,4; 'b',3,90,1,1,3,0,4; 'c',3,700,1,1,2,0,4; 'e',5,NULL,NULL,NULL,NULL,0,4"#,
        ),
        (
            r#"UPDATE w SET v = 'b' WHERE n = 3"#,
            r#"-> 'a',1,2,0,1,2,0,4; 'b',2,2,0,1,2,0,4; 'b',3,1,1,1,3,0,4; 'c',3,1,1,1,2,0,4; 'e',5,NULL,NULL,NULL,NULL,0,4"#,
        ),
        (
            r#"UPDATE w SET k = 'b' WHERE k = 'b' AND n = 2"#,
            r#"-> 'a',1,2,0,1,2,0,4; 'b',2,2,0,1,2,0,4; 'b',3,90,1,1,3,0,4; 'c',3,700,1,1,2,0,4; 'e',5,NULL,NULL,NULL,NULL,0,4"#,
        ),
        (
            r#"UPDATE w SET u = 'b', n = n + 0 WHERE k = 'b'"#,
            r#"error: UNIQUE constraint failed: w.u -> 'a',1,2,0,1,2,0,4; 'b',2,2,0,1,2,0,4; 'b',3,90,1,1,3,0,4; 'c',3,700,1,1,2,0,4; 'e',5,NULL,NULL,NULL,NULL,0,4"#,
        ),
        (
            r#"INSERT INTO w VALUES ('B', 2, 'b', 'new', 0) ON CONFLICT DO UPDATE SET v = excluded.v, hit = hit + 1"#,
            r#"-> 'a',1,2,0,1,2,0,4; 'b',2,1,1,1,2,1,4; 'b',3,90,1,1,3,0,4; 'c',3,700,1,1,2,0,4; 'e',5,NULL,NULL,NULL,NULL,0,4"#,
        ),
        (
            r#"INSERT INTO w VALUES ('c', 3, 1, 'b', 0), ('c', 3, 2, 'q', 0), ('d', 4, 3, 'new', 0) ON CONFLICT(k, n) DO UPDATE SET v = excluded.v, u = excluded.u, k = excluded.k"#,
            r#"-> 'a',1,2,0,1,2,0,3; 'b',2,2,0,1,2,0,3; 'b',3,90,1,1,3,0,3; 'c',3,1,1,1,1,0,3; 'd',4,1,1,1,3,0,3; 'e',5,NULL,NULL,NULL,NULL,0,3"#,
        ),
        (
            r#"UPDATE w SET v = 'B' WHERE k = 'b'"#,
            r#"-> 'a',1,2,0,1,2,0,4; 'b',2,1,1,1,2,0,4; 'b',3,1,1,1,3,0,4; 'c',3,700,1,1,2,0,4; 'e',5,NULL,NULL,NULL,NULL,0,4"#,
        ),
        (
            r#"UPDATE w SET v = 'B' WHERE k = 'B' AND n = 2"#,
            r#"-> 'a',1,2,0,1,2,0,4; 'b',2,1,1,1,2,0,4; 'b',3,90,1,1,3,0,4; 'c',3,700,1,1,2,0,4; 'e',5,NULL,NULL,NULL,NULL,0,4"#,
        ),
        (
            r#"UPDATE w SET v = 'B' WHERE n = '2' AND k = 'b'"#,
            r#"-> 'a',1,2,0,1,2,0,4; 'b',2,1,1,1,2,0,4; 'b',3,90,1,1,3,0,4; 'c',3,700,1,1,2,0,4; 'e',5,NULL,NULL,NULL,NULL,0,4"#,
        ),
        (
            r#"UPDATE w SET v = 'B' WHERE k = 'c' AND n = 3 AND v IS NOT NULL"#,
            r#"-> 'a',1,2,0,1,2,0,4; 'b',2,2,0,1,2,0,4; 'b',3,90,1,1,3,0,4; 'c',3,1,1,1,2,0,4; 'e',5,NULL,NULL,NULL,NULL,0,4"#,
        ),
        (
            r#"UPDATE w SET v = 'B' WHERE 'd' = k AND n = 9"#,
            r#"-> 'a',1,2,0,1,2,0,4; 'b',2,2,0,1,2,0,4; 'b',3,90,1,1,3,0,4; 'c',3,700,1,1,2,0,4; 'e',5,NULL,NULL,NULL,NULL,0,4"#,
        ),
        (
            r#"UPDATE w SET v = 'B' WHERE n = 3"#,
            r#"-> 'a',1,2,0,1,2,0,4; 'b',2,2,0,1,2,0,4; 'b',3,1,1,1,3,0,4; 'c',3,1,1,1,2,0,4; 'e',5,NULL,NULL,NULL,NULL,0,4"#,
        ),
        (
            r#"UPDATE w SET k = 'B' WHERE k = 'b' AND n = 2"#,
            r#"-> 'B',2,2,0,1,2,0,4; 'a',1,2,0,1,2,0,4; 'b',3,90,1,1,3,0,4; 'c',3,700,1,1,2,0,4; 'e',5,NULL,NULL,NULL,NULL,0,4"#,
        ),
        (
            r#"UPDATE w SET u = 'B', n = n + 0 WHERE k = 'b'"#,
            r#"error: UNIQUE constraint failed: w.u -> 'a',1,2,0,1,2,0,4; 'b',2,2,0,1,2,0,4; 'b',3,90,1,1,3,0,4; 'c',3,700,1,1,2,0,4; 'e',5,NULL,NULL,NULL,NULL,0,4"#,
        ),
        (
            r#"INSERT INTO w VALUES ('B', 2, 'B', 'new', 0) ON CONFLICT DO UPDATE SET v = excluded.v, hit = hit + 1"#,
            r#"-> 'a',1,2,0,1,2,0,4; 'b',2,1,1,1,2,1,4; 'b',3,90,1,1,3,0,4; 'c',3,700,1,1,2,0,4; 'e',5,NULL,NULL,NULL,NULL,0,4"#,
        ),
        (
            r#"INSERT INTO w VALUES ('c', 3, 1, 'B', 0), ('c', 3, 2, 'q', 0), ('d', 4, 3, 'new', 0) ON CONFLICT(k, n) DO UPDATE SET v = excluded.v, u = excluded.u, k = excluded.k"#,
            r#"-> 'a',1,2,0,1,2,0,3; 'b',2,2,0,1,2,0,3; 'b',3,90,1,1,3,0,3; 'c',3,1,1,1,1,0,3; 'd',4,1,1,1,3,0,3; 'e',5,NULL,NULL,NULL,NULL,0,3"#,
        ),
        (
            r#"UPDATE w SET v = 'zz' WHERE k = 'b'"#,
            r#"-> 'a',1,2,0,1,2,0,4; 'b',2,2,0,1,2,0,4; 'b',3,2,0,1,3,0,4; 'c',3,700,1,1,2,0,4; 'e',5,NULL,NULL,NULL,NULL,0,4"#,
        ),
        (
            r#"UPDATE w SET v = 'zz' WHERE k = 'B' AND n = 2"#,
            r#"-> 'a',1,2,0,1,2,0,4; 'b',2,2,0,1,2,0,4; 'b',3,90,1,1,3,0,4; 'c',3,700,1,1,2,0,4; 'e',5,NULL,NULL,NULL,NULL,0,4"#,
        ),
        (
            r#"UPDATE w SET v = 'zz' WHERE n = '2' AND k = 'b'"#,
            r#"-> 'a',1,2,0,1,2,0,4; 'b',2,2,0,1,2,0,4; 'b',3,90,1,1,3,0,4; 'c',3,700,1,1,2,0,4; 'e',5,NULL,NULL,NULL,NULL,0,4"#,
        ),
        (
            r#"UPDATE w SET v = 'zz' WHERE k = 'c' AND n = 3 AND v IS NOT NULL"#,
            r#"-> 'a',1,2,0,1,2,0,4; 'b',2,2,0,1,2,0,4; 'b',3,90,1,1,3,0,4; 'c',3,2,0,1,2,0,4; 'e',5,NULL,NULL,NULL,NULL,0,4"#,
        ),
        (
            r#"UPDATE w SET v = 'zz' WHERE 'd' = k AND n = 9"#,
            r#"-> 'a',1,2,0,1,2,0,4; 'b',2,2,0,1,2,0,4; 'b',3,90,1,1,3,0,4; 'c',3,700,1,1,2,0,4; 'e',5,NULL,NULL,NULL,NULL,0,4"#,
        ),
        (
            r#"UPDATE w SET v = 'zz' WHERE n = 3"#,
            r#"-> 'a',1,2,0,1,2,0,4; 'b',2,2,0,1,2,0,4; 'b',3,2,0,1,3,0,4; 'c',3,2,0,1,2,0,4; 'e',5,NULL,NULL,NULL,NULL,0,4"#,
        ),
        (
            r#"UPDATE w SET k = 'zz' WHERE k = 'b' AND n = 2"#,
            r#"-> 'a',1,2,0,1,2,0,4; 'b',3,90,1,1,3,0,4; 'c',3,700,1,1,2,0,4; 'e',5,NULL,NULL,NULL,NULL,0,4; 'zz',2,2,0,1,2,0,4"#,
        ),
        (
            r#"UPDATE w SET u = 'zz', n = n + 0 WHERE k = 'b'"#,
            r#"error: UNIQUE constraint failed: w.u -> 'a',1,2,0,1,2,0,4; 'b',2,2,0,1,2,0,4; 'b',3,90,1,1,3,0,4; 'c',3,700,1,1,2,0,4; 'e',5,NULL,NULL,NULL,NULL,0,4"#,
        ),
        (
            r#"INSERT INTO w VALUES ('B', 2, 'zz', 'new', 0) ON CONFLICT DO UPDATE SET v = excluded.v, hit = hit + 1"#,
            r#"-> 'a',1,2,0,1,2,0,4; 'b',2,2,0,1,2,1,4; 'b',3,90,1,1,3,0,4; 'c',3,700,1,1,2,0,4; 'e',5,NULL,NULL,NULL,NULL,0,4"#,
        ),
        (
            r#"INSERT INTO w VALUES ('c', 3, 1, 'zz', 0), ('c', 3, 2, 'q', 0), ('d', 4, 3, 'new', 0) ON CONFLICT(k, n) DO UPDATE SET v = excluded.v, u = excluded.u, k = excluded.k"#,
            r#"-> 'a',1,2,0,1,2,0,3; 'b',2,2,0,1,2,0,3; 'b',3,90,1,1,3,0,3; 'c',3,1,1,1,1,0,3; 'd',4,1,1,1,3,0,3; 'e',5,NULL,NULL,NULL,NULL,0,3"#,
        ),
        (
            r#"UPDATE w SET v = NULL WHERE k = 'b'"#,
            r#"-> 'a',1,2,0,1,2,0,2; 'b',2,NULL,NULL,1,2,0,2; 'b',3,NULL,NULL,1,3,0,2; 'c',3,700,1,1,2,0,2; 'e',5,NULL,NULL,NULL,NULL,0,2"#,
        ),
        (
            r#"UPDATE w SET v = NULL WHERE k = 'B' AND n = 2"#,
            r#"-> 'a',1,2,0,1,2,0,3; 'b',2,NULL,NULL,1,2,0,3; 'b',3,90,1,1,3,0,3; 'c',3,700,1,1,2,0,3; 'e',5,NULL,NULL,NULL,NULL,0,3"#,
        ),
        (
            r#"UPDATE w SET v = NULL WHERE n = '2' AND k = 'b'"#,
            r#"-> 'a',1,2,0,1,2,0,3; 'b',2,NULL,NULL,1,2,0,3; 'b',3,90,1,1,3,0,3; 'c',3,700,1,1,2,0,3; 'e',5,NULL,NULL,NULL,NULL,0,3"#,
        ),
        (
            r#"UPDATE w SET v = NULL WHERE k = 'c' AND n = 3 AND v IS NOT NULL"#,
            r#"-> 'a',1,2,0,1,2,0,3; 'b',2,2,0,1,2,0,3; 'b',3,90,1,1,3,0,3; 'c',3,NULL,NULL,1,2,0,3; 'e',5,NULL,NULL,NULL,NULL,0,3"#,
        ),
        (
            r#"UPDATE w SET v = NULL WHERE 'd' = k AND n = 9"#,
            r#"-> 'a',1,2,0,1,2,0,4; 'b',2,2,0,1,2,0,4; 'b',3,90,1,1,3,0,4; 'c',3,700,1,1,2,0,4; 'e',5,NULL,NULL,NULL,NULL,0,4"#,
        ),
        (
            r#"UPDATE w SET v = NULL WHERE n = 3"#,
            r#"-> 'a',1,2,0,1,2,0,2; 'b',2,2,0,1,2,0,2; 'b',3,NULL,NULL,1,3,0,2; 'c',3,NULL,NULL,1,2,0,2; 'e',5,NULL,NULL,NULL,NULL,0,2"#,
        ),
        (
            r#"UPDATE w SET k = NULL WHERE k = 'b' AND n = 2"#,
            r#"error: NOT NULL constraint failed: w.k -> 'a',1,2,0,1,2,0,4; 'b',2,2,0,1,2,0,4; 'b',3,90,1,1,3,0,4; 'c',3,700,1,1,2,0,4; 'e',5,NULL,NULL,NULL,NULL,0,4"#,
        ),
        (
            r#"UPDATE w SET u = NULL, n = n + 0 WHERE k = 'b'"#,
            r#"-> 'a',1,2,0,1,2,0,4; 'b',2,2,0,NULL,NULL,0,4; 'b',3,90,1,NULL,NULL,0,4; 'c',3,700,1,1,2,0,4; 'e',5,NULL,NULL,NULL,NULL,0,4"#,
        ),
        (
            r#"INSERT INTO w VALUES ('B', 2, NULL, 'new', 0) ON CONFLICT DO UPDATE SET v = excluded.v, hit = hit + 1"#,
            r#"-> 'a',1,2,0,1,2,0,3; 'b',2,NULL,NULL,1,2,1,3; 'b',3,90,1,1,3,0,3; 'c',3,700,1,1,2,0,3; 'e',5,NULL,NULL,NULL,NULL,0,3"#,
        ),
        (
            r#"INSERT INTO w VALUES ('c', 3, 1, NULL, 0), ('c', 3, 2, 'q', 0), ('d', 4, 3, 'new', 0) ON CONFLICT(k, n) DO UPDATE SET v = excluded.v, u = excluded.u, k = excluded.k"#,
            r#"-> 'a',1,2,0,1,2,0,3; 'b',2,2,0,1,2,0,3; 'b',3,90,1,1,3,0,3; 'c',3,1,1,1,1,0,3; 'd',4,1,1,1,3,0,3; 'e',5,NULL,NULL,NULL,NULL,0,3"#,
        ),
        (
            r#"UPDATE w SET v = substr(hex(zeroblob(400)), 1, 5) WHERE k = 'b'"#,
            r#"-> 'a',1,2,0,1,2,0,4; 'b',2,5,1,1,2,0,4; 'b',3,5,1,1,3,0,4; 'c',3,700,1,1,2,0,4; 'e',5,NULL,NULL,NULL,NULL,0,4"#,
        ),
        (
            r#"UPDATE w SET v = substr(hex(zeroblob(400)), 1, 5) WHERE k = 'B' AND n = 2"#,
            r#"-> 'a',1,2,0,1,2,0,4; 'b',2,5,1,1,2,0,4; 'b',3,90,1,1,3,0,4; 'c',3,700,1,1,2,0,4; 'e',5,NULL,NULL,NULL,NULL,0,4"#,
        ),
        (
            r#"UPDATE w SET v = substr(hex(zeroblob(400)), 1, 5) WHERE n = '2' AND k = 'b'"#,
            r#"-> 'a',1,2,0,1,2,0,4; 'b',2,5,1,1,2,0,4; 'b',3,90,1,1,3,0,4; 'c',3,700,1,1,2,0,4; 'e',5,NULL,NULL,NULL,NULL,0,4"#,
        ),
        (
            r#"UPDATE w SET v = substr(hex(zeroblob(400)), 1, 5) WHERE k = 'c' AND n = 3 AND v IS NOT NULL"#,
            r#"-> 'a',1,2,0,1,2,0,4; 'b',2,2,0,1,2,0,4; 'b',3,90,1,1,3,0,4; 'c',3,5,1,1,2,0,4; 'e',5,NULL,NULL,NULL,NULL,0,4"#,
        ),
        (
            r#"UPDATE w SET v = substr(hex(zeroblob(400)), 1, 5) WHERE 'd' = k AND n = 9"#,
            r#"-> 'a',1,2,0,1,2,0,4; 'b',2,2,0,1,2,0,4; 'b',3,90,1,1,3,0,4; 'c',3,700,1,1,2,0,4; 'e',5,NULL,NULL,NULL,NULL,0,4"#,
        ),
        (
            r#"UPDATE w SET v = substr(hex(zeroblob(400)), 1, 5) WHERE n = 3"#,
            r#"-> 'a',1,2,0,1,2,0,4; 'b',2,2,0,1,2,0,4; 'b',3,5,1,1,3,0,4; 'c',3,5,1,1,2,0,4; 'e',5,NULL,NULL,NULL,NULL,0,4"#,
        ),
        (
            r#"UPDATE w SET k = substr(hex(zeroblob(400)), 1, 5) WHERE k = 'b' AND n = 2"#,
            r#"-> '00000',2,2,0,1,2,0,4; 'a',1,2,0,1,2,0,4; 'b',3,90,1,1,3,0,4; 'c',3,700,1,1,2,0,4; 'e',5,NULL,NULL,NULL,NULL,0,4"#,
        ),
        (
            r#"UPDATE w SET u = substr(hex(zeroblob(400)), 1, 5), n = n + 0 WHERE k = 'b'"#,
            r#"error: UNIQUE constraint failed: w.u -> 'a',1,2,0,1,2,0,4; 'b',2,2,0,1,2,0,4; 'b',3,90,1,1,3,0,4; 'c',3,700,1,1,2,0,4; 'e',5,NULL,NULL,NULL,NULL,0,4"#,
        ),
        (
            r#"INSERT INTO w VALUES ('B', 2, substr(hex(zeroblob(400)), 1, 5), 'new', 0) ON CONFLICT DO UPDATE SET v = excluded.v, hit = hit + 1"#,
            r#"-> 'a',1,2,0,1,2,0,4; 'b',2,5,1,1,2,1,4; 'b',3,90,1,1,3,0,4; 'c',3,700,1,1,2,0,4; 'e',5,NULL,NULL,NULL,NULL,0,4"#,
        ),
        (
            r#"INSERT INTO w VALUES ('c', 3, 1, substr(hex(zeroblob(400)), 1, 5), 0), ('c', 3, 2, 'q', 0), ('d', 4, 3, 'new', 0) ON CONFLICT(k, n) DO UPDATE SET v = excluded.v, u = excluded.u, k = excluded.k"#,
            r#"-> 'a',1,2,0,1,2,0,3; 'b',2,2,0,1,2,0,3; 'b',3,90,1,1,3,0,3; 'c',3,1,1,1,1,0,3; 'd',4,1,1,1,3,0,3; 'e',5,NULL,NULL,NULL,NULL,0,3"#,
        ),
        (
            r#"UPDATE w SET v = substr(hex(zeroblob(400)), 1, 90) WHERE k = 'b'"#,
            r#"-> 'a',1,2,0,1,2,0,4; 'b',2,90,1,1,2,0,4; 'b',3,90,1,1,3,0,4; 'c',3,700,1,1,2,0,4; 'e',5,NULL,NULL,NULL,NULL,0,4"#,
        ),
        (
            r#"UPDATE w SET v = substr(hex(zeroblob(400)), 1, 90) WHERE k = 'B' AND n = 2"#,
            r#"-> 'a',1,2,0,1,2,0,4; 'b',2,90,1,1,2,0,4; 'b',3,90,1,1,3,0,4; 'c',3,700,1,1,2,0,4; 'e',5,NULL,NULL,NULL,NULL,0,4"#,
        ),
        (
            r#"UPDATE w SET v = substr(hex(zeroblob(400)), 1, 90) WHERE n = '2' AND k = 'b'"#,
            r#"-> 'a',1,2,0,1,2,0,4; 'b',2,90,1,1,2,0,4; 'b',3,90,1,1,3,0,4; 'c',3,700,1,1,2,0,4; 'e',5,NULL,NULL,NULL,NULL,0,4"#,
        ),
        (
            r#"UPDATE w SET v = substr(hex(zeroblob(400)), 1, 90) WHERE k = 'c' AND n = 3 AND v IS NOT NULL"#,
            r#"-> 'a',1,2,0,1,2,0,4; 'b',2,2,0,1,2,0,4; 'b',3,90,1,1,3,0,4; 'c',3,90,1,1,2,0,4; 'e',5,NULL,NULL,NULL,NULL,0,4"#,
        ),
        (
            r#"UPDATE w SET v = substr(hex(zeroblob(400)), 1, 90) WHERE 'd' = k AND n = 9"#,
            r#"-> 'a',1,2,0,1,2,0,4; 'b',2,2,0,1,2,0,4; 'b',3,90,1,1,3,0,4; 'c',3,700,1,1,2,0,4; 'e',5,NULL,NULL,NULL,NULL,0,4"#,
        ),
        (
            r#"UPDATE w SET v = substr(hex(zeroblob(400)), 1, 90) WHERE n = 3"#,
            r#"-> 'a',1,2,0,1,2,0,4; 'b',2,2,0,1,2,0,4; 'b',3,90,1,1,3,0,4; 'c',3,90,1,1,2,0,4; 'e',5,NULL,NULL,NULL,NULL,0,4"#,
        ),
        (
            r#"UPDATE w SET k = substr(hex(zeroblob(400)), 1, 90) WHERE k = 'b' AND n = 2"#,
            r#"-> '000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000',2,2,0,1,2,0,4; 'a',1,2,0,1,2,0,4; 'b',3,90,1,1,3,0,4; 'c',3,700,1,1,2,0,4; 'e',5,NULL,NULL,NULL,NULL,0,4"#,
        ),
        (
            r#"UPDATE w SET u = substr(hex(zeroblob(400)), 1, 90), n = n + 0 WHERE k = 'b'"#,
            r#"error: UNIQUE constraint failed: w.u -> 'a',1,2,0,1,2,0,4; 'b',2,2,0,1,2,0,4; 'b',3,90,1,1,3,0,4; 'c',3,700,1,1,2,0,4; 'e',5,NULL,NULL,NULL,NULL,0,4"#,
        ),
        (
            r#"INSERT INTO w VALUES ('B', 2, substr(hex(zeroblob(400)), 1, 90), 'new', 0) ON CONFLICT DO UPDATE SET v = excluded.v, hit = hit + 1"#,
            r#"-> 'a',1,2,0,1,2,0,4; 'b',2,90,1,1,2,1,4; 'b',3,90,1,1,3,0,4; 'c',3,700,1,1,2,0,4; 'e',5,NULL,NULL,NULL,NULL,0,4"#,
        ),
        (
            r#"INSERT INTO w VALUES ('c', 3, 1, substr(hex(zeroblob(400)), 1, 90), 0), ('c', 3, 2, 'q', 0), ('d', 4, 3, 'new', 0) ON CONFLICT(k, n) DO UPDATE SET v = excluded.v, u = excluded.u, k = excluded.k"#,
            r#"-> 'a',1,2,0,1,2,0,3; 'b',2,2,0,1,2,0,3; 'b',3,90,1,1,3,0,3; 'c',3,1,1,1,1,0,3; 'd',4,1,1,1,3,0,3; 'e',5,NULL,NULL,NULL,NULL,0,3"#,
        ),
        (
            r#"UPDATE w SET v = substr(hex(zeroblob(900)), 1, 1700) WHERE k = 'b'"#,
            r#"-> 'a',1,2,0,1,2,0,4; 'b',2,1700,1,1,2,0,4; 'b',3,1700,1,1,3,0,4; 'c',3,700,1,1,2,0,4; 'e',5,NULL,NULL,NULL,NULL,0,4"#,
        ),
        (
            r#"UPDATE w SET v = substr(hex(zeroblob(900)), 1, 1700) WHERE k = 'B' AND n = 2"#,
            r#"-> 'a',1,2,0,1,2,0,4; 'b',2,1700,1,1,2,0,4; 'b',3,90,1,1,3,0,4; 'c',3,700,1,1,2,0,4; 'e',5,NULL,NULL,NULL,NULL,0,4"#,
        ),
        (
            r#"UPDATE w SET v = substr(hex(zeroblob(900)), 1, 1700) WHERE n = '2' AND k = 'b'"#,
            r#"-> 'a',1,2,0,1,2,0,4; 'b',2,1700,1,1,2,0,4; 'b',3,90,1,1,3,0,4; 'c',3,700,1,1,2,0,4; 'e',5,NULL,NULL,NULL,NULL,0,4"#,
        ),
        (
            r#"UPDATE w SET v = substr(hex(zeroblob(900)), 1, 1700) WHERE k = 'c' AND n = 3 AND v IS NOT NULL"#,
            r#"-> 'a',1,2,0,1,2,0,4; 'b',2,2,0,1,2,0,4; 'b',3,90,1,1,3,0,4; 'c',3,1700,1,1,2,0,4; 'e',5,NULL,NULL,NULL,NULL,0,4"#,
        ),
        (
            r#"UPDATE w SET v = substr(hex(zeroblob(900)), 1, 1700) WHERE 'd' = k AND n = 9"#,
            r#"-> 'a',1,2,0,1,2,0,4; 'b',2,2,0,1,2,0,4; 'b',3,90,1,1,3,0,4; 'c',3,700,1,1,2,0,4; 'e',5,NULL,NULL,NULL,NULL,0,4"#,
        ),
        (
            r#"UPDATE w SET v = substr(hex(zeroblob(900)), 1, 1700) WHERE n = 3"#,
            r#"-> 'a',1,2,0,1,2,0,4; 'b',2,2,0,1,2,0,4; 'b',3,1700,1,1,3,0,4; 'c',3,1700,1,1,2,0,4; 'e',5,NULL,NULL,NULL,NULL,0,4"#,
        ),
        (
            r#"UPDATE w SET k = substr(hex(zeroblob(900)), 1, 1700) WHERE k = 'b' AND n = 2"#,
            r#"-> '00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000',2,2,0,1,2,0,4; 'a',1,2,0,1,2,0,4; 'b',3,90,1,1,3,0,4; 'c',3,700,1,1,2,0,4; 'e',5,NULL,NULL,NULL,NULL,0,4"#,
        ),
        (
            r#"UPDATE w SET u = substr(hex(zeroblob(900)), 1, 1700), n = n + 0 WHERE k = 'b'"#,
            r#"error: UNIQUE constraint failed: w.u -> 'a',1,2,0,1,2,0,4; 'b',2,2,0,1,2,0,4; 'b',3,90,1,1,3,0,4; 'c',3,700,1,1,2,0,4; 'e',5,NULL,NULL,NULL,NULL,0,4"#,
        ),
        (
            r#"INSERT INTO w VALUES ('B', 2, substr(hex(zeroblob(900)), 1, 1700), 'new', 0) ON CONFLICT DO UPDATE SET v = excluded.v, hit = hit + 1"#,
            r#"-> 'a',1,2,0,1,2,0,4; 'b',2,1700,1,1,2,1,4; 'b',3,90,1,1,3,0,4; 'c',3,700,1,1,2,0,4; 'e',5,NULL,NULL,NULL,NULL,0,4"#,
        ),
        (
            r#"INSERT INTO w VALUES ('c', 3, 1, substr(hex(zeroblob(900)), 1, 1700), 0), ('c', 3, 2, 'q', 0), ('d', 4, 3, 'new', 0) ON CONFLICT(k, n) DO UPDATE SET v = excluded.v, u = excluded.u, k = excluded.k"#,
            r#"-> 'a',1,2,0,1,2,0,3; 'b',2,2,0,1,2,0,3; 'b',3,90,1,1,3,0,3; 'c',3,1,1,1,1,0,3; 'd',4,1,1,1,3,0,3; 'e',5,NULL,NULL,NULL,NULL,0,3"#,
        ),
        (
            r#"UPDATE w SET u = 'ua' WHERE k = 'b' AND n = 2"#,
            r#"error: UNIQUE constraint failed: w.u -> 'a',1,2,0,1,2,0,4; 'b',2,2,0,1,2,0,4; 'b',3,90,1,1,3,0,4; 'c',3,700,1,1,2,0,4; 'e',5,NULL,NULL,NULL,NULL,0,4"#,
        ),
        (
            r#"UPDATE OR REPLACE w SET u = 'ua' WHERE k = 'b' AND n = 2"#,
            r#"-> 'b',2,2,0,1,2,0,3; 'b',3,90,1,1,3,0,3; 'c',3,700,1,1,2,0,3; 'e',5,NULL,NULL,NULL,NULL,0,3"#,
        ),
        (
            r#"UPDATE OR IGNORE w SET u = 'ua' WHERE k = 'b'"#,
            r#"-> 'a',1,2,0,1,2,0,4; 'b',2,2,0,1,2,0,4; 'b',3,90,1,1,3,0,4; 'c',3,700,1,1,2,0,4; 'e',5,NULL,NULL,NULL,NULL,0,4"#,
        ),
        (
            r#"UPDATE w SET n = 3, k = 'c' WHERE k = 'b' AND n = 2"#,
            r#"error: UNIQUE constraint failed: w.k, w.n -> 'a',1,2,0,1,2,0,4; 'b',2,2,0,1,2,0,4; 'b',3,90,1,1,3,0,4; 'c',3,700,1,1,2,0,4; 'e',5,NULL,NULL,NULL,NULL,0,4"#,
        ),
        (
            r#"DELETE FROM w WHERE k = 'B' AND n = 2.0"#,
            r#"-> 'a',1,2,0,1,2,0,3; 'b',3,90,1,1,3,0,3; 'c',3,700,1,1,2,0,3; 'e',5,NULL,NULL,NULL,NULL,0,3"#,
        ),
        (
            r#"DELETE FROM w WHERE k = 'b' AND n = NULL"#,
            r#"-> 'a',1,2,0,1,2,0,4; 'b',2,2,0,1,2,0,4; 'b',3,90,1,1,3,0,4; 'c',3,700,1,1,2,0,4; 'e',5,NULL,NULL,NULL,NULL,0,4"#,
        ),
        (
            r#"UPDATE w SET hit = 5 WHERE k = 'b' AND n = 2 AND nosuch = 1"#,
            r#"error: no such column: nosuch -> 'a',1,2,0,1,2,0,4; 'b',2,2,0,1,2,0,4; 'b',3,90,1,1,3,0,4; 'c',3,700,1,1,2,0,4; 'e',5,NULL,NULL,NULL,NULL,0,4"#,
        ),
        (
            r#"UPDATE w SET hit = 5 WHERE k = 'x' AND n = 2 AND nosuch = 1"#,
            r#"error: no such column: nosuch -> 'a',1,2,0,1,2,0,4; 'b',2,2,0,1,2,0,4; 'b',3,90,1,1,3,0,4; 'c',3,700,1,1,2,0,4; 'e',5,NULL,NULL,NULL,NULL,0,4"#,
        ),
    ];
    check(
        &setup,
        &cases,
        Some(
            r#"SELECT k, n, length(v), v < 'c', u < 'v', length(u), hit, (SELECT count(*) FROM w INDEXED BY w_v WHERE v > '') FROM w"#,
        ),
    );
}

/// Steps charged by `sql` on a database of 2,000 users and 6,000 posts.
fn steps_for(sql: &str) -> u64 {
    let meter = Arc::new(BudgetMeter::new(ResourceLimits::default()));
    let mut conn = SqliteConnection::open_in_memory(ConnectionOptions {
        meter: Some(meter.clone() as Arc<dyn Meter>),
        ..ConnectionOptions::default()
    })
    .unwrap();
    for s in [
        "CREATE TABLE u(id INTEGER PRIMARY KEY, name TEXT)",
        "CREATE TABLE p(id INTEGER PRIMARY KEY, uid INT, slug TEXT UNIQUE)",
        "CREATE INDEX p_uid ON p(uid)",
        "CREATE TABLE k(a INT, b INT, v, PRIMARY KEY(a, b)) WITHOUT ROWID",
        "INSERT INTO u WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM c WHERE i < 2000)
         SELECT i, 'n' || i FROM c",
        "INSERT INTO p WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM c WHERE i < 6000)
         SELECT i, i % 2000 + 1, 's' || i FROM c",
        "INSERT INTO k SELECT uid, id, slug FROM p",
    ] {
        conn.execute(s).unwrap();
    }
    let before = meter.usage().steps;
    conn.execute(sql).unwrap();
    meter.usage().steps - before
}

#[test]
fn indexed_lookups_do_not_read_whole_tables() {
    // Reading `p` or `k` once costs at least 6,000 steps.
    for sql in [
        "SELECT * FROM p WHERE uid = 7",
        "SELECT * FROM p WHERE uid IN (7, 8) OR slug = 's9'",
        "SELECT * FROM k WHERE a = 7",
        "SELECT max(id) FROM p",
        "SELECT min(uid) FROM p",
        "SELECT max(uid) FROM p",
        "SELECT u.name, p.slug FROM u JOIN p ON p.uid = u.id WHERE u.id = 7",
        "SELECT u.name, p.slug FROM p JOIN u ON p.uid = u.id WHERE u.id = 7",
        "SELECT EXISTS (SELECT 1 FROM p WHERE uid > 3)",
        "SELECT (SELECT id FROM p WHERE uid > 3)",
        "SELECT id FROM p WHERE uid > 3 LIMIT 20",
        "SELECT * FROM p WHERE id < 5000 ORDER BY id DESC LIMIT 20",
        "SELECT * FROM p WHERE uid > 3 ORDER BY uid LIMIT 20",
        "SELECT * FROM p WHERE uid > 3 ORDER BY uid DESC LIMIT 20",
        "SELECT * FROM p WHERE slug LIKE '%9%' ORDER BY id LIMIT 20",
        "SELECT * FROM (SELECT id AS k, uid FROM p) WHERE k = 7",
        "SELECT * FROM (SELECT uid, count(*) AS c FROM p GROUP BY uid) WHERE uid = 7",
        "SELECT * FROM (SELECT id AS i, name AS s FROM u UNION ALL SELECT uid, slug FROM p) WHERE i = 7",
        "SELECT * FROM (SELECT * FROM p) ORDER BY id DESC LIMIT 20",
        "WITH c AS (SELECT * FROM p) SELECT * FROM c WHERE uid = 7 AND slug > 's'",
        "WITH c AS (SELECT uid, count(*) AS n FROM p GROUP BY uid)
         SELECT u.name, c.n FROM u LEFT JOIN c ON c.uid = u.id WHERE u.id = 7",
        "UPDATE p SET slug = 'x' || id WHERE uid IN (7, 8)",
        "UPDATE p SET slug = 'x' || id WHERE uid = 7 OR slug = 's9'",
        "UPDATE k SET v = 1 WHERE a = 7",
        "DELETE FROM k WHERE a = 7 AND b > 10",
        "DELETE FROM p WHERE id IN (SELECT id FROM u WHERE id < 5)",
    ] {
        let steps = steps_for(sql);
        assert!(steps < 1_500, "{sql} took {steps} steps");
    }
    // Without an index every run of the subquery reads all of `p`, and is charged for it.
    let sql =
        "SELECT id FROM u WHERE id <= 20 AND EXISTS (SELECT 1 FROM p WHERE p.slug || '' = u.name)";
    assert!(steps_for(sql) > 20 * 6_000, "{sql}");
    // One index lookup per user, rather than one scan of `p` (12 million rows in all).
    for sql in [
        "SELECT count(*) FROM u WHERE EXISTS (SELECT 1 FROM p WHERE p.uid = u.id)",
        "SELECT id, (SELECT count(*) FROM p WHERE p.uid = u.id) FROM u",
        "SELECT count(*) FROM u a JOIN u b ON b.id = a.id + 1",
        "SELECT id, (SELECT c.n FROM (SELECT uid, count(*) AS n FROM p GROUP BY uid) c
         WHERE c.uid = u.id) FROM u",
        "UPDATE u SET name = (SELECT slug FROM p WHERE p.uid = u.id)",
        "DELETE FROM u WHERE NOT EXISTS (SELECT 1 FROM p WHERE p.uid = u.id)",
    ] {
        let steps = steps_for(sql);
        assert!(steps < 300_000, "{sql} took {steps} steps");
    }
}

#[test]
fn deep_trigger_recursion_ends_in_an_error_and_leaves_the_connection_usable() {
    let open = || {
        let mut conn = SqliteConnection::open_in_memory(ConnectionOptions::default()).unwrap();
        for s in [
            "PRAGMA recursive_triggers = ON",
            "CREATE TABLE t(n INT)",
            "CREATE TRIGGER deeper AFTER INSERT ON t WHEN new.n > 0
             BEGIN INSERT INTO t VALUES(new.n - 1); END",
        ] {
            conn.execute(s).unwrap();
        }
        conn
    };
    // A test thread has a 2 MiB stack, far less than 900 nested statements need.
    let mut conn = open();
    conn.execute("INSERT INTO t VALUES(900)").unwrap();
    assert_eq!(run(&mut conn, "SELECT count(*) FROM t"), "901");

    let mut conn = open();
    let endless = run(&mut conn, "INSERT INTO t VALUES(1000000)");
    assert!(endless.contains("triggers nested too deep"), "{endless}");
    assert_eq!(run(&mut conn, "SELECT count(*) FROM t"), "0");
    conn.execute("INSERT INTO t VALUES(3)").unwrap();
    assert_eq!(run(&mut conn, "SELECT count(*) FROM t"), "4");
}

#[test]
fn deep_foreign_key_cascades_finish() {
    let mut conn = SqliteConnection::open_in_memory(ConnectionOptions::default()).unwrap();
    for s in [
        "PRAGMA foreign_keys = ON",
        "CREATE TABLE n(id INTEGER PRIMARY KEY, up INT REFERENCES n ON DELETE CASCADE)",
        "CREATE INDEX n_up ON n(up)",
        "INSERT INTO n WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM c WHERE i < 800)
         SELECT i, nullif(i - 1, 0) FROM c",
        "DELETE FROM n WHERE id = 1",
    ] {
        conn.execute(s).unwrap();
    }
    assert_eq!(run(&mut conn, "SELECT count(*) FROM n"), "0");
}

#[test]
fn seeded_decimals_are_stored_as_numbers() {
    let mut conn = SqliteConnection::open_in_memory(ConnectionOptions::default()).unwrap();
    conn.seed_json(r#"{"t":[{"id":1,"v":1.50,"big":12345678901234567890,"j":{"x":2.50}},{"id":2,"v":-0.125}]}"#)
        .unwrap();
    assert_eq!(
        run(
            &mut conn,
            "SELECT id, v, typeof(v), typeof(big) FROM t ORDER BY id"
        ),
        "1,1.5,'real','real'; 2,-0.125,'real','null'"
    );
}

/// SQLite would run until it is out of memory.
#[test]
fn rows_can_grow_on_pages_with_many_holes() {
    // A page is searched for free space only if it has at most 64 holes. Growing a row first
    // frees its old place, which can be one hole too many.
    for holes in 30..=80 {
        let mut conn = SqliteConnection::open_in_memory(ConnectionOptions::default()).unwrap();
        for sql in [
            "CREATE TABLE t(id INTEGER PRIMARY KEY, v TEXT)".to_string(),
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 900)
             INSERT INTO t SELECT i, 'abc' FROM n"
                .to_string(),
            format!("DELETE FROM t WHERE id % 3 = 0 AND id <= {}", 3 * holes),
        ] {
            conn.execute(&sql).unwrap();
        }
        let grown = "UPDATE t SET v = 'abcde' WHERE id BETWEEN 250 AND 340 AND id % 2 = 0";
        if let Err(e) = conn.execute(grown) {
            panic!("{holes} holes: {e}");
        }
        let left = 900 - holes;
        assert_eq!(
            run(
                &mut conn,
                "SELECT count(*), sum(v = 'abcde'), sum(v = 'abc') FROM t"
            ),
            format!("{left},46,{}", left - 46),
            "{holes} holes"
        );
        assert_eq!(
            run(&mut conn, "PRAGMA integrity_check"),
            "'ok'",
            "{holes} holes"
        );
    }
}

/// SQLite does not promise it, but its pages never overlap either.
#[test]
fn pages_have_every_row_once() {
    let mut conn = SqliteConnection::open_in_memory(ConnectionOptions::default()).unwrap();
    for sql in [
        "CREATE TABLE u(id INTEGER PRIMARY KEY, name TEXT)",
        "CREATE TABLE p(id INTEGER PRIMARY KEY, uid INT, at INT, st INT, n INT)",
        "CREATE INDEX p_at ON p(at)",
        "CREATE INDEX p_st_uid ON p(st, uid)",
        "INSERT INTO u WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM c WHERE i < 30)
         SELECT i, 'n' || (i % 7) FROM c",
        "INSERT INTO p WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM c WHERE i < 600)
         SELECT i, i * 7 % 30 + 1, i * 13 % 50, i % 4, i * 11 % 6 FROM c",
    ] {
        conn.execute(sql).unwrap();
    }
    for from in [
        // No index: the first rows are picked in one pass over the table.
        "p.id FROM p ORDER BY n",
        "p.id FROM p ORDER BY n DESC",
        "p.id FROM p ORDER BY n DESC, st",
        // An index with the order, which may be left for a scan.
        "p.id FROM p ORDER BY at DESC",
        "p.id FROM p ORDER BY st DESC",
        "p.id FROM p WHERE n < 4 ORDER BY at DESC",
        "p.id FROM p WHERE n < 4 ORDER BY st",
        "p.id FROM p WHERE n < 4 ORDER BY at, st DESC",
        "p.id FROM p JOIN u ON u.id = p.uid ORDER BY p.at",
        "p.id FROM p JOIN u ON u.id = p.uid ORDER BY p.at DESC",
        "p.id FROM u JOIN p ON u.id = p.uid ORDER BY p.at DESC",
        "p.id FROM u JOIN p ON u.id = p.uid ORDER BY p.st DESC",
        "p.id FROM p LEFT JOIN u ON u.id = p.uid ORDER BY p.at DESC, u.name",
        "p.id FROM p JOIN u ON u.id = p.uid ORDER BY u.name",
    ] {
        let total = run(&mut conn, &format!("SELECT {from}"))
            .split("; ")
            .count();
        let mut ids: Vec<String> = Vec::new();
        for offset in (0..total).step_by(17) {
            let page = run(
                &mut conn,
                &format!("SELECT {from} LIMIT 17 OFFSET {offset}"),
            );
            ids.extend(page.split("; ").map(str::to_owned));
        }
        assert_eq!(ids.len(), total, "{from}");
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), total, "{from}: some rows are on two pages");
    }
}

#[test]
fn rows_before_an_offset_are_not_read() {
    // Passing over 3,000 rows takes about two steps for each. Reading them took 27,000 steps by
    // `id` and 56,000 by `slug`, with a lookup in the table for each.
    for order in ["id", "slug"] {
        let steps = steps_for(&format!(
            "SELECT * FROM p ORDER BY {order} LIMIT 20 OFFSET 3000"
        ));
        assert!(steps < 8000, "by {order}: {steps} steps");
    }
}

#[test]
fn failed_statements_keep_the_parsed_schema() {
    let meter = Arc::new(BudgetMeter::new(ResourceLimits::default()));
    let mut conn = SqliteConnection::open_in_memory(ConnectionOptions {
        meter: Some(meter.clone() as Arc<dyn Meter>),
        ..ConnectionOptions::default()
    })
    .unwrap();
    for i in 0..100 {
        conn.execute(&format!(
            "CREATE TABLE t{i}(id INTEGER PRIMARY KEY, a UNIQUE, b, c, d)"
        ))
        .unwrap();
    }
    conn.execute("INSERT INTO t5(a) VALUES (1)").unwrap();
    let before = meter.usage().steps;
    for sql in [
        "INSERT INTO t5(a) VALUES (1)",
        "SAVEPOINT s; ROLLBACK TO s; RELEASE s",
    ] {
        for _ in 0..10 {
            let _ = conn.execute(sql);
        }
    }
    conn.execute("SELECT a FROM t5").unwrap();
    // To parse the schema again takes 5,000 steps.
    let steps = meter.usage().steps - before;
    assert!(steps < 4000, "{steps} steps");

    // What was rolled back is not kept.
    conn.execute("BEGIN").unwrap();
    conn.execute("ALTER TABLE t5 ADD COLUMN e DEFAULT 7")
        .unwrap();
    assert_eq!(run(&mut conn, "SELECT e FROM t5"), "7");
    conn.execute("ROLLBACK").unwrap();
    assert!(conn.execute("SELECT e FROM t5").is_err());
    conn.execute("SAVEPOINT s").unwrap();
    conn.execute("DROP TABLE t5").unwrap();
    assert!(conn.execute("SELECT a FROM t5").is_err());
    conn.execute("ROLLBACK TO s").unwrap();
    assert_eq!(run(&mut conn, "SELECT a FROM t5"), "1");
}

#[test]
fn endless_recursion_ends_in_an_error() {
    let conn = SqliteConnection::open_in_memory(ConnectionOptions::default()).unwrap();
    let unmetered =
        "WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT 1 FROM c) SELECT count(*) FROM c";
    let err = conn.query(unmetered).unwrap_err().to_string();
    assert!(err.contains("iteration limit"), "{err}");
    let limits = ResourceLimits {
        max_steps: Some(100_000),
        ..ResourceLimits::default()
    };
    let opts = ConnectionOptions {
        meter: Some(Arc::new(BudgetMeter::new(limits))),
        ..ConnectionOptions::default()
    };
    let conn = SqliteConnection::open_in_memory(opts).unwrap();
    let endless = "WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM c)";
    // Reading three rows must not run the recursion to the limit first.
    let few = conn
        .query(&format!("{endless} SELECT i FROM c LIMIT 3"))
        .unwrap();
    assert_eq!(few.rows.len(), 3);
    assert!(conn
        .query(&format!("{endless} SELECT count(*) FROM c"))
        .is_err());
}

/// The newest rows of a join are found without joining, or even reading, all of it.
#[test]
fn first_rows_of_a_join_do_not_need_the_whole_join() {
    let meter = Arc::new(BudgetMeter::new(ResourceLimits::default()));
    let opts = ConnectionOptions {
        meter: Some(meter.clone()),
        ..ConnectionOptions::default()
    };
    let mut conn = SqliteConnection::open_in_memory(opts).unwrap();
    for sql in [
        "CREATE TABLE u(id INTEGER PRIMARY KEY, name TEXT)",
        "CREATE TABLE p(id INTEGER PRIMARY KEY, uid INT, st TEXT, at INT)",
        "CREATE INDEX p_st_at ON p(st, at DESC)",
        "CREATE INDEX p_at ON p(at)",
        "WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM c WHERE i < 4000) \
         INSERT INTO u SELECT i, 'name ' || i FROM c",
        "INSERT INTO p SELECT id, id * 7 % 4000 + 1, iif(id % 4, 'live', 'draft'), id * 37 % 3989 FROM u",
    ] {
        conn.execute(sql).unwrap();
    }
    let steps = |sql: &str| {
        let before = meter.usage().steps;
        let rows = conn.query(sql).unwrap().rows.len();
        (rows, meter.usage().steps - before)
    };
    for (query, limit) in [
        ("SELECT p.id, u.name FROM p JOIN u ON u.id = p.uid WHERE p.st = 'live' ORDER BY p.at DESC", "LIMIT 20"),
        ("SELECT p.id, u.name FROM u JOIN p ON u.id = p.uid WHERE p.st = 'live' ORDER BY p.at DESC, p.id", "LIMIT 20"),
        ("SELECT p.id, u.name FROM p LEFT JOIN u ON u.id = p.uid ORDER BY p.at", "LIMIT 10 OFFSET 10"),
        ("SELECT p.id FROM p WHERE st <> 'draft' ORDER BY at DESC, id", "LIMIT 20"),
        ("SELECT p.id FROM p ORDER BY at DESC, id", "LIMIT 20"),
        ("SELECT p.id, uid FROM p ORDER BY at, id", "LIMIT 20 OFFSET 3000"),
        ("SELECT p.id, uid FROM p ORDER BY at DESC, id DESC", "LIMIT 20 OFFSET 3000"),
        ("SELECT p.id, uid FROM p ORDER BY st, at DESC, id", "LIMIT 20 OFFSET 3000"),
    ] {
        let (all_rows, all) = steps(query);
        let (rows, few) = steps(&format!("{query} {limit}"));
        assert!(all_rows >= 3000 && (10..=20).contains(&rows), "{query}: {rows} of {all_rows}");
        assert!(few * 4 < all, "{query}: {few} steps with {limit}, {all} without");
    }
}

/// Aggregates keep their results and one row for each group, not the table, and so does `DISTINCT`.
#[test]
fn aggregates_and_distinct_do_not_collect_rows() {
    let opts = |max_memory| {
        let limits = ResourceLimits {
            max_memory_bytes: max_memory,
            ..ResourceLimits::default()
        };
        ConnectionOptions {
            meter: Some(Arc::new(BudgetMeter::new(limits))),
            ..ConnectionOptions::default()
        }
    };
    let mut conn = SqliteConnection::open_in_memory(opts(None)).unwrap();
    conn.execute("CREATE TABLE t(id INTEGER PRIMARY KEY, g INT, b TEXT)")
        .unwrap();
    let rows = "WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM c WHERE i < 3000)";
    conn.execute(&format!(
        "INSERT INTO t {rows} SELECT i, i % 5, printf('%0500d', i) FROM c"
    ))
    .unwrap();
    let file = conn.to_bytes();

    // Enough for the file and the pages read from it, but not for the 1.5 MB of texts as well.
    let limit = |more| opts(Some(2 * file.len() as u64 + more));
    let conn =
        SqliteConnection::open_from_owned_bytes(file.clone(), None, None, limit(100_000)).unwrap();
    for (sql, expected) in [
        (
            "SELECT sum(length(b)), count(b), max(b) > '1' FROM t",
            "1500000|3000|0",
        ),
        (
            "SELECT g, max(id), length(max(b)) FROM t GROUP BY g ORDER BY g LIMIT 1",
            "0|3000|500",
        ),
        (
            "SELECT g + 1, count(DISTINCT length(b)) FROM t WHERE b > '' GROUP BY 1 LIMIT 1",
            "2|1",
        ),
        ("SELECT count(*) FROM t HAVING min(b) < max(b)", "3000"),
        (
            "SELECT DISTINCT g, length(b) FROM t ORDER BY id DESC",
            "0|500",
        ),
        ("SELECT DISTINCT b > '' FROM t", "1"),
    ] {
        let rows = conn
            .query(sql)
            .unwrap_or_else(|e| panic!("{sql}: {e}"))
            .rows;
        let row: Vec<String> = rows[0].iter().map(render_value).collect();
        assert_eq!(row.join("|"), expected, "{sql}");
    }
    assert!(conn.query("SELECT DISTINCT b FROM t").is_err());

    // The same for the rows of a join: here 30 MB, made from 1.5 MB.
    let conn = SqliteConnection::open_from_owned_bytes(file.clone(), None, None, limit(6_000_000))
        .unwrap();
    let pairs = "FROM t x JOIN t y ON y.g = x.g WHERE y.id <= 100";
    let rows = conn
        .query(&format!("SELECT count(*), sum(length(x.b)) {pairs}"))
        .unwrap()
        .rows;
    let row: Vec<String> = rows[0].iter().map(render_value).collect();
    assert_eq!(row.join("|"), "60000|30000000");
    assert!(conn.query(&format!("SELECT x.b {pairs}")).is_err());
}

/// Rows are read a page at a time, but the steps charged for them are part of what a sandbox
/// sees: they stay those of reading every field on its own.
#[test]
fn steps_for_reading_rows_stay_the_same() {
    let meter = Arc::new(BudgetMeter::new(ResourceLimits::default()));
    let mut conn = SqliteConnection::open_in_memory(ConnectionOptions {
        meter: Some(meter.clone()),
        ..ConnectionOptions::default()
    })
    .unwrap();
    let wide: Vec<String> = (0..33).map(|i| format!("c{i}")).collect();
    let values: Vec<String> = (0..33).map(|i| format!("a + {i}")).collect();
    for sql in [
        "CREATE TABLE t(id INTEGER PRIMARY KEY, a INT, b TEXT, c REAL)",
        "INSERT INTO t WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 500) \
         SELECT i * 2, i % 7, CASE WHEN i % 100 = 0 THEN printf('%06000d', i) ELSE 'text ' || i END, \
         i / 4.0 FROM n",
        "ALTER TABLE t ADD COLUMN d INT DEFAULT 5",
        "ALTER TABLE t ADD COLUMN e INT",
        &format!("CREATE TABLE w({})", wide.join(", ")),
        &format!("INSERT INTO w SELECT {} FROM t", values.join(", ")),
        "CREATE INDEX t_a ON t(a)",
    ] {
        conn.execute(sql).unwrap();
    }
    for (sql, steps, rows) in [
        ("SELECT count(*) FROM t WHERE c > 3", 2762, 1),
        ("SELECT * FROM t", 3551, 500),
        (
            "SELECT a, d, e FROM t WHERE id > 100 AND id <= 301",
            790,
            100,
        ),
        ("SELECT b FROM t WHERE a = 3", 1018, 72),
        ("SELECT id FROM t ORDER BY c DESC LIMIT 3", 2082, 3),
        ("SELECT b FROM t LIMIT 4 OFFSET 98", 273, 4),
        ("SELECT sum(c30) FROM w", 2710, 1),
        ("SELECT sum(c31), sum(c32) FROM w", 4077, 1),
        ("SELECT x.b FROM t x JOIN t y ON y.id = x.a * 2", 5955, 429),
    ] {
        let before = meter.usage().steps;
        let got = conn.execute(sql).unwrap();
        assert_eq!(got.rows.len(), rows, "{sql}");
        assert_eq!(meter.usage().steps - before, steps, "{sql}");
    }
}

/// A correlated subquery reads the rows it asks for, not the whole group they are in.
#[test]
fn correlated_ranges_do_not_read_whole_groups() {
    let meter = Arc::new(BudgetMeter::new(ResourceLimits::default()));
    let mut conn = SqliteConnection::open_in_memory(ConnectionOptions {
        meter: Some(meter.clone()),
        ..ConnectionOptions::default()
    })
    .unwrap();
    for sql in [
        "CREATE TABLE t(id INTEGER PRIMARY KEY, k INT, at INT, x INT)",
        "CREATE INDEX t_at ON t(k, at)",
        "INSERT INTO t WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 3000) \
         SELECT i, i % 2, i, i % 7 FROM n",
    ] {
        conn.execute(sql).unwrap();
    }
    for (sql, expected) in [
        ("SELECT count(*) FROM t o WHERE EXISTS (SELECT 1 FROM t WHERE t.k = o.k AND t.at > o.at)", 2998),
        ("SELECT sum((SELECT at FROM t WHERE t.k = o.k AND t.at > o.at LIMIT 1) - at) FROM t o", 5996),
        ("SELECT sum(at - (SELECT at FROM t WHERE t.k = o.k AND t.at < o.at ORDER BY at DESC LIMIT 1)) FROM t o", 5996),
        ("SELECT sum(at - (SELECT max(at) FROM t WHERE t.k = o.k AND t.at < o.at)) FROM t o", 5996),
        ("SELECT sum((SELECT count(*) FROM t WHERE t.k = o.k AND t.at BETWEEN o.at - 4 AND o.at)) FROM t o", 8994),
        ("SELECT sum(id - (SELECT id FROM t WHERE t.id < o.id ORDER BY id DESC LIMIT 1)) FROM t o", 2999),
        ("SELECT sum((SELECT at FROM t WHERE t.k = o.k ORDER BY at DESC LIMIT 1) = 3000 - k) FROM t o", 3000),
    ] {
        let before = meter.usage().steps;
        let rows = conn.execute(sql).unwrap().rows;
        assert_eq!(rows[0][0].as_i64(), Some(expected), "{sql}");
        let steps = meter.usage().steps - before;
        assert!(steps < 3000 * 100, "{steps} steps for {sql}");
    }
}

/// Joins find the rows of each table by those of the others, not by a condition that many rows meet.
#[test]
fn joins_look_up_rows_by_their_keys() {
    let meter = Arc::new(BudgetMeter::new(ResourceLimits::default()));
    let mut conn = SqliteConnection::open_in_memory(ConnectionOptions {
        meter: Some(meter.clone()),
        ..ConnectionOptions::default()
    })
    .unwrap();
    for sql in [
        "CREATE TABLE u(id INTEGER PRIMARY KEY)",
        "CREATE TABLE p(id INTEGER PRIMARY KEY, uid INT)",
        "CREATE INDEX p_uid ON p(uid)",
        "CREATE TABLE l(id INTEGER PRIMARY KEY, pid INT, kind INT)",
        "CREATE INDEX l_kind ON l(kind)",
        "CREATE INDEX l_pid ON l(pid)",
        "INSERT INTO u WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 200) SELECT i FROM n",
        "INSERT INTO p SELECT id, id FROM u",
        "INSERT INTO l WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 4000) \
         SELECT i, i % 200 + 1, i / 200 % 2 FROM n",
    ] {
        conn.execute(sql).unwrap();
    }
    for (sql, expected, limit) in [
        ("SELECT count(*) FROM p JOIN l ON l.pid = p.id WHERE p.uid = 7 AND l.kind = 1", 10, 1500),
        ("SELECT count(l.id) FROM p LEFT JOIN l ON l.pid = p.id AND l.kind = 1 WHERE p.uid = 7", 10, 1500),
        ("SELECT sum((SELECT count(*) FROM p JOIN l ON l.pid = p.id AND l.kind = 1 WHERE p.uid = u.id)) FROM u", 2000, 100_000),
        ("SELECT sum((SELECT count(l.id) FROM p LEFT JOIN l ON l.pid = p.id AND l.kind = 1 WHERE p.uid = u.id)) FROM u", 2000, 100_000),
        ("SELECT sum((SELECT l.kind FROM p JOIN l ON l.pid = p.id WHERE p.uid = u.id ORDER BY l.id LIMIT 1)) FROM u", 1, 100_000),
        ("SELECT count(*) FROM u WHERE EXISTS (SELECT 1 FROM l JOIN p ON p.id = l.pid WHERE p.uid = u.id AND l.kind = 1)", 200, 100_000),
    ] {
        let before = meter.usage().steps;
        let rows = conn.execute(sql).unwrap().rows;
        assert_eq!(rows[0][0].as_i64(), Some(expected), "{sql}");
        let steps = meter.usage().steps - before;
        assert!(steps < limit, "{steps} steps for {sql}");
    }
}

/// `room = ? AND id > ?` reads the new rows of the room, not all of them.
#[test]
fn rowid_ranges_narrow_index_lookups() {
    let meter = Arc::new(BudgetMeter::new(ResourceLimits::default()));
    let mut conn = SqliteConnection::open_in_memory(ConnectionOptions {
        meter: Some(meter.clone()),
        ..ConnectionOptions::default()
    })
    .unwrap();
    for sql in [
        "CREATE TABLE m(id INTEGER PRIMARY KEY, room INT, body TEXT)",
        "CREATE INDEX m_room ON m(room)",
        "CREATE TABLE r(id INTEGER PRIMARY KEY, seen INT)",
        "INSERT INTO m WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 6000) \
         SELECT i, i % 2, 'text' FROM n",
        "INSERT INTO r VALUES (0, 5990), (1, 5980)",
    ] {
        conn.execute(sql).unwrap();
    }
    for (sql, expected) in [
        ("SELECT count(*) FROM m WHERE room = 1 AND id > 5980", 10),
        ("SELECT count(body) FROM m WHERE room = 1 AND id > 5980", 10),
        ("SELECT sum(id > 0) FROM (SELECT id FROM m WHERE room = 1 AND id < 3000 ORDER BY id DESC LIMIT 7)", 7),
        ("SELECT sum((SELECT count(*) FROM m WHERE m.room = r.id AND m.id > r.seen)) FROM r", 15),
        ("SELECT count(body) FROM m WHERE id > 5990.5", 10),
        ("SELECT count(body) FROM m WHERE id > 'x'", 0),
    ] {
        let before = meter.usage().steps;
        let rows = conn.execute(sql).unwrap().rows;
        assert_eq!(rows[0][0].as_i64(), Some(expected), "{sql}");
        let steps = meter.usage().steps - before;
        assert!(steps < 600, "{steps} steps for {sql}");
    }
}

/// Result columns have the names SQLite gives them, which is what a caller finds them by.
#[test]
fn result_names_match_sqlite() {
    let setup = [
        r#"CREATE TABLE k(id INTEGER PRIMARY KEY, a, B TEXT)"#,
        r#"CREATE TABLE n(a INT, z)"#,
        r#"CREATE TABLE r(Rowid TEXT, k INTEGER PRIMARY KEY)"#,
        r#"CREATE INDEX k_a ON k(a)"#,
        r#"INSERT INTO k VALUES(1, 5, 'x'), (2, 1, 'y')"#,
        r#"INSERT INTO n VALUES(1, 2)"#,
        r#"INSERT INTO r VALUES('t', 5)"#,
        r#"CREATE VIEW dup AS SELECT a, id AS a, rowid, a + 0 AS id FROM k"#,
        r#"CREATE VIEW named(x, x) AS SELECT id, a FROM k"#,
        r#"CREATE VIEW hints AS SELECT likely(A), ID COLLATE nocase, true, +b FROM k"#,
        r#"CREATE VIEW mixed AS SELECT a FROM n UNION ALL SELECT B FROM k"#,
        r#"CREATE VIEW cast_as AS SELECT CAST(B AS INTEGER) AS c, B COLLATE nocase, oid FROM k"#,
        r#"CREATE VIEW unused AS WITH w AS (SELECT nosuch FROM k) SELECT id FROM k"#,
        r#"CREATE TABLE made AS SELECT A, a, oid, id + 1, likely(B) FROM k"#,
    ];
    let cases = [
        (
            r#"SELECT A, ID, b FROM k WHERE id = 1"#,
            r#"a | id | B -> 5,1,'x'"#,
        ),
        (
            r#"SELECT rowid, OID, _rowid_ FROM k WHERE id = 1"#,
            r#"id | id | id -> 1,1,1"#,
        ),
        (
            r#"SELECT rowid, A FROM k ORDER BY a"#,
            r#"id | a -> 2,1; 1,5"#,
        ),
        (r#"SELECT rowid FROM k WHERE a = 5"#, r#"id -> 1"#),
        (
            r#"SELECT rowid, t.oid FROM n AS t"#,
            r#"rowid | rowid -> 1,1"#,
        ),
        (r#"SELECT rowid, oid FROM r"#, r#"Rowid | k -> 't',5"#),
        (
            r#"SELECT k.rowid, n.rowid FROM k JOIN n USING (a)"#,
            r#"id | rowid -> 2,1"#,
        ),
        (
            r#"SELECT A COLLATE nocase, (A), +A, likely(A) FROM k WHERE id = 1"#,
            r#"A COLLATE nocase | a | +A | likely(A) -> 5,5,5,5"#,
        ),
        (
            r#"SELECT A, count(*) FROM k GROUP BY a ORDER BY 1"#,
            r#"a | count(*) -> 1,1; 5,1"#,
        ),
        (r#"SELECT DISTINCT A FROM k ORDER BY 1"#, r#"a -> 1; 5"#),
        (
            r#"SELECT rowid AS "Row", A x FROM k WHERE id = 2"#,
            r#"Row | x -> 2,1"#,
        ),
        (
            r#"SELECT * FROM (SELECT ROWID, A, a FROM k WHERE id = 1)"#,
            r#"ROWID | A | a:1 -> 1,5,5"#,
        ),
        (
            r#"SELECT "A:1" FROM (SELECT a, id AS A FROM k WHERE id = 2)"#,
            r#"A:1 -> 2"#,
        ),
        (
            r#"SELECT * FROM (SELECT 1 AS x, 2 AS x, 3 AS X)"#,
            r#"x | x:1 | X:2 -> 1,2,3"#,
        ),
        (
            r#"SELECT * FROM (SELECT true, false FROM n)"#,
            r#"column1 | column2 -> 1,0"#,
        ),
        (r#"SELECT column1 FROM (SELECT true)"#, r#"column1 -> 1"#),
        (
            r#"WITH c AS (SELECT Rowid, A COLLATE nocase, A FROM k) SELECT * FROM c ORDER BY 1"#,
            r#"Rowid | A | A:1 -> 1,5,5; 2,1,1"#,
        ),
        (
            r#"WITH c(q, q) AS (SELECT id, a FROM k) SELECT "q:1", Q FROM c ORDER BY 1"#,
            r#"q:1 | q -> 1,2; 5,1"#,
        ),
        (
            r#"SELECT * FROM dup ORDER BY 2"#,
            r#"a | a:1 | id | id:1 -> 5,1,1,5; 1,2,2,1"#,
        ),
        (
            r#"SELECT * FROM dup WHERE id = 1"#,
            r#"a | a:1 | id | id:1 -> 5,1,1,5"#,
        ),
        (
            r#"SELECT * FROM named ORDER BY 1"#,
            r#"x | x:1 -> 1,5; 2,1"#,
        ),
        (
            r#"SELECT * FROM hints WHERE id = 1"#,
            r#"a | id | column3 | +b -> 5,1,1,'x'"#,
        ),
        (
            r#"SELECT * FROM made ORDER BY 1"#,
            r#"a | a:1 | id | id + 1 | B -> 1,1,2,3,'y'; 5,5,1,2,'x'"#,
        ),
        (
            r#"SELECT A FROM k WHERE id = 1 UNION ALL SELECT z FROM n"#,
            r#"a -> 2; 5"#,
        ),
        (
            r#"INSERT INTO k(a) VALUES(9) RETURNING rowid, A, a COLLATE nocase, a + 1"#,
            r#"id | a | a COLLATE nocase | a + 1 -> 3,9,9,10"#,
        ),
        (
            r#"UPDATE n SET a = a RETURNING OID, A, *"#,
            r#"rowid | a | a | z -> 1,1,1,2"#,
        ),
        (
            r#"SELECT rowid FROM k UNION ALL SELECT 0 ORDER BY id"#,
            r#"id -> 0; 1; 2"#,
        ),
        (
            r#"SELECT id FROM k UNION ALL SELECT 0 ORDER BY rowid"#,
            r#"id -> 0; 1; 2"#,
        ),
        (
            r#"SELECT * FROM k UNION SELECT * FROM k ORDER BY oid DESC"#,
            r#"id | a | B -> 2,1,'y'; 1,5,'x'"#,
        ),
        (
            r#"SELECT oid FROM r UNION SELECT 1 ORDER BY rowid"#,
            r#"error: 1st ORDER BY term does not match any column in the result set"#,
        ),
        (
            r#"SELECT oid FROM r UNION SELECT 1 ORDER BY _rowid_"#,
            r#"k -> 1; 5"#,
        ),
        (
            r#"SELECT x.a FROM k x, k y UNION SELECT 1 ORDER BY a"#,
            r#"error: 1st ORDER BY term does not match any column in the result set"#,
        ),
        (
            r#"SELECT k.a FROM k JOIN n USING (a) UNION SELECT 0 ORDER BY a"#,
            r#"a -> 0; 1"#,
        ),
        (
            r#"SELECT likely(a) FROM k UNION SELECT 1 ORDER BY a"#,
            r#"error: 1st ORDER BY term does not match any column in the result set"#,
        ),
        (
            r#"SELECT x.rowid FROM k x, dup UNION SELECT 7 ORDER BY oid"#,
            r#"id -> 1; 2; 7"#,
        ),
        (
            r#"SELECT name, type FROM pragma_table_info('dup') ORDER BY cid"#,
            r#"name | type -> 'a','BLOB'; 'a:1','INTEGER'; 'id','INTEGER'; 'id:1',''"#,
        ),
        (
            r#"SELECT name, type FROM pragma_table_info('hints') ORDER BY cid"#,
            r#"name | type -> 'a',''; 'id','INT'; 'column3',''; '+b',''"#,
        ),
        (
            r#"SELECT name, type FROM pragma_table_info('mixed') ORDER BY cid"#,
            r#"name | type -> 'a','BLOB'"#,
        ),
        (
            r#"SELECT name, type FROM pragma_table_info('cast_as') ORDER BY cid"#,
            r#"name | type -> 'c','INT'; 'B','TEXT'; 'id','INTEGER'"#,
        ),
        (
            r#"SELECT name, type FROM pragma_table_info('unused') ORDER BY cid"#,
            r#"name | type -> 'id','INTEGER'"#,
        ),
        (
            r#"SELECT x AS x FROM k WHERE x < 5"#,
            r#"error: no such column: x"#,
        ),
        (
            r#"SELECT 1 AS y, x AS x FROM k WHERE y = 1"#,
            r#"error: no such column: x"#,
        ),
        (
            r#"SELECT rowid AS rowid FROM (SELECT a FROM k) WHERE rowid = 1"#,
            r#"error: no such column: rowid"#,
        ),
        (
            r#"SELECT nosuch AS n, count(*) FROM k GROUP BY a HAVING sum(n) > 1"#,
            r#"error: no such column: nosuch"#,
        ),
        (
            r#"SELECT nosuch AS n FROM k ORDER BY sum(n)"#,
            r#"error: no such column: nosuch"#,
        ),
        (
            r#"SELECT (SELECT v AS v FROM k WHERE v = 7 LIMIT 1) FROM (SELECT 7 AS v)"#,
            r#"(SELECT v AS v FROM k WHERE v = 7 LIMIT 1) -> 7"#,
        ),
        (r#"SELECT a + 1 AS a FROM k WHERE a = 1"#, r#"a -> 2"#),
    ];
    let mut wrong = Vec::new();
    for (sql, expected) in cases {
        let mut conn = SqliteConnection::open_in_memory(ConnectionOptions::default()).unwrap();
        for s in setup {
            conn.execute(s).unwrap();
        }
        let got = match conn.execute(sql) {
            Err(e) => format!("error: {e}"),
            Ok(res) => {
                let row =
                    |r: &Vec<SqlValue>| r.iter().map(render_value).collect::<Vec<_>>().join(",");
                let mut rows: Vec<String> = res.rows.iter().map(row).collect();
                if !sql.to_ascii_lowercase().contains("order by") {
                    rows.sort();
                }
                format!("{} -> {}", res.columns.join(" | "), rows.join("; "))
            }
        };
        if got != expected {
            wrong.push(format!("{sql}\n  expected {expected}\n  got      {got}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// A subquery in `SET` sees the rows that are already updated if it depends on the row, unless SQLite
/// has made a copy. One that does not depend on it is run once.
#[test]
fn update_subqueries_see_changes_like_in_sqlite() {
    let setup = [
        r#"CREATE TABLE t(id INTEGER PRIMARY KEY, g INT, p INT, q INT)"#,
        r#"INSERT INTO t VALUES(1, 1, 1, 5), (2, 1, 2, 4), (3, 2, 3, 3), (4, 2, 4, 2), (5, 1, 5, 1)"#,
        r#"CREATE INDEX t_g ON t(g)"#,
        r#"CREATE TABLE w(id TEXT PRIMARY KEY, p INT, q INT) WITHOUT ROWID"#,
        r#"INSERT INTO w VALUES('a', 1, 3), ('b', 2, 2), ('c', 3, 1)"#,
        r#"CREATE TABLE o(k INTEGER PRIMARY KEY, n INT)"#,
        r#"INSERT INTO o VALUES(1, 2), (2, 1)"#,
        r#"CREATE VIEW all_t AS SELECT * FROM t"#,
        r#"CREATE VIEW sums AS SELECT g, sum(p) AS s FROM t GROUP BY g"#,
        r#"CREATE TABLE run(id INTEGER PRIMARY KEY, x INT)"#,
    ];
    let cases = [
        (
            r#"UPDATE t SET p = (SELECT x.p + 1 FROM t x WHERE x.id = t.id - 1)"#,
            r#"-> '1:-:5 2:-:4 3:-:3 4:-:2 5:-:1','a13 b22 c31'"#,
        ),
        (
            r#"UPDATE t SET p = coalesce((SELECT max(x.p) FROM t x WHERE x.id < t.id), 0) + 1"#,
            r#"-> '1:1:5 2:2:4 3:3:3 4:4:2 5:5:1','a13 b22 c31'"#,
        ),
        (
            r#"UPDATE t SET p = (SELECT sum(x.p) FROM t x WHERE x.g = t.g)"#,
            r#"-> '1:8:5 2:15:4 3:7:3 4:11:2 5:28:1','a13 b22 c31'"#,
        ),
        (
            r#"UPDATE t SET p = (SELECT count(*) FROM t x WHERE x.p < t.p)"#,
            r#"-> '1:0:5 2:1:4 3:2:3 4:3:2 5:4:1','a13 b22 c31'"#,
        ),
        (
            r#"UPDATE t SET q = p, p = (SELECT sum(x.q) FROM t x WHERE x.g = t.g)"#,
            r#"-> '1:10:1 2:6:2 3:5:3 4:5:4 5:4:5','a13 b22 c31'"#,
        ),
        (
            r#"UPDATE t SET p = (SELECT sum(q) FROM t x WHERE x.g = t.g), q = (SELECT count(*) FROM t x WHERE x.id <> t.id AND x.p > 3)"#,
            r#"-> '1:10:2 2:7:3 3:5:4 4:6:4 5:6:4','a13 b22 c31'"#,
        ),
        (
            r#"UPDATE t SET p = EXISTS (SELECT 1 FROM t x WHERE x.p = t.q)"#,
            r#"-> '1:1:5 2:1:4 3:1:3 4:0:2 5:1:1','a13 b22 c31'"#,
        ),
        (
            r#"UPDATE t SET p = p + 10 * (p IN (SELECT x.q FROM t x WHERE x.id <> t.id))"#,
            r#"-> '1:11:5 2:12:4 3:3:3 4:14:2 5:15:1','a13 b22 c31'"#,
        ),
        (
            r#"UPDATE t SET p = (SELECT sum(x.p * o.n) FROM t x JOIN o ON o.k = x.g WHERE x.id <= t.id)"#,
            r#"-> '1:2:5 2:8:4 3:23:3 4:47:2 5:100:1','a13 b22 c31'"#,
        ),
        (
            r#"UPDATE t SET p = (SELECT x.p + 1 FROM t x WHERE x.id = t.id - 1) WHERE id > 1 RETURNING id, p"#,
            r#"2,2; 3,3; 4,4; 5,5 -> '1:1:5 2:2:4 3:3:3 4:4:2 5:5:1','a13 b22 c31'"#,
        ),
        (
            r#"UPDATE t SET (p, q) = (SELECT sum(x.p), max(x.q) FROM t x WHERE x.g = t.g)"#,
            r#"-> '1:8:5 2:15:5 3:7:3 4:11:3 5:28:5','a13 b22 c31'"#,
        ),
        (
            r#"UPDATE t SET p = (SELECT sum(x.p) FROM all_t x WHERE x.g = t.g)"#,
            r#"-> '1:8:5 2:15:4 3:7:3 4:11:2 5:28:1','a13 b22 c31'"#,
        ),
        (
            r#"UPDATE w SET p = (SELECT sum(x.p) FROM w x WHERE x.id <= w.id)"#,
            r#"-> '1:1:5 2:2:4 3:3:3 4:4:2 5:5:1','a13 b32 c71'"#,
        ),
        (
            r#"UPDATE w SET q = (SELECT max(x.q) + 1 FROM w x WHERE x.id <> w.id)"#,
            r#"-> '1:1:5 2:2:4 3:3:3 4:4:2 5:5:1','a13 b24 c35'"#,
        ),
        (
            r#"UPDATE t SET p = (SELECT max(x.p) FROM t x WHERE x.g = t.g), id = id + 10"#,
            r#"-> '11:5:5 12:5:4 13:4:3 14:4:2 15:5:1','a13 b22 c31'"#,
        ),
        (
            r#"UPDATE OR IGNORE t SET id = (SELECT count(*) FROM t x WHERE x.id >= t.id)"#,
            r#"-> '1:1:5 2:2:4 3:3:3 4:4:2 5:5:1','a13 b22 c31'"#,
        ),
        (
            r#"UPDATE OR REPLACE t SET id = (SELECT count(*) FROM t x WHERE x.id >= t.id)"#,
            r#"-> '1:1:5 2:2:4 3:3:3','a13 b22 c31'"#,
        ),
        (
            r#"UPDATE t SET p = (SELECT s FROM (SELECT g, sum(p) AS s FROM t GROUP BY g) x WHERE x.g = t.g)"#,
            r#"-> '1:8:5 2:8:4 3:7:3 4:7:2 5:8:1','a13 b22 c31'"#,
        ),
        (
            r#"UPDATE t SET p = (SELECT s FROM sums WHERE sums.g = t.g)"#,
            r#"-> '1:8:5 2:8:4 3:7:3 4:7:2 5:8:1','a13 b22 c31'"#,
        ),
        (
            r#"WITH c AS (SELECT g, sum(p) AS s FROM t GROUP BY g) UPDATE t SET p = (SELECT s FROM c WHERE c.g = t.g)"#,
            r#"-> '1:8:5 2:8:4 3:7:3 4:7:2 5:8:1','a13 b22 c31'"#,
        ),
        (
            r#"WITH c AS MATERIALIZED (SELECT id, p FROM t) UPDATE t SET p = (SELECT sum(c.p) FROM c WHERE c.id < t.id)"#,
            r#"-> '1:-:5 2:1:4 3:3:3 4:6:2 5:10:1','a13 b22 c31'"#,
        ),
        (
            r#"WITH c AS (SELECT id, p FROM t) UPDATE t SET p = (SELECT sum(c.p) FROM c WHERE c.id < t.id)"#,
            r#"-> '1:-:5 2:-:4 3:-:3 4:-:2 5:-:1','a13 b22 c31'"#,
        ),
        (
            r#"WITH c AS (SELECT g, sum(p) AS s FROM t GROUP BY g) UPDATE t SET p = (SELECT s FROM c WHERE c.g = t.g) RETURNING id, p"#,
            r#"1,8; 2,15; 3,7; 4,11; 5,28 -> '1:8:5 2:15:4 3:7:3 4:11:2 5:28:1','a13 b22 c31'"#,
        ),
        (
            r#"UPDATE t SET p = (SELECT s FROM sums WHERE sums.g = t.g), q = (SELECT sum(x.p) FROM t x WHERE x.id <= t.id)"#,
            r#"-> '1:8:1 2:8:10 3:7:19 4:7:27 5:8:35','a13 b22 c31'"#,
        ),
        (
            r#"UPDATE t SET p = p - (SELECT min(p) FROM t)"#,
            r#"-> '1:0:5 2:1:4 3:2:3 4:3:2 5:4:1','a13 b22 c31'"#,
        ),
        (
            r#"UPDATE t SET p = p + (SELECT sum(p) FROM all_t)"#,
            r#"-> '1:16:5 2:17:4 3:18:3 4:19:2 5:20:1','a13 b22 c31'"#,
        ),
        (
            r#"UPDATE t SET p = p + (WITH c AS (SELECT p FROM t) SELECT sum(p) FROM c)"#,
            r#"-> '1:16:5 2:17:4 3:18:3 4:19:2 5:20:1','a13 b22 c31'"#,
        ),
        (
            r#"UPDATE t SET (p, q) = (WITH c AS (SELECT sum(p) AS a, sum(q) AS b FROM t) SELECT a, b FROM c)"#,
            r#"-> '1:15:15 2:15:15 3:15:15 4:15:15 5:15:15','a13 b22 c31'"#,
        ),
        (
            r#"UPDATE t SET p = p + (SELECT sum(p) FROM t WHERE p > random() * 0)"#,
            r#"-> '1:16:5 2:17:4 3:18:3 4:19:2 5:20:1','a13 b22 c31'"#,
        ),
        (
            r#"UPDATE t SET p = p + (SELECT max(value) FROM json_each((SELECT json_group_array(p) FROM t)))"#,
            r#"-> '1:6:5 2:7:4 3:8:3 4:9:2 5:10:1','a13 b22 c31'"#,
        ),
    ];
    check(
        &setup,
        &cases,
        Some(
            r#"SELECT (SELECT group_concat(id || ':' || ifnull(p, '-') || ':' || ifnull(q, '-'), ' ' ORDER BY id) FROM t), (SELECT group_concat(id || p || q, ' ' ORDER BY id) FROM w)"#,
        ),
    );
}

/// What depends on `NEW` only is the same for all rows of a statement in a trigger.
#[test]
fn subqueries_on_new_values_run_once_like_in_sqlite() {
    let setup = [
        r#"CREATE TABLE t(id INTEGER PRIMARY KEY, g INT, p INT, q INT)"#,
        r#"INSERT INTO t VALUES(1, 1, 1, 5), (2, 1, 2, 4), (3, 2, 3, 3), (4, 2, 4, 2), (5, 1, 5, 1)"#,
        r#"CREATE INDEX t_g ON t(g)"#,
        r#"CREATE TABLE run(id INTEGER PRIMARY KEY, x INT)"#,
        r#"CREATE TRIGGER r0 AFTER INSERT ON run WHEN new.id = 0 OR new.id = 2 AND new.x = 0 + 100 BEGIN UPDATE t SET p = p + (SELECT sum(p) FROM t WHERE id <> new.id); END"#,
        r#"CREATE TRIGGER r1 AFTER INSERT ON run WHEN new.id = 1 OR new.id = 2 AND new.x = 1 + 100 BEGIN UPDATE t SET p = (SELECT count(*) FROM t x WHERE x.p >= new.x); END"#,
        r#"CREATE TRIGGER r2 AFTER INSERT ON run WHEN new.id = 2 OR new.id = 2 AND new.x = 2 + 100 BEGIN UPDATE t SET p = (SELECT max(p) + 1 FROM t x WHERE x.g = new.id AND x.p <= new.x + 1); END"#,
        r#"CREATE TRIGGER r3 AFTER INSERT ON run WHEN new.id = 3 OR new.id = 2 AND new.x = 3 + 100 BEGIN UPDATE t SET p = p + (new.x IN (SELECT p FROM t WHERE id > new.id)); END"#,
        r#"CREATE TRIGGER r4 AFTER INSERT ON run WHEN new.id = 4 OR new.id = 2 AND new.x = 4 + 100 BEGIN UPDATE t SET p = p + (SELECT sum(x.p) FROM t x WHERE x.id <> new.id AND x.id < t.id); END"#,
        r#"CREATE TRIGGER r5 AFTER INSERT ON run WHEN new.id = 5 OR new.id = 2 AND new.x = 5 + 100 BEGIN UPDATE t SET p = p + (SELECT sum(p) FROM t x WHERE x.p > (SELECT min(y.p) FROM t y WHERE y.id >= new.id)) WHERE g = new.id; END"#,
    ];
    let cases = [
        (
            r#"INSERT INTO run VALUES(0, 3)"#,
            r#"-> '1:16 2:17 3:18 4:19 5:20'"#,
        ),
        (
            r#"INSERT INTO run VALUES(2, 100)"#,
            r#"-> '1:25 2:25 3:25 4:25 5:25'"#,
        ),
        (
            r#"INSERT INTO run VALUES(1, 3)"#,
            r#"-> '1:3 2:3 3:3 4:3 5:3'"#,
        ),
        (
            r#"INSERT INTO run VALUES(2, 101)"#,
            r#"-> '1:0 2:0 3:0 4:0 5:0'"#,
        ),
        (
            r#"INSERT INTO run VALUES(2, 3)"#,
            r#"-> '1:5 2:5 3:5 4:5 5:5'"#,
        ),
        (
            r#"INSERT INTO run VALUES(2, 102)"#,
            r#"-> '1:5 2:5 3:5 4:5 5:5'"#,
        ),
        (
            r#"INSERT INTO run VALUES(3, 3)"#,
            r#"-> '1:1 2:2 3:3 4:4 5:5'"#,
        ),
        (
            r#"INSERT INTO run VALUES(2, 103)"#,
            r#"-> '1:5 2:5 3:5 4:5 5:5'"#,
        ),
        (
            r#"INSERT INTO run VALUES(4, 3)"#,
            r#"-> '1:- 2:- 3:- 4:- 5:-'"#,
        ),
        (
            r#"INSERT INTO run VALUES(2, 104)"#,
            r#"-> '1:- 2:- 3:- 4:- 5:-'"#,
        ),
        (
            r#"INSERT INTO run VALUES(5, 3)"#,
            r#"-> '1:1 2:2 3:3 4:4 5:5'"#,
        ),
        (
            r#"INSERT INTO run VALUES(2, 105)"#,
            r#"-> '1:17 2:17 3:17 4:17 5:17'"#,
        ),
    ];
    check(
        &setup,
        &cases,
        Some(r#"SELECT group_concat(id || ':' || ifnull(p, '-'), ' ' ORDER BY id) FROM t"#),
    );
}

/// All rows get the same from a subquery that does not depend on them, even with `random()` in it.
#[test]
fn independent_subqueries_run_once_like_in_sqlite() {
    let setup = [
        r#"CREATE TABLE t(id INTEGER PRIMARY KEY, g INT, p INT, q INT)"#,
        r#"INSERT INTO t VALUES(1, 1, 1, 5), (2, 1, 2, 4), (3, 2, 3, 3), (4, 2, 4, 2), (5, 1, 5, 1)"#,
        r#"CREATE INDEX t_g ON t(g)"#,
        r#"CREATE TABLE o(k INTEGER PRIMARY KEY, n INT)"#,
        r#"INSERT INTO o VALUES(1, 2), (2, 1)"#,
        r#"CREATE VIEW all_t AS SELECT * FROM t"#,
        r#"CREATE VIEW sums AS SELECT g, sum(p) AS s FROM t GROUP BY g"#,
        r#"CREATE VIEW noise AS SELECT random() AS r"#,
    ];
    let cases = [
        (r#"SELECT count(DISTINCT (SELECT random())) FROM t"#, r#"1"#),
        (
            r#"SELECT count(DISTINCT (SELECT random() + 0 * t.id)) FROM t"#,
            r#"5"#,
        ),
        (
            r#"SELECT count(DISTINCT (SELECT r FROM noise)) FROM t"#,
            r#"1"#,
        ),
        (
            r#"SELECT count(DISTINCT (WITH c AS (SELECT random() AS r) SELECT r FROM c)) FROM t"#,
            r#"1"#,
        ),
        (
            r#"SELECT count(*) FROM t WHERE id = (SELECT abs(random() % 5) + 1)"#,
            r#"1"#,
        ),
        (
            r#"SELECT count(*) FROM t WHERE id = (SELECT abs(random() % max(id)) + 1 FROM t)"#,
            r#"1"#,
        ),
        (
            r#"SELECT count(*) FROM t WHERE id + 0 = (SELECT id FROM t ORDER BY random() LIMIT 1)"#,
            r#"1"#,
        ),
        (
            r#"SELECT count(*) FROM t WHERE id IN (SELECT id FROM t ORDER BY random() LIMIT 2)"#,
            r#"2"#,
        ),
        (
            r#"SELECT count(*) FROM t WHERE +id IN (SELECT id FROM t ORDER BY random() LIMIT 2)"#,
            r#"2"#,
        ),
        (
            r#"SELECT count(DISTINCT r) FROM (SELECT x.id, (SELECT randomblob(8)) AS r FROM t x, t y)"#,
            r#"1"#,
        ),
        (
            r#"SELECT id, p - (WITH c AS (SELECT min(p) AS m FROM t) SELECT m FROM c) FROM t ORDER BY id"#,
            r#"1,0; 2,1; 3,2; 4,3; 5,4"#,
        ),
        (
            r#"SELECT id, (WITH c AS (SELECT p FROM t x WHERE x.id < t.id) SELECT sum(p) FROM c) FROM t ORDER BY id"#,
            r#"1,NULL; 2,1; 3,3; 4,6; 5,10"#,
        ),
        (
            r#"SELECT id, (WITH c(id) AS (SELECT max(p) FROM t) SELECT id FROM c) FROM t ORDER BY id"#,
            r#"1,5; 2,5; 3,5; 4,5; 5,5"#,
        ),
        (
            r#"SELECT id, (WITH c(z) AS (SELECT max(p) FROM t) SELECT z + id FROM c) FROM t ORDER BY id"#,
            r#"1,6; 2,7; 3,8; 4,9; 5,10"#,
        ),
        (
            r#"SELECT id, (SELECT sum(id) FROM (SELECT g AS id FROM t)) FROM t ORDER BY id"#,
            r#"1,7; 2,7; 3,7; 4,7; 5,7"#,
        ),
        (
            r#"SELECT id, (SELECT sum(z) FROM (SELECT g AS z FROM t) WHERE z = id) FROM t ORDER BY id"#,
            r#"1,3; 2,4; 3,NULL; 4,NULL; 5,NULL"#,
        ),
        (
            r#"SELECT id, (SELECT count(*) FROM all_t WHERE p > 2) FROM t ORDER BY id"#,
            r#"1,3; 2,3; 3,3; 4,3; 5,3"#,
        ),
        (
            r#"SELECT id, (SELECT count(*) FROM sums WHERE s > p) FROM t ORDER BY id"#,
            r#"1,2; 2,2; 3,2; 4,2; 5,2"#,
        ),
        (
            r#"SELECT id, (SELECT q AS g FROM t x WHERE x.id = 1 ORDER BY g) FROM t ORDER BY id"#,
            r#"1,5; 2,5; 3,5; 4,5; 5,5"#,
        ),
        (
            r#"SELECT id, (SELECT max(n) AS p FROM o HAVING p > 1) FROM t ORDER BY id"#,
            r#"1,2; 2,2; 3,2; 4,2; 5,2"#,
        ),
        (
            r#"SELECT id, (SELECT p + 1 AS p) FROM t ORDER BY id"#,
            r#"1,2; 2,3; 3,4; 4,5; 5,6"#,
        ),
        (
            r#"SELECT id, (SELECT value FROM json_each(json_array(t.id, 7)) LIMIT 1) FROM t ORDER BY id"#,
            r#"1,1; 2,2; 3,3; 4,4; 5,5"#,
        ),
        (
            r#"SELECT id, (SELECT sum(s) FROM (SELECT p AS s UNION ALL SELECT n FROM o)) FROM t ORDER BY id"#,
            r#"1,4; 2,5; 3,6; 4,7; 5,8"#,
        ),
        (
            r#"SELECT id, (VALUES (p)) FROM t ORDER BY id"#,
            r#"1,1; 2,2; 3,3; 4,4; 5,5"#,
        ),
        (
            r#"SELECT id, (SELECT count(*) FROM t x WHERE x.p IN (SELECT n + t.g FROM o)) FROM t ORDER BY id"#,
            r#"1,2; 2,2; 3,2; 4,2; 5,2"#,
        ),
    ];
    check(&setup, &cases, None);
}

/// The table gets more and other pages while its rows are looked up.
#[test]
fn update_subqueries_find_rows_that_move() {
    let mut conn = SqliteConnection::open_in_memory(ConnectionOptions::default()).unwrap();
    let sizes = "SELECT sum(length(s)), sum(length(s) * id), sum(g * id) FROM t";
    for (sql, expected) in [
        ("PRAGMA page_size = 512", ""),
        ("CREATE TABLE t(id INTEGER PRIMARY KEY, g INT, s TEXT)", ""),
        ("CREATE INDEX tg ON t(g, s)", ""),
        (
            "WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM c WHERE i < 300)
             INSERT INTO t SELECT i, i % 7, 'row ' || i FROM c",
            "1992,311055,136654",
        ),
        (
            "UPDATE t SET s = s || coalesce(
                 (SELECT ' after ' || substr(x.s, 1, 60) FROM t x WHERE x.id = t.id - 1), '')",
            "21870,3335538,136654",
        ),
        (
            "UPDATE t SET s = (SELECT max(x.s) FROM t x WHERE x.g = t.g AND x.id <> t.id) || id,
                          g = (SELECT count(*) FROM t x WHERE x.g = t.g) % 7",
            "36240,6236315,135875",
        ),
    ] {
        run(&mut conn, sql);
        if !expected.is_empty() {
            assert_eq!(run(&mut conn, sizes), expected, "after {sql}");
        }
    }
    assert_eq!(run(&mut conn, "PRAGMA integrity_check"), "'ok'");
}

/// Conditions with subqueries, and others that may fail, are checked while tables are joined.
#[test]
fn subqueries_in_conditions_of_joins_match_sqlite() {
    let setup = [
        r#"CREATE TABLE a(id INTEGER PRIMARY KEY, g INT, x INT, j TEXT)"#,
        r#"INSERT INTO a VALUES(1, 1, 10, '{"k":1}'), (2, 1, 20, '{"k":2}'), (3, 2, 30, 'no json'), (4, NULL, 40, NULL)"#,
        r#"CREATE TABLE b(id INTEGER PRIMARY KEY, g INT, y INT)"#,
        r#"INSERT INTO b VALUES(1, 1, 5), (2, 2, 6), (3, 3, 7), (4, 1, 8)"#,
        r#"CREATE TABLE c(id INTEGER PRIMARY KEY, g INT, z INT)"#,
        r#"INSERT INTO c VALUES(1, 1, 1), (2, 2, 2), (3, 2, 3)"#,
        r#"CREATE TABLE q(k INT, v INT)"#,
        r#"INSERT INTO q VALUES(10, 1), (30, 2), (5, 3), (7, NULL), (NULL, 1)"#,
        r#"CREATE INDEX b_g ON b(g)"#,
    ];
    let cases = [
        (
            r#"SELECT a.id, b.id, c.id FROM a, b, c WHERE EXISTS (SELECT 1 FROM q WHERE q.k = a.x) AND c.id < 2 AND b.y > 6"#,
            r#"1,3,1; 1,4,1; 3,3,1; 3,4,1"#,
        ),
        (
            r#"SELECT a.id, b.id FROM a, b WHERE NOT EXISTS (SELECT 1 FROM q WHERE q.k = b.y)"#,
            r#"1,2; 1,4; 2,2; 2,4; 3,2; 3,4; 4,2; 4,4"#,
        ),
        (
            r#"SELECT a.id, b.id FROM a, b WHERE EXISTS (SELECT 1 FROM q WHERE q.k = a.x AND q.v = b.g)"#,
            r#"1,1; 1,4; 3,2"#,
        ),
        (
            r#"SELECT a.id, b.id FROM a JOIN b ON EXISTS (SELECT 1 FROM q WHERE q.k = a.x AND q.v = b.g)"#,
            r#"1,1; 1,4; 3,2"#,
        ),
        (
            r#"SELECT a.id, b.id FROM a LEFT JOIN b ON b.g = a.g WHERE NOT EXISTS (SELECT 1 FROM q WHERE q.k = b.y)"#,
            r#"1,4; 2,4; 3,2; 4,NULL"#,
        ),
        (
            r#"SELECT a.id, b.id FROM a LEFT JOIN b ON b.g = a.g AND EXISTS (SELECT 1 FROM q WHERE q.k = b.y)"#,
            r#"1,1; 2,1; 3,NULL; 4,NULL"#,
        ),
        (
            r#"SELECT a.id, b.id, c.id FROM a LEFT JOIN b ON b.g = a.g LEFT JOIN c ON c.g = b.g WHERE (SELECT count(*) FROM q WHERE q.k = b.y OR q.v = c.z) = 1"#,
            r#"3,2,2; 3,2,3"#,
        ),
        (
            r#"SELECT a.id, b.id, c.id FROM a, b, c WHERE a.x < (SELECT sum(k) FROM q WHERE q.v = c.z) AND b.id = 1"#,
            r#"1,1,2; 2,1,2"#,
        ),
        (
            r#"SELECT a.id, b.id FROM a, b WHERE (a.g, b.g) IN (SELECT v, v FROM q)"#,
            r#"1,1; 1,4; 2,1; 2,4; 3,2"#,
        ),
        (
            r#"SELECT a.id, b.id FROM a, b WHERE a.x IN (SELECT k FROM q WHERE q.v = b.g)"#,
            r#"1,1; 1,4; 3,2"#,
        ),
        (
            r#"SELECT a.id, b.id FROM a, b WHERE a.x NOT IN (SELECT k FROM q WHERE q.v < b.g)"#,
            r#"1,1; 1,4; 2,1; 2,4; 3,1; 3,4; 4,1; 4,4"#,
        ),
        (
            r#"SELECT count(*), sum(c.z) FROM a, b, c WHERE (SELECT v FROM q WHERE q.k = a.x) = c.g"#,
            r#"12,24"#,
        ),
        (
            r#"SELECT a.id, b.id FROM a JOIN b USING (g) WHERE EXISTS (SELECT 1 FROM q WHERE q.v = g)"#,
            r#"1,1; 1,4; 2,1; 2,4; 3,2"#,
        ),
        (
            r#"SELECT a.id, b.id FROM a, b WHERE EXISTS (SELECT 1 FROM c WHERE c.g = b.g AND EXISTS (SELECT 1 FROM q WHERE q.k = a.x AND q.v = c.g))"#,
            r#"1,1; 1,4; 3,2"#,
        ),
        (
            r#"SELECT a.id, b.id FROM a, b WHERE EXISTS (SELECT 1 FROM q WHERE q.k = a.x) ORDER BY b.id DESC, a.id LIMIT 3"#,
            r#"1,4; 3,4; 1,3"#,
        ),
        (
            r#"SELECT a.id, b.id FROM a, b WHERE EXISTS (SELECT 1 FROM q WHERE v = 9)"#,
            r#""#,
        ),
        (
            r#"SELECT a.id, b.id FROM a JOIN b ON b.id = a.id WHERE a.id <> 3 AND json_extract(a.j, '$.k') > 0"#,
            r#"1,1; 2,2"#,
        ),
        (
            r#"SELECT a.id, b.id FROM a JOIN b ON b.id = a.id WHERE json_extract(a.j, '$.k') > 0 AND EXISTS (SELECT 1 FROM q WHERE q.k = a.x)"#,
            r#"error: malformed JSON"#,
        ),
        (
            r#"SELECT a.id, (SELECT count(*) FROM b, c WHERE EXISTS (SELECT 1 FROM q WHERE q.v = b.g AND q.k = a.x)) FROM a"#,
            r#"1,6; 2,0; 3,3; 4,0"#,
        ),
    ];
    check(&setup, &cases, None);
}

/// A condition that fails for a row fails the query only if the other conditions let the row
/// through. (SQLite's plan decides which of them it looks at first.)
#[test]
fn conditions_do_not_fail_for_rows_that_are_not_joined() {
    let mut conn = SqliteConnection::open_in_memory(ConnectionOptions::default()).unwrap();
    for sql in [
        "CREATE TABLE a(id INTEGER PRIMARY KEY, kind INT, j TEXT)",
        r#"INSERT INTO a VALUES (1, 1, '{"k":1}'), (2, 2, 'no json'), (3, 1, '{"k":3}')"#,
        "CREATE TABLE kinds(id INTEGER PRIMARY KEY, name TEXT)",
        "INSERT INTO kinds VALUES (1, 'json'), (2, 'text')",
        "CREATE TABLE c(k INT)",
        "INSERT INTO c VALUES (1), (2), (3)",
    ] {
        conn.execute(sql).unwrap();
    }
    let joined = "SELECT a.id, c.k FROM a, kinds, c
        WHERE json_extract(a.j, '$.k') = c.k AND EXISTS (SELECT 1 FROM c x WHERE x.k = a.id)";
    let only_json = format!("{joined} AND kinds.id = a.kind AND kinds.name = 'json'");
    assert_eq!(run(&mut conn, &only_json), "1,1; 3,3");
    let error = "error: malformed JSON";
    assert_eq!(run(&mut conn, joined), error);
    // `a.kind` rules the row out, though this comes after a table that both conditions are about.
    let on = "SELECT a.id, c.k FROM c JOIN a ON a.id = c.k AND abs(a.kind) < 2
        JOIN kinds ON json_extract(a.j, '$.k') = 3";
    assert_eq!(run(&mut conn, on), "3,3; 3,3");
}

/// Lookups in the primary key and in other indexes of tables without rowids.
#[test]
fn lookups_in_without_rowid_tables_match_sqlite() {
    let setup = [
        r#"CREATE TABLE t(room INT, ts REAL, who TEXT COLLATE NOCASE, body, PRIMARY KEY(room, ts DESC)) WITHOUT ROWID"#,
        r#"CREATE INDEX t_who ON t(who, body)"#,
        r#"CREATE INDEX t_body ON t(body) WHERE body > 2"#,
        r#"INSERT INTO t VALUES(1, 1, 'ann', 1), (1, 2, 'Bob', 2), (1, 3.5, 'ANN', NULL), (2, 1, 'bob', 4), (3, 7, NULL, 5)"#,
        r#"ALTER TABLE t ADD COLUMN extra INT DEFAULT 9"#,
        r#"INSERT INTO t VALUES(2, 5, 'Cy', 6, 1), (4, 0, 'ann', 1, 2)"#,
        r#"CREATE TABLE o(id INTEGER PRIMARY KEY, room, ts, who TEXT)"#,
        r#"INSERT INTO o VALUES(1, 1, 2, 'BOB'), (2, 1, 3.5, 'ann'), (3, 2, NULL, 'cy'), (4, NULL, 1, NULL), (5, 9, 9, 'x')"#,
    ];
    let cases = [
        (
            r#"SELECT id FROM o WHERE EXISTS (SELECT 1 FROM t WHERE t.room = o.room AND t.ts = o.ts)"#,
            r#"1; 2"#,
        ),
        (
            r#"SELECT id FROM o WHERE NOT EXISTS (SELECT 1 FROM t WHERE t.room = o.room)"#,
            r#"4; 5"#,
        ),
        (
            r#"SELECT id, (SELECT count(*) FROM t WHERE t.room = o.room), (SELECT sum(extra) FROM t WHERE t.room = o.room) FROM o"#,
            r#"1,3,27; 2,3,27; 3,2,10; 4,0,NULL; 5,0,NULL"#,
        ),
        (
            r#"SELECT id, (SELECT group_concat(ts) FROM t WHERE t.room = o.room AND t.ts < 3) FROM o"#,
            r#"1,'2.0,1.0'; 2,'2.0,1.0'; 3,'1.0'; 4,NULL; 5,NULL"#,
        ),
        (
            r#"SELECT id, (SELECT max(ts) FROM t WHERE t.who = o.who), (SELECT min(extra) FROM t WHERE t.who = o.who) FROM o"#,
            r#"1,2.0,9; 2,3.5,2; 3,5.0,1; 4,NULL,NULL; 5,NULL,NULL"#,
        ),
        (
            r#"SELECT id, (SELECT body FROM t WHERE t.who = o.who AND t.body > 1) FROM o"#,
            r#"1,2; 2,NULL; 3,6; 4,NULL; 5,NULL"#,
        ),
        (
            r#"SELECT o.id, t.ts, t.extra FROM o JOIN t ON t.room = o.room AND t.ts >= o.ts"#,
            r#"1,2.0,9; 1,3.5,9; 2,3.5,9"#,
        ),
        (
            r#"SELECT o.id, t.ts, t.who FROM o LEFT JOIN t ON t.who = o.who"#,
            r#"1,1.0,'bob'; 1,2.0,'Bob'; 2,0.0,'ann'; 2,1.0,'ann'; 2,3.5,'ANN'; 3,5.0,'Cy'; 4,NULL,NULL; 5,NULL,NULL"#,
        ),
        (
            r#"SELECT id FROM o WHERE ts IN (SELECT ts FROM t WHERE t.room = o.room)"#,
            r#"1; 2"#,
        ),
        (
            r#"SELECT * FROM t WHERE room = 1 AND ts BETWEEN 1.5 AND 4"#,
            r#"1,2.0,'Bob',2,9; 1,3.5,'ANN',NULL,9"#,
        ),
        (
            r#"SELECT * FROM t WHERE who = 'ann'"#,
            r#"1,1.0,'ann',1,9; 1,3.5,'ANN',NULL,9; 4,0.0,'ann',1,2"#,
        ),
    ];
    check(&setup, &cases, None);
}

/// The primary key has a column twice, so a row stores it twice.
#[test]
fn a_key_with_a_repeated_column_matches_sqlite() {
    let setup = [
        r#"CREATE TABLE d(a INT, e TEXT, z INT, v AS (a + 1) STORED, PRIMARY KEY(e COLLATE NOCASE, e COLLATE BINARY)) WITHOUT ROWID"#,
        r#"INSERT INTO d(a, e, z) VALUES(1, 'x', 5), (2, 'X', 6), (3, 'b', 7)"#,
    ];
    let cases = [
        (
            r#"UPDATE d SET z = 0 WHERE a = 0"#,
            r#"-> 1,'x',5,2; 2,'X',6,3; 3,'b',7,4"#,
        ),
        (
            r#"UPDATE d SET a = a + 10 WHERE e = 'x'"#,
            r#"-> 2,'X',6,3; 3,'b',7,4; 11,'x',5,12"#,
        ),
        (
            r#"UPDATE d SET e = 'B' WHERE e = 'x'"#,
            r#"-> 1,'B',5,2; 2,'X',6,3; 3,'b',7,4"#,
        ),
        (
            r#"DELETE FROM d WHERE e = 'X'"#,
            r#"-> 1,'x',5,2; 3,'b',7,4"#,
        ),
        (
            r#"REPLACE INTO d(a, e, z) VALUES(4, 'b', 8)"#,
            r#"-> 1,'x',5,2; 2,'X',6,3; 4,'b',8,5"#,
        ),
    ];
    check(&setup, &cases, Some(r#"SELECT * FROM d ORDER BY a"#));
}

/// The first rows by the primary key, or by another index, of a table without rowids.
#[test]
fn first_rows_of_without_rowid_tables_match_sqlite() {
    let setup = [
        r#"CREATE TABLE m(room INT, ts INT, who TEXT, body, PRIMARY KEY(room, ts)) WITHOUT ROWID"#,
        r#"CREATE INDEX m_who ON m(who, ts)"#,
        r#"CREATE INDEX m_body ON m(body)"#,
        r#"INSERT INTO m VALUES(1, 1, 'ann', 5), (1, 4, 'bob', NULL), (1, 9, 'ann', 3), (2, 2, 'cy', 5), (2, 7, 'ann', NULL), (3, 3, NULL, 8), (4, 5, 'bob', 1), (4, 6, 'cy', 3)"#,
    ];
    let cases = [
        (
            r#"SELECT * FROM m WHERE room = 1 ORDER BY ts DESC LIMIT 2"#,
            r#"1,9,'ann',3; 1,4,'bob',NULL"#,
        ),
        (
            r#"SELECT * FROM m WHERE room = 1 AND ts < 9 ORDER BY ts DESC LIMIT 1"#,
            r#"1,4,'bob',NULL"#,
        ),
        (
            r#"SELECT ts FROM m WHERE room = 1 ORDER BY ts LIMIT 2 OFFSET 1"#,
            r#"4; 9"#,
        ),
        (
            r#"SELECT room, ts FROM m ORDER BY room DESC, ts DESC LIMIT 3"#,
            r#"4,6; 4,5; 3,3"#,
        ),
        (
            r#"SELECT room, ts FROM m ORDER BY room, ts LIMIT 3 OFFSET 2"#,
            r#"1,9; 2,2; 2,7"#,
        ),
        (
            r#"SELECT room, ts FROM m ORDER BY room, ts DESC LIMIT 4"#,
            r#"1,9; 1,4; 1,1; 2,7"#,
        ),
        (
            r#"SELECT room, ts FROM m WHERE who <> 'ann' ORDER BY room DESC, ts LIMIT 3"#,
            r#"4,5; 4,6; 2,2"#,
        ),
        (
            r#"SELECT ts FROM m WHERE who = 'ann' ORDER BY ts DESC LIMIT 2"#,
            r#"9; 7"#,
        ),
        (
            r#"SELECT body, room FROM m ORDER BY body, room, ts LIMIT 4"#,
            r#"NULL,1; NULL,2; 1,4; 3,1"#,
        ),
        (
            r#"SELECT body, room FROM m ORDER BY body DESC, room, ts LIMIT 4 OFFSET 1"#,
            r#"5,1; 5,2; 3,1; 3,4"#,
        ),
        (
            r#"SELECT a.room, a.ts, b.ts FROM m a JOIN m b ON b.room = a.room AND b.ts > a.ts ORDER BY a.room DESC, a.ts, b.ts LIMIT 3"#,
            r#"4,5,6; 2,2,7; 1,1,4"#,
        ),
        (
            r#"SELECT x.room, (SELECT ts FROM m WHERE m.room = x.room ORDER BY ts DESC LIMIT 1) FROM (SELECT 1 AS room UNION SELECT 4 UNION SELECT 9) x ORDER BY 1"#,
            r#"1,9; 4,6; 9,NULL"#,
        ),
    ];
    check(&setup, &cases, None);
}

/// An index has the lowest and highest values, also of the rows that `WHERE` selects.
#[test]
fn lowest_and_highest_values_match_sqlite() {
    let setup = [
        r#"CREATE TABLE m(room INT, ts INT, who TEXT, body, PRIMARY KEY(room, ts))"#,
        r#"CREATE INDEX m_who ON m(who, ts)"#,
        r#"CREATE INDEX m_body ON m(body)"#,
        r#"INSERT INTO m VALUES(1, 1, 'ann', 5), (1, 4, 'bob', NULL), (1, 9, 'ann', 3), (2, 2, 'cy', 5), (2, 7, 'ann', NULL), (3, 3, NULL, 8), (4, 5, 'bob', 1), (4, 6, 'cy', 3)"#,
    ];
    let cases = [
        (r#"SELECT max(ts) FROM m WHERE room = 1"#, r#"9"#),
        (
            r#"SELECT min(ts), who FROM m WHERE room = 1 AND ts > 1"#,
            r#"4,'bob'"#,
        ),
        (
            r#"SELECT max(ts), who, body FROM m WHERE room = 2"#,
            r#"7,'ann',NULL"#,
        ),
        (r#"SELECT max(ts) FROM m WHERE room = 9"#, r#"NULL"#),
        (
            r#"SELECT max(ts), who FROM m WHERE room = 9"#,
            r#"NULL,NULL"#,
        ),
        (
            r#"SELECT max(ts) FROM m WHERE who = 'ann' AND body IS NOT NULL"#,
            r#"9"#,
        ),
        (r#"SELECT min(body) FROM m"#, r#"1"#),
        (
            r#"SELECT max(body), room FROM m WHERE room < 3 AND ts > 2 AND body < 5"#,
            r#"3,1"#,
        ),
        (
            r#"SELECT min(body), count(*) FROM m WHERE room = 1"#,
            r#"3,3"#,
        ),
        (r#"SELECT max(who) FROM m WHERE body > 100"#, r#"NULL"#),
        (
            r#"SELECT max(ts) + 1 FROM m WHERE room = 1 HAVING max(ts) > 20"#,
            r#""#,
        ),
        (r#"SELECT max(room), max(ts) FROM m"#, r#"4,9"#),
        (r#"SELECT max(room) FROM m WHERE ts < 5"#, r#"3"#),
        (r#"SELECT count(*) FROM m WHERE room = 1"#, r#"3"#),
        (
            r#"SELECT count(*) FROM m WHERE room = 1 AND ts >= 4"#,
            r#"2"#,
        ),
        (r#"SELECT count(*) FROM m WHERE room > 1"#, r#"5"#),
        (r#"SELECT DISTINCT room FROM m"#, r#"1; 2; 3; 4"#),
        (
            r#"SELECT count(DISTINCT room), count(DISTINCT who) FROM m"#,
            r#"4,3"#,
        ),
        (
            r#"SELECT room, count(*) FROM m GROUP BY room"#,
            r#"1,3; 2,2; 3,1; 4,2"#,
        ),
    ];
    check(&setup, &cases, None);
}

/// As above, for a table without rowids.
#[test]
fn lowest_and_highest_keys_match_sqlite() {
    let setup = [
        r#"CREATE TABLE m(room INT, ts INT, who TEXT, body, PRIMARY KEY(room, ts)) WITHOUT ROWID"#,
        r#"CREATE INDEX m_who ON m(who, ts)"#,
        r#"CREATE INDEX m_body ON m(body)"#,
        r#"INSERT INTO m VALUES(1, 1, 'ann', 5), (1, 4, 'bob', NULL), (1, 9, 'ann', 3), (2, 2, 'cy', 5), (2, 7, 'ann', NULL), (3, 3, NULL, 8), (4, 5, 'bob', 1), (4, 6, 'cy', 3)"#,
    ];
    let cases = [
        (r#"SELECT max(ts) FROM m WHERE room = 1"#, r#"9"#),
        (
            r#"SELECT min(ts), who FROM m WHERE room = 1 AND ts > 1"#,
            r#"4,'bob'"#,
        ),
        (
            r#"SELECT max(ts), who, body FROM m WHERE room = 2"#,
            r#"7,'ann',NULL"#,
        ),
        (r#"SELECT max(ts) FROM m WHERE room = 9"#, r#"NULL"#),
        (
            r#"SELECT max(ts), who FROM m WHERE room = 9"#,
            r#"NULL,NULL"#,
        ),
        (
            r#"SELECT max(ts) FROM m WHERE who = 'ann' AND body IS NOT NULL"#,
            r#"9"#,
        ),
        (r#"SELECT min(body) FROM m"#, r#"1"#),
        (
            r#"SELECT max(body), room FROM m WHERE room < 3 AND ts > 2 AND body < 5"#,
            r#"3,1"#,
        ),
        (
            r#"SELECT min(body), count(*) FROM m WHERE room = 1"#,
            r#"3,3"#,
        ),
        (r#"SELECT max(who) FROM m WHERE body > 100"#, r#"NULL"#),
        (
            r#"SELECT max(ts) + 1 FROM m WHERE room = 1 HAVING max(ts) > 20"#,
            r#""#,
        ),
        (r#"SELECT max(room), max(ts) FROM m"#, r#"4,9"#),
        (r#"SELECT max(room) FROM m WHERE ts < 5"#, r#"3"#),
        (r#"SELECT count(*) FROM m WHERE room = 1"#, r#"3"#),
        (
            r#"SELECT count(*) FROM m WHERE room = 1 AND ts >= 4"#,
            r#"2"#,
        ),
        (r#"SELECT count(*) FROM m WHERE room > 1"#, r#"5"#),
        (r#"SELECT DISTINCT room FROM m"#, r#"1; 2; 3; 4"#),
        (
            r#"SELECT count(DISTINCT room), count(DISTINCT who) FROM m"#,
            r#"4,3"#,
        ),
        (
            r#"SELECT room, count(*) FROM m GROUP BY room"#,
            r#"1,3; 2,2; 3,1; 4,2"#,
        ),
    ];
    check(&setup, &cases, None);
}

/// A join with a `LIMIT` reads only as much as it needs, and still has the rows that come first
/// without one: pages do not overlap.
#[test]
fn joins_with_a_limit_stop_early() {
    let meter = Arc::new(BudgetMeter::new(ResourceLimits::default()));
    let mut conn = SqliteConnection::open_in_memory(ConnectionOptions {
        meter: Some(meter.clone()),
        ..ConnectionOptions::default()
    })
    .unwrap();
    for sql in [
        "CREATE TABLE p(id INTEGER PRIMARY KEY, uid INT, at INT, js TEXT)",
        "CREATE TABLE u(id INTEGER PRIMARY KEY, name TEXT, role TEXT)",
        "CREATE TABLE l(pid INT, uid INT, PRIMARY KEY(pid, uid)) WITHOUT ROWID",
        "CREATE INDEX p_uid ON p(uid)",
        "CREATE INDEX p_at ON p(at)",
        "INSERT INTO u WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 500) \
         SELECT i, 'user ' || i, CASE i % 4 WHEN 0 THEN 'admin' ELSE 'user' END FROM n",
        "INSERT INTO p WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 5000) \
         SELECT i, i * 7 % 500 + 1, i * 37 % 4999, CASE i WHEN 4000 THEN 'x' ELSE '{\"k\":1}' END FROM n",
        "INSERT INTO l SELECT id * 3 % 5000, id % 500 + 1 FROM p WHERE true ON CONFLICT DO NOTHING",
    ] {
        conn.execute(sql).unwrap();
    }
    for (sql, all) in [
        ("SELECT p.id, u.name FROM p JOIN u ON u.id = p.uid", 5000),
        ("SELECT * FROM p JOIN u ON u.id = p.uid WHERE u.role = 'admin'", 1250),
        ("SELECT p.id, upper(u.name) FROM p, u WHERE u.id = p.uid AND p.at > 100", 4898),
        ("SELECT p.id, l.uid, u.name FROM p LEFT JOIN l ON l.pid = p.id JOIN u ON u.id = p.uid", 5000),
        ("SELECT l.pid, p.at FROM l JOIN p ON p.id = l.pid", 4999),
        ("SELECT p.id, u.id FROM p JOIN u ON u.id = p.uid WHERE EXISTS (SELECT 1 FROM l WHERE l.pid = p.id)", 4999),
        ("SELECT * FROM (SELECT p.id, u.name FROM p JOIN u ON u.id = p.uid)", 5000),
        ("SELECT p.id FROM p JOIN u ON u.id = p.uid WHERE json_extract(p.js, '$.k') = 1 AND p.id < 4000", 3999),
    ] {
        let rows = conn.execute(sql).unwrap().rows;
        assert_eq!(rows.len(), all, "{sql}");
        for (limit, offset) in [(0, 0), (1, 0), (10, 0), (10, 10), (10, 95), (200, 3), (3, 4999)] {
            let before = meter.usage().steps;
            let page = conn.execute(&format!("{sql} LIMIT {limit} OFFSET {offset}"));
            let steps = meter.usage().steps - before;
            let expected: Vec<_> = rows.iter().skip(offset).take(limit).collect();
            let (page, expected) = (format!("{:?}", page.unwrap().rows), format!("{expected:?}"));
            assert_eq!(page, expected, "{sql} {limit} {offset}");
            if limit + offset <= 20 {
                assert!(steps < 3000, "{steps} steps for {sql} {limit} {offset}");
            }
        }
    }
    // Few rows match, if any: it is found out in time that a walk does not get far.
    for (sql, all) in [
        (
            "SELECT p.id FROM p JOIN u ON u.id = p.uid WHERE u.name = 'user 77' LIMIT 3",
            3,
        ),
        (
            "SELECT p.id FROM p JOIN u ON u.id = p.uid WHERE u.name = 'nobody' LIMIT 1",
            0,
        ),
        (
            "SELECT p.id FROM p JOIN u ON u.id = p.uid WHERE p.at > 4990 AND u.id > 9 LIMIT 100",
            8,
        ),
    ] {
        let before = meter.usage().steps;
        assert_eq!(conn.execute(sql).unwrap().rows.len(), all, "{sql}");
        let steps = meter.usage().steps - before;
        assert!(steps < 12_000, "{steps} steps for {sql}");
    }
    // A condition fails for a row that the whole join leaves out.
    conn.execute("CREATE TABLE none(id INTEGER PRIMARY KEY)")
        .unwrap();
    let sql =
        "SELECT 1 FROM p JOIN none ON none.id = p.id WHERE json_extract(p.js, '$.k') = 2 LIMIT 1";
    assert!(conn.execute(sql).unwrap().rows.is_empty());
}

/// A subquery has the same result for rows with the same values, but `1`, `1.0` and `'1'` are not the
/// same.
#[test]
fn subqueries_of_rows_with_the_same_values_match_sqlite() {
    let setup = [
        r#"CREATE TABLE o(id INTEGER PRIMARY KEY, k, n INT)"#,
        r#"INSERT INTO o VALUES(1, 1, 2), (2, 1.0, 2), (3, '1', 2), (4, x'31', 2), (5, 1, 2), (6, 1, 3), (7, NULL, 3), (8, NULL, 3), (9, 'a', 3), (10, 'A', 3), (11, 'a', 3), (12, 1.0, 2), (13, '1', 2), (14, x'31', 2), (15, 0.0, 1), (16, 0, 1), (17, 'a', 1), (18, NULL, 1)"#,
        r#"CREATE TABLE a(id INTEGER PRIMARY KEY, k, v INT, s TEXT COLLATE NOCASE)"#,
        r#"INSERT INTO a VALUES(1, 1, 1, 'a'), (2, '1', 2, 'b'), (3, x'31', 3, 'A'), (4, 'a', 1, 'b'), (5, 1.0, 2, 'c'), (6, NULL, 2, 'a'), (7, 0, 3, 'c'), (8, 'A', 1, NULL)"#,
    ];
    let cases = [
        (
            r#"SELECT id, (SELECT typeof(o.k) || count(*) FROM a WHERE a.k = o.k) FROM o ORDER BY id"#,
            r#"1,'integer2'; 2,'real2'; 3,'text1'; 4,'blob1'; 5,'integer2'; 6,'integer2'; 7,'null0'; 8,'null0'; 9,'text1'; 10,'text1'; 11,'text1'; 12,'real2'; 13,'text1'; 14,'blob1'; 15,'real1'; 16,'integer1'; 17,'text1'; 18,'null0'"#,
        ),
        (
            r#"SELECT id, (SELECT quote(o.k) FROM a WHERE a.v = o.n) FROM o ORDER BY id"#,
            r#"1,'1'; 2,'1.0'; 3,''1''; 4,'X'31''; 5,'1'; 6,'1'; 7,'NULL'; 8,'NULL'; 9,''a''; 10,''A''; 11,''a''; 12,'1.0'; 13,''1''; 14,'X'31''; 15,'0.0'; 16,'0'; 17,''a''; 18,'NULL'"#,
        ),
        (
            r#"SELECT id, (SELECT count(*) FROM a WHERE a.s = o.k), (SELECT max(a.id) FROM a WHERE a.k IS o.k) FROM o ORDER BY id"#,
            r#"1,0,5; 2,0,5; 3,0,2; 4,0,3; 5,0,5; 6,0,5; 7,0,6; 8,0,6; 9,3,4; 10,3,8; 11,3,4; 12,0,5; 13,0,2; 14,0,3; 15,0,7; 16,0,7; 17,3,4; 18,0,6"#,
        ),
        (
            r#"SELECT id FROM o WHERE EXISTS (SELECT 1 FROM a WHERE a.k = o.k AND a.v < o.n) ORDER BY id"#,
            r#"1; 2; 5; 6; 9; 10; 11; 12"#,
        ),
        (
            r#"SELECT id, (SELECT v FROM a WHERE a.v <= o.n GROUP BY v ORDER BY count(*) DESC, v LIMIT 1) FROM o ORDER BY id"#,
            r#"1,1; 2,1; 3,1; 4,1; 5,1; 6,1; 7,1; 8,1; 9,1; 10,1; 11,1; 12,1; 13,1; 14,1; 15,1; 16,1; 17,1; 18,1"#,
        ),
        (
            r#"SELECT id, (SELECT group_concat(y) FROM (SELECT a.id AS y FROM a WHERE a.k = o.k UNION SELECT -o.n ORDER BY 1)) FROM o ORDER BY id"#,
            r#"1,'-2,1,5'; 2,'-2,1,5'; 3,'-2,2'; 4,'-2,3'; 5,'-2,1,5'; 6,'-3,1,5'; 7,'-3'; 8,'-3'; 9,'-3,4'; 10,'-3,8'; 11,'-3,4'; 12,'-2,1,5'; 13,'-2,2'; 14,'-2,3'; 15,'-1,7'; 16,'-1,7'; 17,'-1,4'; 18,'-1'"#,
        ),
        (
            r#"SELECT id, (WITH w AS (SELECT a.id AS i FROM a WHERE a.k = o.k) SELECT sum(i) FROM w) FROM o ORDER BY id"#,
            r#"1,6; 2,6; 3,2; 4,3; 5,6; 6,6; 7,NULL; 8,NULL; 9,4; 10,8; 11,4; 12,6; 13,2; 14,3; 15,7; 16,7; 17,4; 18,NULL"#,
        ),
        (
            r#"SELECT id, (SELECT count(*) FROM a WHERE a.v = o.n AND a.id > (SELECT min(b.id) FROM a b WHERE b.k = o.k)) FROM o ORDER BY id"#,
            r#"1,3; 2,3; 3,2; 4,2; 5,3; 6,2; 7,0; 8,0; 9,1; 10,0; 11,1; 12,3; 13,2; 14,2; 15,1; 16,1; 17,1; 18,0"#,
        ),
        (
            r#"SELECT o.id, a.id FROM o, a WHERE a.id = (SELECT max(b.id) FROM a b WHERE b.v = a.v AND b.k = o.k) ORDER BY 1, 2"#,
            r#"1,1; 1,5; 2,1; 2,5; 3,2; 4,3; 5,1; 5,5; 6,1; 6,5; 9,4; 10,8; 11,4; 12,1; 12,5; 13,2; 14,3; 15,7; 16,7; 17,4"#,
        ),
        (
            r#"SELECT id FROM o ORDER BY (SELECT count(*) FROM a WHERE a.k = o.k) DESC, id LIMIT 9"#,
            r#"1; 2; 5; 6; 12; 3; 4; 9; 10"#,
        ),
        (
            r#"SELECT n, sum((SELECT count(*) FROM a WHERE a.k = o.k)) FROM o GROUP BY n ORDER BY n"#,
            r#"1,3; 2,12; 3,5"#,
        ),
        (
            r#"SELECT n, count(*), (SELECT count(*) FROM a WHERE a.v < o.n) FROM o GROUP BY n ORDER BY n"#,
            r#"1,4,0; 2,8,3; 3,6,6"#,
        ),
        (
            r#"SELECT json_group_array(j) FROM (SELECT (SELECT x.value FROM json_each('[1]') WHERE x.type <> 'null') AS j FROM o, json_each('[[1],"[1]"]') x WHERE o.id < 6)"#,
            r#"'["[1]","[1]","[1]","[1]","[1]","[1]","[1]","[1]","[1]","[1]"]'"#,
        ),
    ];
    check(&setup, &cases, None);
}

/// A subquery in a statement that changes its table: what it was for an earlier row may be out of
/// date.
#[test]
fn subqueries_forget_when_the_table_changes_like_sqlite() {
    let setup = [
        r#"CREATE TABLE o(id INTEGER PRIMARY KEY, k, n INT)"#,
        r#"INSERT INTO o VALUES(1, 1, 2), (2, 1.0, 2), (3, '1', 2), (4, x'31', 2), (5, 1, 2), (6, 1, 3), (7, NULL, 3), (8, NULL, 3), (9, 'a', 3), (10, 'A', 3), (11, 'a', 3), (12, 1.0, 2), (13, '1', 2), (14, x'31', 2), (15, 0.0, 1), (16, 0, 1), (17, 'a', 1), (18, NULL, 1)"#,
        r#"CREATE TABLE a(id INTEGER PRIMARY KEY, k, v INT, s TEXT COLLATE NOCASE)"#,
        r#"INSERT INTO a VALUES(1, 1, 1, 'a'), (2, '1', 2, 'b'), (3, x'31', 3, 'A'), (4, 'a', 1, 'b'), (5, 1.0, 2, 'c'), (6, NULL, 2, 'a'), (7, 0, 3, 'c'), (8, 'A', 1, NULL)"#,
    ];
    let cases = [
        (
            r#"UPDATE o SET n = (SELECT count(*) FROM o b WHERE b.n = o.n)"#,
            r#"-> 1,1,8; 2,1.0,7; 3,'1',6; 4,x[31],5; 5,1,4; 6,1,6; 7,NULL,5; 8,NULL,4; 9,'a',3; 10,'A',3; 11,'a',3; 12,1.0,3; 13,'1',2; 14,x[31],2; 15,0.0,4; 16,0,3; 17,'a',2; 18,NULL,1"#,
        ),
        (
            r#"UPDATE o SET n = (SELECT max(b.n) + 1 FROM o b WHERE b.k IS o.k)"#,
            r#"-> 1,1,4; 2,1.0,5; 3,'1',3; 4,x[31],3; 5,1,6; 6,1,7; 7,NULL,4; 8,NULL,5; 9,'a',4; 10,'A',4; 11,'a',5; 12,1.0,8; 13,'1',4; 14,x[31],4; 15,0.0,2; 16,0,3; 17,'a',6; 18,NULL,6"#,
        ),
        (
            r#"UPDATE o SET k = (SELECT group_concat(n) FROM (SELECT DISTINCT b.n FROM o b WHERE b.k = o.k ORDER BY 1)), n = n + 1"#,
            r#"-> 1,'2,3',3; 2,'2,3',3; 3,'2',3; 4,'2',3; 5,'2,3',3; 6,'2,3',4; 7,NULL,4; 8,NULL,4; 9,'1,3',4; 10,'3',4; 11,'1,3',4; 12,'2',3; 13,'2',3; 14,'2',3; 15,'1',2; 16,'1',2; 17,'1',2; 18,NULL,2"#,
        ),
        (
            r#"UPDATE o SET n = 7 WHERE EXISTS (SELECT 1 FROM o b WHERE b.n = o.n AND b.k = 'A')"#,
            r#"-> 1,1,2; 2,1.0,2; 3,'1',2; 4,x[31],2; 5,1,2; 6,1,7; 7,NULL,7; 8,NULL,7; 9,'a',7; 10,'A',7; 11,'a',7; 12,1.0,2; 13,'1',2; 14,x[31],2; 15,0.0,1; 16,0,1; 17,'a',1; 18,NULL,1"#,
        ),
        (
            r#"DELETE FROM o WHERE id > (SELECT min(b.id) FROM o b WHERE b.k IS o.k)"#,
            r#"-> 1,1,2; 3,'1',2; 4,x[31],2; 7,NULL,3; 9,'a',3; 10,'A',3; 15,0.0,1"#,
        ),
        (
            r#"INSERT INTO o SELECT id, k, n FROM o WHERE true ON CONFLICT(id) DO UPDATE SET n = (SELECT count(*) FROM o b WHERE b.n = excluded.n)"#,
            r#"-> 1,1,8; 2,1.0,7; 3,'1',6; 4,x[31],5; 5,1,4; 6,1,6; 7,NULL,5; 8,NULL,4; 9,'a',3; 10,'A',3; 11,'a',3; 12,1.0,3; 13,'1',2; 14,x[31],2; 15,0.0,4; 16,0,3; 17,'a',2; 18,NULL,1"#,
        ),
    ];
    check(
        &setup,
        &cases,
        Some(r#"SELECT id, k, n FROM o ORDER BY id"#),
    );
}

/// A subquery runs once for equal values of the columns it uses, unless it may give something else
/// each time.
#[test]
fn subqueries_run_once_for_equal_values() {
    let meter = Arc::new(BudgetMeter::new(ResourceLimits::default()));
    let mut conn = SqliteConnection::open_in_memory(ConnectionOptions {
        meter: Some(meter.clone()),
        ..ConnectionOptions::default()
    })
    .unwrap();
    for sql in [
        "CREATE TABLE u(id INTEGER PRIMARY KEY, org INT, name TEXT)",
        "CREATE TABLE p(id INTEGER PRIMARY KEY, uid INT, at INT)",
        "INSERT INTO u WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 1000) \
         SELECT i, i * 7 % 10, 'user ' || i FROM n",
        "INSERT INTO p SELECT id, id % 100, id * 37 % 501 FROM u WHERE id <= 500",
    ] {
        conn.execute(sql).unwrap();
    }
    let mut run = |sql: &str| {
        let before = meter.usage().steps;
        let rows = conn.execute(sql).unwrap().rows;
        (format!("{rows:?}"), meter.usage().steps - before)
    };
    for subquery in [
        "(SELECT count(*) FROM p WHERE p.uid = u.org)",
        "(SELECT max(at) FROM p WHERE p.uid = u.org)",
        "(SELECT at FROM p WHERE p.uid = u.org GROUP BY at ORDER BY count(*), at LIMIT 1)",
        "(SELECT count(*) FROM (SELECT at FROM p WHERE p.uid = u.org UNION SELECT u.org))",
        "EXISTS (SELECT 1 FROM p WHERE p.uid = u.org AND p.at > 490)",
    ] {
        let (rows, steps) = run(&format!("SELECT sum({subquery}) FROM u"));
        // Each run reads all 500 rows of `p`, of which 1000 would be 500,000 steps at least.
        assert!(steps < 60_000, "{steps} steps for {subquery}");
        let unknown = subquery.replace("u.org", "(u.org + u.id * 0)");
        assert_eq!(
            rows,
            run(&format!("SELECT sum({unknown}) FROM u")).0,
            "{subquery}"
        );
    }
    let sql =
        "SELECT count(DISTINCT (SELECT p.at + random() FROM p WHERE p.id = u.org + 1)) FROM u";
    assert_eq!(run(sql).0, "[[Int(1000)]]");
}

/// The operand of `AND` and `OR` without a subquery for each row comes first, and one that runs once
/// stays where it is.
#[test]
fn operands_with_subqueries_wait_like_in_sqlite() {
    let setup = [
        r#"CREATE TABLE d(id INTEGER PRIMARY KEY, j, n INT)"#,
        r#"INSERT INTO d VALUES(1, '{"a":1}', 1), (2, 'bad', 2), (3, x'00ff', NULL), (4, '{"a":3}', 1), (5, NULL, 2), (6, '{"a":1}', NULL), (7, 'bad', 1), (8, '{"a":2}', 2)"#,
        r#"CREATE TABLE ok(id INTEGER PRIMARY KEY, n INT)"#,
        r#"INSERT INTO ok VALUES(1, 1), (4, 1), (5, NULL), (6, 2), (8, 2)"#,
    ];
    let cases = [
        (
            r#"SELECT id FROM d WHERE (SELECT json_extract(d.j, '$.a') FROM ok WHERE ok.n = 1) > 0 AND d.id IN (1, 4, 8)"#,
            r#"1; 4; 8"#,
        ),
        (
            r#"SELECT id FROM d WHERE EXISTS (SELECT 1 FROM ok WHERE json_extract(d.j, '$.a') = ok.n) AND d.id NOT IN (2, 3, 7)"#,
            r#"1; 6; 8"#,
        ),
        (
            r#"SELECT id FROM d WHERE id IN (SELECT id FROM ok) AND json_extract(j, '$.a') > 0"#,
            r#"1; 4; 6; 8"#,
        ),
        (
            r#"SELECT id FROM d WHERE EXISTS (SELECT 1 FROM ok WHERE ok.id = d.id) AND json_extract(j, '$.a') > 0"#,
            r#"error: malformed JSON"#,
        ),
        (
            r#"SELECT id, (SELECT json_extract(d.j, '$.a') FROM ok LIMIT 1) = 1 AND id IN (1, 4) FROM d"#,
            r#"1,1; 2,0; 3,0; 4,0; 5,0; 6,0; 7,0; 8,0"#,
        ),
        (
            r#"SELECT id, (SELECT json_extract(d.j, '$.a') FROM ok LIMIT 1) = 1 OR id IN (2, 3, 7) FROM d"#,
            r#"1,1; 2,1; 3,1; 4,0; 5,NULL; 6,1; 7,1; 8,0"#,
        ),
        (
            r#"SELECT id, EXISTS (SELECT 1 FROM ok WHERE ok.id = d.id) AND n > 1, n > 1 AND EXISTS (SELECT 1 FROM ok WHERE ok.id = d.id) FROM d"#,
            r#"1,0,0; 2,0,0; 3,0,0; 4,0,0; 5,1,1; 6,NULL,NULL; 7,0,0; 8,1,1"#,
        ),
        (
            r#"SELECT id, EXISTS (SELECT 1 FROM ok WHERE ok.id = d.id) OR n > 1, (SELECT ok.n > 1 FROM ok WHERE ok.id = d.id) OR n > 1, (SELECT ok.n > 1 FROM ok WHERE ok.id = d.id) AND n > 1 FROM d"#,
            r#"1,1,0,0; 2,1,1,NULL; 3,NULL,NULL,NULL; 4,1,0,0; 5,1,1,NULL; 6,1,1,NULL; 7,0,NULL,0; 8,1,1,1"#,
        ),
        (
            r#"SELECT count(*) FROM d WHERE EXISTS (SELECT 1 FROM ok WHERE ok.id = d.id) AND (SELECT max(ok.n) FROM ok WHERE ok.n >= d.n) = 2 AND d.id > 1"#,
            r#"3"#,
        ),
        (
            r#"SELECT n, count(*) FROM d GROUP BY n HAVING EXISTS (SELECT 1 FROM ok WHERE ok.n = d.n) AND count(*) > 2"#,
            r#"1,3; 2,3"#,
        ),
        (
            r#"SELECT id FROM d WHERE NOT (EXISTS (SELECT 1 FROM ok WHERE ok.id = d.id) AND n = 1) AND id < 7"#,
            r#"2; 3; 5"#,
        ),
    ];
    check(&setup, &cases, None);
}

/// An aggregate belongs to the innermost query that has one of the columns in its arguments.
#[test]
fn aggregates_in_subqueries_belong_to_the_query_of_their_columns() {
    let setup = [
        r#"CREATE TABLE o(id INTEGER PRIMARY KEY, n INT, k TEXT COLLATE NOCASE, j TEXT)"#,
        r#"INSERT INTO o VALUES(1, 1, 'a', '[1]'), (2, 1, 'b', '[2]'), (3, 2, 'c', '{}'), (4, 2, NULL, NULL), (5, 2, 'e', '[3]'), (6, 3, 'f', '4')"#,
        r#"CREATE TABLE a(id INTEGER PRIMARY KEY, v INT, s TEXT)"#,
        r#"INSERT INTO a VALUES(1, 1, 'x'), (2, 2, 'y'), (3, 3, 'B'), (4, 5, NULL)"#,
    ];
    let cases = [
        (
            r#"SELECT n, (SELECT count(o.id)), (SELECT max(o.id) FROM a) FROM o GROUP BY n"#,
            r#"1,2,2; 2,3,5; 3,1,6"#,
        ),
        (r#"SELECT (SELECT max(o.n)) FROM o"#, r#"3"#),
        (r#"SELECT (SELECT sum(o.n) FROM a) FROM o"#, r#"11"#),
        (
            r#"SELECT (SELECT max(o.id)), (SELECT avg(o.id)) FROM o WHERE 0"#,
            r#"NULL,NULL"#,
        ),
        (
            r#"SELECT n, (SELECT count(*) FROM a WHERE a.v <= min(o.id)), (SELECT count(*) FROM a WHERE a.v <= count(o.id) + o.n), max(o.id) FROM o GROUP BY n"#,
            r#"1,1,3,2; 2,3,4,5; 3,4,3,6"#,
        ),
        (
            r#"SELECT n FROM o GROUP BY n HAVING (SELECT max(o.id) FROM a) > 2"#,
            r#"2; 3"#,
        ),
        (
            r#"SELECT n FROM o GROUP BY n ORDER BY (SELECT v FROM a WHERE a.v = 1 ORDER BY count(o.id)), (SELECT count(o.id) FROM a), n DESC"#,
            r#"3; 1; 2"#,
        ),
        (
            r#"SELECT n, (SELECT count(a.id) + count(o.id) FROM a), (SELECT sum(a.v + o.n) FROM a) FROM o GROUP BY n"#,
            r#"1,6,15; 2,7,19; 3,5,23"#,
        ),
        (
            r#"SELECT n, (SELECT (SELECT count(o.id) + a.v) FROM a WHERE a.id = o.n) FROM o GROUP BY n"#,
            r#"1,3; 2,5; 3,4"#,
        ),
        (
            r#"SELECT n, (SELECT max(q) FROM (SELECT sum(o.id) AS q FROM a)), (WITH w AS (SELECT min(o.id) AS q) SELECT q FROM w), (VALUES (max(o.id))) FROM o GROUP BY n"#,
            r#"1,3,1,2; 2,12,3,5; 3,6,6,6"#,
        ),
        (
            r#"SELECT n, (SELECT count(o.id) UNION SELECT 9 ORDER BY 1 DESC LIMIT 1), 4 IN (SELECT a.v + count(o.id) FROM a) FROM o GROUP BY n"#,
            r#"1,9,1; 2,9,1; 3,9,1"#,
        ),
        (
            r#"SELECT n, (SELECT count(DISTINCT o.k) FROM a), (SELECT count(o.id) FILTER (WHERE o.k > 'b') FROM a), (SELECT group_concat(o.k, '-' ORDER BY o.id DESC)) FROM o GROUP BY n"#,
            r#"1,2,0,'b-a'; 2,2,2,'e-c'; 3,1,1,'f'"#,
        ),
        (
            r#"SELECT n, (SELECT max(o.k) = 'B'), (SELECT count(*) FROM a WHERE a.s = max(o.k) GROUP BY a.v), (SELECT json_array(json_group_array(o.id))) FROM o GROUP BY n"#,
            r#"1,0,NULL,'[[1,2]]'; 2,0,NULL,'[[3,4,5]]'; 3,0,NULL,'[[6]]'"#,
        ),
        (
            r#"SELECT n, (SELECT count(*)), (SELECT max(1) FROM a), (SELECT count(k) FROM a), (SELECT count(v) FROM a) FROM o GROUP BY n"#,
            r#"1,1,1,2,4; 2,1,1,2,4; 3,1,1,1,4"#,
        ),
        (
            r#"SELECT n, sum((SELECT count(o.id))) OVER (ORDER BY n) FROM o GROUP BY n"#,
            r#"1,2; 2,5; 3,6"#,
        ),
        (
            r#"SELECT * FROM (SELECT n, row_number() OVER (ORDER BY (SELECT count(o.id)), n) AS i FROM o GROUP BY n) ORDER BY i"#,
            r#"3,1; 1,2; 2,3"#,
        ),
        (
            r#"SELECT v, (SELECT (SELECT max(o.id) + a.v) FROM o WHERE o.n = a.v) FROM a"#,
            r#"1,3; 2,7; 3,9; 5,NULL"#,
        ),
        (
            r#"SELECT v FROM a WHERE EXISTS (SELECT (SELECT count(o.id)) FROM o WHERE o.n = a.v AND 0)"#,
            r#"1; 2; 3; 5"#,
        ),
        (
            r#"SELECT * FROM (SELECT (SELECT max(o.id)) AS m FROM o) WHERE m > 5"#,
            r#"6"#,
        ),
        (
            r#"SELECT * FROM (SELECT (SELECT max(o.id)) AS m FROM o) WHERE m > 6"#,
            r#""#,
        ),
        (
            r#"SELECT n, (max(id), 1) = (SELECT max(o.id), 1) FROM o GROUP BY n"#,
            r#"1,1; 2,1; 3,1"#,
        ),
        (
            r#"SELECT n, (SELECT count(*) FROM a WHERE a.v < count(o.id)) FROM o GROUP BY n"#,
            r#"1,1; 2,2; 3,0"#,
        ),
        (
            r#"SELECT (SELECT s FROM a WHERE v = max(o.n)) FROM o"#,
            r#"error: misuse of aggregate function max()"#,
        ),
        (
            r#"SELECT n, (SELECT count(o.nope) FROM a) FROM o GROUP BY n"#,
            r#"error: no such column: o.nope"#,
        ),
    ];
    check(&setup, &cases, None);
}

/// Rows that fail a simple condition are left out before their values are read.
#[test]
fn simple_conditions_on_any_values_match_sqlite() {
    let setup = [
        r#"CREATE TABLE t(id INTEGER PRIMARY KEY, a INT, b TEXT, c REAL, d)"#,
        r#"INSERT INTO t VALUES(1, 5, 'x', 2.0, 'five'), (2, 'five', '10', 2.5, 5), (3, NULL, 'é', NULL, x'35'), (4, 5.5, NULL, -3, 5.0), (5, 70000, 'X', 1e300, NULL), (6, -5000000000, 'xy', 0, -1), (7, 9007199254740993, '', 7, 'x'), (8, 0, 9, 'word', 9)"#,
        r#"ALTER TABLE t ADD COLUMN e INT DEFAULT 4"#,
        r#"ALTER TABLE t ADD COLUMN f TEXT"#,
        r#"INSERT INTO t VALUES(9, 1, 'x', 1, 1, 6, 'f')"#,
    ];
    let cases = [
        (r#"SELECT id FROM t WHERE a = 5"#, r#"1"#),
        (r#"SELECT id FROM t WHERE a <> 5"#, r#"2; 4; 5; 6; 7; 8; 9"#),
        (r#"SELECT id FROM t WHERE a < 5"#, r#"6; 8; 9"#),
        (r#"SELECT id FROM t WHERE a >= 5"#, r#"1; 2; 4; 5; 7"#),
        (r#"SELECT id FROM t WHERE a = 9007199254740993"#, r#"7"#),
        (
            r#"SELECT id FROM t WHERE a > -5000000001 AND a < 70001"#,
            r#"1; 4; 5; 6; 8; 9"#,
        ),
        (
            r#"SELECT id FROM t WHERE a BETWEEN 0 AND 70000"#,
            r#"1; 4; 5; 8; 9"#,
        ),
        (
            r#"SELECT id FROM t WHERE a NOT BETWEEN 0 AND 70000"#,
            r#"2; 6; 7"#,
        ),
        (r#"SELECT id FROM t WHERE a = '5'"#, r#"1"#),
        (r#"SELECT id FROM t WHERE a IS NULL"#, r#"3"#),
        (
            r#"SELECT id FROM t WHERE a IS NOT NULL"#,
            r#"1; 2; 4; 5; 6; 7; 8; 9"#,
        ),
        (r#"SELECT id FROM t WHERE a IS 5"#, r#"1"#),
        (
            r#"SELECT id FROM t WHERE a IS NOT 5"#,
            r#"2; 3; 4; 5; 6; 7; 8; 9"#,
        ),
        (r#"SELECT id FROM t WHERE b = 'x'"#, r#"1; 9"#),
        (r#"SELECT id FROM t WHERE b > 'x'"#, r#"3; 6"#),
        (
            r#"SELECT id FROM t WHERE b <= 'x' AND b <> ''"#,
            r#"1; 2; 5; 8; 9"#,
        ),
        (r#"SELECT id FROM t WHERE b = 10"#, r#"2"#),
        (
            r#"SELECT id FROM t WHERE b = 'X' COLLATE NOCASE"#,
            r#"1; 5; 9"#,
        ),
        (
            r#"SELECT id FROM t WHERE b < x'00'"#,
            r#"1; 2; 3; 5; 6; 7; 8; 9"#,
        ),
        (
            r#"SELECT id FROM t WHERE b IS NOT NULL AND b >= 'y'"#,
            r#"3"#,
        ),
        (r#"SELECT id FROM t WHERE c = 2"#, r#"1"#),
        (r#"SELECT id FROM t WHERE c > 2"#, r#"2; 5; 7; 8"#),
        (r#"SELECT id FROM t WHERE c < 0 AND c > -4"#, r#"4"#),
        (
            r#"SELECT id FROM t WHERE c BETWEEN 1 AND 7"#,
            r#"1; 2; 7; 9"#,
        ),
        (r#"SELECT id FROM t WHERE c = 'word'"#, r#"8"#),
        (r#"SELECT id FROM t WHERE d = 5"#, r#"2; 4"#),
        (r#"SELECT id FROM t WHERE d = '5'"#, r#""#),
        (r#"SELECT id FROM t WHERE d = 'x'"#, r#"7"#),
        (r#"SELECT id FROM t WHERE d > 5"#, r#"1; 3; 7; 8"#),
        (r#"SELECT id FROM t WHERE d IS NULL"#, r#"5"#),
        (
            r#"SELECT id FROM t WHERE e = 4"#,
            r#"1; 2; 3; 4; 5; 6; 7; 8"#,
        ),
        (r#"SELECT id FROM t WHERE e > 4"#, r#"9"#),
        (
            r#"SELECT id FROM t WHERE e IS NOT NULL"#,
            r#"1; 2; 3; 4; 5; 6; 7; 8; 9"#,
        ),
        (
            r#"SELECT id FROM t WHERE f IS NULL"#,
            r#"1; 2; 3; 4; 5; 6; 7; 8"#,
        ),
        (r#"SELECT id FROM t WHERE f = 'f'"#, r#"9"#),
        (
            r#"SELECT id FROM t WHERE id > 3 AND a > 0"#,
            r#"4; 5; 7; 9"#,
        ),
        (r#"SELECT id FROM t WHERE id = 5 OR a = 5"#, r#"1; 5"#),
        (
            r#"SELECT id FROM t WHERE id BETWEEN 2 AND 6 AND d IS NOT NULL"#,
            r#"2; 3; 4; 6"#,
        ),
        (
            r#"SELECT id FROM t WHERE a > 0 AND id < 8 AND b = 'x'"#,
            r#"1"#,
        ),
        (
            r#"SELECT id FROM t WHERE id <> 4 AND length(b) = 1 AND a = 5"#,
            r#"1"#,
        ),
        (r#"SELECT count(*), sum(e) FROM t WHERE a = 5"#, r#"1,4"#),
        (r#"SELECT count(*), sum(e) FROM t WHERE a <> 5"#, r#"7,30"#),
        (r#"SELECT count(*), sum(e) FROM t WHERE a < 5"#, r#"3,14"#),
        (r#"SELECT count(*), sum(e) FROM t WHERE a >= 5"#, r#"5,20"#),
        (
            r#"SELECT count(*), sum(e) FROM t WHERE a = 9007199254740993"#,
            r#"1,4"#,
        ),
        (
            r#"SELECT count(*), sum(e) FROM t WHERE a > -5000000001 AND a < 70001"#,
            r#"6,26"#,
        ),
        (
            r#"SELECT count(*), sum(e) FROM t WHERE a BETWEEN 0 AND 70000"#,
            r#"5,22"#,
        ),
        (
            r#"SELECT count(*), sum(e) FROM t WHERE a NOT BETWEEN 0 AND 70000"#,
            r#"3,12"#,
        ),
        (r#"SELECT count(*), sum(e) FROM t WHERE a = '5'"#, r#"1,4"#),
        (
            r#"SELECT count(*), sum(e) FROM t WHERE a IS NULL"#,
            r#"1,4"#,
        ),
        (
            r#"SELECT count(*), sum(e) FROM t WHERE a IS NOT NULL"#,
            r#"8,34"#,
        ),
        (r#"SELECT count(*), sum(e) FROM t WHERE a IS 5"#, r#"1,4"#),
    ];
    check(&setup, &cases, None);
}

/// Many rows for each key of an index, and lookups of several keys at once.
#[test]
fn indexes_with_many_rows_for_each_key_match_sqlite() {
    let setup = [
        r#"CREATE TABLE t(id INTEGER PRIMARY KEY, a TEXT, b INT, c REAL, d)"#,
        r#"CREATE INDEX t_ab ON t(a, b)"#,
        r#"CREATE INDEX t_cb ON t(c DESC, b)"#,
        r#"CREATE INDEX t_dba ON t(d, b, a)"#,
        r#"INSERT INTO t WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 3000) SELECT (i * 7919) % 3001, CASE i % 5 WHEN 4 THEN NULL ELSE char(65 + i % 5) END, i % 6, (i % 4) / 2.0, CASE i % 7 WHEN 0 THEN 1 WHEN 1 THEN 1.0 WHEN 2 THEN '1' WHEN 3 THEN x'31' WHEN 4 THEN NULL ELSE i % 7 END FROM n"#,
        r#"CREATE TABLE s(k INTEGER PRIMARY KEY, x TEXT, y INT)"#,
        r#"INSERT INTO s VALUES(1,'A',1),(2,'A',3),(3,'C',5),(4,'c',5),(5,NULL,2),(6,'B',NULL)"#,
    ];
    let cases = [
        (
            r#"SELECT DISTINCT a FROM t ORDER BY a"#,
            r#"NULL; 'A'; 'B'; 'C'; 'D'"#,
        ),
        (
            r#"SELECT count(*), sum(c) FROM (SELECT DISTINCT c FROM t)"#,
            r#"4,3.0"#,
        ),
        (r#"SELECT count(*) FROM (SELECT DISTINCT d FROM t)"#, r#"6"#),
        (
            r#"SELECT DISTINCT a, a FROM t ORDER BY 1 DESC"#,
            r#"'D','D'; 'C','C'; 'B','B'; 'A','A'; NULL,NULL"#,
        ),
        (
            r#"SELECT a, count(*) FROM t GROUP BY a ORDER BY a"#,
            r#"NULL,600; 'A',600; 'B',600; 'C',600; 'D',600"#,
        ),
        (
            r#"SELECT c, count(*) FROM t GROUP BY c ORDER BY c"#,
            r#"0.0,750; 0.5,750; 1.0,750; 1.5,750"#,
        ),
        (
            r#"SELECT count(DISTINCT a), count(DISTINCT c), count(DISTINCT d) FROM t"#,
            r#"4,4,5"#,
        ),
        (
            r#"SELECT count(*), sum(id) FROM t WHERE (a, b) IN (VALUES ('A', 3), ('C', 5), ('A', 3))"#,
            r#"200,302737"#,
        ),
        (
            r#"SELECT count(*), sum(id), min(d) FROM t WHERE (a, b) IN (VALUES ('B', 2), ('D', 0), ('Z', 1), (NULL, 1))"#,
            r#"200,301370,1.0"#,
        ),
        (
            r#"SELECT count(*), sum(id) FROM t WHERE (a, b) NOT IN (VALUES ('A', 3), ('C', 5))"#,
            r#"2600,3895209"#,
        ),
        (
            r#"SELECT count(*), sum(id) FROM t WHERE (a, b) NOT IN (VALUES ('A', 3), (NULL, 5))"#,
            r#"2300,3442329"#,
        ),
        (
            r#"SELECT count(*), sum(id) FROM t WHERE (b, a) IN (SELECT y, x FROM s)"#,
            r#"300,449329"#,
        ),
        (
            r#"SELECT count(*), sum(id) FROM t WHERE (a COLLATE NOCASE, b) IN (SELECT x, y FROM s)"#,
            r#"300,449329"#,
        ),
        (
            r#"SELECT count(*), sum(id) FROM t WHERE (a, b) IN (SELECT x, y FROM s) AND id % 3 = 1"#,
            r#"99,147819"#,
        ),
        (
            r#"SELECT count(*), sum(id) FROM t WHERE (a, b) IN (SELECT x, y FROM s WHERE k > 100)"#,
            r#"0,NULL"#,
        ),
        (
            r#"SELECT count(*), sum(id) FROM t WHERE (d, b) IN (VALUES (1, 1), ('1', 2), (1.0, 3), (x'31', 4))"#,
            r#"431,641403"#,
        ),
        (
            r#"SELECT count(*), sum(id) FROM t WHERE (id, b) IN (VALUES (5, 1), (7, 3), (9, 9))"#,
            r#"0,NULL"#,
        ),
        (
            r#"SELECT count(*), sum(id) FROM t WHERE d IN (1, 5, 1.0, '1')"#,
            r#"1714,2571619"#,
        ),
        (
            r#"SELECT count(*), sum(id) FROM t WHERE c IN (0.5, 1, 1.0)"#,
            r#"1500,2244206"#,
        ),
        (
            r#"SELECT id, a, b, c, typeof(d) FROM t WHERE (a, b) IN (VALUES ('B', 2), ('A', 0)) AND id < 200 ORDER BY id"#,
            r#"19,'B',2,1.0,'integer'; 23,'B',2,0.0,'real'; 51,'A',0,1.0,'integer'; 74,'B',2,1.0,'real'; 78,'B',2,0.0,'blob'; 102,'A',0,0.0,'integer'; 106,'A',0,1.0,'text'; 129,'B',2,1.0,'blob'; 133,'B',2,0.0,'integer'; 157,'A',0,0.0,'text'; 161,'A',0,1.0,'null'; 184,'B',2,1.0,'integer'; 188,'B',2,0.0,'integer'"#,
        ),
        (
            r#"SELECT s.k, count(*), sum(t.id) FROM s JOIN t ON t.a = s.x AND t.b = s.y GROUP BY s.k"#,
            r#"1,100,146592; 2,100,153233; 3,100,149504"#,
        ),
        (
            r#"SELECT count(*), sum(t.id * s.k) FROM t JOIN s ON t.a = s.x"#,
            r#"2400,10796247"#,
        ),
    ];
    check(&setup, &cases, None);
}

/// The first rows by a column with many equal values, and then by the rowid.
#[test]
fn top_rows_with_ties_by_rowid_match_sqlite() {
    let setup = [
        r#"CREATE TABLE t(id INTEGER PRIMARY KEY, a INT, b TEXT, c INT)"#,
        r#"CREATE INDEX t_b ON t(b)"#,
        r#"CREATE INDEX t_c ON t(c DESC)"#,
        r#"INSERT INTO t WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 400) SELECT (i * 263) % 401 - 20, CASE WHEN i % 9 THEN i * 31 % 7 END, CASE WHEN i % 11 THEN char(65 + i * 17 % 6) END, i * 13 % 5 FROM n"#,
    ];
    let cases = [
        (
            r#"SELECT id, a FROM t ORDER BY a, id LIMIT 9"#,
            r#"-15,NULL; -9,NULL; 2,NULL; 13,NULL; 24,NULL; 30,NULL; 41,NULL; 52,NULL; 63,NULL"#,
        ),
        (
            r#"SELECT id, a FROM t ORDER BY a DESC, id LIMIT 7 OFFSET 60"#,
            r#"68,5; 85,5; 86,5; 103,5; 104,5; 121,5; 122,5"#,
        ),
        (
            r#"SELECT id, a FROM t ORDER BY a, id ASC LIMIT 9"#,
            r#"-15,NULL; -9,NULL; 2,NULL; 13,NULL; 24,NULL; 30,NULL; 41,NULL; 52,NULL; 63,NULL"#,
        ),
        (
            r#"SELECT id, a FROM t ORDER BY a DESC, id ASC LIMIT 7 OFFSET 60"#,
            r#"68,5; 85,5; 86,5; 103,5; 104,5; 121,5; 122,5"#,
        ),
        (
            r#"SELECT id, a FROM t ORDER BY a, rowid LIMIT 9"#,
            r#"-15,NULL; -9,NULL; 2,NULL; 13,NULL; 24,NULL; 30,NULL; 41,NULL; 52,NULL; 63,NULL"#,
        ),
        (
            r#"SELECT id, a FROM t ORDER BY a DESC, rowid LIMIT 7 OFFSET 60"#,
            r#"68,5; 85,5; 86,5; 103,5; 104,5; 121,5; 122,5"#,
        ),
        (
            r#"SELECT id, a FROM t ORDER BY a, id DESC LIMIT 9"#,
            r#"375,NULL; 364,NULL; 353,NULL; 347,NULL; 342,NULL; 336,NULL; 325,NULL; 314,NULL; 308,NULL"#,
        ),
        (
            r#"SELECT id, a FROM t ORDER BY a DESC, id DESC LIMIT 7 OFFSET 60"#,
            r#"305,5; 304,5; 287,5; 285,5; 268,5; 267,5; 250,5"#,
        ),
        (
            r#"SELECT id, a FROM t ORDER BY a, id, b LIMIT 9"#,
            r#"-15,NULL; -9,NULL; 2,NULL; 13,NULL; 24,NULL; 30,NULL; 41,NULL; 52,NULL; 63,NULL"#,
        ),
        (
            r#"SELECT id, a FROM t ORDER BY a DESC, id, b LIMIT 7 OFFSET 60"#,
            r#"68,5; 85,5; 86,5; 103,5; 104,5; 121,5; 122,5"#,
        ),
        (
            r#"SELECT id, a FROM t ORDER BY a, c, id LIMIT 9"#,
            r#"-9,NULL; 2,NULL; 13,NULL; 24,NULL; 186,NULL; 197,NULL; 208,NULL; 219,NULL; 69,NULL"#,
        ),
        (
            r#"SELECT id, a FROM t ORDER BY a DESC, c, id LIMIT 7 OFFSET 60"#,
            r#"196,5; 214,5; 232,5; 250,5; 268,5; 304,5; 322,5"#,
        ),
        (
            r#"SELECT id, a FROM t ORDER BY a, id COLLATE NOCASE LIMIT 9"#,
            r#"-15,NULL; -9,NULL; 2,NULL; 13,NULL; 24,NULL; 30,NULL; 41,NULL; 52,NULL; 63,NULL"#,
        ),
        (
            r#"SELECT id, a FROM t ORDER BY a DESC, id COLLATE NOCASE LIMIT 7 OFFSET 60"#,
            r#"68,5; 85,5; 86,5; 103,5; 104,5; 121,5; 122,5"#,
        ),
        (
            r#"SELECT id, b FROM t ORDER BY b, id LIMIT 9"#,
            r#"-19,NULL; -18,NULL; 9,NULL; 10,NULL; 11,NULL; 38,NULL; 39,NULL; 66,NULL; 67,NULL"#,
        ),
        (
            r#"SELECT id, b FROM t ORDER BY b DESC, id LIMIT 7 OFFSET 60"#,
            r#"380,'F'; -14,'E'; -7,'E'; -3,'E'; 1,'E'; 8,'E'; 12,'E'"#,
        ),
        (
            r#"SELECT id, b FROM t ORDER BY b, _rowid_ LIMIT 9"#,
            r#"-19,NULL; -18,NULL; 9,NULL; 10,NULL; 11,NULL; 38,NULL; 39,NULL; 66,NULL; 67,NULL"#,
        ),
        (
            r#"SELECT id, b FROM t ORDER BY b DESC, _rowid_ LIMIT 7 OFFSET 60"#,
            r#"380,'F'; -14,'E'; -7,'E'; -3,'E'; 1,'E'; 8,'E'; 12,'E'"#,
        ),
        (
            r#"SELECT id, b FROM t ORDER BY b, id DESC LIMIT 9"#,
            r#"354,NULL; 353,NULL; 326,NULL; 325,NULL; 324,NULL; 297,NULL; 296,NULL; 269,NULL; 268,NULL"#,
        ),
        (
            r#"SELECT id, b FROM t ORDER BY b DESC, id DESC LIMIT 7 OFFSET 60"#,
            r#"-17,'F'; 376,'E'; 372,'E'; 361,'E'; 357,'E'; 350,'E'; 346,'E'"#,
        ),
        (
            r#"SELECT id, c FROM t ORDER BY c, id LIMIT 9"#,
            r#"-16,0; -9,0; -5,0; 2,0; 6,0; 9,0; 13,0; 20,0; 24,0"#,
        ),
        (
            r#"SELECT id, c FROM t ORDER BY c DESC, id LIMIT 7 OFFSET 60"#,
            r#"285,4; 289,4; 296,4; 300,4; 303,4; 307,4; 314,4"#,
        ),
        (
            r#"SELECT id, c FROM t ORDER BY c, id DESC LIMIT 9"#,
            r#"378,0; 374,0; 367,0; 363,0; 360,0; 356,0; 349,0; 345,0; 338,0"#,
        ),
        (
            r#"SELECT id, c FROM t ORDER BY c DESC, id DESC LIMIT 7 OFFSET 60"#,
            r#"76,4; 72,4; 65,4; 61,4; 58,4; 54,4; 47,4"#,
        ),
        (
            r#"SELECT id, a FROM t ORDER BY a NULLS LAST, id LIMIT 5 OFFSET 350"#,
            r#"343,6; 344,6; 361,6; 362,6; 379,6"#,
        ),
        (
            r#"SELECT id, a FROM t ORDER BY a DESC NULLS FIRST, id LIMIT 5 OFFSET 40"#,
            r#"347,NULL; 353,NULL; 364,NULL; 375,NULL; -4,6"#,
        ),
        (
            r#"SELECT id, b FROM t WHERE c = 2 ORDER BY b, id LIMIT 6 OFFSET 5"#,
            r#"324,NULL; 353,NULL; 17,'A'; 28,'A'; 50,'A'; 147,'A'"#,
        ),
        (
            r#"SELECT x.id, a FROM t AS x ORDER BY a, x.id LIMIT 6 OFFSET 50"#,
            r#"19,0; 35,0; 36,0; 37,0; 53,0; 54,0"#,
        ),
        (
            r#"SELECT -id AS id, a FROM t ORDER BY a, id LIMIT 6"#,
            r#"-375,NULL; -364,NULL; -353,NULL; -347,NULL; -342,NULL; -336,NULL"#,
        ),
    ];
    check(&setup, &cases, None);
}

/// Updates of many rows, page by page: with other sizes than before, rows on overflow pages, rows
/// without the column that was added, indexes and errors.
#[test]
fn updates_of_many_rows_match_sqlite() {
    let setup = [
        r#"PRAGMA page_size = 512"#,
        r#"CREATE TABLE t(id INTEGER PRIMARY KEY, a INT, b TEXT, c REAL NOT NULL, d)"#,
        r#"CREATE INDEX t_a ON t(a)"#,
        r#"CREATE INDEX t_bd ON t(b, d DESC)"#,
        r#"INSERT INTO t WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 400) SELECT i * 3, CASE WHEN i % 10 THEN i % 130 - 3 END, CASE i % 40 WHEN 0 THEN printf('%900d', i) WHEN 1 THEN NULL ELSE substr('abcdefghij', i % 9) END, i % 4 * 0.5, CASE i % 5 WHEN 0 THEN x'6162' WHEN 1 THEN 126 + i % 3 ELSE 'd' || i END FROM n"#,
        r#"ALTER TABLE t ADD COLUMN e INT DEFAULT 5"#,
        r#"INSERT INTO t VALUES(2, 1, 'two', 2, 2, 2), (2000, NULL, '', -1, NULL, NULL)"#,
    ];
    let cases = [
        (
            r#"UPDATE t SET a = a + 1"#,
            r#"-> 402,22142,2002,301.0,11624,1295,401,'63'bcdefghi0.5X'6162'5,95'ghij'0.5'd97'5,30'abcdefgh1.0'd162'5,62'efghij'1.0'd194'5,127'ghij'1.5'd259'5,29'cdefghij1.51265,94'efghij'0.01285,126'abcdefgh0.0'd388'5','34022120.0','223defghij'"#,
        ),
        (
            r#"UPDATE t SET a = a + 1 WHERE a IS NOT NULL"#,
            r#"-> 402,22142,2002,301.0,11624,1295,401,'63'bcdefghi0.5X'6162'5,95'ghij'0.5'd97'5,30'abcdefgh1.0'd162'5,62'efghij'1.0'd194'5,127'ghij'1.5'd259'5,29'cdefghij1.51265,94'efghij'0.01285,126'abcdefgh0.0'd388'5','34022120.0','223defghij'"#,
        ),
        (
            r#"UPDATE t SET e = e + 1"#,
            r#"-> 402,21781,2403,301.0,11624,1295,401,'62'bcdefghi0.5X'6162'6,94'ghij'0.5'd97'6,29'abcdefgh1.0'd162'6,61'efghij'1.0'd194'6,126'ghij'1.5'd259'6,28'cdefghij1.51266,93'efghij'0.01286,125'abcdefgh0.0'd388'6','33621768.0','223defghij'"#,
        ),
        (
            r#"UPDATE t SET e = 250 WHERE id BETWEEN 500 AND 700"#,
            r#"-> 402,21781,18417,301.0,11624,1295,401,'62'bcdefghi0.5X'6162'5,94'ghij'0.5'd97'5,29'abcdefgh1.0'd162'5,61'efghij'1.0'd194'250,126'ghij'1.5'd259'5,28'cdefghij1.51265,93'efghij'0.01285,125'abcdefgh0.0'd388'5','33621768.0','223defghij'"#,
        ),
        (
            r#"UPDATE t SET e = id, a = 0 WHERE id > 1100"#,
            r#"-> 402,19342,42949,301.0,11624,1295,401,'62'bcdefghi0.5X'6162'5,94'ghij'0.5'd97'5,29'abcdefgh1.0'd162'5,61'efghij'1.0'd194'5,126'ghij'1.5'd259'5,28'cdefghij1.51265,93'efghij'0.01285,0'abcdefgh0.0'd388'1164','31219332.0','223defghij'"#,
        ),
        (
            r#"UPDATE t SET c = c * 2 WHERE id < 300 AND b > 'c'"#,
            r#"-> 402,21781,2002,351.0,11624,1295,401,'62'bcdefghi0.5X'6162'5,94'ghij'1.0'd97'5,29'abcdefgh1.0'd162'5,61'efghij'1.0'd194'5,126'ghij'1.5'd259'5,28'cdefghij1.51265,93'efghij'0.01285,125'abcdefgh0.0'd388'5','33621768.0','223defghij'"#,
        ),
        (
            r#"UPDATE t SET c = 3 WHERE rowid IN (3, 9, 10, 1200, 2000)"#,
            r#"-> 402,21781,2002,312.0,11624,1295,401,'62'bcdefghi0.5X'6162'5,94'ghij'0.5'd97'5,29'abcdefgh1.0'd162'5,61'efghij'1.0'd194'5,126'ghij'1.5'd259'5,28'cdefghij1.51265,93'efghij'0.01285,125'abcdefgh0.0'd388'5','33621768.0','223defghij'"#,
        ),
        (
            r#"UPDATE t SET b = b || b || b WHERE length(b) < 100"#,
            r#"-> 402,21781,2002,301.0,16872,1295,401,'62'bcdefghi0.5X'6162'5,94'ghijghij0.5'd97'5,29'abcdefgh1.0'd162'5,61'efghijef1.0'd194'5,126'ghijghij1.5'd259'5,28'cdefghij1.51265,93'efghijef0.01285,125'abcdefgh0.0'd388'5','33621768.0','223defghijdefghijdefghij'"#,
        ),
        (
            r#"UPDATE t SET b = upper(b), d = b WHERE a BETWEEN 5 AND 60"#,
            r#"-> 402,21781,2002,301.0,11624,1798,397,'62'bcdefghi0.5X'6162'5,94'ghij'0.5'd97'5,29'ABCDEFGH1.0'abcdefgh5,61'efghij'1.0'd194'5,126'ghij'1.5'd259'5,28'CDEFGHIJ1.5'cdefghij5,93'efghij'0.01285,125'abcdefgh0.0'd388'5','33621768.0','288defghij'"#,
        ),
        (
            r#"UPDATE t SET (d, a) = (a, length(d))"#,
            r#"-> 402,1295,2002,301.0,11624,762,361,'2'bcdefghi0.5625,3'ghij'0.5945,4'abcdefgh1.0295,4'efghij'1.0615,4'ghij'1.51265,3'cdefghij1.5285,3'efghij'0.0935,4'abcdefgh0.01255','180720.0','223defghij'"#,
        ),
        (
            r#"UPDATE t SET d = printf('%700d', id) WHERE id % 7 = 0"#,
            r#"-> 402,21781,2002,301.0,11624,41010,401,'62'bcdefghi0.5X'6162'5,94'ghij'0.5'd97'5,29'abcdefgh1.0'd162'5,61'efghij'1.0'd194'5,126'ghij'1.5'        5,28'cdefghij1.51265,93'efghij'0.01285,125'abcdefgh0.0'd388'5','33621768.0','223defghij'"#,
        ),
        (
            r#"UPDATE t SET b = NULL, d = NULL, a = NULL, e = NULL"#,
            r#"-> 402,NULL,NULL,301.0,NULL,NULL,0,'NULLNULL0.5NULLNULL,NULLNULL0.5NULLNULL,NULLNULL1.0NULLNULL,NULLNULL1.0NULLNULL,NULLNULL1.5NULLNULL,NULLNULL1.5NULLNULL,NULLNULL0.0NULLNULL,NULLNULL0.0NULLNULL','00.0',NULL"#,
        ),
        (
            r#"UPDATE t SET c = NULL WHERE id = 600 OR id = 603"#,
            r#"error: NOT NULL constraint failed: t.c -> 402,21781,2002,301.0,11624,1295,401,'62'bcdefghi0.5X'6162'5,94'ghij'0.5'd97'5,29'abcdefgh1.0'd162'5,61'efghij'1.0'd194'5,126'ghij'1.5'd259'5,28'cdefghij1.51265,93'efghij'0.01285,125'abcdefgh0.0'd388'5','33621768.0','223defghij'"#,
        ),
        (
            r#"UPDATE t SET c = nullif(c, 1.5) WHERE id > 100"#,
            r#"error: NOT NULL constraint failed: t.c -> 402,21781,2002,301.0,11624,1295,401,'62'bcdefghi0.5X'6162'5,94'ghij'0.5'd97'5,29'abcdefgh1.0'd162'5,61'efghij'1.0'd194'5,126'ghij'1.5'd259'5,28'cdefghij1.51265,93'efghij'0.01285,125'abcdefgh0.0'd388'5','33621768.0','223defghij'"#,
        ),
        (
            r#"UPDATE t SET a = a * 1000000000000 WHERE a > 90"#,
            r#"-> 402,10755000000011026,2002,301.0,11624,1295,401,'62'bcdefghi0.5X'6162'5,94000000000000'ghij'0.5'd97'5,29'abcdefgh1.0'd162'5,61'efghij'1.0'd194'5,126000000000000'ghij'1.5'd259'5,28'cdefghij1.51265,93000000000000'efghij'0.01285,125000000000000'abcdefgh0.0'd388'5','33610755000000011012.0','223defghij'"#,
        ),
        (
            r#"UPDATE t SET a = a WHERE nosuch = 1"#,
            r#"error: no such column: nosuch -> 402,21781,2002,301.0,11624,1295,401,'62'bcdefghi0.5X'6162'5,94'ghij'0.5'd97'5,29'abcdefgh1.0'd162'5,61'efghij'1.0'd194'5,126'ghij'1.5'd259'5,28'cdefghij1.51265,93'efghij'0.01285,125'abcdefgh0.0'd388'5','33621768.0','223defghij'"#,
        ),
        (
            r#"UPDATE t SET a = nosuch WHERE id < 0"#,
            r#"error: no such column: nosuch -> 402,21781,2002,301.0,11624,1295,401,'62'bcdefghi0.5X'6162'5,94'ghij'0.5'd97'5,29'abcdefgh1.0'd162'5,61'efghij'1.0'd194'5,126'ghij'1.5'd259'5,28'cdefghij1.51265,93'efghij'0.01285,125'abcdefgh0.0'd388'5','33621768.0','223defghij'"#,
        ),
        (
            r#"UPDATE t SET a = 7 WHERE a = 7 OR b = 'fghij'"#,
            r#"-> 402,19715,2002,301.0,11624,1295,401,'62'bcdefghi0.5X'6162'5,94'ghij'0.5'd97'5,29'abcdefgh1.0'd162'5,61'efghij'1.0'd194'5,126'ghij'1.5'd259'5,28'cdefghij1.51265,93'efghij'0.01285,125'abcdefgh0.0'd388'5','34219704.0','223defghij'"#,
        ),
        (
            r#"UPDATE t SET a = '12', c = '1.50', d = '12', e = 'x' WHERE id < 60"#,
            r#"-> 402,21894,1905.0,314.0,11624,1286,401,'62'bcdefghi0.5X'6162'5,94'ghij'0.5'd97'5,29'abcdefgh1.0'd162'5,61'efghij'1.0'd194'5,126'ghij'1.5'd259'5,28'cdefghij1.51265,93'efghij'0.01285,125'abcdefgh0.0'd388'5','34421885.0','223defghij'"#,
        ),
    ];
    check(
        &setup,
        &cases,
        Some(
            r#"SELECT count(*), sum(a), sum(e), sum(c), sum(length(b)), sum(length(d)), count(d), group_concat(CASE WHEN id % 97 < 2 THEN quote(a) || substr(quote(b), 1, 9) || c || substr(quote(d), 1, 9) || quote(e) END), (SELECT count(*) || total(a) FROM t INDEXED BY t_a WHERE a > 3), (SELECT count(*) || max(b) FROM t INDEXED BY t_bd WHERE b < 'e') FROM t"#,
        ),
    );
}

/// INSERTs of many rows, which are added page by page: with and without conflicts, in several
/// orders, to empty and other tables, with sizes that need new pages.
#[test]
fn inserts_of_many_rows_match_sqlite() {
    let setup = [
        r#"PRAGMA page_size = 512"#,
        r#"CREATE TABLE s(i INTEGER PRIMARY KEY, a, b, c)"#,
        r#"INSERT INTO s WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 300) SELECT i, i * 7919 % 301, substr('abcdefghij', i % 9) || (i % 13), CASE i % 11 WHEN 0 THEN NULL WHEN 1 THEN i / 2.0 WHEN 2 THEN '' || i ELSE i END FROM n"#,
        r#"CREATE TABLE t(id INTEGER PRIMARY KEY, a INT, b TEXT NOT NULL, c REAL, d DEFAULT 'dd')"#,
        r#"CREATE UNIQUE INDEX t_a ON t(a)"#,
        r#"CREATE INDEX t_bc ON t(b COLLATE NOCASE, c DESC)"#,
        r#"CREATE INDEX t_b ON t(b)"#,
        r#"INSERT INTO t(id, a, b, c) VALUES(10, 1000, 'zz', 1), (500, 150000, 'C', 2), (501, NULL, 'c', 2)"#,
        r#"CREATE TABLE u(a INTEGER NOT NULL, b)"#,
        r#"CREATE UNIQUE INDEX u_a ON u(a)"#,
        r#"CREATE TABLE v(id INTEGER PRIMARY KEY AUTOINCREMENT, a, b)"#,
        r#"CREATE INDEX v_a ON v(a)"#,
    ];
    let cases = [
        (
            r#"INSERT INTO t(a, b, c) SELECT a, b, c FROM s"#,
            r#"-> 303,801,196150,38904.0,2446,'582:8'abcdefgh81.0,583:101'abcdefgh82.0,679:300'ghij9'178.0,680:92'hij10'179.0,776:291'efghij2'NULL,777:83'fghij3'138.0','272195685.0',NULL,'170defghij9','00.0','00.0',NULL"#,
        ),
        (
            r#"INSERT INTO t(a, b, c) SELECT a * 1000, b, c FROM s ORDER BY i"#,
            r#"error: UNIQUE constraint failed: t.a -> 3,501,151000,5.0,4,NULL,'2151000.0',NULL,'2c','00.0','00.0',NULL"#,
        ),
        (
            r#"INSERT INTO t(a, b, c) SELECT a, b, c FROM s ORDER BY a DESC"#,
            r#"-> 303,801,196150,38904.0,2446,'582:220'abcdefgh271.0,583:219'defghij5148.0,679:123'ghij1'79.0,680:122'efghij10257.0,776:26'hij6'94.0,777:25'bcdefghi65.0','272195685.0',NULL,'170defghij9','00.0','00.0',NULL"#,
        ),
        (
            r#"INSERT INTO t(a, b, c) SELECT a, b, c FROM s WHERE i BETWEEN 50 AND 250 AND c IS NOT NULL"#,
            r#"-> 186,684,177961,26136.5,1484,'582:192'cdefghij138.0,583:285'defghij9139.0,679:210'bcdefghi245.0,680:2'cdefghij246.0','164177640.0',NULL,'102defghij9','00.0','00.0',NULL"#,
        ),
        (
            r#"INSERT INTO t(a, b, c) SELECT NULL, 'same', 5 FROM s"#,
            r#"-> 303,801,151000,1505.0,1204,'582:NULL'same'5.0,583:NULL'same'5.0,679:NULL'same'5.0,680:NULL'same'5.0,776:NULL'same'5.0,777:NULL'same'5.0','2151000.0',NULL,'2c','00.0','00.0',NULL"#,
        ),
        (
            r#"INSERT INTO t(a, b, c) SELECT a, substr(b, 1, 1), 2 FROM s"#,
            r#"-> 303,801,196150,605.0,304,'582:8'a'2.0,583:101'a'2.0,679:300'g'2.0,680:92'h'2.0,776:291'e'2.0,777:83'f'2.0','272195685.0',NULL,'170d','00.0','00.0',NULL"#,
        ),
        (
            r#"INSERT INTO t(a, b, c) SELECT i * 500, b, c FROM s"#,
            r#"error: UNIQUE constraint failed: t.a -> 3,501,151000,5.0,4,NULL,'2151000.0',NULL,'2c','00.0','00.0',NULL"#,
        ),
        (
            r#"INSERT INTO t(a, b, c) SELECT a, nullif(b, 'j12'), c FROM s"#,
            r#"-> 303,801,196150,38904.0,2446,'582:8'abcdefgh81.0,583:101'abcdefgh82.0,679:300'ghij9'178.0,680:92'hij10'179.0,776:291'efghij2'NULL,777:83'fghij3'138.0','272195685.0',NULL,'170defghij9','00.0','00.0',NULL"#,
        ),
        (
            r#"INSERT INTO t(a, b, c) SELECT a % 299, b, c FROM s"#,
            r#"error: UNIQUE constraint failed: t.a -> 3,501,151000,5.0,4,NULL,'2151000.0',NULL,'2c','00.0','00.0',NULL"#,
        ),
        (
            r#"INSERT INTO t(a, b, c) SELECT a, printf('%700d', i), c FROM s WHERE i < 30"#,
            r#"-> 32,530,155335,389.0,20304,NULL,'28155293.0',NULL,'31c','00.0','00.0',NULL"#,
        ),
        (
            r#"INSERT INTO t(a, b, c) SELECT a, printf('%100d', a), printf('%040d', i) FROM s"#,
            r#"-> 303,801,196150,45155.0,30004,'582:8'        81.0,583:101'        82.0,679:300'        178.0,680:92'        179.0,776:291'        275.0,777:83'        276.0','272195685.0',NULL,'302c','00.0','00.0',NULL"#,
        ),
        (
            r#"INSERT INTO t(id, a, b) SELECT i + 501, a, b FROM s"#,
            r#"-> 303,801,196150,5.0,2446,'582:8'abcdefghNULL,583:101'abcdefghNULL,679:300'ghij9'NULL,680:92'hij10'NULL,776:291'efghij2'NULL,777:83'fghij3'NULL','272195685.0',NULL,'170defghij9','00.0','00.0',NULL"#,
        ),
        (
            r#"INSERT INTO t(id, a, b) SELECT i, a, b FROM s"#,
            r#"error: UNIQUE constraint failed: t.id -> 3,501,151000,5.0,4,NULL,'2151000.0',NULL,'2c','00.0','00.0',NULL"#,
        ),
        (
            r#"INSERT INTO t(id, a, b) SELECT i + 400, a, b FROM s"#,
            r#"error: UNIQUE constraint failed: t.id -> 3,501,151000,5.0,4,NULL,'2151000.0',NULL,'2c','00.0','00.0',NULL"#,
        ),
        (
            r#"INSERT INTO t(id, a, b) SELECT 1000 - i, a, b FROM s"#,
            r#"-> 303,999,196150,5.0,2446,'776:63'hij3'NULL,777:271'ghij2'NULL,873:72'abcdefghNULL,874:280'abcdefghNULL,970:81'cdefghijNULL,971:289'bcdefghiNULL','272195685.0',NULL,'170defghij9','00.0','00.0',NULL"#,
        ),
        (
            r#"INSERT INTO t(id, a, b) SELECT 9223372036854775500 + i, a, b FROM s"#,
            r#"-> 303,9223372036854775800,196150,5.0,2446,'9223372036854775535:245'hij9'NULL,9223372036854775536:37'abcdefghNULL,9223372036854775632:236'fghij2'NULL,9223372036854775633:28'ghij3'NULL,9223372036854775729:227'defghij8NULL,9223372036854775730:19'efghij9'NULL','272195685.0',NULL,'170defghij9','00.0','00.0',NULL"#,
        ),
        (
            r#"INSERT OR IGNORE INTO t(a, b, c) SELECT a * 500, b, c FROM s"#,
            r#"-> 301,799,22575000,38480.0,2431,'582:4000'abcdefgh81.0,583:50500'abcdefgh82.0,679:46000'hij10'179.0,680:92500'abcdefgh180.0,776:88000'ghij4'277.0,777:134500'hij5'278.0','30022575000.0',NULL,'169defghij9','00.0','00.0',NULL"#,
        ),
        (
            r#"INSERT OR REPLACE INTO t(id, a, b) SELECT i * 5, a * 500, b FROM s"#,
            r#"-> 301,1500,22575000,2.0,2443,'195:7500'cdefghijNULL,485:146000'ghij6'NULL,680:3000'abcdefghNULL,970:141500'efghij12NULL,1165:149000'hij12'NULL,1455:137000'cdefghijNULL','30022575000.0',NULL,'169defghij9','00.0','00.0',NULL"#,
        ),
        (
            r#"INSERT INTO t(a, b) SELECT a, b FROM s WHERE true ON CONFLICT(a) DO UPDATE SET c = 9"#,
            r#"-> 303,801,196150,5.0,2446,'582:8'abcdefghNULL,583:101'abcdefghNULL,679:300'ghij9'NULL,680:92'hij10'NULL,776:291'efghij2'NULL,777:83'fghij3'NULL','272195685.0',NULL,'170defghij9','00.0','00.0',NULL"#,
        ),
        (
            r#"INSERT INTO t(a, b, d) SELECT a, b, i FROM t JOIN s USING (a, b)"#,
            r#"-> 3,501,151000,5.0,4,NULL,'2151000.0',NULL,'2c','00.0','00.0',NULL"#,
        ),
        (
            r#"INSERT INTO t(a, b) SELECT a + 1, b || 'x' FROM t"#,
            r#"-> 6,504,302002,5.0,11,NULL,'4302002.0',NULL,'4cx','00.0','00.0',NULL"#,
        ),
        (
            r#"INSERT INTO t(a, b, c) VALUES(1, 'a', 1), (2, 'B', 2), (3, 'b', '3'), (4, 'a', 'x'), (NULL, 5, NULL), (6, x'61', 6)"#,
            r#"-> 9,507,151016,17.0,10,NULL,'2151000.0',NULL,'7c','00.0','00.0',NULL"#,
        ),
        (
            r#"INSERT INTO t(a, b) VALUES(1, 'a'), (2, 'b'), (3, 'c'), (2, 'd'), (5, 'e')"#,
            r#"error: UNIQUE constraint failed: t.a -> 3,501,151000,5.0,4,NULL,'2151000.0',NULL,'2c','00.0','00.0',NULL"#,
        ),
        (
            r#"INSERT INTO t(a, b) VALUES(1, 'a'), (2, 'b'), (3, 'c'), (4, NULL), (5, 'e')"#,
            r#"error: NOT NULL constraint failed: t.b -> 3,501,151000,5.0,4,NULL,'2151000.0',NULL,'2c','00.0','00.0',NULL"#,
        ),
        (
            r#"INSERT INTO u SELECT a, b FROM s"#,
            r#"-> 3,501,151000,5.0,4,NULL,'2151000.0',NULL,'2c','2976799674.0','00.0',NULL"#,
        ),
        (
            r#"INSERT INTO u SELECT a / 2, b FROM s"#,
            r#"error: UNIQUE constraint failed: u.a -> 3,501,151000,5.0,4,NULL,'2151000.0',NULL,'2c','00.0','00.0',NULL"#,
        ),
        (
            r#"INSERT INTO u SELECT c, a FROM s WHERE c = i"#,
            r#"-> 3,501,151000,5.0,4,NULL,'2151000.0',NULL,'2c','2436024780.0','00.0',NULL"#,
        ),
        (
            r#"INSERT INTO u SELECT c, a FROM s"#,
            r#"error: NOT NULL constraint failed: u.a -> 3,501,151000,5.0,4,NULL,'2151000.0',NULL,'2c','00.0','00.0',NULL"#,
        ),
        (
            r#"INSERT INTO v(a, b) SELECT a, b FROM s"#,
            r#"-> 3,501,151000,5.0,4,NULL,'2151000.0',NULL,'2c','00.0','2976799674.0','v300'"#,
        ),
        (
            r#"INSERT INTO v SELECT i + 7, a, b FROM s"#,
            r#"-> 3,501,151000,5.0,4,NULL,'2151000.0',NULL,'2c','00.0','2977115682.0','v307'"#,
        ),
        (
            r#"INSERT INTO v(a) SELECT a FROM s WHERE i < 0"#,
            r#"-> 3,501,151000,5.0,4,NULL,'2151000.0',NULL,'2c','00.0','00.0','v0'"#,
        ),
    ];
    check(
        &setup,
        &cases,
        Some(
            r#"SELECT count(*), max(id), sum(a), sum(c), sum(length(b)), group_concat(CASE WHEN id % 97 < 2 THEN id || ':' || quote(a) || substr(quote(b), 1, 9) || quote(c) END), (SELECT count(*) || total(a) FROM t INDEXED BY t_a WHERE a > 30), (SELECT count(*) || group_concat(id) FROM (SELECT id FROM t INDEXED BY t_bc WHERE b = 'C1' COLLATE NOCASE ORDER BY c LIMIT 9)), (SELECT count(*) || max(b) FROM t INDEXED BY t_b WHERE b < 'e'), (SELECT count(*) || total(a * rowid) FROM u INDEXED BY u_a WHERE a > 3), (SELECT count(*) || total(a * id) FROM v INDEXED BY v_a WHERE a > 3), (SELECT group_concat(name || seq) FROM sqlite_sequence) FROM t"#,
        ),
    );
}

/// Upserts of many rows, page by page: rows that are there already between others that are not, new
/// values of other sizes, conditions, indexes and errors.
#[test]
fn upserts_of_many_rows_match_sqlite() {
    let setup = [
        r#"PRAGMA page_size = 512"#,
        r#"CREATE TABLE s(i INTEGER PRIMARY KEY, a, b, c)"#,
        r#"INSERT INTO s WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 300) SELECT i, i * 7919 % 301, substr('abcdefghij', i % 9) || (i % 13), CASE i % 11 WHEN 0 THEN NULL WHEN 1 THEN i / 2.0 WHEN 2 THEN '' || i ELSE i END FROM n"#,
        r#"CREATE TABLE t(id INTEGER PRIMARY KEY, a INT, b TEXT NOT NULL, c REAL, d DEFAULT 'dd')"#,
        r#"CREATE INDEX t_a ON t(a)"#,
        r#"CREATE INDEX t_bc ON t(b COLLATE NOCASE, c DESC)"#,
        r#"INSERT INTO t SELECT i * 2, a, b, c, CASE i % 50 WHEN 7 THEN printf('%900d', i) ELSE i END FROM s WHERE i <= 200"#,
        r#"CREATE TABLE u(k INTEGER PRIMARY KEY, n INT, v TEXT) STRICT"#,
        r#"INSERT INTO u SELECT i * 3, 1, b FROM s"#,
        r#"CREATE TABLE q(k INTEGER PRIMARY KEY, n INT NOT NULL ON CONFLICT ROLLBACK)"#,
        r#"INSERT INTO q SELECT i, i FROM s WHERE i % 5 < 3"#,
    ];
    let cases = [
        (
            r#"INSERT INTO t(id, a, b, c) SELECT i, a, b, c FROM s WHERE true ON CONFLICT(id) DO UPDATE SET a = a + excluded.a"#,
            r#"-> 350,400,75340,36605.0,2851,4383,'1:93'abcdefgh0.5'dd',97:292'ghij6'97.0'dd',98:126'defghij149.049,194:575'ghij6'97.097,195:75'fghij0'195.0'dd',291:274'cdefghij291.0'dd',292:99'bcdefghi146.0146,388:283'efghij12194.0194','32674976.0',NULL,'4319608.0efcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebc','1805409150.0',299"#,
        ),
        (
            r#"INSERT INTO t(id, a, b, c) SELECT i, a, b, c FROM s WHERE true ON CONFLICT(id) DO UPDATE SET a = excluded.a, c = coalesce(excluded.c, t.c, 0) WHERE excluded.a > t.a"#,
            r#"-> 350,400,58539,41744.5,2851,4383,'1:93'abcdefgh0.5'dd',97:292'ghij6'97.0'dd',98:84'defghij198.049,194:292'ghij6'97.097,195:75'fghij0'195.0'dd',291:274'cdefghij291.0'dd',292:66'bcdefghi292.0146,388:283'efghij12194.0194','32358130.0',NULL,'4319608.0efcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebc','1805409150.0',299"#,
        ),
        (
            r#"INSERT INTO t(id, a, b, c) SELECT i, a, b, c FROM s WHERE true ON CONFLICT DO UPDATE SET d = t.b || excluded.b || excluded.id || excluded.rowid || t.id"#,
            r#"-> 350,400,52713,36605.0,2851,4977,'1:93'abcdefgh0.5'dd',97:292'ghij6'97.0'dd',98:42'defghij149.0'defghij1,194:292'ghij6'97.0'ghij6efg,195:75'fghij0'195.0'dd',291:274'cdefghij291.0'dd',292:33'bcdefghi146.0'bcdefghi,388:283'efghij12194.0194','31652205.0',NULL,'4319608.0efcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebc','1805409150.0',299"#,
        ),
        (
            r#"INSERT INTO t(id, a, b, c) SELECT i, a, b, c FROM s WHERE true ON CONFLICT(id) DO NOTHING"#,
            r#"-> 350,400,52713,36605.0,2851,4383,'1:93'abcdefgh0.5'dd',97:292'ghij6'97.0'dd',98:42'defghij149.049,194:292'ghij6'97.097,195:75'fghij0'195.0'dd',291:274'cdefghij291.0'dd',292:33'bcdefghi146.0146,388:283'efghij12194.0194','31652205.0',NULL,'4319608.0efcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebc','1805409150.0',299"#,
        ),
        (
            r#"INSERT INTO t(id, a, b, c) SELECT i, a, b, c FROM s WHERE true ON CONFLICT DO NOTHING"#,
            r#"-> 350,400,52713,36605.0,2851,4383,'1:93'abcdefgh0.5'dd',97:292'ghij6'97.0'dd',98:42'defghij149.049,194:292'ghij6'97.097,195:75'fghij0'195.0'dd',291:274'cdefghij291.0'dd',292:33'bcdefghi146.0146,388:283'efghij12194.0194','31652205.0',NULL,'4319608.0efcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebc','1805409150.0',299"#,
        ),
        (
            r#"INSERT INTO t(id, a, b, c) SELECT i, a, b, c FROM s WHERE true ON CONFLICT(rowid) DO UPDATE SET (b, d) = (excluded.b || d, length(b))"#,
            r#"-> 350,400,52713,36605.0,5886,1551,'1:93'abcdefgh0.5'dd',97:292'ghij6'97.0'dd',98:42'hij749'49.09,194:292'efghij1297.05,195:75'fghij0'195.0'dd',291:274'cdefghij291.0'dd',292:33'defghij6146.010,388:283'efghij12194.0194','31652205.0',NULL,'4319608.0efcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebc','1805409150.0',299"#,
        ),
        (
            r#"INSERT INTO t(id, a, b, c) SELECT i, a, b, c FROM s WHERE true ON CONFLICT(id) DO UPDATE SET b = nullif(excluded.b, 'hij12')"#,
            r#"error: NOT NULL constraint failed: t.b -> 200,400,30190,17269.0,1628,4083,'98:42'defghij149.049,194:292'ghij6'97.097,292:33'bcdefghi146.0146,388:283'efghij12194.0194','18029880.0',NULL,'4319608.0efcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebc','1805409150.0',115"#,
        ),
        (
            r#"INSERT INTO t(id, a, b, c) SELECT i, a, b, c FROM s WHERE true ON CONFLICT(id) DO UPDATE SET d = printf('%700d', id) WHERE id % 7 = 0"#,
            r#"-> 350,400,52713,36605.0,2851,18136,'1:93'abcdefgh0.5'dd',97:292'ghij6'97.0'dd',98:42'defghij149.0'        ,194:292'ghij6'97.097,195:75'fghij0'195.0'dd',291:274'cdefghij291.0'dd',292:33'bcdefghi146.0146,388:283'efghij12194.0194','31652205.0',NULL,'4319608.0efcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebc','1805409150.0',299"#,
        ),
        (
            r#"INSERT INTO t(id, a, b, c) SELECT i, a, b, c FROM s WHERE true ON CONFLICT(id) DO UPDATE SET b = upper(b), c = NULL WHERE d IS NOT NULL AND b > 'e'"#,
            r#"-> 350,400,52713,32326.5,2851,4383,'1:93'abcdefgh0.5'dd',97:292'ghij6'97.0'dd',98:42'defghij149.049,194:292'GHIJ6'NULL97,195:75'fghij0'195.0'dd',291:274'cdefghij291.0'dd',292:33'bcdefghi146.0146,388:283'efghij12194.0194','31652205.0',NULL,'4319608.0efcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebc','1805409150.0',299"#,
        ),
        (
            r#"INSERT INTO t(id, a, b, c) SELECT i, a, b, c FROM s WHERE true ON CONFLICT(id) DO UPDATE SET id = id + 1000"#,
            r#"-> 350,1300,52713,36605.0,2851,4383,'1:93'abcdefgh0.5'dd',97:292'ghij6'97.0'dd',195:75'fghij0'195.0'dd',291:274'cdefghij291.0'dd',388:283'efghij12194.0194,1068:152'ghij8'17.034,1164:101'abcdefgh82.082,1262:143'efghij1'131.0131','31652205.0',NULL,'4319608.0efcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebc','1805409150.0',299"#,
        ),
        (
            r#"INSERT INTO t(id, a, b, c) SELECT i, a, b, c FROM s WHERE true ON CONFLICT(id) DO UPDATE SET a = 1, a = 2"#,
            r#"-> 350,400,30713,36605.0,2851,4383,'1:93'abcdefgh0.5'dd',97:292'ghij6'97.0'dd',98:2'defghij149.049,194:2'ghij6'97.097,195:75'fghij0'195.0'dd',291:274'cdefghij291.0'dd',292:2'bcdefghi146.0146,388:283'efghij12194.0194','18230148.0',NULL,'4319608.0efcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebc','1805409150.0',299"#,
        ),
        (
            r#"INSERT INTO t(id, a, b, c) SELECT i, a, b, c FROM s WHERE true ON CONFLICT(id) DO UPDATE SET a = nosuch"#,
            r#"error: no such column: nosuch -> 200,400,30190,17269.0,1628,4083,'98:42'defghij149.049,194:292'ghij6'97.097,292:33'bcdefghi146.0146,388:283'efghij12194.0194','18029880.0',NULL,'4319608.0efcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebc','1805409150.0',300"#,
        ),
        (
            r#"INSERT INTO t(id, a, b, c) SELECT i, a, b, c FROM s WHERE true ON CONFLICT(id) DO UPDATE SET a = b, c = b"#,
            r#"-> 350,400,30413.0,26788.5,2851,4383,'1:93'abcdefgh0.5'dd',97:292'ghij6'97.0'dd',98:'defghij10''defghij1'defghij10'49,194:'ghij6''ghij6''ghij6'97,195:75'fghij0'195.0'dd',291:274'cdefghij291.0'dd',292:'bcdefghij3''bcdefghi'bcdefghij3'146,388:283'efghij12194.0194','33230148.0',NULL,'4319608.0efcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebc','1805409150.0',299"#,
        ),
        (
            r#"INSERT INTO t(id, a, b, c) SELECT i, a, b, c FROM s WHERE true ORDER BY i DESC ON CONFLICT(id) DO UPDATE SET a = a + excluded.a"#,
            r#"-> 350,400,75340,36605.0,2851,4383,'1:93'abcdefgh0.5'dd',97:292'ghij6'97.0'dd',98:126'defghij149.049,194:575'ghij6'97.097,195:75'fghij0'195.0'dd',291:274'cdefghij291.0'dd',292:99'bcdefghi146.0146,388:283'efghij12194.0194','32674976.0',NULL,'4319608.0efcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebc','1805409150.0',1"#,
        ),
        (
            r#"INSERT INTO t(id, a, b) SELECT i * 40, a, printf('%1200d', i) FROM s WHERE i < 40 ON CONFLICT(id) DO UPDATE SET b = excluded.b"#,
            r#"-> 229,1560,34405,17269.0,48345,4141,'98:42'defghij149.049,194:292'ghij6'97.097,292:33'bcdefghi146.0146,388:283'efghij12194.0194,680:76'        NULL'dd'','20634065.0',NULL,'4319608.0efcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebc','1805409150.0',1560"#,
        ),
        (
            r#"INSERT INTO t(id, a, b) SELECT i * 9, a, nullif(b, 'j12') FROM s WHERE true ON CONFLICT(id) DO UPDATE SET a = excluded.a"#,
            r#"-> 478,2700,72172,17269.0,3895,4639,'98:42'defghij149.049,194:292'ghij6'97.097,292:33'bcdefghi146.0146,388:283'efghij12194.0194,486:206'abcdefghNULL'dd',873:292'ghij6'NULL'dd',1359:197'ghij8'NULL'dd',1746:283'efghij12NULL'dd',2232:188'efghij1'NULL'dd',2619:274'cdefghijNULL'dd'','43071421.0',NULL,'4319608.0efcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebc','1805409150.0',2700"#,
        ),
        (
            r#"INSERT INTO t AS o(id, a, b) SELECT i * 9, a, b FROM s WHERE i > 20 ON CONFLICT(id) DO UPDATE SET a = o.a - excluded.a, b = excluded.b"#,
            r#"-> 468,2700,68541,17269.0,3770,4619,'98:42'defghij149.049,194:292'ghij6'97.097,292:33'bcdefghi146.0146,388:283'efghij12194.0194,486:206'abcdefghNULL'dd',873:292'ghij6'NULL'dd',1359:197'ghij8'NULL'dd',1746:283'efghij12NULL'dd',2232:188'efghij1'NULL'dd',2619:274'cdefghijNULL'dd'','41468384.0',NULL,'4319608.0efcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebc','1805409150.0',2700"#,
        ),
        (
            r#"INSERT INTO t(id, a, b) SELECT i % 100, a, b FROM s WHERE true ON CONFLICT(id) DO UPDATE SET a = a + 1"#,
            r#"-> 251,400,38362,17269.0,2047,4185,'0:272'abcdefghNULL'dd',1:95'abcdefghNULL'dd',97:294'ghij6'NULL'dd',98:45'defghij149.049,194:292'ghij6'97.097,292:33'bcdefghi146.0146,388:283'efghij12194.0194','22737979.0',NULL,'4319608.0efcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebc','1805409150.0',0"#,
        ),
        (
            r#"INSERT INTO t(id, a, b) SELECT id + 1, a, b FROM t WHERE true ON CONFLICT(id) DO UPDATE SET a = a + 1"#,
            r#"-> 400,401,60380,17269.0,3256,4483,'97:250'cdefghijNULL'dd',98:42'defghij149.049,194:292'ghij6'97.097,195:292'ghij6'NULL'dd',291:241'abcdefghNULL'dd',292:33'bcdefghi146.0146,388:283'efghij12194.0194,389:283'efghij12NULL'dd'','36059760.0',NULL,'4319608.0efcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebc','1805409150.0',401"#,
        ),
        (
            r#"INSERT INTO t(id, a, b) VALUES(1, 1, 'a'), (2, 2, 'b'), (3, 3, 'c'), (400, 4, 'd'), (401, 5, 'e') ON CONFLICT(id) DO UPDATE SET b = excluded.b || id"#,
            r#"-> 203,401,30199,17269.0,1616,4089,'1:1'a'NULL'dd',98:42'defghij149.049,194:292'ghij6'97.097,292:33'bcdefghi146.0146,388:283'efghij12194.0194','18029880.0',NULL,'4319608.0efcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebc','1805409150.0',401"#,
        ),
        (
            r#"INSERT INTO t(id, a, b) VALUES(1, 1, 'a'), (2, 2, 'b'), (2, 3, 'c'), (3, 4, 'd'), (4, 5, 'e') ON CONFLICT(id) DO UPDATE SET b = b || excluded.b"#,
            r#"-> 202,400,30195,17269.0,1633,4087,'1:1'a'NULL'dd',98:42'defghij149.049,194:292'ghij6'97.097,292:33'bcdefghi146.0146,388:283'efghij12194.0194','18029880.0',NULL,'4319608.0efcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebc','1805409150.0',3"#,
        ),
        (
            r#"INSERT OR IGNORE INTO t(id, a, b) SELECT i, a, b FROM s WHERE true ON CONFLICT(id) DO UPDATE SET b = NULL"#,
            r#"error: NOT NULL constraint failed: t.b -> 200,400,30190,17269.0,1628,4083,'98:42'defghij149.049,194:292'ghij6'97.097,292:33'bcdefghi146.0146,388:283'efghij12194.0194','18029880.0',NULL,'4319608.0efcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebc','1805409150.0',1"#,
        ),
        (
            r#"INSERT INTO t(id, a, b) SELECT i, a, b FROM s WHERE true ON CONFLICT(a) DO NOTHING"#,
            r#"error: ON CONFLICT clause does not match any PRIMARY KEY or UNIQUE constraint -> 200,400,30190,17269.0,1628,4083,'98:42'defghij149.049,194:292'ghij6'97.097,292:33'bcdefghi146.0146,388:283'efghij12194.0194','18029880.0',NULL,'4319608.0efcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebc','1805409150.0',300"#,
        ),
        (
            r#"INSERT INTO t(id, a, b) SELECT i, a, b FROM s WHERE true ON CONFLICT(id) DO UPDATE SET a = (SELECT count(*) FROM t)"#,
            r#"-> 350,400,60563,17269.0,2851,4383,'1:93'abcdefghNULL'dd',97:292'ghij6'NULL'dd',98:201'defghij149.049,194:201'ghij6'97.097,195:75'fghij0'NULL'dd',291:274'cdefghijNULL'dd',292:201'bcdefghi146.0146,388:283'efghij12194.0194','33260298.0',NULL,'4319608.0efcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebc','1805409150.0',299"#,
        ),
        (
            r#"INSERT INTO t(id, a, b) SELECT i, a, b FROM s WHERE true ON CONFLICT(id) DO UPDATE SET (b, d) = (SELECT max(v), excluded.a FROM u)"#,
            r#"-> 350,400,52713,17269.0,2231,1744,'1:93'abcdefghNULL'dd',97:292'ghij6'NULL'dd',98:42'hij9'49.084,194:292'hij9'97.0283,195:75'fghij0'NULL'dd',291:274'cdefghijNULL'dd',292:33'hij9'146.066,388:283'efghij12194.0194','31652205.0',NULL,'4319608.0efcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebc','1805409150.0',299"#,
        ),
        (
            r#"INSERT INTO u SELECT i, a, b FROM s WHERE true ON CONFLICT(k) DO UPDATE SET n = n + excluded.n, v = excluded.v"#,
            r#"-> 200,400,30190,17269.0,1628,4083,'98:42'defghij149.049,194:292'ghij6'97.097,292:33'bcdefghi146.0146,388:283'efghij12194.0194','18029880.0',NULL,'72950988.0abhifgdebcabghefcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebcabghdebcabghefcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebc','1805409150.0',299"#,
        ),
        (
            r#"INSERT INTO u SELECT i, a, b FROM s WHERE true ON CONFLICT(k) DO UPDATE SET n = excluded.v WHERE excluded.k > 100"#,
            r#"error: cannot store TEXT value in INT column u.n -> 200,400,30190,17269.0,1628,4083,'98:42'defghij149.049,194:292'ghij6'97.097,292:33'bcdefghi146.0146,388:283'efghij12194.0194','18029880.0',NULL,'4319608.0efcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebc','1805409150.0',101"#,
        ),
        (
            r#"INSERT INTO q SELECT i, a FROM s WHERE true ON CONFLICT(k) DO UPDATE SET n = n + excluded.n"#,
            r#"-> 200,400,30190,17269.0,1628,4083,'98:42'defghij149.049,194:292'ghij6'97.097,292:33'bcdefghi146.0146,388:283'efghij12194.0194','18029880.0',NULL,'4319608.0efcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebc','30012209643.0',299"#,
        ),
        (
            r#"INSERT INTO q SELECT i, a FROM s WHERE true ON CONFLICT(k) DO UPDATE SET n = nullif(excluded.n, 77)"#,
            r#"error: NOT NULL constraint failed: q.n -> 200,400,30190,17269.0,1628,4083,'98:42'defghij149.049,194:292'ghij6'97.097,292:33'bcdefghi146.0146,388:283'efghij12194.0194','18029880.0',NULL,'4319608.0efcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebcabghefcdabhifgdebc','1805409150.0',139"#,
        ),
    ];
    check(
        &setup,
        &cases,
        Some(
            r#"SELECT count(*), max(id), sum(a), sum(c), sum(length(b)), sum(length(d)), group_concat(CASE WHEN id % 97 < 2 THEN id || ':' || quote(a) || substr(quote(b), 1, 9) || quote(c) || substr(quote(d), 1, 9) END), (SELECT count(*) || total(a) FROM t INDEXED BY t_a WHERE a > 30), (SELECT count(*) || group_concat(id) FROM (SELECT id FROM t INDEXED BY t_bc WHERE b = 'IJ1' COLLATE NOCASE ORDER BY c LIMIT 9)), (SELECT count(*) || total(n * k) || group_concat(substr(v, 1, 2), '') FROM (SELECT * FROM u WHERE k % 7 = 1)), (SELECT count(*) || total(n * k) FROM q), last_insert_rowid() FROM t"#,
        ),
    );
}

/// Triggers that set several columns at once are still valid after the names in them have changed.
#[test]
fn triggers_with_row_values_can_be_renamed() {
    let setup = [
        r#"CREATE TABLE t(id INTEGER PRIMARY KEY, b, d)"#,
        r#"CREATE TABLE u(x)"#,
        r#"INSERT INTO t VALUES(1, 2, 3)"#,
        r#"CREATE TRIGGER g AFTER INSERT ON u BEGIN UPDATE t SET (b, d) = (new.x, 7) WHERE id = 1; END"#,
        r#"CREATE TRIGGER h AFTER INSERT ON u BEGIN INSERT INTO t VALUES(1, 2, 3) ON CONFLICT(id) DO UPDATE SET (b, d) = (b + 1, excluded.d + d); END"#,
    ];
    let cases = [
        (
            r#"ALTER TABLE t RENAME COLUMN d TO e"#,
            r#"-> 'CREATE TABLE t(id INTEGER PRIMARY KEY, b, e); CREATE TABLE u(x); CREATE TRIGGER g AFTER INSERT ON u BEGIN UPDATE t SET (b, e) = (new.x, 7) WHERE id = 1; END; CREATE TRIGGER h AFTER INSERT ON u BEGIN INSERT INTO t VALUES(1, 2, 3) ON CONFLICT(id) DO UPDATE SET (b, e) = (b + 1, excluded.e + e); END',2"#,
        ),
        (
            r#"ALTER TABLE u RENAME TO w"#,
            r#"-> 'CREATE TABLE t(id INTEGER PRIMARY KEY, b, d); CREATE TABLE "w"(x); CREATE TRIGGER g AFTER INSERT ON "w" BEGIN UPDATE t SET (b, d) = (new.x, 7) WHERE id = 1; END; CREATE TRIGGER h AFTER INSERT ON "w" BEGIN INSERT INTO t VALUES(1, 2, 3) ON CONFLICT(id) DO UPDATE SET (b, d) = (b + 1, excluded.d + d); END',2"#,
        ),
        (
            r#"ALTER TABLE u RENAME COLUMN x TO y"#,
            r#"-> 'CREATE TABLE t(id INTEGER PRIMARY KEY, b, d); CREATE TABLE u(y); CREATE TRIGGER g AFTER INSERT ON u BEGIN UPDATE t SET (b, d) = (new.y, 7) WHERE id = 1; END; CREATE TRIGGER h AFTER INSERT ON u BEGIN INSERT INTO t VALUES(1, 2, 3) ON CONFLICT(id) DO UPDATE SET (b, d) = (b + 1, excluded.d + d); END',2"#,
        ),
        (
            r#"INSERT INTO u VALUES(5)"#,
            r#"-> 'CREATE TABLE t(id INTEGER PRIMARY KEY, b, d); CREATE TABLE u(x); CREATE TRIGGER g AFTER INSERT ON u BEGIN UPDATE t SET (b, d) = (new.x, 7) WHERE id = 1; END; CREATE TRIGGER h AFTER INSERT ON u BEGIN INSERT INTO t VALUES(1, 2, 3) ON CONFLICT(id) DO UPDATE SET (b, d) = (b + 1, excluded.d + d); END',5"#,
        ),
    ];
    check(
        &setup,
        &cases,
        Some(r#"SELECT (SELECT group_concat(sql, '; ') FROM sqlite_schema), b FROM t"#),
    );
}

/// Deletes of many rows, page by page: whole tables and pages, rows here and there, rows with overflow
/// pages, all kinds of indexes, and errors.
#[test]
fn deletes_of_many_rows_match_sqlite() {
    let setup = [
        r#"PRAGMA page_size = 512"#,
        r#"CREATE TABLE t(id INTEGER PRIMARY KEY, a INT, b TEXT, c REAL, d)"#,
        r#"INSERT INTO t WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 900) SELECT i, i * 7919 % 301, CASE i % 3 WHEN 0 THEN upper(substr('abcdefghij', i % 9)) ELSE substr('abcdefghij', i % 9) END || (i % 13), CASE i % 11 WHEN 0 THEN NULL ELSE i / 2.0 END, CASE WHEN i % 100 = 7 THEN printf('%1500d', i) WHEN i % 9 = 0 THEN i END FROM n"#,
        r#"CREATE INDEX t_a ON t(a)"#,
        r#"CREATE INDEX t_bc ON t(b COLLATE NOCASE, c DESC)"#,
        r#"CREATE INDEX t_dc ON t(d DESC, c, a)"#,
        r#"CREATE UNIQUE INDEX t_ca ON t(c, a, id)"#,
        r#"CREATE TABLE w(p TEXT, n INT, v, PRIMARY KEY(p, n)) WITHOUT ROWID"#,
        r#"CREATE INDEX w_v ON w(v)"#,
        r#"INSERT INTO w SELECT b, id, a FROM t"#,
        r#"CREATE TABLE g(x INT, y AS (x * 2))"#,
        r#"INSERT INTO g(x) SELECT id FROM t"#,
    ];
    let cases = [
        (
            r#"DELETE FROM t"#,
            r#"-> 0,NULL,NULL,NULL,NULL,NULL,NULL,'00.0',NULL,'00.0','00.0','900405450.0','883398109.0','900810900.0',900"#,
        ),
        (
            r#"DELETE FROM t WHERE id <= 450"#,
            r#"-> 450,451,900,67781,138232.0,3655,6150,'45045749075.0','450303975.0900,550,650,750,850,500,600,700,800','545479666.0','409276464.0','900405450.0','883398109.0','900810900.0',450"#,
        ),
        (
            r#"DELETE FROM t WHERE id > 450"#,
            r#"-> 450,1,450,67346,46227.5,3652,7635,'45015131623.0','450101475.0450,100,200,300,400,50,150,250,350','541817171.0','41092455.0','900405450.0','883398109.0','900810900.0',450"#,
        ),
        (
            r#"DELETE FROM t WHERE id > 1"#,
            r#"-> 1,1,1,93,0.5,11,NULL,'193.0',NULL,'00.0','11.0','900405450.0','883398109.0','900810900.0',899"#,
        ),
        (
            r#"DELETE FROM t WHERE id < 900"#,
            r#"-> 1,900,900,22,450.0,11,3,'119800.0','1900.0900','119800.0','1900.0','900405450.0','883398109.0','900810900.0',899"#,
        ),
        (
            r#"DELETE FROM t WHERE id NOT IN (77, 507, 700)"#,
            r#"-> 3,77,700,517,603.5,23,1500,'3175991.0','31284.0700','198865.0','21207.0','900405450.0','883398109.0','900810900.0',897"#,
        ),
        (
            r#"DELETE FROM t WHERE id % 2"#,
            r#"-> 450,2,900,67569,92455.0,3654,145,'45030433114.0','450202950.0900,550,450,100,650,200,300,750,400,850,50,500,600,150,700,250,350,800','503411972.0','410184910.0','900405450.0','883398109.0','900810900.0',450"#,
        ),
        (
            r#"DELETE FROM t WHERE id % 10 = 3 OR a > 250"#,
            r#"-> 675,1,900,84477,139377.5,5490,10718,'67537980897.0','675304462.0900,450,650,200,300,750,400,850,50,500,600,150,700,250,350,800','834790818.0','618278755.0','900405450.0','883398109.0','900810900.0',225"#,
        ),
        (
            r#"DELETE FROM t WHERE a < 100"#,
            r#"-> 601,2,899,120277,123120.0,4874,10689,'60154243426.0','601271122.0550,100,650,200,300,750,400,850,50,500,600,150','736534014.0','542246240.0','900405450.0','883398109.0','900810900.0',299"#,
        ),
        (
            r#"DELETE FROM t WHERE a < 290 AND id % 100 <> 7"#,
            r#"-> 42,7,890,11167,8904.5,331,13509,'425143086.0',NULL,'121056831.0','3617809.0','900405450.0','883398109.0','900810900.0',858"#,
        ),
        (
            r#"DELETE FROM t WHERE b LIKE '%c%'"#,
            r#"-> 500,4,899,74949,102777.0,3114,7500,'50033993453.0','500225750.0400,850,50,500,600,150,700,250,350,800','5278162.0','455205554.0','900405450.0','883398109.0','900810900.0',400"#,
        ),
        (
            r#"DELETE FROM t WHERE b = 'IJ1' COLLATE NOCASE"#,
            r#"-> 900,1,900,135127,184459.5,7307,13785,'90060880698.0','900405450.0900,550,450,100,650,200,300,750,400,850,50,500,600,150,700,250,350,800','1087296837.0','819368919.0','900405450.0','883398109.0','900810900.0',0"#,
        ),
        (
            r#"DELETE FROM t WHERE c BETWEEN 100 AND 300"#,
            r#"-> 535,1,900,80962,111486.5,4343,9168,'53539173177.0','535259504.0900,550,100,650,750,850,50,150,700,800','664743649.0','454222973.0','900405450.0','883398109.0','900810900.0',365"#,
        ),
        (
            r#"DELETE FROM t WHERE c IS NULL"#,
            r#"-> 819,1,900,121887,184459.5,6649,12259,'81955077802.0','819368919.0900,450,100,650,200,300,750,400,850,50,500,600,150,700,250,350,800','986561454.0','819368919.0','900405450.0','883398109.0','900810900.0',81"#,
        ),
        (
            r#"DELETE FROM t WHERE d IS NOT NULL"#,
            r#"-> 792,1,899,119026,162437.5,6124,NULL,'79253583861.0','792356544.0550,100,650,200,300,750,400,850,50,500,600,150,700,250,350,800','00.0','721324875.0','900405450.0','883398109.0','900810900.0',108"#,
        ),
        (
            r#"DELETE FROM t WHERE length(d) > 1000"#,
            r#"-> 891,1,900,133695,182831.5,7235,285,'89160273174.0','891401787.0900,550,450,100,650,200,300,750,400,850,50,500,600,150,700,250,350,800','996689313.0','811365663.0','900405450.0','883398109.0','900810900.0',9"#,
        ),
        (
            r#"DELETE FROM t WHERE d > 500 AND d < 1000"#,
            r#"-> 855,1,899,128395,170149.5,6801,13650,'85556190735.0','855373860.0550,450,100,650,200,300,750,400,850,50,500,600,150,700,250,350,800','632606874.0','778340299.0','900405450.0','883398109.0','900810900.0',45"#,
        ),
        (
            r#"DELETE FROM t AS o WHERE o.a = 7 OR o.rowid = 9"#,
            r#"-> 896,1,900,134871,183615.0,7274,13784,'89660866823.0','896403761.0900,550,450,100,650,200,300,750,400,850,50,500,600,150,700,250,350,800','1077294722.0','815367230.0','900405450.0','883398109.0','900810900.0',4"#,
        ),
        (
            r#"DELETE FROM t WHERE id IN (1, 2, 3, 5000)"#,
            r#"-> 897,4,900,134569,184456.5,7277,13785,'89760879396.0','897405444.0900,550,450,100,650,200,300,750,400,850,50,500,600,150,700,250,350,800','1087296837.0','816368913.0','900405450.0','883398109.0','900810900.0',3"#,
        ),
        (
            r#"DELETE FROM t WHERE id = 5 AND a > 1000"#,
            r#"-> 900,1,900,135127,184459.5,7307,13785,'90060880698.0','900405450.0900,550,450,100,650,200,300,750,400,850,50,500,600,150,700,250,350,800','1087296837.0','819368919.0','900405450.0','883398109.0','900810900.0',0"#,
        ),
        (
            r#"DELETE FROM t WHERE id > 900"#,
            r#"-> 900,1,900,135127,184459.5,7307,13785,'90060880698.0','900405450.0900,550,450,100,650,200,300,750,400,850,50,500,600,150,700,250,350,800','1087296837.0','819368919.0','900405450.0','883398109.0','900810900.0',0"#,
        ),
        (
            r#"DELETE FROM t WHERE id > 800 AND nosuch = 1"#,
            r#"error: no such column: nosuch -> 900,1,900,135127,184459.5,7307,13785,'90060880698.0','900405450.0900,550,450,100,650,200,300,750,400,850,50,500,600,150,700,250,350,800','1087296837.0','819368919.0','900405450.0','883398109.0','900810900.0',900"#,
        ),
        (
            r#"DELETE FROM t WHERE nosuch = 1"#,
            r#"error: no such column: nosuch -> 900,1,900,135127,184459.5,7307,13785,'90060880698.0','900405450.0900,550,450,100,650,200,300,750,400,850,50,500,600,150,700,250,350,800','1087296837.0','819368919.0','900405450.0','883398109.0','900810900.0',900"#,
        ),
        (
            r#"DELETE FROM t WHERE abs(CASE id WHEN 700 THEN -9223372036854775807 - 1 ELSE id END) > 0"#,
            r#"error: integer overflow -> 900,1,900,135127,184459.5,7307,13785,'90060880698.0','900405450.0900,550,450,100,650,200,300,750,400,850,50,500,600,150,700,250,350,800','1087296837.0','819368919.0','900405450.0','883398109.0','900810900.0',0"#,
        ),
        (
            r#"DELETE FROM t WHERE a > (SELECT avg(a) FROM t)"#,
            r#"-> 451,1,900,33860,93677.0,3663,6145,'45115220295.0','451203018.0900,450,50,500,600,150,700,250,350,800','541865268.0','417187354.0','900405450.0','883398109.0','900810900.0',449"#,
        ),
        (
            r#"DELETE FROM w"#,
            r#"-> 900,1,900,135127,184459.5,7307,13785,'90060880698.0','900405450.0900,550,450,100,650,200,300,750,400,850,50,500,600,150,700,250,350,800','1087296837.0','819368919.0','00.0','00.0','900810900.0',900"#,
        ),
        (
            r#"DELETE FROM w WHERE p > 'd'"#,
            r#"-> 900,1,900,135127,184459.5,7307,13785,'90060880698.0','900405450.0900,550,450,100,650,200,300,750,400,850,50,500,600,150,700,250,350,800','1087296837.0','819368919.0','500224850.0','491220749.0','900810900.0',400"#,
        ),
        (
            r#"DELETE FROM g"#,
            r#"-> 900,1,900,135127,184459.5,7307,13785,'90060880698.0','900405450.0900,550,450,100,650,200,300,750,400,850,50,500,600,150,700,250,350,800','1087296837.0','819368919.0','900405450.0','883398109.0','00.0',900"#,
        ),
        (
            r#"DELETE FROM g WHERE y % 3 = 0"#,
            r#"-> 900,1,900,135127,184459.5,7307,13785,'90060880698.0','900405450.0900,550,450,100,650,200,300,750,400,850,50,500,600,150,700,250,350,800','1087296837.0','819368919.0','900405450.0','883398109.0','600540000.0',300"#,
        ),
    ];
    check(
        &setup,
        &cases,
        Some(
            r#"SELECT count(*), min(id), max(id), sum(a), sum(c), sum(length(b)), sum(length(d)), (SELECT count(*) || total(a * id) FROM t INDEXED BY t_a WHERE a >= 0), (SELECT count(*) || total(id) || group_concat(CASE WHEN id % 50 = 0 THEN id END) FROM (SELECT id FROM t INDEXED BY t_bc WHERE b > '' COLLATE NOCASE ORDER BY b COLLATE NOCASE, c DESC)), (SELECT count(*) || total(id * a) FROM t INDEXED BY t_dc WHERE d > 0), (SELECT count(*) || total(id) FROM t INDEXED BY t_ca WHERE c > 0), (SELECT count(*) || total(n) FROM w), (SELECT count(*) || total(n) FROM w INDEXED BY w_v WHERE v > 5), (SELECT count(*) || total(y) FROM g), changes() FROM t"#,
        ),
    );
}

/// Changes to many rows of tables WITHOUT ROWID, also of their keys: moves to new places, over each
/// other and into conflicts, indexes, and errors.
#[test]
fn changes_of_many_keyed_rows_match_sqlite() {
    let setup = [
        r#"PRAGMA page_size = 512"#,
        r#"CREATE TABLE s(p TEXT COLLATE NOCASE, n INT, v, w REAL NOT NULL, PRIMARY KEY(p, n DESC)) WITHOUT ROWID"#,
        r#"CREATE INDEX s_v ON s(v)"#,
        r#"CREATE INDEX s_wp ON s(w DESC, p)"#,
        r#"INSERT INTO s WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 800) SELECT substr('aBcDeFgH', 1 + i % 8, 1 + i % 3), i * 7919 % 1009, CASE i % 7 WHEN 0 THEN NULL WHEN 1 THEN i ELSE 'v' || i % 50 END, i / 4.0 FROM n"#,
        r#"CREATE TABLE k(a INT PRIMARY KEY, b TEXT) WITHOUT ROWID"#,
        r#"INSERT INTO k SELECT n, printf('%0' || n % 90 || 'd', n) FROM s WHERE w < 100"#,
        r#"CREATE TABLE q(a INT, b INT NOT NULL ON CONFLICT ROLLBACK, PRIMARY KEY(a, b)) STRICT, WITHOUT ROWID"#,
        r#"INSERT INTO q SELECT n, n % 10 FROM s"#,
    ];
    let cases = [
        (
            r#"UPDATE s SET n = n + 10000 WHERE p = 'a'"#,
            r#"-> 800,734665,1468,80100.0,899,'B807,Bc907,BcD1007,c407,cD507,cD207,cDe607,cDe307,D7','00.0','160151209.0aHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcB','399202309.0399.01','8001823739.01008',33"#,
        ),
        (
            r#"UPDATE s SET n = n + 10000"#,
            r#"-> 800,8404665,1468,80100.0,899,'B10807,Bc10907,BcD11007,c10407,cD10507,cD10207,cDe10607,cDe10307,D10007','00.0','1601681209.0aHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcB','399202309.0399.01','8001823739.01008',800"#,
        ),
        (
            r#"UPDATE s SET n = n + 1"#,
            r#"-> 800,405465,1468,80100.0,899,'F907,Fg1007,g507,gH707,gH607,gH407,H107,H7','00.0','16081369.0aHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcB','399202309.0399.01','8001823739.01008',800"#,
        ),
        (
            r#"UPDATE s SET n = -n"#,
            r#"-> 800,-404665,1468,80100.0,899,NULL,'00.0','160-81209.0aHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcB','399202309.0399.01','8001823739.01008',800"#,
        ),
        (
            r#"UPDATE s SET p = upper(p)"#,
            r#"-> 800,404665,1468,80100.0,899,'B807,BC907,BCD1007,C407,CD507,CD207,CDE607,CDE307,D7','00.0','16081209.0AHGFEDCBAHGFEDCBAHGFEDCBAHGFEDCBAHGFEDCBAHGFEDCBAHGFEDCBAHGFEDCBAHGFEDCBAHGFEDCBAHGFEDCBAHGFEDCBAHGFEDCBAHGFEDCBAHGFEDCBAHGFEDCBAHGFEDCBAHGFEDCBAHGFEDCBAHGFEDCB','399202309.0399.01','8001823739.01008',800"#,
        ),
        (
            r#"UPDATE s SET p = p || 'x', v = n WHERE n % 3 = 0"#,
            r#"-> 800,404665,1732,80100.0,1371,'Bc907,BcD1007,Bx807,c407,cDe607,cDe307,cDx507,cDx207,D7','00.0','16081209.0aHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcB','399202309.0399.01','8001823739.01008',264"#,
        ),
        (
            r#"UPDATE s SET v = n"#,
            r#"-> 800,404665,1468,80100.0,2323,'B807,Bc907,BcD1007,c407,cD507,cD207,cDe607,cDe307,D7','00.0','16081209.0aHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcB','399202309.0399.01','8001823739.01008',800"#,
        ),
        (
            r#"UPDATE s SET w = w + 0.5 WHERE v > 'v3'"#,
            r#"-> 800,404665,1468,80100.0,899,'B807,Bc907,BcD1007,c407,cD507,cD207,cDe607,cDe307,D7','00.0','16081209.0aHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcB','399202309.0399.01','8001823739.01008',0"#,
        ),
        (
            r#"UPDATE s SET w = NULL WHERE n = 5"#,
            r#"error: NOT NULL constraint failed: s.w -> 800,404665,1468,80100.0,899,'B807,Bc907,BcD1007,c407,cD507,cD207,cDe607,cDe307,D7','00.0','16081209.0aHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcB','399202309.0399.01','8001823739.01008',0"#,
        ),
        (
            r#"UPDATE s SET w = nullif(w, 33)"#,
            r#"error: NOT NULL constraint failed: s.w -> 800,404665,1468,80100.0,899,'B807,Bc907,BcD1007,c407,cD507,cD207,cDe607,cDe307,D7','00.0','16081209.0aHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcB','399202309.0399.01','8001823739.01008',0"#,
        ),
        (
            r#"UPDATE s SET n = 1 WHERE p = 'B'"#,
            r#"error: UNIQUE constraint failed: s.p, s.n -> 800,404665,1468,80100.0,899,'B807,Bc907,BcD1007,c407,cD507,cD207,cDe607,cDe307,D7','00.0','16081209.0aHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcB','399202309.0399.01','8001823739.01008',0"#,
        ),
        (
            r#"UPDATE s AS o SET (n, w) = (o.n * 2 + 5000, 7) WHERE o.w > 150"#,
            r#"-> 800,1506470,1468,46475.0,899,'B807,Bc907,BcD1007,c407,cD207,cDe307','00.0',NULL,'399202309.0399.01','8001823739.01008',200"#,
        ),
        (
            r#"UPDATE s SET n = nosuch"#,
            r#"error: no such column: nosuch -> 800,404665,1468,80100.0,899,'B807,Bc907,BcD1007,c407,cD507,cD207,cDe607,cDe307,D7','00.0','16081209.0aHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcB','399202309.0399.01','8001823739.01008',800"#,
        ),
        (
            r#"UPDATE s SET n = n + 1 WHERE p = 'nosuch'"#,
            r#"-> 800,404665,1468,80100.0,899,'B807,Bc907,BcD1007,c407,cD507,cD207,cDe607,cDe307,D7','00.0','16081209.0aHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcB','399202309.0399.01','8001823739.01008',0"#,
        ),
        (
            r#"UPDATE s SET n = n + 1 WHERE p = 'nosuch' AND nosuch = 1"#,
            r#"error: no such column: nosuch -> 800,404665,1468,80100.0,899,'B807,Bc907,BcD1007,c407,cD507,cD207,cDe607,cDe307,D7','00.0','16081209.0aHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcB','399202309.0399.01','8001823739.01008',800"#,
        ),
        (
            r#"UPDATE s SET v = printf('%700d', n) WHERE n % 40 = 3"#,
            r#"-> 800,404665,1468,80100.0,15575,'B807,Bc907,BcD1007,c407,cD507,cD207,cDe607,cDe307,D7','00.0','16081209.0aHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcB','399202309.0399.01','8001823739.01008',21"#,
        ),
        (
            r#"UPDATE OR IGNORE s SET n = n + 1"#,
            r#"-> 800,405465,1468,80100.0,899,'F907,Fg1007,g507,gH707,gH607,gH407,H107,H7','00.0','16081369.0aHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcB','399202309.0399.01','8001823739.01008',800"#,
        ),
        (
            r#"UPDATE OR REPLACE s SET n = n / 2"#,
            r#"-> 773,195030,1423,77529.75,868,'a207,aBc307,B7,eF307,eFg207,Fg107,FgH7,H407','00.0','15539474.0aHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcaHgFeDcBaHgFeDcBaHgFeDcaHgFeDcBaHgFeDcBaHgFeDcBaHgeDcBaHgFeDcBaHgFeDcaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgeDcB','399202309.0399.01','8001823739.01008',800"#,
        ),
        (
            r#"DELETE FROM s WHERE p = 'cde'"#,
            r#"-> 766,387440,1366,76717.0,861,'B807,Bc907,BcD1007,c407,cD507,cD207,D7','00.0','15377541.0aHgFeDBaHgFeDcBaHgFeDcBaHgFeDBaHgFeDcBaHgFeDcBaHgFeDBaHgFeDcBaHgFeDcBaHgFeDBaHgFeDcBaHgFeDcBaHgFeDBaHgFeDcBaHgFeDcBaHgFeDBaHgFeDcBaHgFeDcBaHgFeDBaHgFeDcB','399202309.0399.01','8001823739.01008',34"#,
        ),
        (
            r#"DELETE FROM s WHERE n > 500"#,
            r#"-> 395,98895,724,39639.5,443,'c407,cD207,cDe307,D7','00.0','7919921.0FeDHgFaHgcBaHDcBeDcgFeHgFBaHgcBaeDcBFeDgFeaHgFBaHDcBaeDcFeDHgFeaHgcBaHDcBeDcgFe','399202309.0399.01','8001823739.01008',405"#,
        ),
        (
            r#"DELETE FROM s WHERE v IS NULL OR w < 20"#,
            r#"-> 618,313751,1136,67954.25,821,'B807,Bc907,BcD1007,c407,cD507,cDe607,cDe307,D7','00.0','13770683.0aHFeDcBagFeDcBHgFeDcaHgFeDBaHgFecBaHgFDcBaHgeDcBaHFeDcBagFeDcBHgFeDcaHgFeDBaHgFecBaHgFDcBaHgeDcBaHFeDcBagFeDcBHgFeDcaHgFeDBaHgFecBaHgFDcB','399202309.0399.01','8001823739.01008',182"#,
        ),
        (
            r#"DELETE FROM s WHERE v LIKE 'v1%'"#,
            r#"-> 800,404665,1468,80100.0,899,'B807,Bc907,BcD1007,c407,cD507,cD207,cDe607,cDe307,D7','00.0','16081209.0aHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcB','399202309.0399.01','8001823739.01008',0"#,
        ),
        (
            r#"DELETE FROM s WHERE n <> 505"#,
            r#"-> 1,505,3,30.5,1,NULL,'00.0',NULL,'399202309.0399.01','8001823739.01008',799"#,
        ),
        (
            r#"DELETE FROM s WHERE nosuch"#,
            r#"error: no such column: nosuch -> 800,404665,1468,80100.0,899,'B807,Bc907,BcD1007,c407,cD507,cD207,cDe607,cDe307,D7','00.0','16081209.0aHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcB','399202309.0399.01','8001823739.01008',800"#,
        ),
        (
            r#"UPDATE k SET a = a + 2000"#,
            r#"-> 800,404665,1468,80100.0,899,'B807,Bc907,BcD1007,c407,cD507,cD207,cDe607,cDe307,D7','00.0','16081209.0aHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcB','3991000309.0399.02001','8001823739.01008',399"#,
        ),
        (
            r#"UPDATE k SET a = a + 1000 WHERE a > 200"#,
            r#"-> 800,404665,1468,80100.0,899,'B807,Bc907,BcD1007,c407,cD507,cD207,cDe607,cDe307,D7','00.0','16081209.0aHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcB','399523309.0399.01','8001823739.01008',321"#,
        ),
        (
            r#"UPDATE k SET a = 5000 - a WHERE a < 700"#,
            r#"-> 800,404665,1468,80100.0,899,'B807,Bc907,BcD1007,c407,cD507,cD207,cDe607,cDe307,D7','00.0','16081209.0aHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcB','3991387913.0399.0700','8001823739.01008',276"#,
        ),
        (
            r#"UPDATE k SET a = b || '0'"#,
            r#"error: UNIQUE constraint failed: k.a -> 800,404665,1468,80100.0,899,'B807,Bc907,BcD1007,c407,cD507,cD207,cDe607,cDe307,D7','00.0','16081209.0aHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcB','399202309.0399.01','8001823739.01008',0"#,
        ),
        (
            r#"UPDATE k SET a = NULL WHERE a > 900"#,
            r#"error: NOT NULL constraint failed: k.a -> 800,404665,1468,80100.0,899,'B807,Bc907,BcD1007,c407,cD507,cD207,cDe607,cDe307,D7','00.0','16081209.0aHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcB','399202309.0399.01','8001823739.01008',0"#,
        ),
        (
            r#"UPDATE k SET b = b || b"#,
            r#"-> 800,404665,1468,80100.0,899,'B807,Bc907,BcD1007,c407,cD507,cD207,cDe607,cDe307,D7','00.0','16081209.0aHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcB','399202309.0798.01','8001823739.01008',399"#,
        ),
        (
            r#"DELETE FROM k WHERE b < '0003'"#,
            r#"-> 800,404665,1468,80100.0,899,'B807,Bc907,BcD1007,c407,cD507,cD207,cDe607,cDe307,D7','00.0','16081209.0aHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcB',NULL,'8001823739.01008',399"#,
        ),
        (
            r#"UPDATE q SET b = b + 10"#,
            r#"-> 800,404665,1468,80100.0,899,'B807,Bc907,BcD1007,c407,cD507,cD207,cDe607,cDe307,D7','00.0','16081209.0aHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcB','399202309.0399.01','8005870389.01008',800"#,
        ),
        (
            r#"UPDATE q SET a = a + 0.5"#,
            r#"error: cannot store REAL value in INT column q.a -> 800,404665,1468,80100.0,899,'B807,Bc907,BcD1007,c407,cD507,cD207,cDe607,cDe307,D7','00.0','16081209.0aHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcB','399202309.0399.01','8001823739.01008',0"#,
        ),
        (
            r#"UPDATE q SET b = nullif(b, 3)"#,
            r#"error: NOT NULL constraint failed: q.b -> 800,404665,1468,80100.0,899,'B807,Bc907,BcD1007,c407,cD507,cD207,cDe607,cDe307,D7','00.0','16081209.0aHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcB','399202309.0399.01','8001823739.01008',0"#,
        ),
        (
            r#"UPDATE q SET a = 'x' WHERE b = 4"#,
            r#"error: cannot store TEXT value in INT column q.a -> 800,404665,1468,80100.0,899,'B807,Bc907,BcD1007,c407,cD507,cD207,cDe607,cDe307,D7','00.0','16081209.0aHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcB','399202309.0399.01','8001823739.01008',0"#,
        ),
        (
            r#"DELETE FROM q WHERE b IN (1, 3, 5) AND a > 100"#,
            r#"-> 800,404665,1468,80100.0,899,'B807,Bc907,BcD1007,c407,cD507,cD207,cDe607,cDe307,D7','00.0','16081209.0aHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcBaHgFeDcB','399202309.0399.01','5821458559.01008',218"#,
        ),
    ];
    check(
        &setup,
        &cases,
        Some(
            r#"SELECT count(*), sum(n), sum(length(p)), sum(w), sum(length(v)), group_concat(CASE WHEN n % 100 = 7 THEN p || n END), (SELECT count(*) || total(n) FROM s INDEXED BY s_v WHERE v > 'v2'), (SELECT count(*) || total(n) || group_concat(substr(p, 1, 1), '') FROM (SELECT n, p FROM s INDEXED BY s_wp WHERE w > 160)), (SELECT count(*) || total(a) || total(length(b)) || min(a) FROM k), (SELECT count(*) || total(a * b) || max(a) FROM q), changes() FROM s"#,
        ),
    );
}

/// Aggregates and DISTINCT over the rows that a lookup in an index finds, by all kinds of keys and with
/// conditions that the lookup ensures, or not.
#[test]
fn rows_found_through_an_index_match_sqlite() {
    let setup = [
        r#"CREATE TABLE t(id INTEGER PRIMARY KEY, a TEXT, b INT, c REAL, d, e TEXT COLLATE NOCASE)"#,
        r#"CREATE INDEX t_ab ON t(a, b)"#,
        r#"CREATE INDEX t_cb ON t(c DESC, b)"#,
        r#"CREATE INDEX t_db ON t(d, b, a)"#,
        r#"CREATE INDEX t_e ON t(e, b DESC)"#,
        r#"INSERT INTO t WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 2000) SELECT CASE WHEN i % 50 = 0 THEN i * 4000000007 WHEN i % 51 = 0 THEN -i ELSE i * 7 % 6007 END, CASE i % 9 WHEN 8 THEN NULL ELSE char(65 + i % 9) || printf('%.*c', i % 3, 'x') END, CASE i % 11 WHEN 10 THEN NULL ELSE i % 11 END, (i % 40) / 4.0, CASE i % 7 WHEN 0 THEN 1 WHEN 1 THEN 1.5 WHEN 2 THEN '1' WHEN 3 THEN x'31' WHEN 4 THEN NULL ELSE i % 90 END, CASE i % 6 WHEN 0 THEN 'ab' WHEN 1 THEN 'AB' WHEN 2 THEN 'aB ' WHEN 3 THEN NULL ELSE 'b' || i % 20 END FROM n"#,
        r#"INSERT INTO t VALUES(99999, printf('%.900c', 'L'), 3, 2.5, printf('%.700c', 'L'), 'ab')"#,
        r#"CREATE TABLE w(p TEXT, n INT, v, x REAL, PRIMARY KEY(p, n DESC)) WITHOUT ROWID"#,
        r#"CREATE INDEX w_v ON w(v, x)"#,
        r#"INSERT INTO w SELECT substr(a, 1, 1), id, b, c FROM t WHERE a IS NOT NULL"#,
        r#"CREATE TABLE s(k INTEGER PRIMARY KEY, x TEXT, y INT)"#,
        r#"INSERT INTO s VALUES(1, 'A', 1), (2, 'Bx', 1), (3, 'Cxx', NULL), (4, NULL, 2), (5, 'D', 3), (6, 'A', 1)"#,
    ];
    let cases = [
        (
            r#"SELECT count(*), sum(id), sum(b) FROM t WHERE a = 'A'"#,
            r#"0,NULL,NULL"#,
        ),
        (
            r#"SELECT count(*), min(id), max(b), avg(c) FROM t WHERE a = 'A' AND b = 9"#,
            r#"0,NULL,NULL,NULL"#,
        ),
        (
            r#"SELECT count(*), sum(length(d)), total(id), count(a) FROM t WHERE a = 'A' AND b > 3"#,
            r#"0,NULL,0.0,0"#,
        ),
        (
            r#"SELECT count(*), sum(id), sum(b) FROM t WHERE a = 'A' AND b BETWEEN 2 AND 8 AND a >= 'A'"#,
            r#"0,NULL,NULL"#,
        ),
        (
            r#"SELECT count(*), min(id), max(b), avg(c) FROM t WHERE a = 'A' AND b IS NULL"#,
            r#"0,NULL,NULL,NULL"#,
        ),
        (
            r#"SELECT count(*), sum(length(d)), total(id), count(a) FROM t WHERE a IS NULL"#,
            r#"222,312,16400000614786.0,0"#,
        ),
        (
            r#"SELECT count(*), sum(id), sum(b) FROM t WHERE a > 'F'"#,
            r#"667,54800001924362,2733"#,
        ),
        (
            r#"SELECT count(*), min(id), max(b), avg(c) FROM t WHERE a >= 'Bx' AND a < 'D' AND b <> 4"#,
            r#"365,7,9,4.89931506849315"#,
        ),
        (
            r#"SELECT count(*), sum(length(d)), total(id), count(a) FROM t WHERE a BETWEEN 'B' AND 'C' AND c > 5"#,
            r#"106,150,2200000290297.0,106"#,
        ),
        (
            r#"SELECT count(*), sum(id), sum(b) FROM t WHERE a = 1"#,
            r#"0,NULL,NULL"#,
        ),
        (
            r#"SELECT count(*), min(id), max(b), avg(c) FROM t WHERE a = 'A' AND a = 'B'"#,
            r#"0,NULL,NULL,NULL"#,
        ),
        (
            r#"SELECT count(*), sum(length(d)), total(id), count(a) FROM t WHERE b = 3 AND a = 'Dx' AND id > 500"#,
            r#"17,25,1200000054399.0,17"#,
        ),
        (
            r#"SELECT count(*), sum(id), sum(b) FROM t WHERE c = 2.5"#,
            r#"51,38000000266063,206"#,
        ),
        (
            r#"SELECT count(*), min(id), max(b), avg(c) FROM t WHERE c = 2.5 AND b < 4"#,
            r#"19,-1530,3,2.5"#,
        ),
        (
            r#"SELECT count(*), sum(length(d)), total(id), count(a) FROM t WHERE c > 9 AND c <= 9.5"#,
            r#"100,140,263539.0,89"#,
        ),
        (
            r#"SELECT count(*), sum(id), sum(b) FROM t WHERE c < 1 AND id % 2"#,
            r#"96,246226,401"#,
        ),
        (
            r#"SELECT count(*), min(id), max(b), avg(c) FROM t WHERE c = '2.5'"#,
            r#"51,-1530,9,2.5"#,
        ),
        (
            r#"SELECT count(*), sum(length(d)), total(id), count(a) FROM t WHERE d = 1"#,
            r#"291,291,21000000800721.0,259"#,
        ),
        (
            r#"SELECT count(*), sum(id), sum(b) FROM t WHERE d = '1'"#,
            r#"286,23400000778339,1170"#,
        ),
        (
            r#"SELECT count(*), min(id), max(b), avg(c) FROM t WHERE d = x'31'"#,
            r#"286,-1683,9,4.880244755244755"#,
        ),
        (
            r#"SELECT count(*), sum(length(d)), total(id), count(a) FROM t WHERE d > 80"#,
            r#"630,1386,48000001818140.0,559"#,
        ),
        (
            r#"SELECT count(*), sum(id), sum(b) FROM t WHERE d >= '1' AND d < x'32'"#,
            r#"573,48000001659200,2343"#,
        ),
        (
            r#"SELECT count(*), min(id), max(b), avg(c) FROM t WHERE d = 1.5 AND b = 7 AND a = 'Bx'"#,
            r#"3,1664,7,5.25"#,
        ),
        (
            r#"SELECT count(*), sum(length(d)), total(id), count(a) FROM t WHERE d IS NULL AND b = 5"#,
            r#"26,NULL,6400000077969.0,23"#,
        ),
        (
            r#"SELECT count(*), sum(id), sum(b) FROM t WHERE e = 'AB'"#,
            r#"668,54600001903457,2735"#,
        ),
        (
            r#"SELECT count(*), min(id), max(b), avg(c) FROM t WHERE e = 'ab' AND b > 5"#,
            r#"244,-1734,9,4.743852459016393"#,
        ),
        (
            r#"SELECT count(*), sum(length(d)), total(id), count(a) FROM t WHERE e = 'ab' COLLATE BINARY"#,
            r#"334,1160,54600001001130.0,334"#,
        ),
        (
            r#"SELECT count(*), sum(id), sum(b) FROM t WHERE e COLLATE BINARY = 'AB'"#,
            r#"334,902327,1368"#,
        ),
        (
            r#"SELECT count(*), min(id), max(b), avg(c) FROM t WHERE e > 'b1' AND b = 4"#,
            r#"0,NULL,NULL,NULL"#,
        ),
        (
            r#"SELECT count(*), sum(length(d)), total(id), count(a) FROM t WHERE e IN ('Ab', 'B7', 'ab ')"#,
            r#"1002,2092,112000002868192.0,891"#,
        ),
        (
            r#"SELECT count(*), sum(id), sum(b) FROM t WHERE e = 'ab' AND e COLLATE BINARY <> 'AB'"#,
            r#"334,54600001001130,1367"#,
        ),
        (
            r#"SELECT count(*), min(id), max(b), avg(c) FROM t WHERE a IN ('A', 'Dx', 'A', NULL, 'nosuch')"#,
            r#"222,-1938,9,4.870495495495495"#,
        ),
        (
            r#"SELECT count(*), sum(length(d)), total(id), count(a) FROM t WHERE a IN ('A', 'Dx') AND b IN (1, 2, 9)"#,
            r#"61,88,7800000161090.0,61"#,
        ),
        (
            r#"SELECT count(*), sum(id), sum(b) FROM t WHERE a IN (SELECT x FROM s)"#,
            r#"446,42000001261391,1820"#,
        ),
        (
            r#"SELECT count(*), min(id), max(b), avg(c) FROM t WHERE a IN (SELECT x FROM s WHERE y = 1) AND b = 1"#,
            r#"21,7,1,4.892857142857143"#,
        ),
        (
            r#"SELECT count(*), sum(length(d)), total(id), count(a) FROM t WHERE b IN (1, 2) AND a = 'B' || 'x'"#,
            r#"41,58,400000109584.0,41"#,
        ),
        (
            r#"SELECT count(*), sum(id), sum(b) FROM t WHERE d IN (1, '1', 80, 1.5)"#,
            r#"869,73400002382869,3556"#,
        ),
        (
            r#"SELECT count(*), min(id), max(b), avg(c) FROM t WHERE c IN (0, 0.25, 9.75, '1')"#,
            r#"200,-1479,9,2.75"#,
        ),
        (
            r#"SELECT count(*), sum(length(d)), total(id), count(a) FROM t WHERE (a, b) IN (VALUES ('A', 9), ('Dx', 3), ('A', 9), ('Bx', NULL), (NULL, 1))"#,
            r#"21,29,1200000052784.0,21"#,
        ),
        (
            r#"SELECT count(*), sum(id), sum(b) FROM t WHERE (b, a) IN (VALUES (9, 'A'), (3, 'Dx'))"#,
            r#"21,1200000052784,63"#,
        ),
        (
            r#"SELECT count(*), min(id), max(b), avg(c) FROM t WHERE (a, b) IN (SELECT x, y FROM s)"#,
            r#"21,7,1,4.892857142857143"#,
        ),
        (
            r#"SELECT count(*), sum(length(d)), total(id), count(a) FROM t WHERE (a, a) IN (VALUES ('A', 'A'), ('A', 'B'))"#,
            r#"0,NULL,0.0,0"#,
        ),
        (
            r#"SELECT count(*), sum(id), sum(b) FROM t WHERE (a, id) IN (VALUES ('A', 63), ('Bx', 7))"#,
            r#"1,7,1"#,
        ),
        (
            r#"SELECT count(*), min(id), max(b), avg(c) FROM t WHERE (a, b, id) IN (VALUES ('Bx', 1, 7), ('Bx', 1, 8))"#,
            r#"1,7,1,0.25"#,
        ),
        (
            r#"SELECT count(*), sum(length(d)), total(id), count(a) FROM t WHERE (a, b) IN (VALUES ('A', '9'), ('Dx', 3.0), ('Bx', 1.5))"#,
            r#"21,29,1200000052784.0,21"#,
        ),
        (
            r#"SELECT count(*), sum(id), sum(b) FROM t WHERE (e, b) IN (VALUES ('AB', 1), ('b4', 5))"#,
            r#"62,4800000152669,62"#,
        ),
        (
            r#"SELECT count(*), min(id), max(b), avg(c) FROM t WHERE (e COLLATE BINARY, b) IN (VALUES ('AB', 1), ('b4', 5))"#,
            r#"31,5,1,5.169354838709677"#,
        ),
        (
            r#"SELECT count(*), sum(length(d)), total(id), count(a) FROM t WHERE (d, b) IN (VALUES (1, 3), ('1', 2), (x'31', 4))"#,
            r#"78,78,13000000230552.0,69"#,
        ),
        (
            r#"SELECT count(*), sum(id), sum(b) FROM t WHERE (a, b) = ('A', 9)"#,
            r#"0,NULL,NULL"#,
        ),
        (
            r#"SELECT count(*), min(id), max(b), avg(c) FROM t WHERE (a, b) > ('F', 5) AND a < 'G'"#,
            r#"222,13,9,4.875"#,
        ),
        (
            r#"SELECT count(*), sum(length(d)), total(id), count(a) FROM t WHERE a = 'A' AND (b = 1 OR b = 9)"#,
            r#"0,NULL,0.0,0"#,
        ),
        (
            r#"SELECT count(*), sum(id), sum(b) FROM t WHERE a = 'A' AND b = (SELECT max(y) FROM s) + 6"#,
            r#"0,NULL,NULL"#,
        ),
        (
            r#"SELECT count(*), min(id), max(b), avg(c) FROM t WHERE a = 'A' AND EXISTS (SELECT 1 FROM s WHERE s.y = t.b)"#,
            r#"0,NULL,NULL,NULL"#,
        ),
        (
            r#"SELECT count(*), sum(length(d)), total(id), count(a) FROM t WHERE a = 'A' AND NOT b"#,
            r#"0,NULL,0.0,0"#,
        ),
        (
            r#"SELECT count(*), sum(id), sum(b) FROM t WHERE a = 'A' AND id = 63"#,
            r#"0,NULL,NULL"#,
        ),
        (
            r#"SELECT count(*), min(id), max(b), avg(c) FROM t WHERE a = 'A' AND rowid > 3000"#,
            r#"0,NULL,NULL,NULL"#,
        ),
        (
            r#"SELECT count(*), sum(length(d)), total(id), count(a) FROM t WHERE a LIKE 'A%'"#,
            r#"222,304,18000000577040.0,222"#,
        ),
        (
            r#"SELECT count(*), sum(id), sum(b) FROM t WHERE a = printf('%.900c', 'L')"#,
            r#"1,99999,3"#,
        ),
        (
            r#"SELECT count(*), min(id), max(b), avg(c) FROM t WHERE a LIKE 'L%' AND b = 3"#,
            r#"1,99999,3,2.5"#,
        ),
        (
            r#"SELECT count(*), sum(length(d)), total(id), count(a) FROM t WHERE d > 'K' AND d < 'M'"#,
            r#"1,700,99999.0,1"#,
        ),
        (
            r#"SELECT count(*), sum(id), sum(b) FROM t WHERE a = 'A' AND nosuch = 1"#,
            r#"error: no such column: nosuch"#,
        ),
        (
            r#"SELECT count(*), min(id), max(b), avg(c) FROM t WHERE a = 'A' AND abs(b, 1)"#,
            r#"error: wrong number of arguments to function abs()"#,
        ),
        (
            r#"SELECT count(*), sum(length(d)), total(id), count(a) FROM t WHERE a IN ()"#,
            r#"0,NULL,0.0,0"#,
        ),
        (r#"SELECT count(*) FROM t WHERE a = 'A'"#, r#"0"#),
        (r#"SELECT count(b) FROM t WHERE a = 'A' AND b >= 0"#, r#"0"#),
        (r#"SELECT sum(c) FROM t WHERE a >= 'G'"#, r#"2173.5"#),
        (
            r#"SELECT b, count(*), sum(id) FROM t WHERE a = 'A' GROUP BY b"#,
            r#""#,
        ),
        (
            r#"SELECT a, count(*), sum(b) FROM t WHERE a > 'D' AND b < 3 GROUP BY a"#,
            r#"'Dx',61,61; 'Ex',61,62; 'Fxx',60,60; 'Gx',60,60; 'Hx',60,60"#,
        ),
        (
            r#"SELECT e, count(*) FROM t WHERE e >= 'b1' GROUP BY e"#,
            r#""#,
        ),
        (r#"SELECT DISTINCT b FROM t WHERE a = 'A'"#, r#""#),
        (
            r#"SELECT DISTINCT a FROM t WHERE a > 'F' AND b = 2"#,
            r#"'Fxx'; 'Gx'; 'Hx'"#,
        ),
        (
            r#"SELECT DISTINCT b, c FROM t WHERE c > 9.25 AND b < 2"#,
            r#"0,9.5; 0,9.75; 1,9.5; 1,9.75"#,
        ),
        (
            r#"SELECT count(DISTINCT b), count(DISTINCT id % 10) FROM t WHERE a IN ('A', 'Bx')"#,
            r#"10,10"#,
        ),
        (
            r#"SELECT group_concat(id) FROM (SELECT id FROM t WHERE a = 'Bx' AND b = 1 ORDER BY id)"#,
            r#"'7,237,467,930,1160,1393,1623,1853,2086,2316,2779,3009,3472,3702,4165,4395,4858,5088,5551,5781,400000000700'"#,
        ),
        (
            r#"SELECT count(*) FILTER (WHERE b > 5), sum(b) FILTER (WHERE id > 100) FROM t WHERE a = 'A'"#,
            r#"0,NULL"#,
        ),
        (
            r#"SELECT sum(id) FROM t WHERE c = 2.5 AND d IS NOT NULL HAVING count(*) > 3"#,
            r#"33000000248794"#,
        ),
        (
            r#"SELECT count(*), sum(n), sum(v), sum(x) FROM w WHERE p = 'A'"#,
            r#"222,18000000577040,916,1084.25"#,
        ),
        (
            r#"SELECT count(*), sum(n) FROM w WHERE p = 'A' AND n > 1000"#,
            r#"166,18000000569459"#,
        ),
        (
            r#"SELECT count(*), sum(n) FROM w WHERE p IN ('A', 'C', 'c') AND n < 0"#,
            r#"13,-13923"#,
        ),
        (
            r#"SELECT count(*), sum(n) FROM w WHERE v = 5"#,
            r#"162,12600000444218"#,
        ),
        (
            r#"SELECT count(*), sum(n), min(p) FROM w WHERE v = 5 AND x BETWEEN 1 AND 7"#,
            r#"102,6200000275538,'A'"#,
        ),
        (
            r#"SELECT count(*), sum(n) FROM w WHERE (p, n) IN (VALUES ('A', 63), ('B', 7), ('B', 8))"#,
            r#"2,70"#,
        ),
        (
            r#"SELECT count(*), sum(n) FROM w WHERE (v, x) IN (VALUES (5, 1.25), (5, 4), (6, 1.5))"#,
            r#"15,16660"#,
        ),
        (
            r#"SELECT DISTINCT v FROM w WHERE p = 'B'"#,
            r#"0; 1; 2; 3; 4; 5; 6; 7; 8; 9; NULL"#,
        ),
        (
            r#"SELECT count(*), sum(rowid) FROM w WHERE p = 'A'"#,
            r#"error: no such column: rowid"#,
        ),
    ];
    check(&setup, &cases, None);
}

/// Joins with conditions on one table, which are checked while it is read if they cannot fail: of all
/// kinds, in WHERE and ON, with LEFT JOIN, USING, generated columns, rowids and enclosing queries.
#[test]
fn joins_check_conditions_of_a_table_as_they_read_it_like_sqlite() {
    let setup = [
        r#"CREATE TABLE a(id INTEGER PRIMARY KEY, k INT, s TEXT, r REAL, d, g AS (k % 7))"#,
        r#"CREATE TABLE b(id INTEGER PRIMARY KEY, a INT, s TEXT COLLATE NOCASE, n INT)"#,
        r#"CREATE TABLE c(p TEXT, q INT, s TEXT, PRIMARY KEY(p, q)) WITHOUT ROWID"#,
        r#"INSERT INTO a(id, k, s, r, d) WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 300) SELECT i * 3, i % 23, CASE i % 9 WHEN 0 THEN NULL ELSE '20' || (20 + i % 6) || '-x' END, i / 8.0, CASE i % 5 WHEN 0 THEN NULL WHEN 1 THEN i WHEN 2 THEN 't' || i WHEN 3 THEN x'31' ELSE i / 2.0 END FROM n"#,
        r#"INSERT INTO b WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 400) SELECT i, i * 7 % 900, substr('aBcAbC', 1 + i % 5, 2), i % 11 FROM n"#,
        r#"INSERT INTO c SELECT DISTINCT s, n, 'v' || n FROM b WHERE n < 8"#,
    ];
    let cases = [
        (
            r#"SELECT count(*), sum(a.id), sum(b.id), max(a.s) FROM a JOIN b ON b.a = a.id WHERE a.s LIKE '2023%'"#,
            r#"15,5949,2907,'2023-x'"#,
        ),
        (
            r#"SELECT count(*), sum(a.id), sum(b.id), max(a.s) FROM b JOIN a ON a.id = b.a WHERE a.s LIKE '2023%'"#,
            r#"15,5949,2907,'2023-x'"#,
        ),
        (
            r#"SELECT count(*), sum(a.id), sum(b.id), max(a.s) FROM b LEFT JOIN a ON a.id = b.a WHERE a.s LIKE '2023%'"#,
            r#"15,5949,2907,'2023-x'"#,
        ),
        (
            r#"SELECT count(*), sum(a.id), sum(b.id), max(a.s) FROM a JOIN b ON b.a = a.id WHERE a.s LIKE '%x' AND a.r > 20"#,
            r#"53,36405,12015,'2025-x'"#,
        ),
        (
            r#"SELECT count(*), sum(a.id), sum(b.id), max(a.s) FROM b JOIN a ON a.id = b.a WHERE a.s LIKE '%x' AND a.r > 20"#,
            r#"53,36405,12015,'2025-x'"#,
        ),
        (
            r#"SELECT count(*), sum(a.id), sum(b.id), max(a.s) FROM b LEFT JOIN a ON a.id = b.a WHERE a.s LIKE '%x' AND a.r > 20"#,
            r#"53,36405,12015,'2025-x'"#,
        ),
        (
            r#"SELECT count(*), sum(a.id), sum(b.id), max(a.s) FROM a JOIN b ON b.a = a.id WHERE a.k BETWEEN 3 AND 9 AND b.n <> 4"#,
            r#"37,15030,7290,'2025-x'"#,
        ),
        (
            r#"SELECT count(*), sum(a.id), sum(b.id), max(a.s) FROM b JOIN a ON a.id = b.a WHERE a.k BETWEEN 3 AND 9 AND b.n <> 4"#,
            r#"37,15030,7290,'2025-x'"#,
        ),
        (
            r#"SELECT count(*), sum(a.id), sum(b.id), max(a.s) FROM b LEFT JOIN a ON a.id = b.a WHERE a.k BETWEEN 3 AND 9 AND b.n <> 4"#,
            r#"37,15030,7290,'2025-x'"#,
        ),
        (
            r#"SELECT count(*), sum(a.id), sum(b.id), max(a.s) FROM a JOIN b ON b.a = a.id WHERE a.k IN (1, 5, 22, NULL) AND b.s = 'AB'"#,
            r#"7,3339,1377,'2025-x'"#,
        ),
        (
            r#"SELECT count(*), sum(a.id), sum(b.id), max(a.s) FROM b JOIN a ON a.id = b.a WHERE a.k IN (1, 5, 22, NULL) AND b.s = 'AB'"#,
            r#"7,3339,1377,'2025-x'"#,
        ),
        (
            r#"SELECT count(*), sum(a.id), sum(b.id), max(a.s) FROM b LEFT JOIN a ON a.id = b.a WHERE a.k IN (1, 5, 22, NULL) AND b.s = 'AB'"#,
            r#"7,3339,1377,'2025-x'"#,
        ),
        (
            r#"SELECT count(*), sum(a.id), sum(b.id), max(a.s) FROM b JOIN a ON a.id = b.a WHERE a.d > 100"#,
            r#"79,39375,16425,'2025-x'"#,
        ),
        (
            r#"SELECT count(*), sum(a.id), sum(b.id), max(a.s) FROM b LEFT JOIN a ON a.id = b.a WHERE a.d IS NULL AND b.id < 200"#,
            r#"146,5055,14632,'2025-x'"#,
        ),
        (
            r#"SELECT count(*), sum(a.id), sum(b.id), max(a.s) FROM a JOIN b ON b.a = a.id WHERE a.s IS NOT NULL AND a.g = 3"#,
            r#"16,6345,3735,'2025-x'"#,
        ),
        (
            r#"SELECT count(*), sum(a.id), sum(b.id), max(a.s) FROM b JOIN a ON a.id = b.a WHERE a.rowid > 300 AND a.k < 12"#,
            r#"40,23994,8442,'2025-x'"#,
        ),
        (
            r#"SELECT count(*), sum(a.id), sum(b.id), max(a.s) FROM b LEFT JOIN a ON a.id = b.a WHERE a.k = 4 OR a.r < 3"#,
            r#"19,2910,3630,'2025-x'"#,
        ),
        (
            r#"SELECT count(*), sum(a.id), sum(b.id), max(a.s) FROM a JOIN b ON b.a = a.id WHERE NOT a.k"#,
            r#"5,2139,1077,'2025-x'"#,
        ),
        (
            r#"SELECT count(*), sum(a.id), sum(b.id), max(a.s) FROM b JOIN a ON a.id = b.a WHERE a.d = '1'"#,
            r#"0,NULL,NULL,NULL"#,
        ),
        (
            r#"SELECT count(*), sum(a.id), sum(b.id), max(a.s) FROM b LEFT JOIN a ON a.id = b.a WHERE length(a.s) = 6 AND abs(a.k) > 20"#,
            r#"11,4572,2196,'2025-x'"#,
        ),
        (
            r#"SELECT count(*), sum(a.id), sum(b.id), max(a.s) FROM a JOIN b ON b.a = a.id WHERE a.s || 'y' = '2021-xy'"#,
            r#"23,9861,4623,'2021-x'"#,
        ),
        (
            r#"SELECT count(*), sum(a.id), sum(b.id), max(a.s) FROM b JOIN a ON a.id = b.a WHERE b.s LIKE 'a_' AND b.n % 2"#,
            r#"24,9882,4626,'2025-x'"#,
        ),
        (
            r#"SELECT count(*), sum(a.id), sum(b.id), max(a.s) FROM b LEFT JOIN a ON a.id = b.a WHERE b.s > 'B' AND a.k > 15"#,
            r#"24,10965,4395,'2025-x'"#,
        ),
        (
            r#"SELECT count(*), sum(a.id), sum(b.id), max(a.s) FROM a JOIN b ON b.a = a.id WHERE CASE a.k WHEN 1 THEN b.n ELSE a.r > 30 END"#,
            r#"26,19689,6027,'2025-x'"#,
        ),
        (
            r#"SELECT count(*), sum(a.id), sum(b.id), max(a.s) FROM b JOIN a ON a.id = b.a WHERE a.d + 0 > 50 AND a.id <= 600"#,
            r#"22,8823,4089,'2025-x'"#,
        ),
        (
            r#"SELECT count(*), sum(a.id), sum(b.id), max(a.s) FROM b LEFT JOIN a ON a.id = b.a WHERE a.k = a.g"#,
            r#"40,16578,8154,'2025-x'"#,
        ),
        (
            r#"SELECT count(*), sum(a.id), sum(b.id), max(a.s) FROM a JOIN b ON b.a = a.id WHERE a.s GLOB '202[45]*'"#,
            r#"44,19170,8910,'2025-x'"#,
        ),
        (
            r#"SELECT count(*), sum(a.id), sum(b.id), max(a.s) FROM b JOIN a ON a.id = b.a WHERE a.r = 12.5 OR b.n IS NULL"#,
            r#"1,300,300,'2024-x'"#,
        ),
        (
            r#"SELECT a.id, b.id, a.s FROM a JOIN b ON b.a = a.id AND a.s LIKE '2022%' WHERE b.n = 3"#,
            r#"276,168,'2022-x'; 762,366,'2022-x'"#,
        ),
        (
            r#"SELECT count(*), count(a.id) FROM b LEFT JOIN a ON a.id = b.a AND a.s LIKE '2022%'"#,
            r#"400,22"#,
        ),
        (
            r#"SELECT count(*), count(a.id) FROM b LEFT JOIN a ON a.id = b.a AND a.s LIKE '2022%' AND b.n > 2 WHERE b.s <> 'ab'"#,
            r#"240,10"#,
        ),
        (
            r#"SELECT count(*), sum(b.n) FROM c JOIN b ON b.s = c.p WHERE c.q > 2 AND c.s <> 'v5'"#,
            r#"1600,7960"#,
        ),
        (
            r#"SELECT c.p, c.q, b.id FROM b JOIN c ON c.p = b.s AND c.q = b.n WHERE c.s LIKE 'V%' AND b.id < 30"#,
            r#"'Ab',1,23; 'Ab',2,13; 'Ab',3,3; 'Ab',6,28; 'Ab',7,18; 'Bc',0,11; 'Bc',1,1; 'Bc',5,16; 'Bc',6,6; 'aB',4,15; 'aB',5,5; 'bC',2,24; 'bC',3,14; 'bC',4,4; 'bC',7,29; 'cA',0,22; 'cA',1,12; 'cA',2,2; 'cA',5,27; 'cA',6,17; 'cA',7,7"#,
        ),
        (
            r#"SELECT count(*) FROM a JOIN b USING (id) WHERE s LIKE '2%'"#,
            r#"error: ambiguous column name: s"#,
        ),
        (
            r#"SELECT count(*), sum(id) FROM a JOIN b USING (id) WHERE id % 2 AND a.s LIKE '2%'"#,
            r#"60,12144"#,
        ),
        (
            r#"SELECT k, (SELECT count(*) FROM a x JOIN b ON b.a = x.id WHERE x.k = o.k AND x.s LIKE '202' || (o.k % 5) || '%') FROM a o WHERE id < 40"#,
            r#"1,1; 10,1; 11,0; 12,0; 13,1; 2,2; 3,2; 4,2; 5,1; 6,2; 7,1; 8,0; 9,0"#,
        ),
        (
            r#"SELECT o.id FROM b o WHERE EXISTS (SELECT 1 FROM a JOIN b ON b.a = a.id WHERE a.k + o.n = 25 AND a.r < o.id) AND o.id < 60"#,
            r#"10; 14; 15; 16; 17; 18; 19; 20; 21; 25; 26; 27; 28; 29; 3; 30; 31; 32; 36; 37; 38; 39; 4; 40; 41; 42; 43; 47; 48; 49; 50; 51; 52; 53; 54; 58; 59; 6; 8; 9"#,
        ),
        (
            r#"SELECT a.s, count(*), sum(b.n) FROM a JOIN b ON b.a = a.id WHERE a.s LIKE '202%' GROUP BY a.s"#,
            r#"'2020-x',15,77; '2021-x',23,113; '2022-x',22,110; '2023-x',15,69; '2024-x',22,110; '2025-x',22,110"#,
        ),
        (
            r#"SELECT a.rowid, b.rowid, a.k FROM a JOIN b ON b.a = a.id WHERE a.k > 20 AND b.n > 5"#,
            r#"273,39,22; 342,306,22; 549,207,22; 63,9,21; 66,138,22; 756,108,22"#,
        ),
        (
            r#"SELECT x.id, y.id FROM a x JOIN a y ON y.id = x.id + 3 WHERE x.k = 3 AND y.s LIKE '2024%'"#,
            r#"423,426; 837,840; 9,12"#,
        ),
        (
            r#"SELECT count(*) FROM a JOIN b ON b.a = a.id WHERE a.s LIKE '2023%' AND nosuch(a.k)"#,
            r#"error: no such function: nosuch"#,
        ),
        (
            r#"SELECT count(*) FROM a JOIN b ON b.a = a.id WHERE a.s LIKE '2023%' AND a.nosuch"#,
            r#"error: no such column: a.nosuch"#,
        ),
    ];
    check(&setup, &cases, None);
}

/// How the entries of an index compare is worked out once for the built-in collations. A query that
/// brings collations of its own under the same names must neither use nor change that.
#[test]
fn a_query_with_its_own_collations_does_not_affect_others() {
    let mut conn = SqliteConnection::open_in_memory(ConnectionOptions::default()).unwrap();
    conn.execute(
        "CREATE TABLE t(id INTEGER PRIMARY KEY, k TEXT COLLATE NOCASE);
         CREATE INDEX tk ON t(k);
         INSERT INTO t(k) VALUES ('Apple'), ('avocado'), ('banana'), ('apple');",
    )
    .unwrap();
    let image = conn.to_bytes();
    let open = || {
        let options = xdb_sqlite::OpenOptions::default();
        xdb_sqlite::open_database_from_bytes(&image, None, None, options).unwrap()
    };
    let usual = xdb_sqlite::QueryOptions::default();
    let mut own = xdb_sqlite::QueryOptions::default();
    let first_letter = |s: &[u8]| s.first().map(u8::to_ascii_lowercase);
    let same_letter = move |a: &[u8], b: &[u8]| first_letter(a).cmp(&first_letter(b));
    own.collations.register("NOCASE", Arc::new(same_letter));

    let ids = |db: &xdb_sqlite::SqliteDatabase, options: &xdb_sqlite::QueryOptions| {
        let sql = "SELECT id FROM t INDEXED BY tk WHERE k = 'APPLE' ORDER BY id";
        let params = xdb_sqlite::QueryParams::empty();
        let rows = db.query_with_options(sql, &params, options).unwrap().rows;
        rows.iter()
            .map(|row| row[0].as_i64().unwrap())
            .collect::<Vec<_>>()
    };
    for own_first in [false, true] {
        let db = open();
        for own_turn in [own_first, !own_first, own_first, !own_first] {
            match own_turn {
                true => assert_eq!(ids(&db, &own), [1, 2, 4]),
                false => assert_eq!(ids(&db, &usual), [1, 4]),
            }
        }
    }
}

/// The rows of a `WITH` table named in one place are handed to their reader instead of copied. Any
/// other table must still have its rows for the next reader, and `MATERIALIZED` ones the same.
#[test]
fn with_tables_can_be_read_once_or_more() {
    let mut conn = SqliteConnection::open_in_memory(ConnectionOptions::default()).unwrap();
    conn.execute("CREATE TABLE t(a INT); INSERT INTO t VALUES (1), (3)")
        .unwrap();
    let with = "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 5), \
                d AS (SELECT i * 2 AS x FROM n), \
                r AS MATERIALIZED (SELECT i, random() AS v FROM n)";
    for (query, expected) in [
        ("SELECT sum(x) FROM d", 30),
        ("SELECT count(*) FROM (SELECT * FROM d)", 5),
        ("SELECT sum(i) FROM n JOIN t ON t.a = n.i", 4),
        ("SELECT count(*) FROM d a JOIN d b ON a.x = b.x", 5),
        ("SELECT count(*) FROM d FULL JOIN n ON d.x = n.i", 8),
        ("SELECT sum(x) FROM d WHERE x IN (SELECT i FROM n)", 6),
        ("SELECT sum((SELECT count(*) FROM d WHERE x > a)) FROM t", 9),
        (
            "SELECT count(*) FROM (SELECT x FROM d UNION SELECT i FROM n)",
            8,
        ),
        (
            "SELECT count(*) FROM r a JOIN r b ON a.i = b.i AND a.v = b.v",
            5,
        ),
    ] {
        let got = conn.execute(&format!("{with} {query}")).unwrap();
        assert_eq!(got.rows[0][0].as_i64(), Some(expected), "{query}");
    }
}

/// `(a, b) > (1, 2)` starts behind the entry `1, 2` of an index on `a` and `b`, not at the first one
/// with `a = 1`. The rowid counts as the last column of an index.
#[test]
fn row_values_bound_more_than_one_column_of_an_index() {
    let meter = Arc::new(BudgetMeter::new(ResourceLimits::default()));
    let mut conn = SqliteConnection::open_in_memory(ConnectionOptions {
        meter: Some(meter.clone()),
        ..ConnectionOptions::default()
    })
    .unwrap();
    conn.execute(
        "CREATE TABLE t(id INTEGER PRIMARY KEY, a INT, b INT, c TEXT);
         INSERT INTO t WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM n WHERE i < 5999)
         SELECT i + 1, i % 3, CASE WHEN i % 100 = 0 THEN NULL ELSE i % 1000 END, 'c' || i FROM n;
         CREATE INDEX t_a ON t(a);
         CREATE INDEX t_ba ON t(b DESC, a DESC);",
    )
    .unwrap();
    let mut steps = |sql: &str, expected: &[i64]| {
        let before = meter.usage().steps;
        let got = conn.execute(sql).unwrap();
        let ids: Vec<i64> = got.rows.iter().map(|r| r[0].as_i64().unwrap()).collect();
        assert_eq!(ids, expected, "{sql}");
        meter.usage().steps - before
    };
    // There are 2,000 rows with each value of `a`, and six with each value of `b`.
    for (sql, expected) in [
        (
            "SELECT id FROM t WHERE (a, id) > (1, 5900) ORDER BY a, id LIMIT 3",
            [5903, 5906, 5909],
        ),
        (
            "SELECT id FROM t WHERE (a, id) <= (1, 5900) ORDER BY a DESC, id DESC LIMIT 3",
            [5900, 5897, 5894],
        ),
        (
            "SELECT id FROM t WHERE a >= 1 AND (a > 1 OR id >= 5900) ORDER BY a, id LIMIT 3",
            [5900, 5903, 5906],
        ),
        (
            "SELECT id FROM t WHERE a = 1 AND id > 5900 ORDER BY id LIMIT 3",
            [5903, 5906, 5909],
        ),
    ] {
        let used = steps(sql, &expected);
        assert!(used < 400, "{used} steps for {sql}");
    }
    steps(
        "SELECT id FROM t WHERE (b, a) > (998, 1) ORDER BY b, a, id LIMIT 5",
        &[999, 3999, 1000, 4000, 2000],
    );
    // Nothing is known about the rows with `a = 2` if one of the values is NULL.
    steps("SELECT id FROM t WHERE (a, id) > (2, NULL)", &[]);
    steps(
        "SELECT count(*) FROM t WHERE (b, a) < (1, 2) OR b IS NULL",
        &[64],
    );
}

/// The columns of a joined row go into the result without being copied, but only where nothing
/// reads them again: another column, an expression, or another row with the same part.
#[test]
fn joined_rows_give_away_only_what_is_not_read_again() {
    let mut conn = SqliteConnection::open_in_memory(ConnectionOptions::default()).unwrap();
    conn.execute(
        "CREATE TABLE a(id INTEGER PRIMARY KEY, name TEXT);
         CREATE TABLE b(id INTEGER PRIMARY KEY, a_id INT, note TEXT);
         INSERT INTO a VALUES (1, 'one'), (2, 'two'), (3, 'three');
         INSERT INTO b VALUES (1, 2, 'p'), (2, 1, 'q'), (3, 2, 'r'), (4, 9, 's'), (5, 2, 't');",
    )
    .unwrap();
    for (sql, expected) in [
        (
            "SELECT a.name, b.note || a.name, a.name, b.note FROM b JOIN a ON a.id = b.a_id",
            "two,ptwo,two,p;one,qone,one,q;two,rtwo,two,r;two,ttwo,two,t",
        ),
        (
            "SELECT upper(b.note), a.name, b.note FROM b LEFT JOIN a ON a.id = b.a_id",
            "P,two,p;Q,one,q;R,two,r;S,-,s;T,two,t",
        ),
        (
            "SELECT DISTINCT a.name, length(a.name) FROM b JOIN a ON a.id = b.a_id",
            "two,3;one,3",
        ),
        (
            "SELECT x.name, (SELECT count(*) FROM b WHERE b.a_id = x.id), x.name || y.name
             FROM a x JOIN a y ON y.id = x.id + 1",
            "one,1,onetwo;two,3,twothree",
        ),
        (
            "SELECT (SELECT group_concat(b.note || z.name, '+') FROM b JOIN a ON a.id = b.a_id
                     WHERE a.id = z.id), z.name FROM a z",
            "qone,one;ptwo+rtwo+ttwo,two;-,three",
        ),
        (
            "SELECT name, note, n + 1 FROM a JOIN (SELECT a_id, note, 6 AS n FROM b) ON a_id = id
             ORDER BY note DESC LIMIT 2",
            "two,t,7;two,r,7",
        ),
    ] {
        let got = conn.execute(sql).unwrap();
        let text = |v: &SqlValue| match v {
            SqlValue::Null => "-".to_string(),
            SqlValue::Int(i) => i.to_string(),
            SqlValue::Text(t) => String::from_utf8(t.to_vec()).unwrap(),
            other => panic!("{other:?}"),
        };
        let row = |r: &Vec<SqlValue>| r.iter().map(text).collect::<Vec<_>>().join(",");
        let rows: Vec<String> = got.rows.iter().map(row).collect();
        assert_eq!(rows.join(";"), expected, "{sql}");
    }
}

/// If an index entry already shows that its row fails a condition, the row is not looked up.
#[test]
fn index_entries_are_checked_before_their_rows_are_looked_up() {
    let meter = Arc::new(BudgetMeter::new(ResourceLimits::default()));
    let mut conn = SqliteConnection::open_in_memory(ConnectionOptions {
        meter: Some(meter.clone()),
        ..ConnectionOptions::default()
    })
    .unwrap();
    conn.execute(
        "CREATE TABLE t(id INTEGER PRIMARY KEY, a INT, r REAL, m, note TEXT);
         INSERT INTO t WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 3000)
         SELECT i, i % 3, CASE WHEN i % 10 = 0 THEN NULL ELSE i % 50 END,
                CASE i % 4 WHEN 0 THEN 'm' || i WHEN 1 THEN i WHEN 2 THEN i / 2.0 END, 'note ' || i
         FROM n;
         CREATE INDEX t_arm ON t(a, r DESC, m);
         CREATE TABLE k(x INT, y TEXT, z INT, w TEXT, PRIMARY KEY(x, y)) WITHOUT ROWID;
         INSERT INTO k SELECT id, 'y' || (id % 7), a, note FROM t;
         CREATE INDEX k_z ON k(z);",
    )
    .unwrap();
    // There are 1,000 rows with each value of `a` and of `z`. Looking up one takes about 20 steps.
    for (condition, expected, most) in [
        ("a = 1 AND id <= 100", [34, 1, 100], 6000),
        ("a IN (0, 2) AND id > 2900", [67, 2901, 3000], 12000),
        (
            "a IN (0, 2) AND r = 7 AND id > 2000",
            [14, 2007, 2957],
            12000,
        ),
        ("a = 1 AND r > 40 AND m > 2500", [48, 148, 2992], 3000),
        ("a = 1 AND m BETWEEN 100 AND 200", [25, 109, 394], 12000),
        ("a = 1 AND m IS NULL", [250, 7, 2995], 12000),
        ("a = 1 AND r IS NULL AND m >= 'm2'", [31, 40, 2980], 7000),
        ("a = 1 AND m <> 5", [749, 1, 2998], 22000),
        ("z = 1 AND x < 50", [17, 1, 49], 5000),
        ("z = 1 AND y = 'y3' AND x < 500", [24, 10, 493], 5000),
    ] {
        let sql = match condition.starts_with('z') {
            true => format!("SELECT count(w), min(x), max(x) FROM k WHERE {condition}"),
            false => format!("SELECT count(note), min(id), max(id) FROM t WHERE {condition}"),
        };
        let before = meter.usage().steps;
        let got = conn.execute(&sql).unwrap();
        let used = meter.usage().steps - before;
        let values: Vec<i64> = got.rows[0].iter().map(|v| v.as_i64().unwrap()).collect();
        assert_eq!(values, expected, "{condition}");
        assert!(used < most, "{used} steps for {condition}");
    }
}

/// Storage checks numbers of all kinds before it makes values of a row.
#[test]
fn conditions_compare_stored_numbers_exactly() {
    let mut conn = SqliteConnection::open_in_memory(ConnectionOptions::default()).unwrap();
    conn.execute(
        "CREATE TABLE t(id INTEGER PRIMARY KEY, r REAL, n);
         INSERT INTO t VALUES (1, 2, 2), (2, 2.5, 2.5), (3, -0.0, 0), (4, 9007199254740993, 9007199254740993),
           (5, 9e999, -9e999), (6, NULL, NULL), (7, 'x', '3'), (8, 1e300, x'32');",
    )
    .unwrap();
    for (condition, expected) in [
        ("r > 2", "2,4,5,7,8"),
        ("r >= 2.5", "2,4,5,7,8"),
        ("r = 2", "1"),
        ("r = 0.0", "3"),
        ("r BETWEEN 2 AND 3", "1,2"),
        ("r < 1e299", "1,2,3,4"),
        ("r <> 2.5", "1,3,4,5,7,8"),
        ("n > 2", "2,4,7,8"),
        ("n >= 2.5", "2,4,7,8"),
        ("n < 0.5", "3,5"),
        ("n > 9007199254740992.0", "4,7,8"),
        ("n = 9007199254740992", ""),
        ("n BETWEEN -1 AND 2", "1,3"),
        ("n IN (2, 2.5, 7) AND r > 2", "2"),
    ] {
        let sql = format!("SELECT group_concat(id) FROM (SELECT id FROM t WHERE {condition})");
        let got = conn.execute(&sql).unwrap();
        let ids = xdb_sql::utf8::text_bytes_of(&got.rows[0][0])
            .unwrap_or_default()
            .into_owned();
        assert_eq!(String::from_utf8(ids).unwrap(), expected, "{condition}");
    }
}

/// The rows of a join or of `WITH` tables go to the table while the query runs. If one of them
/// cannot be added like the others, the ones before it must not have changed.
#[test]
fn rows_of_joins_are_inserted_while_they_are_read() {
    let mut conn = SqliteConnection::open_in_memory(ConnectionOptions::default()).unwrap();
    conn.execute(
        "CREATE TABLE s(id INTEGER PRIMARY KEY, a, b);
         WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 400)
           INSERT INTO s SELECT i, i * 7919 % 401, CASE i % 5 WHEN 0 THEN i || '.0' WHEN 1 THEN i / 4.0
             WHEN 2 THEN x'00ff' WHEN 3 THEN 'text ' || i ELSE NULL END FROM n;",
    )
    .unwrap();
    let tables = [
        "CREATE TABLE t(id INTEGER PRIMARY KEY, a INT, b NUMERIC)",
        "CREATE TABLE t(id INTEGER PRIMARY KEY, a INT UNIQUE, b)",
        "CREATE TABLE t(id INTEGER PRIMARY KEY, a REAL, b TEXT NOT NULL)",
        "CREATE TABLE t(id INTEGER PRIMARY KEY, a TEXT, b); CREATE INDEX t_a ON t(a, b); CREATE INDEX t_b ON t(b DESC)",
        "CREATE TABLE t(id INTEGER PRIMARY KEY, a ANY, b ANY) STRICT",
        "CREATE TABLE t(id INTEGER PRIMARY KEY, a INT, b REAL) STRICT",
    ];
    // Ascending rowids, some that go back, two that are the same, and some that are up to the table.
    let ids = [
        "s.id",
        "NULL",
        "CASE WHEN s.id < 300 THEN s.id ELSE 1000 - s.id END",
        "CASE WHEN s.id = 200 THEN 7 ELSE s.id END",
        "CASE WHEN s.id % 50 = 0 THEN NULL ELSE s.id END",
        "CASE WHEN s.id = 399 THEN 'x' ELSE s.id END",
    ];
    let values = [
        "s.b",
        "CASE WHEN s.id = 390 THEN NULL ELSE s.id END",
        "printf('%0300d', s.a)",
    ];
    let sources = ["s.a", "s.a / 2", "s.a || ''"];
    for table in tables {
        for id in ids {
            for (a, b) in sources.iter().flat_map(|a| values.map(|b| (a, b))) {
                for conflict in ["", "OR IGNORE", "OR REPLACE"] {
                    let query = format!("SELECT {id}, {a}, {b} FROM s JOIN s AS z ON z.id = s.id");
                    let mut insert = |rows: &str| {
                        conn.execute("DROP TABLE IF EXISTS t").unwrap();
                        conn.execute(table).unwrap();
                        let insert = format!("INSERT {conflict} INTO t {rows}");
                        let result = match conn.execute(&insert) {
                            Ok(result) => result.changes.to_string(),
                            Err(error) => error.to_string(),
                        };
                        let rows = run(
                            &mut conn,
                            "SELECT id, typeof(a), a, typeof(b), b FROM t ORDER BY id",
                        );
                        let last = run(
                            &mut conn,
                            "SELECT last_insert_rowid() * (SELECT count(*) > 0 FROM t)",
                        );
                        let check = run(&mut conn, "PRAGMA integrity_check");
                        assert_eq!(check, "'ok'", "{table}: {insert}");
                        (result, rows, last)
                    };
                    // With a limit the rows are collected first.
                    let collected = insert(&format!("{query} LIMIT 1000"));
                    assert!(collected == insert(&query), "{table}: {conflict} {query}");
                }
            }
        }
    }
}

/// Index pages without room for all the entries that belong on them are split with all of these.
#[test]
fn index_pages_are_split_with_many_entries() {
    for page_size in [512, 1024, 4096] {
        for (width, old, new) in [
            (0, 300, 40),
            (0, 3000, 900),
            (30, 900, 2500),
            (90, 40, 1200),
            (400, 200, 200),
        ] {
            // Before, after, between and among the others.
            for key in ["-i", "9000 + i", "4000 + i", "i * 7919 % 9001", "i % 3"] {
                let mut conn =
                    SqliteConnection::open_in_memory(ConnectionOptions::default()).unwrap();
                conn.execute(&format!("PRAGMA page_size = {page_size}"))
                    .unwrap();
                conn.execute("CREATE TABLE t(id INTEGER PRIMARY KEY, k, w)")
                    .unwrap();
                conn.execute("CREATE INDEX t_k ON t(k, w)").unwrap();
                conn.execute("CREATE INDEX t_w ON t(w DESC, k)").unwrap();
                let mut insert = |count: i32, key: &str| {
                    conn.execute(&format!(
                        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < {count})
                         INSERT INTO t(k, w) SELECT {key}, printf('%d%0{width}d', i % 7, i) FROM n"
                    ))
                    .unwrap();
                };
                insert(old, "i * 104729 % 8999");
                insert(new, key);
                let case = format!("{old} and {new} entries of {width} on {page_size}: {key}");
                assert_eq!(run(&mut conn, "PRAGMA integrity_check"), "'ok'", "{case}");
                let count = run(
                    &mut conn,
                    "SELECT count(*), count(DISTINCT id), sum(k) = (SELECT sum(+k) FROM t NOT INDEXED) FROM t INDEXED BY t_k WHERE k IS NOT NULL",
                );
                assert_eq!(count, format!("{0},{0},1", old + new), "{case}");
            }
        }
    }
}
