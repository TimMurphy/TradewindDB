//! The changes of a transaction, which are held in memory until it commits.
//!
//! They are kept as rows rather than pages, and replayed on the tables at
//! commit. That way, they don't depend on which page a row is in.

use std::collections::{BTreeMap, HashSet};

use crate::catalog::{Catalog, Table};
use crate::error::{Error, Result};
use crate::lookup::Lookup;
use crate::storage::btree::{self, Cursor, Key};
use crate::storage::pager::{PageNo, Pager};
use crate::storage::{entry, row};
use crate::value::Value;

/// Identifies a table during a transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum TableId {
    /// A table in the file, by its root page.
    Stored(PageNo),
    /// A table that the transaction created, counting from 0. It gets its
    /// root page at commit.
    New(usize),
}

/// Identifies a row of a table during a transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowId {
    /// A row in the file, by its key.
    Stored(u64),
    /// A row that the transaction inserted. It gets its key at commit.
    New(u64),
}

#[derive(Default)]
struct TableChanges {
    /// The new content of rows in the file, or `None` for deleted ones.
    stored: BTreeMap<u64, Option<Vec<u8>>>,
    /// Inserted rows, in order.
    new: BTreeMap<u64, Vec<u8>>,
    /// The number for the next inserted row. Numbers aren't used again.
    next: u64,
    /// For each index of the table, the unique keys of all the rows above.
    keys: Vec<HashSet<Vec<u8>>>,
}

/// What a statement does to the unique keys of a table.
#[derive(Default)]
pub struct KeyChanges {
    /// For each of the table's indexes.
    indexes: Vec<IndexKeys>,
}

#[derive(Default)]
struct IndexKeys {
    /// Those that rows had before, and don't have any more.
    removed: Vec<Vec<u8>>,
    /// Those of changed rows that stay the same.
    kept: Vec<Vec<u8>>,
    added: Vec<Vec<u8>>,
}

impl KeyChanges {
    /// Adds a row that is inserted, changed or deleted. `old` is what it was
    /// before, and `new` is what it will be. Fails if that has too large a key.
    pub fn add(
        &mut self,
        table: &Table,
        old: Option<&[Value]>,
        new: Option<&[Value]>,
    ) -> Result<()> {
        self.indexes
            .resize_with(table.indexes.len(), IndexKeys::default);
        for (index, keys) in table.indexes.iter().zip(&mut self.indexes) {
            let key = |row: Option<&[Value]>| match row {
                Some(row) => index.unique_key(row),
                None => Ok(None),
            };
            let (old, new) = (key(old)?, key(new)?);
            if old == new {
                keys.kept.extend(new);
            } else {
                keys.removed.extend(old);
                keys.added.extend(new);
            }
        }
        Ok(())
    }
}

/// The rows that a transaction has changed.
#[derive(Default)]
pub struct Changes {
    tables: BTreeMap<TableId, TableChanges>,
}

impl Changes {
    /// Adds a row. Fails if it is too large to be stored.
    pub fn insert(&mut self, table: TableId, row: Vec<u8>) -> Result<()> {
        btree::check_size(&row)?;
        let changes = self.tables.entry(table).or_default();
        changes.new.insert(changes.next, row);
        changes.next += 1;
        Ok(())
    }

    /// Changes the content of a row that [`scan`] found. Its size must have
    /// been checked.
    pub fn replace(&mut self, table: TableId, id: RowId, row: Vec<u8>) {
        let changes = self.tables.entry(table).or_default();
        match id {
            RowId::Stored(key) => changes.stored.insert(key, Some(row)).flatten(),
            RowId::New(number) => changes.new.insert(number, row),
        };
    }

    /// Deletes a row that [`scan`] found.
    pub fn remove(&mut self, table: TableId, id: RowId) {
        let changes = self.tables.entry(table).or_default();
        match id {
            RowId::Stored(key) => changes.stored.insert(key, None).flatten(),
            RowId::New(number) => changes.new.remove(&number),
        };
    }

    pub fn is_empty(&self) -> bool {
        self.tables.is_empty()
    }

    /// Forgets everything.
    pub fn clear(&mut self) {
        self.tables.clear();
    }

    /// Makes the changes in the pages of the tables and their indexes. The
    /// catalog must have given those that the transaction created their root
    /// pages. If this fails, the caller rolls the pager back.
    pub fn apply(&self, pager: &mut Pager, catalog: &Catalog) -> Result<()> {
        for (&id, changes) in &self.tables {
            let table = catalog.table_with_id(id)?;
            let TableId::Stored(root) = table.id else {
                return Err(Error::corrupt("a table has no root page"));
            };
            // Rows can take over each other's keys, so all old entries go
            // before there are any new ones.
            let mut entries = Vec::new();
            for (&key, row) in &changes.stored {
                if !table.indexes.is_empty() {
                    let old = btree::get(pager, root, &key)?;
                    let old = old.ok_or_else(|| Error::corrupt("a row is missing"))?;
                    let old = row::decode(old)?;
                    let new = row.as_ref().map(|row| row::decode(row)).transpose()?;
                    for index in &table.indexes {
                        let old = index.entry(&old, key)?;
                        let new = match &new {
                            Some(new) => Some(index.entry(new, key)?),
                            None => None,
                        };
                        if new.as_ref() != Some(&old) {
                            btree::remove(pager, index.root, &old.0)?;
                            entries.extend(new.map(|new| (index.root, new)));
                        }
                    }
                }
                match row {
                    Some(row) => btree::replace(pager, root, &key, row)?,
                    None => btree::remove(pager, root, &key)?,
                }
            }
            for (index, (key, value)) in entries {
                add_entry(pager, index, &key, &value)?;
            }
            let first = append(pager, root, changes.new.values())?;
            if !table.indexes.is_empty() {
                for (id, row) in (first..).zip(changes.new.values()) {
                    let row = row::decode(row)?;
                    for index in &table.indexes {
                        let (key, value) = index.entry(&row, id)?;
                        add_entry(pager, index.root, &key, &value)?;
                    }
                }
            }
        }
        Ok(())
    }
}

/// Adds an entry to an index. The transaction has made sure that no other row
/// has the key, as far as it knew the index.
fn add_entry(pager: &mut Pager, index: PageNo, key: &Vec<u8>, value: &[u8]) -> Result<()> {
    if !btree::insert_new(pager, index, key, value)? {
        return Err(same_key());
    }
    Ok(())
}

fn same_key() -> Error {
    Error::Conflict("another transaction has changed a row with the same key".into())
}

/// Makes sure that no two rows have the same key in a unique index, once a
/// statement has added its changes of rows to `changes`. If this fails, they
/// have to be forgotten, with all others of the transaction.
///
/// Claims the keys that the statement adds and removes. Waits if another
/// transaction has done the same with one of them, and fails if it was
/// committed since the snapshot.
pub fn check_unique(
    pager: &mut Pager,
    changes: &mut Changes,
    table: &Table,
    keys: &KeyChanges,
) -> Result<()> {
    for (number, (index, keys)) in table.indexes.iter().zip(&keys.indexes).enumerate() {
        if keys.removed.is_empty() && keys.kept.is_empty() && keys.added.is_empty() {
            continue;
        }
        // Nobody else can see tables that the transaction created.
        let is_stored = matches!(table.id, TableId::Stored(_));
        if is_stored {
            claim_keys(pager, index.root, keys)?;
        }
        let duplicate = || {
            let columns = index.columns.iter();
            let names: Vec<_> = columns
                .map(|&column| format!("'{}'", table.columns[column].name))
                .collect();
            let (value, column) = match names.len() {
                1 => ("value", "column"),
                _ => ("values", "columns"),
            };
            Error::Constraint(format!(
                "two rows of table '{}' have the same {value} in {column} {}",
                table.name,
                names.join(", ")
            ))
        };

        let changes = changes.tables.entry(table.id).or_default();
        if changes.keys.len() <= number {
            changes.keys.resize_with(number + 1, HashSet::new);
        }
        // Rows can take over each other's keys.
        let own = &mut changes.keys[number];
        for key in &keys.removed {
            own.remove(key);
        }
        own.extend(keys.kept.iter().cloned());
        for key in &keys.added {
            if !own.insert(key.clone()) {
                return Err(duplicate());
            }
            if !is_stored {
                continue;
            }
            if let Some(value) = btree::get(pager, index.root, key)? {
                // The index still has what changed rows had before.
                let row = entry::row_id(key, value)?;
                if !changes.stored.contains_key(&row) {
                    return Err(duplicate());
                }
            }
        }
    }
    Ok(())
}

/// Claims keys of a unique index before the transaction changes who has them.
fn claim_keys(pager: &mut Pager, index: PageNo, keys: &IndexKeys) -> Result<()> {
    let claimed = keys.removed.iter().chain(&keys.added);
    let mut hashes: Vec<_> = claimed.map(|key| hash(key)).collect();
    if hashes.is_empty() {
        return Ok(());
    }
    hashes.sort_unstable();
    hashes.dedup();
    pager.claim(index, &hashes)?;
    // Two keys can have the same hash. A key may therefore be claimed already,
    // but not compared yet, so this doesn't rely on which of them are new. The
    // removed ones belong to rows that have been compared.
    if keys.added.is_empty() || !pager.look_for_changes()? {
        return Ok(());
    }
    let result = check_unchanged(pager, index, &keys.added, same_key);
    finish_check(pager, result)
}

/// A number for something that isn't a row, to claim it by. Two with the same
/// number only make one transaction wait for no reason. This is FNV-1a, and
/// every program has to agree on it.
pub fn hash(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xCBF2_9CE4_8422_2325, |hash, &byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01B3)
    })
}

/// Claims rows that a [`scan`] found, before the transaction changes them.
/// Waits if another transaction has changed one, and fails if it was committed
/// since the snapshot.
pub fn claim(pager: &mut Pager, table: TableId, ids: &[RowId]) -> Result<()> {
    // Nobody else can see the rows and tables that the transaction created.
    let TableId::Stored(root) = table else {
        return Ok(());
    };
    let stored = ids.iter().filter_map(|id| match id {
        RowId::Stored(key) => Some(*key),
        RowId::New(_) => None,
    });
    let new = pager.claim(root, &stored.collect::<Vec<_>>())?;
    if new.is_empty() || !pager.look_for_changes()? {
        return Ok(());
    }
    // From now on nobody else can change them, so one look is enough.
    let conflict = || Error::Conflict("another transaction has changed the same row".into());
    let result = check_unchanged(pager, root, &new, conflict);
    finish_check(pager, result)
}

/// Fails with `conflict` if one of the keys has another value now than in the
/// snapshot, or is only in one of them. [`finish_check`] has to follow.
fn check_unchanged<K: Key>(
    pager: &mut Pager,
    root: PageNo,
    keys: &[K],
    conflict: impl Fn() -> Error,
) -> Result<()> {
    for key in keys {
        pager.show_snapshot();
        let before = btree::get(pager, root, key)?.map(<[u8]>::to_vec);
        pager.show_written();
        if btree::get(pager, root, key)? != before.as_deref() {
            return Err(conflict());
        }
    }
    Ok(())
}

/// Goes back to reading the snapshot. After a conflict, makes sure that the
/// next one has what the transaction conflicts with.
fn finish_check(pager: &mut Pager, result: Result<()>) -> Result<()> {
    pager.show_snapshot();
    if let Err(Error::Conflict(_)) = result {
        pager.settle()?;
    }
    result
}

/// Adds rows to the end of a tree, giving each the next unused key. Returns
/// the first one's.
pub fn append<'r>(
    pager: &mut Pager,
    root: PageNo,
    rows: impl IntoIterator<Item = &'r Vec<u8>>,
) -> Result<u64> {
    let mut rows = rows.into_iter().peekable();
    if rows.peek().is_none() {
        return Ok(0);
    }
    let mut last = btree::last_key(pager, root)?.unwrap_or(0);
    let first = last.saturating_add(1);
    for row in rows {
        last = last
            .checked_add(1)
            .ok_or_else(|| Error::Limit("the table has run out of row ids".into()))?;
        btree::insert(pager, root, &last, row)?;
    }
    Ok(first)
}

/// Calls `found` with the rows of a table as a transaction sees them: those in
/// the file with its changes made, and those that it inserted.
///
/// With a `lookup`, this leaves out rows that aren't in that part of the index,
/// except for those that the transaction has changed.
pub fn scan(
    pager: &mut Pager,
    changes: &Changes,
    table: TableId,
    lookup: Option<&Lookup>,
    mut found: impl FnMut(RowId, Vec<Value>) -> Result<()>,
) -> Result<()> {
    let changes = changes.tables.get(&table);
    if let TableId::Stored(root) = table {
        let changed = |id: u64| changes.and_then(|changes| changes.stored.get(&id));
        if let Some(lookup) = lookup {
            look_up(pager, root, lookup, |id, row| match changed(id) {
                None => found(RowId::Stored(id), row),
                Some(_) => Ok(()),
            })?;
            // The index doesn't know what these have now.
            for (&id, row) in changes.iter().flat_map(|changes| &changes.stored) {
                if let Some(row) = row {
                    found(RowId::Stored(id), row::decode(row)?)?;
                }
            }
        } else {
            let mut cursor = Cursor::<u64>::new(pager, root)?;
            while let Some((id, row)) = cursor.next(pager)? {
                match changed(id) {
                    None => found(RowId::Stored(id), row::decode(row)?)?,
                    Some(Some(row)) => found(RowId::Stored(id), row::decode(row)?)?,
                    Some(None) => {}
                }
            }
        }
    }
    for (&number, row) in changes.iter().flat_map(|changes| &changes.new) {
        found(RowId::New(number), row::decode(row)?)?;
    }
    Ok(())
}

/// If the next row that a lookup needs is at most this many ids further, the
/// ones before it are read as well, which takes less time than going down the
/// tree again.
const NEAR: u64 = 30;

/// Calls `found` with each row in the file that a part of an index leads to, in
/// the order of their ids. `root` is the table's root page.
///
/// Going through the table in the order of the index would mean reading pages
/// again and again if there are many rows.
fn look_up(
    pager: &mut Pager,
    root: PageNo,
    lookup: &Lookup,
    mut found: impl FnMut(u64, Vec<Value>) -> Result<()>,
) -> Result<()> {
    let disagrees = || Error::corrupt("an index doesn't agree with its table");
    let mut ids = find_ids(pager, lookup)?;
    ids.sort_unstable();
    let mut rows: Option<(Cursor<u64>, u64)> = None;
    for id in ids {
        let mut cursor = match rows.take() {
            Some((cursor, last)) if id - last <= NEAR => cursor,
            _ => Cursor::at(pager, root, &id)?,
        };
        let row = loop {
            match cursor.next(pager)? {
                Some((key, _)) if key < id => {}
                Some((key, row)) if key == id => break row::decode(row)?,
                // The row is missing, or two entries lead to it.
                _ => return Err(disagrees()),
            }
        };
        // If the row belongs somewhere else, others may be missing here.
        if !lookup.contains(&lookup.index.entry(&row, id)?.0) {
            return Err(disagrees());
        }
        found(id, row)?;
        rows = Some((cursor, id));
    }
    Ok(())
}

/// The ids of the rows that a part of an index leads to.
fn find_ids(pager: &mut Pager, lookup: &Lookup) -> Result<Vec<u64>> {
    let root = lookup.index.root;
    if lookup.single {
        let value = btree::get(pager, root, &lookup.start)?;
        let id = value.map(|value| entry::row_id(&lookup.start, value));
        return Ok(id.transpose()?.into_iter().collect());
    }
    let mut ids = Vec::new();
    let mut cursor = Cursor::at(pager, root, &lookup.start)?;
    while let Some((key, value)) = cursor.next(pager)? {
        if !lookup.contains(key) {
            break;
        }
        ids.push(entry::row_id(key, value)?);
    }
    Ok(ids)
}

#[cfg(test)]
pub mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::testing::Random;
    use crate::testing::sim_disk::SimDisk;
    use crate::{Database, QueryResult};

    fn rows(db: &mut Database, table: &str) -> Vec<(i64, i64)> {
        match db.execute(&format!("SELECT * FROM {table}")).unwrap() {
            QueryResult::Rows { rows, .. } => rows
                .iter()
                .map(|row| match row[..] {
                    [Value::Integer(a), Value::Integer(b), _] => (a, b),
                    _ => panic!("{row:?}"),
                })
                .collect(),
            other => panic!("{other:?}"),
        }
    }

    /// Makes sure that the indexes of all tables have an entry for each row,
    /// and no others. Returns how many entries there are.
    pub fn check_indexes(db: &mut Database) -> usize {
        db.pager.begin().unwrap();
        let catalog = Catalog::load(&mut db.pager).unwrap();
        let mut count = 0;
        for table in catalog.tables() {
            let mut rows = Vec::new();
            let none = Changes::default();
            scan(&mut db.pager, &none, table.id, None, |id, row| {
                let RowId::Stored(id) = id else {
                    unreachable!()
                };
                rows.push((id, row));
                Ok(())
            })
            .unwrap();
            for index in &table.indexes {
                let entries = rows.iter().map(|(id, row)| index.entry(row, *id).unwrap());
                let expected: BTreeMap<_, _> = entries.collect();
                assert_eq!(expected.len(), rows.len(), "a key is there twice");
                let mut found = BTreeMap::new();
                let mut cursor = Cursor::<Vec<u8>>::new(&mut db.pager, index.root).unwrap();
                while let Some((key, value)) = cursor.next(&mut db.pager).unwrap() {
                    found.insert(key.to_vec(), value.to_vec());
                }
                assert!(found == expected, "an index of '{}' is wrong", table.name);
                count += found.len();
            }
        }
        db.pager.end();
        count
    }

    type Row = (i64, Option<i64>, String);

    fn keyed_rows(db: &mut Database) -> Vec<Row> {
        let QueryResult::Rows { rows, .. } = db.execute("SELECT * FROM t").unwrap() else {
            unreachable!()
        };
        let rows = rows.into_iter().map(|row| match &row[..] {
            [Value::Integer(a), Value::Null, Value::Text(c)] => (*a, None, c.clone()),
            [Value::Integer(a), Value::Integer(b), Value::Text(c)] => (*a, Some(*b), c.clone()),
            _ => panic!("{row:?}"),
        });
        let mut rows: Vec<_> = rows.collect();
        rows.sort();
        rows
    }

    /// Whether the rows may be in the table together.
    fn is_allowed(rows: &[Row]) -> bool {
        rows.iter().enumerate().all(|(i, x)| {
            let same = |y: &Row| x.0 == y.0 || (x.1.is_some() && (x.1, &x.2) == (y.1, &y.2));
            !rows[..i].iter().any(same)
        })
    }

    /// Runs random statements on a table with two keys, and predicts which of
    /// them fail. Values are from a small range, so that rows often take over
    /// keys that others had, and long enough that the indexes take up many pages.
    #[test]
    fn keys_stay_unique_and_indexes_agree_with_tables() {
        let (mut refused, mut changed) = (0, 0);
        for seed in 0..40 {
            let mut random = Random::new(seed);
            let disk = SimDisk::new();
            let mut db = Database::open_on(Box::new(disk.clone())).unwrap();
            let create = "CREATE TABLE t (a INTEGER PRIMARY KEY, b INTEGER, c TEXT, UNIQUE (b, c))";
            db.execute(create).unwrap();
            let mut committed: Vec<Row> = Vec::new();
            for _ in 0..40 {
                // Also the changes of a transaction that created the table.
                let is_new = random.below(20) == 0;
                let in_transaction = is_new || random.below(3) > 0;
                let mut rows = committed.clone();
                if is_new {
                    db.close().unwrap();
                    db = Database::open_on(Box::new(SimDisk::new())).unwrap();
                    rows.clear();
                }
                if in_transaction {
                    db.execute("BEGIN").unwrap();
                }
                if is_new {
                    db.execute(create).unwrap();
                }
                let mut failed = false;
                for _ in 0..if in_transaction { random.below(6) } else { 1 } {
                    let text = |n: u64| format!("{n}{}", "x".repeat(n as usize % 3 * 300));
                    let a = random.below(40) as i64;
                    let (sql, result) = match random.below(8) {
                        0..=3 => {
                            let mut values = Vec::new();
                            for _ in 0..=random.below(4) {
                                let a = random.below(40) as i64;
                                let b = Some(random.below(4) as i64).filter(|&b| b > 0);
                                let c = text(random.below(12));
                                rows.push((a, b, c.clone()));
                                let b = b.map_or("NULL".into(), |b| b.to_string());
                                values.push(format!("({a}, {b}, '{c}')"));
                            }
                            let count = values.len() as u64;
                            let sql = format!("INSERT INTO t VALUES {}", values.join(", "));
                            (sql, QueryResult::Inserted(count))
                        }
                        // Exchanges the two values of a row, so that rows can
                        // take over each other's keys.
                        4 => {
                            let (x, y) = (a - 20, -a);
                            let found = rows.iter_mut().filter(|row| row.1 == Some(x));
                            let count = found.map(|row| row.0 = y).count();
                            let sql = format!("UPDATE t SET a = {y} WHERE b = {x}");
                            (sql, QueryResult::Updated(count as u64))
                        }
                        5 => {
                            let b = random.below(4) as i64;
                            let found = rows.iter_mut().filter(|row| row.0 < a && row.0 > a - 3);
                            let count = found.map(|row| row.1 = Some(b)).count();
                            let sql =
                                format!("UPDATE t SET b = {b} WHERE a < {a} AND a > {}", a - 3);
                            (sql, QueryResult::Updated(count as u64))
                        }
                        // All values negated, and so all keys changed at once.
                        6 => {
                            rows.iter_mut().for_each(|row| row.0 = -row.0);
                            let sql = "UPDATE t SET a = -a".to_string();
                            (sql, QueryResult::Updated(rows.len() as u64))
                        }
                        _ => {
                            let before = rows.len();
                            rows.retain(|row| row.0 >= a || row.0 < a - 8);
                            let sql = format!("DELETE FROM t WHERE a < {a} AND NOT a < {}", a - 8);
                            (sql, QueryResult::Deleted((before - rows.len()) as u64))
                        }
                    };
                    let outcome = db.execute(&sql);
                    if is_allowed(&rows) {
                        assert_eq!(outcome.unwrap(), result, "seed {seed}: {sql}");
                        changed += 1;
                    } else {
                        let refusal = matches!(outcome, Err(Error::Constraint(_)));
                        assert!(refusal, "seed {seed}: {sql}: {outcome:?}");
                        refused += 1;
                        failed = true;
                        break;
                    }
                    rows.sort();
                    assert_eq!(keyed_rows(&mut db), rows, "seed {seed}: {sql}");
                }
                if in_transaction {
                    let keep = !failed && random.below(5) > 0;
                    let end = if keep { "COMMIT" } else { "ROLLBACK" };
                    db.execute(end).unwrap();
                    failed = !keep;
                }
                if is_new {
                    // It was only in this transaction.
                    if !failed {
                        assert_eq!(keyed_rows(&mut db), rows, "seed {seed}");
                        assert_eq!(check_indexes(&mut db), 2 * rows.len());
                    }
                    db = Database::open_on(Box::new(disk.clone())).unwrap();
                } else if !failed {
                    committed = rows;
                }
                assert_eq!(keyed_rows(&mut db), committed, "seed {seed}");
                assert_eq!(check_indexes(&mut db), 2 * committed.len());
            }
        }
        assert!(refused > 200 && changed > 1000, "{refused}, {changed}");
    }

    /// Runs the same random statements on a table with keys and on one without,
    /// which always reads all rows.
    #[test]
    fn indexes_find_the_same_rows_as_reading_everything() {
        let (mut found, mut looked_up) = (0, 0);
        for seed in 0..25 {
            let mut random = Random::new(seed);
            let mut db = Database::open_on(Box::new(SimDisk::new())).unwrap();
            db.execute("CREATE TABLE plain (id INTEGER, a INTEGER, b TEXT, c BOOLEAN)")
                .unwrap();
            db.execute(
                "CREATE TABLE keyed (id INTEGER PRIMARY KEY, a INTEGER, b TEXT, c BOOLEAN,
                 UNIQUE (a, b, id), UNIQUE (c, a, id), UNIQUE (b, id))",
            )
            .unwrap();
            let mut next_id = 0;
            for step in 0..150 {
                let literal = |random: &mut Random, column: u64| match (column, random.below(12)) {
                    (_, 0) => "NULL".to_string(),
                    (0, _) => random.below(205).to_string(),
                    (1, n) => (n as i64 % 7 - 3).to_string(),
                    (2, n) => format!("'{}'", "ab".repeat(n as usize % 5 * 20)),
                    (_, n) => if n % 2 == 0 { "TRUE" } else { "FALSE" }.to_string(),
                };
                let mut terms = Vec::new();
                for _ in 0..=random.below(3) {
                    let column = random.below(4);
                    let op = ["=", "=", "=", "<", "<=", ">", ">=", "<>"][random.below(8) as usize];
                    let (name, value) = (
                        ["id", "a", "b", "c"][column as usize],
                        literal(&mut random, column),
                    );
                    terms.push(match random.below(8) {
                        0 => format!("{value} {op} {name}"),
                        1 => format!("({name} {op} {value} OR a = 1)"),
                        _ => format!("{name} {op} {value}"),
                    });
                }
                let condition = terms.join(" AND ");
                let sql = match random.below(10) {
                    _ if step < 5 => {
                        let mut values = Vec::new();
                        for _ in 0..40 {
                            let id = next_id;
                            next_id += 1;
                            let [a, b, c] = [1, 2, 3].map(|column| literal(&mut random, column));
                            values.push(format!("({id}, {a}, {b}, {c})"));
                        }
                        format!("INSERT INTO TABLE VALUES {}", values.join(", "))
                    }
                    0 => "BEGIN".to_string(),
                    1 => if random.below(3) == 0 {
                        "ROLLBACK"
                    } else {
                        "COMMIT"
                    }
                    .to_string(),
                    2 => {
                        let value = literal(&mut random, 1);
                        format!("UPDATE TABLE SET a = {value} WHERE {condition}")
                    }
                    3 if random.below(3) == 0 => format!("DELETE FROM TABLE WHERE {condition}"),
                    _ => format!("SELECT * FROM TABLE WHERE {condition}"),
                };
                let is_end = sql == "COMMIT" || sql == "ROLLBACK";
                if !sql.contains("TABLE") {
                    if db.in_transaction() == is_end {
                        db.execute(&sql).unwrap();
                    }
                    continue;
                }
                let [expected, result] = ["plain", "keyed"].map(|table| {
                    let result = db.execute(&sql.replace("TABLE", table)).unwrap();
                    match result {
                        QueryResult::Rows { columns, mut rows } => {
                            let id = |row: &Vec<Value>| match row[0] {
                                Value::Integer(id) => id,
                                _ => unreachable!(),
                            };
                            rows.sort_by_key(id);
                            QueryResult::Rows { columns, rows }
                        }
                        other => other,
                    }
                });
                assert_eq!(result, expected, "seed {seed}: {sql}");
                if let QueryResult::Rows { rows, .. } = result {
                    found += rows.len();
                    looked_up += 1;
                }
            }
            if db.in_transaction() {
                db.execute("COMMIT").unwrap();
            }
            check_indexes(&mut db);
        }
        assert!(found > 5000 && looked_up > 1500, "{found}, {looked_up}");
    }

    #[test]
    fn an_index_that_does_not_agree_with_its_table_is_noticed() {
        let lookups = ["a = 2", "a > 1", "b = 2 AND a = 2"];
        // Takes away the row, or gives it other values.
        for row in [None, Some([9, 2]), Some([2, 9])] {
            let mut db = Database::open_on(Box::new(SimDisk::new())).unwrap();
            db.execute("CREATE TABLE t (a INTEGER PRIMARY KEY, b INTEGER, UNIQUE (b, a))")
                .unwrap();
            db.execute("INSERT INTO t VALUES (1, 1), (2, 2), (3, 3)")
                .unwrap();
            let TableId::Stored(root) = db.catalog.table("t").unwrap().id else {
                unreachable!()
            };
            db.pager.start_writing().unwrap();
            match row {
                None => btree::remove(&mut db.pager, root, &2u64).unwrap(),
                Some(row) => {
                    let row = row::encode(&row.map(Value::Integer)).unwrap();
                    btree::replace(&mut db.pager, root, &2u64, &row).unwrap();
                }
            }
            db.pager.commit().unwrap();
            let errors = lookups.map(|condition| {
                let result = db.execute(&format!("SELECT * FROM t WHERE {condition}"));
                matches!(result, Err(Error::Corrupt(_)))
            });
            let expected = match row {
                // The primary key still agrees if only the other column differs.
                Some([2, _]) => [false, false, true],
                // This row is still where the range leads to.
                Some(_) => [true, false, true],
                None => [true; 3],
            };
            assert_eq!(errors, expected);
            db.execute("SELECT * FROM t WHERE a = 1").unwrap();
        }

        // Two entries for the same row, which must not be found twice.
        let mut db = Database::open_on(Box::new(SimDisk::new())).unwrap();
        db.execute("CREATE TABLE t (a INTEGER PRIMARY KEY)")
            .unwrap();
        db.execute("INSERT INTO t VALUES (1), (2)").unwrap();
        let index = db.catalog.table("t").unwrap().indexes[0].root;
        db.pager.start_writing().unwrap();
        let (key, value) = entry::entry(&[Value::Integer(3)], true, 2).unwrap();
        btree::insert(&mut db.pager, index, &key, &value).unwrap();
        db.pager.commit().unwrap();
        let result = db.execute("SELECT * FROM t WHERE a > 0");
        assert!(matches!(result, Err(Error::Corrupt(_))), "{result:?}");
    }

    /// Two rows in one statement, and across statements of a transaction.
    #[test]
    fn rows_can_take_over_keys() {
        let disk = SimDisk::new();
        let mut db = Database::open_on(Box::new(disk.clone())).unwrap();
        db.execute("CREATE TABLE t (a INTEGER PRIMARY KEY, b INTEGER, c TEXT UNIQUE)")
            .unwrap();
        db.execute("INSERT INTO t VALUES (1, -1, 'x'), (-1, 1, 'y')")
            .unwrap();
        db.execute("UPDATE t SET a = b").unwrap();
        check_indexes(&mut db);
        for sql in [
            "BEGIN",
            "DELETE FROM t WHERE a = 1",
            "INSERT INTO t VALUES (1, 7, 'z')",
            "UPDATE t SET a = -a",
            "UPDATE t SET b = 8",
            "COMMIT",
        ] {
            db.execute(sql).unwrap();
        }
        let expected = [(-1, Some(8), "z".into()), (1, Some(8), "x".into())];
        let found = keyed_rows(&mut db);
        assert_eq!(found, expected);
        assert_eq!(check_indexes(&mut db), 4);
        // A row that a transaction has changed keeps its other keys.
        db.execute("BEGIN").unwrap();
        db.execute("UPDATE t SET b = 9").unwrap();
        let result = db.execute("INSERT INTO t VALUES (1, 0, 'new')");
        assert!(matches!(result, Err(Error::Constraint(_))), "{result:?}");
    }

    /// Runs random transactions, and checks each table against a list after
    /// every statement, after every commit or rollback, and after reopening.
    #[test]
    fn a_transaction_sees_what_it_will_commit() {
        for seed in 0..20 {
            let mut random = Random::new(seed);
            let disk = SimDisk::new();
            let mut db = Database::open_on(Box::new(disk.clone())).unwrap();
            let create = |db: &mut Database, table: usize| {
                let sql = format!("CREATE TABLE t{table} (a INTEGER, b INTEGER, c TEXT)");
                db.execute(&sql).unwrap();
            };
            create(&mut db, 0);
            let mut committed: Vec<Vec<(i64, i64)>> = vec![Vec::new()];
            for _ in 0..15 {
                let mut tables = committed.clone();
                db.execute("BEGIN").unwrap();
                for _ in 0..random.below(12) {
                    let table = random.below(tables.len() as u64) as usize;
                    let content = &mut tables[table];
                    let (a, b) = (random.below(8) as i64, random.below(100) as i64);
                    // Long enough that the tables take up many pages.
                    let text = "x".repeat(random.below(900) as usize);
                    match random.below(10) {
                        0 => {
                            create(&mut db, tables.len());
                            tables.push(Vec::new());
                        }
                        1..=5 => {
                            let row = format!("({a}, {b}, '{text}')");
                            let list = vec![row; 5].join(", ");
                            db.execute(&format!("INSERT INTO t{table} VALUES {list}"))
                                .unwrap();
                            content.extend([(a, b); 5]);
                        }
                        6..=7 => {
                            let count = content.iter().filter(|row| row.0 == a).count();
                            let sql =
                                format!("UPDATE t{table} SET b = {b}, c = '{text}' WHERE a = {a}");
                            let result = db.execute(&sql).unwrap();
                            assert_eq!(result, QueryResult::Updated(count as u64));
                            for row in content.iter_mut().filter(|row| row.0 == a) {
                                row.1 = b;
                            }
                        }
                        _ => {
                            let count = content.iter().filter(|row| row.0 == a).count();
                            let sql = format!("DELETE FROM t{table} WHERE a = {a}");
                            let result = db.execute(&sql).unwrap();
                            assert_eq!(result, QueryResult::Deleted(count as u64));
                            content.retain(|row| row.0 != a);
                        }
                    }
                    for (i, expected) in tables.iter().enumerate() {
                        assert_eq!(rows(&mut db, &format!("t{i}")), *expected, "seed {seed}");
                    }
                }
                if random.below(4) == 0 {
                    db.execute("ROLLBACK").unwrap();
                } else {
                    db.execute("COMMIT").unwrap();
                    committed = tables;
                }
                if random.below(3) == 0 {
                    drop(db);
                    db = Database::open_on(Box::new(disk.clone())).unwrap();
                }
                for (i, expected) in committed.iter().enumerate() {
                    assert_eq!(rows(&mut db, &format!("t{i}")), *expected, "seed {seed}");
                }
                let missing = format!("SELECT * FROM t{}", committed.len());
                assert!(db.execute(&missing).is_err());
            }
        }
    }
}
