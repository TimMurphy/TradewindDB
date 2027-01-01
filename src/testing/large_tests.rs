//! Large values in transactions, crashes and sessions at the same time.

use crate::catalog::Catalog;
use crate::changes::tests::check_indexes;
use crate::storage::btree::Cursor;
use crate::storage::large::Piece;
use crate::testing::Random;
use crate::testing::sim_disk::SimDisk;
use crate::{Database, QueryResult, Value};

fn rows(db: &mut Database, sql: &str) -> Vec<Vec<Value>> {
    match db.execute(sql) {
        Ok(QueryResult::Rows { rows, .. }) => rows,
        other => panic!("{sql}: {other:?}"),
    }
}

fn blob(text: &str) -> Value {
    Value::from(text.as_bytes())
}

/// A text that differs from most others in every part.
fn text(random: &mut Random) -> String {
    let lengths = [0, 5, 300, 600, 990, 1000, 1001, 2500, 9000, 40_000];
    let length = lengths[random.below(10) as usize];
    match random.below(4) {
        0 => return random.noise(length),
        1 => return random.noise(length / 3) + &"x".repeat(length - length / 3),
        _ => {}
    }
    let start = random.below(1000);
    let words = (start..).map(|i| format!("{i} "));
    let mut text = String::new();
    words.take(length / 2 + 1).for_each(|word| text += &word);
    text.truncate(length);
    text
}

type Row = (i64, Option<String>, String, i64);

/// Random changes of rows, compared with a list of them. After each, the tree for
/// large values has to have exactly those that the rows refer to.
#[test]
fn large_values_belong_to_their_rows() {
    let (mut changed, mut undone) = (0, 0);
    for seed in 0..30 {
        let mut random = Random::new(seed);
        let disk = SimDisk::new();
        let mut db = Database::open_on(Box::new(disk.clone())).unwrap();
        db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, a TEXT, b BLOB, c INTEGER)")
            .unwrap();
        db.execute("CREATE INDEX i ON t (c)").unwrap();
        let mut committed: Vec<Row> = Vec::new();
        let mut next = 0;
        for _ in 0..25 {
            let in_transaction = random.below(3) > 0;
            let mut list = committed.clone();
            if in_transaction {
                db.execute("BEGIN").unwrap();
            }
            for _ in 0..if in_transaction { random.below(7) } else { 1 } {
                let c = random.below(4) as i64;
                let few = random.below(3) as i64;
                match random.below(8) {
                    0..=2 => {
                        let a = Some(text(&mut random)).filter(|a| a.len() != 5);
                        let b = text(&mut random);
                        let values = [next.into(), a.clone().into(), blob(&b), c.into()];
                        db.execute_with("INSERT INTO t VALUES (?, ?, ?, ?)", &values)
                            .unwrap();
                        list.push((next, a, b, c));
                        next += 1;
                    }
                    3 => {
                        db.execute(&format!("UPDATE t SET c = c + 1 WHERE id % 3 = {few}"))
                            .unwrap();
                        let some = list.iter_mut().filter(|row| row.0 % 3 == few);
                        some.for_each(|row| row.3 += 1);
                    }
                    4 => {
                        let b = text(&mut random);
                        db.execute_with(&format!("UPDATE t SET b = ? WHERE c = {c}"), &[blob(&b)])
                            .unwrap();
                        let some = list.iter_mut().filter(|row| row.3 == c);
                        some.for_each(|row| row.2.clone_from(&b));
                    }
                    5 => {
                        db.execute(&format!(
                            "UPDATE t SET a = CAST(b AS TEXT), b = b || X'78' WHERE c = {c}"
                        ))
                        .unwrap();
                        for row in list.iter_mut().filter(|row| row.3 == c) {
                            row.1 = Some(row.2.clone());
                            row.2 += "x";
                        }
                    }
                    6 => {
                        db.execute(&format!("DELETE FROM t WHERE LENGTH(b) > 600 AND c = {c}"))
                            .unwrap();
                        list.retain(|row| row.2.len() <= 600 || row.3 != c);
                    }
                    _ => {
                        let found = rows(
                            &mut db,
                            &format!(
                                "SELECT b FROM t WHERE a IS NULL AND c >= {c} ORDER BY id LIMIT 2"
                            ),
                        );
                        let some = list.iter().filter(|row| row.1.is_none() && row.3 >= c);
                        let some = some.take(2).map(|row| vec![blob(&row.2)]);
                        assert!(found == some.collect::<Vec<_>>(), "seed {seed}");
                    }
                }
                check(&mut db, &list, seed);
                changed += 1;
            }
            let keeps = !in_transaction || random.below(4) > 0;
            if in_transaction {
                db.execute(if keeps { "COMMIT" } else { "ROLLBACK" })
                    .unwrap();
            }
            if keeps {
                committed = list;
            } else {
                undone += 1;
            }
            if random.below(5) == 0 {
                db.close().unwrap();
                db = Database::open_on(Box::new(disk.clone())).unwrap();
            }
            check(&mut db, &committed, seed);
            check_indexes(&mut db);
        }
    }
    assert!(changed > 1500 && undone > 80, "{changed}, {undone}");
}

fn check(db: &mut Database, expected: &[Row], seed: u64) {
    let found = rows(db, "SELECT * FROM t ORDER BY id");
    let expected = expected.iter().map(|(id, a, b, c)| {
        let values = [(*id).into(), a.clone().into(), blob(b), (*c).into()];
        values.to_vec()
    });
    assert!(
        found == expected.collect::<Vec<Vec<Value>>>(),
        "seed {seed}"
    );
}

/// Values are compressed if they are too large for their row, and moved out if
/// they still are.
#[test]
fn large_values_are_compressed() {
    let pages = |values: &[Value]| {
        let disk = SimDisk::new();
        let mut db = Database::open_on(Box::new(disk.clone())).unwrap();
        db.execute("CREATE TABLE t (a TEXT, b BLOB)").unwrap();
        for _ in 0..30 {
            db.execute_with("INSERT INTO t VALUES (?, ?)", values)
                .unwrap();
        }
        let found = rows(&mut db, "SELECT * FROM t WHERE b <> X'63'");
        assert!(found == vec![values.to_vec(); 30]);
        check_indexes(&mut db);
        let catalog = Catalog::load(&mut db.pager).unwrap();
        let has_moved = catalog.table("t").unwrap().values != 0;
        (has_moved, db.pager.page_count())
    };
    let noise = |length| Random::new(length as u64).noise(length);
    let list: String = (0..3000).map(|i| format!("{{\"id\": {i}}}, ")).collect();
    for (a, b, moved, most) in [
        (noise(400), noise(500), false, 20),
        ("x".repeat(50_000), "y".repeat(50_000), false, 20),
        (noise(700), "y".repeat(600), false, 20),
        (noise(700), noise(600), true, 30),
        // With about 40,000 bytes of text, and 15,000 once it is compressed.
        (list, noise(10), true, 180),
    ] {
        let (has_moved, count) = pages(&[a.into(), blob(&b)]);
        assert_eq!(has_moved, moved);
        assert!(count <= most, "{count} rather than {most}");
    }
}

/// Large values are only read if a statement needs them, and only written if they
/// change.
#[test]
fn large_values_are_left_alone() {
    let disk = SimDisk::new();
    let mut db = Database::open_on(Box::new(disk.clone())).unwrap();
    db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, a TEXT, b INTEGER, c TEXT)")
        .unwrap();
    for id in 0..20 {
        let long = Random::new(id as u64).noise(200_000);
        let values = [
            id.into(),
            long.into(),
            (id % 2).into(),
            "x".repeat(900).into(),
        ];
        db.execute_with("INSERT INTO t VALUES (?, ?, ?, ?)", &values)
            .unwrap();
    }
    // Reading one of the values takes more steps than this.
    for (sql, count) in [
        ("SELECT id, b FROM t", 20),
        ("SELECT COUNT(*) FROM t WHERE b = 1", 1),
        ("SELECT * FROM t WHERE b = 5", 0),
        ("SELECT x.c FROM t x JOIN t y ON x.id = y.b", 20),
        ("SELECT (SELECT COUNT(*) FROM t WHERE b = x.b) FROM t x", 20),
        ("UPDATE t SET b = b + 1, c = 'new' RETURNING id", 20),
    ] {
        db.interrupter().interrupt_after(600);
        let result = db.execute(sql);
        db.interrupter().interrupt_after(0);
        let Ok(QueryResult::Rows { rows, .. }) = result else {
            panic!("{sql}: {result:?}");
        };
        assert_eq!(rows.len(), count, "{sql}");
    }
    db.interrupter().interrupt_after(600);
    assert!(db.execute("SELECT a FROM t").is_err());
    db.interrupter().interrupt_after(0);
    let found = rows(&mut db, "SELECT LENGTH(a), b, c FROM t WHERE id = 1");
    assert_eq!(found, [[200_000.into(), 2.into(), "new".into()]]);
    check_indexes(&mut db);
}

/// The tree for large values is made by the first commit that needs it. Others
/// that began before that have to find it, and go on seeing the old values.
#[test]
fn sessions_share_large_values() {
    let disk = SimDisk::new();
    let session = || Database::open_on(Box::new(disk.program(None))).unwrap();
    let [mut a, mut b, mut reader] = [(); 3].map(|()| session());
    a.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT)")
        .unwrap();
    a.execute("INSERT INTO t VALUES (0, 'short')").unwrap();
    let insert = |db: &mut Database, id: i64| {
        let name = Random::new(id as u64).noise(5000);
        db.execute_with("INSERT INTO t VALUES (?, ?)", &[id.into(), name.into()])
            .unwrap();
    };
    for db in [&mut a, &mut b] {
        db.execute("BEGIN").unwrap();
    }
    insert(&mut a, 1);
    insert(&mut b, 2);
    a.execute("COMMIT").unwrap();
    reader.execute("BEGIN").unwrap();
    let before = rows(&mut reader, "SELECT * FROM t ORDER BY id");
    assert_eq!(before.len(), 2);
    b.execute("COMMIT").unwrap();
    a.execute("UPDATE t SET name = 'gone' WHERE id = 1")
        .unwrap();
    insert(&mut b, 3);
    assert!(rows(&mut reader, "SELECT * FROM t ORDER BY id") == before);
    reader.execute("COMMIT").unwrap();
    for db in [&mut a, &mut b, &mut reader] {
        let found = rows(db, "SELECT id, LENGTH(name) FROM t ORDER BY id");
        let expected = [(0, 5), (1, 4), (2, 5000), (3, 5000)];
        assert_eq!(
            found,
            expected.map(|(id, length)| [id, length].map(Value::from))
        );
        check_indexes(db);
    }
}

/// The entry of a table in the catalog can already have the largest size when it
/// gets its first large value.
#[test]
fn a_table_with_the_longest_name_can_have_large_values() {
    let disk = SimDisk::new();
    let mut db = Database::open_on(Box::new(disk.clone())).unwrap();
    assert!(
        db.execute(&format!("CREATE TABLE {} (a TEXT)", "n".repeat(978)))
            .is_err()
    );
    let name = "n".repeat(977);
    db.execute(&format!("CREATE TABLE {name} (a TEXT)"))
        .unwrap();
    let long = Value::from(Random::new(1).noise(3000));
    let insert = format!("INSERT INTO {name} VALUES (?)");
    db.execute_with(&insert, std::slice::from_ref(&long))
        .unwrap();
    db.close().unwrap();
    let mut db = Database::open_on(Box::new(disk)).unwrap();
    assert!(rows(&mut db, &format!("SELECT * FROM {name}")) == [[long]]);
}

/// The large values of a dropped column go once their row is changed.
#[test]
fn a_changed_row_loses_the_values_of_dropped_columns() {
    let mut db = Database::open_on(Box::new(SimDisk::new())).unwrap();
    db.execute("CREATE TABLE t (id INTEGER, a TEXT, b TEXT)")
        .unwrap();
    for id in 0..2 {
        let values = [
            Value::from(id),
            Random::new(1).noise(3000).into(),
            Random::new(2).noise(3000).into(),
        ];
        db.execute_with("INSERT INTO t VALUES (?, ?, ?)", &values)
            .unwrap();
    }
    db.execute("ALTER TABLE t DROP COLUMN a").unwrap();
    let mut pieces = |sql: &str| {
        db.execute(sql).unwrap();
        db.begin().unwrap();
        let root = db.catalog.table("t").unwrap().values;
        let mut cursor = Cursor::<Piece>::new(&mut db.pager, root).unwrap();
        let mut count = 0;
        while cursor.next(&mut db.pager).unwrap().is_some() {
            count += 1;
        }
        db.pager.end();
        check_indexes(&mut db);
        count
    };
    // One of them has the number for the next value.
    let all = pieces("SELECT 1") - 1;
    let left = pieces("UPDATE t SET id = 5 WHERE id = 0") - 1;
    assert_eq!((all % 4, left), (0, all / 4 * 3));
    let result = db.execute("SELECT LENGTH(b) FROM t");
    assert!(matches!(result, Ok(QueryResult::Rows { rows, .. }) if rows.len() == 2));
}
