# TradewindDB specification

This is the record of what TradewindDB should do. It describes intent; work is delivered in milestones. Milestones 1 to 11 are done. Milestone 12 leads to version 1.0, and only publishing that is left of it. Details that only show during the work are settled then, and recorded here.

## Overview

TradewindDB is a database engine that supports SQL. It is written from scratch in Rust and released under the MIT license.

## Shape

- TradewindDB is an embeddable Rust library, `tradewinddb`. A program opens a database file and runs SQL against it.
- A small shell, `tradewind <file>`, runs SQL typed at a terminal or piped to it.
  - Statements end with a semicolon. Text left over at the end of the input is reported and not run. A transaction left open there is reported and rolled back.
  - Piped input stops at the first error, with a non-zero exit status. At a terminal the shell carries on. Unfinished statements, unfinished transactions and invalid UTF-8 count as errors.
  - Each result is written out as soon as its statement finishes. If the reader of the output goes away, the remaining statements still run.
  - If the database can't be closed properly, the shell says so and exits with an error, because the log then has to be kept.
  - Control characters in values, and characters that change the direction of text, are shown escaped, except as CSV.
  - An argument that starts with a dash is an option, unless it follows `--`. The options are `--csv`, `--read-only`, `--help` and `--version`.
- A server may be added on top of the library after version 1.0. It is not planned in detail.

## Dependencies

"From scratch" means no third-party crates at all, including for tests and the shell. Only the Rust standard library is used. The code contains no `unsafe`.

SQLite is only used to check results, and never by the engine, its Rust tests or the shell. The comparison is a Python script, `tests/compare_with_sqlite.py`, that runs the shell. It uses the SQLite that comes with Python, so there is still no crate.

The one exception is the [comparison of speed](#speed) in `compare/`, which uses `rusqlite` and `postgres` to reach the other engines. It is a package of its own, with its own `Cargo.lock`, so that nothing of it becomes a dependency of the engine.

## Platforms

TradewindDB runs on Linux, macOS and Windows. Every pull request, and every push to `main`, is tested on all three with the current stable Rust, and has to pass `cargo fmt --check` and `cargo clippy` without warnings. The stress tests, in which real programs share databases and some are killed, also run there for a minute. The tests are split into four parts that run at the same time.

On Linux, 150,000 random queries are also compared with SQLite, with new ones in every run. They cover joins, subqueries, grouping, sorting and combined queries on small tables with and without indexes, and some large texts. SQL that SQLite understands differently, such as division by zero and `BOOLEAN`, is left out. A difference fails the run, unless SQLite gives the result of TradewindDB once its indexes are left out. SQLite then contradicts itself, so the difference is only reported, as a bug in SQLite.

## Components

The engine is made up of four parts, each built from scratch.

- **Storage:** keeps data on disk.
- **Indexes:** find rows without reading a whole table.
- **Transactions:** group changes so that they all take effect or none do. Added in milestone 2.
- **SQL parser:** turns SQL text into a form the engine can run.

## Milestone 1

A thin slice through every layer: create a table, insert rows, query them, and find them again after reopening the file.

### SQL

- `CREATE TABLE t (col TYPE [NOT NULL], ...)`
- `INSERT INTO t [(cols)] VALUES (...), (...)`. Columns left out are set to `NULL`.
- `SELECT * | col, ... FROM t [WHERE expr]`
- Expressions: literals, columns, unary minus, `=`, `<>`, `!=`, `<`, `<=`, `>`, `>=`, `IS [NOT] NULL`, `AND`, `OR`, `NOT` and parentheses.
- Keywords and identifiers are case-insensitive. Identifiers are made of ASCII letters, digits and underscores. Others have to be in double quotes.
- Expressions can nest up to 100 levels deep.
- `--` starts a comment that runs to the end of the line.

### Types

- `INTEGER` (64-bit signed), `TEXT` (UTF-8) and `BOOLEAN`. Any of them can be `NULL` unless the column is `NOT NULL`.
- Typing is strict: a mismatched type is an error, never a conversion.
- `NULL` follows SQL three-valued logic. `WHERE` keeps only rows for which the condition is true.
- `TEXT` compares by Unicode code point. `FALSE` sorts before `TRUE`.

### Deferred

`DROP`, primary keys, secondary indexes, `ORDER BY`, `LIMIT`, joins, aggregates, arithmetic and concurrent access.

## Milestone 2

Changes survive a crash, through a write-ahead log, and can be grouped into transactions.

### Transactions

- `BEGIN`, `COMMIT` and `ROLLBACK`, each optionally followed by `TRANSACTION`. Outside a transaction, each statement is committed by itself.
- A transaction sees its own changes. `CREATE TABLE` is part of a transaction like any other change.
- Any error during a transaction aborts it, syntax errors and a second `BEGIN` included. Its changes are undone at once, and every statement but `ROLLBACK` is refused until then, `COMMIT` included.
- `COMMIT` and `ROLLBACK` are errors when there is no transaction.
- A transaction that is open when the database is closed is rolled back.
- The rows that a transaction changes are held in memory until it ends.

## Milestone 3

Rows can be changed and deleted.

- `UPDATE t SET col = expr, ... [WHERE expr]`. The expressions see the row as it was before the update. Setting a column twice is an error. The new row is checked for types, `NOT NULL` and size, as in an `INSERT`.
- `DELETE FROM t [WHERE expr]`
- Both report how many rows matched, whether or not an update changed their values. If one row fails, the statement changes nothing.

## Milestone 4

Many readers and writers can use a database at once, from threads of one program and from separate programs. This is done.

### Behavior

- Each thread or program opens the database for itself, and each open `Database` is one session with its own page cache. The same mechanism coordinates threads and programs.
- A transaction sees a snapshot of the database from its `BEGIN`, plus its own changes. A statement outside a transaction has a snapshot of its own.
- Transactions only conflict when they change the same row, or create tables with the same name. Two transactions can therefore each read what the other changes, and both commit. A stronger level of isolation isn't planned before version 1.0. Inserted rows never conflict, except over the keys of milestone 5.
- A transaction that changes a row that another open one has changed waits until that one ends. If it was committed, the waiting transaction fails with an error of its own, `Conflict`, and has to be run again. So does one that changes a row that was changed and committed since its snapshot.
- Waiting has a time limit of 10 seconds for each statement, which a program can change or turn off. After it, the transaction fails with another error, `Timeout`. When transactions wait for each other in a circle, one of them fails at once.
- A statement outside a transaction that conflicts is run again by the engine on a new snapshot. The time limit is for all of its waiting together.
- Databases on network drives aren't supported, because file locks are unreliable there.

### Design

- A transaction holds the rows that it changes, not pages. At commit it takes a lock, and replays them on the newest version of the tables. Inserted rows get their ids then.
- Rows get no versions in the file. The log holds whole versions of pages, so a snapshot is a position in the log.
- A log is only copied to the main file once every snapshot from before its last commit has ended. A transaction that stays open makes the other log grow, but doesn't hold up others.
- Programs coordinate through files and the standard library's file locks, not through shared memory, so there is still no `unsafe`. The locks are on separate small files, because a lock covers a whole file, and on Windows also prevents reading and writing it. See "Lock folder".
- Commits that wait at the same time share a sync, so several commits can be unfinished after a crash. What each frame in the log says about the last synced commit still tells damage from an unfinished commit.

### Steps

1. Transactions hold rows, and replay them at commit. Done.
2. The log format, with two logs, reading of earlier states, and recovery. Done.
3. A simulated disk with several programs, locks, kills and repeatable random interleaving. Done.
4. The lock folder, and opening, closing and cleaning up after a killed program. Done.
5. Waiting for rows, detecting circles, and `Conflict`. Done. From here on, a database can be opened more than once.
6. Commits that share a sync. Done.
7. Stress tests with real processes on every platform. Done.

## Milestone 5

Tables can have primary keys and indexes, so that finding a few rows doesn't mean reading the whole table. This is done.

### SQL

- `CREATE TABLE t (col TYPE [NOT NULL] [PRIMARY KEY | UNIQUE], ..., [PRIMARY KEY (col, ...)], [UNIQUE (col, ...)], ...)`. `NOT NULL` can also come after the key, and keys of the table can be between its columns, but not before the first. None of these words are reserved. A table has at most one primary key. Its columns are `NOT NULL`, whether or not that is written.
- `CREATE [UNIQUE] INDEX name ON t (col, ...)`, also for a table that has rows, and `DROP INDEX name`. Index names are unique in a database. Indexes that belong to a primary key or a `UNIQUE` in `CREATE TABLE` have no name, and can't be dropped.
- `CREATE INDEX` isn't allowed in a transaction, because it is saved in several commits. Indexes that are made with their table, and `DROP INDEX`, are part of a transaction like any other change.
- Two rows can't have the same values in all columns of a primary key or a unique index. That is an error, `Constraint`. Rows with a `NULL` in one of the columns are left out of this, as in standard SQL.
- Uniqueness is checked at the end of each statement, so an `UPDATE` may pass through states that break it.
- `INSERT`, `UPDATE` and `DELETE` keep all indexes of a table up to date.

### Finding rows

- `SELECT`, `UPDATE` and `DELETE` use an index if terms of the `WHERE` condition that are joined by `AND` compare its first columns with constants: any number of them with `=`, and the one after those with `<`, `<=`, `>` or `>=`.
- If several indexes fit, a unique one with `=` for all its columns comes first, then the one with the most columns compared with `=`, then one with a range. There are no statistics about the data, so an index is used even if it leads to most of the table. To keep that from taking much longer than reading the whole table, the ids of the rows are sorted, and the rows read in that order.
- The whole condition is still checked for each row that an index leads to. Conditions that no index fits read the whole table, as before. That includes `OR`, `<>` and `IS NULL`.
- Without `ORDER BY`, the order of the rows in a result isn't specified, and depends on whether an index is used.

### Transactions

- A snapshot includes the indexes, because they are made of pages like the tables. Rows that the transaction itself has changed are in memory, and are compared with the condition one by one.
- A transaction claims each value that it adds to a unique index or takes out of it, in the same way as the name of a new table. Another that needs the same value waits. It then fails with `Conflict` if the value was added and committed since its snapshot, and with `Constraint` once it is run again. Inserted rows can therefore conflict in tables that have a primary key or a unique index, but still not in others. A change that leaves a row's value as it was doesn't claim it.
- Entries in indexes are written at commit, when the rows are replayed. This uses the newest definitions, so that a transaction that began before an index was created still adds its rows to it. Uniqueness is checked again then. If that fails, because the index is new, the error is `Conflict`. The same goes for a value that is too long for a new index.

### Building an index

- Others can go on reading and committing while `CREATE INDEX` runs. It first commits an entry in the catalog for an unfinished index. Then it adds a limited number of rows in each commit, so that nobody has to wait for long. It begins with 4,000, and adapts that so that a commit keeps others from making theirs for about 0.1 seconds. There is a pause of a millisecond in between, without which the build would often get the lock for commits again before those who wait for it.
- If the table has more than 4,000 rows, the entries of all rows in a snapshot are sorted first. If they fit in memory, and nobody else has committed by the time that the build has the lock for commits, they are all that the index needs: one commit adds them, which fills one page after the other, and marks the index as finished. Sorted entries leave a tenth of each leaf page free. Otherwise nearly every later entry would split a full page, which takes three pages in the log instead of a few bytes. This is how an index is built when nobody else changes the database, and it takes about as long as writing the pages. Otherwise the build goes on as follows.
- Entries that don't fit in memory are sorted in a temporary file. They are added in their order. In any other order, each could need another page of a large index. After that, the build goes through the table in the order of the row ids, and corrects the entries of rows that have changed since the snapshot.
- Each commit of this last part also saves how far the index goes. Other commits keep the part up to there up to date, and leave later rows to the build. Nothing is missed, because only one session commits at a time, and each uses the newest version.
- An entry of the snapshot that is out of date can have the key of a new one in a unique index. The build then starts again with an empty index, and adds the rows in the order of their ids. That takes longer, but the index never has anything then but what it should. Small tables are always done like this.
- Statements don't use an unfinished index. The last commit of the build marks it as finished, and snapshots from then on can use it.
- If the rows turn out to break the uniqueness of the index, `CREATE INDEX` fails with `Constraint`, and the index is removed. Changes by others don't fail because of an unfinished index. One that breaks its uniqueness, or has a value that is too long for the index, makes the build fail instead, even if it is undone before the build gets to it.
- The session that builds an index claims its name. If that session was closed or killed, the unfinished index is of no use. It is removed by the next session to open the database, even if others have it open, because the free name shows that nobody is building the index any more. A `CREATE INDEX` or `DROP INDEX` with its name also removes it.
- `DROP INDEX` frees all pages of the index in one commit, which others have to wait for. It reads them all first, to find damage, but changes only the root page.

### Storage

- Trees get a second kind, whose keys are byte strings. Those of tables keep their 64-bit keys.
- A primary key is an index like any other. The rows stay in the table's own tree, with hidden ids, so a lookup goes through two trees.
- The key of an entry is the values of its columns, encoded so that comparing the bytes gives the order of the values, with `NULL` first. The row's id follows, except in a unique index without a `NULL` among the values, where it is the entry's value.
- A key can be at most 1,000 bytes, including the id. A row with a longer one is refused with an error.
- The catalog has an entry for each index, with its name, table, root page, columns, whether it is unique, and how far it has been built.
- The lock folder says which version of the engine uses it. A version that would understand it differently is refused, even if the database is open already.
- An index that doesn't agree with its table is damage, and produces an error when that is noticed.

### Steps

1. Trees with byte strings as keys, and the encoding of values. Done.
2. The file format, the catalog's entries, and refusing other versions in the lock folder. Done.
3. `PRIMARY KEY` and `UNIQUE` in `CREATE TABLE`, with indexes that are kept up to date, and claims. Done.
4. Finding rows through indexes. Done.
5. `CREATE INDEX`, built while others commit, and `DROP INDEX`. Done.
6. Crash, damage and stress tests with indexes, including builds that are interrupted, and measurements on large tables. Done.

Measured on one Linux computer with an NVMe disk, with 3 million rows in a file of 528 MB: finding a row through an index took about 10 microseconds, and reading the whole table 0.8 seconds. Building an index on random numbers took 72 seconds, during which the commits of another session took 0.2 seconds at most, and dropping it 0.7 seconds.

### Deferred

`DROP TABLE`, `ALTER TABLE`, `EXPLAIN`, foreign keys, numbers that are assigned automatically, and indexes for `OR`, `IS NULL` and sorting. The milestones below take these up.

## Milestone 6

Queries on one table can calculate, sort, limit and summarize.

### SQL

- `SELECT [DISTINCT] expr [[AS] name], ... FROM t [WHERE expr] [GROUP BY expr, ...] [HAVING expr] [ORDER BY expr [ASC | DESC], ...] [LIMIT n [OFFSET n]]`. A column of the result without a name of its own is called by its expression, as it is written. `*` can be listed along with others. Without `FROM`, the result is calculated once.
- `LIMIT` and `OFFSET` are numbers that don't depend on a row. They can be in any order, and `NULL` is the same as leaving them out.
- Arithmetic on integers: `+`, `-`, `*`, `/` and `%`. Division drops the remainder. A result that doesn't fit in 64 bits and a division by zero fail with an error of their own, `Arithmetic`. Arithmetic with `NULL` gives `NULL`.
- `||` joins texts. `LENGTH`, `LOWER`, `UPPER`, `SUBSTR`, `ABS` and `COALESCE` are the first functions. `LOWER` and `UPPER` only change ASCII letters. Lengths and places in a text count characters, and the first has the number 1.
- `[NOT] IN (expr, ...)`, `[NOT] BETWEEN`, `[NOT] LIKE` with `%` and `_`, and `CASE`. `LIKE` is case-sensitive. `ESCAPE` names a character that makes the next one in the pattern stand for itself. There is none by default.
- Aggregates: `COUNT(*)`, and `COUNT`, `SUM`, `MIN` and `MAX` of an expression, each optionally with `DISTINCT`. They leave out `NULL`. Without `GROUP BY`, they give one row, even for no rows at all. Then `COUNT` is 0 and the others are `NULL`. `AVG` is described with the types of [milestone 9](#milestone-9).
- The sum of a `SUM` fails with `Arithmetic` only if the whole of it doesn't fit, whatever the order of the rows. For a `REAL`, the order can matter, because each step is rounded.
- `GROUP BY` can use names and numbers of result columns too. Unlike in `ORDER BY`, a name means the column of the table first, as in PostgreSQL.
- A column outside an aggregate has to be in the `GROUP BY`. `NULL`s make one group, and count as the same for `DISTINCT`.
- `ORDER BY` can use names and numbers of result columns, and columns that aren't in the result. A name by itself means the column of the result, if there is one. With `GROUP BY`, the same rule applies to these as to the result, and with `DISTINCT`, only expressions of the result can be used. `NULL` comes first, or last with `DESC`, which is the order of the indexes.
- These expressions also work in `UPDATE`, `DELETE` and the values of an `INSERT`, except for aggregates.
- As few new words as possible are reserved, because that breaks tables that use them as names. `CASE` and `DISTINCT` are the first. Words that start the next part of a query, such as `ORDER`, can't be the name of a result's column without `AS`.

### Running queries

- A query becomes a chain of steps that hand on one row at a time: reading, filtering, grouping, sorting and limiting. Later milestones add steps to it.
- `ORDER BY` with a small `LIMIT` only keeps the rows that can still be in the result, and doesn't sort all others.
- With `ORDER BY` and a `LIMIT`, only the first rows are read if an index has the order. Otherwise sorting is faster, because reading rows in another order than the table's is slow. If the condition has terms for which another index fits as well or better, that one is used instead, because it may lead to few rows. Rows are then read in the order of the index until there are enough. This stops if it finds too few rows that meet the condition, before it would take longer than reading the whole table, which is then done instead. Rows that the transaction has changed are sorted along with those that were found.
- Ids of rows that are found through indexes are sorted, in batches that fit in memory. A condition with long lists uses an index only for as many combinations of values as help, and for 100,000 at most.
- Sorting, grouping and `DISTINCT` use memory up to a limit, and temporary files for what doesn't fit. The limit is about 16 MiB for each of these steps, unless the [settings](#settings) change it. Sorted parts are written to files and then merged. Groups, and the rows that `DISTINCT` has seen, are in hash tables. Rows for which there is no space are divided by the hash of their keys into 16 parts, which are then done one after the other, and divided again if necessary. A result can therefore be larger than memory once rows can be read one at a time, in milestone 7.
- A query that groups or sums up all rows of a large table, with or without a condition, divides the table among threads of its own: one reads the leaves of the table's tree and hands them out, and the others decode the rows, check the condition and add the rows to groups of their own, which are put together at the end. This is the only place where a statement uses more than the thread that called it. It is done for tables with at least 128 leaves, with as many threads as the program has processor cores, 8 at most, or what the [settings](#settings) say. It isn't done if the transaction has changed the table, if the query has `DISTINCT` aggregates, if sums of `REAL` or `DECIMAL` would depend on the order, or if the groups don't fit in memory. If a thread meets an error, or anything else that it can't handle, the statement starts again in the usual way, so that the result and the error are the same as without threads. Groups come out in the order in which their first rows are in the table.
- Hash tables for groups, joins and `DISTINCT` use a hash of their own that is much faster than the standard library's. It starts with a random number for each program, so that nobody can prepare values that all land in the same place.
- Sorting compares whole numbers directly when the first column to sort by has nothing else, and only looks at the rows themselves for those that have the same number.
- Each session has at most one temporary file, which is made of blocks that are used again once they have been read. A checksum of each block is kept in memory, so damage is noticed. An error with the file, such as a full disk, only makes the statement fail.
- Temporary files are in the lock folder, so they are as private as the database, and need space on the same disk. They are removed when the statement ends. What a killed program leaves could fill the disk, so it doesn't stay until the last session closes: whoever opens the database next removes the temporary files of sessions that are gone.
- `MIN` and `MAX` of the first column of an index only read its ends, if the query has no other aggregates and no groups. The same goes for a later column if the condition gives those before it a certain value. `IN` and `IS NULL` use indexes, and so does `OR` if an index fits each side. If these are different ones, each side has to give certain values, not only a range, because several ranges could lead to most of the table more than once.

### Steps

1. The chain of steps, arithmetic, functions and names for result columns. Done.
2. `ORDER BY`, `LIMIT`, `OFFSET` and `DISTINCT`. Done.
3. Aggregates, `GROUP BY` and `HAVING`. Done.
4. Temporary files. Done.
5. Indexes for sorting, `IN`, `IS NULL` and `OR`. Done.
6. Tests that compare random queries with a simple model, disk errors and killed programs with temporary files, and measurements. Done.

Measured on one Linux computer with an NVMe disk. With a million rows of about 80 bytes, reading all of them took 0.3 seconds, sorting them by a text with a temporary file 0.9 seconds, and counting a million different texts 1.1 seconds. With 500,000 rows, the first 10 in the order of an index took less than 0.1 milliseconds, and sorting for them 0.2 seconds.

## Milestone 7

The library is safe and quick to use from a program.

- **Parameters:** `?` and `?1` stand for values that the program passes along with the SQL, so that it never has to put them into the text itself. This is the protection against SQL injection.
  - Each `?` is the next value, and `?1` is the first, which can be used several times. A statement uses one kind or the other, and up to 65,535 parameters. The number of values has to fit exactly.
  - They can be wherever a value can, but not by themselves in `ORDER BY` and `GROUP BY`. There, a number in the SQL stands for a column of the result, which a parameter can't.
  - Their types are checked when the statement runs, as strictly as those of literals.
- **Prepared statements:** a statement is parsed once and run many times. `Prepared` doesn't belong to a database, so threads can share one. Names are looked up, and the indexes chosen, each time it runs. So it always fits the definitions of the tables, and the choice goes by the actual values.
- **Reading rows one at a time:** a query doesn't have to hold its whole result in memory. Its snapshot lasts until the last row has been read or the query is dropped. `execute` stays for results that fit.
  - `query` returns an iterator, which has the `Database` to itself until it is dropped. An error ends it, and aborts an open transaction like any other error.
  - A snapshot that is kept for long keeps the logs from being emptied.
- **Getting values out:** conversions between `Value` and Rust's own types, and access to a row's values by column name.
  - Conversions are exact: a number that doesn't fit the type, `NULL` without an `Option`, and a text in place of a number are errors.
  - Names are found in upper or lower case. A name that several columns of the result have is an error.
- **Several statements at once:** a function runs a script, and stops at the first error. With a syntax error anywhere, nothing is run. Scripts have no parameters, and what their queries find is dropped.
- **Transactions as a closure:** a function runs a closure in a transaction, commits it, and runs it again after a `Conflict`, up to a limit. It rolls back if the closure fails or panics.
  - The limit is 100 runs. Whether there was a conflict is known without the closure's error, so that can have any type.
  - The closure can't end the transaction or start another.
- **`RETURNING`:** `INSERT`, `UPDATE` and `DELETE` can give back values of the rows that they changed. Rows are only given out once the statement is done, and committed if it is outside a transaction, because it may be run again until then. Not reading them doesn't undo it.
  - `INSERT` and `UPDATE` give the new values, and `DELETE` the old ones. All of them are held in memory.
- **Stopping:** another thread can interrupt a statement, which then fails with an error of its own.
  - An interrupted statement has changed nothing, and aborts its transaction, like with any other error. This also works while it waits for a row, while an index is built, and during a commit until that is written.
  - A script and a closure in a transaction count as one, which an interruption stops as a whole.
  - Without a running statement, interrupting does nothing. It isn't kept for the next one.
- **`EXPLAIN`:** shows which indexes a statement uses, and where it reads a whole table or sorts. Its text is for people, and can change between versions.
  - It goes before a `SELECT`, `INSERT`, `UPDATE` or `DELETE`, which is checked but not run. The result has one line for each step, and under it, further to the right, where that gets its rows from.
- **Shell:** lists tables and indexes, shows how a table was created, and prints results as a table or as CSV.
  - Its own commands start with a dot, and are on a line of their own between statements: `.tables`, `.indexes`, `.schema [table]`, `.mode csv`, `.mode table`, `.help` and `.quit`. The option `--csv` is the same as `.mode csv`.
  - As CSV, only rows are printed, after a line with the names of the columns. `NULL` is an empty field, and an empty text has quotes. As in PostgreSQL, a `NULL` in a result with only one column is therefore an empty line, which some programs skip. Prompts go to the error output. Values are printed as they are, without escaping control characters, because this is for other programs. These rows don't all have to fit in memory.
  - `Database::tables` gives programs the same list. A statement that creates a table is made from its definition. From milestone 9 on, it also says which key is the primary one.

### Steps

1. Parameters and prepared statements. Done.
2. Rows one at a time, conversions, and interrupting. Done.
3. `RETURNING`, scripts, and transactions as a closure. Done.
4. `EXPLAIN` and the shell. Done.

## Milestone 8

Queries can use several tables.

### SQL

- `[INNER] JOIN`, `LEFT JOIN` and `CROSS JOIN` with `ON` or `USING`, and a list of tables separated by commas. Tables can have other names in a query, and a table can be joined with itself. `t.col` and `t.*` name the columns of one of them. A name that fits several tables is an error.
  - A query can have up to 64 tables.
  - A comma means the same as `CROSS JOIN`, also next to other joins, which go from left to right. A condition can be about all tables before it and the one that it is for.
  - A column in `USING` is there once, and comes first in `*`. It has the value of the left table.
  - `RIGHT`, `FULL` and `NATURAL` joins are not planned. These words are refused after a table, rather than taken for another name of it.
- Subqueries: `(SELECT ...)` as a value, `[NOT] IN (SELECT ...)` and `[NOT] EXISTS (SELECT ...)`, which can use columns of the query around them, and a query in place of a table, which needs a name. One that is used as a value and gives more than one row is an error, and without a row, it is `NULL`.
  - They can be in any expression, also in `UPDATE`, `DELETE`, `INSERT` and `RETURNING`. There they see the rows as they were before the statement.
  - A name stands for a column of the innermost query that has one with it. A query in `FROM` can't use columns of the tables next to it.
  - An aggregate in a subquery that is only about columns of the query around it is refused. In standard SQL, it would belong to that query.
  - Queries can be nested up to 10 levels deep, and fewer if the expressions are deep too.
- `UNION [ALL]`, `INTERSECT` and `EXCEPT`, where `INTERSECT` comes first and the others go from left to right. `INTERSECT ALL` and `EXCEPT ALL` are not planned. The queries need the same number of columns, with the same types. The names are those of the first one. `ORDER BY`, `LIMIT` and `OFFSET` are for all of it, unless they are in parentheses with one of the queries.
- `WITH name [(column, ...)] AS (SELECT ...)`, without recursion, before a query, `INSERT`, `UPDATE` or `DELETE`. It works as if the query were in each place where its name is used, so it runs once for each of them. It can't use columns of the queries around it. A statement can have up to 1,000 queries then.
- Tables and queries in `FROM` can get other names for their columns too, as in `t AS u (a, b)`.
- `INSERT INTO t SELECT ...`. It reads all rows before it inserts any.

### Running joins

- Tables are joined one after the other. If an index fits the condition, its rows are looked up for each row so far. If not, and the condition has an `=`, one side goes into a hash table: the rows so far if they fit in memory, and otherwise the other table. If neither fits, both sides are first split into temporary files by their hash. Anything else compares all pairs.
- A table on the right that is small, with rows of up to about 1 KiB on average that fit in memory, is read once and kept in a hash table, rather than looked up in its index for each row. When the left side is a whole large table that is grouped afterwards, the join is part of what the [threads of the query](#running-queries) do.
- How many rows there are on the left is only a guess beforehand, from the size of the first table. Looking up rows in an index is only begun if that is few, and ends once reading the whole table would have taken less time, which it can tell after 3 rows. The rest is then joined in the other way. So a join through an index takes at most about twice as long as the best way.
- There are still no statistics. The order of the tables goes by guesses: the number of rows of each table, which its tree shows roughly, and which conditions and unique keys there are. The table with the fewest rows of interest comes first, and then always the one that leads to the fewest. A `LEFT JOIN` keeps its place, and tables aren't moved past it.
- Conditions are checked as early as they can be without changing the result, so that fewer rows are joined. For a `LEFT JOIN`, a condition in `WHERE` on the right table is checked after the join, and one in `ON` on the left table never removes a row of it. A condition that can fail, such as one with a division, isn't checked before those that come before it in the statement, except that it may be checked, or a value to look for calculated, although another table has no row to join.
- A condition that compares a column with `NULL` is never true, so nothing is read for it.

### Running subqueries

- The columns that a subquery uses of the queries around it are its parameters. It is planned and run for each row with the values of that row, so it can use indexes for them. What it gives is kept for other rows with the same values, up to the memory of a step. So a subquery without such columns runs once, and only if it is needed.
- The values of an `IN` are kept in a hash table in memory, which has no limit so far.
- If there are up to 1,000 of them, or a single value, an index is used for a subquery without parameters, as if the values were in the statement.
- Conditions with subqueries are checked after those without, if these can't fail.
- A query in place of a table runs as a part of the other query. Its rows aren't stored first, unless a join has to read them several times.
- If such a query only joins tables, has a condition and calculates small expressions, its tables become tables of the query around it. They can then be joined in any order, and a condition on its result can use an index. Queries of `WITH` are treated the same. This isn't done where it could make the query slower: next to other tables, for a query with a condition or calculation that can fail, which includes subqueries, and after the first table, for one with a `LEFT JOIN`. To the right of a `LEFT JOIN`, it is done only for a query that reads one table and calculates nothing. What isn't used of its result isn't calculated, so it can't fail either.

### Steps

1. Names of tables and columns, and joins that compare all pairs. Done. They read as many rows as fit in memory, and then the next table once for all of them.
2. Joins through indexes and hash tables, and the order of tables. Done. With 200,000 rows on each side, a join takes about 0.3 s with a hash table, and looking up 1,000 rows takes 6 ms.
3. Subqueries. Done.
4. `UNION`, `INTERSECT`, `EXCEPT`, `WITH` and `INSERT ... SELECT`. Done. They use the hash tables of `DISTINCT` and of groups, or ones like these, which need little memory.
5. Random queries compared with a simple model, and measurements. Done. The model covers joins, subqueries, `WITH`, combined queries and the changes that use them. 180,000 random queries gave the same results.

Measured on one Linux computer with an NVMe disk, with 200,000 rows in each table. `UNION` of two tables took 0.16 seconds, and `INTERSECT` and `EXCEPT` with two columns 0.23 seconds. Joining a table with the groups of another took 0.36 seconds. 20,000 runs of a subquery that finds rows with an index took 0.17 seconds. Finding a row by its key through a query in `FROM` took less than 0.1 milliseconds.

## Milestone 9

Rows can be large, and there are more types of values. The file also says which key of a table is the primary one. This milestone is done.

### Large rows

The limits, and how large rows are handled, are the same as in PostgreSQL, which calls this TOAST. This part is decided.

- A value of `TEXT` or `BLOB` can be up to 1 GB, which is 2^30 - 1 bytes. A table can have up to 1,600 columns.
- A row can be up to 8,160 bytes, not counting what has been moved out of it. A row that is still larger is refused with an error. There is no other limit for a whole row, so one with many large values can be far larger than 1 GB.
- Nothing happens to a row of up to a quarter of a page. That is about 2,000 bytes in PostgreSQL, and 1,000 here, because pages are half as large. In a larger row, the largest `TEXT` or `BLOB` value is compressed, then the next largest, until the row is small enough. If that isn't enough, the largest values are moved out of the row, one after the other. Texts of less than about 30 bytes are only moved if the row would be too large otherwise. A value that is larger than a quarter of a page even when it is compressed is moved out at once.
- A compressed value is only kept if that saves at least a quarter of its size. The compression is a simple and fast one of the LZ family, written from scratch like everything else. It replaces what has been in the last 64 KiB before by where to find it.
- What is left of a moved value is a reference of 18 bytes or less, with the value's number, its length, its stored length, and whether it is compressed.
- Each table with such values has another tree for them. They are cut into pieces, of which four fit in a page, and the key of a piece is the value's number and the position of the piece. The numbers are never used again in the same table.
- Moved values are only read if a statement needs them. A condition counts as one need: if it uses a large column, the column is read for every row that the condition is checked for. An `UPDATE` that doesn't change a moved value keeps it as it is, and doesn't write it again. One that changes it, and a `DELETE`, remove the old pieces in the same commit.
- If a row is still larger than a quarter of a page, because it has many columns, it is cut into pieces in the same way, up to the 8,160 bytes. PostgreSQL keeps such a row in one page. Here that wouldn't fit, and a tree needs several rows in a page. The limit is the same, and only speed differs.
- Keys of indexes stay limited to 1,000 bytes. The values in them are neither compressed nor moved out.
- A transaction holds its changed rows in memory until it ends, so its large values need that much memory too.

### Types

- `REAL`, a 64-bit floating-point number. `NaN` can't be stored, and a calculation that gives `NaN` or infinity is an error. `-0.0` and `0.0` are the same value. As a text, it has as many digits as it takes to tell it from all others, and always a point or an exponent.
- `DECIMAL(precision, scale)`, an exact number with up to 38 digits, of which `scale` are after the point. `NUMERIC` means the same. Without a scale, it is 0, and without a precision, that is 38. The scale is only a matter of how a value is written: `1.50` and `1.5` are equal, also as a key and in groups. A number with a point, such as `12.50`, is a `DECIMAL`, and one with an exponent, such as `1e3`, a `REAL`.
- Calculations with `DECIMAL` are exact, except that a division and a value with more digits than its column has are rounded, with halves away from zero. A value that then still has too many digits before the point for its column is an error, and so is a result with more than 38 digits. The result of a division has 16 digits, or as many after the point as one of the operands if that is more and they fit, and no further zeros at the end.
- `BLOB`, any bytes, written as `X'00FF'`. `LENGTH`, `SUBSTR` and `||` also work with its bytes. A `CAST` between `BLOB` and `TEXT` keeps the content, which has to be UTF-8 for a `TEXT`.
- `DATE`, and `TIMESTAMP` in UTC with microseconds, written as `DATE '2027-01-01'` and `TIMESTAMP '2027-01-01 12:00:00'`, from the year 1 to 9999. Digits after the sixth are rounded. Time zones aren't supported: programs convert to local time themselves.
- `CURRENT_DATE` and `CURRENT_TIMESTAMP` give the time at which the statement started, which is the same everywhere in it. These two words are reserved, unlike the names of the types.
- `EXTRACT(field FROM time)` gives `YEAR`, `QUARTER`, `MONTH`, `DAY`, `DOW` (the day of the week, from 0 for Sunday), `DOY` (the day of the year), `HOUR` and `MINUTE` as an `INTEGER`, and `SECOND` and `EPOCH` (the seconds since 1970) as a `DECIMAL` with six digits after the point. `TO_TIMESTAMP(seconds)` is the opposite of the last.
- Days can be added to a `DATE` and subtracted, and two dates subtracted from each other, which gives days. There is no type for intervals.
- `CAST(expr AS type)` converts between types. Typing stays strict otherwise, with one exception: an `INTEGER` can be used where a `DECIMAL` is needed, and either of them where a `REAL` is. An `INTEGER` that a `REAL` can't represent exactly is an error. Comparing an `INTEGER` with a `REAL` is always exact, and never an error. A `DECIMAL` that is used as a `REAL` is rounded, also to be compared with one, so `0.1 = 1e-1` is true.
- A `CAST` from any number to an `INTEGER` rounds halves away from zero. One from an `INTEGER` to a `REAL` gives the nearest one. Any type can become a `TEXT`, and a `TEXT` that is written like a value of a type can become that. `INTEGER` and `BOOLEAN` can become each other, where 1 is `TRUE`. A `DATE` as a `TIMESTAMP` is the start of the day.
- An index can also be used for a comparison with a number of another type. That number is rounded to the type of the column, and the comparison changed to one that is true for the same rows.
- `AVG` gives a `DECIMAL` for a `DECIMAL`, and a `REAL` for anything else. `ROUND(number, places)` keeps the type, rounds halves away from zero, and never adds digits. Without `places`, it rounds to a whole number, and if that is negative, to tens, hundreds and so on. A `REAL` is rounded as it is written, so `ROUND(1.005e0, 2)` is `1.01`.
- All types can be in indexes, whose order is that of the values.

### Steps

1. The trees for large values. Done.
2. Compression. Done. It takes about 4 seconds for a gigabyte, and source code gets half as large.
3. `REAL` and `CAST`. Done.
4. `DECIMAL`, `AVG` and `ROUND`. Done.
5. `BLOB`, `DATE` and `TIMESTAMP`. Done.
6. Crash, damage and stress tests with large rows, and measurements. Done. A desktop computer inserts 100 MB in rows of 10 KB in 0.8 seconds, and reads them in 0.1 to 0.2. Reading or changing another column of these 10,000 rows takes 3 and 50 milliseconds.

## Milestone 10

Tables can be changed and dropped, and can fill in values by themselves.

- `DROP TABLE t`, which also drops its indexes and large values, and frees their pages in one commit.
- `ALTER TABLE t RENAME TO name`, `RENAME [COLUMN] a TO b`, `ADD [COLUMN] ...` and `DROP [COLUMN] a`. Adding and dropping a column doesn't rewrite the rows. A dropped column keeps its place, and counts towards the limit of 1,600. Its values go when the row is changed next. Rows from before have the new column's default, as it is calculated when the column is added, so a `NOT NULL` column needs one if the table has rows. A column that needs a different value in each row, because it is a key, unique or numbered automatically, can only be added to a table without rows. Rows that the transaction has deleted itself count too. A column that is part of a key or an index can't be dropped, and neither can the last one. `ALTER INDEX name RENAME TO name` is there too.
- `IF NOT EXISTS` and `IF EXISTS` for creating and dropping.
- `DEFAULT value` for a column, and `DEFAULT` in place of a value in an `INSERT` or `UPDATE`. `INSERT INTO t DEFAULT VALUES` adds a row that only has those. The value is a constant, a call, or anything in parentheses, without columns, queries or parameters. It is calculated for each statement, so `CURRENT_TIMESTAMP` gives the time of the insert, which is the same as elsewhere in the statement. The catalog has the SQL of it. Creating the table calculates it once, to report a mistake then. `DEFAULT` is a reserved word.
- Numbers that are assigned automatically, for one `INTEGER` column of a table: `id INTEGER GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY`, as in standard SQL. The column is `NOT NULL`, and can't have another default. The first is 1, or another one with `(START WITH number)` at the end. With `ALWAYS` in place of `BY DEFAULT`, an `INSERT` or `UPDATE` can't give a number of its own, except for `INSERT INTO t (columns) OVERRIDING SYSTEM VALUE ...`, which is for copying rows. None is used again after a commit, including those that statements gave themselves. Outside a transaction, a statement gets larger ones than all that were committed before. Sessions that insert at the same time don't wait for each other or conflict because of them. They therefore have gaps, and aren't always in the order of the commits. `RETURNING` gives them to the program. The catalog has the last number of each table, which a commit raises. A transaction claims the numbers that it takes, and the largest that it gives itself, so that others take larger ones. If a statement gives a row a number that another transaction has just taken, only a key keeps both out. It takes one at first, and up to 1,024 at once if it needs more.
- Names in double quotes can have any characters, and can be reserved words. They are still case-insensitive, as far as ASCII letters go, so `"Port"` and `port` are the same. `"` in a name is written twice. What the engine gives as SQL has quotes where a name needs them.
- All of this can be part of a transaction, except for what `CREATE INDEX` rules out.
- A transaction that has changed rows of a table can't commit after somebody else has dropped or altered it, and fails with `Conflict`. Nobody waits for it, and if it commits first, its changes are dropped with the table. Older snapshots go on seeing the table as it was.
- Dropping a table waits while somebody is building an index for it. It is a conflict if an index has been created that the transaction doesn't know. The same goes for dropping a column. Rows that somebody else has added before the transaction commits get the default of its new column.
- Tables and indexes have numbers that are never used again, for claims and for transactions that are open meanwhile. Root pages aren't enough for that, because another table can have them after a `DROP TABLE`.

### Steps

1. Numbers for tables, `DROP TABLE`, `IF EXISTS` and `IF NOT EXISTS`. Done.
2. Defaults and quoted names. Done.
3. `ALTER TABLE`. Done.
4. Numbers that are assigned automatically. Done.
5. Interleaved, crash and stress tests with definitions that change. Done.

## Milestone 11

The database can keep more rules by itself.

- `CHECK (expr)` for a column or a table. A row is refused if the condition is false, but not if it is `NULL`. The condition can use all columns of the row, but no queries or parameters. `CURRENT_DATE` is when the row is inserted or changed. Each has a name, which errors say: `CONSTRAINT name CHECK (expr)`, or one that is made up as in PostgreSQL, such as `ships_length_check` if it uses only that column, and `ships_check` otherwise. The catalog has the SQL of it. An `UPDATE` only looks at those whose columns it sets.
- `FOREIGN KEY (col, ...) REFERENCES t (col, ...)`, and `REFERENCES` after a column. The columns referred to have to be a primary key or have a unique index, and the same types, where a `DECIMAL` has the same number of digits after the point. Without them, it is the primary key. A foreign key with a `NULL` isn't checked. It gets a name like a `CHECK`, such as `ships_port_fkey`.
- `ON DELETE` and `ON UPDATE` with `NO ACTION`, which is the default, `RESTRICT`, `CASCADE`, `SET NULL` or `SET DEFAULT`. Changes that these cause are part of the statement, but aren't counted or returned. They go by the rows after the statement's own changes. A row follows the key of the row that it referred to before the statement, also if that changes in several steps, unless the statement says itself what it refers to. As in PostgreSQL, the foreign keys of a table take their turns, and its other rules are checked after each of them. So `SET id = id + 1, parent = parent + 1` does what it says. `RESTRICT` doesn't allow it even if another row gets the key.
- Foreign keys are checked at the end of each statement, like uniqueness.
- If rows referred to are changed or deleted, an index on the columns of the foreign key is used to find those that refer to them. Without one, the statement reads the whole table once.
- Two transactions must not break a foreign key together, one by deleting a row and the other by referring to it. Whoever refers to a row claims its key. Several can do that at once, so claims get a second kind that can be shared. Whoever deletes or changes a key claims it alone. A claim ends with its transaction, so after claiming, both sides also look at the newest committed version: whether the key is still there, and whether any row refers to it. If that differs from the snapshot in a way that breaks the foreign key, the transaction fails with `Conflict`.
- Whoever doesn't know a foreign key yet claims nothing because of it. A transaction can therefore not commit changes of a table to which somebody else's new foreign key refers. A transaction that adds a foreign key also claims the name of the table that it refers to, as `DROP TABLE` and dropping a unique index do. A foreign key has a number like tables and indexes, so that one that was dropped and added again isn't taken for the same.
- A table, unique index or column that a foreign key, a view or a `CHECK` uses can't be dropped before that is. Renaming it changes them too.
- Rules can be added to a table with rows by `ALTER TABLE ... ADD CONSTRAINT`, which checks them, and removed again by `DROP CONSTRAINT`. Only a `CHECK` and a foreign key have such a name. A unique index can be added as a key, and keys that come with a table stay. If anything was committed since the snapshot, the rows are checked again at the commit, which others have to wait for, and it is a conflict if they break the rule. This isn't necessary for a new column whose rules are only about itself, because all rows have the same there.
- `INSERT ... ON CONFLICT DO NOTHING` and `DO UPDATE SET ... [WHERE ...]`, for rows whose key is there already. As in PostgreSQL, `ON CONFLICT (columns)` is about one key, which `DO UPDATE` needs, `excluded` has the values of the row that wasn't inserted, and a statement can't change a row twice. Columns of the table need its name in front, because `excluded` has them too. If somebody else has just added a row with the key, that is a conflict, so the statement is run again and finds it.
- `CREATE VIEW name AS SELECT ...` and `DROP VIEW`. Rows can't be changed through a view. Tables and views share their names, and the columns of a view need different ones. The catalog has the SQL of a view as it was created, with the number of each table that it reads, and the columns that the table had then, with their names. So the view goes on meaning the same, whatever is renamed or added: `SELECT *` doesn't get new columns. What the engine gives as its SQL is adapted to the new names, with aliases for the table and its columns, or a query in place of the table if `*` would stand for new columns. A query in `FROM` that only picks columns of one table therefore doesn't count towards the limits for depth and joins.
- A view takes its place in a query like one from `WITH`, so it uses indexes in the same way. The limits for the depth of queries, and for how many there are and how many tables they join, count what is in the views.
- Whoever creates a view claims the names of the tables and views that it reads until the end of the transaction. Dropping one of them, or a column, is a conflict if somebody has created a view with it that the transaction doesn't know.

### Steps

1. `CHECK`, and `ON CONFLICT`. Done.
2. Claims that can be shared, and foreign keys without actions. Done.
3. Actions, and adding and removing rules. Done.
4. Views. Done.
5. Interleaved, crash and stress tests. Done.

## Milestone 12

The engine can be looked after and relied on, and is released as version 1.0.

- **Backup:** copies a database to a new file while others use it. The copy is one snapshot.
- **Compacting:** writes the database again without free and half-empty pages, while nobody else has it open.
- **Checking:** goes through the whole file, and reports damage, lost pages, and indexes that don't agree with their tables. An index can be built again.
- **Dump:** writes a database as SQL, and as much as can be read of a damaged one.
- **Settings:** the size of the page cache, the size at which a log is copied, how much memory a statement uses before it needs temporary files, and opening a database only for reading.
- **Speed:** a set of repeatable measurements. Building an index sorts the rows first, because adding them in random order is the slowest part of it now. Dropping an index or a table no longer holds all of its pages in memory.
- **Documentation:** a guide, all of the SQL, and the file format, with examples that are run as tests.
- **Promises:** from 1.0 on, every later version can open the files, and the public API follows semantic versioning.
- **Release:** published on crates.io as `tradewinddb`, for the current stable version of Rust, with the shell as ready-made programs for the three platforms.

### Checking

- `Database::check` goes through a whole database as it is in one snapshot, and returns a list of problems, each with a message, and the table and the index that it is about. An empty list means that nothing is damaged. Pages that are neither in use nor free are in it too, but marked as harmless. Others can go on using the database meanwhile. It isn't allowed in a transaction. In the shell, it is `.check`.
- It reads every page from the disk again, not from memory, and goes on after it has found damage: a page that is damaged or can't be read only keeps it from looking at what that page leads to. At most 100 problems are described.
- Of each tree, it checks the kinds of pages, the order of the keys, the links between leaves, and that no page is used twice. Of each row, it checks that it can be decoded with its large values, that the values have the types of their columns, and `NOT NULL`. It then compares large values and the entries of indexes with the rows, and reports pages that are neither in use nor free. `CHECK` and foreign keys aren't checked.
- To compare an index with its table, it adds up a hash of each entry on both sides, so that it needs no memory for them, and reads both in the order in which they are stored. Only if the sums differ does it look up each row to count what is missing.
- If the catalog is damaged, the database can't be opened, and the error says so.
- `REINDEX INDEX name` and `REINDEX TABLE name` build an index again, or all those of a table with the ones of its keys, one after the other. If one can't be built, it goes on with the rest before it fails. Like `CREATE INDEX`, this isn't allowed in a transaction, and others can go on. The new index is built beside the old one, which stays in use, and takes its place in the last commit. If that session is killed, the old index stays, and the unfinished one is removed like any other. If two rows turn out to have the same key in a unique index, because it was damaged, `REINDEX` fails with `Constraint`, and the old index stays.
- While it is built, the new index has a name with upper-case letters, `REINDEX` and the number of the old one, which no statement can have. The number of an index stays the same when it is built again, and its root page changes.
- A damaged index or table can be dropped. Its pages are only freed if nothing is wrong with its whole tree, because otherwise some could belong to another one. If not, they are lost, which does no harm, until the database is compacted.

Measured with a million rows and two indexes in a file of 145 MB: checking took 0.8 seconds.

### Backup and compacting

- `Database::back_up` copies the database to a new file as it is in one snapshot, while others go on using it. In the shell, it is `.backup file`. The copy has all pages, also the free ones, and the checksum of each page is checked when it is read, so a damaged page makes the backup fail rather than go into the copy. Everything that has been committed is in the file itself, so the copy needs no logs.
- It fails if there is a file with the name already, or a log that would belong to it. If it fails later, it removes the file. On Unix, the copy gets the same owner, group and permissions as the database, and is private if it can't get the same group, like a log. It has an id of its own, so that logs of one can't be taken for those of the other.
- `Database::compact`, or `.compact` in the shell, writes the database again without free pages, and with full pages in the order of the keys, so that the file gets as small as it can be. If anybody else has the database open, it fails with the error `InUse`. While it works, others wait to open it.
- The new file is written in the lock folder and synced, and then takes the place of the old one in one step by renaming it. If that is interrupted at any point, there is either the old database or the new one, whole. What is left of an unfinished one is removed by the next to open the database. It needs as much free disk space as the new file.
- On Unix, the new file must be able to have the same owner, group and permissions as the old one, or compacting fails and changes nothing. Access control lists are neither copied nor noticed, because the standard library knows nothing of them.
- A session that waits for its turn to open the database opens the main file again once it has it, because it may have been replaced meanwhile.
- If the files can't be read again after that, the session fails until it is closed, and gives up the lock folder at once, so that others don't go on with what was known about the old file.
- Neither is allowed in a transaction. A database that is damaged isn't compacted, and stays as it was.

Measured with the same million rows: a backup took 0.2 seconds. After three quarters of the rows had been deleted, compacting took 0.2 seconds, and the file went from 145 MB to 25 MB.

### Dump

- `Database::dump` writes the statements that make the same database again, as it is in one snapshot, while others go on using it. In the shell, it is `.dump`, and its output is a script for the shell. Like the others, it isn't allowed in a transaction.
- First come the tables with their rows, then the indexes, because building them afterwards is faster, then the views, and the foreign keys, because tables can refer to each other. At last come `CHECK`s that depend on the current time, because rows that met them when they were inserted may not meet them any more. Then only these can't be added. All values come back exactly as they were. An `INSERT` has up to 1,000 rows, and is a commit of its own, so that running the script doesn't need memory for everything. A script that fails therefore leaves a part of the database.
- Numbers that are assigned automatically go on where they were, so none is given again. For that, the dump uses `GENERATED ... AS IDENTITY (START WITH number)`, which is standard SQL, and can be used in any statement that adds such a column. The number has to be at least 1, which is also the default, and can be one too large for an `INTEGER` if none are left. If a transaction drops such a column and adds another to the same table, the numbers also go on after those of the old one.
- Of a damaged database, it writes all rows that can be read, and returns the problems, in the same form as `Database::check`. They are also at the end of the script as comments, and the shell fails. A row of which a large value is damaged is left out as a whole. If a page that leads to others is damaged, these are found through the links between leaves, except for what comes before the first leaf that can be found. If that is the root page of a table with more than one page, its rows are lost. Foreign keys may not fit what is left, which is another reason for them to come late.
- Not every row can be inserted again: with the defaults of hundreds of columns that were added later, which aren't stored in older rows, a row can be larger than the most allowed. Its `INSERT` then fails.

Measured with 250,000 rows of three columns and two indexes: writing 13 MB of SQL took 0.1 seconds, and running it 4.7 seconds.

### Settings

- `Options` opens a database with other settings than `Database::open`: `Options::new().cache_size(bytes).open(path)`. They are only for that session, and not saved in the file. Any size is accepted, also 0.
- `cache_size` is how much of the file is kept in memory once it has been read, 16 MiB by default. `log_size` is how large a log gets before it is copied to the file, 4 MiB. Each session goes by its own after its commits. `statement_memory` is how much a step of a query uses before it needs a temporary file, 16 MiB.
- `threads` is how many threads a statement may use at once: the number of processor cores unless it is set, and never more than 8. With 1, statements only use the thread that calls them.
- `wait_for_disk(false)` makes commits not wait until the disk has them: nothing is synced. It is off unless asked for. A crash of the program still loses nothing, but a power failure or a crash of the operating system can lose the last commits and damage the database, because nothing reaches the disk in a certain order any more. It is meant for data that can be made again. Every session of a database should have the same setting, because one that doesn't wait tells the others that its commits are safe. The log file isn't grown ahead of its use then. A commit then counts as synced as soon as it is written, and sessions don't take turns to sync.
- `read_only` makes everything that would change the database fail with the error `ReadOnly`, or abort the transaction that it is in. The shell has `--read-only` for it. The database has to exist. The session still takes part in everything that sessions do together: it can recover the database, copy a log, and remove the files at the end.
- If the program can't write to the file or its directory, which also is the case on a read-only file system or a full disk, `read_only` still works, in another way: there is no lock folder, and the session keeps the main file locked. Any number of these sessions can have the database open, but whoever wants to write gets the error `Locked` meanwhile. Others who open it with `read_only` then do it in this way too, even if they could write. Nothing is changed. What would be in temporary files is in memory.
- This needs a database that was closed properly. If there is a log or a lock folder, somebody may be writing, or the logs have to be recovered first, so opening it fails and says why.

### Speed

- `cargo bench` runs a set of measurements that is the same each time, and prints how long each took. `cargo bench -- 1000000 index` uses a million rows, and prints only those with `index` in their names. It isn't part of the continuous integration, because the times depend on the computer.
- A program in `compare/`, also written in Rust, runs the same work in TradewindDB, SQLite and PostgreSQL, and prints the times side by side. It must not be part of the continuous integration. All three sync each commit and have the same limits for memory, and the program fails if their results differ. A PostgreSQL server that is already running keeps its settings. If it has `fsync` or `synchronous_commit` off, the other two don't wait for the disk either, and the program says so. It starts a PostgreSQL server of its own, or uses one that is running. If that one doesn't have the database, it asks whether to create it, with yes as the default, or fails if it doesn't run in a terminal. [Its README](compare/README.md) says how it measures.
- [Building an index](#building-an-index) sorts the rows first. Dropping a table or an index changes only the root pages of its trees, so it needs little memory, however large they are.
- Work after version 1.0 had the aim of being at least 25% faster than PostgreSQL in 90% of the measurements of `compare/`. It reached 12 of 17, from 6. What it changed: pages are shared between the cache and whoever reads them rather than copied; a cursor keeps its leaf; rows are decoded into memory that is used again; [threads, faster hashing and sorting](#running-queries); [joins](#running-joins) with a small table; [index builds in one commit](#building-an-index); and a commit writes its frames together, as a checkpoint does with pages that follow each other, which it takes from memory if it has them. The 5 that were left are single commits, which took about 35 system calls each for the state, the claims and the locks that sessions share through files, and changing or deleting a tenth of the table at once, where every page of the table and of an index goes to the log and then to the main file.
- A second round changed how a single statement commits: it [writes no claims](#lock-folder) and reads the state once, a commit goes through each page once for both of its checksums, a session keeps the pages that it read while catching up with others, and an `UPDATE` leaves alone the indexes whose columns it doesn't change. A single commit takes about 12 system calls. With the files on an unencrypted disk, as the PostgreSQL server's are, 14 of 17 reach the aim: inserting a row and committing took 22 µs against 42, and changing one 57 against 77. In an encrypted home directory it is still 12, although these took 50 µs instead of 86, and 124 instead of 171, because every write there costs several times as much. The 3 that are left write whole pages to the log: 4 sessions that insert and commit at the same time each read and check the pages that the others wrote, and changing or deleting a tenth of the table writes nearly every page of it.
- A third round made the log hold [what a commit changed in a page](#write-ahead-log) rather than the page, and [left room in the pages of a new index](#building-an-index). A small commit writes about 100 bytes instead of 4 to 12 KiB, and other sessions read as little to catch up. In the encrypted home directory, 14 of 17 now reach the aim, and the numbers there are: inserting a row and committing 35 µs against PostgreSQL's 51, changing one 58 against 79, and 4 sessions that insert at once 58 against 26, which was 2 to 4 times as far off before. On an unencrypted disk these are 14 against 49, 36 against 92 and 39 against 25. The 3 that are left have [open questions](#open-questions): the 4 sessions, which take turns where PostgreSQL's processes work at the same time, and changing or deleting a tenth of the table, which take 7 to 11 µs a row against 7.5 and 1.2, nearly all of it outside the log. Sorting all rows is at the edge of the aim, and is on either side of it from one run to the next.
- A fourth round made a commit that changes many rows [go through each page once](#durability-and-access), and write to the log [which cells it took out of a page](#write-ahead-log) rather than the page. Changing a tenth of the table takes 3.5 µs a row against PostgreSQL's 6.6 on an unencrypted disk, and 4.1 against 7.1 in the encrypted home directory, where it was 7.1 and 8.7. Deleting a tenth takes 3.5 and 3.9 µs against 1.1, where it was 8.0 and 11. With that, 15 of 17 reach the aim on the unencrypted disk, and 14 or 15 in the home directory, where building an index with two columns is at the edge of it. Deleting is still slower because PostgreSQL only marks the rows, and leaves their index entries: what is left of the time here is reading the rows, working out their entries in 3 indexes and claiming them, each a small part.
- The page cache keeps the pages that were used last, and only forgets those that haven't been used for the longest time, in two parts. It used to forget all when it was full.

Measured with a million rows on the same computer: building a unique index on random numbers took 3 seconds instead of 22. Meanwhile, the commits of another session took 2 milliseconds, and 0.25 seconds at most. Dropping the index took 0.1 seconds.

### Documentation

- [docs/guide.md](docs/guide.md) is the guide to the library and the shell, [docs/sql.md](docs/sql.md) describes all of the SQL, and [docs/format.md](docs/format.md) the format of the file and of the logs. The README only says what TradewindDB is, and leads to them.
- The examples are run as tests. Those in Rust are in a test that runs them all as one program, and fails if the guide or the README has one that isn't in it. Those in SQL are run in the shell, whose output has to be what the document says.
- A test has a reader of files that shares nothing with the engine, and only follows the document about the format. It compares a new file, and one of version 1 that was saved, with what the engine says. The saved file has to stay as it is. Each later version of the format gets another.
- Every public item has documentation, and the compiler warns if one doesn't.

### Promises

From version 1.0 on, and as the guide says:

- Every later version can open the databases of earlier ones, also those left behind with logs.
- The Rust API and the SQL follow semantic versioning.
- The texts of errors and of `EXPLAIN`, the order of rows without `ORDER BY`, the names of expressions without `AS`, and what is in the files beside the database can change at any time.

So that more can be added without breaking programs, `Error`, `QueryResult`, `DataType` and `Value` are marked as not exhaustive: a `match` needs an arm for what it doesn't know. The results of changing definitions are called `TableCreated`, `TableAltered` and `TableDropped`, like those for indexes and views. They used to be `Created`, `Altered` and `Dropped`. A `Database` and what it gives out can be moved to another thread.

### Release

- The crate is published as `tradewinddb`, and has the library, the shell, the documentation and the measurements, but not the tests. It needs the version of Rust that was current at its release. The continuous integration builds the documentation and the package each time.
- A tag such as `v1.0.0` builds the shell for Linux on x86-64 and ARM, macOS on both of its processors, and Windows on x86-64, tries each, and puts them into a draft of a release on GitHub, with checksums and the part of [CHANGELOG.md](CHANGELOG.md) about that version. On Linux, the program needs nothing else of the system. The programs aren't signed.
- To release a version: change it in `Cargo.toml`, `Cargo.lock` and `CHANGELOG.md` in a pull request, and merge that. Then push the tag, publish the draft, and run `cargo publish`. These last steps are always a person's decision, because a version on crates.io can't be taken back.

### Steps

1. Checking, and building indexes again. Done.
2. Backup and compacting. Done.
3. Dump. Done.
4. Settings. Done.
5. Speed. Done.
6. Documentation, and a review of the whole public API. Done.
7. Release. Prepared. What is left is to push the tag `v1.0.0`, publish the draft, and run `cargo publish`.

## After version 1.0

These aren't planned in detail, and may never come: a server, recursive `WITH`, window functions, triggers, text search, JSON, time zones, a stronger level of isolation, statistics for choosing indexes, encryption, and choosing for each column whether its values are compressed or moved out, as PostgreSQL's `SET STORAGE` does.

## Storage format

- By convention, the name of a database file ends in `.tradewind`. This isn't enforced.
- A database is one file of 4,096-byte pages, with up to two more files for the write-ahead logs while it is in use. Integers are little-endian.
- Page 0 is the header: magic bytes, format version, page size, page count, the root page of the catalog, a random id that every checkpoint changes, a checksum, the first free page, and a counter that changes with every table definition. A file with the wrong magic, version or page size is refused.
- The format version is 1. Files of any other version are refused, and left as they are.
- Every page has a CRC-32C checksum of its number and contents, which is checked whenever the page is read from disk. It is in the last 4 bytes, except in page 0, where it follows the header so that both are in one disk sector.
- Every table is a B+tree, and so is every index. Leaf pages hold keys with their rows or values, and link to the next leaf. Interior pages hold keys and child page numbers.
- A table's rows are keyed by hidden, increasing 64-bit ids.
- A tree's root page never moves. An index that is built again gets a new tree.
- A page that becomes empty is taken out of its tree, except for the root, and put on the list of free pages. New pages are taken from that list first. A tree that is dropped goes there as a whole: only its root page is changed, which then has the numbers of its children. They are taken one after the other, and one that has children itself is then put on the list in the same way. Pages that are only partly empty aren't merged. The file only gets shorter when the database is [compacted](#backup-and-compacting).
- The catalog, which holds the definitions of tables and indexes, is itself a B+tree. Each table and index has a number, and the row with the key 0 has the last one that was given. If something has a larger number, the database is damaged. An index refers to its table by the table's number, and to its columns by their positions. The entry of a table has the root page of its tree for large values, if it has one, and that of a key says whether it is the primary one. That of a column has the SQL of its default, if there is one, and what it has in rows from before it was added, which are shorter. Both together can take up about 950 bytes with the name. The `CHECK`s of a table follow its columns, and can have any length. A dropped column has an empty name.
- An encoded row takes up to 1,000 bytes in the tree of its table. Large values of a longer one are compressed, or moved to the table's tree for them, and a row that is still longer is moved there as a whole, as described under [Large rows](#large-rows). That tree is made by the first commit that needs it.
- The tree for large values holds pieces of up to 1,000 bytes, with the value's number and the piece's position as the key. It also has the next number, under the number 0. A transaction only gives its values their final numbers when it commits, so sessions don't have to agree on them before that.
- A damaged file never causes a panic. Damage produces an error when the page it is in is read. A scan also checks that the leaf links agree with the interior pages.

## Write-ahead log

- There are two logs, used in turn, so that commits can go on while one is waiting to be copied to the main file. They are files named after the database file with `-log` and `-log2` added, such as `ports.tradewind-log` and `ports.tradewind-log2`. They are beside the real file when the database is opened through a symbolic link. Each is created by the first commit that needs it, so the directory has to be writable, and on Unix readable, because it has to be synced. On Unix, a log gets the same owner, group and permissions as the database. If it can't get the same group, only its owner can use it. Its owner can always read and write it, even if the database has been made read-only since it was opened, because other sessions may have to open the log after that.
- A log starts with a header: magic bytes, format version, page size, the id of the main file that it builds on, a random generation number, the number of the last commit before it and a checksum. Copying the log makes its generation number the main file's new id. A log that follows one that hasn't been copied yet builds on that one's generation number. The header is synced before any frame is written.
- The log format's version is 3. Version 1 only had whole pages, and version 2 couldn't say that a cell was taken out of a page. Their logs are still recovered, and get the new number before they are added to. A version of the engine refuses a log of a later version than it knows.
- Frames follow, one for each page that a commit writes: the page number, flags, the commit's number, the log's generation, the last commit that was known to be synced, a checksum, and then either the page or only what the commit changed in it. The flags say whether it is the commit's last frame, whether it has changes, and how long they are. Commits are numbered from one log to the next.
- The changes to a page are steps that turn the version before the commit into the one after it: bytes to put somewhere, zeros to put somewhere, bytes to move within the page, or a cell to take out of a page of a tree. They leave out the page's checksum. A session keeps the pages as they were when its transaction first changed them, up to 4,096, which takes as much memory again as the changed pages, and compares. It doesn't compare a page that it only took cells out of, which is what a `DELETE` of many rows does to most of its pages: it remembers which cells they were, and each takes 4 bytes. A frame has changes if they take up to 1,024 bytes, which a changed row or two do, and otherwise the page. After 48 frames in a row with changes to a page, the next has the page, so that reading it doesn't take ever longer.
- Changes can build on a page in the same log, in the other one, or in the main file. Reading a page takes the newest whole version and the changes after it. A session that catches up with the commits of others makes their changes to the pages that it has in memory, and doesn't read those pages again.
- So that the main file is never needed for a page while a checkpoint writes it there, a log never depends on what a checkpoint of the other one writes. Before commits go to the other log, each page that the current one only has changes to is written to the other as a whole, in one commit that changes nothing, and is synced. Others learn of this commit and of the change of logs together, so every snapshot that belongs to the new log has these pages. A checkpoint leaves out the pages that its log only has changes to: the next log has them. A page that a power failure leaves half written in the main file is therefore always in a log as a whole.
- Nobody can commit during that, so a log only has changes, without the page, to as many pages as fit in four times [its size](#settings), or to 4 if that is more. Writing them takes about as long as a commit that changes as many pages did before. The next page is written as a whole the first time, and its changes after that.
- If that change of logs fails or is interrupted, what it wrote to the other log is removed before the next commit.
- The file grows ahead of its use, filled with zeros, because syncing is about twice as fast when a file's length hasn't changed. The zeros only go after the commit that is being written, not where its own frames go. The frames of a commit are written up to 64 at a time.
- A commit appends its changed pages to the log, and is done once the log has been synced. Commits that were written before a sync starts share it. Nobody waits in the hope that more will come. The first commit after opening also syncs the main file and the directory, in case the last program was killed before it did.
- If a commit can't be written, because the disk is full for example, the log is cut back to where it was and synced. The commit's changes are undone and the database stays usable. If cutting it back fails, the next commit does it. If a sync fails, the database has to be reopened.
- When a log passes 4 MiB, or what the [settings](#settings) say, commits go to the other one. The pages that the log was started with from the one before don't count, or a log with many of them would be full at once. A checkpoint then copies the newest version of each page in the first to the main file, syncs it, and empties that log. Pages that follow each other are written together, up to 64 at a time. This also happens to both logs when a database is opened, and when it is closed, which also removes them. If a checkpoint fails, the log is kept and the next commit tries again.

## Lock folder

- While a database is open, there is a folder named after the database file with `-lock` added, such as `ports.tradewind-lock`. It has the files that sessions lock, and one in which they tell each other the state of the database: how far each log goes, which log commits go to, how much of it has been synced, and the newest header. The last session to close the database removes it. Nothing in it has to survive, and what a killed program leaves is replaced.
- The file with the state starts with a version number, which is 3 and changes with anything that sessions have to agree on: the files in the folder, the use of the locks, the formats of the logs and the database, and what a commit has to keep up to date. A session that finds another number while somebody has the database open fails with the error `Locked`, and touches nothing. What another version left when it was killed is replaced like anything else.
- The state is written to two places in turn, and read without a lock. If either place is incomplete, the other may be outdated, because there can have been two changes during the read. The state is then read again, and if that doesn't help, with the lock for commits. Otherwise a session could miss commits that were there before it began to read, even its own.
- Something else with the name of the folder, or a file in it that isn't the engine's, is refused and left alone. So are symbolic links.
- The directory of the database has to be writable, unless it is [opened only for reading](#settings), and the disk needs a little free space. On Unix, the folder is as accessible as the database.
- Opening and closing take turns. The first session to open a database recovers it, and the last to close it does the final checkpoint.
- Writing commits takes turns too. A session marks the log as busy before it writes to it, and tells the others about the commit once it is written. If the next session to commit finds the log busy, the one before was killed, and its unfinished commit is removed.
- After writing its commit, a session takes a separate lock for syncing. Whoever gets it syncs all that has been written by then, while others write more. Most of those who wait for the lock then find that their commits have been synced.
- Snapshots only have commits that have been synced, so nobody sees what a power failure could still undo. Commits build on all that has been written. A single statement that [writes no claims](#lock-folder) sees what has been written, but tells nothing of it until it is synced.
- A sync is announced before it starts. If the next session to sync finds one that never ended, the session that did it was killed or had an error that it couldn't report. The commits that may be missing are then written again first, because the system may take them for written after a failed sync. If it has dropped them instead, all sessions have to close the database.
- All commits in a log are synced before commits go to the other one.
- A snapshot holds a shared lock that belongs to the log that commits go to at the time. A log can be copied to the main file once nobody holds its lock. Commits go on during that.
- A log that has been copied is emptied before commits go to it again, and before the other log can be copied.
- A session that changes rows, or needs a temporary file, gets a number, and two files: one that it keeps locked, and one with its transaction's claims, which are the rows that it has changed. Rows are claimed before they are changed, and stay claimed until the transaction has ended and others can see what it committed. If the lock is free, the session was closed or killed, and its claims don't count. Whoever opens the database next then removes its temporary file, which has the same number.
- A statement that changes several rows claims those that are free at once, and waits for the rest. If it is run again because of a conflict, it keeps its claims, so that small changes can't hold up a large one for ever.
- A transaction that has to wait says for which others. Each time that it looks, it follows these entries, and gives up if they lead back to itself. The session then claims nothing for a tenth of a second, so that the others can go on. It looks again whether the rows are free after 1 millisecond, and then at growing intervals of up to 50.
- Once a transaction has claimed a row, it compares it with the newest version, and fails if that is different from what its snapshot has. New tables, and indexes that are created or dropped, claim their names in the same way, and a value in a unique index is claimed under the index's number. Both are claimed by a 64-bit hash, so two that share one may wait for each other for no reason. The newest version includes commits that haven't been synced, because a session may have been killed before it did that. They are synced before the transaction fails, so that it can be run again.
- A statement that is a transaction of its own and changes rows first tries to do without writing claims, which take most of the time of a small change when several sessions are open. It takes the lock for commits before its snapshot, and keeps it until its commit is written. So it sees the newest version of everything, nobody can change a row meanwhile, and it can't conflict. It remembers what it would have claimed. Before it writes the commit, and while it holds the lock for claims, it reads what open transactions have claimed. If one of them has any of it, the statement changes nothing, gives up the locks, and runs again in the ordinary way, in which it waits. It does the same if it failed or found nothing to change while a transaction has such a claim, because that transaction may be about to change what it found. Whoever claims one of the rows later gets the lock for claims after the commit can be seen, and finds it when it compares the row with the newest version. Numbers that are assigned automatically are still claimed in writing.
- Such a statement may look at 128 pages. One that needs more also runs again in the ordinary way, so that a large statement doesn't keep others from committing while it reads. For the same reason, a statement with a query in it (a subquery, or `INSERT` from a `SELECT`) only runs in the ordinary way, because a query can take long without reading many pages, and so does a statement whose session first has to read the definitions again.
- Such a statement sees commits that haven't been synced, and what it changes is synced together with them. If it failed or found nothing to change while it saw such a commit, it also runs again in the ordinary way, so that its result only tells of what has been synced.
- A session keeps the claims files of the 4 other sessions with the lowest numbers open, and opens those of the rest each time that it reads them, so that a program with many sessions doesn't have too many files open.
- If a sync fails, all sessions have to close the database before it can be used again.

## Recovery

- Opening a database applies every complete commit in its logs, in order. Unfinished ones are dropped. Both logs are checked before any file is changed.
- Frames differ in length, so the first that isn't valid ends the log: nothing says where the next would start. What follows is still searched byte by byte for valid frames, only for what they say was synced.
- A log of version 1 with anything that only version 2 has is damaged.
- Several commits at the end of the log can be unfinished, because they may have been waiting for the same sync. The first that isn't complete is dropped, and so are all after it, which nobody was told had been saved. If a commit is missing that a later frame says was synced, or that came before the start of the other log, the log is damaged, and opening the database fails rather than losing commits silently. Damage to the last commits, after which no frame says that they were synced, can't be told from unfinished ones.
- A log without a valid header has to be blank. Anything else is damaged, or another program's file, and is refused and left alone.
- What the log holds is written again and synced before it is copied to the main file, because the last program may have been killed before its sync, or the sync may have failed.
- A log with commits that build on anything but this version of the main file is refused. It may be from another database, or from after a backup that has been restored. So is one beside a new, empty database, which would have been left behind by a deleted one.

## Durability and access

- A statement's changes stay in memory until it succeeds, and then go to the log. A statement that fails changes nothing, with one exception. If the last sync of a commit fails, nobody can tell whether the commit is on the disk. This has an error of its own, `Uncertain`, and reopening the database settles it.
- A commit makes its changes one page after the other: the rows of a table in the order of their ids, and the entries of each index in the order of their keys, the old ones of all rows before any new one. Entries that are in the same leaf are found without going down from the root again, and those that go are taken out of it together. A row or entry that is as long as before is written over, so that nothing else in its page moves.
- When a statement returns success, its changes survive a crash or a power failure, as far as the operating system and the drive honor a sync. This doesn't hold for a database that is opened with [`wait_for_disk(false)`](#settings). After a crash, each commit is there completely or not at all.
- This relies on the drive writing each 512-byte sector completely or not at all.
- A new database is written straight to the main file, with the header last.
- On Unix, a database file with more than one hard link is refused, because each name would have a log of its own.
- Any number of sessions can have a file open. The first session to open a database that it can write fails with the error `Locked` if somebody who can't write to it has it open, because they keep the file itself locked. `Locked` is also the error if a version that shares files in another way has the database open.

## Open questions

- Whether sessions of the same program should share the pages of their commits in memory, and how else several sessions that commit at once could take less time. They take turns with one lock, and each first reads what the others wrote. That is the only work that PostgreSQL does in several processes at once, and [the measurement that it still wins](#speed).
- Whether a `DELETE` should only mark rows, and leave their index entries to be removed later, as PostgreSQL does. Nothing less brings deleting many rows at once to the aim of [being faster than PostgreSQL](#speed). Every reader would have to skip marked rows, and something would have to remove them.
- Whether the comparison should put its files on the same kind of disk as the PostgreSQL server that it is given. A server in a container usually isn't on an encrypted home directory, where every write costs several times as much.

## Change log

| Date | Change |
| --- | --- |
| 2026-12-31 | First version: overview, components and open questions. |
| 2027-01-01 | Decided: library first with a shell, no third-party crates, B+tree page storage. Added milestone 1, storage format, and durability and access. |
| 2027-01-01 | Specified how the shell handles unfinished statements, closed output, control characters and options. Running out of space no longer damages existing data. |
| 2027-01-01 | Added platforms: tested on Linux, macOS and Windows for every pull request. |
| 2027-01-01 | Every page has a checksum. |
| 2027-01-01 | Added the write-ahead log and recovery, which close the gap in which a crash could corrupt a database. |
| 2027-01-01 | Added transactions. An error aborts the whole transaction. |
| 2027-01-01 | Decided the direction for concurrency: many readers and writers, in separate programs too, that conflict only on the same row. |
| 2027-01-01 | Database names end in `.tradewind` by convention, and the write-ahead log's name is the database's with `-log` added. A file with that name that isn't a log is left alone. |
| 2027-01-01 | Planned milestones 3 and 4. Concurrent transactions get snapshots, wait for each other's rows, and coordinate through files and file locks. |
| 2027-01-01 | Pages that become empty are used again. |
| 2027-01-01 | Added `UPDATE` and `DELETE`. |
| 2027-01-01 | Designed milestone 4: transactions hold rows, two logs, and a folder of lock files. Waiting for a row is limited to 10 seconds, each thread opens the database for itself, and single statements that conflict are run again. |
| 2027-01-01 | Two logs, used in turn. |
| 2027-01-01 | Added the lock folder, through which sessions coordinate. Opening a database now needs a writable directory. |
| 2027-01-01 | Something else in place of the lock folder or its files is refused and left alone. Opening a database needs a little free disk space. |
| 2027-01-01 | A database can be opened more than once. Transactions claim the rows that they change in files in the lock folder, wait for each other, and fail with `Conflict` or `Timeout`. |
| 2027-01-01 | Commits from several sessions share a sync. Snapshots only have commits that have been synced. |
| 2027-01-01 | Added stress tests with real programs, which also run for a minute on every platform. Milestone 4 is done. |
| 2027-01-01 | The tests of each platform run in four parts at the same time. |
| 2027-01-01 | Planned milestone 5: primary keys and indexes, which can have several columns. A primary key is an index of its own, and `CREATE INDEX` doesn't hold up other commits. |
| 2027-01-01 | The catalog has entries for indexes. The lock folder has a version number, and sessions of versions that differ in it can't have a database open at the same time. |
| 2027-01-01 | Added `PRIMARY KEY` and `UNIQUE` in `CREATE TABLE`. Transactions that use the same key wait for each other. |
| 2027-01-01 | `SELECT`, `UPDATE` and `DELETE` find rows through the indexes of keys. |
| 2027-01-01 | Added `CREATE INDEX` and `DROP INDEX`. Any session that opens the database removes abandoned builds, not only one that has it to itself. |
| 2027-01-01 | Added crash, damage and stress tests with indexes. Milestone 5 is done. |
| 2027-01-01 | Drafted milestones 6 to 12, which lead to version 1.0: queries on one table, the library's API, joins, large rows and types, changing tables, rules, and upkeep and release. |
| 2027-01-01 | Decided that the largest row, and the handling of large rows, are the same as in PostgreSQL. |
| 2027-01-01 | Settled the open questions: temporary files for large sorts, exact decimal numbers in milestone 9, UTC only, `GENERATED ... AS IDENTITY`, no stronger isolation before 1.0, and the release as `tradewinddb` for the current stable Rust. |
| 2027-01-01 | Confirmed milestones 6 to 12. |
| 2027-01-01 | Added arithmetic, functions, `CASE`, `IN`, `BETWEEN`, `LIKE`, names for result columns, and `SELECT` without a table. |
| 2027-01-01 | Added `ORDER BY`, `LIMIT`, `OFFSET` and `DISTINCT`. |
| 2027-01-01 | Added aggregates, `GROUP BY` and `HAVING`. `GROUP BY` can use names and numbers of result columns. |
| 2027-01-01 | Sorting, grouping and `DISTINCT` use temporary files for what doesn't fit in 16 MiB. What doesn't fit in a hash table is divided by its hash, rather than sorted. |
| 2027-01-01 | Indexes help with `IN`, `IS NULL`, `OR`, `MIN`, `MAX`, and with `ORDER BY` if there is a `LIMIT`. Without one, rows are always sorted, which is faster. |
| 2027-01-01 | Milestone 6 is done. |
| 2027-01-01 | Added parameters and prepared statements. Names and indexes are looked up at each run, so nothing has to be prepared again when tables change. |
| 2027-01-01 | Rows can be read one at a time and converted to Rust types, and other threads can interrupt statements. |
| 2027-01-01 | Added `RETURNING`, scripts, and transactions as a closure, which are run again after a conflict. |
| 2027-01-01 | Added `EXPLAIN`, a list of the tables, and commands and CSV in the shell. Milestone 7 is done. |
| 2027-01-01 | Added joins, which compare all pairs so far, and names of tables and columns. |
| 2027-01-01 | Joins use indexes and hash tables, and tables are joined in the order that seems best. |
| 2027-01-01 | Added subqueries, as values, in `IN` and `EXISTS`, and in place of a table. |
| 2027-01-01 | Added `UNION`, `INTERSECT`, `EXCEPT`, `WITH` and `INSERT ... SELECT`. |
| 2027-01-01 | Plain queries in `FROM` become a part of the query around them. Milestone 8 is done. |
| 2027-01-01 | Texts can have up to 1 GB, rows 8,160 bytes without their large values, and tables 1,600 columns. |
| 2027-01-01 | Large values are compressed. |
| 2027-01-01 | Random queries are compared with SQLite for every pull request, by a Python script that needs no crate. |
| 2027-01-01 | Added `REAL` and `CAST`. Numbers of different types can be compared and calculated with. |
| 2027-01-01 | Added `DECIMAL`, `AVG` and `ROUND`. A number with a point is a `DECIMAL`. |
| 2027-01-01 | Added `BLOB`, `DATE` and `TIMESTAMP`, with the current time, `EXTRACT` and calculations with days. |
| 2027-01-01 | Added crash, damage and stress tests with large values. Milestone 9 is done. |
| 2027-01-01 | Added `DROP TABLE`, `IF EXISTS` and `IF NOT EXISTS`, and numbers for tables and indexes. |
| 2027-01-01 | Added `DEFAULT`, and names in double quotes. |
| 2027-01-01 | Added `ALTER TABLE` and `ALTER INDEX`. |
| 2027-01-01 | Added `GENERATED ... AS IDENTITY`, with `OVERRIDING SYSTEM VALUE`. |
| 2027-01-01 | Milestone 10 is done. |
| 2027-01-01 | Added `CHECK` and `ON CONFLICT`. |
| 2027-01-01 | Added foreign keys, without actions. Claims can be shared. |
| 2027-01-01 | Added `ON DELETE`, `ON UPDATE`, `ADD CONSTRAINT` and `DROP CONSTRAINT`. |
| 2027-01-02 | Added views. They keep their meaning when something is renamed. |
| 2027-01-02 | The name of a `CHECK` depends on the columns that it uses, not on where it is written. |
| 2027-01-02 | Added interleaved, crash and stress tests with rules and views. Milestone 11 is done. |
| 2027-01-02 | Added `Database::check`, `.check` and `REINDEX`. Damaged indexes and tables can be dropped. The steps of milestone 12 are smaller. |
| 2027-01-02 | Added `Database::back_up` and `Database::compact`, `.backup` and `.compact`, and the error `InUse`. |
| 2027-01-02 | Added `Database::dump` and `.dump`, and `START WITH` for numbers that are assigned automatically. |
| 2027-01-02 | Added `Options`, with the size of the cache, of the logs and of the memory for a statement, and opening only for reading, also without the permission to write. The error `ReadOnly`. |
| 2027-01-02 | Whole trees can be free. Indexes are built from sorted rows, and commits of a build are limited by time. The page cache is 16 MiB, and keeps what was used last. Added `cargo bench`. |
| 2027-01-02 | Added the guide, the reference of the SQL and the description of the format, whose examples are tests. Said what stays the same from version 1.0 on. Renamed `Created`, `Altered` and `Dropped` of `QueryResult` to `TableCreated`, `TableAltered` and `TableDropped`, and marked the public enums as not exhaustive. |
| 2027-01-02 | Version 1.0.0: how versions are released, `CHANGELOG.md`, and `--version` in the shell. |
| 2027-01-02 | The state in the lock folder isn't trusted if one of its two places is incomplete. A session could rarely miss a commit, even its own. |
| 2027-01-02 | A difference from SQLite doesn't fail the run if SQLite agrees without its indexes, because that is a bug in SQLite. |
| 2027-01-02 | The formats of the file, the logs and the lock folder start at version 1 with the first release. What was made before it can't be opened. Everything in the catalog has its number there. |
| 2027-01-02 | Added a program that compares the speed with SQLite and PostgreSQL, as a package of its own in `compare/`. It is not part of the continuous integration. |
| 2027-01-02 | The comparison of speed asks whether to create a PostgreSQL database that is missing, if it runs in a terminal. |
| 2027-01-02 | Queries that group or sum up a whole large table use several threads, and the setting `threads` limits them. Faster hashing, sorting by whole numbers, and joins that keep a small table in memory. |
| 2027-01-02 | An index is built in one commit if its entries fit in memory and nobody else commits meanwhile. Commits and checkpoints write pages together. |
| 2027-01-02 | Added the setting `wait_for_disk`. The comparison of speed doesn't wait for the disk if the PostgreSQL server that it is given doesn't. |
| 2027-01-02 | A statement that is a transaction of its own commits without writing claims: it keeps others from committing while it runs, and checks the claims of open transactions before it commits. Statements with queries, large ones, and ones whose result would tell of an unsynced commit run as before. Commits go through each page once for their checksums. Without `wait_for_disk`, nobody takes turns to sync. |
| 2027-01-02 | The log has what a commit changed in a page, if that is short, rather than the page: version 2 of the log's format and of the lock folder. A new log starts with the pages that the one before only has changes to. Sorted entries leave a tenth of each index page free. |
| 2027-01-02 | A commit changes many rows one page after the other, and the log can say that cells were taken out of a page: version 3 of the log's format and of the lock folder. A session keeps up to 4,096 pages as they were, and a log may have only changes to four times its size in pages. |
