# TradewindDB specification

This is the record of what TradewindDB should do. It describes intent: nothing here is implemented yet.

## Overview

TradewindDB is a database engine that supports SQL. It is written from scratch in Rust and released under the MIT license.

## Components

The engine is made up of four parts, each built from scratch. Their detailed behavior is still to be specified.

- **Storage:** keeps data on disk.
- **Indexes:** find rows without reading a whole table.
- **Transactions:** group changes so that they all take effect or none do.
- **SQL parser:** turns SQL text into a form the engine can run.

## Open questions

- Is the engine a library inside another program, a server that programs connect to, or both?
- Which SQL statements and column types come first?
- How is data laid out on disk, and which index structure is used?
- How does the engine recover after a crash, and what does it guarantee about committed data?
- How many readers and writers can work at once, and how are their transactions isolated?
- Does "from scratch" rule out all third-party Rust crates, or only database and parser crates?

## Change log

| Date | Change |
| --- | --- |
| 2026-12-31 | First version: overview, components and open questions. |
