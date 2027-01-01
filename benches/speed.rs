//! Measures how long typical work takes. `cargo bench` runs it, and
//! `cargo bench -- 100000 index` only what has `index` in its name, with so many rows.
//!
//! The rows are the same each time. The times depend on the computer, above all on how
//! long its disk takes to sync, so only compare those of the same one.

#![forbid(unsafe_code)]

use std::time::{Duration, Instant};

use tradewinddb::{Database, Error, Prepared, QueryResult, Result, Value};

/// What the statements before it have left is there for each of these.
struct Measurements {
    db: Database,
    rows: i64,
    filter: Option<String>,
}

impl Measurements {
    /// Runs something, and prints how long it took if its name has the filter in it. `count`
    /// is how many of whatever it does.
    fn run(
        &mut self,
        name: &str,
        count: i64,
        action: impl FnOnce(&mut Database) -> Result<()>,
    ) -> Result<()> {
        let start = Instant::now();
        action(&mut self.db)?;
        let time = start.elapsed();
        if self.filter.as_ref().is_none_or(|part| name.contains(part)) {
            let each = time / count.max(1) as u32;
            println!("{name:42} {:>10} {:>12} each", show(time), show(each));
        }
        Ok(())
    }

    fn sql(&mut self, name: &str, count: i64, sql: &str) -> Result<()> {
        self.run(name, count, |db| db.execute(sql).map(drop))
    }
}

fn show(time: Duration) -> String {
    match time.as_nanos() {
        0..10_000 => format!("{} ns", time.as_nanos()),
        10_000..10_000_000 => format!("{} µs", time.as_micros()),
        _ => format!("{} ms", time.as_millis()),
    }
}

/// A number that looks random, and is different for each `number`.
fn scattered(number: i64) -> i64 {
    (number.cast_unsigned().wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 2).cast_signed()
}

fn main() -> Result<()> {
    // Cargo adds --bench.
    let args = std::env::args().skip(1).filter(|arg| arg != "--bench");
    let (mut rows, mut filter) = (200_000, None);
    for arg in args {
        match arg.parse() {
            Ok(number) => rows = number,
            Err(_) => filter = Some(arg),
        }
    }
    let name = format!("tradewind-speed-{}.tradewind", std::process::id());
    let path = std::env::temp_dir().join(name);
    let _ = std::fs::remove_file(&path);
    let result = Database::open(&path).and_then(|db| {
        let mut measurements = Measurements { db, rows, filter };
        run(&mut measurements)?;
        measurements.db.close()
    });
    std::fs::remove_file(&path).map_err(Error::Io)?;
    result
}

fn run(all: &mut Measurements) -> Result<()> {
    let rows = all.rows;
    println!("{rows} rows");
    all.sql(
        "create a table",
        1,
        "CREATE TABLE ships (id INTEGER PRIMARY KEY, code INTEGER NOT NULL, port INTEGER, name TEXT)",
    )?;
    let insert = Prepared::new("INSERT INTO ships VALUES (?, ?, ?, ?)")?;
    let add = |db: &mut Database, id: i64| {
        let name = Value::Text(format!("ship number {id}"));
        let values = [id.into(), scattered(id).into(), (id % 1000).into(), name];
        db.execute_with(&insert, &values).map(drop)
    };
    all.run("insert rows, each a commit", 200, |db| {
        (0..200).try_for_each(|id| add(db, id))
    })?;
    all.run("insert rows in transactions of 10,000", rows - 200, |db| {
        let ids: Vec<_> = (200..rows).collect();
        ids.chunks(10_000)
            .try_for_each(|ids| db.transaction(|db| ids.iter().try_for_each(|&id| add(db, id))))
    })?;
    all.sql(
        "index in the order of the rows",
        rows,
        "CREATE INDEX ids ON ships (id)",
    )?;
    all.sql(
        "index in another order",
        rows,
        "CREATE UNIQUE INDEX codes ON ships (code)",
    )?;
    all.sql(
        "index with few values",
        rows,
        "CREATE INDEX ports ON ships (port)",
    )?;
    all.sql("index of texts", rows, "CREATE INDEX names ON ships (name)")?;

    let lookups = 100_000;
    for (name, sql, among) in [
        (
            "look up rows by key",
            "SELECT name FROM ships WHERE id = ?",
            rows,
        ),
        (
            "look up rows by index",
            "SELECT name FROM ships WHERE code = ?",
            rows,
        ),
        (
            "look up the same few rows by key",
            "SELECT name FROM ships WHERE id = ?",
            rows / 20,
        ),
    ] {
        let select = Prepared::new(sql)?;
        all.run(name, lookups, |db| {
            for number in 0..lookups {
                let id = scattered(number) % among.max(1);
                let value = if sql.contains("code") {
                    scattered(id)
                } else {
                    id
                };
                let found = db.execute_with(&select, &[value.into()])?;
                assert!(matches!(found, QueryResult::Rows { rows, .. } if rows.len() == 1));
            }
            Ok(())
        })?;
    }
    all.sql("read all rows", rows, "SELECT SUM(code % 10) FROM ships")?;
    all.sql(
        "sort all rows",
        rows,
        "SELECT COUNT(*) FROM (SELECT name FROM ships ORDER BY code % 1000003, name LIMIT 1000000000) s",
    )?;
    all.sql(
        "group all rows",
        rows,
        "SELECT port, COUNT(*), SUM(id) FROM ships GROUP BY port",
    )?;
    all.sql(
        "join all rows",
        rows,
        "SELECT COUNT(*) FROM ships a JOIN ships b ON a.code + 1 = b.code + 1",
    )?;
    all.sql(
        "change one row of ten",
        rows / 10,
        "UPDATE ships SET port = port + 1 WHERE id % 10 = 0",
    )?;
    all.sql(
        "delete one row of ten",
        rows / 10,
        "DELETE FROM ships WHERE id % 10 = 5",
    )?;
    all.run("check the database", rows, |db| {
        assert_eq!(db.check()?, []);
        Ok(())
    })?;
    all.run("dump the database", rows, |db| {
        db.dump(std::io::sink()).map(drop)
    })?;
    all.sql("drop an index", 1, "DROP INDEX codes")?;
    all.run("compact the database", rows, Database::compact)?;
    all.sql("drop a table", 1, "DROP TABLE ships")
}
