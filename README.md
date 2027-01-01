# TradewindDB

An SQL database engine written from scratch in Rust: storage, indexes, transactions and an SQL parser. It is a library that you embed in a program, and it uses no third-party crates.

A database is a single file, and there is no server. It runs on Linux, macOS and Windows.

## Try it

The `tradewind` shell runs SQL against a database file, and creates the file if needed:

```bash
cargo run -q --bin tradewind -- ports.tradewind <<'SQL'
CREATE TABLE ports (name TEXT NOT NULL, depth INTEGER);
INSERT INTO ports VALUES ('Lisbon', 17), ('Macau', 4);
SELECT name FROM ports WHERE depth > 10;
SQL
```

This prints:

```text
Table created.
Inserted 2 rows.
name
------
Lisbon
(1 row)
```

To type SQL at a prompt instead, start the shell on its own, and press Ctrl+D to leave:

```bash
cargo run -q --bin tradewind -- ports.tradewind
```

`.help` lists its commands. They are also in the [guide](docs/guide.md#the-shell). Each [release](https://github.com/TimMurphy/TradewindDB/releases) has the shell as a ready-made program.

In a program that depends on the crate `tradewinddb`, it looks like this:

```rust
use tradewinddb::Database;

let mut db = Database::open("ports.tradewind")?;

let name = "Saint John's";
let insert = "INSERT INTO ports (name, depth) VALUES (?, ?)";
db.execute_with(insert, &[name.into(), 9.into()])?;

let sql = "SELECT name, depth FROM ports WHERE depth > ? ORDER BY name";
for row in db.query(sql, &[5.into()])? {
    let row = row?;
    let name: String = row.get("name")?;
    let depth: Option<i64> = row.get("depth")?;
    println!("{name}: {depth:?}");
}
```

## Documentation

- [The guide](docs/guide.md): how to use TradewindDB in a program and in the shell, and how to look after a database
- [The SQL reference](docs/sql.md): all statements, types, expressions and functions
- [The file format](docs/format.md)
- `cargo doc --open`: the API
- [SPEC.md](https://github.com/TimMurphy/TradewindDB/blob/main/SPEC.md): what TradewindDB should do, and how it works inside
- [CHANGELOG.md](CHANGELOG.md): what is new in each version

## What it can do

- Tables with keys, checks, foreign keys, defaults and automatic numbers, and views and indexes
- Joins, groups, subqueries, `WITH`, `UNION`, `RETURNING` and `ON CONFLICT`
- Transactions. What has been committed survives a crash or a power failure.
- Any number of programs and threads can read and write a database at once. Reading never waits.
- Backups while the database is in use, a check for damage, and dumps as SQL
- Results, sorting and groups that don't have to fit in memory, and texts of up to 1 GB

## Limits

- It is young software, so keep backups of anything that matters.
- A text can have up to 1 GB. A row can take up at most 8,160 bytes without its large texts, which are compressed and stored separately, and a table can have up to 1,600 columns. The values of a key or an index can take up at most 1,000 bytes, and the name of a column with its default about 950, or half of that if the column is added later.
- The changes of a transaction are held in memory until it ends.
- A database file only gets smaller with `Database::compact`, or `.compact` in the shell, which needs the database to itself. Otherwise, the space of deleted rows is used again once a whole page is empty, or for changes to rows on the same page.
- Each commit waits for the disk. Sessions that commit at the same time share that wait, but a single one doesn't get faster.

## Source code

- `src/lib.rs`: the library's API, and running statements and transactions
- `src/sql/`: turns SQL text into a syntax tree
- `src/prepared.rs`, `rows.rs` and `interrupt.rs`: prepared statements and parameters, rows of a result, and stopping statements
- `src/exec.rs`, `query.rs`, `expr.rs`, `lookup.rs`, `build.rs`, `check.rs`, `views.rs`, `catalog.rs` and `changes.rs`: run statements, evaluate conditions, choose and build indexes, look for damage, and keep track of tables and of what a transaction has changed
- `src/storage/`: pages, B+trees, the write-ahead logs, and the locks that sessions share
- `src/bin/tradewind.rs`: the shell
- `src/testing/`: a simulated disk, and tests in which programs crash or run at the same time
- `benches/`: measurements of typical work, which `cargo bench` runs
- `compare/`: [compares the speed](compare/README.md) with SQLite and PostgreSQL. It is a package of its own, because it needs other crates.
- `tests/`: tests of the public API and of the shell, and stress tests in which several programs use a database and some are killed
- `tests/compare_with_sqlite.py`: runs random queries in TradewindDB and in SQLite, and compares the results. It needs Python: `python3 tests/compare_with_sqlite.py target/release/tradewind`, after `cargo build --release`

## License

[MIT](LICENSE)
