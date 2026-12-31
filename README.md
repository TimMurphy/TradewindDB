# TradewindDB

A SQL database engine written from scratch in Rust: storage, indexes, transactions and an SQL parser. It is a library that you embed in a program, and it uses no third-party crates.

This project is at an early stage. It can create tables, insert rows and query them, and it keeps them in a single file. It supports transactions, and what has been committed survives a crash. Indexes are still to come. [SPEC.md](SPEC.md) describes what it should do.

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

From Rust:

```rust
use tradewinddb::Database;

let mut db = Database::open("ports.tradewind")?;
let result = db.execute("SELECT name FROM ports WHERE depth > 10")?;
```

## Supported SQL

- `CREATE TABLE t (column TYPE [NOT NULL], ...)`, with the types `INTEGER`, `TEXT` and `BOOLEAN`
- `INSERT INTO t [(columns)] VALUES (...), (...)`
- `SELECT * | columns FROM t [WHERE condition]`
- `BEGIN`, `COMMIT` and `ROLLBACK`. Any error during a transaction undoes it, and only `ROLLBACK` is accepted after that.

Conditions can use comparisons, `IS [NOT] NULL`, `AND`, `OR`, `NOT` and parentheses.

## Files

A database is one file. Give it a name that ends in `.tradewind`: any name works, but this is the convention. While it is in use, there is a second one beside it with `-log` added to its name, such as `ports.tradewind-log`, which holds recent changes. It goes away when the database is closed.

If it is still there afterwards, the last program didn't close the database properly. Open the database again to recover the changes, and **don't delete the `.tradewind-log` file or move the database without it**, or you will lose them.

To back up a database, copy it while no program has it open and there is no `.tradewind-log` file. To restore a backup, first move away any `.tradewind-log` file: it belongs to the version you are replacing.

## Limits

- It is young software, so keep backups of anything that matters.
- A row can take up at most 1,000 bytes.
- The changes of a transaction are held in memory until it ends.
- Only one program at a time can open a database file.
- The file format can still change. Databases made by the first version have to be recreated.

## License

[MIT](LICENSE)
