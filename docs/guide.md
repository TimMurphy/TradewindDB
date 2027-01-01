# A guide to TradewindDB

TradewindDB is a library that keeps an SQL database in a file. This guide shows how to use it from Rust, and how to look after a database. All statements and types are in the [SQL reference](sql.md), and the API reference comes from `cargo doc --open`.

- [Opening a database](#opening-a-database)
- [Running statements](#running-statements)
- [Parameters](#parameters)
- [Reading rows](#reading-rows)
- [Rust types](#rust-types)
- [Transactions](#transactions)
- [Errors](#errors)
- [Several programs and threads](#several-programs-and-threads)
- [Settings](#settings)
- [Stopping a statement](#stopping-a-statement)
- [Files](#files)
- [Backups, damage and space](#backups-damage-and-space)
- [Making it fast](#making-it-fast)
- [The shell](#the-shell)
- [What stays the same](#what-stays-the-same)

## Opening a database

```rust
use tradewinddb::Database;

let mut db = Database::open("ports.tradewind")?;
```

This creates the file if it doesn't exist. Any name works, but by convention it ends in `.tradewind`. The `Database` closes itself when it is dropped. `close` does the same, and returns an error if something went wrong. No change that was committed is lost in either case.

## Running statements

`execute` runs one statement, and says what it did:

```rust
use tradewinddb::QueryResult;

db.execute(
    "CREATE TABLE ports (name TEXT PRIMARY KEY, depth INTEGER, ships INTEGER DEFAULT 0)",
)?;
let result =
    db.execute("INSERT INTO ports (name, depth) VALUES ('Lisbon', 17), ('Macau', 4)")?;
assert_eq!(result, QueryResult::Inserted(2));
```

When it returns `Ok`, the changes are on the disk, and survive a crash of the program or of the computer. If it fails, it has changed nothing.

`execute_script` runs several statements with semicolons between them, and stops at the first error:

```rust
db.execute_script(
    "CREATE TABLE ships (name TEXT NOT NULL, port TEXT REFERENCES ports);
     CREATE INDEX ships_by_port ON ships (port);",
)?;
```

## Parameters

Never put values that come from outside your program into the text of a statement. Use parameters for them, which are never taken for SQL. `execute_with` and `query` take a value for each `?`:

```rust
let name = "Saint John's";
let insert = "INSERT INTO ports (name, depth) VALUES (?, ?)";
db.execute_with(insert, &[name.into(), 9.into()])?;
```

With `?1`, `?2` and so on, a value can be used more than once. The two kinds can't be mixed.

To run a statement many times, parse it only once:

```rust
use tradewinddb::Prepared;

let insert = Prepared::new("INSERT INTO ships VALUES (?, ?)")?;
for ship in ["Aurora", "Borealis", "Cutty Sark"] {
    db.execute_with(&insert, &[ship.into(), "Lisbon".into()])?;
}
```

A `Prepared` doesn't belong to a database. It can be kept for as long as the program runs, and used from several threads.

## Reading rows

`query` returns one row after the other, so the result doesn't have to fit in memory:

```rust
let sql = "SELECT name, depth FROM ports WHERE depth > ? ORDER BY name";
for row in db.query(sql, &[5.into()])? {
    let row = row?;
    let name: String = row.get("name")?;
    let depth: Option<i64> = row.get("depth")?;
    println!("{name}: {depth:?}");
}
```

`get` takes the name of a column or its place, counting from 0. It fails if the value doesn't fit the type, rather than to round or convert it. A column that can be `NULL` needs an `Option`.

While you read, you see the database as it was when the query began. Don't stop halfway and keep the rows for long: the logs grow until the rows are dropped.

An `INSERT`, `UPDATE` or `DELETE` with `RETURNING` also works with `query`. This is how to get a number that was assigned automatically:

```rust
db.execute("CREATE TABLE log (id INTEGER GENERATED ALWAYS AS IDENTITY, entry TEXT)")?;
let insert = "INSERT INTO log (entry) VALUES ('opened') RETURNING id";
let row = db
    .query(insert, &[])?
    .next()
    .expect("one row was inserted")?;
let id: i64 = row.get(0)?;
```

## Rust types

| SQL | Rust | In a `Value` |
| --- | --- | --- |
| `INTEGER` | `i64`, and all other integers if the number fits | `Value::Integer` |
| `REAL` | `f64` | `Value::Real` |
| `DECIMAL` | `tradewinddb::Decimal` | `Value::Decimal` |
| `TEXT` | `String`, `&str` | `Value::Text` |
| `BLOB` | `Vec<u8>`, `&[u8]` | `Value::Blob` |
| `BOOLEAN` | `bool` | `Value::Boolean` |
| `DATE` | `tradewinddb::Date` | `Value::Date` |
| `TIMESTAMP` | `tradewinddb::Timestamp` | `Value::Timestamp` |
| `NULL` | `None` | `Value::Null` |

`into()` makes a `Value` from any of these, except for integers that may not fit, such as `u64` and `usize`. Use `i64::try_from` for them. `Decimal`, `Date` and `Timestamp` can be parsed from a text, and printed:

```rust
use tradewinddb::{Date, Decimal};

let price: Decimal = "12.50".parse()?;
let day = Date::new(2027, 1, 31).expect("there is such a day");
assert_eq!(format!("{price} on {day}"), "12.50 on 2027-01-31");
```

## Transactions

To change several things together, use `transaction`. It commits if the closure returns `Ok`, and undoes everything if that fails or panics:

```rust
use tradewinddb::Error;

db.transaction(|db| {
    db.execute("UPDATE ports SET ships = ships - 1 WHERE name = 'Lisbon'")?;
    db.execute("UPDATE ports SET ships = ships + 1 WHERE name = 'Macau'")?;
    Ok::<_, Error>(())
})?;
```

After a conflict with another program, this runs the closure again. So do nothing in it that can't be done twice, such as sending a message.

Many small changes are much faster in one transaction, because each commit waits for the disk. A transaction holds its changes in memory until it ends, so split up very large ones.

You can also run `BEGIN`, `COMMIT` and `ROLLBACK` yourself. Any error then undoes the transaction, and every statement fails until you run `ROLLBACK`.

## Errors

All functions return `tradewinddb::Error`. These are the ones that programs usually treat in a special way:

| Error | Meaning |
| --- | --- |
| `Constraint` | A row breaks a rule of its table, such as a key that is taken |
| `Conflict` | Another transaction was faster. Run the whole transaction again. `transaction` does that by itself, and so does a statement outside of one. |
| `Timeout` | Another transaction had the same row or key for longer than 10 seconds, or what `set_wait_limit` says |
| `Uncertain` | The disk failed at the end of a commit, so the changes may be there or not. Open the database again to find out. |
| `Corrupt` | The file is damaged, or isn't a database |

```rust
match db.execute("INSERT INTO ports (name) VALUES ('Lisbon')") {
    Err(Error::Constraint(message)) => println!("{message}"),
    other => panic!("Lisbon should have been there, but this returned {other:?}"),
}
```

Later versions can have more kinds of errors, so a `match` needs an arm for all others.

## Several programs and threads

Any number of programs can have a database open at once. So can threads of one program, if each calls `Database::open` for itself.

- A transaction sees the database as it was at its `BEGIN`, plus its own changes. Reading never waits for anybody, and nobody waits for it.
- A transaction that changes a row waits while another open transaction has changed it. If that one is committed, this one fails with `Conflict`. So does one of two transactions that wait for each other.
- The same goes for rows with the same value in a key or a unique index, and for creating, changing or dropping something with the same name.
- A transaction that refers to a row by a foreign key keeps others from deleting it, or changing its key, until it has ended.
- A transaction can't commit changes to the rows of a table that somebody else has dropped or altered meanwhile, or that don't fit an index that somebody else has created.

If a transaction decides something by reading rows that it doesn't change, others may change those meanwhile. For example, two doctors can each see that the other is on call, and both go home. To prevent that, change a row that both of them have to change.

Each open `Database` uses about a dozen files, which counts towards the system's limit for a program. Don't share a database on a network drive, because file locks are unreliable there.

## Settings

`Options` opens a database with other settings:

```rust
use tradewinddb::Options;

let mut reader = Options::new()
    .read_only(true)
    .cache_size(64 << 20)
    .open("ports.tradewind")?;
```

| Setting | Default | |
| --- | --- | --- |
| `cache_size` | 16 MiB | How much of the file to keep in memory |
| `log_size` | 4 MiB | How large a log gets before it is copied to the database |
| `statement_memory` | 16 MiB | How much a step of a query, such as sorting, uses before it needs a temporary file |
| `threads` | the number of processor cores | How many threads a query that sums up a large table may use, 8 at most |
| `wait_for_disk` | `true` | Whether a commit waits until the disk has it |
| `read_only` | `false` | Whether changes fail with `Error::ReadOnly` |

Without `wait_for_disk`, commits are much faster, and a crash of the program still loses nothing. But if the computer loses power or its operating system crashes, the last commits can be lost and the database can be damaged. Use it only for data that can be made again, and with the same setting in every program that has the database open.

With `read_only`, the program doesn't need the permission to write to the file or its folder. If it doesn't have it, nobody can have the database open for writing at the same time.

## Stopping a statement

An `Interrupter` stops the statement that is running, from another thread. It then fails with `Error::Interrupted`, and has changed nothing:

```rust
let interrupter = db.interrupter();
std::thread::spawn(move || {
    std::thread::sleep(std::time::Duration::from_secs(5));
    interrupter.interrupt();
});
```

If nothing is running, this does nothing.

## Files

While a database is open, there can be more files beside `ports.tradewind`:

- `ports.tradewind-log` and `ports.tradewind-log2` have recent changes. **Don't delete them, and don't move the database without them**, or you lose these changes.
- The folder `ports.tradewind-lock` is how programs take turns. It can also have temporary files.

They go away when the last program closes the database. If they are still there afterwards, a program didn't close it properly. Open the database again, which recovers the changes. If only the folder is left and no program has the database open, it can be deleted.

The folder of the database has to be writable, and the disk needs a little free space, unless the database is only opened for reading.

## Backups, damage and space

`back_up` copies the database to a new file. Others can go on using it meanwhile:

```rust
db.back_up("backup.tradewind")?;
```

Don't copy the file yourself while a program has it open, or while there are logs. To restore a backup, move the logs of the database away first, since they belong to the version that you are replacing.

`check` goes through the whole database, and lists what is damaged:

```rust
for problem in db.check()? {
    println!("{problem}");
}
```

A damaged index can be built again with `REINDEX`. Nothing else can be repaired, but the rest can still be read. `dump` writes the database as SQL, with everything that can be read. Run that in a new database:

```rust
let problems = db.dump(std::fs::File::create("ports.sql")?)?;
let mut copy = Database::open("copy.tradewind")?;
copy.execute_script(&std::fs::read_to_string("ports.sql")?)?;
```

The space of deleted rows is used again, but the file doesn't get smaller by itself. `compact` writes it again without unused space. Nothing else can have the database open then:

```rust
copy.compact()?;
```

## Making it fast

- Put many changes in one [transaction](#transactions).
- Create an index for the columns by which you look for rows. `EXPLAIN` shows whether a query uses one: see [Indexes](sql.md#indexes).
- Parse a statement that runs often only once, with `Prepared`.
- Create indexes after inserting many rows, rather than before.
- If the database is much larger than 16 MiB and you read it all over, try a larger `cache_size`.

## The shell

`tradewind` runs SQL from the keyboard, or from a file or another program:

```bash
tradewind ports.tradewind
tradewind ports.tradewind < script.sql
tradewind --csv ports.tradewind < query.sql > result.csv
```

Each [release](https://github.com/TimMurphy/TradewindDB/releases) has it as a ready-made program for Linux, macOS and Windows, and `cargo build --release --bin tradewind` builds it from the repository. Each statement ends with a semicolon. Lines that start with a dot are commands of the shell:

| Command | |
| --- | --- |
| `.tables`, `.indexes` | Lists the tables and views, or the indexes |
| `.schema [name]` | Shows how they can be created |
| `.mode csv`, `.mode table` | How to print rows |
| `.backup file` | Copies the database |
| `.dump` | Prints the database as SQL |
| `.compact` | Makes the file smaller |
| `.check` | Looks for damage |
| `.help` | Shows all commands |
| `.quit` | Leaves the shell, as does Ctrl+D |

With `--read-only`, nothing can be changed. With `--csv`, only rows are printed. `NULL` is then an empty field, and an empty text is `""`. If something from a file or another program fails, the shell stops there, and ends with an error.

## What stays the same

From version 1.0 on:

- Every later version can open the databases of earlier ones. It can upgrade a file when it opens it. Older versions then can't open it any more, and say so. [The file format](format.md) is documented.
- Programs that work with one version also work with later ones that have the same first number, as [semantic versioning](https://semver.org) says. That goes for the Rust API and for the SQL.

These can change at any time: the texts of errors and of `EXPLAIN`, the order of rows without `ORDER BY`, the names in a result of expressions without `AS`, and what the files beside the database have in them.
