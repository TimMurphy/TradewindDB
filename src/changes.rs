//! The changes of a transaction, which are held in memory until it commits.
//!
//! They are kept as rows rather than pages, and replayed on the tables at
//! commit. That way, they don't depend on which page a row is in.

use std::collections::BTreeMap;

use crate::error::{Error, Result};
use crate::storage::btree::{self, Cursor};
use crate::storage::pager::{PageNo, Pager};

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

    /// Makes the changes in the tables' pages. `roots` has the root page of
    /// each table that the transaction created. If this fails, the caller
    /// rolls the pager back.
    pub fn apply(&self, pager: &mut Pager, roots: &[PageNo]) -> Result<()> {
        for (&table, changes) in &self.tables {
            let root = match table {
                TableId::Stored(root) => root,
                TableId::New(index) => roots[index],
            };
            for (&key, row) in &changes.stored {
                match row {
                    Some(row) => btree::replace(pager, root, &key, row)?,
                    None => btree::remove(pager, root, &key)?,
                }
            }
            append(pager, root, changes.new.values())?;
        }
        Ok(())
    }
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
    let result = check_unchanged(pager, root, &new);
    pager.show_snapshot();
    if let Err(Error::Conflict(_)) = result {
        pager.settle()?;
    }
    result
}

fn check_unchanged(pager: &mut Pager, root: PageNo, keys: &[u64]) -> Result<()> {
    for &key in keys {
        pager.show_snapshot();
        let before = btree::get(pager, root, &key)?.map(<[u8]>::to_vec);
        pager.show_written();
        if btree::get(pager, root, &key)? != before.as_deref() {
            return Err(Error::Conflict(
                "another transaction has changed the same row".into(),
            ));
        }
    }
    Ok(())
}

/// Adds rows to the end of a tree, giving each the next unused key.
pub fn append<'r>(
    pager: &mut Pager,
    root: PageNo,
    rows: impl IntoIterator<Item = &'r Vec<u8>>,
) -> Result<()> {
    let mut rows = rows.into_iter().peekable();
    if rows.peek().is_none() {
        return Ok(());
    }
    let mut last = btree::last_key(pager, root)?.unwrap_or(0);
    for row in rows {
        last = last
            .checked_add(1)
            .ok_or_else(|| Error::Limit("the table has run out of row ids".into()))?;
        btree::insert(pager, root, &last, row)?;
    }
    Ok(())
}

/// Calls `found` with each row of a table as a transaction sees them: those in
/// the file with its changes made, then those that it inserted.
pub fn scan(
    pager: &mut Pager,
    changes: &Changes,
    table: TableId,
    mut found: impl FnMut(RowId, &[u8]) -> Result<()>,
) -> Result<()> {
    let changes = changes.tables.get(&table);
    if let TableId::Stored(root) = table {
        let mut cursor = Cursor::<u64>::new(pager, root)?;
        while let Some((key, row)) = cursor.next(pager)? {
            match changes.and_then(|changes| changes.stored.get(&key)) {
                None => found(RowId::Stored(key), row)?,
                Some(Some(row)) => found(RowId::Stored(key), row)?,
                Some(None) => {}
            }
        }
    }
    for (&number, row) in changes.iter().flat_map(|changes| &changes.new) {
        found(RowId::New(number), row)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::testing::Random;
    use crate::testing::sim_disk::SimDisk;
    use crate::{Database, QueryResult, Value};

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
