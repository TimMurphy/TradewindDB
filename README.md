# TradewindDB

A SQL database engine written from scratch in Rust: storage, indexes, transactions and an SQL parser. It is a library that you embed in a program, and it uses no third-party crates.

This project is at an early stage. It can create tables, insert rows and query them, and it keeps them in a single file. Indexes and transactions are still to come. [SPEC.md](SPEC.md) describes what it should do.

## Try it

The `tradewind` shell runs SQL against a database file, and creates the file if needed:

```console
$ cargo run --bin tradewind -- ports.db
tradewind> CREATE TABLE ports (name TEXT NOT NULL, depth INTEGER);
Table created.
tradewind> INSERT INTO ports VALUES ('Lisbon', 17), ('Macau', 4);
Inserted 2 rows.
tradewind> SELECT name FROM ports WHERE depth > 10;
name
------
Lisbon
(1 row)
```

Press Ctrl+D to leave. You can also pipe a script to it.

From Rust:

```rust
use tradewinddb::Database;

let mut db = Database::open("ports.db")?;
let result = db.execute("SELECT name FROM ports WHERE depth > 10")?;
```

## Supported SQL

- `CREATE TABLE t (column TYPE [NOT NULL], ...)`, with the types `INTEGER`, `TEXT` and `BOOLEAN`
- `INSERT INTO t [(columns)] VALUES (...), (...)`
- `SELECT * | columns FROM t [WHERE condition]`

Conditions can use comparisons, `IS [NOT] NULL`, `AND`, `OR`, `NOT` and parentheses.

## Limits

- **Don't keep data in it that you can't afford to lose.** A statement that fails changes nothing, but a crash or power loss while a statement is being written can corrupt the file.
- A row can take up at most 1,000 bytes.
- Only one program at a time can open a database file.

## License

[MIT](LICENSE)
