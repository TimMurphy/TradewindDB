# The file format of TradewindDB

This is what a database has in its file, for writing tools that read it, or for getting something out of a damaged one. To only use TradewindDB, you don't need to know any of this.

**This describes version 1 of the format.** From version 1.0 of TradewindDB on, every later version can open such files. If the format changes, it gets a new number, and a file is upgraded when a newer version opens it for writing. Older versions then refuse to open it.

Two warnings before you use this:

- Recent changes can be in the [logs](#logs) beside the file, rather than in it. Read a database only when nobody has it open and there are no logs, or read a copy made by `.backup`.
- Don't write to a file with your own program. It is easy to ruin it in a way that is only noticed much later.

All numbers are little-endian, except in the keys of indexes. `u32` is a number of 32 bits without a sign, and `i64` one of 64 bits with a sign, in two's complement.

## Pages

A file is a list of pages of 4096 bytes, numbered from 0. Page 0 is the header:

| Bytes | | |
| --- | --- | --- |
| 0–7 | | The letters `TRADEWND` |
| 8–11 | `u32` | The version of the format: 1 |
| 12–15 | `u32` | The size of a page: 4096 |
| 16–19 | `u32` | The number of pages, including this one |
| 20–23 | `u32` | The root page of the [catalog](#catalog) |
| 24–31 | `u64` | A random number, which changes whenever a log is copied to the file |
| 32–35 | `u32` | The checksum of this page |
| 36–39 | `u32` | The first [free page](#free-pages), or 0 |
| 40–43 | `u32` | Changes with every change of the catalog |
| 44–4095 | | Zeros |

The file can be longer than the number of pages says. What comes after them doesn't count.

Every other page has its checksum in its last 4 bytes. It is the CRC-32C of the page's number as a `u32`, followed by the page without the 4 bytes of the checksum. CRC-32C has the reversed polynomial `0x82F63B78`, and starts and ends by inverting all bits. That of the text `123456789` is `0xE3069283`.

## Trees

Everything other than the header is in B+trees. A tree is known by its root page. Each of its pages is a leaf, which has entries, or an interior page, which leads to others:

| Bytes | | |
| --- | --- | --- |
| 0–1 | `u16` | The kind of page |
| 2–3 | `u16` | The number of cells |
| 4–5 | `u16` | Where the lowest cell starts |
| 6–7 | | Unused |
| 8–11 | `u32` | In a leaf: the next leaf, or 0. In an interior page: the last child |
| 12– | `u16` each | Where each cell starts, in the order of their keys |
| –4091 | | The cells, in any order and possibly with gaps |
| 4092–4095 | `u32` | The checksum |

There are three sorts of trees, whose keys differ:

| Tree | Leaf | Interior page | A cell |
| --- | --- | --- | --- |
| Table | 1 | 2 | The key as a `u64`, the length of the content as a `u16`, the content |
| Index | 4 | 5 | The length of the key as a `u16`, the length of the content as a `u16`, the key, the content |
| Large values | 6 | 7 | The key as a `u64` and a `u32`, the length of the content as a `u16`, the content |

The keys of an index are compared byte by byte, and the others as numbers. No two entries of a tree have the same key.

The content of a cell in an interior page is the number of a child page, as a `u32`. All keys there are at most that of the cell, and larger than that of the cell before. The last child has the keys that are larger than those of all cells. All leaves are equally deep.

## Free pages

Pages that aren't used are in a list. It starts at the page that the header says, and bytes 8–11 of each lead to the next one, or are 0.

- A page of kind 3 is free, and nothing else in it counts.
- A page of kind 8 was the root of a tree that is free as a whole. Bytes 2–3 have the number of its children, and their page numbers follow from byte 12 as `u32`s. These pages still have what they had in the tree, including the numbers of their own children. They aren't in the list themselves.

Every page is either the header, in one tree, or free. The exception are pages of a damaged tree that was dropped or built again. They can be lost, which does no harm.

## Rows

A row in a table's tree has a number as its key, which SQL doesn't show. Its content is a list of values, one for each column. Each of them starts with a byte for what it is:

| Byte | Value | What follows |
| --- | --- | --- |
| 0 | `NULL` | |
| 1 | `INTEGER` | `i64` |
| 2 | `TEXT` | The length in bytes as a `u32`, the text in UTF-8 |
| 3 | `FALSE` | |
| 4 | `TRUE` | |
| 5 | `TEXT`, [moved](#large-values) | A reference |
| 6 | `TEXT`, [compressed](#compression) | The length of the text and that of what follows as `u32`s, the compressed bytes |
| 7 | `TEXT`, compressed and moved | A reference, the length of the compressed bytes as a `u32` |
| 8 | `REAL` | The number as an IEEE 754 `f64` |
| 9 | `DECIMAL` | A byte with the number of digits after the point, a byte with the length of what follows, and all digits as one number with a sign, in 1 to 16 bytes |
| 10 | `BLOB` | Like 2, but any bytes |
| 11, 12, 13 | `BLOB` | Like 5, 6 and 7 |
| 14 | `DATE` | The days since 1970-01-01 as an `i32` |
| 15 | `TIMESTAMP` | The microseconds since 1970-01-01 00:00:00 UTC as an `i64` |
| 255 | A whole row, moved | A reference. Only at the start of a row, which has nothing else then |

If a row has fewer values than its table has columns, they were added later. What these have in the row is in the [catalog](#catalog). A value that belongs to a dropped column is to be ignored.

### Large values

A table can have a second tree, for values that are too large for its rows. They are cut into pieces of 1000 bytes, of which the last one may be shorter. Each piece is an entry, whose key is the number of the value as a `u64`, and the place of the piece as a `u32`, counted from 0. The key 0, 0 is something else: the number for the next value, as a `u64`.

A reference is the number of the value as a `u64`, and its length as a `u32`. If the value is compressed, its length is that before compressing it. What the pieces have is then as long as the number after the reference says.

If a row is too large even without its large values, it is moved there as well, encoded as usual.

### Compression

Compressed bytes are a list of steps. Each of them adds some bytes to the result:

1. A byte. Its upper four bits are the number of bytes to take, and its lower four bits are the number of bytes to copy, less 4.
2. If the number to take is 15, more of it: bytes that are added to it, up to and including the first one that isn't 255.
3. The bytes to take. They are added to the result. The last step ends here.
4. How far back to start copying, as a `u16`. 1 is the last byte of the result so far.
5. If the lower four bits were 15, more of that number, as in 2.

The copied bytes can overlap with what is being added. For example, going back by 1 and copying 100 bytes repeats the last byte 100 times.

## Indexes

Each row has an entry in each index of its table. The key starts with the values of the index's columns, each with a byte for what it is, and encoded so that comparing the bytes puts them in order:

| Byte | Value | What follows |
| --- | --- | --- |
| 0 | `NULL` | |
| 1 | `INTEGER` | 8 bytes, the highest one first, with the highest bit inverted |
| 2 | `TEXT` | The bytes of the text, with a 255 after each 0, then two zeros |
| 3, 4 | `FALSE`, `TRUE` | |
| 5 | `REAL` | 8 bytes, the highest one first. The highest bit is inverted, and if the number is negative, all others are as well |
| 6 | `DECIMAL` | All digits as one number of 16 bytes, like an `INTEGER`, with as many after the point as the column has |
| 7 | `BLOB` | Like `TEXT` |
| 8 | `DATE` | 4 bytes, like an `INTEGER` |
| 9 | `TIMESTAMP` | 8 bytes, like an `INTEGER` |

The number of the row is next, as a `u64` with the highest byte first. In a unique index, it is the content of the entry instead, unless one of the values is `NULL`. Otherwise the content is empty.

## Catalog

The catalog is a tree like that of a table. Its rows define the tables, indexes and views. Each definition is several rows with keys that follow each other. Below, they are written as lists of values. What a row is can be told from the types of its values, and from the rows before it. For example, the first row of a table has an `INTEGER` as its third value, and that of a column a `BOOLEAN`. A view comes after the views that it uses. Otherwise, definitions can refer to ones that come later.

Tables, indexes, foreign keys and views have numbers, which are never used again. The row with the key 0 has the last one that was given: `number`. It is missing if nothing has ever been created.

Columns are counted from 0 everywhere. Dropped ones count too.

### Tables

1. `name, roots, number`. `roots` has the root page of the table in its lower 32 bits, and that of its large values in the upper ones, or 0.
2. For each column: `name, type, not null, default, added`.
   - The name is empty if the column has been dropped.
   - The type is 1 for `INTEGER`, 2 for `TEXT`, 3 for `BOOLEAN`, 4 for `REAL`, 6 for `BLOB`, 7 for `DATE` and 8 for `TIMESTAMP`. For `DECIMAL`, it is 5 + 256 × precision + 65536 × scale.
   - `default` is its SQL as `TEXT`, or `NULL`. For a column `GENERATED … AS IDENTITY`, it is `TRUE` for `ALWAYS` and `FALSE` for `BY DEFAULT`.
   - `added` is the value in rows that are too short to have one.
   - `added`, or both, are left out if they are `NULL`.
3. If a column is `GENERATED … AS IDENTITY`: `NULL, number`, with the last number that was given.
4. For each `CHECK`: `TRUE, name, condition`. If its SQL is long, more of it follows in rows `TRUE, NULL, condition`.
5. For each foreign key: `FALSE, name, number, table, on delete, on update`, then `FALSE, column, other column` for each of its columns. `table` is the number of the table that it refers to. The actions are 0 for `NO ACTION`, 1 for `RESTRICT`, 2 for `CASCADE`, 3 for `SET NULL` and 4 for `SET DEFAULT`.

### Indexes

1. `name, table, root, unique, built, primary, number`.
   - The name is `NULL` if the index belongs to a `PRIMARY KEY` or `UNIQUE` of the table.
   - `table` is the number of its table, and `root` the root page of the index.
   - `built` is `NULL` if the index is complete, `FALSE` if building it has failed, and a number while it is being built. Only a complete one can be relied on.
   - `primary` is whether it belongs to the primary key.
2. For each of its columns, in their order: `column`.

### Views

1. `NULL, name, number`.
2. Its query: `NULL, sql`, in as many rows as necessary.
3. For each table or view that the query uses: `NULL, TRUE, table` with the number of a table, or `NULL, FALSE` for a view. After a table comes `NULL, column, name, used` for each column that it had when the view was created.

## Logs

A commit first goes to one of two files beside the database, whose names end with `-log` and `-log2`. Their pages are copied to the database later, at the latest when the last program closes it. The logs are then deleted. They have a version of their own, which is 3. They start with a header:

| Bytes | | |
| --- | --- | --- |
| 0–7 | | The letters `TRADEWAL` |
| 8–11 | `u32` | The version of the log: 3, or an earlier one |
| 12–15 | `u32` | The size of a page: 4096 |
| 16–23 | `u64` | What the log builds on: the random number in the header of the database, or that of the other log |
| 24–31 | `u64` | The random number of this log. The database gets it when the log is copied |
| 32–39 | `u64` | The number of the last commit before this log |
| 40–43 | `u32` | The CRC-32C of the bytes before it |

After that, there is a frame for each page that a commit has changed. It has either the page, and then takes 4132 bytes, or only what the commit changed in it, in up to 1024 bytes:

| Bytes | | |
| --- | --- | --- |
| 0–3 | `u32` | The number of the page |
| 4–7 | `u32` | Flags, and the length of the changes, as follows |
| 8–15 | `u64` | The number of the commit. Each has the one after that of the commit before |
| 16–23 | `u64` | The random number of the log |
| 24–31 | `u64` | The last commit that was known to be safely on the disk |
| 32–35 | `u32` | The CRC-32C of the rest of the frame |
| 36– | | The page, or the changes |

The second number has these bits, of which bit 0 is the lowest. The others are 0:

| Bits | |
| --- | --- |
| 0 | 1 in the last frame of a commit |
| 1 | 1 if the frame has changes, and not the page |
| 2 | 1 in the frames of a commit that changes nothing, which a log can start with: see below |
| 8–31 | The number of bytes that the changes take, or 0 if the frame has the page |

A commit counts if all of its frames are there and right, up to one that is the last. The first frame that isn't right ends the log, and zeros can follow. But if any frame says that a later commit was safely on the disk, the log is damaged. Such a frame can start at any byte after the one that isn't right.

### Changes

Changes turn the page as it was before the commit into what it is after it, except for the last 4 bytes, the page's checksum, which they don't set. To read a page, take the newest frame that has it as a whole, or the page in the database if there is none, and make the changes of each later frame, in the order of the commits. Then work out the checksum.

The changes are steps, one after the other. Each starts with two `u16`s. The upper 4 bits of the first say what to do, and its lower 12 bits where in the page. The second is a number of bytes.

| Step | What follows | What to do |
| --- | --- | --- |
| 0 | That many bytes | Put them there |
| 1 | Nothing | Put that many zeros there |
| 2 | A `u16`: where from | Copy that many bytes there from that place in the page, as it is by then. The two parts can overlap |
| 3 | Nothing | Take a cell out of the page, which is a page of a tree |

In step 3, the first number doesn't have a place in the page, but which slot has the cell, counted from 0 in the page as it is by then. The second is the size of the cell, with its key and lengths. With *n* slots, the lowest cell at byte *c*, and the cell at byte *s*:

1. Move the bytes from *c* up to *s* towards the end of the page by the size of the cell, and fill the place of the first of them with as many zeros.
2. Take the slot out, move the slots after it down by one, and put 0 where the last one was.
3. Add the size of the cell to each slot that was less than *s*.
4. The page has *n* − 1 cells, and the lowest is at *c* plus the size of the cell.

### From one log to the next

The changes in a log can build on a page of the other log, or of the database. Before commits go to the other log, each page that the log only has changes to is written there as a whole, in a commit of its own that has bit 2 set in all of its frames. It is the first in its log, it has a number like any other, and its pages are as they were after the commit before.

A log is copied to the database without the pages that it only has changes to. The log after it has them. So a page of the database is never needed for reading while it is being written, and one that a power failure leaves half written is in a log as a whole.

Version 1 had only frames with pages and no flags but bit 0, and version 2 didn't have step 3. A log of these versions can be read as one of version 3.

Later versions can also open a database that an earlier one has left with logs.

The folder whose name ends with `-lock` has nothing that lasts. It is how programs that have the database open take turns.
