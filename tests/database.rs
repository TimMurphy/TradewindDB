//! Tests of the engine through its public API.

use std::path::{Path, PathBuf};
use std::time::Duration;

use tradewinddb::{
    Database, Date, Error, FromValue, Interrupter, Prepared, QueryResult, Row, Rows, Timestamp,
    Value,
};

/// A path for a test's database, deleted when dropped.
struct TempFile(PathBuf);

impl TempFile {
    fn new(name: &str) -> Self {
        let name = format!("tradewind-test-{}-{name}.tradewind", std::process::id());
        let path = std::env::temp_dir().join(name);
        let _ = std::fs::remove_file(&path);
        TempFile(path)
    }

    fn log(&self) -> PathBuf {
        let mut log = self.0.clone().into_os_string();
        log.push("-log");
        log.into()
    }

    fn log2(&self) -> PathBuf {
        let mut log = self.log().into_os_string();
        log.push("2");
        log.into()
    }

    fn lock_folder(&self) -> PathBuf {
        let mut folder = self.0.clone().into_os_string();
        folder.push("-lock");
        folder.into()
    }

    fn open(&self) -> Database {
        Database::open(&self.0).unwrap()
    }
}

impl AsRef<Path> for TempFile {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn int(i: i64) -> Value {
    Value::Integer(i)
}

fn text(s: &str) -> Value {
    Value::Text(s.into())
}

fn rows(db: &mut Database, sql: &str) -> Vec<Vec<Value>> {
    match db.execute(sql) {
        Ok(QueryResult::Rows { rows, .. }) => rows,
        other => panic!("{sql}: {other:?}"),
    }
}

/// Creates `t (id INTEGER NOT NULL, name TEXT, ok BOOLEAN)` with four rows.
fn sample(file: &TempFile) -> Database {
    let mut db = file.open();
    let created = db.execute("CREATE TABLE t (id INTEGER NOT NULL, name TEXT, ok BOOLEAN)");
    assert_eq!(created.unwrap(), QueryResult::TableCreated);
    let inserted = db.execute(
        "INSERT INTO t VALUES (1, 'one', TRUE), (2, 'two', FALSE), (3, NULL, NULL), (-4, '', TRUE)",
    );
    assert_eq!(inserted.unwrap(), QueryResult::Inserted(4));
    db
}

#[test]
fn select_columns() {
    let file = TempFile::new("select");
    let mut db = sample(&file);
    assert_eq!(
        db.execute("select NAME, Id, id from T where id = 1;")
            .unwrap(),
        QueryResult::Rows {
            columns: vec!["name".into(), "id".into(), "id".into()],
            rows: vec![vec![text("one"), int(1), int(1)]],
        }
    );
    assert_eq!(
        rows(&mut db, "SELECT * FROM t WHERE id = 3"),
        [[int(3), Value::Null, Value::Null]]
    );
}

/// What an expression gives, without a table.
fn value_of(db: &mut Database, expr: &str) -> Result<Value, Error> {
    match db.execute(&format!("SELECT {expr}"))? {
        QueryResult::Rows { mut rows, .. } => {
            assert_eq!((rows.len(), rows[0].len()), (1, 1), "{expr}");
            Ok(rows.remove(0).remove(0))
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn expressions_have_the_right_values() {
    let file = TempFile::new("expressions");
    let mut db = file.open();
    let (yes, no, null) = (Value::Boolean(true), Value::Boolean(false), Value::Null);
    for (expr, expected) in [
        ("1 + 2 * 3 - 4", int(3)),
        ("(1 + 2) * 3", int(9)),
        ("10 - 3 - 2", int(5)),
        ("7 / 2", int(3)),
        ("-7 / 2", int(-3)),
        ("-7 % 2", int(-1)),
        ("7 % -2", int(1)),
        ("100 / 10 / 5", int(2)),
        ("- (1 + 2)", int(-3)),
        ("-9223372036854775808 % -1", int(0)),
        ("1 + NULL", null.clone()),
        ("NULL / 0", null.clone()),
        ("1 + 1 = 2 AND 2 < 3", yes.clone()),
        ("'a' || 'b' || 'c'", text("abc")),
        ("'a' || NULL", null.clone()),
        ("LENGTH('héllo')", int(5)),
        ("length('')", int(0)),
        ("LENGTH(NULL)", null.clone()),
        ("LOWER('ÀBc') || UPPER('éx')", text("ÀbcéX")),
        ("SUBSTR('héllo', 2)", text("éllo")),
        ("SUBSTR('héllo', 2, 3)", text("éll")),
        ("SUBSTR('abc', 0, 2)", text("a")),
        ("SUBSTR('abc', -5, 100)", text("abc")),
        ("SUBSTR('abc', 4)", text("")),
        ("SUBSTR('abc', -9223372036854775808)", text("abc")),
        (
            "SUBSTR('abc', 9223372036854775807, 9223372036854775807)",
            text(""),
        ),
        ("SUBSTR('abc', -9223372036854775808, 3)", text("")),
        ("ABS(-3) + ABS(3)", int(6)),
        ("COALESCE(NULL, NULL, 3, 1 / 0)", int(3)),
        ("COALESCE(NULL)", null.clone()),
        ("2 IN (1, 2)", yes.clone()),
        ("2 IN (1, 3)", no.clone()),
        ("2 IN (1, NULL)", null.clone()),
        ("2 IN (2, NULL)", yes.clone()),
        ("2 NOT IN (1, NULL)", null.clone()),
        ("2 NOT IN (1, 3)", yes.clone()),
        ("NULL IN (1)", null.clone()),
        ("2 BETWEEN 2 AND 3", yes.clone()),
        ("2 BETWEEN 3 AND 1", no.clone()),
        ("2 NOT BETWEEN 3 AND 4", yes.clone()),
        ("2 BETWEEN 3 AND NULL", no.clone()),
        ("2 BETWEEN 1 AND NULL", null.clone()),
        ("'Lisbon' LIKE 'L%b_n'", yes.clone()),
        ("'Lisbon' LIKE 'l%'", no.clone()),
        ("'Lisbon' NOT LIKE '%x%'", yes.clone()),
        ("'50%' LIKE '%!%' ESCAPE '!'", yes.clone()),
        ("'505' LIKE '%!%' ESCAPE '!'", no.clone()),
        ("NULL LIKE 'a'", null.clone()),
        (
            "CASE WHEN 1 = 2 THEN 'a' WHEN NULL THEN 'b' ELSE 'c' END",
            text("c"),
        ),
        (
            "CASE 2 WHEN 1 THEN 'a' WHEN 2 THEN 'b' WHEN 1 / 0 THEN 'c' END",
            text("b"),
        ),
        ("CASE NULL WHEN NULL THEN 1 END", null.clone()),
    ] {
        assert_eq!(value_of(&mut db, expr).unwrap(), expected, "{expr}");
    }

    for expr in [
        "1 / 0",
        "1 % 0",
        "9223372036854775807 + 1",
        "-9223372036854775808 - 1",
        "-9223372036854775808 / -1",
        "9223372036854775807 * 2",
        "-(-9223372036854775808)",
        "ABS(-9223372036854775808)",
        "SUBSTR('a', 1, -1)",
        "'a' LIKE 'a' ESCAPE 'ab'",
        "'a' LIKE 'a!' ESCAPE '!'",
    ] {
        let result = value_of(&mut db, expr);
        assert!(
            matches!(result, Err(Error::Arithmetic(_))),
            "{expr}: {result:?}"
        );
    }
    for (expr, expected) in [
        ("1 + 'a'", "'+' needs a number, but was given TEXT"),
        ("1 || 'a'", "'||' needs TEXT, but was given INTEGER"),
        ("1 IN (1, 'a')", "INTEGER can't be compared with TEXT"),
        (
            "1 BETWEEN 0 AND TRUE",
            "INTEGER can't be compared with BOOLEAN",
        ),
        ("1 LIKE 'a'", "LIKE needs TEXT, but was given INTEGER"),
        (
            "COALESCE(1, 'a')",
            "the results of COALESCE are of different types, INTEGER and TEXT",
        ),
        (
            "CASE WHEN 1 THEN 1 END",
            "WHEN needs BOOLEAN, but was given INTEGER",
        ),
        (
            "CASE 1 WHEN 'a' THEN 1 END",
            "INTEGER can't be compared with TEXT",
        ),
        (
            "CASE WHEN TRUE THEN 1 ELSE 'a' END",
            "the results of CASE are of different types, INTEGER and TEXT",
        ),
        (
            "SUBSTR('a', 'b')",
            "SUBSTR needs INTEGER, but was given TEXT",
        ),
    ] {
        match value_of(&mut db, expr) {
            Err(Error::Type(reason)) => assert_eq!(reason, expected, "{expr}"),
            other => panic!("{expr}: {other:?}"),
        }
    }
    for expr in ["LENGTH('a', 'b')", "SUBSTR('a')", "a", "*"] {
        let result = value_of(&mut db, expr);
        assert!(
            matches!(result, Err(Error::Semantic(_))),
            "{expr}: {result:?}"
        );
    }
}

#[test]
fn queries_can_calculate() {
    let file = TempFile::new("calculate");
    let mut db = sample(&file);
    let result = db.execute("SELECT id * 2 AS double, *, name || '!' FROM t WHERE id + 1 > 3");
    let Ok(QueryResult::Rows {
        columns,
        rows: found,
    }) = result
    else {
        panic!("{result:?}");
    };
    assert_eq!(columns, ["double", "id", "name", "ok", "name || '!'"]);
    assert_eq!(
        found,
        [[int(6), int(3), Value::Null, Value::Null, Value::Null]]
    );

    db.execute("UPDATE t SET id = id * 10 + LENGTH(name) WHERE name LIKE 't%'")
        .unwrap();
    db.execute("INSERT INTO t VALUES (2 + 3, UPPER('a') || 'b', 1 IN (1))")
        .unwrap();
    db.execute("DELETE FROM t WHERE id BETWEEN -4 AND 1")
        .unwrap();
    assert_eq!(
        rows(&mut db, "SELECT id, name FROM t WHERE ok IS NOT NULL"),
        [[int(23), text("two")], [int(5), text("Ab")],]
    );
    // A row that can't be calculated fails the whole statement.
    let result = db.execute("UPDATE t SET id = 10 / (id - 5)");
    assert!(matches!(result, Err(Error::Arithmetic(_))), "{result:?}");
    assert_eq!(rows(&mut db, "SELECT id FROM t WHERE id = 23").len(), 1);

    assert_eq!(
        rows(&mut db, "SELECT 1, 'a' WHERE 1 = 1"),
        [[int(1), text("a")]]
    );
    assert_eq!(rows(&mut db, "SELECT 1 WHERE 1 = 2").len(), 0);
}

#[test]
fn order_by_finds_its_columns() {
    let file = TempFile::new("order");
    let mut db = sample(&file);
    for (query, expected) in [
        ("SELECT id FROM t ORDER BY id", [-4, 1, 2, 3]),
        // NULL comes first, or last if the order is turned around.
        ("SELECT id FROM t ORDER BY name", [3, -4, 1, 2]),
        ("SELECT id FROM t ORDER BY ok DESC, id", [-4, 1, 2, 3]),
        ("SELECT id, name FROM t ORDER BY 2 DESC", [2, 1, -4, 3]),
        // A name by itself is that of a result first, but not inside of an
        // expression.
        (
            "SELECT id, -id AS id2, id * id AS name FROM t ORDER BY name",
            [1, 2, 3, -4],
        ),
        (
            "SELECT id, -id AS name FROM t ORDER BY name || ''",
            [3, -4, 1, 2],
        ),
        (
            "SELECT id FROM t ORDER BY id % 2 = 0, ABS(id) DESC",
            [3, 1, -4, 2],
        ),
        ("SELECT id, * FROM t ORDER BY id", [-4, 1, 2, 3]),
    ] {
        let found: Vec<_> = rows(&mut db, query)
            .into_iter()
            .map(|mut row| row.remove(0))
            .collect();
        assert_eq!(found, expected.map(int), "{query}");
    }
    let found = rows(&mut db, "SELECT id FROM t ORDER BY id LIMIT 1 + 1 OFFSET 1");
    assert_eq!(found, [[int(1)], [int(2)]]);
    assert_eq!(
        rows(&mut db, "SELECT id FROM t LIMIT NULL OFFSET NULL").len(),
        4
    );
    assert_eq!(
        rows(&mut db, "SELECT DISTINCT ok FROM t ORDER BY ok").len(),
        3
    );
    for (query, expected) in [
        ("SELECT id FROM t ORDER BY 2", "no column 2 for ORDER BY"),
        ("SELECT id FROM t ORDER BY 0", "no column 0"),
        (
            "SELECT id AS x, name AS x FROM t ORDER BY x",
            "any of several",
        ),
        ("SELECT id FROM t ORDER BY missing", "missing"),
        ("SELECT DISTINCT id FROM t ORDER BY name", "DISTINCT"),
        ("SELECT id FROM t LIMIT -1", "LIMIT can't be negative"),
        (
            "SELECT id FROM t LIMIT 1 OFFSET -1",
            "OFFSET can't be negative",
        ),
        (
            "SELECT id FROM t LIMIT id",
            "LIMIT can't depend on a column",
        ),
    ] {
        match db.execute(query) {
            Err(Error::Semantic(reason)) => assert!(reason.contains(expected), "{query}: {reason}"),
            other => panic!("{query}: {other:?}"),
        }
    }
}

#[test]
fn queries_can_summarize() {
    let file = TempFile::new("groups");
    let mut db = Database::open(&file.0).unwrap();
    db.execute("CREATE TABLE ships (port TEXT, crew INTEGER, count INTEGER)")
        .unwrap();
    db.execute("INSERT INTO ships VALUES ('Lisbon', 10, 1), ('Porto', 7, 2), (NULL, 3, 3), ('Lisbon', 5, 4), (NULL, NULL, 5)")
        .unwrap();
    for (query, expected) in [
        (
            "SELECT COUNT(*), COUNT(crew), SUM(crew), MIN(port), MAX(crew) FROM ships",
            vec!["5 4 25 Lisbon 10"],
        ),
        (
            "SELECT port, COUNT(*) AS n FROM ships GROUP BY port ORDER BY n DESC, port",
            vec!["NULL 2", "Lisbon 2", "Porto 1"],
        ),
        (
            "SELECT COUNT(*), SUM(crew), MIN(crew) FROM ships WHERE crew > 100",
            vec!["0 NULL NULL"],
        ),
        (
            "SELECT COUNT(*) FROM ships WHERE crew > 100 GROUP BY port",
            vec![],
        ),
        ("SELECT COUNT(*) FROM ships HAVING COUNT(*) > 5", vec![]),
        ("SELECT 1 FROM ships HAVING true", vec!["1"]),
        // Aggregates and keys can be parts of expressions.
        (
            "SELECT LOWER(port) || '!', SUM(crew) * 2 + 1 FROM ships GROUP BY port HAVING port IS NOT NULL ORDER BY -SUM(crew)",
            vec!["lisbon! 31", "porto! 15"],
        ),
        (
            "SELECT crew / 5 + 1 FROM ships WHERE crew > 0 GROUP BY crew / 5 ORDER BY 1",
            vec!["1", "2", "3"],
        ),
        // A chain can go on after a key, and the longest key counts.
        (
            "SELECT crew + count + 1, COUNT(*) FROM ships WHERE crew > 5 GROUP BY crew + count ORDER BY 1",
            vec!["10 1", "12 1"],
        ),
        (
            "SELECT crew - count - COUNT(*) * 2, crew - count - 1 - 3 FROM ships WHERE crew > 5 GROUP BY crew - count, crew - count - 1 ORDER BY 1",
            vec!["3 1", "7 5"],
        ),
        (
            "SELECT crew > 5 AND count > 1 AND COUNT(*) = 1 FROM ships WHERE crew > 5 GROUP BY crew > 5 AND count > 1 ORDER BY 1",
            vec!["FALSE", "TRUE"],
        ),
        // Keys can be results, by number or by name, but columns come first.
        (
            "SELECT LENGTH(port) AS l, COUNT(*) FROM ships GROUP BY l ORDER BY l",
            vec!["NULL 2", "5 1", "6 2"],
        ),
        (
            "SELECT LENGTH(port), COUNT(*) FROM ships GROUP BY 1 ORDER BY 1",
            vec!["NULL 2", "5 1", "6 2"],
        ),
        (
            "SELECT COUNT(DISTINCT port), SUM(DISTINCT crew % 5) FROM ships",
            vec!["2 5"],
        ),
        (
            "SELECT DISTINCT COUNT(*) FROM ships GROUP BY port ORDER BY COUNT(*)",
            vec!["1", "2"],
        ),
        // The names of aggregates aren't reserved.
        (
            "SELECT count, MAX(count) FROM ships GROUP BY count ORDER BY count LIMIT 1",
            vec!["1 1"],
        ),
        ("SELECT COUNT(*)", vec!["1"]),
        // Only the whole sum has to fit.
        (
            "SELECT SUM(CASE WHEN crew = 10 THEN 9223372036854775807 ELSE 7 - crew - count END) FROM ships WHERE port IS NOT NULL",
            vec!["9223372036854775803"],
        ),
    ] {
        let found = rows(&mut db, query).into_iter().map(|row| {
            row.iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(" ")
        });
        assert_eq!(found.collect::<Vec<_>>(), expected, "{query}");
    }
    for (query, expected) in [
        (
            "SELECT port, COUNT(*) FROM ships",
            "'port' has to be in GROUP BY",
        ),
        (
            "SELECT * FROM ships GROUP BY port",
            "'crew' has to be in GROUP BY",
        ),
        (
            "SELECT port FROM ships GROUP BY port ORDER BY crew",
            "'crew' has to be in GROUP BY",
        ),
        (
            "SELECT port FROM ships GROUP BY port HAVING crew > 1",
            "'crew' has to be in GROUP BY",
        ),
        (
            "SELECT port FROM ships WHERE COUNT(*) > 1",
            "COUNT can only be used",
        ),
        (
            "SELECT COUNT(*) FROM ships GROUP BY SUM(crew)",
            "SUM can only be used",
        ),
        (
            "SELECT COUNT(*) AS n FROM ships GROUP BY n",
            "GROUP BY can't use 'n'",
        ),
        (
            "SELECT MAX(crew) FROM ships GROUP BY 1",
            "GROUP BY can't use 'MAX(crew)'",
        ),
        (
            "SELECT SUM(MAX(crew)) FROM ships",
            "SUM can't contain another aggregate",
        ),
        (
            "SELECT port FROM ships GROUP BY 2",
            "no column 2 for GROUP BY",
        ),
        ("UPDATE ships SET crew = MAX(crew)", "MAX can only be used"),
        (
            "INSERT INTO ships (crew) VALUES (COUNT(*))",
            "COUNT can only be used",
        ),
        (
            "SELECT crew FROM ships LIMIT COUNT(*)",
            "COUNT can only be used",
        ),
    ] {
        match db.execute(query) {
            Err(Error::Semantic(reason)) => assert!(reason.contains(expected), "{query}: {reason}"),
            other => panic!("{query}: {other:?}"),
        }
    }
    assert!(matches!(
        db.execute("SELECT SUM(port) FROM ships"),
        Err(Error::Type(_))
    ));
    assert!(matches!(
        db.execute("SELECT 1 FROM ships HAVING COUNT(*)"),
        Err(Error::Type(_))
    ));
    let sum = db.execute("SELECT SUM(9223372036854775807) FROM ships");
    assert!(matches!(sum, Err(Error::Arithmetic(_))), "{sum:?}");
    assert!(matches!(
        db.execute("SELECT SUM(*) FROM ships"),
        Err(Error::Syntax { .. })
    ));
}

#[test]
fn where_uses_three_valued_logic() {
    let file = TempFile::new("where");
    let mut db = sample(&file);
    let cases: &[(&str, &[i64])] = &[
        ("TRUE", &[1, 2, 3, -4]),
        ("NULL", &[]),
        ("ok", &[1, -4]),
        ("NOT ok", &[2]),
        ("ok = NULL", &[]),
        ("NOT (ok = NULL)", &[]),
        ("ok IS NULL", &[3]),
        ("ok IS NOT NULL", &[1, 2, -4]),
        ("ok OR TRUE", &[1, 2, 3, -4]),
        ("(ok AND FALSE) = FALSE", &[1, 2, 3, -4]),
        ("(ok OR FALSE) IS NULL", &[3]),
        ("(ok AND TRUE) IS NULL", &[3]),
        ("name <> 'one'", &[2, -4]),
        ("name = ''", &[-4]),
        ("name >= 'one' AND id != 1", &[2]),
        ("id < 2", &[1, -4]),
        ("id <= 2", &[1, 2, -4]),
        ("id > 2", &[3]),
        ("id = -4 OR id = 2", &[2, -4]),
        ("-id = 4", &[-4]),
        ("-NULL IS NULL", &[1, 2, 3, -4]),
    ];
    for (condition, expected) in cases {
        let found = rows(&mut db, &format!("SELECT id FROM t WHERE {condition}"));
        let expected: Vec<_> = expected.iter().map(|&i| vec![int(i)]).collect();
        assert_eq!(found, expected, "{condition}");
    }
}

#[test]
fn insert_with_column_list() {
    let file = TempFile::new("column-list");
    let mut db = sample(&file);
    db.execute("INSERT INTO t (name, id) VALUES ('x', 10)")
        .unwrap();
    assert_eq!(
        rows(&mut db, "SELECT * FROM t WHERE id = 10"),
        [[int(10), text("x"), Value::Null]]
    );
}

#[test]
fn invalid_statements_are_refused() {
    let file = TempFile::new("invalid");
    let mut db = sample(&file);
    let before = rows(&mut db, "SELECT * FROM t");

    let mut check = |sql: &str, matches: fn(&Error) -> bool| {
        let error = db.execute(sql).unwrap_err();
        assert!(matches(&error), "{sql}: {error:?}");
    };
    for sql in [
        "SELECT * FROM missing",
        "SELECT missing FROM t",
        "SELECT * FROM t WHERE missing",
        "CREATE TABLE T (a INTEGER)",
        "CREATE TABLE u (a INTEGER, A TEXT)",
        "INSERT INTO missing VALUES (1)",
        "INSERT INTO t VALUES (1)",
        "INSERT INTO t (id, id) VALUES (1, 1)",
        "INSERT INTO t (missing) VALUES (1)",
        "INSERT INTO t (id) VALUES (id)",
        "UPDATE missing SET id = 1",
        "UPDATE t SET missing = 1",
        "UPDATE t SET id = missing",
        "UPDATE t SET id = 1, id = 2",
        "UPDATE t SET id = 1 WHERE missing",
        "DELETE FROM missing",
        "DELETE FROM t WHERE missing",
    ] {
        check(sql, |e| matches!(e, Error::Semantic(_)));
    }
    for sql in [
        "INSERT INTO t VALUES ('1', NULL, NULL)",
        "INSERT INTO t VALUES (1, 1, NULL)",
        "INSERT INTO t VALUES (1, NULL, 1)",
        "SELECT * FROM t WHERE id",
        "UPDATE t SET id = '1'",
        "UPDATE t SET id = name",
        "UPDATE t SET id = 1 WHERE id",
        "DELETE FROM t WHERE id",
        "SELECT * FROM t WHERE id = '1'",
        "SELECT * FROM t WHERE ok = 1",
        "SELECT * FROM t WHERE NOT id",
        "SELECT * FROM t WHERE ok AND name",
        "SELECT * FROM t WHERE -name = 1",
    ] {
        check(sql, |e| matches!(e, Error::Type(_)));
    }
    for sql in [
        "INSERT INTO t VALUES (NULL, NULL, NULL)",
        "INSERT INTO t (name) VALUES ('x')",
        "UPDATE t SET id = NULL",
    ] {
        check(sql, |e| matches!(e, Error::Constraint(_)));
    }
    check("INSERT INTO t (id) VALUES (-(-9223372036854775808))", |e| {
        matches!(e, Error::Arithmetic(_))
    });
    check("SELEC", |e| matches!(e, Error::Syntax { .. }));

    assert_eq!(rows(&mut db, "SELECT * FROM t"), before);
}

#[test]
fn keys_have_to_be_unique() {
    let file = TempFile::new("keys");
    let mut db = file.open();
    db.execute(
        "CREATE TABLE ships (id INTEGER PRIMARY KEY, name TEXT UNIQUE, port TEXT, berth INTEGER,
         UNIQUE (port, berth))",
    )
    .unwrap();
    db.execute("INSERT INTO ships VALUES (1, 'Argo', 'Lisbon', 1), (2, NULL, 'Lisbon', 2)")
        .unwrap();
    // NULL is never the same as another NULL.
    db.execute("INSERT INTO ships VALUES (3, NULL, 'Lisbon', NULL), (4, NULL, 'Lisbon', NULL)")
        .unwrap();
    let before = rows(&mut db, "SELECT * FROM ships");
    drop(db);
    let mut db = file.open();
    for (sql, columns) in [
        ("INSERT INTO ships (id) VALUES (1)", "column 'id'"),
        ("INSERT INTO ships (id) VALUES (5), (5)", "column 'id'"),
        (
            "INSERT INTO ships (id, name) VALUES (5, 'Argo')",
            "column 'name'",
        ),
        (
            "UPDATE ships SET name = 'Argo' WHERE id = 2",
            "column 'name'",
        ),
        ("UPDATE ships SET name = 'x'", "column 'name'"),
        ("UPDATE ships SET berth = 1", "columns 'port', 'berth'"),
    ] {
        match db.execute(sql) {
            Err(Error::Constraint(message)) => assert!(message.contains(columns), "{message}"),
            other => panic!("{sql}: {other:?}"),
        }
    }
    // The columns of a primary key can't be NULL.
    for sql in [
        "INSERT INTO ships (name) VALUES ('x')",
        "UPDATE ships SET id = NULL WHERE id = 1",
    ] {
        assert!(
            matches!(db.execute(sql), Err(Error::Constraint(_))),
            "{sql}"
        );
    }
    let long = format!(
        "INSERT INTO ships (id, name) VALUES (5, '{}')",
        "x".repeat(998)
    );
    assert!(matches!(db.execute(&long), Err(Error::Limit(_))));
    assert_eq!(rows(&mut db, "SELECT * FROM ships"), before);

    db.execute("UPDATE ships SET id = -id").unwrap();
    db.execute("DELETE FROM ships WHERE name = 'Argo'").unwrap();
    db.execute("INSERT INTO ships VALUES (1, 'Argo', 'Lisbon', 1)")
        .unwrap();
}

#[test]
fn keys_that_make_no_sense_are_refused() {
    let file = TempFile::new("bad-keys");
    let mut db = file.open();
    for (definition, expected) in [
        (
            "a TEXT PRIMARY KEY, b TEXT PRIMARY KEY",
            "more than one primary key",
        ),
        (
            "a TEXT PRIMARY KEY, PRIMARY KEY (a)",
            "more than one primary key",
        ),
        ("a TEXT, UNIQUE (b)", "has no column 'b'"),
        ("a TEXT, UNIQUE (a, a)", "listed twice"),
    ] {
        match db.execute(&format!("CREATE TABLE t ({definition})")) {
            Err(Error::Semantic(message)) => assert!(message.contains(expected), "{message}"),
            other => panic!("{definition}: {other:?}"),
        }
    }
    db.execute("CREATE TABLE t (a TEXT)").unwrap();
}

#[test]
fn indexes_can_be_created_and_dropped() {
    let file = TempFile::new("indexes");
    let mut db = sample(&file);
    let created = db.execute("CREATE INDEX names ON t (name, id)");
    assert_eq!(created.unwrap(), QueryResult::IndexCreated);
    db.execute("CREATE UNIQUE INDEX ids ON t (id)").unwrap();
    let constraint = |db: &mut Database, sql: &str| match db.execute(sql) {
        Err(Error::Constraint(reason)) => reason,
        other => panic!("{sql}: {other:?}"),
    };
    let reason = constraint(&mut db, "INSERT INTO t VALUES (1, 'again', TRUE)");
    assert_eq!(
        reason,
        "two rows of table 't' have the same value in column 'id'"
    );
    db.close().unwrap();

    let mut db = file.open();
    constraint(&mut db, "UPDATE t SET id = 2 WHERE name = 'one'");
    let found = rows(&mut db, "SELECT id FROM t WHERE name = 'two'");
    assert_eq!(found, [[int(2)]]);
    // Rows that are there already can break the rule too. Those with a NULL
    // don't count.
    db.execute("INSERT INTO t VALUES (5, NULL, TRUE)").unwrap();
    db.execute("CREATE UNIQUE INDEX other ON t (name)").unwrap();
    db.execute("DROP INDEX other").unwrap();
    db.execute("INSERT INTO t VALUES (6, 'two', TRUE)").unwrap();
    let reason = constraint(&mut db, "CREATE UNIQUE INDEX other ON t (name)");
    assert!(reason.contains("the same value in column 'name'"));
    db.execute("CREATE INDEX other ON t (name)").unwrap();

    let dropped = db.execute("DROP INDEX ids");
    assert_eq!(dropped.unwrap(), QueryResult::IndexDropped);
    db.execute("INSERT INTO t VALUES (1, 'again', TRUE)")
        .unwrap();

    for (sql, expected) in [
        (
            "CREATE INDEX other ON t (id)",
            "index 'other' already exists",
        ),
        ("CREATE INDEX i ON missing (id)", "missing"),
        ("CREATE INDEX i ON t (missing)", "missing"),
        ("CREATE INDEX i ON t (id, ID)", "listed twice"),
        ("DROP INDEX ids", "there is no index 'ids'"),
    ] {
        match db.execute(sql) {
            Err(Error::Semantic(reason)) => assert!(reason.contains(expected), "{sql}: {reason}"),
            other => panic!("{sql}: {other:?}"),
        }
    }
}

#[test]
fn names_can_be_in_quotes() {
    let file = TempFile::new("quoted-names");
    let mut db = file.open();
    let create = r#"CREATE TABLE "My ""table"", é;" ("select" INTEGER PRIMARY KEY, "A b" TEXT, c INTEGER, "1" DATE)"#;
    db.execute(create).unwrap();
    db.execute(r#"CREATE INDEX "the index" ON "my ""table"", é;" ("a b", C)"#)
        .unwrap();
    // `c` and `C` are the same, and so are "c" and "C".
    db.execute(r#"INSERT INTO "MY ""table"", é;" ("C", "SELECT", "a B") VALUES (3, 1, 'x')"#)
        .unwrap();
    let sql = r#"SELECT t."select", "a b" "from", "c" + 1, "A B"||'"' FROM "my ""table"", é;" AS t WHERE "t".c = 3"#;
    let QueryResult::Rows {
        columns,
        rows: found,
    } = db.execute(sql).unwrap()
    else {
        unreachable!()
    };
    assert_eq!(columns, ["select", "from", "\"c\" + 1", "\"A B\"||'\"'"]);
    assert_eq!(found, [[int(1), text("x"), int(4), text("x\"")]]);
    let sql = r#"WITH "with" AS (SELECT 1 "order") SELECT "order" FROM "with""#;
    assert_eq!(rows(&mut db, sql), [[int(1)]]);

    // A column without a name of its own has capital letters as it was written.
    for sql in [
        "SELECT \"COUNT(*)\" FROM (SELECT COUNT(*) FROM (SELECT 1) y) x",
        "SELECT COUNT(*) FROM (SELECT 1) y ORDER BY \"count(*)\"",
        "SELECT x.\"Count(*)\" FROM (SELECT COUNT(*) FROM (SELECT 1) y) x",
    ] {
        assert_eq!(rows(&mut db, sql), [[int(1)]]);
    }

    // What creates the table again has quotes where they are needed.
    let tables = db.tables().unwrap();
    assert_eq!(tables[0].name, "my \"table\", é;");
    let sql = "CREATE TABLE \"my \"\"table\"\", é;\" (\n  \"select\" INTEGER PRIMARY KEY,\n  \
               \"a b\" TEXT,\n  c INTEGER,\n  \"1\" DATE\n)";
    assert_eq!(tables[0].sql, sql);
    let index = "CREATE INDEX \"the index\" ON \"my \"\"table\"\", é;\" (\"a b\", c)";
    assert_eq!(tables[0].indexes[0].sql, index);
    db.execute(r#"DROP TABLE "my ""table"", é;""#).unwrap();
    db.execute(sql).unwrap();
    db.execute(index).unwrap();
    assert_eq!(db.tables().unwrap(), tables);

    for (sql, expected) in [
        (r#"SELECT "x"#, "name is not closed"),
        (r#"SELECT 1 AS """#, "a name can't be empty"),
        (r#"SELECT 1 "x"y"#, "expected FROM"),
    ] {
        match db.execute(sql) {
            Err(Error::Syntax { message, .. }) => assert!(message.contains(expected), "{message}"),
            other => panic!("{sql}: {other:?}"),
        }
    }
}

#[test]
fn columns_can_have_defaults() {
    let file = TempFile::new("defaults");
    let mut db = file.open();
    db.execute(
        "CREATE TABLE t (id INTEGER PRIMARY KEY, a INTEGER DEFAULT -5 NOT NULL, b TEXT NOT NULL
         DEFAULT 'it''s', c DECIMAL(5, 2) DEFAULT (1 + 1) UNIQUE, d TIMESTAMP DEFAULT
         CURRENT_TIMESTAMP, e DATE DEFAULT (CURRENT_DATE + 1), f REAL)",
    )
    .unwrap();
    let sql = "CREATE TABLE t (\n  id INTEGER PRIMARY KEY,\n  a INTEGER DEFAULT -5 NOT NULL,\n  \
               b TEXT DEFAULT 'it''s' NOT NULL,\n  c DECIMAL(5, 2) DEFAULT (1 + 1) UNIQUE,\n  \
               d TIMESTAMP DEFAULT CURRENT_TIMESTAMP,\n  e DATE DEFAULT (CURRENT_DATE + 1),\n  \
               f REAL\n)";
    for _ in 0..2 {
        assert_eq!(db.tables().unwrap()[0].sql, sql);
        db.close().unwrap();
        db = file.open();
    }

    db.execute("INSERT INTO t (id) VALUES (1)").unwrap();
    db.execute("INSERT INTO t (c, id) SELECT 7, 2").unwrap();
    db.execute("INSERT INTO t VALUES (3, 1, DEFAULT, 3, DEFAULT, DEFAULT, DEFAULT)")
        .unwrap();
    let found = rows(&mut db, "SELECT id, a, b, c, f FROM t ORDER BY id");
    let decimal = |s: &str| Value::Decimal(s.parse().unwrap());
    let its = || text("it's");
    assert_eq!(
        found,
        [
            [int(1), int(-5), its(), decimal("2.00"), Value::Null],
            [int(2), int(-5), its(), decimal("7.00"), Value::Null],
            [int(3), int(1), its(), decimal("3.00"), Value::Null],
        ]
    );
    let sql = "SELECT COUNT(*) FROM t WHERE e - CURRENT_DATE BETWEEN 0 AND 1
               AND d <= CURRENT_TIMESTAMP AND EXTRACT(YEAR FROM d) > 2000";
    assert_eq!(rows(&mut db, sql), [[int(3)]]);

    db.execute("UPDATE t SET b = DEFAULT, a = DEFAULT, f = DEFAULT WHERE id = 3")
        .unwrap();
    let found = rows(&mut db, "SELECT a, b, f FROM t WHERE id = 3");
    assert_eq!(found, [[int(-5), its(), Value::Null]]);
    // The time is the same in the whole statement.
    let insert = Prepared::new(
        "INSERT INTO t (id, c) VALUES (?, 10), (?, 11) RETURNING d, CURRENT_TIMESTAMP",
    )
    .unwrap();
    for ids in [[4, 5], [6, 7]] {
        let result = db.execute_with(&insert, &ids.map(Value::Integer)).unwrap();
        let QueryResult::Rows { rows, .. } = result else {
            unreachable!()
        };
        assert!(rows.iter().flatten().all(|time| *time == rows[0][0]));
        db.execute("DELETE FROM t WHERE id > 3").unwrap();
    }
    let sql = "UPDATE t SET d = DEFAULT WHERE id = 1 RETURNING d = CURRENT_TIMESTAMP";
    assert_eq!(rows(&mut db, sql), [[Value::Boolean(true)]]);

    db.execute("CREATE TABLE u (a INTEGER DEFAULT 4, b TEXT)")
        .unwrap();
    let sql = "INSERT INTO u DEFAULT VALUES RETURNING *";
    assert_eq!(rows(&mut db, sql), [[int(4), Value::Null]]);

    for (sql, expected) in [
        (
            "CREATE TABLE v (a INTEGER DEFAULT 'x')",
            "column 'a' needs INTEGER",
        ),
        (
            "CREATE TABLE v (a INTEGER DEFAULT a)",
            "can't refer to a column",
        ),
        (
            "CREATE TABLE v (a INTEGER DEFAULT (SELECT 1))",
            "can't have a query",
        ),
        ("CREATE TABLE v (a INTEGER DEFAULT 1 / 0)", "expected"),
        ("CREATE TABLE v (a INTEGER DEFAULT (1 / 0))", "zero"),
        ("CREATE TABLE v (a INTEGER DEFAULT COUNT(*))", "COUNT"),
        (
            "CREATE TABLE v (a DECIMAL(2, 1) DEFAULT 100)",
            "DECIMAL(2, 1)",
        ),
        (
            "CREATE TABLE v (a INTEGER DEFAULT ?)",
            "can't have parameters",
        ),
        ("SELECT DEFAULT", "expected"),
        ("UPDATE t SET a = DEFAULT + 1", "expected the end"),
        ("INSERT INTO u (a) DEFAULT VALUES", "expected VALUES"),
    ] {
        let error = db.execute(sql).unwrap_err().to_string();
        assert!(error.contains(expected), "{sql}: {error}");
    }
}

#[test]
fn tables_can_be_altered() {
    let file = TempFile::new("alter-table");
    let mut db = sample(&file);
    let altered = db.execute("ALTER TABLE t ADD COLUMN depth DECIMAL(4, 1) DEFAULT 1.5 NOT NULL");
    assert_eq!(altered.unwrap(), QueryResult::TableAltered);
    db.execute("ALTER TABLE t ADD note TEXT").unwrap();
    db.execute("INSERT INTO t (id, note) VALUES (5, 'new')")
        .unwrap();
    db.execute("UPDATE t SET note = 'changed' WHERE id = 1")
        .unwrap();
    db.execute("ALTER TABLE t DROP COLUMN name").unwrap();
    db.execute("ALTER TABLE t RENAME COLUMN ok TO fine")
        .unwrap();
    db.execute("ALTER TABLE t RENAME id TO number").unwrap();
    db.execute("ALTER TABLE t RENAME TO ships").unwrap();
    db.execute("CREATE INDEX i ON ships (depth, number)")
        .unwrap();
    let altered = db.execute("ALTER INDEX i RENAME TO depths");
    assert_eq!(altered.unwrap(), QueryResult::IndexAltered);

    for _ in 0..2 {
        let decimal = Value::Decimal("1.5".parse().unwrap());
        let yes = Value::Boolean(true);
        let QueryResult::Rows {
            columns,
            rows: found,
        } = db
            .execute("SELECT * FROM ships WHERE number <> 2 ORDER BY number")
            .unwrap()
        else {
            unreachable!()
        };
        assert_eq!(columns, ["number", "fine", "depth", "note"]);
        assert_eq!(
            found,
            [
                [int(-4), yes.clone(), decimal.clone(), Value::Null],
                [int(1), yes, decimal.clone(), text("changed")],
                [int(3), Value::Null, decimal.clone(), Value::Null],
                [int(5), Value::Null, decimal, text("new")],
            ]
        );
        let sql = "SELECT x.c, s.number FROM ships s (a, b, c) JOIN ships x (a, b, c) ON s.a = x.a WHERE s.a = 1";
        assert!(db.execute(sql).is_err());
        let sql = "SELECT x.c, COUNT(*) FROM ships s (a, b, c) JOIN ships x (a, b, c) ON s.c = x.c GROUP BY x.c";
        assert_eq!(rows(&mut db, sql)[0][1], int(25));
        db.close().unwrap();
        db = file.open();
    }
    let sql = "INSERT INTO ships VALUES (6, TRUE, 2, 'all') RETURNING *";
    assert_eq!(rows(&mut db, sql)[0].len(), 4);
    let info = db.tables().unwrap().remove(0);
    assert_eq!(
        info.sql,
        "CREATE TABLE ships (\n  number INTEGER NOT NULL,\n  fine BOOLEAN,\n  \
         depth DECIMAL(4, 1) DEFAULT 1.5 NOT NULL,\n  note TEXT\n)"
    );
    assert_eq!(
        info.indexes[0].sql,
        "CREATE INDEX depths ON ships (depth, number)"
    );

    db.execute("CREATE TABLE u (a INTEGER PRIMARY KEY, b TEXT UNIQUE, c DATE)")
        .unwrap();
    db.execute("CREATE INDEX dates ON u (c)").unwrap();
    for (sql, expected) in [
        (
            "ALTER TABLE missing ADD a INTEGER",
            "there is no table 'missing'",
        ),
        ("ALTER TABLE ships RENAME TO u", "table 'u' already exists"),
        ("ALTER TABLE u RENAME TO u", "table 'u' already exists"),
        ("ALTER TABLE u RENAME a TO b", "already has a column 'b'"),
        ("ALTER TABLE u RENAME x TO y", "has no column 'x'"),
        ("ALTER TABLE u ADD a TEXT", "already has a column 'a'"),
        (
            "ALTER TABLE u ADD d INTEGER PRIMARY KEY",
            "more than one primary key",
        ),
        ("ALTER TABLE u ADD d INTEGER DEFAULT 'x'", "needs INTEGER"),
        (
            "ALTER TABLE u ADD d TEXT DEFAULT ?",
            "can't have parameters",
        ),
        ("ALTER TABLE u DROP a", "because a key has it"),
        ("ALTER TABLE u DROP b", "because a key has it"),
        ("ALTER TABLE u DROP c", "because index 'dates' has it"),
        ("ALTER TABLE u DROP d", "has no column 'd'"),
        (
            "ALTER TABLE ships ADD d TEXT NOT NULL",
            "it can't be NULL and has no default",
        ),
        (
            "ALTER TABLE ships ADD d TEXT DEFAULT 'x' UNIQUE",
            "it is a key",
        ),
        ("ALTER TABLE ships SET d", "expected RENAME, ADD or DROP"),
        (
            "ALTER INDEX dates RENAME TO depths",
            "index 'depths' already exists",
        ),
        (
            "ALTER INDEX missing RENAME TO x",
            "there is no index 'missing'",
        ),
    ] {
        let error = db.execute(sql).unwrap_err().to_string();
        assert!(error.contains(expected), "{sql}: {error}");
    }
    db.execute("CREATE TABLE one (a INTEGER)").unwrap();
    let error = db.execute("ALTER TABLE one DROP a").unwrap_err();
    assert!(error.to_string().contains("the only one"), "{error}");

    // Tables can trade names.
    for sql in [
        "BEGIN",
        "ALTER TABLE u RENAME TO other",
        "ALTER TABLE ships RENAME TO u",
        "ALTER TABLE other RENAME TO ships",
        "INSERT INTO ships VALUES (1, 'x', NULL)",
        "ALTER TABLE ships ADD d INTEGER DEFAULT 7",
        "UPDATE ships SET b = 'y'",
        "COMMIT",
    ] {
        db.execute(sql).unwrap();
    }
    assert_eq!(rows(&mut db, "SELECT COUNT(*) FROM u"), [[int(6)]]);
    let found = rows(&mut db, "SELECT * FROM ships WHERE b = 'y'");
    assert_eq!(found, [[int(1), text("y"), Value::Null, int(7)]]);
}

#[test]
fn tables_can_be_dropped() {
    let file = TempFile::new("drop-table");
    let mut db = sample(&file);
    db.execute("CREATE INDEX names ON t (name)").unwrap();
    let missing = |db: &mut Database, sql: &str| match db.execute(sql) {
        Err(Error::Semantic(reason)) => assert!(reason.contains("there is no"), "{reason}"),
        other => panic!("{sql}: {other:?}"),
    };
    assert_eq!(
        db.execute("DROP TABLE t").unwrap(),
        QueryResult::TableDropped
    );
    missing(&mut db, "SELECT * FROM t");
    missing(&mut db, "DROP TABLE t");
    missing(&mut db, "DROP INDEX names");

    let create = "CREATE TABLE IF NOT EXISTS t (a INTEGER PRIMARY KEY)";
    for _ in 0..2 {
        assert_eq!(db.execute(create).unwrap(), QueryResult::TableCreated);
        let sql = "CREATE INDEX IF NOT EXISTS names ON t (a)";
        assert_eq!(db.execute(sql).unwrap(), QueryResult::IndexCreated);
    }
    db.execute("INSERT INTO t VALUES (1), (2)").unwrap();
    db.close().unwrap();

    let mut db = file.open();
    for sql in [
        "BEGIN",
        "INSERT INTO t VALUES (3)",
        "DROP TABLE t",
        "CREATE TABLE t (b TEXT UNIQUE)",
        "INSERT INTO t VALUES ('x')",
        "DROP TABLE t",
        "CREATE TABLE t (b TEXT UNIQUE)",
        "INSERT INTO t VALUES ('y')",
        "CREATE TABLE u (a INTEGER)",
        "INSERT INTO u VALUES (1)",
        "DROP TABLE u",
    ] {
        db.execute(sql).unwrap();
    }
    assert_eq!(rows(&mut db, "SELECT * FROM t"), [[text("y")]]);
    missing(&mut db, "SELECT * FROM u");
    db.execute("ROLLBACK").unwrap();
    assert_eq!(rows(&mut db, "SELECT * FROM t"), [[int(1)], [int(2)]]);
    db.execute("DROP INDEX names").unwrap();

    for sql in [
        "BEGIN",
        "DROP TABLE t",
        "CREATE TABLE t (b TEXT UNIQUE)",
        "INSERT INTO t VALUES ('y')",
        "COMMIT",
    ] {
        db.execute(sql).unwrap();
    }
    db.close().unwrap();
    let mut db = file.open();
    assert_eq!(rows(&mut db, "SELECT * FROM t"), [[text("y")]]);
    for _ in 0..2 {
        let dropped = db.execute("DROP TABLE IF EXISTS t").unwrap();
        assert_eq!(dropped, QueryResult::TableDropped);
        let dropped = db.execute("DROP INDEX IF EXISTS i").unwrap();
        assert_eq!(dropped, QueryResult::IndexDropped);
    }
    assert!(db.tables().unwrap().is_empty());
}

#[test]
fn only_drop_index_can_be_part_of_a_transaction() {
    let file = TempFile::new("indexes-transaction");
    let mut db = sample(&file);
    db.execute("CREATE UNIQUE INDEX i ON t (id)").unwrap();
    let insert = "INSERT INTO t VALUES (1, 'again', TRUE)";
    for end in ["ROLLBACK", "COMMIT"] {
        db.execute("BEGIN").unwrap();
        db.execute("DROP INDEX i").unwrap();
        assert!(db.execute("SELECT * FROM t WHERE id = 1").is_ok());
        db.execute(insert).unwrap();
        db.execute(end).unwrap();
        assert_eq!(db.execute("DROP INDEX i").is_ok(), end == "ROLLBACK");
        if end == "ROLLBACK" {
            db.execute("CREATE UNIQUE INDEX i ON t (id)").unwrap();
            assert!(db.execute(insert).is_err());
        }
    }
    assert_eq!(rows(&mut db, "SELECT * FROM t WHERE id = 1").len(), 2);

    db.execute("BEGIN").unwrap();
    let result = db.execute("CREATE INDEX i ON t (id)");
    assert!(matches!(result, Err(Error::Semantic(_))), "{result:?}");
    assert!(matches!(db.execute("COMMIT"), Err(Error::Aborted)));
}

#[test]
fn databases_can_be_copied_and_compacted() {
    let file = TempFile::new("original");
    let copy = TempFile::new("a copy");
    let mut db = sample(&file);
    let all = "SELECT * FROM t ORDER BY id";
    let before = rows(&mut db, all);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let private = std::fs::Permissions::from_mode(0o600);
        std::fs::set_permissions(&file, private).unwrap();
    }
    db.back_up(&copy).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |file: &TempFile| std::fs::metadata(file).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&copy), 0o600);
        // Also what new files usually don't get.
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o666)).unwrap();
        let open = TempFile::new("an open copy");
        db.back_up(&open).unwrap();
        assert_eq!(mode(&open), 0o666);
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    // It isn't written over.
    let result = db.back_up(&copy);
    assert!(
        matches!(&result, Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::AlreadyExists),
        "{result:?}"
    );
    db.execute("DELETE FROM t").unwrap();
    db.execute("BEGIN").unwrap();
    assert!(matches!(db.back_up("nowhere"), Err(Error::Semantic(_))));
    assert!(matches!(db.compact(), Err(Error::Semantic(_))));
    db.execute("ROLLBACK").unwrap();

    let mut other = copy.open();
    assert_eq!(rows(&mut other, all), before);
    assert_eq!(other.check().unwrap(), []);
    let values: Vec<_> = (0..2000)
        .map(|i| format!("({i}, 'name {i}', NULL)"))
        .collect();
    other
        .execute(&format!("INSERT INTO t VALUES {}", values.join(", ")))
        .unwrap();
    other.execute("DELETE FROM t WHERE id > 20").unwrap();
    let kept = rows(&mut other, all);
    let size = |file: &TempFile| std::fs::metadata(file).unwrap().len();
    let second = copy.open();
    let full = {
        drop(other);
        drop(second);
        size(&copy)
    };
    let mut other = copy.open();
    let mut second = copy.open();
    assert!(matches!(other.compact(), Err(Error::InUse)));
    second.close().unwrap();
    other.compact().unwrap();
    assert!(size(&copy) < full / 4, "{} of {full}", size(&copy));
    second = copy.open();
    assert_eq!(rows(&mut second, all), kept);
    other
        .execute("INSERT INTO t VALUES (9999, 'new', TRUE)")
        .unwrap();
    assert_eq!(rows(&mut second, all).len(), kept.len() + 1);
    #[cfg(unix)]
    for file in [&file, &copy] {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    other.close().unwrap();
    second.close().unwrap();
    assert_eq!(copy.open().check().unwrap(), []);

    // A log that is there would be taken for one of the copy.
    std::fs::remove_file(&copy).unwrap();
    let mut log = std::ffi::OsString::from(copy.as_ref());
    log.push("-log");
    std::fs::write(&log, "something").unwrap();
    let result = db.back_up(&copy);
    assert!(result.is_err() && !copy.as_ref().exists(), "{result:?}");
    std::fs::remove_file(&log).unwrap();
    db.back_up(&copy).unwrap();
}

/// Tables and indexes from before they had numbers have their old root pages instead.
#[test]
fn old_databases_can_be_compacted() {
    let file = TempFile::new("compact-version-5");
    std::fs::write(&file, include_bytes!("data/version-5")).unwrap();
    let mut db = file.open();
    let read = |db: &mut Database| {
        let tables = db.tables().unwrap();
        let rows = tables.iter().map(|table| {
            let name = &table.name;
            rows(db, &format!("SELECT * FROM {name}"))
        });
        (rows.collect::<Vec<_>>(), tables.clone())
    };
    // Then there are fewer pages than the largest number that something has, which is its
    // old root page. New numbers have to be larger.
    db.execute("DROP TABLE ports").unwrap();
    let before = read(&mut db);
    for round in 0..3 {
        db.compact().unwrap();
        assert_eq!(read(&mut db), before);
        db.execute(&format!("CREATE TABLE new{round} (a INTEGER PRIMARY KEY)"))
            .unwrap();
        assert_eq!(db.check().unwrap(), []);
        db.close().unwrap();
        db = file.open();
        db.execute(&format!("DROP TABLE new{round}")).unwrap();
    }
}

#[test]
fn indexes_can_be_built_again() {
    let file = TempFile::new("reindex");
    let mut db = sample(&file);
    db.execute("CREATE INDEX \"my index\" ON t (name)").unwrap();
    db.execute("CREATE TABLE reindex (\"index\" INTEGER PRIMARY KEY, \"table\" INTEGER UNIQUE)")
        .unwrap();
    for sql in [
        "REINDEX INDEX \"my index\"",
        "reindex table T;",
        "REINDEX TABLE reindex",
    ] {
        assert_eq!(db.execute(sql).unwrap(), QueryResult::Reindexed, "{sql}");
    }
    assert_eq!(db.check().unwrap(), []);
    for sql in [
        "REINDEX INDEX t",
        "REINDEX TABLE \"my index\"",
        "REINDEX INDEX \"REINDEX 3\"",
    ] {
        let result = db.execute(sql);
        assert!(matches!(result, Err(Error::Semantic(_))), "{result:?}");
    }
    for sql in ["REINDEX t", "REINDEX", "REINDEX TABLE"] {
        assert!(
            matches!(db.execute(sql), Err(Error::Syntax { .. })),
            "{sql}"
        );
    }
    db.execute("BEGIN").unwrap();
    let result = db.execute("REINDEX TABLE t");
    assert!(matches!(result, Err(Error::Semantic(_))), "{result:?}");
    assert!(matches!(db.execute("COMMIT"), Err(Error::Aborted)));
}

/// Dropping an index, and failing to create one, gives all of its pages back.
#[test]
fn the_space_of_dropped_indexes_is_used_again() {
    let file = TempFile::new("indexes-space");
    let mut db = file.open();
    db.execute("CREATE TABLE t (n INTEGER, text TEXT)").unwrap();
    // More rows than are added in one commit.
    let values: Vec<_> = (0..5000)
        .map(|n| format!("({n}, '{}{n}')", "x".repeat(100)))
        .collect();
    db.execute(&format!("INSERT INTO t VALUES {}", values.join(", ")))
        .unwrap();
    db.execute("INSERT INTO t VALUES (4999, 'twice')").unwrap();
    let mut sizes = Vec::new();
    for _ in 0..4 {
        db.execute("CREATE INDEX i ON t (text)").unwrap();
        db.execute("DROP INDEX i").unwrap();
        let result = db.execute("CREATE UNIQUE INDEX i ON t (n)");
        assert!(matches!(result, Err(Error::Constraint(_))), "{result:?}");
        db.close().unwrap();
        sizes.push(std::fs::metadata(&file).unwrap().len());
        db = file.open();
    }
    assert_eq!(sizes, [sizes[0]; 4]);
}

#[test]
fn update_changes_matching_rows() {
    let file = TempFile::new("update");
    let mut db = file.open();
    db.execute("CREATE TABLE t (a INTEGER, b INTEGER, name TEXT)")
        .unwrap();
    db.execute("INSERT INTO t VALUES (1, 10, 'x'), (2, 20, 'y'), (NULL, 30, 'z')")
        .unwrap();
    // Every expression sees the row as it was.
    let result = db.execute("UPDATE t SET a = b, b = a, name = NULL WHERE a > 1");
    assert_eq!(result.unwrap(), QueryResult::Updated(1));
    // NULL isn't true, so the third row doesn't match either.
    let result = db.execute("UPDATE t SET name = 'none' WHERE a = 5");
    assert_eq!(result.unwrap(), QueryResult::Updated(0));
    let expected = [
        [int(1), int(10), text("x")],
        [int(20), int(2), Value::Null],
        [Value::Null, int(30), text("z")],
    ];
    assert_eq!(rows(&mut db, "SELECT * FROM t"), expected);

    let result = db.execute("UPDATE t SET b = 0");
    assert_eq!(result.unwrap(), QueryResult::Updated(3));
    drop(db);
    let zeros = rows(&mut file.open(), "SELECT b FROM t WHERE b = 0");
    assert_eq!(zeros.len(), 3);
}

/// Otherwise a large value would be held in memory once for every row.
#[test]
fn an_update_stops_at_the_first_row_that_is_too_large() {
    let file = TempFile::new("update-size");
    let mut db = file.open();
    db.execute("CREATE TABLE t (a INTEGER, name TEXT UNIQUE)")
        .unwrap();
    // Negating the second row's number is an error too.
    db.execute("INSERT INTO t VALUES (1, 'x'), (-9223372036854775808, 'y')")
        .unwrap();
    let long = "z".repeat(1000);
    let error = db
        .execute(&format!("UPDATE t SET a = -a, name = '{long}'"))
        .unwrap_err()
        .to_string();
    assert!(error.contains("bytes"), "{error}");
}

#[test]
fn delete_removes_matching_rows() {
    let file = TempFile::new("delete");
    let mut db = sample(&file);
    let result = db.execute("DELETE FROM t WHERE id = 2");
    assert_eq!(result.unwrap(), QueryResult::Deleted(1));
    assert!(rows(&mut db, "SELECT * FROM t WHERE id = 2").is_empty());
    assert_eq!(rows(&mut db, "SELECT * FROM t").len(), 3);
    drop(db);
    let mut db = file.open();
    let result = db.execute("DELETE FROM t");
    assert_eq!(result.unwrap(), QueryResult::Deleted(3));
    assert!(rows(&mut db, "SELECT * FROM t").is_empty());
    db.execute("INSERT INTO t (id) VALUES (7)").unwrap();
    assert_eq!(rows(&mut db, "SELECT id FROM t"), [[int(7)]]);
}

#[test]
fn updates_and_deletes_can_be_undone() {
    let file = TempFile::new("undo");
    let mut db = file.open();
    db.execute("CREATE TABLE t (id INTEGER NOT NULL, name TEXT)")
        .unwrap();
    let values: Vec<_> = (0..2000).map(|i| format!("({i}, 'x')")).collect();
    db.execute(&format!("INSERT INTO t VALUES {}", values.join(", ")))
        .unwrap();
    let before = rows(&mut db, "SELECT * FROM t");
    let long = "y".repeat(500);
    for end in ["ROLLBACK", "UPDATE t SET id = NULL"] {
        db.execute("BEGIN").unwrap();
        db.execute(&format!("UPDATE t SET name = '{long}'"))
            .unwrap();
        assert_eq!(rows(&mut db, "SELECT id FROM t WHERE name = 'x'").len(), 0);
        db.execute("DELETE FROM t WHERE id > 10").unwrap();
        assert_eq!(rows(&mut db, "SELECT id FROM t").len(), 11);
        if db.execute(end).is_err() {
            db.execute("ROLLBACK").unwrap();
        }
        assert!(rows(&mut db, "SELECT * FROM t") == before);
        drop(db);
        db = file.open();
        assert!(rows(&mut db, "SELECT * FROM t") == before);
    }
}

#[test]
fn deleted_space_is_used_again() {
    let file = TempFile::new("space");
    let mut db = file.open();
    db.execute("CREATE TABLE t (id INTEGER, name TEXT)")
        .unwrap();
    let values = "(1, 'some text'), ".repeat(5000);
    let insert = format!("INSERT INTO t VALUES {values} (2, NULL)");
    let mut size = None;
    for _ in 0..4 {
        db.execute(&insert).unwrap();
        db.close().unwrap();
        let length = std::fs::metadata(&file).unwrap().len();
        assert_eq!(*size.get_or_insert(length), length);
        db = file.open();
        db.execute("DELETE FROM t").unwrap();
    }
}

#[test]
fn failed_statements_leave_nothing_behind() {
    let file = TempFile::new("atomic");
    let mut db = sample(&file);
    // Enough good rows to split pages before reaching the bad one.
    let values = "(5, 'some text', TRUE), ".repeat(5000);
    let sql = format!("INSERT INTO t VALUES {values} (NULL, NULL, NULL)");
    assert!(matches!(db.execute(&sql), Err(Error::Constraint(_))));
    let long = "c".repeat(2000);
    let sql = format!("CREATE TABLE u (a INTEGER, {long} INTEGER)");
    assert!(matches!(db.execute(&sql), Err(Error::Limit(_))));

    for _ in 0..2 {
        assert_eq!(rows(&mut db, "SELECT id FROM t").len(), 4);
        assert!(db.execute("SELECT * FROM u").is_err());
        drop(db);
        db = file.open();
    }
    db.execute("CREATE TABLE u (a INTEGER)").unwrap();
    db.execute("INSERT INTO u VALUES (1)").unwrap();
    assert_eq!(rows(&mut db, "SELECT * FROM u"), [[int(1)]]);
}

#[test]
fn data_survives_reopening() {
    let file = TempFile::new("reopen");
    let mut db = sample(&file);
    // More columns than would fit in one catalog entry.
    let columns: Vec<_> = (0..500).map(|i| format!("column_{i} INTEGER")).collect();
    db.execute(&format!("CREATE TABLE wide ({})", columns.join(", ")))
        .unwrap();
    db.execute("INSERT INTO wide (column_499) VALUES (7)")
        .unwrap();
    for batch in 0..20 {
        let values: Vec<_> = (0..1000)
            .map(|i| format!("({}, 'row', NULL)", 1000 + batch * 1000 + i))
            .collect();
        db.execute(&format!("INSERT INTO t VALUES {}", values.join(", ")))
            .unwrap();
    }
    let before = rows(&mut db, "SELECT * FROM t");
    assert_eq!(before.len(), 20_004);
    drop(db);

    let mut db = file.open();
    assert_eq!(rows(&mut db, "SELECT * FROM t"), before);
    assert_eq!(rows(&mut db, "SELECT column_499 FROM wide"), [[int(7)]]);
    let not_null = db.execute("INSERT INTO t (id) VALUES (NULL)");
    assert!(matches!(not_null, Err(Error::Constraint(_))));
}

#[test]
fn a_database_that_an_older_version_has_open_is_refused() {
    let file = TempFile::new("lock");
    drop(sample(&file));
    // That version keeps the file itself locked.
    let older = std::fs::File::open(&file).unwrap();
    older.lock().unwrap();
    assert!(matches!(Database::open(&file), Err(Error::Locked)));
    assert!(!file.lock_folder().exists());
    // Closing it isn't enough while another test starts a program, which has a
    // copy of every open file for a moment.
    older.unlock().unwrap();
    file.open();
}

#[test]
fn other_files_are_refused_and_left_alone() {
    let file = TempFile::new("foreign");
    let mut zeros_first = vec![0; 8192];
    zeros_first[4096..].fill(b'x');
    let mut one_byte = vec![0; 6000];
    one_byte[5999] = 1;
    for content in [b"hello".to_vec(), vec![b'x'; 10_000], zeros_first, one_byte] {
        std::fs::write(&file, &content).unwrap();
        assert!(matches!(Database::open(&file), Err(Error::Corrupt(_))));
        assert!(std::fs::read(&file).unwrap() == content);
    }
}

#[test]
fn version_1_files_are_refused_with_advice() {
    let file = TempFile::new("version-1");
    let mut content = b"TRADEWND\x01\0\0\0\0\x10\0\0".to_vec();
    content.resize(8192, 0);
    std::fs::write(&file, &content).unwrap();
    let error = Database::open(&file).err().unwrap().to_string();
    assert!(error.contains("recreated"), "{error}");
}

#[test]
fn damaged_files_never_panic() {
    let file = TempFile::new("damage");
    let mut db = sample(&file);
    let values = "(5, 'some text', TRUE), ".repeat(2000);
    db.execute(&format!("INSERT INTO t VALUES {values} (6, NULL, NULL)"))
        .unwrap();
    drop(db);
    let good = std::fs::read(&file).unwrap();

    for length in [1, 4095, 4096, good.len() - 1] {
        std::fs::write(&file, &good[..length]).unwrap();
        let result = Database::open(&file);
        assert!(matches!(result, Err(Error::Corrupt(_))), "{length}");
    }

    // Damage a few bytes at a time, with a simple repeatable generator. Half
    // of the damage goes to the start of a page, where its structure is.
    let mut state = 1u64;
    let mut random = |limit: usize| {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (state >> 33) as usize % limit
    };
    let mut refused = 0;
    for _ in 0..1000 {
        let mut bad = good.clone();
        for _ in 0..=random(4) {
            let page = random(good.len() / 4096);
            let range = if random(2) == 0 { 40 } else { 4096 };
            bad[page * 4096 + random(range)] = random(256) as u8;
        }
        std::fs::write(&file, &bad).unwrap();
        let outcome = Database::open(&file).and_then(|mut db| {
            db.execute("SELECT * FROM t WHERE id = 5")?;
            db.execute("INSERT INTO t VALUES (1, 'x', TRUE)")?;
            db.execute("CREATE TABLE u (a INTEGER)")
        });
        if outcome.is_err() {
            refused += 1;
        }
    }
    assert!(refused > 30, "only {refused} damaged files were noticed");
}

fn ids(db: &mut Database) -> Vec<i64> {
    let rows = rows(db, "SELECT id FROM t");
    rows.iter()
        .map(|row| match row[..] {
            [Value::Integer(id)] => id,
            _ => panic!("{row:?}"),
        })
        .collect()
}

#[test]
fn a_transaction_is_committed_as_a_whole() {
    let file = TempFile::new("commit");
    let mut db = sample(&file);
    assert!(!db.in_transaction());
    assert_eq!(db.execute("BEGIN").unwrap(), QueryResult::Begun);
    assert!(db.in_transaction());
    db.execute("INSERT INTO t (id) VALUES (5)").unwrap();
    db.execute("CREATE TABLE u (a INTEGER)").unwrap();
    db.execute("INSERT INTO u VALUES (1)").unwrap();
    // The transaction sees its own changes.
    assert_eq!(ids(&mut db), [1, 2, 3, -4, 5]);
    assert_eq!(rows(&mut db, "SELECT * FROM u"), [[int(1)]]);
    assert_eq!(db.execute("COMMIT;").unwrap(), QueryResult::Committed);
    assert!(!db.in_transaction());
    drop(db);
    let mut db = file.open();
    assert_eq!(ids(&mut db), [1, 2, 3, -4, 5]);
    assert_eq!(rows(&mut db, "SELECT * FROM u"), [[int(1)]]);
}

#[test]
fn rollback_undoes_everything() {
    let file = TempFile::new("rollback");
    let mut db = sample(&file);
    let many = "(5, 'some text', TRUE), ".repeat(5000);
    for end in ["ROLLBACK", "drop"] {
        db.execute("BEGIN").unwrap();
        db.execute("CREATE TABLE u (a INTEGER)").unwrap();
        db.execute("INSERT INTO u VALUES (1)").unwrap();
        // Enough to split pages, the root included.
        db.execute(&format!("INSERT INTO t VALUES {many} (6, NULL, NULL)"))
            .unwrap();
        assert_eq!(ids(&mut db).len(), 5005);
        if end == "ROLLBACK" {
            assert_eq!(db.execute(end).unwrap(), QueryResult::RolledBack);
        } else {
            drop(db);
            db = file.open();
        }
        assert!(!db.in_transaction());
        assert_eq!(ids(&mut db), [1, 2, 3, -4], "{end}");
        let missing = db.execute("SELECT * FROM u");
        assert!(matches!(missing, Err(Error::Semantic(_))), "{end}");
    }
    // What was undone doesn't get in the way.
    db.execute("CREATE TABLE u (b TEXT)").unwrap();
    db.execute("INSERT INTO u VALUES ('x')").unwrap();
    db.execute("INSERT INTO t (id) VALUES (7)").unwrap();
    drop(db);
    let mut db = file.open();
    assert_eq!(rows(&mut db, "SELECT * FROM u"), [[text("x")]]);
    assert_eq!(ids(&mut db), [1, 2, 3, -4, 7]);
}

#[test]
fn any_error_aborts_a_transaction() {
    let file = TempFile::new("abort");
    let mut db = sample(&file);
    for bad in [
        "INSERT INTO t (id) VALUES (NULL)",
        "INSERT INTO t (id) VALUES ('x')",
        "SELECT * FROM missing",
        "SELEC",
        "BEGIN",
    ] {
        db.execute("BEGIN").unwrap();
        db.execute("INSERT INTO t (id) VALUES (5)").unwrap();
        db.execute("CREATE TABLE u (a INTEGER)").unwrap();
        let error = db.execute(bad).unwrap_err();
        assert!(!matches!(error, Error::Aborted), "{bad}: {error:?}");
        assert!(db.in_transaction());
        for refused in [
            "SELECT * FROM t",
            "INSERT INTO t (id) VALUES (6)",
            "BEGIN",
            "COMMIT",
            "SELEC",
        ] {
            let error = db.execute(refused).unwrap_err();
            assert!(matches!(error, Error::Aborted), "{bad}, {refused}");
        }
        assert_eq!(db.execute("ROLLBACK").unwrap(), QueryResult::RolledBack);
        assert!(!db.in_transaction());
        assert_eq!(ids(&mut db), [1, 2, 3, -4], "{bad}");
        assert!(db.execute("SELECT * FROM u").is_err());
    }
}

#[test]
fn ending_a_transaction_needs_one() {
    let file = TempFile::new("no-transaction");
    let mut db = sample(&file);
    for sql in ["COMMIT", "ROLLBACK"] {
        assert!(matches!(db.execute(sql), Err(Error::Semantic(_))), "{sql}");
        assert!(!db.in_transaction());
    }
    assert_eq!(ids(&mut db), [1, 2, 3, -4]);
}

#[test]
fn a_file_that_only_has_the_name_of_a_log_is_left_alone() {
    let file = TempFile::new("not-a-log");
    drop(sample(&file));
    for log in [file.log(), file.log2()] {
        for content in [
            "x",
            "12:00 started\n",
            &"12:00 started\n".repeat(1000),
            "\0\0\0\0\0\0\0\0important",
            "TRADE",
            &format!("TRADEWAL{}important", "\0".repeat(100_000)),
        ] {
            std::fs::write(&log, content).unwrap();
            let error = Database::open(&file).err().unwrap().to_string();
            assert!(error.contains("damaged"), "{error}");
            assert_eq!(std::fs::read_to_string(&log).unwrap(), content);
        }
        std::fs::remove_file(&log).unwrap();
    }
    assert_eq!(ids(&mut file.open()), [1, 2, 3, -4]);
}

#[test]
fn the_lock_folder_is_only_there_while_it_is_needed() {
    let file = TempFile::new("folder");
    let folder = file.lock_folder();
    let db = sample(&file);
    assert!(folder.is_dir());
    drop(db);
    assert!(!folder.exists());

    // What a killed program left doesn't matter, and nor does damage to it.
    std::fs::create_dir(&folder).unwrap();
    std::fs::write(
        folder.join("state"),
        format!("TRADEWST{}", "x".repeat(1000)),
    )
    .unwrap();
    std::fs::write(folder.join("commit"), "").unwrap();
    assert_eq!(ids(&mut file.open()), [1, 2, 3, -4]);
    assert!(!folder.exists());

    // Somebody else's file is left alone.
    std::fs::create_dir(&folder).unwrap();
    std::fs::write(folder.join("notes"), "important").unwrap();
    assert_eq!(ids(&mut file.open()), [1, 2, 3, -4]);
    assert_eq!(std::fs::read(folder.join("notes")).unwrap(), b"important");
    assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 1);
    std::fs::remove_dir_all(&folder).unwrap();

    // Even if it has the name of one of ours.
    std::fs::create_dir(&folder).unwrap();
    std::fs::write(folder.join("state"), "important").unwrap();
    std::fs::write(folder.join("commit"), "important").unwrap();
    let error = Database::open(&file).err().unwrap().to_string();
    assert!(error.contains("is not TradewindDB's"), "{error}");
    for name in ["state", "commit"] {
        assert_eq!(std::fs::read(folder.join(name)).unwrap(), b"important");
    }
    std::fs::remove_dir_all(&folder).unwrap();

    // So is a file in place of the folder.
    std::fs::write(&folder, "important").unwrap();
    assert!(matches!(Database::open(&file), Err(Error::Io(_))));
    assert_eq!(std::fs::read(&folder).unwrap(), b"important");
    std::fs::remove_file(&folder).unwrap();
}

/// Links could lead to other files, or nowhere.
#[cfg(unix)]
#[test]
fn links_in_place_of_the_lock_folder_are_refused() {
    use std::os::unix::fs::symlink;
    let file = TempFile::new("links");
    drop(sample(&file));
    let folder = file.lock_folder();
    let target = TempFile::new("links-target");
    for exists in [false, true] {
        if exists {
            std::fs::write(&target, "").unwrap();
        }
        symlink(&target, &folder).unwrap();
        assert!(matches!(Database::open(&file), Err(Error::Io(_))));
        std::fs::remove_file(&folder).unwrap();
        for name in ["gate", "state"] {
            std::fs::create_dir(&folder).unwrap();
            symlink(&target, folder.join(name)).unwrap();
            assert!(matches!(Database::open(&file), Err(Error::Io(_))));
            assert_eq!(target.0.exists(), exists);
            assert!(!exists || std::fs::read(&target).unwrap().is_empty());
            std::fs::remove_dir_all(&folder).unwrap();
        }
    }
    assert_eq!(ids(&mut file.open()), [1, 2, 3, -4]);
}

/// Enough changes to fill a log several times.
#[test]
fn both_logs_are_removed_on_closing() {
    let file = TempFile::new("both-logs");
    let mut db = sample(&file);
    let values = vec![format!("(5, '{}')", "x".repeat(900)); 1000].join(", ");
    for _ in 0..8 {
        db.execute(&format!("INSERT INTO t (id, name) VALUES {values}"))
            .unwrap();
    }
    assert!(file.log().exists() && file.log2().exists());
    for log in [file.log(), file.log2()] {
        assert!(std::fs::metadata(log).unwrap().len() < 12_000_000);
    }
    db.close().unwrap();
    assert!(!file.log().exists() && !file.log2().exists());
    assert_eq!(ids(&mut file.open()).len(), 8004);
}

#[test]
fn a_file_that_appears_in_place_of_the_log_is_left_alone() {
    let file = TempFile::new("appears");
    let mut db = file.open();
    std::fs::write(file.log(), "notes").unwrap();
    let error = db.execute("CREATE TABLE t (id INTEGER)");
    assert!(matches!(error, Err(Error::Io(_))), "{error:?}");
    assert_eq!(std::fs::read(file.log()).unwrap(), b"notes");
    std::fs::remove_file(file.log()).unwrap();
    db.execute("CREATE TABLE t (id INTEGER)").unwrap();
}

/// Even databases whose names differ only in the ending have separate logs.
#[test]
fn similar_names_do_not_share_a_log() {
    let first = TempFile::new("similar");
    let second = TempFile(first.0.with_extension("other"));
    let _ = std::fs::remove_file(&second);
    assert_eq!(first.0.extension().unwrap(), "tradewind");
    let (mut a, mut b) = (sample(&first), sample(&second));
    a.execute("INSERT INTO t (id) VALUES (5)").unwrap();
    b.execute("INSERT INTO t (id) VALUES (6)").unwrap();
    assert!(first.0.with_extension("tradewind-log").exists());
    assert!(second.0.with_extension("other-log").exists());
    drop((a, b));
    assert_eq!(ids(&mut first.open()), [1, 2, 3, -4, 5]);
    assert_eq!(ids(&mut second.open()), [1, 2, 3, -4, 6]);
}

#[test]
fn closing_removes_the_log() {
    let file = TempFile::new("log");
    let db = sample(&file);
    let log = file.log();
    assert!(log.exists());
    db.close().unwrap();
    assert!(!log.exists());
    assert_eq!(ids(&mut file.open()), [1, 2, 3, -4]);
}

#[cfg(unix)]
#[test]
fn the_log_is_as_private_as_the_database() {
    use std::os::unix::fs::PermissionsExt;
    let file = TempFile::new("private");
    drop(sample(&file));
    for mode in [0o600, 0o666] {
        std::fs::set_permissions(&file, PermissionsExt::from_mode(mode)).unwrap();
        let mut db = file.open();
        db.execute("INSERT INTO t (id) VALUES (5)").unwrap();
        let log = std::fs::metadata(file.log()).unwrap();
        assert_eq!(log.permissions().mode() & 0o777, mode);
        let folder = std::fs::metadata(file.lock_folder()).unwrap();
        let expected = if mode == 0o600 { 0o700 } else { 0o777 };
        assert_eq!(folder.permissions().mode() & 0o777, expected);
        let state = std::fs::metadata(file.lock_folder().join("state")).unwrap();
        assert_eq!(state.permissions().mode() & 0o777, mode);
    }
}

#[cfg(unix)]
#[test]
fn a_file_with_several_hard_links_is_refused() {
    let file = TempFile::new("link");
    drop(sample(&file));
    let link = TempFile::new("link-2");
    std::fs::hard_link(&file, &link).unwrap();
    for name in [&file, &link] {
        let error = Database::open(name).err().unwrap().to_string();
        assert!(error.contains("hard link"), "{error}");
    }
    std::fs::remove_file(&link).unwrap();
    assert_eq!(ids(&mut file.open()), [1, 2, 3, -4]);
}

#[cfg(unix)]
#[test]
fn an_unreadable_directory_is_reported() {
    use std::os::unix::fs::PermissionsExt;
    let directory = std::env::temp_dir().join(format!("tradewind-test-{}", std::process::id()));
    std::fs::create_dir(&directory).unwrap();
    let file = TempFile(directory.join("t.tradewind"));
    let mut db = sample(&file);
    db.execute("INSERT INTO t (id) VALUES (5)").unwrap();
    drop(db);
    std::fs::set_permissions(&directory, PermissionsExt::from_mode(0o300)).unwrap();
    // An administrator can read it all the same.
    if std::fs::read_dir(&directory).is_err() {
        let mut db = file.open();
        let error = db.execute("INSERT INTO t (id) VALUES (6)").unwrap_err();
        assert!(error.to_string().contains("directory"), "{error}");
        assert!(!file.log().exists());
        // What doesn't need the directory still works.
        assert_eq!(ids(&mut db), [1, 2, 3, -4, 5]);
    }
    std::fs::set_permissions(&directory, PermissionsExt::from_mode(0o700)).unwrap();
    drop(file);
    std::fs::remove_dir(&directory).unwrap();
}

/// Threads add to the same number. There is no arithmetic yet, so each has to
/// read it first, and run its transaction again if another was faster.
#[test]
fn threads_can_change_the_same_row() {
    const THREADS: i64 = 4;
    const TIMES: i64 = 25;
    let file = TempFile::new("threads");
    let mut db = file.open();
    db.execute("CREATE TABLE t (n INTEGER)").unwrap();
    db.execute("INSERT INTO t VALUES (0)").unwrap();
    let add = |db: &mut Database| {
        db.execute("BEGIN")?;
        let found = rows(db, "SELECT n FROM t");
        let [Value::Integer(n)] = found[0][..] else {
            panic!("{found:?}");
        };
        db.execute(&format!("UPDATE t SET n = {}", n + 1))?;
        db.execute("COMMIT")
    };
    std::thread::scope(|scope| {
        for _ in 0..THREADS {
            scope.spawn(|| {
                let mut db = file.open();
                for _ in 0..TIMES {
                    while let Err(e) = add(&mut db) {
                        assert!(matches!(e, Error::Conflict(_)), "{e}");
                        db.execute("ROLLBACK").unwrap();
                    }
                }
            });
        }
    });
    assert_eq!(rows(&mut db, "SELECT n FROM t"), [[int(THREADS * TIMES)]]);
    drop(db);
    assert!(!file.lock_folder().exists());
}

#[test]
fn waiting_for_a_row_can_be_limited() {
    let file = TempFile::new("limit");
    let mut one = sample(&file);
    let mut two = file.open();
    one.execute("BEGIN").unwrap();
    one.execute("DELETE FROM t WHERE id = 1").unwrap();
    two.set_wait_limit(Some(Duration::from_millis(30)));
    let start = std::time::Instant::now();
    let result = two.execute("UPDATE t SET ok = NULL");
    assert!(matches!(result, Err(Error::Timeout)), "{result:?}");
    assert!(start.elapsed() >= Duration::from_millis(30));
    drop(one);
    let result = two.execute("UPDATE t SET ok = NULL");
    assert_eq!(result.unwrap(), QueryResult::Updated(4));
}

/// Opening a named pipe waits until somebody writes to it.
#[cfg(unix)]
#[test]
fn a_pipe_in_the_lock_folder_is_refused() {
    let file = TempFile::new("pipe");
    drop(sample(&file));
    let pipe = file.lock_folder().join("state");
    std::fs::create_dir(file.lock_folder()).unwrap();
    let made = std::process::Command::new("mkfifo").arg(&pipe).status();
    assert!(made.unwrap().success());
    let path = file.0.clone();
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || sender.send(Database::open(path).is_err()));
    assert_eq!(receiver.recv_timeout(Duration::from_secs(20)), Ok(true));
    assert!(pipe.exists());
    std::fs::remove_dir_all(file.lock_folder()).unwrap();
}

#[test]
fn values_can_be_given_as_parameters() {
    let file = TempFile::new("parameters");
    let mut db = file.open();
    db.execute("CREATE TABLE t (a INTEGER PRIMARY KEY, b TEXT, c BOOLEAN)")
        .unwrap();
    let nasty = "'); DROP TABLE t; -- ?1 \0 \u{202e}";
    let insert = "INSERT INTO t VALUES (?, ?, ?), (?, ?, ?)";
    let values = [
        int(1),
        text(nasty),
        Value::Boolean(true),
        int(i64::MIN),
        Value::Null,
        Value::Null,
    ];
    let result = db.execute_with(insert, &values).unwrap();
    assert_eq!(result, QueryResult::Inserted(2));

    let mut select = |sql: &str, values: &[Value]| match db.execute_with(sql, values) {
        Ok(QueryResult::Rows { columns, rows }) => (columns, rows),
        other => panic!("{sql}: {other:?}"),
    };
    let (columns, rows) = select(
        "SELECT a, b, ?1 || b, ?02 FROM t WHERE b = ?1",
        &[text(nasty), Value::Null],
    );
    assert_eq!(columns, ["a", "b", "?1 || b", "?02"]);
    let twice = text(&nasty.repeat(2));
    assert_eq!(rows, [[int(1), text(nasty), twice, Value::Null]]);

    // Every clause can have them, and NULL is equal to nothing.
    let sql = "SELECT b IS NULL, COUNT(*) + ? FROM t WHERE a IN (?, ?) OR b LIKE ? \
               GROUP BY b IS NULL HAVING COUNT(*) > ? ORDER BY COUNT(*) * ?, 1 LIMIT ? OFFSET ?";
    let values = [10, 1, i64::MIN].map(int).into_iter();
    let values = values.chain([text("%"), int(0), int(1), int(1), int(1)]);
    let (_, rows) = select(sql, &values.collect::<Vec<_>>());
    assert_eq!(rows, [[Value::Boolean(true), int(11)]]);
    assert!(
        select("SELECT a FROM t WHERE a = ?", &[Value::Null])
            .1
            .is_empty()
    );

    let result = db.execute_with("UPDATE t SET b = ? WHERE a = ?", &[text("x"), int(1)]);
    assert_eq!(result.unwrap(), QueryResult::Updated(1));
    let result = db.execute_with("DELETE FROM t WHERE b = ?", &[text("x")]);
    assert_eq!(result.unwrap(), QueryResult::Deleted(1));

    for (sql, values, message) in [
        (
            "SELECT ?",
            &[][..],
            "the statement has 1 parameter, but the number of values given is 0",
        ),
        (
            "SELECT ?2",
            &[int(1)],
            "the statement has 2 parameters, but the number of values given is 1",
        ),
        (
            "BEGIN",
            &[int(1)],
            "the statement has 0 parameters, but the number of values given is 1",
        ),
        (
            "SELECT a FROM t WHERE a = ?",
            &[text("1")],
            "type error: INTEGER can't be compared with TEXT",
        ),
        (
            "INSERT INTO t (a) VALUES (?)",
            &[text("1")],
            "type error: column 'a' needs INTEGER, but was given TEXT",
        ),
        (
            "SELECT a FROM t LIMIT ?",
            &[int(-1)],
            "LIMIT can't be negative",
        ),
    ] {
        let error = db.execute_with(sql, values).unwrap_err();
        assert_eq!(error.to_string(), message, "{sql}");
        assert!(!db.in_transaction());
    }
}

#[test]
fn prepared_statements_can_run_many_times() {
    let (file, other) = (TempFile::new("prepared"), TempFile::new("prepared-2"));
    let (mut db, mut other) = (file.open(), other.open());
    let insert = Prepared::new("INSERT INTO t VALUES (?, ?);").unwrap();
    let select = Prepared::new("SELECT * FROM t WHERE a >= ?").unwrap();
    assert_eq!((insert.parameters(), select.parameters()), (2, 1));
    assert!(matches!(
        Prepared::new("SELEC 1"),
        Err(Error::Syntax { .. })
    ));
    assert!(matches!(
        db.execute_with(&select, &[int(1)]),
        Err(Error::Semantic(_))
    ));

    for db in [&mut db, &mut other] {
        db.execute("CREATE TABLE t (a INTEGER, b TEXT)").unwrap();
        for i in 0..5 {
            db.execute_with(&insert, &[int(i), text("x")]).unwrap();
        }
        let result = db.execute_with(&select, &[int(4)]).unwrap();
        let QueryResult::Rows { rows, .. } = result else {
            panic!("{result:?}");
        };
        assert_eq!(rows, [[int(4), text("x")]]);
    }

    // Also if another session has changed the definitions, or in a transaction.
    file.open()
        .execute("CREATE UNIQUE INDEX i ON t (a)")
        .unwrap();
    assert!(matches!(
        db.execute_with(&insert, &[int(4), Value::Null]),
        Err(Error::Constraint(_))
    ));
    let run = |db: &mut Database, sql: &str| {
        let prepared = Prepared::new(sql).unwrap();
        db.execute_with(&prepared, &[])
    };
    run(&mut db, "BEGIN").unwrap();
    db.execute_with(&insert, &[int(5), Value::Null]).unwrap();
    assert!(db.execute_with(&insert, &[int(6)]).is_err());
    assert!(matches!(
        db.execute_with(&select, &[int(0)]),
        Err(Error::Aborted)
    ));
    assert_eq!(run(&mut db, "ROLLBACK").unwrap(), QueryResult::RolledBack);
    assert_eq!(rows(&mut db, "SELECT COUNT(*) FROM t"), [[int(5)]]);
}

/// Losing this would break programs, and nothing else would notice.
#[test]
fn everything_can_be_moved_to_another_thread() {
    fn is_send<T: Send + 'static>() {}
    is_send::<Database>();
    is_send::<Row>();
    is_send::<QueryResult>();
    is_send::<Error>();
    is_send::<tradewinddb::Options>();
    fn is_shared<T: Send + Sync + 'static>() {}
    is_shared::<Prepared>();
    is_shared::<Interrupter>();
    is_shared::<Value>();
    fn rows_are_send(rows: Rows<'static>) -> impl Send {
        rows
    }
    let _ = rows_are_send;
}

#[test]
fn threads_can_share_a_prepared_statement() {
    let file = TempFile::new("shared-prepared");
    let mut db = file.open();
    db.execute("CREATE TABLE t (a INTEGER)").unwrap();
    db.execute("INSERT INTO t VALUES (0)").unwrap();
    // These conflict, and are run again with the same values.
    let update = Prepared::new("UPDATE t SET a = a + ?").unwrap();
    std::thread::scope(|scope| {
        for step in 1..=4 {
            let (file, update) = (&file, &update);
            scope.spawn(move || {
                let mut db = file.open();
                for _ in 0..25 {
                    db.execute_with(update, &[int(step)]).unwrap();
                }
            });
        }
    });
    assert_eq!(rows(&mut db, "SELECT a FROM t"), [[int(250)]]);
}

/// What a query finds, read one row at a time.
fn read(db: &mut Database, sql: &str) -> Vec<Vec<Value>> {
    let rows = db.query(sql, &[]).unwrap();
    rows.map(|row| row.unwrap().into_values()).collect()
}

#[test]
fn rows_can_be_read_one_at_a_time() {
    let file = TempFile::new("rows");
    let mut db = file.open();
    let mut other = file.open();
    db.execute("CREATE TABLE t (a INTEGER PRIMARY KEY, b TEXT)")
        .unwrap();
    let insert = Prepared::new("INSERT INTO t VALUES (?, ?)").unwrap();
    db.execute("BEGIN").unwrap();
    for i in 0..500 {
        db.execute_with(&insert, &[int(i), "x".repeat(50).into()])
            .unwrap();
    }
    db.execute("COMMIT").unwrap();

    // Others can change the rows meanwhile, which makes no difference.
    let mut rows = db.query("SELECT a, b AS text FROM t", &[]).unwrap();
    assert_eq!(rows.columns(), ["a", "text"]);
    for i in 0..500 {
        assert_eq!(rows.next().unwrap().unwrap().get::<i64>("a").unwrap(), i);
        if i == 100 {
            other.execute("UPDATE t SET a = -a - 1").unwrap();
            other.execute("DROP INDEX none").unwrap_err();
            other.execute("CREATE INDEX i ON t (b)").unwrap();
        }
    }
    assert!(rows.next().is_none());
    // That has ended the query, though its rows are still there.
    assert!(rows.next().is_none());
    drop(rows);
    assert_eq!(read(&mut db, "SELECT MAX(a) FROM t"), [[int(-1)]]);

    // Stopping early is fine, and so is never dropping it.
    let mut rows = db.query("SELECT a FROM t ORDER BY a", &[]).unwrap();
    assert_eq!(rows.next().unwrap().unwrap()[0], int(-500));
    drop(rows);
    std::mem::forget(db.query("SELECT a FROM t", &[]).unwrap());
    db.execute("DELETE FROM t WHERE a < -1").unwrap();
    std::mem::forget(db.query("SELECT a FROM t", &[]).unwrap());
    assert_eq!(read(&mut db, "SELECT a FROM t"), [[int(-1)]]);

    // In a transaction, a query sees its changes and doesn't end it.
    db.execute("BEGIN").unwrap();
    db.execute_with(&insert, &[int(7), Value::Null]).unwrap();
    assert_eq!(read(&mut db, "SELECT a FROM t").len(), 2);
    drop(db.query("SELECT a FROM t", &[]).unwrap());
    db.execute("COMMIT").unwrap();
    assert_eq!(read(&mut other, "SELECT a FROM t").len(), 2);

    for sql in ["DELETE FROM t", "BEGIN", "CREATE TABLE u (a INTEGER)"] {
        let error = db.query(sql, &[]).err().unwrap();
        assert!(error.to_string().contains("use execute"), "{error}");
    }
    assert!(!db.in_transaction());
    assert_eq!(read(&mut db, "SELECT COUNT(*) FROM t"), [[int(2)]]);
}

#[test]
fn an_error_ends_a_query() {
    let file = TempFile::new("rows-error");
    let mut db = file.open();
    db.execute("CREATE TABLE t (a INTEGER)").unwrap();
    db.execute("INSERT INTO t VALUES (2), (1), (0), (5)")
        .unwrap();
    for in_transaction in [false, true] {
        if in_transaction {
            db.execute("BEGIN").unwrap();
        }
        let mut rows = db.query("SELECT 10 / a FROM t", &[]).unwrap();
        assert_eq!(rows.next().unwrap().unwrap()[0], int(5));
        assert_eq!(rows.next().unwrap().unwrap()[0], int(10));
        let error = rows.next().unwrap().unwrap_err();
        assert!(matches!(error, Error::Arithmetic(_)), "{error}");
        assert!(rows.next().is_none());
        drop(rows);
        assert_eq!(db.in_transaction(), in_transaction);
    }
    assert!(matches!(db.query("SELECT 1", &[]), Err(Error::Aborted)));
    db.execute("ROLLBACK").unwrap();
    assert_eq!(read(&mut db, "SELECT 1"), [[int(1)]]);
    db.execute("BEGIN").unwrap();
    assert!(db.query("SELECT missing FROM t", &[]).is_err());
    assert!(matches!(db.query("SELECT 1", &[]), Err(Error::Aborted)));
}

#[test]
fn values_can_be_converted() {
    let file = TempFile::new("convert");
    let mut db = file.open();
    let values = [
        300.into(),
        "text".into(),
        true.into(),
        None::<i64>.into(),
        Some(String::from("some")).into(),
    ];
    let sql = "SELECT ?1 AS n, ?2 AS t, ?3 AS b, ?4 AS e, ?5 AS s, 1 AS n, 'x' || 'X', 'x' || 'x'";
    let mut rows = db.query(sql, &values).unwrap();
    let row = rows.next().unwrap().unwrap();
    assert_eq!(row.values()[..5], values);
    assert_eq!(row.columns().len(), 8);

    assert_eq!(row.get::<i64>(0).unwrap(), 300);
    assert_eq!(row.get::<u16>(0).unwrap(), 300);
    assert_eq!(row.get::<Option<usize>>(0).unwrap(), Some(300));
    assert_eq!(row.get::<&str>("T").unwrap(), "text");
    assert_eq!(row.get::<String>("t").unwrap(), "text");
    assert!(row.get::<bool>("b").unwrap());
    assert_eq!(row.get::<Option<bool>>("e").unwrap(), None);
    assert_eq!(row.get::<Value>("e").unwrap(), Value::Null);
    assert_eq!(row.get::<&Value>("s").unwrap(), &text("some"));
    assert_eq!(row["b"], Value::Boolean(true));
    assert_eq!(row["'x' || 'X'"], text("xX"));
    assert_eq!(row["'x' || 'x'"], text("xx"));

    fn message<'r, T: FromValue<'r> + std::fmt::Debug>(
        row: &'r Row,
        column: impl tradewinddb::Column,
    ) -> String {
        row.get::<T>(column).unwrap_err().to_string()
    }
    for (found, expected) in [
        (
            message::<u8>(&row, 0),
            "type error: column 'n': 300 doesn't fit u8",
        ),
        (
            message::<i64>(&row, "t"),
            "type error: column 't': a value of type TEXT is not a whole number",
        ),
        (
            message::<String>(&row, "e"),
            "type error: column 'e': NULL is not a text",
        ),
        (
            message::<Option<bool>>(&row, 1),
            "type error: column 't': a value of type TEXT is not a boolean",
        ),
        (
            message::<i64>(&row, "n"),
            "the result has several columns called 'n'",
        ),
        (
            message::<i64>(&row, "'X' || 'X'"),
            "the result has several columns called ''X' || 'X''",
        ),
        (message::<i64>(&row, "x"), "the result has no column 'x'"),
        (
            message::<i64>(&row, 8),
            "the result has no column at place 8, only 8",
        ),
    ] {
        assert_eq!(found, expected);
    }
}

#[test]
fn another_thread_can_interrupt() {
    fn can_be_sent<T: Send + Sync>() {}
    can_be_sent::<Interrupter>();
    can_be_sent::<Database>();
    can_be_sent::<Rows>();

    let file = TempFile::new("interrupt");
    let mut db = file.open();
    db.execute("CREATE TABLE t (a INTEGER, b TEXT)").unwrap();
    let rows: Vec<_> = (0..1000).map(|i| format!("({i}, 'x')")).collect();
    db.execute(&format!("INSERT INTO t VALUES {}", rows.join(", ")))
        .unwrap();
    // If nothing is running, this does nothing.
    let interrupter = db.interrupter();
    interrupter.interrupt();
    assert_eq!(read(&mut db, "SELECT COUNT(*) FROM t"), [[int(1000)]]);

    let mut rows = db.query("SELECT a FROM t", &[]).unwrap();
    assert!(rows.next().unwrap().is_ok());
    interrupter.interrupt();
    assert!(matches!(rows.next(), Some(Err(Error::Interrupted))));
    assert!(rows.next().is_none());
    drop(rows);

    // A statement that waits for a row without a limit.
    let mut other = file.open();
    other.execute("BEGIN").unwrap();
    other.execute("UPDATE t SET b = 'y' WHERE a = 5").unwrap();
    db.set_wait_limit(None);
    db.execute("BEGIN").unwrap();
    db.execute("DELETE FROM t WHERE a = 1").unwrap();
    std::thread::scope(|scope| {
        let waiting = scope.spawn(|| {
            let result = db.execute("UPDATE t SET b = 'z'");
            assert!(matches!(result, Err(Error::Interrupted)), "{result:?}");
            assert!(matches!(db.execute("COMMIT"), Err(Error::Aborted)));
            db.execute("ROLLBACK").unwrap();
        });
        // The first one may come before the statement has begun.
        while !waiting.is_finished() {
            interrupter.interrupt();
            std::thread::sleep(Duration::from_millis(5));
        }
    });
    other.execute("COMMIT").unwrap();
    assert_eq!(read(&mut db, "SELECT COUNT(*) FROM t"), [[int(1000)]]);
}

#[test]
fn statements_can_return_the_rows_they_change() {
    let file = TempFile::new("returning");
    let mut db = file.open();
    db.execute("CREATE TABLE t (a INTEGER PRIMARY KEY, b TEXT)")
        .unwrap();
    let insert = "INSERT INTO t (b, a) VALUES ('x', 1), ('y', ?) RETURNING *, a * 2 AS twice, ?";
    let result = db.execute_with(insert, &[int(2), text("p")]).unwrap();
    assert_eq!(
        result,
        QueryResult::Rows {
            columns: ["a", "b", "twice", "?"].map(String::from).to_vec(),
            rows: vec![
                vec![int(1), text("x"), int(2), text("p")],
                vec![int(2), text("y"), int(4), text("p")],
            ],
        }
    );
    // An UPDATE returns the new values, and a DELETE the old ones.
    let update = "UPDATE t SET a = a + 10, b = b || '!' WHERE b = 'y' RETURNING b, a";
    assert_eq!(rows(&mut db, update), [[text("y!"), int(12)]]);
    assert_eq!(rows(&mut db, update).len(), 0);
    let delete = "DELETE FROM t WHERE a > 5 RETURNING a";
    assert_eq!(rows(&mut db, delete), [[int(12)]]);

    // It is all done and committed before there is a row, and read or not.
    let mut other = file.open();
    let mut found = db
        .query("INSERT INTO t VALUES (5, NULL), (6, NULL) RETURNING a", &[])
        .unwrap();
    assert_eq!(rows(&mut other, "SELECT COUNT(*) FROM t"), [[int(3)]]);
    other.execute("DELETE FROM t WHERE a = 6").unwrap();
    assert_eq!(found.next().unwrap().unwrap()["a"], int(5));
    drop(found);
    std::mem::forget(db.query("DELETE FROM t WHERE a = 5 RETURNING a", &[]));
    assert_eq!(read(&mut db, "SELECT a FROM t"), [[int(1)]]);

    // An error in it undoes the statement.
    for (sql, message) in [
        (
            "UPDATE t SET a = 0 RETURNING 1 / a",
            "1 can't be divided by zero",
        ),
        (
            "DELETE FROM t RETURNING COUNT(*)",
            "COUNT can only be used in the result, HAVING and ORDER BY of a query",
        ),
        ("DELETE FROM t RETURNING c", "table 't' has no column 'c'"),
        (
            "INSERT INTO t VALUES (1, 'z') RETURNING a",
            "constraint violated",
        ),
    ] {
        let error = db.execute(sql).unwrap_err().to_string();
        let other = db.query(sql, &[]).err().unwrap().to_string();
        assert_eq!(error, other);
        assert!(
            error.contains(message) || sql.starts_with("INSERT"),
            "{error}"
        );
        assert_eq!(read(&mut db, "SELECT a FROM t"), [[int(1)]]);
    }

    db.execute("BEGIN").unwrap();
    assert_eq!(read(&mut db, "UPDATE t SET a = 9 RETURNING a"), [[int(9)]]);
    db.execute("ROLLBACK").unwrap();
    assert_eq!(read(&mut db, "SELECT a FROM t"), [[int(1)]]);
}

#[test]
fn scripts_stop_at_the_first_error() {
    let file = TempFile::new("script");
    let mut db = file.open();
    db.execute_script("").unwrap();
    db.execute_script(
        "-- A comment; with a semicolon.
         CREATE TABLE t (a INTEGER UNIQUE, b TEXT);
         CREATE INDEX i ON t (b);;
         BEGIN;
         INSERT INTO t VALUES (1, 'a;b'), (2, '''''');
         COMMIT;
         SELECT * FROM t",
    )
    .unwrap();
    let count = |db: &mut Database| match rows(db, "SELECT COUNT(*) FROM t")[0][0] {
        Value::Integer(count) => count,
        _ => unreachable!(),
    };
    assert_eq!(count(&mut db), 2);

    let result = db.execute_script(
        "INSERT INTO t VALUES (3, NULL); INSERT INTO t VALUES (3, NULL);
         INSERT INTO t VALUES (4, NULL)",
    );
    assert!(matches!(result, Err(Error::Constraint(_))), "{result:?}");
    assert_eq!(count(&mut db), 3);
    // With a syntax error, nothing is run.
    let result = db.execute_script("DELETE FROM t;\n DELETE t");
    assert!(
        matches!(
            result,
            Err(Error::Syntax {
                line: 2,
                column: 9,
                ..
            })
        ),
        "{result:?}"
    );
    assert_eq!(count(&mut db), 3);
    assert!(!db.in_transaction());

    assert!(
        db.execute_script("BEGIN; DELETE FROM t; SELECT 1 / 0; COMMIT")
            .is_err()
    );
    assert!(db.in_transaction());
    assert!(matches!(db.execute_script("SELECT"), Err(Error::Aborted)));
    db.execute_script("ROLLBACK; BEGIN; DELETE FROM t").unwrap();
    assert!(matches!(
        db.execute_script("SELECT"),
        Err(Error::Syntax { .. })
    ));
    assert!(matches!(db.execute("COMMIT"), Err(Error::Aborted)));
    db.execute("ROLLBACK").unwrap();
    assert_eq!(count(&mut db), 3);
}

#[test]
fn closures_are_committed_or_undone_as_a_whole() {
    #[derive(Debug, PartialEq)]
    enum Problem {
        Mine,
        Database(String),
    }
    impl From<Error> for Problem {
        fn from(e: Error) -> Problem {
            Problem::Database(e.to_string())
        }
    }
    let file = TempFile::new("closure");
    let mut db = file.open();
    db.execute("CREATE TABLE t (a INTEGER UNIQUE)").unwrap();
    let insert = "INSERT INTO t VALUES (?)";
    let count = |db: &mut Database| rows(db, "SELECT a FROM t").len();

    let value = db.transaction(|db| {
        assert!(db.in_transaction());
        db.execute_with(insert, &[int(1)])?;
        db.execute_with(insert, &[int(2)])?;
        Ok::<_, Error>("done")
    });
    assert_eq!(value.unwrap(), "done");
    assert_eq!((count(&mut db), db.in_transaction()), (2, false));

    let result = db.transaction(|db| {
        db.execute_with(insert, &[int(3)])?;
        Err::<(), _>(Problem::Mine)
    });
    assert_eq!(result, Err(Problem::Mine));
    assert_eq!((count(&mut db), db.in_transaction()), (2, false));

    // An error that the closure ignores still undoes everything.
    let result = db.transaction(|db| {
        db.execute_with(insert, &[int(3)])?;
        assert!(db.execute_with(insert, &[int(3)]).is_err());
        Ok::<_, Error>(())
    });
    assert!(matches!(result, Err(Error::Aborted)), "{result:?}");
    assert_eq!((count(&mut db), db.in_transaction()), (2, false));

    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        db.transaction(|db| {
            db.execute_with(insert, &[int(3)])?;
            let _rows = db.query("SELECT a FROM t", &[])?;
            std::panic::resume_unwind(Box::new("panic"));
            #[expect(unreachable_code, reason = "this gives the closure its type")]
            Ok::<(), Error>(())
        })
    }));
    assert!(result.is_err());
    assert_eq!((count(&mut db), db.in_transaction()), (2, false));

    // It can't end the transaction or start another.
    for sql in ["COMMIT", "ROLLBACK", "BEGIN"] {
        let result = db.transaction(|db| {
            db.execute_with(insert, &[int(3)])?;
            assert!(matches!(db.execute(sql), Err(Error::Semantic(_))));
            assert!(matches!(db.execute("ROLLBACK"), Err(Error::Aborted)));
            db.execute(sql)?;
            Ok::<_, Error>(())
        });
        assert!(matches!(result, Err(Error::Aborted)), "{result:?}");
        assert_eq!((count(&mut db), db.in_transaction()), (2, false));
    }
    let result = db.transaction(|db| {
        db.execute_with(insert, &[int(3)])?;
        db.transaction(|_| Ok::<_, Problem>(()))
    });
    assert_eq!(
        result,
        Err(Problem::Database("a transaction is already open".into()))
    );
    assert_eq!((count(&mut db), db.in_transaction()), (2, false));

    // After all that, others work as before.
    db.execute("BEGIN").unwrap();
    db.execute_with(insert, &[int(3)]).unwrap();
    db.execute("COMMIT").unwrap();
    assert_eq!(count(&mut db), 3);
}

#[test]
fn closures_run_again_after_a_conflict() {
    let file = TempFile::new("closure-conflict");
    let mut db = file.open();
    db.execute_script("CREATE TABLE t (n INTEGER); INSERT INTO t VALUES (0)")
        .unwrap();
    let add = |db: &mut Database| {
        let n: i64 = {
            let mut rows = db.query("SELECT n FROM t", &[])?;
            rows.next().unwrap()?.get("n")?
        };
        // The closure's own error hides what it was.
        db.execute_with("UPDATE t SET n = ?", &[int(n + 1)])
            .map_err(|_| std::io::Error::other("hidden"))?;
        Ok::<_, Error>(())
    };
    let attempts = std::sync::atomic::AtomicU32::new(0);
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                let mut db = file.open();
                for _ in 0..25 {
                    db.transaction(|db| {
                        attempts.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        add(db)
                    })
                    .unwrap();
                }
            });
        }
    });
    assert_eq!(rows(&mut db, "SELECT n FROM t"), [[int(100)]]);
    assert!(attempts.into_inner() >= 100);

    // It isn't tried for ever.
    let mut other = file.open();
    let mut attempts = 0;
    let result = db.transaction(|db| {
        attempts += 1;
        db.query("SELECT n FROM t", &[])?.next();
        other.execute("UPDATE t SET n = n + 1")?;
        db.execute("UPDATE t SET n = 0")?;
        Ok::<_, Error>(())
    });
    assert!(matches!(result, Err(Error::Conflict(_))), "{result:?}");
    assert_eq!(attempts, 100);
    assert!(!db.in_transaction());
    assert_eq!(rows(&mut db, "SELECT n FROM t"), [[int(200)]]);
}

#[test]
fn scripts_and_closures_are_interrupted_between_statements() {
    let file = TempFile::new("interrupt-sequence");
    let mut db = file.open();
    db.execute("CREATE TABLE t (n INTEGER)").unwrap();
    let interrupter = db.interrupter();
    let result = db.transaction(|db| {
        db.execute("INSERT INTO t VALUES (1)")?;
        interrupter.interrupt();
        db.execute("INSERT INTO t VALUES (2)")?;
        Ok::<_, Error>(())
    });
    assert!(matches!(result, Err(Error::Interrupted)), "{result:?}");
    // Also before its COMMIT, and if it runs a script or a query.
    let result = db.transaction(|db| {
        db.execute_script("INSERT INTO t VALUES (1)")?;
        interrupter.interrupt();
        Ok::<_, Error>(())
    });
    assert!(matches!(result, Err(Error::Interrupted)), "{result:?}");
    let result = db.transaction(|db| {
        interrupter.interrupt();
        assert!(matches!(db.query("SELECT 1", &[]), Err(Error::Interrupted)));
        db.execute_script("INSERT INTO t VALUES (1)")
    });
    assert!(matches!(result, Err(Error::Aborted)), "{result:?}");
    assert_eq!(rows(&mut db, "SELECT COUNT(*) FROM t"), [[int(0)]]);

    // One that comes too late is forgotten.
    let result = db.transaction(|db| db.execute("INSERT INTO t VALUES (1)"));
    assert!(result.is_ok());
    interrupter.interrupt();
    db.execute("INSERT INTO t VALUES (2)").unwrap();

    // A script with many small commits is stopped for certain.
    let script = "INSERT INTO t VALUES (3);".repeat(20_000);
    std::thread::scope(|scope| {
        let running = scope.spawn(|| db.execute_script(&script));
        std::thread::sleep(Duration::from_millis(30));
        // It may still be parsing, and then hasn't started.
        while !running.is_finished() {
            interrupter.interrupt();
            std::thread::sleep(Duration::from_millis(30));
        }
        let result = running.join().unwrap();
        assert!(matches!(result, Err(Error::Interrupted)), "{result:?}");
    });
    let count = rows(&mut db, "SELECT COUNT(*) FROM t")[0][0].clone();
    assert!(matches!(count, Value::Integer(2..20_000)), "{count:?}");
}

#[test]
fn explain_says_how_a_statement_works() {
    let file = TempFile::new("explain");
    let mut db = file.open();
    db.execute_script(
        "CREATE TABLE t (a INTEGER PRIMARY KEY, b TEXT, c INTEGER);
         CREATE INDEX i ON t (b, c);
         CREATE INDEX j ON t (c);
         INSERT INTO t VALUES (1, 'x', 1), (2, 'y', 2)",
    )
    .unwrap();
    for (sql, expected) in [
        ("SELECT * FROM t", "read all of table 't'"),
        (
            "SELECT * FROM t WHERE a = 1",
            "find rows of table 't' through 1 part of the key (a), and check the condition",
        ),
        (
            "SELECT b FROM t WHERE b IN ('x', 'z', 'y') OR c = 3",
            "find rows of table 't' through 3 parts of index 'i' and 1 part of index 'j', \
             and check the condition",
        ),
        (
            "SELECT * FROM t ORDER BY c LIMIT 1000",
            "stop after 1000\n  sort, and keep the first 1000\n    read all of table 't'",
        ),
        (
            "SELECT c, COUNT(*) FROM t GROUP BY c HAVING COUNT(*) > 1 ORDER BY 2 LIMIT 3 OFFSET 2",
            "skip 2, and stop after 3
  sort, and keep the first 5
    keep the groups that meet HAVING
      make groups in a hash table, and summarize each
        read all of table 't'",
        ),
        (
            "SELECT DISTINCT c FROM t ORDER BY c OFFSET 1",
            "skip 1, and take the rest\n  sort\n    leave out duplicates with a hash table\n      \
             read all of table 't'",
        ),
        (
            "SELECT * FROM t ORDER BY c DESC LIMIT 2",
            "stop after 2\n  sort, and keep the first 2\n    follow index 'j' backwards until \
             2 rows are found in table 't'; if that takes too long, read all of table 't'",
        ),
        (
            "SELECT MIN(a), MAX(c) FROM t",
            "summarize all rows\n  follow the key (a) and index 'j' backwards until a row is \
             found in table 't'; if that takes too long, read all of table 't'",
        ),
        (
            "SELECT 1 WHERE TRUE",
            "calculate one row, and check the condition",
        ),
        (
            "INSERT INTO t (a) VALUES (1), (1)",
            "insert 2 rows into table 't'",
        ),
        (
            "INSERT INTO t (a) SELECT 1 UNION SELECT c FROM t ORDER BY 1",
            "insert rows into table 't'
  sort
    leave out duplicates with a hash table
      take the rows of each query, one after the other
        calculate one row
        read all of table 't'",
        ),
        (
            "SELECT 1 EXCEPT SELECT 2",
            "keep the rows that only the first query has, with a hash table
  calculate one row
  calculate one row",
        ),
        (
            "UPDATE t SET b = 'z' WHERE a = 1 RETURNING b",
            "change rows of table 't'\n  find rows of table 't' through 1 part of the key (a), \
             and check the condition",
        ),
        (
            "DELETE FROM t",
            "delete rows of table 't'\n  read all of table 't'",
        ),
        (
            "SELECT t.b FROM t, t u LEFT JOIN t v ON u.b = v.b WHERE t.b = 'x'",
            "find what fits to each row, or, if that takes too long, use a hash table, and keep \
             the rest of the first
  join each row with each row
    find rows of table 't' through 1 part of index 'i', and check the condition
    read all of table 't'
  find rows of table 't' through 1 part of index 'i'",
        ),
        (
            "SELECT 1 FROM t JOIN t u ON t.b < u.b LEFT JOIN t v ON v.a + 1 = u.a WHERE v.a < 9",
            "keep the rows that meet the condition
  join with a hash table, and keep the rest of the first
    find what fits to each row, or, if that takes too long, compare each row with each row
      read all of table 't'
      find rows of table 't' through 1 part of index 'i'
    read all of table 't'",
        ),
        (
            "SELECT 1 FROM t WHERE a = NULL",
            "read nothing of table 't', because no row can meet the condition",
        ),
        (
            "SELECT (SELECT MAX(a) FROM t) FROM t u WHERE c = (SELECT 1 WHERE u.b = 'x')",
            "run a subquery once
  summarize all rows
    follow the key (a) backwards until a row is found in table 't'; if that takes too long, \
             read all of table 't'
read all of table 't', and check the condition
  run a subquery for each row with other values
    calculate one row, and check the condition",
        ),
        (
            "SELECT 1 FROM t WHERE a IN (SELECT c FROM t)",
            "find rows of table 't' through 1 part of the key (a), and check the condition
  run a subquery once
    read all of table 't'",
        ),
        (
            "SELECT 1 FROM t JOIN (SELECT c FROM t LIMIT 9) u ON u.c = a WHERE u.c > 1",
            "find what fits to each row, or, if that takes too long, use a hash table
  keep the rows that meet the condition
    stop after 9
      read all of table 't'
  find rows of table 't' through 1 part of the key (a)",
        ),
        (
            // A plain query in FROM is a part of the other one.
            "SELECT 1 FROM t JOIN (SELECT c AS x FROM t) u ON x = a WHERE x > 1",
            "find what fits to each row, or, if that takes too long, use a hash table
  find rows of table 't' through 1 part of index 'j', and check the condition
  find rows of table 't' through 1 part of the key (a)",
        ),
        (
            // That isn't done if it would make the join slower.
            "SELECT 1 FROM t JOIN (SELECT c FROM t WHERE a IN (SELECT 5)) u ON u.c = t.c",
            "find what fits to each row, or, if that takes too long, use a hash table
  find rows of table 't' through 1 part of the key (a), and check the condition
    run a subquery once
      calculate one row
  find rows of table 't' through 1 part of index 'j'",
        ),
        (
            "SELECT 1 FROM t JOIN (SELECT w.c FROM t v LEFT JOIN t w ON w.a = v.c) u ON u.c = t.a",
            "join with a hash table
  read all of table 't'
  find what fits to each row, or, if that takes too long, use a hash table, and keep the rest of the first
    read all of table 't'
    find rows of table 't' through 1 part of the key (a)",
        ),
        ("SELECT 1 FROM t v JOIN (SELECT a, c + 1 AS x FROM t) u ON v.c > u.a AND v.c = x", "join with a hash table
  read all of table 't'
  read all of table 't'"),
        ("SELECT 1 FROM (SELECT * FROM t WHERE EXISTS (SELECT 1 FROM t) AND c > 1) u WHERE b = 'x'", "find rows of table 't' through 1 part of index 'i', and check the condition
  run a subquery once
    read all of table 't'"),
        ("SELECT * FROM (SELECT a + 1 AS x, a AS y FROM t WHERE c > 1) u WHERE y = 5", "find rows of table 't' through 1 part of the key (a), and check the condition"),
        ("WITH u AS (SELECT * FROM t) SELECT COUNT(*) FROM t LEFT JOIN u USING (a)", "summarize all rows
  find what fits to each row, or, if that takes too long, use a hash table, and keep the rest of the first
    read all of table 't'
    find rows of table 't' through 1 part of the key (a)"),
        ("SELECT 1 FROM t v LEFT JOIN (SELECT a + 1 AS x FROM t) u ON x = v.a", "join with a hash table, and keep the rest of the first
  read all of table 't'
  read all of table 't'"),
    ] {
        let plan = read(&mut db, &format!("EXPLAIN {sql}"));
        let lines = plan.iter().map(|row| match &row[..] {
            [Value::Text(line)] => &line[..],
            _ => panic!("{row:?}"),
        });
        assert_eq!(lines.collect::<Vec<_>>().join("\n"), expected, "{sql}");
    }
    // Nothing was run, but mistakes are found.
    assert_eq!(
        rows(&mut db, "SELECT COUNT(*) FROM t WHERE b <> 'z'"),
        [[int(2)]]
    );
    let result = db.execute_with("EXPLAIN SELECT a FROM t WHERE a = ?", &[int(1)]);
    assert!(result.is_ok());
    for sql in [
        "EXPLAIN SELECT d FROM t",
        "EXPLAIN UPDATE t SET a = 'x'",
        "EXPLAIN DELETE FROM t WHERE a",
        "EXPLAIN DELETE FROM t RETURNING d",
        "EXPLAIN INSERT INTO t (a, a) VALUES (1, 1)",
        "EXPLAIN INSERT INTO t VALUES (1)",
        "EXPLAIN INSERT INTO t (a) VALUES (1), ('x')",
        "EXPLAIN INSERT INTO t (a) VALUES (b)",
        "EXPLAIN CREATE TABLE u (a INTEGER)",
        "EXPLAIN EXPLAIN SELECT 1",
        "EXPLAIN",
    ] {
        assert!(db.execute(sql).is_err(), "{sql}");
    }
}

#[test]
fn tables_can_be_listed() {
    let file = TempFile::new("list");
    let mut db = file.open();
    assert!(db.tables().unwrap().is_empty());
    let mut other = file.open();
    db.execute_script("CREATE TABLE b (x TEXT); CREATE INDEX i ON b (x); BEGIN")
        .unwrap();
    db.execute("CREATE TABLE a (x TEXT NOT NULL)").unwrap();
    let names = |db: &mut Database| {
        let tables = db.tables().unwrap().into_iter();
        tables.map(|table| table.name).collect::<Vec<_>>()
    };
    assert_eq!(names(&mut db), ["a", "b"]);
    assert_eq!(names(&mut other), ["b"]);
    let tables = other.tables().unwrap();
    assert_eq!(tables[0].indexes[0].name, "i");
    assert_eq!(tables[0].indexes[0].sql, "CREATE INDEX i ON b (x)");
    assert!(db.execute("SELEC").is_err());
    assert!(matches!(db.tables(), Err(Error::Aborted)));
    db.execute("ROLLBACK").unwrap();
    assert_eq!(names(&mut db), ["b"]);
}

/// Two tables with ports and their ships, where some have none of the other.
fn ports_and_ships(file: &TempFile) -> Database {
    let mut db = file.open();
    db.execute_script(
        "CREATE TABLE ports (id INTEGER PRIMARY KEY, name TEXT, country TEXT);
         CREATE TABLE ships (id INTEGER PRIMARY KEY, name TEXT, port INTEGER);
         INSERT INTO ports VALUES (1, 'Lisbon', 'PT'), (2, 'Macau', NULL), (3, 'Porto', 'PT');
         INSERT INTO ships VALUES (1, 'Ana', 1), (2, 'Bia', 1), (3, 'Macau', 2), (4, 'Dora', NULL),
             (5, 'Eva', 9)",
    )
    .unwrap();
    db
}

/// The rows of a query in a fixed order, as text.
fn lines(db: &mut Database, sql: &str) -> Vec<String> {
    let rows = rows(db, sql).into_iter();
    let rows = rows.map(|row| {
        let values: Vec<_> = row.iter().map(Value::to_string).collect();
        values.join(" ")
    });
    let mut rows: Vec<_> = rows.collect();
    rows.sort();
    rows
}

#[test]
fn tables_can_be_joined() {
    let file = TempFile::new("join");
    let mut db = ports_and_ships(&file);
    for (sql, expected) in [
        (
            "SELECT ports.name, s.name FROM ports JOIN ships AS s ON port = ports.id",
            &["Lisbon Ana", "Lisbon Bia", "Macau Macau"][..],
        ),
        (
            "SELECT p.name, s.name FROM ports p LEFT JOIN ships s ON s.port = p.id",
            &["Lisbon Ana", "Lisbon Bia", "Macau Macau", "Porto NULL"],
        ),
        // A condition in ON only decides which rows of the right table fit, and
        // one in WHERE comes after that.
        (
            "SELECT p.name, s.name FROM ports p LEFT JOIN ships s ON s.port = p.id AND p.id > 1",
            &["Lisbon NULL", "Macau Macau", "Porto NULL"],
        ),
        (
            "SELECT p.name FROM ports p LEFT JOIN ships s ON s.port = p.id WHERE s.id IS NULL",
            &["Porto"],
        ),
        ("SELECT COUNT(*) FROM ports, ships", &["15"]),
        ("SELECT COUNT(*) FROM ports CROSS JOIN ships, ports AS q", &["45"]),
        (
            "SELECT a.name, b.name FROM ports a, ports b WHERE a.country = b.country AND a.id < b.id",
            &["Lisbon Porto"],
        ),
        // With USING, a column is there once, and comes first.
        (
            "SELECT * FROM ships JOIN ports USING (name)",
            &["Macau 3 2 2 NULL"],
        ),
        (
            "SELECT name, ships.name, ports.name, ports.* FROM ships LEFT JOIN ports USING (name, id)
             WHERE name <> 'Ana' AND ships.id < 4",
            &["Bia Bia NULL NULL NULL NULL", "Macau Macau NULL NULL NULL NULL"],
        ),
        (
            "SELECT p.country, COUNT(s.id), COUNT(*) FROM ports p LEFT JOIN ships s ON port = p.id
             GROUP BY p.country HAVING COUNT(*) > 0 ORDER BY p.country",
            &["NULL 1 1", "PT 2 3"],
        ),
        (
            "SELECT DISTINCT p.name FROM ports p JOIN ships s ON p.id = s.port ORDER BY p.name DESC
             LIMIT 1",
            &["Macau"],
        ),
        (
            "SELECT p.id, s.id, t.id FROM ports p LEFT JOIN ships s ON s.port = p.id
             LEFT JOIN ships t ON t.port = s.port AND t.id > s.id",
            &["1 1 2", "1 2 NULL", "2 3 NULL", "3 NULL NULL"],
        ),
        ("SELECT COUNT(*) FROM ports JOIN ships ON FALSE", &["0"]),
        ("SELECT COUNT(*) FROM ports LEFT JOIN ships ON NULL", &["3"]),
    ] {
        assert_eq!(lines(&mut db, sql), expected, "{sql}");
    }
    let result = db
        .query(
            "SELECT p.*, s.name, s.id + 1 FROM ports p JOIN ships s ON p.id = s.id",
            &[],
        )
        .unwrap();
    assert_eq!(
        result.columns(),
        ["id", "name", "country", "name", "s.id + 1"]
    );
    drop(result);
    let result = db.query("SELECT * FROM ports JOIN ships USING (id, name)", &[]);
    assert_eq!(result.unwrap().columns(), ["id", "name", "country", "port"]);

    // A transaction sees its own changes in both.
    db.execute("BEGIN").unwrap();
    db.execute("DELETE FROM ships WHERE id = 1").unwrap();
    db.execute("INSERT INTO ports VALUES (9, 'Faro', 'PT')")
        .unwrap();
    let sql = "SELECT p.name, s.name FROM ports p JOIN ships s ON s.port = p.id";
    assert_eq!(
        lines(&mut db, sql),
        ["Faro Eva", "Lisbon Bia", "Macau Macau"]
    );
    db.execute("ROLLBACK").unwrap();
    // The name of the table can be used in any statement.
    db.execute("UPDATE ships SET name = ships.name || '!' WHERE ships.id = 1 RETURNING ships.*")
        .unwrap();
    assert!(db.execute("DELETE FROM ships WHERE ports.id = 1").is_err());
}

#[test]
fn joins_that_make_no_sense_are_refused() {
    let file = TempFile::new("join-errors");
    let mut db = ports_and_ships(&file);
    for (sql, message) in [
        (
            "SELECT name FROM ports JOIN ships ON TRUE",
            "'name' could be a column of any of these tables: ports, ships",
        ),
        (
            "SELECT port FROM ships a, ships b",
            "'port' could be a column of any of these tables: a, b",
        ),
        (
            "SELECT 1 FROM ships, ships",
            "there are two tables called 'ships' in the query, so one needs another name",
        ),
        (
            "SELECT ships.id FROM ships s",
            "there is no table 'ships' in this statement",
        ),
        (
            "SELECT x.* FROM ships s",
            "there is no table 'x' in this statement",
        ),
        ("SELECT s.x FROM ships s", "table 's' has no column 'x'"),
        (
            "SELECT x FROM ships, ports",
            "no table in the query has a column 'x'",
        ),
        // A condition can't be about a table that comes later.
        (
            "SELECT 1 FROM ships a JOIN ships b ON a.id = c.id JOIN ships c ON TRUE",
            "there is no table 'c' in this statement",
        ),
        (
            "SELECT 1 FROM ships JOIN ports USING (port)",
            "table 'ports' has no column 'port' for USING",
        ),
        (
            "SELECT 1 FROM ports JOIN ships USING (port)",
            "no table before 'ships' has a column 'port' for USING",
        ),
        (
            "SELECT 1 FROM ports JOIN ships USING (id, id)",
            "a column is listed twice in USING",
        ),
        (
            "SELECT 1 FROM ports a JOIN ports b ON TRUE JOIN ships USING (id)",
            "'id' could be a column of any of these tables: a, b",
        ),
        (
            "SELECT 1 FROM ports JOIN ships ON port",
            "type error: ON needs BOOLEAN, but was given INTEGER",
        ),
        (
            "SELECT 1 FROM ports JOIN ships ON COUNT(*) > 1",
            "COUNT can only be used in the result, HAVING and ORDER BY of a query",
        ),
        (
            "SELECT p.id, s.id FROM ports p JOIN ships s ON TRUE GROUP BY p.id",
            "'s.id' has to be in GROUP BY or in an aggregate",
        ),
        ("SELECT * ", "'*' needs a table to read from"),
        ("SELECT t.a", "there is no table 't' in this statement"),
    ] {
        assert_eq!(db.execute(sql).unwrap_err().to_string(), message, "{sql}");
    }
    db.execute("CREATE TABLE t (id TEXT)").unwrap();
    let error = db
        .execute("SELECT 1 FROM t JOIN ships USING (id)")
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "type error: TEXT can't be compared with INTEGER"
    );
}

#[test]
fn queries_can_be_inside_of_others() {
    let file = TempFile::new("subqueries");
    let mut db = ports_and_ships(&file);
    for (sql, expected) in [
        // As a value, with and without columns of the query around it.
        (
            "SELECT name FROM ports WHERE id = (SELECT MAX(port) - 7 FROM ships)",
            &["Macau"][..],
        ),
        (
            "SELECT name, (SELECT COUNT(*) FROM ships WHERE port = ports.id) FROM ports",
            &["Lisbon 2", "Macau 1", "Porto 0"],
        ),
        (
            "SELECT (SELECT name FROM ports WHERE id = 7), 1 + (SELECT 2)",
            &["NULL 3"],
        ),
        (
            "SELECT p.name FROM ports p WHERE (SELECT COUNT(*) FROM ships s WHERE s.port = p.id) = 1",
            &["Macau"],
        ),
        // Only what is needed is evaluated, so more than one row does no harm.
        (
            "SELECT CASE WHEN id > 0 THEN 1 ELSE (SELECT id FROM ships) END FROM ports",
            &["1", "1", "1"],
        ),
        (
            "SELECT name FROM ports WHERE EXISTS (SELECT 1 FROM ships WHERE port = ports.id)",
            &["Lisbon", "Macau"],
        ),
        (
            "SELECT name FROM ports p WHERE NOT EXISTS (SELECT * FROM ships s WHERE s.port = p.id)",
            &["Porto"],
        ),
        (
            "SELECT name FROM ports WHERE id IN (SELECT port FROM ships)",
            &["Lisbon", "Macau"],
        ),
        // One of the ports is NULL, so it isn't known whether 3 is among them.
        ("SELECT name FROM ports WHERE id NOT IN (SELECT port FROM ships)", &[]),
        (
            "SELECT name FROM ports WHERE id NOT IN (SELECT port FROM ships WHERE port > 0)",
            &["Porto"],
        ),
        (
            "SELECT id FROM ships WHERE port NOT IN (SELECT id FROM ports WHERE FALSE)",
            &["1", "2", "3", "4", "5"],
        ),
        (
            "SELECT s.name, s.port IN (SELECT id FROM ports) FROM ships s WHERE id > 2",
            &["Dora NULL", "Eva FALSE", "Macau TRUE"],
        ),
        (
            "SELECT id FROM ships WHERE name IN (SELECT name FROM ports WHERE id = ships.port)",
            &["3"],
        ),
        // Columns go to the closest query that has them, through any number.
        (
            "SELECT name FROM ports p WHERE EXISTS (SELECT 1 FROM ships WHERE name =
                 (SELECT name FROM ports WHERE id = p.id AND ships.port = p.id))",
            &["Macau"],
        ),
        // In place of a table.
        (
            "SELECT * FROM (SELECT country, COUNT(*) AS n FROM ports GROUP BY country) c
             WHERE n > 1",
            &["PT 2"],
        ),
        (
            "SELECT p.name, n FROM ports p LEFT JOIN
                 (SELECT port, COUNT(*) n FROM ships GROUP BY port) AS s ON s.port = p.id",
            &["Lisbon 2", "Macau 1", "Porto NULL"],
        ),
        (
            "SELECT a.x + b.x FROM (SELECT 1 AS x) a, (SELECT 2 AS x) b",
            &["3"],
        ),
        (
            "SELECT p.id, (SELECT SUM(x) FROM (SELECT s.id AS x FROM ships s WHERE s.port = p.id) q)
             FROM ports p",
            &["1 3", "2 3", "3 NULL"],
        ),
        // With groups, and as something to group or sort by.
        (
            "SELECT port, (SELECT name FROM ports WHERE id = port) FROM ships GROUP BY port
             HAVING (SELECT COUNT(*) FROM ports WHERE id = port) = 1",
            &["1 Lisbon", "2 Macau"],
        ),
        (
            "SELECT (SELECT country FROM ports WHERE id = port) AS c, COUNT(*) FROM ships GROUP BY c",
            &["NULL 3", "PT 2"],
        ),
        (
            "SELECT name FROM ships ORDER BY (SELECT p.name FROM ports p WHERE p.id = port) DESC,
             id DESC LIMIT 1",
            &["Macau"],
        ),
        (
            "SELECT COUNT(*) FROM ports JOIN ships ON port = (SELECT MIN(q.id) FROM ports q
                 WHERE q.country = ports.country)",
            &["4"],
        ),
        // A value of the other query isn't taken for the number of a column.
        (
            "SELECT p.id, (SELECT s.id FROM ships s ORDER BY p.id, s.id DESC LIMIT 1) FROM ports p",
            &["1 5", "2 5", "3 5"],
        ),
        (
            "SELECT p.id, (SELECT COUNT(*) FROM ships GROUP BY p.id) FROM ports p",
            &["1 5", "2 5", "3 5"],
        ),
        ("SELECT id FROM ports LIMIT (SELECT 1)", &["1"]),
        (
            "SELECT p.id, (SELECT MAX(s.id) FROM ships s LIMIT 10 / p.id) FROM ports p",
            &["1 5", "2 5", "3 5"],
        ),
        (
            "SELECT p.id, (SELECT s.id FROM ships s ORDER BY s.id LIMIT 1 OFFSET p.id - 1) FROM ports p",
            &["1 1", "2 2", "3 3"],
        ),
        // A subquery that no row needs does no harm, also if an index is used.
        (
            "SELECT name FROM ports WHERE id = (SELECT MIN(id) FROM ports)
                 AND (id > 0 OR name = (SELECT name FROM ships))",
            &["Lisbon"],
        ),
        ("SELECT 1 FROM ports WHERE id = 7 AND id = (SELECT id FROM ships)", &[]),
        (
            "SELECT (SELECT COUNT(*) FROM ships s WHERE s.name = q.x) FROM (SELECT NULL AS x) q",
            &["0"],
        ),
        (
            "SELECT (SELECT (SELECT COUNT(*) FROM ships WHERE name = q.x)
                 FROM (SELECT p.country AS x) q) FROM ports p",
            &["0", "0", "0"],
        ),
        (
            "SELECT p.id FROM ports p WHERE p.id IN (SELECT DISTINCT p.id FROM ships ORDER BY p.id)",
            &["1", "2", "3"],
        ),
    ] {
        assert_eq!(lines(&mut db, sql), expected, "{sql}");
    }
    // The result doesn't depend on what is done first.
    let names = db.query(
        "SELECT name FROM ports WHERE id IN (SELECT port FROM ships WHERE id > ?) AND id < ?",
        &[Value::Integer(2), Value::Integer(5)],
    );
    let names: Vec<_> = names.unwrap().map(Result::unwrap).collect();
    assert_eq!(names.len(), 1);
    assert_eq!(names[0].values(), [text("Macau")]);
}

#[test]
fn changes_can_use_subqueries() {
    let file = TempFile::new("subquery-changes");
    let mut db = ports_and_ships(&file);
    // Every row is changed by what was there before the statement.
    db.execute("UPDATE ships SET port = (SELECT COUNT(*) FROM ships s WHERE s.port = ships.port)")
        .unwrap();
    assert_eq!(
        lines(&mut db, "SELECT id, port FROM ships"),
        ["1 2", "2 2", "3 1", "4 0", "5 1"]
    );
    db.execute("INSERT INTO ships VALUES ((SELECT MAX(id) + 1 FROM ships), 'F', 0), (7, (SELECT MAX(name) FROM ships), 0)")
        .unwrap();
    assert_eq!(
        lines(&mut db, "SELECT id, name FROM ships WHERE id > 5"),
        ["6 F", "7 Macau"]
    );
    assert_eq!(
        lines(
            &mut db,
            "DELETE FROM ships WHERE id > (SELECT AVG FROM (SELECT SUM(id) / COUNT(*) AS avg FROM ships) q)
             RETURNING id, (SELECT COUNT(*) FROM ships)"
        ),
        ["5 7", "6 7", "7 7"]
    );
    assert_eq!(lines(&mut db, "SELECT COUNT(*) FROM ships"), ["4"]);
}

#[test]
fn subqueries_that_make_no_sense_are_refused() {
    let file = TempFile::new("subquery-errors");
    let mut db = ports_and_ships(&file);
    for (sql, expected) in [
        (
            "SELECT (SELECT id FROM ships)",
            "a subquery that is used as a value has more than one row",
        ),
        (
            "SELECT (SELECT id, name FROM ships)",
            "a subquery that is used as a value has to have one column, but this one has 2",
        ),
        (
            "SELECT 1 WHERE 1 IN (SELECT * FROM ships)",
            "a subquery that is used as a value has to have one column, but this one has 3",
        ),
        (
            "SELECT 1 FROM ports WHERE id IN (SELECT name FROM ships)",
            "INTEGER can't be compared with TEXT",
        ),
        (
            "SELECT 1 FROM ports WHERE (SELECT name FROM ships)",
            "WHERE needs BOOLEAN, but was given TEXT",
        ),
        (
            "SELECT (SELECT missing FROM ships) FROM ports",
            "table 'ships' has no column 'missing'",
        ),
        (
            "SELECT 1 FROM ports WHERE EXISTS (SELECT 1 FROM missing)",
            "there is no table 'missing'",
        ),
        (
            "SELECT 1 FROM ports p, (SELECT p.id) q",
            "there is no table 'p' in this statement",
        ),
        (
            "SELECT 1 FROM (SELECT 1)",
            "expected a name for the table, found the end of the statement",
        ),
        (
            "SELECT country, (SELECT COUNT(*) FROM ships WHERE port = ports.id) FROM ports
             GROUP BY country",
            "'id' has to be in GROUP BY or in an aggregate",
        ),
        (
            "SELECT (SELECT SUM(ports.id) FROM ships) FROM ports",
            "SUM in a subquery can't only be about columns of the query around it",
        ),
        (
            "SELECT 1 FROM (SELECT id, id FROM ports) p WHERE id = 1",
            "'id' could be a column of any of these tables: p, p",
        ),
        (
            "INSERT INTO ports (id) VALUES ((SELECT id FROM ships WHERE id = ports.id))",
            "there is no table 'ports' in this statement",
        ),
    ] {
        let error = db.execute(sql).unwrap_err().to_string();
        assert!(error.contains(expected), "{sql}: {error}");
    }
    let nested =
        |count: usize| format!("{}SELECT 1{}", "SELECT (".repeat(count), ")".repeat(count));
    assert_eq!(lines(&mut db, &nested(10)), ["1"]);
    let error = db.execute(&nested(11)).unwrap_err().to_string();
    assert!(
        error.contains("the queries and expressions are nested too deeply"),
        "{error}"
    );
}

#[test]
fn queries_can_be_combined() {
    let file = TempFile::new("combined");
    let mut db = ports_and_ships(&file);
    for (sql, expected) in [
        ("SELECT 1 UNION SELECT 2 UNION SELECT 1", &["1", "2"][..]),
        ("SELECT 1 UNION ALL SELECT 2 UNION ALL SELECT 1", &["1", "1", "2"]),
        ("SELECT name FROM ports INTERSECT SELECT name FROM ships", &["Macau"]),
        ("SELECT name FROM ports EXCEPT SELECT name FROM ships", &["Lisbon", "Porto"]),
        ("SELECT country FROM ports EXCEPT SELECT 'PT'", &["NULL"]),
        ("SELECT country FROM ports INTERSECT SELECT NULL", &["NULL"]),
        // INTERSECT comes first, and the others go from left to right.
        ("SELECT 1 UNION SELECT 2 INTERSECT SELECT 3", &["1"]),
        ("(SELECT 1 UNION SELECT 2) INTERSECT SELECT 2", &["2"]),
        ("SELECT 1 EXCEPT SELECT 1 UNION SELECT 1", &["1"]),
        ("SELECT 1 EXCEPT (SELECT 1 UNION SELECT 1)", &[]),
        ("SELECT 1 UNION SELECT 1 UNION ALL SELECT 1", &["1", "1"]),
        ("SELECT 1 EXCEPT SELECT 2 EXCEPT SELECT 1", &[]),
        ("SELECT id FROM ports INTERSECT SELECT port FROM ships INTERSECT SELECT 2", &["2"]),
        // ORDER BY and LIMIT are about all of it, unless they are in parentheses.
        ("SELECT id FROM ships UNION ALL SELECT 9 ORDER BY id DESC LIMIT 2", &["5", "9"]),
        (
            "(SELECT id FROM ships ORDER BY id LIMIT 1) UNION (SELECT id FROM ships ORDER BY id DESC LIMIT 1)",
            &["1", "5"],
        ),
        ("(SELECT id FROM ships ORDER BY id LIMIT 3) ORDER BY id DESC LIMIT 1", &["3"]),
        ("((SELECT 1))", &["1"]),
        // Anywhere where a query can be.
        (
            "SELECT name FROM ports WHERE id IN (SELECT 1 UNION SELECT id FROM ships WHERE name = 'Macau')",
            &["Lisbon", "Porto"],
        ),
        (
            "SELECT name FROM ports p WHERE EXISTS (SELECT p.id EXCEPT (SELECT 1 UNION SELECT 2))",
            &["Porto"],
        ),
        ("SELECT ((SELECT 1) + 1) * 2, ((SELECT 1 UNION SELECT 1))", &["4 1"]),
        ("SELECT ((SELECT 3) UNION SELECT 3)", &["3"]),
        ("SELECT (((SELECT 1) UNION SELECT ABS(2) WHERE FALSE) UNION SELECT 1)", &["1"]),
        ("SELECT 1 WHERE 5 IN ((SELECT id FROM ships))", &["1"]),
        (
            "SELECT p.id, (SELECT SUM(x) FROM (SELECT p.id AS x UNION ALL SELECT 10) u) FROM ports p",
            &["1 11", "2 12", "3 13"],
        ),
        ("SELECT b, a FROM (SELECT 1, 2) x (a, b)", &["2 1"]),
        // A query keeps its own rows out before the others around it use them.
        (
            "SELECT y, s.id FROM (SELECT 10 / (id - 1) AS y FROM ports WHERE id IN (SELECT 2)) u
                 LEFT JOIN ships s ON s.id = u.y WHERE s.name IS NULL",
            &["10 NULL"],
        ),
        ("SELECT p.n, name FROM ports p (n) WHERE n = 1", &["1 Lisbon"]),
        // WITH gives names to queries.
        ("WITH a AS (SELECT 1 AS x), b AS (SELECT x + 1 AS y FROM a) SELECT * FROM a, b", &["1 2"]),
        ("WITH ships (n) AS (SELECT COUNT(*) FROM ships) SELECT n, s.n FROM ships s", &["5 5"]),
        (
            "WITH a AS (SELECT 1 AS x) SELECT * FROM (WITH a AS (SELECT 2 AS x) SELECT * FROM a) q
                 UNION SELECT * FROM a",
            &["1", "2"],
        ),
        (
            "WITH big AS (SELECT port, COUNT(*) AS n FROM ships GROUP BY port)
             SELECT name FROM ports WHERE id = (SELECT port FROM big WHERE n = (SELECT MAX(n) FROM big))
             ORDER BY name",
            &["Lisbon"],
        ),
        ("SELECT with.id FROM ports with WHERE id = 1", &["1"]),
    ] {
        assert_eq!(lines(&mut db, sql), expected, "{sql}");
    }
    for (sql, expected) in [
        (
            "SELECT 1 UNION SELECT 1, 2",
            "queries can only be combined if they have the same number of columns, but the first has 1, \
             and another one 2",
        ),
        (
            "SELECT 1 AS a UNION SELECT 'x'",
            "column 'a' is INTEGER in one of the combined queries, and TEXT in another",
        ),
        (
            "SELECT 1 AS a UNION SELECT 2 ORDER BY b",
            "the result has no column 'b'",
        ),
        (
            "SELECT 1 ORDER BY 1 UNION SELECT 2",
            "expected the end of the statement, found 'union'",
        ),
        (
            "SELECT 1 UNION",
            "expected SELECT, found the end of the statement",
        ),
        (
            "SELECT * FROM (SELECT 1) x (a, b)",
            "there are 2 names for the columns of 'x', which has only 1",
        ),
        (
            "WITH a AS (SELECT 1) SELECT * FROM b",
            "there is no table 'b'",
        ),
        (
            "WITH a AS (SELECT * FROM a) SELECT * FROM a",
            "there is no table 'a'",
        ),
        // It would depend on the place where the name is used what this means.
        (
            "WITH a AS (SELECT name FROM ships WHERE port = country)
             SELECT (SELECT COUNT(*) FROM a) FROM ports",
            "table 'ships' has no column 'country'",
        ),
        (
            "WITH a AS (SELECT 1) CREATE TABLE b (x INTEGER)",
            "expected SELECT, INSERT, UPDATE or DELETE",
        ),
    ] {
        let error = db.execute(sql).unwrap_err().to_string();
        assert!(error.contains(expected), "{sql}: {error}");
    }
    // Each name is used twice by the next query, which would be far too much.
    let mut sql = "WITH a0 AS (SELECT 1 AS x)".to_string();
    for i in 1..30 {
        let last = i - 1;
        sql +=
            &format!(", a{i} AS (SELECT (SELECT x FROM a{last}) + (SELECT x FROM a{last}) AS x)");
    }
    let error = db
        .execute(&format!("{sql} SELECT * FROM a29"))
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("the queries and expressions are nested too deeply"),
        "{error}"
    );
    let nested = |count: usize| {
        let sql = "SELECT 1 UNION SELECT * FROM (".repeat(count);
        format!("{sql}SELECT 2{}", ") q".repeat(count))
    };
    assert_eq!(lines(&mut db, &nested(4)), ["1", "2"]);
    let error = db.execute(&nested(6)).unwrap_err().to_string();
    assert!(
        error.contains("the queries and expressions are nested too deeply"),
        "{error}"
    );
    let script = "SELECT * FROM (WITH a AS (SELECT 1) SELECT * FROM a) q;".repeat(1100);
    db.execute_script(&script).unwrap();
    let many = |count: usize| format!("SELECT 1{}", " UNION ALL SELECT 1".repeat(count));
    assert_eq!(lines(&mut db, &many(2000)).len(), 2001);
    let mixed = |count: usize| {
        format!(
            "SELECT 1{}",
            " UNION SELECT 1 EXCEPT SELECT 2".repeat(count)
        )
    };
    assert_eq!(lines(&mut db, &mixed(5)), ["1"]);
    let error = db.execute(&mixed(6)).unwrap_err().to_string();
    assert!(
        error.contains("the queries and expressions are nested too deeply"),
        "{error}"
    );
}

#[test]
fn rows_can_come_from_a_query() {
    let file = TempFile::new("insert-select");
    let mut db = ports_and_ships(&file);
    let result = db
        .execute("INSERT INTO ships SELECT id + 10, name, port FROM ships")
        .unwrap();
    assert_eq!(result, QueryResult::Inserted(5));
    assert_eq!(
        lines(&mut db, "SELECT COUNT(*), MAX(id) FROM ships"),
        ["10 15"]
    );
    db.execute("INSERT INTO ports (name, id) (SELECT name, id FROM ships WHERE id > 14) UNION SELECT 'x', 99")
        .unwrap();
    assert_eq!(
        lines(&mut db, "SELECT * FROM ports WHERE id > 3"),
        ["15 Eva NULL", "99 x NULL"]
    );
    let sql =
        "WITH n AS (SELECT 50 AS id) INSERT INTO ports (id) SELECT * FROM n RETURNING id, name";
    assert_eq!(lines(&mut db, sql), ["50 NULL"]);
    let prepared = Prepared::new("INSERT INTO ports (id) SELECT id + ? FROM ports WHERE id = ?");
    let values = [Value::Integer(1000), Value::Integer(1)];
    db.execute_with(&prepared.unwrap(), &values).unwrap();
    assert_eq!(
        lines(&mut db, "SELECT id FROM ports WHERE id > 99"),
        ["1001"]
    );
    for (sql, expected) in [
        (
            "INSERT INTO ports SELECT 1, 'a'",
            "expected 3 values in each row, but the query has 2",
        ),
        (
            "INSERT INTO ports (id) SELECT 'a'",
            "column 'id' needs INTEGER, but was given TEXT",
        ),
        (
            "INSERT INTO ports SELECT * FROM ports",
            "have the same value",
        ),
        (
            "INSERT INTO ports (id) SELECT NULL",
            "column 'id' can't be NULL",
        ),
        ("INSERT INTO ports TABLE", "expected VALUES or SELECT"),
    ] {
        let error = db.execute(sql).unwrap_err().to_string();
        assert!(error.contains(expected), "{sql}: {error}");
    }
}

/// Texts of any length up to 1 GB can be stored, compared and changed.
#[test]
fn rows_can_be_large() {
    let file = TempFile::new("large");
    let mut db = file.open();
    db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, a TEXT, b TEXT, c INTEGER)")
        .unwrap();
    let long = |id: i64, length: usize| -> String {
        let letters = (0..length).map(|i| char::from(b'a' + ((i as i64 * id / 7) % 26) as u8));
        letters.collect()
    };
    let lengths = [0, 10, 900, 1001, 5000, 300_000];
    for (id, length) in (1..).zip(lengths) {
        let values = [
            int(id),
            text(&long(id, length)),
            text(&long(id + 1, 800)),
            int(0),
        ];
        let sql = "INSERT INTO t VALUES (?, ?, ?, ?)";
        db.execute_with(sql, &values).unwrap();
    }
    let check = |db: &mut Database, change: &str| {
        let found = rows(db, "SELECT id, a, b FROM t ORDER BY id");
        assert_eq!(found.len(), lengths.len());
        for (row, (id, length)) in found.iter().zip((1..).zip(lengths)) {
            let a = long(id, length) + change;
            assert!(
                *row == [int(id), text(&a), text(&long(id + 1, 800))],
                "{id}"
            );
        }
    };
    check(&mut db, "");
    db.execute("UPDATE t SET c = 5 WHERE LENGTH(a) > 900")
        .unwrap();
    check(&mut db, "");
    db.execute("BEGIN").unwrap();
    db.execute("UPDATE t SET a = a || '!'").unwrap();
    check(&mut db, "!");
    db.execute("ROLLBACK").unwrap();
    check(&mut db, "");
    db.execute("UPDATE t SET a = a || '!'").unwrap();
    drop(db);
    let mut db = file.open();
    check(&mut db, "!");
    let found = rows(
        &mut db,
        "SELECT c, COUNT(*), MAX(LENGTH(a)) FROM t GROUP BY c ORDER BY c",
    );
    assert_eq!(
        found,
        [[int(0), int(3), int(901)], [int(5), int(3), int(300_001)]]
    );
    let sql = "SELECT x.id FROM t x JOIN t y ON x.a = y.a WHERE y.c = 5 ORDER BY x.id";
    assert_eq!(rows(&mut db, sql), [[int(4)], [int(5)], [int(6)]]);
    db.execute("DELETE FROM t WHERE c = 5").unwrap();
    assert_eq!(rows(&mut db, "SELECT id FROM t").len(), 3);
    // An index has its own limit.
    db.execute("INSERT INTO t (id, a) VALUES (9, NULL)")
        .unwrap();
    db.execute("CREATE INDEX i ON t (a)").unwrap();
    let insert = "INSERT INTO t (id, a) VALUES (10, ?)";
    let result = db.execute_with(insert, &[text(&long(1, 5000))]);
    assert!(matches!(result, Err(Error::Limit(_))), "{result:?}");
}

/// Rows with many columns can have up to 8,160 bytes.
#[test]
fn tables_can_have_many_columns() {
    let file = TempFile::new("wide");
    let mut db = file.open();
    let create = |name: &str, count: usize| {
        let columns: Vec<_> = (0..count).map(|i| format!("c{i} INTEGER")).collect();
        format!("CREATE TABLE {name} ({})", columns.join(", "))
    };
    let result = db.execute(&create("t", 1601));
    assert!(matches!(result, Err(Error::Limit(_))), "{result:?}");
    db.execute(&create("t", 1600)).unwrap();
    let numbers = |count: usize| {
        let numbers: Vec<_> = (0..count).map(|i| i.to_string()).collect();
        let names: Vec<_> = (0..count).map(|i| format!("c{i}")).collect();
        let (names, numbers) = (names.join(", "), numbers.join(", "));
        format!("INSERT INTO t ({names}) VALUES ({numbers})")
    };
    // Numbers take 9 bytes, and NULL 1.
    db.execute("CREATE INDEX i ON t (c500)").unwrap();
    db.execute(&numbers(820)).unwrap();
    let result = db.execute(&numbers(821));
    let error = result.unwrap_err().to_string();
    assert!(
        error.contains("8168 bytes") && error.contains("8160"),
        "{error}"
    );
    db.execute(&numbers(700)).unwrap();
    db.execute("UPDATE t SET c500 = -c500, c1599 = 7 WHERE c800 IS NULL")
        .unwrap();
    let sql = "SELECT c1, c500, c699, c800, c1599 FROM t WHERE c500 = ";
    let found = rows(&mut db, &format!("{sql}500"));
    assert_eq!(found, [[int(1), int(500), int(699), int(800), Value::Null]]);
    drop(db);
    let mut db = file.open();
    let found = rows(&mut db, &format!("{sql}-500"));
    assert_eq!(found, [[int(1), int(-500), int(699), Value::Null, int(7)]]);
    assert_eq!(rows(&mut db, "SELECT * FROM t")[0].len(), 1600);
    db.execute("DELETE FROM t").unwrap();
    assert!(rows(&mut db, "SELECT c1 FROM t").is_empty());

    // Short texts can be moved out too, and take 13 bytes then.
    let columns: Vec<_> = (0..480).map(|i| format!("c{i} TEXT")).collect();
    db.execute(&format!("CREATE TABLE u ({})", columns.join(", ")))
        .unwrap();
    for length in [9, 18, 100] {
        let values: Vec<_> = (0..480).map(|i| text(&format!("{i:0length$}"))).collect();
        let marks = vec!["?"; 480].join(", ");
        db.execute_with(&format!("INSERT INTO u VALUES ({marks})"), &values)
            .unwrap();
        assert_eq!(rows(&mut db, "SELECT * FROM u"), [values]);
        db.execute("DELETE FROM u").unwrap();
    }
}

/// This file is from before rows could be large, and before it was saved which
/// key is the primary one.
#[test]
fn a_file_of_version_5_is_upgraded() {
    let file = TempFile::new("version-5");
    std::fs::write(&file, include_bytes!("data/version-5")).unwrap();
    let mut db = file.open();
    let tables: Vec<_> = db.tables().unwrap().into_iter().map(|t| t.sql).collect();
    assert!(
        tables[0].contains("id INTEGER NOT NULL UNIQUE"),
        "{tables:?}"
    );
    assert_eq!(
        rows(
            &mut db,
            "SELECT id, LENGTH(name), depth, open FROM ports ORDER BY id"
        ),
        [
            [int(1), int(6), int(17), Value::Boolean(true)],
            [int(2), int(5), int(4), Value::Boolean(false)],
            [int(3), int(900), Value::Null, Value::Null],
        ]
    );
    let long = "y".repeat(3000);
    db.execute("DROP INDEX by_depth").unwrap();
    db.execute(&format!("INSERT INTO ships VALUES (4, 2, '{long}')"))
        .unwrap();
    db.execute("CREATE TABLE new (id INTEGER PRIMARY KEY)")
        .unwrap();
    drop(db);
    assert_eq!(std::fs::read(&file).unwrap()[8], 9);
    let mut db = file.open();
    let sql = "SELECT s.id, s.name FROM ships s JOIN ports p ON p.id = s.port ORDER BY s.id";
    assert_eq!(
        rows(&mut db, sql),
        [[int(1), text("one")], [int(4), text(&long)]]
    );
}

fn real(number: f64) -> Value {
    Value::Real(number)
}

#[test]
fn real_numbers() {
    let file = TempFile::new("real");
    let mut db = file.open();
    for (expr, expected) in [
        ("1.5e0", real(1.5)),
        ("-25e-1", real(-2.5)),
        (".5E+1", real(5.0)),
        ("1e0 + 1", real(2.0)),
        ("1 / 2 + 1 / 2e0", real(0.5)),
        ("-(1e0) * 0", real(0.0)),
        ("7.5e0 % 2", real(1.5)),
        ("1e-300 * 1e-300", real(0.0)),
        ("ABS(-1e0)", real(1.0)),
        (
            "1 = 1e0 AND 1e0 IN (0, 1) AND 1 BETWEEN 5e-1 AND 15e-1",
            true.into(),
        ),
        ("9007199254740993 = 9007199254740992e0", false.into()),
        ("9007199254740993 > 9007199254740992e0", true.into()),
        ("COALESCE(NULL, 1, 2e0)", real(1.0)),
        ("CASE 1e0 WHEN 1 THEN 2 ELSE 1e-1 END", real(2.0)),
        ("CASE WHEN FALSE THEN 2e0 END", Value::Null),
        ("CAST(1 AS REAL)", real(1.0)),
        (
            "CAST(9007199254740993 AS REAL)",
            real(9_007_199_254_740_992.0),
        ),
        ("CAST(25e-1 AS INTEGER)", int(3)),
        ("CAST(-25e-1 AS INTEGER)", int(-3)),
        ("CAST(' 12\n' AS INTEGER) + 1", int(13)),
        ("CAST('1e3' AS REAL)", real(1000.0)),
        ("CAST(1e3 AS TEXT) || CAST(-5 AS TEXT)", text("1000.0-5")),
        ("CAST(1e100 AS TEXT)", text("1e100")),
        ("CAST(CAST('True' AS BOOLEAN) AS TEXT)", text("TRUE")),
        ("CAST(TRUE AS INTEGER) + CAST(5 AS INTEGER)", int(6)),
        ("CAST(0 AS BOOLEAN)", false.into()),
        ("CAST(NULL AS INTEGER) IS NULL", true.into()),
    ] {
        let found = rows(&mut db, &format!("SELECT {expr}"));
        assert_eq!(found, [[expected]], "{expr}");
    }
    for (expr, expected) in [
        ("1e0 / 0", "1.0 can't be divided by zero"),
        ("1e0 % 0e0", "1.0 can't be divided by zero"),
        ("-1e300 * 1e300", "-1e300 * 1e300 is out of range"),
        (
            "9007199254740993 + 1e0",
            "9007199254740993 can't be a REAL without being rounded",
        ),
        (
            "COALESCE(9007199254740993, 1e0)",
            "9007199254740993 can't be a REAL",
        ),
        ("CAST(1e19 AS INTEGER)", "1e19 is out of range for INTEGER"),
        (
            "CAST('1.5' AS INTEGER)",
            "'1.5' can't be converted to INTEGER",
        ),
        (
            "CAST('yes' AS BOOLEAN)",
            "'yes' can't be converted to BOOLEAN",
        ),
        ("CAST(TRUE AS REAL)", "BOOLEAN can't be converted to REAL"),
        (
            "SUBSTR('abc', 1e0)",
            "SUBSTR needs INTEGER, but was given REAL",
        ),
        ("1e0 = '1'", "REAL can't be compared with TEXT"),
        ("1e0 || '1'", "'||' needs TEXT, but was given REAL"),
        ("1e999", "number 1e999 is out of range"),
        ("1e", "invalid number '1e'"),
        ("1.5e0x", "invalid number '1.5e0x'"),
    ] {
        let error = db.execute(&format!("SELECT {expr}")).unwrap_err();
        assert!(error.to_string().contains(expected), "{expr}: {error}");
    }

    db.execute_script(
        "CREATE TABLE t (id INTEGER PRIMARY KEY, r REAL);
         CREATE INDEX i ON t (r);
         INSERT INTO t VALUES (1, 1), (2, -15e-1), (3, 1e300), (4, NULL), (5, 0e0), (6, 1 / 3e0)",
    )
    .unwrap();
    for bad in ["(7, '1')", "(1e0, 1)", "(7, 9007199254740993)"] {
        assert!(db.execute(&format!("INSERT INTO t VALUES {bad}")).is_err());
    }
    for number in [f64::NAN, f64::INFINITY] {
        let result = db.execute_with("INSERT INTO t (id, r) VALUES (7, ?)", &[real(number)]);
        assert!(matches!(result, Err(Error::Type(_))), "{result:?}");
    }
    db.execute("UPDATE t SET r = id - 7 WHERE id = 5").unwrap();
    db.execute_with("INSERT INTO t VALUES (7, ?)", &[real(-0.0)])
        .unwrap();
    drop(db);
    let mut db = file.open();
    let expected = [
        None,
        Some(-2.0),
        Some(-1.5),
        Some(0.0),
        Some(1.0 / 3.0),
        Some(1.0),
        Some(1e300),
    ];
    let expected = expected.map(|r| [r.map_or(Value::Null, real)]);
    assert_eq!(rows(&mut db, "SELECT r FROM t ORDER BY r"), expected);
    for (condition, ids) in [
        ("r = 1", vec![1]),
        ("r < 0", vec![5, 2]),
        ("r >= -2 AND r <= 1", vec![5, 2, 7, 6, 1]),
        ("r > 9223372036854775807", vec![3]),
        ("r IN (1, -15e-1)", vec![2, 1]),
        ("r IN (SELECT id FROM t)", vec![1]),
        ("id = 2e0", vec![2]),
        ("id = 25e-1", vec![]),
        ("id > 55e-1 AND id < 1e300", vec![7, 6]),
        ("id <= 15e-1 AND id >= -1e300", vec![1]),
        ("id IN (SELECT r FROM t)", vec![1]),
        ("id < -1e300 OR id > 1e300", vec![]),
    ] {
        let found = rows(
            &mut db,
            &format!("SELECT id FROM t WHERE {condition} ORDER BY r"),
        );
        let ids: Vec<_> = ids.into_iter().map(|id| vec![int(id)]).collect();
        assert_eq!(found, ids, "{condition}");
    }
    let plan = rows(&mut db, "EXPLAIN SELECT * FROM t WHERE id = 2e0");
    assert!(plan[0][0].to_string().contains("the key (id)"), "{plan:?}");
    let found = rows(
        &mut db,
        "SELECT SUM(r), MIN(r), COUNT(DISTINCT r), SUM(id) FROM t WHERE r < 1e9 AND r <> 1 / 3e0",
    );
    assert_eq!(found, [[real(-2.5), real(-2.0), int(4), int(15)]]);
    let found = rows(
        &mut db,
        "SELECT 1 UNION SELECT 1e0 UNION SELECT NULL ORDER BY 1",
    );
    assert_eq!(found, [[Value::Null], [real(1.0)]]);
    let found = rows(&mut db, "SELECT 2 INTERSECT SELECT 2e0");
    assert_eq!(found, [[real(2.0)]]);
    assert!(
        db.execute("SELECT SUM(r) * 0 + SUM(r * 1e300) FROM t")
            .is_err()
    );

    // A NULL from the query around it keeps its type.
    let sql = "SELECT (SELECT COALESCE(x.r, 1)) / 2 FROM t x WHERE id = 4";
    assert_eq!(rows(&mut db, sql), [[real(0.5)]]);
    let result = db.execute_with("SELECT CAST(? AS TEXT)", &[real(-0.0)]);
    let Ok(QueryResult::Rows { rows, .. }) = result else {
        panic!("{result:?}");
    };
    assert_eq!(rows, [[text("0.0")]]);

    let QueryResult::Rows { rows, .. } = db.execute("SELECT 15e-1, 2").unwrap() else {
        panic!()
    };
    let read = |place: usize| <f64 as tradewinddb::FromValue>::from_value(&rows[0][place]);
    assert_eq!((read(0).unwrap(), read(1).unwrap()), (1.5, 2.0));
}

fn decimal(number: &str) -> Value {
    Value::Decimal(number.parse().unwrap())
}

#[test]
fn exact_numbers() {
    let file = TempFile::new("decimal");
    let mut db = file.open();
    // As texts, because 1.5 and 1.50 are equal.
    for (expr, expected) in [
        ("12.50", "12.50"),
        ("-.5", "-0.5"),
        ("0.1 + 0.2", "0.3"),
        ("1.50 + 1", "2.50"),
        ("1 - 0.001", "0.999"),
        ("-(1.5) * 2.00", "-3.000"),
        ("10 / 4.0", "2.5"),
        ("2 / 3.0", "0.6666666666666667"),
        ("7.5 % 2", "1.5"),
        ("1 / 2 + 0.5", "0.5"),
        ("1.5 + 1e0", "2.5"),
        ("ABS(-1.50)", "1.50"),
        ("ROUND(2.345, 2)", "2.35"),
        ("ROUND(-2.5)", "-3"),
        ("ROUND(1234.5, -2)", "1200"),
        ("ROUND(2.5, 3)", "2.5"),
        ("ROUND(1250, -2)", "1300"),
        ("ROUND(7, 2)", "7"),
        ("ROUND(2.675e0, 2)", "2.68"),
        ("ROUND(25e-1)", "3.0"),
        ("ROUND(1e300, 2)", "1e300"),
        ("ROUND(155e298, -299)", "1.6e300"),
        ("ROUND(1e-300, 2)", "0.0"),
        ("COALESCE(ROUND(1.5, NULL), 1)", "1"),
        ("COALESCE(NULL, 1, 2.50)", "1"),
        ("COALESCE(1.5, 2e0)", "1.5"),
        ("CASE WHEN TRUE THEN 1.10 ELSE 2e0 END", "1.1"),
        ("CAST(2.5 AS INTEGER)", "3"),
        ("CAST(-2.45 AS DECIMAL(3, 1))", "-2.5"),
        ("CAST(1 AS DECIMAL(3, 2))", "1.00"),
        ("CAST(12.5 AS DECIMAL)", "13"),
        ("CAST(0.1 AS REAL)", "0.1"),
        ("CAST(1e-1 AS DECIMAL(20, 19))", "0.1000000000000000000"),
        ("CAST(' 1.005 ' AS NUMERIC(3, 2))", "1.01"),
        ("CAST('1e3' AS DECIMAL(4))", "1000"),
        ("CAST(1e-300 AS DECIMAL(3, 2))", "0.00"),
        (
            "CAST('0.4999999999999999999999999999999999999999' AS DECIMAL)",
            "0",
        ),
        (
            "CAST(49e-39 AS DECIMAL(38, 37))",
            "0.0000000000000000000000000000000000000",
        ),
    ] {
        let found = rows(&mut db, &format!("SELECT CAST({expr} AS TEXT)"));
        assert_eq!(found, [[text(expected)]], "{expr}");
    }
    for condition in [
        "1.5 = 1.50",
        "1 = 1.000 AND 1.1 > 1",
        "0.1 = 1e-1",
        "0.1 + 0.2 <> 1e-1 + 2e-1",
        "3e0 IN (1, 3.0)",
        "0.5 BETWEEN 1e-1 AND 5e-1",
        "0.1 IN (SELECT 1e-1)",
        "1e-1 IN (SELECT 0.1)",
        "1e-1 NOT IN (SELECT 0.2 UNION SELECT 1)",
        "CASE 0.1 WHEN 1e-1 THEN TRUE END",
        "9223372036854775807 < 9223372036854775807.1",
        "9007199254740993 IN (1e0, 9007199254740993.0)",
        "0.1 NOT IN (0.10000000000000000001, 5e0)",
        "0.1 IN (1e-1, 0.2)",
        "0.1 NOT BETWEEN 0.10000000000000000001 AND 5e0",
        "CASE 0.1 WHEN 5e0 THEN FALSE WHEN 0.10000000000000000001 THEN FALSE ELSE TRUE END",
    ] {
        let found = rows(&mut db, &format!("SELECT {condition}"));
        assert_eq!(found, [[Value::Boolean(true)]], "{condition}");
    }
    for (expr, expected) in [
        ("1.5 / 0", "1.5 can't be divided by zero"),
        ("1 % 0.0", "1 can't be divided by zero"),
        (
            "99999999999999999999999999999999999999.5",
            "has more than 38 digits",
        ),
        (
            "1000000000000000000.1 * 1000000000000000000.1",
            "has more than 38 digits",
        ),
        (
            "CAST(99.95 AS DECIMAL(3, 1))",
            "99.95 is out of range for DECIMAL(3, 1)",
        ),
        (
            "CAST(1e40 AS DECIMAL(38))",
            "1e40 is out of range for DECIMAL(38, 0)",
        ),
        (
            "CAST('1,5' AS DECIMAL(3, 1))",
            "'1,5' can't be converted to DECIMAL(3, 1)",
        ),
        (
            "CAST(TRUE AS DECIMAL)",
            "BOOLEAN can't be converted to DECIMAL(38, 0)",
        ),
        (
            "CAST(1 AS DECIMAL(39))",
            "expected the number of digits, from 1 to 38",
        ),
        (
            "CAST(1 AS DECIMAL(3, 4))",
            "expected the number of digits after the point, from 0 to 3",
        ),
        (
            "SUBSTR('abc', 1.0)",
            "SUBSTR needs INTEGER, but was given DECIMAL",
        ),
        (
            "ROUND(1, 2, 3)",
            "ROUND needs one or two numbers, but was given 3",
        ),
        (
            "ROUND(9223372036854775807, -1)",
            "ROUND(9223372036854775807, -1) is out of range",
        ),
    ] {
        let error = db.execute(&format!("SELECT {expr}")).unwrap_err();
        assert!(error.to_string().contains(expected), "{expr}: {error}");
    }

    db.execute_script(
        "CREATE TABLE t (id INTEGER PRIMARY KEY, price DECIMAL(6, 2), r REAL);
         CREATE INDEX i ON t (price);
         INSERT INTO t VALUES (1, 1, 1e-1), (2, -15.255, 2), (3, 9999.994, 3), (4, NULL, 4.25),
             (5, 0.1, 0.1)",
    )
    .unwrap();
    for bad in ["9999.995", "10000", "1e0", "'1'"] {
        let sql = format!("INSERT INTO t (id, price) VALUES (6, {bad})");
        assert!(db.execute(&sql).is_err(), "{bad}");
    }
    db.execute("UPDATE t SET price = price / 3 WHERE id = 1")
        .unwrap();
    drop(db);
    let mut db = file.open();
    let sql = "SELECT CAST(price AS TEXT) FROM t WHERE price IS NOT NULL ORDER BY price";
    let expected = ["-15.26", "0.10", "0.33", "9999.99"].map(|price| [text(price)]);
    assert_eq!(rows(&mut db, sql), expected);
    for (condition, ids) in [
        ("price = 0.330", vec![1]),
        ("price = 0.331", vec![]),
        ("price < 0.331 AND price > -15.261", vec![2, 5, 1]),
        ("price > 1e0", vec![3]),
        ("price IN (1e-1, 0.33)", vec![5, 1]),
        ("price IN (1, 2e0)", vec![]),
        ("price BETWEEN 1e-1 AND 0.33", vec![5, 1]),
        ("price BETWEEN 0 AND 33e-2", vec![5, 1]),
        ("r IN (0.1, 2, 7.5)", vec![2, 5, 1]),
        ("price >= 9999.991 OR price < 0", vec![2]),
        ("price < 123456789", vec![2, 5, 1, 3]),
        ("price > -123456789 AND price <= 0.10", vec![2, 5]),
        ("price = r", vec![5]),
        ("price IN (SELECT r FROM t)", vec![5]),
        ("id IN (1.0, 2.5)", vec![1]),
    ] {
        let found = rows(
            &mut db,
            &format!("SELECT id FROM t WHERE {condition} ORDER BY price"),
        );
        let ids: Vec<_> = ids.into_iter().map(|id| vec![int(id)]).collect();
        assert_eq!(found, ids, "{condition}");
    }
    let joined = rows(
        &mut db,
        "SELECT a.id, b.id FROM t a JOIN t b ON a.price = b.r",
    );
    assert_eq!(joined, [[int(5), int(1)], [int(5), int(5)]]);
    let sql = "SELECT a.id FROM t a JOIN (SELECT r AS price FROM t) b USING (price)";
    assert_eq!(rows(&mut db, sql).len(), 2);
    let sql = "SELECT SUM(price), AVG(price), AVG(id), AVG(r), AVG(DISTINCT id / 2), MAX(price)
        FROM t WHERE id <> 3 AND id <> 4";
    let expected = [
        decimal("-14.83"),
        decimal("-4.943333333333333"),
        real(8.0 / 3.0),
        real(2.2 / 3.0),
        real(1.0),
        decimal("0.33"),
    ];
    assert_eq!(rows(&mut db, sql), [expected]);
    assert_eq!(
        rows(&mut db, "SELECT AVG(id) FROM t WHERE id > 9"),
        [[Value::Null]]
    );
    let found = rows(
        &mut db,
        "SELECT 1 UNION SELECT 1.0 UNION SELECT 1.50 ORDER BY 1",
    );
    assert_eq!(found, [[decimal("1")], [decimal("1.5")]]);
    // Numbers that are equal can be written differently.
    let sql = "SELECT (SELECT CAST(t.x AS TEXT)) FROM (SELECT 1.5 AS x UNION ALL SELECT 1.50) t";
    assert_eq!(rows(&mut db, sql), [[text("1.5")], [text("1.50")]]);
    let sql = "SELECT CAST(1.50 AS TEXT) FROM t WHERE id = 1 GROUP BY CAST(1.5 AS TEXT)";
    assert_eq!(rows(&mut db, sql), [[text("1.50")]]);
    // What is left out of a sum can be too large for one.
    db.execute_script(
        "CREATE TABLE large (id INTEGER, d DECIMAL(38), r REAL);
         INSERT INTO large VALUES (1, CAST('99999999999999999999999999999999999999' AS DECIMAL), 1e308),
             (2, 1, 1e308), (3, -1, 0), (4, -5, 0)",
    )
    .unwrap();
    let sql = "SELECT COUNT(d), COUNT(r), CAST(SUM(d) AS TEXT), CAST(AVG(d) AS TEXT) FROM large";
    let expected = [
        int(4),
        int(4),
        text("99999999999999999999999999999999999994"),
        text("24999999999999999999999999999999999999"),
    ];
    assert_eq!(rows(&mut db, sql), [expected]);
    for sql in ["SUM(d) FROM large WHERE id < 3", "SUM(r) FROM large"] {
        let error = db.execute(&format!("SELECT {sql}")).unwrap_err();
        assert!(matches!(error, Error::Arithmetic(_)), "{error}");
    }

    let tables: Vec<_> = db.tables().unwrap().into_iter().map(|t| t.sql).collect();
    assert!(
        tables.iter().any(|sql| sql.contains("price DECIMAL(6, 2)")),
        "{tables:?}"
    );

    let price = tradewinddb::Decimal::new(125, 1).unwrap();
    db.execute_with("INSERT INTO t (id, price) VALUES (7, ?)", &[price.into()])
        .unwrap();
    assert_eq!(
        rows(&mut db, "SELECT price FROM t WHERE id = 7"),
        [[decimal("12.50")]]
    );
}

#[test]
fn blobs_dates_and_times() {
    let file = TempFile::new("times");
    let mut db = file.open();
    for (expr, expected) in [
        ("X'00fF'", "X'00FF'"),
        ("x''", "X''"),
        ("X'01' || X'02' || X'0304'", "X'01020304'"),
        ("LENGTH(X'0102')", "2"),
        ("SUBSTR(X'010203', 2)", "X'0203'"),
        ("SUBSTR(X'010203', 0, 2)", "X'01'"),
        ("CAST('aé' AS BLOB)", "X'61C3A9'"),
        ("CAST(' ' AS BLOB)", "X'20'"),
        ("CAST(X'61C3A9' AS TEXT)", "aé"),
        ("DATE '2027-01-31'", "2027-01-31"),
        ("timestamp '2027-01-31'", "2027-01-31 00:00:00"),
        (
            "TIMESTAMP '2027-01-31T01:02:03.450Z'",
            "2027-01-31 01:02:03.45",
        ),
        ("CAST(' 2027-01-31 ' AS DATE)", "2027-01-31"),
        (
            "CAST(DATE '2027-01-31' AS TIMESTAMP)",
            "2027-01-31 00:00:00",
        ),
        ("CAST(TIMESTAMP '1969-12-31 23:59' AS DATE)", "1969-12-31"),
        (
            "CAST(TIMESTAMP '1969-12-31 23:59' AS TEXT)",
            "1969-12-31 23:59:00",
        ),
        ("DATE '2027-02-28' + 1", "2027-03-01"),
        ("1 + DATE '2028-02-28'", "2028-02-29"),
        ("DATE '2027-01-01' - 1 - 1", "2026-12-30"),
        ("DATE '2027-01-01' - DATE '2026-01-01' + 1", "366"),
        ("2 * (DATE '2027-01-01' - DATE '2026-12-31')", "2"),
        ("DATE '2027-01-01' + NULL", "NULL"),
        ("NULL - DATE '2027-01-01'", "NULL"),
        ("COALESCE(NULL - 1, DATE '2027-01-01')", "2027-01-01"),
        ("COALESCE(DATE '2027-01-01' - NULL, 5)", "5"),
        ("NULL || NULL || X'00'", "NULL"),
        ("SUBSTR(NULL, 1, -1)", "NULL"),
        ("CASE 'a' WHEN 'a' THEN X'00' END", "X'00'"),
        ("EXTRACT(YEAR FROM DATE '2027-08-31')", "2027"),
        ("EXTRACT(quarter FROM DATE '2027-08-31')", "3"),
        ("EXTRACT(MONTH FROM DATE '2027-08-31')", "8"),
        ("EXTRACT(DAY FROM DATE '2027-08-31')", "31"),
        ("EXTRACT(DOW FROM DATE '2027-08-31')", "2"),
        ("EXTRACT(DOY FROM DATE '2027-12-31')", "365"),
        ("EXTRACT(HOUR FROM TIMESTAMP '1960-08-31 23:58:59.5')", "23"),
        (
            "EXTRACT(MINUTE FROM TIMESTAMP '1960-08-31 23:58:59.5')",
            "58",
        ),
        (
            "EXTRACT(SECOND FROM TIMESTAMP '1960-08-31 23:58:59.5')",
            "59.500000",
        ),
        (
            "EXTRACT(EPOCH FROM TIMESTAMP '1969-12-31 23:59:59.5')",
            "-0.500000",
        ),
        ("EXTRACT(EPOCH FROM DATE '1970-01-02')", "86400.000000"),
        ("EXTRACT(EPOCH FROM NULL)", "NULL"),
        ("TO_TIMESTAMP(86400)", "1970-01-02 00:00:00"),
        ("TO_TIMESTAMP(-0.5)", "1969-12-31 23:59:59.5"),
        ("TO_TIMESTAMP(NULL)", "NULL"),
        ("COALESCE(NULL, DATE '2027-01-01')", "2027-01-01"),
    ] {
        let found = value_of(&mut db, expr).unwrap_or_else(|e| panic!("{expr}: {e}"));
        assert_eq!(found.to_string(), expected, "{expr}");
    }
    for condition in [
        "X'01' < X'0100' AND X'FF' > X'01' AND X'01' = X'01'",
        "DATE '2027-01-01' < DATE '2027-01-02'",
        "TIMESTAMP '2027-01-01' = TIMESTAMP '2027-01-01 00:00'",
        "DATE '2027-01-05' BETWEEN DATE '2027-01-01' AND DATE '2027-01-05'",
        "CURRENT_TIMESTAMP = current_timestamp",
        "CURRENT_DATE = CAST(CURRENT_TIMESTAMP AS DATE)",
        "CURRENT_TIMESTAMP = (SELECT MAX(x.t) FROM (SELECT CURRENT_TIMESTAMP AS t) x)",
    ] {
        let found = value_of(&mut db, condition).unwrap();
        assert_eq!(found, Value::Boolean(true), "{condition}");
    }
    for (expr, expected) in [
        ("X'0'", "two digits for each byte"),
        ("X'0g'", "two digits for each byte"),
        ("X'00", "BLOB is not closed"),
        ("DATE '2027-02-29'", "a DATE is written as"),
        ("TIMESTAMP '2027-02-28 24:00'", "a TIMESTAMP is written as"),
        ("CAST(X'FF' AS TEXT)", "isn't UTF-8"),
        (
            "CAST('2027-1-1' AS DATE)",
            "'2027-1-1' can't be converted to DATE",
        ),
        ("CAST(1 AS DATE)", "INTEGER can't be converted to DATE"),
        ("CAST(1 AS BLOB)", "INTEGER can't be converted to BLOB"),
        ("X'00' || 'a'", "'||' needs BLOB, but was given TEXT"),
        ("X'00' = 'a'", "BLOB can't be compared with TEXT"),
        (
            "DATE '2027-01-01' = '2027-01-01'",
            "DATE can't be compared with TEXT",
        ),
        (
            "DATE '2027-01-01' = TIMESTAMP '2027-01-01'",
            "DATE can't be compared with TIMESTAMP",
        ),
        (
            "DATE '2027-01-01' + 1.5",
            "'+' needs a number, but was given DATE",
        ),
        (
            "DATE '2027-01-01' * 2",
            "'*' needs a number, but was given DATE",
        ),
        (
            "1 - DATE '2027-01-01'",
            "'-' needs a number, but was given DATE",
        ),
        ("DATE '9999-12-31' + 1", "9999-12-31 + 1 is out of range"),
        ("DATE '2027-01-01' - 9223372036854775807", "is out of range"),
        ("TO_TIMESTAMP(1000000000000)", "is out of range"),
        (
            "TO_TIMESTAMP(1e0)",
            "TO_TIMESTAMP needs DECIMAL, but was given REAL",
        ),
        ("EXTRACT(HOUR FROM DATE '2027-01-01')", "a DATE has no HOUR"),
        ("EXTRACT(HOUR FROM 5)", "EXTRACT needs DATE or TIMESTAMP"),
        ("EXTRACT(WEEK FROM 5)", "expected one of YEAR, QUARTER"),
        (
            "LENGTH(5)",
            "LENGTH needs TEXT or BLOB, but was given INTEGER",
        ),
    ] {
        let error = value_of(&mut db, expr).unwrap_err().to_string();
        assert!(error.contains(expected), "{expr}: {error}");
    }

    let QueryResult::Rows { columns, .. } = db
        .execute("SELECT x'0aFF' , Date  '2027-01-31', CURRENT_date, EXTRACT(year from DATE '2027-01-31')")
        .unwrap()
    else {
        panic!("no rows");
    };
    let expected = [
        "x'0aFF'",
        "Date '2027-01-31'",
        "CURRENT_date",
        "EXTRACT(year from DATE '2027-01-31')",
    ];
    assert_eq!(columns, expected);

    // These are still names, unlike CURRENT_DATE.
    db.execute_script(
        "CREATE TABLE t (id INTEGER PRIMARY KEY, date DATE, timestamp TIMESTAMP, blob BLOB);
         CREATE INDEX by_date ON t (date);
         CREATE UNIQUE INDEX by_blob ON t (blob)",
    )
    .unwrap();
    assert!(db.execute("CREATE TABLE u (current_date DATE)").is_err());
    let insert = Prepared::new("INSERT INTO t VALUES (?, ?, ?, ?)").unwrap();
    let time: Timestamp = "2027-01-02 03:04:05.678901".parse().unwrap();
    for id in 0..30 {
        let date = Date::from_days(20_000 - id).unwrap();
        let bytes: Vec<u8> = vec![id as u8; 1 + 300 * id as usize % 900];
        let values = [id.into(), date.into(), time.into(), bytes.into()];
        db.execute_with(&insert, &values).unwrap();
    }
    for bad in ["'2027-01-01'", "1", "TIMESTAMP '2027-01-01'", "X'00'"] {
        let result = db.execute(&format!("INSERT INTO t (id, date) VALUES (99, {bad})"));
        assert!(matches!(result, Err(Error::Type(_))), "{bad}: {result:?}");
    }
    let result = db.execute("INSERT INTO t (id, blob) VALUES (99, X'00')");
    assert!(matches!(result, Err(Error::Constraint(_))), "{result:?}");
    drop(db);
    let mut db = file.open();
    let sql =
        "SELECT id, blob, timestamp, date FROM t WHERE date BETWEEN ? - 1 AND ? ORDER BY date";
    let date = Date::from_days(19_995).unwrap();
    for row in db.query(sql, &[date.into(), date.into()]).unwrap() {
        let row = row.unwrap();
        let id: i64 = row.get(0).unwrap();
        let found: Date = row.get("date").unwrap();
        assert_eq!(i64::from(found.days()), 20_000 - id);
        assert_eq!(row.get::<Timestamp>("timestamp").unwrap(), time);
        assert_eq!(row.get::<Vec<u8>>("blob").unwrap()[0], id as u8);
        assert!(row.get::<String>("blob").is_err() && row.get::<Date>("blob").is_err());
    }
    let plan = rows(
        &mut db,
        "EXPLAIN SELECT id FROM t WHERE date > DATE '2024-10-01' + 1",
    );
    assert!(format!("{plan:?}").contains("by_date"), "{plan:?}");
    let found = rows(
        &mut db,
        "SELECT id FROM t WHERE blob = X'00' OR date = DATE '2024-10-03'",
    );
    assert_eq!(found, [[int(0)], [int(1)]]);
    let sql = "SELECT MIN(date), MAX(blob), COUNT(DISTINCT timestamp) FROM t WHERE id < 3";
    let expected = [
        Date::from_days(19_998).unwrap().into(),
        vec![2u8; 601].into(),
        int(1),
    ];
    assert_eq!(rows(&mut db, sql), [expected]);

    // The time is that of each run, not of when the statement was parsed.
    let before = Timestamp::now();
    let now = Prepared::new("SELECT CURRENT_TIMESTAMP, id FROM t WHERE id < ?").unwrap();
    std::thread::sleep(Duration::from_millis(2));
    let mut times = Vec::new();
    for _ in 0..2 {
        let QueryResult::Rows { rows, .. } = db.execute_with(&now, &[int(2)]).unwrap() else {
            panic!("no rows");
        };
        assert_eq!(rows[0][0], rows[1][0]);
        times.push(Timestamp::from_value(&rows[0][0]).unwrap());
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(before < times[0] && times[0] < times[1] && times[1] < Timestamp::now());
    db.execute_script(
        "INSERT INTO t (id, timestamp) VALUES (40, CURRENT_TIMESTAMP);
         UPDATE t SET date = CURRENT_DATE WHERE id = 40",
    )
    .unwrap();
    let sql = "SELECT id FROM t WHERE date = CURRENT_DATE AND timestamp <= CURRENT_TIMESTAMP";
    // Unless midnight was between the two.
    assert!(rows(&mut db, sql).len() <= 1);
    let found = db.query("SELECT CURRENT_DATE", &[]).unwrap().next();
    assert!(found.unwrap().unwrap().get::<Date>(0).unwrap() >= times[0].date());
}

#[test]
fn numbers_can_be_assigned_automatically() {
    let file = TempFile::new("identity");
    let mut db = file.open();
    db.execute(
        "CREATE TABLE t (id INTEGER NOT NULL GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY, a TEXT)",
    )
    .unwrap();
    let sql = "CREATE TABLE t (\n  id INTEGER GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY,\n  \
               a TEXT\n)";
    let ids = |db: &mut Database, sql: &str| -> Vec<i64> {
        let rows = rows(db, sql).into_iter();
        let ids = rows.map(|row| match row[0] {
            Value::Integer(id) => id,
            _ => panic!("{row:?}"),
        });
        ids.collect()
    };
    let insert =
        |db: &mut Database, rest: &str| ids(db, &format!("INSERT INTO t {rest} RETURNING id"));
    assert_eq!(insert(&mut db, "(a) VALUES ('a')"), [1]);
    assert_eq!(insert(&mut db, "DEFAULT VALUES"), [2]);
    assert_eq!(insert(&mut db, "VALUES (DEFAULT, 'b')"), [3]);
    // Its own numbers are followed by larger ones.
    assert_eq!(
        insert(&mut db, "VALUES (10, 'c'), (DEFAULT, 'd')"),
        [10, 11]
    );
    assert_eq!(insert(&mut db, "VALUES (-5, 'e')"), [-5]);
    assert_eq!(insert(&mut db, "(a) VALUES ('f')"), [12]);

    // None is used again, also if its row is gone.
    db.execute("DELETE FROM t WHERE id > 3").unwrap();
    db.close().unwrap();
    let mut db = file.open();
    assert_eq!(db.tables().unwrap()[0].sql, sql);
    assert_eq!(insert(&mut db, "(a) VALUES ('g')"), [13]);
    db.execute("UPDATE t SET id = 20 WHERE id = 13").unwrap();
    assert_eq!(insert(&mut db, "(a) VALUES ('h')"), [21]);
    db.execute("UPDATE t SET id = DEFAULT WHERE id >= 20")
        .unwrap();
    let many = insert(&mut db, "(a) SELECT 'i' FROM t");
    assert!(many.len() == 6 && many[0] > 23, "{many:?}");
    assert!(many.is_sorted_by(|a, b| a < b), "{many:?}");

    // `NULL` is a value, and isn't allowed.
    let error = db.execute("INSERT INTO t VALUES (NULL, '')").unwrap_err();
    assert!(matches!(error, Error::Constraint(_)), "{error}");

    // The same in a transaction, whose numbers can go on after the table changes.
    db.execute("BEGIN").unwrap();
    let first = insert(&mut db, "(a) VALUES ('j')")[0];
    for sql in [
        "ALTER TABLE t ADD b INTEGER DEFAULT 1",
        "ALTER TABLE t RENAME TO u",
    ] {
        db.execute(sql).unwrap();
    }
    db.execute("ALTER TABLE u RENAME TO t").unwrap();
    db.execute("ALTER TABLE t RENAME id TO number").unwrap();
    let second = ids(&mut db, "INSERT INTO t (a) VALUES ('k') RETURNING number")[0];
    assert!(second > first);
    db.execute("COMMIT").unwrap();
    db.execute("DELETE FROM t").unwrap();
    let third = ids(&mut db, "INSERT INTO t (a) VALUES ('l') RETURNING number")[0];
    assert!(third > second);

    // And in one that creates the table.
    db.execute("BEGIN").unwrap();
    db.execute("CREATE TABLE v (a TEXT, id INTEGER GENERATED BY DEFAULT AS IDENTITY)")
        .unwrap();
    db.execute("INSERT INTO v VALUES ('a', DEFAULT), ('b', 7), ('c', DEFAULT)")
        .unwrap();
    db.execute("COMMIT").unwrap();
    db.execute("INSERT INTO v (a) VALUES ('d')").unwrap();
    assert_eq!(ids(&mut db, "SELECT id FROM v ORDER BY a"), [1, 7, 8, 9]);

    // There is nothing after the largest number.
    db.execute("BEGIN").unwrap();
    db.execute("INSERT INTO v VALUES ('z', 9223372036854775804)")
        .unwrap();
    for _ in 0..3 {
        db.execute("INSERT INTO v (a) VALUES ('d')").unwrap();
    }
    db.execute("COMMIT").unwrap();
    let error = db.execute("INSERT INTO v (a) VALUES ('d')").unwrap_err();
    assert!(matches!(error, Error::Limit(_)), "{error}");

    // A new column needs a table without rows.
    db.execute("CREATE TABLE w (a INTEGER)").unwrap();
    db.execute("INSERT INTO w VALUES (1)").unwrap();
    let add = "ALTER TABLE w ADD id INTEGER GENERATED ALWAYS AS IDENTITY";
    let error = db.execute(add).unwrap_err().to_string();
    assert!(
        error.contains("its numbers are assigned automatically"),
        "{error}"
    );
    db.execute("DELETE FROM w").unwrap();
    db.execute(add).unwrap();
    db.execute("INSERT INTO w VALUES (1, DEFAULT), (2, DEFAULT)")
        .unwrap();
    assert_eq!(ids(&mut db, "SELECT id FROM w ORDER BY a"), [1, 2]);
    db.execute("DELETE FROM w").unwrap();
    let error = db.execute(&add.replace("id", "b")).unwrap_err().to_string();
    assert!(error.contains("only one column"), "{error}");
    db.execute("ALTER TABLE w DROP id").unwrap();
    db.execute("INSERT INTO w VALUES (3)").unwrap();
}

#[test]
fn numbers_can_start_later() {
    let file = TempFile::new("start-with");
    let mut db = file.open();
    let next = |db: &mut Database, table: &str| {
        let sql = format!("INSERT INTO {table} (a) VALUES (0) RETURNING id");
        rows(db, &sql)[0][0].clone()
    };
    db.execute_script(
        "CREATE TABLE t (id INTEGER GENERATED ALWAYS AS IDENTITY (START WITH 10), a INTEGER);
         CREATE TABLE last (id INTEGER GENERATED BY DEFAULT AS IDENTITY
                            (START WITH 9223372036854775807) PRIMARY KEY, a INTEGER);
         CREATE TABLE u (a INTEGER);
         ALTER TABLE u ADD id INTEGER GENERATED ALWAYS AS IDENTITY (START WITH 5);",
    )
    .unwrap();
    // Another session gets them too.
    db.close().unwrap();
    let mut db = file.open();
    assert_eq!(next(&mut db, "t"), int(10));
    assert_eq!(next(&mut db, "t"), int(11));
    assert_eq!(next(&mut db, "u"), int(5));
    assert_eq!(next(&mut db, "last"), int(i64::MAX));
    let result = db.execute("INSERT INTO last (a) VALUES (0)");
    assert!(matches!(result, Err(Error::Limit(_))), "{result:?}");

    // In the transaction that creates it, too.
    db.execute_script(
        "BEGIN;
         CREATE TABLE v (a INTEGER, id INTEGER GENERATED ALWAYS AS IDENTITY (START WITH 7));
         ALTER TABLE u DROP COLUMN id;
         ALTER TABLE u ADD id INTEGER GENERATED ALWAYS AS IDENTITY;
         CREATE TABLE IF NOT EXISTS t (id INTEGER GENERATED ALWAYS AS IDENTITY (START WITH 99));",
    )
    .unwrap_err();
    db.execute("ROLLBACK").unwrap();
    db.execute_script(
        "BEGIN;
         CREATE TABLE v (a INTEGER, id INTEGER GENERATED ALWAYS AS IDENTITY (START WITH 7));
         CREATE TABLE w (a INTEGER);
         ALTER TABLE w ADD id INTEGER GENERATED ALWAYS AS IDENTITY (START WITH 3);
         CREATE TABLE IF NOT EXISTS t (id INTEGER GENERATED ALWAYS AS IDENTITY (START WITH 99));",
    )
    .unwrap();
    assert_eq!(next(&mut db, "v"), int(7));
    assert_eq!(next(&mut db, "w"), int(3));
    assert_eq!(next(&mut db, "t"), int(12));
    db.execute("COMMIT").unwrap();
    assert_eq!(next(&mut db, "v"), int(8));
    assert_eq!(next(&mut db, "w"), int(4));
    for start in ["0", "-1", "1.5", "9223372036854775809", "", "'1'"] {
        let sql = format!(
            "CREATE TABLE x (id INTEGER GENERATED ALWAYS AS IDENTITY (START WITH {start}))"
        );
        assert!(
            matches!(db.execute(&sql), Err(Error::Syntax { .. })),
            "{start}"
        );
    }
    assert_eq!(db.check().unwrap(), []);
}

#[test]
fn numbers_can_be_assigned_always() {
    let file = TempFile::new("always");
    let mut db = file.open();
    db.execute("CREATE TABLE t (id INTEGER GENERATED ALWAYS AS IDENTITY UNIQUE, a INTEGER)")
        .unwrap();
    assert_eq!(
        db.tables().unwrap()[0].sql,
        "CREATE TABLE t (\n  id INTEGER GENERATED ALWAYS AS IDENTITY UNIQUE,\n  a INTEGER\n)"
    );
    db.execute("INSERT INTO t VALUES (DEFAULT, 1)").unwrap();
    db.execute("INSERT INTO t (a) SELECT 2").unwrap();
    for sql in [
        "INSERT INTO t VALUES (DEFAULT, 3), (3, 3)",
        "INSERT INTO t SELECT 3, 3",
        "INSERT INTO t VALUES (NULL, 3)",
        "UPDATE t SET id = 3 WHERE a = 1",
        "UPDATE t SET id = id",
    ] {
        let error = db.execute(sql).unwrap_err();
        assert_eq!(
            error.to_string(),
            "column 'id' is GENERATED ALWAYS, so it can only be set to DEFAULT",
            "{sql}"
        );
    }
    db.execute("INSERT INTO t (a, id) OVERRIDING SYSTEM VALUE VALUES (3, 50)")
        .unwrap();
    db.execute("UPDATE t SET id = DEFAULT WHERE a = 1").unwrap();
    assert_eq!(
        rows(&mut db, "SELECT id, a FROM t ORDER BY id"),
        [[int(2), int(2)], [int(50), int(3)], [int(51), int(1)]]
    );

    for (sql, expected) in [
        (
            "CREATE TABLE u (a TEXT GENERATED ALWAYS AS IDENTITY)",
            "only an INTEGER",
        ),
        (
            "CREATE TABLE u (a INTEGER GENERATED AS IDENTITY)",
            "expected ALWAYS or BY DEFAULT",
        ),
        (
            "CREATE TABLE u (a INTEGER DEFAULT 1 GENERATED ALWAYS AS IDENTITY)",
            "found 'generated'",
        ),
        (
            "CREATE TABLE u (a INTEGER GENERATED ALWAYS AS IDENTITY DEFAULT 1)",
            "found 'default'",
        ),
        (
            "CREATE TABLE u (a INTEGER GENERATED ALWAYS AS IDENTITY, \
             b INTEGER GENERATED ALWAYS AS IDENTITY)",
            "only one column",
        ),
    ] {
        let error = db.execute(sql).unwrap_err().to_string();
        assert!(error.contains(expected), "{sql}: {error}");
    }
}

/// The message of the error that a statement gives.
fn error_of(db: &mut Database, sql: &str) -> String {
    match db.execute(sql) {
        Err(e) => e.to_string(),
        Ok(result) => panic!("{sql}: {result:?}"),
    }
}

#[test]
fn checks_keep_rows_right() {
    let file = TempFile::new("checks");
    let mut db = file.open();
    db.execute(
        "CREATE TABLE t (id INTEGER PRIMARY KEY CHECK (id > 0), a INTEGER CHECK (a <> 5)
         CONSTRAINT small CHECK (a < 100), \"The End\" DATE, start DATE,
         CHECK (start  <= t.\"The End\"), CONSTRAINT \"x y\" CHECK (a IS NOT NULL OR id < 10))",
    )
    .unwrap();
    let sql = "CREATE TABLE t (\n  id INTEGER PRIMARY KEY,\n  a INTEGER,\n  \"the end\" DATE,\n  \
               start DATE,\n  CONSTRAINT t_id_check CHECK (id > 0),\n  \
               CONSTRAINT t_a_check CHECK (a <> 5),\n  CONSTRAINT small CHECK (a < 100),\n  \
               CONSTRAINT t_check CHECK (start <= t.\"The End\"),\n  \
               CONSTRAINT \"x y\" CHECK (a IS NOT NULL OR id < 10)\n)";
    for _ in 0..2 {
        assert_eq!(db.tables().unwrap()[0].sql, sql);
        db.close().unwrap();
        db = file.open();
    }

    db.execute("INSERT INTO t VALUES (1, 4, '2027-01-02', '2027-01-01'), (2, NULL, NULL, NULL)")
        .unwrap_err();
    db.execute(
        "INSERT INTO t VALUES (1, 4, DATE '2027-01-02', DATE '2027-01-01'), (2, NULL, NULL, NULL)",
    )
    .unwrap();
    let broken = |name: &str, sql: &str| {
        format!("constraint violated: a row of table 't' breaks the rule '{name}': CHECK ({sql})")
    };
    for (sql, name, condition) in [
        ("INSERT INTO t (id) VALUES (3), (0)", "t_id_check", "id > 0"),
        ("INSERT INTO t (id, a) SELECT 3, 5", "t_a_check", "a <> 5"),
        ("UPDATE t SET a = a + 1 WHERE id = 1", "t_a_check", "a <> 5"),
        ("UPDATE t SET a = 100", "small", "a < 100"),
        (
            "UPDATE t SET start = start + 2",
            "t_check",
            "start <= t.\"The End\"",
        ),
        (
            "UPDATE t SET id = id + 10",
            "x y",
            "a IS NOT NULL OR id < 10",
        ),
    ] {
        assert_eq!(error_of(&mut db, sql), broken(name, condition), "{sql}");
    }
    assert_eq!(
        rows(&mut db, "SELECT id, a FROM t ORDER BY id"),
        [[int(1), int(4)], [int(2), Value::Null]]
    );

    // New names are put in the conditions.
    for sql in [
        "ALTER TABLE t RENAME TO \"Select\"",
        "ALTER TABLE \"Select\" RENAME \"the end\" TO until",
        "ALTER TABLE \"Select\" RENAME a TO \"group by\"",
    ] {
        db.execute(sql).unwrap();
    }
    db.close().unwrap();
    db = file.open();
    let found = db.tables().unwrap()[0].sql.clone();
    for expected in [
        "CONSTRAINT t_a_check CHECK (\"group by\" <> 5)",
        "CONSTRAINT t_check CHECK (start <= \"select\".until)",
    ] {
        assert!(found.contains(expected), "{found}");
    }
    let error = error_of(&mut db, "UPDATE \"select\" SET \"group by\" = 5");
    assert!(error.contains("CHECK (\"group by\" <> 5)"), "{error}");
    let error = error_of(&mut db, "ALTER TABLE \"select\" DROP start");
    assert!(
        error.ends_with("because the rule 't_check' uses it"),
        "{error}"
    );

    // What is called like a column stays.
    db.execute(
        "CREATE TABLE u (year INTEGER, date DATE, CHECK (EXTRACT(YEAR FROM date) = year),
         CHECK (date > DATE '2000-01-01'))",
    )
    .unwrap();
    db.execute("ALTER TABLE u RENAME year TO y").unwrap();
    db.execute("ALTER TABLE u RENAME date TO d").unwrap();
    let found = &db.tables().unwrap()[1].sql;
    assert!(
        found.contains("u_check CHECK (EXTRACT(YEAR FROM d) = y)")
            && found.contains("u_date_check CHECK (d > DATE '2000-01-01')"),
        "{found}"
    );

    // Names and words needn't have spaces between them.
    db.execute(
        "CREATE TABLE w (a BOOLEAN, b TEXT, CHECK (NOT\"a\"OR\"b\"IS NOT NULL), CHECK (1 = 1))",
    )
    .unwrap();
    db.execute("ALTER TABLE w RENAME a TO c").unwrap();
    db.execute("ALTER TABLE w RENAME b TO d").unwrap();
    db.execute("INSERT INTO w VALUES (FALSE, NULL), (TRUE, '')")
        .unwrap();
    let error = error_of(&mut db, "INSERT INTO w VALUES (TRUE, NULL)");
    assert!(error.contains("CHECK (NOT c OR d IS NOT NULL)"), "{error}");
    db.execute("CREATE TABLE x (a INTEGER, CHECK (1 = 2))")
        .unwrap();
    assert!(error_of(&mut db, "INSERT INTO x VALUES (1)").contains("x_check"));

    // All of a statement has the same time.
    db.execute(
        "CREATE TABLE y (a INTEGER, t TIMESTAMP DEFAULT CURRENT_TIMESTAMP
         CHECK (t >= CURRENT_TIMESTAMP))",
    )
    .unwrap();
    db.execute("INSERT INTO y (a) VALUES (1)").unwrap();
    db.execute("UPDATE y SET t = DEFAULT").unwrap();
    for table in ["w", "x", "y"] {
        db.execute(&format!("DROP TABLE {table}")).unwrap();
    }

    // A long one.
    let terms: Vec<_> = (0..900).map(|i| format!("a <> {i} -- no\n")).collect();
    db.execute(&format!(
        "CREATE TABLE v (a INTEGER, CHECK ({}), CHECK (a <> 1000))",
        terms.join(" AND ")
    ))
    .unwrap();
    db.close().unwrap();
    db = file.open();
    db.execute("INSERT INTO v VALUES (900)").unwrap();
    for a in [899, 1000] {
        let error = error_of(&mut db, &format!("INSERT INTO v VALUES ({a})"));
        assert!(error.contains("breaks the rule 'v_a_check"), "{error}");
    }
    db.execute("DROP TABLE v").unwrap();
    // These words can also be names.
    db.execute(
        "CREATE TABLE v (check INTEGER CHECK (check < 3), constraint INTEGER CHECK (constraint < 9), references TEXT,
         CONSTRAINT check CHECK (constraint > check))",
    )
    .unwrap();
    let error = error_of(&mut db, "INSERT INTO v VALUES (2, 1, '')");
    assert!(
        error.contains("'check': CHECK (constraint > check)"),
        "{error}"
    );
}

#[test]
fn checks_that_make_no_sense_are_refused() {
    let file = TempFile::new("bad-checks");
    let mut db = file.open();
    for (check, expected) in [
        ("CHECK (b > 0)", "table 't' has no column 'b'"),
        ("CHECK (a + 1)", "CHECK needs BOOLEAN"),
        ("CHECK ((SELECT TRUE))", "CHECK can't have a query"),
        ("CHECK (SUM(a) > 1)", "SUM"),
        ("CHECK (a > ?)", "a definition can't have parameters"),
        ("CHECK a > 1", "expected '('"),
        ("CONSTRAINT x UNIQUE", "expected CHECK"),
        (
            "CONSTRAINT x CHECK (a > 1) CONSTRAINT x CHECK (a > 2)",
            "already has a rule 'x'",
        ),
    ] {
        let error = error_of(&mut db, &format!("CREATE TABLE t (a INTEGER {check})"));
        assert!(error.contains(expected), "{check}: {error}");
    }
    assert!(db.tables().unwrap().is_empty());

    // A new column.
    db.execute("CREATE TABLE t (a INTEGER)").unwrap();
    db.execute("INSERT INTO t VALUES (1)").unwrap();
    for (sql, expected) in [
        (
            "b INTEGER DEFAULT 1 CHECK (b > 1)",
            "breaks the rule 't_b_check'",
        ),
        (
            "b INTEGER DEFAULT 0 CHECK (b > a)",
            "breaks the rule 't_check'",
        ),
    ] {
        let error = error_of(&mut db, &format!("ALTER TABLE t ADD {sql}"));
        assert!(error.contains(expected), "{error}");
    }
    db.execute("ALTER TABLE t ADD b INTEGER DEFAULT 2 CHECK (b > 1)")
        .unwrap();
    db.execute("ALTER TABLE t ADD c INTEGER CHECK (c > 1)")
        .unwrap();
    for sql in ["INSERT INTO t VALUES (1, 1, 2)", "UPDATE t SET c = b - 1"] {
        assert!(error_of(&mut db, sql).contains("breaks the rule"));
    }
    db.execute("DELETE FROM t").unwrap();
    db.execute("ALTER TABLE t ADD d INTEGER DEFAULT 0 CHECK (d > a)")
        .unwrap();
    db.execute("INSERT INTO t (a) VALUES (-1)").unwrap();
    assert!(error_of(&mut db, "INSERT INTO t (a) VALUES (0)").contains("'t_check'"));
}

#[test]
fn rows_can_replace_others_with_the_same_key() {
    let file = TempFile::new("conflict");
    let mut db = file.open();
    db.execute(
        "CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT UNIQUE, n INTEGER DEFAULT 1
         CHECK (n < 1000))",
    )
    .unwrap();
    let inserted = |db: &mut Database, sql: &str| match db.execute(sql) {
        Ok(QueryResult::Inserted(count)) => count,
        other => panic!("{sql}: {other:?}"),
    };
    for in_transaction in [false, true] {
        db.execute("DELETE FROM t").unwrap();
        if in_transaction {
            db.execute("BEGIN").unwrap();
        }
        let sql = "INSERT INTO t VALUES (1, 'a', 1), (2, 'b', 2)";
        assert_eq!(inserted(&mut db, sql), 2);

        // Any key, or only that one, and also of a row of the same statement.
        let sql = "INSERT INTO t VALUES (3, 'a', 9), (2, 'c', 9), (4, 'd', 4), (4, 'e', 9)
                   ON CONFLICT DO NOTHING";
        assert_eq!(inserted(&mut db, sql), 1);
        let sql = "INSERT INTO t (id) VALUES (4), (5) ON CONFLICT (id) DO NOTHING RETURNING id, n";
        assert_eq!(rows(&mut db, sql), [[int(5), int(1)]]);

        let sql = "INSERT INTO t VALUES (1, 'x', 10), (6, 'f', 6), (2, 'y', 20)
                   ON CONFLICT (id) DO UPDATE SET n = t.n + excluded.n, name = t.name || '!'
                   RETURNING id, name, n";
        assert_eq!(
            rows(&mut db, sql),
            [
                [int(1), text("a!"), int(11)],
                [int(6), text("f"), int(6)],
                [int(2), text("b!"), int(22)],
            ]
        );
        let sql = "INSERT INTO t SELECT id, name, 50 FROM t WHERE id < 3
                   ON CONFLICT (name) DO UPDATE SET n = excluded.n + (SELECT COUNT(*) FROM t)
                   WHERE t.id > 1";
        assert_eq!(inserted(&mut db, sql), 1);
        // Rows can take over each other's keys.
        let sql = "INSERT INTO t VALUES (1, 'n', 0), (100, 'a!', 1)
                   ON CONFLICT (id) DO UPDATE SET name = 'new', id = 101, n = DEFAULT";
        assert_eq!(inserted(&mut db, sql), 2);
        assert_eq!(
            rows(&mut db, "SELECT * FROM t ORDER BY id"),
            [
                [int(2), text("b!"), int(55)],
                [int(4), text("d"), int(4)],
                [int(5), Value::Null, int(1)],
                [int(6), text("f"), int(6)],
                [int(100), text("a!"), int(1)],
                [int(101), text("new"), int(1)],
            ]
        );
        // A key that a row has just lost can be used again, but not the new one.
        let update = "ON CONFLICT (id) DO UPDATE SET id = 102, name = NULL";
        let sql = format!("INSERT INTO t VALUES (101, 'p', 1), (101, 'q', 2) {update}");
        assert_eq!(inserted(&mut db, &sql), 2);
        let sql = "SELECT id, name FROM t WHERE id > 100 ORDER BY id";
        let expected = [[int(101), text("q")], [int(102), Value::Null]];
        assert_eq!(rows(&mut db, sql), expected);
        db.execute("UPDATE t SET id = 103 WHERE id = 102").unwrap();
        let sql = "INSERT INTO t (id) VALUES (102), (103) ON CONFLICT DO NOTHING";
        assert_eq!(inserted(&mut db, sql), 1);
        if in_transaction {
            db.execute("COMMIT").unwrap();
        }
    }
    let sql =
        "INSERT INTO t VALUES (101, 'r', 1), (104, 's', 2) ON CONFLICT (id) DO UPDATE SET id = 104";
    assert!(error_of(&mut db, sql).contains("twice"));

    // The same for a row that was there before the transaction.
    db.execute("BEGIN").unwrap();
    db.execute("UPDATE t SET id = 200 WHERE id = 2").unwrap();
    let sql = "INSERT INTO t (id) VALUES (2), (200) ON CONFLICT DO NOTHING";
    assert_eq!(inserted(&mut db, sql), 1);
    db.execute("ROLLBACK").unwrap();

    // A row that isn't inserted has no influence on the numbers of others.
    db.execute("CREATE TABLE v (id INTEGER GENERATED BY DEFAULT AS IDENTITY, a INTEGER UNIQUE)")
        .unwrap();
    db.execute("INSERT INTO v (a) SELECT 1 ON CONFLICT DO NOTHING")
        .unwrap();
    let sql = "INSERT INTO v VALUES (9223372036854775807, 1) ON CONFLICT (a) DO NOTHING";
    assert_eq!(inserted(&mut db, sql), 0);
    let sql = "INSERT INTO v (a) VALUES (2) RETURNING id";
    assert_eq!(rows(&mut db, sql), [[int(2)]]);
    let sql = "INSERT INTO v VALUES (3, 3), (DEFAULT, 4) ON CONFLICT (a) DO NOTHING RETURNING id";
    assert_eq!(rows(&mut db, sql), [[int(3)], [int(4)]]);

    for (sql, expected) in [
        (
            "INSERT INTO t VALUES (200, '1'), (200, '2') ON CONFLICT (id) DO UPDATE SET n = 1",
            "expected 3 values",
        ),
        (
            "INSERT INTO t VALUES (200, '1', 1), (200, '2', 1)
             ON CONFLICT (id) DO UPDATE SET n = 1",
            "would change a row of table 't' twice",
        ),
        (
            "INSERT INTO t VALUES (2, '1', 1) ON CONFLICT (id) DO UPDATE SET name = 'd'",
            "the same value in column 'name'",
        ),
        (
            "INSERT INTO t VALUES (2, 'd', 1) ON CONFLICT (name) DO NOTHING",
            "",
        ),
        (
            "INSERT INTO t VALUES (2, 'zz', 1) ON CONFLICT (name) DO NOTHING",
            "the same value in column 'id'",
        ),
        (
            "INSERT INTO t VALUES (2, '1', 1) ON CONFLICT (id) DO UPDATE SET n = 1000",
            "breaks the rule 't_n_check'",
        ),
        (
            "INSERT INTO t VALUES (2, '1', 1000) ON CONFLICT (id) DO NOTHING",
            "breaks the rule 't_n_check'",
        ),
        (
            "INSERT INTO t VALUES (2, '1', 1) ON CONFLICT (n) DO NOTHING",
            "exactly these columns: n",
        ),
        (
            "INSERT INTO t VALUES (2, '1', 1) ON CONFLICT (id) DO UPDATE SET n = n + 1",
            "'n' could be a column of any of these tables: t, excluded",
        ),
        (
            "INSERT INTO t VALUES (2, '1', 1) ON CONFLICT DO UPDATE SET n = 1",
            "DO UPDATE needs the columns of a key",
        ),
    ] {
        match expected {
            "" => assert_eq!(inserted(&mut db, sql), 0),
            _ => assert!(error_of(&mut db, sql).contains(expected), "{sql}"),
        }
    }
    let plan = rows(
        &mut db,
        "EXPLAIN INSERT INTO t VALUES (1, '', 1), (2, '', 2) ON CONFLICT (id) DO UPDATE SET n = 1",
    );
    assert_eq!(
        plan,
        [
            [text("insert 2 rows into table 't'")],
            [text("  change those whose key is there already")]
        ]
    );

    // With parameters, and large values that stay where they are.
    db.execute("CREATE TABLE u (a INTEGER, b INTEGER, data TEXT, n INTEGER, UNIQUE (a, b))")
        .unwrap();
    let data = "x".repeat(10) + &"data".repeat(5000);
    let sql = "INSERT INTO u VALUES (?, ?, ?, 1)
               ON CONFLICT (b, a) DO UPDATE SET n = u.n + ?4 WHERE u.n < ?5"
        .replace("(?, ?, ?, 1)", "(?1, ?2, ?3, 1)");
    let values = |a: i64| {
        [
            a.into(),
            2.into(),
            data.as_str().into(),
            5.into(),
            10.into(),
        ]
    };
    for a in [1, 1, 1, 1, 2] {
        db.execute_with(&sql, &values(a)).unwrap();
    }
    let sql = "SELECT a, n FROM u WHERE data = ? ORDER BY a";
    let result = db.execute_with(sql, &[data.as_str().into()]).unwrap();
    assert!(
        matches!(&result, QueryResult::Rows { rows, .. }
            if *rows == [[int(1), int(11)], [int(2), int(1)]]),
        "{result:?}"
    );
}

#[test]
fn foreign_keys_keep_references_right() {
    let file = TempFile::new("foreign_keys");
    let mut db = file.open();
    for sql in [
        "CREATE TABLE ports (id INTEGER PRIMARY KEY, land TEXT, \"The Code\" TEXT, UNIQUE (\"The Code\", land))",
        "CREATE TABLE ships (name TEXT PRIMARY KEY, home INTEGER NOT NULL REFERENCES ports CHECK (home < 90),
         land TEXT, code TEXT, leader TEXT CONSTRAINT follows REFERENCES ships (name),
         FOREIGN KEY (land, code) REFERENCES ports (land, \"The Code\"))",
        "INSERT INTO ports VALUES (1, 'nl', 'rtm'), (2, 'be', 'anr'), (3, 'nl', 'ams'), (4, NULL, 'x')",
        // Rows of one statement can refer to each other in any order.
        "INSERT INTO ships VALUES ('a', 1, 'nl', 'rtm', 'b'), ('b', 1, 'nl', 'ams', 'b')",
        // One NULL is enough not to refer to anything.
        "INSERT INTO ships VALUES ('c', 2, 'xx', NULL, NULL)",
    ] {
        db.execute(sql).unwrap();
    }
    let sql = "CREATE TABLE ships (\n  name TEXT PRIMARY KEY,\n  home INTEGER NOT NULL,\n  \
               land TEXT,\n  code TEXT,\n  leader TEXT,\n  \
               CONSTRAINT ships_home_check CHECK (home < 90),\n  \
               CONSTRAINT ships_home_fkey FOREIGN KEY (home) REFERENCES ports (id),\n  \
               CONSTRAINT follows FOREIGN KEY (leader) REFERENCES ships (name),\n  \
               CONSTRAINT ships_land_code_fkey FOREIGN KEY (land, code) \
               REFERENCES ports (land, \"the code\")\n)";
    assert_eq!(db.tables().unwrap()[1].sql, sql);
    db.close().unwrap();
    let mut db = file.open();
    assert_eq!(db.tables().unwrap()[1].sql, sql);

    for index in [
        "",
        "CREATE INDEX i ON ships (code, home)",
        "CREATE INDEX j ON ships (home)",
    ] {
        if !index.is_empty() {
            db.execute(index).unwrap();
        }
        for (sql, rule) in [
            (
                "INSERT INTO ships VALUES ('d', 5, NULL, NULL, NULL)",
                "ships_home_fkey",
            ),
            (
                "INSERT INTO ships VALUES ('d', 1, 'be', 'rtm', NULL)",
                "ships_land_code_fkey",
            ),
            (
                "INSERT INTO ships VALUES ('d', 1, NULL, NULL, 'e')",
                "follows",
            ),
            ("UPDATE ships SET home = home + 3", "ships_home_fkey"),
            (
                "UPDATE ships SET code = 'x' WHERE name = 'a'",
                "ships_land_code_fkey",
            ),
            (
                "UPDATE ships SET code = 'x' WHERE name = 'c'",
                "ships_land_code_fkey",
            ),
            (
                "INSERT INTO ships (name, home) VALUES ('c', 2) ON CONFLICT (name) DO UPDATE SET home = 7",
                "ships_home_fkey",
            ),
        ] {
            let error = error_of(&mut db, sql);
            let expected =
                format!("a row of table 'ships' breaks the rule '{rule}': FOREIGN KEY (");
            assert!(error.contains(&expected), "{sql}: {error}");
        }
        for (sql, rule) in [
            ("DELETE FROM ports WHERE id = 2", "ships_home_fkey"),
            ("DELETE FROM ports WHERE id = 3", "ships_land_code_fkey"),
            ("UPDATE ports SET id = id + 1", "ships_home_fkey"),
            (
                "UPDATE ports SET land = 'de' WHERE id = 1",
                "ships_land_code_fkey",
            ),
            ("DELETE FROM ships WHERE name = 'b'", "follows"),
            ("UPDATE ships SET name = 'z' WHERE name = 'b'", "follows"),
            (
                "INSERT INTO ports VALUES (2, 'x', 'y') ON CONFLICT (id) DO UPDATE SET id = 9",
                "ships_home_fkey",
            ),
        ] {
            let error = error_of(&mut db, sql);
            let expected = format!("because the rule '{rule}' of table 'ships' needs it: FOREIGN");
            assert!(error.contains(&expected), "{sql}: {error}");
        }
    }
    // What nothing refers to can go, and keys can change hands.
    for sql in [
        "DELETE FROM ports WHERE id = 4",
        "UPDATE ports SET id = 3 - id WHERE id < 3",
        "UPDATE ports SET land = 'NL' WHERE land = 'xx'",
        "UPDATE ships SET name = CASE name WHEN 'a' THEN 'b' ELSE 'a' END WHERE name <> 'c'",
        "UPDATE ships SET name = 'f', leader = 'f' WHERE name = 'a'",
        "UPDATE ships SET leader = 'f'",
        "DELETE FROM ships WHERE name <> 'c' AND name <> 'f'",
        "UPDATE ships SET leader = NULL WHERE name = 'c'",
        "DELETE FROM ships WHERE name = 'f'",
        "DELETE FROM ports WHERE id <> 2",
    ] {
        db.execute(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    // A transaction sees its own changes.
    db.execute_script(
        "BEGIN; INSERT INTO ports (id) VALUES (10); INSERT INTO ships (name, home) VALUES ('g', 10);
         UPDATE ships SET home = 2 WHERE name = 'g'; DELETE FROM ports WHERE id = 10; COMMIT",
    )
    .unwrap();
    db.execute("BEGIN").unwrap();
    db.execute("INSERT INTO ports (id) VALUES (10)").unwrap();
    db.execute("INSERT INTO ships (name, home) VALUES ('h', 10)")
        .unwrap();
    let error = error_of(&mut db, "DELETE FROM ports WHERE id = 10");
    assert!(error.contains("ships_home_fkey"), "{error}");
    db.execute("ROLLBACK").unwrap();
}

#[test]
fn foreign_keys_follow_what_they_refer_to() {
    let file = TempFile::new("foreign_keys_altered");
    let mut db = file.open();
    db.execute_script(
        "CREATE TABLE p (id INTEGER PRIMARY KEY, a TEXT, b DECIMAL(8, 2));
         CREATE UNIQUE INDEX u ON p (b, a); CREATE UNIQUE INDEX v ON p (a, b);
         BEGIN;
         CREATE TABLE d (n INTEGER PRIMARY KEY, up INTEGER REFERENCES d);
         CREATE TABLE c (a DECIMAL(5, 2), b TEXT, d INTEGER REFERENCES d,
                         FOREIGN KEY (a, b) REFERENCES p (b, a));
         INSERT INTO d VALUES (1, 1); INSERT INTO p VALUES (1, 'x', 1.5);
         INSERT INTO c VALUES (1.5, 'x', 1);
         COMMIT",
    )
    .unwrap();
    // One of the two indexes is enough.
    db.execute("DROP INDEX u").unwrap();
    let error = error_of(&mut db, "DROP INDEX v");
    assert!(
        error.contains("index 'v' can't be dropped, because the rule 'c_a_b_fkey' of table 'c'"),
        "{error}"
    );
    let error = error_of(&mut db, "DROP TABLE p");
    assert!(
        error.contains("table 'p' can't be dropped, because the rule 'c_a_b_fkey' of table 'c'"),
        "{error}"
    );
    let error = error_of(&mut db, "ALTER TABLE c DROP a");
    assert!(
        error.contains("column 'a' can't be dropped, because the rule 'c_a_b_fkey' uses it"),
        "{error}"
    );
    db.execute_script(
        "CREATE UNIQUE INDEX w ON p (b, a); ALTER INDEX w RENAME TO x; DROP INDEX v;
         ALTER TABLE p RENAME TO q; ALTER TABLE q RENAME a TO z; ALTER TABLE c RENAME b TO y;
         ALTER TABLE q ADD e INTEGER REFERENCES d (n); ALTER TABLE q ADD f INTEGER UNIQUE REFERENCES q;",
    )
    .unwrap_err();
    // `q` has a row, so it can't get a new key.
    db.execute("ALTER TABLE q ADD f INTEGER REFERENCES q")
        .unwrap();
    db.close().unwrap();
    let mut db = file.open();
    let sql = |db: &mut Database, place: usize| db.tables().unwrap()[place].sql.clone();
    assert!(
        sql(&mut db, 0).ends_with(
            "CONSTRAINT c_d_fkey FOREIGN KEY (d) REFERENCES d (n),\n  \
             CONSTRAINT c_a_b_fkey FOREIGN KEY (y, a) REFERENCES q (z, b)\n)"
        ),
        "{}",
        sql(&mut db, 0)
    );
    assert!(
        sql(&mut db, 2).ends_with(
            "CONSTRAINT q_e_fkey FOREIGN KEY (e) REFERENCES d (n),\n  \
             CONSTRAINT q_f_fkey FOREIGN KEY (f) REFERENCES q (id)\n)"
        ),
        "{}",
        sql(&mut db, 2)
    );
    let error = error_of(&mut db, "DELETE FROM q");
    assert!(
        error.contains("FOREIGN KEY (y, a) REFERENCES q (z, b)"),
        "{error}"
    );
    for sql in [
        "INSERT INTO c VALUES (1.50, 'y', 1)",
        "UPDATE q SET e = 2",
        "UPDATE q SET f = 2",
    ] {
        assert!(error_of(&mut db, sql).contains("breaks the rule"), "{sql}");
    }
    db.execute("UPDATE q SET e = 1, f = 1").unwrap();
    // Without the table that refers to it, a table is free, also in the same
    // transaction.
    error_of(&mut db, "DROP TABLE d");
    db.execute_script("BEGIN; DROP TABLE c; DROP TABLE q; DROP TABLE d; COMMIT")
        .unwrap();
    assert!(db.tables().unwrap().is_empty());
}

#[test]
fn foreign_keys_that_make_no_sense_are_refused() {
    let file = TempFile::new("wrong_foreign_keys");
    let mut db = file.open();
    db.execute("CREATE TABLE p (id INTEGER PRIMARY KEY, a TEXT, b DECIMAL(8, 2) UNIQUE, c REAL, UNIQUE (id, a))")
        .unwrap();
    db.execute("CREATE TABLE q (a INTEGER UNIQUE)").unwrap();
    for (definition, expected) in [
        ("x INTEGER REFERENCES r", "there is no table 'r'"),
        ("x INTEGER REFERENCES p (z)", "table 'p' has no column 'z'"),
        ("x INTEGER REFERENCES q", "table 'q' has no primary key"),
        (
            "x TEXT REFERENCES p (a)",
            "has none with exactly these columns: a",
        ),
        (
            "x INTEGER REFERENCES p (id, a)",
            "with 1 column can't refer to 2 columns",
        ),
        (
            "x REAL REFERENCES p",
            "column 'x' is REAL and can't refer to column 'id', which is INTEGER",
        ),
        (
            "x DECIMAL(8, 3) REFERENCES p (b)",
            "can't refer to column 'b'",
        ),
        (
            "x INTEGER, FOREIGN KEY (y) REFERENCES p",
            "table 't' has no column 'y'",
        ),
        (
            "x INTEGER, FOREIGN KEY (x, x) REFERENCES p (id, a)",
            "column 'x' is listed twice",
        ),
        ("x INTEGER REFERENCES t", "table 't' has no primary key"),
        (
            "x INTEGER CONSTRAINT y CHECK (x > 1) CONSTRAINT y REFERENCES p",
            "already has a rule 'y'",
        ),
        ("x INTEGER CONSTRAINT y", "expected CHECK or REFERENCES"),
        (
            "x INTEGER, CONSTRAINT y FOREIGN (x) REFERENCES p",
            "expected KEY",
        ),
    ] {
        let error = error_of(&mut db, &format!("CREATE TABLE t ({definition})"));
        assert!(error.contains(expected), "{definition}: {error}");
    }
    // These words can still be names.
    db.execute(
        "CREATE TABLE t (references INTEGER REFERENCES p, foreign TEXT, key TEXT,
         CONSTRAINT foreign FOREIGN KEY (references, foreign) REFERENCES p (id, a),
         CONSTRAINT foreign_key_check FOREIGN KEY (references) REFERENCES q (a))",
    )
    .unwrap();
    db.execute("INSERT INTO t VALUES (NULL, 'a', 'b')").unwrap();
    db.execute("ALTER TABLE t ADD d INTEGER REFERENCES p")
        .unwrap();
    let error = error_of(
        &mut db,
        "ALTER TABLE t ADD e INTEGER DEFAULT 1 REFERENCES p",
    );
    assert!(error.contains("breaks the rule 't_e_fkey'"), "{error}");
    db.execute("DELETE FROM t").unwrap();
    db.execute("ALTER TABLE t ADD e INTEGER DEFAULT 1 REFERENCES p")
        .unwrap();
    let error = error_of(&mut db, "INSERT INTO t (key) VALUES ('c')");
    assert!(error.contains("t_e_fkey"), "{error}");
}

#[test]
fn foreign_keys_can_change_what_refers_to_a_row() {
    let file = TempFile::new("actions");
    let mut db = file.open();
    db.execute_script(
        "CREATE TABLE p (id INTEGER PRIMARY KEY, n INTEGER);
         INSERT INTO p VALUES (0, 0), (1, 1), (2, 2), (3, 3);",
    )
    .unwrap();
    let integers = |db: &mut Database, sql: &str| -> Vec<Vec<Option<i64>>> {
        let value = |value: &Value| match value {
            Value::Integer(i) => Some(*i),
            Value::Null => None,
            other => panic!("{other:?}"),
        };
        let rows = rows(db, sql);
        rows.iter()
            .map(|row| row.iter().map(value).collect())
            .collect()
    };
    // What becomes of (1, 1), (2, 2), (3, 2) and (4, NULL) in `c (id, p)`, or
    // `None` if it isn't allowed.
    let delete = "DELETE FROM p WHERE id = 2";
    let swap = "UPDATE p SET id = 3 - id WHERE id = 1 OR id = 2";
    let change = "UPDATE p SET id = id + 10 WHERE id = 2";
    for (rule, sql, expected) in [
        ("", delete, None),
        ("", change, None),
        ("", swap, Some("1 2 2 -")),
        ("ON DELETE RESTRICT", delete, None),
        ("ON DELETE RESTRICT ON UPDATE RESTRICT", swap, None),
        (
            "ON DELETE CASCADE ON UPDATE NO ACTION",
            delete,
            Some("1 x x -"),
        ),
        ("ON DELETE CASCADE", change, None),
        ("ON UPDATE CASCADE", change, Some("1 12 12 -")),
        ("ON UPDATE CASCADE", swap, Some("2 1 1 -")),
        ("ON UPDATE CASCADE", delete, None),
        ("ON DELETE SET NULL", delete, Some("1 - - -")),
        ("ON UPDATE SET NULL", swap, Some("- - - -")),
        (
            "ON UPDATE SET NULL ON DELETE SET DEFAULT",
            delete,
            Some("1 0 0 -"),
        ),
        ("ON UPDATE SET DEFAULT", change, Some("1 0 0 -")),
        ("ON DELETE SET DEFAULT", "DELETE FROM p WHERE id <> 1", None),
        // The default itself goes, and is what it was before.
        ("DEFAULT 2 ON DELETE SET DEFAULT", delete, None),
        ("DEFAULT 2 ON UPDATE SET DEFAULT", change, None),
        (
            "ON DELETE SET DEFAULT",
            "DELETE FROM p WHERE id = 3",
            Some("1 2 2 -"),
        ),
        (
            "ON UPDATE CASCADE",
            "INSERT INTO p VALUES (2, 5) ON CONFLICT (id) DO UPDATE SET id = 20",
            Some("1 20 20 -"),
        ),
    ] {
        for index in ["", "CREATE INDEX i ON c (p)"] {
            db.execute(&format!(
                "CREATE TABLE c (id INTEGER PRIMARY KEY, p INTEGER {} REFERENCES p {})",
                if rule.starts_with("DEFAULT") {
                    "DEFAULT 2"
                } else {
                    "DEFAULT 0"
                },
                rule.trim_start_matches("DEFAULT 2 ")
            ))
            .unwrap();
            if !index.is_empty() {
                db.execute(index).unwrap();
            }
            db.execute("INSERT INTO c VALUES (1, 1), (2, 2), (3, 2), (4, NULL)")
                .unwrap();
            db.execute("BEGIN").unwrap();
            let result = db.execute(sql);
            match expected {
                None => assert!(
                    matches!(result, Err(Error::Constraint(_))),
                    "{rule}: {result:?}"
                ),
                Some(expected) => {
                    result.unwrap_or_else(|e| panic!("{rule}: {sql}: {e}"));
                    let found = integers(&mut db, "SELECT id, p FROM c ORDER BY id");
                    let expected = expected.split(' ').zip(1..).filter(|(p, _)| *p != "x");
                    let expected: Vec<_> = expected
                        .map(|(p, id)| vec![Some(id), p.parse().ok()])
                        .collect();
                    assert_eq!(found, expected, "{rule}: {sql}");
                }
            }
            db.execute("ROLLBACK").unwrap();
            db.execute("DROP TABLE c").unwrap();
        }
    }

    // Through several tables, and back to the first. Only the rows that the statement
    // is about are counted and returned.
    db.execute_script(
        "CREATE TABLE tree (id INTEGER PRIMARY KEY, up INTEGER REFERENCES tree ON DELETE CASCADE ON UPDATE CASCADE);
         CREATE TABLE leaves (tree INTEGER REFERENCES tree ON DELETE CASCADE ON UPDATE CASCADE CHECK (tree < 50), n INTEGER UNIQUE);
         CREATE TABLE notes (leaf INTEGER REFERENCES leaves (n) ON DELETE SET NULL);
         INSERT INTO tree VALUES (1, NULL), (2, 1), (3, 2), (4, 3), (5, 1), (6, 6);
         INSERT INTO leaves VALUES (1, 10), (4, 40), (5, 50), (6, 60);
         INSERT INTO notes VALUES (10), (40), (50), (60)",
    )
    .unwrap();
    let result = db.execute("UPDATE tree SET id = id + 20 WHERE id <> 5 RETURNING id");
    assert!(matches!(result, Ok(QueryResult::Rows { rows, .. }) if rows.len() == 5));
    let tree = "SELECT id, up FROM tree ORDER BY id";
    let row = |id, up| vec![Some(id), up];
    assert_eq!(
        integers(&mut db, tree),
        [
            row(5, Some(21)),
            row(21, None),
            row(22, Some(21)),
            row(23, Some(22)),
            row(24, Some(23)),
            row(26, Some(26))
        ]
    );
    // A row that the statement itself lets refer to something else stays like that.
    db.execute("UPDATE tree SET id = id + 1, up = up + 1 WHERE id > 20")
        .unwrap();
    assert_eq!(
        integers(&mut db, tree),
        [
            row(5, Some(22)),
            row(22, None),
            row(23, Some(22)),
            row(24, Some(23)),
            row(25, Some(24)),
            row(27, Some(27))
        ]
    );
    let error = error_of(&mut db, "UPDATE tree SET id = 50 WHERE id = 5");
    assert!(error.contains("leaves_tree_check"), "{error}");
    assert_eq!(
        db.execute("DELETE FROM tree WHERE id = 23 OR id = 27")
            .unwrap(),
        QueryResult::Deleted(2)
    );
    assert_eq!(integers(&mut db, tree), [row(5, Some(22)), row(22, None)]);
    assert_eq!(
        integers(&mut db, "SELECT * FROM leaves ORDER BY n"),
        [row(22, Some(10)), row(5, Some(50))]
    );
    assert_eq!(
        integers(&mut db, "SELECT leaf FROM notes ORDER BY leaf"),
        [[None], [None], [Some(10)], [Some(50)]]
    );

    // Tables whose keys follow each other.
    db.execute_script(
        "CREATE TABLE a (n INTEGER PRIMARY KEY);
         CREATE TABLE b (n INTEGER PRIMARY KEY REFERENCES a ON UPDATE CASCADE);
         INSERT INTO a VALUES (1), (2); INSERT INTO b VALUES (1), (2);
         ALTER TABLE a ADD CONSTRAINT back FOREIGN KEY (n) REFERENCES b ON UPDATE CASCADE;
         UPDATE a SET n = 3 - n; UPDATE a SET n = n + 5; UPDATE b SET n = n + 1",
    )
    .unwrap();
    for table in ["a", "b"] {
        let sql = format!("SELECT n FROM {table} ORDER BY n");
        assert_eq!(integers(&mut db, &sql), [[Some(7)], [Some(8)]]);
    }
    // What a statement says itself counts, also if it was the same before.
    db.execute_script(
        "DROP TABLE notes; DROP TABLE leaves; DELETE FROM tree;
         INSERT INTO tree VALUES (1, NULL), (2, 1), (3, 2);
         UPDATE tree SET id = id + 1, up = 2",
    )
    .unwrap();
    assert_eq!(
        integers(&mut db, tree),
        [row(2, Some(2)), row(3, Some(2)), row(4, Some(2))]
    );
    db.execute("INSERT INTO tree VALUES (2, NULL), (2, 2) ON CONFLICT (id) DO UPDATE SET id = 20")
        .unwrap();
    assert_eq!(
        integers(&mut db, tree),
        [
            row(2, Some(2)),
            row(3, Some(20)),
            row(4, Some(20)),
            row(20, Some(20))
        ]
    );
    // A key that changes in two steps, and with others that follow the same one.
    db.execute_script(
        "CREATE TABLE x (id INTEGER PRIMARY KEY);
         CREATE TABLE y (a INTEGER REFERENCES x ON UPDATE CASCADE, b INTEGER REFERENCES x ON UPDATE CASCADE, UNIQUE (a, b));
         CREATE TABLE z (a INTEGER, b INTEGER, FOREIGN KEY (a, b) REFERENCES y (a, b) ON UPDATE CASCADE);
         CREATE TABLE w (a INTEGER REFERENCES x ON UPDATE CASCADE, b INTEGER, FOREIGN KEY (a, b) REFERENCES y (a, b) ON UPDATE CASCADE);
         INSERT INTO x VALUES (1), (2); INSERT INTO y VALUES (1, 1), (2, 1), (2, 2);
         INSERT INTO z VALUES (1, 1), (2, 1); INSERT INTO w SELECT * FROM y; UPDATE x SET id = 3 - id",
    )
    .unwrap();
    for (table, expected) in [
        ("y", &[[1, 1], [1, 2], [2, 2]][..]),
        ("z", &[[1, 2], [2, 2]]),
        ("w", &[[1, 1], [1, 2], [2, 2]]),
    ] {
        let found = integers(&mut db, &format!("SELECT a, b FROM {table} ORDER BY a, b"));
        assert_eq!(
            found,
            expected.iter().map(|row| row.map(Some)).collect::<Vec<_>>()
        );
    }
    // Parts of a key, large values, and numbers that are assigned automatically.
    db.execute_script(&format!(
        "CREATE TABLE k (a INTEGER, b TEXT, UNIQUE (b, a));
         CREATE TABLE l (x TEXT, big TEXT, y INTEGER, id INTEGER GENERATED BY DEFAULT AS IDENTITY,
                         FOREIGN KEY (x, y) REFERENCES k (b, a) ON UPDATE CASCADE ON DELETE SET NULL);
         INSERT INTO k VALUES (1, 'a'), (1, 'b'), (2, 'a');
         INSERT INTO l VALUES ('a', '{}', 1, 7), ('b', NULL, 1, 8), ('a', NULL, 2, 9);
         UPDATE k SET a = a + 1, b = 'c' WHERE b = 'a'; UPDATE k SET a = NULL WHERE b = 'b';
         DELETE FROM k WHERE a = 3",
        "large ".repeat(3000)
    ))
    .unwrap();
    let found = rows(&mut db, "SELECT x, y, LENGTH(big), id FROM l ORDER BY id");
    let text = |text: &str| Value::Text(text.into());
    let number = |number| Value::Integer(number);
    assert_eq!(
        found,
        [
            [text("c"), number(2), number(18000), number(7)],
            [text("b"), Value::Null, Value::Null, number(8)],
            [Value::Null, Value::Null, Value::Null, number(9)],
        ]
    );
}

#[test]
fn rules_come_and_go() {
    let file = TempFile::new("rules");
    let mut db = file.open();
    db.execute_script(
        "CREATE TABLE p (id INTEGER PRIMARY KEY); INSERT INTO p VALUES (1), (2);
         CREATE TABLE t (a INTEGER, b INTEGER); INSERT INTO t VALUES (1, 5), (2, 6), (NULL, 7)",
    )
    .unwrap();
    for (rule, expected) in [
        (
            "CHECK (b > 5)",
            "a row of table 't' breaks the rule 't_b_check': CHECK (b > 5)",
        ),
        (
            "FOREIGN KEY (b) REFERENCES p",
            "a row of table 't' breaks the rule 't_b_fkey': FOREIGN",
        ),
        ("CONSTRAINT x CHECK (z > 5)", "table 't' has no column 'z'"),
        ("FOREIGN KEY (a) REFERENCES t", "has no primary key"),
        ("CONSTRAINT x UNIQUE (a)", "expected"),
    ] {
        let error = error_of(&mut db, &format!("ALTER TABLE t ADD {rule}"));
        assert!(error.contains(expected), "{rule}: {error}");
    }
    db.execute_script(
        "ALTER TABLE t ADD CHECK (a < b); ALTER TABLE t ADD CONSTRAINT x FOREIGN KEY (a) REFERENCES p ON DELETE CASCADE",
    )
    .unwrap();
    let error = error_of(&mut db, "ALTER TABLE t ADD CONSTRAINT x CHECK (a > 0)");
    assert!(error.contains("already has a rule 'x'"), "{error}");
    db.close().unwrap();
    let mut db = file.open();
    let sql = "CREATE TABLE t (\n  a INTEGER,\n  b INTEGER,\n  CONSTRAINT t_check CHECK (a < b),\n  \
               CONSTRAINT x FOREIGN KEY (a) REFERENCES p (id) ON DELETE CASCADE\n)";
    assert_eq!(db.tables().unwrap()[1].sql, sql);
    error_of(&mut db, "INSERT INTO t VALUES (2, 1)");
    error_of(&mut db, "INSERT INTO t VALUES (3, 4)");
    error_of(&mut db, "DROP TABLE p");
    error_of(&mut db, "ALTER TABLE t DROP a");
    db.execute("DELETE FROM p WHERE id = 1").unwrap();
    assert_eq!(rows(&mut db, "SELECT * FROM t").len(), 2);

    // In the same transaction, and as columns with these names.
    db.execute_script(
        "BEGIN; ALTER TABLE t DROP CONSTRAINT x; ALTER TABLE t DROP CONSTRAINT t_check;
         INSERT INTO t VALUES (9, 0); DROP TABLE p; COMMIT;
         ALTER TABLE t ADD check INTEGER; ALTER TABLE t ADD constraint TEXT;
         ALTER TABLE t DROP constraint; ALTER TABLE t DROP COLUMN check",
    )
    .unwrap();
    let error = error_of(&mut db, "ALTER TABLE t DROP CONSTRAINT x");
    assert!(error.contains("table 't' has no rule 'x'"), "{error}");
    db.execute_script(
        "BEGIN; CREATE TABLE u (a INTEGER PRIMARY KEY); INSERT INTO u VALUES (1), (2);
         ALTER TABLE u ADD CONSTRAINT few CHECK (a < 3)",
    )
    .unwrap();
    error_of(&mut db, "ALTER TABLE u ADD CONSTRAINT fewer CHECK (a < 2)");
    db.execute_script(
        "ROLLBACK; BEGIN; CREATE TABLE u (a INTEGER PRIMARY KEY); INSERT INTO u VALUES (1), (2)",
    )
    .unwrap();
    let error = error_of(
        &mut db,
        "ALTER TABLE u ADD b INTEGER DEFAULT 3 REFERENCES u",
    );
    assert!(error.contains("u_b_fkey"), "{error}");
    db.execute_script(
        "ROLLBACK; BEGIN; CREATE TABLE u (a INTEGER PRIMARY KEY); INSERT INTO u VALUES (1), (2);
         ALTER TABLE u ADD b INTEGER DEFAULT 2 REFERENCES u CHECK (b >= a); COMMIT",
    )
    .unwrap();
    error_of(&mut db, "INSERT INTO u (a) VALUES (3)");
    error_of(&mut db, "DELETE FROM u WHERE a = 2");
    // A default that doesn't fit is only a problem for rows.
    db.execute("CREATE TABLE v (a INTEGER)").unwrap();
    db.execute("ALTER TABLE v ADD b INTEGER DEFAULT 9 REFERENCES u")
        .unwrap();
    error_of(&mut db, "INSERT INTO v (a) VALUES (1)");
    db.execute("INSERT INTO v VALUES (1, 2)").unwrap();
}

/// The rows of a query as text.
fn texts(db: &mut Database, sql: &str) -> Vec<Vec<String>> {
    let rows = rows(db, sql).into_iter();
    rows.map(|row| row.iter().map(|value| value.to_string()).collect())
        .collect()
}

#[test]
fn views_are_read_like_tables() {
    let file = TempFile::new("views");
    let mut db = file.open();
    db.execute_script(
        "CREATE TABLE ports (id INTEGER PRIMARY KEY, name TEXT, depth INTEGER);
         CREATE TABLE ships (name TEXT, port INTEGER);
         INSERT INTO ports VALUES (1, 'Lisbon', 17), (2, 'Macau', 4), (3, 'Goa', 9);
         INSERT INTO ships VALUES ('Ana', 1), ('Bela', 1), ('Cora', 2);",
    )
    .unwrap();
    let created = db.execute("CREATE VIEW deep AS SELECT id, name FROM ports WHERE depth > 5");
    assert_eq!(created.unwrap(), QueryResult::ViewCreated);
    db.execute("CREATE VIEW moored AS SELECT s.name, d.name AS port FROM ships s JOIN deep d ON d.id = s.port").unwrap();
    db.execute("CREATE VIEW counts AS WITH c AS (SELECT port, count(*) AS n FROM moored GROUP BY port) SELECT * FROM c").unwrap();
    for _ in 0..2 {
        assert_eq!(
            texts(&mut db, "SELECT * FROM deep ORDER BY id"),
            [["1", "Lisbon"], ["3", "Goa"]]
        );
        assert_eq!(
            texts(&mut db, "SELECT name, port FROM moored ORDER BY name"),
            [["Ana", "Lisbon"], ["Bela", "Lisbon"]]
        );
        assert_eq!(texts(&mut db, "SELECT * FROM counts"), [["Lisbon", "2"]]);
        // In a subquery, the names in the view never mean columns outside of it.
        assert_eq!(
            texts(
                &mut db,
                "SELECT p.name, (SELECT count(*) FROM moored AS m WHERE m.port = p.name) FROM ports p ORDER BY 1"
            ),
            [["Goa", "0"], ["Lisbon", "2"], ["Macau", "0"]]
        );
        let mut streamed = db
            .query(
                "SELECT x FROM deep AS d (x, y) WHERE y = ?",
                &["Goa".into()],
            )
            .unwrap();
        assert_eq!(
            streamed.next().unwrap().unwrap().get::<i64>("x").unwrap(),
            3
        );
        drop(streamed);
        db.close().unwrap();
        db = file.open();
    }
    // They can use indexes, and be used by statements that change rows.
    let plan = texts(&mut db, "EXPLAIN SELECT * FROM deep WHERE id = 3");
    assert!(plan.concat().concat().contains("key"), "{plan:?}");
    db.execute("INSERT INTO ships SELECT 'of ' || name, id FROM deep")
        .unwrap();
    db.execute("DELETE FROM ships WHERE port IN (SELECT id FROM deep WHERE name = 'Goa')")
        .unwrap();
    db.execute(
        "UPDATE ships SET name = (SELECT name FROM deep WHERE id = port) WHERE name = 'of Lisbon'",
    )
    .unwrap();
    assert_eq!(
        texts(&mut db, "SELECT name FROM ships ORDER BY name"),
        [["Ana"], ["Bela"], ["Cora"], ["Lisbon"]]
    );
    for (sql, error) in [
        (
            "INSERT INTO deep VALUES (1, 'a')",
            "'deep' is a view, not a table",
        ),
        (
            "UPDATE deep SET name = 'a'",
            "'deep' is a view, not a table",
        ),
        ("DELETE FROM deep", "'deep' is a view, not a table"),
        (
            "ALTER TABLE deep RENAME TO d",
            "'deep' is a view, not a table",
        ),
        (
            "CREATE INDEX i ON deep (id)",
            "'deep' is a view, not a table",
        ),
        ("DROP TABLE deep", "'deep' is a view, not a table"),
        ("DROP TABLE IF EXISTS deep", "'deep' is a view, not a table"),
        ("DROP VIEW ships", "'ships' is a table, not a view"),
        (
            "DROP VIEW IF EXISTS ships",
            "'ships' is a table, not a view",
        ),
        ("DROP VIEW d", "there is no view 'd'"),
        (
            "CREATE TABLE deep (a INTEGER)",
            "view 'deep' already exists",
        ),
        (
            "CREATE TABLE IF NOT EXISTS deep (a INTEGER)",
            "view 'deep' already exists",
        ),
        ("CREATE VIEW deep AS SELECT 1", "view 'deep' already exists"),
        (
            "CREATE VIEW IF NOT EXISTS ships AS SELECT 1",
            "table 'ships' already exists",
        ),
        (
            "ALTER TABLE ships RENAME TO deep",
            "view 'deep' already exists",
        ),
        ("CREATE VIEW v AS SELECT * FROM v", "there is no table 'v'"),
        (
            "CREATE VIEW v AS SELECT depht FROM ports",
            "table 'ports' has no column 'depht'",
        ),
        (
            "CREATE VIEW v AS SELECT * FROM ports p, ships",
            "the view would have two columns called 'name', so one needs another name",
        ),
        (
            "CREATE VIEW v AS SELECT id AS a, name AS \"A\" FROM ports",
            "the view would have two columns called 'a', so one needs another name",
        ),
        (
            "DROP VIEW deep",
            "view 'deep' can't be dropped, because the view 'moored' uses it",
        ),
        (
            "DROP TABLE ships",
            "table 'ships' can't be dropped, because the view 'moored' uses it",
        ),
        (
            "ALTER TABLE ports DROP COLUMN depth",
            "column 'depth' can't be dropped, because the view 'deep' uses it",
        ),
    ] {
        assert_eq!(error_of(&mut db, sql), error, "{sql}");
    }
    assert!(matches!(
        db.execute_with("CREATE VIEW v AS SELECT ? AS a", &[1.into()]),
        Err(Error::Syntax { message, .. }) if message == "a definition can't have parameters"
    ));
    db.execute("CREATE VIEW IF NOT EXISTS deep AS SELECT 1")
        .unwrap();
    for view in ["counts", "moored", "deep", "deep"] {
        let dropped = db.execute(&format!("DROP VIEW IF EXISTS {view}"));
        assert_eq!(dropped.unwrap(), QueryResult::ViewDropped);
    }
    assert!(db.views().unwrap().is_empty());
    db.execute("DROP TABLE ships").unwrap();
}

#[test]
fn views_keep_their_meaning() {
    let file = TempFile::new("views-renamed");
    let mut db = file.open();
    db.execute_script(
        "CREATE TABLE t (a INTEGER, b INTEGER, c INTEGER);
         CREATE TABLE u (a INTEGER, d INTEGER);
         INSERT INTO t VALUES (1, 2, 3), (4, 5, 6);
         INSERT INTO u VALUES (1, 7);
         CREATE VIEW every AS SELECT * FROM t;
         CREATE VIEW some AS SELECT x.q FROM t AS x (p, q);
         CREATE VIEW both AS SELECT b, d FROM t JOIN u USING (a);
         CREATE VIEW inner_one AS SELECT b FROM t WHERE EXISTS (SELECT 1 FROM u WHERE u.a = t.a AND c = 3);
         CREATE VIEW plain AS SELECT count(*) AS n FROM t;
         CREATE VIEW unnamed AS SELECT (SELECT MAX(c) FROM t) + 1, (SELECT (SELECT 1 FROM t LIMIT 1)) FROM u;
         CREATE VIEW outer_one AS SELECT \"(SELECT MAX(c) FROM t) + 1\" AS m FROM unnamed;
         CREATE VIEW grouped AS SELECT (SELECT b FROM t WHERE t.a = u.a) AS x, count(*) AS n
            FROM u GROUP BY (SELECT b FROM t WHERE t.a = u.a);
         CREATE VIEW named AS WITH w AS (SELECT 1 AS a), \"my table\" AS (SELECT a FROM w),
            t AS (SELECT a, c FROM t) SELECT \"my table\".a, u.d, t.c FROM \"my table\", u, t, w AS x WHERE t.a = u.a;
         CREATE VIEW twice AS WITH w AS (SELECT a FROM t) SELECT w.a, v.a AS other FROM w, w AS v;",
    )
    .unwrap();
    let queries = [
        (
            "SELECT * FROM every",
            vec![vec!["1", "2", "3"], vec!["4", "5", "6"]],
        ),
        ("SELECT * FROM some", vec![vec!["2"], vec!["5"]]),
        ("SELECT * FROM both", vec![vec!["2", "7"]]),
        ("SELECT * FROM inner_one", vec![vec!["2"]]),
        ("SELECT n FROM plain", vec![vec!["2"]]),
        ("SELECT n FROM plain", vec![vec!["2"]]),
        ("SELECT * FROM outer_one", vec![vec!["7"]]),
        ("SELECT * FROM grouped", vec![vec!["2", "1"]]),
        ("SELECT * FROM named", vec![vec!["1", "7", "3"]]),
        ("SELECT sum(a * other) FROM twice", vec![vec!["25"]]),
    ];
    let check = |db: &mut Database, when: &str| {
        for (sql, expected) in &queries {
            assert_eq!(texts(db, sql), *expected, "{sql} after {when}");
        }
        // What is given as SQL means the same.
        let script = |db: &mut Database| {
            let tables = db.tables().unwrap().into_iter().map(|table| table.sql);
            let tables: Vec<_> = tables.collect();
            let views = db.views().unwrap().into_iter().map(|view| view.sql);
            (tables, views.collect::<Vec<_>>())
        };
        let (tables, views) = script(db);
        let file = TempFile::new("views-copy");
        let mut copy = file.open();
        tables
            .iter()
            .for_each(|sql| drop(copy.execute(sql).unwrap()));
        for table in db.tables().unwrap() {
            let found = texts(db, &format!("SELECT * FROM \"{}\"", table.name));
            for row in found {
                let row = row
                    .iter()
                    .map(|value| value.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                copy.execute(&format!("INSERT INTO \"{}\" VALUES ({row})", table.name))
                    .unwrap();
            }
        }
        for sql in &views {
            copy.execute(sql)
                .unwrap_or_else(|e| panic!("{sql} after {when}: {e}"));
        }
        for (sql, expected) in &queries {
            assert_eq!(
                texts(&mut copy, sql),
                *expected,
                "{sql} in a copy after {when}: {views:?}"
            );
        }
    };
    check(&mut db, "nothing");
    for sql in [
        "ALTER TABLE t RENAME TO \"my table\"",
        "ALTER TABLE \"my table\" RENAME COLUMN a TO \"select\"",
        "ALTER TABLE u RENAME COLUMN a TO c",
        "ALTER TABLE u ADD COLUMN b INTEGER",
        "ALTER TABLE \"my table\" ADD COLUMN d INTEGER DEFAULT 8",
        "ALTER TABLE u ADD COLUMN \"new \"\"c\"\"\" INTEGER",
        "ALTER TABLE u RENAME TO t",
        "ALTER TABLE \"my table\" RENAME COLUMN b TO a",
    ] {
        db.execute(sql).unwrap();
        check(&mut db, sql);
        db.close().unwrap();
        db = file.open();
        check(&mut db, "opening it again");
    }
    let views = db.views().unwrap();
    assert_eq!(
        (&views[0].name[..], &views[0].sql[..]),
        (
            "every",
            "CREATE VIEW every AS SELECT * FROM (SELECT \"select\" AS a, a AS b, c FROM \"my table\") AS t"
        )
    );
}

#[test]
fn views_let_go_of_what_they_do_not_use() {
    let file = TempFile::new("views-unused");
    let mut db = file.open();
    db.execute_script(
        "CREATE TABLE t (a INTEGER, b INTEGER, c INTEGER);
         INSERT INTO t VALUES (1, 2, 3);
         CREATE VIEW v AS SELECT r FROM t AS x (p, q, r);
         CREATE VIEW w AS SELECT (SELECT count(*) FROM t AS u WHERE u.a = t.c) AS m FROM t;",
    )
    .unwrap();
    for (column, view) in [("c", "v"), ("a", "w")] {
        assert_eq!(
            error_of(&mut db, &format!("ALTER TABLE t DROP COLUMN {column}")),
            format!("column '{column}' can't be dropped, because the view '{view}' uses it")
        );
    }
    db.execute("DROP VIEW w").unwrap();
    for sql in [
        "ALTER TABLE t DROP COLUMN a",
        "ALTER TABLE t ADD COLUMN a INTEGER DEFAULT 9",
        "ALTER TABLE t DROP COLUMN b",
    ] {
        db.execute(sql).unwrap();
        // The names go on belonging to the same columns.
        assert_eq!(texts(&mut db, "SELECT * FROM v"), [["3"]]);
        let sql = db.views().unwrap().remove(0).sql;
        db.execute(&sql.replace("VIEW v", "VIEW x")).unwrap();
        assert_eq!(texts(&mut db, "SELECT * FROM x"), [["3"]], "{sql}");
        db.execute("DROP VIEW x").unwrap();
    }
    // A condition, a join and a sort also need their columns.
    for query in [
        "SELECT 1 AS x FROM t WHERE c > 0",
        "SELECT 1 AS x FROM t ORDER BY c",
        "SELECT count(*) AS x FROM t GROUP BY c",
        "SELECT 1 AS x FROM t JOIN (SELECT 3 AS c) AS u USING (c)",
        "SELECT 1 AS x FROM (SELECT * FROM t) AS u",
        "SELECT 1 AS x WHERE EXISTS (SELECT 1 FROM t WHERE c = 1)",
        "SELECT 1 AS x FROM t UNION SELECT c FROM t",
    ] {
        db.execute(&format!("CREATE VIEW x AS {query}")).unwrap();
        db.execute("DROP VIEW v").unwrap();
        assert_eq!(
            error_of(&mut db, "ALTER TABLE t DROP COLUMN c"),
            "column 'c' can't be dropped, because the view 'x' uses it",
            "{query}"
        );
        db.execute("CREATE VIEW v AS SELECT c FROM t").unwrap();
        db.execute("DROP VIEW x").unwrap();
    }
}

#[test]
fn views_get_the_time_and_have_limits() {
    let file = TempFile::new("views-limits");
    let mut db = file.open();
    db.execute_script(
        "CREATE TABLE t (a INTEGER);
         INSERT INTO t VALUES (1);
         CREATE VIEW now AS SELECT CURRENT_TIMESTAMP AS x;",
    )
    .unwrap();
    // It is the same everywhere in a statement.
    for _ in 0..100 {
        let sql =
            "SELECT count(*) FROM now, now AS n WHERE now.x = CURRENT_TIMESTAMP AND n.x = now.x";
        assert_eq!(texts(&mut db, sql), [["1"]]);
    }
    let first = texts(&mut db, "SELECT x FROM now");
    std::thread::sleep(std::time::Duration::from_millis(2));
    assert_ne!(texts(&mut db, "SELECT x FROM now"), first);

    // Its SQL still fits after the table has changed.
    let tables: Vec<_> = (0..62).map(|i| format!("t AS t{i}")).collect();
    let tables = tables.join(", ");
    let sql = format!("CREATE VIEW wide AS SELECT 1 AS a FROM (SELECT * FROM {tables}) AS x");
    db.execute(&sql).unwrap();
    db.execute("ALTER TABLE t ADD b INTEGER").unwrap();
    let sql = db.views().unwrap().remove(1).sql;
    assert!(sql.contains("(SELECT a FROM t) AS t61"), "{sql}");
    db.execute("DROP VIEW wide").unwrap();
    db.execute(&sql).unwrap();
    assert_eq!(texts(&mut db, "SELECT * FROM wide"), [["1"]]);

    // Only a plain query can go beyond the limit in `FROM`.
    let nested = |inner: &str| {
        (0..11).fold(inner.to_string(), |sql, _| {
            format!("SELECT 1 FROM ({sql}) AS x")
        })
    };
    db.execute(&nested("SELECT a, 1 FROM t")).unwrap();
    for inner in [
        "SELECT a + 1 FROM t".to_string(),
        format!("SELECT {} TRUE FROM t", "NOT ".repeat(200_000)),
        format!(
            "SELECT {}1{} FROM t",
            "(".repeat(200_000),
            ")".repeat(200_000)
        ),
    ] {
        let error = error_of(&mut db, &nested(&inner));
        assert!(error.contains("nested"), "{error}");
    }

    // Subqueries of the result don't count with the joins.
    db.execute("CREATE VIEW one AS SELECT a FROM t").unwrap();
    let sql = format!("SELECT (SELECT count(*) FROM t) FROM one, t AS u, {tables}");
    assert_eq!(texts(&mut db, &sql), [["1"]]);

    // Each one joins the one before with itself.
    db.execute("CREATE VIEW v0 AS SELECT a FROM t").unwrap();
    let error = (1..).find_map(|i| {
        let before = i - 1;
        let sql =
            format!("CREATE VIEW v{i} AS SELECT x.a FROM v{before} x JOIN v{before} y USING (a)");
        db.execute(&sql).err().map(|error| (error, before))
    });
    let error = error.unwrap().0.to_string();
    assert!(
        error.contains("a query can join up to 64 tables"),
        "{error}"
    );
    assert_eq!(texts(&mut db, "SELECT * FROM v4"), [["1"]]);

    db.execute("CREATE VIEW w0 AS SELECT a FROM t").unwrap();
    let error = (1..).find_map(|i| {
        let before = i - 1;
        let sql = format!("CREATE VIEW w{i} AS SELECT a FROM w{before} LIMIT 5");
        db.execute(&sql).err().map(|error| (error, before))
    });
    let (error, last) = error.unwrap();
    assert!(error.to_string().contains("nested too deeply"), "{error}");
    assert!(last > 5);
    let sql = format!("SELECT * FROM w{last}");
    assert_eq!(texts(&mut db, &sql), [["1"]]);

    // What they are like after a change of the table can also be created.
    db.execute("ALTER TABLE t ADD c INTEGER").unwrap();
    let views = db.views().unwrap();
    for view in views.iter().filter(|view| view.name.starts_with('w')) {
        let sql = view
            .sql
            .replace("VIEW w", "VIEW x")
            .replace("FROM w", "FROM x");
        db.execute(&sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    assert_eq!(texts(&mut db, &format!("SELECT * FROM x{last}")), [["1"]]);

    db.execute("CREATE VIEW u0 AS SELECT a FROM t UNION SELECT a + 1 FROM t")
        .unwrap();
    let error = (1..).find_map(|i| {
        let before = i - 1;
        let sql = format!(
            "CREATE VIEW u{i} AS SELECT a FROM u{before} UNION SELECT a + 1 FROM u{before}"
        );
        db.execute(&sql).err().map(|error| (error, before))
    });
    let (error, last) = error.unwrap();
    let (error, sql) = (error.to_string(), format!("SELECT count(*) FROM u{last}"));
    assert_eq!(texts(&mut db, &sql), [[(last + 2).to_string()]]);
    assert!(
        error.contains("there are more than 1000") || error.contains("nested too deeply"),
        "{error}"
    );
}
