# Changelog

All versions of TradewindDB that were released, the newest first. The versions follow [semantic versioning](https://semver.org), as the [guide](docs/guide.md#what-stays-the-same) says.

## 1.0.0

The first release.

- A library for Rust, `tradewinddb`, without any other crates, and the shell `tradewind`. Both work on Linux, macOS and Windows.
- Tables with primary keys, unique keys, checks, foreign keys, defaults and automatic numbers, which can be altered later. Indexes and views.
- Joins, groups, subqueries, `WITH`, `UNION`, `INTERSECT`, `EXCEPT`, `RETURNING`, `ON CONFLICT` and `EXPLAIN`.
- The types `INTEGER`, `REAL`, `DECIMAL`, `TEXT`, `BLOB`, `BOOLEAN`, `DATE` and `TIMESTAMP`. A text or `BLOB` can have up to 1 GB.
- Transactions with snapshot isolation. What was committed survives a crash or a power failure.
- Any number of programs and threads can use a database at once. Reading never waits for writing.
- Backups of a database in use, checking for damage, building indexes again, compacting, and dumps as SQL.
- The file format has version 9, and every later version will be able to open it.
