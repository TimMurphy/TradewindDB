# TradewindDB

A SQL database engine written from scratch in Rust: storage, indexes, transactions and an SQL parser. It is a library that you embed in a program, and it uses no third-party crates.

This project is at an early stage. It can create tables and indexes, and insert, change, delete and query rows, and it keeps them in a single file. It supports transactions, and what has been committed survives a crash. [SPEC.md](SPEC.md) describes what it should do.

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

Lines that start with a dot are commands of the shell: `.tables` and `.indexes` list what there is, `.schema` shows how it can be created, `.check` looks for damage, `.backup` copies the database, `.dump` prints it as SQL, `.compact` makes its file smaller, and `.help` lists the rest. With `--csv`, it prints only rows, as CSV.

From Rust:

```rust
use tradewinddb::Database;

let mut db = Database::open("ports.tradewind")?;
db.execute("UPDATE ports SET depth = 18 WHERE name = 'Lisbon'")?;
for row in db.query("SELECT name, depth FROM ports WHERE depth > ?", &[10.into()])? {
    let row = row?;
    let name: String = row.get("name")?;
    let depth: Option<i64> = row.get("depth")?;
}
```

`query` reads one row after the other, so the result doesn't have to fit in memory. A column that can be `NULL` needs an `Option`.

Never put values that come from outside your program into the SQL text. Use parameters for them, which are never taken for SQL. To run a statement many times, parse it only once with `Prepared`:

```rust
use tradewinddb::Prepared;

let insert = Prepared::new("INSERT INTO ports VALUES (?, ?)")?;
db.execute_with(&insert, &[name.into(), depth.into()])?;
db.execute_with("DELETE FROM ports WHERE name = ?", &[old_name.into()])?;
```

With `?1`, `?2` and so on instead of `?`, a value can be used more than once.

To change several things together, use `transaction`. It commits if the closure returns `Ok`, and undoes everything if that fails or panics. After a conflict with another program, it runs the closure again.

```rust
use tradewinddb::Error;

db.transaction(|db| {
    db.execute("UPDATE ports SET ships = ships - 1 WHERE name = 'Lisbon'")?;
    db.execute("UPDATE ports SET ships = ships + 1 WHERE name = 'Macau'")?;
    Ok::<_, Error>(())
})?;
```

`Database::execute_script` runs several statements with semicolons between them.

`Options` opens a database with other settings: how much memory to use, and whether only to read. With `read_only`, nothing can be changed, and the program doesn't need the permission to write. In the shell, that is `--read-only`.

```rust
use tradewinddb::Options;

let mut db = Options::new().cache_size(64 << 20).open("ports.tradewind")?;
let mut reader = Options::new().read_only(true).open("ports.tradewind")?;
```

To stop a statement that takes too long, call `interrupt` from another thread, on what `Database::interrupter` returns. The statement then fails with `Error::Interrupted`, and has changed nothing.

## Several programs and threads

Any number of programs can have a database open at once. So can threads of one program, if each calls `Database::open` for itself.

- A transaction sees the database as it was at its `BEGIN`, plus its own changes. Reading never waits for anybody.
- A transaction that changes a row waits while another open transaction has changed it, for up to 10 seconds. `Database::set_wait_limit` changes that. After it, the error is `Error::Timeout`.
- If a row has been changed and committed by another since the `BEGIN`, changing it fails with `Error::Conflict`. So does one of the transactions that wait for each other in a circle. Use `ROLLBACK`, and run the whole transaction again. `Database::transaction` does this by itself.
- A statement outside a transaction is run again automatically, so it doesn't fail with `Error::Conflict`.
- The same goes for two transactions that insert, change or delete rows with the same value in a `PRIMARY KEY`, a `UNIQUE` or a unique index. If the first is committed, the second fails with `Error::Conflict`, and with `Error::Constraint` if it is run again and the value is taken.
- A transaction that refers to a row by a foreign key keeps others from deleting it, or changing its key, until it has ended. Any number of transactions can refer to the same row at once.
- A transaction also fails with `Error::Conflict` if an index was created since its `BEGIN` that its rows don't fit.
- Otherwise, conflicts are only about changing the same row or key, or creating or dropping something with the same name. A transaction also can't commit changes to the rows of a table that somebody else has dropped or altered, or to which a new foreign key refers. If a transaction decides something by reading rows that it doesn't change, others may change those meanwhile.

Each open `Database` uses about a dozen files, which counts towards the system's limit for a program. Don't share a database on a network drive, because file locks are unreliable there.

## Supported SQL

- `CREATE TABLE t (column TYPE [DEFAULT value | GENERATED {ALWAYS | BY DEFAULT} AS IDENTITY [(START WITH number)]] [NOT NULL] [PRIMARY KEY | UNIQUE] [CHECK (condition)] [REFERENCES table [(column)]], ...)`, with the types `INTEGER`, `REAL`, `DECIMAL(precision, scale)`, `TEXT`, `BLOB`, `BOOLEAN`, `DATE` and `TIMESTAMP`. Keys of several columns go after the columns, as `PRIMARY KEY (column, ...)` and `UNIQUE (column, ...)`. They keep duplicates out, and make it fast to find rows by their values: see [Finding rows](#finding-rows).
- `id INTEGER GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY` numbers the rows that are inserted without an `id`, or with `DEFAULT`. `INSERT ... RETURNING id` gives the number back. None that was committed is used again, even if its row is deleted. Programs that insert at the same time don't wait for each other because of them, so some numbers are never used, and they aren't always in the order of the commits. Make the column a key if programs also choose numbers themselves, because two could choose the same. With `GENERATED ALWAYS`, rows can't be given any other number, except by an `INSERT INTO t (columns) OVERRIDING SYSTEM VALUE ...`. A table can have one such column.
- `[CONSTRAINT name] CHECK (condition)` after a column, or after all of them. A row for which the condition is false is refused with `Error::Constraint`, which has the name. Without one, it gets one like `ships_length_check`. A condition that is `NULL` is fine.
- `[CONSTRAINT name] FOREIGN KEY (column, ...) REFERENCES u [(column, ...)] [ON DELETE action] [ON UPDATE action]` after the columns of a table, or `REFERENCES u [(column)]` after one of them. The values have to be those of a row of `u`, unless one of them is `NULL`. They refer to the primary key if no columns are given, and otherwise to something that is unique. A statement fails with `Error::Constraint` if it leaves a row that refers to nothing. To find the rows that refer to one that is changed or deleted, an index on the columns of the foreign key helps, and without it that reads the whole table. What a foreign key refers to can't be dropped before the foreign key.
- `ON DELETE` and `ON UPDATE` say what happens to the rows that refer to one that is deleted, or whose key is changed. `CASCADE` deletes them too, or lets them refer to the new key. `SET NULL` and `SET DEFAULT` change the columns of the foreign key. `NO ACTION`, which is the default, and `RESTRICT` don't allow it. `RESTRICT` doesn't even if another row gets the key. Rows that are changed like this aren't counted or returned by the statement.
- `CREATE [UNIQUE] INDEX name ON t (column, ...)`, also for a table that has rows. Others can read and change the table meanwhile. This can't be part of a transaction. With `UNIQUE`, it fails if two rows have the same values, unless one of these is `NULL`.
- `ALTER TABLE t RENAME TO name`, `ALTER TABLE t RENAME COLUMN a TO b`, `ALTER TABLE t ADD COLUMN a TYPE ...`, `ALTER TABLE t DROP COLUMN a` and `ALTER INDEX name RENAME TO name`. These take no time, however large the table is. Rows that are there get the default of a new column. If it is `NOT NULL` without one, or a key, the table mustn't have rows. A column of a key, a foreign key or an index can't be dropped.
- `ALTER TABLE t ADD [CONSTRAINT name] CHECK (condition)` or `FOREIGN KEY ...`, and `ALTER TABLE t DROP CONSTRAINT name` for either. Adding one reads the whole table, and fails if a row breaks it. If others commit anything meanwhile, it reads the table again when it commits, and they can't commit until that is done. The same goes for a new column with a `CHECK` that uses other columns.
- `CREATE VIEW name AS SELECT ...`, which can then be used like a table in a query, but not to change rows. It goes on meaning the same if a table or column is renamed, and `SELECT *` doesn't get columns that are added later. What a view uses can't be dropped before it.
- `REINDEX INDEX name` and `REINDEX TABLE t`, which build an index again, or all those of a table with the ones of its keys. This is for an index that is damaged. Others can use the table meanwhile, and this can't be part of a transaction.
- `DROP TABLE t`, `DROP INDEX name` and `DROP VIEW name`. The indexes of keys have no name, and only go with their table.
- `IF NOT EXISTS` after `CREATE TABLE`, `CREATE INDEX` or `CREATE VIEW`, and `IF EXISTS` after `DROP TABLE`, `DROP INDEX` or `DROP VIEW`, which then do nothing if there is nothing to do.
- `INSERT INTO t [(columns)] [OVERRIDING SYSTEM VALUE] VALUES (...), (...) [RETURNING expression, ...]`, or with a `SELECT` in place of `VALUES`. A value can also be `DEFAULT`, and so can the new value in an `UPDATE`. Columns that are left out get their default too, or `NULL`
- `INSERT ... ON CONFLICT [(columns)] DO NOTHING` leaves out the rows whose key is there already, and `INSERT ... ON CONFLICT (columns) DO UPDATE SET column = value, ... [WHERE condition]` changes the rows that are there. `excluded` stands for the new row, as in `SET count = t.count + excluded.count`.
- `SELECT [DISTINCT] expression [[AS] name], ... [FROM tables] [WHERE condition] [GROUP BY expression, ...] [HAVING condition] [ORDER BY expression [DESC], ...] [LIMIT number] [OFFSET number]`, where `*` stands for all columns. The tables can be `t [AS] name`, `t JOIN u ON condition`, `t LEFT JOIN u ON condition`, `t CROSS JOIN u` and `t, u`, or have `USING (column, ...)` in place of `ON` for columns that have to be the same in both. `(SELECT ...) name` can take the place of a table.
- `UNION [ALL]`, `INTERSECT` and `EXCEPT` between two or more of these, and `WITH name AS (SELECT ...), ...` before a statement, which can then use the names like tables.
- `UPDATE t SET column = value, ... [WHERE condition] [RETURNING expression, ...]`
- `DELETE FROM t [WHERE condition] [RETURNING expression, ...]`. `RETURNING` gives back values of the rows that were changed, like a `SELECT`: the new ones, or the old ones for `DELETE`.
- `EXPLAIN` before any statement that reads or changes rows, which then isn't run. Instead, this shows which indexes it would use, and where it would read a whole table or sort.
- `BEGIN`, `COMMIT` and `ROLLBACK`. Any error during a transaction undoes it, and only `ROLLBACK` is accepted after that.

Names are made of letters, digits and underscores. In double quotes, they can have any characters, and be words such as `"order"` and `"select"` that mean something else otherwise. Upper and lower case make no difference either way.

Expressions can use:

- column names, also with their table as in `t.column`, numbers such as `5`, `1.5` and `1.5e0`, where the second is an exact `DECIMAL` and the third a `REAL`, texts in single quotes, bytes as `X'00FF'`, `DATE '2027-01-31'`, `TIMESTAMP '2027-01-31 23:59:59.5'`, which is in UTC, `CURRENT_DATE`, `CURRENT_TIMESTAMP`, `TRUE`, `FALSE` and `NULL`
- `?` or `?1` for values that a program gives along with the SQL
- `+`, `-`, `*`, `/` and `%`. Dividing two integers drops the remainder. A division by zero, or a result that is too large, is an error. `+` and `-` also add days to a date, and `-` gives the days between two.
- `||` to join texts or bytes
- `=`, `<>`, `<`, `<=`, `>`, `>=`, `IS [NOT] NULL`, `[NOT] IN (...)`, `[NOT] BETWEEN ... AND ...`, and `[NOT] LIKE`, in which `%` stands for any characters and `_` for one
- `(SELECT ...)` as a value, `[NOT] IN (SELECT ...)` and `[NOT] EXISTS (SELECT ...)`. These queries can use columns of the one around them.
- `AND`, `OR`, `NOT` and parentheses
- `CASE WHEN ... THEN ... ELSE ... END`
- `ABS`, `COALESCE`, `LENGTH`, `LOWER`, `ROUND(number, places)`, `SUBSTR(text, start, length)`, `TO_TIMESTAMP(seconds)` and `UPPER`
- `EXTRACT(YEAR FROM time)`, also with `QUARTER`, `MONTH`, `DAY`, `DOW`, `DOY`, `HOUR`, `MINUTE`, `SECOND` and `EPOCH`
- `CAST(expression AS TYPE)`, which converts a value to another type. Without it, only an `INTEGER` becomes a `DECIMAL`, and either of these a `REAL`, where that is needed
- `COUNT(*)`, and `AVG`, `COUNT`, `SUM`, `MIN` and `MAX` of an expression or of `DISTINCT` and one, in the result, `HAVING` and `ORDER BY` of a `SELECT`. They leave out `NULL`.

### Finding rows

`SELECT`, `UPDATE` and `DELETE` only read the rows that they need if the condition compares the first columns of a key or an index with constants. With an index on `(port, berth)`, that is the case for `port = 'Lisbon'`, `port IN ('Lisbon', 'Porto')`, `port IS NULL`, and `port = 'Lisbon' AND berth > 3`, but not for `berth > 3`. Comparisons can be joined by `AND` with any other conditions, and by `OR` if each side has an index. If these are different ones, each side has to use `=`, `IN` or `IS NULL`. Otherwise, the whole table is read.

Joins look up rows in an index in the same way, for each row of the tables before, as long as that is faster than reading the whole table. Otherwise, conditions with `=` between two tables use a hash table, and others compare each row with each row. The order of the tables in the statement makes no difference, except for `LEFT JOIN`. `EXPLAIN` shows how a query is going to work.

`ORDER BY` with a `LIMIT`, and `MIN` and `MAX`, only read the first rows if there is an index with the same order: here `ORDER BY port, berth`, the same with `DESC` for both, or `WHERE port = 'Lisbon' ORDER BY berth`.

Without `ORDER BY`, the order of the rows in a result isn't specified. `NULL` comes first when sorting, or last with `DESC`.

## Files

A database is one file. Give it a name that ends in `.tradewind`: any name works, but this is the convention. While it is in use, there can be two more beside it with `-log` and `-log2` added to its name, such as `ports.tradewind-log` and `ports.tradewind-log2`, which hold recent changes. They go away when the database is closed. So does the folder `ports.tradewind-lock`, which has no data, and can be deleted if it is left over and no program has the database open. The directory has to be writable, and the disk needs a little free space, unless the database is opened only for reading. Queries that sort or group more than fits in about 16 MiB, or what `Options` say, put the rest into a temporary file there, which is removed when the statement ends.

If one is still there afterwards, the last program didn't close the database properly. Open the database again to recover the changes, and **don't delete these log files or move the database without them**, or you will lose the changes.

To back up a database, use `Database::back_up`, or `.backup copy.tradewind` in the shell. Others can go on using the database meanwhile. Copying the file yourself is only safe while no program has it open and there are no log files. To restore a backup, first move away any log files: they belong to the version you are replacing.

`Database::check`, or `.check` in the shell, goes through the whole database and lists what is damaged, if anything is. An index that is can be built again with `REINDEX`. What else is damaged can't be repaired, but the rest can still be read.

`Database::dump`, or `.dump` in the shell, writes the database as SQL statements. These also work in later versions, and the dump of a damaged database has everything that can still be read:

```bash
echo .dump | cargo run -q --bin tradewind -- ports.tradewind > ports.sql
cargo run -q --bin tradewind -- new.tradewind < ports.sql
```

## Limits

- It is young software, so keep backups of anything that matters.
- A text can have up to 1 GB. A row can take up at most 8,160 bytes without its large texts, which are compressed and stored separately, and a table can have up to 1,600 columns. The values of a key or an index can take up at most 1,000 bytes, and the name of a column with its default about 950, or half of that if the column is added later.
- The changes of a transaction are held in memory until it ends.
- A database file only gets smaller with `Database::compact`, or `.compact` in the shell, which needs the database to itself. Otherwise, the space of deleted rows is used again once a whole page is empty, or for changes to rows on the same page.
- Each commit waits for the disk. Sessions that commit at the same time share that wait, but a single one doesn't get faster.
- The file format can still change. Databases made by the first version have to be recreated. Later ones are upgraded when they are opened, and older versions can't open them after that.

## Source code

- `src/lib.rs`: the library's API, and running statements and transactions
- `src/sql/`: turns SQL text into a syntax tree
- `src/prepared.rs`, `rows.rs` and `interrupt.rs`: prepared statements and parameters, rows of a result, and stopping statements
- `src/exec.rs`, `query.rs`, `expr.rs`, `lookup.rs`, `build.rs`, `check.rs`, `views.rs`, `catalog.rs` and `changes.rs`: run statements, evaluate conditions, choose and build indexes, look for damage, and keep track of tables and of what a transaction has changed
- `src/storage/`: pages, B+trees, the write-ahead logs, and the locks that sessions share
- `src/bin/tradewind.rs`: the shell
- `src/testing/`: a simulated disk, and tests in which programs crash or run at the same time
- `benches/`: measurements of typical work, which `cargo bench` runs
- `tests/`: tests of the public API and of the shell, and stress tests in which several programs use a database and some are killed

## License

[MIT](LICENSE)
