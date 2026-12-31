# TradewindDB specification

This is the record of what TradewindDB should do. It describes intent; work is delivered in milestones, and the current one is described under "Milestone 1".

## Overview

TradewindDB is a database engine that supports SQL. It is written from scratch in Rust and released under the MIT license.

## Shape

- TradewindDB is an embeddable Rust library, `tradewinddb`. A program opens a database file and runs SQL against it.
- A small shell, `tradewind <file>`, runs SQL typed at a terminal or piped to it.
  - Statements end with a semicolon. Text left over at the end of the input is reported and not run.
  - Piped input stops at the first error, with a non-zero exit status. At a terminal the shell carries on. Unfinished statements and invalid UTF-8 count as errors.
  - Each result is written out as soon as its statement finishes. If the reader of the output goes away, the remaining statements still run.
  - Control characters in values, and characters that change the direction of text, are shown escaped.
  - An argument that starts with a dash is an option, unless it follows `--`. `--help` is the only option.
- A server may be added on top of the library later. It is not planned in detail.

## Dependencies

"From scratch" means no third-party crates at all, including for tests and the shell. Only the Rust standard library is used. The code contains no `unsafe`.

## Platforms

TradewindDB runs on Linux, macOS and Windows. Every pull request, and every push to `main`, is tested on all three with the current stable Rust, and has to pass `cargo fmt --check` and `cargo clippy` without warnings.

## Components

The engine is made up of four parts, each built from scratch.

- **Storage:** keeps data on disk.
- **Indexes:** find rows without reading a whole table. Not in milestone 1.
- **Transactions:** group changes so that they all take effect or none do. Milestone 1 has single-statement atomicity only.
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

`UPDATE`, `DELETE`, `DROP`, primary keys, secondary indexes, `ORDER BY`, `LIMIT`, joins, aggregates, arithmetic, `BEGIN`/`COMMIT`, the write-ahead log and concurrent access.

## Storage format

- A database is one file of 4,096-byte pages. Integers are little-endian.
- Page 0 is the header: magic bytes, format version, page size, page count, the root page of the catalog, a random database id and a checksum. A file with the wrong magic, version or page size is refused.
- The format version is 2. Files of version 1 are refused with advice to recreate them.
- Every page has a CRC-32C checksum of its number and contents, which is checked whenever the page is read from disk. It is in the last 4 bytes, except in page 0, where it follows the header so that both are in one disk sector.
- Every table is a B+tree, and indexes will be too. Leaf pages hold keys and rows and link to the next leaf. Interior pages hold keys and child page numbers.
- A table's rows are keyed by hidden, increasing 64-bit ids.
- A tree's root page never moves.
- The catalog, which holds the table definitions, is itself a B+tree.
- An encoded row can be at most 1,000 bytes. A larger row is refused with an error.
- A damaged file never causes a panic. Damage produces an error when the page it is in is read. A scan also checks that the leaf links agree with the interior pages.

## Durability and access

- A statement's changes stay in memory until it succeeds, and are then written and synced to disk. A statement that fails changes nothing, except as described below.
- New pages are written and synced before any existing page is changed, so running out of space to grow the file leaves the existing data intact.
- When a new database is created, its directory entry is synced too, on Unix.
- After a write fails, the database has to be reopened.
- A crash, power loss or write error while existing pages are being overwritten can corrupt the file. A write-ahead log will close this gap in a later milestone.
- One `Database` at a time can have a file open. This is enforced with an exclusive file lock.

## Open questions

- How does the write-ahead log work, how does the engine recover after a crash, and what does it guarantee about committed data?
- How many readers and writers can work at once, and how are their transactions isolated?
- How are rows larger than the 1,000-byte limit stored?

## Change log

| Date | Change |
| --- | --- |
| 2026-12-31 | First version: overview, components and open questions. |
| 2027-01-01 | Decided: library first with a shell, no third-party crates, B+tree page storage. Added milestone 1, storage format, and durability and access. |
| 2027-01-01 | Specified how the shell handles unfinished statements, closed output, control characters and options. Running out of space no longer damages existing data. |
| 2027-01-01 | Added platforms: tested on Linux, macOS and Windows for every pull request. |
| 2027-01-01 | Every page has a checksum. Format version 2, which replaces version 1. |
