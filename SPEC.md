# TradewindDB specification

This is the record of what TradewindDB should do. It describes intent; work is delivered in milestones, and the current one is described under "Milestone 5".

## Overview

TradewindDB is a database engine that supports SQL. It is written from scratch in Rust and released under the MIT license.

## Shape

- TradewindDB is an embeddable Rust library, `tradewinddb`. A program opens a database file and runs SQL against it.
- A small shell, `tradewind <file>`, runs SQL typed at a terminal or piped to it.
  - Statements end with a semicolon. Text left over at the end of the input is reported and not run. A transaction left open there is reported and rolled back.
  - Piped input stops at the first error, with a non-zero exit status. At a terminal the shell carries on. Unfinished statements, unfinished transactions and invalid UTF-8 count as errors.
  - Each result is written out as soon as its statement finishes. If the reader of the output goes away, the remaining statements still run.
  - If the database can't be closed properly, the shell says so and exits with an error, because the log then has to be kept.
  - Control characters in values, and characters that change the direction of text, are shown escaped.
  - An argument that starts with a dash is an option, unless it follows `--`. `--help` is the only option.
- A server may be added on top of the library later. It is not planned in detail.

## Dependencies

"From scratch" means no third-party crates at all, including for tests and the shell. Only the Rust standard library is used. The code contains no `unsafe`.

## Platforms

TradewindDB runs on Linux, macOS and Windows. Every pull request, and every push to `main`, is tested on all three with the current stable Rust, and has to pass `cargo fmt --check` and `cargo clippy` without warnings. The stress tests, in which real programs share databases and some are killed, also run there for a minute. The tests are split into four parts that run at the same time.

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
- Keywords and identifiers are case-insensitive. Identifiers are made of ASCII letters, digits and underscores. Quoted identifiers are not supported yet.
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
- Transactions only conflict when they change the same row, or create tables with the same name. Two transactions can therefore each read what the other changes, and both commit. Inserted rows never conflict, except over the keys of milestone 5.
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
2. The new log format, with two logs, reading of earlier states, and recovery. Done.
3. A simulated disk with several programs, locks, kills and repeatable random interleaving. Done.
4. The lock folder, and opening, closing and cleaning up after a killed program. Done.
5. Waiting for rows, detecting circles, and `Conflict`. Done. From here on, a database can be opened more than once.
6. Commits that share a sync. Done.
7. Stress tests with real processes on every platform. Done.

## Milestone 5

Tables can have primary keys and unique keys, and indexes can be created and dropped. The milestone is done.

Tables can have primary keys and indexes, so that finding a few rows doesn't mean reading the whole table.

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

- Others can go on reading and committing while `CREATE INDEX` runs. It first commits an entry in the catalog for an unfinished index. Then it goes through the table in the order of the row ids, and adds a limited number of rows in each commit, so that nobody has to wait for long. That is 4,000 rows, with a pause of a millisecond in between, without which the build would often get the lock for commits again before those who wait for it.
- Each of these commits also saves how far the index goes. Other commits keep the part up to there up to date, and leave later rows to the build. Nothing is missed, because only one session commits at a time, and each uses the newest version.
- Statements don't use an unfinished index. The last commit of the build marks it as finished, and snapshots from then on can use it.
- If the rows turn out to break the uniqueness of the index, `CREATE INDEX` fails with `Constraint`, and the index is removed. Changes by others don't fail because of an unfinished index. One that breaks its uniqueness, or has a value that is too long for the index, makes the build fail instead, even if it is undone before the build gets to it.
- The session that builds an index claims its name. If that session was closed or killed, the unfinished index is of no use. It is removed by the next session to open the database, even if others have it open, because the free name shows that nobody is building the index any more. A `CREATE INDEX` or `DROP INDEX` with its name also removes it.
- `DROP INDEX` frees all pages of the index in one commit, which others have to wait for.

### Storage

- Trees get a second kind, whose keys are byte strings. Those of tables keep their 64-bit keys.
- A primary key is an index like any other. The rows stay in the table's own tree, with hidden ids, so a lookup goes through two trees.
- The key of an entry is the values of its columns, encoded so that comparing the bytes gives the order of the values, with `NULL` first. The row's id follows, except in a unique index without a `NULL` among the values, where it is the entry's value.
- A key can be at most 1,000 bytes, including the id. A row with a longer one is refused with an error.
- The catalog has an entry for each index, with its name, table, root page, columns, whether it is unique, and how far it has been built.
- The format version becomes 5. Older files are upgraded when they are opened, because an older program would change tables without their indexes.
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

`DROP TABLE`, `ALTER TABLE`, `EXPLAIN`, foreign keys, numbers that are assigned automatically, and indexes for `OR`, `IS NULL` and sorting.

## Storage format

- By convention, the name of a database file ends in `.tradewind`. This isn't enforced.
- A database is one file of 4,096-byte pages, with up to two more files for the write-ahead logs while it is in use. Integers are little-endian.
- Page 0 is the header: magic bytes, format version, page size, page count, the root page of the catalog, a random id that every checkpoint changes, a checksum, the first free page, and a counter that changes with every table definition. A file with the wrong magic, version or page size is refused.
- The format version is 5. Files of versions 2 to 4 can still be opened, and are upgraded at once, because an older program wouldn't notice the second log, or keep indexes up to date. Files of version 1 are refused with advice to recreate them.
- Every page has a CRC-32C checksum of its number and contents, which is checked whenever the page is read from disk. It is in the last 4 bytes, except in page 0, where it follows the header so that both are in one disk sector.
- Every table is a B+tree, and so is every index. Leaf pages hold keys with their rows or values, and link to the next leaf. Interior pages hold keys and child page numbers.
- A table's rows are keyed by hidden, increasing 64-bit ids.
- A tree's root page never moves.
- A page that becomes empty is taken out of its tree, except for the root, and put on the list of free pages. New pages are taken from that list first. Pages that are only partly empty aren't merged, and the file never gets shorter.
- The catalog, which holds the definitions of tables and indexes, is itself a B+tree. An index refers to its table by the table's root page, and to its columns by their positions.
- An encoded row can be at most 1,000 bytes. A larger row is refused with an error.
- A damaged file never causes a panic. Damage produces an error when the page it is in is read. A scan also checks that the leaf links agree with the interior pages.

## Write-ahead log

- There are two logs, used in turn, so that commits can go on while one is waiting to be copied to the main file. They are files named after the database file with `-log` and `-log2` added, such as `ports.tradewind-log` and `ports.tradewind-log2`. They are beside the real file when the database is opened through a symbolic link. Each is created by the first commit that needs it, so the directory has to be writable, and on Unix readable, because it has to be synced. On Unix, a log gets the same owner, group and permissions as the database. If it can't get the same group, only its owner can use it.
- A log starts with a header: magic bytes, format version, page size, the id of the main file that it builds on, a random generation number, the number of the last commit before it and a checksum. Copying the log makes its generation number the main file's new id. A log that follows one that hasn't been copied yet builds on that one's generation number. The header is synced before any frame is written.
- The log format's version is 2. A log of version 1, left behind by an older program, can still be recovered, but isn't added to.
- Frames follow, one for each page that a commit writes: the page number, whether it is the commit's last frame, the commit's number, the log's generation, the last commit that was known to be synced, a checksum and the page. Commits are numbered from one log to the next.
- The file grows ahead of its use, filled with zeros, because syncing is about twice as fast when a file's length hasn't changed.
- A commit appends its changed pages to the log, and is done once the log has been synced. Commits that were written before a sync starts share it. Nobody waits in the hope that more will come. The first commit after opening also syncs the main file and the directory, in case the last program was killed before it did.
- If a commit can't be written, because the disk is full for example, the log is cut back to where it was and synced. The commit's changes are undone and the database stays usable. If cutting it back fails, the next commit does it. If a sync fails, the database has to be reopened.
- When a log passes 4 MiB, commits go to the other one. A checkpoint then copies the newest version of each page in the first to the main file, syncs it, and empties that log. This also happens to both logs when a database is opened, and when it is closed, which also removes them. If a checkpoint fails, the log is kept and the next commit tries again.

## Lock folder

- While a database is open, there is a folder named after the database file with `-lock` added, such as `ports.tradewind-lock`. It has the files that sessions lock, and one in which they tell each other the state of the database: how far each log goes, which log commits go to, how much of it has been synced, and the newest header. The last session to close the database removes it. Nothing in it has to survive, and what a killed program leaves is replaced.
- The file with the state starts with a version number, which changes with anything that sessions have to agree on: the files in the folder, the use of the locks, the formats of the logs and the database, and what a commit has to keep up to date. A session that finds another number while somebody has the database open fails with the error `Locked`, and touches nothing. Versions from before there was a number refuse a folder that has one. What another version left when it was killed is replaced like anything else.
- Something else with the name of the folder, or a file in it that isn't the engine's, is refused and left alone. So are symbolic links.
- The directory of the database has to be writable, even for reading, and the disk needs a little free space. On Unix, the folder is as accessible as the database.
- Opening and closing take turns. The first session to open a database recovers it, and the last to close it does the final checkpoint.
- Writing commits takes turns too. A session marks the log as busy before it writes to it, and tells the others about the commit once it is written. If the next session to commit finds the log busy, the one before was killed, and its unfinished commit is removed.
- After writing its commit, a session takes a separate lock for syncing. Whoever gets it syncs all that has been written by then, while others write more. Most of those who wait for the lock then find that their commits have been synced.
- Snapshots only have commits that have been synced, so nobody sees what a power failure could still undo. Commits build on all that has been written.
- A sync is announced before it starts. If the next session to sync finds one that never ended, the session that did it was killed or had an error that it couldn't report. The commits that may be missing are then written again first, because the system may take them for written after a failed sync. If it has dropped them instead, all sessions have to close the database.
- All commits in a log are synced before commits go to the other one.
- A snapshot holds a shared lock that belongs to the log that commits go to at the time. A log can be copied to the main file once nobody holds its lock. Commits go on during that.
- A log that has been copied is emptied before commits go to it again, and before the other log can be copied.
- A session that changes rows gets a number, and two files: one that it keeps locked, and one with its transaction's claims, which are the rows that it has changed. Rows are claimed before they are changed, and stay claimed until the transaction has ended and others can see what it committed. If the lock is free, the session was closed or killed, and its claims don't count.
- A statement that changes several rows claims those that are free at once, and waits for the rest. If it is run again because of a conflict, it keeps its claims, so that small changes can't hold up a large one for ever.
- A transaction that has to wait says for which others. Each time that it looks, it follows these entries, and gives up if they lead back to itself. The session then claims nothing for a tenth of a second, so that the others can go on. It looks again whether the rows are free after 1 millisecond, and then at growing intervals of up to 50.
- Once a transaction has claimed a row, it compares it with the newest version, and fails if that is different from what its snapshot has. New tables, and indexes that are created or dropped, claim their names in the same way, and a value in a unique index is claimed under the index's root page. Both are claimed by a 64-bit hash, so two that share one may wait for each other for no reason. The newest version includes commits that haven't been synced, because a session may have been killed before it did that. They are synced before the transaction fails, so that it can be run again.
- If a sync fails, all sessions have to close the database before it can be used again.

## Recovery

- Opening a database applies every complete commit in its logs, in order. Unfinished ones are dropped. Both logs are checked before any file is changed.
- Several commits at the end of the log can be unfinished, because they may have been waiting for the same sync. The first that isn't complete is dropped, and so are all after it, which nobody was told had been saved. If a commit is missing that a later frame says was synced, or that came before the start of the other log, the log is damaged, and opening the database fails rather than losing commits silently. Damage to the last commits, after which no frame says that they were synced, can't be told from unfinished ones.
- A log without a valid header has to be blank. Anything else is damaged, or another program's file, and is refused and left alone.
- What the log holds is written again and synced before it is copied to the main file, because the last program may have been killed before its sync, or the sync may have failed.
- A log with commits that build on anything but this version of the main file is refused. It may be from another database, or from after a backup that has been restored. So is one beside a new, empty database, which would have been left behind by a deleted one.

## Durability and access

- A statement's changes stay in memory until it succeeds, and then go to the log. A statement that fails changes nothing, with one exception. If the last sync of a commit fails, nobody can tell whether the commit is on the disk. This has an error of its own, `Uncertain`, and reopening the database settles it.
- When a statement returns success, its changes survive a crash or a power failure, as far as the operating system and the drive honor a sync. After a crash, each commit is there completely or not at all.
- This relies on the drive writing each 512-byte sector completely or not at all.
- A new database is written straight to the main file, with the header last.
- On Unix, a database file with more than one hard link is refused, because each name would have a log of its own.
- Any number of sessions can have a file open. Versions before this kept the file itself locked, and can't share it. The first session to open a database refuses it with an error of its own, `Locked`, if one of those has it open. It keeps an empty file locked until it has created the database. Older versions refuse a file of the current format version. `Locked` is also the error if a version that does share files, but in another way, has the database open.

## Open questions

- How are rows larger than the 1,000-byte limit stored?

## Change log

| Date | Change |
| --- | --- |
| 2026-12-31 | First version: overview, components and open questions. |
| 2027-01-01 | Decided: library first with a shell, no third-party crates, B+tree page storage. Added milestone 1, storage format, and durability and access. |
| 2027-01-01 | Specified how the shell handles unfinished statements, closed output, control characters and options. Running out of space no longer damages existing data. |
| 2027-01-01 | Added platforms: tested on Linux, macOS and Windows for every pull request. |
| 2027-01-01 | Every page has a checksum. Format version 2, which replaces version 1. |
| 2027-01-01 | Added the write-ahead log and recovery, which close the gap in which a crash could corrupt a database. |
| 2027-01-01 | Added transactions. An error aborts the whole transaction. |
| 2027-01-01 | Decided the direction for concurrency: many readers and writers, in separate programs too, that conflict only on the same row. |
| 2027-01-01 | Database names end in `.tradewind` by convention, and the write-ahead log's name is the database's with `-log` added. A file with that name that isn't a log is left alone. |
| 2027-01-01 | Planned milestones 3 and 4. Concurrent transactions get snapshots, wait for each other's rows, and coordinate through files and file locks. |
| 2027-01-01 | Pages that become empty are used again. Format version 3, which upgrades version 2. |
| 2027-01-01 | Added `UPDATE` and `DELETE`. |
| 2027-01-01 | Designed milestone 4: transactions hold rows, two logs, and a folder of lock files. Waiting for a row is limited to 10 seconds, each thread opens the database for itself, and single statements that conflict are run again. |
| 2027-01-01 | Two logs, used in turn. Format version 4 and log version 2, to which files are upgraded when they are opened. |
| 2027-01-01 | Added the lock folder, through which sessions coordinate. Opening a database now needs a writable directory. |
| 2027-01-01 | Something else in place of the lock folder or its files is refused and left alone. Opening a database needs a little free disk space. |
| 2027-01-01 | A database can be opened more than once. Transactions claim the rows that they change in files in the lock folder, wait for each other, and fail with `Conflict` or `Timeout`. |
| 2027-01-01 | Commits from several sessions share a sync. Snapshots only have commits that have been synced. |
| 2027-01-01 | Added stress tests with real programs, which also run for a minute on every platform. Milestone 4 is done. |
| 2027-01-01 | The tests of each platform run in four parts at the same time. |
| 2027-01-01 | Planned milestone 5: primary keys and indexes, which can have several columns. A primary key is an index of its own, and `CREATE INDEX` doesn't hold up other commits. |
| 2027-01-01 | Format version 5, with entries for indexes in the catalog. The lock folder has a version number, and sessions of versions that differ in it can't have a database open at the same time. |
| 2027-01-01 | Added `PRIMARY KEY` and `UNIQUE` in `CREATE TABLE`. Transactions that use the same key wait for each other. |
| 2027-01-01 | `SELECT`, `UPDATE` and `DELETE` find rows through the indexes of keys. |
| 2027-01-01 | Added `CREATE INDEX` and `DROP INDEX`. Any session that opens the database removes abandoned builds, not only one that has it to itself. |
| 2027-01-01 | Added crash, damage and stress tests with indexes. Milestone 5 is done. |
