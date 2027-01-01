# Speed comparison

This program runs the same work in TradewindDB, SQLite and PostgreSQL, and prints how long each took:

```bash
cd compare
cargo run --release
```

It is a package of its own, and not part of the crate `tradewinddb` or of the continuous integration. Only it uses other crates, `rusqlite` and `postgres`, so the engine still has none.

## What it needs

- **SQLite:** a C compiler. SQLite itself comes with `rusqlite`.
- **PostgreSQL:** on Linux and macOS, its programs have to be installed. A server with an empty database is started for the measurements, and removed afterwards. It doesn't touch one that is running already. PostgreSQL refuses to run as root. If it isn't installed, it is left out.

To use a server that is running, for example on Windows or in a container:

```bash
cargo run --release -- --postgres postgres://user:password@localhost/database
```

If the database doesn't exist, the program asks whether to create it. Pressing Enter means yes. The database isn't removed afterwards. It only asks in a terminal, and otherwise fails. The program makes a schema named `tradewind_compare_` and a number, and drops it at the end. The server keeps its own settings, and has to accept connections without TLS.

`cargo run --release -- --help` lists the other options, such as the number of rows. With the usual 100,000 rows and three rounds, it takes about half a minute.

## How it is measured

- Each engine gets the same statements and values, in the same order, and prepares each statement once. Each round begins with an empty database, and another engine goes first. The table shows the median of the rounds.
- All results are read, and the program fails if they aren't the same in each engine.
- Each commit waits for the disk in all three. SQLite uses a write-ahead log and `synchronous = FULL` for that. A PostgreSQL server that is already running keeps its own settings. If it has `fsync` or `synchronous_commit` off, its commits don't wait, and then those of the other two don't either: TradewindDB is opened with `wait_for_disk(false)`, and SQLite with `synchronous = OFF`. The program says so.
- Each may keep 64 MiB in memory, and use 16 MiB to sort. In PostgreSQL, the 64 MiB are for all sessions together, and in the others for each. SQLite has one setting for both. All else is as it comes, so PostgreSQL may use several processor cores for a query.

## What to keep in mind

- TradewindDB and SQLite run inside the program. PostgreSQL is a server, so each statement is a message to another process and back. That is most of the time of its small statements, and loading many rows with `COPY` would be much faster than with the `INSERT`s here.
- The times depend on the computer, and those of commits on its disk, so only compare times of the same run. Use `--dir` to measure another disk. A directory in memory makes commits look free.
- With the usual number of rows, everything fits in memory. Try `--rows 3000000` for more than that.
- If the program is interrupted, its files stay in `compare/target/databases`, or where `--dir` says. They can be deleted.
